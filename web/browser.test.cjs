// End-to-end checks against the same four files a static host serves and
// the offline artifact built into the CLI. All repositories are disposable.
const { test, before, after } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { execFileSync } = require("node:child_process");
const { pathToFileURL } = require("node:url");
const playwright = require("playwright");

const cli = path.resolve(process.env.JIJI_CLI || path.join(__dirname, "../target/debug/jiji"));
const engine = process.env.JIJI_BROWSER || "chromium";
const server = http.createServer((req, res) => {
  const file = req.url.split("?")[0].slice(1) || "index.html";
  const types = {
    "index.html": "text/html",
    "sw.js": "text/javascript",
    "style.css": "text/css",
    "app.js": "text/javascript",
    "worker.js": "text/javascript",
  };
  if (!Object.hasOwn(types, file)) return res.writeHead(404).end();
  res.writeHead(200, { "Content-Type": types[file] + "; charset=utf-8" });
  res.end(fs.readFileSync(path.join(__dirname, file)));
});
let browser, url;
before(async () => {
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  url = "http://127.0.0.1:" + server.address().port + "/";
  browser = await playwright[engine].launch({ executablePath: process.env.JIJI_BROWSER_BIN, headless: true });
});
after(async () => {
  server.close();
  await browser?.close();
});

async function setup(t) {
  const context = await browser.newContext({ viewport: { width: 1360, height: 810 } });
  const errors = [];
  context.on("page", (p) => p.on("pageerror", (err) => errors.push(String(err))));
  context.on("request", (req) => {
    if (/^https?:/.test(req.url()) && !req.url().startsWith(url)) errors.push(req.url());
  });
  context.setDefaultTimeout(7000);
  t.after(async () => {
    await context.close();
    assert.deepEqual(errors, []);
  });
  return context.newPage();
}

async function note(page, line, body) {
  await page.locator('.gutter[data-side="new"][data-line="' + line + '"]').click();
  await page.getByLabel("Note", { exact: true }).fill(body);
  await page.getByRole("button", { name: "Save note" }).click();
  await page.locator(".discussion").getByText(body, { exact: true }).waitFor();
}
const markHunk = '.hunk [data-action="mark"]';
const readHunk = markHunk + "[aria-pressed=true]";

test("inline comments, split layout, conflict between tabs and saved progress", async (t) => {
  const tab = await setup(t);
  await tab.goto(url);
  await tab.locator(".example").click();
  await tab.getByText("Saved in this browser").waitFor();
  assert.ok((await tab.locator(".word").count()) >= 2);
  const stale = await tab.context().newPage();
  await stale.goto(url + "?demo");
  await stale.locator(markHunk).first().waitFor();
  await tab.locator(markHunk).first().click();
  await tab.locator(readHunk).waitFor();
  await stale.locator(markHunk).first().click();
  await stale.getByText(/Another tab changed/).waitFor();
  await note(tab, 12, "Is midnight inclusive?");
  assert.ok(tab.url().includes("?demo"));
  await tab.reload();
  await tab.locator(readHunk).waitFor();
  await tab.locator(".notes-button").click();
  await tab.getByText("Is midnight inclusive?", { exact: true }).waitFor();
  await tab.locator(".notes-button").click();
  await tab.locator(".split").click();
  await tab.locator(".cell+.cell").first().waitFor();
  await tab.emulateMedia({ colorScheme: "dark" });
  await tab.setViewportSize({ width: 390, height: 844 });
  await tab.locator(".side").waitFor({ state: "hidden" });
  const view = tab.locator(".viewport");
  await view.evaluate((el) => {
    el.scrollLeft = 90;
  });
  await tab.waitForFunction(() => {
    const el = document.querySelector("jiji-review").shadowRoot;
    const pane = el.querySelector(".viewport");
    const right = el.querySelector(".cell+.cell");
    return (
      pane.scrollLeft > 0 &&
      Math.abs(right.getBoundingClientRect().left - pane.getBoundingClientRect().left - pane.clientWidth / 2) < 1
    );
  });
  await tab.locator(".toggle-files").click();
  await tab.getByLabel("Filter files").fill("test");
  await tab.locator(".filename").click();
  await tab
    .locator(".pathbar")
    .getByText(/schedule.test/)
    .first()
    .waitFor();
  assert.ok(await tab.locator(".side").isHidden());
});

