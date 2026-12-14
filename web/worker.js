// Parse, index and reconcile off the UI thread. A session owns one immutable
// patch and one version of its local decisions. No code or credentials are
// written to IndexedDB. This file also runs under node --test.
"use strict";
const MAX_BYTES = 64 * 1024 * 1024;
const MAX_FILES = 5000;
const MAX_LINES = 600_000;
const encoder = new TextEncoder();
const bytes = (text) => encoder.encode(text).byteLength;
const check = (ok, reason) => {
  if (!ok) throw new Error(reason);
};
const pathOk = (path) => typeof path === "string" && path.length && path.length <= 8192 && !path.includes("\0");
const hex = (value) => typeof value === "string" && /^[0-9a-f]{40,64}$/.test(value);
const textOf = (line) => line.text ?? line.segments.map((s) => s.text).join("");
const sourceKey = () => crypto.randomUUID();

async function hash(text) {
  const buffer = await crypto.subtle.digest("SHA-256", encoder.encode(text));
  return Array.from(new Uint8Array(buffer), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

// git quotePath writes UTF-8 bytes as octal escapes. A timestamp, if any,
// follows a tab. An ordinary space in a filename is part of the name.
function pathOf(raw, prefix = true) {
  let value = raw.split("\t")[0];
  if (value.startsWith('"')) {
    const data = [];
    const names = { t: 9, n: 10, r: 13, a: 7, b: 8, v: 11, f: 12, "\\": 92, '"': 34 };
    check(value.endsWith('"'), "Unclosed quoted pathname.");
    for (const token of value.slice(1, -1).match(/\\[0-7]{3}|\\.|[^\\]+/g) || []) {
      if (token.startsWith("\\")) {
        const escaped = token.slice(1);
        const code = escaped.length === 3 ? parseInt(escaped, 8) : names[escaped];
        check(code != null && code <= 255, "Unrecognized quoted pathname.");
        data.push(code);
      } else {
        for (const byte of encoder.encode(token)) data.push(byte);
      }
    }
    value = new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array(data));
  }
  return value === "/dev/null" ? "" : prefix ? value.replace(/^[ab]\//, "") : value;
}

function fileRecord(path, status = "modified") {
  return { path, status, from: null, kind: "text", partial: false, hunks: [], additions: 0, deletions: 0 };
}

function parsePatch(input, fixed = null) {
  check(typeof input === "string" && bytes(input) <= MAX_BYTES, "Patch must fit in 64 MiB.");
  const files = [];
  let file = fixed,
    hunk = null,
    old = 0,
    next = 0,
    lines = 0,
    awaitingNew = false;
  let previous = null,
    oldPath = "",
    git = false;
  const closeHunk = () => {
    if (hunk && (old || next)) file.partial = true;
    hunk = previous = null;
  };
  const closeFile = () => {
    closeHunk();
    if (!file) return;
    check(pathOk(file.path), "This diff has a missing or invalid file path.");
    check(files.length < MAX_FILES, "Split this patch into groups of at most 5,000 files.");
    files.push(file);
    file = null;
    awaitingNew = false;
  };
  const gitHeader = /^diff --git ("(?:[^"\\]|\\.)*"|a\/.*?) ("(?:[^"\\]|\\.)*"|b\/.*)$/;
  // Keep carriage returns inside source lines. Ignore file mail headers and
  // trailing format-patch signatures once both hunk counts are satisfied.
  for (const match of input.matchAll(/[^\n]*\n|[^\n]+$/g)) {
    const line = match[0].replace(/\n$/, "");
    if (line.startsWith("\\ No newline") && previous) {
      previous.eof = true;
      continue;
    }
    if (hunk && (old > 0 || next > 0)) {
      const sign = line[0];
      if ((sign === "+" && next) || (sign === "-" && old) || (sign === " " && old && next)) {
        const kind = sign === "+" ? "added" : sign === "-" ? "removed" : "context";
        if (sign !== "+") old--;
        if (sign !== "-") next--;
        if (sign === "+") file.additions++;
        if (sign === "-") file.deletions++;
        check(++lines <= MAX_LINES, "Too many lines. Split this comparison into smaller patches.");
        previous = { kind, text: line.slice(1) };
        hunk.lines.push(previous);
        continue;
      }
      closeHunk();
    }
    const header = line.replace(/\r$/, "");
    if (header.startsWith("diff --git ")) {
      check(!fixed, "Unexpected file header in GitHub patch.");
      closeFile();
      const parsed = gitHeader.exec(header);
      check(parsed, "Unrecognized Git diff header. Use git diff with standard prefixes.");
      oldPath = pathOf(parsed[1]);
      file = fileRecord(pathOf(parsed[2]));
      git = true;
    } else if (header.startsWith("--- ") && !fixed) {
      if (!git || file?.hunks.length) closeFile();
      oldPath = pathOf(header.slice(4));
      awaitingNew = true;
    } else if (header.startsWith("+++ ") && awaitingNew && !fixed) {
      const dest = pathOf(header.slice(4));
      file ||= fileRecord(dest || oldPath);
      file.path = dest || oldPath;
      if (!dest) file.status = "removed";
      else if (!oldPath) file.status = "added";
      else if (dest !== oldPath) {
        file.from = oldPath;
        if (file.status !== "copied") file.status = "renamed";
      }
      awaitingNew = false;
      git = false;
    } else if (header.startsWith("@@ ") && file) {
      closeHunk();
      const parsed = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)/.exec(header);
      check(parsed && parsed.slice(1, 5).every((s) => s === undefined || +s < 4294967296), "Invalid hunk ranges.");
      old = +(parsed[2] ?? 1);
      next = +(parsed[4] ?? 1);
      hunk = { oldStart: +parsed[1], newStart: +parsed[3], context: parsed[5].trim(), lines: [] };
      file.hunks.push(hunk);
    } else if (file && !file.hunks.length && !fixed) {
      if (header.startsWith("rename from ") || header.startsWith("copy from ")) {
        file.from = pathOf(header.slice(header.indexOf(" from ") + 6), false);
        file.status = header.startsWith("copy") ? "copied" : "renamed";
      } else if (/^(copy|rename) to /.test(header)) {
        file.path = pathOf(header.slice(header.indexOf(" to ") + 4), false);
      } else if (/^(new file|deleted file|new|old) mode /.test(header)) {
        if (header.startsWith("new file")) file.status = "added";
        if (header.startsWith("deleted file")) file.status = "removed";
        file.mode = [file.mode, header].filter(Boolean).join(" · ");
      } else if (header.startsWith("Binary files ") || header === "GIT binary patch") {
        file.kind = "binary";
      } else if (header.startsWith("index ")) {
        file.index = header.slice(6);
      }
    }
  }
  closeFile();
  check(files.length, "No file patches found. Paste a unified diff, git diff, or jj diff --git.");
  return files;
}

function fromNative(entry) {
  const { diff, reviewHunks } = entry;
  const content = diff?.content;
  check(
    pathOk(diff?.path) && content && Number.isSafeInteger(reviewHunks) && reviewHunks >= 0,
    "Invalid Jiji file record.",
  );
  const file = fileRecord(diff.path, diff.status);
  file.kind = content.kind;
  file.from = diff.renamedFrom;
  file.hunks = content.hunks || [];
  file.partial = !!content.truncated || ["tooLarge", "omitted"].includes(content.kind);
  file.fileOnly = reviewHunks !== file.hunks.length || file.partial;
  if (content.kind === "conflict") {
    file.fileOnly = true;
    for (const section of content.sections) {
      if (section.kind === "region") {
        section.sides.forEach((side, i) =>
          file.hunks.push({ context: side.label || "Side " + (i + 1), lines: side.lines }),
        );
      } else {
        const label = section.kind === "elided" ? section.lines + " unchanged lines" : "Resolved context";
        file.hunks.push({ context: label, lines: section.kind === "resolved" ? section.lines : [] });
      }
    }
  }
  if (content.kind === "image") file.image = { old: content.old, new: content.new };
  if (["binary", "tooLarge", "image"].includes(content.kind)) {
    file.sizes = [content.oldSize ?? file.image?.old?.size, content.newSize ?? file.image?.new?.size].map(
      (n) => (Number.isSafeInteger(n) && n >= 0 ? n : null),
    );
  }
  for (const h of file.hunks) {
    check(Array.isArray(h.lines), "Invalid hunk data.");
    for (const line of h.lines) {
      if (line.kind === "added") file.additions++;
      if (line.kind === "removed") file.deletions++;
    }
  }
  return file;
}

function githubURL(raw) {
  const url = new URL(raw.startsWith("/") ? "https://github.com" + raw : raw);
  check(
    url.origin === "https://github.com" && !url.username && !url.password,
    "Use a public https://github.com link.",
  );
  const parts = url.pathname.slice(1).replace(/\/$/, "").split("/");
  const [owner, repo, route, ...segments] = parts;
  check(
    [owner, repo].every((s) => s && /^[a-zA-Z0-9_.-]+$/.test(s)),
    "Expected an owner and repository.",
  );
  const project = owner + "/" + repo;
  const ref = (value) => {
    check(
      value &&
        value.length <= 500 &&
        !value.startsWith("/") &&
        !value.includes("..") &&
        !/[\0-\x20?#~^*\\]/.test(value),
      "Invalid branch or revision.",
    );
    return value;
  };
  const sha = (value) => {
    check(/^[0-9a-f]{7,40}$/i.test(value), "Expected a commit ID.");
    return value.toLowerCase();
  };
  if (route === "pull" && /^[1-9][0-9]{0,10}$/.test(segments[0])) {
    const number = +segments[0];
    const pages = [undefined, "files", "commits", "changes"];
    check(
      pages.includes(segments[1]) && segments.length <= (segments[1] === "commits" ? 3 : 2),
      "Expected a pull request, its files, or one of its commits.",
    );
    return { project, number, commit: segments[2] ? sha(segments[2]) : null };
  }
  if (route === "compare") {
    const refs = decodeURIComponent(segments.join("/")).split("...");
    check(refs.length <= 2, "Use base...head to compare branches.");
    return { project, base: refs.length === 2 ? ref(refs[0]) : null, head: ref(refs.at(-1)) };
  }
  if (route === "commit" && segments.length === 1) return { project, commit: sha(segments[0]) };
  throw new Error("Paste a GitHub pull request, commit, or compare URL.");
}

// Use only the fixed API origin. Do not follow redirects, forward the page
// URL, or send cookies. All path and GraphQL variables are data.
function github(signal, token) {
  let received = 0;
  return async (path, options = {}) => {
    const headers = { Accept: options.raw ? "application/vnd.github.raw+json" : "application/vnd.github+json" };
    if (token) headers.Authorization = "Bearer " + token;
    const request = {
      signal,
      headers,
      referrerPolicy: "no-referrer",
      credentials: "omit",
      cache: "no-store",
      redirect: "error",
    };
    if (options.query) {
      headers["Content-Type"] = "application/json";
      request.method = "POST";
      request.body = JSON.stringify(options);
    }
    const response = await fetch("https://api.github.com/" + path, request);
    if (response.status === 403 || response.status === 429) {
      throw new Error(
        "GitHub denied this request or the rate limit was reached. Open a local patch or try again later.",
      );
    }
    if (response.status === 404) throw new Error("GitHub could not find this public repository or revision.");
    check(response.ok, "GitHub returned HTTP " + response.status + ".");
    const reader = response.body.getReader();
    const parts = [];
    let size = 0;
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      received += value.byteLength;
      size += value.byteLength;
      if (received > MAX_BYTES || size > (options.raw ? 6 << 20 : MAX_BYTES)) {
        await reader.cancel();
        throw new Error("GitHub response is too large. Review a smaller patch.");
      }
      parts.push(value);
    }
    const blob = new Blob(parts);
    if (options.raw) return blob;
    const data = JSON.parse(await blob.text());
    if (data.errors?.length)
      throw new Error("GitHub could not complete this request. Check permissions and reload the pull request.");
    return data;
  };
}

function githubFile(meta) {
  const file = fileRecord(meta.filename, meta.status === "changed" ? "modified" : meta.status);
  file.from = meta.previous_filename || null;
  file.sha = meta.sha;
  if (meta.patch) parsePatch(meta.patch, file);
  if (!meta.patch && /\.(png|gif|jpe?g|webp|bmp|ico|avif)$/i.test(file.path)) file.kind = "image";
  else if (!meta.patch) file.kind = "metadata";
  file.partial ||= file.additions !== meta.additions || file.deletions !== meta.deletions;
  file.additions = meta.additions;
  file.deletions = meta.deletions;
  return file;
}

function commitSummary(c) {
  check(hex(c.sha), "GitHub returned an invalid commit.");
  return { id: c.sha, title: c.commit.message.split("\n")[0], author: c.commit.author?.name };
}

async function openGitHub(raw, signal) {
  const source = githubURL(raw);
  const { project, number, commit } = source;
  const root = "repos/" + project;
  const fetchAPI = github(signal);
  const get = (part) => fetchAPI(root + part);
  const group = "github:" + project.toLowerCase();
  const result = { project, source: "github", commits: [], warnings: [] };
  let files = [];
  if (number) {
    const endpoint = "/pulls/" + number;
    const pr = await get(endpoint);
    check(hex(pr.base.sha) && hex(pr.head.sha), "This pull request has no readable head.");
    Object.assign(result, {
      pull: number,
      title: pr.title,
      author: pr.user.login,
      head: pr.head.sha,
      base: pr.base.sha,
      ref: pr.head.ref,
      baseRef: pr.base.ref,
      headProject: pr.head.repo?.full_name,
      link: "https://github.com/" + project + "/pull/" + number,
      id: group + "#" + number,
      node: pr.node_id,
    });
    let list = [];
    for (let page = 1; (page - 1) * 100 < Math.min(250, pr.commits); page++) {
      const batch = await get(endpoint + "/commits?per_page=100&page=" + page);
      list.push(...batch);
      if (batch.length < 100) break;
    }
    result.commits = list.map(commitSummary);
    if (pr.commits > list.length)
      result.warnings.push("GitHub returned " + list.length + " of " + pr.commits + " commits.");
    if (commit) {
      const candidates = result.commits.filter((c) => c.id.startsWith(commit));
      check(candidates.length === 1, "Choose a unique commit listed in this pull request.");
      source.commit = candidates[0].id;
    } else {
      for (let page = 1; (page - 1) * 100 < Math.min(3000, pr.changed_files); page++) {
        const batch = await get(endpoint + "/files?per_page=100&page=" + page);
        files.push(...batch);
        if (batch.length < 100) break;
      }
      if (files.length !== pr.changed_files)
        result.warnings.push(
          "Showing " +
            files.length +
            " of " +
            pr.changed_files +
            " files. Download a local patch for full coverage.",
        );
    }
    const after = await get(endpoint);
    check(
      pr.head.sha === after.head.sha && pr.base.sha === after.base.sha && pr.changed_files === after.changed_files,
      "This pull request changed during loading. Reopen it to review the new head.",
    );
  }
  if (commit) {
    const data = await get("/commits/" + source.commit + "?per_page=100&page=1");
    check(hex(data.sha) && data.sha.startsWith(source.commit), "GitHub returned another commit.");
    files = data.files || [];
    for (let page = 2; files.length === 100 * (page - 1) && page <= 30; page++) {
      const more = await get("/commits/" + data.sha + "?per_page=100&page=" + page);
      files.push(...(more.files || []));
    }
    if (files.length >= 3000) result.warnings.push("GitHub stops at 3,000 files per commit. There may be more.");
    Object.assign(result, {
      id: group + "@" + data.sha,
      commit: data.sha,
      head: data.sha,
      base: data.parents[0]?.sha,
      title: commitSummary(data).title,
      author: data.commit.author?.name,
      link: "https://github.com/" + project + (number ? "/pull/" + number + "/commits/" : "/commit/") + data.sha,
    });
  } else if (!number) {
    const base = source.base || (await get("")).default_branch;
    const head = source.head;
    const names = encodeURIComponent(base) + "..." + encodeURIComponent(head);
    const data = await get("/compare/" + names);
    files = data.files || [];
    check(
      hex(data.merge_base_commit?.sha) && (!data.commits.length || hex(data.commits.at(-1).sha)),
      "No common ancestor to compare.",
    );
    if (files.length >= 300) result.warnings.push("GitHub compares up to 300 files. There may be more.");
    if (data.total_commits > data.commits.length)
      result.warnings.push("Showing the last " + data.commits.length + " commits.");
    Object.assign(result, {
      id: group + ":" + names,
      head: data.commits.at(-1)?.sha || data.merge_base_commit.sha,
      base: data.merge_base_commit.sha,
      title: base + " → " + head,
      ref: head,
      baseRef: base,
      link: "https://github.com/" + project + "/compare/" + names,
      commits: data.commits.map(commitSummary),
    });
  }
  result.files = files.map(githubFile);
  result.revision = result.head + ":" + (result.base || "");
  return result;
}

async function related(source, signal) {
  check(source.pull, "Open a pull request first.");
  const { project, ref, headProject, baseRef, pull } = source;
  const get = github(signal);
  const list = async (query) => get("repos/" + project + "/pulls?state=open&per_page=100&" + query);
  const base = await list("head=" + encodeURIComponent(project.split("/")[0] + ":" + baseRef));
  const next = headProject === project ? await list("base=" + encodeURIComponent(ref)) : [];
  return [
    ...base
      .filter((pr) => pr.head.repo?.full_name === project && pr.head.ref === baseRef)
      .map((pr) => [pr, "Below"]),
    ...next.filter((pr) => pr.base.ref === ref).map((pr) => [pr, "Above"]),
  ]
    .filter(([pr]) => pr.number !== pull)
    .map(([pr, where]) => ({
      name: where + " · #" + pr.number + " " + pr.title,
      url: "https://github.com/" + project + "/pull/" + pr.number,
    }));
}

async function indexDoc(doc) {
  check(Array.isArray(doc.files) && doc.files.length <= MAX_FILES, "A review supports up to 5,000 files.");
  const paths = new Set();
  let lines = 0;
  for (const file of doc.files) {
    check(pathOk(file.path) && !paths.has(file.path), "This comparison contains a duplicate or invalid path.");
    paths.add(file.path);
    file.fileOnly ||= !file.hunks.length || file.partial;
    for (const h of file.hunks) {
      lines += h.lines.length;
      check(lines <= MAX_LINES, "Split this comparison into smaller patches.");
    }
  }
  for (let i = 0; i < doc.files.length; i += 32) {
    await Promise.all(
      doc.files.slice(i, i + 32).map(async (file) => {
        const tag = [file.path, file.from, file.mode, file.status, file.kind];
        file.keys = [];
        for (let first = 0; first < file.hunks.length; first += 32) {
          const group = file.hunks.slice(first, first + 32);
          const keys = await Promise.all(
            group.map((h) => hash(JSON.stringify([tag, h.lines.map((l) => [l.kind, textOf(l), !!l.eof])]))),
          );
          file.keys.push(...keys);
        }
        const counts = new Map();
        file.keys.forEach((k) => counts.set(k, (counts.get(k) || 0) + 1));
        file.single = new Map(file.keys.flatMap((k, index) => (counts.get(k) === 1 ? [[k, index]] : [])));
        // A path-only, binary or incomplete patch has no text fingerprint.
        // Never infer equivalence for those across unrelated heads.
        file.identity = await hash(
          JSON.stringify([
            tag,
            file.sha || file.index || doc.revision,
            file.keys,
            file.hunks.map((h) => [h.oldStart, h.newStart]),
          ]),
        );
      }),
    );
  }
  doc.byPath = new Map(doc.files.map((file, index) => [file.path, index]));
  return doc;
}

const empty = () => ({ serial: 0, marks: [], notes: [] });
const slots = (file) => (file.fileOnly ? 1 : file.hunks.length);
const complete = (marks) => marks.length > 0 && marks.every((value) => value === true);
const storedMark = (file, bits) => ({
  path: file.path,
  identity: file.identity,
  keys: file.keys,
  bits,
  fileOnly: file.fileOnly,
});

function restore(doc, ledger) {
  const marks = new Map(ledger.marks.map((m) => [m.path, m]));
  const decisions = doc.files.map((file) => {
    const was = marks.get(file.path);
    if (was?.identity === file.identity) return was.bits.slice();
    const bits = Array(slots(file)).fill(null);
    if (!was || was.fileOnly || file.fileOnly) return bits;
    const seen = new Set(),
      repeated = new Set();
    for (const key of was.keys) {
      if (seen.has(key)) repeated.add(key);
      seen.add(key);
    }
    was.keys.forEach((k, i) => {
      const next = file.single.get(k);
      if (next !== undefined && !repeated.has(k)) bits[next] = was.bits[i];
    });
    return bits;
  });
  const notes = ledger.notes.map((note) => {
    const file = doc.files[doc.byPath.get(note.path)];
    if (file?.identity === note.identity) return { ...note, state: "current" };
    const index = note.unique && !file?.fileOnly ? file?.single.get(note.key) : undefined;
    if (index == null) return { ...note, state: "stale" };
    const h = file.hunks[index];
    const start = note.side === "old" ? h.oldStart : h.newStart;
    return { ...note, state: "moved", hunk: index + 1, line: note.line ? start + note.offset : null };
  });
  return { decisions, notes };
}

function noteFor(file, { body, hunk, line, side }) {
  check(typeof body === "string" && body.trim() && bytes(body) <= 65536, "Write a note of up to 64 KiB.");
  const h = hunk ? file.hunks[hunk - 1] : null;
  check(!hunk || (h && !file.fileOnly), "Choose an available hunk.");
  const key = h ? file.keys[hunk - 1] : null;
  const note = {
    id: sourceKey(),
    path: file.path,
    identity: file.identity,
    key,
    unique: file.single.has(key),
    hunk: hunk || null,
    line: line || null,
    side: side || null,
    body,
    resolved: false,
  };
  if (line) {
    check(h && ["old", "new"].includes(side), "Choose a side and line.");
    note.offset = line - (side === "old" ? h.oldStart : h.newStart);
    const count = h.lines.filter((l) => l.kind !== (side === "old" ? "added" : "removed")).length;
    check(Number.isInteger(note.offset) && note.offset >= 0 && note.offset < count, "Line outside this hunk.");
  }
  return note;
}

function change(doc, ledger, edit) {
  const next = { ...ledger, serial: ledger.serial + 1 };
  if (edit.kind === "resolve" || edit.kind === "remove") {
    check(
      ledger.notes.some((n) => n.id === edit.id),
      "This note no longer exists.",
    );
    next.notes =
      edit.kind === "remove"
        ? ledger.notes.filter((n) => n.id !== edit.id)
        : ledger.notes.map((n) => (n.id === edit.id ? { ...n, resolved: !n.resolved } : n));
  } else if (edit.kind === "note") {
    next.notes = [...ledger.notes, noteFor(doc.files[edit.file], edit)];
  } else {
    const updates = edit.kind === "bulk" ? edit.files : [edit];
    const current = restore(doc, ledger).decisions;
    const marks = new Map(ledger.marks.map((m) => [m.path, m]));
    for (const update of updates) {
      const file = doc.files[update.file],
        bits = current[update.file];
      check(file && typeof update.reviewed === "boolean", "Unknown review action.");
      if (update.hunk != null) {
        check(
          !file.fileOnly && Number.isInteger(update.hunk) && update.hunk > 0 && update.hunk <= bits.length,
          "Unknown hunk.",
        );
        bits[update.hunk - 1] = update.reviewed;
      } else {
        bits.fill(update.reviewed);
      }
      marks.set(file.path, storedMark(file, bits));
    }
    next.marks = Array.from(marks.values());
  }
  return next;
}

function actions(doc, ledger) {
  const { decisions, notes } = restore(doc, ledger);
  const edits = [];
  doc.files.forEach((f, index) => {
    const bits = decisions[index];
    const mark = { action: "mark", path: f.path };
    if (bits[0] !== null && bits.every((b) => b === bits[0])) {
      edits.push({ ...mark, reviewed: bits[0], hunk: null });
    } else {
      bits.forEach((reviewed, i) => {
        if (reviewed !== null) edits.push({ ...mark, reviewed, hunk: i + 1 });
      });
    }
  });
  for (const n of notes) {
    if (n.resolved || n.state === "stale") continue;
    const anchor = n.hunk ? { hunk: n.hunk, line: n.line ? [n.side, n.line] : null } : null;
    edits.push({ action: "note", path: n.path, body: n.body, anchor });
  }
  if (doc.source === "jiji") {
    const { commit_id, change_id, version } = doc;
    check(edits.length <= 10_000, "Feedback exceeds 10,000 decisions.");
    const result = { format: "jiji.feedback/1", commit_id, change_id, version, actions: edits };
    check(bytes(JSON.stringify(result)) <= 8 << 20, "Feedback exceeds 8 MiB.");
    return result;
  }
  return { format: "jiji.notes/1", source: doc.link || doc.title, revision: doc.revision, actions: edits };
}

function storage(key) {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open("jiji.review.v1", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("reviews");
    request.onerror = () => reject(request.error);
    request.onblocked = () => reject(new Error("Browser storage blocked."));
    request.onsuccess = () => {
      const db = request.result;
      db.onversionchange = () => db.close();
      const transaction = (next) =>
        new Promise((resolve, reject) => {
          const tx = db.transaction("reviews", next ? "readwrite" : "readonly");
          const store = tx.objectStore("reviews");
          const read = store.get(key);
          let previous,
            conflict = false;
          read.onsuccess = () => {
            previous = read.result || empty();
            if (!next) return;
            if (previous.serial + 1 !== next.serial) {
              conflict = true;
              tx.abort();
              return;
            }
            store.put(next, key);
          };
          tx.oncomplete = () => resolve(next || previous);
          tx.onabort = () =>
            reject(
              new Error(
                conflict
                  ? "Another tab changed this review. Reopen it before editing."
                  : "Could not save the review. Export your current feedback before closing.",
              ),
            );
        });
      resolve({ read: () => transaction(), write: transaction });
    };
  });
}

