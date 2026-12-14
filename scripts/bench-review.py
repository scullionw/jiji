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
         "media", "conflict", "minified", "repeated", "unicode", "history", "clean")
# The pinned source fixture is opt-in. CI and release archives can lack history.
ALL_CASES = (*CASES, "real")
JUMP_CASES = ("tiny", "wide", "dense", "beyond", "single", "rename", "minified", "unicode", "history")
SCROLLABLE = {"wide", "dense", "beyond", "single", "rename", "media", "real"}
EXPANDED = {"large", "repeated"}
WRAPPED = {"repeated", "unicode"}
REPEATED = 4 * 1024 * 1024 + 37
QUERY = "VALUE"


def query(case):
    return "A" if case == "repeated" else QUERY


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
    paint_start: int


def record_input(rows, events, stage, start, end, draw=None, marker=None):
    """Keep the event offsets for the same frame the verifier accepted."""
    if rows is None:
        return
    # Tick timing precedes the headless demand check and callbacks. A
    # previous draw without a fresh tick must not be charged to this one.
    gap = None
    if draw:
        last = next((e for e in reversed(events)
                     if e.at <= draw.start and e.name in ("tick", "draw")), None)
        if last and last.name == "tick":
            gap = draw.start - last.at
    rows.append({
        "stage": stage,
        "start_us": start,
        "marker": marker.name if marker else None,
        "to_marker_us": marker.at - start if marker else None,
        "to_draw_start_us": draw.start - start if draw else None,
        "tick_to_draw_start_us": gap,
        "draw_us": draw.duration if draw else None,
        "total_us": end - start,
    })


def read_trace(stderr, timings):
    events, draws = [], []
    grammars = {}
    start = content = paint = y = find = None
    for line in stderr.splitlines():
        if line.endswith("maximum resident set size"):
            # summarize divides microseconds by 1000. Report resident memory in MiB.
            append(timings, "peak_MiB", int(line.split()[0]) * 1000 / 2**20)
        if not line.startswith("JIJI_BENCH,"):
            continue
        _, at, name, revision, n = line.split(",")
        event = Event(int(at), name, revision, int(n))
        events.append(event)
        if name == "grammar-start":
            grammars[event.value] = event.at
        elif name == "grammar-ready":
            began = grammars.pop(event.value, None)
            if began is None or event.at < began:
                raise RuntimeError("A grammar finished without a matching start")
            append(timings, "grammar_build", event.at - began)
        elif name == "draw-start":
            start, content, paint, y = event.at, None, None, None
        elif name == "paint-start" and start is not None:
            content = event
        elif name == "paint" and start is not None:
            paint = event
        elif name == "scroll-y" and paint and paint.rev == revision:
            y = event.value
        elif name == "draw":
            if start is not None and paint and y is not None:
                # Older traces have no within-frame paint boundary.
                if content is not None and (content.rev, content.value) != (paint.rev, paint.value):
                    raise RuntimeError("Diff changed in the middle of painting a frame")
                draws.append(Frame(start, event.at, event.value, paint.rev, paint.value, y,
                                   content.at if content is not None else start))
            # Key dispatch may paint the previous view outside the frame pump.
            start = paint = y = None
        elif name == "find-start":
            find = event.at if event.value else None
        elif name == "find-end" and find is not None:
            append(timings, "find_visible", event.at - find)
            find = None
    return events, draws


def syntax_paint(events, rev, start=0, end=math.inf):
    """End of a paint with a syntax-colored fragment on the requested revision."""
    drawing = marked = False
    for event in events:
        if not start <= event.at < end:
            continue
        if event.name == "paint-start":
            drawing = event.rev == rev and event.value > 0
            marked = False
        elif event.name == "syntax" and drawing and event.rev == rev and event.value:
            marked = True
        elif event.name == "paint":
            if drawing and marked and event.rev == rev and event.value:
                return event.at
            drawing = marked = False
    return None


