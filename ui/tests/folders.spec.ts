import { test, expect, type Page } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';

// Easy-mode Folders page (FR-EASY-05…08). Every API response is mocked so the
// spec is deterministic and never touches a live node.

test.use({ storageState: { cookies: [], origins: [] } });

// A bare `playwright test` also selects this spec; skip unless the local vite
// preview started by `npm run test:mocked` is reachable.
test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'folders mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

interface FolderFixture {
  name: string;
  dataset: string;
  pool: string;
  path: string;
  used: string;
  avail: string;
  share: {
    name: string;
    path: string;
    protocol: string;
    enabled: boolean;
    timeMachine?: boolean;
  };
  timeMachine: boolean;
  keepVersions: boolean;
  schedule: {
    id: string;
    kind: string;
    target: string;
    cadence: string;
    runAt: string;
    keep: number;
    enabled: boolean;
  } | null;
}

const initialFolders: FolderFixture[] = [
  {
    name: 'Documents',
    dataset: 'tank/Documents',
    pool: 'tank',
    path: '/var/mnt/tank/Documents',
    used: '1.2G',
    avail: '3.1T',
    share: {
      name: 'Documents',
      path: '/var/mnt/tank/Documents',
      protocol: 'smb',
      enabled: true,
      timeMachine: false
    },
    timeMachine: false,
    keepVersions: true,
    schedule: {
      id: 'sched-1',
      kind: 'snapshot',
      target: 'tank/Documents',
      cadence: 'daily',
      runAt: '02:00',
      keep: 7,
      enabled: true
    }
  }
];

const initialAdvanced = [
  { name: 'tank', mountpoint: '/var/mnt/tank', used: '20G', avail: '3T' },
  { name: 'tank/archive', mountpoint: '/var/mnt/tank/archive', used: '10G', avail: '3T' }
];

interface MockOptions {
  failCreate?: { status: number; body: unknown } | null;
  failPoolsTimes?: number;
  extraFolders?: FolderFixture[];
}

async function mockFolders(page: Page, options: MockOptions = {}) {
  let folders = [...structuredClone(initialFolders), ...(options.extraFolders ?? [])];
  const advanced = structuredClone(initialAdvanced);
  let failCreate = options.failCreate ?? null;
  let failPoolsTimes = options.failPoolsTimes ?? 0;
  const createBodies: unknown[] = [];
  const deleteUrls: string[] = [];

  await page.route('**/api/**', async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });

    if (path === '/api/auth/me') {
      return json({
        username: 'admin',
        groups: 'naslos_admins',
        email: '',
        displayName: 'Admin'
      });
    }
    if (path === '/api/setup/state') {
      return json({
        completed: true,
        completedAt: '2026-12-18T10:00:00Z',
        steps: {},
        defaultMode: 'easy'
      });
    }
    if (path === '/api/account/preferences') {
      return json({ mode: 'easy', defaultMode: 'easy', explicit: true });
    }
    if (path === '/api/apps/updates') return json({ count: 0, apps: [] });
    if (path === '/api/system/updates') {
      return json({ enabled: false, available: null, stepping: { allowed: false } });
    }
    if (path === '/api/dashboard') {
      return json({
        cpu: { usage: 0, cores: 1 },
        system: { hostname: 'test-node', uptime: 1 },
        updatedAt: new Date().toISOString()
      });
    }
    if (path === '/api/volumes/zfs') {
      if (failPoolsTimes > 0) {
        failPoolsTimes -= 1;
        return json({ error: 'pool lookup failed' }, 500);
      }
      return json([{ name: 'tank' }]);
    }

    if (path === '/api/folders' && request.method() === 'GET') {
      return json({ folders, advanced });
    }
    if (path === '/api/folders' && request.method() === 'POST') {
      const body = request.postDataJSON() as {
        name: string;
        pool: string;
        preset: string;
        timeMachine: boolean;
        keepVersions: boolean;
      };
      createBodies.push(body);
      if (failCreate) {
        const failure = failCreate;
        failCreate = null;
        return json(failure.body, failure.status);
      }
      const dataset = `${body.pool}/${body.name}`;
      const created: FolderFixture = {
        name: body.name,
        dataset,
        pool: body.pool,
        path: `/var/mnt/${dataset}`,
        used: '0',
        avail: '3T',
        share: {
          name: body.name,
          path: `/var/mnt/${dataset}`,
          protocol: 'smb',
          enabled: true,
          timeMachine: body.timeMachine
        },
        timeMachine: body.timeMachine,
        keepVersions: body.keepVersions,
        schedule: body.keepVersions
          ? {
              id: `sched-${body.name}`,
              kind: 'snapshot',
              target: dataset,
              cadence: 'daily',
              runAt: '02:00',
              keep: 7,
              enabled: true
            }
          : null
      };
      folders = [...folders, created];
      return json({ status: 'folder created', name: body.name, folder: created }, 201);
    }
    if (path.startsWith('/api/folders/') && request.method() === 'DELETE') {
      deleteUrls.push(`${path}${url.search}`);
      const name = decodeURIComponent(path.slice('/api/folders/'.length));
      folders = folders.filter((folder) => folder.name !== name);
      return json({ status: 'folder deleted', name, deletedSchedules: [] });
    }
    return json({});
  });

  return {
    createBodies,
    deleteUrls,
    setFailCreate(value: MockOptions['failCreate']) {
      failCreate = value ?? null;
    }
  };
}