function summary(doc, ledger, durable) {
  const { decisions, notes } = restore(doc, ledger);
  const earlier =
    doc.review?.notes?.map((note) => ({
      ...note,
      hunk: note.anchor?.hunk,
      side: note.anchor?.line?.[0],
      line: note.anchor?.line?.[1],
      inherited: true,
    })) || [];
  return {
    durable,
    serial: ledger.serial,
    notes: [...notes, ...earlier],
    marks: decisions.map((bits) => ({ reviewed: complete(bits), count: bits.filter(Boolean).length, bits })),
  };
}

function manifest(doc) {
  const { title, id, project, link, pull, source, author, head, base, ref, baseRef, commit, commits, warnings } =
    doc;
  const files = doc.files.map(
    ({ path, status, from, kind, sizes, partial, mode, additions, deletions, hunks, fileOnly }, i) => ({
      path,
      status,
      from,
      kind,
      sizes,
      partial,
      mode,
      additions,
      deletions,
      hunks: hunks.length,
      fileOnly,
      owners: doc.review?.files?.[i]?.owners || [],
    }),
  );
  return {
    title,
    id,
    project,
    link,
    pull,
    source,
    author,
    head,
    base,
    ref,
    baseRef,
    commit,
    commits,
    warnings,
    files,
  };
}

