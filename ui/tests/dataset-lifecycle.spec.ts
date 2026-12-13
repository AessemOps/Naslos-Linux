import { test, expect } from '@playwright/test';

// FR-STO-17…20. Every test creates one throwaway dataset (and, where it clones,
// a throwaway clone) and destroys both in `finally`, so the live pool keeps no
// state afterwards. No user dataset or snapshot is touched.

async function firstPool(request: any): Promise<{ name: string }> {
  const res = await request.get('/api/volumes/zfs');
  expect(res.ok(), await res.text()).toBeTruthy();
  const pools = await res.json();
  if (!Array.isArray(pools) || pools.length === 0) {
    test.skip(true, 'no pool to test against');
  }
  return pools[0];
}

function ds(name: string): string {
  return encodeURIComponent(name);
}

async function createDataset(request: any, pool: string, name: string): Promise<string> {
  const full = `${pool}/${name}`;
  const res = await request.post('/api/datasets', {
    data: { pool, name, options: { compression: 'lz4' } }
  });
  expect(res.ok(), await res.text()).toBeTruthy();
  return full;
}

async function createSnapshot(request: any, full: string, name: string): Promise<void> {
  const res = await request.post(`/api/datasets/${ds(full)}/snapshots`, { data: { name } });
  expect(res.ok(), await res.text()).toBeTruthy();
}

async function hold(request: any, full: string, name: string, tag: string): Promise<void> {
  const res = await request.post(`/api/datasets/${ds(full)}/snapshots/${encodeURIComponent(name)}/hold`, {
    data: { tag }
  });
  expect(res.ok(), await res.text()).toBeTruthy();
}

async function destroyDataset(request: any, full: string): Promise<void> {
  const res = await request.delete(
    `/api/datasets?name=${encodeURIComponent(full)}&recursive=true&confirm=${encodeURIComponent(full)}`
  );
  // 404 means a previous cleanup already removed it; anything else is a leak
  // that must be surfaced instead of silently left behind.
  if (!res.ok() && res.status() !== 404) {
    throw new Error(`cleanup failed for ${full}: ${res.status()} ${await res.text()}`);
  }
}

async function cleanup(request: any, full: string, clones: string[] = []): Promise<void> {
  // A broken snapshot list must not skip the recursive destroy below. If holds
  // remain, destroy fails and `destroyDataset` reports the leak.
  const snapshots = await request.get(`/api/datasets/${ds(full)}/snapshots`);
  if (snapshots.ok()) {
    const list = await snapshots.json();
    for (const snapshot of Array.isArray(list) ? list : []) {
      for (const tag of snapshot.holds ?? []) {
        await request.post(
          `/api/datasets/${ds(full)}/snapshots/${encodeURIComponent(snapshot.name)}/release`,
          { data: { tag } }
        );
      }
    }
  }
  for (const clone of clones) {
    await destroyDataset(request, clone);
  }
  await destroyDataset(request, full);
}

