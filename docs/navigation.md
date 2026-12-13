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
