import { test, expect } from '@playwright/test';

// The backups page is API-backed throughout: identity, schedules, jobs and the
// receiver report all come from /api/buddy/*. Tests assert rendered values
// against the API rather than placeholders.
//
// Identity comes from the session captured by tests/auth.setup.ts (the Authelia
// cookie). The old
// explicit `Remote-User` header is gone: through Traefik forwardAuth sets it from
// the session, and trustForwardHeader is off, so a client-supplied value is
// ignored anyway.

// The receiver a page-driven send targets is the browser's origin. The API pod
// cannot always resolve that name: the appliance publishes naslos.local over
// mDNS, which cluster DNS does not answer, so a self-send fails with "lookup
// naslos.local: no such host". The self-send tests therefore default to the
// in-cluster API Service (the peer protocol and the stored chains are identical
// either way), so a run with no extra configuration is green.
// NASLOS_RECEIVER_URL overrides it; set it to `origin` to target the browser's
// origin on a network with a real DNS record for the appliance.
const DEFAULT_RECEIVER_URL = 'http://naslos-api.naslos.svc.cluster.local:8080';

function receiverURL(page: import('@playwright/test').Page): string {
  const configured = process.env.NASLOS_RECEIVER_URL?.trim();
  if (configured === 'origin') return new URL(page.url()).origin;
  return configured || DEFAULT_RECEIVER_URL;
}

async function buddyIdentity(request: any): Promise<any> {
  const res = await request.get('/api/buddy/identity');
  expect(res.ok(), await res.text()).toBeTruthy();
  return await res.json();
}

async function firstDataset(request: any): Promise<string | null> {
  const res = await request.get('/api/datasets');
  if (!res.ok()) return null;
  const body = await res.json();
  if (!Array.isArray(body) || body.length === 0) return null;
  // A send streams one dataset and the agent refuses the pool root
  // ("dataset must be <pool>/<name>"), so prefer a child dataset when there is
  // one - which is also all the page's dataset pickers offer.
  const child = body.find((d: any) => typeof d?.name === 'string' && d.name.includes('/'));
  return (child ?? body[0]).name;
}

async function sendDataset(request: any): Promise<string | null> {
  // A dedicated empty dataset per run: its full-send stream is tiny, so the
  // drill finishes in seconds. Reusing a real dataset instead (the first
  // child, which on a filled instance is a whole media library) would chunk
  // that library into the receiver and time the suite out.
  const res = await request.get('/api/datasets');
  if (!res.ok()) return null;
  const body = await res.json();
  const pool = (Array.isArray(body) ? body : [])
    .find((d: any) => typeof d?.name === 'string' && !d.name.includes('/'))?.name;
  if (!pool) return null;
  const name = `buddy-uitest-${Date.now().toString().slice(-6)}`;
  const created = await request.post('/api/datasets', {
    data: { pool, name, options: {} }
  });
  // 409 is a leftover from an interrupted run; the dataset is usable.
  if (![201, 409].includes(created.status())) return null;
  return `${pool}/${name}`;
}

test('backups page shows the instance identity', async ({ page, request }) => {
  const identity = await buddyIdentity(request);

  await page.goto('/backups');
  await expect(page.getByRole('heading', { name: 'Backups', exact: true })).toBeVisible();
  await expect(page.getByText('Loading backups...')).toBeHidden({ timeout: 10_000 });

  if (identity.exists) {
    // The fingerprint rendered on the page must be the API's own. It also shows
    // up in the peer table, so scope the assertion to the identity card's code.
    await expect(page.locator('code').filter({ hasText: identity.fingerprint }).first()).toBeVisible();
    await expect(page.locator('code').filter({ hasText: identity.publicKey.slice(0, 20) }).first()).toBeVisible();
  } else {
    await expect(page.getByRole('button', { name: 'Create identity' })).toBeVisible();
  }
});

