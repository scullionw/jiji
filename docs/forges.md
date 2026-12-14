# Publishing to a forge

Open **Publish** to see which remote and project Jiji detected. Click
**Connect** to verify the account. To start from a branch, right-click
its bookmark in Workbench or Bookmarks. You can preview a publish through
that branch, visit an existing request or open the service’s compose page
for a branch you already pushed. Cursor Origin uses the in-app plan.
Right-click the repository breadcrumb to open the project.

Git pushes and API calls have separate credentials. The desktop and CLI
check Jiji’s system keychain entry for the chosen host, then the environment,
then the corresponding command-line tool on your path.

| Project host | Token environment variables, in order | CLI |
| --- | --- | --- |
| `github.com` | `GITHUB_TOKEN`, `GH_TOKEN` | `gh` |
| `gitlab.com` | `GITLAB_TOKEN`, `GLAB_TOKEN` | `glab` |
| `codeberg.org` | `CODEBERG_TOKEN`, `FORGEJO_TOKEN` | `tea` |
| `origin.cursor.com` | `CURSOR_ORIGIN_TOKEN` | `origin` |

`jiji auth` defaults to `github.com`. Choose the host explicitly for other
services. Login validates a token read from standard input. Logout removes
only Jiji’s entry. An environment variable or CLI session can still work.

```sh
jiji auth --host gitlab.com status
jiji auth --host gitlab.com login --with-token < /path/to/token-file
jiji auth --host gitlab.com logout
```

## One request for each change

Right-click a change in Workbench and choose **Preview a Request per Change**.
That change is the tip, even if the local stack continues above it. In
Publish you can also choose **More → One request per change**. The proposed
branch names come from each change’s first line. Select **Edit branch** to
change one, or **Group by bookmark** to return to the default grouping.
Existing bookmarks keep their names. A local preview is available while
signed out. Connect and check the plan before publishing.

The equivalent CLI command is `jiji publish topic --per-change --dry-run`.
See [CLI publishing](cli.md) for branch overrides and replay.

## Check the plan first

```sh
jiji pr list
jiji publish topic --dry-run
jiji publish topic --draft
jiji pr show 42
jiji land topic --dry-run
```

For a multi-layer stack, publish makes a chain of requests. Each layer
targets the preceding layer. Republishing matches requests by branch,
updates their bases and leaves manually edited text alone when both sides
changed. A pull request from a fork with the same branch name does
not become your local branch’s request.

Publish checks the exact jj operation and destination again before the
push. Even an editor save can change the operation. If Publish stops,
completed steps such as bookmark creation and changes to request bases
still apply. Refresh, review the new plan and publish the remaining work.
Check that the requests point to their intended bases before merging.

**Land** checks the current head, checks the service’s merge policy and
requests a direct merge of a reviewed commit. It then checks the result
against the repository before removing local work. For ordinary chains,
work up from the bottom. **Ship** pushes directly to trunk. Read its
warning if the forge is disconnected. Check the status of related
requests on the service afterward.

## Service differences and test coverage

- GitHub supports native stack links, Actions reruns, bypass and merge
  automation when available. These controls are specific to GitHub.
- GitLab.com supports subgroup paths, merge requests, pipeline checks and
  draft status. A review checkout reads `refs/merge-requests/N/head`.