async function expectAxeClean(page: Page, label: string) {
  const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
  const summary = results.violations
    .map(
      (v) =>
        `${v.id} (${v.nodes.length}): ${v.nodes
          .slice(0, 3)
          .map((n) => n.target.join(' '))
          .join(' | ')}`
    )
    .join('\n');
  expect(summary, `axe violations in ${label}`).toBe('');
}

function preferTheme(page: Page, theme: 'dark' | 'light') {
  return page.addInitScript((value) => {
    try {
      localStorage.setItem('naslos:theme', value);
    } catch {
      // Storage unavailable: the pre-paint default applies.
    }
  }, theme);
}

test('Easy navigation opens Folders and lists folders and advanced datasets', async ({ page }) => {
  await mockFolders(page);
  await page.goto('/settings');

  const nav = page.getByRole('navigation', { name: 'Main navigation' });
  await nav.getByRole('link', { name: 'Folders', exact: true }).click();
  await page.waitForURL((url) => url.pathname === '/folders');

  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Documents', exact: true })).toBeVisible();
  await expect(page.getByText('/var/mnt/tank/Documents')).toBeVisible();
  await expect(page.getByText('Last 7 daily snapshots')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Other datasets (advanced)' })).toBeVisible();
  await expect(page.getByText('tank/archive', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'New folder' })).toBeVisible();
});

