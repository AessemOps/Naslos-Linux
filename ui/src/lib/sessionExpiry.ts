// Session-expiry guard.
//
// The Authelia session behind the UI expires silently: the next `/api/*`
// request is answered by the forwardAuth middleware with a challenge instead of
// by the API. An XHR gets `401` + `content-type: text/html` + a `Location` to
// the portal (a plain browser navigation gets a `302`), and the body is an
// `<a href="…/authelia/?rd=…">401 Unauthorized</a>`. With ~90 raw `fetch` call
// sites in the UI there is no shared error path to fix one by one, so the guard
// wraps the global `fetch` once and turns any such challenge into a portal
// navigation before a component can paint the HTML as a page error.
//
// Genuine API failures are untouched: the API's own unauthenticated response is
// plain text `Unauthorized` (`rust/api/src/auth.rs`) and authorization failures
// are `403`, so only an HTML 401 or a redirect that lands on `/authelia` is a
// proxy challenge. A 403 must stay an error — redirecting an authenticated user
// who simply lacks a group would loop through the portal.

const GUARD_MARKER = Symbol.for('naslos.sessionExpiryGuard');
// A timestamp, not a boolean: it survives the portal navigation in the same tab
// (sessionStorage is per-tab) and lets a replayed/parallel challenge after the
// redirect be suppressed without blocking the next real expiry minutes later.
const REDIRECT_AT_KEY = 'naslos:portal-redirect-at';
const REDIRECT_COOLDOWN_MS = 5000;
// In-memory redirect guard. It must not wedge forever if a navigation is
// cancelled or the page is restored from the back/forward cache: a timestamp
// bounds it and `pageshow` clears it.
const REDIRECT_LOCK_MS = 15_000;
const PORTAL_PATH = '/authelia/';

type GuardGlobal = typeof globalThis & { [key: symbol]: unknown };

/** The portal path, with or without its trailing slash. */
function isPortalPath(pathname: string): boolean {
  return pathname === '/authelia' || pathname.startsWith(PORTAL_PATH);
}

/** True for a same-origin request whose path is `/api` or below it. */
export function isApiRequest(
  input: RequestInfo | URL,
  origin: string = window.location.origin
): boolean {
  let url: URL;
  try {
    url = new URL(input instanceof Request ? input.url : String(input), origin);
  } catch {
    return false;
  }
  if (url.origin !== origin) return false;
  return url.pathname === '/api' || url.pathname.startsWith('/api/');
}

/**
 * True when `res` is Authelia's forwardAuth challenge rather than an API
 * response: either the HTML 401 it returns to XHR, or a followed redirect that
 * ended on the portal (the path a `302` answer takes).
 */
export function isAutheliaChallenge(
  res: Response,
  origin: string = window.location.origin
): boolean {
  if (res.status === 401) {
    const contentType = (res.headers.get('content-type') ?? '').toLowerCase();
    if (contentType.includes('text/html')) return true;
    const location = res.headers.get('location');
    if (location) {
      try {
        const target = new URL(location, origin);
        if (target.origin === origin && isPortalPath(target.pathname)) return true;
      } catch {
        // Ignore a malformed Location: the status alone is still handled below.
      }
    }
  }
  if (res.redirected) {
    try {
      const final = new URL(res.url);
      if (final.origin === origin && isPortalPath(final.pathname)) return true;
    } catch {
      // Ignore: an unparseable URL cannot be proven to be the portal.
    }
  }
  return false;
}

let redirectingAt = 0;

function redirectInFlight(): boolean {
  return redirectingAt > 0 && Date.now() - redirectingAt < REDIRECT_LOCK_MS;
}

function alreadyOnPortal(): boolean {
  return isPortalPath(window.location.pathname);
}

function inCooldown(): boolean {
  try {
    const last = Number(sessionStorage.getItem(REDIRECT_AT_KEY));
    return Number.isFinite(last) && last > 0 && Date.now() - last < REDIRECT_COOLDOWN_MS;
  } catch {
    // Storage can be unavailable (privacy mode, disabled cookies); without it
    // the in-memory flag still prevents a same-document loop.
    return false;
  }
}

function noteRedirect(): void {
  try {
    sessionStorage.setItem(REDIRECT_AT_KEY, String(Date.now()));
  } catch {
    // Best effort: see inCooldown().
  }
}

/**
 * Send the browser to the portal with the current page as the return URL.
 * Returns true when a navigation is under way (started here or by a parallel
 * request), false when the redirect is suppressed because the tab is already on
 * the portal or a redirect happened within the cooldown window.
 */
function redirectToPortal(): boolean {
  if (redirectInFlight()) return true;
  if (alreadyOnPortal() || inCooldown()) return false;

  redirectingAt = Date.now();
  noteRedirect();
  // `replace`, not `assign`: the expired page must not stay in history, or a
  // Back-button press would immediately replay the challenge.
  window.location.replace(PORTAL_PATH + '?rd=' + encodeURIComponent(window.location.href));
  return true;
}

/**
 * Wrap the global `fetch` once so an Authelia challenge on a same-origin
 * `/api/*` request navigates to the portal.
 *
 * A challenge resolves the caller's promise with a never-settling promise:
 * the document is already navigating, and letting the request reject would
 * paint an error or flash "refresh failed" before the portal loads. The
 * dashboard's `inFlight` flag staying set is intentional for the same reason
 * (see `Dashboard.svelte`).
 */
export function installSessionExpiryGuard(): void {
  if (typeof window === 'undefined') return;

  const scope = globalThis as GuardGlobal;
  // SvelteKit HMR can re-run the module; a second wrap would nest guards and
  // make each request pay for the chain.
  if (scope[GUARD_MARKER]) return;
  scope[GUARD_MARKER] = true;

  // A bfcache restore keeps module state alive; clear the in-memory redirect
  // lock so a later expiry in the restored tab can redirect again.
  window.addEventListener('pageshow', () => {
    redirectingAt = 0;
  });

  const original = globalThis.fetch.bind(globalThis);

  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const res = await original(input, init);
    if (!isApiRequest(input) || !isAutheliaChallenge(res)) return res;
    return redirectToPortal() ? new Promise<Response>(() => {}) : res;
  }) as typeof fetch;
}
