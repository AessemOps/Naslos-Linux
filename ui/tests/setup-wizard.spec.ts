import { test, expect, type Page } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';
import {
  isValidIanaTimezone,
  zonedTimeToUtcRunAt,
  zonedWeeklyRunAt
} from '../src/lib/easy/timezone';

// First-run setup wizard (FR-EASY-10…15). Every API response is mocked and
// every flow starts on the local `vite preview` build; no live node is touched.
// Run: npm run test:mocked

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'setup wizard mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

const GB = 1024 ** 3;

function diskView(overrides: Record<string, any> = {}) {
  return {
    device: '/dev/sdb',
    serial: 'SER-A',
    model: 'WD Red 4TB',
    size: 4 * GB,
    kind: 'HDD',
    signatures: ['ext4'],
    hasData: true,
    assigned: true,
    group: 'HDD-4294967296',
    ...overrides
  };
}

function planPool(overrides: Record<string, any> = {}) {
  return {
    name: 'tank',
    kind: 'HDD',
    topology: 'mirror',
    disks: [
      { device: '/dev/sdb', serial: 'SER-A', size: 4 * GB },
      { device: '/dev/sdc', serial: 'SER-B', size: 4 * GB }
    ],
    usableBytes: 4 * GB,
    toleratedFailures: 1,
    warnings: [],
    ...overrides
  };
}

function planFixture(overrides: Record<string, any> = {}) {
  const pools = overrides.pools ?? [planPool()];
  const plans = overrides.plans ?? {
    'most-space': {
      id: 'most-space',
      description: 'Maximum usable capacity with no redundancy.',
      pools: [planPool({ topology: 'single', usableBytes: 8 * GB, toleratedFailures: 0 })],
      usableBytes: 8 * GB,
      warnings: [],
      consentToken: 'tok-space'
    },
    balanced: {
      id: 'balanced',
      description: 'Good space with protection against a disk failure.',
      pools,
      usableBytes: 4 * GB,
      warnings: [],
      consentToken: 'tok-balanced'
    },
    'most-protection': {
      id: 'most-protection',
      description: 'Maximum redundancy.',
      pools: [planPool({ topology: 'mirror', usableBytes: 4 * GB, toleratedFailures: 1 })],
      usableBytes: 4 * GB,
      warnings: [],
      consentToken: 'tok-protection'
    }
  };
  return {
    poolName: 'tank',
    startFresh: false,
    generatedAt: new Date().toISOString(),
    disks: [
      diskView({
        device: '/dev/sdb',
        serial: 'SER-A',
        model: 'WD Red 4TB',
        signatures: ['ext4'],
        hasData: true,
        assigned: true
      }),
      diskView({
        device: '/dev/sdc',
        serial: 'SER-B',
        model: 'Seagate IronWolf 4TB',
        signatures: [],
        hasData: false,
        assigned: true
      }),
      diskView({
        device: '/dev/sda',
        serial: 'SYS-1',
        model: 'System SSD',
        kind: 'SSD',
        signatures: [],
        hasData: false,
        assigned: false,
        reason: 'system disk'
      })
    ],
    groups: [
      {
        id: 'HDD-4294967296',
        kind: 'HDD',
        minSizeBytes: 4 * GB,
        maxSizeBytes: 4 * GB,
        disks: [
          { device: '/dev/sdb', serial: 'SER-A', size: 4 * GB },
          { device: '/dev/sdc', serial: 'SER-B', size: 4 * GB }
        ]
      }
    ],
    plans,
    unassigned: [
      {
        device: '/dev/sda',
        serial: 'SYS-1',
        size: 256 * GB,
        hasData: false,
        reason: 'system disk'
      }
    ],
    warnings: [],
    importablePools: [],
    existingPools: [],
    existingPoolsPresent: false,
    canCreate: true,
    ...overrides
  };
}

function prototypeSerialPlan() {
  const diskList = [
    diskView({
      device: '/dev/sdb',
      serial: 'constructor',
      model: 'Prototype One',
      signatures: ['ext4'],
      hasData: true
    }),
    diskView({
      device: '/dev/sdc',
      serial: '__proto__',
      model: 'Prototype Two',
      signatures: ['zfs_member'],
      hasData: true
    })
  ];
  const pool = planPool({
    disks: [
      { device: '/dev/sdb', serial: 'constructor', size: 4 * GB },
      { device: '/dev/sdc', serial: '__proto__', size: 4 * GB }
    ]
  });
  const plan = (id: string, token: string) => ({
    id,
    description: 'Prototype-safe plan.',
    pools: [pool],
    usableBytes: 4 * GB,
    warnings: [],
    consentToken: token
  });
  return planFixture({
    disks: diskList,
    plans: {
      'most-space': plan('most-space', 'tok-proto-space'),
      balanced: plan('balanced', 'tok-proto'),
      'most-protection': plan('most-protection', 'tok-proto-protection')
    }
  });
}

function noDataPlan() {
  const diskList = [
    diskView({
      device: '/dev/sdb',
      serial: 'SER-A',
      model: 'WD Red 4TB',
      signatures: [],
      hasData: false
    }),
    diskView({
      device: '/dev/sdc',
      serial: 'SER-B',
      model: 'Seagate IronWolf 4TB',
      signatures: [],
      hasData: false
    })
  ];
  return planFixture({
    disks: diskList,
    plans: {
      'most-space': {
        id: 'most-space',
        description: 'Maximum usable capacity.',
        pools: [planPool({ topology: 'single', usableBytes: 8 * GB, toleratedFailures: 0 })],
        usableBytes: 8 * GB,
        warnings: [],
        consentToken: 'tok-space'
      },
      balanced: {
        id: 'balanced',
        description: 'Good space with protection.',
        pools: [planPool()],
        usableBytes: 4 * GB,
        warnings: [],
        consentToken: 'tok-no-data'
      },
      'most-protection': {
        id: 'most-protection',
        description: 'Maximum redundancy.',
        pools: [planPool()],
        usableBytes: 4 * GB,
        warnings: [],
        consentToken: 'tok-protection'
      }
    }
  });
}

function startFreshPlan() {
  const diskList = [
    diskView({
      device: '/dev/sdb',
      serial: 'OLD1',
      model: 'Old Drive 4TB',
      signatures: [],
      hasData: false,
      inPool: 'old',
      assigned: true
    }),
    diskView({
      device: '/dev/sdc',
      serial: 'OLD2',
      model: 'Old Drive 4TB',
      signatures: ['zfs_member'],
      hasData: true,
      inPool: 'old',
      assigned: true
    })
  ];
  const pool = planPool({
    name: 'tank',
    topology: 'mirror',
    disks: [
      { device: '/dev/sdb', serial: 'OLD1', size: 4 * GB },
      { device: '/dev/sdc', serial: 'OLD2', size: 4 * GB }
    ]
  });
  return planFixture({
    startFresh: true,
    disks: diskList,
    existingPoolsPresent: true,
    existingPools: [
      {
        name: 'old',
        health: 'ONLINE',
        topology: 'mirror',
        disks: ['/dev/sdb', '/dev/sdc'],
        contents: { datasets: ['old/media'], shares: ['media'], apps: [], vms: [] }
      }
    ],
    plans: {
      'most-space': {
        id: 'most-space',
        description: 'Maximum usable capacity.',
        pools: [planPool({ topology: 'single', usableBytes: 8 * GB, toleratedFailures: 0 })],
        usableBytes: 8 * GB,
        warnings: [],
        consentToken: 'tok-fresh-space'
      },
      balanced: {
        id: 'balanced',
        description: 'Good space with protection.',
        pools: [pool],
        usableBytes: 4 * GB,
        warnings: [],
        consentToken: 'tok-fresh-balanced'
      },
      'most-protection': {
        id: 'most-protection',
        description: 'Maximum redundancy.',
        pools: [pool],
        usableBytes: 4 * GB,
        warnings: [],
        consentToken: 'tok-fresh-protection'
      }
    }
  });
}

