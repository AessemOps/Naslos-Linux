import { test, expect, type Page, type Route } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';

// Fully mocked Easy Apps (FR-EASY-21/22). Every API response is answered by
// page.route, so this spec runs against the local `vite preview` build with no
// live node and no Authelia session.
// Run: npm run test:mocked

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'Easy Apps mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function catalogEntry(name: string, displayName: string, extra: Record<string, any> = {}) {
  return {
    name,
    displayName,
    description: `${displayName} for your household.`,
    category: 'media',
    source: 'official',
    channel: 'Prod',
    channels: ['Prod'],
    version: '1.0.0',
    icon: displayName.charAt(0).toUpperCase(),
    iconUrl: '',
    chart: name,
    chartPath: `apps/${name}`,
    tags: [],
    ...extra
  };
}

function catalogDetail(name: string, displayName: string, extra: Record<string, any> = {}) {
  return {
    ...catalogEntry(name, displayName, extra),
    schema: {
      type: 'object',
      properties: { timezone: { type: 'string', default: 'UTC' } },
      required: []
    },
    defaultValues: { timezone: 'UTC', mediaPath: '/media' },
    services: [{ name: 'main', port: 8096, scheme: 'http' }],
    exposure: {
      subdomain: name,
      tls: true,
      auth: true,
      localOnly: false,
      internet: true
    },
    privileged: false,
    ...extra
  };
}

const datasets = [
  { name: 'tank/media', mountpoint: '/var/mnt/tank/media', mounted: true },
  { name: 'tank/private', mountpoint: '/var/mnt/tank/private', mounted: true },
  { name: 'tank/shared', mountpoint: '/var/mnt/tank/shared', mounted: true },
  { name: 'tank/nfs-only', mountpoint: '/var/mnt/tank/nfs-only', mounted: true }
];

const shares = [
  { name: 'media', path: '/var/mnt/tank/media', protocol: 'smb', enabled: true },
  { name: 'shared-docs', path: '/var/mnt/tank/shared//', protocol: 'smb', enabled: true },
  { name: 'nfs-share', path: '/var/mnt/tank/nfs-only', protocol: 'nfs', enabled: true },
  { name: 'media-kids', path: '/var/mnt/tank/media/kids', protocol: 'smb', enabled: true }
];

const domains = {
  baseDomain: 'example.test',
  domains: [{ baseDomain: 'example.test' }],
  selectableDomains: ['example.test'],
  ssoDomains: ['example.test']
};

interface AppMockOptions {
  mode?: 'easy' | 'advanced';
  groups?: string;
  catalog?: any[];
  details?: Record<string, any>;
  datasets?: any[];
  shares?: any[];
  domains?: any;
  failures?: Record<string, number>;
  installResponse?: { status: number; body: any };
  hold?: { paths: string[]; promise: Promise<void> };
}

