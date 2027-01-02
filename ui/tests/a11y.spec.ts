import { test, expect } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';

// Axe scan of every route in both themes. The suite runs against the live
// node through the authenticated proxy (same storageState as the other
// specs). Any deliberate exception must be documented inline at the scan
// call site — none so far.

const ROUTES = [
  '/',
  '/pools',
  '/datasets',
  '/replication',
  '/disks',
  '/disks/health',
  '/shares',
  '/folders',
  '/files',
  '/search',
  '/users',
  '/groups',
  '/apps',
  '/backups',
  '/vms',
  '/terminal',
  '/domains',
  '/dns',
  '/remote-access',
  '/notifications',
  '/settings',
  '/settings/ai',
  '/settings/mcp',
  '/settings/network',
  '/settings/share-links',
  '/settings/ups',
  '/account',
  '/system'
];

const THEMES = ['dark', 'light'] as const;

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

// Routes whose first paint is a LoadingState; those must settle before the
// scan or axe would judge the skeleton page. Routes that render immediately
// (settings hub, terminal, the disk wizard) have no page-level loader.
const LOADED_ROUTES = new Set([
  '/',
  '/pools',
  '/datasets',
  '/replication',
  '/disks/health',
  '/shares',
  '/folders',
  '/files',
  '/search',
  '/users',
  '/groups',
  '/apps',
  '/backups',
  '/vms',
  '/domains',
  '/dns',
  '/remote-access',
  '/notifications',
  '/settings/ai',
  '/settings/mcp',
  '/settings/network',
  '/settings/ups',
  '/system'
]);

async function setTheme(page: import('@playwright/test').Page, theme: 'dark' | 'light') {
  await page.goto('/');
  await page.evaluate((t) => {
    try {
      localStorage.setItem('naslos:theme', t);
    } catch {
      // Storage unavailable: the pre-paint default (dark) applies.
    }
    document.documentElement.dataset.theme = t;
  }, theme);
}

async function scan(
  page: import('@playwright/test').Page,
  route: string,
  theme: (typeof THEMES)[number]
) {
  await page.goto(route);
  if (LOADED_ROUTES.has(route) || /^\/pools\/[^/]+$/.test(route)) {
    // 5s per route keeps the total settle budget inside the 300s test cap: a
    // stalled route fails fast with the route/theme in the message instead of
    // a generic suite timeout.
    await page
      .waitForSelector('[data-testid="page-loading"]', { state: 'detached', timeout: 5_000 })
      .catch(() => {
        // A route that failed to load is still worth scanning; its error
        // state is part of the UI contract (FR-MET-09).
      });
  }
  if (route === '/settings/share-links') {
    // The admin gate and the settings fetch must settle before the scan or axe
    // only sees the loading placeholder.
    await page
      .getByRole('button', { name: 'Save share link settings' })
      .or(page.getByRole('alert'))
      .first()
      .waitFor({ state: 'visible', timeout: 5_000 })
      .catch(() => {
        // A failed load still renders its error/login state; scan it as-is.
      });
  }

  const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
  const summary = results.violations
    .map((v) => `${v.id} (${v.nodes.length}): ${v.nodes.slice(0, 3).map((n) => n.target.join(' ')).join(' | ')}`)
    .join('\n');
  expect(summary, `axe violations on ${route} in ${theme} theme`).toBe('');
}

async function firstPoolRoute(page: import('@playwright/test').Page): Promise<string | null> {
  try {
    const res = await page.request.get('/api/volumes/zfs');
    if (!res.ok()) return null;
    const pools = (await res.json()) as { name?: string }[];
    const first = Array.isArray(pools) ? pools.find((p) => p?.name)?.name : undefined;
    return first ? `/pools/${encodeURIComponent(first)}` : null;
  } catch {
    return null;
  }
}

test('every route is axe-clean in the dark theme', async ({ page }) => {
  test.setTimeout(300_000);
  await setTheme(page, 'dark');
  const poolRoute = await firstPoolRoute(page);
  for (const route of poolRoute ? [...ROUTES, poolRoute] : ROUTES) {
    await scan(page, route, 'dark');
  }
});

test('every route is axe-clean in the light theme', async ({ page }) => {
  test.setTimeout(300_000);
  await setTheme(page, 'light');
  const poolRoute = await firstPoolRoute(page);
  for (const route of poolRoute ? [...ROUTES, poolRoute] : ROUTES) {
    await scan(page, route, 'light');
  }
});

// Modal-open states. These are route-mocked so the scan sees a deterministic
// dialog and the suite never depends on (or writes to) the node's catalog.
async function expectAxeClean(page: import('@playwright/test').Page, label: string) {
  const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
  const summary = results.violations
    .map((v) => `${v.id} (${v.nodes.length}): ${v.nodes.slice(0, 3).map((n) => n.target.join(' ')).join(' | ')}`)
    .join('\n');
  expect(summary, `axe violations in ${label}`).toBe('');
}

