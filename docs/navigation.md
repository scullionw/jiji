# Navigating a repository

## History and revsets

Click the graph title to change the view. On first open Jiji uses a
configured `revsets.log` when one is available, falling back to
**Workstreams**. Your explicit choice is remembered per repository.
If a bookmark in the active view disappears, the graph switches to
**Workstreams** so refreshes and edits can continue.
Choose **jj log** to follow the setting again. The working copy stays
pinned. Publishing and stack actions continue to use the workstream graph.

The revset field accepts jj expressions. Type a prefix, use ↑ and ↓ to
choose a suggestion and press Tab to insert it. Functions that need an
argument leave the caret inside the parentheses. For example, type
`anc`, press Tab, then type a bookmark prefix and press Tab again.
Press Return to run the expression or Escape to close. Use **Save as
view** to keep a query. Custom aliases and local and remote refs are
read from the repository when you open the picker.

An initial view shows up to 500 working changes and 1,000 revisions from
the selected query, plus anchors. **Load older changes** extends the
window in steps of 1,000. Refresh and edits keep that window. Selecting
a different view or closing the repository resets it.

Use **Focus** to read one workstream, including its base. Arrow keys
follow that stack, scrolling the selected change into view. Choose
another workstream below the base to switch stacks. Both the graph and
Focus build only the rows near the viewport.

## Windows and tabs

Use **⌘N** for a new window, **⌘T** for a tab, **⌘W** to close a tab and
**⌘⇧W** to close a window. On Linux and Windows use Ctrl in place of ⌘.
From a local workspace, choose **Open this repository in a new window**
in the command palette to compare two changes or views side by side.

A second view of a checkout sees the same files and repository history.
Each window has its own tabs, selection, dialogs and undo preview. Use a
separate jj workspace if you need independent working copies. Preferences,
recent projects, pinned entries and local review notes are shared. The
overview includes permanent local checkouts open in other windows.

Quit with the windows open to restore their local tabs and positions on
the next launch. Each window opens its active repository first. Jiji
then opens the other local tabs one at a time, starting with the nearest
tabs. It checks each working copy and starts watching it for changes.

Closing one window while another is open removes the closed window
from the saved session. A running auto-land watch belongs
to its window. Closing that window stops the watch after the current
round. Check the saved job before resuming. Demos, empty tabs and SSH
sessions are temporary. Desktop control and the MCP navigation tools
target the front window and keep the target fixed during a request.

On macOS, right-click Jiji in the Dock to open a new window, show the
repository list or reopen a recent local project. Stars identify pinned
repositories. If a project is already open, its window comes forward.

## Keyboard shortcuts

