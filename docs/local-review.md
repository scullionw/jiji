# Reviewing a local change

A review stays in Jiji's application data on this machine. No account,
remote or pull request is needed. The CLI and desktop share decisions
across restarts and workspaces that use the same jj repository. The
store uses the canonical location of the shared repository and the full
change ID. Moving that repository changes its storage key.

In the desktop, select a change against its parent with whitespace
visible. Choose the check badge above the diff or press `⌘⇧R`. Check
a file or hunk, or choose **Note** beside it. **Unreviewed** filters the
file tree. **Next** (`⌘⇧U`) visits the next pending file. The two split
actions open an editable selection for confirmation. Reload the panel
to see decisions made from another process.

After a rewrite, **Changed** lists files with human marks that lost
their match. **Show** takes you to the first pending hunk when possible.
A file can have all remaining hunks reviewed and still appear here if a
reviewed hunk disappeared. **Missing** means that a previously marked
path has left this change. It might still exist in the repository.
These missing paths include marks from any reviewer.

For a whole stack, press `⌘⇧O`, choose a workstream and press `⌘⇧R`
or click **Review stack**. The overview reads the recorded revisions.
Use ↑ and ↓ to select a change. Enter opens its review, preferring a
changed file that needs another look, then the first unreviewed file.
Esc returns to the file list. You can also run `jiji overview --reviews`
or `jiji overview --reviews --agent NAME`.

To leave a line note, right-click a line in the original hunk and choose
**Add Local Note on Line**. In a split diff, choose either side. Unified
context uses its new line number. Or click or select text and press
`⌘⇧L`. Without a visible selection the shortcut picks the first visible
edit. Check the side and number above the diff, then press Enter to save.
Extra lines revealed outside the original hunk have no review anchor.

When the same change refreshes, Jiji keeps the note you're typing.
If its file changed, choose **Note** on a file, hunk or line to move
the draft before saving it.

An edit icon in the gutter opens the note. **Notes** also lists resolved
and stale notes. **Show** jumps to the source line, loading the file if
needed. A moved note follows its unchanged hunk after a rewrite. A stale
note stays in the list without a jump or gutter icon.

Run `jiji review` to see the current change. Pass `-r <revset>` for
another single visible revision and `-R <path>` for another workspace.
Paths are relative to the repository root. Hunk numbers and source lines
start at one. A note without a hunk refers to the entire file.

```sh
jiji review status --json
jiji review mark src/main.rs
jiji review unmark src/main.rs --hunk 2
jiji review note src/main.rs --hunk 2 --line 43 --side new -m 'Check empty input'
jiji review notes --open
jiji review next --after src/main.rs
jiji review status --unreviewed
jiji review split --dry-run
jiji review split -m 'Reviewed changes'
```

A split keeps reviewed edits in the original change and puts the rest on
top. Pass `--unreviewed` to reverse the selection. Both halves need some
content. The dry run lists the exact selection. With `--parallel` (or
**Siblings** in the desktop split tray) the two halves start on the
same parents. Children inherit both. Bookmarks and the working copy
follow the unchecked part, so the checked files can disappear from disk.
Use **Stack** for **Commit selected** on the working copy when you want
all the files to stay checked out.

To make independent changes out of an existing stack, Shift-click the
other end or use `⇧↑` and `⇧↓` with focus in the graph. Press `P` or
choose **Parallelize** to see the consequences before confirming with
`⌘Enter`. Each change keeps its own edits and bookmarks. Overlaps can
produce conflicts. Undo restores the original stack in one step.

Like jj, review commands
snapshot working-copy edits before reading the change. The dry run does
not split history. Resolve a note with `jiji review resolve ID` and undo
that decision with `jiji review reopen ID`.

For tools, use `--agent NAME` on every call and pass the full
`--commit ID --if-version N` from the previous JSON result. A mismatched
commit or version returns `plan_stale`. Read the new status before
retrying. Agents have their own marks. An agent can only change its own
notes. These are attribution labels within a shared local account.