def check_jump(stderr, case, targets, timings, hold_ms=None, *, details=None):
    """One unvisited diff. The two newer changes must leave it out of the cache."""
    target, initial = targets
    events, draws = read_trace(stderr, timings)
    releases = [e.at for e in events if e.name == "release"]
    presses = [e for e in events if e.name == "press"]
    if len(releases) != 1 or len(presses) > 1:
        raise RuntimeError(f"{case} needs exactly one click")
    click = releases[0]
    # Older reports time the release only. A new report may use the
    # interval between press and release, but nothing before the press.
    if hold_ms is not None and (not presses or presses[0].value != hold_ms):
        raise RuntimeError(f"{case} didn't use the requested click duration")
    start = presses[0].at if presses else click
    if start > click or not any(e.at < start and e.name == "paint"
                                and e.rev == initial and e.value for e in events):
        raise RuntimeError(f"{case} needs a visible starting revision and one click")
    change = [e for e in events if e.rev == target]
    read = [e.at for e in change if e.name == "read"]
    cached = [e.at for e in change if e.name == "cached"]
    if (len(read) != 1 or read[0] < start or
            (cached and (not presses or read[0] > click or min(cached) < click))):
        raise RuntimeError(f"{case} never started a fresh read for {target} on click")
    if presses:
        requests = [e.at for e in change if e.name == "request"]
        if (len(requests) != 1 or requests[0] < click
                or any(e.at < click and e.name in ("shown", "paint") for e in change)):
            raise RuntimeError(f"{case} must select {target} only on release")
    marker = next((e for e in change if e.name == "shown" and e.at >= max(click, read[0])), None)
    if marker is None:
        raise RuntimeError(f"{case} never installed {target}")
    shown = marker.at
    # A provisional rename list is useful, but has no hunks yet.
    # A worker completing before the render of an already scheduled
    # frame can supply its diff. Require installation before the surface
    # starts painting and count the entire frame through draw completion.
    draw = next((d for d in draws if d.rev == target and d.start >= click
                 and d.paint_start >= shown and d.lines), None)
    if draw is None:
        raise RuntimeError(f"{case} never drew the requested hunks for {target}")
    if presses and not presses[0].value:
        record_input(details, events, "jump_total", start, draw.at, draw, marker)
    else:
        record_input(details, events, "jump_input", click, draw.at, draw, marker)
    append(timings, "jump_install", shown - click)
    append(timings, "jump_draw", draw.duration)
    append(timings, "jump_input", draw.at - click)
    if presses:
        append(timings, "jump_hold", click - start)
        append(timings, "jump_total", draw.at - start)
    if (styled := syntax_paint(events, target, start=shown)) is not None:
        append(timings, "jump_syntax", styled - click)


