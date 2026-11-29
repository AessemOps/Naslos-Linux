import { test, expect } from '@playwright/test';

// The mocked project also selects this file so `npm run test:mocked` can check
// the build locally. Skip there only when the preview server is not running;
// the live chromium project always runs the checks.
test.beforeAll(async ({ baseURL, request }, testInfo) => {
  if (testInfo.project.name !== 'mocked') return;
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'the PWA checks in the mocked project require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

test('serves a valid installable web app manifest', async ({ request }) => {
  const response = await request.get('/manifest.webmanifest');
  expect(response.ok()).toBeTruthy();
  expect(response.headers()['content-type']).toContain('application/manifest+json');

  const manifest = await response.json();
  expect(manifest).toMatchObject({
    name: 'Naslos',
    short_name: 'Naslos',
    id: '/',
    start_url: '/',
    scope: '/',
    display: 'standalone',
    orientation: 'any',
    theme_color: '#0b1120',
    background_color: '#0b1120'
  });
  expect(typeof manifest.description).toBe('string');
  expect(manifest.description.length).toBeGreaterThan(0);

  const icons: Array<{ src: string; sizes: string; type: string; purpose?: string }> =
    manifest.icons ?? [];
  expect(icons.some((icon) => icon.sizes === '192x192')).toBeTruthy();
  expect(icons.some((icon) => icon.sizes === '512x512')).toBeTruthy();
  expect(
    icons.some((icon) => icon.sizes === '512x512' && icon.purpose === 'maskable')
  ).toBeTruthy();

  for (const icon of icons) {
    expect(icon.type).toBe('image/png');
    expect(icon.src.startsWith('/icons/')).toBeTruthy();
    const iconResponse = await request.get(icon.src);
    expect(iconResponse.ok(), icon.src).toBeTruthy();
    expect(iconResponse.headers()['content-type']).toContain('image/png');
  }
});

test('serves the service worker as JavaScript that guards authenticated paths', async ({
  request
}) => {
  const response = await request.get('/sw.js');
  expect(response.ok()).toBeTruthy();
  expect(response.headers()['content-type']).toMatch(/javascript/);

  // Minimal source checks: the worker must carry its lifecycle and the carve-outs
  // that keep authenticated or proxied paths away from the cache.
  const body = await response.text();
  for (const fragment of [
    'skipWaiting',
    'clients.claim',
    'offline.html',
    '/api/',
    '/authelia/',
    '/traefik/',
    '/mcp',
    "request.method !== 'GET'"
  ]) {
    expect(body, `sw.js should mention ${fragment}`).toContain(fragment);
  }

  const offline = await request.get('/offline.html');
  expect(offline.ok()).toBeTruthy();
  expect(offline.headers()['content-type']).toContain('text/html');
});

test('declares the manifest and Apple install metadata', async ({ page }) => {
  await page.goto('/');

  await expect(page.locator('link[rel="manifest"]')).toHaveAttribute(
    'href',
    '/manifest.webmanifest'
  );
  await expect(page.locator('meta[name="theme-color"]')).toHaveAttribute(
    'content',
    '#0b1120'
  );
  await expect(page.locator('meta[name="apple-mobile-web-app-capable"]')).toHaveAttribute(
    'content',
    'yes'
  );
  await expect(page.locator('meta[name="apple-mobile-web-app-title"]')).toHaveAttribute(
    'content',
    'Naslos'
  );
  // SvelteKit resolves icon links to absolute URLs at hydration, so accept
  // either form while still pinning the file name.
  await expect(page.locator('link[rel="apple-touch-icon"]')).toHaveAttribute(
    'href',
    /\/apple-touch-icon\.png$/
  );

  const appleIcon = await page.request.get('/apple-touch-icon.png');
  expect(appleIcon.ok()).toBeTruthy();
  expect(appleIcon.headers()['content-type']).toContain('image/png');
});

test('falls back to the cached offline page when a navigation fails', async ({
  page,
  context
}) => {
  await page.goto('/');

  // Wait until the worker is active and controlling this page; only then does
  // the navigation fetch handler run.
  await page.waitForFunction(
    async () => {
      if (!('serviceWorker' in navigator)) return false;
      const registration = await navigator.serviceWorker.ready;
      return Boolean(registration.active) && Boolean(navigator.serviceWorker.controller);
    },
    undefined,
    { timeout: 15_000 }
  );

  await context.setOffline(true);
  try {
    // A non-gated path: the SW tries the network, fails, and must return the
    // precached offline page rather than a bare 503 or the browser error page.
    await page.goto('/pwa-offline-check', { waitUntil: 'domcontentloaded' });
    await expect(page.getByRole('heading', { name: 'You are offline' })).toBeVisible();
  } finally {
    await context.setOffline(false);
  }
});

test('the sidebar install affordance follows the install lifecycle', async ({ page }) => {
  await page.goto('/');
  const button = page.getByRole('button', { name: 'Install app' });

  // The browser owns beforeinstallprompt; dispatch a synthetic one so the
  // component's wiring is exercised without depending on install heuristics.
  // Retry because hydration attaches the listener after the load event.
  await expect(async () => {
    await page.evaluate(() => {
      (window as unknown as { __promptCalled?: boolean }).__promptCalled = false;
      const event = new Event('beforeinstallprompt', { cancelable: true });
      Object.assign(event, {
        prompt: async () => {
          (window as unknown as { __promptCalled?: boolean }).__promptCalled = true;
        },
        userChoice: Promise.resolve({ outcome: 'accepted', platform: 'web' })
      });
      window.dispatchEvent(event);
    });
    await expect(button).toBeVisible({ timeout: 500 });
  }).toPass({ timeout: 10_000 });
  await button.click();
  await expect
    .poll(() =>
      page.evaluate(() => (window as unknown as { __promptCalled?: boolean }).__promptCalled)
    )
    .toBe(true);
  // A prompt can only be used once, so the row hides after the click.
  await expect(button).toHaveCount(0);

  // An appinstalled event also removes an affordance that is still shown.
  await page.evaluate(() => {
    const event = new Event('beforeinstallprompt', { cancelable: true });
    Object.assign(event, {
      prompt: async () => {},
      userChoice: Promise.resolve({ outcome: 'dismissed', platform: 'web' })
    });
    window.dispatchEvent(event);
  });
  await expect(button).toBeVisible();
  await page.evaluate(() => window.dispatchEvent(new Event('appinstalled')));
  await expect(button).toHaveCount(0);
});