function importPlan() {
  return planFixture({
    existingPoolsPresent: true,
    existingPools: [
      {
        name: 'tank',
        health: 'ONLINE',
        topology: 'mirror',
        disks: ['/dev/sdb', '/dev/sdc'],
        contents: { datasets: ['tank/media'], shares: ['media'], apps: [], vms: [] }
      }
    ],
    canCreate: false,
    importablePools: [
      {
        name: 'oldpool',
        state: 'ONLINE',
        topology: 'mirror',
        disks: ['/dev/sdd', '/dev/sde'],
        diskDetails: [
          { device: '/dev/sdd', serial: 'IMP1', size: 2 * GB },
          { device: '/dev/sde', serial: 'IMP2', size: 2 * GB }
        ],
        contents: {
          datasets: ['oldpool/media', 'oldpool/photos'],
          shares: ['Media'],
          apps: ['jellyfin'],
          vms: []
        },
        consentToken: 'tok-import-oldpool'
      }
    ]
  });
}

function jobFixture(overrides: Record<string, any> = {}) {
  return {
    id: 'job-1',
    action: 'create',
    poolNames: ['tank'],
    state: 'running',
    startedAt: new Date().toISOString(),
    steps: [
      { id: 'preflight', label: 'Verify disks and plan', state: 'running' },
      { id: 'create-pool', label: 'Create tank', state: 'pending' },
      { id: 'verify', label: 'Verify pool', state: 'pending' }
    ],
    progress: { completed: 0, total: 3 },
    ...overrides
  };
}

function catalogEntries() {
  const entry = (name: string, displayName: string, extra: Record<string, any> = {}) => ({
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
  });
  return [
    entry('jellyfin', 'Jellyfin'),
    entry('immich', 'Immich'),
    entry('vaultwarden', 'Vaultwarden')
  ];
}

function catalogDetail(name: string, displayName: string) {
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
    schema: {
      type: 'object',
      properties: {
        timezone: { type: 'string', default: 'UTC' },
        puid: { type: 'integer', default: 1000 },
        pgid: { type: 'integer', default: 1000 }
      },
      required: []
    },
    defaultValues: { timezone: 'UTC', puid: 1000, pgid: 1000 },
    services: [{ name: 'main', port: 8096, scheme: 'http' }],
    exposure: {
      subdomain: name,
      tls: true,
      auth: true,
      localOnly: false,
      internet: true
    },
    privileged: false
  };
}

interface WizardMockOptions {
  completed?: boolean;
  remoteAccess?: any;
  steps?: Record<string, string>;
  plans?: any[];
  applySequence?: Array<{ status: number; body: any }>;
  jobs?: any[];
  jobGate?: { running: any; succeeded: any; promise: Promise<void> };
  catalog?: any[];
  installedApps?: any[];
  existingFolders?: Array<{ name: string }>;
  users?: Array<{ uid: string; displayName?: string }>;
  pools?: string[];
  settings?: { displayName?: string; timezone?: string };
  failOnce?: string[];
  userFailure?: { status: number; error: string; creates?: boolean; refreshFails?: boolean };
  settingsPutGate?: Promise<void>;
  applyGate?: Promise<void>;
  foldersGetGate?: Promise<void>;
  folderPostGate?: Promise<void>;
  appsGetGate?: Promise<void>;
}

