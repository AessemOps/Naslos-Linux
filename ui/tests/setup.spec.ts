import { test, expect, type Page } from '@playwright/test';

// First-run setup state, the shell redirect and the per-user Easy/Advanced
// preference (FR-EASY-01..04). Every API response is mocked so the spec is
// deterministic on any node, including a deployed node that is already
// `completed: true` (the production state) and in either interface mode.

interface ShellMockOptions {
  completed: boolean;
  groups?: string;
  username?: string;
  /** Simulate an unavailable `/api/auth/me` (503) until changed. */
  identityAvailable?: boolean;
  /** The user's stored preference; null means unset (fall back to default). */
  preferredMode?: 'easy' | 'advanced' | null;
  defaultMode?: 'easy' | 'advanced';
}

async function mockShell(page: Page, options: ShellMockOptions) {
  let completed = options.completed;
  let preferredMode = options.preferredMode ?? null;
  const defaultMode = options.defaultMode ?? 'easy';
  const groups = options.groups ?? 'naslos_admins';
  const username = options.username ?? 'admin';
  let identityAvailable = options.identityAvailable ?? true;
  const preferencePuts: unknown[] = [];
  let completeCalls = 0;
  let rerunCalls = 0;

  await page.route('**/api/**', async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const json = (body: unknown) => route.fulfill({ json: body });

    if (path === '/api/auth/me') {
      if (!identityAvailable) {
        return route.fulfill({
          status: 503,
          contentType: 'application/json',
          body: JSON.stringify({ error: 'Identity/LDAP is unavailable' })
        });
      }
      return json({ username, groups, email: '', displayName: 'Admin' });
    }
    if (path === '/api/setup/state') {
      return json({
        completed,
        completedAt: completed ? '2026-12-18T10:00:00Z' : null,
        steps: {},
        defaultMode
      });
    }
    if (path === '/api/setup/complete') {
      completeCalls += 1;
      completed = true;
      return json({
        completed: true,
        completedAt: '2026-12-18T10:05:00Z',
        steps: {},
        defaultMode
      });
    }
    if (path === '/api/setup/rerun') {
      rerunCalls += 1;
      completed = false;
      return json({ completed: false, completedAt: null, steps: {}, defaultMode });
    }
    if (path === '/api/account/preferences') {
      if (request.method() === 'PUT') {
        const body = request.postDataJSON() as { mode?: string | null };
        preferencePuts.push(body);
        preferredMode = body.mode === 'easy' || body.mode === 'advanced' ? body.mode : null;
      }
      const mode = preferredMode ?? defaultMode;
      return json({ mode, defaultMode, explicit: preferredMode !== null });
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
    return json({});
  });

  return {
    preferencePuts,
    setCompleted(value: boolean) {
      completed = value;
    },
    setIdentityAvailable(value: boolean) {
      identityAvailable = value;
    },
    get completeCalls() {
      return completeCalls;
    },
    get rerunCalls() {
      return rerunCalls;
    }
  };
}

test('an admin with incomplete setup is redirected to the /setup placeholder', async ({ page }) => {
  await mockShell(page, { completed: false, preferredMode: null, defaultMode: 'easy' });
  await page.goto('/');

  await page.waitForURL((url) => url.pathname === '/setup');
  await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Skip setup' })).toBeVisible();
});

test('a non-admin sees the setup-in-progress page instead of being redirected', async ({ page }) => {
  await mockShell(page, {
    completed: false,
    groups: 'naslos_users',
    username: 'member',
    preferredMode: null,
    defaultMode: 'easy'
  });
  await page.goto('/');

  await expect(page.getByRole('heading', { name: 'Setup in progress', exact: true })).toBeVisible();
  expect(new URL(page.url()).pathname).toBe('/');
  await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toHaveCount(0);
});

