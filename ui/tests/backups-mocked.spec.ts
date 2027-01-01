import { test, expect, type Page, type Route } from '@playwright/test';

// Fully mocked Backups page: identity, schedules, datasets and receiver
// failures can be injected independently so partial outages never blank the
// Restore/DR/Receive cards. Runs against `vite preview` via `npm run test:mocked`.

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'backup mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

interface MockOptions {
  failures?: Record<string, number>;
}

async function mockBackups(page: Page, options: MockOptions = {}) {
  const failures = { ...(options.failures ?? {}) };
  const requests: string[] = [];
  const schedulePosts: any[] = [];
  let schedules: any[] = [];

  const json = (route: Route, body: unknown, status = 200) =>
    route.fulfill({ status, json: body });

  const settings = {
    buddy: {
      receiveEnabled: false,
      receiveDataset: '',
      receivePath: '',
      configured: false,
      receiveRefusedReason: null,
      poolHostRoot: '/var/mnt'
    },
    dr: {
      enabled: false,
      cloudDestinations: [],
      buddyReceivers: [],
      targets: [],
      cadence: 'daily',
      runAt: '03:30',
      keep: 7,
      escrow: [],
      warnings: []
    }
  };

  await page.route('**/api/**', async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();
    requests.push(path);
    if (failures[path] && failures[path] > 0) {
      failures[path] -= 1;
      return json(route, { error: `failed ${path}` }, 503);
    }

    if (path === '/api/auth/me') {
      return json(route, {
        username: 'admin',
        groups: 'naslos_admins',
        email: '',
        displayName: 'Admin'
      });
    }
    if (path === '/api/setup/state') {
      return json(route, {
        completed: true,
        completedAt: '2026-12-18T10:00:00Z',
        steps: {},
        defaultMode: 'advanced'
      });
    }
    if (path === '/api/account/preferences') {
      return json(route, { mode: 'advanced', defaultMode: 'advanced', explicit: true });
    }
    if (path === '/api/apps/updates') return json(route, { count: 0, apps: [] });
    if (path === '/api/system/updates') {
      return json(route, { enabled: false, available: null, stepping: { allowed: false } });
    }
    if (path === '/api/buddy/identity') {
      return json(route, { exists: false, name: '', publicKey: '', fingerprint: '' });
    }
    if (path === '/api/buddy/schedules' && method === 'GET') {
      return json(route, { schedules });
    }
    if (path === '/api/buddy/schedules' && method === 'POST') {
      const body = request.postDataJSON();
      schedulePosts.push(body);
      const saved = { id: 's1', ...body };
      schedules = [...schedules, saved];
      return json(route, { schedule: saved });
    }
    if (path === '/api/buddy/status') {
      return json(route, { error: 'Buddy receive is not configured' }, 503);
    }
    if (path === '/api/datasets') {
      return json(route, [{ name: 'tank' }, { name: 'tank/docs' }]);
    }
    if (path === '/api/system/settings' && method === 'GET') {
      return json(route, settings);
    }
    if (path === '/api/cloud/destinations' && method === 'GET') {
      return json(route, { destinations: [] });
    }
    return json(route, {});
  });

  return { failures, requests, schedulePosts };
}