async function mockWizard(page: Page, options: WizardMockOptions = {}) {
  let completed = options.completed ?? false;
  let completedAt = completed ? '2026-12-18T10:00:00Z' : null;
  let steps: Record<string, string> = { ...(options.steps ?? {}) };
  let serverSettings = {
    displayName: options.settings?.displayName ?? '',
    timezone: options.settings?.timezone ?? 'UTC'
  };
  const plans = [...(options.plans ?? [planFixture()])];
  const applySequence = [...(options.applySequence ?? [])];
  const jobs = [...(options.jobs ?? [])];
  const catalog = options.catalog ?? catalogEntries();
  let installedApps = [...(options.installedApps ?? [])];
  let folders = [...(options.existingFolders ?? [])];
  let users = [...(options.users ?? [])];
  const pools = options.pools ?? ['tank'];
  const failOnce = new Set(options.failOnce ?? []);
  let userRefreshFailureServed = false;
  let jobGateReleased = false;
  if (options.jobGate) {
    void options.jobGate.promise.then(() => {
      jobGateReleased = true;
    });
  }

  const planCalls: any[] = [];
  const applyBodies: any[] = [];
  const stepPuts: Array<{ step: string; status: string }> = [];
  const settingsPuts: any[] = [];
  const folderCreates: any[] = [];
  const userCreates: any[] = [];
  const appInstalls: any[] = [];
  const smtpPuts: any[] = [];
  const smtpTests: number[] = [];
  const jobReads: string[] = [];
  let jobIndex = 0;
  let completeCalls = 0;
  let smtpSettings: Record<string, any> = {
    enabled: false,
    host: '',
    port: 587,
    tls: 'starttls',
    username: '',
    hasPassword: false,
    from: '',
    to: [],
    enabledEvents: ['zfs_health', 'disk_failure'],
    minSeverity: 'warning'
  };

  const state = () => ({ completed, completedAt, steps, defaultMode: 'easy' });

  await page.route('**/api/**', async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });

    if (failOnce.has(path)) {
      failOnce.delete(path);
      return json({ error: 'temporary failure' }, 503);
    }

    if (path === '/api/auth/me') {
      return json({
        username: 'admin',
        groups: 'naslos_admins',
        email: '',
        displayName: 'Admin'
      });
    }
    if (path === '/api/account/preferences') {
      return json({ mode: 'easy', defaultMode: 'easy', explicit: true });
    }
    if (path === '/api/setup/state') return json(state());
    if (path === '/api/setup/complete' && method === 'POST') {
      completeCalls += 1;
      completed = true;
      completedAt = '2026-12-18T10:05:00Z';
      return json(state());
    }
    if (path.startsWith('/api/setup/steps/') && method === 'PUT') {
      const step = decodeURIComponent(path.slice('/api/setup/steps/'.length));
      const body = request.postDataJSON() as { status: string };
      steps = { ...steps, [step]: body.status };
      stepPuts.push({ step, status: body.status });
      return json(state());
    }
    if (path === '/api/system/settings') {
      if (method === 'PUT') {
        if (options.settingsPutGate) await options.settingsPutGate;
        const body = request.postDataJSON() as any;
        settingsPuts.push(body);
        if (body?.server) {
          serverSettings = {
            displayName: body.server.displayName ?? serverSettings.displayName,
            timezone: body.server.timezone ?? serverSettings.timezone
          };
        }
      }
      return json({
        schemaVersion: 6,
        server: { ...serverSettings },
        setup: state()
      });
    }
    if (path === '/api/setup/plan' && method === 'POST') {
      const body = request.postDataJSON() as any;
      planCalls.push(body);
      const fixture = structuredClone(plans[Math.min(planCalls.length - 1, plans.length - 1)]);
      fixture.startFresh = Boolean(body?.startFresh);
      fixture.poolName = body?.poolName || fixture.poolName || 'tank';
      return json(fixture);
    }
    if (path === '/api/setup/apply' && method === 'POST') {
      if (options.applyGate) await options.applyGate;
      const body = request.postDataJSON() as any;
      applyBodies.push(body);
      if (applySequence.length > 0) {
        const next = applySequence.shift()!;
        return json(next.body, next.status);
      }
      const initial = jobFixture({
        action: body.action === 'import' ? 'import' : 'create',
        poolNames:
          body.action === 'import'
            ? (body.importPools ?? []).map((entry: any) => entry.name)
            : ['tank']
      });
      if (jobs.length === 0) jobs.push(initial);
      return json({ jobId: initial.id, job: initial }, 202);
    }
    if (path.startsWith('/api/setup/jobs/') && method === 'GET') {
      const id = decodeURIComponent(path.slice('/api/setup/jobs/'.length));
      jobReads.push(id);
      if (options.jobGate) {
        return json(jobGateReleased ? options.jobGate.succeeded : options.jobGate.running);
      }
      const entry: any =
        jobs[Math.min(jobIndex++, jobs.length - 1)] ??
        jobFixture({ state: 'failed', error: 'no job fixture' });
      if (entry && typeof entry.httpStatus === 'number') {
        return json(entry.body, entry.httpStatus);
      }
      return json(entry);
    }

    if (path === '/api/system/version') {
      return json({
        naslosVersion: '1.0.0',
        chartVersion: '1.0.0',
        talosVersion: 'v1.14.8',
        kubernetesVersion: 'v1.37.0',
        releaseTalosVersion: 'v1.14.8',
        releaseKubernetesVersion: 'v1.37.0',
        schematicId: 'test',
        profile: 'vm',
        upgradable: true,
        updatesEnabled: true
      });
    }
    if (path === '/api/dashboard') {
      return json({
        cpu: { usage: 5, cores: 4 },
        memory: { usage: 20, total: 16 * GB, used: 3 * GB, available: 13 * GB },
        system: { hostname: 'test-node', uptime: 1200 },
        zfs: { poolCount: pools.length, pools: pools.map((name) => ({ name, health: 'ONLINE' })) },
        updatedAt: new Date().toISOString()
      });
    }
    if (path === '/api/disks') {
      return json([
        {
          device: '/dev/sdb',
          size: 4 * GB,
          isSystemDisk: false,
          model: 'WD Red 4TB',
          serial: 'SER-A',
          type: 'HDD',
          signatures: []
        },
        {
          device: '/dev/sdc',
          size: 4 * GB,
          isSystemDisk: false,
          model: 'Seagate IronWolf 4TB',
          serial: 'SER-B',
          type: 'HDD',
          signatures: []
        }
      ]);
    }
    if (path === '/api/apps' && method === 'GET') {
      if (options.appsGetGate) await options.appsGetGate;
      return json(installedApps);
    }
    if (path === '/api/apps' && method === 'POST') {
      const body = request.postDataJSON() as any;
      appInstalls.push(body);
      return json({ jobId: 'app-job-1' }, 202);
    }
    if (path.startsWith('/api/apps/jobs/') && method === 'GET') {
      const id = decodeURIComponent(path.slice('/api/apps/jobs/'.length));
      return json({
        id,
        kind: 'install',
        app: 'jellyfin',
        state: 'running',
        stage: 'install',
        message: 'Installing Jellyfin',
        startedAt: new Date().toISOString()
      });
    }
    if (path === '/api/apps/updates') return json({ count: 0, apps: [] });
    if (path === '/api/system/updates') {
      return json({ enabled: false, available: null, stepping: { allowed: false } });
    }
    if (path === '/api/virt/capabilities') {
      return json({ kvm: true, cpuModel: 'Test CPU', nested: false, nics: [], secureBoot: true, tpm: true });
    }
    if (path === '/api/virt/vms') return json([]);
    if (path === '/api/volumes/zfs') return json(pools.map((name) => ({ name })));
    if (path === '/api/folders' && method === 'GET') {
      if (options.foldersGetGate) await options.foldersGetGate;
      return json({ folders, advanced: [] });
    }
    if (path === '/api/folders' && method === 'POST') {
      if (options.folderPostGate) await options.folderPostGate;
      const body = request.postDataJSON() as any;
      folderCreates.push(body);
      const created = {
        name: body.name,
        dataset: `${body.pool}/${body.name}`,
        pool: body.pool,
        path: `/var/mnt/${body.pool}/${body.name}`,
        share: { name: body.name, path: `/var/mnt/${body.pool}/${body.name}`, protocol: 'smb', enabled: true },
        timeMachine: body.timeMachine,
        keepVersions: body.keepVersions,
        schedule: null
      };
      folders = [...folders, created];
      return json({ status: 'folder created', name: body.name, folder: created }, 201);
    }
    if (path === '/api/users' && method === 'GET') {
      if (
        options.userFailure?.refreshFails &&
        userCreates.length > 0 &&
        !userRefreshFailureServed
      ) {
        userRefreshFailureServed = true;
        return json({ error: 'list unavailable' }, 503);
      }
      return json(users);
    }
    if (path === '/api/users' && method === 'POST') {
      const body = request.postDataJSON() as any;
      userCreates.push(body);
      const user = { uid: body.uid, displayName: body.displayName, email: body.email, enabled: true, groups: body.groups ?? [] };
      if (options.userFailure) {
        if (options.userFailure.creates) users = [...users, user];
        return json({ error: options.userFailure.error }, options.userFailure.status);
      }
      users = [...users, user];
      return json(user, 201);
    }
    if (path === '/api/notifications/smtp' && method === 'GET') {
      return json(smtpSettings);
    }
    if (path === '/api/notifications/smtp' && method === 'PUT') {
      const body = request.postDataJSON() as any;
      smtpPuts.push(body);
      smtpSettings = {
        ...smtpSettings,
        enabled: Boolean(body.enabled),
        host: body.host ?? smtpSettings.host,
        port: Number(body.port) || smtpSettings.port,
        tls: body.tls ?? smtpSettings.tls,
        username: body.username ?? '',
        from: body.from ?? '',
        to: Array.isArray(body.to) ? body.to : [],
        enabledEvents: body.enabledEvents ?? smtpSettings.enabledEvents,
        minSeverity: body.minSeverity ?? smtpSettings.minSeverity
      };
      return json({ status: 'saved' });
    }
    if (path === '/api/notifications/smtp/test' && method === 'POST') {
      smtpTests.push(Date.now());
      return json({ status: 'sent' });
    }
    if (path === '/api/notifications' && method === 'GET') {
      return json({
        enabled: false,
        hasServerUrl: false,
        hasTopic: false,
        hasAuthToken: false,
        hasUrlToken: false,
        hasEmail: false,
        allowInsecureHttp: false,
        enabledEvents: ['zfs_health', 'disk_failure'],
        minSeverity: 'warning'
      });
    }
    if (path === '/api/notifications' && method === 'PUT') return json({ enabled: true });
    if (path === '/api/notifications/test' && method === 'POST') return json({ status: 'sent' });
    if (path === '/api/catalog' && method === 'GET') return json(catalog);
    if (path.startsWith('/api/catalog/') && method === 'GET') {
      const name = decodeURIComponent(path.slice('/api/catalog/'.length));
      const found = catalog.find((entry: any) => entry.name === name);
      if (!found) return json({ error: 'not found' }, 404);
      return json(catalogDetail(name, found.displayName));
    }
    if (path === '/api/datasets') return json([]);
    if (path === '/api/shares') return json([]);
    if (path === '/api/datasets/registry') return json([]);
    if (path === '/api/domains') return json({ baseDomain: 'home.test', ssoDomains: ['home.test'] });
    if (path === '/api/remote-access/netbird') {
      return json(
        options.remoteAccess ?? {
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
      );
    }
    if (path === '/api/buddy/jobs') return json({ jobs: [] });
    if (path === '/api/cloud/jobs') return json({ jobs: [] });
    if (path === '/api/replication/jobs') return json({ jobs: [] });
    if (path === '/api/system/ups/status') {
      return json({ enabled: false, configured: false, connected: false, uptime: 0, phase: 'disabled', onBattery: false, lowBattery: false, shuttingDown: false, lastError: '' });
    }
    if (path === '/api/setup/jobs' && method === 'GET') return json({ jobs });
    return json({});
  });

  return {
    planCalls,
    applyBodies,
    stepPuts,
    settingsPuts,
    folderCreates,
    userCreates,
    appInstalls,
    smtpPuts,
    smtpTests,
    jobReads,
    get completeCalls() {
      return completeCalls;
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

test('timezone conversion uses the local calendar date across a DST boundary', () => {
  // 2026-03-28T23:30Z is already 2026-03-29 00:30 in Berlin, and the local
  // DST jump happens at 02:00 that morning: local 03:30 is 01:30 UTC.
  expect(
    zonedTimeToUtcRunAt('03:30', 'Europe/Berlin', new Date('2026-03-28T23:30:00Z'))
  ).toBe('01:30');
  expect(
    zonedTimeToUtcRunAt('02:30', 'Europe/Berlin', new Date('2026-01-15T12:00:00Z'))
  ).toBe('01:30');
  expect(
    zonedTimeToUtcRunAt('02:30', 'America/New_York', new Date('2026-07-15T12:00:00Z'))
  ).toBe('06:30');
});

test('weekly schedule defaults move both the weekday and time to UTC', () => {
  expect(
    zonedWeeklyRunAt('Sun', '02:30', 'Asia/Tokyo', new Date('2026-03-29T00:00:00Z'))
  ).toBe('Sat 17:30');
  expect(
    zonedWeeklyRunAt('Sun', '02:30', 'America/New_York', new Date('2026-01-04T12:00:00Z'))
  ).toBe('Sun 07:30');
  expect(
    zonedWeeklyRunAt('Sun', '02:30', 'America/New_York', new Date('2026-07-05T12:00:00Z'))
  ).toBe('Sun 06:30');
  expect(
    zonedWeeklyRunAt('Sun', '02:30', 'Europe/Berlin', new Date('2026-01-04T12:00:00Z'))
  ).toBe('Sun 01:30');
});

test('a spring-forward gap shifts the local schedule forward consistently', () => {
  expect(
    zonedTimeToUtcRunAt('02:30', 'Europe/Berlin', new Date('2026-03-29T00:30:00Z'))
  ).toBe('01:30');
  expect(
    zonedTimeToUtcRunAt('02:30', 'America/New_York', new Date('2026-03-08T05:00:00Z'))
  ).toBe('07:30');
  expect(
    zonedWeeklyRunAt('Sun', '02:30', 'Europe/Berlin', new Date('2026-03-29T00:30:00Z'))
  ).toBe('Sun 01:30');
  expect(
    zonedWeeklyRunAt('Sun', '02:30', 'America/New_York', new Date('2026-03-08T05:00:00Z'))
  ).toBe('Sun 07:30');
});

test('timezone validation rejects -UTC and invalid IANA names client-side', async ({ page }) => {
  expect(isValidIanaTimezone('-UTC')).toBe(false);
  expect(isValidIanaTimezone('+UTC')).toBe(false);
  expect(isValidIanaTimezone('Foo/Bar')).toBe(false);
  expect(isValidIanaTimezone('Europe/Berlin')).toBe(true);
  expect(isValidIanaTimezone('UTC')).toBe(true);

  const mock = await mockWizard(page, { steps: { welcome: 'done' }, settings: { timezone: 'UTC' } });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Server basics', exact: true })).toBeVisible();
  const timezoneInput = page.getByLabel('Timezone');
  await timezoneInput.fill('-UTC');
  await expect(page.getByTestId('setup-timezone-invalid')).toBeVisible();
  await page.getByRole('button', { name: 'Continue' }).click();
  await expect(page.getByRole('alert')).toContainText('Use a valid IANA timezone');
  expect(mock.settingsPuts).toHaveLength(0);
  await expect(page.getByRole('heading', { name: 'Server basics', exact: true })).toBeVisible();

  await timezoneInput.fill('Europe/Berlin');
  await expect(page.getByText(/Current time there:/)).toBeVisible();
  await expect(page.getByTestId('setup-timezone-invalid')).toHaveCount(0);
});

test('server basics Continue cannot be redirected by a stepper click while its save is in flight', async ({
  page
}) => {
  const gate = deferred();
  const mock = await mockWizard(page, {
    steps: { welcome: 'done' },
    settings: { timezone: 'UTC' },
    settingsPutGate: gate.promise
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Server basics', exact: true })).toBeVisible();
  await page.getByLabel('Server display name').fill('Family NAS');
  const putStarted = page.waitForRequest(
    (request) =>
      request.url().endsWith('/api/system/settings') && request.method() === 'PUT'
  );
  await page.getByRole('button', { name: 'Continue' }).click();
  await putStarted;

  const foldersCrumb = page.getByRole('button', { name: /4\. Folders/ });
  await expect(foldersCrumb).toBeDisabled();
  await foldersCrumb.dispatchEvent('click');
  await page.waitForTimeout(100);
  await expect(page.getByRole('heading', { name: 'Server basics', exact: true })).toBeVisible();

  gate.resolve(undefined);
  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'People', exact: true })).toHaveCount(0);
  expect(mock.stepPuts).toEqual([{ step: 'server', status: 'done' }]);
  expect(mock.folderCreates).toHaveLength(0);
});

test('welcome shows the health cards and moves to server basics', async ({ page }) => {
  const mock = await mockWizard(page, { steps: {} });
  await page.goto('/setup');

  await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toBeVisible();
  await expect(page.locator('#setup-step-heading')).toBeFocused();
  await expect(page.getByRole('button', { name: /1\. Welcome/ })).toHaveAttribute(
    'aria-current',
    'step'
  );
  await expect(page.getByTestId('setup-health-system')).toContainText('test-node');
  await expect(page.getByTestId('setup-health-storage')).toContainText('2 free disks ready for storage');
  await expect(page.getByTestId('setup-health-storage')).toContainText('HDD');
  await expect(page.getByTestId('setup-health-apps')).toContainText('No apps installed yet');
  await expect(page.getByTestId('setup-health-vms')).toContainText('KVM is available');
  await expect(page.getByTestId('setup-health-vms')).toContainText('4 cores');

  await page.getByRole('button', { name: 'Get started' }).click();
  const serverHeading = page.getByRole('heading', { name: 'Server basics', exact: true });
  await expect(serverHeading).toBeVisible();
  await expect(serverHeading).toBeFocused();
  await expect(page.getByRole('button', { name: /2\. Server basics/ })).toHaveAttribute(
    'aria-current',
    'step'
  );
  await expect(page.getByRole('button', { name: /1\. Welcome/ })).not.toHaveAttribute(
    'aria-current',
    'step'
  );
  expect(mock.stepPuts).toEqual([{ step: 'welcome', status: 'done' }]);
});

test('welcome surfaces partial system and VM failures and recovers on retry', async ({ page }) => {
  await mockWizard(page, {
    steps: {},
    failOnce: [
      '/api/system/version',
      '/api/dashboard',
      '/api/virt/capabilities',
      '/api/virt/vms'
    ]
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toBeVisible();
  await expect(page.getByTestId('setup-health-system')).toContainText('Could not read the Naslos/Talos versions');
  await expect(page.getByTestId('setup-health-system')).toContainText('Could not read host information');
  await expect(page.getByTestId('setup-health-system')).toContainText('This server is ready');
  await expect(page.getByTestId('setup-health-vms')).toContainText('Could not read virtual-machine support');
  await expect(page.getByTestId('setup-health-vms')).toContainText('Could not read the virtual machines');
  await expect(page.getByTestId('setup-health-vms')).toContainText('Unknown RAM');
  await expect(page.getByTestId('setup-health-storage')).toContainText('2 free disks ready for storage');

  await page.getByRole('button', { name: 'Retry checks' }).click();
  await expect(page.getByTestId('setup-health-system')).not.toContainText('Could not read');
  await expect(page.getByTestId('setup-health-system')).toContainText('test-node');
  await expect(page.getByTestId('setup-health-system')).toContainText('1.0.0');
  await expect(page.getByTestId('setup-health-vms')).not.toContainText('Could not read');
  await expect(page.getByTestId('setup-health-vms')).toContainText('KVM is available');
  await expect(page.getByTestId('setup-health-vms')).toContainText('16 GiB RAM');
  await expect(page.getByTestId('setup-health-vms')).toContainText('4 cores');
  await expect(page.getByRole('button', { name: 'Retry checks' })).toHaveCount(0);
});

test('server basics saves the display name and timezone in node settings', async ({ page }) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done' },
    settings: { displayName: '', timezone: 'UTC' }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Server basics', exact: true })).toBeVisible();

  await page.getByLabel('Server display name').fill('Family NAS');
  await page.getByLabel('Timezone').fill('Europe/Berlin');
  await expect(page.getByText(/Current time there:/)).toBeVisible();
  await page.getByRole('button', { name: 'Continue' }).click();

  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
  expect(mock.settingsPuts).toEqual([
    { server: { displayName: 'Family NAS', timezone: 'Europe/Berlin' } }
  ]);
  expect(mock.stepPuts).toEqual([{ step: 'server', status: 'done' }]);
});

test('resumes at the first incomplete step when setup state is partially done', async ({ page }) => {
  await mockWizard(page, {
    steps: {
      welcome: 'done',
      server: 'done',
      storage: 'done',
      folders: 'skipped',
      people: 'skipped'
    }
  });
  await page.goto('/setup');
  const alertsHeading = page.getByRole('heading', { name: 'Alerts', exact: true });
  await expect(alertsHeading).toBeVisible();
  await expect(alertsHeading).toBeFocused();
  await expect(page.getByRole('button', { name: /6\. Alerts/ })).toHaveAttribute(
    'aria-current',
    'step'
  );
  await expect(page.getByRole('button', { name: /1\. Welcome \(done\)/ })).toBeVisible();
  await expect(page.getByRole('button', { name: /4\. Folders \(skipped\)/ })).toBeVisible();

  // The stepper is keyboard-operable: focus a step button and activate it with Enter.
  const serverCrumb = page.getByRole('button', { name: /2\. Server basics/ });
  await serverCrumb.focus();
  await page.keyboard.press('Enter');
  const serverHeading = page.getByRole('heading', { name: 'Server basics', exact: true });
  await expect(serverHeading).toBeVisible();
  await expect(serverHeading).toBeFocused();
  await expect(serverCrumb).toHaveAttribute('aria-current', 'step');
});

test('skip persists the skipped status and advances; remote access shares the guided flow', async ({
  page
}) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done', folders: 'done', people: 'done' }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Alerts', exact: true })).toBeVisible();

  await page.getByRole('button', { name: 'Skip this step' }).click();
  await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Create a free NetBird account' })).toBeVisible();
  await expect(page.getByLabel('Setup key')).toBeVisible();
  expect(mock.stepPuts).toEqual([{ step: 'alerts', status: 'skipped' }]);

  await page.getByRole('button', { name: 'Skip this step' }).click();
  await expect(page.getByRole('heading', { name: 'Backup', exact: true })).toBeVisible();
  expect(mock.stepPuts).toEqual([
    { step: 'alerts', status: 'skipped' },
    { step: 'remote', status: 'skipped' }
  ]);
  await expect(
    page.getByText(
      'You can set up Buddy or cloud backup from Backup after setup, or skip this step and do it later.'
    )
  ).toBeVisible();
  await expect(page.getByText('Open Backup after setup to connect another Naslos node.')).toBeVisible();
  await expect(page.getByText('Open Backup after setup to add a cloud destination.')).toBeVisible();
});

