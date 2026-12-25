# jiji-desktop

Jiji's desktop app: `jiji-core`, `jiji-forge` and `jiji-cli` behind an
interface drawn by [GPUI](https://www.gpui.rs). It is one Rust program, so
views call the backend directly and paint from the snapshot it returns.

The binary is `jiji-desktop`. Run bare it is the app; with arguments it is
the `jiji` CLI (`jiji-desktop publish …`), which is how the `jiji` command
the app installs works. What the app remembers lives in
`~/Library/Application Support/com.lauf.jiji`: recents, saved views,
preferences, the window, the licence and auto-land records. The first
launch after the Tauri app (0.4 and earlier) carries over the session,
preferences and window state that app kept, reading its files once and
never writing them (`src/upgrade.rs`). Its log, with any panic and
its backtrace, is `~/Library/Logs/com.lauf.jiji/Jiji.log`, kept to about a
megabyte with the part before it in `Jiji.old.log`.

## GPUI version

`gpui` and `gpui_platform` are GPUI's own releases on crates.io, made from
[zed-industries/gpui](https://github.com/zed-industries/gpui) since GPUI
moved out of Zed's repository (December 2026). GPUI is pre-1.0, so a minor
release can break API, and it tracks the latest stable Rust. `Cargo.lock`
holds the release in use: `cargo update -p gpui -p gpui_platform` moves
both to the newest 0.3 release, and a 0.4 needs the requirements in
`Cargo.toml` raised. What each release breaks is in that repository's
`RELEASE_NOTES.md`. After a move, fix what the compiler reports, then run
the same scripted tour on the build from before and the build from after
and compare the screenshots.

## Run

```sh
cargo run -p jiji-desktop                         # the app; debug builds count as registered
cargo run -p jiji-desktop --release
cargo build -p jiji-desktop --features headless   # a build scripted runs can drive unseen
cargo test -p jiji-desktop                        # logic, plus the model and views driven in memory
scripts/bundle.sh                                 # target/release/bundle/Jiji.app
just install                                      # the bundle, copied into /Applications
```

A release build running from its bundle updates itself from the release
feed (`src/host/update.rs`). Anything else — `cargo run`, a debug build —
has no bundle to replace and never asks.

Since arguments belong to the CLI, the app's own switches are environment
variables:

| Variable | |
|---|---|
| `JIJI_OPEN=<path>` | open this repository at launch; several, separated like `PATH`, arrive together the way folders opened from Finder do |
| `JIJI_DATA_DIR=<dir>` | keep preferences, recents, licence and the log here instead of the real data and log directories, and never read the Tauri app's — set it for any test run |
| `JIJI_MOCK_BACKEND=1` | serve the mock repository (needs a directory containing `.jj`); `behind` serves it as a fetch left it, with trunk moved on past every stack and a teammate's commit on a shared branch |
| `JIJI_OFFLINE=1` | reach nothing on its own: no GitHub token is looked up (the Keychain, `GITHUB_TOKEN`, `gh`) and GitHub is never asked, so Publish reads as not connected, and upstream checks are off for the run (a Fetch now still fetches) — set it for any scripted run |
| `JIJI_MOCK_FORGE=1\|ready\|waiting\|failing\|stack\|stray\|others\|takeover` | `headless` builds, with the mock backend: put GitHub as the tests capture it (`testing::forge`) behind the mock repository, so a scripted run can draw Publish with pull requests on it. `1` is the mock stack's two pull requests as a plain chain, its branches ahead of GitHub's; `ready`, `waiting` and `failing` publish the branches first, so the stack can land: all clear, with checks running and a review to come, or held by failing checks, requested changes and a draft. `stack` is the plain chain linked as a GitHub stack, `stray` the lower one closed as merged without having landed, `others` the plain chain with two pull requests by other people on it, `takeover` the plain chain with a teammate's pull request on its top that can be taken over (its branch is one the mock repository has on its remote) and one from a fork, which cannot. Nothing is looked up or reached |
| `JIJI_MOCK_CLI=1` | `headless` builds: the `jiji` launcher as if it were not installed, and an install or removal that writes nothing (installed, it reads as `/usr/local/bin/jiji`), so a scripted run can draw what follows an install. The search for another `jiji` still checks both launcher directories, the run's `PATH` and the usual folders under its home directory |
| `JIJI_DEV_LICENSE=unregistered\|real` | debug builds only: exercise the unregistered state, or read the real licence |
| `JIJI_SCRIPT=<steps>` | drive the window: see `src/script.rs` |
| `JIJI_HEADLESS=1` | Run the script offscreen in a `headless` build. Links, Finder, file pickers, terminals, editors and external merge tools stay closed |

## Scripted runs

`JIJI_SCRIPT` takes `;`-separated steps and hands them to the app's window
through GPUI's own event dispatch, in-process: nothing is synthesized at
the OS level, and the clipboard is only touched by a step that copies.

With `JIJI_HEADLESS=1` the window is never shown. It is the real app — the
real platform, executors, watchers and text — but there is no Dock icon,
nothing takes focus or sits over other work, and neither the pointer nor
the keyboard can reach it. Frames are delivered by the run itself and
screenshots are rendered offscreen (`src/headless.rs`); the app quits when
the steps run out. Runs do not see each other, so several can go at once.

```sh
cargo build -p jiji-desktop --features headless
JIJI_DATA_DIR=/tmp/jiji-test JIJI_OFFLINE=1 JIJI_HEADLESS=1 JIJI_OPEN=~/Dev/some-repo \
JIJI_SCRIPT="wait=1500;rclick=200,150;key=down;shot=/tmp/menu.png" \
  target/debug/jiji-desktop
```

`click`, `dclick`, `rclick`, `move`, `drag`, `press`/`hold`/`release` (a drag
in parts), `scroll`, `key`, `type`, `wait`, `shot`, `a11y`, `resize`,
`motion=on`, `quit`; prefixes `shift-`, `alt-`, `cmd-`. Each headless window
starts at 1280 × 820 points, even on a smaller display. `resize=W,H`
changes that size for subsequent steps. Coordinates are window points
and screenshots use the display's scale. A `key` is pressed
and released, as a keyboard does it: Space and Return press a focused
control on the release.

A scripted run holds motion still, as Reduce Motion does, so its
screenshots are the same every time; `motion=on` lets it run from that
step. A `shot` waits a beat before it captures, longer than a tray's
unfold or a graph move takes.

`a11y=/abs/path.json` is how to read what a screen reader is told without
one: it turns the window's accessibility on, the way VoiceOver's first
question does, and writes the tree GPUI hands AccessKit — each node's
role, name, value and states, and which one has focus.

In a headless build, `wait-for=1 of 6. Split` waits until that text appears
in the current window’s accessibility tree. Use it before sending keys to
a view that loads in the background. The script stops if the window closes
or the text has not appeared within 30 seconds.

The `headless` feature turns on GPUI's `test-support`, which is where its
offscreen renderer lives, so it stays out of ordinary and shipping builds:
without it `JIJI_HEADLESS` and `shot` are refused, and a script drives the
visible window. What a headless run cannot show is what AppKit draws or
does itself: the traffic lights and the window's corners are not in a
screenshot, and the translation of real OS events, the input method,
native menus and sheets, and how frames reach a display are not exercised.

## Tests

`cargo test -p jiji-desktop` covers the pure logic and, through GPUI's test
context, the model and the views themselves: the real `AppModel` and
`Shell` in a window that exists only in memory, with tasks running when
the test lets them (`src/testing.rs`). That is where navigation belongs —
what survives a switch of section or tab, which tab an open lands in —
since those go wrong between views rather than inside a function.

A key that presses a control needs its release too: GPUI's
`simulate_keystrokes` sends none, so keyboard tests go through
`testing::press`. Use `simulate_accessibility_activation()` on a test window
to build its AccessKit tree, then inspect `window.debug_a11y_tree_json()`.
A headless run’s `a11y` step captures the same tree with real fonts.

These tests open real repositories, made for the test and without remotes,
or the mock backend's (`testing::install_mock`: conflicts, a merge tool,
every kind of diff, and a backend a test can make fail by hiding `.jj`).
The host takes its forge (`host::forge::Forge`) as it takes its backend:
GitHub in the app, `Offline` in an offline run, and in tests either nothing
or GitHub as a test captured it (`testing::forge::Fixture` through
`testing::install_mock_over`: pull requests, what each merge button says,
the repository's merge rules, GitHub stacks and what GitHub refuses inside
one), so Publish, review, land, ship and auto-land run their real planning
and execution and the test reads what GitHub was asked. The double's own
notes say where it cannot follow GitHub: it never sees a push, and the mock
repository cannot receive a commit. The real forge finds no token under test either, so nothing reads
credentials or reaches the network. Keep it that way: a test that needs a
token-bearing path uses the fixture, never lifts the guard in
`host::forge::GitHub::token`. An auto-land job works on a thread of its
own; a test waiting on it lets GPUI's executor see that thread
(`allow_parking`).

## Layout

Under `src/`:

| | |
|---|---|
| `host/` | The backend the views call: repo sessions and their watchers, the forge workflows (publish, land, ship, auto-land) over one `Forge`, the CLI launcher, editor and terminal hand-offs, licensing, updates (through `Updates`, so a test can stand in for the release feed). Blocking; views run it on the background executor. |
| `app/` | The app model — one entity holding tabs, each tab's selection and breadcrumb, the forge connection, upstream checks, auto-land jobs, preferences, and the context menu. Views read it and call its methods. |
| `logic/` | What to draw and what each affordance means, with no UI types: graph layout, stack and conflict grouping, the split checklist, menu and palette contents, drag-and-drop policy, timelines. Unit-tested. |
| `diff/` | The diff surface: a flat row model laid out once per diff and shared by the cache and the screen, tree-sitter highlighting, the pictures of image diffs (GPUI's decoders, and the system's ImageIO for AVIF and HEIC), and one custom-painted element that windows, selects, finds and scrolls. |
| `ui/` | Buttons, inputs (with IME, a resize grip and the system's spell checking), popovers and the layer that hangs them off a trigger, tooltips, scrollbars, icons, ref labels and tags, a page's bar and bands, pane dividers, and the text and list elements GPUI lacks: one line that ellipsizes, a paragraph that wraps, text the pointer selects and copies (`select`), a group heading that pins. The keyboard's path through all of it (`focus`), what assistive technology is told (`a11y`), and what moves and when (`motion`). |
| `shell/` | The window frame: tabs, top bar, section rail, status bar, menus, key bindings; where the window opens, and how it was left (its display, the frame it unzooms to, zoomed, full screen). |
| `views/` | The sections — workbench (graph, change header and its plan panels, diff pane, annotate, evolution, drag-and-drop), conflicts, publish, bookmarks, operations, workspaces — and the overlays (command palette, history search, context menu, CI checks, Hide and Restore). |
| `theme.rs`, `store.rs`, `upgrade.rs`, `diagnostics.rs`, `appkit.rs` | The ten palettes and the crossfade between them; the persisted preferences, and what the Tauri app left of them; the log and the record a panic leaves; what the app asks AppKit for where GPUI has no call (the About panel, Reduce Motion, the spell checker). |

## Design

One look, stated once so new surfaces keep it. The tokens are in
`theme.rs`, the parts in `ui/`; views add layout, not material.

- **Flat and ruled.** Depth is the four surface steps and hairlines. No
  gradients, glass, glows or pills; the one shadow belongs to surfaces
  that float. Hairlines are strong enough to read as structure.
- **A frame around the work.** The title bar, the rail and the status
  line are one L of bg0, a clear step darker than the work area (bg1)
  they hold. The frame's hairline runs over the work area only, and the
  open repo's tab is cut from bg1 and runs down into it, browser-style:
  flush, never an inset or floating sheet.
- **The graph is a transit map.** Each workstream is a line in its own
  lane hue: three-point rails, S-bends where a line changes track, and
  stations on the line — a ring per change, filled when selected; a
  ring around a dot for the working copy (you are here); history's
  diamond; a red disc with the cross cut from it for a conflict. The
  first stream (the working copy's) owns the accent lane and no other
  line wears it (`lane_slot`). A change id's unique prefix wears its
  line's hue, the way jj colors it in a terminal.
- **Marks travel.** Wherever a change appears outside the graph — the
  header's title, a bookmark's target, a stack's landing order, the
  operations journal, the status line — it carries the graph's mark in
  the graph's hue (`ui::node_mark`, `ui::mark_for`, `ui::line_of`). A
  selection takes its line's hue too: a tint across the row and the
  line's color on the leading bar (`ui::lead_bar_in`).
- **One toolbar line.** Every pane's first bar is `TOOLBAR_H` tall, so a
  single hairline runs the window's width: the graph head, the change
  header, a section's page bar, the repo overview. In a narrow change
  pane, New, Edit, Split and Bookmark move into More. Comparison and diff
  controls share the metadata row when they fit. ⌘F uses that row
  so the pinned filename and the first line of code stay visible.
- **The diff gets the width.** The graph and files share one column
  by default. It takes 30% of the workbench in unified view and 25% in
  split view, within a range of 320 to 400 points.
  Drag a divider or focus it and use the arrow keys to adjust it.
  Double-click to restore automatic sizing. On wide windows the file
  list can also sit beside the diff. ⌘⇧B hides both navigation panes.
  The default code size is 12 points on a 17-point line. Split view
  pairs modified lines and gives new and deleted files the full width.
  On long diffs the scrollbar marks additions and deletions, then
  switches to match locations during a search.
- **The title bar gives tabs room.** Each tab reserves room for its name
  at its selected weight so the others stay in place when it opens.
  When the row fills, the tabs scroll and a menu beside New Tab lists
  them all. On the right, the search button (⌘K) opens the command
  palette. Its prompt gives way to the shortcut as the strip fills.
  Beside it sit trunk's state and the fetch age. Settings holds appearance,
  integrations, GitHub stack defaults, the update channel and the licence.
  Each palette preview shows its name, accent and working-copy color.
  An unregistered copy adds a single Register control. Nothing else.
- **Hue is identity.** Every color names something: a line (lanes), a
  section (`Section::hue`, its rail tile and page mark), a repository or
  an author (`Theme::identity`, `ui::monogram`), an operation's family
  (`op_kind`), a file's language (`ui::file_icon`), a status, a diff
  side. Surfaces stay neutral; hue arrives in small, saturated marks.
  What is current without a line of its own — the file tree's row, a
  page's selection — carries the two-pixel accent bar (`ui::lead_bar`)
  on the neutral `selected` fill.
- **Rows run edge to edge.** Graph rows, the file tree, a page's ledger:
  no inset rounded rows on a pane. Rounded rows belong to menus, trays
  and popovers.
- **Labels are outlined.** A ref is a hairline box (`ui::ref_label`),
  trunk the same in the accent (`ui::trunk_label`), a state word the
  same in its tone (`ui::tag`). No filled chips: a row of labels must
  stay lighter than the title beside it.
- **Labels fit or are counted.** Compact is the default. Its single-line
  rows give the subject priority over refs. Classic rows give
  the subject a line above the change id, refs, author and age. In both
  layouts, refs shorten to fit and a closing "+N" names the remaining
  refs on hover.
- **The graph hugs its rails.** A row's text starts after its own rails
  (`row_gutter_width`), the way `jj log` prints it — a lone stack's titles
  sit beside their rail however wide deep history runs below.
- **Files are known by their kind.** A file wears its language's icon
  and hue in the tree and its diff header. A modified file, the usual
  case, carries no further mark; the files that came, went or moved say
  so in their side's hue. A changed line has a solid edge in its side's
  hue down the gutter. A "+a −r" count closes with the five-block
  diffstat (`ui::diffstat`). The file tree aligns the blocks along its
  right edge and shows the numbers beside them when space permits.
  Its heading holds the file menu, totals and a control to fold or
  expand all folders. For multi-file diffs the file menu moves next
  to Compare when the tree is hidden.
- **Paths keep the filename.** The tree, file menu and diff header keep
  short extensions visible when the name has to shrink. History search
  includes enough parent directories to distinguish same-named hits.
- **Landing is the line arriving at trunk.** A stack's page draws it the
  way the graph does: the tip at the top, trunk's diamond at the bottom,
  a numbered station per pull request — filled for the one that lands
  next, dashed while it has no pull request — and a landed one turned to
  history, a diamond in the ok hue on trunk's line. Someone else's pull
  request resting on a branch leaves the line on a spur in its author's
  hue. Each row carries its gates in columns (its branch against
  GitHub's, its checks, its review: a light and a word, the light alone
  when room runs short) and what the plan on screen does to it ("Merges
  now", "After #41"). In the stack list a block per pull request, in its
  standing's tone, reads the stack's health the way the diffstat reads a
  change.
- **The verdict states, then acts.** Under a stack's header, one band says
  where it stands in every mode (landing, publishing, shipping, taking a
  pull request over): a tinted tile, a title ("Ready to land", "Waiting on
  GitHub", "Not ready to land"), one sentence of what the round does, what
  is in the way and how to clear it, and the button that runs it, always
  in the same place. The plan's steps, its rules and its notes follow the
  line, in full and in view; nothing that decides what runs is folded
  away.
- **A section is a page bar and a ledger** (`ui::page_bar_marked`,
  `ui::group_head`, `ui::page_notice`, `ui::tray`): the section's mark,
  name and count on the toolbar line with the page's filter and acts,
  pinned group
  bands, then full-width rows in columns. No centered reading column,
  no opening paragraph or lede in the bar — what a group is for is said
  once, in its band or under it.
- **Empty is a state, not an absence.** `ui::empty_state`: the glyph on a
  hairline tile, a title, one sentence, and the jj command that would
  change it, as you would type it. Good news (`ui::all_clear`) carries a
  check in the ok tone. A clean merge's empty diff says "Clean merge",
  with one button in the command's place: its diff against the first
  parent, which is what the merge brought in.
- **Figures line up.** Counts, ages, times and line numbers use tabular
  figures (`ui::Tabular`) or the mono face, so columns hold still as they
  change. Ids are always mono; a change id's unique prefix carries the
  weight.
- **Motion tells, briefly.** Something moves only while something is
  happening or changing shape: a fetch turns its icon, a working job's
  dot pulses, a placeholder breathes while its read is out, a tray
  unfolds (100 ms), graph rows move to where a rewrite put them (160 ms),
  a new palette crosses over (200 ms) — all decelerating, none while
  idle. Opening a section, a view or an overlay, and closing anything, is
  instant. Under Reduce Motion everything is still (`ui::motion`).
- **Text reads like text.** A change's title, its ids, its description
  and a squash's resulting description select and copy as a Mac label's
  do (`ui::selectable`); the description editor is the one field the
  system's spell checker watches.
- **Text keeps its floors.** text2 at 8:1 or better and text3 at 5.5:1
  on bg0–bg2; hierarchy comes from weight, size and the three steps,
  never from fading. Sentence case, no letter-spaced caps.
- **The keyboard has a mark; the pointer has none.** Every control is a
  stop on Tab's path (`ui::Tabbable`), and the one the keyboard is on
  wears two pixels of accent just inside its edge (`ui::ring`): over the
  fill, under the content, so nothing moves. A filled button rings in its
  label's ink with the accent's halo outside; a lone checkbox takes the
  halo alone. A click presses a control without taking the keys from
  where they were, as AppKit's buttons do. A list (the graph, the file
  tree, annotate's origins, a tray's destinations) is one stop whose
  arrows travel it, and its current row wears the ring; a divider is a
  stop its arrows move, a document one its keys scroll. Controls that
  show on hover show while Tab is among them. A floating panel holds Tab
  until it closes, then focus goes back to where it was.
- **Everything says what it is.** GPUI tells assistive technology only
  about elements with an id and a role, so each control names itself —
  its label, or its tooltip's words when it shows an icon, with any
  shortcut the tooltip mentions — and says whether it is open, held or
  checked; lists, trees and tab lists state their shape and what is
  selected; panels are dialogs. What changes on its own is a live region:
  a failure is an alert, read out at once; a count, a mutation just run,
  or where a highlight moved is a status, read out when the reader is
  free.

## GPUI notes

Things this code works around, so the next change does not rediscover them:

- **Page columns are block flow, not flex columns.** A flex column asked
  for its height (which a scroller always does) sizes each row before
  stretching it to the column's width. Rows whose content wraps are then
  measured unwrapped and squeezed, and groups sit at their content's
  width. `div()` stacks the same rows and measures them at full width.
- **A hover style that sets a text color replaces the element's whole text
  style** while it applies — size, weight and family fall back to the
  parent's. Elements that shape text at paint time (`ui::truncated`,
  `ui::wrapped`) keep the face they were laid out in.
- **A tooltip waiting out its delay is never cancelled by a click**, and a
  visible one is retired only when the pointer next moves. `ui::tooltip`
  guards against both; `ui::popover_layer` puts a layer under an open
  panel so its trigger cannot raise a tooltip over it.
- **A purely sideways swipe scrolls a vertical-only scroller.** Use
  `.scroll_y()` (or `ui::vertical_only` for a `uniform_list`), never
  `.overflow_y_scroll()` directly.
- **Only a trackpad says where a scroll gesture starts.** Smooth-scrolling
  mice send precise deltas with no touch phase, so an axis lock that
  waits for `TouchPhase::Started` holds its first axis for the life of
  the view. A view that scrolls both ways puts its wheel events through
  `ui::AxisLock`, which also starts a gesture after a pause and turns
  one that set off on the wrong axis.
- **A scroller hears the wheel before its ancestors do**, and spends a
  sideways swipe's vertical drift on its rows. An ancestor that pans
  listens in the capture phase (`ui::wheel_first`) and stops the event.
- **A window reads the real pointer when it opens and when its bounds
  change**, hidden or not, so hover would follow wherever the user's own
  pointer rests. A scripted run starts with its pointer off the window and
  puts it back after a `resize` (`script::run`).
- **A window that is not visible is never asked for a frame**, and GPUI
  keeps its dirty flag to itself. A headless run steps frames by hand and
  reads the flag from `App::debug_state` (`headless::pump_frames`), so it
  draws only when the app asked — a missed `cx.notify()` stays visible.
- **A notify during paint asks for no frame.** GPUI notes the view as
  dirty but schedules nothing while it draws. Paint that needs the next
  frame (a tooltip it decided to show) calls
  `window.request_animation_frame()`; one that needs a frame later (an
  animation's next picture) sets a timer that notifies.
- **`ScrollHandle::scroll_to_item` places the scroller's own children.**
  Rows inside a list inside the scroller cannot be placed, and a request
  for an index past the last child stays pending for good: the file
  tree uses a uniform list with its own scroll handle and fixed-height rows.
- **A scripted `scroll` is one precise delta with no touch phase** — the
  smooth-mouse case, not the trackpad one. Scroll down before scrolling
  sideways in a script; a sideways scroll fresh from launch only covers a
  gesture's first report.
- **Space and Return press a focused element on the key's release**, and
  only an element that tracks focus and has a click listener. A binding
  for either key in a context the control sits in runs first: one that
  should leave a control inside it its keys propagates (`TrayEnter`).
- **A press focuses whatever focusable element it lands on**, unless the
  press prevents default; `ui::Tabbable` does, so a click leaves the keys
  where they were.
- **An invisible element is not painted, so it is no tab stop.** A
  control that shows on hover hides with opacity, never `invisible()`.
- **Focus is never scrolled into view.** Only `list()` honours GPUI's
  autoscroll; a row holding tab stops in a scroller brings itself into
  view when Tab arrives (`ui::focus::FocusRow`).
- **Accessibility exists only for an element with an id and a role**, and
  only once an assistive app has asked. In a debug build two nodes with
  one id, or two claiming the active descendant, panic as the tree is
  built. The active descendant must lie inside the focused element, so a
  list whose keys stay in a text field (the palette) speaks its highlight
  through a live region (`ui::a11y::spoken`).
- **GPUI knows Reduce Motion but never reads it.** `App::reduce_motion`
  stays off until the app sets it: `ui::motion` follows NSWorkspace's
  setting at launch and whenever the window comes forward.
- **A sprite animation is the compositor's.** An SVG's timed
  transformation (the fetch spinner, a job's pulse) turns on a visible
  window's display link without drawing any view again; a headless run
  and a test draw it at rest.
- **A test window runs animation frames only when the test steps them**
  (`Window::simulate_next_frame`, after advancing the clock). Tests hold
  motion still, as scripted runs do; one about motion lets it run.
- **A panic cannot be contained to a view.** Frames and events arrive
  through `extern "C"` AppKit callbacks, which abort on an unwind. Catching
  one sooner leaves GPUI broken: the entity being updated is dropped from
  the entity map while its handles live on (`LeaseInner::drop`), `App`'s
  pending-update count is never wound back, so effects stop flushing, and
  the window's draw stacks are left pushed. So a panic ends the session:
  `diagnostics` records it with its backtrace, and the next launch says so
  in the status line, with the tabs restored.
