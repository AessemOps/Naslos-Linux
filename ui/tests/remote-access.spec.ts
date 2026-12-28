import { test, expect, type Page, type Route } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';

// Fully mocked Remote access UI (N5): the shared NetBird flow, setup wizard
// step 7, and the Advanced exposure selector. Every API response is answered
// by page.route, so this spec runs against the local `vite preview` build with
// no live node and no Authelia session.
// Run: npm run test:mocked

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'Remote access mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

function statusFixture(overrides: Record<string, any> = {}) {
  return {
    enabled: false,
    managementUrl: 'https://api.netbird.io:443',
    serviceState: 'absent',
    netbirdIp: null,
    connected: false,
    lastApply: null,
    lastPoll: null,
    setupKeyPending: false,
    cleanupFailed: false,
    managedDomain: null,
    managementHostname: null,
    dashboardUrl: null,
    rescueDashboardUrl: null,
    managementDns: null,
    managementRouteError: null,
    managementCertSanError: null,
    managementAutheliaError: null,
    ...overrides
  };
}

function connectedManaged(overrides: Record<string, any> = {}) {
  return statusFixture({
    enabled: true,
    serviceState: 'running',
    netbirdIp: '100.64.0.10',
    connected: true,
    lastApply: '2026-12-28T09:00:00Z',
    lastPoll: '2026-12-28T10:00:00Z',
    managedDomain: 'example.com',
    managementHostname: 'nas.example.com',
    dashboardUrl: 'https://nas.example.com',
    rescueDashboardUrl: 'https://100.64.0.10',
    managementDns: {
      fqdn: 'nas.example.com',
      target: '100.64.0.10',
      provider: 'ovh',
      zone: 'example.com',
      owned: true,
      status: 'ok'
    },
    ...overrides
  });
}

interface RemoteMockOptions {
  groups?: string;
  mode?: 'easy' | 'advanced';
  setup?: { completed: boolean; completedAt: string | null; steps: Record<string, string>; defaultMode: string };
  getStatuses?: any[];
  failGets?: number;
  holdGet?: (getNumber: number) => Promise<void> | undefined;
  putResult?: any;
  putFailure?: { status: number; error: string };
  deleteResult?: any;
  deleteFailure?: { status: number; error: string };
}