Press **⌘/** or choose **Keyboard shortcuts** from Help, Settings or
the command palette. Filter by action, group or key. Click a key, or
press Return with a search term to change the first match. Press the
new combination to save it immediately. Escape cancels recording.

Pick a letter or digit with optional modifiers. Window shortcuts need
Command or Control so typing in a text field still works. Jiji reports
collisions and protects standard text-editing shortcuts. **Reset**
restores a single default. **Reset all** clears the overrides. The
standard controls listed at the bottom stay fixed.

## Running jj commands

Open **⌘K** and type `jj log -r '::@'` or search for **Run a jj command**.
Press Return to inspect the command and its working directory, then use
**Run** or Return to execute. Search for **revsets**, **templates** or
**tutorial** to open the corresponding help command. Jiji uses the
installed `jj` on PATH for this dialog. Most other actions use jj-lib.

This is an explicit command runner. Only run commands and aliases you
trust. The dialog uses quoting for arguments, passes them directly to
jj, and disables the pager and interactive editor. It does not expand
shell variables, pipes or redirections. Use a terminal for interactive
sessions. Output is limited to 64 KiB per stream and two minutes per
command. Closing the dialog stops a running command. Any changes it
already made may remain. Refresh after a failed command if needed.

## Pins and repository overview

Pin a recent repository on a new tab, or run **Pin this repository** from
the palette. Pinned projects stay above the eight ordinary recent entries.
Sibling workspaces with a known default workspace stay together within
each group. Removing a recent row never removes files.

Press ⌘⇧O for an overview of mutable work across open and pinned projects.
The overview reads recorded jj operations, without snapshotting closed
working copies or contacting their remotes. Refresh reloads that recorded
state. **Load more** expands a truncated graph. Filter by repository,
workspace, bookmark, change ID, base or status. **Needs attention** shows
work behind trunk, conflicts, divergence, stale workspaces, undescribed
changes and empty checkouts.

Use ↑ and ↓ to navigate. With an empty filter, → expands a stack and ←
collapses it. Return opens the selected change in a nearby workspace.
Click a file to see it in the diff, or copy all its paths from the header.
Rebase and Abandon open plans for the selected change or the whole stack when its title is selected.
Jiji checks the stack again before showing a multi-change plan.

Choose **Review stack** or press ⌘⇧R for [local review
progress](local-review.md) at each recorded revision. Use ↑ and ↓ in
the review list, Return to open a review and Esc to return to the files.
This check runs on demand and stops when you leave the stack.

Run `jiji overview [FILTER] [--attention] [--more 1000] [--json]` for
one repository. Add `--reviews` for human review progress, or
`--reviews --agent NAME` for a particular agent. These flags read the
recorded revisions without snapshotting working copies. The JSON includes
the full commit ID, ledger version, coverage, lost marks, open and stale
note counts, and next pending path for each matching change. MCP's
`overview` tool accepts `offset`, `limit` and `reviews`. When requested,
coverage is for the agent named at server startup.

## Drag in the graph

- Drag the `@` handle to edit another mutable change. Uncommitted work
  stays with the previous change. Dragging the rest of the row keeps the
  usual rebase behavior.
- Drag a local bookmark to move it. A conflicted bookmark appears at each
  candidate. Drop on the chosen row to resolve it. No remote is changed.
- Select a range with Shift-click or Shift plus an arrow. Drag a selected
  row to open a rebase preview with the destination already picked.
- Drag a file from the tree or the **Checked edits** handle in Split to
  another mutable change. Dragging a checked file carries all current
  picks, including individual lines. Check the plan and press `⌘Enter`
  to apply it. Escape cancels a drag or closes the plan.

A refresh during a drag invalidates the drop if the repository operation
has changed. Undo is available from the bottom bar or with `⌘Z`.

## Tags

Choose **Manage tags** in the palette, use a change’s context menu,
click a tag on the graph, or open Tags from Bookmarks. The search box
includes tags outside the current graph. Enter a new name to create a
lightweight tag or choose Manage to act on an existing one. Check the
selected commit, then confirm. A tag can make that commit and its ancestors
immutable under jj’s default rules.

Remote targets reflect the last sync. Fetch first if in doubt. Publishing
creates a missing tag and refuses to overwrite an existing release. Deleting
locally leaves published copies in place. **Delete everywhere** names each
tracked destination and checks its expected commit. Untracked copies stay
in place. If only some remotes succeed the local tag stays and the dialog
reloads. Check each remote before retrying. Undo cannot reverse a push or
guarantee recovery of a Git signature or annotation.

## Running jj formatters

Select a change or extend the selection with Shift. Use **Run formatters**
in the palette, the change menu or the range toolbar. Check the root,
commands, patterns and descendant count. Click Run formatters or use
Command-Return to execute. Only run tools you trust in projects you trust.
Jiji runs each program with your permissions in the workspace root.

For instance, in a jj config on a machine with rustfmt on the app’s PATH,
this passes each changed Rust file through rustfmt on standard input.

```toml
[fix.tools.rustfmt]
command = ["rustfmt", "--emit", "stdout", "--edition", "2024"]
patterns = ["glob:'**/*.rs'"]
```

Jiji uses jj-lib to propagate fixes through descendants. Tools run in name
order and support `enabled`, `$path`, `$root`, `line-range-args`, the older
`line-range-arg` and `run-tool-if-zero-line-ranges`. A failed command leaves
that file version unchanged and appears in the report. Up to four files
run concurrently, with a minute per tool and a 16 MiB limit per stream.
Stop or close the dialog to cancel an ongoing run. Successful changes make
one undo step. A clean run writes no formatter operation. If files, the
operation or the tool definitions change during preview or execution,
reopen the dialog and check the new inputs. Undo cannot roll back a program’s
own side effects.

## Finding a regression

Open **Bisect** from the palette, a change’s menu or a range toolbar.
For a selection, Jiji preloads the oldest commit as Good and the newest
as Bad. With one change Good defaults to `trunk()`. The search assumes
the problem persists once introduced. A custom range like `main..@`
takes precedence. Its heads are assumed bad and the parents of the
range’s roots good.

Each step checks out a fresh tree in a temporary folder. The original
working copy, bookmarks and workspace list stay put. Test manually
with Terminal, then choose Good, Bad or Skip. Alternatively enter a shell
test and choose **Run once** or **Run to end**. For instance, in a trusted
project that uses Cargo, try `cargo test --locked regression_name`.

- Exit 0 means Good, 1–124 mean Bad and 125 skips. Any other code,
  a signal, cancellation or a ten-minute timeout stops without a decision.
  This includes shell reports of a command that could not run or a child
  killed by a signal. Review the output, particularly if setup failed.
- Your shell command runs with your permissions in the temporary tree.
  It can access other files and the network. This folder has no jj
  or Git metadata, installed dependencies or untracked files. Scripts
  that need those inputs must handle setup themselves. The full commit
  ID is in `JIJI_BISECT_COMMIT`.
- Show diff pauses in the graph. Use the Bisect button to return.
  Back retracts a decision. The graph labels correspond to exact commit
  versions. Skips near the boundary can leave more than one suspect.
- Each step discards the preceding folder including edits. **Keep folder**
  leaves it in temporary storage. Copy important files elsewhere. Closing
  the tab also releases the tree. The search and decisions are saved
  locally per workspace, except in the demo. Commands and output are
  never saved. Resume in the palette after restarting. **End search**
  forgets the checkpoint.

## Suggesting a description

Use **Describe change** or **Edit description** in the palette to type
a message. Either search finds the editor. To get a suggestion, choose
**Generate description** in the palette or Suggest in the editor.
Jiji prepares a local title from the change’s paths and statuses.
No sign-in is required. **Use in editor** replaces the draft
in a single undoable edit. Review and save with Command-Return. Suggestions
are tied to the exact commit they describe. If the diff changes, generate a
fresh suggestion. A hand-written description can be saved across file edits
as long as nobody changed the description itself.

You can also choose optional providers. Click to enable them in the order
Jiji should try them. Click again to remove one. Jiji remembers that order
on this machine. The first successful reply wins. If the providers fail,
the local summary stays available. Each attempt has a 75-second timeout.
No provider runs from opening the palette, selecting a change, or editing
a draft.

- The macOS app can use the [on-device language model](https://developer.apple.com/documentation/foundationmodels/generating-content-and-performing-tasks-with-foundation-models)
  on supported Macs with Apple Intelligence available. The bundled helper
  is optional for source builds. A plain Cargo build omits it.
- [Codex CLI](https://developers.openai.com/codex/noninteractive/) and
  [Claude Code](https://code.claude.com/docs/en/cli-reference) use your
  existing command-line installations and accounts. Install and authenticate
  the CLI separately. Jiji invokes non-interactive commands in an empty
  temporary directory. Codex runs in read-only, ephemeral mode without
  user config. Jiji sets [Codex options](https://developers.openai.com/codex/config-reference/)
  to disable the shell, image viewer, web search, subagents, apps,
  plugins, hooks and goals. If the installed CLI rejects those options,
  Jiji moves on to the next provider. Claude runs with built-in tools,
  slash commands, hooks and session persistence disabled. Jiji does not
  configure your accounts.

Read the entire sample before choosing **Send sample and generate**.
Each enabled CLI in the fallback order may send this input to its service
and incur charges. The visible prompt contains up to 5,600 UTF-8 bytes
with paths and a sample of added and removed lines. Choose Names only to
omit patch lines. Jiji skips some likely credential paths and lines, but
names and content can still contain secrets. Use only the local summary
for sensitive work. `JIJI_OFFLINE=1` disables both external CLIs.
