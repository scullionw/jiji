#!/usr/bin/env python3
"""Check a saved review benchmark without a build, a repository or a display."""
import argparse
import csv
import json
from pathlib import Path
import runpy
import sys

BENCH = runpy.run_path(str(Path(__file__).with_name("bench-review.py")))


def replay(report, traces, *, interactions=None):
    """Rebuild the timing samples in run order and compare every summary."""
    if not report or not set(report) <= set(BENCH["ALL_CASES"]):
        raise ValueError("Expected a nonempty report using known fixtures")
    if interactions is not None and traces is None:
        raise ValueError("Interaction timings need a desktop trace directory")
    collected = []
    expected = set()
    for case, row in report.items():
        samples = row["samples_us"]
        values = {}
        for group, prefix in (("fresh", "fresh_"), ("warm", "")):
            runs = samples[group]
            if not runs or not runs[0]:
                raise ValueError(f"{case} has no {group} measurements")
            for run in runs:
                if run.keys() != runs[0].keys():
                    raise ValueError(f"{case} has inconsistent {group} measurements")
                for stage, us in run.items():
                    values.setdefault(prefix + stage, []).append(us)

        if traces is not None and case != "clean":
            files = list(traces.glob(f"{case}-*.csv"))
            if not files:
                raise ValueError(f"{case} has no desktop traces")
            check = BENCH["check_jump" if row["jump"] else "check_trace"]
            options = {"hold_ms": row.get("hold_ms")} if row["jump"] else {}
            for i in range(len(files)):
                path = traces / f"{case}-{i}.csv"
                expected.add(path)
                trace = path.read_text()
                if "frame_clock" in row:
                    BENCH["check_clock"](trace, row["frame_clock"], row["frame_hz"], values)
                details = [] if interactions is not None else None
                check(trace, case, samples["targets"], values, details=details, **options)
                if details is not None:
                    collected.extend({"trace": path.name, **detail} for detail in details)
            # /usr/bin/time is outside the event stream. Check the number
            # of RSS samples and their arithmetic against the raw JSON.
            if "peak_MiB" in row["raw"]:
                peaks = row["raw"]["peak_MiB"]
                if len(peaks) != len(files):
                    raise ValueError(f"{case} has a different number of memory samples and traces")
                values["peak_MiB"] = peaks

        for stage in sorted(values.keys() | row["raw"].keys()):
            if values.get(stage) != row["raw"].get(stage):
                raise ValueError(f"{case} raw values differ for {stage}")
        summary = {k: BENCH["summarize"](v) for k, v in values.items()}
        if row["summary_ms"] != summary:
            raise ValueError(f"{case} summary differs from the samples")
    if traces is not None and set(traces.glob("*.csv")) != expected:
        raise ValueError("Unexpected traces without a matching case")
    if interactions is not None:
        if not collected:
            raise ValueError("No desktop inputs in the report")
        interactions.extend(collected)
    return len(expected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path, help="JSON file saved with --output")
    parser.add_argument("traces", type=Path, nargs="?", help="--traces directory for a desktop run")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--csv", action="store_true", help="write a flat table to standard output")
    output.add_argument("--interactions", action="store_true",
                        help="write individual desktop input timings in microseconds as CSV")
    args = parser.parse_args()
    try:
        report = json.loads(args.report.read_text())
        interactions = [] if args.interactions else None
        n = replay(report, args.traces, interactions=interactions)
    except (OSError, ValueError, TypeError, KeyError, RuntimeError, IndexError) as exc:
        parser.error(str(exc))
    print(f"Verified {len(report)} cases and {n} desktop traces", file=sys.stderr)
    if interactions:
        writer = csv.DictWriter(sys.stdout, fieldnames=list(interactions[0]))
        writer.writeheader()
        writer.writerows(interactions)
    elif args.csv:
        writer = csv.writer(sys.stdout)
        writer.writerow(("case", "stage", "unit", "samples", "median", "p95"))
        for case, row in report.items():
            for stage, result in row["summary_ms"].items():
                unit = "MiB" if stage == "peak_MiB" else "ms"
                writer.writerow((case, stage, unit, result["n"], result["median"], result["p95"]))


if __name__ == "__main__":
    main()