const mockCatalogApp = {
  name: 'demo',
  displayName: 'Demo App',
  description: 'A deterministic catalog fixture.',
  category: 'media',
  source: 'official',
  channel: 'Prod',
  channels: ['Prod'],
  version: '1.0.0',
  icon: 'D',
  iconUrl: '',
  chart: 'demo',
  chartPath: 'apps/demo',
  tags: [],
  schema: { properties: {}, required: [] },
  defaultValues: {},
  exposure: { subdomain: '', tls: true, auth: true, localOnly: false, internet: true },
  services: [{ name: 'demo', port: 80, scheme: 'http' }]
};

const mockInstalledApp = {
  name: 'demo',
  namespace: 'naslos-app-1',
  chart: 'demo',
  status: 'running',
  url: '',
  orphaned: false,
  description: 'A deterministic installed fixture.',
  chartVersion: '1.0.0',
  chartPath: 'apps/demo',
  source: 'official',
  channel: 'Prod',
  values: {},
  exposure: { subdomain: 'demo', tls: true, auth: true, localOnly: false, internet: true },
  displayName: 'Demo App',
  icon: 'D',
  iconUrl: '',
  installedVersion: '1.0.0',
  latestVersion: '1.0.0',
  latestSource: 'official',
  latestChannel: 'Prod',
  updateAvailable: false
};

async function mockAppApi(page: import('@playwright/test').Page, installed: boolean) {
  await page.route(/\/api\//, async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    if (path === '/api/catalog') return route.fulfill({ json: [mockCatalogApp] });
    if (path === '/api/catalog/demo') return route.fulfill({ json: mockCatalogApp });
    if (path === '/api/apps') return route.fulfill({ json: installed ? [mockInstalledApp] : [] });
    if (path === '/api/apps/updates') return route.fulfill({ json: { count: 0, apps: [] } });
    if (path === '/api/apps/usage') return route.fulfill({ json: { available: false, apps: [] } });
    if (path === '/api/apps/namespaces') {
      return route.fulfill({
        json: {
          baseline: { provisioned: 4, limit: 4, used: installed ? 1 : 0, available: 4 },
          privileged: { provisioned: 1, limit: 1, used: 0, available: 1 }
        }
      });
    }
    if (path === '/api/apps/demo/quota') return route.fulfill({ json: { available: false } });
    if (path === '/api/apps/demo/exposure') {
      return route.fulfill({
        json: {
          exposure: mockInstalledApp.exposure,
          baseDomain: 'example.test',
          selectableDomains: ['example.test'],
          ssoDomains: ['example.test']
        }
      });
    }
    if (path === '/api/apps/demo/services') {
      return route.fulfill({ json: [{ name: 'demo', port: 80, scheme: 'http' }] });
    }
    if (path === '/api/datasets/registry') return route.fulfill({ json: [] });
    if (path === '/api/volumes/zfs') return route.fulfill({ json: [{ name: 'tank' }] });
    if (path === '/api/domains') {
      return route.fulfill({
        json: {
          domains: [],
          baseDomain: 'example.test',
          certManager: true,
          selectableDomains: ['example.test'],
          ssoDomains: ['example.test']
        }
      });
    }
    return route.fulfill({ json: {} });
  });
}

