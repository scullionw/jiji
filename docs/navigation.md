# Navigating a repository

## History and revsets

Click the graph title to change the view. On first open Jiji uses a
configured `revsets.log` when one is available, falling back to
**Workstreams**. Your explicit choice is remembered per repository.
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
