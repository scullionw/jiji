# Large repositories and local review

[Latest measurements](#reference-results) · [Jiji before and after](#jiji-before-and-after)
· [Jiji and JayJay](#jiji-and-jayjay-on-the-same-checkout)
· [Repeat the comparison](#repeat-the-comparison)
· [Desktop benchmark](#running-the-review-benchmark)
· [Implementation and verification](#implementation-and-verification-log)
· [Alpha follow-up](#checks-after-082-alpha154)
· [Original comparison](#baseline-on-13-december-2026)

Jiji now counts all 1,200 paths and reaches the last file. The dense
500-file change reports all 3,500 additions and 3,500 deletions.
With loose Git objects on a 14-core M4 Pro, getting the counts for 200
renames took **92.96 ms in the original Jiji, 11.77 ms now and 91.10 ms
in JayJay**. On the 37-file change from Jiji's history, Jiji went from
24.83 to 11.35 ms. See [the matched comparison](#jiji-before-and-after)
for both storage modes and the limits of the original reader.

Across ten fixtures, [first visits](#desktop-before-and-after) went
from 71.28 to 21.56 ms median and 152.56 to 39.09 ms p95. A cached
return went from 14.72 to 9.32 ms median across fourteen fixtures.
The click measurement ends at the first completed offscreen draw with
the requested text. More files, counts and syntax colors can arrive later.
The test excludes physical display latency. The [earlier desktop
run](#desktop-reference-run) also records four per-case misses and their
repeats.

## What to try first

1. [Walk through a stack](cli.md#try-a-stack-offline) with no account.
   Inspect the original mixed change, the two patches and the failed
   check. Follow the recovery and see what lands on main. The repositories
   are real and temporary. Pull requests and CI are simulated.
2. [Review two hunks](local-review.md), then rewrite one from a terminal.
   Reopen the review and check which mark survived. The live regression
   script is [`test-live-review.py`](../scripts/test-live-review.py).
3. [Repeat the performance test](#running-the-review-benchmark) with
   `wide dense beyond rename`. Save the trace directory with the report.
   Compare input latency and draw time separately.

## Baseline on 13 December 2026

Compared Jiji 0.8.1 (`69a27d340`) with [JayJay](https://github.com/hewigovens/jayjay)
(`b87a76da2`). Both used jj-lib 0.48. These observations describe the versions
tested. They give us regression cases and a way to judge future work.

**A reviewer should be able to reach every file and trust the counts.**
In a change with seven isolated replacements in each of 500 files, Jiji's
toolbar and accessibility tree reported +2,500/−2,500. Git and JayJay
counted +3,500/−3,500. The 20,000 rendered lines included context and ran
out partway through file 358. This left 142 files with no content. A
separate change with 1,200 paths stopped at 1,000. One replacement in a
1,760,000-byte Rust file produced a size warning. JayJay could read the
last path and display the large file.

### Where the time went

Warm medians on a 14-core M4 Pro with 48 GiB, macOS 27.0.1, Rust 1.100.
Each backend case ran 32 times after warm-up in rotating order with
optimized builds and disposable colocated repositories. The experiment
reused Jiji's hunk builder with a single-path matcher. The first file
matched the original exactly. The other files still need work later.

| Change | Original Jiji diff | List and first file | Same with a pinned repo |
| --- | ---: | ---: | ---: |
| One small Rust file | 0.93 ms | 0.94 ms | 0.24 ms |
| 37 files between Jiji revisions `1212c0c58` and `319bb1d4a` | 23.34 ms | 6.08 ms | 4.61 ms |
| 500 × 500 lines, one replacement each | 74.47 ms | 2.12 ms | 0.69 ms |
| 500 × 150 lines, seven replacements each | 32.62 ms, incomplete | 1.87 ms | 0.61 ms |
| 1,200 × 30 lines, one replacement each | 34.82 ms, incomplete | 3.08 ms | 1.30 ms |
| One 6,000-line file, 300 edits | 3.01 ms | 3.00 ms | 2.32 ms |
| 200 × 100 lines, renamed and edited | 78.72 ms | 69.51 ms | 67.81 ms |

Deferring copy detection gave a provisional list in 1.37 ms including
reopen. JayJay's retained handle gave 400 provisional paths in 0.46 ms and
paired 200 renames in another 71.36 ms. On the sparse 500-file case its
summary took 0.57 ms on an open handle, 2.12 ms with reopen. On a clean
30,000-file tree reading Jiji's recorded state took 1.38 ms and refreshing
took 30.35 ms. These are backend measurements. Neither native application
was timed from physical key press to display.

**A cache hit still builds the file tree.** Jiji's headless GPUI draw for
a cached switch took 17.94 ms median, 26.60 ms p95 with 500 paths. Keeping
only the first 32 interactive rows and substituting spacers for the rest
cut that to 7.08 / 13.16 ms. With 1,000 displayed paths it went from
30.56 / 33.99 ms to 10.15 / 12.67 ms. Six cached switches in each of
eight processes per variant, alternating order. The initial viewport
matched pixel for pixel. A second run with fresh fixtures reproduced the
direction. This was a scoping experiment with a synthetic frame pump.

### Design lessons

- Keep the graph, path index and first useful hunk responsive. Limit work
  to visible rows and nearby files. Preserve selection across layout and
  rename updates. Let a user explicitly open a skipped file. Separate
  totals from presentation budgets and state what is partial everywhere.
- Share immutable data across readers. Preserve the graph's operation
  pin, stale-result rejection and edit guards. Bound cache bytes, coalesce
  repeated navigation and cancel obsolete work. Profile background stats,
  syntax, search, wrapping, images and resident memory alongside draw times.
- Benchmark cold open, warm selection, held-arrow release, scrolling,
  resize and search in CI. Aim for a 50 ms p95 to the correct first hunk
  on the warm reference cases and an 8.3 ms frame at 120 Hz. Measure real
  presentation separately before making public latency claims.

## Product comparison and follow-through

These were the priorities from the original comparison. The
[verification log](#implementation-and-verification-log) records how to
try each one and where testing still depends on a real service or OS.

- **Review.** JayJay persisted four reviewed hunks over a restart. Editing
  one kept three reviewed and invalidated a stale write. Both notes in the
  file became stale, including one on an untouched hunk. Keep local marks,
  notes and ownership per change and path. Match only unambiguous exact
  patches in context. Let users navigate unreviewed work, split by review
  state and exchange feedback with tools.
- **Terminal.** Offer blocking diff, split and conflict handoffs from jj
  and Git. Explicit accept, cancel, and failure must have different effects.
- **Reading code.** Moved-block jumps, file history, pinned comparisons,
  Go, C/C++, shell, Swift and Java highlighting, rich file previews and
  in-place editing make review easier.
- **Navigation.** Complete revsets from the user's functions, aliases and
  refs, respect the configured log, load older history, make keyboard
  shortcuts discoverable and editable, and expose jj commands.
- **Working with others.** Clone, create a workspace from a PR, surface
  active work across repositories, offer a lightweight remote check and
  make automatic network behavior explicit. Make a first run possible
  with a disposable example.
- **Rewrites.** Sibling splits, parallelize, divergence resolution,
  bookmark and working-copy dragging, tags, formatters and bisect fill
  out the jj workflow.
- **Reach.** JayJay also supports remote workspaces, other forges, Linux,
  Windows beta, browser review, Homebrew, MCP and generated descriptions.
  Test each integration against a disposable project before release.
- **Jiji's strongest demo.** Both apps publish stacked PRs. Show a messy
  change split into a stack, a failed check, recovery, bottom-up landing,
  trunk verification, rebasing and resuming with `jiji watch`. Preserve
  previews, stale-operation checks and recovery while improving latency.

## Repeat the comparison

The [driver](../scripts/compare-review.py) builds the
[paired Rust probe](../scripts/compare-review/probe.rs) with its own
[lockfile](../scripts/compare-review/Cargo.lock). This is optional.
Normal builds and tests have no dependency on JayJay. Use a trusted local
[JayJay checkout at the measured revision](https://github.com/hewigovens/jayjay/tree/b87a76da2cd76a14061fe8ec2e8ba9c7f49a09bf).
The driver builds code from both checkouts in release mode and creates
disposable local repositories. The two sources can be anywhere on disk.

From a full Jiji clone with Git, tar, Python 3 and Rust 1.100, replace
`../jayjay` with the path to the other source tree and choose a new
output filename. Cargo may fetch dependencies on first use. The
measurements work offline.

```sh
python3 scripts/compare-review.py --jayjay ../jayjay --output /tmp/paired.jsonl
python3 scripts/compare-review.py --replay /tmp/paired.jsonl
```

The replay command only needs Python. Both commands print median / p95
tables for complete counts. They check every pair, including the order
of the readers, file and line totals, the commit and first path in both
previews, and the source of a rename. The output records Git revisions.
Local edits affect builds without changing those revisions. Use clean
checkouts for published comparisons.

For a quick check or a shallow clone, append `--runs 2 tiny dense rename`
to **both** commands. Use an even number to balance which reader goes
first. The [reported results](#jiji-and-jayjay-on-the-same-checkout) use
32 pairs and all eight cases with and without an explicit repack.
The historical case, `real`, needs Jiji's Git history.

We used the same probe for two earlier runs at `8552d83a`. The
[original table](#before-the-concurrent-refresh-fix) uses the first.
Fresh-reader medians favored Jiji on the seven larger changes and JayJay
on the smallest in both storage modes each time. For 1,200 paths the
repeat gave 17.63 vs 52.92 ms by default and 8.82 vs 33.34 ms packed. The
[latest results](#reference-results) use a separate run on `7992341f`.

## Running the review benchmark

Run `python3 scripts/bench-review.py --fresh 8 --runs 32` for the backend.
On a Mac with a display session, the following also exercises the window
and checks the reference machine's latency targets.

```sh
python3 scripts/test-review-trace.py
python3 scripts/bench-review.py --fresh 8 --runs 32 --desktop 8 --hz 120 \
  --first-budget 50 --input-budget 50 --frame-budget 8.3 \
  --output /tmp/jiji-review.json --traces /tmp/jiji-review-events
python3 scripts/bench-review.py --no-build --jump --desktop 12 --hz 120 \
  --input-budget 50 --fresh 8 --runs 32 \
  --output /tmp/jiji-jumps.json --traces /tmp/jiji-jump-events
python3 scripts/bench-review.py --no-build --jump --hold-ms 60 --desktop 12 --hz 120 \
  --input-budget 50 --fresh 8 --runs 32 \
  --output /tmp/jiji-held.json --traces /tmp/jiji-held-events
python3 scripts/bench-review.py --no-build --packed --fresh 8 --runs 32 \
  --first-budget 50 --output /tmp/jiji-packed.json
```

To check an existing run on any machine with Python 3, place its report
and traces together. The replay script checks the requested revisions,
loads and frames, rebuilds timing samples and verifies the summaries.
Memory samples come from the raw report. For those it checks the sample
count and arithmetic. For a backend-only report, omit the directory.

```sh
python3 scripts/replay-review.py /tmp/jiji-review.json /tmp/jiji-review-events
python3 scripts/replay-review.py /tmp/jiji-jumps.json /tmp/jiji-jump-events --csv > jumps.csv
python3 scripts/replay-review.py /tmp/jiji-review.json /tmp/jiji-review-events --interactions > inputs.csv
```

For a slow interaction, find its row in `inputs.csv`. The trace name and
`start_us` locate the event in the original recording. `total_us` uses the
same interval as the input budget. The offsets to the marker and matching
draw start share that origin. They can overlap. The marker is installation
(`shown`), completion of Find or wrapping, or the first render at the
resized width. Resizing ends at paint, so its draw fields are blank.

`tick_to_draw_start_us` measures time between the last pump callback and
the start of the matching draw. This includes checking GPUI's diagnostic
snapshot for frame demand and running callbacks. It cannot isolate the
cause of a delay. `draw_us` is the duration recorded around the draw itself.
Blank fields mean that the trace had no applicable event. CI saves these
individual timings alongside the original recordings.

When recording a run, use a new trace directory. Pass case names like `wide beyond stack`
for a subset. The script builds the locked release binaries and runs
offline on disposable repositories with isolated configuration and
application data. Use `--no-build` only when both binaries are current.
The generator disables automatic Git maintenance in its temporary
repository. It checks that all objects are loose by default or packed
with `--packed`. Pass `--jump` to measure a first visit. After adding
the two small descendants, the generator prepares and checks the
requested storage again before the desktop opens it. For the full
reference run, append the first list to the navigation command
and use the same list without `clean` for the packed run. Use the shorter
list for the jump command. Leave out `real` on a shallow checkout.

```text
tiny wide dense beyond single large rename stack media conflict minified repeated unicode history clean real
tiny wide dense beyond single rename minified unicode history real
```

- **Backend.** Times are in milliseconds. Each `fresh` sample opens a
  new backend over the same fixture, with warm OS caches. The last
  backend supplies the repeated warm samples. Each iteration reads
  recorded state and refreshes the working copy before timing the diff.
  `list` includes a preview, provisional during deferred rename detection.
  `first` includes pairing and the explicit large preview when needed.
  `last` is a direct lookup on the reader. `remaining_stats` counts the
  rest of the change. Each iteration verifies the total counts.
  For files above the ordinary preview limit, `background_count` runs
  counts and move detection on a separate reader. `after_count` opens
  the larger preview on that reader and verifies the result against the
  immediate expansion. It reuses exact jj line ranges when available.
- **Desktop.** Each process starts with an empty profile. `first_paint`
  and `first_text_paint` run from process entry to painting the requested
  revision and its first text respectively. Startup can paint outside
  the synthetic frame pump. `first_draw` and `first_content` include
  completion of those frames only when the pump timed them. Check the
  sample counts. `grammar_build` times the first successful compilation of
  each syntax grammar per process. Several languages can compile at once.
  `first_syntax_paint` ends at the first paint of the requested revision
  containing a text fragment with syntax styling before navigation. A
  plain-text file or an oversized unparsed hunk may have no sample.
  Cached returns require a prepared cache hit,
  installation of the selected revision and a matching GPUI window draw.
  `cached_draw` times just that draw. `cached_input` includes dispatch,
  installation and waiting for the synthetic frame pump. Each of the
  two `burst_last` samples starts at the final arrow of a sequence paced
  at 25 ms. The explicit large preview has a separate `expand_input`
  measurement. Its ordinary cached view contains a size warning.
- **First visits.** The jump commands put two newer changes on top of
  the measured diff, then click its graph row. The trace must show the
  starting revision, a single fresh read starting on or after press,
  selection on release, installation and a draw with text for the
  requested revision. A provisional path list alone cannot satisfy this
  check. A local read during the press can finish before the release.
  Pre-existing hits fail the check. `jump_total` measures press through
  draw and `jump_input` measures release through draw. `jump_hold` is
  their difference. By default there is no artificial pause and the
  input budget covers the entire click. With `--hold-ms 60` the budget
  starts at release and both intervals are reported. Older reports
  have just the release event and require the read to follow it.
  `jump_install` ends at installation, which can still be provisional.
  `jump_syntax` starts at release and ends at the first matching
  paint with syntax styling when available. It excludes the rest of the
  draw and can fall before or after `jump_input`.
- **Other fixtures.** `minified` changes one token on a 256 KiB JavaScript
  line. `history` adds 1,500 Git commits and uses `revsets.log = "all()"`
  to check the first 1,000 rows and loading the rest. Add `real` to the
  case names to replay the original 37-file Jiji edit from a full clone.
  It needs both Git revisions in the baseline table. We check jj's
  +3,334/−1,377 on every pass. Git aligns repeated lines differently
  on these files and reports +3,320/−1,363.
- **Interactions.** Scrolling must advance the viewport. Resize ends
  when the diff paints at the requested window width. Typing waits for
  a draw after searching the loaded text for the entire word `VALUE`.
  The exception is `repeated`, a generated line with 4,194,341 copies of
  `a`. It explicitly expands the file, searches for `A`, requires the
  full count and checks that Shift-Enter reaches the last match and
  triggers another draw. Both this case and `unicode` (299,000 bytes of
  mixed ASCII, CJK and emoji before the search term) toggle wrapping
  before resize. `wrap_layout` and `resize_layout` time line breaking.
  `wrap_draw` and `wrap_input` include the matching draw. Background
  search can continue. `peak_MiB` is the macOS process high-water mark
  reported by `time -l`.
- **Frame clock.** `--hz` requests offscreen draws at a target rate.
  With the default `--clock periodic` a separate thread wakes the UI on
  the next deadline after each frame. Missed ticks are skipped. Use
  `--clock timer` to repeat earlier experiments with the GPUI executor
  timer. `tick_interval` records the actual spacing between callbacks,
  including idle callbacks. `tick_without_draw` includes only intervals
  with no window draw from the pump. `tick_late` measures how far past
  its scheduled deadline each callback reached the main thread. Every
  delay remains in the input timings. Older runs lack these three metrics.
- **Interpretation.** The numbers exclude physical input, composition
  and scanout. The p95 is nearest
  rank, so it is the slowest sample for groups of fewer than 20. CI
  checks correctness and the 50 ms warm backend budget, and uploads the
  traces. The other budgets are opt-in for comparable hardware.
  `--frame-budget` checks cached and scrolling draws. `--input-budget`
  checks each interaction separately, including expansion, wrapping,
  resizing and Find. Neither covers process startup.
  Headless timing requires both `JIJI_HEADLESS=1` and `JIJI_TIMINGS=1`.

The longer media test uses the installed jj, a headless release build
and a temporary linear history. Each revision changes a 1,536 × 1,024 PNG
and a Rust file. The test requires the expected graph selection, both
decoded sides and text in the same paint. It records each key through
that paint, and the process high-water mark on macOS. The optional
`--max-mib` budget applies to the highest process peak.

```sh
python3 scripts/test-media.py --runs 3 --output /tmp/jiji-media.json \
  --traces /tmp/jiji-media-events
python3 scripts/test-media.py --replay /tmp/jiji-media.json --traces /tmp/jiji-media-events
```

## Reference results

**Storage correction.** In runs before `46b5d171`, “loose” meant the
generator did not explicitly repack. Git could still pack the base
during setup. Recreating the 1,200-path case produced 1,230 objects in
packs and 1,227 loose. The history importer also packed its ancestors.
Those comparisons used the same checkout for both readers. See
[Jiji before and after](#jiji-before-and-after) for a new comparison
that verifies both storage modes.

### Jiji before and after

**How long until a reviewer has the totals?** Jiji `69a27d340` built
the entire diff first. We timed that call and counted added and removed
hunk lines the way its toolbar did. Jiji `7992341f` resolves renames
and counts every file independently of the visible hunks. JayJay
`b87a76da` uses its `diff_stats` call. These times include opening the
repository and exclude GUI work. Both Jiji builds report version 0.8.1.

**Median / p95 in milliseconds** with a fresh reader and warm OS cache.
Speedup is the ratio of Jiji's old median to its new median using
unrounded times. A dash marks a workload the original reader could not finish.
Both Jiji versions agree on all five complete cases. On the 37-file
change both give +3,334/−1,377. JayJay gives +3,322/−1,365 using a
different line alignment.

| Loose objects | Jiji before | Jiji now | Speedup | JayJay |
| --- | ---: | ---: | ---: | ---: |
| Small | 1.045 / 1.299 | 0.901 / 1.162 | 1.16× | 0.913 / 1.138 |
| 500 × 500 | 90.552 / 92.486 | 15.452 / 16.077 | 5.86× | 48.658 / 51.364 |
| 500 × 150 | 47.505 / 49.043 partial | 15.230 / 16.018 | — | 40.539 / 42.504 |
| 1,200 paths | 64.638 / 66.153 partial | 28.676 / 30.340 | — | 78.700 / 82.474 |
| 6,000 lines | 3.369 / 3.768 | 1.970 / 2.298 | 1.71× | 7.379 / 7.717 |
| 1.76 MB | 2.388 / 2.670 skipped | 2.419 / 2.679 | — | 3.501 / 3.742 |
| 200 renames | 92.964 / 95.341 | 11.769 / 12.273 | 7.90× | 91.104 / 93.303 |
| 37 real files | 24.833 / 26.049 | 11.349 / 12.012 | 2.19× | 15.840 / 16.542 |

<details>
<summary>Same comparison with packed objects</summary>

| Packed objects | Jiji before | Jiji now | Speedup | JayJay |
| --- | ---: | ---: | ---: | ---: |
| Small | 0.766 / 0.958 | 0.733 / 0.867 | 1.05× | 0.642 / 0.726 |
| 500 × 500 | 78.595 / 82.789 | 8.102 / 8.466 | 9.70× | 36.641 / 38.342 |
| 500 × 150 | 29.213 / 29.746 partial | 7.588 / 7.936 | — | 22.213 / 22.753 |
| 1,200 paths | 22.878 / 23.904 partial | 7.648 / 8.065 | — | 29.352 / 30.002 |
| 6,000 lines | 3.079 / 3.335 | 1.743 / 1.975 | 1.77× | 7.018 / 7.263 |
| 1.76 MB | 2.075 / 2.293 skipped | 2.217 / 2.583 | — | 3.153 / 3.381 |
| 200 renames | 71.034 / 72.382 | 5.319 / 5.694 | 13.36× | 69.183 / 70.589 |
| 37 real files | 20.841 / 22.421 | 7.876 / 8.439 | 2.65× | 11.891 / 12.412 |

</details>

The old build counted 2,500 of 3,500 replacements on the dense change,
stopped at 1,000 of 1,200 paths and returned a size warning for the
1.76 MB file. We also ran a **separate control** with only three old
limits raised to 50,000 rendered lines, 2,000 paths and 2 MiB per side.
Both readers then returned complete counts.

| Change | Old Jiji with higher limits, loose | Jiji now, loose | Speedup |
| --- | ---: | ---: | ---: |
| 500 × 150 | 55.94 ms | 14.96 ms | 3.74× |
| 1,200 paths | 75.68 ms | 28.63 ms | 2.64× |
| 1.76 MB | 10.94 ms | 2.49 ms | 4.39× |

Each cell pools two runs of 36 measurements after warm-up. One optimized
executable linked all three readers against jj-lib 0.48. All three read
the same temporary checkout with the revision already known. Both Jiji
builds also received the operation ID. We used each of the six reader
orders six times per run. For the second run we generated new repositories
and reversed the fixture order. We checked every result against expected
file and line totals, including the old omissions. The control alternated
the two Jiji builds. In both storage modes current Jiji was faster in
all 72 trials on the 500 × 500 change, 200 renames, 6,000-line file and
37-file change. The [generator](../crates/jiji-core/examples/review_bench.rs)
at `46b5d171` verified the storage before each series.

The [original audit](#where-the-time-went) used Git fast-import for
the synthetic base revisions and stopped at the whole diff, before
summing lines. Recreating the 500-file base that way put all 513
base objects in a pack. The verified loose test kept all 1,029 objects
loose, including the edits. Compare timings within each run.

### Desktop before and after

The same Jiji revisions ran in alternating order on shared disposable
checkouts, with a new offline profile for each process. We added the
same timing markers, scripted input and synthetic 120 Hz frame clock
to the old build. Both used the original desktop benchmark's default
storage. The desktop can show a file before the full change counts
are ready.

We timed 12 first visits per fixture. Each required a fresh read
initiated by the click and a completed draw with the requested text.
A provisional file list could not satisfy the check. On the original
build 77 of 120 visits took over 50 ms. On the new build all 120
finished within 50 ms in this run. The [separate reference run](#desktop-reference-run)
had one such miss. Per-case p95 for 12 visits is the maximum.

A **cached return** starts on the up arrow and ends after the draw of
the selected change. Both builds had to hit the prepared cache. Each
fixture ran in eight processes with six returns per process. The test
ended after navigation, before newer features such as expanding a
large file. The two oversized fixtures show a warning on a cached return.

On the 37-file change, the median from keypress to installing the cached
change fell from **26.63 to 3.78 ms**. The draw itself took 5.40 ms
before and 5.49 ms after. On the 500 × 500 change the draw also became
faster, from 24.57 to 4.36 ms.

The tiny edit was a tie on cached returns. The two size warnings
took about 1 ms longer to return to in the new build. Media took
0.32 ms longer, with each build winning four of eight session pairs.
The new build had a lower median in every paired session on the
500-file changes, 1,200 paths, renames and the 37-file change.

**Median / p95 milliseconds.** The last row pools all 120 first visits
across ten cases and all 672 cached returns across fourteen cases. A
dash means that the fixture had no click measurement.

| Change | First, before | First, now | Cached, before | Cached, now |
| --- | ---: | ---: | ---: | ---: |
| Small | 24.65 / 32.37 | 17.93 / 23.64 | 9.19 / 14.99 | 9.18 / 13.89 |
| 500 × 500 | 138.91 / 169.36 | 13.03 / 26.63 | 48.96 / 58.82 | 10.72 / 16.47 |
| 500 × 150 | 130.36 / 138.55 | 27.55 / 34.46 | 29.91 / 50.10 | 7.94 / 11.93 |
| 1,200 paths | 138.90 / 144.47 | 21.25 / 33.39 | 60.42 / 63.24 | 9.31 / 13.03 |
| 6,000 lines | 31.00 / 34.14 | 27.18 / 32.41 | 11.83 / 17.28 | 9.98 / 18.11 |
| 1.76 MB | — | — | 7.48 / 11.92 | 8.53 / 13.20 |
| 200 renames | 150.45 / 159.36 | 37.44 / 44.32 | 38.51 / 46.82 | 10.20 / 15.66 |
| 37 real files | 54.20 / 85.38 | 16.48 / 42.11 | 33.16 / 40.06 | 11.17 / 17.30 |
| Media | — | — | 10.14 / 13.01 | 10.46 / 14.44 |
| Conflict | — | — | 9.26 / 13.01 | 8.72 / 15.18 |
| Minified | 51.37 / 59.72 | 17.02 / 26.14 | 18.90 / 25.76 | 7.52 / 12.65 |
| 4 MiB repeat | — | — | 5.88 / 12.57 | 6.84 / 13.86 |
| Unicode | 95.53 / 116.71 | 26.05 / 39.11 | 81.37 / 97.00 | 8.31 / 13.62 |
| 1,500 commits | 23.91 / 34.58 | 19.78 / 22.14 | 12.01 / 15.78 | 11.04 / 15.26 |
| All sampled cases | 71.28 / 152.56 | 21.56 / 39.09 | 14.72 / 74.12 | 9.32 / 15.26 |

Of the 672 cached returns, 120 took more than 50 ms in the old build
and none in the new build. Excluding the two partial counts and both
size warnings, cached returns went from 14.66 / 81.16 ms to
9.72 / 15.66 ms. Excluding the two partial counts from first visits,
the remaining 96 went from 53.02 / 155.86 ms to 20.05 / 39.22 ms.

Across 96 process starts per build, time from program entry to first
text paint went from 174.35 / 257.91 ms to 126.33 / 146.41 ms. These
were the navigation sessions above, excluding the two size warnings.

### Desktop reference run

Build `7992341f` on the M4 Pro described [above](#where-the-time-went).
The release build had headless test support. The 1,280-point window used
2× scale and a synthetic 120 Hz clock. The three desktop runs used
fresh profiles and default Git storage. There were 120 navigation processes,
120 first visits with no added pause and 120 with a requested 60 ms hold.
All 360 traces passed replay.

**Milliseconds.** The first visit ends when the requested change has
text in a completed draw. It can still be waiting for syntax colors.
The held-click test reports both the whole interaction and the time
after release. The other input timings include scheduling and drawing,
except resize, which ends at paint. These are application timings.
Physical input, composition and scanout are outside the test.

| Interaction | Samples | Median / p95 | Max | Target | Over |
| --- | ---: | ---: | ---: | ---: | ---: |
| Press to draw | 120 | 22.84 / 42.58 | 50.95 | 50 | 1 |
| Hold duration | 120 | 63.04 / 65.58 | 73.91 | — | — |
| Held, press to draw | 120 | 77.61 / 89.38 | 95.62 | — | — |
| Held, release to draw | 120 | 13.81 / 27.09 | 30.65 | 50 | 0 |
| Cached switch | 672 | 9.00 / 16.51 | 78.00 | 50 | 2 |
| Cached draw | 672 | 2.13 / 6.30 | 8.78 | 8.3 | 4 |
| Scroll to draw | 112 | 9.38 / 18.15 | 35.24 | 50 | 0 |
| Scroll draw | 112 | 2.51 / 6.52 | 8.12 | 8.3 | 0 |
| Last arrow to draw | 16 | 7.71 / 20.04 | 20.04 | 50 | 0 |
| Expand | 16 | 21.01 / 34.92 | 34.92 | 50 | 0 |
| Toggle wrap | 16 | 11.75 / 24.36 | 24.36 | 50 | 0 |
| Resize to paint | 112 | 8.70 / 17.78 | 64.81 | 50 | 1 |
| Find | 112 | 14.33 / 39.90 | 51.63 | 50 | 1 |

“Over” counts individual misses. The checks apply to each case's p95.
All pooled p95s were within target. Four individual cases missed.

| p95 check | First run, ms | One repeat, ms | Target, ms |
| --- | ---: | ---: | ---: |
| Small change, Find | 51.63 | 21.78 | 50 |
| 500 × 150, resize | 64.81 | 14.31 | 50 |
| 37 real files, cached draw | 8.46 | 7.52 | 8.3 |
| 200 renames, first visit | 50.95 | 48.42 | 50 |

The separate repeat covered every case with an individual miss and a
stack with slow startup. We used the same release binary and settings
for 40 navigation sessions (`tiny wide dense real stack`) and 12 first
visits (`rename`). All 52 traces passed replay and every timed input
and cached or scrolling draw met its target. The repeat leaves the
original results above unchanged.

For the slowest cached return, find `1504137,up` in
`pnav5_events/dense-1.csv`. The app installed the requested revision in
6.84 ms. The draw began at 74.17 ms, including 63.75 ms between the
pump callback and draw start. The draw itself took 3.82 ms. In the
slowest resize, the first render at the requested width started at
61.38 ms. On the small change, Find completed the query at 20.90 ms
and the matching draw began at 50.75 ms. The new
[`--interactions` output](#running-the-review-benchmark) exposes these
intervals. The traces alone cannot identify the cause of the waits.

The 80,534 intervals between pump callbacks measured 8.34 / 13.48 ms.
The longest was 104.18 ms. Even an interval without a draw reached 103.11 ms.
These figures include idle callbacks. Draw times do not establish
sustained 120 Hz presentation.

Of 120 first visits without an added pause, 119 met 50 ms.
On the slowest one, the worker indexed 400 provisional paths in
2.06 ms from press. The first frame had no hunks. The first draw
showing text after pairing the 200 renames ended at 50.95 ms. This includes
2.38 ms between press and release. Syntax styling appeared in 84 visits
at 38.74 / 52.89 ms from release. All 120 had to show text.

Across 104 startups the first text paint from process entry took
149.58 / 392.31 ms, with a maximum of 505.46 ms. On that
slowest startup (`dense-3.csv`), opening the repository took 13.47 ms
starting at 205.08 ms. The first diff was ready at 220.55 ms. The GPUI
window callback began at 455.02 ms. On the repeat the dense change's
startup p95 went from 505.46 to 159.89 ms and the stack's from 483.07
to 147.56 ms. Each of these groups had only eight samples.
The [previous run](#before-the-concurrent-refresh-fix) had a lower startup
p95 of 155.56 ms. The runs used different processes at different times.
They do not isolate the effect of the concurrency fix.

A separate [image test](#running-the-review-benchmark) visited 48 revisions
in one process with a 350 ms step. Time from input until both image sides
and the text painted was 24.39 / 34.48 ms. Peak resident memory was 162.0 MiB.

<details>
<summary>Median / p95 by interaction and fixture</summary>

The first-click column starts at press. The held column starts at
release. The last two columns measure only the matching draw. A dash
means the fixture had no such measurement. The p95 of 12 independent
first visits is the slowest sample.

| Change | First click | Held, from release | Cached input | Cached draw | Scroll draw |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small | 19.76 / 26.04 | 14.63 / 21.74 | 9.54 / 18.09 | 2.45 / 4.00 | — |
| 500 × 500 | 15.72 / 34.08 | 15.40 / 24.26 | 10.65 / 21.47 | 1.43 / 4.97 | 1.33 / 5.84 |
| 500 × 150 | 13.02 / 39.00 | 15.10 / 21.51 | 11.14 / 28.51 | 1.40 / 5.83 | 2.37 / 4.33 |
| 1,200 paths | 25.98 / 38.35 | 14.13 / 18.45 | 10.49 / 15.37 | 3.54 / 6.25 | 2.95 / 5.69 |
| 6,000 lines | 24.52 / 33.70 | 13.72 / 16.06 | 8.79 / 16.91 | 2.55 / 4.27 | 2.80 / 4.94 |
| 1.76 MB | — | — | 8.44 / 14.21 | 2.17 / 3.37 | — |
| 200 renames | 36.00 / 50.95 | 10.29 / 18.67 | 10.34 / 15.55 | 1.64 / 5.57 | 2.79 / 5.37 |
| 37 real files | 35.91 / 43.56 | 21.61 / 30.13 | 13.01 / 17.44 | 5.86 / 8.46 | 5.64 / 8.12 |
| Media | — | — | 5.37 / 12.63 | 1.01 / 2.67 | 1.07 / 2.54 |
| Conflict | — | — | 7.71 / 12.04 | 0.91 / 4.42 | — |
| Minified | 23.24 / 32.35 | 4.64 / 12.74 | 7.63 / 10.89 | 0.62 / 3.33 | — |
| 4 MiB repeat | — | — | 8.75 / 13.87 | 3.13 / 4.60 | — |
| Unicode | 30.92 / 39.50 | 26.71 / 30.65 | 7.25 / 14.76 | 2.29 / 3.47 | — |
| 1,500 commits | 21.05 / 25.73 | 9.15 / 12.77 | 12.56 / 16.82 | 5.21 / 7.43 | — |

</details>

<details>
<summary>Opening a change, startup and memory</summary>

The first three columns measure the backend from the graph to the
first hunk after pairing or explicit expansion. Each storage mode
used eight fresh readers and 32 repeats. Startup measures desktop
process entry to first text paint, excluding cases awaiting explicit
expansion. The final column is the highest resident memory recorded across eight navigation
processes per fixture, in MiB.

| Change | New, default | New, packed | Repeat, default | Startup to text | Peak MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small | 0.36 / 0.71 | 0.07 / 0.15 | 0.02 / 0.05 | 178.21 / 426.82 | 122.2 |
| 500 × 500 | 1.19 / 1.28 | 0.52 / 0.57 | 0.24 / 0.27 | 189.99 / 392.31 | 188.2 |
| 500 × 150 | 1.23 / 1.36 | 0.51 / 0.57 | 0.26 / 0.29 | 198.31 / 505.46 | 170.5 |
| 1,200 paths | 1.66 / 1.77 | 1.01 / 1.09 | 0.56 / 0.63 | 195.43 / 231.73 | 144.3 |
| 6,000 lines | 2.74 / 4.31 | 2.06 / 2.29 | 2.24 / 2.36 | 149.11 / 181.92 | 128.1 |
| 1.76 MB | 5.23 / 7.11 | 4.37 / 4.53 | 4.90 / 5.05 | — | 131.5 |
| 200 renames | 7.15 / 9.22 | 3.00 / 3.41 | 0.33 / 0.38 | 188.46 / 233.52 | 146.1 |
| 37 real files | 8.71 / 9.42 | 3.04 / 3.22 | 0.06 / 0.08 | 142.53 / 149.57 | 174.2 |
| Media | 0.96 / 1.23 | 0.19 / 0.29 | 0.31 / 0.34 | 132.69 / 148.16 | 123.4 |
| Conflict | 0.24 / 0.30 | 0.06 / 0.12 | 0.22 / 0.28 | 131.37 / 139.95 | 121.4 |
| Minified | 2.62 / 2.69 | 2.32 / 2.72 | 2.45 / 2.58 | 131.13 / 220.98 | 118.8 |
| 4 MiB repeat | 5.15 / 5.21 | 4.47 / 4.61 | 2.90 / 3.01 | — | 133.5 |
| Unicode | 0.60 / 0.76 | 0.38 / 0.44 | 0.01 / 0.01 | 137.11 / 149.60 | 123.5 |
| 1,500 commits | 0.35 / 0.41 | 0.09 / 0.12 | 0.03 / 0.04 | 136.73 / 145.67 | 124.9 |

Reading recorded state on a clean 30,000-file checkout took
1.74 / 2.08 ms with default storage. Refresh took 34.98 / 36.95 ms.
Loading more history on the 1,500-commit fixture took 8.05 / 8.44 ms
by default and 7.49 / 7.65 ms packed. With 200 renames a fresh reader
produced the provisional list in 0.56 / 0.68 ms by default. The first
resolved file took 7.15 / 9.22 ms from the same start.

</details>


### Jiji and JayJay on the same checkout

This earlier two-reader comparison used the original generator.
“Default” can include packed objects. See the [storage correction](#reference-results)
and the [new three-reader run](#jiji-before-and-after).

Jiji had lower median and p95 times for **complete change counts** on
the seven larger fixtures in both storage modes. On the smallest edit,
JayJay was 0.10 ms faster with packed objects. The difference with
default storage was only 0.004 ms in Jiji's favor and the order reversed in the
[two earlier runs](#before-the-concurrent-refresh-fix). Treat that
result as a tie.

These are **median / p95 milliseconds** for a new backend, including
opening the repository. The clock stops once the file count, additions
and deletions are available. Both sides receive the working-copy change
ID. Jiji also receives the graph's operation ID. Setup and lookup of
those IDs happen before timing. The OS cache is warm.

| Change | Jiji default | JayJay default | Jiji packed | JayJay packed |
| --- | ---: | ---: | ---: | ---: |
| Small | 0.965 / 1.521 | 0.969 / 1.513 | 0.730 / 0.892 | 0.629 / 0.688 |
| 500 × 500 | 15.481 / 16.057 | 47.569 / 50.255 | 7.569 / 7.889 | 36.092 / 36.601 |
| 500 × 150 | 14.834 / 15.438 | 39.468 / 40.630 | 7.587 / 7.916 | 22.857 / 23.449 |
| 1,200 paths | 18.392 / 25.957 | 51.752 / 55.842 | 10.187 / 12.497 | 34.761 / 35.633 |
| 6,000 lines | 2.123 / 2.564 | 7.643 / 7.997 | 2.162 / 2.554 | 7.641 / 8.232 |
| 1.76 MB | 2.710 / 2.984 | 3.693 / 3.902 | 2.646 / 2.889 | 3.505 / 3.740 |
| 200 renames | 11.427 / 11.945 | 90.390 / 94.371 | 5.731 / 6.004 | 72.611 / 73.472 |
| 37 real files | 11.097 / 11.568 | 15.470 / 15.666 | 8.374 / 8.838 | 12.467 / 12.958 |

A single optimized Rust probe linked Jiji `7992341f` and JayJay
`b87a76da` against the same jj-lib 0.48. The generator was
[`review_bench`](../crates/jiji-core/examples/review_bench.rs). For
each storage mode, both libraries read the same temporary checkout.
We alternated which library went first over 32 timed pairs after a
warm-up. The Jiji probe used `diff_session`, `resolve_renames`, `stats`
and a sum over all returned files. JayJay's `diff_stats` does the sum
internally. File counts agreed everywhere. Seven fixtures matched on
both line totals. On the historical edit Jiji and `jj diff --stat` gave
+3,334/−1,377, JayJay gave +3,322/−1,365 and Git gave +3,320/−1,363.
Different line matching can produce different totals for the same edit.

Reusing a reader for the same change strongly favors caching. On 1,200
paths with default storage, a repeat took 0.750 / 0.804 ms in Jiji and
48.580 / 50.014 ms in JayJay. The apps can also keep state above these
library calls. Neither result measures switching revisions in a GUI.

We recorded a separate preview series. For every pair the commit,
first path, rename source and final file count had to agree. Both sides
had to produce changed text. The clocks cover different work. Jiji
builds hunk data and schedules syntax separately. JayJay's probe also
computed styled lines and moves. Comparing either preview to the other's
first visible frame would be misleading.

### What changed after measuring the two readers

A fresh count of the 1.76 MB sparse edit previously took Jiji 7.31 ms
and JayJay 3.64 ms with loose objects. `270951af` avoids building two
full line indexes when bytes are identical or a single changed line
has no possible counterpart elsewhere. The same code supplies the
preview, counts and split verifier. Repeated candidates and comparisons
that ignore whitespace go through jj. The tests compare byte ranges
against jj for every fast path accepted among 16,129 short input pairs.
They also cover long repeated context and missing newlines.

The graph used to open an immutable repository and discard it before the
first diff. `3c4e96d3` passed that repository to the diff reader for a
matching workspace and operation. A refresh or write still reads current
state. An unchanged refresh replaced the warm reader, slowing repeated
reads of the dense change from 0.23 to 0.92 ms. `8552d83a` preserves that
reader. The regression test checks that reopening and refreshing an
unchanged checkout retain the same handle.

A separate experiment alternated four runs per build with 16 fresh
readers and eight repeats each, using resolved paths. **Median / p95
milliseconds.** The first two columns start after graph load and refresh.
The last two sum recorded graph, refresh and first diff within each sample,
then compute percentiles. All four median totals improved. On the real
fixture the combined p95 rose from 11.29 to 11.43 ms.

| Change | First, `270951af` | First, `8552d83a` | Combined, `270951af` | Combined, `8552d83a` |
| --- | ---: | ---: | ---: | ---: |
| Small | 1.06 / 1.52 | 0.34 / 0.48 | 3.91 / 5.84 | 3.48 / 5.01 |
| 500 × 150 | 1.95 / 2.10 | 1.15 / 1.29 | 5.82 / 6.28 | 5.16 / 5.93 |
| 200 renames | 7.29 / 8.74 | 6.46 / 7.82 | 10.94 / 12.31 | 9.85 / 11.24 |
| 37 real files | 6.74 / 7.12 | 6.00 / 6.79 | 10.67 / 11.29 | 10.08 / 11.43 |

Repeated first diffs of the dense change took 0.23 / 0.25 ms in both
builds. Including the graph and refresh they took 3.56 / 3.98 ms before
and 3.68 / 4.43 ms after. These repeated measurements also include the
effects of disk caches and contention.

An earlier prototype missed the cache when the macOS temporary directory
was reached through `/var` and jj returned a resolved path. The final
lookup resolves aliases outside the lock and checks the operation ID.
With the alias, the small first diff went from 1.09 to 0.33 ms median.
A test changes a symlink's destination between reads and verifies that
the old workspace can no longer be read through that alias.


## Measurement history

<details>
<summary>Earlier builds, rejected experiments and memory profiles</summary>

### Before the concurrent refresh fix

Build `8552d83a` on the M4 Pro described [above](#where-the-time-went).
The release build had headless test support. The 1,280-point window used
2× scale and a synthetic 120 Hz clock. The three desktop runs used
fresh profiles and default Git storage. There were 120 navigation processes,
120 first visits with no added pause and 120 with a requested 60 ms hold.
All 360 traces passed replay.

**Milliseconds.** The first visit ends when the requested change has
text in a completed draw. It can still be waiting for syntax colors.
The held-click test reports both the whole interaction and the time
after release. The other input timings include scheduling and drawing,
except resize, which ends at paint. These are application timings.
Physical input, composition and scanout are outside the test.

| Interaction | Samples | Median / p95 | Max | Target | Over |
| --- | ---: | ---: | ---: | ---: | ---: |
| Press to draw | 120 | 29.43 / 41.96 | 47.96 | 50 | 0 |
| Hold duration | 120 | 62.93 / 65.25 | 68.16 | — | — |
| Held, press to draw | 120 | 79.01 / 92.19 | 96.51 | — | — |
| Held, release to draw | 120 | 15.99 / 29.07 | 31.67 | 50 | 0 |
| Cached switch | 672 | 10.12 / 15.67 | 20.11 | 50 | 0 |
| Cached draw | 672 | 3.77 / 6.29 | 8.71 | 8.3 | 3 |
| Scroll to draw | 112 | 10.37 / 14.67 | 17.64 | 50 | 0 |
| Scroll draw | 112 | 5.03 / 6.48 | 8.10 | 8.3 | 0 |
| Last arrow to draw | 16 | 10.31 / 16.76 | 16.76 | 50 | 0 |
| Expand | 16 | 28.15 / 37.12 | 37.12 | 50 | 0 |
| Toggle wrap | 16 | 12.23 / 19.68 | 19.68 | 50 | 0 |
| Resize to paint | 112 | 9.52 / 13.80 | 18.89 | 50 | 0 |
| Find | 112 | 17.59 / 30.56 | 40.87 | 50 | 0 |

“Over” counts individual samples slower than the target. The regression
check uses each case's p95. Three cached draws exceeded 8.3 ms, one with
1,500 commits and two on the historical change. No scrolling draw
exceeded the target. The largest p95s for these two stages were 7.80
and 8.10 ms respectively. Callbacks arrived 8.32 / 10.00 ms apart,
including idle ticks. The longest interval was 64.89 ms. A draw under
8.3 ms alone cannot establish sustained 120 Hz presentation.

With no added pause, all 120 first visits met 50 ms. The slowest
was an edited rename at 47.96 ms. Syntax paint occurred in 84 visits,
taking 41.30 / 54.36 ms from release. The other visits have no syntax
sample. They still had to show text from the requested revision. Across
104 startup samples the first text paint from process entry took
123.74 / 155.56 ms.

For comparison, the earlier `9dabfaf3` run took 30.11 / 40.77 ms
from press to draw and 16.42 / 30.65 ms from release after a requested
60 ms hold. The new build improved the first-click median and had a
higher p95. These are separate runs. The [alternating reader tests](#what-changed-after-measuring-the-two-readers)
isolate changes to the backend.

<details>
<summary>Median / p95 by interaction and fixture</summary>

The first-click column starts at press. The held column starts at
release. The last two columns measure only the matching draw. A dash
means the fixture had no such measurement. The p95 of 12 independent
first visits is the slowest sample.

| Change | First click | Held, from release | Cached input | Cached draw | Scroll draw |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small | 19.09 / 21.71 | 16.00 / 20.30 | 9.52 / 14.25 | 3.64 / 4.87 | — |
| 500 × 500 | 28.53 / 35.75 | 16.14 / 18.36 | 10.92 / 14.64 | 4.89 / 6.09 | 5.30 / 5.82 |
| 500 × 150 | 28.73 / 36.06 | 15.16 / 20.87 | 11.22 / 16.74 | 4.64 / 6.70 | 5.54 / 7.21 |
| 1,200 paths | 31.47 / 42.34 | 16.09 / 18.87 | 11.28 / 13.74 | 4.73 / 5.85 | 5.12 / 5.72 |
| 6,000 lines | 31.44 / 36.27 | 10.68 / 15.95 | 9.64 / 12.86 | 4.06 / 4.90 | 4.72 / 5.44 |
| 1.76 MB | — | — | 8.63 / 12.95 | 2.62 / 3.71 | — |
| 200 renames | 41.79 / 47.96 | 15.67 / 17.94 | 12.31 / 17.63 | 5.09 / 6.42 | 5.57 / 6.48 |
| 37 real files | 36.17 / 41.57 | 26.25 / 31.67 | 10.68 / 17.00 | 5.29 / 7.80 | 5.43 / 8.10 |
| Media | — | — | 10.45 / 16.33 | 4.59 / 5.63 | 4.75 / 5.56 |
| Conflict | — | — | 9.77 / 13.82 | 4.11 / 5.23 | — |
| Minified | 21.05 / 25.48 | 12.37 / 14.83 | 8.32 / 11.84 | 2.15 / 3.99 | — |
| 4 MiB repeat | — | — | 8.83 / 13.62 | 3.15 / 4.95 | — |
| Unicode | 35.01 / 40.73 | 25.38 / 30.75 | 8.47 / 13.50 | 2.04 / 3.40 | — |
| 1,500 commits | 21.00 / 25.53 | 17.30 / 21.24 | 12.36 / 19.64 | 5.27 / 7.43 | — |

</details>

<details>
<summary>Opening a change, startup and memory</summary>

The first three columns measure the backend from the graph to the
first hunk after pairing or explicit expansion. Each storage mode
used eight fresh readers and 32 repeats. Startup measures desktop
process entry to first text paint, excluding cases awaiting explicit
expansion. The final column is the highest resident memory recorded across eight navigation
processes per fixture, in MiB.

| Change | New, default | New, packed | Repeat, default | Startup to text | Peak MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small | 0.35 / 0.55 | 0.07 / 0.13 | 0.01 / 0.03 | 117.52 / 143.21 | 122.4 |
| 500 × 500 | 1.07 / 1.12 | 0.56 / 0.63 | 0.21 / 0.23 | 124.30 / 132.00 | 187.1 |
| 500 × 150 | 0.98 / 1.26 | 0.54 / 0.58 | 0.20 / 0.24 | 115.48 / 126.46 | 170.7 |
| 1,200 paths | 1.41 / 1.70 | 1.10 / 1.14 | 0.49 / 0.60 | 121.77 / 137.84 | 144.0 |
| 6,000 lines | 2.56 / 3.50 | 2.14 / 2.50 | 2.09 / 2.34 | 119.48 / 130.97 | 128.1 |
| 1.76 MB | 4.82 / 6.37 | 4.73 / 5.13 | 4.43 / 4.69 | — | 131.9 |
| 200 renames | 6.78 / 8.43 | 3.04 / 3.88 | 0.28 / 0.31 | 133.09 / 164.07 | 147.9 |
| 37 real files | 6.38 / 8.43 | 3.23 / 3.42 | 0.07 / 0.09 | 136.82 / 155.56 | 174.9 |
| Media | 1.11 / 1.75 | 0.18 / 0.31 | 0.28 / 0.31 | 114.56 / 122.37 | 123.0 |
| Conflict | 0.24 / 0.36 | 0.05 / 0.12 | 0.17 / 0.20 | 119.75 / 124.49 | 121.3 |
| Minified | 2.46 / 3.46 | 2.53 / 2.82 | 2.25 / 2.54 | 130.80 / 156.65 | 119.7 |
| 4 MiB repeat | 5.11 / 6.08 | 4.83 / 4.86 | 2.68 / 2.86 | — | 132.9 |
| Unicode | 0.73 / 1.12 | 0.40 / 0.46 | 0.01 / 0.01 | 143.07 / 164.41 | 124.2 |
| 1,500 commits | 0.35 / 0.64 | 0.08 / 0.13 | 0.03 / 0.04 | 133.36 / 175.26 | 127.2 |

Reading the recorded state of the clean 30,000-file checkout took
1.17 / 1.41 ms with default storage. Refresh took 30.75 / 31.68 ms.
The packed equivalents were 1.52 / 1.70 and 32.44 / 33.19 ms. Loading
the longer graph with 1,500 commits took 7.96 / 8.27 ms on the default
fixture. For 200 renames a fresh reader produced the provisional list
in 0.52 / 0.63 ms. The first resolved file took 6.78 / 8.43 ms from
the same start.

</details>


**First paired run on this build**

On this M4 Pro, Jiji was faster at **counting a complete change**
on the seven larger fixtures, including the edited renames. JayJay
finished the smallest one sooner in both Git storage modes. The
median difference on that case was 0.02 ms loose and 0.11 ms packed.

These are **median / p95 milliseconds** for a new backend, including
opening the repository. The clock stops once the file count, additions
and deletions are available. Both sides receive the working-copy change
ID. Jiji also receives the graph's operation ID. Setup and lookup of
those IDs happen before timing. The OS cache is warm.

| Change | Jiji default | JayJay default | Jiji packed | JayJay packed |
| --- | ---: | ---: | ---: | ---: |
| Small | 0.976 / 1.191 | 0.960 / 1.147 | 0.757 / 0.787 | 0.649 / 0.685 |
| 500 × 500 | 15.454 / 20.974 | 49.961 / 52.014 | 7.780 / 8.134 | 36.942 / 37.481 |
| 500 × 150 | 15.295 / 15.984 | 41.340 / 42.163 | 7.331 / 7.719 | 22.320 / 22.892 |
| 1,200 paths | 16.908 / 17.246 | 51.061 / 52.869 | 9.236 / 10.007 | 33.715 / 34.584 |
| 6,000 lines | 1.953 / 2.140 | 7.313 / 7.855 | 1.807 / 2.066 | 7.100 / 7.428 |
| 1.76 MB | 2.490 / 3.042 | 3.489 / 3.644 | 2.248 / 2.387 | 3.122 / 3.316 |
| 200 renames | 11.865 / 12.324 | 92.330 / 96.678 | 5.232 / 5.691 | 69.513 / 69.921 |
| 37 real files | 11.566 / 12.014 | 15.897 / 16.361 | 7.831 / 8.312 | 11.730 / 12.127 |

A single optimized Rust probe linked Jiji `8552d83a` and JayJay
`b87a76da` against the same jj-lib 0.48. The generator was
[`review_bench`](../crates/jiji-core/examples/review_bench.rs). For
each storage mode, both libraries read the same temporary checkout.
We alternated which library went first over 32 timed pairs after a
warm-up. The Jiji probe used `diff_session`, `resolve_renames`, `stats`
and a sum over all returned files. JayJay's `diff_stats` does the sum
internally. File counts agreed everywhere. Seven fixtures matched on
both line totals. On the historical edit Jiji and `jj diff --stat` gave
+3,334/−1,377, JayJay gave +3,322/−1,365 and Git gave +3,320/−1,363.
Different line matching can produce different totals for the same edit.

Reusing a reader for the same change strongly favors caching. On 1,200
paths with default storage, a repeat took 0.73 / 0.77 ms in Jiji and
46.41 / 47.81 ms in JayJay. The apps can also keep state above these
library calls. Neither result measures switching revisions in a GUI.

We recorded a separate preview series. For every pair the commit,
first path, rename source and final file count had to agree. Both sides
had to produce changed text. The clocks cover different work. Jiji
builds hunk data and schedules syntax separately. JayJay's probe also
computed styled lines and moves. Comparing either preview to the other's
first visible frame would be misleading.

### Results after paging, virtual lists and cache limits

On the same machine, the release benchmark at `532774aa` verified all 500
dense files (+3,500/−3,500) and all 1,200 small files (+1,200/−1,200).
Both the visual diff and its accessibility tree reached the final file.
Each backend case has one fresh-backend sample followed by 32 warm reads.

| Case | Fresh first hunk | Warm median | Warm p95 | Median time to count remaining edits |
| --- | ---: | ---: | ---: | ---: |
| Small file | 1.45 ms | 0.01 ms | 0.03 ms | — |
| 500 × 500 lines | 2.24 ms | 0.27 ms | 0.31 ms | 69.18 ms |
| 500 × 150 lines, seven edits | 1.67 ms | 0.24 ms | 0.26 ms | 33.32 ms |
| 1,200 × 30 lines | 2.31 ms | 0.53 ms | 0.59 ms | 34.14 ms |
| 6,000 lines, 300 edits | 3.70 ms | 2.35 ms | 2.56 ms | — |
| Explicit 1.76 MB preview | 16.27 ms | 10.96 ms | 11.43 ms | — |
| 200 edited renames | 79.51 ms | 0.32 ms | 0.36 ms | 11.86 ms |

The provisional rename list took 1.47 ms on the first read. Reusing
the matching commit pair removed most of that cost on later visits.
On the clean 30,000-file tree, recorded state took 1.63 ms median and
a full refresh 34.17 ms. Slow opens can show recorded history while
the working copy refreshes. The preview cannot run repository actions.

| Headless GPUI case | Draw median | Draw p95 | Input through matching draw p95 | Peak RSS median |
| --- | ---: | ---: | ---: | ---: |
| 500 × 500 | 7.11 ms | 10.09 ms | 28.64 ms | 166 MiB |
| 500 × 150 | 6.51 ms | 8.78 ms | 28.06 ms | 157 MiB |
| 1,200 × 30 | 6.85 ms | 8.90 ms | 29.07 ms | 137 MiB |

Eight processes per case, six cached returns per process. The p95 after
the last arrow in 16 navigation bursts was 28.72 ms. The 8.3 ms draw
budget remains an open target at p95. Cold rename pairing and background
counting also merit separate attention. Keep the benchmark setup with
any numbers quoted in public.

### After the second profiling pass

At `e2694c25` with the instrumentation above, eight fresh backends, 32
warm iterations and eight independent window processes per case. The
same M4 Pro ran at the 120 Hz synthetic setting. All 80 window traces
passed the content and selection checks. All cached draws came in under
the 8.3 ms p95 target, but scrolling missed it on two fixtures.

| Case | Fresh first p95 | Warm first p95 | Fresh remaining counts p95 | Cached draw p95 | Cached input p95 | Scroll draw p95 | Peak RSS median |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Small | 1.32 | 0.02 | <0.01 | 4.49 | 20.38 | — | 124 MiB |
| 500 × 500 | 1.89 | 0.21 | 28.56 | 5.43 | 18.22 | 9.39 | 187 MiB |
| 500 × 150 | 1.73 | 0.21 | 24.53 | 5.46 | 17.67 | 7.89 | 169 MiB |
| 1,200 × 30 | 2.29 | 0.49 | 25.76 | 5.28 | 17.07 | 6.22 | 147 MiB |
| 6,000 lines | 6.27 | 2.19 | <0.01 | 4.44 | 15.46 | 6.84 | 131 MiB |
| 1.76 MB | 15.64 | 11.53 | <0.01 | 2.93 | 12.66 | — | 149 MiB |
| 200 edited renames | 22.32 | 0.28 | 9.37 | 5.73 | 16.35 | 7.59 | 145 MiB |
| Images | 2.90 | 0.14 | <0.01 | 4.80 | 16.06 | 8.38 | 125 MiB |
| Conflict | 2.19 | 0.19 | <0.01 | 4.62 | 15.30 | — | 123 MiB |

Times in ms. Each cached p95 covers 48 returns and each scrolling p95
covers 16 wheel events. The explicit large-file button took 57.15 ms
p95 through a draw with text. The final arrow in 16 bursts took 22.34 ms
p95. A clean 30,000-file tree took 1.44 ms p95 for recorded state and
32.80 ms p95 for refresh over the 32 repeated backend reads.

The improvements have a memory cost. The median high-water mark on
the sparse 500-file fixture was 21 MiB higher than in the earlier run.
That run also did less interaction work. The new reader parallelizes
independent small-file counts, reuses exact summaries and rejects
impossible rename pairs before matching the remaining candidates.
It leaves ambiguous or unsupported cases to jj's copy detector.

At `450da289` GPUI reuses the graph and fixed-size controls during diff
scrolling. The same test on the two slow scrolling cases and the dense
fixture gave the following results, still using eight processes per
case. All three passed the budgets. Seven before-and-after window
captures matched byte for byte and the accessibility role counts
matched. The panes rebuild on each frame with accessibility active.

| Case | Cached draw p95 | Scroll draw p95 | Scroll input p95 |
| --- | ---: | ---: | ---: |
| 500 × 500 | 5.49 ms | 5.86 ms | 14.24 ms |
| 500 × 150 | 6.02 ms | 6.39 ms | 17.30 ms |
| Images | 5.27 ms | 4.96 ms | 16.27 ms |

### Earlier reference results

Build `ffc009dc` on the same M4 Pro. Each backend report used eight new
readers and 32 warm reads per fixture, including a second pass over packed
objects. The desktop used default storage and fresh profiles. There were
eight processes per navigation case, six cached returns per process,
two wheel events per scrollable case, and 12 separate processes per
first-click case. The window was 1,280 pt wide at 2× scale. All 240
window traces passed the content, timing and selection replay checks.
This build used the executor timer, held the button for 60 ms and
began reading at release.
The first-click column below measures release through the matching draw.

**Median / p95 in milliseconds.** A dash means inapplicable or no
matching paint before navigation. Startup ends at the first text paint.
The click and cached input columns include the matching draw. The draw
columns isolate frame work. See [the definitions](#running-the-review-benchmark)
for preview limits and the synthetic 120 Hz clock.

| Case | Startup to first text | First click | First click draw | Cached input | Cached draw | Scroll draw |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Small | 130.1 / 152.1 | 20.72 / 23.33 | 12.38 / 14.56 | 9.10 / 19.73 | 3.69 / 4.45 | — |
| 500 × 500 | 123.5 / 135.8 | 27.65 / 55.77 | 14.11 / 20.50 | 9.80 / 17.38 | 4.28 / 5.91 | 4.98 / 6.32 |
| 500 × 150 | 125.9 / 135.7 | 26.74 / 33.19 | 11.24 / 17.53 | 10.95 / 18.13 | 4.40 / 5.75 | 5.39 / 6.16 |
| 1,200 paths | 126.0 / 136.3 | 26.85 / 33.20 | 11.15 / 19.86 | 11.35 / 18.53 | 4.75 / 5.88 | 4.53 / 5.93 |
| 6,000 lines | 123.2 / 133.3 | 27.80 / 33.82 | 8.66 / 13.03 | 8.90 / 16.35 | 3.75 / 4.71 | 4.36 / 5.18 |
| 1.76 MB | — | — | — | 7.02 / 15.55 | 2.49 / 3.50 | — |
| 200 renames | 131.2 / 136.1 | 32.50 / 44.35 | 4.33 / 5.40 | 11.11 / 18.54 | 5.05 / 6.14 | 5.33 / 6.46 |
| Held arrows | 116.4 / 131.0 | — | — | — | — | — |
| Media | 124.8 / 132.9 | — | — | 9.10 / 18.14 | 4.34 / 5.36 | 4.47 / 5.76 |
| Conflict | 124.1 / 131.4 | — | — | 8.47 / 16.49 | 4.19 / 4.94 | — |
| Minified | 119.1 / 126.7 | 17.20 / 26.57 | 6.86 / 10.80 | 7.54 / 16.12 | 2.54 / 3.33 | — |
| 4 MiB repeat | — | — | — | 8.81 / 16.53 | 3.12 / 4.55 | — |
| Unicode | 122.2 / 139.7 | 34.87 / 45.59 | 16.84 / 24.09 | 6.81 / 14.82 | 2.46 / 3.35 | — |
| 1,500 commits | 120.7 / 129.3 | 21.78 / 26.95 | 12.82 / 16.14 | 13.76 / 27.06 | 7.45 / 8.73 | — |
| 37 real files | 129.1 / 139.1 | 29.49 / 35.73 | 14.51 / 23.42 | 12.24 / 17.61 | 6.06 / 7.80 | 6.04 / 6.90 |

- Across 120 first clicks the median was 26.59 ms and p95 was 37.51 ms.
  **One click exceeded 50 ms.** On the 500 × 500 fixture it took 55.77 ms.
  The reader finished in 8.49 ms from release. A draw of the previous
  selection occupied 33.58 ms. On an earlier build (`1ba05829`), Unicode
  and the 37-file case missed at 51.78 and 63.91 ms. Scheduling and
  contention vary. First-visit draws still exceed a single 120 Hz frame.
- Among 672 cached returns, 13 draws took longer than 8.3 ms. History
  missed the per-case p95 at 8.73 ms. All 112 scrolling draws were
  within budget. The last key through the matching draw in 16 bursts
  took 9.07 / 13.58 ms.
- All 24 launches across the two 500-file fixtures and the 1,200-path
  fixture painted syntax on the first text frame. First clicks can take
  longer to color. The slowest first style on the 6,000-line fixture
  arrived at 62.35 ms. The unparsed minified and Unicode lines have no
  styling sample. The first real file also had no visible syntax sample.
- A full refresh of a clean 30,000-file tree took 31.96 / 33.47 ms.
  The recorded state was ready in 1.04 / 1.34 ms. With 1,500 commits the
  first 1,000 graph rows took 4.93 / 5.10 ms on the backend. Requesting
  the larger graph took 6.88 / 7.30 ms.

<details>
<summary>Backend, counting and peak desktop memory</summary>

Fresh and warm first reads include the first hunk, even for explicit
large-file previews and the paired renames. Remaining counts run after
that read. Peak RSS is the median across the navigation processes.

| Case | Fresh first | Packed fresh first | Warm first | Fresh remaining counts | Peak RSS median |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small | 0.97 / 1.59 | 0.97 / 1.11 | <0.01 / 0.01 | <0.01 / <0.01 | 120 MiB |
| 500 × 500 | 1.59 / 1.93 | 1.60 / 1.79 | 0.19 / 0.22 | 19.11 / 22.46 | 188 MiB |
| 500 × 150 | 1.54 / 1.87 | 1.45 / 1.64 | 0.20 / 0.23 | 13.55 / 16.75 | 168 MiB |
| 1,200 paths | 2.00 / 2.35 | 2.06 / 2.27 | 0.45 / 0.47 | 15.71 / 16.65 | 144 MiB |
| 6,000 lines | 3.21 / 6.36 | 3.05 / 3.16 | 1.99 / 2.12 | <0.01 / <0.01 | 127 MiB |
| 1.76 MB | 9.81 / 15.90 | 10.68 / 11.70 | 4.31 / 4.55 | <0.01 / <0.01 | 142 MiB |
| 200 renames | 7.72 / 9.52 | 5.32 / 5.80 | 0.27 / 0.28 | 4.86 / 5.22 | 145 MiB |
| Held arrows | 1.05 / 3.04 | 0.98 / 1.14 | <0.01 / <0.01 | <0.01 / <0.01 | 121 MiB |
| Media | 1.95 / 3.06 | 1.12 / 1.26 | 0.27 / 0.32 | <0.01 / <0.01 | 122 MiB |
| Conflict | 1.39 / 2.60 | 0.96 / 1.06 | 0.15 / 0.20 | <0.01 / <0.01 | 121 MiB |
| Minified | 1.79 / 2.45 | 1.75 / 2.14 | 0.70 / 0.75 | <0.01 / <0.01 | 117 MiB |
| 4 MiB repeat | 4.70 / 9.07 | 5.32 / 5.70 | 2.59 / 2.71 | <0.01 / <0.01 | 132 MiB |
| Unicode | 1.45 / 1.66 | 1.26 / 1.39 | <0.01 / 0.02 | <0.01 / <0.01 | 123 MiB |
| 1,500 commits | 0.77 / 1.27 | 1.05 / 1.16 | <0.01 / 0.02 | <0.01 / <0.01 | 125 MiB |
| 37 real files | 7.26 / 7.95 | 4.20 / 4.85 | 0.05 / 0.07 | 5.35 / 6.09 | 171 MiB |

</details>

<details>
<summary>Highlighting, opening large files, wrapping, resizing and Find</summary>

Grammar builds use the startup run. More than one grammar can compile
per process. Resize uses a 1,220 × 760 pt window. In the 4 MiB fixture,
Find counted all 4,194,341 matches and navigated to the last one. At
`eb9f9356` the larger preview missed the budget with 50.67 ms p95.

| Case | First syntax paint | Grammar build | Click to syntax | Open larger preview | Wrap | Resize | Type in Find |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Small | 130.1 / 152.1 | 9.90 / 10.96 | 47.90 / 53.75 | — | — | 8.16 / 10.66 | 14.07 / 17.50 |
| 500 × 500 | 123.5 / 135.8 | 10.60 / 11.08 | 41.06 / 58.56 | — | — | 10.41 / 12.10 | 20.73 / 23.36 |
| 500 × 150 | 125.9 / 135.7 | 10.44 / 10.66 | 42.90 / 48.41 | — | — | 9.89 / 11.31 | 27.53 / 30.28 |
| 1,200 paths | 126.0 / 136.3 | 10.28 / 10.95 | 37.83 / 45.95 | — | — | 9.43 / 11.45 | 23.04 / 24.48 |
| 6,000 lines | 140.9 / 144.9 | 10.17 / 10.54 | 59.06 / 62.35 | — | — | 11.12 / 18.29 | 18.03 / 20.60 |
| 1.76 MB | — | 27.18 / 28.71 | — | 27.68 / 32.48 | — | 9.89 / 11.68 | 12.73 / 14.65 |
| 200 renames | 139.4 / 144.4 | 10.11 / 10.96 | 41.33 / 56.51 | — | — | 10.60 / 12.46 | 21.01 / 22.64 |
| Held arrows | 116.4 / 131.0 | 9.77 / 10.32 | — | — | — | — | — |
| Media | 124.8 / 132.9 | 9.77 / 10.05 | — | — | — | 9.05 / 11.67 | 15.38 / 16.59 |
| Conflict | 124.1 / 131.4 | 9.76 / 9.91 | — | — | — | 9.04 / 10.66 | 15.82 / 17.41 |
| Minified | — | — | — | — | — | 8.34 / 9.62 | 19.08 / 22.60 |
| 4 MiB repeat | — | — | — | 20.75 / 25.79 | 12.04 / 14.16 | 8.10 / 10.77 | 11.46 / 16.83 |
| Unicode | — | — | — | — | 20.26 / 24.69 | 12.89 / 20.35 | 20.92 / 22.66 |
| 1,500 commits | 120.7 / 129.3 | 9.80 / 10.80 | 40.38 / 47.07 | — | — | 11.86 / 12.89 | 23.06 / 25.98 |
| 37 real files | — | 3.48 / 10.19 | — | — | — | 9.57 / 12.97 | 36.36 / 39.24 |

</details>

### Following up on the slow frames

The first comparison exposed a history draw and a file switch over budget.
We kept both results above and changed one part at a time.

**History.** With the same 1,500-commit checkout we alternated five
launches of `ffc009dc` and five of `84c416d0`. The latter draws the
compact graph text and connectors together. Across 30 cached switches
per version, the draw took 6.74 / 9.49 ms before and 4.88 / 8.45 ms
after. Input through draw went from 21.90 / 24.42 to 14.83 / 21.72 ms.
A separate 96-switch run took 4.55 / 7.10 ms to draw. Screenshots and
accessibility trees matched on open, selection, scroll and classic mode.
A repeat of the wide first-click case on `84c416d0` took
27.46 / 32.48 ms across 36 processes, with a maximum of 34.13 ms.

**Mouse presses.** A plain press on a local change can start reading its
diff. Release still selects the change. Dragging or choosing another
target can cancel the work. At `8faec3ff` we measured 120 clicks with
no pause and 120 with a requested 60 ms hold. Instant clicks took
28.72 / 41.22 ms from press. The 200-rename case had one slow sample
at 54.29 ms. Held clicks took 19.84 / 31.03 ms from release and
82.99 / 97.29 ms from press. Two releases on the minified file took
62.93 and 55.59 ms. Installation took less than 0.3 ms on both.
Almost all of that delay was waiting for a draw.

**Frame scheduling.** Under the original offscreen timer, the median
callback interval exceeded the requested 8.33 ms even while idle. We
alternated 12 processes per clock on the same minified file at `46071c5e`.
Intervals went from 12.50 / 15.67 ms to 8.31 / 11.34 ms with a periodic
deadline. Release to draw took 14.28 / 23.00 ms with the executor timer
and 14.88 / 19.10 ms with the new clock. This changes the test harness.
A visible Mac window still takes its frames from the display link.

**Rename matching.** A line index rules out unrelated pairs before
Git scores the rest. Most indexed lines occur in just one source file.
Keeping that index inline and using a faster hash for the initial filter
avoids thousands of allocations. Hash collisions can only send extra
candidates to the exact matcher. A cancelled read can now stop between
files or independent groups. A fallback already in jj's copy detector
runs to completion.

We alternated versions over six rounds of 40 fresh readers each, with
the same generated content in new repositories. Each read verified
200 renames, +200/−200. Times include the file list, pairing and first
hunk in milliseconds. The backend in `41892c15` includes the
optimization from `4d2333d9`.

| Git storage | `46071c5e` | `41892c15` |
| --- | ---: | ---: |
| Loose objects | 7.67 / 8.14 | 6.51 / 7.07 |
| Packed objects | 4.97 / 5.30 | 3.78 / 4.12 |

### First run with the periodic clock

We repeated the navigation cases at `46071c5e`. The frame callback
interval across all processes was 8.33 / 11.34 ms. Two of 672 cached
draws exceeded 8.3 ms. Every case met the cached draw p95 goal. The
largest p95 was 7.65 ms on the real change. None of the 112 scrolling
draws missed. The last arrow through the correct draw across 16 bursts
took 11.28 / 20.51 ms.

At `41892c15` the 120 first clicks without an artificial delay took
29.74 / 42.46 ms. One took 50.37 ms on edited renames. The first
paired file was ready 23.50 ms after press, during a draw of provisional
headers. The next draw started 45.35 ms after press. The 120 held
clicks took 17.43 / 30.16 ms from release and 83.96 / 97.62 ms from
press. The requested 60 ms hold measured 66.63 / 70.09 ms. First syntax
paint on the 300-edit file took 65.80 / 71.33 ms from release with no
artificial hold.

### Time to first colors

We alternated fresh processes of `41892c15` and each candidate on the
same checkouts. The first candidate allowed a short wait for rename
matching. This increased median time to the first paired hunk from
38.36 to 41.47 ms over ten clicks per build. We dropped the wait.

On the 300-edit file, splitting the syntax jobs between whole hunks
let the first group finish in time for an earlier frame. In the same
experiment the first colors appeared after 49.37 / 50.89 ms, down
from 67.65 / 74.72 ms. We checked that the marks on every line were
identical, including a multiline comment longer than a batch.

Starting grammar compilation while the file was being read brought
the first colors down to 42.63 / 47.95 ms versus 66.60 / 73.66 ms in
12 alternating pairs. On edited renames this competed with the matcher,
raising median time to the first paired hunk from 37.06 to 44.87 ms.
The third candidate limited early compilation to settled comparisons.
Rename clicks took 39.07 / 48.49 ms versus 37.47 / 47.07 ms over 12
pairs. We excluded that experiment's single-file case from comparisons
because a disk usage scan overlapped it. The raw samples are retained.

At `6df0fb17`, releasing the mouse can install a finished match directly.
If a deletion became a rename further down the list, Jiji follows its
new path. A page missing its first file is never promoted to a cached
opening at the top.

### Two controlled comparisons

**Opening a project.** Five launches per build on each of the small,
500 × 500, 500 × 150 and 37-file fixtures. The versions alternated on
the same checkouts, each with a clean app profile. With targeted macOS
font lookup and an early read of the working-copy diff (`5b4a9482` to
`1ba05829`), time from main to the first paint went from 250.37 / 297.59
to 192.06 / 276.20 ms. Font selection went from 32.55 / 35.86 to
2.82 / 3.57 ms. In all 20 launches of the second build, the view found
the diff ready, reducing request to installation start from 26.53 / 41.36
to 0.02 / 0.02 ms. Compare builds within this run. The separate reference
run above had different startup times.

**Millions of short lines.** Four launches per build in alternating
order. A new file with 4 MiB of newline bytes followed by a final line
without a terminator had 4,194,305 lines. The explicit preview stopped
at 100,000 while counts covered the file. Building only the requested
rows (`1ba05829` to `c109c9f1`) brought median click to prepared page
from 39.91 to 17.20 ms. Click to text paint fell from 55.78 to 34.58 ms
and median peak RSS from 320.7 to 161.8 MiB.

### Memory during a long image review

On the same M4 Pro, three new processes per build walked 48 revisions
at 200 ms per key. Each PNG was unique and expanded to 6 MiB of RGBA.
The first revision was ready before navigation. All 141 key presses per
build led to a paint containing both sides and text for the selected
revision.

| Build | Median peak RSS | Maximum peak RSS | Key to both images median / p95 |
| --- | ---: | ---: | ---: |
| `fa50dc47` | 505.4 MiB | 508.9 MiB | 31.0 / 40.3 ms |
| `e3736472`, release pictures leaving the viewport | 168.1 MiB | 169.2 MiB | 29.5 / 37.7 ms |
| `b3026f80`, [decoder limits](local-review.md#image-diffs) | 161.8 MiB | 162.1 MiB | 28.2 / 36.4 ms |

GPUI retained each decoded image after the diff itself had been evicted.
Jiji now releases pixels and atlas entries after the last surface showing
a picture moves on. The test also covers reuse of the side shared by
successive revisions. These numbers describe process RSS, excluding
separate system services. They are not a global memory limit.

### Memory when checking an oversized file

The local review reader now checks blob size before requesting text.
A mark still uses the identity of the full blob. We ran `review status`
from the desktop binary on a shared checkout with a 64 MiB file and one
small file. Eight alternating runs per build gave identical review JSON.
Median peak RSS fell from 87.5 MiB (`8faec3ff`) to 21.5 MiB (`46071c5e`).
Median elapsed time fell from 18.79 to 12.10 ms. Editing the last byte
invalidated the whole-file mark.

</details>

## Changes on this branch

The session reader pins both trees, defers costly copy matching and
retains every path. The workbench pages file bodies, renders visible
tree and jump rows, and counts independently of line and context limits.
The cache allows 16 prepared views with a 64 MiB estimate, 32 MiB of
file patches, 8 MiB of copy records and 8 MiB of line counts, compact hunk
ranges and move candidates. A normal text preview has a
1 MiB per-side limit and a 20,000-line window. Explicit read-only
previews allow up to 16 MiB and 100,000 lines. Search indexes unloaded
files in the background and reports incomplete previews. The active
page records nonempty 64-byte groups of match endings. Only visible
ranges are materialized when drawing. Other files contribute counts.

When `jj commit` moves Git HEAD before it publishes its operation, a
watcher can mistake this for an independent Git checkout. In `7992341f`,
Jiji recognizes a recent matching jj export in the HEAD reflog, or jj's
unborn root ref. The graph can use recorded state. Commands that need a
fresh snapshot return `plan_stale`. The hint expires after 30 seconds in
case the writer crashed. Without a reflog there can be no early hint for
a detached HEAD. Jiji also checks the current operation under jj's
operation lock when publishing a working-copy snapshot or importing Git
HEAD. See the [synchronization code](../crates/jiji-core/src/jj/sync.rs).

[Local reviews](local-review.md) use an offline ledger shared by the
desktop and CLI. In the four-hunk regression, changing the second hunk
preserved the other three marks, flagged the changed note and relocated
the untouched note after a line insertion. The test splits the changed
hunk into its own revision. In `scripts/test-live-review.py` the installed
jj rewrites the working copy while the review panel is open. The watcher
loads the new commit, keeps the selection, changes progress from two
files reviewed to one and rejects an edit based on the old commit.

[Blocking tools](terminal-tools.md) support jj diff, split and resolve,
plus Git difftool and mergetool. `scripts/test-tools.py` exercised these
with jj 0.43 and Git 2.54 on disposable repositories. The local MCP
server shares the review ledger, checks commit and review versions
and can create workspaces in an explicitly configured folder.

The highlighter now loads 32 grammars on demand, including Go, C, C++,
Swift, Java, Bash, Fish, PowerShell, Zig, Nix, Lua, Haskell, Elm, Emacs
Lisp, Scheme, Racket, Just and Dockerfile. The unstripped headless release
binary grew from 64.1 MB before MCP and parser additions to 81.3 MB after
those additions and move navigation.

An arrow beside a moved block jumps to the other end. Use ⌥M in the diff
to follow it back. Both layouts reached the last file of a 185-file Go
change from the first one in the window test. The matcher extends unique
triples of lines with matching content after trimming, with at least 16
alphanumeric characters across the block. It drops ambiguous matches,
pure reindentation in place and comparisons exceeding 100,000 candidate
lines or 12 MiB of candidate text. There are at most 2,048 pairs.
These hints have no effect on counts or edits.

## Implementation and verification log

The comparison above describes the original local builds. These are the
changes on this working branch. A passing fixture covers the specified
case only. Keep release claims tied to the build and environment tested.

| Area | How to try it | Verification so far |
| --- | --- | --- |
| Getting started | Try Metro from the welcome screen, clone a project or pin one for later. | Opened the disposable project without a remote or account. Used local Git remotes to exercise clone and both PR and MR workspaces. |
| [Stack review](local-review.md) | ⌘⇧O then ⌘⇧R, `jiji overview --reviews` or MCP `overview` with `reviews: true`. | Checked human and agent counts, cancellation, notes and missing marks. Opened the first pending file beyond the initial page in a 142-file stack. Rewrote a change to remove every file and checked that the lost marks remained visible. |
| Offline stack walkthrough | [`jiji demo`](cli.md#try-a-stack-offline) or **Walk through landing a stack**. | Marked and split two hunks, pushed two branches to a temporary Git remote and resumed from disk after a failing check and the first landing. [Inspected the mixed change and individual diffs](cli.md#try-a-stack-offline) in the desktop. Verified the two final patches against the squash commits and the position of main at both landings. Pull requests and CI are simulated. |
| Reading and editing | [Inspect a file](local-review.md#inspect-a-file) for history, pinning, rich previews, working-copy text and conflict editing. | Checked real file history and edits with undo. Inspected rendered Markdown, tables and SVG in release windows. |
| Navigation | [History and revsets](navigation.md), load more, editable shortcuts, arbitrary jj commands, overview and file jumps. | Tested a user-defined log and revset aliases. Checked navigation across tabs into a file outside the initial page. |
| [Windows](navigation.md#windows-and-tabs) | Open a second view of a checkout from the palette or use ⌘N. | Exercised three native windows and session restore with two repositories on macOS and X11 on Linux ARM64. The macOS Dock menu has a fixture test. |
| Rewrites | [Sibling splits and divergence](local-review.md), range operations, [dragging](navigation.md#drag-in-the-graph), tags, fix and bisect. | Exercised transactions on disposable repos and version choices through the desktop. Bisect isolated a failing revision without changing the original checkout. |
| Collaboration | Configure remote checks, automatic fetch and request refresh in Settings. Use [CLI commands](cli.md) and [MCP](local-review.md#mcp-over-stdio) to coordinate reviews. | A check observed a changed remote without importing refs. Exercised a live local CLI, desktop control socket and MCP session. |
| Publishing | [One request per change](forges.md#one-request-for-each-change), branch name edits, dependent chains, GitLab, Codeberg and Origin. | Local HTTP fixtures opened two dependent requests and verified an empty second plan on each new provider. No live account, branch protection or rate-limit tests. |
| Gerrit | [Upload and update](forges.md#gerrit) from a change or the CLI. | Ran the installed jj against a test receive hook. An advanced parent blocked the tip upload. Updated it through the desktop, checked the rebased child, and tested undo and stale history. |
| Descriptions | [Suggest a description](navigation.md#suggesting-a-description) locally or with an explicitly selected provider. | Exercised the bundled Apple helper on the test Mac. Hosted CLI dispatch used fixture commands. |
| Browser | [Embed the review component or export a standalone file](../web/README.md). | Tested Chromium and WebKit, offline edits and returning a reply to the local ledger. GitHub calls used fixture data. No public deployment. |
| SSH | [Open remote workspaces](ssh.md), review locally, reconnect and refresh. | Real OpenSSH and SFTP in a networkless ARM64 Linux guest. Exercised a lost write reply and automatic refresh with a local desktop relay. Windows host and signed release downloads still need live verification. |
| Distribution | [Linux and Windows builds](platforms.md), [macOS cask](../Casks/jiji.rb) and release scripts. | Matched both binaries in the portable archive and Debian package on Linux ARM64. Verified desktop identity and CLI navigation under X11 and nested Wayland. Windows cross-check only. Verified an ad hoc Mac bundle. The cask tracks the published build and needs an update after release. |

### Local checks on `7992341f`

The application and release measurements used `7992341f`. The later
[replay tool](../scripts/replay-review.py) and documentation changes
leave both binaries unchanged. All 412 desktop traces from this build
replayed with identical summaries. The individual CSV files include
1,628 timed inputs across the three runs and two repeats.

- On Apple Silicon, `cargo test --locked --workspace` passed 1,417 tests
  with none ignored. Clippy passed for all targets with the headless
  feature and warnings denied. The production bundle passed a strict ad
  hoc signature check, including the Swift description helper. Its
  embedded CLI ran `demo --json` in an isolated profile. The production
  Mac executable also passed the [multi-window test](../scripts/test-windows.py)
  with `--windowed`, including reopening two windows and restoring a
  closed tab in the remaining window.
- The [concurrent refresh test](../scripts/test-concurrent-refresh.py)
  held a real `jj commit` between changing Git HEAD and publishing the
  operation. Both release executables refused the premature import, read
  the new history after publication and left a single working copy and
  operation head in the disposable checkout.
- `cargo fmt --all -- --check` still reports pre-existing formatting
  differences. Comparing rustfmt's removed and added lines by file
  against `69a27d340` found no new differences.
- On ARM64 Linux the ten cross-built Rust test binaries passed 1,409
  tests in a Debian 13 guest. Both the command-line and desktop release
  binaries matched across the archive and package. In the guest,
  `dpkg` installed the package into a disposable root with a fixture
  package database. The installed programs ran as an ordinary user.
  After the [desktop navigation check](../scripts/test-control.py),
  removing the package removed both executables, the icon and launcher.
  This checks the package layout and behavior with dependencies present.
  A clean Ubuntu installation still needs a separate test.
- The [browser worker](../web/worker.test.cjs) passed eight tests.
  All five [browser scenarios](../web/browser.test.cjs) passed in both
  Chromium and WebKit. The TypeScript declarations passed strict checking.
- The [review workflow](../.github/workflows/review.yml) exercises the
  trace verifier, media, terminal handoffs, live rewrites, local Gerrit
  and SSH fixtures, window restore and desktop control. Those scripts
  passed locally. The [platform workflow](../.github/workflows/desktop-alpha.yml)
  covers two Ubuntu targets and native Windows. Local x86-64 checks for
  Linux and Windows were compile checks only.

### Checks after 0.8.2-alpha.154

On 14 December 2026 we reproduced the landing test failure on
`f865e2c9` with Git 2.56.1. Pushing a temporary branch by path also
created a tracking ref. After the fixture deleted the branch, the next
fetch pruned the ref and jj abandoned the commit. The fixture now sends
the commit outside `refs/heads/`. The test passed on `2624f0f2`. We also
reproduced the Find panic by switching from a match at index 60 to a
one-line diff. The [regression test](../crates/jiji-desktop/src/diff/view.rs)
covers both switching changes and replacing a page.

On Apple Silicon at `8c27a172`, all 1,444 workspace tests passed with
Git 2.56.1. The landing test also passed with Apple Git 2.54.0. After
the test driver update in `8cb16633`, both desktop suites passed again
(697 default and 698 headless). Clippy passed with warnings denied for
both builds. Comparing rustfmt's output for all 87 touched Rust files
with the alpha found only pre-existing formatting differences.

We ran the [review workflow](../.github/workflows/review.yml) locally.
The worker passed ten tests, its declarations passed strict TypeScript
checking, and seven browser scenarios passed in Chromium and WebKit.
The other scripts exercised a local Gerrit remote, interrupted writes,
live rewrites, terminal tools, SSH, window restore, CLI and MCP control.
The hosted workflow and live forge accounts still need verification.

The [live rewrite test](../scripts/test-live-review.py) now types a note
across an external edit. It checks that the text survives, the warning
reaches assistive technology and Enter cannot save to a stale location.
The [window test](../scripts/test-windows.py) waits for the first
walkthrough step. With three local Git commands delayed by 3.4 seconds
each, the old test took its snapshot while the walkthrough was still
loading. The new test passed at both speeds.

All 46 desktop traces from `2624f0f2` [replayed](#running-the-review-benchmark).
This run preceded the last palette and accessibility fixes. The slowest
warm backend p95 was 5.35 ms against a 50 ms budget for the first hunk.
This was `large`, whose ordinary view shows a size notice. Opening its
expanded preview took 8.95 and 15.16 ms in the desktop.

| Offscreen input through matching draw | Samples | Median | p95 |
| --- | ---: | ---: | ---: |
| First visit by click | 18 | 24.24 ms | 32.76 ms |
| Cached return | 156 | 6.29 ms | 11.09 ms |
| Find | 26 | 7.51 ms | 16.01 ms |

These checks pool two desktop runs per fixture on an M4 Pro. The p95 for
18 clicks is the maximum. The runs omit the historical source fixture
and physical display latency. Use the [matched comparison](#desktop-before-and-after)
for speedups. A separate run through 48 image and source pairs used
161.6 MiB peak RSS. Both images painted in 23.22 ms median and 31.27 ms
p95 over 47 transitions.

The static [Linux SSH helpers](ssh.md) answered a handshake, initialized
a workspace and read its graph without a system libc in an isolated
Debian 13 ARM64 guest. ARM64 ran natively in the guest and x86-64 ran
through QEMU. We also verified checksum lookup and startup under
`sh`, fish and tcsh. A separate local test of the
[description provider](navigation.md#suggesting-a-description) inspected
a synthetic Codex CLI request and found no shell or file tools.

### Before a public release

- Repeat the benchmark on the release candidate. Keep the medians, tails
  and misses. Include a real display measurement before claiming a frame
  rate or physical input latency.
- Test a native Windows build, including Setup, the renderer, keyboard,
  SSH helper and portable ZIP. Confirm package installation and removal
  on both architectures of Ubuntu and Fedora.
- Exercise authentication, protected branches, request updates, checks
  and recovery on authorized disposable projects for each provider.
- Follow the [Mac release steps](../RELEASING.md) to sign, notarize,
  check downloads and update the cask. The stable download still refers
  to the previous release.