test('dataset properties, snapshots, holds, clone and promote work from the datasets page', async ({
  page,
  request
}) => {
  test.setTimeout(120_000);
  const pool = await firstPool(request);
  const suffix = Date.now().toString().slice(-6);
  const name = `e2e-ds-${suffix}`;
  const full = await createDataset(request, pool.name, name);
  const cloneName = `e2e-ds-${suffix}-clone`;
  const cloneFull = `${pool.name}/${cloneName}`;
  let promoted = false;

  try {
    await page.goto('/datasets');
    await expect(page.getByRole('heading', { name: 'Dataset properties and snapshots' })).toBeVisible();
    await page.getByLabel('Dataset', { exact: true }).selectOption(full);

    // Property edit (FR-STO-17).
    await page.getByRole('button', { name: 'Edit properties' }).click();
    const properties = page.locator('.fixed.inset-0');
    await expect(properties.getByRole('heading', { name: `Edit ${full}` })).toBeVisible();
    await properties.getByLabel('Compression', { exact: true }).selectOption('zstd');
    await properties.getByLabel('Atime', { exact: true }).selectOption('on');
    await properties.getByRole('button', { name: 'Save properties' }).click();
    await expect(properties).toBeHidden({ timeout: 20_000 });
    await expect(page.locator('.callout[role="status"]')).toContainText(`Updated properties on ${full}`);

    // Manual snapshot (FR-STO-18).
    await page.getByLabel('Snapshot name').fill('e2e-snap');
    await page.getByRole('button', { name: 'Create snapshot' }).click();
    const row = page.getByTestId('dataset-snapshot').filter({ hasText: 'e2e-snap' });
    await expect(row).toBeVisible({ timeout: 20_000 });

    // Hold, then refuse the destroy with a clear reason.
    await row.getByRole('button', { name: 'Hold', exact: true }).click();
    const holdDialog = page.locator('.fixed.inset-0');
    await holdDialog.getByLabel('Hold tag').fill('e2e-hold');
    await holdDialog.getByRole('button', { name: 'Apply hold' }).click();
    await expect(holdDialog).toBeHidden({ timeout: 20_000 });
    await expect(row).toContainText('Hold e2e-hold');

    await row.getByRole('button', { name: 'Destroy', exact: true }).click();
    const destroyDialog = page.locator('.fixed.inset-0');
    const snapshotFull = `${full}@e2e-snap`;
    await expect(destroyDialog.getByRole('heading', { name: `Destroy ${snapshotFull}?` })).toBeVisible();
    await destroyDialog.getByLabel(`Type ${snapshotFull} to confirm`).fill(snapshotFull);
    await destroyDialog.getByRole('button', { name: 'Destroy snapshot' }).click();
    await expect(destroyDialog.getByRole('alert')).toContainText('held', { timeout: 20_000 });
    await destroyDialog.getByRole('button', { name: 'Cancel' }).click();

    // Release the hold, then destroy the snapshot with typed confirmation.
    await row.getByRole('button', { name: 'Release e2e-hold' }).click();
    await expect(row.getByText('Hold e2e-hold')).toBeHidden({ timeout: 20_000 });
    await row.getByRole('button', { name: 'Destroy', exact: true }).click();
    const finalDestroy = page.locator('.fixed.inset-0');
    await finalDestroy.getByLabel(`Type ${snapshotFull} to confirm`).fill(snapshotFull);
    await finalDestroy.getByRole('button', { name: 'Destroy snapshot' }).click();
    await expect(finalDestroy).toBeHidden({ timeout: 20_000 });
    await expect(page.getByTestId('dataset-snapshot').filter({ hasText: 'e2e-snap' })).toHaveCount(0);

    // Clone a fresh snapshot (FR-STO-20) and promote the clone.
    await page.getByLabel('Snapshot name').fill('e2e-source');
    await page.getByRole('button', { name: 'Create snapshot' }).click();
    const sourceRow = page.getByTestId('dataset-snapshot').filter({ hasText: 'e2e-source' });
    await expect(sourceRow).toBeVisible({ timeout: 20_000 });
    await sourceRow.getByRole('button', { name: 'Clone', exact: true }).click();
    const cloneDialog = page.locator('.fixed.inset-0');
    await cloneDialog.getByLabel('New dataset name').fill(cloneName);
    await cloneDialog.getByRole('button', { name: 'Clone snapshot' }).click();
    await expect(cloneDialog).toBeHidden({ timeout: 20_000 });
    await expect(page.locator('.callout[role="status"]')).toContainText(`Cloned e2e-source to ${cloneFull}`);

    // A snapshot with a clone cannot be destroyed (FR-STO-20).
    await sourceRow.getByRole('button', { name: 'Destroy', exact: true }).click();
    const clonedDestroy = page.locator('.fixed.inset-0');
    const sourceFull = `${full}@e2e-source`;
    await clonedDestroy.getByLabel(`Type ${sourceFull} to confirm`).fill(sourceFull);
    await clonedDestroy.getByRole('button', { name: 'Destroy snapshot' }).click();
    await expect(clonedDestroy.getByRole('alert')).toContainText('clone', { timeout: 20_000 });
    await clonedDestroy.getByRole('button', { name: 'Cancel' }).click();

    await page.getByLabel('Dataset', { exact: true }).selectOption(cloneFull);
    await page.getByRole('button', { name: 'Promote dataset' }).click();
    promoted = true;
    await expect(page.locator('.callout[role="status"]')).toContainText(`Promoted ${cloneFull}`, { timeout: 20_000 });
  } finally {
    // After a promote the source depends on the clone, so destroy the source
    // first. Before a promote the clone still depends on the source's snapshot,
    // so the clone must go first.
    if (promoted) {
      await cleanup(request, full);
      await destroyDataset(request, cloneFull);
    } else {
      await destroyDataset(request, cloneFull);
      await cleanup(request, full);
    }
  }
});

