# Jiji

A desktop workbench for [Jujutsu](https://github.com/jj-vcs/jj) (`jj`) repositories.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/workbench-dark.png">
  <img alt="Jiji showing the jj repository: the change graph on the left, a change's diff on the right" src="docs/images/workbench-light.png">
</picture>

**[Download for macOS](https://github.com/scullionw/jiji/releases/latest/download/Jiji_darwin_aarch64.dmg)** (Apple Silicon, signed and notarized) · [jijiworkbench.com](https://jijiworkbench.com) · [Changelog](CHANGELOG.md)

Jiji puts jj's model on screen: the change graph, the diff of whatever you
select, and the operation log that makes every rewrite undoable. It is built
on jj-lib, so it reads your repo and your `jj` config (revset aliases,
`immutable_heads()`, merge tools) exactly the way the CLI does, and it keeps
up with whatever you do in a terminal alongside it. It is a native app: one
Rust program, drawn with [GPUI](https://www.gpui.rs), with no web view.

## Try it locally

Choose **Try Demo** on a new tab. Metro is a temporary jj repository with
two branches, a stack and a working copy that mixes a schedule change with
a time formatting fix. Press `X`, select just the formatting hunk in
`schedule.js`, describe it and split. Undo from the status bar or look
through Operations. Changes in the demo survive closing its tab and are
discarded when you quit. No GitHub account or network is needed.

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
- **Work over [SSH](docs/ssh.md).** Browse folders on a trusted host and
  open a remote tab. Your repository and checkout stay on the host. Your
  review notes stay on this machine.
- **Use the terminal too.** The `jiji` CLI runs the same stack engine:
  `jiji status`, `jiji publish`, `jiji land`, `jiji watch`. See
  [the CLI guide](docs/cli.md).

Open a plain Git repository and Jiji offers to set jj up in it, the way
`jj git init --colocate` does. Git keeps working alongside it.

## Install

Download the DMG above. Jiji updates itself: a new version downloads in the
background and waits for you to click "Restart to update".

- The signed stable download is for macOS on Apple Silicon.
  [Linux and Windows beta builds](docs/platforms.md) include both the
  desktop and the CLI.
- Intel Macs can run [0.5.0](https://github.com/scullionw/jiji/releases/tag/app-v0.5.0),
  the last build made for them.
- Supported on the current macOS release and the one before it. Older
  systems back to macOS 12 can open it, untested.
- `git` must be on your `PATH` for fetch and push, as with `jj` itself.
- The `jj` CLI is optional. Jiji embeds jj-lib 0.48, so repositories and
  config stay compatible with `jj` 0.48.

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

Install the `jiji` command from the app (command palette: **Install jiji
command-line tools**), or build it without the desktop app:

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
- **GitHub.** Load PRs on open with saved credentials. To use a login
  just for the current repository, choose **Use saved login or gh CLI**
  in Publish. Tokens entered in Jiji are kept in the macOS Keychain.

Clone, fetch, push, PR actions, active watches and external tools can
contact remotes when you request them. The app also supports the following.

- **Updates.** A check against this repository's GitHub Releases.
- **Licensing.** Only if you enter a license key: validation with
  [Polar](https://polar.sh), at most once a day.

## Status

Jiji is alpha software. It is meant for people who already know `jj` well
enough to sanity-check what a GUI does before trusting it with important
work. Every mutation goes through jj's operation log, so `jj op log` and
`jj undo` work on anything Jiji did.

## Related projects

jj has a growing set of front ends: [gg](https://github.com/gulbanana/gg)
(desktop), [jjui](https://github.com/idursun/jjui) and
[lazyjj](https://github.com/Cretezy/lazyjj) (terminal),
[VisualJJ](https://www.visualjj.com) and
[Jujutsu Kaizen](https://github.com/keanemind/jjk) (VS Code). Jiji's focus is
a diff-first desktop workbench with stacked-PR publishing and landing built
in.

## Building from source

Jiji is one Cargo workspace, all Rust: you need a current stable toolchain
and Xcode's command line tools.

```bash
cargo run -p jiji-desktop         # the app
cargo run -p jiji-cli -- --help   # the CLI
cargo test --workspace
scripts/bundle.sh                 # target/release/bundle/Jiji.app
```

| Crate | |
|---|---|
| `jiji-core` | Repository state and every mutation, on jj-lib. |
| `jiji-forge` | Publishing, landing and auto-land against GitHub. |
| `jiji-cli` | The `jiji` command. |
| `jiji-desktop` | The app, drawn with [GPUI](https://www.gpui.rs). Its [README](crates/jiji-desktop/README.md) covers the layout, the design rules and how to test it. |

See [CONTRIBUTING.md](CONTRIBUTING.md) for contributions (small, focused PRs
are strongly preferred) and [RELEASING.md](RELEASING.md) for the release flow.

## License

[FSL-1.1-MIT](LICENSE): the source is available, and you can use, modify, and
redistribute it for anything except a competing commercial product. Each
release becomes MIT two years after it ships.

Jiji is free to use. A one-time license (from $15) unlocks the color themes
and funds development. Everything else works without one.
