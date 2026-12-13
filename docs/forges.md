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
changed. A fetch or a push that partially succeeds can change the next
plan. Review it again before retrying. A pull request from a fork with
the same branch name does not become your local branch’s request.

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
- Cursor Origin uses dependent requests. Jiji declines a direct merge of
  a native Origin stack or a write to an inbound mirror. Verification
  reports the service name when it has no account username to show.
- For GitLab, Codeberg and Origin, the overview reads checks for up to
  16 local-project requests, four at a time. Inspect a request by number
  for fresh checks. Land reads checks again. Unsupported or uncertain
  results can leave a request pending.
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

