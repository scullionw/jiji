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
from typing import NamedTuple

ROOT = Path(__file__).resolve().parents[1]
CASES = ("tiny", "wide", "dense", "beyond", "single", "large", "rename", "stack",
         "media", "conflict", "clean")
SCROLLABLE = {"wide", "dense", "beyond", "single", "rename", "media"}
QUERY = "VALUE"


def summarize(samples):
    values = sorted(x / 1000 for x in samples)
    if not values:
        raise RuntimeError("A required timing event is missing")
    return {"n": len(values), "median": round(median(values), 3),
            "p95": round(values[math.ceil(.95 * len(values)) - 1], 3)}


def append(timings, key, value):
    timings.setdefault(key, []).append(value)


class Event(NamedTuple):
    at: int
    name: str
    rev: str
    value: int


class Frame(NamedTuple):
    start: int
    at: int
    duration: int
    rev: str
    lines: int
    y: int


def read_trace(stderr, timings):
    events, draws = [], []
    start = paint = y = find = None
    for line in stderr.splitlines():
        if line.endswith("maximum resident set size"):
            # summarize divides microseconds by 1000. Report resident memory in MiB.
            append(timings, "peak_MiB", int(line.split()[0]) * 1000 / 2**20)
        if not line.startswith("JIJI_BENCH,"):
            continue
        _, at, name, revision, n = line.split(",")
        event = Event(int(at), name, revision, int(n))
        events.append(event)
        if name == "draw-start":
            start, paint, y = event.at, None, None
        elif name == "paint" and start is not None:
            paint = event
        elif name == "scroll-y" and paint and paint.rev == revision:
            y = event.value
        elif name == "draw":
            if start is not None and paint and y is not None:
                draws.append(Frame(start, event.at, event.value, paint.rev, paint.value, y))
            # Key dispatch may paint the previous view outside the frame pump.
            start = paint = y = None
        elif name == "find-start":
            find = event.at if event.value else None
        elif name == "find-end" and find is not None:
            append(timings, "find_visible", event.at - find)
            find = None
    return events, draws


def check_trace(stderr, case, targets, timings):
    events, draws = read_trace(stderr, timings)
    inputs = [e for e in events if e.name in ("down", "up", "expand", "scroll", "resize", "type")]
    stack = case == "stack"
    arrows = ["down"] * 17 + ["up"] * 8 if stack else ["down", "up"] * 6
    actions = [*arrows]
    if not stack:
        if case == "large":
            actions.append("expand")
        if case in SCROLLABLE:
            actions.extend(["scroll", "scroll"])
        actions.extend(["resize", "type"])
    if [e.name for e in inputs] != actions:
        raise RuntimeError(f"{case} did not receive the expected input sequence")

    def presented(rev, after, before, text=True):
        for draw in draws:
            if after <= draw.start and draw.at < before and draw.rev == rev and (draw.lines or not text):
                return draw
        raise RuntimeError(f"{case} never painted {rev} between {after} and {before} µs")

    working = targets[0]
    append(timings, "first_draw", presented(working, 0, inputs[0].at, False).at)
    if case != "large":
        append(timings, "first_content", presented(working, 0, inputs[0].at).at)
    row = 0
    scroll_y = 0
    for i, key in enumerate(inputs):
        end = inputs[i + 1].at if i + 1 < len(inputs) else math.inf
        during = [e for e in events if key.at <= e.at < end]
        if key.name in ("down", "up"):
            row += 1 if key.name == "down" else -1
            selected = [e for e in during if e.name == "select"]
            if (len(selected) != 1 or selected[0].value != row
                    or (row < len(targets) and selected[0].rev != targets[row])):
                raise RuntimeError(f"{case} key {i + 1} didn't select the expected row {row}")
            # Only the actual final key of each burst may supply a sample.
            # An intermediate revision is allowed to be overtaken.
            if stack and i + 1 < len(inputs) and key.name == inputs[i + 1].name:
                continue
            rev = selected[0].rev
            ready = next((e for e in during if e.name == "shown" and e.rev == rev), None)
            if not ready:
                raise RuntimeError(f"{case} key {i + 1} never installed the requested diff")
            if not stack and key.name == "down":
                presented(rev, ready.at, end, False)
                continue
            draw = presented(rev, ready.at, end, case != "large")
            if stack:
                append(timings, "burst_last", draw.at - key.at)
            else:
                if not any(e.name == "cached" and e.rev == rev for e in during):
                    raise RuntimeError(f"{case} return {i + 1} missed the prepared cache")
                append(timings, "cached_install", ready.at - key.at)
                append(timings, "cached_draw", draw.duration)
                append(timings, "cached_input", draw.at - key.at)
        elif key.name == "resize":
            # macOS can deliver a resize-triggered draw outside the pump.
            # Stop on the actual resize, before the script restores the
            # pointer and potentially causes an unrelated redraw.
            render = next((e for e in during if e.name == "render" and e.value == key.value), None)
            paint = next((e for e in during if render and e.at >= render.at
                          and e.name == "paint" and e.rev == working), None)
            if not paint:
                raise RuntimeError(f"{case} did not paint the resized viewport")
            append(timings, "resize_to_diff", paint.at - render.at)
            append(timings, "resize_input", paint.at - key.at)
        else:
            after = key.at
            if key.name == "type":
                full = next((e for e in during if e.name == "find-start"
                             and e.value == len(QUERY)), None)
                finished = next((e for e in during if full and e.at >= full.at
                                 and e.name == "find-end"), None)
                if not finished:
                    raise RuntimeError(f"{case} didn't search for the complete query")
                after = finished.at
            draw = presented(working, after, end)
            if key.name == "scroll":
                if draw.y <= scroll_y:
                    raise RuntimeError(f"{case} did not advance after scrolling")
                scroll_y = draw.y
            append(timings, key.name + "_draw", draw.duration)
            append(timings, key.name + "_input", draw.at - key.at)


