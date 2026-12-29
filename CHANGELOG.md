# Changelog

## Unreleased

- The context menu stays open after a two-finger click on either
  side of a split diff.
- Windows x64 Setup installs Jiji for your account and adds it to
  Start. You can also add the CLI to PATH and create a desktop shortcut.
  Run Setup again to update in place.
- Install the Ubuntu or Fedora package for x86-64 or ARM64 to get the
  desktop app in the applications menu and `jiji` in `/usr/bin`.
  [Portable downloads](https://github.com/scullionw/jiji/blob/main/docs/platforms.md#portable-downloads)
  remain available for Windows and Linux.

## 0.8.2 - 2026-12-28

Try a split and undo it in Metro, a disposable repository built into
Jiji. Review a stack across rewrites, open projects in separate windows
and jump straight to the last file in a change with thousands of paths.

- Choose **Try Demo**, then **Split** in the change toolbar. Metro
  works offline even if your local jj configuration is broken. Walk
  through a failed check and recovery in the app or with
  [`jiji demo`](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/cli.md#try-a-stack-offline).
- Clone a project or open a pull request in a separate workspace.
  Pin repositories and press ⌘⇧O for an overview of work across them.
- Restoring a missing workspace no longer opens a parent repository.
  Jiji also checks for intervening terminal operations before writing
  a pending checkout to disk.
- Large replacements align faster in side-by-side diffs. Clicking an
  empty diff or unfolding a file above selected text no longer crashes
  the workbench.
- Open independent [windows](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/navigation.md#windows-and-tabs) with
  ⌘N, reopen local tabs on launch, and use the macOS Dock menu for
  pinned and recent repositories. Windows share saved views and warn
  before overwriting a view edited elsewhere.
- The workbench lists changes beyond 1,000 paths and loads file contents
  on demand. Whole-change counts are independent of the rendered context.
  The first diff reuses the graph's repository. Unchanged refreshes keep
  its warm index. A single unambiguous line edit can skip indexing both
  files even when it sits in the middle of a large change.
  Open large text previews explicitly and follow moved code with ⌥M.
  Switching to a shorter diff with Find open no longer crashes Jiji.
  **Partial** marks line counts that exclude oversized files.
  [Benchmarks and limits](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/launch-review.md) cover both small changes
  and large repositories.
- When Jiji detects a `jj commit` in progress, it defers importing the
  new Git HEAD. The graph can show the recorded history and commands
  can ask you to retry.
- [Local review](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/local-review.md) remembers marks and notes across
  rewrites. See changed marks and missing files across a stack with
  **Review stack** or `jiji overview --reviews`. Filter to pending
  files, split by review state or share a review with the CLI and
  coding agents. Inspect file history, pin
  comparisons, preview more formats and edit working-copy text. Jiji
  asks before closing with unsaved file edits, including when you quit
  from the Dock.
- Keep typing a review note or description while an editor or agent
  changes files. If the file under a note changes, choose where to put
  the draft. A concurrent description edit still blocks a save.
- The graph honors `revsets.log`, offers completions and can load more
  history. Drag bookmarks and the working copy, split into siblings,
  parallelize a stack or combine divergent versions. [Navigation and
  tools](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/navigation.md) covers shortcut editing, jj commands, tags,
  formatters, bisect and optional description suggestions. Jiji disables
  shell access when asking Codex for a suggestion.
- Open Jiji as a [diff, split or merge tool](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/terminal-tools.md).
  Escape leaves **Edit result** and keeps your merge draft.
  Review a [remote workspace over SSH](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/ssh.md) or [export a
  browser review](https://github.com/scullionw/jiji/blob/app-v0.8.2/web/README.md).
- Preview one request per change with editable branch names. Try
  [GitLab, Codeberg, Cursor Origin and Gerrit](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/forges.md).
  New profiles leave automatic fetching and PR refresh off. Choose
  check-only to compare remote branch tips without importing them.
  Requests that share a branch stay visible. Publish and Land warn if
  the branch alone cannot identify the request.
- Install the stable Mac release with [Homebrew](https://github.com/scullionw/jiji/blob/app-v0.8.2/README.md#homebrew-on-apple-silicon).
  [Linux and Windows](https://github.com/scullionw/jiji/blob/app-v0.8.2/docs/platforms.md) are available on the alpha
  channel only. Each alpha package for those platforms has a detached
  Minisign signature and a SHA-256 checksum.

## 0.8.1 - 2026-12-12

The diff gets more room in the workbench. You can now pick individual
lines to move between changes, open another workspace in a tab, and
review a range of changes together.

- The file tree now sits below the graph, leaving more room for the diff.
  Press ⌘⇧B to hide both, or use the button in the file list to move it
  beside the diff on a wide window. Compact rows remain the default.
- In split view, new and deleted files use the full width. Switching
  between split and unified keeps your place. On long diffs the scrollbar
  marks additions and deletions. Press ⌘F to see matches there and search
  from the toolbar without covering the code.
- Tabs, the command palette and history search make more room for names.
  Settings shows a preview of each theme, and the Conflicts view groups
  files by change.
- Built on jj 0.48 (jj-lib 0.48.0, up from 0.45.1), so Jiji reads and
  writes repositories the way current `jj` does. In a colocated
  repository, describing the working copy leaves Git's staging area as
  it was, as `jj describe` does since jj 0.47.
- ⌘Z and ⇧⌘Z refuse an operation performed in another workspace, as
  `jj undo` and `jj redo` do since jj 0.46; the status bar names the
  workspace, and Revert in Operations still backs such an operation out.
  Jiji's own operations now carry the name of their workspace, as the
  CLI's do, so `jj undo` in another workspace refuses them too.
- The Workspaces section lists the repository's workspaces, each with its
  folder and its working copy, opens one in a tab, and forgets one as
  `jj workspace forget` does: its folder stays on disk, and a colocated
  workspace's Git worktree is unlinked. New workspace…, there, in the
  command palette or as New Workspace Here… in a change's right-click menu,
  works as `jj workspace add` does, a Git worktree included in a colocated
  repository, and opens the new workspace in a tab. In the graph, another
  workspace's working copy carries its name, as `review@`.
- After installing the launcher, Jiji shows the path and version of any
  other `jiji` it finds that may run instead. Check the order with
  `which -a jiji`. The other installation stays where it is.
- While GitHub checks run, `jiji watch` explains when it will merge the
  pull request. `jiji land` tells you when to retry. `jiji status` marks
  pull requests outside a partly linked GitHub stack.
- When GitHub refuses a request or a stacked merge, Jiji shows its reason.
  For a declined merge it lists the pull requests that stayed open.
- Undoing Forget in a colocated repository reconnects the Git worktree.
  If you have since deleted the folder, jj can still restore the operation.
- Expand unchanged lines in a diff, wrap long ones, or ignore whitespace
  while reading. Press `X` in the graph to pick files, hunks or individual
  lines in the diff and split them off or move them to another change.
- A file with several conflicts can take one side here and the other
  there. Apply the choices together, or leave some for later. Each Apply
  is one operation you can undo.
- Shift-click a range in the graph to rebase, squash or abandon it.
  Absorb shows which changes will take your edits and what will stay put.
- Click a pull request's checks in Publish to see which job failed and
  where. Jiji now reads past the first hundred open pull requests.
- Jiji checks `git.private-commits` before a push. While auto-land waits
  for GitHub, you can work on another stack in the app or the terminal.

## 0.8.0 - 2026-12-10

⌘Z undoes the last operation now, and Jiji can take alpha builds between
releases.

- ⌘Z undoes the last operation and ⇧⌘Z redoes it, as `jj undo` and
  `jj redo` do, and so do Undo and Redo in the Edit menu. Pressed again,
  ⌘Z goes further back. Jiji and the jj CLI share one undo stack: after a
  `jj undo` in a terminal, ⌘Z goes one operation further back, and
  `jj redo` redoes what ⌘Z undid. In a text field the keys still undo and
  redo typing.
- Settings has App updates: Stable, or Alpha for builds of main between
  releases. A copy on Alpha takes the newer of the latest alpha and the
  latest release. Switched back to Stable, it keeps its alpha until the
  next release.

## 0.7.0 - 2026-12-10

Jiji makes merges now: New Merge Change… starts a change with two or more
parents, and Rebase… takes several destinations, so a shared branch can
take in trunk without being rewritten. Publish's stack page is redesigned
around landing, and per-folder jj config applies as it does in the jj CLI.

- New Merge Change… starts a change with two or more parents, as
  `jj new A B` does. It is in a change's right-click menu, in More and in
  the command palette. The selected change is the first parent and a tray
  picks the others: one with ↑↓ or a click, several with Space or ⌘-click,
  in the order picked. It is the way to bring trunk into a published
  branch without rewriting it. Opened on a change that is behind trunk,
  the tray has trunk picked, a description written as GitHub's "Update
  branch" writes it and the branch's bookmark set to move onto the merge,
  so that merge is the tray and Return. The bookmark's box starts
  unchecked when the remote branch has commits yours lacks, and the tray
  says so. A clean merge gets a new empty working copy on top of it; one
  with conflicts becomes the working copy, to resolve there. It is one
  operation, undone from the status bar. An empty working copy stands for
  the change it sits on, so starting from it merges into the branch and
  not into an empty change. Push the merge from Bookmarks. One limit:
  Publish pushes the merge along with a branch's other commits, but not
  one that is the only change it would publish under a bookmark, as when
  the commits under it are immutable (Publish and Land then say so, and
  point to Push in Bookmarks).
- Rebase… takes several destinations, as `jj rebase -d A -d B` does. Mark
  rows with Space or ⌘-click and they become the change's parents, in the
  order marked. The list now has the parents the change is on, so keeping
  one and marking another turns a change into a merge. Opened on a merge,
  the tray has its parents marked: add one, drop one or mark them in
  another order, and the merge is rebased without being dissolved. The
  button stays off while the choice is the parents the change has already.
  Dragging a change in the graph still gives it one parent.
- A merge that went cleanly says so. Its own diff is empty, which read as
  "No file changes"; the diff pane now says "Clean merge" and offers the
  comparison with its first parent, which is what the merge brought in.
  The header and the graph tag such a change "merge" where they said
  "empty".
- The lists that pick a change in Rebase, Compare and Split's "move into"
  show a remote's name for a branch (`main@origin`) where no local
  bookmark of that name is on the row, and their filter finds a row by
  it. Typing in the filter makes its first match the row that Return acts
  on, and Return no longer acts on a row the filter has hidden. Tab
  reaches the list from the filter.
- Publish's stack page is redesigned around landing. The stack is drawn as
  its line running down into trunk, a station per pull request, with each
  one's branch, checks and review in columns and what the next Land or
  Publish does to it beside them. Someone else's pull request on the stack
  branches off on a spur. A verdict over the line says whether the stack is
  ready, waiting on GitHub or held, lists what is in the way, and holds the
  button that acts, such as Publish updates when a branch moved here. Every
  step of the round, the merge rules and the notes sit under the line,
  unfolded. The stack list shows a block per pull request in its state's
  color.
- Jiji now applies jj's conditional config (`[[--scope]]` tables and config
  files with `--when`) as the jj CLI does. A per-folder identity or signing
  key applies to the changes Jiji writes, and a conditional file no longer
  applies everywhere. Jiji opened from Finder or the Dock does not see
  variables set in a shell startup file, such as `JJ_CONFIG`.

## 0.6.0 - 2026-11-28

Landing a stack is now checked before anything is cleaned up, GitHub's own
stacked pull requests are supported, and a pull request someone else opens
on your stack stays open and its branch is never pushed to, unless you take
it over to finish it yourself. The
[CLI guide](https://github.com/scullionw/jiji/blob/main/docs/cli.md) has the
detail and every known limit.

Landing:

- Fixed: landing could drop a change after a reorder. GitHub closes a pull
  request as merged the moment its branch is inside its base branch, and a
  reordered stack pushed with the old bases in place does that to the pull
  request that moved down. Land then took "merged" at its word, deleted the
  bookmark and abandoned the change, and trunk ended up without it. Publish
  now points every pull request whose base changes at trunk before it
  pushes and at its new base afterwards, and refuses a partial publish that
  would do the same.
- Land no longer takes GitHub's word that a merge landed. Before it
  rebases, pushes, deletes or abandons anything on the strength of a merge,
  it checks that the commit GitHub names for the merge is part of trunk
  here and holds the segment's changes as they are here. If not, the run
  stops at that step and says why. Plans show it as "Check that trunk
  holds …".
- Before the first merge, and again before it rebases what is left after
  one, Land compares landing the stack one pull request at a time with
  landing its tip in one go, and stops when the two would end differently,
  naming the files. Rebase the stack onto trunk and publish, and Land goes
  ahead.
- Cleanup after a landing deletes a bookmark only while it points at the
  commit that was checked, and abandons exactly the commits that were
  checked. An edit made while Land ran, or a commit pushed to the branch
  after the merge, stays.
- What is left of a stack after a landing is rebased onto trunk as the
  remote has it after the fetch. Unpushed commits on your local trunk no
  longer go into the next pull request, and a change that merges a side
  branch in keeps it.
- Fixed: in a repository that deletes head branches on merge, every
  landing ended with a failed "Clean up landed bookmark" and left the
  landed change behind.
- Also fixed: a bookmark that reused the name of a branch merged earlier
  was taken as landed, and its new work deleted; a merge-commit landing
  that was never cleaned up left a stack that could not move; changes
  landed by a rebase merge stayed behind as divergent copies.
- Land does not merge a change that carries a jj conflict, or a pull
  request whose branch was pushed to on GitHub since the last fetch, and
  it refuses a stack that holds a divergent change still to land.

GitHub stacks:

- `jiji publish --stack`, or "Link as a GitHub stack" in Publish, links a
  stack's pull requests as one of GitHub's own stacked pull requests. Once
  a stack is linked, by Jiji or on github.com, Jiji keeps it in step: new
  pull requests go on top, and a reorder dissolves the stack and links it
  again in the new order. `jiji publish --no-stack` dissolves it.
- A setting, "Link new stacks as GitHub stacks", is off unless you turn it
  on. With it on, a publish that opens a pull request links the chain; a
  chain that is only updated stays as it is. `jiji publish` follows it too.
- Land merges a GitHub stack through the endpoint GitHub requires for one
  (0.5.1 failed there with "GitHub rejected the token"): each round lands
  every pull request that is ready, from the bottom up, in one request.
  GitHub has no auto-merge for stacked pull requests, so auto-land waits
  through checks and reviews instead.
- `jiji stacks`, `jiji status` and a stack's header in Publish say when a
  stack is a GitHub stack.

Ship:

- Ship finishes the pull requests of what it ships. A stack pushed to trunk
  used to have its bottom pull request marked merged and the ones above it
  left open. Ship now points each at trunk before the push, waits for
  GitHub to mark them merged and says what it found, and points them back
  if the push is refused. A GitHub stack is dissolved first when all of it
  ships; one that would ship only in part is refused. A pull request that
  sits on the shipped work without being part of it is pointed at trunk
  and stays open.

Someone else's pull request on your stack (a teammate's, or your own from
another clone):

- Fixed: once a fetch had brought their branch, your stack under it was
  gone. jj calls everything an untracked remote bookmark contains
  immutable, and Jiji took immutable for landed. Your changes under their
  branch are drawn, grouped and counted as yours again.
- Fixed: Land closed their pull request (GitHub closes every pull request
  based on a branch when the branch is deleted), and could stop half-way
  when its own fetch brought their branch. Land now points their pull
  request at trunk before it deletes a landed branch, and keeps the branch
  while any open pull request is still based on it.
- Jiji never pushes to their branch. After a squash or rebase landing,
  their pull request shows your landed commits until its author rebases;
  Publish and Land say so first, by number and author.
- `jiji stacks`, `jiji status` and Publish show their pull request with the
  stack it rests on, by number and author.

Taking over a pull request, for when someone opens one to help and wants
you to push it over the line:

- "Take over", on their pull request's row in Publish, on their stack's
  card and in the command palette, and `jiji take-over NUMBER` (or a branch
  name). Their branch becomes a bookmark here, at what GitHub has for it,
  and their pull request a segment of your stack: rebased with it, pushed
  by Publish and merged by Land. The plan is shown first, and nothing is
  pushed until your next Publish. On GitHub the pull request stays its
  author's, and their commits keep their author.
- A branch built on an earlier copy of your changes is rebased onto its
  pull request's base, here only, when that provably loses nothing.
  Otherwise the take-over is refused, with the commits named and nothing
  changed.
- Every push to a taken-over branch goes through only if the branch is
  where the last fetch saw it, so a commit its author pushes afterwards is
  never overwritten.
- "Give back", and `jiji give-back NUMBER`, is the reverse: the bookmark
  goes and the branch is left as it is.
- A pull request from a fork cannot be taken over.
- `jiji publish --stack` and "Link as a GitHub stack" also take their pull
  requests on top of the chain into the GitHub stack, naming each, so
  GitHub rebases their branch after each merge below it.

Known limits (the CLI guide has the rest):

- Landing a GitHub stack through a merge queue, Bypass on a GitHub stack,
  and a merge request that finds another one already pending follow
  GitHub's documentation and have not been run against GitHub.
- The comparison with the tip is made here, with jj's merge, against trunk
  as the last fetch left it. It is not made for the rebase method, or for
  a stack with a merge in it or of more than 500 commits.
- In a repository with more than 100 open pull requests, GitHub's list is
  cut short, and Ship refuses work that has branches on GitHub; Land
  takes it.
- A take-over refused for its branch's history (a commit it would leave
  behind, a merge at its bottom, more than 500 commits) is not helped
  along: its author rebases the branch, or you track it by hand with jj.

## 0.5.1 - 2026-11-26

- Jiji is now built for Apple Silicon only, which halves the download
  (about 18 MB, down from 36). The universal build carried an Intel half
  that an Apple Silicon Mac never runs.
- Intel Macs are not offered this update. 0.5.0 is the last build that
  runs on them, and it stays on the Releases page.

## 0.5.0 - 2026-11-26

Jiji is now a native app. The interface was rewritten from a web view to
GPUI, the toolkit behind the Zed editor, so the graph and the diffs are
drawn on the GPU by the same Rust program that reads your repository with
jj-lib. It is the same workbench, with the same layout, shortcuts and
`jiji` command line. Your open tabs, preferences, saved views, window
placement and license carry over the first time it opens.

- A refreshed look. Change ids in the graph take their workstream's lane
  color. The change header leads with a larger title, then the author,
  where the change sits in its stack ("4 of 4 in Op log filter") and a
  five-block diffstat. Added and removed runs carry a bar down the left
  edge of the diff.
- The title bar has one command field (⌘K) in place of separate buttons,
  with trunk's state and Fetch beside it. History search stays on ⌘⇧F,
  themes and the license moved into Settings, and a tab's close button
  shows on hover.
- A comparison against a pinned change or a range is read-only. File, hunk
  and line actions are offered on a change's own diff, where they cannot
  land on the wrong change.
- Updates are checked twice: after the download, and again at "Restart to
  update" on the exact bytes that get installed. If the swap fails, the
  app you had is put back. An app in a folder you cannot write to asks for
  an administrator password instead of failing.
- Jiji keeps a log at `~/Library/Logs/com.lauf.jiji/Jiji.log`. If it quits
  unexpectedly, the next launch restores your tabs, says so, and offers the
  log.
- Requires macOS 12 or later, and is tested on the current macOS release
  and the one before it. 0.4.1 ran on older systems: a Mac on macOS 11 or
  earlier cannot open this release and should decline the update. 0.4.1
  stays on the Releases page.
- Building from source is `cargo build`. Node, Bun and the web toolchain
  are gone, and the repository is one Cargo workspace.

Known gaps in this release:

- An error while drawing a view quits the app, where 0.4.1 showed the
  error inside that view. Your tabs come back on the next launch; a
  description you were typing at that moment does not.
- Keyboard focus for buttons and VoiceOver labels were rebuilt for the new
  toolkit and have had less use than the rest. If something that worked in
  0.4.1 does not work here, please open an issue.

## 0.4.1 - 2026-10-06

A cleaner Publish section, in the same flat style as the workbench.

- A stack's header now matches a change's two bars: the title with a
  Workbench button, then the stack's state, its pull requests and
  changes, the branch it lands into, and whether it is your current
  stack.
- The landing order reads as one list: each row shows its PR number,
  title, branch, checks and review, with "Next to land" or "Merged"
  beside it, and the heading counts how many have merged.
- Land and Update are a segmented control at the top of the action
  column, beside a labelled More menu for shipping straight to trunk.
- Stack list rows lead with the title, then the status and PR count.
  Auto-land jobs are flat rows with a status dot that pulses while the
  job runs.
- Counts read correctly in the singular ("1 step", "1 change").

## 0.4.0 - 2026-09-28

Everything since 0.1.0 in one release: a new look built around the diff,
the `jiji` command line, stacked-PR publishing with landing and auto-land,
conflict resolution, evolution and annotate views, repository tabs, and
jj 0.45 underneath.

- A new look, built around the diff. The window is one full-bleed surface
  with hairline joins: repository tabs share a slim title bar with the
  traffic lights, sections move to a 44px icon rail (⌘B hides it), and the
  change header shrinks to two bars — title and actions, then ids, author,
  bookmarks and the diff controls — so code starts about 130px higher, and
  in a 1440px-wide window the code column is roughly 60% wider. Diffs run
  edge to edge with a pinned header per file and full-contrast context
  lines; graph rows are denser, with flat selection and quiet ref labels.
  The interface uses the platform's own fonts, popovers and menus are
  solid surfaces, glows, gradients and blur are gone, and section, view
  and palette switches are instant. The ten themes were redrawn on the
  same four surface steps, and the welcome screen is a plain start page
  with your recent repositories.
- Built on jj 0.45 (jj-lib 0.45.1, up from 0.39), so Jiji reads and
  writes repositories the way current `jj` does. Fetching follows jj
  0.44's tags: they arrive as `<name>@<remote>`, tracked by local tags,
  and `remotes.<name>.fetch-tags` narrows them. New remote bookmarks
  follow `remotes.<name>.auto-track-bookmarks` now that
  `git.auto-local-bookmark` is gone, and untracked remote tags count as
  immutable, like in the CLI.
- Open a plain Git repository and Jiji offers to set jj up in it, the way
  `jj git init --colocate` does: a `.jj` folder next to `.git`, your
  branches imported as bookmarks, and Git working alongside. Nothing
  changes unless you confirm; opening a folder inside the repository
  offers its root.
- Updates no longer restart Jiji on their own. A new version downloads in
  the background and the status bar offers "Restart to update"; Check for
  Updates… still asks first. A window left open looks again every few
  hours.
- Fixed hiding or unhiding right after another hide occasionally failing
  with "another hide/unhide command owns the archive lock".

- `jiji ready` and `jiji draft` change a stack's review readiness without
  `gh`: mark its draft PRs ready for review, or convert its open PRs back
  to drafts. Nothing is pushed and bases and descriptions are untouched.
  Name an intermediate bookmark to change only the PRs up to it. Both
  support `--dry-run` and `--json` like the other stack commands.
  `jiji publish --draft` opens new PRs as drafts, so reviewers and code
  owners are not asked until the stack is ready.
- History search (⌘⇧F) reopens on the last query, selected, so repeating
  a search is one keystroke and a new one is just typing.
- Tabs for repositories that share a name (`~/work/api` and `~/oss/api`,
  or workspaces in same-named folders) show the enclosing folder that
  tells them apart, in the tab strip and the palette's tab rows.
- Fixed the change header's open panels closing whenever the repository
  refreshed. Saving a file in your editor while describing, splitting, or
  rebasing the working copy used to shut the panel mid-edit (and drop the
  split selection); the header's More actions menu and a failed merge
  tool's error no longer vanish on a refresh either.
- Fixed Jiji rewriting trunk on its own. Opening a repository fetches,
  and while the fetch was still downloading, the repo watcher could
  import the half-updated refs as a second, concurrent operation: a
  merged PR's deleted branch made its commits look abandoned, and jj's
  reconcile of the two operations rebased every trunk commit built on
  them, leaving local `main` diverged from `main@origin`. Jiji's own
  writes to a repository (refreshes, fetches, pushes, every action) now
  take turns; reads still run alongside. If a repo shows "reconcile
  divergent operations" right after a fetch and `main` diverged, restore
  to the fetch's operation (`jj op restore <fetch op>`).
- Fixed the workbench staying blank ("Idle — open a repository") when a
  remote bookmark sits on a commit rewritten since, e.g. after amending a
  pushed branch and switching to the Team view. The hidden commit now
  goes by its commit id, like jj addresses it, instead of colliding with
  the change's visible commit; it also opens its own diff rather than the
  visible commit's. A view that fails to render now says so and offers
  Try again, instead of freezing.
- Refreshes on big repositories are several times faster: whether trunk
  contains each bookmark is answered in one pass instead of one history
  walk per bookmark, and emptiness of merge commits is remembered instead
  of re-merging parent trees every time. On a 105k-commit repo with 1,500
  remote branches a refresh went from about 870ms to 160ms.
- An unsaved description is no longer lost when the editor closes without
  saving (Esc, Cancel, selecting another change, switching tabs). Reopening
  Describe on that change restores the draft, with a Discard link; the
  pencil wears a dot while a draft waits. A draft is dropped once saved,
  and never offered over a description changed elsewhere.
- Move through long histories from the keyboard: after clicking into the
  graph, Page Up/Down moves the selection a screenful and Home/End jump
  to either end (elsewhere they still scroll the diff). `@` jumps back to
  the working copy from anywhere, also as "Go to working copy" in the
  command palette.
- Drop folders from Finder onto the window to open them as repository
  tabs, like dropping them on the Dock icon. A folder inside a repository
  opens that repository.
- Opening a folder inside a repository opens the repository, the way `jj`
  works from any subdirectory. Picking `src/` in the open dialog used to
  refuse with "Not a JJ repository".
- Pushing a bookmark or deleting one from a remote no longer freezes the
  window while the remote responds.
- Recent repositories can be removed from the welcome screen, so a moved
  or deleted repo no longer lingers in the list.
- Added ⌘⇧T to reopen closed repository tabs, newest first, also under
  File ▸ Reopen Closed Tab and in the command palette.
- Status-bar errors show their full text on hover, including jj's hint
  lines, and can be dismissed instead of holding the bar until the next
  refresh.
- Fixed switching tabs while a repository was still opening: the
  repository's saved graph lens could land on the other tab's repository
  and show its history under the wrong tab. A tab closed mid-open now
  also releases the repository it was loading.
- Added `jiji hide`, `unhide`, and `hidden` to put local changes or stacks
  aside and recover them by change ID. Hidden work is removed from ordinary
  jj/Git history, with protected object packs preserving recovery across Git
  garbage collection. Commands support dry runs and JSON output.
- Added the first-class `jiji` CLI: stack discovery/status, publish, one-round
  landing, supervised auto-land with saved resume, direct shipping, PR review,
  and shared GitHub authentication. Commands support repository selection,
  readable output, JSON, dry runs, and landing method/bypass options.
- Moved Publish stack discovery and status classification into shared Rust so
  the CLI and desktop recognize the same jjpr stacks. Existing app-only CLI
  launchers can be upgraded from the command palette; `jiji .` still opens Jiji.
- Rebuilt Publish around selectable stacks with linked PRs in landing
  order, checks and review status, and adjacent landing controls. Stacks
  created with jjpr appear automatically; local scratch work is collapsed
  and the PR browser has its own tab. Publishing reads complete stacks
  regardless of the workbench's graph filter.
- Fixed trunk detection to honor the repository's `trunk()` alias. Repos
  using `develop` no longer plan publishing or landing against `main`.
- Refined the workbench with clearer change titles, readable secondary
  text in every palette, a history search shortcut, and a compact menu for
  less-used change actions. Pane resizing preserves room for the diff and
  supports arrow keys, Home/End, and double-click to reset.
- Reduced initial JavaScript by about 59% by loading syntax languages and
  secondary sections on demand. Large history graphs render only nearby
  rows, and diff scrolling shares one viewport measurement per frame with
  binary searches over cached row offsets.
- Isolated diff caches by repository, preserved proper LRU ordering, and
  prevented stale diff content from supplying file actions during selection
  changes or refreshes. Failed loads now show an error and a Retry action.
- The graph stays readable however wide history gets. Three changes to
  how the workbench lays out the tree: a rail now joins the rail already
  waiting for the same parent as soon as it can (jj's own `├─╯`), so
  forty stacks rebased onto trunk draw two columns instead of forty and
  teammates' branches on one base converge the same way, while trunk's
  spine never bends into another line; history is walked one branch at a
  time down to its base before the next head (git's topo-order, jj's
  grouped log) instead of interleaving parallel lines by date; and the
  gutter has a lane budget measured off the pane — the leftmost lanes
  keep full spacing only as far as every row's text keeps its room, the
  lanes past that compress into a narrow band of hairlines with small
  markers, and anything beyond the band shares its last slot. A row's
  text no longer gives way to the tree: a deep `All history` lens with
  twenty open branches, which used to push every subject off the pane
  behind a horizontal scrollbar, now shows the working copy and every
  commit's id and description at the same left edge. Widening the pane
  spends the room on lanes; narrowing it protects the text. Rewrites and
  pane drags morph the rails to their new positions as before.
- Evolution grew into a full surface: a change's version history now
  takes over the diff pane as a scrubbable timeline instead of a cramped
  header dropdown. Every version the change was rewritten through sits
  on the strip oldest to newest, each step wearing its rewrite's weight
  (+/− lines, dashed when only the description or position moved); the
  selected step's diff renders through the real diff pipeline — syntax
  highlighting, unified or split layout, virtualized cards. Built for
  the `jj edit` workflow: the pane opens on the newest step, so "what
  did I just change" is one click (or the palette's "Show evolution")
  away. ←/→ scrub through time, ⇧-click or ⇧←/⇧→ widen the span to read
  several rewrites as one diff, and description-only rewrites show the
  description's own before/after. Restore moved in too: any earlier
  version restores from the timeline's caption, confirm-first, undoable
  from the op log. Esc returns to the diff.
- Save a revset as a named view: the lens picker's revset input grew a
  "Save as view…" affordance — name what you typed and it becomes a
  preset row in the picker's new Saved group, per repo, surviving
  restarts. A saved view applies with one click like the built-in
  lenses (the lens trigger wears the view's name while it is active),
  and hover offers rename and delete. A saved revset that stops
  resolving (a deleted bookmark, a typo) refuses inline with jj's own
  diagnostic, exactly like a typed one, leaving the graph as it was.
- Git tags show in the graph: a commit a colocated repo tags (a release,
  an rc) now wears a quiet tag chip beside its bookmarks, on whatever row
  the tag's commit is drawn. Read-only markers — Jiji offers no tag
  management, and jj itself treats tagged commits as immutable.
- Annotate any file — `jj file annotate` made visual: right-click a file
  in the diff pane or its file tree and pick "Annotate File" to see, for
  every line of the file as that change's tree carries it, the change
  that introduced the line (its id, author, summary, and age, grouped
  into runs with the whole file's text alongside). Clicking a line's
  origin jumps the graph to that change — revealing it under a transient
  revset when the current lens does not draw it — and hovering any line
  tints everything else that came from the same change. Read-only;
  esc returns to the diff. Binary, oversized, and conflicted files
  refuse with a plain answer instead of pretending markers have blame.
- Resolve divergence without the CLI: the change header's divergence
  callout now offers, per copy, Compare — the two copies' trees against
  each other in the diff pane, through the ordinary pinned comparison —
  and Abandon, with a confirm stating what goes (bookmarks on the copy,
  descendants rebasing) and that the change stops being divergent with
  one copy left. After abandoning, the selection follows the copy that
  was kept. Undoable from the op log like any mutation.
- See how a change evolved: the change header's new Evolution button (and
  the palette's "Show evolution") opens the change's version history —
  `jj evolog` made visual. Every version the change was rewritten through
  lists newest first, each wearing the operation that recorded it and its
  time; a "diff" disclosure on each transition unfolds exactly what that
  rewrite changed, and description-only rewrites say so. Any earlier
  version can be restored: the change's files and description return to
  that version as one new operation (the change keeps its place in the
  graph — parents and author stay), descendants rebase, and the op log
  undoes it like any mutation. Versions from before the op log's horizon
  still list from commit metadata, just without their operation.
- Conflicts render in the diff pane: a conflicted file no longer shows
  jj's raw marker text diffed against the parent — it renders its merge
  structure, read-only. Resolved runs read as context (long ones elide
  like unchanged lines), and each conflict region opens with a
  "Conflict N of M" band followed by every side as its own diff from the
  base, labeled "Side #1 · ours" / "Side #2 · theirs" to match the take
  verbs (plus jj's conflict labels — "rebase destination", a commit's
  description — when the tree carries them). Conflicted files a change
  merely inherits (the parent-relative diff never mentions them) now
  appear in its diff and file list too, so opening a conflicted change
  always shows what is unresolved. Conflicts with more than two sides
  render every side; binary and oversized conflicts keep the old
  marker-text rendering.
- Resolve conflicts without leaving the app: every conflicted file's row
  in the Conflicts view grew "Take ours" / "Take theirs" buttons that keep
  one side of the conflict wholesale (the CLI's built-in `:ours`/`:theirs`
  merge tools — ours is side #1, usually the rebase destination's version;
  theirs side #2, usually the change's own). Instant, no merge-tool window,
  and available even when no external merge tool is configured; the op log
  undoes it like any mutation. Conflicts with more than two sides refuse
  with a pointer to the CLI, matching `jj resolve`.
- Combined diff of a stack selection: ⇧-click a second change in the same
  workstream and the selection extends to the contiguous run between the
  two, every row highlighted, with the diff pane showing the run as one
  combined diff — everything the selected changes add together, measured
  from the run's root parent. The header states the range
  ("3 changes as one diff · root → head · vs base"), the range's base row
  wears the graph's "diff base" chip, and Esc (or the header's ×)
  collapses back to the anchored single change before clearing the
  selection. First slice is contiguous-stack-only; ⇧-clicking outside the
  anchor's lane falls back to a plain select.
- Split single lines: the split panel's hunks now open one level further,
  to a checkbox per changed line. Checking a subset of a hunk's lines
  carves just those line changes into the new (or destination) change,
  with the file and hunk checkboxes showing an indeterminate "–" while
  partially picked. The picked line indices ride the same
  freshness verification as hunk coordinates — a change that moved
  underneath the panel refuses instead of rewriting unseen content.
  Alongside it, "Discard This Line" in the diff context menu reverts just
  the changed line under the cursor.
- Discard a single hunk: right-click a hunk in a mutable change's diff
  (the working copy included) and "Discard This Hunk" reverts just that
  hunk, leaving the file's other hunks in place. The hunk's rendered
  coordinates are re-verified against a fresh diff before anything is
  rewritten — if the change moved underneath the menu, the discard
  refuses with "refresh and try again" instead of touching content you
  never saw. The op log undoes it like any mutation.
- Revert a change (`jj revert`): "Revert Change" in a change's context
  menu and the command palette creates a new change on top of the working
  copy that backs out the target's diff, described like the CLI
  (`Revert "…"` / `This reverts commit …`). Works on immutable changes —
  backing out landed work is the point — and the op log undoes it.
- Fixed: undoing an operation that only added a commit (duplicate, and
  now revert) from the op log answered "already undone" and recorded
  nothing; the added change now disappears as expected.
- File tree: the diff pane grew a directory tree of the changed files,
  docked left of the diff. Single-child directories compact into one row
  (`src/lib/components`), collapsing a directory folds its subtree into a
  file count and aggregate +/− stats, and the row for the file under the
  reading line stays highlighted as the diff scrolls. Click a file to
  jump to it, drag the divider to resize, and toggle the tree from the
  diff header or the command palette; it steps aside on narrow panes and
  single-file diffs.
- Tabs: open several repositories at once, one tab each. ⌘T opens a tab,
  ⌘W closes it, ⌃Tab / ⌘⇧] / ⌘⇧[ cycle, and the command palette offers
  switch rows for the other open tabs. Opening a repo that is already
  open (from the `jiji` CLI, recents, or the picker) switches to its
  existing tab instead of duplicating it; tabs are restored on the next
  launch. Background tabs stay live — each open repo keeps its own
  watcher — and a running auto-land job now survives switching tabs
  (closing its tab interrupts it resumably, like before).

## 0.1.0 - 2026-06-15

Initial alpha release for macOS.

Jiji is a local desktop workbench for Jujutsu repositories. This first release focuses on core repo navigation and history-editing workflows:

- Open a local `jj` repository and inspect its working graph.
- Review change diffs.
- Describe, create, edit, squash, abandon, move, and rebase changes.
- Create, move, rename, and delete bookmarks.
- Use the operation log to restore or revert mistakes.
- Receive future app updates through Tauri's signed updater.

Still intentionally out of scope for this alpha: conflict resolution, publishing/review flows, multi-workspace management, and forge automation.
