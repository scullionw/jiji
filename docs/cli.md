# Jiji CLI

Use [local review](local-review.md) to track human and agent feedback.
The [terminal tools](terminal-tools.md) open a blocking window for
`jj split`, `jj diff`, `jj resolve`, Git difftool and Git mergetool.

The standalone `jiji` executable and the desktop app share `jiji-core` and
`jiji-forge`. Stack discovery, jjpr branch matching, PR segmentation, status
classification, `trunk()` configuration, publishing, and landing use the same
Rust implementation. Stack commands run without a desktop window.

Run `jiji config` or `jiji config git` to print the [blocking diff,
split and merge tool definitions](terminal-tools.md). Append
`--program PATH` to specify the launcher. This command needs no checkout.

## Try a stack offline

Run `jiji demo` anywhere with Git on PATH. Jiji makes a temporary jj
checkout and a bare Git repository. It marks part of a mixed change as
reviewed, splits it, publishes two branches, encounters a failing check,
updates the first change, republishes and resumes a saved auto-land job.
It verifies each squash commit on main and the new base of the second
request. The output is a report of the completed run.

The local forge simulates requests, reviews and checks. It inspects the
test fixture as text and never runs JavaScript. Git transfers are local,
the worker uses its own temporary home and the walkthrough requires no
account. It discards the repositories on exit. Use `jiji demo --json` to
see the original diff, the two changes at every step in landing order,
full trunk hashes, saved checkpoints and recorded jj operations. The
diff IDs identify the exact commits. Once a request has landed, its
diff comes from the squash commit on main.

For the desktop version, choose **Walk through landing a stack** on a
new tab. Press O on the first step to compare the mixed change with
the two patches. Use ← and → to move through the run. Choose a change
with ↑ or ↓ to read its diff, even after the demo deletes its checkout.

![Metro has extended the last tram to midnight. The old test still expects no tram at midnight, so the first request cannot land and main stays put.](images/metro-landing.png)

## Remote workspaces

[Set up an SSH host](ssh.md) with `jiji remote browse`, `jiji remote install`
or `jiji remote use-path`. The desktop starts `jiji remote serve` on the
host through OpenSSH. This is separate from the optional local socket below.

## Navigate a running desktop

Turn on **Allow desktop navigation** in Settings under Local control.
Use the same OS account and data directory for the app and CLI. Set
`JIJI_CONTROL=1` when starting the app for a single session instead.

```sh
jiji desktop open
jiji desktop revset 'trunk()..@'
jiji desktop select @-
jiji desktop select @ --file 'src/main.rs'
jiji desktop selection --json
jiji desktop overview
```

Navigation uses a private local socket. Enabling it lets programs running
as your user read the active selection and navigate Jiji. It is off on a
fresh install. Use `-R` to target one workspace. The revset is temporary.
Selection reports the visible file at the reading line once the diff
loads. A jump also echoes `requested_file` while paging catches up.
Specify `--commit-id` on select to refuse a rewritten revision.

## Clone a repository

```sh
jiji clone https://github.com/jj-vcs/jj.git
jiji clone git@example.org:team/metro.git "$HOME/Work/metro"
jiji clone "/path/to/a local repo" ./another-copy --json
```

The last argument is optional. Jiji creates a new folder under an existing
parent, runs Git without submodules, and sets up a colocated jj workspace.
Credentials come from Git. Keep passwords and tokens out of the URL.
Clone and PR checkout run noninteractively. For SSH, verify the host key
and add your key to the SSH agent before starting.
Choose **Clone** on a new tab for the same workflow in the app. Check the
destination before choosing **Clone and open**. Existing paths are refused,
including empty directories. `JIJI_OFFLINE=1` allows local sources only.

## Install and run

From a checkout:

```sh
cargo install --path crates/jiji-cli --locked
```

For development:

```sh
cargo run -p jiji-cli -- --help
```

On macOS, the app's command palette can install the `jiji` entry point. An
existing app-only launcher gets an **Update jiji command-line tools** action.
This entry point runs the same CLI embedded in the app binary. Reinstall it
after moving the app to a different path. App updates at the same path keep
the CLI current. The standalone Cargo installation updates independently.

Both can be installed at once. The shell runs the one whose folder comes
first on `PATH`; `which -a jiji` lists them in that order. The Cargo one does
not update with the app, so an old one there keeps running ahead of a newer
app. With its launcher installed, the app looks for another `jiji` in
Cargo's `bin`, `~/.local/bin`, `~/bin`, `/usr/local/bin`, `/opt/homebrew/bin`
and its own `PATH`. It asks the other installation for
`--version`, nothing else. If one answers with another version, or does not
answer, the app says where it is: once after installing the launcher, and
under "Command line" in Settings. It cannot tell which of the two your shell
runs first: an app opened from Finder does not have your shell's `PATH`.

`jiji`, `jiji .`, and `jiji open PATH` open the desktop app on macOS. All other
commands run headlessly. A command name takes precedence over a same-named
directory; use `jiji open ./stacks` to open such a directory.

## Discover and inspect stacks

```sh
jiji stacks
jiji stacks --all
jiji stacks --search '#753'
jiji status
jiji status ws/tu3-emit-new-trips
jiji status ws/tu2-match-new-trips
jiji -R /path/to/repo stacks --json
jiji stacks --offline --all
```

Published stacks lead the list; local work is hidden when published stacks
exist. `--all` includes it, and searches also include local work. `status`
shows every PR in landing order, its checks/reviews, and the next landing
actions. Naming an intermediate bookmark inspects the stack up to that PR.
Remote-only stacks can be inspected. `jiji pr fetch NUMBER` creates a local
review bookmark; publishing and landing use the stack's corresponding local
bookmarks.

