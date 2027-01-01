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
      properties: {
        timezone: { type: 'string', default: 'UTC' },
        puid: { type: 'integer', default: 1000 },
        pgid: { type: 'integer', default: 1000 }
      },
      required: []
    },
    defaultValues: { timezone: 'UTC', mediaPath: '/media', puid: 1000, pgid: 1000 },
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
  { name: 'tank/media', mountpoint: '/var/mnt/tank/media', mounted: true, keystatus: 'available' },
  { name: 'tank/private', mountpoint: '/var/mnt/tank/private', mounted: true, keystatus: 'available' },
  { name: 'tank/shared', mountpoint: '/var/mnt/tank/shared', mounted: true, keystatus: 'available' },
  { name: 'tank/nfs-only', mountpoint: '/var/mnt/tank/nfs-only', mounted: true, keystatus: 'available' },
  {
    name: 'tank/subfolder-only',
    mountpoint: '/var/mnt/tank/subfolder-only',
    mounted: true,
    keystatus: 'available'
  },
  {
    name: 'tank/unregistered',
    mountpoint: '/var/mnt/tank/unregistered',
    mounted: true,
    keystatus: 'available'
  },
  { name: 'tank/disabled', mountpoint: '/var/mnt/tank/disabled', mounted: true, keystatus: 'available' },
  { name: 'tank/hidden', mountpoint: '/var/mnt/tank/hidden', mounted: true, keystatus: 'available' },
  {
    name: 'tank/locked-key',
    mountpoint: '/var/mnt/tank/locked-key',
    mounted: false,
    keystatus: 'unavailable'
  },
  {
    name: 'tank/locked-share',
    mountpoint: '/var/mnt/tank/locked-share',
    mounted: true,
    keystatus: 'available'
  },
  { name: 'tank/occupied', mountpoint: '/var/mnt/tank/occupied', mounted: true, keystatus: 'available' },
  { name: 'tank/case', mountpoint: '/var/mnt/tank/case', mounted: true, keystatus: 'available' },
  {
    name: 'tank/codepoint',
    mountpoint: '/var/mnt/tank/codepoint',
    mounted: true,
    keystatus: 'available'
  }
];