async function openSource(input, signal) {
  if (input.url) return indexDoc(await openGitHub(input.url, signal));
  if (typeof input.bundle === "string") {
    check(bytes(input.bundle) <= MAX_BYTES, "Open a Jiji bundle of at most 64 MiB.");
    input.bundle = JSON.parse(input.bundle);
  }
  if (input.bundle) {
    const { format, files, commit_id, change_id, version, review } = input.bundle;
    check(
      format === "jiji.review/1" &&
        hex(commit_id) &&
        typeof change_id === "string" &&
        Number.isSafeInteger(version) &&
        version >= 0 &&
        Array.isArray(files) &&
        files.length <= MAX_FILES,
      "Choose a Jiji JSON review exported from the CLI.",
    );
    const title = "Change " + change_id.slice(0, 12);
    return indexDoc({
      id: "jiji:" + commit_id + ":" + version,
      source: "jiji",
      title,
      head: commit_id,
      revision: commit_id,
      commit_id,
      change_id,
      version,
      review,
      files: files.map(fromNative),
    });
  }
  const files = parsePatch(input.patch);
  const revision = await hash(input.patch);
  return indexDoc({
    id: "patch:" + revision,
    revision,
    title: input.title || "Pasted patch",
    source: input.demo ? "sample" : "patch",
    files,
  });
}