test('an admin with completed setup stays on the requested page', async ({ page }) => {
  await mockShell(page, { completed: true, preferredMode: null, defaultMode: 'advanced' });
  await page.goto('/settings');

  await expect(page.getByRole('group', { name: 'Interface mode' })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();
  expect(new URL(page.url()).pathname).toBe('/settings');
});

test('Skip setup marks setup complete and releases the redirect', async ({ page }) => {
  const mock = await mockShell(page, { completed: false, preferredMode: 'easy', defaultMode: 'easy' });
  await page.goto('/');
  await page.waitForURL((url) => url.pathname === '/setup');

  await page.getByRole('button', { name: 'Skip setup' }).click();
  await page.waitForURL((url) => url.pathname === '/');
  expect(mock.completeCalls).toBe(1);
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
});

test('Easy navigation is short and the toggle persists the preference server-side', async ({
  page
}) => {
  const mock = await mockShell(page, {
    completed: true,
    preferredMode: 'easy',
    defaultMode: 'advanced'
  });
  await page.goto('/settings');
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();

  const nav = page.getByRole('navigation', { name: 'Main navigation' });
  for (const name of ['Home', 'Folders', 'Apps', 'Remote access', 'Backup', 'Users', 'Settings']) {
    await expect(nav.getByRole('link', { name, exact: true })).toBeVisible();
  }
  await expect(nav.getByRole('link', { name: 'Pools', exact: true })).toHaveCount(0);
  await expect(nav.getByRole('link', { name: 'Datasets', exact: true })).toHaveCount(0);

  const modeGroup = page.getByRole('group', { name: 'Interface mode' });
  await expect(modeGroup.getByRole('button', { name: 'Easy', exact: true })).toHaveAttribute(
    'aria-pressed',
    'true'
  );
  await expect(
    modeGroup.getByRole('button', { name: 'Advanced', exact: true })
  ).toHaveAttribute('aria-pressed', 'false');

  await modeGroup.getByRole('button', { name: 'Advanced', exact: true }).click();
  await expect(nav.getByRole('link', { name: 'Pools', exact: true })).toBeVisible();
  await expect(nav.getByRole('link', { name: 'Folders', exact: true })).toHaveCount(0);
  await expect(
    modeGroup.getByRole('button', { name: 'Advanced', exact: true })
  ).toHaveAttribute('aria-pressed', 'true');
  expect(mock.preferencePuts).toEqual([{ mode: 'advanced' }]);
});

test('an unset preference falls back to setup.defaultMode', async ({ page }) => {
  await mockShell(page, { completed: true, preferredMode: null, defaultMode: 'advanced' });
  await page.goto('/settings');
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();

  const nav = page.getByRole('navigation', { name: 'Main navigation' });
  await expect(nav.getByRole('link', { name: 'Pools', exact: true })).toBeVisible();
  await expect(nav.getByRole('link', { name: 'Folders', exact: true })).toHaveCount(0);
  const modeGroup = page.getByRole('group', { name: 'Interface mode' });
  await expect(
    modeGroup.getByRole('button', { name: 'Advanced', exact: true })
  ).toHaveAttribute('aria-pressed', 'true');
});

test('Settings can run the wizard again', async ({ page }) => {
  const mock = await mockShell(page, {
    completed: true,
    preferredMode: 'advanced',
    defaultMode: 'advanced'
  });
  await page.goto('/settings');
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();

  await page.getByRole('button', { name: 'Run setup again' }).click();
  await page.waitForURL((url) => url.pathname === '/setup');
  expect(mock.rerunCalls).toBe(1);
  await expect(page.getByRole('button', { name: 'Skip setup' })).toBeVisible();
});

test('a non-admin cannot see the Admin-only Run setup again action', async ({ page }) => {
  await mockShell(page, {
    completed: true,
    groups: 'naslos_users',
    username: 'member',
    preferredMode: 'easy',
    defaultMode: 'easy'
  });
  await page.goto('/settings');
  await expect(page.getByRole('group', { name: 'Interface mode' })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Run setup again' })).toHaveCount(0);
  await expect(page.getByText('Only an administrator can re-run setup.')).toBeVisible();
});

test('a non-admin setup-in-progress page refreshes on focus and releases without reload', async ({
  page
}) => {
  const mock = await mockShell(page, {
    completed: false,
    groups: 'naslos_users',
    username: 'member',
    preferredMode: 'easy',
    defaultMode: 'easy'
  });
  await page.goto('/settings');
  await expect(page.getByRole('heading', { name: 'Setup in progress', exact: true })).toBeVisible();

  mock.setCompleted(true);
  await page.evaluate(() => window.dispatchEvent(new Event('focus')));
  await expect(
    page.getByRole('heading', { name: 'Setup in progress', exact: true })
  ).toHaveCount(0);
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();
});

test('an unreadable identity is not treated as non-admin and the redirect recovers on focus', async ({
  page
}) => {
  const mock = await mockShell(page, {
    completed: false,
    identityAvailable: false,
    preferredMode: 'easy',
    defaultMode: 'easy'
  });
  await page.goto('/settings');
  await expect(page.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();
  await expect(
    page.getByRole('heading', { name: 'Setup in progress', exact: true })
  ).toHaveCount(0);

  mock.setIdentityAvailable(true);
  await page.evaluate(() => window.dispatchEvent(new Event('focus')));
  await page.waitForURL((url) => url.pathname === '/setup');
  await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toBeVisible();
});
