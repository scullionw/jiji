const test = require("node:test");
const assert = require("node:assert/strict");
const {
  parsePatch,
  openSource,
  indexDoc,
  githubURL,
  openGitHub,
  empty,
  restore,
  change,
  actions,
  indexRows,
  page,
  search,
  viewedPlan,
  sendViewed,
  Engine,
} = require("./worker.js");

const one = "--- a/one\n+++ b/one\n@@ -1,2 +1,2 @@ example\n hello\n-world\n+there\n";
const two = "--- a/two\n+++ b/two\n@@ -2,0 +3 @@\n+extra\n";
const head = "a".repeat(40),
  base = "b".repeat(40);
const commit = { sha: head, commit: { author: { name: "Someone" }, message: "An update\n\nTests" } };
const url = "https://github.com/team/proj/pull/46";
const pr = {
  title: "An update",
  user: { login: "sam" },
  node_id: "test",
  commits: 1,
  changed_files: 1,
  base: { sha: base, ref: "main" },
  head: { sha: head, ref: "topic", repo: { full_name: "team/proj" } },
};
const file = {
  filename: "one",
  patch: one.slice(one.indexOf("@@")),
  deletions: 1,
  additions: 1,
  status: "modified",
  sha: head,
};
const response = (data) => new Response(JSON.stringify(data));

test("unified patches, quoted UTF-8 Git paths, no newline and binary headers", () => {
  const [a, b] = parsePatch(one + two);
  assert.deepEqual([a.path, a.additions, a.deletions, a.hunks.length], ["one", 1, 1, 1]);
  assert.equal(b.hunks[0].newStart, 3);
  const [quoted, image] = parsePatch(
    'diff --git "a/r\\303\\251 sum" "b/r\\303\\251 num"\nrename from "r\\303\\251 sum"\nrename to "r\\303\\251 num"\n@@ -1 +1 @@\n--- heading\n+++ other\n\\ No newline at end of file\ndiff --git a/a b/b\nBinary files a and b differ\n',
  );
  assert.equal(quoted.path, "ré num");
  assert.equal(quoted.from, "ré sum");
  assert.equal(quoted.hunks[0].lines[1].eof, true);
  assert.equal(image.kind, "binary");
  assert.throws(() => parsePatch("<script>wat</script>"));
  assert.ok(parsePatch(one.slice(0, -7))[0].partial);
});

test("Find returns offsets into the original line even when lowercase expands", async () => {
  const text = "İstanbul 🚆 — Next()";
  const doc = await openSource({ patch: "--- /dev/null\n+++ b/routes\n@@ -0,0 +1 @@\n+" + text + "\n" });
  for (const [query, expected] of [
    ["next()", "Next()"],
    ["i", "İ"],
    ["🚆", "🚆"],
    ["İsta", "İsta"],
  ]) {
    const [hit] = search(doc, query).matches;
    assert.equal(text.slice(hit.start, hit.end), expected);
  }
});

test("large patches have bounded pages, aligned rows, and cross-file search", async () => {
  const rows = 21000;
  const doc = await openSource({
    patch:
      one +
      "--- /dev/null\n+++ b/tail\n@@ -0,0 +1," +
      rows +
      " @@\n" +
      Array.from({ length: rows }, (_, i) => "+Line" + i + "\n").join(""),
  });
  const index = indexRows(doc.files[0], true);
  assert.deepEqual([index.rows[2].a.old, index.rows[2].b.next], [2, 2]);
  const result = search(doc, "line20999");
  assert.equal(result.matches[0].file, 1);
  const last = page(indexRows(doc.files[1], false), { target: result.matches[0] });
  assert.equal(last.at, 21000);
  assert.equal(last.rows.length, 160);
  assert.equal(last.rows.at(-1).a.line.text, "Line20999");
});

