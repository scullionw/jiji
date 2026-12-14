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

Run `python3 scripts/bench-review.py --fresh 8 --runs 32` for the backend.
On a Mac with a display session, the following also exercises the window
and checks the reference machine's latency targets.

```sh
python3 scripts/test-review-trace.py
python3 scripts/bench-review.py --fresh 8 --runs 32 --desktop 8 --hz 120 \
  --first-budget 50 --input-budget 50 --frame-budget 8.3 \
  --output /tmp/jiji-review.json --traces /tmp/jiji-review-events
python3 scripts/bench-review.py --no-build --jump --desktop 8 --hz 120 \
  --input-budget 50 --output /tmp/jiji-jumps.json --traces /tmp/jiji-jump-events
```

To check an existing run on any machine with Python 3, place its report
and traces together. The replay script checks the requested revisions,
loads and frames, rebuilds timing samples and verifies the summaries.
Memory samples come from the raw report. For those it checks the sample
count and arithmetic. For a backend-only report, omit the directory.

```sh
python3 scripts/replay-review.py /tmp/jiji-review.json /tmp/jiji-review-events
python3 scripts/replay-review.py /tmp/jiji-jumps.json /tmp/jiji-jump-events --csv > jumps.csv
```

When recording a run, use a new trace directory. Pass case names like `wide beyond stack`
for a subset. The script builds the locked release binaries and runs
offline on disposable repositories with isolated configuration and
application data. Use `--no-build` only when both binaries are current.
Add `--packed` for a second run with packed Git objects. It repacks
the temporary repository and checks that no loose objects remain before
starting the measurements. Pass `--jump` to measure a first visit. Its
two small descendant changes are added after the repack.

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
- **First visits.** The second command puts two newer changes on top of
  the measured diff, then clicks its graph row. The trace must show the
  starting revision, a new read after mouse release, installation and a
  draw with text for the requested revision. A prefetch, cache hit or a
  provisional path list alone cannot satisfy this check. `jump_input`
  spans that entire interval. `jump_install` ends at installation, which
  can still be provisional. `jump_syntax` ends at the first matching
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
- **Interpretation.** `--hz` paces an offscreen frame pump. The numbers
  exclude physical input, composition and scanout. The p95 is nearest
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

### Memory during a long image review

On the same M4 Pro, three new processes per build walked 48 revisions
at 200 ms per key. Each PNG was unique and expanded to 6 MiB of RGBA.
The first revision was ready before navigation. All 141 key presses per
build led to a paint containing both sides and the expected text diff.

| Build | Median peak RSS | Maximum peak RSS | Key to both images median / p95 |
| --- | ---: | ---: | ---: |
| `fa50dc47` | 505.4 MiB | 508.9 MiB | 31.0 / 40.3 ms |
| `e3736472`, release pictures leaving the viewport | 168.1 MiB | 169.2 MiB | 29.5 / 37.7 ms |
| With [decoder limits](local-review.md#image-diffs) | 161.8 MiB | 162.1 MiB | 28.2 / 36.4 ms |

GPUI retained each decoded image after the diff itself had been evicted.
Jiji now releases pixels and atlas entries after the last surface showing
a picture moves on. The test also covers reuse of the side shared by
successive revisions. These numbers describe process RSS, excluding
separate system services. They are not a global memory limit.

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
| Offline stack walkthrough | [`jiji demo`](cli.md#try-a-stack-offline) or **Walk through landing a stack**. | Marked and split two hunks, pushed two branches to a temporary Git remote and resumed from disk after a failing check and the first landing. Verified both squash commits. Pull requests and CI are simulated. |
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
| Distribution | [Linux and Windows builds](platforms.md), [macOS cask](../Casks/jiji.rb) and release scripts. | Ran a Linux ARM64 guest under X11 and nested Wayland. Windows cross-check only. Verified an ad hoc Mac bundle. The cask tracks the published build and needs an update after release. |

Before publishing, repeat the benchmark on the release candidate and
record the tails as well as the medians. Verify the full recovery and
landing demo on a repository where publishing is authorized.
