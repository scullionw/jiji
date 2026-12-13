// Installed by the standalone static page only. Never cache GitHub traffic,
// input files, tokens, patch contents, query strings or the host's other pages.
const scope = self.registration.scope;
const name = "jiji.shell.v1:" + scope;
const assets = ["index.html", "app.js", "worker.js", "style.css"].map((f) => new URL(f, scope).href);

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(name).then((cache) => cache.addAll(assets)));
});
self.addEventListener("activate", (event) => {
  event.waitUntil(self.clients.claim());
});
self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  url.search = "";
  const key = url.href === scope ? assets[0] : url.href;
  if (!assets.includes(key)) return;
  if (key === assets[0] && req.mode !== "navigate") return;
  const cache = caches.open(name);
  const update = async () => {
    const response = await fetch(key, { credentials: "omit", redirect: "error", cache: "no-cache" });
    if (response.ok && response.type === "basic") {
      const copy = response.clone();
      (await cache).put(key, copy).catch(() => {});
    }
    return response;
  };
  event.respondWith(
    update().catch(async (error) => {
      const saved = await (await cache).match(key);
      if (saved) return saved;
      throw error;
    }),
  );
});