test('the wizard sends preset defaults, permission choice and keep versions', async ({ page }) => {
  const mock = await mockFolders(page);
  await page.goto('/folders');
  await page.getByRole('button', { name: 'New folder' }).click();

  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'New folder' })).toBeVisible();
  await expect(dialog.locator('#folder-name')).toHaveValue('Documents');
  await expect(dialog.locator('#folder-pool')).toHaveValue('tank');
  await expect(dialog.getByRole('button', { name: /Documents/ })).toHaveAttribute(
    'aria-pressed',
    'true'
  );

  await dialog.getByRole('button', { name: /Time Machine/ }).click();
  await expect(dialog.locator('#folder-name')).toHaveValue('TimeMachine');
  await expect(dialog.getByRole('checkbox', { name: /Use for Time Machine/ })).toBeChecked();
  await expect(dialog.getByRole('checkbox', { name: /Keep versions/ })).not.toBeChecked();

  await dialog.getByRole('button', { name: /Photos/ }).click();
  await expect(dialog.locator('#folder-name')).toHaveValue('Photos');
  await dialog.locator('#folder-name').fill('Photos2026');
  await dialog
    .getByRole('radio', { name: /Household can read(?! and write)/ })
    .check();
  await expect(dialog.getByRole('checkbox', { name: /Keep versions/ })).toBeChecked();
  await dialog.getByRole('button', { name: 'Create folder' }).click();

  await expect(dialog).toBeHidden();
  await expect(page.getByRole('heading', { name: 'Photos2026', exact: true })).toBeVisible();
  expect(mock.createBodies).toEqual([
    {
      name: 'Photos2026',
      pool: 'tank',
      preset: 'group-read',
      timeMachine: false,
      keepVersions: true
    }
  ]);

  await page.getByRole('button', { name: 'New folder' }).click();
  await dialog.getByRole('button', { name: /Time Machine/ }).click();
  await dialog.getByRole('button', { name: 'Create folder' }).click();
  await expect(page.getByRole('heading', { name: 'TimeMachine', exact: true })).toBeVisible();
  expect(mock.createBodies[1]).toEqual({
    name: 'TimeMachine',
    pool: 'tank',
    preset: 'group-write',
    timeMachine: true,
    keepVersions: false
  });
});

test('a failed create keeps the wizard open and reports left-behind resources', async ({ page }) => {
  await mockFolders(page, {
    failCreate: {
      status: 502,
      body: {
        error:
          'folder creation failed at acl: ACL write failed; rollback failed and left behind: dataset tank/Broken (destroy refused)',
        failedStep: 'acl',
        leftBehind: [{ kind: 'dataset', name: 'tank/Broken', error: 'destroy refused' }]
      }
    }
  });
  await page.goto('/folders');
  await page.getByRole('button', { name: 'New folder' }).click();

  const dialog = page.getByRole('dialog');
  await dialog.locator('#folder-name').fill('Broken');
  await dialog.getByRole('button', { name: 'Create folder' }).click();

  const alert = dialog.getByRole('alert');
  await expect(alert).toContainText('left behind');
  await expect(alert).toContainText('tank/Broken');
  await expect(dialog).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Broken', exact: true })).toHaveCount(0);
});

test('pools load failure can be retried and errors go to the top alert only', async ({ page }) => {
  const mock = await mockFolders(page, { failPoolsTimes: 1 });
  await page.goto('/folders');
  await page.getByRole('button', { name: 'New folder' }).click();

  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('alert')).toContainText('pool lookup failed');
  await expect(dialog.locator('#folder-pool')).toHaveAttribute(
    'aria-describedby',
    'folder-pool-hint folder-pool-error'
  );
  await expect(dialog.locator('#folder-pool')).toHaveAttribute('aria-invalid', 'true');
  await expect(dialog.locator('#folder-name')).toHaveAttribute(
    'aria-describedby',
    'folder-name-hint'
  );
  await expect(dialog.locator('#folder-name')).not.toHaveAttribute('aria-invalid', 'true');
  await expect(dialog.getByRole('button', { name: 'Create folder' })).toBeDisabled();
  await dialog.getByRole('button', { name: 'Retry', exact: true }).click();
  await expect(dialog.locator('#folder-pool')).toHaveValue('tank');
  await expect(dialog.locator('#folder-pool')).toHaveAttribute(
    'aria-describedby',
    'folder-pool-hint'
  );
  await expect(dialog.locator('#folder-pool')).not.toHaveAttribute('aria-invalid', 'true');
  await expect(dialog.getByRole('button', { name: 'Create folder' })).toBeEnabled();

  // An API error is shown once, in the top alert, not duplicated on the name
  // field, and the wizard stays open.
  mock.setFailCreate({
    status: 400,
    body: { error: 'invalid pool name "tank "' }
  });
  await dialog.getByRole('button', { name: 'Create folder' }).click();
  const alerts = dialog.getByRole('alert');
  await expect(alerts).toHaveCount(1);
  await expect(alerts).toContainText('invalid pool name');
  await expect(dialog.locator('#folder-name-error')).toHaveCount(0);
  await expect(dialog).toBeVisible();

  // Client-side name validation uses the dedicated field error only.
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await page.getByRole('button', { name: 'New folder' }).click();
  await dialog.locator('#folder-name').fill('bad name');
  await dialog.getByRole('button', { name: 'Create folder' }).click();
  await expect(dialog.getByRole('alert')).toHaveCount(1);
  await expect(dialog.locator('#folder-name-error')).toContainText('Use letters');
  await expect(dialog.locator('#folder-name')).toHaveAttribute(
    'aria-describedby',
    'folder-name-hint folder-name-error'
  );
  await expect(dialog.locator('#folder-name')).toHaveAttribute('aria-invalid', 'true');
  await expect(dialog.locator('.callout-bad')).toHaveCount(0);
  expect(mock.createBodies).toHaveLength(1);
});