async function mockRemote(page: Page, options: RemoteMockOptions = {}) {
  const groups = options.groups ?? 'naslos_admins';
  const mode = options.mode ?? 'easy';
  const setupState = structuredClone(
    options.setup ?? {
      completed: true,
      completedAt: '2026-12-28T10:00:00Z',
      steps: {},
      defaultMode: mode
    }
  );
  const getStatuses = options.getStatuses ?? [statusFixture()];
  const requests: Array<{ method: string; path: string; url: string }> = [];
  const putBodies: any[] = [];
  const stepPuts: Array<{ step: string; status: string }> = [];
  let getCount = 0;
  let getCompleted = 0;
  let deleteCalls = 0;

  await page.route('**/api/**', async (route: Route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();
    requests.push({ method, path, url: request.url() });
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });

    if (path === '/api/auth/me') {
      return json({
        username: groups.includes('naslos_admins') ? 'admin' : 'member',
        groups,
        email: '',
        displayName: groups.includes('naslos_admins') ? 'Admin' : 'Member'
      });
    }
    if (path === '/api/setup/state') return json(setupState);
    if (path === '/api/account/preferences') {
      return json({ mode, defaultMode: setupState.defaultMode ?? mode, explicit: true });
    }
    if (path === '/api/apps/updates') return json({ count: 0, apps: [] });
    if (path === '/api/system/updates') {
      return json({ enabled: false, available: null, stepping: { allowed: false } });
    }
    if (path === '/api/dashboard') {
      return json({
        cpu: { usage: 5, cores: 4 },
        system: { hostname: 'test-node', uptime: 1000 },
        zfs: { pools: [], lockedDatasets: [] },
        updatedAt: '2026-12-28T10:00:00Z'
      });
    }
    if (path.startsWith('/api/setup/steps/') && method === 'PUT') {
      const step = decodeURIComponent(path.slice('/api/setup/steps/'.length));
      const body = request.postDataJSON() as { status: string };
      stepPuts.push({ step, status: body.status });
      setupState.steps = { ...setupState.steps, [step]: body.status };
      return json(setupState);
    }
    if (path === '/api/remote-access/netbird') {
      if (method === 'GET') {
        getCount += 1;
        if (options.failGets && getCount <= options.failGets) {
          await json({ error: 'Talos is unavailable' }, 503);
          getCompleted += 1;
          return;
        }
        const status = getStatuses[Math.min(getCount - 1, getStatuses.length - 1)];
        const hold = options.holdGet?.(getCount);
        if (hold) await hold;
        await json(status);
        getCompleted += 1;
        return;
      }
      if (method === 'PUT') {
        const body = request.postDataJSON() ?? {};
        putBodies.push(body);
        if (options.putFailure) return json({ error: options.putFailure.error }, options.putFailure.status);
        return json(options.putResult ?? statusFixture({ enabled: true, setupKeyPending: true }));
      }
      if (method === 'DELETE') {
        deleteCalls += 1;
        if (options.deleteFailure) return json({ error: options.deleteFailure.error }, options.deleteFailure.status);
        return json(options.deleteResult ?? statusFixture());
      }
    }
    return json({});
  });

  return {
    requests,
    putBodies,
    stepPuts,
    getCalls: () => getCount,
    getCompleted: () => getCompleted,
    deleteCalls: () => deleteCalls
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

test('Remote access page is reachable from both Easy and Advanced navigation', async ({ page }) => {
  for (const mode of ['easy', 'advanced'] as const) {
    await page.unrouteAll();
    await mockRemote(page, { mode, getStatuses: [statusFixture()] });
    await page.goto('/remote-access');
    await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
    const nav = page.getByRole('navigation', { name: 'Main navigation' });
    await expect(nav.getByRole('link', { name: 'Remote access', exact: true })).toHaveAttribute(
      'href',
      '/remote-access'
    );
    await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  }
});

test('not set up guides account, setup key and policy, then polls pending to a managed dashboard', async ({
  page
}) => {
  const pending = statusFixture({
    enabled: true,
    serviceState: 'running',
    setupKeyPending: true,
    lastApply: '2026-12-28T09:00:00Z',
    lastPoll: '2026-12-28T09:00:01Z'
  });
  const connected = connectedManaged();
  const mock = await mockRemote(page, {
    mode: 'advanced',
    getStatuses: [statusFixture(), pending, connected],
    putResult: pending
  });

  await page.goto('/remote-access');
  await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');

  await expect(page.getByRole('link', { name: 'Create a free NetBird account' })).toHaveAttribute(
    'href',
    'https://app.netbird.io'
  );
  await expect(page.getByRole('link', { name: 'netbird.io', exact: true })).toHaveAttribute(
    'href',
    'https://netbird.io'
  );
  const policy = page.getByTestId('remote-access-policy');
  await expect(policy).toContainText('Never use the built-in');
  await expect(policy).toContainText('All');
  await expect(policy).toContainText('naslos');
  await expect(policy).toContainText('TCP');
  await expect(policy).toContainText('443');
  await expect(policy).toContainText('50000');
  await expect(page.getByTestId('remote-access-connect')).toContainText('one-off or limited-use');

  const keyInput = page.getByLabel('Setup key');
  await expect(keyInput).toHaveAttribute('type', 'password');
  const key = 'nb-oneoff-test-key';
  await keyInput.fill(key);
  await page.getByRole('button', { name: 'Connect', exact: true }).click();

  await expect.poll(() => mock.putBodies.length).toBe(1);
  expect(mock.putBodies[0]).toEqual({ setupKey: key });
  await expect(page.getByTestId('remote-access-pending')).toBeVisible();
  await expect(page.getByTestId('remote-access-pending')).toContainText('Connecting…');
  await expect(page.getByTestId('remote-access-pending')).toContainText('no reboot is required');
  await expect(page.locator('body')).not.toContainText(key);
  await expect(page.getByTestId('remote-access-form')).toHaveCount(0);
  expect(new URL(page.url()).search).toBe('');
  expect(decodeURIComponent(page.url())).not.toContain(key);

  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected', { timeout: 10_000 });
  await expect(page.getByTestId('remote-access-ip')).toHaveText('100.64.0.10');
  const dashboard = page.getByTestId('remote-access-dashboard-url');
  await expect(dashboard).toHaveAttribute('href', 'https://nas.example.com');
  await expect(dashboard).toHaveText('https://nas.example.com');
  await expect(page.getByTestId('remote-access-talos-address')).toHaveText('100.64.0.10:50000');
  await expect(page.getByTestId('remote-access-devices')).toContainText('Add a phone or laptop');
  await expect(page.getByRole('link', { name: 'netbird.io/download' })).toHaveAttribute(
    'href',
    'https://netbird.io/download'
  );
  const notes = page.getByTestId('remote-access-notes');
  await expect(notes).toContainText('setup key is removed');
  await expect(notes).toContainText('NetBird API token');
  await expect(notes).toContainText('does not require a NAS restart');
  expect((await page.locator('body').innerText()).toLowerCase()).not.toMatch(
    /(requires?|must|need) a reboot/
  );
});

test('a self-hosted management URL is https-only and sends the private-network opt-in when checked', async ({
  page
}) => {
  const connected = connectedManaged({ managementUrl: 'https://netbird.example.com' });
  const mock = await mockRemote(page, {
    getStatuses: [statusFixture()],
    putResult: connected
  });
  await page.goto('/remote-access');
  const keyInput = page.getByLabel('Setup key');
  const urlInput = page.getByLabel('Management URL (optional)');
  const allow = page.getByTestId('remote-access-allow-private');

  await keyInput.fill('nb-first-key');
  await urlInput.fill('http://netbird.example.com');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByTestId('remote-access-error')).toContainText(
    'Management URL must start with https://'
  );
  expect(mock.putBodies).toHaveLength(0);
  await expect(keyInput).toHaveValue('');
  await expect(page.locator('body')).not.toContainText('nb-first-key');

  await keyInput.fill('nb-second-key');
  await urlInput.fill('https://netbird.example.com');
  await expect(allow).not.toBeChecked();
  await allow.check();
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect.poll(() => mock.putBodies.length).toBe(1);
  expect(mock.putBodies[0]).toEqual({
    setupKey: 'nb-second-key',
    managementUrl: 'https://netbird.example.com',
    allowPrivateManagementUrl: true
  });
  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');
});