async function mockEasyApps(page: Page, options: AppMockOptions = {}) {
  const mode = options.mode ?? 'easy';
  const groups = options.groups ?? 'naslos_admins';
  const catalog = options.catalog ?? [
    catalogEntry('zebra', 'Zebra'),
    catalogEntry('jellyfin', 'Jellyfin'),
    catalogEntry('immich', 'Immich')
  ];
  const failures = options.failures ?? {};
  const installPosts: any[] = [];
  const jobPolls: string[] = [];

  function detailsFor(name: string) {
    if (options.details?.[name]) return options.details[name];
    const entry = catalog.find((item) => item.name === name);
    return catalogDetail(name, entry?.displayName ?? name, entry ?? {});
  }

  await page.route('**/api/**', async (route: Route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    if (options.hold?.paths.includes(path)) await options.hold.promise;
    if (failures[path]) {
      return route.fulfill({
        status: failures[path],
        contentType: 'application/json',
        body: JSON.stringify({ error: `failed ${path}` })
      });
    }
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });

    if (path === '/api/auth/me') {
      return json({
        username: groups.includes('naslos_admins') ? 'admin' : 'member',
        groups,
        email: '',
        displayName: 'Test User'
      });
    }
    if (path === '/api/setup/state') {
      return json({
        completed: true,
        completedAt: '2026-12-18T10:00:00Z',
        steps: {},
        defaultMode: mode
      });
    }
    if (path === '/api/account/preferences') {
      return json({ mode, defaultMode: mode, explicit: true });
    }
    if (path === '/api/catalog' && request.method() === 'GET') return json(catalog);
    if (path.startsWith('/api/catalog/')) {
      const name = decodeURIComponent(path.slice('/api/catalog/'.length));
      return json(detailsFor(name));
    }
    if (path === '/api/datasets') return json(options.datasets ?? datasets);
    if (path === '/api/shares') return json(options.shares ?? shares);
    if (path === '/api/domains') return json(options.domains ?? domains);
    if (path === '/api/apps' && request.method() === 'POST') {
      const body =
        request.postDataJSON() ?? JSON.parse(request.postData() ?? '{}');
      installPosts.push(body);
      if (options.installResponse) {
        return json(options.installResponse.body, options.installResponse.status);
      }
      return json({ jobId: 'job-1', state: 'running' }, 202);
    }
    if (path === '/api/apps/jobs/job-1') {
      jobPolls.push(path);
      return json({
        id: 'job-1',
        kind: 'install',
        app: 'jellyfin',
        state: 'succeeded',
        stage: 'done',
        startedAt: '2026-12-18T10:00:00Z',
        finishedAt: '2026-12-18T10:01:00Z'
      });
    }
    if (path === '/api/apps/jobs') return json({ jobs: [] });
    if (path === '/api/apps/updates') return json({ count: 0, apps: [] });
    if (path === '/api/apps/usage') {
      return json({ available: false, sampledAt: '', error: '', apps: [] });
    }
    if (path === '/api/apps/namespaces') {
      return json({
        baseline: { provisioned: 4, limit: 4, used: 0, available: 4 },
        privileged: { provisioned: 1, limit: 1, used: 0, available: 1 }
      });
    }
    if (path === '/api/apps') return json([]);
    if (path === '/api/system/updates') {
      return json({
        enabled: false,
        available: null,
        stepping: { allowed: false },
        current: '0.7.89'
      });
    }
    if (path === '/api/sources') return json([]);
    return json({});
  });

  return { failures, installPosts, jobPolls };
}

function dialog(page: Page) {
  return page.getByRole('dialog');
}

async function openInstall(page: Page, displayName: string) {
  await page.getByRole('button', { name: `Install ${displayName}` }).click();
  await expect(dialog(page)).toBeVisible();
}

async function waitForDialogReady(page: Page) {
  const scoped = dialog(page);
  await expect(scoped.getByRole('heading', { name: /^Install / })).toBeVisible();
  await expect(scoped.getByText('Loading folders…')).toHaveCount(0, { timeout: 5_000 });
  await expect(scoped.getByText('Checking your domain…')).toHaveCount(0, { timeout: 5_000 });
  await expect(scoped.getByRole('group', { name: /Who can use this app/ })).toBeVisible();
}

