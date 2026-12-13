#!/usr/bin/env python3
"""Correctness and latency checks on generated repositories. See docs/launch-review.md."""
import argparse
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = ("tiny", "wide", "dense", "beyond", "single", "large", "rename", "stack", "clean")


def summarize(samples):
    values = sorted(x / 1000 for x in samples)
    if not values:
        raise RuntimeError("A required timing event is missing")
    return {"n": len(values), "median": round(median(values), 3),
            "p95": round(values[math.ceil(.95 * len(values)) - 1], 3)}


def append(timings, key, value):
    timings.setdefault(key, []).append(value)


def frames(app, repo, data, env, timings):
    data.mkdir()
    if repo.name == "stack":
        delay = 25
        script = ["key=down"] * 17 + ["wait=500"] + ["key=up"] * 8 + ["wait=500"]
    else:
        delay = 145
        script = ["key=down", "key=up"] * 6 + [
            "wait=350", "scroll=900,540,0,-150", "scroll=900,540,0,-210",
            "resize=1220,760", "key=cmd-f", "type=VALUE", "wait=900",
            "key=escape", "wait=250"]
    command = [str(app)]
    if os.uname().sysname == "Darwin":
        command = ["/usr/bin/time", "-l", *command]
    run = subprocess.run(command, env={**env, "JIJI_HEADLESS": "1", "JIJI_TIMINGS": "1",
                         "JIJI_OPEN": str(repo), "JIJI_DATA_DIR": str(data),
                         "JIJI_SCRIPT": ";".join(script), "JIJI_SCRIPT_STEP_MS": str(delay)},
                         timeout=60, capture_output=True, text=True)
    if run.returncode:
        raise RuntimeError(run.stderr[-2000:])
    target = None
    key = None
    previous_key = None
    folded = None
    painted = None
    started = False
    cached = False
    released = []
    for line in run.stderr.splitlines():
        if line.endswith("maximum resident set size"):
            # summarize divides microseconds by 1000. Report resident memory in MiB.
            append(timings, "peak_MiB", int(line.split()[0]) * 1000 / 2**20)
        if not line.startswith("JIJI_BENCH,"):
            continue
        _, at, event, revision, n = line.split(",")
        at, n = int(at), int(n)
        if event in ("down", "up", "scroll", "resize", "type", "step"):
            if event != "step":
                if previous_key and previous_key != event and released:
                    append(timings, "burst_last", released[-1])
                    released.clear()
                previous_key = event
                key, target, cached, painted = (event, at), None, False, None
        elif event == "request":
            target = revision
        elif event == "cached":
            cached = True
        elif event == "paint":
            painted = revision
        elif event == "find-start":
            folded = at
        elif event == "find-end" and folded is not None:
            append(timings, "find_visible", at - folded)
        elif event == "draw":
            if painted and not started:
                append(timings, "first_draw", at)
                started = True
            if key and painted:
                action, when = key
                if action in ("up", "down") and painted == target:
                    if repo.name == "stack":
                        released.append(at - when)
                    elif action == "up" and cached:
                        append(timings, "cached_draw", n)
                        append(timings, "cached_input", at - when)
                    key = None
                elif action in ("resize", "scroll", "type"):
                    append(timings, action + "_draw", n)
                    key = None
            painted = None
    if released:
        append(timings, "burst_last", released[-1])
    if not started:
        raise RuntimeError("No diff was painted. Check the headless build and display service.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", help=" ".join(CASES))
    parser.add_argument("--runs", type=int, default=12, help="warm samples per case")
    parser.add_argument("--desktop", type=int, default=0, help="headless processes per case")
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--first-budget", type=float, help="optional warm ordinary first hunk p95 in ms")
    args = parser.parse_args()
    cases = args.cases or CASES
    if args.runs < 1 or args.desktop < 0 or any(c not in CASES for c in cases):
        parser.error("Choose known cases, positive runs and nonnegative desktop samples")
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "release"
    if not args.no_build:
        build = ["cargo", "build", "--release", "--locked"]
        subprocess.run([*build, "-p", "jiji-core", "--example", "review_bench"], cwd=ROOT, check=True)
        if args.desktop:
            subprocess.run([*build, "-p", "jiji-desktop", "--features", "headless"], cwd=ROOT, check=True)
    report = {}
    failures = []
    with tempfile.TemporaryDirectory(prefix="jiji-bench-") as tmp:
        base = Path(tmp).resolve()
        config = base / "config.toml"
        config.write_text('[user]\nname="Benchmark"\nemail="bench@example.invalid"\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "JJ_", "JIJI_"))}
        env.update(HOME=tmp, XDG_CONFIG_HOME=tmp, XDG_DATA_HOME=tmp, XDG_CACHE_HOME=tmp,
                   JJ_CONFIG=str(config), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   JIJI_OFFLINE="1", LC_ALL="C")
        print("case     stage               samples    median ms     p95 ms", flush=True)
        for case in cases:
            repo = base / case
            out = subprocess.check_output([str(target / "examples/review_bench"), str(repo),
                                           case, str(args.runs)], env=env, timeout=300)
            measurements = json.loads(out)
            timings = {}
            for row in measurements["warm"]:
                for stage, us in row.items():
                    append(timings, stage, us)
            if args.desktop and case != "clean":
                for i in range(args.desktop):
                    frames(target / "jiji-desktop", repo, base / f"{case}-{i}", env, timings)
                expected = "burst_last" if case == "stack" else "cached_draw"
                if expected not in timings:
                    failures.append(f"{case} did not produce {expected} samples")
            summary = {stage: summarize(samples) for stage, samples in timings.items()}
            report[case] = {"summary_ms": summary, "samples_us": measurements, "raw": timings}
            for stage, row in summary.items():
                print(f"{case:8} {stage:21} {row['n']:6d}  {row['median']:11.3f}  {row['p95']:9.3f}", flush=True)
            if (args.first_budget and case not in ("large", "rename", "clean")
                    and summary["first"]["p95"] > args.first_budget):
                failures.append(f"{case} exceeded {args.first_budget} ms for first hunk")
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n")
    if failures:
        raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    main()
