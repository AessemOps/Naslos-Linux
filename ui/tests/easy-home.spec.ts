import { test, expect, type Page } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';

// Fully mocked Easy Home (FR-EASY-20). Every API response is answered by
// page.route, so this spec runs against the local `vite preview` build with no
// live node and no Authelia session.
// Run: npm run test:mocked

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'Easy Home mocks require the local vite preview');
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

const healthyDashboard = {
  cpu: { usage: 5, cores: 4 },
  memory: { usage: 20, total: 16_000_000_000, used: 3_000_000_000, available: 13_000_000_000 },
  disk: { usage: 20, total: 1_000_000_000_000, used: 200_000_000_000, free: 800_000_000_000 },
  zfs: {
    poolCount: 1,
    pools: [
      {
        name: 'tank',
        health: 'ONLINE',
        size: 4_000_000_000_000,
        alloc: 1_000_000_000_000,
        free: 3_000_000_000_000,
        usagePercent: 25
      }
    ],
    lockedDatasets: []
  },
  system: { hostname: 'test-node', uptime: 1000 },
  updatedAt: '2026-12-18T10:00:00Z'
};

const idleUps = {
  enabled: false,
  configured: false,
  connected: false,
  upsName: '',
  status: '',
  onBattery: false,
  lowBattery: false,
  phase: 'disabled',
  shuttingDown: false,
  lastError: '',
  updatedAt: 0
};

interface HomeData {
  dashboard: any;
  ups: any;
  buddyJobs: any;
  cloudJobs: any;
  replicationJobs: any;
  updates: any;
  notifications: any;
  webhook: any;
  smtp: any;
  syslog: any;
  remoteAccess: any;
}

function defaultData(): HomeData {
  return {
    dashboard: healthyDashboard,
    ups: idleUps,
    buddyJobs: { jobs: [] },
    cloudJobs: { jobs: [] },
    replicationJobs: { jobs: [] },
    updates: {
      enabled: true,
      current: '0.7.89',
      checkedAt: '2026-12-18T09:30:00Z',
      available: null,
      blocked: 'no newer release',
      stepping: { allowed: false, reason: '' }
    },
    notifications: { enabled: false },
    webhook: { enabled: false },
    smtp: { enabled: false, hasPassword: false },
    syslog: { enabled: false },
    remoteAccess: {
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
      managementAutheliaError: null
    }
  };
}

interface MockOptions {
  mode?: 'easy' | 'advanced';
  groups?: string;
  data?: Partial<HomeData>;
  failures?: Record<string, number>;
  hold?: { paths: string[]; promise: Promise<void> };
}

async function mockHome(page: Page, options: MockOptions = {}) {
  const mode = options.mode ?? 'easy';
  const groups = options.groups ?? 'naslos_admins';
  const failures = options.failures ?? {};
  const data: HomeData = { ...defaultData(), ...(options.data ?? {}) };
  const requests: string[] = [];

  await page.route('**/api/**', async (route) => {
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
    const json = (body: unknown) => route.fulfill({ json: body });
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
    if (path === '/api/dashboard') return json(data.dashboard);
    if (path === '/api/system/ups/status') return json(data.ups);
    if (path === '/api/buddy/jobs') return json(data.buddyJobs);
    if (path === '/api/cloud/jobs') return json(data.cloudJobs);
    if (path === '/api/replication/jobs') return json(data.replicationJobs);
    if (path === '/api/system/updates') return json(data.updates);
    if (path === '/api/notifications') return json(data.notifications);
    if (path === '/api/notifications/webhook') return json(data.webhook);
    if (path === '/api/notifications/smtp') return json(data.smtp);
    if (path === '/api/notifications/syslog') return json(data.syslog);
    if (path === '/api/remote-access/netbird') return json(data.remoteAccess);
    if (path === '/api/apps/updates') return json({ count: 0, apps: [] });
    if (path === '/api/reports') {
      return json({ enabled: false, available: false, ranges: [], series: [] });
    }
    return json({});
  });

  return { failures, requests, data };
}

function card(page: Page, id: string) {
  return page.getByTestId(`easy-card-${id}`);
}