- Codeberg uses Forgejo pull requests, reviews and commit statuses.
  To find a merged request, Jiji uses the [branch filter added in Forgejo 16](https://forgejo.org/2026-07-release-v16-0/).
  Forgejo lists a single issue's comments in one response, as shown in
  its [OpenAPI schema](https://try.next.forgejo.org/swagger.v1.json).
  A `warning` check requires attention and stops auto-land. A draft gets a
  fresh mergeability check after promotion, before any merge attempt.
- Cursor Origin uses dependent requests. Jiji declines a direct merge of
  a native Origin stack or a write to an inbound mirror. Verification
  reports the service name when it has no account username to show.
- GitLab, Codeberg and Origin can list multiple requests from the same
  project branch, including requests targeting different release lines.
  Publish, Land, Ship and draft changes stop if they would have to choose
  between them. Unrelated branches remain available.
- For GitLab, Codeberg and Origin, the overview reads checks and review
  badges for up to 16 local-project requests, four at a time. Inspect a
  request by number for fresh results. A [GitLab approval](https://docs.gitlab.com/api/merge_request_approvals/)
  needs an actual vote. Codeberg approvals must apply to the displayed
  commit. Missing reviews leave the badge blank. Land rechecks policy
  and stops if it cannot verify requests for changes on Codeberg.
- API destinations are restricted to recognized hosts. The new adapters
  use fixed HTTPS endpoints and reject redirects. Private installations
  of GitLab and Forgejo are outside the supported host list.
- Set `JIJI_OFFLINE=1` for offline testing. The test suite exercises
  authentication routing and local HTTP fixtures with dummy credentials,
  including multi-layer creation, replay and merge guards. The new
  adapters are experimental until each service passes a live smoke test.
  Before releasing, use a disposable project per service, publish two
  dependent requests twice, confirm the second plan has no duplicate
  writes, verify a failed check and a changed head stop a merge, then
  land and verify trunk. Check branch protections and request links.

See the [GitLab merge request API](https://docs.gitlab.com/api/merge_requests/),
[GitLab notes API](https://docs.gitlab.com/api/notes/),
[Forgejo API guide](https://forgejo.org/docs/latest/user/api/usage/),
[Origin API](https://docs.grok.com/build/agents-window/api/origin) and
[Origin CLI](https://docs.grok.com/build/agents-window/origin/cli/reference/commands).

## Gerrit

Right-click a mutable change and choose **Upload to Gerrit** or **Update
from Gerrit**. The command palette also offers both actions for other
Git remotes. Review the target and patch sets, then click **Upload stack**
or **Apply patch set**. A changed parent offers **Review update**.

Configure the target in jj, or pass `--remote` and `--branch`. Jiji
recognizes a `gerrit` remote, a `*.googlesource.com` project, SSH port
29418 and jj’s `gerrit` settings. The Git fetch and push destinations
must agree. Upload needs an installed `jj` with `jj gerrit upload` on
your path. Gerrit uses Git credentials.

```sh
jj config set --repo gerrit.default-remote origin
jj config set --repo gerrit.default-remote-branch main
jiji gerrit upload -r @ --dry-run
jiji gerrit upload -r @
jiji gerrit update -r @- --dry-run
jiji gerrit update -r @- --patch-set 2
```

**Upload** plans the linear mutable stack through the selected tip. It
uses a pinned operation and commit, lets jj generate transient
`Change-Id` trailers and reports the review links from the server. Each
verified upload records its exact Git patch-set commit in Jiji’s data
directory, shared by workspaces for that project and target branch.
Another upload checks the advertised refs for every recorded layer.
A newer patch set on a parent blocks the whole stack. These are client
checks. A concurrent server change after the last check can still race
the push.

**Update** fetches the latest advertised patch-set object without moving
bookmarks, tracking refs or `FETCH_HEAD`. Even a dry run of Update needs
that object. It checks `Change-Id`, previews affected paths, applies the
patch to the current parent and rebases descendants in one undoable
operation. If you changed the same local revision, inspect the preview
before adding `--replace-local`. Pass `--patch-set N` to stop when the
latest version differs from the one you reviewed. Undo can restore your
work locally. Remote uploads stay on Gerrit.

Before a first upload on another machine, or after an interrupted upload,
check an existing change with `jiji gerrit update -r @ --number 301 --dry-run`.
Jiji cannot detect an unknown review by number until the server reports
its link or you supply the number. If a first upload failed and no number
was recorded, search Gerrit for each unverified `Change-Id` in the preview.
Only when no review exists, use **Retry after checking Gerrit** or
`jiji gerrit upload --retry-unverified`. Known patch sets still require
verification. If a server hides patch-set refs,
Jiji cannot verify them. Use the service to inspect the request. The
integration test `python3 scripts/test-gerrit.py` uses the real jj CLI
and a disposable Git receive hook. It does not cover live Gerrit access
controls, plugins or email notifications.

See [jj’s Gerrit workflow](https://docs.jj-vcs.dev/latest/gerrit/) and
[Gerrit’s change refs](https://gerrit-review.googlesource.com/Documentation/intro-user.html).