def frames(app, repo, data, env, timings, targets, hz, traces):
    data.mkdir()
    if repo.name == "stack":
        delay = 25
        script = ["key=down"] * 17 + ["wait=500"] + ["key=up"] * 8 + ["wait=500"]
    else:
        delay = 145
        script = ["key=down", "key=up"] * 6 + ["wait=350"]
        if repo.name == "large":
            # Load this file in the fixed 1280 × 820 test window.
            script.extend(["click=708,783", "wait=600"])
        if repo.name in SCROLLABLE:
            script.extend(["scroll=900,540,0,-150", "scroll=900,540,0,-210"])
        script.extend(["resize=1220,760", "key=cmd-f", f"type={QUERY}", "wait=900",
                       "key=escape", "wait=250"])
    if hz:
        env = {**env, "JIJI_FRAME_HZ": str(hz)}
    command = [str(app)]
    if os.uname().sysname == "Darwin":
        command = ["/usr/bin/time", "-l", *command]
    run = subprocess.run(command, env={**env, "JIJI_HEADLESS": "1", "JIJI_TIMINGS": "1",
                         "JIJI_OPEN": str(repo), "JIJI_DATA_DIR": str(data),
                         "JIJI_SCRIPT": ";".join(script), "JIJI_SCRIPT_STEP_MS": str(delay)},
                         timeout=60, capture_output=True, text=True)
    if traces:
        events = [line for line in run.stderr.splitlines() if line.startswith("JIJI_BENCH,")]
        (traces / f"{data.name}.csv").write_text("\n".join(events) + "\n")
    if run.returncode:
        raise RuntimeError(run.stderr[-2000:])
    check_trace(run.stderr, repo.name, targets, timings)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", help=" ".join(CASES))
    parser.add_argument("--runs", type=int, default=12, help="warm samples per case")
    parser.add_argument("--fresh", type=int, default=1, help="fresh backends per case")
    parser.add_argument("--hz", type=int, choices=(60, 120), help="pace the headless frame pump")
    parser.add_argument("--frame-budget", type=float, help="maximum cached draw and scroll p95 in ms")
    parser.add_argument("--input-budget", type=float, help="maximum cached input and burst p95 in ms")
    parser.add_argument("--desktop", type=int, default=0, help="headless processes per case")
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--traces", type=Path, help="keep each headless timing trace in a new directory")
    parser.add_argument("--first-budget", type=float, help="optional warm ordinary first hunk p95 in ms")
    args = parser.parse_args()
    cases = args.cases or CASES
    for limit in (args.frame_budget, args.input_budget, args.first_budget):
        if limit is not None and (not math.isfinite(limit) or limit <= 0):
            parser.error("Budgets must be finite and positive")
    if not args.desktop and (args.frame_budget or args.input_budget or args.hz or args.traces):
        parser.error("--hz, --traces, --frame-budget and --input-budget need --desktop")
    if len(set(cases)) != len(cases):
        parser.error("Specify each case only once")
    if args.fresh < 1 or args.runs < 1 or args.desktop < 0 or any(c not in CASES for c in cases):
        parser.error("Choose known cases, positive runs and nonnegative desktop samples")
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "release"
    if not args.no_build:
        build = ["cargo", "build", "--release", "--locked"]
        subprocess.run([*build, "-p", "jiji-core", "--example", "review_bench"], cwd=ROOT, check=True)
        if args.desktop:
            subprocess.run([*build, "-p", "jiji-desktop", "--features", "headless"], cwd=ROOT, check=True)
    if args.traces:
        args.traces.mkdir(parents=True)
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
                                           case, str(args.runs), str(args.fresh)], env=env, timeout=300)
            measurements = json.loads(out)
            timings = {}
            for row in measurements["fresh"]:
                for stage, us in row.items():
                    append(timings, "fresh_" + stage, us)
            for row in measurements["warm"]:
                for stage, us in row.items():
                    append(timings, stage, us)
            if args.desktop and case != "clean":
                for i in range(args.desktop):
                    process = {}
                    try:
                        frames(target / "jiji-desktop", repo, base / f"{case}-{i}", env, process,
                               measurements["targets"], args.hz, args.traces)
                    except RuntimeError as error:
                        failures.append(f"{case}-{i} failed: {error}")
                        print(failures[-1], flush=True)
                        continue
                    for stage, values in process.items():
                        timings.setdefault(stage, []).extend(values)
                expected = "burst_last" if case == "stack" else "cached_draw"
                if len(timings.get(expected, [])) != args.desktop * (2 if case == "stack" else 6):
                    failures.append(f"{case} did not produce {expected} samples")
            summary = {stage: summarize(samples) for stage, samples in timings.items()}
            report[case] = {"frame_hz": args.hz, "summary_ms": summary, "samples_us": measurements, "raw": timings}
            for stage, row in summary.items():
                print(f"{case:8} {stage:21} {row['n']:6d}  {row['median']:11.3f}  {row['p95']:9.3f}", flush=True)
            for limit, stages in [(args.frame_budget, ("cached_draw", "scroll_draw")),
                                  (args.input_budget, ("cached_input", "burst_last"))]:
                for stage in stages:
                    if limit and stage in summary and summary[stage]["p95"] > limit:
                        failures.append(f"{case} exceeded {limit} ms p95 for {stage}")
            if (args.first_budget and case != "clean"
                    and summary["first"]["p95"] > args.first_budget):
                failures.append(f"{case} exceeded {args.first_budget} ms for first hunk")
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n")
    if failures:
        raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    main()