test('storage consent names disks by model and serial, never sends unticked serials, and polls job progress', async ({
  page
}) => {
  const running = jobFixture({
    steps: [
      { id: 'preflight', label: 'Verify disks and plan', state: 'succeeded' },
      { id: 'create-pool', label: 'Create tank', state: 'running' },
      { id: 'verify', label: 'Verify pool', state: 'pending' }
    ],
    progress: { completed: 1, total: 3 }
  });
  const succeeded = jobFixture({
    state: 'succeeded',
    steps: [
      { id: 'preflight', label: 'Verify disks and plan', state: 'succeeded' },
      { id: 'create-pool', label: 'Create tank', state: 'succeeded' },
      { id: 'verify', label: 'Verify pool', state: 'succeeded' }
    ],
    progress: { completed: 3, total: 3 }
  });
  const gate = deferred();
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    jobGate: { running, succeeded, promise: gate.promise }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
  await expect(page.getByText('What matters most?')).toBeVisible();

  await page.getByRole('button', { name: 'Review plan' }).click();
  await expect(page.getByRole('heading', { name: 'Almost done' })).toBeVisible();
  await expect(page.getByText('4.0 GiB', { exact: true })).toBeVisible();
  await expect(page.getByText('Tolerates 1 disk failure')).toBeVisible();

  // Only the data-bearing disk has an erase consent box, named by model and serial.
  const eraseBox = page.getByRole('checkbox', { name: /WD Red 4TB.*serial SER-A/ });
  await expect(eraseBox).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Seagate IronWolf.*serial SER-B/ })).toHaveCount(0);
  await expect(page.getByText('Tick every disk you agree to erase.')).toBeVisible();
  const applyButton = page.getByRole('button', { name: 'Apply storage plan' });
  await expect(applyButton).toBeDisabled();

  // Ticking the box sends exactly that serial.
  await eraseBox.check();
  await expect(applyButton).toBeEnabled();
  await page.getByRole('checkbox', { name: /Check drives first/ }).check();
  await applyButton.click();

  await expect(page.getByTestId('setup-storage-job')).toBeVisible();
  await expect(page.getByText('1 of 3 steps complete')).toBeVisible();
  // The running fixture is held until the test explicitly releases it.
  await page.waitForTimeout(500);
  await expect(page.getByText('1 of 3 steps complete')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toHaveCount(0);
  const foldersCrumb = page.getByRole('button', { name: /4\. Folders/ });
  await expect(foldersCrumb).toBeDisabled();
  await foldersCrumb.dispatchEvent('click');
  await page.waitForTimeout(100);
  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
  gate.resolve(undefined);
  await expect(page.getByText('3 of 3 steps complete')).toBeVisible({ timeout: 10_000 });
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible();
  expect(mock.applyBodies).toEqual([
    {
      action: 'create',
      plan: 'balanced',
      poolName: 'tank',
      consentToken: 'tok-balanced',
      startFresh: false,
      checkDrives: true,
      eraseConsent: ['SER-A']
    }
  ]);
  expect(mock.jobReads.every((id) => id === 'job-1')).toBe(true);
  expect(mock.stepPuts).toContainEqual({ step: 'storage', status: 'done' });

  await page.getByRole('button', { name: 'Continue' }).click();
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
});