test("an exact, unique shifted hunk keeps its note and mark. Duplicates and changed context do not", async () => {
  const doc = await openSource({ patch: one });
  let state = change(doc, empty(), { kind: "mark", file: 0, reviewed: true });
  state = change(doc, state, { kind: "note", file: 0, hunk: 1, side: "new", line: 2, body: "Recheck" });
  const moved = await openSource({ patch: one.replace(/1,2/g, "8,2") });
  assert.equal(restore(moved, state).notes[0].line, 9);
  assert.equal(restore(moved, state).notes[0].state, "moved");
  assert.deepEqual(restore(moved, state).decisions, [[true]]);
  assert.equal(actions(moved, state).actions[1].anchor.line[1], 9);
  for (const patch of [
    one + one.slice(one.indexOf("@@")),
    one.replace(" hello", " Hello"),
    one + "\\ No newline at end of file\n",
  ]) {
    const edited = await openSource({ patch });
    assert.equal(restore(edited, state).notes[0].state, "stale");
    assert.deepEqual(actions(edited, state).actions, []);
  }
  state = change(doc, state, { kind: "resolve", id: state.notes[0].id });
  assert.equal(actions(doc, state).actions.length, 1);
});

test("offline bundle transfers only explicit edits on the original revision", async () => {
  const bundle = {
    format: "jiji.review/1",
    commit_id: head,
    change_id: "mno",
    version: 3,
    files: [
      {
        reviewHunks: 1,
        diff: {
          path: "a.txt",
          status: "added",
          content: {
            kind: "text",
            hunks: [{ oldStart: 1, newStart: 1, lines: [{ kind: "added", segments: [{ text: "added" }] }] }],
          },
        },
      },
    ],
  };
  const engine = new Engine();
  const view = await engine.open({ bundle });
  assert.equal(view.doc.files[0].additions, 1);
  assert.equal(view.state.durable, false);
  await engine.call("edit", { kind: "note", file: 0, hunk: 1, side: "new", line: 1, body: "Hello" });
  const result = await engine.call("feedback");
  assert.deepEqual(result, {
    format: "jiji.feedback/1",
    commit_id: head,
    change_id: "mno",
    version: 3,
    actions: [{ action: "note", path: "a.txt", anchor: { hunk: 1, line: ["new", 1] }, body: "Hello" }],
  });
  await assert.rejects(
    engine.call("edit", { kind: "note", file: 0, hunk: 1, side: "new", line: 4, body: "Hello" }),
  );
});

test("parses public GitHub review URLs and rejects foreign origins and ambiguous routes", () => {
  assert.equal(githubURL(url + "/files").number, 46);
  assert.equal(githubURL(url + "/commits/" + head).commit, head);
  assert.equal(githubURL("/team/proj/compare/main...feat/ui").head, "feat/ui");
  assert.equal(githubURL("/team/proj/compare/feat/ui").base, null);
  for (const path of [
    "https://example.org/owner/name/pull/2",
    "https://u:pw@github.com/team/proj/pull/1",
    url + "/../",
    url + "/commits/tooShort",
    "/team/proj/compare/...feature",
  ]) {
    assert.throws(() => githubURL(path), path);
  }
});

test("GitHub snapshots detect changing heads and flag API limits and missing patches", async (t) => {
  let fetches = 0;
  t.mock.method(globalThis, "fetch", async (address, options) => {
    assert.ok(address.startsWith("https://api.github.com/repos/team/proj/"));
    assert.equal(options.credentials, "omit");
    assert.equal(options.redirect, "error");
    assert.equal(options.headers.Authorization, undefined);
    if (address.endsWith("/46")) {
      fetches++;
      return response(fetches === 4 ? { ...pr, head: { ...pr.head, sha: base } } : pr);
    }
    if (address.includes("/commits?")) return response([commit]);
    if (address.includes("/files?")) return response([{ ...file, patch: undefined }]);
    if (address.includes("/compare/")) {
      return response({
        commits: [commit],
        merge_base_commit: { sha: base },
        files: Array.from({ length: 300 }, (_, i) => ({ ...file, filename: "f" + i })),
      });
    }
    if (address.includes("/commits/" + head))
      return response({ ...commit, parents: [{ sha: base }], files: [file] });
    throw new Error(address);
  });
  const doc = await openGitHub(url);
  assert.equal(doc.files[0].partial, true);
  await assert.rejects(openGitHub(url), /changed/);
  assert.equal((await openGitHub(url + "/commits/" + head)).commit, head);
  assert.match((await openGitHub("/team/proj/compare/stable...test")).warnings[0], /300/);
});