test('Easy Home shows five plain-language health cards with what-to-do links', async ({
  page
}) => {
  await mockHome(page, {
    data: {
      dashboard: healthyDashboard,
      buddyJobs: {
        jobs: [
          {
            id: 'b1',
            dataset: 'tank/media',
            receiver: 'peer',
            source: 'naslos',
            state: 'succeeded',
            startedAt: '2026-12-18T09:55:00Z',
            finishedAt: '2026-12-18T10:00:00Z'
          }
        ]
      },
      smtp: { enabled: true, hasPassword: true }
    }
  });
  await page.goto('/');

  await expect(page.getByRole('heading', { name: 'Home', exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Dashboard', exact: true })).toHaveCount(0);

  await expect(card(page, 'storage').getByText('Storage is healthy')).toBeVisible();
  await expect(card(page, 'storage').getByText(/1 pool online/)).toBeVisible();
  await expect(card(page, 'storage').getByRole('link', { name: 'View storage' })).toHaveAttribute(
    'href',
    '/pools'
  );

  await expect(card(page, 'backup').getByText('Last backup succeeded')).toBeVisible();
  await expect(card(page, 'backup').getByText(/Buddy: tank\/media/)).toBeVisible();
  await expect(card(page, 'backup').getByRole('link', { name: 'Open backups' })).toHaveAttribute(
    'href',
    '/backups'
  );

  await expect(card(page, 'remote-access').getByText('Not set up', { exact: true })).toBeVisible();
  await expect(
    card(page, 'remote-access').getByRole('link', { name: 'Open remote access' })
  ).toHaveAttribute('href', '/remote-access');

  await expect(card(page, 'updates').getByText('Up to date')).toBeVisible();
  await expect(card(page, 'updates').getByText(/Naslos 0\.7\.89/)).toBeVisible();
  await expect(card(page, 'updates').getByRole('link', { name: 'Open system' })).toHaveAttribute(
    'href',
    '/system'
  );

  await expect(card(page, 'alerts').getByText('No active alerts')).toBeVisible();
  await expect(card(page, 'alerts').getByText(/Alerts go to email/)).toBeVisible();
  await expect(card(page, 'alerts').getByRole('link', { name: 'Alert settings' })).toHaveAttribute(
    'href',
    '/notifications'
  );
});

test('Easy Home cards show their loading states independently and then settle', async ({
  page
}) => {
  const gate = deferred();
  const holdPaths = [
    '/api/dashboard',
    '/api/buddy/jobs',
    '/api/cloud/jobs',
    '/api/replication/jobs',
    '/api/system/updates',
    '/api/system/ups/status',
    '/api/notifications',
    '/api/notifications/webhook',
    '/api/notifications/smtp',
    '/api/notifications/syslog'
  ];
  await mockHome(page, { hold: { paths: holdPaths, promise: gate.promise } });
  await page.goto('/');

  await expect(card(page, 'storage').getByRole('status')).toHaveText('Checking storage…');
  await expect(card(page, 'backup').getByRole('status')).toHaveText('Checking backups…');
  await expect(card(page, 'updates').getByRole('status')).toHaveText('Checking for updates…');
  await expect(card(page, 'alerts').getByRole('status')).toHaveText('Checking alerts…');

  gate.resolve();
  await expect(card(page, 'storage').getByText('Storage is healthy')).toBeVisible();
  await expect(card(page, 'backup').getByText('No backups yet')).toBeVisible();
  await expect(card(page, 'updates').getByText('Up to date')).toBeVisible();
  await expect(card(page, 'alerts').getByText('No active alerts')).toBeVisible();
});

test('each card shows an error state with Retry and recovers', async ({ page }) => {
  const failures: Record<string, number> = {
    '/api/dashboard': 500,
    '/api/buddy/jobs': 500,
    '/api/cloud/jobs': 500,
    '/api/replication/jobs': 500,
    '/api/system/updates': 500,
    '/api/system/ups/status': 500,
    '/api/notifications': 500,
    '/api/notifications/webhook': 500,
    '/api/notifications/smtp': 500,
    '/api/notifications/syslog': 500
  };
  const mock = await mockHome(page, { failures });
  await page.goto('/');

  await expect(card(page, 'storage').getByRole('alert')).toContainText(
    'Could not check storage health'
  );
  await expect(card(page, 'backup').getByRole('alert')).toContainText(
    'Could not check backup status'
  );
  await expect(card(page, 'updates').getByRole('alert')).toContainText(
    'Could not check for updates'
  );
  await expect(card(page, 'alerts').getByRole('alert')).toContainText('Could not check alerts');
  await expect(card(page, 'remote-access').getByText('Not set up', { exact: true })).toBeVisible();

  for (const id of ['storage', 'backup', 'updates', 'alerts']) {
    await expect(card(page, id).getByRole('button', { name: 'Retry' })).toBeVisible();
  }

  for (const path of Object.keys(mock.failures)) delete mock.failures[path];

  await card(page, 'storage').getByRole('button', { name: 'Retry' }).click();
  await expect(card(page, 'storage').getByText('Storage is healthy')).toBeVisible();
  await card(page, 'backup').getByRole('button', { name: 'Retry' }).click();
  await expect(card(page, 'backup').getByText('No backups yet')).toBeVisible();
  await card(page, 'updates').getByRole('button', { name: 'Retry' }).click();
  await expect(card(page, 'updates').getByText('Up to date')).toBeVisible();
  await card(page, 'alerts').getByRole('button', { name: 'Retry' }).click();
  await expect(card(page, 'alerts').getByText('No active alerts')).toBeVisible();
});

test('each card shows its empty state with a link to the right page', async ({ page }) => {
  await mockHome(page, {
    data: {
      dashboard: {
        ...healthyDashboard,
        zfs: { poolCount: 0, pools: [], lockedDatasets: [] }
      }
    },
    // A 503 from every backup source means the optional backup features are not
    // configured; it must degrade to "no backups", not an error or partial note.
    failures: {
      '/api/buddy/jobs': 503,
      '/api/cloud/jobs': 503,
      '/api/replication/jobs': 503
    }
  });
  await page.goto('/');

  await expect(card(page, 'storage').getByText('No storage yet')).toBeVisible();
  await expect(card(page, 'storage').getByRole('link', { name: 'View storage' })).toHaveAttribute(
    'href',
    '/pools'
  );

  await expect(card(page, 'backup').getByText('No backups yet')).toBeVisible();
  await expect(card(page, 'backup').getByText(/Some backup sources could not be checked/)).toHaveCount(0);
  await expect(card(page, 'backup').getByRole('link', { name: 'Open backups' })).toHaveAttribute(
    'href',
    '/backups'
  );

  await expect(card(page, 'remote-access').getByText('Not set up', { exact: true })).toBeVisible();
  await expect(
    card(page, 'remote-access').getByRole('link', { name: 'Open remote access' })
  ).toHaveAttribute('href', '/remote-access');

  await expect(card(page, 'updates').getByText('Up to date')).toBeVisible();
  await expect(card(page, 'updates').getByRole('link', { name: 'Open system' })).toHaveAttribute(
    'href',
    '/system'
  );

  await expect(card(page, 'alerts').getByText('No active alerts')).toBeVisible();
  await expect(card(page, 'alerts').getByText(/No alert channel is set up yet/)).toBeVisible();
  await expect(card(page, 'alerts').getByRole('link', { name: 'Alert settings' })).toHaveAttribute(
    'href',
    '/notifications'
  );
});

test('Easy Home explains degraded storage, locked datasets, UPS alerts and update availability', async ({
  page
}) => {
  await mockHome(page, {
    data: {
      dashboard: {
        ...healthyDashboard,
        zfs: {
          poolCount: 1,
          pools: [
            {
              name: 'tank',
              health: 'DEGRADED',
              size: 4_000_000_000_000,
              alloc: 1_000_000_000_000,
              free: 3_000_000_000_000,
              usagePercent: 25
            }
          ],
          lockedDatasets: [
            { name: 'tank/secret', mountpoint: '', encryptionRoot: 'tank/secret' }
          ]
        }
      },
      ups: {
        ...idleUps,
        enabled: true,
        configured: true,
        connected: true,
        onBattery: true,
        lowBattery: true,
        phase: 'on-battery'
      },
      updates: {
        enabled: true,
        current: '0.7.89',
        checkedAt: '2026-12-18T09:30:00Z',
        available: { version: '0.8.0' },
        stepping: { allowed: true, reason: '' }
      }
    }
  });
  await page.goto('/');

  await expect(card(page, 'storage').getByText('1 pool needs attention')).toBeVisible();
  await expect(card(page, 'storage').getByText(/tank is degraded/)).toBeVisible();
  await expect(card(page, 'updates').getByText('Update available')).toBeVisible();
  await expect(card(page, 'updates').getByText(/Version 0\.8\.0 is ready to install/)).toBeVisible();
  await expect(card(page, 'alerts').getByText('4 items need attention')).toBeVisible();
  await expect(card(page, 'alerts').getByText(/1 encrypted dataset is locked/)).toBeVisible();
  await expect(card(page, 'alerts').getByText(/tank pool is degraded/)).toBeVisible();
  await expect(
    card(page, 'alerts').getByText(/The UPS is running on battery/)
  ).toBeVisible();
  await expect(card(page, 'alerts').getByText(/The UPS battery is low/)).toBeVisible();
});

test('the latest backup picks the most recent backup job across sources', async ({ page }) => {
  await mockHome(page, {
    data: {
      buddyJobs: {
        jobs: [
          {
            id: 'b1',
            dataset: 'tank/media',
            state: 'succeeded',
            startedAt: '2026-12-18T09:00:00Z',
            finishedAt: '2026-12-18T09:05:00Z'
          }
        ]
      },
      replicationJobs: {
        jobs: [
          {
            id: 'r1',
            source: 'tank/media',
            destination: 'tank/backup',
            state: 'failed',
            startedAt: '2026-12-18T10:00:00Z',
            finishedAt: '2026-12-18T10:01:00Z'
          }
        ]
      },
      cloudJobs: {
        jobs: [
          {
            id: 'c1',
            kind: 'restore',
            dataset: 'tank/restored',
            state: 'succeeded',
            startedAt: '2026-12-18T11:00:00Z',
            finishedAt: '2026-12-18T11:05:00Z'
          }
        ]
      }
    }
  });
  await page.goto('/');

  await expect(card(page, 'backup').getByText('Last backup failed')).toBeVisible();
  await expect(card(page, 'backup').getByText(/Replication: tank\/media/)).toBeVisible();
});

test('a non-admin Easy Home degrades admin-only cards without requesting admin endpoints', async ({
  page
}) => {
  const adminPaths = [
    '/api/buddy/jobs',
    '/api/cloud/jobs',
    '/api/replication/jobs',
    '/api/system/updates',
    '/api/system/ups/status',
    '/api/notifications',
    '/api/notifications/webhook',
    '/api/notifications/smtp',
    '/api/notifications/syslog',
    '/api/remote-access/netbird',
    '/api/apps/updates'
  ];
  const failures = Object.fromEntries(adminPaths.map((path) => [path, 403]));
  const mock = await mockHome(page, { groups: 'naslos_users', failures });
  await page.goto('/');

  await expect(page.getByRole('heading', { name: 'Home', exact: true })).toBeVisible();
  await expect(card(page, 'storage').getByText('Storage is healthy')).toBeVisible();
  await expect(card(page, 'backup').getByText('Admin only')).toBeVisible();
  await expect(card(page, 'updates').getByText('Admin only')).toBeVisible();
  await expect(card(page, 'remote-access').getByText('Admin only', { exact: true })).toBeVisible();
  await expect(card(page, 'alerts').getByText('No active alerts')).toBeVisible();
  await expect(card(page, 'alerts').getByText(/Nothing needs attention right now/)).toBeVisible();
  await expect(card(page, 'alerts').getByText(/Alert settings are admin only/)).toBeVisible();
  // Admin-only destinations (pools, backups, remote access, system,
  // notifications) must not be offered as links to a non-admin.
  for (const id of ['storage', 'backup', 'updates', 'remote-access', 'alerts']) {
    await expect(card(page, id).getByRole('link')).toHaveCount(0);
  }
  await expect(page.getByRole('alert')).toHaveCount(0);
  expect(mock.requests.filter((path) => adminPaths.includes(path))).toEqual([]);
});

test('Updates shows a neutral status before any update check has run', async ({ page }) => {
  await mockHome(page, {
    data: {
      updates: {
        enabled: true,
        current: '0.7.89',
        checkedAt: '',
        available: null,
        stepping: { allowed: false, reason: 'no update check has run yet' },
        blocked: 'no update check has run yet'
      }
    }
  });
  await page.goto('/');

  const updates = card(page, 'updates');
  await expect(updates.getByText('No update check has run yet')).toBeVisible();
  await expect(updates.getByText('Open System to check for a newer release.')).toBeVisible();
  await expect(updates.getByText('Up to date')).toHaveCount(0);
  await expect(updates.getByText(/is the latest version/)).toHaveCount(0);
  await expect(updates.getByRole('link', { name: 'Open system' })).toHaveAttribute('href', '/system');
});

test('Updates shows a blocked reason instead of Up to date', async ({ page }) => {
  const blocked = 'A newer release needs a staged upgrade first';
  await mockHome(page, {
    data: {
      updates: {
        enabled: true,
        current: '0.7.89',
        checkedAt: '2026-12-18T09:30:00Z',
        available: null,
        blocked,
        stepping: { allowed: false, reason: blocked }
      }
    }
  });
  await page.goto('/');

  const updates = card(page, 'updates');
  await expect(updates.getByText('Update blocked')).toBeVisible();
  await expect(updates.getByText(blocked)).toBeVisible();
  await expect(updates.getByText('Up to date')).toHaveCount(0);
  await expect(updates.getByText(/is the latest version/)).toHaveCount(0);
  await expect(updates.getByRole('link', { name: 'Open system' })).toHaveAttribute('href', '/system');
});

test('Alerts notes a partial notification-channel failure instead of claiming no channel is set up', async ({
  page
}) => {
  await mockHome(page, {
    data: { notifications: { enabled: true } },
    failures: { '/api/notifications/smtp': 500 }
  });
  await page.goto('/');

  const alerts = card(page, 'alerts');
  await expect(alerts.getByText('No active alerts')).toBeVisible();
  await expect(alerts.getByText(/Alerts go to ntfy/)).toBeVisible();
  await expect(alerts.getByText(/Some alert settings could not be checked/)).toBeVisible();
  await expect(alerts.getByText(/No alert channel is set up yet/)).toHaveCount(0);
});

test('remote access without a managed domain explains the limitation and offers raw-IP rescue', async ({
  page
}) => {
  await mockHome(page, {
    data: {
      remoteAccess: {
        enabled: true,
        managementUrl: 'https://api.netbird.io:443',
        serviceState: 'running',
        netbirdIp: '100.64.7.9',
        connected: true,
        lastApply: '2026-12-18T09:00:00Z',
        lastPoll: '2026-12-18T10:00:00Z',
        setupKeyPending: false,
    cleanupFailed: false,
        managedDomain: null,
        managementHostname: null,
        dashboardUrl: 'https://100.64.7.9',
        rescueDashboardUrl: 'https://100.64.7.9',
        managementDns: null,
        managementRouteError: null,
        managementCertSanError: null,
        managementAutheliaError: null
      }
    }
  });
  await page.goto('/');

  const remote = card(page, 'remote-access');
  await expect(remote.getByText('Connected', { exact: true })).toBeVisible();
  await expect(remote.getByText(/no DNS name can be published/)).toBeVisible();
  await expect(remote.getByRole('link', { name: 'https://100.64.7.9' })).toHaveAttribute(
    'href',
    'https://100.64.7.9'
  );
  await expect(remote.getByText('100.64.7.9:50000')).toBeVisible();
});

test('Advanced mode keeps the dashboard and its navigation', async ({ page }) => {
  await mockHome(page, { mode: 'advanced' });
  await page.goto('/');

  await expect(page.getByRole('heading', { name: 'Dashboard', exact: true })).toBeVisible();
  await expect(page.getByText('CPU Usage')).toBeVisible();
  await expect(page.getByTestId('easy-home-cards')).toHaveCount(0);
  const nav = page.getByRole('navigation', { name: 'Main navigation' });
  await expect(nav.getByRole('link', { name: 'Pools', exact: true })).toBeVisible();
  await expect(nav.getByRole('link', { name: 'Folders', exact: true })).toHaveCount(0);
});

for (const theme of ['dark', 'light'] as const) {
  test(`Easy Home is axe-clean in the ${theme} theme`, async ({ page }) => {
    await page.addInitScript((value) => {
      try {
        localStorage.setItem('naslos:theme', value);
      } catch {
        // Storage unavailable: the default theme applies.
      }
    }, theme);
    await mockHome(page, {
      data: {
        dashboard: healthyDashboard,
        buddyJobs: {
          jobs: [
            {
              id: 'b1',
              dataset: 'tank/media',
              state: 'succeeded',
              startedAt: '2026-12-18T09:55:00Z',
              finishedAt: '2026-12-18T10:00:00Z'
            }
          ]
        },
        smtp: { enabled: true, hasPassword: true }
      }
    });
    await page.goto('/');
    await expect(card(page, 'storage').getByText('Storage is healthy')).toBeVisible();
    await expect(card(page, 'backup').getByText('Last backup succeeded')).toBeVisible();
    await expect(card(page, 'remote-access').getByText('Not set up', { exact: true })).toBeVisible();
    await expect(card(page, 'updates').getByText('Up to date')).toBeVisible();
    await expect(card(page, 'alerts').getByText('No active alerts')).toBeVisible();

    const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
    const summary = results.violations
      .map(
        (violation) =>
          `${violation.id} (${violation.nodes.length}): ${violation.nodes
            .slice(0, 3)
            .map((node) => node.target.join(' '))
            .join(' | ')}`
      )
      .join('\n');
    expect(summary, `axe violations on Easy Home in ${theme} theme`).toBe('');
  });
}