test('renders the share protocol from the folder payload', async ({ page }) => {
  const base = structuredClone(initialFolders[0]);
  await mockFolders(page, {
    extraFolders: [
      {
        ...base,
        name: 'SharedMedia',
        dataset: 'tank/SharedMedia',
        path: '/var/mnt/tank/SharedMedia',
        share: {
          name: 'SharedMedia',
          path: '/var/mnt/tank/SharedMedia',
          protocol: 'nfs',
          enabled: true,
          timeMachine: false
        },
        keepVersions: false,
        schedule: null
      }
    ]
  });
  await page.goto('/folders');
  const card = page.locator('article', { hasText: 'SharedMedia' });
  await expect(card).toBeVisible();
  await expect(card).toContainText('Shared over');
  await expect(card).toContainText('NFS');
});

test('deleting a folder requires typing its name', async ({ page }) => {
  const mock = await mockFolders(page);
  await page.goto('/folders');
  await page.getByRole('button', { name: 'Delete folder Documents' }).click();

  const dialog = page.getByRole('dialog');
  await expect(
    dialog.getByRole('heading', { name: 'Delete folder Documents?' })
  ).toBeVisible();
  const confirmButton = dialog.getByRole('button', { name: 'Delete folder' });
  await expect(confirmButton).toBeDisabled();

  await dialog.locator('#confirm-typed').fill('Doc');
  await expect(confirmButton).toBeDisabled();
  await dialog.locator('#confirm-typed').fill('Documents');
  await expect(confirmButton).toBeEnabled();
  await confirmButton.click();

  await expect(dialog).toBeHidden();
  await expect(page.getByRole('heading', { name: 'Documents', exact: true })).toHaveCount(0);
  expect(mock.deleteUrls).toEqual(['/api/folders/Documents?confirm=Documents']);
});

for (const theme of ['dark', 'light'] as const) {
  test(`Folders page and dialogs are axe-clean in the ${theme} theme`, async ({ page }) => {
    await preferTheme(page, theme);
    await mockFolders(page);
    await page.goto('/folders');
    await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
    await expect(page.getByText('Loading folders...')).toHaveCount(0);
    await expectAxeClean(page, `folders page (${theme} theme)`);

    await page.getByRole('button', { name: 'New folder' }).click();
    await expect(
      page.getByRole('dialog').getByRole('heading', { name: 'New folder' })
    ).toBeVisible();
    await expectAxeClean(page, `new folder wizard (${theme} theme)`);
    await page.getByRole('button', { name: 'Cancel' }).click();

    await page.getByRole('button', { name: 'Delete folder Documents' }).click();
    await expect(
      page.getByRole('dialog').getByRole('heading', { name: 'Delete folder Documents?' })
    ).toBeVisible();
    await expectAxeClean(page, `delete folder confirmation (${theme} theme)`);
  });
}