test('rollback refuses newer held snapshots and never deletes them silently', async ({ page, request }) => {
  test.setTimeout(120_000);
  const pool = await firstPool(request);
  const name = `e2e-rb-${Date.now().toString().slice(-6)}`;
  const full = await createDataset(request, pool.name, name);

  try {
    await createSnapshot(request, full, 's-old');
    await createSnapshot(request, full, 's-new');

    await page.goto('/datasets');
    await page.getByLabel('Dataset', { exact: true }).selectOption(full);
    const oldRow = page.getByTestId('dataset-snapshot').filter({ hasText: 's-old' });

    // Plain newer-snapshot refusal: destroyNewer is not checked.
    await oldRow.getByRole('button', { name: 'Rollback', exact: true }).click();
    const newerDialog = page.locator('.fixed.inset-0');
    await expect(newerDialog.getByRole('heading', { name: `Roll back ${full} to s-old?` })).toBeVisible();
    await newerDialog.getByLabel('Type the snapshot name to confirm').fill('s-old');
    await newerDialog.getByRole('button', { name: 'Roll back' }).click();
    await expect(newerDialog.getByRole('alert')).toContainText('newer snapshot', { timeout: 20_000 });
    await newerDialog.getByRole('button', { name: 'Cancel' }).click();

    // A held newer snapshot is refused even with destroyNewer checked.
    await hold(request, full, 's-new', 'e2e-hold');
    await page.reload();
    await page.getByLabel('Dataset', { exact: true }).selectOption(full);
    const heldOldRow = page.getByTestId('dataset-snapshot').filter({ hasText: 's-old' });
    await heldOldRow.getByRole('button', { name: 'Rollback', exact: true }).click();
    const dialog = page.locator('.fixed.inset-0');
    await expect(dialog.getByRole('heading', { name: `Roll back ${full} to s-old?` })).toBeVisible();
    await dialog.getByLabel('Type the snapshot name to confirm').fill('s-old');
    await dialog.getByRole('checkbox', { name: /Delete newer snapshots/ }).check();
    await dialog.getByRole('button', { name: 'Roll back' }).click();
    await expect(dialog.getByRole('alert')).toContainText('held', { timeout: 20_000 });
    await expect(dialog.getByRole('alert')).toContainText('s-new');
    await dialog.getByRole('button', { name: 'Cancel' }).click();

    // Release the hold, then the same rollback is accepted and removes s-new.
    const newRow = page.getByTestId('dataset-snapshot').filter({ hasText: 's-new' });
    await newRow.getByRole('button', { name: 'Release e2e-hold' }).click();
    await expect(newRow.getByText('Hold e2e-hold')).toBeHidden({ timeout: 20_000 });

    await heldOldRow.getByRole('button', { name: 'Rollback', exact: true }).click();
    const retry = page.locator('.fixed.inset-0');
    await retry.getByLabel('Type the snapshot name to confirm').fill('s-old');
    await retry.getByRole('checkbox', { name: /Delete newer snapshots/ }).check();
    await retry.getByRole('button', { name: 'Roll back' }).click();
    await expect(retry).toBeHidden({ timeout: 20_000 });
    await expect(page.locator('.callout[role="status"]')).toContainText(`Rolled ${full} back to s-old`);
    await expect(page.getByTestId('dataset-snapshot').filter({ hasText: 's-new' })).toHaveCount(0, {
      timeout: 20_000
    });
  } finally {
    await cleanup(request, full);
  }
});

test('dataset property edits are validated before they reach ZFS', async ({ request }) => {
  const pool = await firstPool(request);
  const name = `e2e-val-${Date.now().toString().slice(-6)}`;
  const full = await createDataset(request, pool.name, name);
  try {
    for (const options of [
      { mountpoint: '/' },
      { compression: 'rot13' },
      { snapdir: 'sometimes' },
      { quota: 'lots' },
      {}
    ]) {
      const res = await request.put(`/api/datasets/${ds(full)}`, { data: { options } });
      expect(res.status(), JSON.stringify(options)).toBe(400);
    }
  } finally {
    await cleanup(request, full);
  }
});