// Keep the row index off the event loop. A "page" crosses the worker
// boundary once per viewport-sized group, not once per line.
function indexRows(file, split, measure = false) {
  const rows = [],
    starts = [],
    targets = new Map();
  let total = 0,
    columns = 0;
  file.hunks.forEach((hunk, index) => {
    const n = index + 1;
    starts.push(total++);
    if (!measure) rows.push({ hunk: n, old: hunk.oldStart, next: hunk.newStart, context: hunk.context });
    let left = hunk.oldStart || 1,
      right = hunk.newStart || 1;
    let removed = [],
      added = [];
    const push = (a, b) => {
      const position = total++;
      if (measure) return;
      if (a) targets.set(n + ":" + a.index, position);
      if (b) targets.set(n + ":" + b.index, position);
      rows.push({ n, a, b });
    };
    const flush = () => {
      if (!split) {
        for (let i = 0; i < Math.min(added.length, removed.length); i++) {
          removed[i].peer = added[i].line.text;
          added[i].peer = removed[i].line.text;
        }
      } else if (removed.length && added.length && removed.some((r) => r.line.pair != null)) {
        let i = 0;
        for (const row of removed) {
          const pair = row.line.pair;
          if (pair == null) {
            push(row, null);
            continue;
          }
          while (i < added.length && added[i].index < pair) push(null, added[i++]);
          push(row, added[i]?.index === pair ? added[i++] : null);
        }
        while (i < added.length) push(null, added[i++]);
      } else {
        for (let i = 0; i < Math.max(added.length, removed.length); i++) push(removed[i], added[i]);
      }
      removed = [];
      added = [];
    };
    hunk.lines.forEach((line, i) => {
      const row = {
        index: i,
        line,
        old: line.kind !== "added" ? left++ : null,
        next: line.kind !== "removed" ? right++ : null,
      };
      columns = Math.max(columns, textOf(line).replace(/\t/g, "    ").length);
      if (!split) push(row, null);
      if (line.kind === "removed") removed.push(row);
      else if (line.kind === "added") added.push(row);
      else {
        flush();
        if (split) push(row, row);
      }
    });
    flush();
  });
  return measure ? { total, starts, columns } : { rows, starts, targets, columns };
}