test('prototype-named disk serials are never pre-ticked or consented silently', async ({ page }) => {
  const succeeded = jobFixture({ state: 'succeeded', progress: { completed: 3, total: 3 } });
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [prototypeSerialPlan()],
    jobs: [succeeded]
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  await expect(page.getByRole('heading', { name: 'Almost done' })).toBeVisible();

  const constructorBox = page.getByRole('checkbox', { name: /Prototype One.*serial constructor/ });
  const protoBox = page.getByRole('checkbox', { name: /Prototype Two.*serial __proto__/ });
  await expect(constructorBox).not.toBeChecked();
  await expect(protoBox).not.toBeChecked();
  await expect(page.getByRole('button', { name: 'Apply storage plan' })).toBeDisabled();

  await constructorBox.check();
  await expect(page.getByRole('button', { name: 'Apply storage plan' })).toBeDisabled();
  await protoBox.check();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible();
  expect(mock.applyBodies).toEqual([
    {
      action: 'create',
      plan: 'balanced',
      poolName: 'tank',
      consentToken: 'tok-proto',
      startFresh: false,
      checkDrives: false,
      eraseConsent: ['constructor', '__proto__']
    }
  ]);
});

test('storage Continue retries a failed done save before advancing', async ({ page }) => {
  const succeeded = jobFixture({ state: 'succeeded', progress: { completed: 3, total: 3 } });
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [noDataPlan()],
    jobs: [succeeded],
    failOnce: ['/api/setup/steps/storage']
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible();
  await expect(page.getByRole('alert')).toContainText('temporary failure');
  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();

  await page.getByRole('button', { name: 'Continue' }).click();
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
  expect(mock.stepPuts).toEqual([{ step: 'storage', status: 'done' }]);
});

test('a plan with no data disks sends no eraseConsent at all', async ({ page }) => {
  const succeeded = jobFixture({ state: 'succeeded', progress: { completed: 3, total: 3 } });
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [noDataPlan()],
    jobs: [succeeded]
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Review plan' }).click();
  await expect(page.getByRole('heading', { name: 'Almost done' })).toBeVisible();
  await expect(page.getByText(/Disks that will be erased/)).toHaveCount(0);
  await page.getByRole('button', { name: 'Apply storage plan' }).click();
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible();
  expect(mock.applyBodies).toHaveLength(1);
  expect(mock.applyBodies[0]).not.toHaveProperty('eraseConsent');
  expect(mock.applyBodies[0]).not.toHaveProperty('confirm');
});