test('connected without a managed domain shows the raw-IP rescue caveat and Talos API address', async ({
  page
}) => {
  const rescue = statusFixture({
    enabled: true,
    serviceState: 'running',
    netbirdIp: '100.64.7.9',
    connected: true,
    lastApply: '2026-12-28T09:00:00Z',
    lastPoll: '2026-12-28T10:00:00Z',
    managedDomain: null,
    managementHostname: null,
    dashboardUrl: 'https://100.64.7.9',
    rescueDashboardUrl: 'https://100.64.7.9'
  });
  await mockRemote(page, { getStatuses: [rescue] });
  await page.goto('/remote-access');

  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');
  await expect(page.getByTestId('remote-access-dashboard-url')).toHaveAttribute(
    'href',
    'https://100.64.7.9'
  );
  const caveat = page.getByTestId('remote-access-rescue-caveat');
  await expect(caveat).toContainText('no managed domain');
  await expect(caveat).toContainText('certificate warning');
  await expect(caveat).toContainText('exact-host rule');
  await expect(page.getByTestId('remote-access-talos-address')).toHaveText('100.64.7.9:50000');
  await expect(page.getByTestId('remote-access-devices')).toContainText('raw NetBird IP URL');
  await expect(page.getByTestId('remote-access-devices')).toContainText('100.64.7.9:50000');
});

test('status surfaces management DNS, route, certSAN, Authelia errors and setupKeyPending', async ({
  page
}) => {
  const broken = connectedManaged({
    setupKeyPending: true,
    managementDns: {
      fqdn: 'nas.example.com',
      status: 'error',
      error: 'DNS provider rejected the record'
    },
    managementRouteError: 'route apply failed',
    managementCertSanError: 'certSAN patch failed',
    managementAutheliaError: 'authelia sync failed'
  });
  await mockRemote(page, { getStatuses: [broken] });
  await page.goto('/remote-access');

  await expect(page.getByTestId('remote-access-key-pending')).toContainText(
    'setup key is still being removed'
  );
  const errors = page.getByTestId('remote-access-errors');
  await expect(errors).toContainText('DNS provider rejected the record');
  await expect(errors).toContainText('route apply failed');
  await expect(errors).toContainText('certSAN patch failed');
  await expect(errors).toContainText('authelia sync failed');
  await expect(page.getByTestId('remote-access-last-poll')).toBeVisible();
});

test('a load failure can be retried and a PUT failure is shown without echoing the key', async ({
  page
}) => {
  const mock = await mockRemote(page, {
    failGets: 1,
    getStatuses: [statusFixture()],
    putFailure: { status: 400, error: 'invalid setup key' }
  });
  await page.goto('/remote-access');
  await expect(page.getByRole('alert')).toContainText('Talos is unavailable');
  await page.getByRole('button', { name: 'Retry', exact: true }).click();
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');

  const keyInput = page.getByLabel('Setup key');
  await keyInput.fill('nb-bad-key');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByTestId('remote-access-error')).toContainText('invalid setup key');
  await expect(keyInput).toHaveValue('');
  await expect(page.locator('body')).not.toContainText('nb-bad-key');
  expect(mock.putBodies).toEqual([{ setupKey: 'nb-bad-key' }]);
});

test('setupKeyPending without an active poll does not hide the Connect form', async ({
  page
}) => {
  const pending = statusFixture({
    enabled: true,
    serviceState: 'running',
    setupKeyPending: true
  });
  const cleanupPending = statusFixture({
    enabled: false,
    serviceState: 'absent',
    setupKeyPending: true
  });
  const mock = await mockRemote(page, {
    getStatuses: [cleanupPending, cleanupPending],
    putResult: pending
  });
  await page.goto('/remote-access');

  // Leftover setup-key cleanup on a disabled node must not render the
  // pending "Connecting..." dead-end (or hide the Connect form).
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-key-pending')).toBeVisible();
  await expect(page.getByTestId('remote-access-form')).toBeVisible();
  await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Clear cleanup', exact: true })).toBeVisible();

  // If a poll comes back disabled with setupKeyPending still set, polling
  // stops and the Connect form returns instead of staying stuck.
  await page.getByLabel('Setup key').fill('nb-cleanup-key');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByTestId('remote-access-pending')).toBeVisible();
  await expect.poll(() => mock.getCalls()).toBe(2);
  await expect(page.getByTestId('remote-access-form')).toBeVisible({ timeout: 5000 });
  await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-key-pending')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Clear cleanup', exact: true })).toBeVisible();
});

