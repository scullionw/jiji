# Open a repository over SSH

Choose **SSH…** on Welcome, **File → Open Remote Repository…**, or type
**open remote** in the command palette. Enter a trusted SSH host or
`user@alias`. Use a host that already works with key-based, noninteractive
OpenSSH and whose host key you have verified.

1. Enter an absolute folder or a path relative to your home directory on
   the host. Leave it blank for home. Press Enter or choose **Browse**.
2. Follow subfolders, use **Up**, or enter another path. A jj workspace
   offers **Connect**. A plain Git checkout offers to initialize jj.
   Initializing a fresh folder creates both `.git` and `.jj` and records
   existing files on that machine. Review the folder before confirming.
3. The status bar names the host and platform. **Disconnect** keeps the
   last graph and loaded diff. **Reconnect** restores the session and
   synchronizes the selected repository. You can also find these commands
   in the palette.

Jiji keeps remote folders in their own recents. Remove one with the × in
the remote browser. Starting the app never reopens SSH connections.
Suggestions include literal `Host` aliases in `~/.ssh/config`. Enter any
other alias directly. The [OpenSSH client](https://man.openbsd.org/ssh)
reads your configuration, including port, identity and jump host settings.
Jiji sets [batch mode and strict host key checking](https://man.openbsd.org/ssh_config)
and disables agent, port and X11 forwarding, shared control sockets and
local commands. Configure unusual ports or hostnames in SSH config. An
agent on the client can authenticate the connection.

## First connection

The simplest setup is a compatible `jiji` on the remote **noninteractive**
PATH. Jiji starts `jiji remote serve` with a private pipe for this connection.
It never opens a listening port. Keep the helper and desktop on the same
release. Older alpha helpers can reject new operations such as saving a
description across file edits. You can check the setup from a terminal.

```sh
jiji remote browse build-box
jiji remote browse build-box "projects/service" --json
```

In a stable release containing a helper manifest, if connecting fails
because `jiji` is missing, choose **Find matching helper…**. Check the
detected host and digest, then choose **Install and browse**. The signed
client contains the SHA-256 values for its own release. It downloads only
the selected host binary from that release. The release workflow builds
for Linux x86-64 and ARM64, Windows x64, and Apple Silicon. The Linux
helpers link musl statically and need no system glibc. Hosts need an
[SFTP subsystem](https://man.openbsd.org/sftp) and either `sh` with
`sha256sum` or `shasum`, or Windows PowerShell. The login shell can be fish
or tcsh. The desktop skips release downloads when offline.

For a source build or another platform, build the helper **for the host**
and use a trusted digest. The client accepts a standalone `jiji-ssh` or the
matching `jiji` CLI. Add `--windows` for Windows hosts.

```sh
cargo rustc --release --locked -p jiji-core --bin jiji-ssh -- -C strip=symbols
SHA256=$(shasum -a 256 target/release/jiji-ssh | cut -d" " -f1)
jiji remote install build-box --from target/release/jiji-ssh --sha256 "$SHA256"
```

Jiji verifies the local bytes, uploads to a staging folder and renames
the finished directory under `.local/share/jiji/helpers/<sha256>` in the
host's home. SFTP and SSH must agree on the home directory. Existing
helpers stay in place. A local receipt under `ssh-helpers` selects the
binary for that alias. Jiji checks the remote digest before starting it,
including on reconnect. Use `jiji remote use-path build-box` to forget the
selection. That command leaves host files alone.

## What runs where

The host reads its own jj config, snapshots files, runs graph operations
and supplies immutable diff pages. Jiji checks for changes every three
seconds and avoids transferring unchanged snapshots. Search reads unloaded
files in batches. File history, in-app text editing, stack rewrites, local
bookmarks and tags, conflict choices, operations and undo use the same
workbench. Only connect to systems and repositories you trust.

Review marks and note bodies stay in the client's [local ledger](local-review.md).
The host supplies patch fingerprints. Saving feedback sends a revision
identity check. The client namespaces the ledger by SSH alias and shared
repository, so using two aliases creates two ledgers.

A write is pinned to the connection and the operation on screen. A lost
reply can mean **the write already succeeded**. Jiji stops the session and
never retries the write. Reconnect and inspect the graph and operation log
before deciding what to do next.

Use a local checkout or a terminal on the host for publishing and Git
network commands, adding workspaces, hiding or restoring changes, command
execution, external merge tools, generated descriptions, formatter runs
and bisect. Remote tabs disable local file manager, editor and terminal
actions. The protocol caps each message at 96 MiB and limits one exchange
to 90 seconds.
A login script printing to standard output can break the protocol. Make
its greetings conditional on an interactive shell.