test('schedules can be created and deleted', async ({ page, request }) => {
  const dataset = await firstDataset(request);
  test.skip(dataset === null, 'no ZFS dataset available for a schedule');

  await page.goto('/backups');
  await expect(page.getByRole('heading', { name: 'Backups', exact: true })).toBeVisible();
  const receiver = receiverURL(page);
  const identity = await buddyIdentity(request);
  const source = `${identity.name ?? 'uitest'}/uitest-sched${Date.now().toString().slice(-6)}`;

  const created = await request.post('/api/buddy/schedules', {
    data: { dataset, source, receiver, cadence: 'daily', runAt: '02:30', pruneKeep: 3 }
  });
  expect(created.status(), await created.text()).toBe(200);
  const createdBody = await created.json();
  const id = createdBody.schedule.id;
  expect(id, 'schedule has no id').toBeTruthy();

  try {
    await page.reload();
    await expect(page.getByText(source)).toBeVisible({ timeout: 10_000 });

    // Deleting from the UI asks for confirmation in the app's own dialog.
    const row = page.locator('tr').filter({ hasText: source });
    await row.getByRole('button', { name: 'Delete' }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Delete', exact: true }).click();
    await expect(page.getByText(source)).toBeHidden({ timeout: 10_000 });
  } finally {
    await request.delete(`/api/buddy/schedules?id=${encodeURIComponent(id)}`);
  }
});

test('receiver section reports free space or the setup pointer', async ({ page, request }) => {
  const res = await request.get('/api/buddy/status');

  await page.goto('/backups');
  await expect(page.getByRole('heading', { name: 'This buddy receives' })).toBeVisible({ timeout: 10_000 });

  if (res.status() === 503) {
    // Not configured: an info panel points at the Receive settings panel, not
    // an error.
    await expect(page.getByText(/Choose a mounted, unencrypted dataset/)).toBeVisible();
  } else {
    expect(res.ok(), await res.text()).toBeTruthy();
    const status = await res.json();
    expect(status.freeBytes, 'receiver reports no free space').toBeGreaterThanOrEqual(0);
    await expect(page.getByText(/Free:/)).toBeVisible();
  }
});

test('a manual send reaches succeeded with chunks', async ({ page, request }) => {
  const identity = await buddyIdentity(request);
  test.skip(!identity.exists, 'no backup identity on this instance');
  const dataset = (await sendDataset(request))!;
  if (dataset === null) test.skip(true, 'no ZFS dataset available for a send');
  // The poll below waits up to 120s for the chunked send; the default 30s
  // test timeout would kill the test mid-chain.
  test.setTimeout(180_000);

  try {
    await page.goto('/backups');
    const receiver = receiverURL(page);
    // The receiver only accepts sources inside the authorized peer's scope, so use
    // this instance's own name as the prefix: that is what a self-enrolled peer
    // allows, and what a user of the page would pick too.
    const source = `${identity.name ?? 'uitest'}/uitest-manual${Date.now().toString().slice(-6)}`;

    // Self-send: the instance backs itself up to its own receiver. When the
    // instance's key is not authorized there the job fails fast with an
    // unknown-key error, which is a setup state, not a page defect.
    const started = await request.post('/api/buddy/send', {
      data: { dataset, source, receiver }
    });
    expect(started.status(), await started.text()).toBe(202);
    const { jobId } = await started.json();

    let job: any = null;
    const deadline = Date.now() + 120_000;
    while (Date.now() < deadline) {
      const detail = await request.get(`/api/buddy/jobs/${jobId}`);
      expect(detail.ok(), await detail.text()).toBeTruthy();
      job = await detail.json();
      if (job.state !== 'running') break;
      await new Promise((r) => setTimeout(r, 1000));
    }
    test.skip(job.state === 'failed' && /unknown key|not authorized|not configured|out of scope|disabled/i.test(job.error ?? ''),
      `receiver not set up for self-send: ${job.error}`);
    expect(job.state, job.error).toBe('succeeded');
    expect(job.result.chunks, 'send stored no chunks').toBeGreaterThan(0);
  } finally {
    await request.delete(`/api/datasets?name=${encodeURIComponent(dataset)}&recursive=true&confirm=${encodeURIComponent(dataset)}`);
  }
});

test('Back up now drives a job from the page and Verify reads it back', async ({ page, request }) => {
  const identity = await buddyIdentity(request);
  test.skip(!identity.exists, 'no backup identity on this instance');
  const dataset = (await sendDataset(request))!;
  if (dataset === null) test.skip(true, 'no ZFS dataset available for a send');
  // Chain render (60s) + verify digest (30s) cannot fit the 30s default.
  test.setTimeout(180_000);

  await page.goto('/backups');
  const receiver = receiverURL(page);
  const source = `${identity.name ?? 'uitest'}/uitest-now${Date.now().toString().slice(-6)}`;

  const created = await request.post('/api/buddy/schedules', {
    data: { dataset, source, receiver, cadence: 'daily', runAt: '02:30' }
  });
  expect(created.status(), await created.text()).toBe(200);
  const id = (await created.json()).schedule.id;

  try {
    await page.reload();
    const row = page.locator('tr').filter({ hasText: source });
    await expect(row).toBeVisible({ timeout: 10_000 });

    // The button starts the same async job the API drill uses; the page polls it
    // and renders the finished chain, so this exercises the progress path.
    await row.getByRole('button', { name: 'Back up now' }).click();
    // A receiver that has not authorized this instance's own key yet is a
    // setup state, not a page defect — skip the same way the manual-send
    // test does.
    const outcome = page
      .getByText(/Chain [0-9a-f]{16}: \d+ chunks/)
      .or(page.locator('[role="alert"]'));
    await expect(outcome.first()).toBeVisible({ timeout: 60_000 });
    const seen = (await outcome.first().textContent()) ?? '';
    test.skip(/unknown key|not authorized|not configured|out of scope|disabled/i.test(seen),
      `receiver not set up for self-send: ${seen}`);
    await expect(page.getByText(/Chain [0-9a-f]{16}: \d+ chunks/)).toBeVisible({ timeout: 60_000 });

    // Verify decrypts and hashes the stored chain without touching ZFS.
    await row.getByRole('button', { name: 'Verify' }).click();
    await expect(page.getByText(`Verify ${source} on ${receiver}:`)).toBeVisible({ timeout: 30_000 });
    await expect(page.getByText(/[0-9a-f]{64}/)).toBeVisible({ timeout: 30_000 });
  } finally {
    await request.delete(`/api/buddy/schedules?id=${encodeURIComponent(id)}`);
    await request.delete(`/api/datasets?name=${encodeURIComponent(dataset)}&recursive=true&confirm=${encodeURIComponent(dataset)}`);
  }
});

test('restore from the page requires typing the destination dataset', async ({ page }) => {
  await page.goto('/backups');
  const card = page.locator('.card').filter({ has: page.getByRole('heading', { name: 'Restore', exact: true }) });
  await expect(card).toBeVisible();

  await card.getByPlaceholder('Source name').fill('naslos-vm/does-not-matter');
  await card.getByPlaceholder('Buddy URL').fill('http://192.168.1.96:30080');
  await card.getByPlaceholder('Destination dataset').fill('test/should-not-happen');

  // No confirmation typed: the page must refuse before any request is made.
  await card.getByRole('button', { name: 'Restore' }).click();
  await expect(page.getByText(/Type the destination dataset name to confirm/)).toBeVisible();

  // A confirmation that does not match the destination is refused too.
  await card.getByPlaceholder('Type destination to confirm').fill('test/wrong-name');
  await card.getByRole('button', { name: 'Restore' }).click();
  await expect(page.getByText(/Type the destination dataset name to confirm/)).toBeVisible();
});

test('receive settings are API-owned and reflected on the page', async ({ page, request }) => {
  // D1: receive enablement lives in the API's node settings, not Helm. Reading
  // it must not mutate the live node, so this test only cross-checks the panel
  // against GET /api/system/settings.
  const res = await request.get('/api/system/settings');
  expect(res.ok(), await res.text()).toBeTruthy();
  const settings = await res.json();
  expect(settings.schemaVersion).toBeGreaterThanOrEqual(1);
  expect(settings.buddy).toHaveProperty('receiveEnabled');
  expect(settings.buddy).toHaveProperty('receiveDataset');

  await page.goto('/backups');
  await expect(page.getByRole('heading', { name: 'Receive settings' })).toBeVisible({
    timeout: 10_000
  });
  const toggle = page.getByRole('checkbox', { name: /Enable Buddy receive/ });
  if (settings.buddy.receiveEnabled) {
    await expect(toggle).toBeChecked();
  } else {
    await expect(toggle).not.toBeChecked();
  }
});

test('a failed receive-settings load disables Save', async ({ page }) => {
  // A dataset-listing failure leaves the form at its defaults; enabling Save
  // would let one click PUT receiveEnabled=false and disable a live receiver.
  await page.route('**/api/datasets', (route) => route.abort());
  await page.goto('/backups');
  await expect(page.getByRole('heading', { name: 'Receive settings' })).toBeVisible({
    timeout: 10_000
  });
  await expect(page.getByText(/Receive settings could not be loaded/)).toBeVisible();
  await expect(page.getByRole('button', { name: 'Save', exact: true })).toBeDisabled();
  await expect(page.getByRole('checkbox', { name: /Enable Buddy receive/ })).toBeDisabled();
});