test('a Disconnect result is not overwritten by an in-flight status poll', async ({ page }) => {
  const pending = statusFixture({
    enabled: true,
    serviceState: 'running',
    setupKeyPending: true
  });
  let signalStarted!: () => void;
  const pollStarted = new Promise<void>((resolve) => {
    signalStarted = resolve;
  });
  let releasePoll!: () => void;
  const pollGate = new Promise<void>((resolve) => {
    releasePoll = resolve;
  });
  const mock = await mockRemote(page, {
    getStatuses: [statusFixture(), connectedManaged()],
    holdGet: (getNumber) => {
      if (getNumber === 2) {
        signalStarted();
        return pollGate;
      }
      return undefined;
    },
    putResult: pending
  });
  await page.goto('/remote-access');
  await page.getByLabel('Setup key').fill('nb-race-key');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByTestId('remote-access-pending')).toBeVisible();
  await pollStarted;

  await page.getByRole('button', { name: 'Disconnect', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Disconnect', exact: true }).click();
  await expect.poll(() => mock.deleteCalls()).toBe(1);
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-notice')).toContainText(
    'Remote access is disconnected'
  );

  releasePoll();
  await expect.poll(() => mock.getCompleted()).toBe(2);
  await page.waitForTimeout(50);
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-notice')).toContainText(
    'Remote access is disconnected'
  );
  await expect(page.getByTestId('remote-access-connect')).toBeVisible();
  await expect(page.getByTestId('remote-access-dashboard')).toHaveCount(0);
});

test('disabled status with stale live fields renders Not set up and keeps Connect visible', async ({
  page
}) => {
  const stale = statusFixture({
    enabled: false,
    serviceState: 'running',
    connected: true,
    netbirdIp: '100.64.0.10',
    lastPoll: '2026-12-28T10:00:00Z',
    managedDomain: 'example.com',
    managementHostname: 'nas.example.com',
    dashboardUrl: 'https://nas.example.com',
    rescueDashboardUrl: 'https://100.64.0.10'
  });
  await mockRemote(page, { getStatuses: [stale] });
  await page.goto('/remote-access');

  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-connect')).toBeVisible();
  await expect(page.getByTestId('remote-access-dashboard')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-devices')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-ip')).toHaveText('Not assigned yet');
  await expect(page.getByRole('button', { name: 'Disconnect', exact: true })).toHaveCount(0);
});

test('enabled but disconnected status shows Disconnected with the reconnect form', async ({
  page
}) => {
  const disconnected = statusFixture({
    enabled: true,
    serviceState: 'stopped',
    connected: false,
    netbirdIp: null,
    lastApply: '2026-12-28T09:00:00Z',
    lastPoll: '2026-12-28T10:00:00Z'
  });
  await mockRemote(page, { getStatuses: [disconnected] });
  await page.goto('/remote-access');

  await expect(page.getByTestId('remote-access-state')).toHaveText('Disconnected');
  await expect(page.getByRole('button', { name: 'Disconnect', exact: true })).toBeVisible();
  await expect(page.getByTestId('remote-access-connect')).toBeVisible();
  await expect(page.getByTestId('remote-access-connect')).toContainText(
    'Paste a fresh setup key'
  );
  await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);
});

test('disabled failed cleanup exposes Clear cleanup, surfaces the PUT 409 and recovers on DELETE', async ({
  page
}) => {
  const failed = statusFixture({
    enabled: false,
    serviceState: 'absent',
    setupKeyPending: true,
    cleanupFailed: true
  });
  const mock = await mockRemote(page, {
    getStatuses: [failed],
    putFailure: {
      status: 409,
      error: 'a previous remote access cleanup failed; DELETE /api/remote-access/netbird clears it'
    },
    deleteResult: statusFixture()
  });
  await page.goto('/remote-access');
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-cleanup-failed')).toContainText(
    'previous remote access cleanup failed'
  );
  await expect(page.getByTestId('remote-access-key-pending')).toContainText('Clear cleanup');
  const clear = page.getByRole('button', { name: 'Clear cleanup', exact: true });
  await expect(clear).toBeVisible();

  await page.getByLabel('Setup key').fill('nb-stuck-key');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByTestId('remote-access-error')).toContainText(
    'previous remote access cleanup failed'
  );
  expect(mock.putBodies).toEqual([{ setupKey: 'nb-stuck-key' }]);

  await clear.click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Clear remote access cleanup?' })).toBeVisible();
  await dialog.getByRole('button', { name: 'Clear cleanup', exact: true }).click();
  await expect.poll(() => mock.deleteCalls()).toBe(1);
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-notice')).toContainText(
    'Remote access cleanup cleared'
  );
  await expect(page.getByTestId('remote-access-cleanup-failed')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-key-pending')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-connect')).toBeVisible();
});