test('identity and schedule failures keep restore, DR and receive cards usable', async ({
  page
}) => {
  const mock = await mockBackups(page, {
    failures: { '/api/buddy/identity': 1, '/api/buddy/schedules': 1 }
  });
  await page.goto('/backups');
  await expect(page.getByRole('heading', { name: 'Backups', exact: true })).toBeVisible();

  const identityCard = page
    .locator('.card')
    .filter({ has: page.getByRole('heading', { name: 'This instance' }) });
  await expect(identityCard.getByRole('alert')).toContainText(
    'Failed to load the backup identity'
  );
  const schedulesCard = page
    .locator('.card')
    .filter({ has: page.getByRole('heading', { name: 'Schedules', exact: true }) });
  await expect(schedulesCard.getByRole('alert')).toContainText(
    'Failed to load backup schedules'
  );

  // The page-level failure must not hide the independently usable cards.
  const restoreCard = page
    .locator('.card')
    .filter({ has: page.getByRole('heading', { name: 'Restore', exact: true }) });
  await expect(restoreCard.getByPlaceholder('Source name')).toBeEnabled();
  await expect(page.getByRole('button', { name: 'Save schedule' })).toBeEnabled();
  await expect(page.getByRole('checkbox', { name: /Enable Buddy receive/ })).toBeEnabled();
  await expect(page.getByRole('heading', { name: 'This buddy receives' })).toBeVisible();

  await identityCard.getByRole('button', { name: 'Retry' }).click();
  await expect(identityCard.getByRole('button', { name: 'Create identity' })).toBeVisible();
  await schedulesCard.getByRole('button', { name: 'Retry' }).click();
  await expect(schedulesCard.getByText(/No schedules yet/)).toBeVisible();
  expect(mock.requests.filter((path) => path === '/api/buddy/schedules').length).toBeGreaterThanOrEqual(2);
});

test('dataset load failures are visible in the send and schedule cards with Retry', async ({
  page
}) => {
  // Several cards request /api/datasets on mount; keep failing until the test
  // clears the failure before pressing Retry.
  const mock = await mockBackups(page, { failures: { '/api/datasets': 100 } });
  await page.goto('/backups');
  const sendCard = page
    .locator('.card')
    .filter({ has: page.getByRole('heading', { name: 'Back up now' }) });
  const schedulesCard = page
    .locator('.card')
    .filter({ has: page.getByRole('heading', { name: 'Schedules', exact: true }) });

  await expect(sendCard.getByRole('alert')).toContainText('Datasets are unavailable');
  await expect(schedulesCard.getByRole('alert')).toContainText('Datasets are unavailable');

  delete mock.failures['/api/datasets'];
  await sendCard.getByRole('button', { name: 'Retry' }).click();
  await expect(sendCard.getByRole('alert')).toHaveCount(0);
  await expect(schedulesCard.getByRole('alert')).toHaveCount(0);
  await expect(page.locator('#send-dataset option')).toHaveText(['Dataset…', 'tank/docs']);
  await expect(page.locator('#schedule-dataset option')).toHaveText([
    'Dataset…',
    'tank/docs'
  ]);
});

test('schedule form requires dataset, buddy URL and source before POST', async ({ page }) => {
  const mock = await mockBackups(page);
  await page.goto('/backups');
  await expect(page.locator('#schedule-dataset option')).toHaveCount(2);
  const schedulesCard = page
    .locator('.card')
    .filter({ has: page.getByRole('heading', { name: 'Schedules', exact: true }) });
  await expect(page.locator('#schedule-dataset')).toHaveAttribute('required', '');
  await expect(page.locator('#schedule-receivers')).toHaveAttribute('required', '');
  await expect(page.locator('#schedule-source')).toHaveAttribute('required', '');

  const form = schedulesCard.locator('form');
  const submit = () =>
    form.evaluate((el) => el.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })));

  await submit();
  await expect(schedulesCard.getByRole('alert')).toContainText(
    'Choose a dataset for the schedule.'
  );
  expect(mock.schedulePosts).toHaveLength(0);

  await page.locator('#schedule-dataset').selectOption('tank/docs');
  await submit();
  await expect(schedulesCard.getByRole('alert')).toContainText('Enter at least one buddy URL.');

  await page.locator('#schedule-receivers').fill('https://buddy.example.test');
  await submit();
  await expect(schedulesCard.getByRole('alert')).toContainText('Enter a source name.');

  await page.locator('#schedule-source').fill('naslos/data');
  await submit();
  await expect.poll(() => mock.schedulePosts.length).toBe(1);
  expect(mock.schedulePosts[0]).toMatchObject({
    dataset: 'tank/docs',
    receiver: 'https://buddy.example.test',
    source: 'naslos/data'
  });
});
