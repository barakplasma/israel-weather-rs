// Offline support: the app shell and the last forecast you looked at stay available.
// API calls, pages and docs: network first, cached copy when offline.
// Other assets (trunk hashes their names): cache first.
const CACHE = "weather-v1";

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

self.addEventListener("fetch", (e) => {
  const req = e.request;
  const url = new URL(req.url);
  if (req.method !== "GET" || url.origin !== location.origin) return;
  const fresh =
    req.mode === "navigate" ||
    ["/v1/", "/api/", "/docs"].some((p) => url.pathname.startsWith(p)) ||
    ["/llms.txt", "/openapi.json"].includes(url.pathname);
  e.respondWith(fresh ? networkFirst(req) : cacheFirst(req));
});

async function networkFirst(req) {
  const cache = await caches.open(CACHE);
  try {
    const res = await fetch(req);
    if (res.ok) cache.put(req, res.clone());
    return res;
  } catch (err) {
    return (await cache.match(req, { ignoreSearch: req.mode === "navigate" })) || Response.error();
  }
}

async function cacheFirst(req) {
  const cache = await caches.open(CACHE);
  const hit = await cache.match(req);
  if (hit) return hit;
  const res = await fetch(req);
  if (res.ok) cache.put(req, res.clone());
  return res;
}