test("viewed sync plans both directions, rejects changed head and sends no notes", async (t) => {
  let sha = head,
    sent = 0;
  t.mock.method(globalThis, "fetch", async (url, opts) => {
    assert.equal(url, "https://api.github.com/graphql");
    assert.equal(opts.headers.Authorization, "Bearer temporary");
    assert.ok(!opts.body.includes("private"));
    if (opts.body.includes("mutation")) {
      sent++;
      return response({ data: { decision: { pullRequest: { headRefOid: sha, baseRefOid: base } } } });
    }
    return response({
      data: {
        node: {
          headRefOid: sha,
          baseRefOid: base,
          files: {
            nodes: [
              { path: "one", viewerViewedState: "UNVIEWED" },
              { path: "two", viewerViewedState: "VIEWED" },
            ],
            pageInfo: { hasNextPage: false },
          },
        },
      },
    });
  });
  const doc = await indexDoc({ node: "id", revision: head, head, base, pull: 46, files: parsePatch(one + two) });
  const state = change(doc, change(doc, empty(), { kind: "note", body: "private", file: 0 }), {
    kind: "mark",
    file: 0,
    reviewed: true,
  });
  const plan = await viewedPlan(doc, state, "temporary");
  assert.equal(plan.pull[0].path, "two");
  assert.equal(plan.push[0].path, "one");
  assert.equal(sent, 0);
  await sendViewed(doc, plan, "temporary");
  assert.equal(sent, 1);
  sha = base;
  await assert.rejects(viewedPlan(doc, state, "temporary"), /changed/);
});

test("short pages include the target and continuous offsets default to the first row", async () => {
  const engine = new Engine();
  await engine.open({
    patch: "--- /dev/null\n+++ b/path\n@@ -0,0 +1,200 @@\n" +
      Array.from({ length: 200 }, (_, i) => "+row " + i + "\n").join(""),
  });
  const target = { hunk: 1, lineIndex: 98 };
  for (const split of [false, true]) {
    for (const list of [false, [0]]) {
      for (const size of [1, 5, 50, 160]) {
        const result = await engine.call("page", { file: 0, target, list, split, size });
        assert.equal(result.rows.length, size);
        const row = result.rows[result.at - result.first];
        assert.equal((row?.a || row?.b)?.line.text, "row 98");
      }
    }
    const scroll = { file: 0, split, list: true, size: 5 };
    const first = await engine.call("page", scroll);
    assert.equal(first.first, 0);
    assert.equal(first.rows[0].heading, true);
    const next = await engine.call("page", { ...scroll, start: 6.5 });
    assert.equal(next.first, 6);
    assert.equal(next.rows.length, 5);
  }
});

test("jumping into a continuous review pages the same paired rows, even when earlier files are folded", async () => {
  const engine = new Engine();
  const files = Array.from({ length: 750 }, (_, i) => one.replaceAll("one", "file" + i)).join("");
  const { doc } = await engine.open({ patch: files });
  const list = doc.files.map((_, i) => i);
  const base = { file: 432, target: { hunk: 1, lineIndex: 2 }, list, folded: [0, 1, 2], split: true };
  const selected = await engine.call("page", base);
  assert.equal(selected.total, 747 * 4 + 3);
  assert.equal(selected.rows.length, 160);
  const row = selected.rows[selected.at - selected.first];
  assert.equal(row.file, 432);
  assert.equal(row.b.line.text, "there");
  assert.equal(row.a.line.text, "world");
  const end = await engine.call("page", { file: 432, list: true, start: 5000, split: true });
  assert.equal(end.rows.at(-1).file, 749);
  assert.equal(end.first + end.rows.length, end.total);
  const unfolded = await engine.call("page", { ...base, split: false, folded: [] });
  assert.equal(unfolded.total, 750 * 5);
  assert.equal(unfolded.rows[unfolded.at - unfolded.first].a.peer, "world");
});