test('enabled failed cleanup shows Clear cleanup without polling for connected and disconnected states', async ({
  page
}) => {
  for (const live of [true, false] as const) {
    await page.unrouteAll();
    const failed = statusFixture({
      enabled: true,
      serviceState: live ? 'running' : 'stopped',
      connected: live,
      netbirdIp: live ? '100.64.0.10' : null,
      lastApply: '2026-12-28T09:00:00Z',
      lastPoll: '2026-12-28T10:00:00Z',
      setupKeyPending: true,
      cleanupFailed: true,
      managedDomain: live ? 'example.com' : null,
      managementHostname: live ? 'nas.example.com' : null,
      dashboardUrl: live ? 'https://nas.example.com' : null,
      rescueDashboardUrl: live ? 'https://100.64.0.10' : null
    });
    const mock = await mockRemote(page, {
      getStatuses: [failed],
      putFailure: {
        status: 409,
        error:
          'a previous remote access cleanup failed; DELETE /api/remote-access/netbird clears it'
      },
      deleteResult: statusFixture()
    });
    await page.goto('/remote-access');
    await expect(page.getByTestId('remote-access-state')).toHaveText(
      live ? 'Connected' : 'Disconnected'
    );
    await expect(page.getByTestId('remote-access-cleanup-failed')).toContainText(
      'previous remote access cleanup failed'
    );
    await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);
    const clear = page.getByRole('button', { name: 'Clear cleanup', exact: true });
    await expect(clear).toBeVisible();
    await expect(page.getByRole('button', { name: 'Disconnect', exact: true })).toHaveCount(0);

    // Wait past one poll interval: a terminal failed cleanup must not show a
    // "Connecting…" state or auto-poll.
    await page.waitForTimeout(1700);
    expect(mock.getCalls()).toBe(1);
    await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);

    if (!live) {
      // The disconnected state still shows the Connect form; PUT is refused
      // with the cleanup 409 until DELETE clears the Failed record.
      const key = 'nb-enabled-cleanup-key';
      await page.getByLabel('Setup key').fill(key);
      await page.getByRole('button', { name: 'Connect', exact: true }).click();
      await expect(page.getByTestId('remote-access-error')).toContainText(
        'previous remote access cleanup failed'
      );
      expect(mock.putBodies).toEqual([{ setupKey: key }]);
    }

    await clear.click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('heading', { name: 'Clear remote access cleanup?' })).toBeVisible();
    await expect(dialog).toContainText('stops the local NetBird client');
    await expect(dialog).not.toContainText('already disabled');
    await dialog.getByRole('button', { name: 'Clear cleanup', exact: true }).click();
    await expect.poll(() => mock.deleteCalls()).toBe(1);
    await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
    await expect(page.getByTestId('remote-access-cleanup-failed')).toHaveCount(0);
    await expect(page.getByTestId('remote-access-key-pending')).toHaveCount(0);
    await expect(page.getByTestId('remote-access-connect')).toBeVisible();
    await expect(page.getByTestId('remote-access-notice')).toContainText(
      'Remote access cleanup cleared'
    );
  }
});

