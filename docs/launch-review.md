# Large repositories and local review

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

## Running the review benchmark

Run `python3 scripts/bench-review.py --runs 32 --output /tmp/jiji-review.json`
for the backend. On a Mac with an active display session, add `--desktop 8`
to exercise the actual window in headless mode. Pass case names such as
`wide beyond stack` for a subset. The script builds the locked release
binaries, creates disposable repositories and app data, isolates user
configuration and runs offline. The benchmark example refuses an existing
destination. Use `--no-build` only when both binaries are current.

Timings are in milliseconds. Cold means the first read by a fresh backend
on a freshly prepared repository. OS filesystem caches are warm. The
`list` measurement includes the preview, which can be provisional during
rename detection. `first` includes pairing and an explicit large preview
when required. `last` is a direct file lookup on that reader. Counts for
the whole change are verified on every iteration. `remaining_stats` times
counting after the first and last reads. Neither read includes GPUI layout.

The window trace is compiled into headless builds and requires both
`JIJI_HEADLESS=1` and `JIJI_TIMINGS=1`. A cached draw measures the time
inside GPUI's draw of the matching comparison. Cached input also includes
the wait until the synthetic frame pump draws it. `burst_last` measures
the final selection in a run of 25 ms navigation events. `first_draw`
starts at process entry. `peak_MiB` is the macOS process high-water mark.
Scripted timings exclude physical input, composition and scanout.
CI checks correctness and the ordinary 50 ms warm backend budget. It
uploads the measurements so frame-time variation can be inspected.
