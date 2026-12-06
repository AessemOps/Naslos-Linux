import { test, expect } from '@playwright/test';

// Disk replacement (FR-STO-16). The live node has no spare disk, so the UI
// assertions stub the pool-health and disk-list responses: no real vdev is
// touched. The API assertions only exercise validation refusals, which never
// reach the agent.

interface Pool {
  name: string;
}

async function firstPool(request: any): Promise<Pool> {
  const res = await request.get('/api/volumes/zfs');
  expect(res.ok(), await res.text()).toBeTruthy();
  const pools = await res.json();
  expect(Array.isArray(pools) && pools.length > 0, 'no pool to test against').toBeTruthy();
  return pools[0];
}

test('replacement validation is refused before the agent is called', async ({ request }) => {
  const pool = await firstPool(request);
  const base = `/api/volumes/zfs/${encodeURIComponent(pool.name)}`;

  const cases: Array<{ path: string; body: any; want: RegExp }> = [
    { path: `${base}/replace`, body: { old: '/dev/sdz9', new: '/dev/sdz8', confirm: 'wrong' }, want: /confirm/ },
    { path: `${base}/replace`, body: { old: '/dev/sdz9', new: 'sdz8', confirm: pool.name }, want: /absolute path/ },
    { path: `${base}/attach`, body: { vdev: 'mirror-0', disk: '/dev/sdz8', confirm: 'wrong' }, want: /confirm/ },
    { path: `${base}/attach`, body: { vdev: 'mirror-0', disk: 'sdz8', confirm: pool.name }, want: /absolute path/ },
    { path: `${base}/detach`, body: { disk: '/dev/sdz9', confirm: 'wrong' }, want: /confirm/ },
    { path: `${base}/offline`, body: { disk: '../etc/passwd' }, want: /disk/ },
  ];

  for (const tc of cases) {
    const res = await request.post(tc.path, { data: tc.body });
    expect(res.status(), JSON.stringify(tc.body)).toBe(400);
    expect(await res.text()).toMatch(tc.want);
  }
});

test('the pool page offers replacement, offline/detach and shows resilver progress', async ({
  page,
  request
}) => {
  const pool = await firstPool(request);
  const healthUrl = `**/api/volumes/zfs/${encodeURIComponent(pool.name)}/health`;

  // A degraded mirror with one FAULTED leg and a resilver in progress. The
  // device names are synthetic; nothing here exists on the node.
  const fakeHealth = {
    name: pool.name,
    state: 'DEGRADED',
    scan: 'resilver in progress since Sun Jan  4 01:00:00 2026',
    errors: 'No known data errors',
    config: [
      {
        name: pool.name,
        state: 'DEGRADED',
        read: '0',
        write: '0',
        cksum: '0',
        devices: [
          {
            name: 'mirror-0',
            state: 'DEGRADED',
            read: '0',
            write: '0',
            cksum: '0',
            devices: [
              { name: '/dev/naslos-faulted', state: 'FAULTED', read: '0', write: '0', cksum: '0' },
              { name: '/dev/naslos-healthy1', state: 'ONLINE', read: '0', write: '0', cksum: '0' },
              { name: '/dev/naslos-healthy2', state: 'ONLINE', read: '0', write: '0', cksum: '0' }
            ]
          }
        ]
      }
    ],
    ioStats: {},
    spares: [{ name: '/dev/naslos-spare', state: 'AVAIL' }],
    scanStatus: {
      function: 'resilver',
      state: 'in progress',
      inProgress: true,
      percent: '35.20',
      rate: '171M/s',
      remaining: '00:42:00',
      detail: 'resilver in progress since Sun Jan  4 01:00:00 2026 · 35.20% done'
    }
  };

  await page.route(healthUrl, (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(fakeHealth) })
  );
  await page.route('**/api/disks', (route) =>
    route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify([{ device: '/dev/naslos-newdisk', size: 8_000_000_000_000, type: 'disk' }])
    })
  );

  const mutations: string[] = [];
  page.on('request', (req) => {
    if (
      req.method() === 'POST' &&
      /\/api\/volumes\/zfs\/[^/]+\/(replace|offline|online|attach|detach)$/.test(
        new URL(req.url()).pathname
      )
    ) {
      mutations.push(req.url());
    }
  });

  await page.goto(`/pools/${pool.name}`);

  // Resilver progress is parsed from the scan status, not just echoed. The
  // scan detail paragraph and the progress span both contain "35.20% done", so
  // scope to the progress span to avoid a strict-mode double match.
  await expect(page.getByRole('heading', { name: 'Resilver in progress' })).toBeVisible();
  await expect(page.getByTestId('scan-progress').getByText('35.20% done', { exact: true })).toBeVisible();

  // A three-leg mirror: the failed leg offers Replace, and because two healthy
  // legs remain, Offline on a healthy leg and Detach are valid. (A two-leg
  // mirror with one FAULTED leg must NOT offer Offline on the survivor; the
  // agent refuses that and the fixture no longer asserts it.)
  await expect(page.getByRole('button', { name: 'Replace disk' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Offline' }).first()).toBeVisible();
  await expect(page.getByRole('button', { name: 'Detach' }).first()).toBeVisible();

  await page.getByRole('button', { name: 'Replace disk' }).click();
  const dialog = page.locator('.fixed.inset-0');
  await expect(dialog.getByRole('heading', { name: 'Replace a failed disk' })).toBeVisible();

  // The in-place checkbox skips the disk list; a wrong pool name keeps the
  // submit disabled and sends nothing.
  await dialog.getByLabel(/Replace in place/).check();
  await dialog.getByLabel('Confirm pool name').fill('not-the-pool');
  await expect(dialog.getByRole('button', { name: 'Replace disk' })).toBeDisabled();
  await dialog.getByLabel('Confirm pool name').fill(pool.name);
  await expect(dialog.getByRole('button', { name: 'Replace disk' })).toBeEnabled();
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await expect(dialog).toBeHidden();
  expect(mutations).toHaveLength(0);

  // Reopening offers the pool's AVAIL hot spare as a replace target (B). The
  // "hot spare" badge and the "Use this pool's hot spare" label both match a
  // bare text query, so assert the badge exactly.
  await page.getByRole('button', { name: 'Replace disk' }).click();
  await expect(dialog.getByText('/dev/naslos-spare')).toBeVisible();
  await expect(dialog.getByText('hot spare', { exact: true })).toBeVisible();
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await expect(dialog).toBeHidden();
});

test('the pool page never tells the operator to run zpool replace by hand', async ({
  page,
  request
}) => {
  const pool = await firstPool(request);
  await page.goto(`/pools/${pool.name}`);
  await expect(page.getByRole('heading', { name: pool.name, exact: true })).toBeVisible();
  await expect(page.getByText('zpool replace')).toHaveCount(0);
});