function locate({ rows, starts, targets }, { hunk, lineIndex, line, side }) {
  const at = targets.get(hunk + ":" + lineIndex) ?? starts[hunk - 1] ?? 0;
  if (line != null) {
    const field = side === "old" ? "old" : "next";
    for (let i = at + 1; rows[i]?.n === hunk; i++) {
      if (rows[i].a?.[field] === line || rows[i].b?.[field] === line) return i;
    }
  }
  return at;
}

// Keep some context before a jump, even on pages shorter than the
// usual 50 rows of context. Both layouts must include the target.
function pageWindow(total, at, start, size) {
  const length = Number.isFinite(size) ? Math.min(450, Math.max(1, Math.floor(size))) : 160;
  let offset = Number.isFinite(start) ? Math.floor(start) : 0;
  if (at != null) offset = at - Math.min(50, Math.floor(length / 2));
  return { first: Math.max(0, Math.min(offset, total - length)), length };
}

function page(index, { start, size, target }) {
  const { rows, starts, columns } = index;
  const at = target && rows.length ? locate(index, target) : null;
  const { first, length } = pageWindow(rows.length, at, start, size);
  return {
    at,
    first,
    total: rows.length,
    starts: target || !first ? starts : undefined,
    rows: rows.slice(first, first + length),
    columns,
  };
}

