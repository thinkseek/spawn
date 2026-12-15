const VERSION = "spawn-shell-v4";
const ASSETS = "spawn-assets-v4";
const ASSETS_MAX = 60;
const NAVIGATION_TIMEOUT_MS = 4500;
const PAGE_PATHS = ["/", "/index.html"];
const SHELL_PATHS = ["/manifest.webmanifest", "/icon.svg"];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(VERSION)
      .then((cache) => cache.addAll(["/", ...SHELL_PATHS]))
      .catch(() => undefined)
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((names) =>
        Promise.all(names.filter((n) => n !== VERSION && n !== ASSETS).map((n) => caches.delete(n))),
      )
      .then(() => self.clients.claim()),
  );
});

function touchable(request, url) {
  return (
    request.method === "GET" &&
    url.origin === self.location.origin &&
    url.pathname !== "/api" &&
    !url.pathname.startsWith("/api/") &&
    url.pathname !== "/sw.js" &&
    !request.headers.has("Authorization") &&
    !url.searchParams.has("token")
  );
}

function withTimeout(promise, ms) {
  if (!ms) return promise;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("the network is slow")), ms);
    promise.then(
      (v) => {
        clearTimeout(timer);
        resolve(v);
      },
      (err) => {
        clearTimeout(timer);
        reject(err);
      },
    );
  });
}

async function networkFirst(request, key, timeout) {
  const cache = await caches.open(VERSION);
  const network = fetch(request).then(async (res) => {
    if (res.ok && res.type === "basic") await cache.put(key, res.clone());
    return res;
  });
  try {
    return await withTimeout(network, timeout);
  } catch (error) {
    const kept = await cache.match(key);
    if (kept) return kept;
    return network.catch(() => {
      throw error;
    });
  }
}

async function cacheFirst(request, key, event) {
  const cache = await caches.open(ASSETS);
  const kept = await cache.match(key);
  if (kept) return kept;
  const res = await fetch(request);
  if (res.ok && (res.type === "basic" || res.type === "cors")) {
    const copy = res.clone();
    const persist = cache
      .put(key, copy)
      .then(() => cache.keys())
      .then((keys) =>
        Promise.all(keys.slice(0, Math.max(0, keys.length - ASSETS_MAX)).map((k) => cache.delete(k))),
      )
      .catch(() => undefined);
    if (event && typeof event.waitUntil === "function") event.waitUntil(persist);
    else await persist;
  }
  return res;
}

self.addEventListener("fetch", (event) => {
  const request = event.request;
  const url = new URL(request.url);
  if (!touchable(request, url)) return;
  if (request.mode === "navigate") {
    if (PAGE_PATHS.includes(url.pathname)) event.respondWith(networkFirst(request, "/", NAVIGATION_TIMEOUT_MS));
  } else if (url.pathname.startsWith("/assets/")) {
    event.respondWith(cacheFirst(request, url.pathname, event));
  } else if (SHELL_PATHS.includes(url.pathname)) {
    event.respondWith(networkFirst(request, url.pathname, 0));
  }
});
