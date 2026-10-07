/* Remotease service worker — app-shell cache only.
 *
 * Deliberate scope: this worker makes the installed PWA launch to a
 * cached shell when the box's `remotease serve` process is briefly
 * unreachable (laptop sleep, restart). It never caches API traffic:
 * /api, /ws, and /mcp all carry the session token and job/secrets data
 * and must always hit the live server.
 */

const CACHE = 'remotease-shell-v2'
const SHELL = ['/index.html', '/manifest.webmanifest', '/icons/icon-192.png']

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(CACHE).then((cache) => cache.addAll(SHELL)),
  )
  // No skipWaiting() here: the page offers the update ("Reload") and
  // sends SKIP_WAITING, so a deploy never reloads a live terminal.
})

self.addEventListener('message', (event) => {
  if (event.data === 'SKIP_WAITING') self.skipWaiting()
})

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  )
})

self.addEventListener('fetch', (event) => {
  const { request } = event
  if (request.method !== 'GET') return

  const url = new URL(request.url)
  if (url.origin !== self.location.origin) return

  // Auth-bearing traffic and the MCP bridge: network only, no caching.
  if (url.pathname.startsWith('/api') || url.pathname.startsWith('/ws') || url.pathname.startsWith('/mcp')) {
    return
  }

  // Hashed Vite bundles and icons are immutable — cache-first.
  if (url.pathname.startsWith('/assets/') || url.pathname.startsWith('/icons/')) {
    event.respondWith(
      caches.match(request).then(
        (hit) =>
          hit ||
          fetch(request).then((resp) => {
            if (resp.ok) {
              const copy = resp.clone()
              caches.open(CACHE).then((cache) => cache.put(request, copy))
            }
            return resp
          }),
      ),
    )
    return
  }

  // Navigations: network-first, fall back to the cached shell so the
  // installed app still opens offline. Anything else (manifest, sw.js
  // itself, non-GET) passes straight through to the network.
  if (request.mode === 'navigate') {
    event.respondWith(
      fetch(request)
        .then((resp) => {
          if (resp.ok) {
            const copy = resp.clone()
            caches.open(CACHE).then((cache) => cache.put('/index.html', copy))
          }
          return resp
        })
        .catch(() => caches.match('/index.html')),
    )
    return
  }
})
