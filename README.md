# Jiji

A desktop workbench for [Jujutsu](https://github.com/jj-vcs/jj) (`jj`).
Split a working copy into a stack, review the edits and land the stack
one change at a time.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/workbench-dark.png">
  <img alt="Jiji showing the jj repository: the change graph on the left, a change's diff on the right" src="docs/images/workbench-light.png">
</picture>

**[macOS](https://github.com/scullionw/jiji/releases/latest/download/Jiji_darwin_aarch64.dmg)** (Apple Silicon, signed and notarized) · **[Linux and Windows alphas](docs/platforms.md)** · [Website](https://jijiworkbench.com) · [Changelog](CHANGELOG.md)

Jiji draws the change graph and the selected diff side by side with
[GPUI](https://www.gpui.rs). It uses jj-lib to read your repository,
revset aliases, immutable heads and merge tools. Keep a terminal open
alongside it. The graph follows the changes you make there.

**This page describes the development branch.** To try the
[unreleased features](CHANGELOG.md#unreleased), including the disposable
demo, [get an alpha](https://github.com/scullionw/jiji/releases/tag/alpha)
or [build from source](#building-from-source). The Mac download above
and Homebrew cask track the stable release.

Jiji is [in alpha](#status). All jj features are free. A one-time
license unlocks color themes.

[Network defaults](#network-and-privacy) · [Large-repository benchmark](docs/launch-review.md)

## Try it locally

Choose **Try Demo** on a new tab. Metro is a temporary jj repository.
Its working copy mixes a schedule change with a time formatting fix.
You can try it offline without an account.

1. Choose **Split** or press `X` with the graph focused.
2. Check **Hunk 2** in `schedule.js`, describe the time fix and choose
   **Commit selected**.
3. Inspect the new change in the graph, then choose **Undo** in the
   status bar or press ⌘Z to put the two edits back together.

Close the tab and choose **Resume Demo** to pick up where you left off.
Closing the window discards the demo.

For a second pass, press ⌘⇧R and mark part of a change as reviewed.
Edit another hunk and see which decisions survive. Use ⌘K for commands
and ⌘/ to look up shortcuts. On Linux and Windows use Ctrl in place of ⌘.

Choose **Walk through landing a stack** from the welcome screen, Metro's
status bar or the command palette, or run [`jiji demo`](docs/cli.md#try-a-stack-offline).
Follow a two-request stack from a failed check to a verified landing.
Press ← or → to step through the run and ↑ or ↓ to inspect either patch.
On the first step, press O to see the original mixed change.
The walkthrough uses Git on PATH and a fresh local remote. Pull requests
and CI are simulated. Your current tab and any Metro edits stay intact.

## What it does

- **Read history.** A dense graph of your stacks on trunk, lenses for
  your work, your team's bookmarks, or any revset, and a keyboard-driven
  command palette. With the graph focused, press `D` to describe, `N` for a new
  child, `E` to edit, `M` to merge, `B` to bookmark, `R` to rebase, `X` to split,
  `S` to squash, `A` to abandon or `V` for evolution.
- **Review diffs.** Unified or split, with syntax highlighting, expandable
  context, soft wrap, a read-only view that ignores whitespace, a file
  tree, combined diffs across a stack, a change's evolution
  (`jj evolog`), and line annotation (`jj file annotate`). Press ⌘⇧B to
  hide the graph and files for a wider diff. Press ⌘F to find text or a
  filename. With the diff focused, `[` and `]` jump between files.
  Hold Option to jump between hunks.
  Use ⌘+ and ⌘− to resize the diff text, and ⌘0 to reset it.
- **[Review offline](docs/local-review.md).** Mark individual files and
  hunks, leave notes, filter to unreviewed work and split it into its own
  change. Press ⌘⇧O and choose **Review stack** to see which files need
  another look. Follow moved lines with ⌥M, or press ⌘⇧I for file history,
  pinned comparisons, rich previews and working-copy edits. Share the
  same review with the CLI or an [MCP client](docs/local-review.md#mcp-over-stdio).
  [Export a standalone review](web/README.md) to open in a browser.
- **Rewrite directly.** Describe, new, edit, squash, split down to single
  lines, abandon, and revert. Preview which ancestors will absorb edits
  and what stays behind. Drag a change onto a new parent to rebase it.
  Shift-drag to review a squash and choose which edits to move.
  Shift-click along a stack to review several changes together.
  Press `R` to move the selection, `S` to combine it into the oldest change,
  or `A` to abandon it. Rebase onto a new parent or insert the selection
  before or after another change. Merge branches with a change that has
  several parents (`jj new A B`). Keep both copies of a divergent change
  by giving one a fresh change ID. Undo a rewrite from the status bar or
  restore any point in the operation log. Use **Hide Change** to put aside
  unpublished work and **Operations → Hidden changes** to recover it later.
- **Switch workspaces.** Open a workspace in a tab from the command palette
  or click its name in the graph (`review@`, for example). Operations lists
  the workspace for each rewrite. If you need to undo in another workspace,
  the status bar offers to open it.
- **[Find a regression](docs/navigation.md#finding-a-regression).** Run a
  bisect by hand or with a test command in disposable checkouts. Review
  the first failing change without switching your working copy.
- **Resolve conflicts.** Pick a side for each text conflict, keep both in
  order, or restore the base. Apply one file at a time and leave other
  regions open. Whole-file choices and external merge tools are available too.
- **Publish stacks.** Push a stack as one GitHub PR per change (stacks made
  with [jjpr](https://github.com/michaeldhopkins/jjpr) are recognized), inspect
  failing checks, follow reviews, land one round, or let auto-land merge
  the whole stack. Every landing is checked against trunk before anything
  local is rewritten, and a stack can be linked as one of GitHub's own
  stacked pull requests.
  Build on a teammate's untracked branch to target it with your bottom PR.
  Publish leaves their branch alone. Land and Ship wait for it to land.
  If jj records a new operation after you preview Publish, Land or Ship,
  review the plan again before confirming. Even saving a file can do this.
  [Forge support](docs/forges.md) also covers dependent requests on
  GitLab, Codeberg and Cursor Origin, plus a separate Gerrit workflow.
- **Work over [SSH](docs/ssh.md).** Browse folders on a trusted host and
  open a remote tab. Your repository and checkout stay on the host. Your
  review notes stay on this machine.
- **Use the terminal too.** The [CLI](docs/cli.md) runs the same stack
  engine through `jiji status`, `jiji publish`, `jiji land` and
  `jiji watch`. [Call Jiji from jj and Git](docs/terminal-tools.md)
  to diff, split and resolve conflicts.

Open a plain Git repository and Jiji offers to set jj up in it, the way
`jj git init --colocate` does. Git keeps working alongside it.

## Install

On macOS, download the DMG above. New versions download in the
background and wait for you to click "Restart to update".

- The signed stable download is for macOS on Apple Silicon.
- Windows and Linux are **alpha only**. Run [Windows x64 Setup](docs/platforms.md#windows)
  to install Jiji for your account and launch it from Start. On
  [Ubuntu or Fedora](docs/platforms.md#linux), install the package for
  x86-64 or ARM64 and open Jiji from the applications menu.
  [Get the installer and verify its signature](docs/platforms.md).
  Both the desktop and CLI are included. Updates are manual.
- Intel Macs can run [0.5.0](https://github.com/scullionw/jiji/releases/tag/app-v0.5.0),
  the last build made for them.
- Supported on the current macOS release and the one before it. Older
  systems back to macOS 12 can open it, untested.
- `git` must be on your `PATH` for fetch and push, as with `jj` itself.
- Most operations use the embedded jj-lib 0.48. Install the `jj` CLI for
  raw commands and Gerrit operations.

### Homebrew on Apple Silicon

The repository doubles as a
[Homebrew tap](https://docs.brew.sh/How-to-Create-and-Maintain-a-Tap)
when `Casks/jiji.rb` is on the default branch. The cask installs the
signed stable DMG. Features under Unreleased require a development build.

```bash
brew tap scullionw/jiji https://github.com/scullionw/jiji
brew install --cask scullionw/jiji/jiji
```

### Command line

On macOS, choose **Install jiji command-line tools** in the command
palette. The Ubuntu and Fedora packages put `jiji` in `/usr/bin`.
Windows Setup adds it to your PATH by default. Open a new terminal
after installation. To build just the CLI from source, run

```bash
cargo install --path crates/jiji-cli --locked
```

You can have both. The one whose folder comes first on your `PATH` runs,
and `which -a jiji` lists them in that order. The Cargo one does not update
with the app.

```bash
jiji .                   # Open this repository in the app
jiji stacks              # Published stacks; --all includes local work
jiji status              # Current stack, PRs, and landing readiness
jiji publish --dry-run   # Preview pushes and PR updates
jiji publish             # Push and create/update the stack's PRs
jiji land                # Land one round and reconcile merged work
jiji watch               # Auto-land until finished; Ctrl-C stops safely
```

Every stack command takes `-R PATH`, `--json`, and an explicit head
bookmark. See [docs/cli.md](docs/cli.md) for authentication, review
commands, hidden work, dry runs, and exit codes.

## Network and privacy

Jiji has no telemetry or analytics. New installs open repositories
locally. In Settings you can opt in to the following background activity.

- **Git remotes.** Check branch tips without fetching, or fetch on open
  and every 5, 15 or 30 minutes. Existing saved fetch intervals still
  apply. With automatic checks off you can check or fetch manually.
- **Pull requests.** Load requests on open with saved credentials.
  For a single repository, choose **Use saved login or CLI** in
  Publish. See [forge credentials](docs/forges.md) for the keychain,
  environment variables and CLI lookup order.

Clone, fetch, push, request actions, SSH sessions, active watches and
external tools can contact other machines. The Mac app checks GitHub
Releases for updates. If you enter a license key it checks that key with
[Polar](https://polar.sh) at most once a day.

Local review and the default description suggestion work offline.
[Optional description providers](docs/navigation.md#suggesting-a-description)
can send the displayed sample to a service when you ask. Review the input
before sending it. Keep exported review files private if they contain
private code.

## Status

Jiji is alpha software. Start with a disposable project. Inspect local
history rewrites in Operations or `jj op log`, and use Undo to recover
a previous state. Undo cannot retract a push, undo a remote merge, restore
an arbitrary external command's effects or recall data sent to a service.

## Related projects

Other jj front ends include [JayJay](https://github.com/hewigovens/jayjay)
and [gg](https://github.com/gulbanana/gg) (desktop),
[jjui](https://github.com/idursun/jjui) and
[lazyjj](https://github.com/Cretezy/lazyjj) (terminal),
[VisualJJ](https://www.visualjj.com) and
[Jujutsu Kaizen](https://github.com/keanemind/jjk) (VS Code).
Jiji combines local review with [stack publishing and landing](docs/cli.md).
When a check fails, you can resume a saved plan, verify the merge on
trunk and rebase the remaining changes.

## Building from source

On macOS, install a current stable Rust toolchain and Xcode's command
line tools. The app bundle can also include an optional Swift helper for
Apple Intelligence. See the [alpha build instructions](docs/platforms.md)
for Linux and Windows.

```bash
cargo run --release --locked -p jiji-desktop  # the app
cargo run -p jiji-cli -- --help   # the CLI
cargo test --workspace
scripts/bundle.sh                 # target/release/bundle/Jiji.app
```

| Crate | |
|---|---|
| `jiji-core` | Repository state and every mutation, on jj-lib. |
| `jiji-forge` | Forge clients, publishing, landing and auto-land. |
| `jiji-cli` | The `jiji` command. |
| `jiji-desktop` | The app, drawn with [GPUI](https://www.gpui.rs). Its [README](crates/jiji-desktop/README.md) covers the layout, the design rules and how to test it. |

The [review benchmark and comparison](docs/launch-review.md) document
the workloads, limits and timings. Run `python3 scripts/bench-review.py`
to reproduce the backend checks.

See [CONTRIBUTING.md](CONTRIBUTING.md) for contributions (small, focused PRs
are strongly preferred) and [RELEASING.md](RELEASING.md) for the release flow.

## License

[FSL-1.1-MIT](LICENSE): the source is available, and you can use, modify, and
redistribute it for anything except a competing commercial product. Each
release becomes MIT two years after it ships.

Jiji is free to use. A one-time license (from $15) unlocks the color themes
and funds development. Everything else works without one.
