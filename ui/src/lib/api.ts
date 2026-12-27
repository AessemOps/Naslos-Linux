// Small typed fetch helper for UI code written against the shared API
// contract (docs/api.md). Existing pages keep their direct fetch calls; new
// components and stores use this so error handling is consistent.
//
//   const app = await api<App>('/api/apps/demo');
//   try { await api('/api/apps/demo', { method: 'DELETE' }); }
//   catch (e) { if (e instanceof ApiError) show(e.message); }

/** An HTTP failure. `status` is the response status; `message` is the API's
 * JSON `error`/`message` field when present, otherwise the response text or a
 * generic HTTP status line. */
export class ApiError extends Error {
  readonly status: number;
  /** Optional stable machine-readable error code (`body.code`), when present. */
  readonly code?: string;

  constructor(status: number, message: string, code?: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
  }
}

interface ErrorBody {
  message: string;
  code?: string;
}

async function errorBody(res: Response): Promise<ErrorBody> {
  const statusLine = `HTTP ${res.status}${res.statusText ? ` ${res.statusText}` : ''}`;
  // Authelia's forwardAuth challenge is HTML (an anchor to the portal), and the
  // session-expiry guard normally redirects on it before this runs. If a
  // rate-limited or raced challenge still reaches here, report the status only:
  // echoing the body would render the proxy's markup as a page error.
  if ((res.headers.get('content-type') ?? '').toLowerCase().includes('text/html')) {
    return { message: statusLine };
  }

  let text = '';
  try {
    text = await res.text();
  } catch {
    // Ignore: the status line is still useful.
  }
  const trimmed = text.trim();
  if (trimmed) {
    try {
      const body = JSON.parse(trimmed);
      const code = typeof body?.code === 'string' && body.code ? body.code : undefined;
      if (typeof body?.error === 'string' && body.error) {
        return { message: body.error, code };
      }
      if (typeof body?.message === 'string' && body.message) {
        return { message: body.message, code };
      }
    } catch {
      // Not JSON: fall through to the plain text.
    }
    return { message: trimmed };
  }
  return { message: statusLine };
}

/**
 * Fetch `path` and decode JSON. Throws `ApiError` for any non-2xx response.
 * A 204 (or an empty body) resolves to `undefined` cast to `T`.
 *
 * `init.signal` is passed through, so callers can cancel requests; aborting
 * rejects with the browser's `AbortError`, not an `ApiError`.
 */
export async function api<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  if (!headers.has('Accept')) headers.set('Accept', 'application/json');
  const res = await fetch(path, { ...init, headers });
  if (!res.ok) {
    const failure = await errorBody(res);
    throw new ApiError(res.status, failure.message, failure.code);
  }
  if (res.status === 204) return undefined as T;
  const text = await res.text();
  if (!text) return undefined as T;
  const contentType = res.headers.get('content-type') ?? '';
  if (contentType.includes('application/json')) {
    return JSON.parse(text) as T;
  }
  return text as unknown as T;
}
