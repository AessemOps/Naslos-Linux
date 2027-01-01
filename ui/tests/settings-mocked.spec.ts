import { test, expect, type Page, type Route } from '@playwright/test';

// Fully mocked settings components: UPS load failure/hidden defaults and the
// domain form's provider-load error with Retry. Runs against `vite preview`.

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'settings mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

async function mockShell(page: Page, handler: (route: Route, path: string, method: string) => boolean) {
  await page.route('**/api/**', (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const method = request.method();
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });
    if (handler(route, path, method)) return;
    if (path === '/api/auth/me') {
      return json({ username: 'admin', groups: 'naslos_admins', email: '', displayName: 'Admin' });
    }
    if (path === '/api/setup/state') {
      return json({
        completed: true,
        completedAt: '2026-12-18T10:00:00Z',
        steps: {},
        defaultMode: 'advanced'
      });
    }
    if (path === '/api/account/preferences') {
      return json({ mode: 'advanced', defaultMode: 'advanced', explicit: true });
    }
    if (path === '/api/apps/updates') return json({ count: 0, apps: [] });
    if (path === '/api/system/updates') {
      return json({ enabled: false, available: null, stepping: { allowed: false } });
    }
    return json({});
  });
}

const upsSettings = {
  enabled: false,
  host: '',
  port: 3493,
  upsName: '',
  credentialsSet: false,
  shutdownTrigger: 'batteryPercent',
  batteryPercent: 20,
  onBatterySeconds: 300,
  gracefulVmTimeoutSeconds: 120,
  status: {
    connected: false,
    status: '',
    batteryPercent: null,
    runtimeSeconds: null,
    onBattery: false,
    lowBattery: false,
    phase: 'disabled',
    shuttingDown: false,
    lastError: '',
    updatedAt: 0
  }
};

test('UPS settings fail closed until loaded and Retry restores the form', async ({ page }) => {
  let failures = 1;
  const puts: any[] = [];
  await mockShell(page, (route, path, method) => {
    if (path !== '/api/system/settings') return false;
    if (method === 'GET') {
      if (failures > 0) {
        failures -= 1;
        route.fulfill({ status: 503, json: { error: 'settings unavailable' } });
        return true;
      }
      route.fulfill({ json: { ups: upsSettings } });
      return true;
    }
    if (method === 'PUT') {
      puts.push(route.request().postDataJSON());
      route.fulfill({ json: { ups: upsSettings } });
      return true;
    }
    return false;
  });

  await page.goto('/settings/ups');
  await expect(page.getByRole('alert')).toContainText('settings unavailable');
  await expect(page.getByRole('button', { name: 'Retry' })).toBeVisible();
  await expect(page.getByLabel('UPS server host')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Test connection' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Save', exact: true })).toHaveCount(0);

  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(page.getByLabel('UPS server host')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Test connection' })).toBeDisabled();
  await page.getByLabel('UPS server host').fill('ups.lan');
  await page.getByLabel('UPS name').fill('nas');
  await expect(page.getByRole('button', { name: 'Test connection' })).toBeEnabled();
  expect(puts).toHaveLength(0);
});

test('domain form surfaces a provider load error with Retry', async ({ page }) => {
  let failures = 1;
  await mockShell(page, (route, path, method) => {
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });
    if (path === '/api/domains' && method === 'GET') {
      json({
        domains: [],
        baseDomain: 'example.test',
        certManager: true,
        selectableDomains: ['example.test'],
        ssoDomains: ['example.test']
      });
      return true;
    }
    if (path === '/api/ddns' && method === 'GET') {
      json({ entries: [], enabled: false, intervalSeconds: 300 });
      return true;
    }
    if (path === '/api/providers' && method === 'GET') {
      if (failures > 0) {
        failures -= 1;
        json({ error: 'providers unavailable' }, 503);
        return true;
      }
      json({
        providers: [
          { name: 'cloudflare', displayName: 'Cloudflare', certManager: true, fields: [] },
          { name: 'rfc2136', displayName: 'RFC2136', certManager: true, fields: [] }
        ]
      });
      return true;
    }
    return false;
  });

  await page.goto('/domains');
  await expect(page.getByText('Loading domains...')).toBeHidden();
  await page.getByRole('button', { name: '+ Add Domain' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Add Domain' })).toBeVisible();
  await expect(dialog.getByRole('alert')).toContainText('DNS providers could not be loaded');
  await expect(dialog.locator('#domain-provider option')).toHaveCount(3);

  await dialog.getByRole('button', { name: 'Retry', exact: true }).click();
  await expect(dialog.getByRole('alert')).toHaveCount(0);
  await expect(dialog.locator('#domain-provider option')).toHaveCount(2);
  await expect(dialog.locator('#domain-provider option').first()).toHaveText('Cloudflare');
});