test('a 409 from apply re-plans with a clear message and clears the consent ticks', async ({ page }) => {
  const refreshed = planFixture();
  refreshed.plans.balanced.consentToken = 'tok-balanced-refreshed';
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [planFixture(), refreshed],
    applySequence: [
      {
        status: 409,
        body: { error: 'disk /dev/sdb contains data (signatures: ext4) and the erase consent does not name its serial SER-A; add it to eraseConsent' }
      }
    ]
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  await page.getByRole('checkbox', { name: /WD Red 4TB.*serial SER-A/ }).check();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();

  await expect(page.getByTestId('setup-storage-replan')).toContainText(
    'A disk or pool changed since planning'
  );
  await expect(page.getByTestId('setup-storage-replan')).toContainText('eraseConsent');
  await expect.poll(() => mock.planCalls.length).toBe(2);
  expect(mock.applyBodies).toHaveLength(1);
  await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
  // The refreshed plan is back at the choice step, so nothing stale can apply.
  await expect(page.getByRole('button', { name: 'Review plan' })).toBeVisible();
  await page.getByRole('button', { name: 'Review plan' }).click();
  const eraseBox = page.getByRole('checkbox', { name: /WD Red 4TB.*serial SER-A/ });
  await expect(eraseBox).not.toBeChecked();
  await expect(page.getByRole('button', { name: 'Apply storage plan' })).toBeDisabled();
});

test('a running-job 409 keeps the reviewed plan and consent ticks', async ({ page }) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [planFixture()],
    applySequence: [
      {
        status: 409,
        body: {
          error: 'a storage setup job is already running (job-abc); wait for it to finish',
          code: 'setup_job_running'
        }
      }
    ]
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  const eraseBox = page.getByRole('checkbox', { name: /WD Red 4TB.*serial SER-A/ });
  await eraseBox.check();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();

  await expect(page.getByText(/storage setup job is already running/i)).toBeVisible();
  await expect(page.getByTestId('setup-storage-replan')).toHaveCount(0);
  await expect(eraseBox).toBeChecked();
  await expect(page.getByRole('button', { name: 'Apply storage plan' })).toBeEnabled();
  expect(mock.planCalls).toHaveLength(1);
  expect(mock.applyBodies).toHaveLength(1);
});

test('an expired consent token refreshes the plan automatically and clears the ticks', async ({
  page
}) => {
  const refreshed = planFixture();
  refreshed.plans.balanced.consentToken = 'tok-balanced-refreshed';
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [planFixture(), refreshed],
    applySequence: [
      {
        status: 400,
        body: {
          error: 'the consent token has expired; re-run POST /api/setup/plan',
          code: 'consent_token_stale'
        }
      }
    ]
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  await page.getByRole('checkbox', { name: /WD Red 4TB.*serial SER-A/ }).check();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();

  await expect(page.getByTestId('setup-storage-replan')).toContainText('Storage plan expired, refreshed');
  await expect.poll(() => mock.planCalls.length).toBe(2);
  await expect(page.getByRole('button', { name: 'Review plan' })).toBeVisible();
  await page.getByRole('button', { name: 'Review plan' }).click();
  const eraseBox = page.getByRole('checkbox', { name: /WD Red 4TB.*serial SER-A/ });
  await expect(eraseBox).not.toBeChecked();
  await expect(page.getByRole('button', { name: 'Apply storage plan' })).toBeDisabled();
  expect(mock.applyBodies).toHaveLength(1);
});

test('start fresh requires the exact typed confirmation and erase consent for in-pool disks', async ({
  page
}) => {
  const succeeded = jobFixture({ state: 'succeeded', progress: { completed: 3, total: 3 } });
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [startFreshPlan(), startFreshPlan()],
    jobs: [succeeded]
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Storage is already set up' })).toBeVisible();
  await expect(page.getByTestId('setup-storage-existing')).toContainText('old');

  await page.getByRole('button', { name: 'Start fresh instead' }).click();
  await expect(page.getByText('Start fresh is selected')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Review plan' })).toBeVisible();
  await page.getByRole('button', { name: 'Review plan' }).click();
  await expect(page.getByRole('heading', { name: 'Almost done' })).toBeVisible();
  await expect(page.getByText(/Start fresh will permanently destroy/)).toBeVisible();

  // A start-fresh plan needs consent for an in-pool disk even without signatures.
  const box1 = page.getByRole('checkbox', { name: /Old Drive 4TB.*serial OLD1/ });
  const box2 = page.getByRole('checkbox', { name: /Old Drive 4TB.*serial OLD2/ });
  await expect(box1).toBeVisible();
  await expect(box2).toBeVisible();
  await expect(box1).not.toBeChecked();
  await expect(box2).not.toBeChecked();
  const applyButton = page.getByRole('button', { name: 'Start fresh and apply' });
  await expect(applyButton).toBeDisabled();

  await box1.check();
  await box2.check();
  const confirm = page.getByLabel('Type "start fresh" to confirm');
  await confirm.fill('START FRESH');
  await expect(applyButton).toBeDisabled();
  await confirm.fill('start fresh ');
  await expect(applyButton).toBeDisabled();
  await confirm.fill('start fresh');
  await expect(applyButton).toBeEnabled();

  await applyButton.click();
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible();
  expect(mock.planCalls).toHaveLength(2);
  expect(mock.planCalls[1].startFresh).toBe(true);
  expect(mock.applyBodies).toEqual([
    {
      action: 'create',
      plan: 'balanced',
      poolName: 'tank',
      consentToken: 'tok-fresh-balanced',
      startFresh: true,
      checkDrives: false,
      eraseConsent: ['OLD1', 'OLD2'],
      confirm: 'start fresh'
    }
  ]);
});

test('import lists contents while a pool exists and keeps existing pools untouched', async ({ page }) => {
  const succeeded = jobFixture({ state: 'succeeded', action: 'import', poolNames: ['oldpool'], progress: { completed: 3, total: 3 } });
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [importPlan()],
    jobs: [succeeded]
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Storage is already set up' })).toBeVisible();
  await expect(page.getByText('oldpool', { exact: true })).toBeVisible();
  await expect(page.getByText(/2 datasets · 1 share · 1 app/)).toBeVisible();
  await expect(page.getByText('Datasets: oldpool/media, oldpool/photos')).toBeVisible();
  await expect(page.getByText('Shares: Media', { exact: true })).toBeVisible();
  await expect(page.getByText('Apps: jellyfin', { exact: true })).toBeVisible();

  const poolBox = page.getByRole('checkbox', { name: /oldpool/ });
  await poolBox.check();
  await page.getByRole('button', { name: 'Review import' }).click();
  await expect(page.getByRole('heading', { name: 'Almost done' })).toBeVisible();
  await expect(
    page.getByTestId('setup-storage-summary').getByText('oldpool', { exact: true })
  ).toBeVisible();

  const keepBox = page.getByRole('checkbox', { name: /Keep existing pools untouched/ });
  const importButton = page.getByRole('button', { name: 'Import pool' });
  await expect(keepBox).not.toBeChecked();
  await expect(importButton).toBeDisabled();
  await keepBox.check();
  await expect(importButton).toBeEnabled();
  await page.getByRole('checkbox', { name: /Check drives first/ }).check();
  await importButton.click();

  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible();
  expect(mock.applyBodies).toEqual([
    {
      action: 'import',
      importPools: [{ name: 'oldpool', consentToken: 'tok-import-oldpool' }],
      checkDrives: true
    }
  ]);
  expect(mock.applyBodies[0]).not.toHaveProperty('eraseConsent');
});

test('a transient job poll error is cleared when a later poll succeeds', async ({ page }) => {
  const succeeded = jobFixture({ state: 'succeeded', progress: { completed: 3, total: 3 } });
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [noDataPlan()],
    jobs: [{ httpStatus: 500, body: { error: 'temporary outage' } }, succeeded]
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();

  await expect(page.getByText(/Could not read job progress/)).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Storage is ready' })).toBeVisible({ timeout: 10_000 });
  await expect(page.getByText(/Could not read job progress/)).toHaveCount(0);
  expect(mock.jobReads.length).toBeGreaterThanOrEqual(2);
  await page.getByRole('button', { name: 'Continue' }).click();
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
});

test('a 404 job poll stops retrying and shows a terminal error', async ({ page }) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [noDataPlan()],
    jobs: [{ httpStatus: 404, body: { error: 'job not found' } }]
  });
  await page.goto('/setup');
  await page.getByRole('button', { name: 'Review plan' }).click();
  await page.getByRole('button', { name: 'Apply storage plan' }).click();

  await expect(page.getByText('job not found')).toBeVisible();
  await page.waitForTimeout(1200);
  expect(mock.jobReads).toHaveLength(1);
});

