#!/usr/bin/env python3
"""Measure a long image review. Verify both sides and the text on every revision."""
import argparse
import json
import math
import os
from pathlib import Path
from statistics import median
import struct
import subprocess
import sys
import tempfile
import zlib


def png(i):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    width, height = 1536, 1024
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    row = b"\0" + bytes([i % 256, i // 256, (19 * i) % 256]) * width
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(row * height, 1)) + chunk(b"IEND", b""))


def check_trace(stderr, expected):
    # The file name ordering puts the graphic above the source file.
    # A paint of the caption, placeholder or previous revision does not count.
    row = 0
    ready, frame, times = False, None, []
    key = peak = None
    selected = True
    for line in stderr.splitlines():
        if line.endswith("maximum resident set size"):
            peak = int(line.split()[0]) / 2**20
        if not line.startswith("JIJI_BENCH,"):
            continue
        _, at, event, rev, value = line.split(",")
        if event == "down":
            if not ready:
                raise RuntimeError(f"Missing image or text on row {row} before the next key")
            key, selected, ready, frame = int(at), False, False, None
            row += 1
        if row >= len(expected):
            raise RuntimeError("More keys than revisions")
        if event == "select":
            if int(value) != row or not rev or not expected[row].startswith(rev):
                raise RuntimeError(f"Expected {expected[row]} at row {row}, selected {rev} at {value}")
            selected = True
        if event == "paint-start":
            frame = set() if selected and rev and expected[row].startswith(rev) and int(value) > 0 else None
        elif frame is not None and expected[row].startswith(rev):
            if event == "image-painted":
                frame.add(int(value))
            if event == "paint":
                if not ready and frame == {0, 1} and int(value) > 0:
                    ready = True
                    if key is not None:
                        times.append(int(at) - key)
                frame = None
    if not ready or len(times) != len(expected) - 1:
        raise RuntimeError(f"Reached {len(times)} of {len(expected) - 1} new revisions")
    return {"peak_MiB": peak, "input_to_both_sides_us": times}


def run(root, args):
    repo = root / "history"
    repo.mkdir()
    config = root / "config.toml"
    config.write_text('user.name="Test"\nuser.email="test@example.invalid"\nrevsets.log="all()"\n')
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JIJI_", "GIT_", "JJ_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root), XDG_CACHE_HOME=str(root),
               XDG_DATA_HOME=str(root), JJ_CONFIG=str(config), LC_ALL="C",
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file",
               JIJI_HEADLESS="1", JIJI_TIMINGS="1", JIJI_OFFLINE="1", JIJI_FRAME_HZ="120",
               JIJI_OPEN=str(repo), JIJI_SCRIPT_STEP_MS=str(args.delay))

    def jj(*command):
        return subprocess.run(["jj", *command], env=env, cwd=repo, check=True, timeout=20,
                              stdout=subprocess.PIPE, text=True, stderr=subprocess.PIPE).stdout

    jj("git", "init", "--colocate")
    for i in range(args.revisions + 1):
        if i:
            jj("new", "-m", f"Picture {i}")
        (repo / "map.png").write_bytes(png(i))
        (repo / "scale.rs").write_text(f"pub const SCALE: u32 = {i};\n")
    rows = jj("log", "--no-graph", "-r", "::@", "-T", r'change_id ++ "\n"').splitlines()
    expected = rows[:args.revisions]
    if len({rev[:8] for rev in expected}) != args.revisions:
        raise RuntimeError("Incomplete history")
    env["JIJI_SCRIPT"] = ";".join(["wait=850", *(["key=down"] * (args.revisions - 1)), "wait=800"])
    command = [str(args.binary.resolve())]
    if sys.platform == "darwin":
        command = ["/usr/bin/time", "-l", *command]
    results = []
    for i in range(args.runs):
        profile = root / f"data{i}"
        profile.mkdir()
        app = subprocess.run(command, cwd=root, env=dict(env, JIJI_DATA_DIR=str(profile)),
                             timeout=45 + args.delay * args.revisions / 500, text=True,
                             capture_output=True)
        if args.traces:
            events = [s for s in app.stderr.splitlines()
                      if s.startswith("JIJI_BENCH,") or s.endswith("maximum resident set size")]
            (args.traces / f"media-{i}.log").write_text("\n".join(events) + "\n")
        if app.returncode:
            raise RuntimeError(app.stderr[-1000:])
        results.append(check_trace(app.stderr, expected))
    return {"targets": expected, "samples": results, "delay_ms": args.delay}


def replay(report, traces):
    targets = report["targets"]
    samples = report["samples"]
    if not samples or not 2 <= len(targets) <= 500 or len({rev[:8] for rev in targets}) != len(targets):
        raise ValueError("Expected unique revisions and at least one process")
    files = [traces / f"media-{i}.log" for i in range(len(samples))]
    if set(files) != set(traces.glob("*.log")):
        raise ValueError("The media traces do not match the report")
    for path, sample in zip(files, samples):
        if check_trace(path.read_text(), targets) != sample:
            raise ValueError(f"Recorded measurements differ in {path.name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("--revisions", type=int, default=48)
    parser.add_argument("--delay", type=int, default=200, help="interval between arrows, in ms")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--replay", type=Path, help="verify a report against --traces without launching Jiji")
    parser.add_argument("--traces", type=Path)
    parser.add_argument("--max-mib", type=float, help="optional macOS peak RSS budget")
    args = parser.parse_args()
    if not 2 <= args.revisions <= 500 or min(args.delay, args.runs) < 1:
        parser.error("Choose 2–500 revisions, positive delays and at least one run")
    if args.max_mib is not None and not 0 < args.max_mib < math.inf:
        parser.error("--max-mib requires a positive finite budget")
    if args.replay:
        if not args.traces or args.output:
            parser.error("--replay needs --traces and cannot write a new report")
        try:
            report = json.loads(args.replay.read_text())
            replay(report, args.traces)
        except (ValueError, TypeError, KeyError, RuntimeError, OSError) as error:
            parser.error(str(error))
    else:
        if args.max_mib and sys.platform != "darwin":
            parser.error("Peak memory recording requires macOS")
        if args.traces:
            args.traces.mkdir(parents=True)
        with tempfile.TemporaryDirectory(prefix="jiji-images-") as folder:
            report = run(Path(folder).resolve(), args)
        if args.output:
            args.output.write_text(json.dumps(report, indent=2) + "\n")
    samples = report["samples"]
    times = sorted(t for s in samples for t in s["input_to_both_sides_us"])
    print(f"Verified {len(report['targets'])} image and source pairs in each of {len(samples)} processes")
    print(f"Input through paint of both images, median {median(times) / 1000:.2f} ms, "
          f"p95 {times[math.ceil(len(times) * .95) - 1] / 1000:.2f} ms")
    peaks = [s["peak_MiB"] for s in samples]
    if args.max_mib or any(peak is not None for peak in peaks) or (not args.replay and sys.platform == "darwin"):
        if None in peaks:
            raise RuntimeError("Missing peak RSS")
        print(f"Peak RSS median {median(peaks):.1f} MiB, maximum {max(peaks):.1f} MiB")
        if args.max_mib and max(peaks) > args.max_mib:
            raise SystemExit(f"Exceeded {args.max_mib} MiB")


if __name__ == "__main__":
    main()
