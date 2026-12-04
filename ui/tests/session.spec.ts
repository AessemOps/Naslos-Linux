import { test, expect, type Page } from '@playwright/test';

// Fully mocked session-expiry spec. The `mocked` project in playwright.config.ts
// selects it; the live chromium project ignores it. Every /api/ path is answered
// here, and the Authelia portal is stubbed, so `npm run test:mocked` exercises
// the guard against a local `vite preview` without a node or a real session.
//
// Run: npm run test:mocked

test.use({ storageState: { cookies: [], origins: [] }, serviceWorkers: 'block' });

// A bare `playwright test` also selects this project, but the live suite has no
// preview server on :4173 and may point PLAYWRIGHT_BASE_URL at the node. Skip
// there, like the other mocked specs.
test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'session-expiry mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

function originOf(baseURL: string | undefined): string {
  if (!baseURL) throw new Error('the mocked project needs a baseURL');
  return new URL(baseURL).origin;
}

const PORTAL_BODY =
  '<!doctype html><html><head><title>Authelia</title></head>' +
  '<body><h1>Sign in</h1></body></html>';

async function stubPortal(page: Page): Promise<void> {
  const fulfill = (route: import('@playwright/test').Route) =>
    route.fulfill({ status: 200, contentType: 'text/html; charset=utf-8', body: PORTAL_BODY });
  await page.route('**/authelia', fulfill);
  await page.route('**/authelia/**', fulfill);
}

test('an HTML 401 challenge redirects to the portal with the current page as rd', async ({
  page,
  baseURL
}) => {
  const origin = originOf(baseURL);
  const rd = origin + '/';
  await stubPortal(page);
  // Authelia's XHR answer: HTML with a portal link and a Location header. The
  // body must never reach the page as an error.
  await page.route('**/api/**', (route) =>
    route.fulfill({
      status: 401,
      headers: {
        'content-type': 'text/html; charset=utf-8',
        location: `${origin}/authelia/?rd=${encodeURIComponent(rd)}`
      },
      body: `<a href="${origin}/authelia/?rd=${encodeURIComponent(rd)}">401 Unauthorized</a>`
    })
  );

  await page.goto('/', { waitUntil: 'commit' });
  await page.waitForURL(/\/authelia\/\?rd=/, { timeout: 15_000 });

  const landed = new URL(page.url());
  expect(landed.pathname).toBe('/authelia/');
  expect(landed.searchParams.get('rd')).toBe(rd);
  await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
  await expect(page.getByText(/Dashboard refresh failed/)).toHaveCount(0);
});

test('a 302 followed to the portal is detected from the final response', async ({
  page,
  baseURL
}) => {
  const origin = originOf(baseURL);
  const rd = origin + '/';
  await stubPortal(page);
  // Every other API path answers so the page can mount; the dashboard alone
  // redirects to the portal, which the fetch follows before the guard inspects
  // the final `redirected` response.
  await page.route('**/api/**', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: '{}' })
  );
  await page.route('**/api/dashboard', (route) =>
    route.fulfill({
      status: 302,
      headers: { location: `${origin}/authelia/?rd=${encodeURIComponent(rd)}` }
    })
  );

  await page.goto('/', { waitUntil: 'commit' });
  await page.waitForURL(/\/authelia\/\?rd=/, { timeout: 15_000 });

  const landed = new URL(page.url());
  expect(landed.pathname).toBe('/authelia/');
  expect(landed.searchParams.get('rd')).toBe(rd);
  await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
});

test('a genuine JSON API 401 stays on the page and renders the API error', async ({
  page,
  baseURL
}) => {
  const origin = originOf(baseURL);
  await stubPortal(page);
  await page.route('**/api/**', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: '{}' })
  );
  await page.route('**/api/dashboard', (route) =>
    route.fulfill({
      status: 401,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'permission denied' })
    })
  );

  await page.goto('/');
  await expect(page.getByText(/Failed to load dashboard data: permission denied/)).toBeVisible();
  expect(new URL(page.url()).pathname).toBe('/');
  expect(new URL(page.url()).origin).toBe(origin);
});