// Continuous mode needs a height for every file. Cache just the counts and
// hunk offsets. Build line numbers and pairings only for the visible files.
class Continuous {
  constructor(files) {
    this.files = files;
    this.measured = new Map();
    this.recent = new Map();
  }
  index(file, split) {
    const key = file + ":" + split;
    const hit = this.recent.get(key);
    if (hit) return hit;
    const index = indexRows(this.files[file], split);
    this.recent.set(key, index);
    let count = 0;
    for (const [k, value] of [...this.recent].reverse()) {
      count += value.rows.length;
      if (k !== key && (count > 40000 || this.recent.size > 48)) this.recent.delete(k);
    }
    return index;
  }
  plan({ list, folded = [], split }) {
    const hidden = new Set(folded);
    this.starts = [];
    this.columns = this.total = 0;
    this.sections = list.map((file) => {
      const section = { file, start: this.total++, closed: hidden.has(file) };
      if (!section.closed) {
        const key = file + ":" + split;
        if (!this.measured.has(key)) this.measured.set(key, indexRows(this.files[file], split, true));
        const { starts, columns, total } = this.measured.get(key);
        for (const start of starts) this.starts.push(this.total + start);
        this.columns = Math.max(this.columns, columns);
        this.total += total;
      }
      section.end = this.total;
      return section;
    });
  }
  page(args) {
    const { list, file, split, target } = args;
    const fresh = Array.isArray(list);
    if (fresh) this.plan(args);
    const { sections, starts, total, columns } = this;
    const section = (fresh || target) && sections.find((s) => s.file === file);
    let at = section ? section.start : null;
    if (section && section.end > section.start + 1 && target) at += locate(this.index(file, split), target) + 1;
    const { first, length } = pageWindow(total, at, args.start, args.size);
    const rows = [];
    let lo = 0,
      hi = sections.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (sections[mid].end <= first) lo = mid + 1;
      else hi = mid;
    }
    for (let i = lo; i < sections.length && rows.length < length; i++) {
      const { start, end, file, closed } = sections[i];
      if (start >= first) rows.push({ file, heading: true, closed });
      if (end <= start + 1 || rows.length >= length) continue;
      const index = this.index(file, split);
      for (let j = Math.max(0, first - start - 1); j < index.rows.length && rows.length < length; j++) {
        rows.push({ ...index.rows[j], file });
      }
    }
    return { first, at, total, columns, rows, starts: fresh ? starts : undefined };
  }
}