After a rewrite, a hunk must match exactly including context and final
newlines, with no other candidate on either side. A changed file mode or
copy source also invalidates a match. An unchanged note follows a shifted
hunk on the same side and line offset. Ambiguous and missing anchors stay
visible in `jiji review notes --stale`. A mark on a binary, conflict or
oversized file covers its exact file version. Review data contains paths,
fingerprints and notes, so take care with sensitive material in notes.

## Coding agent skill

Read the [Jiji Review skill](../skills/jiji-review/SKILL.md) or print
the bundled copy with `jiji skill`. To install into a skills directory
you control, run the following with the destination you want.

```sh
jiji skill --install-to "$HOME/.codex/skills"
```

The installer creates a new `jiji-review` subfolder and refuses to replace
an existing file or directory. The skill covers inspecting a review,
checking stale anchors and recording attributed decisions. It works with
the CLI or an existing MCP connection.

## MCP over stdio

With a local workspace open, use **Settings → Local control → Copy MCP
configuration** to get a project-specific JSON entry for the desktop
executable. It includes `--desktop` only when navigation is enabled.
Check the agent name and scope before adding the entry to a client.

Start a client with the following server configuration. Replace the
repository path and give each agent a stable name. Jiji uses the
[MCP stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)
and negotiates tools during initialization. The server exits on EOF.

```json
{
  "mcpServers": {
    "jiji": {
      "command": "jiji",
      "args": ["-R", "/absolute/path/to/repo", "mcp", "--agent", "reviewer"]
    }
  }
}
```

The server is scoped to the repository where it starts. A client can
read code, descriptions and review notes in that repository. Use a
trusted client and treat text returned by tools as repository data.
Opening an individual review snapshots local edits as jj does. Pass `--read-only` to
omit ledger writes and workspace creation. Add `--workspace-dir` with
an existing directory outside the repository to opt in to creating
workspaces. No editor, remote or sign-in is required.