A pull request that someone else opened on one of the stack's branches is
shown with the stack and is not part of it. `stacks` adds a line to the
stack's entry ("+ #31 by @sam on auth (someone else's)"), and `status` lists
each one under "On this stack, by someone else", after the landing order,
with the branch it is based on. Such a pull request is also a stack of its
own, on GitHub only, which starts at the branch of yours it is based on.
`jiji take-over NUMBER` makes it a part of your stack; one that was taken
over is a segment like any other, and `stacks` and `status` say whose it
was ("with #31 by @sam (taken over)").
See [Someone else's pull request on your stack](#someone-elses-pull-request-on-your-stack)
and [Take over a pull request](#take-over-a-pull-request).

Without a head argument, commands select the current workstream's publishable
stack, or the sole stack if there is no current one. An ambiguous selection
fails and asks for a head; it never chooses another stack arbitrarily.
Publishing and shipping also accept a local change ID. `@` selects the current
stack, excluding an undescribed empty working-copy change above its bookmark.

`-R PATH` works before or after the command and accepts a repository root,
nested directory, or file. `--offline` on `stacks` and `status` reads local
structure without a GitHub request; PR information is unavailable in this mode.

## Hide and recover local work

```sh
jiji hide abcxyz
jiji hide topic --stack
jiji hide @ --dry-run
jiji hidden
jiji unhide abcxyz --dry-run
jiji unhide abcxyz
```

`hide` puts unpublished work aside so a fresh task can start without seeing
the earlier attempt in ordinary history. It accepts a change ID, commit ID,
bookmark, or revset resolving to one visible change; the default is `@`.
`--stack` includes that head's mutable ancestors and stops at immutable
history. Without `--stack`, only the selected change is hidden. Descendants
are rebased without the hidden changes, just as with `jj abandon`; conflicts
are represented using jj's normal conflict handling. Local bookmarks on the
hidden changes are saved and removed. Hiding `@` first snapshots edits, then
replaces the working copy with an empty change on the remaining parent(s).

`unhide` accepts an unambiguous prefix of **any saved change or commit ID**.
It restores the entire group from that hide operation, with its original
change IDs, commit IDs, contents, parents, and bookmarks. It leaves your
current working copy and work done in the meantime in place; use
`jj edit ID` to resume the recovered work. Descendants rebased during hide
remain on their new parents. A reused bookmark or a different visible version
of a saved change causes a refusal rather than overwriting work.

Normal `jj log`, `jj log -r 'all()'`, `git log`, `git log --all`, and branch
listings do not expose the hidden changes. Older versions and obsolete
descendants are also removed from Git's retention refs: plain `jj abandon`
alone would still expose them through `git log --all`, as explained in
[jj's Git command table](https://docs.jj-vcs.dev/latest/git-command-table/).
This is a way to set work aside, **not an access-control boundary**. Explicit
commit lookups, jj's operation/evolution history, Git reflogs, and inspecting
the archive can still reveal it.

Recovery records live in `.jj/repo/jiji/hidden.json` (in the shared repository
for additional jj workspaces). Objects are preserved in Git packs protected
by `.keep` files, without adding archive refs or bookmarks. They survive
Git garbage collection and remain local; cloning or pushing does not back up
the archive. Protected packs are retained after unhide too, because they also
protect old jj operation history whose Git retention refs were removed.
**`jj util gc` can recreate those retention refs**, exposing hidden work in
Git's `--all` view again. Run `jiji hide ID` again after jj garbage collection
to remove the regenerated refs. Recovery remains available throughout.

Immutable changes, remote refs, tags or other Git refs that would expose the
work, and affected changes used by another jj workspace are refused. Linked
Git worktrees can stay open. Move a checkout off the work first if its HEAD
or a private ref would keep it visible. Nothing is pushed or deleted from
remotes. `--dry-run` inspects the last recorded state
without snapshotting edits or creating archive/lock files. All three commands
support `-R PATH` and `--json`, and require no GitHub connection.

## Publish, land, and ship

```sh
jiji publish topic --dry-run
jiji publish topic
jiji publish topic --stack      # also link the PRs as a GitHub stack
jiji publish topic --no-stack   # not this time, whatever the setting says
jiji land topic --dry-run --method squash
jiji land topic --method squash
jiji ship topic --dry-run
jiji ship topic
```

By default, changes up to each bookmark share a request. Use
`jiji publish topic --per-change --dry-run` to preview one request per
nonempty change in a linear series. You can also use a change ID for the
tip. Each proposed bookmark appears next to the change ID it will name.
To edit it, repeat `--branch CHANGE=NAME` for each new bookmark you want
to name. For example, if the preview shows `kkvq` and `lxyy`, run

```sh
jiji publish topic --per-change --branch kkvq=review/parser --branch lxyy=review/schema --dry-run
```

Remove `--dry-run` after reviewing the plan. Existing bookmarks keep
their names. New bookmarks are created together in a single local
operation, then pushed as a batch. Undo affects local history and cannot
retract published requests or remote pushes. If a push only partly
succeeds, fetch and check the next plan.


`publish` pushes bookmarks, creates PRs, and updates the stack's PR bases,
managed descriptions, and stack comments. `submit` is an alias. New PRs
open ready for review; `--draft` opens them as drafts instead, so GitHub
requests no reviews (code owners included) until they are marked ready.
Existing PRs keep their state either way.

For GitHub stacks the fetch URL and the single push URL must name the
same repository. You can fetch over HTTPS and push over SSH. Jiji checks
the URLs after Git's rewrites and recognizes simple `Host` / `HostName`
aliases in `~/.ssh/config`. It doesn't run SSH to evaluate `Match` rules.
You can still inspect a stack with `status` if the push URL needs fixing.

Before pushing, Jiji checks the outgoing commits against the
`git.private-commits` revset in your jj config. A private ancestor
blocks the push even when the tip is public.

GitHub closes a PR as merged the moment its branch is inside its base
branch, whatever that base is, and a merged PR cannot be reopened. Two
kinds of push do that to a PR by accident, and `publish` plans around both:

- A reorder (or an inserted or removed segment) pushed with the old bases
  in place does it to the PR that moved down. A PR whose base changes is
  pointed at trunk before anything is pushed and at its new base afterwards.
- Bookmarks that slid along a chain do it without any base changing. Slid
  up, the lower branch is pushed onto the commit the upper PR still has as
  its head. Slid down, the upper branch is pushed onto the commit the lower
  one still is on GitHub. A push of several branches is not atomic, so
  either can happen even when both branches are meant to move. When the PR
  at risk is part of the publish, it is pointed at trunk for the push and
  back afterwards. When it is not, because the publish stops at a lower
  bookmark, the plan is blocked (exit 3) and names the bookmark to publish
  through instead.

"Inside" follows every parent, so a PR whose head a merge brings in as a
second parent counts, and so does a head that is immutable here (a tagged
commit). Where a base branch stands on GitHub is known through that branch's
own PR; a base that has none and that the publish moves is treated as a
risk, and the PR on it is parked. Jiji reads every page of open PRs before
planning, including older PRs based directly on trunk. If GitHub returns an
incomplete or inconsistent list, refresh and try again.

A publish stops if a base branch reads in sync here but points somewhere
else on GitHub. Someone may have pushed new commits since your last fetch.
Fetch, check what arrived, then publish again. This check uses the base
branch’s own PR. If it has none, Jiji knows its position only as of the
last fetch. Fetch before publishing a branch onto an older commit.

If a publish stops after pointing a PR at trunk and before pointing it back,
the failed step says which PR is left there. Publishing again finishes it;
until then that PR shows everything below it as well and should not be
merged.

`land` executes one round: merge the next PR, enable GitHub auto-merge, or join
the merge queue as appropriate, then reconcile PRs that have merged. Run it
again after a GitHub hand-off finishes, or use `watch` to supervise subsequent
rounds. Draft PRs are marked ready as part of landing. Required conditions and
the PR head checks are enforced by the shared engine.

A merge counts as a landing only once the repository agrees. After the
fetch that follows a merge, and before any rebase, push, bookmark deletion
or abandon, `land` runs "Check that trunk holds NAME (#N)": the commit
GitHub names as the PR's merge must be part of trunk here, and must hold
the segment's changes as they are here. A PR that GitHub closed as merged
into another branch, a merge that lacks some of the changes (it names the
files), or a merge commit the fetch did not bring stops the run at that
step, with nothing rewritten. When the repository already knows the answer,
the plan is blocked with the same reason (exit 3) and `status` shows it.

A PR's merge vouches only for the commits it was merged from. When the PR
was merged from another commit than the bookmark has here (the branch name
had an earlier PR, or the changes were edited after the merge), its merge
says nothing about this work, and trunk's tip is asked instead: the changes
have to be there now. So new work under a reused branch name is never taken
as landed because an old PR once carried the same patch, even one that was
reverted since. Publishing again opens a PR for the work. The changes are
measured from the commit below the segment in the stack, so a segment that
merges a side branch in is checked for that branch's content too.

Commits that are themselves part of trunk's history (a merge commit landed
them, or trunk was moved onto the branch) are judged where they entered
trunk's line: that commit has to hold everything it brought in, from where
the branch left trunk up to its head, not the last commit's change alone.
(Where trunk and the branch had merged each other before, the branch left
trunk in more than one place, and one tree has to hold what came in from
each of them: that commit, or else trunk as it is now. Part at the one and
part at the other is not a landing.)
Being in the history is not enough. A merge can take a branch in and keep
none of its content, or part of it, and GitHub marks that PR merged as
well; `land` then says so and leaves the bookmark, which is what still
names the work.

Trunk, for all of this, is the branch the plan names, as the remote has it
after the fetch. `trunk()` is not asked again while a plan runs. It can be
ahead of the remote: with no `trunk()` of your own, Jiji takes the latest
of the remote's branch and the local bookmark, so a commit made on the
local `main` and not pushed becomes `trunk()`. And a fetch can change what
it names: the same default takes the latest of `main`, `master` and
`trunk`, so another of those moving ahead on the remote would otherwise
switch the destination in the middle of a run. Landings are judged against
the plan's branch on the remote, the rest of the stack is rebased onto it,
and a run stops if the remote has no such branch here.

Landing a stack one PR at a time has to end where landing its tip in one go
would. It always does while trunk is where the stack was based, and nearly
always when trunk has moved. It does not when trunk made a change that a
lower PR makes too and a higher PR changes again: one merge of the tip
applies the stack's net change and leaves trunk's version alone, while the
PRs in turn replace it. (Seen on GitHub: a flag that trunk had turned on,
that the lower PR turned on and the upper PR turned off again, ended up off
PR by PR and on with the tip.) So before `land` merges, enqueues or arms the
first PR of a stack that has more above it, it works out both results and
compares them. When they differ the plan is blocked (exit 3) and names the
files; nothing is merged. Rebase the stack onto trunk and publish: the PRs
then show exactly what lands, and the two ways are the same again. Naming a
lower bookmark as the head lands that PR by itself, which is its own tip.

The same is asked after a landing, before `land` rebases what is left of the
stack onto trunk, which is where one change at a time is applied to it. By
then the bottom of the stack has landed, whoever merged it, and trunk is as
the run's fetch just left it. When what is left (two changes or more, up to
the head that was named) would not end where its tip would, the run stops at
that step, with that part of the stack not rebased and nothing pushed, and
names the files. Rebase it onto trunk yourself, look at what it does to
those files, publish, and land again. (A change that the rebase leaves empty, because trunk already has
what it did, has nothing left to land, and `publish` does not push an empty
segment: `land` says so, and asks for its PR to be closed and the change
abandoned.)

That comparison is a guard with limits. It is made here, with jj's merge and
not GitHub's. The one before a first merge is against trunk as the last
fetch left it: a change that reached trunk on GitHub since is not seen until
the rebase after that merge asks again. That second one is about what is
left, measured from the PR that landed, so it cannot see everything the
first would have: when trunk had made, by itself, a change that the landed
PR makes too, and a PR further up changes it again, the two look like one
change by then, and the later PR's version lands. Only the comparison
before the first merge tells them apart, and only when trunk's change had
been fetched. With trunk moved since a stack was started, fetch, rebase and
publish before landing the first of it.

Neither comparison is made when the plan lands with the rebase method
(GitHub replays every commit either way). A plan knows its method when it
was given (`--method rebase`) or when it merges, enqueues or arms a PR
itself; a landing that is only resumed, under the automatic method, is
compared. The one before a first merge is not made when GitHub's own
automation is already about to merge the PR. And there are stacks neither of the two
judges, which land as they always did: one with a merge in it, one of more
than 500 commits, and one that sits on something that is neither part of
trunk's history nor content trunk already holds. In a GitHub stack, GitHub
rebases what is left after a merge itself, before `land` can ask.

What follows the check uses the same commits. The rest of the stack is moved
onto that trunk by replacing the parent that landed and no other: a change
that merges a side branch in keeps the branch, and everything it brings.
Cleanup deletes a landed bookmark only while it still points at the commit
that was checked, and abandons exactly the commits that were checked. A
change edited while the run was going, or a branch someone pushed to after
the merge, has another commit by then: it is left in place and the step says
so. Where the repository deletes head branches on merge, GitHub removes the
landed branch itself a moment after the merge, usually after the run's
fetch: the push of the deletion is then refused, `land` fetches once more,
and with the branch gone from the remote the step is done ("GitHub had
deleted its branch already"). A change started on a landed one while the run
was going is moved onto trunk before its parent is abandoned, so its tree
keeps what landed. One started in the instant after that look stops the
sweep: nothing is abandoned while a change that is not part of the landing
sits on the landed commits, and the step names it. What is left is then done
by hand. The landed bookmark is deleted before its changes are swept, so no
later `land` can be pointed at those commits: move the change that sits on
them onto trunk, and abandon them (their content is on trunk). The step says
so. (All of this holds as far as Jiji's own lock reaches. A `jj` command in
a terminal that commits in the very same moment as the sweep is merged with
it by jj afterwards, as any two commands at once are.)

One case takes two runs. When a branch got commits on GitHub that were not
here ("Update branch") and was then merged there, the first `land` checks
and sweeps the commits that were here, and leaves the bookmark, which its
fetch moved onto GitHub's commit; the step says so. The next `land` plans
from that commit and removes the rest. `watch` rarely meets this: when it
sees the updated branch before the merge, it fetches and lands that branch
itself, in one round. When both happened between two of its looks, it ends
after the first of the two runs, with the bookmark left as described.

A change that carries a jj conflict is not merged, enqueued or armed for
auto-merge. jj does not push one, but a branch pushed some other way can
hold one, and to GitHub the conflict's sides are ordinary files.

Nor is a stack landed that holds a divergent change: one that is here
twice. What would merge is whichever copy the stack happens to hold, an
earlier one as readily as the current. `publish` does not push such a
change; a branch that is in step with GitHub all the same (a branch of
someone else's that was tracked while it still carried an earlier copy of
a change of yours, for one) is refused here, for any segment that is
still to land, until the divergence is resolved. Copies that only someone
else's branch still has do not count. Nor does a segment that has landed:
a rebase merge keeps jj's change ids, so after one that was made outside
the run (by hand, or by the auto-merge an earlier landing armed) and a
fetch, your copies of what landed read as divergent beside trunk's until
the reconcile has abandoned them, and that is what the run is there to
do.

`land` also refuses to merge a PR whose branch on GitHub is not the commit
the bookmark has here. A bookmark can read in sync and still be behind
GitHub when something pushed to the branch since the last fetch. `land`
says to fetch and look. The same holds at the end of a round, where the
next PR up is handed to GitHub's auto-merge: the run's own fetch can bring
another commit under that PR's bookmark (someone pushed to the branch, or
replaced it, while the PR below merged), and auto-merge is armed only when
the bookmark still holds the changes the plan listed for it and no others.
Otherwise the step fails and says what is there now.

`watch`, which nobody is watching, fetches once itself and lands what is
there if the bookmark followed; the round's first step then says that a
branch had moved. If the fetch shows that the branch was rewritten or cut
back instead (a change that was in the stack is no longer under its head,
whether jj dropped it or another bookmark still holds it), `watch` ends
there and says so, rather than land what is left. It ends the same way when
a look finds a branch that is still to land shorter than its last look
left it, whoever fetched, and when a job that was stopped is resumed
against such a stack: the job is saved with what it was asked to land.
Squashing or abandoning a change of a watched stack yourself ends the job
too; queue it again. So does taking a whole branch out of the stack (moving
what is above it onto trunk, say) unless its PR has landed: the job was
asked to land that branch as well, and does not report "landed" without it.
Landed means the PR the job recorded for the branch, merged into trunk; an
earlier PR that once merged from a branch of the same name does not count,
nor does that PR merged into some other branch.

A bookmark whose PR landed as a merge commit, and was not cleaned up (the
run stopped after its merge, or someone merged on github.com and a fetch
followed), sits on commits that are trunk history. `land` on the stack above
it, while that stack's bottom PR still targets its branch, checks it, points
that PR at trunk, rebases the stack, and removes the bookmark. `land` on the
bookmark by name checks it and removes it, and nothing else.

Neither touches a branch that other open PRs are based on. A long-lived
branch that was merged into trunk with a merge commit looks just like such
a leftover, and deleting a branch on GitHub moves or closes the PRs based on
it. With other PRs based on it, the stack's plan leaves the branch alone
(and reports, as before, that the bottom PR targets a branch that is not
trunk), and the by-name plan is blocked and names them.

With nothing based on it, `land` cannot tell a long-lived branch from a
landed one: `land develop`, after `develop` was merged into trunk and has
not moved since, removes `develop` here and on GitHub like any landed
branch. Do not name such a branch. GitHub refuses the delete for a
protected branch, and `--dry-run` shows the plan first.

`--method auto|squash|rebase|merge` chooses the landing method. The default is
automatic, using the methods allowed by the repository. `--bypass` explicitly
requests direct merges past checks, reviews, and merge queues, where GitHub
permits the account to do so. Merge conflicts and invalid bases still block.

`ship` sends local work directly to trunk without opening a PR. Execution
fetches first and derives a fresh plan. It also works with a non-GitHub git
remote, and without a GitHub token. The plan then knows of no pull requests
and says so: GitHub still marks merged one whose commits the push puts on
its base (as a rule the one based on trunk), and the PRs above it stay
open. With a token, a read of GitHub that fails stops the ship, here and in
the app: a ship that could not see the PRs would leave them open without a
word.

When the shipped work has open PRs, `ship` finishes them too: after it,
each is merged on GitHub and none is left open. GitHub marks a PR merged
when its head is inside its base branch, and only then. Pushed to trunk as
it stands, a stack's bottom PR is merged and every PR above it, based on
the branch below, stays open; afterwards GitHub refuses to point those at
trunk ("no new commits"). So the plan does it in this order, and names each
PR by number before anything runs (`--dry-run` and `--json` show the same):

- "Push BRANCHES, so each pull request has the commit that ships", when the
  work has to be rebased onto trunk first or a bookmark is ahead of its
  branch. A PR whose head on GitHub is another commit would not be merged
  by the push.
- "Retarget #N (BRANCH) to trunk, so the push merges it", for every PR of
  the work that is based on another branch.
- The push to trunk.
- "Check that GitHub marked #N and #M merged": it does so a few seconds
  after the push, and `ship` waits up to half a minute and reports what it
  found for each. One GitHub has not marked by then is told as still open;
  the work is shipped either way.
- "Retarget #N to trunk; it stays open", for a PR that sits on the shipped
  work without being part of it: the next one up in your own stack when you
  ship only the lower part, or one that someone else opened on it. These
  are not marked merged. Their base branch has nothing left that trunk
  lacks, so each is pointed at trunk. It shows only its own changes when
  trunk got the very commits its branch is built on. Your own PR above
  work that was rebased for the ship shows the replaced commits as well
  until you publish it again; for someone else's, such a ship is refused
  (below).

There is one push, and it either moved trunk or did not. When it is
refused (a protected trunk, or trunk moved on the remote since the fetch),
every PR that was pointed at trunk is pointed back at the base it had, and
the failed step says so PR by PR, and names any that could not be put back.
Branches pushed in the first step stay pushed: each PR then shows the
commits that would have shipped. Fetch, and ship again.

A push can also report an error and have arrived. So before anything is put
back, `ship` asks GitHub where trunk is. With trunk at the shipped commit
the run goes on as if the push had answered. When GitHub cannot be asked,
nothing is touched, and the step says how each PR was left (pointing them
back after a push that did arrive would leave them open with their commits
on trunk). A step that fails before the push is undone with the ones before
it: GitHub can apply a retarget, or take part of a stack apart, and the
answer be an error. Two things are not looked at. A base that someone
changed by hand while the ship ran: the way back is the base the plan saw.
And a trunk that someone pushed to again in the moment after a push of
yours that arrived with an error: `ship` compares trunk with the commit it
shipped, reads that as not arrived, and points the PRs back, though their
commits are on trunk. GitHub then marks merged the one based on trunk; the
ones above it stay open with nothing left to merge, and are yours to
close.

A PR in a GitHub stack cannot be retargeted, and GitHub does not finish a
shipped stack by itself: the bottom PR is marked merged and the rest stay
open, still in the stack and still based on the branch below (seen on
GitHub). So `ship` dissolves the GitHub stack first, as the first of these
steps, and links it again if the push is refused. It does that only when
every open PR of the stack ships. When the stack has a PR that does not (the
upper part of your own stack, or one that someone else added on top), the
plan is blocked and names it: `land` takes a GitHub stack as it is, and
`publish --no-stack` dissolves one on purpose, after which the lower part
ships as a plain chain. That holds also when only the stack's bottom PR
ships and nothing would have to be retargeted. The PR above it would stay
based on the shipped branch, where GitHub neither moves it nor lets anyone
else, and that branch could then not be deleted without GitHub closing the
PR (seen on GitHub: the previous version shipped such a bottom, and its
next `land` closed the PR above).

A ship that has PRs is also blocked, with the reason, in these cases:

- A PR's branch is at another commit on GitHub than its bookmark is here
  although the bookmark reads in sync: fetch, and look at what arrived.
- Someone else's PR rests on the work and the ship would replace the
  commits under it: the work has to be rebased onto trunk first, or the
  branch it rests on was rewritten here since it was last pushed, or a
  change under it was rewritten after their branch was built on it (known
  once a fetch has brought their branch). Their PR ends showing only its
  own changes when trunk gets the very commits their branch is built on,
  and nothing here pushes to their branch to make that so otherwise. Ask
  its author to rebase onto the new commits and ship then, or `land` the
  stack, which goes through GitHub and says what their PR shows
  afterwards. A rewrite further up, above the branch their PR rests on,
  replaces nothing under it and does not stop the ship.
- A PR that is not one of the work's has its head among the commits that
  ship: a bookmark was moved onto its commits, or a merge in the work
  brings in the head of someone else's PR that is based on trunk or on a
  branch that ships. The first push that holds that head would make GitHub
  mark it merged, and a push cannot be taken back. (A branch of your own
  that you merged in ships with the work, as before.)

### Someone else's pull request on your stack

Someone else is anyone but this clone: a teammate, or you from another
machine or from github.com. What makes a pull request theirs is that its
branch is not a bookmark here. It is based on one of your stack's branches
(the top one, or one in the middle), or on another such PR, or was added to
your GitHub stack above your own. A PR from a fork is theirs whatever its
branch is called: it is never matched to a bookmark here by name. To make
one yours to finish, [take it over](#take-over-a-pull-request): its branch
is then a bookmark of yours like any other, and its PR a segment of the
stack, to publish and to land. What follows is about a PR that was not
taken over.

jj calls everything an untracked remote bookmark contains immutable. So
once a fetch has brought their branch, the changes of yours under it are
immutable too: `jj` and the app refuse to rewrite them by hand, until that
PR is taken over or its branch has moved off them. They are still your stack.
`stacks`, `status`, `publish`, `land`, `watch` and `ship` go on treating
them as such, and `status` and the app's change header say why they read as
immutable.

Their PR is never a segment of your stack: nothing here publishes it,
merges it or counts it. What your own commands do under it is planned for
it as steps of its own, and each plan says so by number and author before
anything runs.

`publish` never touches their branch.

- A push that only adds commits on top of the branch they are based on
  changes nothing for them.
- A push that replaces commits of that branch (an amended change, a
  reorder, a bookmark moved back) leaves their PR showing the replaced
  commits as its own, until its branch is rebased. The plan warns, naming
  the PR. Rebasing it is its author's to do: nothing here pushes to their
  branch.
- A bookmark of yours moved onto their commits would, pushed, put their
  PR's head inside its own base, and GitHub would close it as merged. The
  plan is blocked (exit 3) and says whose PR that is, and that taking it
  over is the other way out.
- After you rewrote a change they had built on, a fetch brings the old
  commit back with their branch, and jj shows the change as divergent. That
  copy is theirs to keep and does not block the publish of yours. A
  divergence between two commits of your own still does.
- When their PR is in a GitHub stack with yours, a change of shape
  dissolves the stack and links it again with their PR back on top, and
  `--no-stack` takes it out with the rest. Both are said in the plan, and
  the dissolve step lists every PR that leaves the stack. GitHub dissolves
  a stack as a whole, by its number: a PR that someone adds to it in the
  moment between that plan and the dissolve itself leaves it with the
  rest, unnamed. (The app plans again when you confirm, and stops when the
  members are no longer the ones it showed you.)

`land` never merges their PR and never pushes to their branch. It does one
thing for it:

- "Retarget #N by @LOGIN (BRANCH) to trunk: its base lands and is deleted",
  before anything is rewritten. GitHub closes every open PR based on a
  branch the moment the branch is deleted, merged or not; a PR it closed
  that way cannot be retargeted, and comes back only once the branch is
  pushed again (seen on GitHub). The step looks at their PR first and
  leaves it when it was closed, when GitHub already moved it, and when its
  author has pointed it at another branch since the plan was made.
- What their PR shows afterwards is said in the plan and by the step. A PR
  shows what its branch has that its base does not, by commit, and their
  branch keeps your commits as they were when it was built. After a squash
  or a rebase landing those are not the commits on trunk: their PR shows
  them as its own until its author rebases the branch ("It shows the landed
  commits its branch still carries as its own until its author rebases
  BRANCH"). After a merge-commit landing they are the very commits, and it
  shows what it showed before. Whatever the method, what is left of your
  stack above a landed branch is rebased onto trunk and pushed, and a PR of
  theirs on one of those branches shows the replaced commits in the same
  way.
- Where the plan says that, it also names the ways to spare their author
  the rebase, and only those that are open. `take-over N` first: their PR
  is then rebased and landed from here with the rest. Or, for a PR that
  sits on top of the chain, `publish --stack` first: it links the chain as
  a GitHub stack with their PR in it, and GitHub then rebases their branch
  itself after each merge below it (seen on GitHub: a PR opened from
  another clone showed one commit and one file again after the two under
  it had landed by squash). A stack is one line, so a PR on a branch in
  the middle can only be taken over. Neither is open for a PR from a fork.
- A PR in the GitHub stack your landing is part of gets no step: GitHub
  moves and rebases what is left of a stack itself. A GitHub stack of
  someone else's that starts on a branch this run lands is another matter.
  GitHub lets no one else change a base inside a stack, so its bottom PR
  could not be pointed at trunk, and your branch could not be deleted
  without closing it. The plan is blocked before anything merges, and
  names the PRs and the stack: their author moves or dissolves it first.
- Before `land` deletes a landed branch it asks GitHub which open PRs are
  based on it, whatever the plan knew. While there is one, the branch is
  left in place, here and on GitHub, with its changes, and the step names
  the PR: point it at another branch and land again. This holds for your
  own PRs too. The one that needs it is the next PR of a GitHub stack whose
  bottom reached trunk by a push and not through a merge on GitHub: GitHub
  leaves that PR based on the landed branch, and changes no base in a stack
  for anyone else. The step then says to dissolve the stack
  (`publish --no-stack`, which points the PR at trunk) and land again.
  While a landed branch is kept like this, every later `land` of the stack
  reconciles it again before anything else.
- `land` and `watch` never arm auto-merge on their PR and never count it
  among the stack's rounds.

After the stack has landed, their PR is open and targets trunk (or the
branch of yours that is left below it). It shows only its own changes once
its author has rebased it onto trunk; until then it shows, as well, every
commit of yours that a landing or a rebase replaced under it (seen on
GitHub: two and three commits after squash landings, one commit and one
file after its author rebased).

`ship` leaves their PR open and points it at trunk after the push. It is
not marked merged, and its branch is not touched: the commits it sits on
are the ones that shipped. A ship that would replace those commits first is
refused (see `ship` above).

Limits.

- Their PR shows more than its own changes from the moment commits under
  it are replaced (a publish of a rewrite, a squash or rebase landing, the
  rebase of what is left of your stack after any landing) until its author
  rebases its branch. Each plan that does it says so by number and author;
  nothing here rebases it.
- GitHub has no way to delete a branch only if no PR is based on it. A PR
  opened on a landed branch in the moment between `land`'s question and its
  delete is closed with the branch.
- When you build your own work on top of their commits, those commits are
  below your bookmark and count as someone else's base, not as part of your
  stack: the PR you publish for that work targets trunk, as before. Changes
  of your own further down, under their commits, read as that base too, and
  a stack of yours there is not listed while their branch is not a bookmark
  here.
- A change is told apart as yours ("held") only where jj makes it immutable
  through `untracked_remote_bookmarks()` called plainly, as its default
  `immutable_heads()` does. A change that a tag or your own
  `immutable_heads()` makes immutable stays immutable whoever's branch also
  rests on it. Where their branches cannot be told from your own reasons,
  nothing is taken apart: everything `immutable_heads()` names stays
  immutable, as it is for jj, and the stack under their branch reads as
  landed history. `stacks` does not list it, and `land` answers that its
  bookmark points at immutable history. That is so for an
  `immutable_heads()` that names remote branches some other way
  (`remote_bookmarks()`), for one that calls `untracked_remote_bookmarks`
  with an argument (a remote, a name pattern), and for a configuration
  that defines a helper named `untracked_remote_bookmarks()` itself. Take
  their PR over, or wait until its branch has moved off your changes, and
  the stack is yours to land again.

### Take over a pull request

Sometimes someone opens a PR to help, on your stack or on trunk, and wants
you to push it over the line. Taking it over makes that yours to do:

```sh
jiji take-over 31              # by number
jiji take-over sam/fix-login   # or by its branch
jiji take-over 31 --dry-run    # only say what it would do
jiji give-back 31              # hand it back
```

`take-over` prints its plan first, with what it means, and then runs it:

1. "Fetch REMOTE", so that the branch here is what GitHub has now. The
   PR's branch is fetched by name, whatever the repository is set to fetch
   from that remote (`remotes.REMOTE.fetch-bookmarks`).
2. "Make BRANCH a bookmark here, at what REMOTE has for #N now, resting on
   BASE". That is a `jj bookmark track`, and a record of whose branch it was
   and for which PR (`.jj/repo/jiji/taken-over.json`, shared by the
   repository's workspaces). The record is written once the operation has
   succeeded: a take-over that is refused leaves nothing behind.

The branch has to be at the commit GitHub named as the PR's head when the
plan was made. Where it is not (its author pushed in between, or the fetch
did not bring it), the step is refused and says so, and nothing changes.

Nothing is pushed. From then on their PR is a segment of your stack:
`stacks` and `status` list it in the landing order and say whose it was,
jj rebases it with the stack, `publish` pushes it, and `land` merges it and
removes its branch once it has landed, as for a PR of your own. The changes
of yours under it are yours to rewrite again, unless another branch of
someone else's still builds on them (a second PR on top of theirs, until it
is taken over too or has moved). None of the notes and refusals for someone
else's PR applies to it any more. On GitHub the PR stays its author's, with
the title and the description they wrote, and their commits keep their
author; you become the committer of the ones you rewrite.

One branch can be the head of two open PRs, on two bases. A branch that
was taken over keeps the PR it was taken over for in every plan, whatever
was opened from it since, and `take-over BRANCH` for a branch with two open
PRs asks for the number. The record is of a branch on one remote: in a
repository with two GitHub remotes, the plans for the other one do not
read it, whatever a branch or a PR there is called.

Their PR names a base, and taken over its branch rests on that base as it
is here: trunk, or a bookmark of yours. Most do already. One does not when
you amended or added to what it was built on, or landed what was under it.
As it is, it would sit beside your stack with a second copy of your
changes, or in the middle of the branch under it. `take-over` then rebases
the branch's own changes onto the base, here only, and its result says so;
the next `publish` pushes that, and names the branch as below.

That rebase is made only when it loses nothing. Whose a commit is, is told
from the PR's base and not from the bookmarks around it: what the branch
has that the base and trunk have not is theirs. (A review bookmark that
`pr fetch` left on their head changes nothing of that.) The branch's own
changes are the ones above the topmost earlier copy of a change the base
holds now, and they move. Everything else stays behind, and each commit of
it has to be one of these:

- an earlier copy of a change that the base holds now: you rewrote the one
  into the other, in this repository;
- content that the base or trunk already has: it landed by squash;
- a commit whose later copy, made here, is such content: you amended it,
  and it landed then. A later copy that changes nothing does not count:
  an edit that emptied the commit and was thrown away has reached
  nowhere.

A commit that is none of these would be gone from the branch at the next
push (their commit under a change of yours that you have moved off it
since, for one). The take-over is then refused with nothing changed, and
names the commit. What is theirs and in the base already is not replayed
either: a change that comes out empty is left out (it landed, or you
squashed it into another), and the result says how many were. The result
also says when the rebase left conflicts, and how many changes have them.

Only the PR's own changes are rewritten, and changes of your own on top of
them. Whatever is a bookmark here counts as yours, the bookmark that
`pr fetch` left on a PR built on theirs included: it is rebased with
them, here only, and the result names every such bookmark. Another branch
of someone else's that builds on it and is no bookmark here (a second PR
on theirs) is left exactly as it is, on the commits the rebase replaced,
and the result names it. Taken over afterwards, that one comes onto the
first as it is here.

A take-over that would have to rebase is refused, with nothing changed and
the reason, when:

- the branch carries a version of your change that someone rewrote
  elsewhere, or a change that the base or trunk has under the same id in
  another form: which of the two stands is yours to decide;
- its own changes are not one line: a merge brings in commits beside them,
  or its bottom change is a merge;
- it has no change of its own at all;
- one of its changes is immutable for a reason of its own: a tag, your
  `immutable_heads()`, another branch that ends on it;
- work of yours sits on that other branch of someone else's, so the branch
  could not stay behind;
- it has more than 500 commits that are not in the base: too many to
  check.

When a take-over is refused for the history its branch has, nothing here
brings it in. Its author can rebase the branch, or you track it by hand and
sort it out with jj (see the limits below).

Every push from here goes through only if the branch is where the last
fetch saw it (the lease `jj git push` always takes), so a commit its author
pushes afterwards is never overwritten:

- Each plan that pushes the branch says whose it is. In `publish` the step
  reads "Push BRANCH (#N by @LOGIN, taken over)", with a note that it is a
  branch someone else made. `land` says in a note of its plan that the PR
  was taken over, and that it rebases and pushes its branch with the stack
  and merges it; `ship` says that it ships with the work, and names the
  push of its branch when there is one.
- A push the remote refuses because the branch moved says that its author
  pushed to it again, that nothing there was overwritten, and what to do:
  fetch, rebase their new commits onto the branch as it is here, point the
  bookmark at the result, publish again.
- After that fetch the bookmark reads as conflicted (it was changed here
  and there), and `publish` is blocked with the same story. Their new
  commits are on `BRANCH@REMOTE`, built on the branch as it was before your
  changes. Rebase them onto the branch as it is here, point the bookmark at
  the result, and abandon the earlier copies their push brought back. Those
  read as divergent, and after a take-over that rebased the branch a change
  of your own under them does too; a refusal over a divergent change says
  then where the other copy is likely from.
- A push the remote turns down by a rule of its own (a protected branch, a
  hook, a rule against rewriting) is told as that, with the remote's
  reason. The branch did not move, and nothing is said of anyone pushing.

Pointing the bookmark at `BRANCH@REMOTE` as it is, is never offered. After
a take-over that rebased the branch, what its author pushed is built on
earlier copies of your own changes, and published and landed from there
those earlier copies would land. `publish` does not push a divergent
change, and `land` refuses a stack that holds one, whatever way led there.

`give-back` is the reverse: the bookmark here is removed and the branch is
no longer followed, in one operation. The branch on GitHub is not touched.
The PR is someone else's again, nothing here pushes to it, and the changes
under it read as immutable while its branch builds on them. What was asked
of GitHub for it stays asked: auto-merge that a landing armed on it still
merges it when it is ready (turn it off on GitHub if that is not wanted),
and it stays in the GitHub stack it is in. It is refused while it would
leave something behind, or undo more than was taken:

- Changes to the branch that were not published. Publish first. To drop
  them instead, undo them (right after a take-over that rebased the branch,
  undoing the take-over is the clean way), or abandon the changes that are
  only here and point the bookmark back at `BRANCH@REMOTE`.
- Work of your own on top of it: a bookmark, or a change without one. A
  working copy with nothing in it does not count, and neither does another
  branch of someone else's.
- A bookmark that another remote follows too. Removed here, it would be a
  deletion waiting for the next push to that remote. Untrack it there
  first.
- A PR number that is not the one the branch was taken over for. And a
  branch that GitHub shows as another PR's by now, while the PR it was
  taken over for is not open any more: what is a bookmark here may be
  another branch than the one that was taken over.

A PR that is in a GitHub stack keeps or changes it in the open. Added to
your own stack above your PRs, it is a member like the others once it is
taken over, and nothing changes. As the bottom of a stack of its author's
that is built on your chain, it is now a part of that chain: the next
`publish` dissolves their stack and links the whole chain as one, with
what is still theirs back on top, and says so first (`--no-stack` only
dissolves it). The plan of the take-over names the stack and the other PRs
in it, by number and author, so that this is known before the take-over
and not only before the publish.

What cannot be taken over, and why (exit 3, with the reason):

- A PR from a fork. Its branch is in another repository, and Jiji pushes
  only to the repository's own remote. GitHub does let a maintainer push to
  a fork's branch when its author allows edits, but that takes the fork as
  a git remote of its own, which Jiji does not set up. `jiji pr fetch N`
  brings its commits for review.
- A PR that is merged or closed.
- A PR based on a branch that is neither trunk nor a bookmark here, such
  as the upper one of two PRs by someone else: take over the one under it
  first.
- A branch that is a bookmark here already.

And, refused by the step itself (exit 1, nothing changed): a branch that is
not at the PR's head, and one that cannot be brought onto its base without
loss, as said above.

Limits.

- A PR on trunk is taken over where it sits. After the branch under it
  landed by squash and GitHub moved the PR to trunk, its branch still
  carries the landed commits: it shows them as its own, as it does on
  GitHub, until you rebase its changes onto trunk. One whose base is still
  a bookmark of yours is brought onto that base, as said above. A PR on
  trunk whose branch is built on a bookmark of yours that has not landed
  is taken where it sits too, and the next `publish` plans to point it at
  that bookmark, as it would for a PR of your own.
- A commit that landed by squash and whose lines trunk has changed again
  since may not be recognised as landed: the take-over is then refused and
  names it, though nothing would be lost.
- Tracking their branch by hand (`jj bookmark track`) makes it a bookmark
  of yours with no record. No plan says whose it was, and a branch that
  does not rest on its base is not brought onto it: its earlier copies of
  your changes read as divergent, `publish` does not push them, and `land`
  refuses the stack until that is resolved.
- Taking over is a matter of this clone. On GitHub nothing says that the PR
  was taken over, and nothing stops its author from pushing; the lease is
  what keeps their pushes safe.
- The record names the branch and the PR. It is forgotten when the branch
  is deleted from here (a landing does that) or a fetch finds it gone. A
  branch of that name that is deleted and pushed again with `jj` alone,
  with no fetch or push from Jiji in between, still reads as taken over
  until it has a PR of its own.
- The branch of a PR from a fork is never here. `ship` refuses for such a
  PR while a branch under it is rewritten here and not yet published. Once
  the rewrite is published (`publish` says then that it replaces commits
  under their PR), nothing here can tell that their branch is still built
  on the replaced commits, and `ship` goes ahead: their PR shows those
  commits before the ship and after it, until its author rebases.

### GitHub stacks

GitHub has its own stacked pull requests: a chain of PRs it knows as one
stack, shows with a stack map, and merges together. Jiji publishes a plain
chain unless asked:

```sh
jiji publish topic --stack      # link the stack's PRs as a GitHub stack
jiji publish topic              # afterwards: keeps the GitHub stack in step
jiji publish topic --no-stack   # dissolve it; the PRs stay, as a plain chain
```

Linking can also be the rule. The app's Settings have "Link new stacks as
GitHub stacks", off unless turned on, and `jiji` follows the same setting:
with it on, a publish that opens a PR for a chain that is not a GitHub
stack links the chain, without `--stack`. A plain chain that is only
updated stays plain, however often it is published, so a chain from before
the setting, or one dissolved on purpose, is not linked behind your back;
it is linked when it next gains a PR. `--stack` and `--no-stack` are this
publish's own choice and win over the setting in both directions. Where the
repository or its host has no GitHub stacks, a publish under the setting
goes through and its last step says that the PRs stay a plain chain; it
does not fail. The setting is kept in the app's preferences file
(`prefs.json` in the app's data directory, key `publish.linkNewStacks`),
which the command reads and never writes.

`--stack` needs at least two PRs. A PR by someone else that sits on top of
the chain counts, and goes into the stack with it: `publish --stack` takes
in the PR based on the chain's top branch, the one based on that one, and
so on, as far as they form one line in this repository, and names each by
number and author before anything runs ("#31 by @sam sits on top of this
chain and is someone else's: it goes into the GitHub stack with it"). That
is how their PR is spared showing your landed commits: in a stack GitHub
rebases their branch itself after each merge below it. Their base cannot
be changed while they are in the stack. Only an explicit `--stack` reaches
for them; a stack that is merely kept in step, or linked because of the
setting, does not.

Once a chain is a GitHub stack, whether
Jiji linked it or someone accepted GitHub's banner on github.com, every
later `publish` reads that from GitHub and maintains it with no flag: PRs
for new segments on top are added to the stack, and a change of shape (a
reorder, an insertion, a removed segment) dissolves the stack first and
links it again at the end, because GitHub cannot reorder a stack or change
the base of a PR inside one. PRs of the stack above the published head that
still sit on it go back into the new stack, on top; a member the new stack
cannot hold is named in a warning before anything runs. If such a publish
stops after dissolving the stack, the failed step says so: the PRs are a
plain chain until a publish with `--stack` goes through. GitHub does not let
a PR that is queued to merge leave its stack; a dissolve that leaves one
behind stops the publish there.
`stacks` and `status` show "GitHub stack N". When only part of the chain is
linked ("GitHub stack N (4 of 5 PRs linked)"), `status` marks each PR that is
not in it.

Landing a GitHub stack differs in what GitHub allows:

- A merge takes every open PR below the one asked for, in one request, all
  or none. So a round merges every PR that is ready from the bottom up
  ("Merge #12, #13 and #14 together"), and a PR that is not ready ends the
  run there. Name a lower bookmark as the head to land only part. Within
  that request GitHub lands the PRs in turn, each one's own change on top
  of the one before (seen on GitHub), so the comparison with the tip is
  made for a GitHub stack exactly as for a plain chain. GitHub's
  lease in that request covers the head of the PR asked for; Jiji re-reads
  the ones below just before, and the check after the merge says so when
  one of them landed from another commit than the one here.
- That request trusts GitHub to still have the stack. If someone dissolves
  the stack on github.com in the instant between Jiji's last look and the
  request, GitHub merges the PR asked for into the branch below it, not into
  trunk; the check then stops the run with nothing touched here, and the
  content lands when the PR below does. Jiji looks once more right before
  the request to keep that instant short. GitHub offers no way to close it
  short of merging one PR per request, which would make a stack as slow to
  land as a plain chain.
- A stack lands on its own base. `land` refuses a PR whose GitHub stack
  lands on another branch than trunk.
- GitHub then rebases the remaining PRs onto trunk and pushes their
  branches itself. `land` waits for that, fetches, and finds its own rebase
  and push already done. GitHub's rebase keeps jj's change ids, so a
  bookmark that was in sync simply moves to GitHub's commits. One that was
  not would end up twice: the copy here and GitHub's rebase of the old one.
  So `land` does not merge below a bookmark of the same GitHub stack that
  differs from its branch on GitHub; it says to publish first. When the
  merge was made elsewhere and that can no longer be prevented, the plan
  warns, and the run stops after the check if the fetch did bring a second
  copy, before it rewrites anything.
- When the rebase would conflict, GitHub leaves the branch and marks the PR
  as conflicting. `land` then rebases here, where the conflict can be
  resolved. GitHub also reads as conflicting for a moment on its way to a
  rebase that succeeds, so `land` takes the answer only once it has stood
  for ten seconds. When GitHub has done neither by the end of the wait, a
  run that just made the merge stops ("land again in a moment") rather than
  rebase across GitHub's own; a later run that still finds the branch
  unmoved rebases here. The ten seconds are a rule of thumb: a rebase from
  GitHub that arrives later than that can cross the one made here. The push
  from here is then refused, or the change is here twice after the next
  fetch, and `land` stops and names the copies. Nothing is lost.
- GitHub moves the rest of a stack only after a merge made through GitHub.
  When a stack's bottom reached trunk by a push (`jj git push` of trunk, or
  a `ship` by an earlier version), the PR above stays based on the landed
  branch (seen on GitHub). `land` then finds nothing to merge below it,
  keeps the landed branch while that PR is based on it, and says to
  dissolve the stack: `publish --no-stack` points the PR at trunk, and the
  next `land` merges it.
- Jiji merges a GitHub stack itself and does not hand it to auto-merge. A
  PR still waiting on checks or a review is reported as waiting: `land`
  exits 3 and says to land again when it settles, and `watch` waits and
  merges it.
- `--bypass` merges the bottom PR alone. GitHub allows a bypass there only.
- On a trunk protected by a merge queue, the PRs are added to the queue
  through the same endpoint and GitHub lands them from there. An answer of
  "enqueued" to a merge request (GitHub gives it for a PR that is already
  in a queue) is reported as that, not as a merge.
- With squash, the message Jiji composes goes on the top PR of the request.
  GitHub writes the commits for the PRs below it, from each PR's title and
  commits.

`ready`, `draft`, `status`, `watch`, `--json` and `--dry-run` work the same
on a GitHub stack. On a host or repository without GitHub stacks, `--stack`
fails at its last step and says so; everything else is unaffected, and a
link made only because of the setting is left out without failing.
`ship` dissolves a GitHub stack it ships whole, and refuses one it would
ship in part (see `ship` above).

Not yet run against GitHub: `--bypass` on a GitHub stack and landing a
GitHub stack onto a queue-protected trunk are written to GitHub's
documentation of its asynchronous merge endpoint, and no repository with
repository rules or a merge queue was available to run them on. The same
holds for the "enqueued" answer, for a dissolve that leaves a queued PR
behind, for a merge request that finds another one already pending, and
for the refusal on a host without GitHub stacks. Everything else in this
section was run against github.com.

Write commands execute by default. Each prints its concrete plan before
execution, and reports completed, failed, and skipped steps afterward. Use
`--dry-run` to inspect a plan without executing it. Dry runs do not fetch,
snapshot working-copy edits, create lock/record files, push, or write to GitHub.
They inspect jj's last recorded local state. A ship dry run uses the last
fetched trunk; actual execution fetches and replans. Blocked plans never reach
the executor. Normal write commands first refresh local working-copy state.

## Review readiness

```sh
jiji ready topic --dry-run
jiji ready topic
jiji ready ws/tu2            # only the PRs up to and including ws/tu2
jiji draft topic
```

`ready` marks the stack's draft PRs ready for review; `draft` converts its
open PRs back to drafts. Nothing else changes: no fetch, push, retarget,
description, or comment update, and no local repository change. PRs
already in the requested state are listed and left alone, and segments
without a PR are noted. A stack with no open PRs is blocked (exit 3).
Execution re-reads each PR first; one that closed since the plan was read
fails its step and the rest still run. Remote-only stacks work too.

Landing still marks drafts ready on its own, so `ready` is only needed to
ask for review before landing.

## Auto-land and resume

```sh
jiji watch topic
jiji watch topic --resume
jiji watch topic --resume --no-bypass --method auto
jiji watch topic --dry-run
jiji jobs
```

`watch` (alias `auto-land`) runs the shared supervised landing loop in the
foreground, independently of whether the desktop app is open. It keeps going
through checks, reviews, and GitHub merge hand-offs. Ctrl-C or SIGTERM stops at
the next safe point on macOS/Linux; Enter also stops an interactive session.
An in-flight round finishes before stopping. Closed stdin in a pipeline does
not stop the job.

The desktop and CLI save progress and merge rules in `autoland.json` in the
Jiji data directory. A saved job is tied to its workspace, head bookmark,
Git remote and GitHub project. If the remote now points elsewhere, check
the new destination and start a fresh watch. To resume an older job with
no recorded destination, Jiji needs at least one saved PR link. All the
links, including those of merged PRs, must point to this project.
Stop a watch before resuming it in the other interface. Publish refreshes
saved jobs when the window regains focus. Only the process running a watch
can stop it.

`jobs` shows the last saved state. The CLI also looks in the previous
`.jj/jiji/cli-autoland.json` for stacks absent from the shared store.
Resuming one saves subsequent progress in the shared store and leaves the
original file intact. Use `--state-file PATH` on `watch` or `jobs` to work
exclusively with a separate file.

`--resume` restores that stack's progress and options after a stop, crash, or
restart, then checks fresh repository and GitHub facts. `--no-bypass` clears
a saved bypass and `--method auto` restores automatic method selection.
Start a fresh watch if the job is missing or already finished.

If `autoland.json` is damaged, Jiji reads the jobs it can and saves a copy
as `autoland-damaged-*.json` before the next write. It leaves unknown file
versions and damaged files supplied with `--state-file` alone.

Only one watch can run for a head bookmark across the repository's
workspaces. It holds the shared writer lock (`.jj/repo/jiji/cli.lock`)
at startup and during each round. Between rounds you can run another CLI
write, change a stack in Publish, or hide or restore work. If a write is
still running when a round comes due, the watch waits. It also waits out
GitHub rate limits without counting that time against its retry budget.
You can dismiss a finished job while another runs. External `jj` and
`git` commands don't take this lock.

## Review a PR or MR in a separate workspace

Use **Workspaces → From PR or MR** or the command palette. Paste a link,
`#17` for a pull request, or `!19` for a merge request. Review the project,
Git remote, ref, full head ID and destination. Open an existing workspace
on that commit or choose a name and a new folder outside the repository.
A sibling folder works even if a dotfiles repository contains both paths.
The new tab selects the requested commit. Its working copy is a fresh child.

```sh
jiji pr checkout https://github.com/team/project/pull/17 --dry-run --json
jiji pr checkout 17 ../project-review --remote origin --head <full-id>
jiji pr checkout '!19' --name review-19
```

A preview reads the configured Git remote's advertisement. GitHub and
Forgejo-style links use `refs/pull/N/head` and GitLab uses
`refs/merge-requests/N/head`. These refs must be available on the base
project. Use numeric input and `--remote` for a custom host alias. Git
handles access. Jiji never clones a URL from a request or registers a fork
remote. Checkout downloads Git objects, rechecks the head and refuses a
moved request. It leaves branches and the original files in place. Imported
objects can remain after a failed checkout.

## Review and authentication

```sh
jiji pr list
jiji pr show 753
jiji pr fetch 753 --bookmark review/predictions
jiji pr rerun 753 --dry-run
jiji pr rerun 753
jiji auth status
jiji auth login --with-token < /path/to/token-file
jiji auth logout
```

PR fetch creates a new local bookmark using the base repository's PR ref, so
fork PRs work too. Existing local bookmark names are refused. CI reruns target
failed GitHub Actions jobs on the PR's current head; refusals return a nonzero
exit code. Both operations support `--dry-run`.

See [forge setup and capabilities](forges.md) for GitLab.com, Codeberg and
Cursor Origin. Select the account with `jiji auth --host gitlab.com status`.
Jiji checks the system keychain first. For github.com it then tries
`GITHUB_TOKEN` and `GH_TOKEN`, even if `GH_HOST` names another host.
Finally it asks `gh` for credentials for the repository's host. Login reads
the token from stdin and never prints it. Logout removes only Jiji's
keychain entry and works with `JIJI_OFFLINE=1`.

## JSON and exit codes

`--json` produces a single JSON value for ordinary commands. Plan commands
return `{ "plan": ..., "outcome": ... }`; a dry run or blocked plan has a null
outcome. A land plan's actions include `checkLanded` (the trunk check behind
each merge) and, on a GitHub stack, `awaitRestack`; a `mergePr` action lists
the PRs that land with it in `with` and the stack's number in `stack`. The
steps that rewrite name the commits they are about: `rebaseOntoTrunk` has
`off` (the landed parents trunk replaces), `cleanupBookmark` has `commit`,
`abandonLanded` has `commits`. The one step for someone else's PR on the
stack is `retargetOther` (`number`, `author`, `branch`, `fromBase`,
`toBase`). A blocker has `message`, `wait`
(waiting alone can clear it) and `fetch` (a branch moved on GitHub since the
last fetch). A publish plan carries its `options` and may include `unstack`
and `linkStack` actions; `unstack` lists in `members` the open PRs that
leave the stack with it, bottom first, and `linkStack` lists in `above` the
PRs above the published head that go into the stack on top: the ones that
were in it, or someone else's that `--stack` takes in. Under the setting that links
new stacks, `options.stack` reads `linkNew` for a publish that was given
neither flag. A ship plan's actions for PRs are `pushBranches`, `unstack`,
`retargetPr`, `confirmMerged` (`numbers`) and `retargetAbove` (`theirs` says
whether the PR is someone else's). A PR has `author` when GitHub names one,
and in a GitHub stack a `stack` object (`number`, `position`, `size`,
`base`). A stack has `githubStack` (`number`, `linked`) and `others`, the
PRs on it that are someone else's; a change someone else's branch holds has
`held`. A segment that was taken over has `takenOver` (`bookmark`,
`remote`, `number`, `author`), in a stack and in a publish plan.
`take-over` and `give-back` return the same `{ "plan": ..., "outcome": ... }`:
the plan has `givingBack`, `number`, `author`, `title`, `branch`,
`baseBranch`, `remote`, and its actions are `fetch`, `takeOver` (with the
PR's `base` and `head` as GitHub had them when the plan was made) and
`giveBack`. Stack listing returns the repository
path, trunk, stacks, hidden local count, and any truncation warnings. `watch --json` emits newline-delimited
`{ "event": "autoLand", "state": ... }` records as its state changes.

Errors are written to stderr. With `--json`, errors have the shape
`{ "error": { "code": "...", "message": "..." } }`. No human progress text
is mixed into JSON stdout.

| Exit | Meaning |
| --- | --- |
| 0 | Successful command or successful dry run |
| 1 | Repository, authentication, network, persistence, or execution failure |
| 2 | Invalid arguments or ambiguous/missing head selection |
| 3 | A plan is blocked (`watch --dry-run` allows conditions it can wait through) |
| 130 | Auto-land stopped at the user's request |

`status` is an inspection command: a successful inspection returns 0 even when
its displayed landing plan is blocked. `land --dry-run` returns 3 for such a
plan, making it useful for scripting readiness checks.

## Inspect a file

```sh
jiji file history src/main.rs --limit 50
jiji file history -r 'main' src/main.rs --json
jiji file compare --from @- src/main.rs
jiji file compare --from @- --from-path old.rs src/new.rs
```

Both commands snapshot local edits before reading. The history follows
single-parent copies and renames when the backend finds an unambiguous
source. Use the full commit IDs from JSON to pin the two sides even
after a change is rewritten. Each side can contain up to 16 MiB.
MCP clients can call `file_history` to page through recorded revisions.

## Remote branch checks

`jiji check-remote [--remote NAME] [--json]` compares advertised branch
tips with the remote bookmarks jj last imported. It uses Git's
`ls-remote`, respects the configured fetch remotes and branch filters,
and does not fetch objects, import refs or snapshot a dirty working copy.
Repeat `--remote` to select more than one. Each result has `remote`,
`added`, `moved` and `removed`. A moved tip can be a force-push or a new
commit. Fetch to inspect the difference.

In the desktop palette choose **Check remote branches without fetching**.
Hover over the result in the title bar for details. Clicking that button
performs a fetch. Automatic checks are optional in Settings.

## Browser review

```sh
jiji web export -r @ ../review.html
jiji web apply ../jiji-feedback.json --dry-run
jiji web apply ../jiji-feedback.json
```

Keep the export and the feedback outside the checkout so jj won't include
either file in `@`. The HTML works offline. A `.json`
destination exports data for a trusted browser viewer. Existing notes
and marks are excluded unless you add `--include-review`. A returned
review is applied as `agent:browser` by default, subject to a revision
and review version check. See [browser review](../web/README.md) for
attribution, limits, and the standalone web client.