// The DOM slices the original UTF-16 string. Lowercasing can expand a
// character (for example İ), so translate both edges on those lines only.
function matchRange(text, query) {
  const folded = text.toLowerCase();
  const at = folded.indexOf(query);
  if (at < 0) return null;
  const end = at + query.length;
  if (folded.length === text.length) return { start: at, end };
  let pos = 0,
    lower = 0,
    start;
  for (const c of text) {
    lower += c.toLowerCase().length;
    if (start == null && lower > at) start = pos;
    pos += c.length;
    if (lower >= end) return { start, end: pos };
  }
  return null;
}

function search(doc, raw) {
  const query = raw.toLowerCase();
  const matches = [];
  if (query) {
    for (const [file, f] of doc.files.entries()) {
      for (let i = 0; i < f.hunks.length; i++) {
        const lines = f.hunks[i].lines;
        for (let k = 0; k < lines.length; k++) {
          const range = matchRange(textOf(lines[k]), query);
          if (range) {
            matches.push({ file, hunk: i + 1, lineIndex: k, ...range });
            if (matches.length === 10000) return { matches, limited: true };
          }
        }
      }
    }
  }
  return { matches, limited: false };
}

const imageTypes = {
  png: "png",
  jpg: "jpeg",
  jpeg: "jpeg",
  bmp: "bmp",
  gif: "gif",
  webp: "webp",
  ico: "x-icon",
  avif: "avif",
};
async function readImage(doc, file, signal) {
  if (file.image) {
    const result = {};
    for (const [key, image] of Object.entries(file.image)) {
      if (image?.data && Object.values(imageTypes).some((type) => image.mime === "image/" + type)) {
        result[key] = new Blob([Uint8Array.from(atob(image.data), (ch) => ch.charCodeAt(0))], {
          type: image.mime,
        });
      }
    }
    return result;
  }
  check(doc.source === "github" && file.kind === "image", "No image available.");
  const get = github(signal);
  let base = doc.base;
  if (doc.pull && !doc.commit && file.status !== "added") {
    const comparison = await get("repos/" + doc.project + "/compare/" + doc.base + "..." + doc.head);
    base = comparison.merge_base_commit.sha;
    check(hex(base), "Missing comparison base.");
  }
  async function image(path, project, ref) {
    const type = imageTypes[path.split(".").at(-1).toLowerCase()];
    if (!type || !ref) return;
    const segments = path.split("/");
    check(
      segments.every((p) => p && p !== "." && p !== ".."),
      "Invalid image path.",
    );
    const data = await get(
      "repos/" + project + "/contents/" + segments.map(encodeURIComponent).join("/") + "?ref=" + ref,
      { raw: true },
    );
    return new Blob([data], { type: "image/" + type });
  }
  return {
    old: file.status !== "added" ? await image(file.from || file.path, doc.project, base) : undefined,
    new: file.status !== "removed" ? await image(file.path, doc.headProject || doc.project, doc.head) : undefined,
  };
}