def check_trace(stderr, case, targets, timings, *, details=None):
    events, draws = read_trace(stderr, timings)
    inputs = [e for e in events if e.name in ("down", "up", "expand", "scroll", "wrap", "resize", "type")]
    stack = case == "stack"
    arrows = ["down"] * 17 + ["up"] * 8 if stack else ["down", "up"] * 6
    actions = [*arrows]
    if not stack:
        if case in EXPANDED:
            actions.append("expand")
        if case in SCROLLABLE:
            actions.extend(["scroll", "scroll"])
        if case in WRAPPED:
            actions.append("wrap")
        actions.extend(["resize", "type"])
    if [e.name for e in inputs] != actions:
        raise RuntimeError(f"{case} did not receive the expected input sequence")

    def presented(rev, after, before, text=True, laid_out=0, installed=0):
        for draw in draws:
            if (after <= draw.start and installed <= draw.paint_start and laid_out <= draw.at < before
                    and draw.rev == rev and (draw.lines or not text)):
                return draw
        raise RuntimeError(f"{case} never painted {rev} between {after} and {before} µs")

    working = targets[0]
    if (styled := syntax_paint(events, working, end=inputs[0].at)) is not None:
        append(timings, "first_syntax_paint", styled)
    # macOS sometimes draws the first content on its own before the next
    # pump tick. Record that paint without inventing a draw duration.
    for text, paint_key, draw_key in [(False, "first_paint", "first_draw"),
                                      (True, "first_text_paint", "first_content")]:
        if text and case in EXPANDED:
            continue
        first = next((e for e in events if e.at < inputs[0].at and e.name == "paint"
                      and e.rev == working and (e.value or not text)), None)
        if not first:
            raise RuntimeError(f"{case} never painted {working} before the first input")
        append(timings, paint_key, first.at)
        pumped = next((d for d in draws if d.start <= first.at <= d.at < inputs[0].at
                       and d.rev == working and (d.lines or not text)), None)
        if pumped:
            append(timings, draw_key, pumped.at)
    row = 0
    scroll_y = 0
    for i, key in enumerate(inputs):
        end = inputs[i + 1].at if i + 1 < len(inputs) else math.inf
        during = [e for e in events if key.at <= e.at < end]
        marker = None
        laid_out = 0
        if case in WRAPPED and key.name in ("wrap", "resize"):
            measured = next((e for e in during if e.name == "wrap-start" and e.rev == working), None)
            wrapped = next((e for e in during if measured and e.at > measured.at
                            and e.name == "wrap-end" and e.rev == working and e.value > 1000), None)
            if not wrapped:
                raise RuntimeError(f"{case} didn't lay out continuation rows on {key.name}")
            marker = wrapped
            laid_out = wrapped.at
            append(timings, key.name + "_layout", wrapped.at - measured.at)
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
                presented(rev, key.at, end, False, installed=ready.at)
                continue
            draw = presented(rev, key.at, end, case not in EXPANDED, installed=ready.at)
            if stack:
                append(timings, "burst_last", draw.at - key.at)
            else:
                if not any(e.name == "cached" and e.rev == rev for e in during):
                    raise RuntimeError(f"{case} return {i + 1} missed the prepared cache")
                append(timings, "cached_install", ready.at - key.at)
                append(timings, "cached_draw", draw.duration)
                append(timings, "cached_input", draw.at - key.at)
            stage = "burst_last" if stack else "cached_input"
            record_input(details, events, stage, key.at, draw.at, draw, ready)
        elif key.name == "resize":
            # macOS can deliver a resize-triggered draw outside the pump.
            # Stop on the actual resize, before the script restores the
            # pointer and potentially causes an unrelated redraw.
            render = next((e for e in during if e.name == "render" and e.value == key.value), None)
            paint = next((e for e in during if render and e.at >= max(laid_out, render.at)
                          and e.name == "paint" and e.rev == working), None)
            if not paint:
                raise RuntimeError(f"{case} did not paint the resized viewport")
            append(timings, "resize_to_diff", paint.at - render.at)
            append(timings, "resize_input", paint.at - key.at)
            record_input(details, events, "resize_input", key.at, paint.at, marker=render)
        else:
            after = key.at
            if key.name == "type":
                full = next((e for e in during if e.name == "find-start"
                             and e.value == len(query(case))), None)
                finished = next((e for e in during if full and e.at >= full.at
                                 and e.name == "find-end"), None)
                if not finished:
                    raise RuntimeError(f"{case} didn't search for the complete query")
                marker = finished
                after = finished.at
                if case == "unicode" and finished.value != 1:
                    raise RuntimeError("Find missed the final word on the Unicode line")
                if case == "repeated":
                    if finished.value != REPEATED:
                        raise RuntimeError(f"Find counted {finished.value} of {REPEATED} matches")
                    last = next((e for e in during if e.at > after and e.name == "find-hit"
                                 and e.value == REPEATED), None)
                    if not last:
                        raise RuntimeError("Shift-Enter did not reach the final match")
                    presented(working, last.at, end)
                    end = last.at
            draw = presented(working, after, end, laid_out=laid_out)
            if key.name == "scroll":
                if draw.y <= scroll_y:
                    raise RuntimeError(f"{case} did not advance after scrolling")
                scroll_y = draw.y
            append(timings, key.name + "_draw", draw.duration)
            stage = key.name + "_input"
            append(timings, stage, draw.at - key.at)
            record_input(details, events, stage, key.at, draw.at, draw, marker)