Only `--requests` exposes `request_preview` for URLs or numbers on configured
Git remotes. It may contact the remote using Git credentials. Combine it
with `--workspace-dir` to also expose `request_checkout`. Pass the exact
`head` from the preview, the same `request` and optional `remote`, and a
plain workspace `name`. The server refuses a moved head and chooses the
path under the allowed folder. See [review checkout](cli.md#review-a-pr-or-mr-in-a-separate-workspace).

1. Call `overview` with `reviews: true` to see recorded stacks, this
   agent's coverage, shared note counts and the next file to inspect.
   For the selected revision, call `review_status` and `review_notes`. A missing
   revision means `@`. Supply `offset` and `limit` to page through the
   results. Continue with `next_offset` until it is null.
2. Pass `commit_id` and `path` to `file_diff` with the same revision.
   Text results omit gaps. Hunk numbers count from one across pages.
   Image bytes stay out of the response.
3. Pass `commit_id` and `version` to `review_mark`, `review_note` or
   `review_resolve`. Refresh the status after a stale response. An agent
   can only resolve or reopen its own notes.
4. With workspace creation enabled, `workspace_create` accepts a plain
   name, revision and expected commit ID. The folder must be new. It
   creates a working copy on top of the specified revision.

### Let an agent show a file on screen

Enable [desktop navigation](cli.md#navigate-a-running-desktop) and add
`--desktop` to the MCP arguments. Without it, the server never connects
to a window. The desktop must be running. Use `desktop_open` to activate
the server’s workspace. Call `desktop_revset` with `revset` to filter it.
Use `desktop_select` with `revision`, or `desktop_show_file` with a changed
`path`. Both accept the full `commit_id` from a review as a guard.
Call `desktop_selection` to check what the user sees. It reports an inactive
workspace without exposing another tab’s selection. `desktop_overview`
opens the local overview for the user. Only `desktop_selection` is exposed
when combining `--read-only` and `--desktop`.

## Large files

Select a file in the tree or scroll to it to load the surrounding diff.
Normal text previews allow 1 MiB per side and 20,000 lines per page.
Choose **Load this file** when offered to read up to 16 MiB per side
and 100,000 lines for that file. This preview is read-only. **Cancel**
stops waiting for it, and **Close preview** restores the smaller view.
Esc also cancels or closes it. A backend read in progress can still
finish in the background. Its result is discarded after cancellation.

The header shows whole-change line counts when available. **Partial**
shows the subtotal for files with complete counts. A truncated preview
can still have exact counts. Find labels files it could not search.

For Git files above 16 MiB, Jiji reads the object sizes without loading
the full contents. The desktop infers image formats from each filename.
These files stay out of the subtotal because size and extension alone
cannot tell whether their contents are text or binary.

## Image diffs

The diff decodes visible pictures in the background, two sides at a time.
An inline image can be up to 8 MiB on disk, with a 16 MiB budget for a
diff page. If a pair would exceed the remaining space, select its path or
scroll to it. A new page gives the pair its own allowance. Jiji checks
the pixel count separately. Each side can be up to
16,384 pixels across or tall, with at most 25,165,824 pixels. The caption
shows the original oriented dimensions. Display thumbnails are at most
2,048 pixels on the longer side. macOS uses ImageIO for AVIF and HEIC.

GIF and WebP animations play when they fit within 256 frames and 32 MiB
of uncompressed RGBA frames. Larger animations show **First frame**. Moving
to another change or scrolling away releases decoded images once the last
window showing them has moved on. The file inspector below has its own
limits.

## Inspect a file

With a file in the diff, press **⌘⇧I**. Choose a commit that touched the
file, or type a revision or bookmark. **Pin version** keeps the exact path
and commit while you select another version. History follows recorded
single-parent renames. Browsing leaves the working copy in place. **⌥M**
in the diff jumps to the other end of a detected move.

The inspector reads at most 16 MiB and displays up to 100,000 source rows.
Long lines wrap. **Source** switches from a local preview to the original
text. Rich text and data previews are limited to 2 MiB.

- Markdown and HTML show text, headings, quotes, lists and code. Links
  and images in markup stay inert.
- CSV and TSV show four columns at a time. Use the arrows for more.
  The reader limits tables to 20,000 rows, 128 columns and 100,000 cells.
- Jupyter notebooks show Markdown, code and saved plain-text output.
  SARIF shows findings by tool with severity, rule, message and location.
  XML and binary property lists show keys, arrays and typed values.
- Raster previews show the first frame, up to 16 megapixels of input.
  Simple SVGs render locally up to 1 MiB. External references, embedded
  images, scripts and some advanced effects are excluded.

**Edit** is available for mutable UTF-8 working-copy files up to 1 MiB.
**Edit markers** works on eligible text conflicts. **⌘S** checks that the
original commit is still current before writing. Use the operation log to
undo a save. Unsaved text stays in memory in that tab across navigation.
Jiji asks before discarding file edits when you close a tab or window,
quit or restart for an update. Choose **Show Draft** to get back to a
file. If a rewrite removed the revision, you can still copy the text.
Jiji checks again if you edit another draft during confirmation. A crash
or force quit loses unsaved text.

## Combine divergent copies

Select a copy marked `??` in the graph and choose **Combine…**. The panel
uses jj's evolution history to suggest a description, parents, author and
contents. Compare the versions below the panel, keep one version whole
or change the result field by field. **Edit** accepts a new description.
With focus in the panel, `⌥↑` and `⌥↓` move between fields and `⌥←` and
`⌥→` choose A or B. If you choose different parents for an existing
version, its edits are reapplied on the chosen parents.

The plan includes copies and dependents outside the graph filter. It lists
affected workspaces, bookmarks and remaining file conflicts. **Combine**
writes one successor of every copy. **Combine & resolve** also opens the
first conflict for editing. To keep both versions independent, use
**Keep both** on the divergence notice instead. If the operation changed
while the panel was open, refresh the preview before applying it.