test('a re-plan drops import selections that are no longer importable', async ({ page }) => {
  const gone = importPlan();
  gone.importablePools = [];
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done' },
    plans: [importPlan(), gone],
    applySequence: [
      { status: 409, body: { error: 'pool oldpool changed since planning; re-run POST /api/setup/plan' } }
    ]
  });
  await page.goto('/setup');
  await page.getByRole('checkbox', { name: /oldpool/ }).check();
  await page.getByRole('button', { name: 'Review import' }).click();
  await page.getByRole('checkbox', { name: /Keep existing pools untouched/ }).check();
  await page.getByRole('button', { name: 'Import pool' }).click();

  await expect(page.getByTestId('setup-storage-replan')).toContainText('changed since planning');
  await expect.poll(() => mock.planCalls.length).toBe(2);
  await expect(page.getByRole('heading', { name: 'Storage is already set up' })).toBeVisible();
  await expect(page.getByText('oldpool', { exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Review import' })).toHaveCount(0);
  expect(mock.applyBodies).toHaveLength(1);
});

test('folders surfaces a folder-list load failure and keeps Create disabled while retrying', async ({
  page
}) => {
  const gate = deferred();
  await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done' },
    existingFolders: [{ name: 'Documents' }],
    pools: ['tank'],
    failOnce: ['/api/folders'],
    foldersGetGate: gate.promise
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
  await expect(page.getByTestId('setup-folders-error')).toContainText('Could not load existing folders');
  await expect(page.getByRole('button', { name: 'Create selected folders' })).toBeDisabled();

  await page.getByRole('button', { name: 'Retry folder list' }).click();
  await expect(page.getByRole('button', { name: 'Retry folder list' })).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Create selected folders' })).toBeDisabled();
  await expect(page.getByTestId('setup-folders-error')).toBeVisible();
  gate.resolve(undefined);
  await expect(page.getByTestId('setup-folders-error')).toHaveCount(0);
  await expect(page.getByText('Already exists')).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Documents/ })).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Create selected folders' })).toBeEnabled();
});

test('folders creates the selected presets through POST /api/folders', async ({ page }) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done' },
    existingFolders: [{ name: 'Documents' }],
    pools: ['tank']
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
  await expect(page.getByText('Already exists')).toBeVisible();
  await expect(page.getByText(/Keep versions saves a daily snapshot at 02:00 UTC/)).toBeVisible();

  await page.getByRole('button', { name: 'Create selected folders' }).click();
  await expect(page.getByText('Created', { exact: true })).toHaveCount(2);
  expect(mock.folderCreates).toEqual([
    {
      name: 'Photos',
      pool: 'tank',
      preset: 'group-write',
      timeMachine: false,
      keepVersions: true
    },
    {
      name: 'Media',
      pool: 'tank',
      preset: 'group-read',
      timeMachine: false,
      keepVersions: false
    }
  ]);

  await page.getByRole('button', { name: 'Continue' }).click();
  await expect(page.getByRole('heading', { name: 'People', exact: true })).toBeVisible();
  expect(mock.stepPuts).toEqual([{ step: 'folders', status: 'done' }]);
});

test('folder creation locks stepper navigation until the POSTs settle', async ({ page }) => {
  const gate = deferred();
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done' },
    pools: ['tank'],
    folderPostGate: gate.promise
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
  const postStarted = page.waitForRequest(
    (request) => request.url().endsWith('/api/folders') && request.method() === 'POST'
  );
  await page.getByRole('button', { name: 'Create selected folders' }).click();
  await postStarted;

  const peopleCrumb = page.getByRole('button', { name: /5\. People/ });
  await expect(peopleCrumb).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Skip setup' })).toBeDisabled();
  await peopleCrumb.dispatchEvent('click');
  await page.waitForTimeout(100);
  await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();

  gate.resolve(undefined);
  await expect(page.getByText('Created', { exact: true })).toHaveCount(3);
  await expect(peopleCrumb).toBeEnabled();
  await expect(page.getByRole('button', { name: 'Skip setup' })).toBeEnabled();
  expect(mock.folderCreates).toHaveLength(3);
});

test('people adds a household user with the standard group', async ({ page }) => {
  const mock = await mockWizard(page, { steps: { welcome: 'done', server: 'done', storage: 'done', folders: 'skipped' } });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'People', exact: true })).toBeVisible();

  await page.getByLabel('Username').fill('anna');
  await page.getByLabel('First name').fill('Anna');
  await page.getByLabel('Last name').fill('Example');
  await page.getByLabel('Password').fill('CorrectHorse1!');
  await page.getByRole('button', { name: 'Add person' }).click();

  await expect(page.getByText('anna can now sign in')).toBeVisible();
  expect(mock.userCreates).toEqual([
    {
      uid: 'anna',
      displayName: 'Anna Example',
      firstName: 'Anna',
      lastName: 'Example',
      email: '',
      password: 'CorrectHorse1!',
      groups: ['naslos_users']
    }
  ]);
  await page.getByRole('button', { name: 'Continue' }).click();
  await expect(page.getByRole('heading', { name: 'Alerts', exact: true })).toBeVisible();
});

test('a partial user creation failure refreshes the account list and says the account may exist', async ({
  page
}) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done', folders: 'skipped' },
    userFailure: { status: 500, error: 'password sync failed', creates: true }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'People', exact: true })).toBeVisible();

  await page.getByLabel('Username').fill('anna');
  await page.getByLabel('First name').fill('Anna');
  await page.getByLabel('Last name').fill('Example');
  await page.getByLabel('Password').fill('CorrectHorse1!');
  await page.getByRole('button', { name: 'Add person' }).click();

  await expect(page.getByRole('alert')).toContainText('the account may have been created');
  await expect(page.getByRole('alert')).toContainText('password sync failed');
  await expect(page.getByText('Anna Example')).toBeVisible();
  expect(mock.userCreates).toHaveLength(1);
});

test('a partial user creation failure says when the list could not be refreshed', async ({
  page
}) => {
  await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done', folders: 'skipped' },
    userFailure: {
      status: 500,
      error: 'password sync failed',
      creates: true,
      refreshFails: true
    }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'People', exact: true })).toBeVisible();
  await page.getByLabel('Username').fill('anna');
  await page.getByLabel('First name').fill('Anna');
  await page.getByLabel('Last name').fill('Example');
  await page.getByLabel('Password').fill('CorrectHorse1!');
  await page.getByRole('button', { name: 'Add person' }).click();

  await expect(
    page.getByText(
      'Could not add this person: password sync failed (the account may have been created; the list could not be refreshed).'
    )
  ).toBeVisible();
  await expect(page.getByText(/the list was refreshed/)).toHaveCount(0);
});

