#!/usr/bin/env python3
"""Compare complete change counts using two local libraries. See docs/launch-review.md."""
import argparse
import json
import math
import os
from pathlib import Path
import shutil
from statistics import median
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PROBE = ROOT / "scripts/compare-review"
APPS = ("jiji", "jayjay")
HANDLES = ("fresh", "retained")
# (files, additions, deletions). Multiple alignments are valid on the real fixture.
EXPECTED = {
    "tiny": (1, 4, 4), "wide": (500, 500, 500), "dense": (500, 3500, 3500),
    "beyond": (1200, 1200, 1200), "single": (1, 300, 300), "large": (1, 1, 1),
    "rename": (200, 200, 200), "real": (37, 3334, 1377),
}


def build(jayjay):
    # The app, its lockfile and its CI builds never depend on this other checkout.
    roots = {"jiji-core": ROOT, "jayjay-core": jayjay, "jj-diff": jayjay}
    paths = []
    for name, repo in roots.items():
        crate = repo.resolve() / "crates" / name
        if not (crate / "Cargo.toml").is_file():
            raise ValueError(f"Missing crate at {crate}")
        paths.append(f"{name} = {{ path = {json.dumps(str(crate), ensure_ascii=False)} }}")
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    pair = target / "compare-review"
    cargo = ["cargo", "build", "--locked", "--release"]
    subprocess.run([*cargo, "--target-dir", target, "-p", "jiji-core", "--example", "review_bench"],
                   cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory(prefix="jiji-probe-") as tmp:
        project = Path(tmp)
        manifest = project / "Cargo.toml"
        manifest.write_text(
            '[workspace]\n[package]\nname = "local-jj-comparison"\nversion = "0.1.0"\n'
            'edition = "2024"\npublish = false\n[dependencies]\nserde_json = "1"\n'
            + "\n".join(paths) + "\n", encoding="utf-8")
        shutil.copy(PROBE / "Cargo.lock", project)
        (project / "src").mkdir()
        shutil.copy(PROBE / "probe.rs", project / "src/main.rs")
        subprocess.run([*cargo, "--target-dir", pair, "--manifest-path", manifest],
                       cwd=ROOT, check=True)
    suffix = ".exe" if os.name == "nt" else ""
    return (target / f"release/examples/review_bench{suffix}",
            pair / f"release/local-jj-comparison{suffix}")


def head(root):
    result = subprocess.run(["git", "-C", root, "rev-parse", "--verify", "HEAD"],
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                            env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")})
    return result.stdout.strip() if result.returncode == 0 else "unknown"


def measure(generator, probe, cases, runs):
    for packed in (False, True):
        for index, case in enumerate(cases):
            print(case, "packed" if packed else "loose", file=sys.stderr, flush=True)
            with tempfile.TemporaryDirectory(prefix="jiji-pair-") as tmp:
                base = Path(tmp).resolve()
                (base / "bench-fixtures").touch()
                config = base / "config.toml"
                config.write_text('[user]\nname="Benchmark"\nemail="bench@example.invalid"\n')
                env = {k: v for k, v in os.environ.items()
                       if not k.startswith(("JJ_", "JIJI_", "GIT_", "JAYJAY_"))}
                env.update(HOME=tmp, XDG_CONFIG_HOME=tmp, XDG_DATA_HOME=tmp, XDG_CACHE_HOME=tmp,
                           JJ_CONFIG=str(config), GIT_CONFIG_GLOBAL=os.devnull,
                           GIT_CONFIG_NOSYSTEM="1", JIJI_OFFLINE="1", LC_ALL="C")
                path = base / case
                command = [generator, path, case, "1", "1"]
                if packed:
                    command.append("--packed")
                subprocess.run(command, env=env, check=True, stdout=subprocess.DEVNULL, timeout=300)
                result = subprocess.check_output(
                    [probe, path, str(runs), str(index + int(packed))],
                    env=env, text=True, timeout=600)
                for line in result.splitlines():
                    row = json.loads(line)
                    if row["case"] != case:
                        raise ValueError(f"Expected {case} but received {row['case']}")
                    yield {**row, "packed": packed}


def check_pair(pair, case, first, i, operation, signatures, packed):
    if pair["i"] != i or pair["first"] != first:
        raise ValueError("missing or out-of-order pair")
    for app in APPS:
        info = pair[app]
        if type(info["ns"]) is not int or info["ns"] <= 0:
            raise ValueError(f"{app} has no elapsed time")
        if operation == "stats":
            expected = (37, 3322, 1365) if case == "real" and app == "jayjay" else EXPECTED[case]
            if info["totals"] != list(expected):
                raise ValueError(f"{app} counted {info['totals']}, expected {expected}")
            continue
        times = [info["list_ns"]]
        if app == "jayjay":
            times.append(info["blob_ns"])
        times.append(info["ns"])
        if any(type(t) is not int or t <= 0 for t in times) or times != sorted(times):
            raise ValueError(f"{app} has inconsistent preview timings")
        if info["files"] != EXPECTED[case][0] or not info["commit"] or not info["path"]:
            raise ValueError(f"{app} has an incomplete preview")
        if bool(info["old"]) != (case == "rename"):
            raise ValueError(f"{app} has an unexpected rename result")
        signature = (info["commit"], info["path"], info["old"])
        if signatures.setdefault((case, packed), signature) != signature:
            raise ValueError(f"{app} previewed a different revision or file")


def verify(rows, cases, runs):
    data, signatures = {}, {}
    heads = None
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError("Expected a JSON object for each series")
        if not data:
            heads = row.get("heads")
        if row.get("heads") != heads:
            raise ValueError("Source revisions differ between series")
        case, packed, operation, handle = key = tuple(
            row[k] for k in ("case", "packed", "operation", "handle"))
        if (key in data or case not in cases or type(packed) is not bool
                or operation not in ("stats", "preview") or handle not in HANDLES):
            raise ValueError(f"Duplicate or unexpected series {key}")
        pairs = row["pairs"]
        if len(pairs) != runs:
            raise ValueError(f"Expected {runs} pairs for {key}")
        seed = cases.index(case) + int(packed) + HANDLES.index(handle)
        for i, pair in enumerate(pairs, 1):
            try:
                check_pair(pair, case, APPS[(seed + i) % 2], i, operation, signatures, packed)
            except (KeyError, TypeError, ValueError) as error:
                raise ValueError(f"Invalid pair {i} in {key} — {error}") from error
        data[key] = pairs
    # Two storage modes × two operations × two handle lifetimes per case.
    if len(data) != len(cases) * 8:
        raise ValueError("Missing series. Check that the case names match the recording.")
    return data


def summary(pairs, app):
    times = sorted(pair[app]["ns"] / 1e6 for pair in pairs)
    return f"{median(times):.3f} / {times[math.ceil(len(times) * .95) - 1]:.3f}"


def report(data, cases, runs):
    print(f"Complete counts, median / p95 ms over {runs} timed pairs per cell.")
    print("Preview work differs. Only count timings are compared.")
    for handle in HANDLES:
        print(f"\n**{handle.capitalize()} reader**\n")
        print("| Case | Jiji loose | JayJay loose | Jiji packed | JayJay packed |")
        print("| --- | ---: | ---: | ---: | ---: |")
        for case in cases:
            cells = [summary(data[case, packed, "stats", handle], app)
                     for packed in (False, True) for app in APPS]
            print(f"| {case} | " + " | ".join(cells) + " |")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--jayjay", type=Path, help="trusted local JayJay source checkout to build")
    mode.add_argument("--replay", type=Path, help="verify a previous JSONL file without compiling")
    parser.add_argument("--output", type=Path, help="new JSONL file for --jayjay")
    parser.add_argument("--runs", type=int, default=32, help="even number of timed pairs per series")
    parser.add_argument("cases", nargs="*", help="default is all of " + " ".join(EXPECTED))
    args = parser.parse_args()
    cases = args.cases or list(EXPECTED)
    if len(set(cases)) != len(cases) or any(c not in EXPECTED for c in cases):
        parser.error("Use each known case at most once")
    if args.runs <= 0 or args.runs % 2:
        parser.error("Use an even, positive --runs so each reader goes first equally often")
    if bool(args.jayjay) != bool(args.output):
        parser.error("Supply --jayjay and --output together, or use --replay alone")
    try:
        if args.jayjay:
            if args.output.exists():
                raise ValueError(f"Choose a new output file. {args.output} exists")
            heads = {"jiji": head(ROOT), "jayjay": head(args.jayjay)}
            print(f"Recorded Git revisions (local edits are untracked here) {heads}", file=sys.stderr)
            generator, probe = build(args.jayjay)
            with args.output.open("x", encoding="utf-8") as out:
                for row in measure(generator, probe, cases, args.runs):
                    print(json.dumps({**row, "heads": heads}, separators=(",", ":")), file=out, flush=True)
        with (args.replay or args.output).open(encoding="utf-8") as source:
            data = verify(map(json.loads, source), cases, args.runs)
    except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Comparison failed. {error}\n")
    report(data, cases, args.runs)


if __name__ == "__main__":
    main()