const shares = [
  {
    name: 'media',
    path: '/var/mnt/tank/media',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'shared-docs',
    path: '/var/mnt/tank/shared//',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'nfs-share',
    path: '/var/mnt/tank/nfs-only',
    protocol: 'nfs',
    enabled: true,
    browseable: true
  },
  {
    name: 'media-kids',
    path: '/var/mnt/tank/media/kids',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'subfolder-share',
    path: '/var/mnt/tank/subfolder-only/kids',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'unregistered-share',
    path: '/var/mnt/tank/unregistered',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'disabled-share',
    path: '/var/mnt/tank/disabled',
    protocol: 'smb',
    enabled: false,
    browseable: true
  },
  {
    name: 'hidden-share',
    path: '/var/mnt/tank/hidden',
    protocol: 'smb',
    enabled: true,
    browseable: false
  },
  {
    name: 'locked-key-share',
    path: '/var/mnt/tank/locked-key',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'locked-share-share',
    path: '/var/mnt/tank/locked-share',
    protocol: 'smb',
    enabled: true,
    browseable: true,
    locked: true
  },
  {
    name: 'occupied-share',
    path: '/var/mnt/tank/occupied',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  // Two matching shares whose names differ only by case: code-point ordering
  // (uppercase before lowercase) selects Zeta, while localeCompare may not.
  {
    name: 'Zeta',
    path: '/var/mnt/tank/case',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: 'alpha',
    path: '/var/mnt/tank/case',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  // Supplementary U+1F600 (emoji) vs BMP U+FF21 (fullwidth A): Unicode
  // code-point order puts U+FF21 first, unlike UTF-16 code-unit order.
  {
    name: '\u{1F600}',
    path: '/var/mnt/tank/codepoint',
    protocol: 'smb',
    enabled: true,
    browseable: true
  },
  {
    name: '\uFF21',
    path: '/var/mnt/tank/codepoint',
    protocol: 'smb',
    enabled: true,
    browseable: true
  }
];

const registry = [
  { name: 'media', hostPath: '/var/mnt/tank/media', shared: false, attachedTo: [] },
  { name: 'household-shared', hostPath: '/var/mnt/tank/shared/', shared: true, attachedTo: [] },
  { name: 'locked-key-app', hostPath: '/var/mnt/tank/locked-key', shared: false, attachedTo: [] },
  {
    name: 'locked-share-app',
    hostPath: '/var/mnt/tank/locked-share',
    shared: false,
    attachedTo: []
  },
  { name: 'occupied-app', hostPath: '/var/mnt/tank/occupied', shared: false, attachedTo: ['sonarr'] },
  { name: 'case-app', hostPath: '/var/mnt/tank/case', shared: false, attachedTo: [] },
  {
    name: 'codepoint-app',
    hostPath: '/var/mnt/tank/codepoint',
    shared: false,
    attachedTo: []
  }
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
  registry?: any[];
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
  const requests: string[] = [];

  function detailsFor(name: string) {
    if (options.details && Object.prototype.hasOwnProperty.call(options.details, name)) {
      return options.details[name];
    }
    const entry = catalog.find((item) => item.name === name);
    return catalogDetail(name, entry?.displayName ?? name, entry ?? {});
  }

  await page.route('**/api/**', async (route: Route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    requests.push(path);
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
    if (path === '/api/datasets/registry') return json(options.registry ?? registry);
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

  return { failures, installPosts, jobPolls, requests };
}

function dialog(page: Page) {
  return page.getByRole('dialog');
}

async function openInstall(page: Page, displayName: string) {
  await page.getByRole('button', { name: `Install ${displayName}` }).click();
  await expect(dialog(page)).toBeVisible();
}

async function waitForDialogReady(page: Page, displayName = 'Jellyfin') {
  const scoped = dialog(page);
  await expect(scoped.getByRole('heading', { name: `Install ${displayName}`, exact: true })).toBeVisible();
  await expect(scoped.getByRole('group', { name: /Who can use this app/ })).toBeVisible();
  await expect(scoped.getByText('Loading folders…')).toHaveCount(0, { timeout: 5_000 });
  await expect(scoped.getByText('Checking your domain…')).toHaveCount(0, { timeout: 5_000 });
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

test('the folder picker lists enabled browseable SMB folders and uses registry names', async ({
  page
}) => {
  await mockEasyApps(page);
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);

  const scoped = dialog(page);
  const media = scoped.getByRole('checkbox', { name: /tank\/media/ });
  const shared = scoped.getByRole('checkbox', { name: /tank\/shared/ });
  await expect(media).toBeEnabled();
  await expect(media).toHaveValue('media');
  await expect(shared).toBeEnabled();
  await expect(shared).toHaveValue('household-shared');

  // Unregistered folders are shown disabled with the registration hint.
  const unregistered = scoped.getByRole('checkbox', { name: /tank\/unregistered/ });
  await expect(unregistered).toBeDisabled();
  await expect(
    scoped.getByText('Not registered for apps — register it in Advanced → Datasets')
  ).toBeVisible();
  await expect(scoped.getByRole('link', { name: 'Advanced → Datasets' })).toHaveAttribute(
    'href',
    '/datasets'
  );

  // Locked encrypted datasets (keystatus unavailable) and locked shares are
  // both disabled with the unlock hint.
  await expect(scoped.getByRole('checkbox', { name: /tank\/locked-key/ })).toBeDisabled();
  await expect(scoped.getByRole('checkbox', { name: /tank\/locked-share/ })).toBeDisabled();
  await expect(scoped.getByText('Locked — unlock this dataset first')).toHaveCount(2);

  // A private registry dataset attached to another app cannot be selected.
  const occupied = scoped.getByRole('checkbox', { name: /tank\/occupied/ });
  await expect(occupied).toBeDisabled();
  await expect(scoped.getByText(/Attached to sonarr/)).toBeVisible();

  // Two mixed-case shares at one mountpoint: code-point ordering chooses Zeta.
  const caseFolder = scoped.getByRole('checkbox', { name: /tank\/case/ });
  await expect(caseFolder).toBeEnabled();
  await expect(caseFolder).toHaveValue('case-app');
  await expect(scoped.getByRole('checkbox', { name: /Zeta/ })).toBeVisible();
  await expect(scoped.getByRole('checkbox', { name: /alpha/ })).toHaveCount(0);

  // Supplementary U+1F600 vs BMP U+FF21 at one mountpoint: code-point order
  // chooses U+FF21 (UTF-16 code-unit order would pick the emoji first).
  const codepointFolder = scoped.getByRole('checkbox', { name: /tank\/codepoint/ });
  await expect(codepointFolder).toBeEnabled();
  await expect(codepointFolder).toHaveValue('codepoint-app');
  await expect(scoped.getByRole('checkbox', { name: /\uFF21/ })).toBeVisible();
  await expect(scoped.getByRole('checkbox', { name: /\u{1F600}/u })).toHaveCount(0);

  // Not folders: no share, non-SMB share at a mountpoint, subfolder-only share,
  // disabled SMB share, and a non-browseable SMB share.
  await expect(scoped.getByRole('checkbox', { name: /tank\/private/ })).toHaveCount(0);
  await expect(scoped.getByRole('checkbox', { name: /tank\/nfs-only/ })).toHaveCount(0);
  await expect(scoped.getByRole('checkbox', { name: /tank\/subfolder-only/ })).toHaveCount(0);
  await expect(scoped.getByRole('checkbox', { name: /tank\/disabled/ })).toHaveCount(0);
  await expect(scoped.getByRole('checkbox', { name: /tank\/hidden/ })).toHaveCount(0);
});

test('the folder picker shows loading, error with Retry, and empty states', async ({ page }) => {
  const gate = deferred();
  await mockEasyApps(page, {
    hold: {
      paths: ['/api/datasets', '/api/shares', '/api/datasets/registry'],
      promise: gate.promise
    }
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
  const registryFailure = await mockEasyApps(page, {
    failures: { '/api/datasets/registry': 503 }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByText('Could not load your folders. Try again.')).toBeVisible();
  delete registryFailure.failures['/api/datasets/registry'];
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
  await expect(scoped.locator('#easy-exposure-public-hint')).toContainText(
    'Authelia sign-in rules still apply'
  );
  await expect(publicChoice).toBeEnabled();

  await scoped.getByRole('checkbox', { name: /tank\/media/ }).check();
  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();

  await expect.poll(() => mock.installPosts.length).toBe(1);
  const localBody = mock.installPosts[0];
  expect(localBody.name).toBe('jellyfin');
  expect(localBody.values).toEqual({
    timezone: 'UTC',
    mediaPath: '/media',
    puid: 10001,
    pgid: 10000
  });
  expect(localBody.baseDomain).toBe('example.test');
  expect(localBody.confirmed).toBe(true);
  expect(localBody.privilegedConfirmed).toBe(false);
  expect(localBody.datasets).toEqual(['media']);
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

test('Easy Apps applies the dataset-owner PUID/PGID only when a folder is selected', async ({
  page
}) => {
  const mock = await mockEasyApps(page);
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  await dialog(page).getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  expect(mock.installPosts[0].datasets).toEqual([]);
  expect(mock.installPosts[0].values).toEqual({
    timezone: 'UTC',
    mediaPath: '/media',
    puid: 1000,
    pgid: 1000
  });

  await page.unrouteAll();
  const withFolder = await mockEasyApps(page);
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  await dialog(page).getByRole('checkbox', { name: /tank\/media/ }).check();
  await dialog(page).getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => withFolder.installPosts.length).toBe(1);
  expect(withFolder.installPosts[0].datasets).toEqual(['media']);
  expect(withFolder.installPosts[0].values).toEqual({
    timezone: 'UTC',
    mediaPath: '/media',
    puid: 10001,
    pgid: 10000
  });
});

test('the Private exposure level enables when the API reports support (levels seam)', async ({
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

test('the Private exposure level enables from an exposure.level:private payload', async ({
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
          level: 'private'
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
  await expect(privateChoice).toBeChecked();
  await expect(scoped.getByText('Needs Remote access')).toHaveCount(0);

  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  expect(mock.installPosts[0].exposure).toMatchObject({ localOnly: false, level: 'private' });
});

test('Public exposure warns and requires confirmation when the catalog entry has auth off', async ({
  page
}) => {
  const mock = await mockEasyApps(page, {
    details: {
      jellyfin: catalogDetail('jellyfin', 'Jellyfin', {
        exposure: {
          subdomain: 'jellyfin',
          tls: true,
          auth: false,
          localOnly: false,
          internet: true
        }
      })
    }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);

  await expect(scoped.getByRole('radio', { name: 'Only at home' })).toBeChecked();
  const publicHint = scoped.locator('#easy-exposure-public-hint');
  await expect(publicHint).toContainText('Authelia sign-in is off for this catalog app');
  await expect(publicHint).not.toContainText('sign-in rules still apply');

  await scoped.getByRole('radio', { name: 'Anyone on the Internet' }).check();
  await expect(
    scoped.getByText('This app will be exposed to the Internet without full protection')
  ).toBeVisible();
  await expect(scoped.getByText('Without Naslos login (auth is off).')).toBeVisible();

  const install = scoped.getByRole('button', { name: 'Install Jellyfin' });
  await expect(install).toBeDisabled();
  await scoped
    .getByRole('checkbox', { name: /I understand this app is reachable on the Internet without/ })
    .check();
  await expect(install).toBeEnabled();
  await install.click();

  await expect.poll(() => mock.installPosts.length).toBe(1);
  const body = mock.installPosts[0];
  expect(body.exposure).toMatchObject({
    subdomain: 'jellyfin',
    tls: true,
    auth: false,
    localOnly: false,
    internet: true
  });
  expect('level' in body.exposure).toBe(false);
});

test('Public is disabled when both auth and TLS are off', async ({ page }) => {
  const mock = await mockEasyApps(page, {
    details: {
      jellyfin: catalogDetail('jellyfin', 'Jellyfin', {
        exposure: {
          subdomain: 'jellyfin',
          tls: false,
          auth: false,
          localOnly: false,
          internet: true
        }
      })
    }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);

  await expect(scoped.getByRole('radio', { name: 'Only at home' })).toBeChecked();
  const publicChoice = scoped.getByRole('radio', { name: 'Anyone on the Internet' });
  await expect(publicChoice).toBeDisabled();
  await expect(scoped.locator('#easy-exposure-public-hint')).toContainText(
    'TLS and login are both off — this app stays on your home network'
  );
  await expect(
    scoped.getByText('This app will be exposed to the Internet without full protection')
  ).toHaveCount(0);

  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  expect(mock.installPosts[0].exposure).toMatchObject({
    tls: false,
    auth: false,
    localOnly: true
  });
  expect('level' in mock.installPosts[0].exposure).toBe(false);
});

test('a catalog exposure.level:public does not preselect Public in Easy mode', async ({ page }) => {
  const mock = await mockEasyApps(page, {
    details: {
      jellyfin: catalogDetail('jellyfin', 'Jellyfin', {
        exposure: {
          subdomain: 'jellyfin',
          tls: true,
          auth: true,
          localOnly: false,
          internet: true,
          level: 'public'
        }
      })
    }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);

  await expect(scoped.getByRole('radio', { name: 'Only at home' })).toBeChecked();
  await expect(scoped.getByRole('radio', { name: 'Anyone on the Internet' })).not.toBeChecked();
  await expect(scoped.getByRole('radio', { name: 'Home + my devices' })).toBeEnabled();

  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  expect(mock.installPosts[0].exposure.localOnly).toBe(true);
  expect('level' in mock.installPosts[0].exposure).toBe(false);
});

test('the dialog shows a domains error with Retry and gates install until it recovers', async ({
  page
}) => {
  const mock = await mockEasyApps(page, { failures: { '/api/domains': 500 } });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByText('Domains are unavailable. Try again.')).toBeVisible();
  await expect(dialog(page).getByRole('button', { name: 'Install Jellyfin' })).toBeDisabled();
  delete mock.failures['/api/domains'];
  await dialog(page).getByRole('button', { name: 'Retry domains' }).click();
  await expect(dialog(page).getByText('Domains are unavailable. Try again.')).toHaveCount(0);
  await expect(dialog(page).getByRole('button', { name: 'Install Jellyfin' })).toBeEnabled();
});

test('Advanced install blocks advancing past exposure while domains fail and recovers', async ({
  page
}) => {
  const mock = await mockEasyApps(page, { mode: 'advanced', failures: { '/api/domains': 500 } });
  await page.goto('/apps');
  await page.getByRole('button', { name: 'Catalog', exact: true }).click();
  await page.getByRole('button', { name: 'Install Jellyfin' }).click();
  const scoped = dialog(page);
  await expect(scoped.getByRole('heading', { name: 'Jellyfin', exact: true })).toBeVisible();
  await expect(scoped.getByRole('button', { name: 'Review', exact: true })).toBeDisabled();
  await expect(scoped.getByRole('button', { name: 'Confirm', exact: true })).toBeDisabled();

  await scoped.getByRole('button', { name: 'Exposure →', exact: true }).click();
  await expect(scoped.getByText(/Domains are unavailable/)).toBeVisible();
  const review = scoped.getByRole('button', { name: 'Review →', exact: true });
  await expect(review).toBeDisabled();

  delete mock.failures['/api/domains'];
  await scoped.getByRole('button', { name: 'Retry', exact: true }).click();
  await expect(scoped.getByText(/Domains are unavailable/)).toHaveCount(0);
  await expect(review).toBeEnabled();
  await review.click();
  await expect(scoped.getByRole('button', { name: 'Confirm →', exact: true })).toBeEnabled();
});

test('a non-admin Advanced apps page does not poll admin update endpoints', async ({ page }) => {
  const mock = await mockEasyApps(page, { mode: 'advanced', groups: 'naslos_users' });
  await page.goto('/apps');
  await expect(page.getByRole('button', { name: 'Installed', exact: true })).toBeVisible();
  await page.waitForTimeout(200);
  expect(mock.requests).not.toContain('/api/apps/updates');
});

test('the dialog shows domain loading and no-base-domain states', async ({ page }) => {
  const gate = deferred();
  await mockEasyApps(page, { hold: { paths: ['/api/domains'], promise: gate.promise } });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(dialog(page).getByRole('heading', { name: 'Install Jellyfin', exact: true })).toBeVisible();
  await expect(dialog(page).getByText('Checking your domain…')).toBeVisible();
  gate.resolve();
  await expect(dialog(page).getByText('Checking your domain…')).toHaveCount(0);
  await expect(dialog(page).getByText('Domains are unavailable. Try again.')).toHaveCount(0);

  await page.unrouteAll();
  await mockEasyApps(page, { domains: {} });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  await expect(
    dialog(page).getByText(
      'No base domain is configured, so the app will not get a public address until one is added.'
    )
  ).toBeVisible();
  await expect(dialog(page).getByRole('button', { name: 'Install Jellyfin' })).toBeEnabled();
});

test('the dialog shows an empty state when the catalog no longer has the app', async ({ page }) => {
  await mockEasyApps(page, { details: { jellyfin: {} } });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(
    dialog(page).getByText('This app is no longer available in the catalog')
  ).toBeVisible();
  await expect(dialog(page).getByRole('button', { name: 'Retry' })).toHaveCount(0);
  await expect(dialog(page).getByRole('button', { name: /Install Jellyfin/ })).toHaveCount(0);
});

test('the dialog shows the empty state when the catalog returns 404 for the app', async ({
  page
}) => {
  await mockEasyApps(page, { failures: { '/api/catalog/jellyfin': 404 } });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await expect(
    dialog(page).getByText('This app is no longer available in the catalog')
  ).toBeVisible();
  await expect(dialog(page).getByRole('button', { name: 'Retry' })).toHaveCount(0);
});

test('when auth and TLS are both off, Private is disabled even if N4 reports support', async ({
  page
}) => {
  const mock = await mockEasyApps(page, {
    details: {
      jellyfin: catalogDetail('jellyfin', 'Jellyfin', {
        exposure: {
          subdomain: 'jellyfin',
          tls: false,
          auth: false,
          localOnly: false,
          internet: true,
          levels: ['local', 'private'],
          level: 'private'
        }
      })
    }
  });
  await page.goto('/apps');
  await openInstall(page, 'Jellyfin');
  await waitForDialogReady(page);
  const scoped = dialog(page);
  const bothOffHint = 'TLS and login are both off — this app stays on your home network';

  await expect(scoped.getByRole('radio', { name: 'Only at home' })).toBeChecked();
  const privateChoice = scoped.getByRole('radio', { name: 'Home + my devices' });
  const publicChoice = scoped.getByRole('radio', { name: 'Anyone on the Internet' });
  await expect(privateChoice).toBeDisabled();
  await expect(publicChoice).toBeDisabled();
  await expect(scoped.locator('#easy-exposure-private-hint')).toContainText(bothOffHint);
  await expect(scoped.locator('#easy-exposure-public-hint')).toContainText(bothOffHint);
  await expect(scoped.locator('input[type="radio"]:enabled')).toHaveCount(1);

  await scoped.getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect.poll(() => mock.installPosts.length).toBe(1);
  const exposure = mock.installPosts[0].exposure;
  expect(exposure).toMatchObject({ localOnly: true, tls: false, auth: false });
  expect('level' in exposure).toBe(false);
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