test('connected setupKeyPending keeps a bounded poll until the key banner clears', async ({
  page
}) => {
  const connectedPending = connectedManaged({ setupKeyPending: true });
  const cleared = connectedManaged({ setupKeyPending: false });

  let mock = await mockRemote(page, { getStatuses: [connectedPending, cleared] });
  await page.goto('/remote-access');
  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');
  await expect(page.getByTestId('remote-access-dashboard-url')).toBeVisible();
  await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-key-pending')).toBeVisible();
  await expect(page.getByTestId('remote-access-key-pending')).toHaveCount(0, { timeout: 6000 });
  expect(mock.getCalls()).toBe(2);

  await page.unrouteAll();
  mock = await mockRemote(page, {
    getStatuses: [statusFixture(), connectedPending, cleared],
    putResult: connectedPending
  });
  await page.goto('/remote-access');
  await page.getByLabel('Setup key').fill('nb-connected-key');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');
  await expect(page.getByTestId('remote-access-pending')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-key-pending')).toBeVisible();
  await expect(page.getByTestId('remote-access-key-pending')).toHaveCount(0, { timeout: 8000 });
  expect(mock.getCalls()).toBe(3);
});

test('a valid self-hosted management URL omits the private-network opt-in when unchecked', async ({
  page
}) => {
  const connected = connectedManaged({ managementUrl: 'https://netbird.example.com' });
  const mock = await mockRemote(page, {
    getStatuses: [statusFixture()],
    putResult: connected
  });
  await page.goto('/remote-access');
  await page.getByLabel('Setup key').fill('nb-unchecked-key');
  await page.getByLabel('Management URL (optional)').fill('https://netbird.example.com');
  await expect(page.getByTestId('remote-access-allow-private')).not.toBeChecked();
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect.poll(() => mock.putBodies.length).toBe(1);
  expect(mock.putBodies[0]).toEqual({
    setupKey: 'nb-unchecked-key',
    managementUrl: 'https://netbird.example.com'
  });
  expect('allowPrivateManagementUrl' in mock.putBodies[0]).toBe(false);
});

test('Disconnect asks for confirmation and returns to not set up', async ({ page }) => {
  const teardown = statusFixture({
    enabled: false,
    serviceState: 'running',
    connected: true,
    netbirdIp: '100.64.0.10',
    managedDomain: 'example.com',
    managementHostname: 'nas.example.com',
    dashboardUrl: 'https://nas.example.com',
    rescueDashboardUrl: 'https://100.64.0.10'
  });
  const mock = await mockRemote(page, {
    getStatuses: [connectedManaged()],
    deleteResult: teardown
  });
  await page.goto('/remote-access');
  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');

  await page.getByRole('button', { name: 'Disconnect', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Disconnect remote access?' })).toBeVisible();
  await expect(dialog).toContainText('NetBird API token');
  await dialog.getByRole('button', { name: 'Cancel', exact: true }).click();
  expect(mock.deleteCalls()).toBe(0);
  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');

  await page.getByRole('button', { name: 'Disconnect', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Disconnect', exact: true }).click();
  await expect.poll(() => mock.deleteCalls()).toBe(1);
  await expect(page.getByTestId('remote-access-state')).toHaveText('Not set up');
  await expect(page.getByTestId('remote-access-notice')).toContainText(
    'Remote access is disconnected'
  );
  await expect(page.getByTestId('remote-access-connect')).toBeVisible();
  await expect(page.getByTestId('remote-access-dashboard')).toHaveCount(0);
  await expect(page.getByTestId('remote-access-devices')).toHaveCount(0);
});

test('a non-admin sees an admin-only message and no action calls the API', async ({ page }) => {
  const mock = await mockRemote(page, { groups: 'naslos_users', mode: 'easy' });
  await page.goto('/remote-access');
  const adminOnly = page.getByTestId('remote-access-admin-only');
  await expect(adminOnly).toBeVisible();
  await expect(adminOnly).toContainText('Admin only');
  await expect(page.getByTestId('remote-access-form')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Connect', exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Disconnect', exact: true })).toHaveCount(0);
  expect(mock.requests.filter((request) => request.path === '/api/remote-access/netbird')).toEqual([]);
});

test('setup wizard step 7 shares the guided flow and remains resumable and skippable', async ({
  page
}) => {
  const mock = await mockRemote(page, {
    mode: 'easy',
    setup: {
      completed: false,
      completedAt: null,
      steps: {
        welcome: 'done',
        server: 'done',
        storage: 'done',
        folders: 'done',
        people: 'done',
        alerts: 'done'
      },
      defaultMode: 'easy'
    },
    getStatuses: [statusFixture()],
    putResult: connectedManaged()
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
  await expect(page.getByTestId('remote-access-flow')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Create a free NetBird account' })).toBeVisible();
  await expect(page.getByLabel('Setup key')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Skip this step' })).toBeVisible();

  await page.reload();
  await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
  await expect(page.getByLabel('Setup key')).toBeVisible();

  await page.getByLabel('Setup key').fill('nb-wizard-key');
  await page.getByRole('button', { name: 'Connect', exact: true }).click();
  await expect.poll(() => mock.putBodies.length).toBe(1);
  expect(mock.putBodies[0]).toEqual({ setupKey: 'nb-wizard-key' });
  await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');

  await page.getByRole('button', { name: 'Skip this step' }).click();
  await expect(page.getByRole('heading', { name: 'Backup', exact: true })).toBeVisible();
  expect(mock.stepPuts).toEqual([{ step: 'remote', status: 'skipped' }]);
});

function catalogEntry() {
  return {
    name: 'jellyfin',
    displayName: 'Jellyfin',
    description: 'Media server for the household.',
    category: 'media',
    source: 'official',
    channel: 'Prod',
    channels: ['Prod'],
    version: '1.0.0',
    icon: 'J',
    iconUrl: '',
    chart: 'jellyfin',
    chartPath: 'apps/jellyfin',
    tags: []
  };
}

function catalogDetail(exposure: Record<string, any>) {
  return {
    ...catalogEntry(),
    schema: { type: 'object', properties: {}, required: [] },
    defaultValues: {},
    services: [{ name: 'main', port: 8096, scheme: 'http' }],
    exposure: {
      subdomain: 'jellyfin',
      tls: true,
      auth: true,
      localOnly: false,
      internet: true,
      ...exposure
    },
    privileged: false
  };
}

function installedApp(exposure: Record<string, any>) {
  return {
    name: 'jellyfin',
    namespace: 'naslos-app-1',
    chart: 'jellyfin',
    status: 'running',
    url: '',
    orphaned: false,
    description: 'Media server for the household.',
    chartVersion: '1.0.0',
    source: 'official',
    channel: 'Prod',
    values: {},
    exposure: {
      subdomain: 'jellyfin',
      tls: true,
      auth: true,
      localOnly: false,
      internet: true,
      ...exposure
    },
    displayName: 'Jellyfin',
    icon: 'J',
    iconUrl: '',
    installedVersion: '1.0.0',
    latestVersion: '1.0.0',
    latestSource: 'official',
    latestChannel: 'Prod',
    updateAvailable: false
  };
}

interface AppMockOptions {
  catalogExposure?: Record<string, any>;
  installedExposure?: Record<string, any>;
  remoteStatus?: any;
}

async function mockAdvancedApps(page: Page, options: AppMockOptions = {}) {
  const exposure = options.catalogExposure ?? {
    levels: ['local', 'private', 'public']
  };
  const installedExposure = options.installedExposure ?? {
    levels: ['local', 'private', 'public'],
    level: 'local',
    localOnly: true
  };
  const remoteStatus = options.remoteStatus ?? connectedManaged();
  const exposurePuts: any[] = [];
  const appPosts: any[] = [];

  await page.route('**/api/**', async (route: Route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const method = request.method();
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });

    if (path === '/api/auth/me') {
      return json({ username: 'admin', groups: 'naslos_admins', email: '', displayName: 'Admin' });
    }
    if (path === '/api/setup/state') {
      return json({
        completed: true,
        completedAt: '2026-12-28T10:00:00Z',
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
    if (path === '/api/catalog') return json([catalogEntry()]);
    if (path === '/api/catalog/jellyfin') return json(catalogDetail(exposure));
    if (path === '/api/domains') {
      return json({
        baseDomain: 'example.com',
        domains: [{ baseDomain: 'example.com' }],
        selectableDomains: ['example.com'],
        ssoDomains: ['example.com']
      });
    }
    if (path === '/api/datasets/registry') return json([]);
    if (path === '/api/volumes/zfs') return json([{ name: 'tank' }]);
    if (path === '/api/remote-access/netbird' && method === 'GET') return json(remoteStatus);
    if (path === '/api/apps' && method === 'GET') return json([installedApp(installedExposure)]);
    if (path === '/api/apps' && method === 'POST') {
      appPosts.push(request.postDataJSON());
      return json({ jobId: 'job-1', state: 'running' }, 202);
    }
    if (path === '/api/apps/usage') {
      return json({ available: false, sampledAt: '', error: '', apps: [] });
    }
    if (path === '/api/apps/namespaces') {
      return json({
        baseline: { provisioned: 4, limit: 4, used: 1, available: 3 },
        privileged: { provisioned: 1, limit: 1, used: 0, available: 1 }
      });
    }
    if (path === '/api/apps/jobs') return json({ jobs: [] });
    if (path === '/api/apps/jobs/job-1') {
      return json({
        id: 'job-1',
        kind: 'install',
        app: 'jellyfin',
        state: 'succeeded',
        stage: 'done',
        startedAt: '2026-12-28T10:00:00Z',
        finishedAt: '2026-12-28T10:01:00Z'
      });
    }
    if (path === '/api/apps/jellyfin/exposure' && method === 'GET') {
      return json({
        exposure: installedApp(installedExposure).exposure,
        levels: installedExposure.levels,
        baseDomain: 'example.com',
        primaryDomain: 'example.com',
        selectableDomains: ['example.com'],
        ssoDomains: ['example.com'],
        authAllowed: true
      });
    }
    if (path === '/api/apps/jellyfin/exposure' && method === 'PUT') {
      exposurePuts.push(request.postDataJSON());
      return json({ status: 'ok' });
    }
    if (path === '/api/apps/jellyfin/services') {
      return json([{ name: 'main', port: 8096, scheme: 'http' }]);
    }
    if (path === '/api/apps/jellyfin/pods') return json({ namespace: 'naslos-app-1', pods: [] });
    if (path === '/api/apps/jellyfin/quota') return json({ available: false });
    return json({});
  });

  return { exposurePuts, appPosts };
}

async function openAdvancedInstallExposure(page: Page) {
  await page.goto('/apps');
  await page.getByRole('button', { name: 'Catalog', exact: true }).click();
  await page.getByRole('button', { name: 'Install Jellyfin', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Jellyfin', exact: true })).toBeVisible();
  await dialog.getByRole('button', { name: 'Exposure →', exact: true }).click();
  await expect(dialog.locator('#exposure-level')).toBeVisible();
  return dialog;
}

async function openAdvancedConfigureExposure(page: Page) {
  await page.goto('/apps');
  await expect(page.getByText('Loading installed apps...')).toBeHidden({ timeout: 10_000 });
  await page.getByRole('button', { name: 'Open Jellyfin details', exact: true }).click();
  await page.getByRole('button', { name: 'Exposure', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Exposure — jellyfin' })).toBeVisible();
  await expect(dialog.locator('#exposure-level')).toBeVisible();
  return dialog;
}

test('Advanced install exposure uses plain labels and gates Private by capability and Remote access state', async ({
  page
}) => {
  await mockAdvancedApps(page, {
    catalogExposure: {},
    remoteStatus: connectedManaged()
  });
  let dialog = await openAdvancedInstallExposure(page);
  let select = dialog.locator('#exposure-level');
  await expect(select.locator('option')).toHaveText([
    'Only at home',
    'Home + my devices',
    'Anyone on the Internet'
  ]);
  await expect(select.locator('option[value="private"]')).toBeDisabled();
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText('Needs Remote access');

  await page.unrouteAll();
  await mockAdvancedApps(page, {
    catalogExposure: { levels: ['local', 'private', 'public'] },
    remoteStatus: statusFixture()
  });
  dialog = await openAdvancedInstallExposure(page);
  select = dialog.locator('#exposure-level');
  await expect(select.locator('option[value="private"]')).toBeDisabled();
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'Remote access is not connected'
  );
  await expect(dialog.getByRole('link', { name: 'Open Remote access' })).toHaveAttribute(
    'href',
    '/remote-access'
  );

  await page.unrouteAll();
  await mockAdvancedApps(page, {
    catalogExposure: { levels: ['local', 'private', 'public'] },
    remoteStatus: connectedManaged({ managedDomain: null, managementHostname: null, dashboardUrl: 'https://100.64.0.10' })
  });
  dialog = await openAdvancedInstallExposure(page);
  select = dialog.locator('#exposure-level');
  await expect(select.locator('option[value="private"]')).toBeDisabled();
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'No managed domain is configured'
  );
  await expect(dialog.getByRole('link', { name: 'Add a managed domain' })).toHaveAttribute(
    'href',
    '/domains'
  );

  await page.unrouteAll();
  await mockAdvancedApps(page, {
    catalogExposure: { levels: ['local', 'private', 'public'] },
    remoteStatus: connectedManaged()
  });
  dialog = await openAdvancedInstallExposure(page);
  select = dialog.locator('#exposure-level');
  await expect(select.locator('option[value="private"]')).toBeEnabled();
  await select.selectOption('private');
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'jellyfin.example.com'
  );
});

test('Advanced configure exposure gates Private by Remote access state and saves level private', async ({
  page
}) => {
  await mockAdvancedApps(page, {
    installedExposure: { levels: ['local', 'private', 'public'], level: 'local', localOnly: true },
    remoteStatus: statusFixture()
  });
  let dialog = await openAdvancedConfigureExposure(page);
  await expect(dialog.locator('#exposure-level option[value="private"]')).toBeDisabled();
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'Remote access is not connected'
  );

  await page.unrouteAll();
  const mock = await mockAdvancedApps(page, {
    installedExposure: { levels: ['local', 'private', 'public'], level: 'local', localOnly: true },
    remoteStatus: connectedManaged()
  });
  dialog = await openAdvancedConfigureExposure(page);
  const select = dialog.locator('#exposure-level');
  await expect(select.locator('option')).toHaveText([
    'Only at home',
    'Home + my devices',
    'Anyone on the Internet'
  ]);
  await expect(select.locator('option[value="private"]')).toBeEnabled();
  await select.selectOption('private');
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'jellyfin.example.com'
  );
  await dialog.getByRole('button', { name: 'Save', exact: true }).click();
  await expect.poll(() => mock.exposurePuts.length).toBe(1);
  expect(mock.exposurePuts[0].exposure).toMatchObject({
    subdomain: 'jellyfin',
    tls: true,
    auth: true,
    level: 'private',
    localOnly: false
  });
  await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('Advanced install exposure falls back from Private to Only at home when TLS is turned off', async ({
  page
}) => {
  const mock = await mockAdvancedApps(page, {
    catalogExposure: { levels: ['local', 'private', 'public'] },
    remoteStatus: connectedManaged()
  });
  const dialog = await openAdvancedInstallExposure(page);
  const select = dialog.locator('#exposure-level');
  await select.selectOption('private');
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'jellyfin.example.com'
  );

  await dialog.getByRole('checkbox', { name: /^TLS/ }).uncheck();
  await expect(select.locator('option[value="private"]')).toBeDisabled();
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText('requires TLS');
  await expect(select).toHaveValue('local');
  await expect(dialog.getByRole('checkbox', { name: /Local network only/ })).toBeChecked();

  await dialog.getByRole('button', { name: 'Review →', exact: true }).click();
  await dialog.getByRole('button', { name: 'Confirm →', exact: true }).click();
  await dialog
    .getByRole('checkbox', { name: /I have reviewed the source and confirm this install/ })
    .check();
  await dialog.getByRole('checkbox', { name: /reachable without encryption/ }).check();
  await dialog.getByRole('button', { name: 'Install', exact: true }).click();
  await expect.poll(() => mock.appPosts.length).toBe(1);
  expect(mock.appPosts[0].exposure).toMatchObject({
    level: 'local',
    tls: false,
    localOnly: true
  });
  expect(mock.appPosts[0].exposure.level).not.toBe('private');
});

test('Advanced configure exposure falls back from Private to Only at home when TLS is turned off', async ({
  page
}) => {
  const mock = await mockAdvancedApps(page, {
    installedExposure: { levels: ['local', 'private', 'public'], level: 'local', localOnly: true },
    remoteStatus: connectedManaged()
  });
  const dialog = await openAdvancedConfigureExposure(page);
  const select = dialog.locator('#exposure-level');
  await select.selectOption('private');
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText(
    'jellyfin.example.com'
  );

  await dialog.getByRole('checkbox', { name: /^TLS/ }).uncheck();
  await expect(select.locator('option[value="private"]')).toBeDisabled();
  await expect(dialog.getByTestId('exposure-private-guidance')).toContainText('requires TLS');
  await expect(select).toHaveValue('local');
  await expect(dialog.getByRole('checkbox', { name: /Local network only/ })).toBeChecked();
  await dialog.getByRole('checkbox', { name: /reachable without encryption/ }).check();
  await dialog.getByRole('button', { name: 'Save', exact: true }).click();
  await expect.poll(() => mock.exposurePuts.length).toBe(1);
  expect(mock.exposurePuts[0].exposure).toMatchObject({
    level: 'local',
    tls: false,
    localOnly: true
  });
  expect(mock.exposurePuts[0].exposure.level).not.toBe('private');
});

for (const theme of ['dark', 'light'] as const) {
  test(`Remote access page is axe-clean in the ${theme} theme`, async ({ page }) => {
    await page.addInitScript((value) => {
      try {
        localStorage.setItem('naslos:theme', value);
      } catch {
        // Storage unavailable: the default theme applies.
      }
    }, theme);
    await mockRemote(page, {
      mode: 'easy',
      getStatuses: [statusFixture(), connectedManaged()]
    });
    await page.goto('/remote-access');
    await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
    await expectAxeClean(page, `remote access not set up (${theme} theme)`);

    await page.unrouteAll();
    await mockRemote(page, { mode: 'easy', getStatuses: [connectedManaged()] });
    await page.goto('/remote-access');
    await expect(page.getByTestId('remote-access-state')).toHaveText('Connected');
    await expectAxeClean(page, `remote access connected (${theme} theme)`);
  });
}