def check_clock(stderr, clock, hz, timings):
    """Measure actual pump cadence, including idle time and missed ticks."""
    marker = None
    last = None
    drew = False
    intervals = 0
    for line in stderr.splitlines():
        if not line.startswith("JIJI_BENCH,"):
            continue
        _, us, event, _, value = line.split(",")
        if event.startswith("clock-"):
            if marker is not None or event != f"clock-{clock}" or int(value) != hz:
                raise RuntimeError(f"Expected one {clock} clock at {hz} Hz")
            marker = int(us)
        elif event == "draw-start":
            drew = True
        elif event == "tick":
            at = int(us)
            if marker is None or at < marker or int(value) < 0 or (last is not None and at <= last):
                raise RuntimeError("Invalid frame clock trace")
            append(timings, "tick_late", int(value))
            if last is not None:
                append(timings, "tick_interval", at - last)
                if not drew:
                    append(timings, "tick_without_draw", at - last)
                intervals += 1
            last, drew = at, False
    if not intervals:
        raise RuntimeError("No frame clock intervals. Rebuild the headless executable.")


def frames(app, repo, data, env, timings, targets, hz, traces, jump, hold_ms=0, clock="periodic"):
    data.mkdir()
    if jump:
        delay = 145
        env = {**env, "JIJI_CLICK_HOLD_MS": str(hold_ms)}
        # Grandparent of @ in the default 1280 × 820 test window.
        script = ["click=242,144", "wait=750"]
    elif repo.name == "stack":
        delay = 25
        script = ["key=down"] * 17 + ["wait=500"] + ["key=up"] * 8 + ["wait=500"]
    else:
        delay = 145
        script = ["key=down", "key=up"] * 6 + ["wait=350"]
        if repo.name in EXPANDED:
            # Load this file in the fixed 1280 × 820 test window.
            script.extend(["click=708,783", "wait=600"])
        if repo.name in SCROLLABLE:
            script.extend(["scroll=900,540,0,-150", "scroll=900,540,0,-210"])
        if repo.name in WRAPPED:
            script.extend(["click=1163,85", "wait=400"])
        script.extend(["resize=1220,760", "key=cmd-f", f"type={query(repo.name)}", "wait=900"])
        if repo.name == "repeated":
            script.extend(["key=shift-enter", "wait=400"])
        script.extend(["key=escape", "wait=250"])
    if hz:
        env = {**env, "JIJI_FRAME_HZ": str(hz), "JIJI_FRAME_CLOCK": clock}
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
    if hz:
        check_clock(run.stderr, clock, hz, timings)
    if jump:
        check_jump(run.stderr, repo.name, targets, timings, hold_ms)
    else:
        check_trace(run.stderr, repo.name, targets, timings)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", help=" ".join(ALL_CASES))
    parser.add_argument("--runs", type=int, default=12, help="warm samples per case")
    parser.add_argument("--fresh", type=int, default=1, help="fresh backends per case")
    parser.add_argument("--hz", type=int, choices=(60, 120), help="pace the headless frame pump")
    parser.add_argument("--clock", choices=("periodic", "timer"),
                        help="pace --hz with periodic deadlines (default) or the original executor timer")
    parser.add_argument("--frame-budget", type=float, help="maximum cached draw and scroll p95 in ms")
    parser.add_argument("--input-budget", type=float, help="maximum p95 per scripted interaction in ms")
    parser.add_argument("--packed", action="store_true", help="pack the fixture objects before measurement")
    parser.add_argument("--jump", action="store_true", help="click an uncached change instead of testing returns")
    parser.add_argument("--hold-ms", type=int, default=0, help="pause between press and release for --jump")
    parser.add_argument("--desktop", type=int, default=0, help="headless processes per case")
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--traces", type=Path, help="keep each headless timing trace in a new directory")
    parser.add_argument("--first-budget", type=float, help="optional warm ordinary first hunk p95 in ms")
    args = parser.parse_args()
    if args.clock and not args.hz:
        parser.error("--clock requires --hz")
    clock = args.clock or "periodic"
    cases = args.cases or (JUMP_CASES if args.jump else CASES)
    jump_cases = (*JUMP_CASES, "real")
    if args.jump and (not args.desktop or any(c not in jump_cases for c in cases)):
        parser.error("--jump requires --desktop and cases from " + " ".join(jump_cases))
    if not 0 <= args.hold_ms <= 5000 or (args.hold_ms and not args.jump):
        parser.error("--hold-ms requires --jump and a value from 0 to 5000")
    if args.jump and args.frame_budget:
        parser.error("--frame-budget is for cached returns and scrolling, use --input-budget for jumps")
    for limit in (args.frame_budget, args.input_budget, args.first_budget):
        if limit is not None and (not math.isfinite(limit) or limit <= 0):
            parser.error("Budgets must be finite and positive")
    if not args.desktop and (args.frame_budget or args.input_budget or args.hz or args.traces):
        parser.error("--hz, --traces, --frame-budget and --input-budget need --desktop")
    if len(set(cases)) != len(cases):
        parser.error("Specify each case only once")
    if args.fresh < 1 or args.runs < 1 or args.desktop < 0 or any(c not in ALL_CASES for c in cases):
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
        history_config = base / "history.toml"
        history_config.write_text('[revsets]\nlog = "all()"\n' + config.read_text())
        env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "JJ_", "JIJI_"))}
        env.update(HOME=tmp, XDG_CONFIG_HOME=tmp, XDG_DATA_HOME=tmp, XDG_CACHE_HOME=tmp,
                   JJ_CONFIG=str(config), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   JIJI_OFFLINE="1", LC_ALL="C")
        print("case     stage               samples    median ms     p95 ms", flush=True)
        for case in cases:
            repo = base / case
            case_env = {**env, "JJ_CONFIG": str(history_config)} if case == "history" else env
            command = [str(target / "examples/review_bench"), str(repo),
                       case, str(args.runs), str(args.fresh)]
            if args.jump:
                command.append("--jump")
            if args.packed:
                command.append("--packed")
            out = subprocess.check_output(command, env=case_env, timeout=300)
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
                        frames(target / "jiji-desktop", repo, base / f"{case}-{i}", case_env, process,
                               measurements["targets"], args.hz, args.traces, args.jump, args.hold_ms, clock)
                    except RuntimeError as error:
                        failures.append(f"{case}-{i} failed: {error}")
                        print(failures[-1], flush=True)
                        continue
                    for stage, values in process.items():
                        timings.setdefault(stage, []).extend(values)
                if args.jump:
                    expected, samples = "jump_input", 1
                elif case == "stack":
                    expected, samples = "burst_last", 2
                else:
                    expected, samples = "cached_draw", 6
                if len(timings.get(expected, [])) != args.desktop * samples:
                    failures.append(f"{case} did not produce {expected} samples")
            summary = {stage: summarize(samples) for stage, samples in timings.items()}
            report[case] = {"frame_hz": args.hz, "jump": args.jump, "packed": args.packed,
                            "summary_ms": summary, "samples_us": measurements, "raw": timings}
            if args.hz and case != "clean":
                report[case]["frame_clock"] = clock
            if args.jump:
                report[case]["hold_ms"] = args.hold_ms
            # With no artificial pause, charge press handling to the
            # budget too. Always report the full press-to-draw interval.
            click_stage = "jump_input" if args.hold_ms else "jump_total"
            for stage, row in summary.items():
                print(f"{case:8} {stage:21} {row['n']:6d}  {row['median']:11.3f}  {row['p95']:9.3f}", flush=True)
            for limit, stages in [(args.frame_budget, ("cached_draw", "scroll_draw")),
                                  (args.input_budget, ("cached_input", "burst_last", click_stage,
                                                       "expand_input", "scroll_input", "wrap_input",
                                                       "resize_input", "type_input"))]:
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