test("large file sizes survive an offline review without implying a complete patch", async (t) => {
  const tab = await setup(t);
  await tab.goto(url);
  const content = { kind: "tooLarge", oldSize: 2000, newSize: 24000000 };
  const bundle = {
    format: "jiji.review/1",
    commit_id: "a".repeat(40),
    change_id: "abc",
    version: 1,
    files: [{ reviewHunks: 0, diff: { path: "photo.png", status: "modified", content } }],
  };
  await tab.locator("input[type=file]").setInputFiles({
    name: "large.json",
    mimeType: "application/json",
    buffer: Buffer.from(JSON.stringify(bundle)),
  });
  await tab.getByText(/Old 2,000 bytes → New 24,000,000 bytes · This patch is incomplete/).waitFor();
});

test("Find reveals a distant match on a long line and clears stale highlights", async (t) => {
  const tab = await setup(t);
  await tab.goto(url);
  await tab.locator("input[type=file]").setInputFiles({
    name: "long.diff",
    mimeType: "text/plain",
    buffer: Buffer.from("--- /dev/null\n+++ b/path\n@@ -0,0 +1 @@\n+İ " + "x".repeat(5500) + " Next()\n"),
  });
  await tab.locator(".row").first().waitFor();
  for (const split of [false, true]) {
    if (split) await tab.locator(".split").click();
    await tab.keyboard.press("Control+f");
    const input = tab.getByLabel("Find in all files");
    await input.fill("next()");
    await tab.locator(".search-panel").getByText("1 / 1").waitFor();
    await tab.locator(".row.match mark").waitFor();
    await tab.waitForFunction(() => {
      const root = document.querySelector("jiji-review").shadowRoot;
      const hit = root.querySelector(".row.match mark");
      const bounds = (hit.closest(".code-clip") || root.querySelector(".viewport")).getBoundingClientRect();
      const rect = hit.getBoundingClientRect();
      return hit.textContent === "Next()" && rect.left >= bounds.left && rect.right <= bounds.right;
    });
    await input.fill("missing");
    await tab.locator(".search-panel").getByText("No results").waitFor();
    assert.equal(await tab.locator(".row.match, .row mark").count(), 0);
    await input.press("Escape");
  }
});

test("search reaches file 1201, line 21000 without rendering the whole patch", async (t) => {
  const tab = await setup(t);
  await tab.goto(url);
  const small = Array.from({ length: 1200 }, (_, i) => "--- /dev/null\n+++ b/" + i + ".txt\n@@ -0,0 +1 @@\n+ok\n");
  const large =
    "--- /dev/null\n+++ b/last\n@@ -0,0 +1,21000 @@\n" +
    Array.from({ length: 21000 }, (_, i) => "+Row " + (i + 1) + "\n").join("");
  await tab.locator("input[type=file]").setInputFiles({
    name: "massive.diff",
    mimeType: "text/plain",
    buffer: Buffer.from(small.join("") + large),
  });
  await tab.locator(".row").first().waitFor();
  await tab.keyboard.press("Control+f");
  await tab.getByLabel("Find in all files").fill("Row 21000");
  await tab.locator(".row.match mark").filter({ hasText: "Row 21000" }).waitFor();
  assert.ok((await tab.locator(".filename").count()) < 100);
  assert.ok((await tab.locator(".row").count()) <= 200);
  await tab.keyboard.press("Escape");
  await tab.keyboard.press("s");
  await tab.locator(".cell+.cell").first().waitFor();
  const view = tab.locator(".viewport");
  await view.evaluate((el) => {
    el.scrollTop = 240000;
  });
  await tab.locator('.gutter[data-line="10910"]').first().waitFor();
});