test('Easy Apps shows a curated catalog grid and Advanced mode keeps the current apps page', async ({
  page
}) => {
  await mockEasyApps(page);
  await page.goto('/apps');
  await expect(page.getByRole('heading', { name: 'Apps', exact: true })).toBeVisible();
  await expect(page.getByTestId('easy-app-card')).toHaveCount(3);
  // Curated household apps lead the grid; other catalog entries follow.
  const names = await page.getByTestId('easy-app-card').locator('h2').allTextContents();
  expect(names).toEqual(['Jellyfin', 'Immich', 'Zebra']);
  await expect(page.getByRole('button', { name: 'Catalog', exact: true })).toHaveCount(0);

  await page.unrouteAll();
  await mockEasyApps(page, { mode: 'advanced' });
  await page.goto('/apps');
  await expect(page.getByRole('heading', { name: 'Apps', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Installed', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Catalog', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Sources', exact: true })).toBeVisible();
  await expect(page.getByTestId('easy-apps-grid')).toHaveCount(0);
});

test('Easy Apps shows loading, error and empty catalog states', async ({ page }) => {
  const gate = deferred();
  await mockEasyApps(page, {
    hold: { paths: ['/api/catalog'], promise: gate.promise }
  });
  await page.goto('/apps');
  await expect(page.getByText('Loading apps...')).toBeVisible();
  gate.resolve();
  await expect(page.getByTestId('easy-app-card')).toHaveCount(3);

  await page.unrouteAll();
  const failing = await mockEasyApps(page, { failures: { '/api/catalog': 500 } });
  await page.goto('/apps');
  await expect(page.getByText('Could not load the app catalog. Try again.')).toBeVisible();
  delete failing.failures['/api/catalog'];
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(page.getByTestId('easy-app-card')).toHaveCount(3);

  await page.unrouteAll();
  await mockEasyApps(page, { catalog: [] });
  await page.goto('/apps');
  await expect(page.getByText('No apps available yet')).toBeVisible();
  await expect(
    page.getByText('Add a chart source in Advanced mode, then refresh the catalog.')
  ).toBeVisible();
});

test('the folder picker lists only datasets that have an SMB share', async ({ page }) => {
  await mockEasyApps(page);
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);

  const scoped = dialog(page);
  await expect(scoped.getByRole('checkbox', { name: /tank\/media/ })).toBeVisible();
  await expect(scoped.getByRole('checkbox', { name: /tank\/shared/ })).toBeVisible();
  await expect(scoped.getByRole('checkbox', { name: /tank\/private/ })).toHaveCount(0);
  await expect(scoped.getByRole('checkbox', { name: /tank\/nfs-only/ })).toHaveCount(0);
});

test('the folder picker shows loading, error with Retry, and empty states', async ({ page }) => {
  const gate = deferred();
  await mockEasyApps(page, {
    hold: { paths: ['/api/datasets', '/api/shares'], promise: gate.promise }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByText('Loading folders…')).toBeVisible();
  gate.resolve();
  await expect(dialog(page).getByRole('checkbox', { name: /tank\/media/ })).toBeVisible();

  await page.unrouteAll();
  const failing = await mockEasyApps(page, { failures: { '/api/datasets': 500 } });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByText('Could not load your folders. Try again.')).toBeVisible();
  delete failing.failures['/api/datasets'];
  await dialog(page).getByRole('button', { name: 'Retry folders' }).click();
  await expect(dialog(page).getByRole('checkbox', { name: /tank\/media/ })).toBeVisible();

  await page.unrouteAll();
  await mockEasyApps(page, { datasets: [], shares: [] });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByText('No folders yet.')).toBeVisible();
  await expect(dialog(page).getByRole('link', { name: 'Go to folders' })).toHaveAttribute(
    'href',
    '/shares'
  );
});

test('Easy Apps exposure defaults to Only at home and maps Local/Public onto localOnly', async ({
  page
}) => {
  const mock = await mockEasyApps(page);
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);

  const local = scoped.getByRole('radio', { name: 'Only at home' });
  const privateChoice = scoped.getByRole('radio', { name: 'Home + my devices' });
  const publicChoice = scoped.getByRole('radio', { name: 'Anyone on the Internet' });
  await expect(local).toBeChecked();
  await expect(privateChoice).toBeDisabled();
  await expect(scoped.getByText('Needs Remote access')).toBeVisible();
  await expect(scoped.locator('#easy-exposure-private-hint')).toContainText(
    'Needs Remote access'
  );
  await expect(privateChoice).toHaveAttribute(
    'aria-describedby',
    'easy-exposure-private-hint'
  );
  await expect(publicChoice).toBeEnabled();

  await scoped.getByRole('checkbox', { name: /tank\/media/ }).check();
  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();

  await expect.poll(() => mock.installPosts.length).toBe(1);
  const localBody = mock.installPosts[0];
  expect(localBody.name).toBe('jellyfin');
  expect(localBody.values).toEqual({ timezone: 'UTC', mediaPath: '/media' });
  expect(localBody.baseDomain).toBe('example.test');
  expect(localBody.confirmed).toBe(true);
  expect(localBody.privilegedConfirmed).toBe(false);
  expect(localBody.datasets).toEqual(['tank/media']);
  expect(localBody.env).toEqual([]);
  expect(localBody.exposure).toMatchObject({
    subdomain: 'jellyfin',
    tls: true,
    auth: true,
    localOnly: true,
    internet: true,
    service: 'main',
    port: 8096,
    scheme: 'http'
  });
  expect('level' in localBody.exposure).toBe(false);

  await expect(dialog(page)).toHaveCount(0);
  await expect(page.getByText('Installing Jellyfin…')).toBeVisible();
  await expect.poll(() => mock.jobPolls.length).toBeGreaterThan(0);

  await page.unrouteAll();
  const publicMock = await mockEasyApps(page);
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  await dialog(page).getByRole('radio', { name: 'Anyone on the Internet' }).check();
  await dialog(page).getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => publicMock.installPosts.length).toBe(1);
  const publicBody = publicMock.installPosts[0];
  expect(publicBody.exposure.localOnly).toBe(false);
  expect('level' in publicBody.exposure).toBe(false);
});