test('the install wizard is axe-clean while open', async ({ page }) => {
  await setTheme(page, 'dark');
  await mockAppApi(page, false);
  await page.goto('/apps');
  await page.getByRole('button', { name: 'Catalog', exact: true }).click();
  await page.getByRole('button', { name: 'Install Demo App' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Demo App' })).toBeVisible();
  await expectAxeClean(page, 'install wizard (open)');
});

test('the app drawer and exposure modal are axe-clean while open', async ({ page }) => {
  await setTheme(page, 'dark');
  await mockAppApi(page, true);
  await page.goto('/apps');
  await expect(page.getByText('Loading installed apps...')).toBeHidden({ timeout: 10_000 });
  await page.getByRole('button', { name: 'Open Demo App details' }).click();
  await expect(page.getByRole('button', { name: 'Close details' })).toBeVisible();
  await expectAxeClean(page, 'app drawer (open)');

  await page.getByRole('button', { name: 'Exposure', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Exposure — demo' })).toBeVisible();
  await expectAxeClean(page, 'exposure modal (open)');
});

test('the VM wizard is axe-clean while open', async ({ page }) => {
  await setTheme(page, 'dark');
  await page.route(/\/api\//, async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/virt/capabilities') {
      return route.fulfill({
        json: { kvm: true, cpuModel: 'Test CPU', nested: false, secureBoot: true, nics: [] }
      });
    }
    if (path === '/api/virt/vms') return route.fulfill({ json: [] });
    if (path === '/api/volumes/zfs') return route.fulfill({ json: [{ name: 'tank' }] });
    if (path === '/api/virt/images') {
      return route.fulfill({ json: { images: [], importing: [], errors: {} } });
    }
    return route.fulfill({ json: {} });
  });
  await page.goto('/vms');
  await page.getByRole('button', { name: 'New VM' }).click();
  await expect(page.getByRole('heading', { name: 'New virtual machine' })).toBeVisible();
  await expectAxeClean(page, 'VM wizard (open)');
});

// The cloud page is mocked (no destination, schedule or job fixtures needed):
// the scan must not touch the live cloud subsystem, which may not exist on the
// deployed build yet.
async function mockCloudApi(page: import('@playwright/test').Page) {
  await page.route(/\/api\//, async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/cloud/destinations') return route.fulfill({ json: { destinations: [] } });
    if (path === '/api/cloud/schedules') return route.fulfill({ json: { schedules: [] } });
    if (path === '/api/cloud/jobs') return route.fulfill({ json: { jobs: [] } });
    if (path === '/api/datasets') {
      return route.fulfill({ json: [{ name: 'tank' }, { name: 'tank/media' }] });
    }
    if (path === '/api/auth/me') {
      return route.fulfill({ json: { username: 'admin', groups: 'naslos_admins' } });
    }
    if (path === '/api/system/updates') {
      return route.fulfill({ json: { available: null, stepping: { allowed: false } } });
    }
    if (path === '/api/apps/updates') return route.fulfill({ json: { count: 0, apps: [] } });
    return route.fulfill({ json: {} });
  });
}

test('the cloud backup page and destination modal are axe-clean', async ({ page }) => {
  await setTheme(page, 'dark');
  await mockCloudApi(page);
  await page.goto('/backups/cloud');
  await expect(page.getByRole('heading', { name: 'Cloud backup', exact: true })).toBeVisible();
  await expect(page.getByText('Loading cloud backup...')).toBeHidden({ timeout: 10_000 });
  await expectAxeClean(page, 'cloud backup page');

  await page.getByRole('button', { name: 'Add destination' }).click();
  await expect(
    page.getByRole('dialog').getByRole('heading', { name: 'Add cloud destination' })
  ).toBeVisible();
  await expectAxeClean(page, 'cloud destination modal (open)');
});

// The Easy/Advanced shell (FR-EASY-04). Both modes and themes are scanned with
// the shell endpoints mocked so the check does not depend on the node's setup
// state (a deployed node is normally `completed: true` and Advanced).
async function mockShellForA11y(
  page: import('@playwright/test').Page,
  mode: 'easy' | 'advanced',
  completed = true
) {
  await page.route(/\/api\//, async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/api/auth/me') {
      return route.fulfill({
        json: { username: 'admin', groups: 'naslos_admins', email: '', displayName: 'Admin' }
      });
    }
    if (path === '/api/setup/state') {
      return route.fulfill({
        json: {
          completed,
          completedAt: completed ? '2026-12-18T10:00:00Z' : null,
          steps: {},
          defaultMode: mode
        }
      });
    }
    if (path === '/api/account/preferences') {
      return route.fulfill({ json: { mode, defaultMode: mode, explicit: true } });
    }
    if (path === '/api/apps/updates') return route.fulfill({ json: { count: 0, apps: [] } });
    if (path === '/api/system/updates') {
      return route.fulfill({ json: { enabled: false, available: null, stepping: { allowed: false } } });
    }
    return route.fulfill({ json: {} });
  });
}

async function preferTheme(page: import('@playwright/test').Page, theme: 'dark' | 'light') {
  await page.addInitScript((value) => {
    try {
      localStorage.setItem('naslos:theme', value);
    } catch {
      // Storage unavailable: the pre-paint default applies.
    }
  }, theme);
}

test('the Easy and Advanced shell is axe-clean in both themes', async ({ page }) => {
  for (const theme of THEMES) {
    for (const mode of ['easy', 'advanced'] as const) {
      await preferTheme(page, theme);
      await mockShellForA11y(page, mode, true);
      await page.goto('/settings');
      await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();
      const group = page.getByRole('group', { name: 'Interface mode' });
      await expect(group).toBeVisible();
      const expected = mode === 'easy' ? 'Easy' : 'Advanced';
      await expect(group.getByRole('button', { name: expected, exact: true })).toHaveAttribute(
        'aria-pressed',
        'true'
      );
      await expectAxeClean(page, `shell (${mode}, ${theme} theme)`);
      await page.unrouteAll();
    }
  }
});

test('the first-time setup page is axe-clean in both themes', async ({ page }) => {
  for (const theme of THEMES) {
    await preferTheme(page, theme);
    await mockShellForA11y(page, 'easy', false);
    await page.goto('/');
    await page.waitForURL((url) => url.pathname === '/setup');
    await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toBeVisible();
    await expectAxeClean(page, `setup page (${theme} theme)`);
    await page.unrouteAll();
  }
});