test("standalone export opens offline, escapes source and round trips into the actual ledger", async (t) => {
  const tab = await setup(t);
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "jiji-web-"));
  t.after(() => fs.rmSync(tmp, { force: true, recursive: true }));
  const env = {
    ...process.env,
    HOME: tmp,
    JJ_CONFIG: path.join(tmp, "jj.toml"),
    JIJI_DATA_DIR: path.join(tmp, "data"),
    JIJI_OFFLINE: "1",
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_GLOBAL: path.join(tmp, "gitconfig"),
  };
  const run = (cmd, ...args) => execFileSync(cmd, args, { cwd: tmp, env, encoding: "utf8", stdio: "pipe" });
  const repo = path.join(tmp, "work tree");
  const jiji = (...args) => JSON.parse(run(cli, "--json", "-R", repo, ...args));
  fs.writeFileSync(env.JJ_CONFIG, "user.name='Demo'\nuser.email='jiji@example.invalid'\n");
  run("git", "init", "-b", "main", "source");
  const filename = "a & b.txt";
  fs.writeFileSync(path.join(tmp, "source", filename), "old\n");
  run("git", "-C", "source", "add", ".");
  run(
    "git",
    "-C",
    "source",
    "-c",
    "user.name=Test",
    "-c",
    "user.email=test@example.invalid",
    "commit",
    "-m",
    "base",
  );
  run(cli, "clone", path.join(tmp, "source"), repo);
  const literal = "</script><script>window.unexpected = 1</script>";
  fs.writeFileSync(path.join(repo, filename), "new\n" + literal + "\n");
  const html = path.join(tmp, "review.html");
  const exported = jiji("web", "export", html);
  assert.equal(exported.files, 1);
  await tab.context().setOffline(true);
  await tab.goto(pathToFileURL(html).href);
  await tab.locator(".row").filter({ hasText: literal }).waitFor();
  assert.equal(await tab.evaluate(() => window.unexpected), undefined);
  await tab.locator(markHunk).click();
  await tab.locator(readHunk).waitFor();
  await note(tab, 2, "This must render as code.");
  await tab.locator(".export").click();
  const data = await tab.getByLabel("Feedback JSON", { exact: true }).inputValue();
  const example = await tab.locator(".sample-command").innerText();
  assert.equal(example, "jiji web apply ../jiji-feedback.json --dry-run");
  const reply = path.join(tmp, "jiji-feedback.json");
  fs.writeFileSync(reply, data);
  const preview = JSON.parse(
    execFileSync(cli, ["--json", ...example.split(" ").slice(1)], { cwd: repo, env, encoding: "utf8" }),
  );
  assert.equal(preview.actions.length, 2);
  assert.equal(jiji("review", "status").version, 0);
  jiji("web", "apply", reply);
  const status = jiji("review", "status");
  assert.equal(status.version, 2);
  assert.equal(status.notes[0].author, "agent:browser");
  assert.equal(status.notes[0].body, "This must render as code.");
  assert.deepEqual(status.notes[0].anchor.line, ["new", 2]);
  assert.throws(() => jiji("web", "apply", reply));
});

test("pasted patches and continuous mode keep each decision on its own file", async (t) => {
  const tab = await setup(t);
  await tab.goto(url);
  await tab.locator(".paste").click();
  const patch = ["one", "two", "three"]
    .map((name) => "--- a/" + name + "\n+++ b/" + name + "\n@@ -1 +1 @@\n-before\n+after\n")
    .join("");
  await tab.getByLabel("Patch text").fill(patch);
  await tab.getByRole("button", { name: "Open pasted patch" }).click();
  await tab.locator(".row").first().waitFor();
  await tab.keyboard.press("a");
  await tab.locator('.row[data-file="2"] .file-heading').waitFor();
  await tab.locator('.row[data-file="2"] .hunk [data-action="mark"]').click();
  await tab.locator('.row[data-file="2"] .file-heading .tick[aria-pressed=true]').waitFor();
  assert.equal(await tab.locator(readHunk).count(), 1);
  await tab.locator('.row[data-file="1"] .gutter[data-side=new]').click();
  await tab.getByLabel("Note", { exact: true }).fill("Question on two");
  await tab.getByRole("button", { name: "Save note" }).click();
  await tab.locator(".discussion").getByText("Question on two").waitFor();
  await tab.locator(".collapse").click();
  await tab.getByRole("button", { name: "Expand three" }).waitFor();
  assert.equal(await tab.locator(".hunk").count(), 0);
  assert.equal(await tab.locator(".file-heading").count(), 3);
  await tab.locator(".expand").click();
  await tab.locator('.row[data-file="1"] .gutter.has-note').waitFor();
  await tab.locator(".export").click();
  const reply = JSON.parse(await tab.getByLabel("Feedback JSON", { exact: true }).inputValue());
  assert.deepEqual(
    reply.actions.map((a) => [a.path, a.action]),
    [
      ["three", "mark"],
      ["two", "note"],
    ],
  );
});

test("the static host opens the sample again offline without caching any review data", async (t) => {
  const tab = await setup(t);
  await tab.goto(url);
  await tab.locator(".example").click();
  await tab.locator(markHunk).first().waitFor();
  await tab.waitForFunction(() => navigator.serviceWorker.controller !== null, null, { timeout: 7000 });
  const saved = await tab.evaluate(async () => {
    const names = await caches.keys();
    const cache = await caches.open(names.find((n) => n.startsWith("jiji.shell.")));
    return (await cache.keys()).map((req) => req.url).sort();
  });
  assert.deepEqual(
    saved,
    ["app.js", "index.html", "style.css", "worker.js"].map((f) => url + f),
  );
  await tab.context().setOffline(true);
  await tab.reload();
  await tab.locator(markHunk).first().waitFor();
  await tab.goBack();
  await tab.locator(".example").waitFor();
  await tab.goForward();
  await tab.locator(markHunk).first().waitFor();
});