test('alerts reuses the existing SMTP settings and test-send endpoint', async ({ page }) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done', folders: 'skipped', people: 'skipped' }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Alerts', exact: true })).toBeVisible();
  await expect(page.getByRole('radio', { name: /Email/ })).toBeChecked();

  await page.getByRole('checkbox', { name: /Enable SMTP/ }).check();
  await page.getByLabel('SMTP Host').fill('smtp.lan');
  await page.getByLabel('From').fill('nas@home.test');
  await page.getByRole('textbox', { name: 'To', exact: true }).fill('ops@home.test');
  await page.getByRole('button', { name: 'Save SMTP' }).click();
  await expect(page.getByText('SMTP settings saved successfully!')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Send Test' })).toBeEnabled();
  await page.getByRole('button', { name: 'Send Test' }).click();
  await expect(page.getByText('Test email sent!')).toBeVisible();
  expect(mock.smtpPuts).toHaveLength(1);
  expect(mock.smtpPuts[0]).toMatchObject({
    enabled: true,
    host: 'smtp.lan',
    from: 'nas@home.test',
    to: ['ops@home.test']
  });
  expect(mock.smtpTests).toHaveLength(1);

  await page.getByRole('radio', { name: /ntfy push/ }).check();
  await expect(page.getByRole('button', { name: 'Save Settings' })).toBeVisible();
});

test('starter packs only offer live catalog charts and install through the Easy dialog', async ({ page }) => {
  const mock = await mockWizard(page, {
    steps: { welcome: 'done', server: 'done', storage: 'done', folders: 'done', people: 'done', alerts: 'skipped', remote: 'skipped', backup: 'skipped' },
    catalog: catalogEntries()
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Apps', exact: true })).toBeVisible();

  // Media pack has only Jellyfin from the live catalog; absent charts are hidden.
  const mediaPack = page.getByTestId('setup-pack-media');
  await expect(mediaPack).toBeVisible();
  await expect(mediaPack).toContainText('Jellyfin');
  await expect(mediaPack).not.toContainText('Radarr');
  await expect(mediaPack).not.toContainText('Sonarr');
  await expect(page.getByTestId('setup-pack-home')).toHaveCount(0);
  await expect(page.getByTestId('setup-pack-photos-docs')).toContainText('Immich');
  await expect(page.getByTestId('setup-pack-passwords')).toContainText('Vaultwarden');

  await page.getByRole('button', { name: 'Install Jellyfin' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Install Jellyfin' })).toBeVisible();
  await dialog.getByRole('button', { name: 'Install Jellyfin' }).click();
  await expect(dialog).toHaveCount(0);

  expect(mock.appInstalls).toHaveLength(1);
  expect(mock.appInstalls[0]).toMatchObject({
    name: 'jellyfin',
    confirmed: true,
    values: { timezone: 'UTC', puid: 1000, pgid: 1000 },
    baseDomain: 'home.test'
  });
  await expect(page.getByText(/Installing Jellyfin… It will appear in Apps/)).toBeVisible();
  await expect(page.getByText('Installed').first()).toBeVisible();
  await expect(page.getByText(/Install of Jellyfin failed/)).toHaveCount(0);
});

test('apps keeps an installed-list failure visible and disables Install while retrying', async ({
  page
}) => {
  const gate = deferred();
  await mockWizard(page, {
    steps: {
      welcome: 'done',
      server: 'done',
      storage: 'done',
      folders: 'done',
      people: 'done',
      alerts: 'done',
      remote: 'skipped',
      backup: 'skipped'
    },
    failOnce: ['/api/apps'],
    appsGetGate: gate.promise
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Apps', exact: true })).toBeVisible();
  await expect(page.getByTestId('setup-apps-installed-error')).toContainText(
    'Could not check which apps are already installed'
  );
  await expect(page.getByRole('button', { name: 'Install Jellyfin' })).toBeDisabled();

  await page.getByRole('button', { name: 'Retry installed apps' }).click();
  await expect(page.getByRole('button', { name: 'Retry installed apps' })).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Install Jellyfin' })).toBeDisabled();
  await expect(page.getByTestId('setup-apps-installed-error')).toBeVisible();
  gate.resolve(undefined);
  await expect(page.getByTestId('setup-apps-installed-error')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Install Jellyfin' })).toBeEnabled();
});

test('finish shows progress, calls POST /api/setup/complete and returns to the dashboard', async ({
  page
}) => {
  const mock = await mockWizard(page, {
    steps: {
      welcome: 'done',
      server: 'done',
      storage: 'done',
      folders: 'done',
      people: 'skipped',
      alerts: 'skipped',
      remote: 'skipped',
      backup: 'skipped',
      apps: 'skipped'
    }
  });
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Finish', exact: true })).toBeVisible();
  await expect(page.getByRole('progressbar', { name: 'Setup progress' })).toHaveAttribute(
    'aria-valuenow',
    '9'
  );
  await expect(page.getByRole('button', { name: 'Finish setup' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Skip this step' })).toHaveCount(0);
  await page.getByRole('button', { name: 'Finish setup' }).click();
  await page.waitForURL((url) => url.pathname === '/');
  expect(mock.completeCalls).toBe(1);
  await expect(page.getByRole('heading', { name: 'Home', exact: true })).toBeVisible();
});

for (const theme of ['dark', 'light'] as const) {
  test(`setup wizard step layouts are axe-clean in the ${theme} theme`, async ({ page }) => {
    test.setTimeout(120_000);
    await preferTheme(page, theme);
    await mockWizard(page, { steps: {} });
    await page.goto('/setup');
    await expect(page.getByRole('heading', { name: 'First-time setup', exact: true })).toBeVisible();
    await expect(page.getByTestId('setup-health-system')).toContainText('test-node');
    await expectAxeClean(page, `setup welcome (${theme} theme)`);

    await page.getByRole('button', { name: /2\. Server basics/ }).click();
    await expect(page.getByRole('heading', { name: 'Server basics', exact: true })).toBeVisible();
    await expect(page.getByLabel('Server display name')).toBeVisible();
    await expectAxeClean(page, `setup server basics (${theme} theme)`);

    await page.getByRole('button', { name: /3\. Storage/ }).click();
    await expect(page.getByRole('heading', { name: 'Storage', exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Review plan' })).toBeVisible();
    await expectAxeClean(page, `setup storage choose (${theme} theme)`);
    await page.getByRole('button', { name: 'Review plan' }).click();
    await expect(page.getByRole('heading', { name: 'Almost done' })).toBeVisible();
    await expectAxeClean(page, `setup storage summary (${theme} theme)`);

    await page.getByRole('button', { name: /4\. Folders/ }).click();
    await expect(page.getByRole('heading', { name: 'Folders', exact: true })).toBeVisible();
    await expect(page.getByText('Choose folders to create')).toBeVisible();
    await expectAxeClean(page, `setup folders (${theme} theme)`);

    await page.getByRole('button', { name: /5\. People/ }).click();
    await expect(page.getByRole('heading', { name: 'People', exact: true })).toBeVisible();
    await expect(page.getByText('People who can sign in')).toBeVisible();
    await expectAxeClean(page, `setup people (${theme} theme)`);

    await page.getByRole('button', { name: /6\. Alerts/ }).click();
    await expect(page.getByRole('heading', { name: 'Alerts', exact: true })).toBeVisible();
    await expect(page.getByRole('checkbox', { name: /Enable SMTP/ })).toBeVisible();
    await expectAxeClean(page, `setup alerts (${theme} theme)`);

    await page.getByRole('button', { name: /7\. Remote access/ }).click();
    await expect(page.getByRole('heading', { name: 'Remote access', exact: true })).toBeVisible();
    await expect(page.getByRole('link', { name: 'Create a free NetBird account' })).toBeVisible();
    await expectAxeClean(page, `setup remote access (${theme} theme)`);

    await page.getByRole('button', { name: /8\. Backup/ }).click();
    await expect(page.getByRole('heading', { name: 'Backup', exact: true })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'Buddy backup' })).toBeVisible();
    await expectAxeClean(page, `setup backup (${theme} theme)`);

    await page.getByRole('button', { name: /9\. Apps/ }).click();
    await expect(page.getByRole('heading', { name: 'Apps', exact: true })).toBeVisible();
    await expect(page.getByTestId('setup-pack-media')).toContainText('Jellyfin');
    await expectAxeClean(page, `setup apps (${theme} theme)`);

    await page.getByRole('button', { name: /10\. Finish/ }).click();
    await expect(page.getByRole('heading', { name: 'Finish', exact: true })).toBeVisible();
    await expect(page.getByRole('progressbar', { name: 'Setup progress' })).toBeVisible();
    await expectAxeClean(page, `setup finish (${theme} theme)`);
  });
}
