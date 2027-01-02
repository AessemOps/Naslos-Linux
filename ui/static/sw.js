/*
 * Naslos service worker: installable shell with an offline navigation fallback.
 *
 * An authenticated appliance must never serve API, auth or proxy responses
 * from a cache, so those paths (and every non-GET or cross-origin request) are
 * passed straight to the network. Only same-origin static shell assets are
 * cached. Navigations are network-first and only fall back to the static
 * offline page when the network fails; the SPA shell (index.html) is never
 * cached because it is no-cache and its hashed assets change on upgrade.
 *
 * Content-hashed /_app/immutable/ assets are cache-first (a name never changes
 * content). The manifest, icons and logo are network-first with a cached
 * fallback, so the nginx no-cache revalidation reaches installed clients.
 *
 * Bump CACHE_NAME when the precached files below change so activate() can
 * discard the previous generation.
 */
const CACHE_NAME = 'naslos-pwa-v1';
const CACHE_PREFIX = 'naslos-pwa-';
const OFFLINE_URL = '/offline.html';

const PRECACHE_URLS = [
  OFFLINE_URL,
  '/manifest.webmanifest',
  '/icons/icon-192.png',
  '/icons/icon-512.png',
  '/icons/icon-maskable-512.png',
  '/apple-touch-icon.png',
  '/logo.png',
  '/favicon.png'
];

function isCacheable(response) {
  if (!response.ok || response.redirected || response.type !== 'basic') return false;
  // The SPA fallback is HTML served at a missing asset path, so it must never
  // be stored as a shell asset. The offline page is intentionally HTML and is
  // handled separately.
  const type = response.headers.get('content-type') || '';
  return !type.includes('text/html');
}

async function precache(cache, url) {
  try {
    // A redirect means the request left the static shell (for example an
    // Authelia login page). The offline page is HTML by design, so it is the
    // one precached URL that may carry text/html.
    const response = await fetch(new Request(url, { cache: 'reload', redirect: 'error' }));
    if (url === OFFLINE_URL) {
      if (!response.ok || response.redirected || response.type !== 'basic') return;
    } else if (!isCacheable(response)) {
      return;
    }
    await cache.put(url, response);
  } catch {
    // One unavailable asset must not fail the install (and keep the worker
    // from activating); the rest of the shell is still useful offline.
  }
}

self.addEventListener('install', (event) => {
  event.waitUntil(
    (async () => {
      const cache = await caches.open(CACHE_NAME);
      await Promise.all(PRECACHE_URLS.map((url) => precache(cache, url)));
      await self.skipWaiting();
    })()
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    (async () => {
      const keys = await caches.keys();
      await Promise.all(
        keys
          .filter((key) => key.startsWith(CACHE_PREFIX) && key !== CACHE_NAME)
          .map((key) => caches.delete(key))
      );
      await self.clients.claim();
    })()
  );
});

// Authenticated or proxy-owned prefixes. A cached response here could show
// another user's data, hide an expired Authelia session, or keep a stale app
// behind the proxy's back, so they are never intercepted.
function isGatedPath(pathname) {
  return (
    pathname === '/api' ||
    pathname.startsWith('/api/') ||
    pathname === '/authelia' ||
    pathname.startsWith('/authelia/') ||
    pathname === '/traefik' ||
    pathname.startsWith('/traefik/') ||
    pathname === '/mcp' ||
    pathname.startsWith('/mcp/') ||
    pathname === '/s' ||
    pathname.startsWith('/s/')
  );
}

// Content-hashed assets: a name never changes content, so a cached response is
// correct forever. @fontsource emits its woff2 files under
// /_app/immutable/assets/.
function isImmutableAsset(request, url) {
  if (url.origin !== self.location.origin) return false;
  return url.pathname.startsWith('/_app/immutable/') || request.destination === 'font';
}

// Small mutable shell files: nginx marks them no-cache, so revalidate online
// and fall back to the cached copy only when the network fails.
function isMutableShellAsset(url) {
  if (url.origin !== self.location.origin) return false;
  return (
    url.pathname.startsWith('/icons/') ||
    url.pathname === '/manifest.webmanifest' ||
    url.pathname === '/apple-touch-icon.png' ||
    url.pathname === '/logo.png' ||
    url.pathname === '/favicon.png'
  );
}

async function networkFirstNavigation(request) {
  try {
    // Never write a navigation response to a cache: the shell is no-cache and
    // authenticated redirects must not be replayed offline.
    return await fetch(request);
  } catch {
    const cache = await caches.open(CACHE_NAME);
    const offline = await cache.match(OFFLINE_URL);
    if (offline) return offline;
    return new Response('Offline', {
      status: 503,
      headers: { 'Content-Type': 'text/plain; charset=utf-8' }
    });
  }
}

async function cacheFirst(request) {
  const cache = await caches.open(CACHE_NAME);
  const cached = await cache.match(request);
  if (cached) return cached;

  const response = await fetch(request);
  // Only store complete same-origin responses; an opaque, redirected or error
  // response, or the SPA fallback HTML, would poison the shell.
  if (isCacheable(response)) {
    cache.put(request, response.clone()).catch(() => {});
  }
  return response;
}

async function networkFirstAsset(request) {
  const cache = await caches.open(CACHE_NAME);
  try {
    const response = await fetch(request);
    if (isCacheable(response)) {
      cache.put(request, response.clone()).catch(() => {});
    }
    return response;
  } catch (error) {
    const cached = await cache.match(request);
    if (cached) return cached;
    throw error;
  }
}

self.addEventListener('fetch', (event) => {
  const { request } = event;
  if (request.method !== 'GET') return;

  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  if (isGatedPath(url.pathname)) return;

  if (request.mode === 'navigate') {
    event.respondWith(networkFirstNavigation(request));
    return;
  }

  if (isImmutableAsset(request, url)) {
    event.respondWith(cacheFirst(request));
    return;
  }

  if (isMutableShellAsset(url)) {
    event.respondWith(networkFirstAsset(request));
  }
});