test('the Private exposure level enables when the API reports support (N4 seam)', async ({
  page
}) => {
  const mock = await mockEasyApps(page, {
    details: {
      jellyfin: catalogDetail('jellyfin', 'Jellyfin', {
        exposure: {
          subdomain: 'jellyfin',
          tls: true,
          auth: true,
          localOnly: false,
          internet: true,
          levels: ['local', 'private', 'public']
        }
      })
    }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);
  const privateChoice = scoped.getByRole('radio', { name: 'Home + my devices' });
  await expect(privateChoice).toBeEnabled();
  await expect(scoped.getByText('Needs Remote access')).toHaveCount(0);

  await privateChoice.check();
  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  expect(mock.installPosts[0].exposure.localOnly).toBe(false);
  expect(mock.installPosts[0].exposure.level).toBe('private');
});

test('Easy Apps shows app and install error states and recovers', async ({ page }) => {
  const failing = await mockEasyApps(page, {
    failures: { '/api/catalog/jellyfin': 500 }
  });
  await page.goto('/apps');
  // The grid still loads from /api/catalog; the detail fails inside the modal.
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByRole('heading', { name: 'Install app' })).toBeVisible();
  await expect(dialog(page).getByText('Could not load this app. Try again.')).toBeVisible();
  delete failing.failures['/api/catalog/jellyfin'];
  await dialog(page).getByRole('button', { name: 'Retry' }).click();
  await waitForDialogReady(page);
  await expect(dialog(page).getByRole('heading', { name: 'Install Jellyfin' })).toBeVisible();

  await page.unrouteAll();
  await mockEasyApps(page, {
    installResponse: { status: 400, body: { error: 'app already installed' } }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  await dialog(page).getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect(dialog(page).getByRole('alert')).toContainText('app already installed');
  await expect(dialog(page)).toBeVisible();
  await expect(dialog(page).getByRole('button', { name: 'Install Jellyfin' })).toBeEnabled();
});

test('a privileged catalog app requires the explicit confirmation before install', async ({
  page
}) => {
  const mock = await mockEasyApps(page, {
    details: {
      jellyfin: catalogDetail('jellyfin', 'Jellyfin', { privileged: true })
    }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);
  const installButton = scoped.getByRole('button', { name: 'Install Jellyfin' });
  await expect(installButton).toBeDisabled();
  await scoped
    .getByRole('checkbox', { name: /I understand this app runs privileged/ })
    .check();
  await expect(installButton).toBeEnabled();
  await installButton.click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  expect(mock.installPosts[0].privilegedConfirmed).toBe(true);
});

for (const theme of ['dark', 'light'] as const) {
  test(`Easy Apps grid and install dialog are axe-clean in the ${theme} theme`, async ({
    page
  }) => {
    await page.addInitScript((value) => {
      try {
        localStorage.setItem('naslos:theme', value);
      } catch {
        // Storage unavailable: the default theme applies.
      }
    }, theme);
    await mockEasyApps(page);
    await page.goto('/apps');
    await expect(page.getByTestId('easy-app-card')).toHaveCount(3);

    const gridResults = await new AxeBuilder({ page }).withTags(TAGS).analyze();
    const gridSummary = gridResults.violations
      .map(
        (violation) =>
          `${violation.id} (${violation.nodes.length}): ${violation.nodes
            .slice(0, 3)
            .map((node) => node.target.join(' '))
            .join(' | ')}`
      )
      .join('\n');
    expect(gridSummary, `axe violations on Easy Apps grid in ${theme} theme`).toBe('');

    await openInstall(page, 'Jellyfin');
    await waitForDialogReady(page);
    const dialogResults = await new AxeBuilder({ page }).withTags(TAGS).analyze();
    const dialogSummary = dialogResults.violations
      .map(
        (violation) =>
          `${violation.id} (${violation.nodes.length}): ${violation.nodes
            .slice(0, 3)
            .map((node) => node.target.join(' '))
            .join(' | ')}`
      )
      .join('\n');
    expect(dialogSummary, `axe violations in Easy install dialog (${theme} theme)`).toBe('');
  });
}

