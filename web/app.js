// <jiji-review> is a standalone component. All untrusted values are text
// nodes, never markup. The CLI embeds the same client with a local worker.
(() => {
  "use strict";
  const base = document.currentScript?.src || document.baseURI;
  const bundled = document.getElementById("jiji-snapshot");
  const HOME = "Jiji · Code review";
  const glyphs = {
    mark: "M6 4v12m0 -6a6 6 0 0 0 6 6h2a4 4 0 0 0 4-4V9 M6 8a3 3 0 1 0 0-6 3 3 0 1 0 0 6 M6 22a3 3 0 1 0 0-6 3 3 0 1 0 0 6 M18 9a3 3 0 1 0 0-6 3 3 0 1 0 0 6",
    arrow: "M4 12h16m-6-6 6 6-6 6",
    external: "M14 4h6v6m0-6L9 15M10 5H4v15h15v-6",
    file: "M6 3h8l5 5v13H6z M14 3v6h5M9 13h7M9 17h5",
    note: "M20 15a2 2 0 0 1-2 2H9l-5 4V5a2 2 0 0 1 2-2h12a2 2 0 0 1 2 2zM8 8h8M8 12h5",
    check: "m4 12 5 5L20 6",
    close: "M6 6l12 12M6 18 18 6",
    light: "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18M12 3v18m3-16v14m3-11v8",
    files: "M3 4h18v16H3z M9 4v16M5.5 8h1M5.5 12h1",
    search: "M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0m-2 5 6 6",
    down: "m6 9 6 6 6-6",
    up: "m6 15 6-6 6 6",
    left: "m14 6-6 6 6 6",
    download: "M12 3v13m-5-5 5 5 5-5M4 16v4h16v-4",
    upload: "M12 16V3m-5 5 5-5 5 5M4 16v4h16v-4",
    lock: "M5 10h14v11H5zm3 0V7a4 4 0 1 1 8 0v3m-4 5v2",
    plus: "M12 5v14M5 12h14",
    next: "M6 5l7 7-7 7M18 5v14",
    stack: "m3 7 9-4 9 4-9 4z M3 12l9 4 9-4M3 17l9 4 9-4",
    help: "M3 12a9 9 0 1 0 18 0 9 9 0 1 0-18 0m6-3a3 3 0 1 1 4 3l-1 1v1m0 3h.01",
    reload: "M4 11a8 8 0 1 1 1 6M4 5v6h6",
  };
  function element(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }
  const div = (cls, text) => element("div", cls, text);
  const span = (cls, text) => element("span", cls, text);
  function icon(name) {
    const make = (tag) => document.createElementNS("http://www.w3.org/2000/svg", tag);
    const svg = make("svg"),
      path = make("path");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("aria-hidden", "true");
    path.setAttribute("d", glyphs[name]);
    svg.append(path);
    return svg;
  }
  function button(label, title, click, glyph, cls) {
    const b = element("button", cls);
    b.type = "button";
    b.title = title;
    b.setAttribute("aria-label", title);
    if (glyph) b.append(icon(glyph));
    if (label) b.append(span("", label));
    b.onclick = click;
    return b;
  }
  function counts(f) {
    const node = span("counts");
    node.append(span("plus", "+" + f.additions), span("minus", "−" + f.deletions));
    return node;
  }
  const active = (btn, value) => btn.setAttribute("aria-pressed", String(!!value));
  const nameOf = (p) => p.split("/").at(-1);
  const cap = (s) => s[0].toUpperCase() + s.slice(1);

  class ReviewWorker {
    constructor() {
      this.pending = new Map();
      this.id = 0;
      const local = document.getElementById("jiji-worker");
      const url = local
        ? URL.createObjectURL(new Blob([local.textContent], { type: "text/javascript" }))
        : new URL("./worker.js", base);
      this.worker = new Worker(url);
      if (local) URL.revokeObjectURL(url);
      this.worker.onmessage = ({ data }) => {
        const request = this.pending.get(data.id);
        if (!request) return;
        this.pending.delete(data.id);
        if (data.error) request.reject(new Error(data.error));
        else request.resolve(data.value);
      };
      this.worker.onerror = () =>
        this.close(
          new Error("Cannot start the reader. Serve the web folder on localhost or use a standalone HTML export."),
        );
    }
    call(type, args = {}) {
      if (this.closed) return Promise.reject(this.closed);
      return new Promise((resolve, reject) => {
        const id = ++this.id;
        this.pending.set(id, { resolve, reject });
        this.worker.postMessage({ type, args, id });
      });
    }
    close(error = new DOMException("Review closed", "AbortError")) {
      this.closed = error;
      this.worker.terminate();
      for (const req of this.pending.values()) req.reject(error);
      this.pending.clear();
    }
  }

  const demo =
    [
      "diff --git a/src/schedule.ts b/src/schedule.ts",
      "--- a/src/schedule.ts",
      "+++ b/src/schedule.ts",
      "@@ -10,9 +10,9 @@ export function nextDeparture",
      " // Times are local to the departure station.",
      " const FIRST_TRAIN = 6 * 60;",
      "-const LAST_TRAIN = 22 * 60;",
      "+const LAST_TRAIN = 24 * 60;",
      " const INTERVAL = 10;",
      " ",
      " export function nextDeparture(minute: number) {",
      "-  if (minute >= LAST_TRAIN) return null;",
      "+  if (minute > LAST_TRAIN) return null;",
      "   return Math.ceil(Math.max(FIRST_TRAIN, minute) / INTERVAL) * INTERVAL;",
      " }",
      "@@ -27,4 +27,5 @@ function formatTime",
      " function formatTime(minute: number) {",
      "-  const h = Math.floor(minute / 60);",
      "+  const h = Math.floor(minute / 60) % 24;",
      "+  // Midnight rolls over to 00:00.",
      '   return h + ":" + String(minute % 60).padStart(2, "0");',
      " }",
      "diff --git a/tests/schedule.test.ts b/tests/schedule.test.ts",
      "--- a/tests/schedule.test.ts",
      "+++ b/tests/schedule.test.ts",
      "@@ -3,3 +3,7 @@",
      ' test("first train", () => {',
      "   expect(nextDeparture(350)).toBe(360);",
      " });",
      "+",
      '+test("last train", () => {',
      "+  expect(nextDeparture(1438)).toBe(1440);",
      "+});",
      "diff --git a/README.md b/README.md",
      "--- a/README.md",
      "+++ b/README.md",
      "@@ -1,3 +1,3 @@",
      " # Metro",
      " ",
      "-Departures every ten minutes from 6 am to 10 pm.",
      "+Departures every ten minutes from 6 am to midnight.",
    ].join("\n") + "\n";

  // Render only visible syntax. Paired native rows retain the exact Rust
  // intraline spans. For a plain patch emphasize the edited middle.
  const token =
    /\/\/.*|#.*|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|\b(?:const|let|var|fn|def|func|function|async|await|class|interface|struct|enum|pub|impl|export|import|return|if|else|for|in|from|match|while|break|use|new|type|true|false|null|None|Some|void|int|number|string|bool|mut|case|switch|try|catch|throw)\b|\b\d+(?:\.\d+)?\b|\b[\w$]+(?=\()/g;
  function source(node, text) {
    if (text.length > 3500) {
      node.append(text);
      return;
    }
    let index = 0;
    for (const t of text.matchAll(token)) {
      const value = t[0];
      const cls = /^[/#]/.test(value)
        ? "comment"
        : /^["']/.test(value)
          ? "string"
          : /^\d/.test(value)
            ? "number"
            : text[t.index + value.length] === "("
              ? "call"
              : "keyword";
      node.append(text.slice(index, t.index), span(cls, value));
      index = t.index + value.length;
    }
    node.append(text.slice(index));
  }
  function highlight(node, text, hit, query) {
    // Custom backends can still provide just the matching line.
    let { start, end } = hit;
    if (start == null) {
      const folded = text.toLowerCase();
      const needle = query.toLowerCase();
      start = folded.length === text.length ? folded.indexOf(needle) : -1;
      end = start + needle.length;
    }
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || start < 0 || end <= start || end > text.length) {
      node.append(text);
      return;
    }
    node.append(text.slice(0, start), element("mark", "", text.slice(start, end)), text.slice(end));
  }
  function code(row, peer, hit, query) {
    const node = element("code");
    const line = row.line;
    const text = line.text ?? line.segments.map((s) => s.text).join("");
    if (hit) {
      highlight(node, text, hit, query);
    } else if (line.pair != null && line.segments) {
      for (const { text, changed } of line.segments) {
        if (changed) node.append(span("word", text));
        else source(node, text);
      }
    } else if (
      line.kind !== "context" &&
      text.length < 3500 &&
      (peer?.line.text ?? row.peer)?.length < 3500
    ) {
      const other = peer?.line.text ?? row.peer;
      const a = Array.from(text),
        b = Array.from(other);
      let start = 0,
        end = 0;
      while (start < Math.min(a.length, b.length) && a[start] === b[start]) start++;
      while (end < Math.min(a.length, b.length) - start && a.at(-end - 1) === b.at(-end - 1)) end++;
      source(node, a.slice(0, start).join(""));
      if (start || end) node.append(span("word", a.slice(start, a.length - end).join("")));
      else source(node, text);
      source(node, a.slice(a.length - end).join(""));
    } else source(node, text);
    if (line.eof) node.append(span("eof", " No final newline"));
    return node;
  }

  class JijiReview extends HTMLElement {
    constructor() {
      super();
      this.ui = this.attachShadow({ mode: "open" });
      const local = document.getElementById("jiji-style");
      const css = local ? element("style", null, local.textContent) : element("link");
      if (!local) {
        css.href = new URL("./style.css", base);
        css.rel = "stylesheet";
      }
      this.body = div("root");
      this.ui.append(css, this.body);
      this.fileUrls = [];
      this.generation = this.viewId = this.searchId = 0;
      this.split = false;
      this.filter = "";
      this.unread = false;
      this.media = matchMedia("(prefers-color-scheme:dark)");
      this.small = matchMedia("(max-width:760px)");
    }
    $(q) {
      return this.ui.querySelector(q);
    }
    connectedCallback() {
      this.events = new AbortController();
      const { signal } = this.events;
      this.ui.addEventListener("keydown", (e) => this.onKey(e), { signal });
      this.addEventListener(
        "dragover",
        (e) => {
          if (!bundled) e.preventDefault();
        },
        { signal },
      );
      this.addEventListener(
        "drop",
        (e) => {
          e.preventDefault();
          const file = e.dataTransfer?.files[0];
          if (file && !bundled && !this.$("dialog[open]")) this.read(file);
        },
        { signal },
      );
      this.standalone = this.hasAttribute("standalone");
      if (this.standalone) {
        window.addEventListener(
          "keydown",
          (e) => {
            if (e.target === document.body) this.onKey(e);
          },
          { signal },
        );
        window.addEventListener(
          "paste",
          (e) => {
            if (bundled || this.$("dialog[open]") || this.doc) return;
            const patch = e.clipboardData?.getData("text/plain") || "";
            if (patch.includes("\n") && /^(--- |diff --git )/m.test(patch)) {
              e.preventDefault();
              this.open({ patch });
            }
          },
          { signal },
        );
      }
      this.observer = new ResizeObserver(() => {
        this.files();
        if (this.page) this.rows();
      });
      this.observer.observe(this);
      this.small.addEventListener(
        "change",
        () => {
          const side = this.$(".side");
          if (!side) return;
          side.hidden = this.small.matches;
          active(this.$(".toggle-files"), !side.hidden);
          this.files(true);
        },
        { signal },
      );
      if (bundled) this.open({ bundle: bundled.textContent });
      else if (this.standalone) {
        if ("serviceWorker" in navigator && location.protocol !== "file:") {
          navigator.serviceWorker.register(new URL("./sw.js", base)).catch(() => {});
        }
        window.addEventListener("popstate", () => this.route(), { signal });
        this.route();
      } else if (this.hasAttribute("src")) this.open({ url: this.getAttribute("src") });
      else this.home();
    }
    route() {
      const params = new URLSearchParams(location.search);
      const url = params.get("github");
      if (url) this.open({ url }, false);
      else if (params.has("demo")) this.example(false);
      else this.home(false);
    }
    address(doc) {
      if (!this.standalone || bundled) return;
      const url = new URL(location.href);
      url.search = "";
      url.hash = "";
      if (doc?.source === "github") url.searchParams.set("github", doc.link);
      if (doc?.source === "sample") url.searchParams.set("demo", "");
      if (url.href !== location.href) history.pushState(null, "", url.href);
    }
    clean() {
      this.generation++;
      this.viewId++;
      this.searchId++;
      this.list = false;
      this.folded = new Set();
      const viewport = this.$(".viewport");
      if (viewport) this.observer.unobserve(viewport);
      this.client?.close();
      this.client = this.doc = this.state = this.page = this.index = null;
      this.clearMatches();
      this.filter = "";
      this.unread = false;
      this.saving = 0;
      this.fileUrls.forEach((url) => URL.revokeObjectURL(url));
      this.fileUrls = [];
      clearTimeout(this.findTimer);
      cancelAnimationFrame(this.raf);
    }
    disconnectedCallback() {
      this.events.abort();
      this.observer.disconnect();
      this.clean();
    }
    frame(home) {
      // Static UI structure only. Doc metadata, notes and paths never enter
      // this template parser.
      this.body.innerHTML =
        '<header><button class="brand" title="Jiji review"><b>Jiji</b></button><div class="crumb"></div><div class="tools"></div></header><div class="announcement" role="status" hidden></div><main></main><footer></footer><div class="toast" role="status" hidden></div><dialog></dialog>';
      const brand = this.$(".brand");
      brand.prepend(icon("mark"));
      brand.onclick = () => (bundled ? this.open({ bundle: bundled.textContent }) : this.home());
      if (home) this.$(".crumb").append(span("muted", "Review"));
      const contrast = button(
        "",
        "Switch light and dark",
        () => {
          const dark = this.dataset.theme ? this.dataset.theme === "dark" : this.media.matches;
          this.dataset.theme = dark ? "light" : "dark";
        },
        "light",
      );
      this.$(".tools").append(contrast);
      this.body.className = "root " + (home ? "landing" : "reviewing");
    }
    message(text, error = false) {
      const toast = this.$(".toast");
      if (!toast) return;
      clearTimeout(this.toastTimer);
      toast.textContent = text;
      toast.hidden = false;
      toast.classList.toggle("error", error);
      this.toastTimer = setTimeout(
        () => {
          toast.hidden = true;
        },
        error ? 9000 : 3000,
      );
    }
    error(err) {
      if (err?.name !== "AbortError") this.message(err?.message || "Review unavailable.", true);
    }
    home(navigate = true) {
      if (this.saving) {
        this.message("Wait for the current write to finish.");
        return;
      }
      if (navigate) this.address(null);
      this.clean();
      this.frame(true);
      if (this.standalone) document.title = HOME;
      const main = this.$("main");
      main.innerHTML =
        '<section class="start"><h1>Open a code review</h1><p>Read a public GitHub change or review a patch from your computer.</p>' +
        '<form class="url"><input aria-label="GitHub URL" placeholder="https://github.com/owner/repo/pull/42" required autocomplete="off" spellcheck="false"><button class="primary">Open review</button></form>' +
        '<p class="hint">Pull request, commit, or branch comparison</p>' +
        '<div class="drop"><button class="upload">Choose file</button><span>or drop a .patch, .diff, or Jiji JSON file</span><button class="paste">Paste diff</button><input type="file" accept=".diff,.patch,.txt,.json" hidden></div>' +
        '<p class="privacy">Local files and notes stay in this browser.</p>' +
        '<h2>Try an example</h2><button class="example"><span class="example-name"><strong>Extend the evening schedule</strong><small>Metro &nbsp; / &nbsp; 3 files changed</small></span></button></section>';
      this.$(".privacy").prepend(icon("lock"));
      this.$(".example").prepend(icon("mark"));
      this.$(".example").append(counts({ additions: 9, deletions: 4 }), icon("arrow"));
      this.$(".example").onclick = () => this.example();
      this.$(".url button").append(icon("arrow"));
      this.$(".url").onsubmit = (e) => {
        e.preventDefault();
        let url = this.$(".url input").value.trim();
        if (url.startsWith("github.com/")) url = "https://" + url;
        this.open({ url });
      };
      const input = this.$(".drop input");
      this.$(".upload").prepend(icon("upload"));
      this.$(".upload").onclick = () => input.click();
      input.onchange = () => {
        if (input.files[0]) this.read(input.files[0]);
      };
      this.$(".paste").onclick = () => this.composePatch();
      this.$("footer").append(
        span("", "Jiji · Review"),
        span("spacer"),
        span("", "GitHub links load directly from api.github.com"),
      );
    }
    example(navigate = true) {
      this.open({ demo: true, title: "Extend the evening schedule", patch: demo }, navigate);
    }
    async read(file) {
      try {
        if (file.size > 64 * 1024 * 1024) throw new Error("Open a file smaller than 64 MiB.");
        const value = await file.text();
        this.open(file.name.endsWith(".json") ? { bundle: value } : { patch: value, title: file.name });
      } catch (error) {
        this.error(error);
      }
    }
    async open(input, navigate = true) {
      if (this.saving) {
        this.message("Wait for the current write to finish.");
        return;
      }
      this.clean();
      const generation = this.generation;
      this.frame(true);
      const panel = div("start loading");
      panel.append(div("progress"), element("h1", "", "Opening review…"));
      if (!bundled) panel.append(button("Cancel", "Cancel loading", () => this.home()));
      this.$("main").append(panel);
      try {
        this.client = this.backendFactory ? this.backendFactory() : new ReviewWorker();
        const { doc, state } = await this.client.call("open", input);
        if (generation !== this.generation) return;
        if (navigate) this.address(doc);
        this.doc = doc;
        this.state = state;
        this.workspace();
        if (doc.files.length) await this.select(0);
        if (generation !== this.generation) return;
        this.dispatchEvent(new CustomEvent("ready", { detail: { files: doc.files.length, source: doc.source } }));
      } catch (err) {
        if (generation !== this.generation) return;
        if (bundled)
          panel.replaceChildren(element("h1", "", "Unable to read this review"), div("error", err.message));
        else {
          this.home(false);
          if (input.url) this.$(".url input").value = input.url;
          this.error(err);
        }
      }
    }
    workspace() {
      this.frame(false);
      const doc = this.doc;
      if (this.standalone) document.title = doc.title + " · Jiji";
      const crumb = this.$(".crumb");
      const tools = this.$(".tools");
      const title = span("title", doc.title);
      title.title = doc.title;
      if (doc.project) {
        const link = element("a", "project", doc.project + (doc.pull ? " #" + doc.pull : ""));
        link.href = doc.link;
        link.rel = "noreferrer noopener";
        link.target = "_blank";
        crumb.append(link);
      } else
        crumb.append(
          span("project", doc.source === "sample" ? "Metro" : doc.source === "jiji" ? "Local" : "Patch"),
        );
      crumb.append(title);
      const toggle = button("", "Toggle files", () => this.toggleFiles(), "files", "toggle-files");
      this.$("header").insertBefore(toggle, crumb);
      const modes = div("modes");
      for (const [name, split] of [
        ["Unified", false],
        ["Split", true],
      ]) {
        modes.append(button(name, name + " layout", () => this.layout(split), null, split ? "split" : "unified"));
      }
      tools.prepend(
        modes,
        button("", "Find in diff (Ctrl+F)", () => this.find(), "search"),
        button("Notes", "Review notes", () => this.notes(), "note", "notes-button"),
        button("Export", "Export feedback", () => this.export(), "download", "export"),
        button("", "Keyboard shortcuts (?)", () => this.shortcuts(), "help", "help"),
      );
      const main = this.$("main");
      main.innerHTML =
        '<aside class="side"><div class="commits"></div><div class="side-head"><div class="stats"></div><div class="track"><div></div></div>' +
        '<div class="file-filter"><input type="search" aria-label="Filter files" placeholder="Filter files" autocomplete="off" spellcheck="false"><button class="unread" aria-pressed="false">Unreviewed</button></div></div>' +
        '<div class="tree" role="list" aria-label="Files"><div></div></div><div class="side-end"></div></aside>' +
        '<section class="reading"><div class="search-panel" hidden></div><div class="pathbar"></div><div class="viewport" tabindex="0" role="region" aria-label="Source diff"><div class="paper"></div></div></section>' +
        '<aside class="discussion" aria-label="Review notes" hidden></aside>';
      this.$(".commits").hidden = !doc.pull && !doc.commits?.length;
      if (doc.commits?.length)
        this.$(".commits").append(
          button(
            doc.commit ? doc.commit.slice(0, 8) : "All changes",
            "Select commit",
            () => this.pickCommit(),
            "mark",
            "commit-button",
          ),
          span("muted", doc.commits.length + " commits"),
        );
      const listControls = div("list-controls line");
      const overview = button(
        "All files",
        "Scroll all files (A)",
        () => this.continuous(!this.list),
        "files",
        "continuous",
      );
      const fold = button("", "Collapse all files", () => this.foldAll(true), "up", "collapse");
      const unfold = button("", "Expand all files", () => this.foldAll(false), "down", "expand");
      active(overview, false);
      listControls.append(overview, span("spacer"), fold, unfold);
      fold.hidden = unfold.hidden = true;
      this.$(".side-head").append(listControls);
      const end = this.$(".side-end");
      if (doc.pull) {
        end.append(button("Stack", "Related pull requests", () => this.stack(), "stack"));
        if (!doc.commit)
          end.append(button("Viewed sync", "Preview GitHub Viewed sync", () => this.sync(), "reload"));
      } else end.hidden = true;
      this.$(".file-filter input").oninput = (e) => {
        this.filter = e.target.value.toLowerCase();
        this.filterFiles();
      };
      this.$(".unread").onclick = () => {
        this.unread = !this.unread;
        this.filterFiles();
      };
      this.$(".tree").onscroll = () => this.files();
      this.observer.observe(this.$(".viewport"));
      this.$(".viewport").onscroll = () => this.rows();
      this.$(".viewport").onclick = (e) => this.hit(e);
      this.$(".side").hidden = this.small.matches;
      active(toggle, !this.small.matches);
      this.footer();
      this.refresh();
      if (!doc.files.length) this.$(".paper").append(div("blank", "No changed files in this comparison."));
    }

    footer() {
      const { head, author, files, source } = this.doc;
      const footer = this.$("footer");
      const total = files.reduce(
        (t, f) => ({ additions: t.additions + f.additions, deletions: t.deletions + f.deletions }),
        { additions: 0, deletions: 0 },
      );
      footer.append(span("", "" + files.length + " files"), counts(total));
      if (head) footer.append(element("code", "foot-id", head.slice(0, 10)));
      if (author) footer.append(span("foot-author", "by " + author));
      footer.append(
        span("spacer"),
        span("storage"),
        span("keys", "J / K   files      R   review      N   next unread"),
      );
      const announcements = [...(this.doc.warnings || [])];
      const partial = files.filter((f) => f.partial).length;
      if (partial) announcements.push("Incomplete patches in " + partial + (partial === 1 ? " file." : " files."));
      if (!this.state.durable) announcements.push("Storage unavailable. Export feedback before closing.");
      if (announcements.length) {
        this.$(".announcement").hidden = false;
        this.$(".announcement").textContent = announcements.join(" ");
      }
      if (source === "jiji") this.$(".storage").title = "Offline export · no network connections";
    }
    refresh() {
      const { marks, notes, durable } = this.state;
      const reviewed = marks.filter((m) => m.reviewed).length;
      const count = notes.filter((n) => !n.resolved).length;
      this.$(".notes-button span").textContent = count ? "Notes " + count : "Notes";
      this.$(".stats").replaceChildren(
        element("strong", "", "Files changed"),
        span("muted", reviewed + " / " + marks.length + " reviewed"),
      );
      this.$(".track div").style.width = (100 * reviewed) / Math.max(1, marks.length) + "%";
      this.$(".storage").textContent = this.saving
        ? "Saving…"
        : durable
          ? "Saved in this browser"
          : "Temporary review";
      active(this.$(".split"), this.split);
      active(this.$(".unified"), !this.split);
      this.filterFiles(false);
      this.pathbar();
      if (this.page) this.paint(this.page);
      if (!this.$(".discussion").hidden) this.fillNotes();
    }
    toggleFiles() {
      const el = this.$(".side");
      el.hidden = !el.hidden;
      active(this.$(".toggle-files"), !el.hidden);
      if (this.small.matches && !el.hidden) this.notes(false);
      this.files(true);
      if (this.page) this.rows();
    }
    filterFiles(reset = true) {
      active(this.$(".unread"), this.unread);
      const terms = this.filter.split(/\s+/).filter(Boolean);
      this.subset = this.doc.files.flatMap((f, i) => {
        if ((this.unread && this.state.marks[i].reviewed) || !terms.every((t) => f.path.toLowerCase().includes(t)))
          return [];
        return [i];
      });
      const tree = this.$(".tree");
      tree.firstElementChild.style.height = this.subset.length * 38 + "px";
      if (reset) tree.scrollTop = 0;
      this.files(true);
      if (this.list && (reset || this.shown !== this.subset.join(","))) {
        this.select(this.subset.includes(this.index) ? this.index : this.subset[0], null, false);
      }
    }
    files(force = false) {
      const tree = this.$(".tree");
      if (!tree || !this.doc || !tree.clientHeight) return;
      const top = Math.max(0, Math.floor(tree.scrollTop / 38) - 7);
      const end = Math.min(this.subset.length, Math.ceil((tree.scrollTop + tree.clientHeight) / 38) + 7);
      if (!force && this.treeTop === top && end === this.treeEnd) return;
      this.treeTop = top;
      this.treeEnd = end;
      const rows = document.createDocumentFragment();
      if (!this.subset.length) rows.append(div("blank", this.filter ? "No matching files" : "All files reviewed"));
      for (let n = top; n < end; n++) {
        const i = this.subset[n];
        const f = this.doc.files[i],
          state = this.state.marks[i];
        const row = div("file-row");
        row.setAttribute("role", "listitem");
        row.setAttribute("aria-setsize", this.subset.length);
        row.setAttribute("aria-posinset", n + 1);
        row.style.top = n * 38 + "px";
        row.classList.toggle("active", this.index === i);
        const check = button(
          "",
          (state.reviewed ? "Unmark " : "Mark reviewed ") + f.path,
          () => this.mark(i),
          state.reviewed ? "check" : null,
          "tick",
        );
        active(check, state.reviewed);
        check.classList.toggle("some", !state.reviewed && !!state.count);
        const open = button("", f.path, () => this.select(i), null, "filename");
        open.setAttribute("aria-current", String(this.index === i));
        const leaf = nameOf(f.path);
        const title = div("file-title");
        title.append(span("leaf", leaf));
        if (leaf !== f.path) title.append(span("folder", f.path.slice(0, -leaf.length - 1)));
        const status = span(
          "change-type " + (["removed", "added"].includes(f.status) ? f.status : ""),
          f.partial ? "!" : f.status[0].toUpperCase(),
        );
        status.title = f.partial ? "Partial patch" : cap(f.status);
        open.append(status, title, counts(f));
        row.append(check, open);
        rows.append(row);
      }
      tree.firstElementChild.replaceChildren(rows);
    }
    reveal() {
      const n = this.subset.indexOf(this.index);
      const tree = this.$(".tree");
      if (n >= 0) {
        if (n * 38 < tree.scrollTop) tree.scrollTop = n * 38;
        else if ((n + 1) * 38 > tree.scrollTop + tree.clientHeight)
          tree.scrollTop = (n + 1) * 38 - tree.clientHeight;
      }
      this.files(true);
    }
    pathbar() {
      if (this.index == null) return;
      const i = this.index;
      const f = this.doc.files[i],
        state = this.state.marks[i];
      const path = f.from ? f.from + " → " + f.path : f.path;
      const name = element("code", "path", path);
      name.title = path;
      const bar = this.$(".pathbar");
      const btn = button(
        state.reviewed ? "Reviewed" : "Mark reviewed",
        state.reviewed ? "Unmark file (R)" : "Mark file reviewed (R)",
        () => this.mark(i),
        "check",
        "review-btn",
      );
      active(btn, state.reviewed);
      bar.replaceChildren(name, counts(f));
      if (f.owners.length) {
        const owners = span("owners", "Also reviewed");
        owners.title = f.owners.join(", ");
        bar.append(owners);
      }
      bar.append(
        button("", "Add file note (C)", () => this.compose({}), "note"),
        btn,
        button("", "Next unreviewed file (N)", () => this.move(1, true), "next"),
      );
    }
    continuous(enable, index = this.index) {
      this.list = enable;
      active(this.$(".continuous"), this.list);
      this.$(".collapse").hidden = this.$(".expand").hidden = !this.list;
      this.select(this.list && !this.subset.includes(index) ? this.subset[0] : (index ?? 0));
    }
    foldAll(folded) {
      this.folded = new Set(folded ? this.subset : []);
      this.select(this.index);
    }
    fold(i) {
      if (this.folded.has(i)) this.folded.delete(i);
      else this.folded.add(i);
      this.select(i);
    }
    layout(split) {
      if (this.split === split) return;
      this.split = split;
      active(this.$(".split"), split);
      active(this.$(".unified"), !split);
      if (this.index == null) return;
      const position = Math.floor(this.$(".viewport").scrollTop / 22);
      const row = this.page?.rows[position - this.page.first];
      const anchor = row?.hunk
        ? { hunk: row.hunk }
        : row?.n
          ? { hunk: row.n, lineIndex: (row.a || row.b).index }
          : null;
      this.select(row?.file ?? this.index, anchor, false);
    }
    move(step, unread = false) {
      const order = this.subset.filter((i) => !unread || !this.state.marks[i].reviewed);
      if (!order.length) {
        this.message(unread ? "No unread files in this list." : "No matching files.");
        return;
      }
      const i =
        step > 0
          ? (order.find((v) => v > this.index) ?? order[0])
          : (order.findLast((v) => v < this.index) ?? order.at(-1));
      this.select(i);
    }
    async select(i, target = null, focus = true) {
      if (!this.doc) return;
      if (this.list && i == null && !this.subset.length) {
        this.viewId++;
        this.index = this.page = null;
        this.shown = "";
        this.$(".pathbar").replaceChildren();
        const paper = this.$(".paper");
        paper.style.cssText = "";
        paper.replaceChildren(div("blank", this.filter ? "No matching files" : "All files reviewed"));
        return;
      }
      if (!this.doc.files[i]) return;
      if (this.list && !this.subset.includes(i)) {
        this.list = false;
        active(this.$(".continuous"), false);
        this.$(".collapse").hidden = this.$(".expand").hidden = true;
      }
      if (target) this.folded.delete(i);
      this.shown = this.subset.join(",");
      const id = ++this.viewId;
      const f = this.doc.files[i];
      this.index = i;
      this.page = this.loadingPage = null;
      this.fileUrls.forEach((url) => URL.revokeObjectURL(url));
      this.fileUrls = [];
      if (focus && this.small.matches) {
        if (!this.$(".side").hidden) this.toggleFiles();
        this.notes(false);
      }
      this.reveal();
      this.pathbar();
      const viewport = this.$(".viewport"),
        paper = this.$(".paper");
      if (focus) viewport.focus({ preventScroll: true });
      viewport.scrollTop = viewport.scrollLeft = 0;
      viewport.classList.toggle("two", this.split);
      viewport.setAttribute("aria-label", "Diff of " + f.path);
      paper.style.cssText = "";
      paper.className = "paper";
      paper.replaceChildren();
      try {
        if (!this.list && !f.hunks) {
          if (f.kind === "image") {
            paper.className = "paper pictures";
            const result = await this.client.call("image", { file: i });
            if (id !== this.viewId) return;
            for (const side of ["old", "new"]) {
              if (!result[side]) continue;
              const owner = URL.createObjectURL(result[side]);
              this.fileUrls.push(owner);
              const image = element("img");
              image.alt = cap(side) + " image";
              image.onerror = () => image.replaceWith(div("blank", "No preview for this image."));
              image.src = owner;
              const frame = element("figure");
              frame.append(element("figcaption", "", cap(side)), image);
              paper.append(frame);
            }
            if (paper.childElementCount) return;
          }
          const reason = f.partial
            ? "This patch is incomplete. Open the full file in the source repository."
            : f.mode ||
              (f.kind === "binary"
                ? "Binary file"
                : f.kind === "image"
                  ? "Image data unavailable"
                  : "No textual patch for this file");
          const sizes = f.sizes
            ?.map((n, i) => (n == null ? "" : (i ? "New " : "Old ") + n.toLocaleString("en") + " bytes"))
            .filter(Boolean)
            .join(" → ");
          paper.append(div("blank", sizes ? sizes + " · " + reason : reason));
          return;
        }
        const page = await this.client.call("page", {
          file: i,
          split: this.split,
          target,
          list: this.list && this.subset,
          folded: this.list ? [...this.folded] : [],
        });
        if (id !== this.viewId) return;
        this.starts = page.starts;
        const finding = target && target === this.matches[this.matchIndex];
        this.matchRow = finding || target?.path ? page.at : null;
        paper.style.height = page.total * 22 + "px";
        this.sizePaper(viewport, page);
        this.paint(page);
        if (page.at != null)
          viewport.scrollTop = Math.max(0, (page.at - (target?.lineIndex != null ? 4 : target ? 1 : 0)) * 22);
        if (finding) {
          const mark = paper.querySelector(".row.match code.current mark");
          if (mark) {
            const box = (mark.closest(".code-clip") || viewport).getBoundingClientRect();
            const rect = mark.getBoundingClientRect();
            if (rect.right > box.right) {
              viewport.scrollLeft = Math.max(0, rect.left - box.left - box.width / 4);
              this.sizePaper(viewport, page);
            }
          }
        }
        this.rows();
      } catch (err) {
        if (id === this.viewId) paper.replaceChildren(div("blank error", err.message));
      }
    }
    sizePaper(view, page) {
      const paper = this.$(".paper");
      const width = view.clientWidth;
      // Both gutters stay on screen while long lines pan in tandem.
      const min = Math.ceil(Math.min(1000000, page.columns) * 8.1 + (this.split ? width / 2 + 100 : 140)) + "px";
      if (paper.style.minWidth !== min) paper.style.minWidth = min;
      paper.style.setProperty("--width", width + "px");
      if (this.split) {
        paper.style.setProperty("--pane", width / 2 + "px");
        paper.style.setProperty("--pan", view.scrollLeft + "px");
      }
    }
    rows() {
      cancelAnimationFrame(this.raf);
      this.raf = requestAnimationFrame(async () => {
        const id = this.viewId;
        const view = this.$(".viewport");
        const page = this.page;
        if (!view || !page) return;
        this.sizePaper(view, page);
        if (this.loadingPage === id) return;
        const start = Math.max(0, Math.floor(view.scrollTop / 22));
        const end = Math.min(page.total, Math.ceil((view.scrollTop + view.clientHeight) / 22));
        if (this.list) {
          const file = page.rows[start - page.first]?.file;
          if (file != null && file !== this.index && end < page.total) {
            this.index = file;
            this.reveal();
            this.pathbar();
          }
        }
        if (
          (!page.first || start >= page.first + 16) &&
          (page.first + page.rows.length >= page.total || end + 16 <= page.first + page.rows.length)
        )
          return;
        this.loadingPage = id;
        try {
          const data = await this.client.call("page", {
            file: this.index,
            split: this.split,
            list: this.list,
            start: start - 56,
            size: end - start + 112,
          });
          if (id !== this.viewId) return;
          this.paint(data);
        } catch (err) {
          this.error(err);
        } finally {
          if (id === this.viewId) {
            this.loadingPage = null;
            if (this.list || Math.abs(start - view.scrollTop / 22) > 24) this.rows();
          }
        }
      });
    }

    paint(page) {
      this.page = page;
      const fragment = document.createDocumentFragment();
      const notes = new Set(
        this.state.notes
          .filter((n) => !n.resolved && n.state !== "stale")
          .map((n) => n.path + "\0" + n.hunk + "/" + (n.side || "") + "/" + (n.line || "")),
      );
      let f, index;
      const cell = (item, peer, hunk, side) => {
        if (!item) return div("cell absent");
        const el = div("cell " + item.line.kind);
        const gutter = (number, where) => {
          if (number == null || f.fileOnly) return span("gutter", number);
          const has = notes.has(f.path + "\0" + hunk + "/" + where + "/" + number);
          const b = element("button", "gutter" + (has ? " has-note" : ""), number);
          b.dataset.side = where;
          b.dataset.line = number;
          b.title = "Add a note on the " + where + " line " + number;
          b.setAttribute("aria-label", b.title);
          return b;
        };
        if (side !== "new") el.append(gutter(item.old, "old"));
        if (side !== "old") el.append(gutter(item.next, "new"));
        const kind = item.line.kind;
        el.append(span("sign", kind === "added" ? "+" : kind === "removed" ? "−" : ""));
        const hit = this.hits?.get(index + ":" + hunk + ":" + item.index);
        const content = code(item, peer, hit, this.query);
        if (hit && hit === this.matches[this.matchIndex]) content.classList.add("current");
        if (this.split) {
          const clip = div("code-clip");
          clip.append(content);
          el.append(clip);
        } else el.append(content);
        return el;
      };
      page.rows.forEach((row, j) => {
        const n = j + page.first;
        const el = div("row");
        index = row.file ?? this.index;
        f = this.doc.files[index];
        el.dataset.file = index;
        el.style.top = n * 22 + "px";
        el.dataset.hunk = row.hunk || row.n;
        if (this.matchRow === n) el.classList.add("match");
        if (row.heading) {
          const bar = div("file-heading line");
          const toggle = button(
            "",
            (row.closed ? "Expand " : "Collapse ") + f.path,
            null,
            row.closed ? "next" : "down",
          );
          toggle.dataset.action = "fold";
          toggle.disabled = !f.hunks;
          const path = button(f.path, "Open " + f.path + " alone", null, null, "heading-path");
          path.dataset.action = "single";
          const checked = this.state.marks[index].reviewed;
          const mark = button(
            "",
            (checked ? "Unmark " : "Review ") + f.path,
            null,
            checked ? "check" : null,
            "tick",
          );
          active(mark, checked);
          mark.dataset.action = "file";
          bar.append(toggle, path, span("spacer"));
          if (!f.hunks)
            bar.append(span("muted", f.partial ? "Partial" : f.kind === "image" ? "Open image" : cap(f.status)));
          bar.append(counts(f), mark);
          el.append(bar);
        } else if (row.hunk) {
          const bar = div("hunk");
          const reviewed = this.state.marks[index].bits[row.hunk - 1];
          if (!f.fileOnly) {
            const tick = button(
              "",
              "Mark hunk " + row.hunk + " reviewed",
              null,
              reviewed ? "check" : null,
              "tick",
            );
            active(tick, reviewed);
            tick.dataset.action = "mark";
            const note = button("", "Add note to hunk " + row.hunk, null, "note", "hunk-note");
            note.dataset.action = "note";
            note.classList.toggle("has-note", notes.has(f.path + "\0" + row.hunk + "//"));
            bar.append(tick, note);
          }
          if (row.old != null) bar.append(element("code", "coord", "@@ −" + row.old + " +" + row.next + " @@"));
          if (row.context) bar.append(element("code", "context", row.context));
          el.classList.add("head-row");
          el.append(bar);
        } else if (this.split) el.append(cell(row.a, row.b, row.n, "old"), cell(row.b, row.a, row.n, "new"));
        else el.append(cell(row.a, null, row.n));
        fragment.append(el);
      });
      this.$(".paper").replaceChildren(fragment);
    }
    hit(e) {
      const btn = e.target.closest("button"),
        row = btn?.closest(".row");
      if (!row) return;
      const hunk = +row.dataset.hunk,
        file = +row.dataset.file;
      if (btn.dataset.action === "fold") this.fold(file);
      else if (btn.dataset.action === "file") this.mark(file);
      else if (btn.dataset.action === "single") this.continuous(false, file);
      else if (btn.dataset.action === "mark") this.mark(file, hunk);
      else if (btn.dataset.action === "note") this.compose({ hunk }, file);
      else if (btn.dataset.line) this.compose({ hunk, line: +btn.dataset.line, side: btn.dataset.side }, file);
    }
    mark(file, hunk) {
      if (file == null) return;
      const state = this.state.marks[file];
      const reviewed = !(hunk ? state.bits[hunk - 1] : state.reviewed);
      this.edit({ kind: "mark", file, hunk, reviewed }).then((saved) => {
        if (
          saved &&
          !this.list &&
          this.unread &&
          this.index === file &&
          this.state.marks[file].reviewed &&
          this.subset.length
        )
          this.move(1, true);
      });
    }
    async edit(change) {
      const generation = this.generation;
      this.saving++;
      this.$(".storage").textContent = "Saving…";
      try {
        const state = await this.client.call("edit", change);
        if (generation !== this.generation) return false;
        this.state = state;
        this.dispatchEvent(new CustomEvent("reviewchange", { detail: { serial: state.serial } }));
        return true;
      } catch (err) {
        this.error(err);
        return false;
      } finally {
        if (generation === this.generation) {
          this.saving--;
          this.refresh();
        }
      }
    }

    modal(title) {
      const dialog = this.$("dialog");
      if (dialog.open) dialog.close();
      const close = button("", "Close", () => dialog.close(), "close");
      const top = div("modal-head");
      top.append(element("strong", "", title), span("spacer"), close);
      const body = div("modal-body");
      dialog.setAttribute("aria-label", title);
      dialog.replaceChildren(top, body);
      dialog.showModal();
      dialog.onclose = () => {
        if (!dialog.open) dialog.replaceChildren();
      };
      return { dialog, body };
    }
    composePatch() {
      const { body, dialog } = this.modal("Paste a unified diff");
      const patch = element("textarea", "patch");
      patch.setAttribute("aria-label", "Patch text");
      patch.placeholder = "Paste output from git diff or jj diff --git";
      patch.spellcheck = false;
      body.append(
        patch,
        button(
          "Open review",
          "Open pasted patch",
          () => {
            dialog.close();
            this.open({ patch: patch.value });
          },
          "arrow",
          "primary",
        ),
      );
      patch.onpaste = (event) => {
        // Native text editing can spend seconds inserting tens of thousands
        // of separate paragraphs. Hand a full patch directly to the worker.
        const value = event.clipboardData?.getData("text/plain");
        if (patch.value || !value || value.length < 128 * 1024 || !/^(--- |diff --git )/m.test(value)) return;
        event.preventDefault();
        dialog.close();
        this.open({ patch: value });
      };
      patch.focus();
    }
    compose(anchor, file = this.index) {
      if (file == null) return;
      const { body, dialog } = this.modal("Add a note");
      const input = element("textarea");
      const context = element("code", "note-path", this.doc.files[file].path + locationLabel(anchor));
      input.setAttribute("aria-label", "Note");
      input.placeholder = "What should change?";
      const error = div("error");
      const submit = button(
        "Save note",
        "Save note",
        async () => {
          if (submit.disabled) return;
          if (!input.value.trim() || new Blob([input.value]).size > 65536) {
            error.textContent = "Enter a note of up to 64 KiB.";
            return;
          }
          submit.disabled = true;
          const ok = await this.edit({ kind: "note", file, body: input.value, ...anchor });
          if (ok) {
            dialog.close();
            this.notes(true);
          } else {
            error.textContent = this.$(".toast").textContent;
            submit.disabled = false;
          }
        },
        "check",
        "primary",
      );
      body.append(context, input, error, submit);
      input.focus();
      input.onkeydown = (e) => {
        if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) submit.click();
      };
    }
    notes(visible) {
      const pane = this.$(".discussion");
      if (visible === undefined) visible = pane.hidden;
      pane.hidden = !visible;
      active(this.$(".notes-button"), visible);
      if (visible) {
        if (this.small.matches && !this.$(".side").hidden) this.toggleFiles();
        pane.hidden = false;
        this.fillNotes();
      }
      this.rows();
    }
    fillNotes() {
      const pane = this.$(".discussion");
      const head = div("notes-heading");
      head.append(
        element("strong", "", "Review notes"),
        span("spacer"),
        button("", "Close notes", () => this.notes(false), "close"),
      );
      const list = div("notes-list");
      const notes = [...this.state.notes].sort((a, b) => +a.resolved - +b.resolved);
      if (!notes.length) list.append(div("blank", "Select a line number to add a note. Press C for a file note."));
      for (const n of notes) {
        const item = element("article", "note" + (n.resolved ? " resolved" : ""));
        const index = this.doc.files.findIndex((f) => f.path === n.path);
        const title = button(
          n.path + locationLabel(n),
          "Show note on " + n.path,
          () => {
            this.select(index, n.hunk ? n : null);
          },
          null,
          "jump-note",
        );
        title.disabled = index < 0 || n.state === "stale";
        item.append(title, div("note-body", n.body));
        const bottom = div("note-bottom");
        if (n.author) bottom.append(span("muted", n.author));
        if (n.state !== "current") bottom.append(span("muted", cap(n.state)));
        bottom.append(span("spacer"));
        if (!n.inherited)
          bottom.append(
            button(n.resolved ? "Reopen" : "Resolve", n.resolved ? "Reopen" : "Resolve", () =>
              this.edit({ kind: "resolve", id: n.id }),
            ),
          );
        if (n.resolved && n.inherited) bottom.append(span("muted", "Resolved"));
        item.append(bottom);
        list.append(item);
      }
      pane.replaceChildren(head, list);
    }
    clearMatches() {
      this.query = "";
      this.matches = [];
      this.hits = null;
      this.matchRow = null;
    }
    find() {
      const panel = this.$(".search-panel");
      if (panel.hidden) {
        panel.hidden = false;
        const input = element("input");
        input.type = "search";
        input.placeholder = "Find in all files";
        input.setAttribute("aria-label", input.placeholder);
        this.result = span("muted");
        panel.replaceChildren(
          icon("search"),
          input,
          this.result,
          button("", "Previous result", () => this.match(-1), "up"),
          button("", "Next result", () => this.match(1), "down"),
          button("", "Close search", () => this.closeFind(), "close"),
        );
        input.oninput = () => {
          const id = ++this.searchId;
          clearTimeout(this.findTimer);
          this.clearMatches();
          this.query = input.value;
          this.result.textContent = this.query ? "Searching…" : "";
          if (!this.query) {
            if (this.page) this.paint(this.page);
            return;
          }
          this.findTimer = setTimeout(async () => {
            try {
              const result = await this.client.call("find", { query: this.query });
              if (id !== this.searchId) return;
              this.matches = result.matches;
              this.hits = new Map(
                this.matches.map((hit) => [hit.file + ":" + hit.hunk + ":" + hit.lineIndex, hit]),
              );
              this.limited = result.limited;
              this.matchIndex = -1;
              if (!this.matches.length) {
                this.result.textContent = "No results";
                if (this.page) this.paint(this.page);
              } else this.match(1);
            } catch (error) {
              this.error(error);
            }
          }, 80);
        };
        input.onkeydown = (e) => {
          if (e.key === "Enter") {
            this.match(e.shiftKey ? -1 : 1);
            e.preventDefault();
          }
          if (e.key === "Escape") {
            e.preventDefault();
            this.closeFind();
          }
        };
      }
      const field = panel.querySelector("input");
      field.focus();
      field.select();
    }
    closeFind() {
      this.searchId++;
      clearTimeout(this.findTimer);
      this.$(".search-panel").hidden = true;
      this.clearMatches();
      if (this.page) this.paint(this.page);
      this.$(".viewport").focus({ preventScroll: true });
    }
    match(dir) {
      const length = this.matches.length;
      if (!length) return;
      this.matchIndex = (this.matchIndex + dir + length) % length;
      const result = this.matches[this.matchIndex];
      this.result.textContent = this.matchIndex + 1 + " / " + length + (this.limited ? "+" : "");
      this.select(result.file, result, false);
    }
    pickCommit() {
      const { project, pull, link, commits } = this.doc;
      const { body } = this.modal("Choose a revision");
      const repo = "https://github.com/" + project;
      const url = pull ? repo + "/pull/" + pull : link;
      body.append(button("All changes", "All changes", () => this.open({ url }), "stack", "pick"));
      for (const c of [...commits].reverse()) {
        const target = (pull ? url + "/commits/" : repo + "/commit/") + c.id;
        body.append(
          button(c.id.slice(0, 8) + "  " + c.title, c.title, () => this.open({ url: target }), "mark", "pick"),
        );
      }
    }
    async stack() {
      const { body } = this.modal("Adjacent pull requests");
      body.append(span("muted", "Checking open pull requests on the base and head branches…"));
      try {
        const choices = await this.client.call("related");
        body.replaceChildren();
        if (!choices.length) body.append(span("muted", "No open pull requests found on adjacent branches."));
        for (const entry of choices)
          body.append(button(entry.name, entry.name, () => this.open({ url: entry.url }), "stack", "pick"));
      } catch (e) {
        body.replaceChildren(div("error", e.message));
      }
    }
    async export() {
      const { body, dialog } = this.modal("Export feedback");
      try {
        const feedback = await this.client.call("feedback");
        const native = feedback.format === "jiji.feedback/1";
        let data = JSON.stringify(feedback, null, 2);
        if (native && new Blob([data]).size > 8 << 20) data = JSON.stringify(feedback);
        const download = element("a", "primary download", "Download JSON");
        download.href = URL.createObjectURL(new Blob([data], { type: "application/json" }));
        download.download = "jiji-feedback.json";
        dialog.addEventListener("close", () => URL.revokeObjectURL(download.href), { once: true });
        const field = element("textarea", "patch");
        field.value = data;
        field.readOnly = true;
        field.setAttribute("aria-label", "Feedback JSON");
        const description = native
          ? "Save the file outside the checkout. From the repository root, preview the decisions before importing."
          : "Share this JSON with a teammate or coding agent. It includes your marks and open notes.";
        const header = div("", description + " Resolved, stale and inherited notes stay out of the export.");
        body.append(header);
        if (native) body.append(element("code", "sample-command", "jiji web apply ../jiji-feedback.json --dry-run"));
        if (!feedback.actions.length) {
          body.append(div("muted", "No decisions to export yet."));
          return;
        }
        const actions = div("line");
        actions.append(
          download,
          button("Copy", "Copy feedback JSON", async () => {
            try {
              await navigator.clipboard.writeText(data);
              dialog.close();
              this.message("Copied feedback.");
            } catch {
              field.focus();
              field.select();
            }
          }),
        );
        body.append(field, actions);
      } catch (e) {
        body.append(div("error", e.message));
      }
    }

    sync() {
      const { body, dialog } = this.modal("GitHub Viewed sync");
      if (!window.isSecureContext || bundled || !this.doc.pull || this.doc.commit) {
        body.textContent = "Open a full pull request over HTTPS or localhost.";
        return;
      }
      const info = div(
        "",
        "Only use a host you trust. A token with pull request access goes directly to GitHub. It is kept only for this dialog. No notes are sent.",
      );
      const secret = element("input");
      secret.type = "password";
      secret.autocomplete = "off";
      secret.placeholder = "Temporary GitHub token";
      secret.setAttribute("aria-label", secret.placeholder);
      const result = div("sync-result");
      const preview = button(
        "Preview",
        "Preview Viewed changes",
        async () => {
          preview.disabled = true;
          secret.disabled = true;
          result.textContent = "Checking GitHub…";
          try {
            const plan = await this.client.call("preview", { token: secret.value });
            result.replaceChildren();
            const run = async (direction) => {
              if (this.saving) return;
              const id = this.generation;
              this.saving++;
              result.textContent = "Applying changes…";
              try {
                const state = await this.client.call("sync", { token: secret.value, direction, plan });
                if (id !== this.generation) return;
                this.state = state;
                dialog.close();
                this.message(direction === "pull" ? "Imported viewed files." : "GitHub Viewed status updated.");
              } catch (e) {
                if (dialog.open) result.replaceChildren(div("error", e.message));
                else this.error(e);
              } finally {
                if (id === this.generation) {
                  this.saving--;
                  this.refresh();
                }
              }
            };
            for (const direction of ["pull", "push"]) {
              const entries = plan[direction];
              if (!entries.length) continue;
              const block = div("sync-list");
              entries.forEach((m) => block.append(div("", (m.reviewed ? "Mark · " : "Unmark · ") + m.path)));
              const label =
                (direction === "pull" ? "Import from GitHub" : "Update GitHub") + " (" + entries.length + ")";
              result.append(
                block,
                button(label, label, () => run(direction)),
              );
            }
            if (!result.childElementCount) result.textContent = "No differences to sync.";
          } catch (e) {
            result.replaceChildren(div("error", e.message));
            secret.disabled = false;
          } finally {
            preview.disabled = false;
          }
        },
        "reload",
        "primary",
      );
      dialog.addEventListener(
        "close",
        () => {
          secret.value = "";
        },
        { once: true },
      );
      body.append(info, secret, preview, result);
      secret.focus();
    }
    shortcuts() {
      const { body } = this.modal("Keyboard shortcuts");
      for (const [action, keys] of [
        ["Next / previous file", "J / K"],
        ["Next / previous hunk", "] / ["],
        ["Mark file reviewed", "R"],
        ["Next unreviewed file", "N"],
        ["Show unreviewed only", "U"],
        ["Add a file note", "C"],
        ["Toggle notes", "B"],
        ["Switch layout", "S"],
        ["Scroll all files", "A"],
        ["Search this review", "Ctrl / ⌘ F"],
        ["Filter files", "/"],
        ["Close search or notes", "Esc"],
      ]) {
        const line = div("line");
        line.append(span("", action), span("spacer"), element("kbd", "", keys));
        body.append(line);
      }
    }
    onKey(event) {
      if (event.defaultPrevented || !this.doc || this.$("dialog[open]") || event.isComposing) return;
      const key = event.key.toLowerCase();
      if ((event.ctrlKey || event.metaKey) && key === "f") {
        event.preventDefault();
        this.find();
        return;
      }
      if (event.metaKey || event.ctrlKey || event.altKey || /^(INPUT|TEXTAREA|SELECT)$/.test(event.target.tagName))
        return;
      if (event.repeat && !["j", "k", "[", "]"].includes(key)) return;
      switch (key) {
        case "j":
          this.move(1);
          break;
        case "k":
          this.move(-1);
          break;
        case "n":
          this.move(1, true);
          break;
        case "r":
          this.mark(this.index);
          break;
        case "u":
          this.$(".unread").click();
          break;
        case "c":
          this.compose({});
          break;
        case "b":
          this.notes();
          break;
        case "s":
          this.layout(!this.split);
          break;
        case "a":
          this.continuous(!this.list);
          break;
        case "f":
          this.find();
          break;
        case "/":
          if (this.$(".side").hidden) this.toggleFiles();
          this.$(".file-filter input").focus();
          break;
        case "escape":
          if (!this.$(".search-panel").hidden) this.closeFind();
          else if (!this.$(".discussion").hidden) this.notes(false);
          else if (this.small.matches && !this.$(".side").hidden) this.toggleFiles();
          else return;
          break;
        case "[":
        case "]": {
          if (!this.starts?.length || !this.page) break;
          const view = this.$(".viewport");
          const current = Math.round(view.scrollTop / 22);
          const next =
            key === "]" ? this.starts.find((n) => n > current) : this.starts.findLast((n) => n < current);
          view.scrollTop = (next ?? (key === "]" ? this.starts[0] : this.starts.at(-1))) * 22;
          break;
        }
        case "?":
          this.shortcuts();
          break;
        default:
          return;
      }
      event.preventDefault();
    }
  }
  function locationLabel(n) {
    return n.line ? " · " + n.side + " " + n.line : n.hunk ? " · hunk " + n.hunk : "";
  }

  customElements.define("jiji-review", JijiReview);
})();
