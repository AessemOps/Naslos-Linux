import { test, expect } from '@playwright/test';

// FR-ENC-09: a locked encrypted dataset has no mountpoint, so shares and apps
// on it are not served. The dashboard must surface the count and link to the
// unlock flow. These tests intercept /api/dashboard so they do not depend on a
// real locked dataset on the node.

const lockedPayload = {
  cpu: { usage: 1, cores: 2 },
  system: { hostname: 'placeholder-node', uptime: 60 },
  zfs: {
    poolCount: 1,
    pools: [{ name: 'tank', health: 'ONLINE' }],
    lockedDatasets: [
      { name: 'tank/media', mountpoint: '/var/mnt/tank/media', encryptionRoot: 'tank/media' },
      { name: 'tank/private', mountpoint: '/var/mnt/tank/private', encryptionRoot: 'tank/private' }
    ]
  },
  updatedAt: new Date().toISOString()
};

test('dashboard shows a locked-datasets banner linking to the unlock flow', async ({ page }) => {
  await page.route('**/api/dashboard', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify(lockedPayload)
    });
  });

  await page.goto('/');
  await expect(page.getByText('Loading dashboard...')).toBeHidden({ timeout: 10_000 });

  const banner = page.getByTestId('locked-datasets-banner');
  await expect(banner).toBeVisible();
  await expect(banner).toContainText('datasets are locked');
  // The count is derived from the payload, not hard-coded.
  await expect(banner).toContainText('2');

  const unlock = banner.getByRole('link', { name: 'Unlock' });
  await expect(unlock).toBeVisible();
  await expect(unlock).toHaveAttribute('href', '/pools/tank');
});

test('dashboard omits the banner when no dataset is locked', async ({ page }) => {
  await page.route('**/api/dashboard', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        cpu: { usage: 1, cores: 2 },
        system: { hostname: 'placeholder-node', uptime: 60 },
        zfs: { poolCount: 1, pools: [{ name: 'tank', health: 'ONLINE' }], lockedDatasets: [] },
        updatedAt: new Date().toISOString()
      })
    });
  });

  await page.goto('/');
  await expect(page.getByText('Loading dashboard...')).toBeHidden({ timeout: 10_000 });
  // The negative assertion below only means something once the dashboard has
  // actually rendered; on a blank or error page the banner is trivially hidden.
  await expect(page.getByText('CPU Usage')).toBeVisible();
  await expect(page.getByTestId('locked-datasets-banner')).toBeHidden();
});