async function viewedPlan(doc, ledger, token, signal) {
  check(
    doc.pull && !doc.commit && doc.node && token,
    "Open a complete pull request and supply a temporary token.",
  );
  const get = github(signal, token);
  const states = new Map();
  let after = null;
  do {
    const answer = await get("graphql", {
      query:
        "query Viewed($id:ID!,$after:String) { node(id:$id) { ... on PullRequest { headRefOid baseRefOid files(first:100,after:$after){ nodes{path viewerViewedState} pageInfo{hasNextPage endCursor} } } } }",
      variables: { id: doc.node, after },
    });
    const pr = answer.data?.node;
    check(
      pr?.headRefOid === doc.head && pr?.baseRefOid === doc.base,
      "The pull request changed. Reopen it before syncing.",
    );
    const { nodes, pageInfo } = pr.files;
    for (const entry of nodes) states.set(entry.path, entry.viewerViewedState);
    check(
      states.size <= MAX_FILES && (!pageInfo.hasNextPage || (pageInfo.endCursor && after !== pageInfo.endCursor)),
      "Too many files to sync.",
    );
    after = pageInfo.hasNextPage ? pageInfo.endCursor : null;
  } while (after);
  const { decisions } = restore(doc, ledger);
  const pull = [],
    push = [];
  decisions.forEach((bits, index) => {
    const path = doc.files[index].path;
    const remote = states.get(path);
    if (!remote) return;
    if (remote === "VIEWED" && bits.every((b) => b === null)) pull.push({ file: index, path, reviewed: true });
    if (remote !== "VIEWED" && complete(bits)) push.push({ file: index, path, reviewed: true });
    if (remote === "VIEWED" && bits.includes(false)) push.push({ file: index, path, reviewed: false });
  });
  return { pull, push };
}

async function sendViewed(doc, plan, token, signal) {
  const get = github(signal, token);
  let sent = 0;
  for (const { path, reviewed } of plan.push) {
    const mutation = reviewed ? "markFileAsViewed" : "unmarkFileAsViewed";
    try {
      const result = await get("graphql", {
        query:
          "mutation SetViewed($id:ID!, $path:String!){ decision:" +
          mutation +
          "(input:{pullRequestId:$id,path:$path}) { pullRequest { headRefOid baseRefOid } } }",
        variables: { id: doc.node, path },
      });
      const pr = result.data.decision.pullRequest;
      check(pr?.headRefOid === doc.head && pr?.baseRefOid === doc.base, "The pull request moved.");
      sent++;
    } catch {
      throw new Error(
        "Stopped after " + sent + " confirmed updates. Refresh the PR and preview again to check GitHub’s state.",
      );
    }
  }
}

class Engine {
  async open(input, signal) {
    this.doc = await openSource(input, signal);
    this.list = new Continuous(this.doc.files);
    try {
      this.db = await storage(this.doc.id);
      this.ledger = await this.db.read();
    } catch {
      this.ledger = empty();
      this.db = null;
    }
    return { doc: manifest(this.doc), state: this.state() };
  }
  state() {
    return summary(this.doc, this.ledger, !!this.db);
  }
  async mutate(edit) {
    const next = change(this.doc, this.ledger, edit);
    this.ledger = this.db ? await this.db.write(next) : next;
    return this.state();
  }
  async call(type, args, signal) {
    const { doc, ledger } = this;
    switch (type) {
      case "open":
        return this.open(args, signal);
      case "page": {
        if (args.list) return this.list.page(args);
        return page(this.list.index(args.file, args.split), args);
      }
      case "image":
        return readImage(doc, doc.files[args.file], signal);
      case "find":
        return search(doc, args.query);
      case "related":
        return related(doc, signal);
      case "edit":
        return this.mutate(args);
      case "feedback":
        return actions(doc, ledger);
      case "preview":
        return viewedPlan(doc, ledger, args.token, signal);
      case "sync": {
        const plan = await viewedPlan(doc, ledger, args.token, signal);
        check(
          JSON.stringify(plan) === JSON.stringify(args.plan),
          "The review changed. Preview your choices again.",
        );
        if (args.direction === "pull") return this.mutate({ kind: "bulk", files: plan.pull });
        check(args.direction === "push", "Choose a sync direction.");
        await sendViewed(doc, plan, args.token, signal);
        return this.state();
      }
      default:
        throw new Error("Unsupported review operation.");
    }
  }
}

if (typeof module !== "undefined" && module.exports) {
  module.exports = {
    githubURL,
    openGitHub,
    parsePatch,
    fromNative,
    indexDoc,
    empty,
    restore,
    change,
    actions,
    indexRows,
    page,
    search,
    openSource,
    viewedPlan,
    sendViewed,
    Engine,
  };
} else {
  const engine = new Engine();
  let writes = Promise.resolve();
  self.onmessage = ({ data: { id, type, args } }) => {
    const run = () => engine.call(type, args);
    // Reads of the rendered patch can continue while a ledger write waits
    // for another tab. Exports must include every confirmed decision.
    let task;
    if (["edit", "feedback", "sync", "preview"].includes(type)) {
      task = writes.then(run);
      writes = task.catch(() => {});
    } else task = run();
    task.then(
      (value) => self.postMessage({ id, value }),
      (error) => self.postMessage({ id, error: error.message || "Could not open this review." }),
    );
  };
}
