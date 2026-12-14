# Jiji in a browser

Open the [local demo](http://127.0.0.1:8090/?demo) after running this at
the repository root. No build, sign-in, repository or API key is needed.

```sh
python3 -m http.server 8090 --directory web --bind 127.0.0.1
```

Drop a unified diff, paste `jj diff --git` or `git diff` output, choose a
Jiji JSON export, or paste a public GitHub URL. Press `S` for split view,
`A` to scroll through every file, `J` and `K` to move, and `Ctrl/⌘ F` to
find text across the entire change. Click a line number to comment.
`R` marks a file, `N` jumps to the next unread one, `B` shows notes and
`?` lists shortcuts.

## Exchange a review without a server

```sh
jiji web export -r @ ../review.html
# After the reader chooses Export and returns the JSON
jiji web apply -r @ ../jiji-feedback.json --dry-run
jiji web apply -r @ ../jiji-feedback.json --agent teammate
jiji review notes
```

Run these commands at the repository root. Keep both the export and the
downloaded feedback outside that workspace. When reviewing `@`, the CLI
checks both paths so the files cannot change the revision being reviewed.
Even `--dry-run` snapshots the working copy before checking the review.
If jj already recorded a download, move it out and export a fresh review.

The HTML contains the app, patch, context, filenames, revision
IDs and any inline images. It runs offline with network connections
disabled. Treat it like source code and open HTML only from a trusted
sender. Use `.json` as the export extension to read the data in your
own copy of this site. Both formats exclude hidden text between hunks.
Existing review notes and ownership are private unless you request
`--include-review`. Inherited notes are read-only.

The feedback file carries the original commit, change and review version.
An invalid decision or changed version rejects the batch. Decisions are
attributed to `agent:browser` by default. Pass `--human` only for your own
decisions. A reply can set file or hunk marks for that identity and add
notes. Existing notes, source files and published reviews are untouched.
Preview a reply before importing it. Resolved, inherited and stale notes
are omitted. For a GitHub URL or raw patch, Export creates a `jiji.notes/1`
document for a teammate or agent. Only feedback on a native Jiji export
has the revision information needed for `jiji web apply`.

The viewer accepts 5,000 files, 600,000 patch lines and 64 MiB per
review. Missing or truncated text is labeled and can only be marked as
a file. Search stops after 10,000 matching lines. The CLI accepts up
to 10,000 decisions and 8 MiB of feedback in one operation.

## Public GitHub reviews

The public reader makes [direct GitHub API requests](https://docs.github.com/en/rest/using-the-rest-api/using-cors-and-jsonp-to-make-cross-origin-requests)
without cookies. Open a pull request, one of its commits, a standalone
commit or a three-dot comparison. `?github=` takes a URL-encoded GitHub
link. Use the commit picker to narrow the review and **Stack** to see
neighboring PRs with matching branches. Changes to a PR's head or base
during a load cancel the load. Related lookups consider the first 100
matching open PRs on either side.

[GitHub's PR endpoints](https://docs.github.com/en/rest/pulls/pulls#list-pull-requests-files)
limit file and commit lists to 3,000 and 250 respectively.
[Branch comparisons](https://docs.github.com/en/rest/commits/commits#compare-two-commits)
return at most 300 files. Check the warning bar for incomplete coverage.
If the API omits text or throttles requests, open a local diff instead.

**Viewed sync** is optional and only available on whole PRs. On a trusted
HTTPS or localhost instance, enter a temporary token for GitHub and
preview the proposed changes. Import brings viewed files into untouched
local reviews. Update sends the listed file paths and decisions directly
to [GitHub's Viewed mutations](https://docs.github.com/en/graphql/reference/pulls#markfileasviewed).
Hunk decisions must cover the whole file to mark it viewed. The worker
checks both tips again before syncing. These updates are separate GitHub
requests and a failure can leave part of a list applied. Reload and
preview again after any error. The token stays in memory for that dialog.
Notes are never sent to GitHub.

## Storage and integration

The static site uses a worker to parse, fingerprint, search and page
through rows. The host renders a small window of files and lines. A
service worker caches four static assets for offline use. The local
review ledger in IndexedDB holds fingerprints, file paths, decisions and
notes. GitHub PR and range keys follow pushes, individual commits have
their own keys, patches use a content hash, and native exports use the
commit plus ledger version. Only unambiguous matches carry decisions
between versions. Edits from an outdated tab are rejected. If persistent
storage is unavailable, export feedback before closing the tab.

Serve `index.html`, `app.js`, `style.css`, `worker.js` and `sw.js` from a
dedicated HTTPS directory. For an embedded viewer only the middle three
files are needed, on the same origin. The element fills its parent.
Load the script once and pass `src` or call `open`.

```html
<div style="height: 80vh"><jiji-review></jiji-review></div>
<script src="/review/app.js"></script>
<script>
  const reader = document.querySelector("jiji-review")
  reader.addEventListener("reviewchange", e => console.log(e.detail.serial))
  reader.open({patch: "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-before\n+after\n"})
</script>
```

The embedded component leaves the host's URL, document title and service
workers alone. See [index.d.ts](index.d.ts) for the custom element and
optional async `backendFactory` contract. One backend owns one review.
`close()` cancels work when the component closes or opens another source.
Hosts providing GitHub features must use trusted manifests and implement
their own token-handling policy.

## Checks

Run `node --test web/worker.test.cjs` with Node 24. The test suite stubs
GitHub and exercises changed revisions and partial results. Build
`cargo build --locked -p jiji-cli` and see the
[review workflow](../.github/workflows/review.yml) for the Chromium and
WebKit integration checks with Playwright. The tests use a temporary
localhost server and disposable repositories.
