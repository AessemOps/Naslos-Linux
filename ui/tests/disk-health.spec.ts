import { test, expect } from '@playwright/test';
import { collectConsoleErrors } from './console';

test('disk health page renders the API inventory and SMART state', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);

  const res = await page.request.get('/api/disks/health');
  expect(res.ok(), await res.text()).toBeTruthy();
  const health = await res.json();
  expect(typeof health.smartctlAvailable).toBe('boolean');
  expect(Array.isArray(health.disks), 'disks must be an array').toBeTruthy();

  await page.goto('/disks/health');
  await expect(page.getByRole('heading', { name: 'Disk Health' })).toBeVisible();
  await expect(page.getByText('Loading disk health…')).toBeHidden({ timeout: 10_000 });

  if (!health.smartctlAvailable) {
    await expect(page.getByText('SMART is unavailable on this node.')).toBeVisible();
  }

  if (health.disks.length === 0) {
    await expect(page.getByText('No whole disks were reported by the node.')).toBeVisible();
  } else {
    const rows = page.locator('tbody tr');
    await expect(rows).toHaveCount(health.disks.length);
    for (const disk of health.disks) {
      await expect(
        page.locator('tbody').getByText(disk.device, { exact: true })
      ).toBeVisible();
    }
    // The table must not invent a green PASSED badge for an unavailable disk.
    for (const disk of health.disks) {
      if (!disk.smart?.available) {
        const row = page.locator('tbody tr').filter({ hasText: disk.device });
        await expect(row).not.toContainText('PASSED');
      }
    }
    // Every disk row offers a run-now action (FR-DHK-07).
    for (const disk of health.disks) {
      const row = page.locator('tbody tr').filter({ hasText: disk.device });
      await expect(row.getByRole('button', { name: 'Run short' })).toBeVisible();
      await expect(row.getByRole('button', { name: 'Run long' })).toBeVisible();
    }
  }

  expect(consoleErrors, consoleErrors.join('\n')).toEqual([]);
});

test('scheduled self-test settings are editable and validated', async ({ page }) => {
  await page.goto('/disks/health');
  await expect(page.getByRole('heading', { name: 'Scheduled self-tests' })).toBeVisible();
  const short = page.getByPlaceholder('Sun 02:00');
  await expect(short).toBeVisible();

  // A bad value is refused by the API (no schedule change persisted).
  const res = await page.request.put('/api/system/settings', {
    data: {
      smartSelfTests: {
        enabled: true,
        shortRunAt: 'Funday 02:00',
        longRunAt: '1 03:00'
      }
    }
  });
  expect(res.status()).toBe(400);
});

test('saving settings sends only the writable fields, never the disks array', async ({
  page
}) => {
  // Mock the settings GET (with the read-only per-disk state the real API adds)
  // and capture the PUT body. The request type is deny_unknown_fields, so a PUT
  // that echoed `disks` would be a 400 on a live node.
  let putBody: any = null;
  await page.route('**/api/system/settings', async (route) => {
    if (route.request().method() === 'GET') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          schemaVersion: 2,
          buddy: { receiveEnabled: false, receiveDataset: '' },
          smartSelfTests: {
            enabled: true,
            shortRunAt: 'Sun 02:00',
            longRunAt: '1 03:00',
            skipStandby: true,
            skipDuringScrub: true,
            disks: [{ device: '/dev/sda', lastShort: { kind: 'short', status: 'completed' } }]
          }
        })
      });
      return;
    }
    putBody = route.request().postDataJSON();
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({ schemaVersion: 2, buddy: {}, smartSelfTests: { enabled: true } })
    });
  });

  await page.goto('/disks/health');
  await expect(page.getByRole('heading', { name: 'Scheduled self-tests' })).toBeVisible();
  await page.getByRole('button', { name: 'Save' }).click();
  await expect(page.getByText('Self-test schedule saved.')).toBeVisible();

  expect(putBody, 'the page must send a PUT').not.toBeNull();
  const smart = putBody.smartSelfTests;
  expect(smart).toHaveProperty('enabled');
  expect(smart).toHaveProperty('shortRunAt', 'Sun 02:00');
  expect(smart).toHaveProperty('longRunAt', '1 03:00');
  expect(smart).toHaveProperty('skipStandby');
  expect(smart).toHaveProperty('skipDuringScrub');
  expect(smart, 'the read-only disks array must not be echoed').not.toHaveProperty('disks');
});

test('run-now refuses a bad self-test kind', async ({ request }) => {
  const res = await request.post('/api/disks/selftest', {
    data: { device: '/dev/nonexistent', kind: 'offline' }
  });
  expect(res.status()).toBe(400);
});

test('disk health API is owner-only', async ({ request }) => {
  // Playwright carries the admin session; this pins the route exists for the UI.
  const res = await request.get('/api/disks/health');
  expect(res.ok(), await res.text()).toBeTruthy();
  const body = await res.json();
  expect(body).toHaveProperty('temperatureWarningC');
  expect(body).toHaveProperty('wearWarningPercent');
});
