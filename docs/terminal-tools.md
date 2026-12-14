# Use Jiji as a blocking tool

The terminal waits for one independent comparison window. That process
doesn't reopen tabs, take a working-copy snapshot, or contact a forge.
Make sure `jiji --help` lists `tool`. The app bundle includes everything
needed. With a standalone CLI, place `jiji-desktop` next to it, install
Jiji in /Applications or set `JIJI_DESKTOP` to the executable.

## Copy the tool definition

Run `jiji config` for jj or `jiji config git` for Git. Paste the output
into your user configuration. Each defines a tool named `jiji`. Neither
changes your existing defaults. Replace an existing definition of the
same name. The command works outside a repository and only prints text.

The generated command calls `jiji` on PATH. To use a particular build,
pass `--program "/path/to/jiji-desktop"`. In the desktop, **Settings →
Command line → Copy jj config** or **Copy Git config** uses the path
of that copy of the app. Copy again if you move it.

For a read-only comparison you can also use `jiji LEFT RIGHT` with
two existing file or directory paths. Use `jiji tool diff -- LEFT RIGHT`
for names that could be parsed as commands or options. Editing requires
an explicit tool command.

## Jujutsu

`jiji config` prints this table.

```toml
[merge-tools.jiji]
program = "jiji"
diff-args = ["tool", "diff", "--", "$left", "$right"]
edit-args = ["tool", "split", "--", "$left", "$right"]
merge-args = ["tool", "merge", "--path=$path", "--", "$base", "$left", "$right", "$output"]
```

```sh
jj diff --tool jiji
jj split --tool jiji
jj diffedit --tool jiji
jj resolve --tool jiji
```

Select files, hunks or individual lines to keep. Leave some edits unchecked.
**Keep selected** checks both input trees and updates jj's temporary right
tree. With `jj split`, checked edits go into the first revision and
unchecked edits go into the second. **With `jj diffedit`, unchecked edits
are removed from the target revision.** Escape cancels the selection.

Use this editor only with disposable input directories. A direct
`jiji tool split LEFT RIGHT` can replace or remove files under RIGHT.

A merge can keep an entire side, use a result for each conflict region,
or use a manual text draft. The draft starts at the three-way merge with
markers. Press Esc in **Edit result** to return to region picks. Reopen
**Edit result** to continue the draft or accept it as the resolution.
Pressing Esc again from region picks cancels the merge.

Use N and P to move between regions, 1 and 2 to choose a side, B for
both or 0 for base. A clean merge shows the diff against base. Some
callers, including jj, treat an empty or unchanged output as a cancellation.

## Git

After adding the output of `jiji config git`, open the whole comparison,
one file at a time or a conflict.

```sh
git difftool --tool=jiji --dir-diff --no-symlinks
git difftool --tool=jiji --no-prompt -- path/to/file
git mergetool --tool=jiji
```

For a one-off command, no Git config changes are needed.

```sh
git -c 'difftool.jiji.cmd=jiji tool diff -- "$LOCAL" "$REMOTE"' \
  difftool --tool=jiji --dir-diff --no-symlinks

git -c 'mergetool.jiji.cmd=jiji tool merge -- "$BASE" "$LOCAL" "$REMOTE" "$MERGED"' \
  -c mergetool.jiji.trustExitCode=true mergetool --tool=jiji
```

Use `--no-symlinks` to have Git copy working files. Jiji treats symlinks
as links. The three-way editor requires three regular inputs and a
separate output. Git handles deletion conflicts itself.

## Controls and limits

- ⌘F searches the comparison. Enter and ⇧Enter move between matches.
  Tab moves between controls. In split mode, ⌘I selects the remaining
  untouched files and clears previous picks.
- Accept (⌘Enter) returns 0 after the output is written. Cancel, closing
  the window or quitting returns 1 for editing tools. A read-only diff
  returns 0 on close. An invalid input or failed write returns 2.
  A stale input aborts the write. The parent command may translate
  nonzero codes to its own error.
- A blocking tool holds both inputs in memory. It accepts 256 MiB of
  contents combined and 50,000 entries per side, with UTF-8 paths.
  Inline text diffs allow 1 MiB per file side and 100,000 displayed
  lines across the comparison. Binary and oversized files support whole
  selections. File and directory substitutions may require another
  editor. A split cannot run on a tree containing Git or jj metadata.

After building with `cargo build --locked --release -p jiji-desktop --features headless`,
run `python3 scripts/test-tools.py` to exercise the windows and return
codes on disposable repositories. Install jj to include its actual
diff, split and resolve commands in the test.
