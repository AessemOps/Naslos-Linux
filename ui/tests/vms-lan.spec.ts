import { test, expect } from '@playwright/test';
import { collectConsoleErrors } from './console';

// FR-VMT-04 LAN bridge UI (fully mocked; runs under `npm run test:mocked`).
// The API is answered by page.route, so these assert the wizard gating,
// bridge picker, MAC display, warning, forwards removal and mode-switch
// restart warning without a live node or Authelia session.

const baseVm = {
  name: 'uitest-vm',
  pool: 'tank',
  cpu: 2,
  memMiB: 1024,
  autostart: false,
  desired: 'stopped',
  firmware: 'uefi',
  secureBoot: false,
  tpm: false,
  disk: { sizeGB: 8, format: 'qcow2', bus: 'virtio', sourceImage: null },
  net: { mode: 'nat', forwards: [] as { host: number; dst: number }[] },
  cloudInit: null,
  iso: null,
  state: 'stopped',
  pid: null,
  cpuPercent: 0,
  memUsedMiB: 0,
  unexpectedExit: false,
  lastError: ''
};

function caps(lanReady: boolean, bridges: any[] = []) {
  return {
    kvm: true,
    cpuModel: 'Test CPU',
    nested: false,
    secureBoot: false,
    tpm: false,
    nics: ['eth0'],
    bridges,
    lanReady
  };
}

const br0 = { name: 'br0', members: ['eth0.20'], mtu: 1500, up: true };

async function mockVmPage(
  page: any,
  options: {
    capabilities?: any;
    vms?: any[];
    onRequest?: (method: string, url: string, body: any) => any;
  } = {}
) {
  const vms = options.vms ?? [];
  await page.route(/\/api\//, async (route: any) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    let body: any = null;
    try {
      body = request.postDataJSON();
    } catch {
      body = null;
    }
    if (options.onRequest && (await options.onRequest(request.method(), request.url(), body))) {
      return route.fulfill({ json: {} });
    }
    if (path === '/api/virt/capabilities') {
      return route.fulfill({ json: options.capabilities ?? caps(false) });
    }
    if (path === '/api/virt/vms') return route.fulfill({ json: vms });
    if (path === '/api/virt/images') {
      return route.fulfill({ json: { images: [], importing: [], errors: {} } });
    }
    if (path === '/api/volumes/zfs') return route.fulfill({ json: [{ name: 'tank' }] });
    if (/^\/api\/virt\/vms\/[^/]+\/snapshots$/.test(path)) {
      return route.fulfill({ json: [] });
    }
    return route.fulfill({ json: {} });
  });
}

function expectNoConsoleErrors(consoleErrors: string[]) {
  expect(
    consoleErrors.filter((line) => !line.includes('Failed to load resource')),
    consoleErrors.join('\n')
  ).toEqual([]);
}

test('lanReady false disables LAN mode with the reason', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);
  await mockVmPage(page, { capabilities: caps(false), vms: [] });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.getByRole('button', { name: 'New VM' }).click();
  await expect(page.getByRole('heading', { name: 'New virtual machine' })).toBeVisible();

  const lan = page.getByRole('radio', { name: /^LAN/ });
  await expect(lan).toBeDisabled();
  await expect(page.getByRole('radio', { name: /^NAT/ })).toBeChecked();
  await expect(page.getByTestId('vm-lan-unavailable')).toBeVisible();
  await expect(page.getByTestId('vm-lan-unavailable')).toContainText(
    'no bridge configured on this node'
  );
  expectNoConsoleErrors(consoleErrors);
});

test('lanReady true creates a LAN VM with the bridge, MAC, warning and no forwards', async ({
  page
}) => {
  const consoleErrors = collectConsoleErrors(page);
  const posts: any[] = [];
  await mockVmPage(page, {
    capabilities: caps(true, [br0]),
    vms: [],
    onRequest: (method, _url, body) => {
      if (method === 'POST' && body) {
        posts.push(body);
        return true;
      }
      return undefined;
    }
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.getByRole('button', { name: 'New VM' }).click();
  await page.locator('#vm-name').fill('lan-create');

  await page.getByRole('radio', { name: /^LAN/ }).check();
  // Port-forward controls are hidden in LAN mode.
  await expect(page.getByText(/Port forwards \(node port/)).toHaveCount(0);
  await expect(page.locator('#vm-lan-bridge')).toHaveValue('br0');
  await expect(page.locator('#vm-lan-bridge option')).toContainText(['br0']);
  await expect(page.getByTestId('vm-guest-mac')).toHaveText('52:54:00:e8:f9:45');
  await expect(page.getByTestId('vm-lan-warning')).toBeVisible();
  await expect(page.getByTestId('vm-lan-warning')).toContainText('peer on your physical network');
  await expect(page.getByTestId('vm-lan-warning')).toContainText('outside Traefik and Authelia');

  await page.getByRole('button', { name: 'Create VM' }).click();
  await expect.poll(() => posts.length).toBe(1);
  expect(posts[0].net).toEqual({ mode: 'lan', forwards: [], nic: 'br0' });
  expectNoConsoleErrors(consoleErrors);
});

test('editing a running LAN VM warns before a mode switch restarts it', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);
  const runningLan = {
    ...baseVm,
    name: 'uitest-lan',
    state: 'running',
    net: { mode: 'lan', forwards: [], nic: 'br0' }
  };
  const puts: any[] = [];
  await mockVmPage(page, {
    capabilities: caps(true, [br0]),
    vms: [runningLan],
    onRequest: (method, _url, body) => {
      if (method === 'PUT' && body) {
        puts.push(body);
        return true;
      }
      return undefined;
    }
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  const row = page.locator('tr').filter({ hasText: 'uitest-lan' });
  await row.getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByRole('heading', { name: 'Edit uitest-lan' })).toBeVisible();

  await expect(page.getByRole('radio', { name: /^LAN/ })).toBeChecked();
  await expect(page.locator('#vm-lan-bridge')).toHaveValue('br0');
  await expect(page.getByTestId('vm-guest-mac')).toHaveText('52:54:00:65:b0:32');
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeHidden();

  await page.getByRole('radio', { name: /^NAT/ }).check();
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeVisible();
  await expect(page.getByTestId('vm-mode-restart-warning')).toContainText(
    'recreates the QEMU process'
  );
  await expect(page.getByTestId('vm-forward-reset-note')).toBeVisible();
  await expect(page.getByText(/Port forwards \(node port/)).toBeVisible();

  await page.getByRole('button', { name: 'Save changes' }).click();
  await expect.poll(() => puts.length).toBe(1);
  expect(puts[0].net).toEqual({ mode: 'nat', forwards: [] });
  expect(puts[0].net).not.toHaveProperty('nic');
  expectNoConsoleErrors(consoleErrors);
});

test('switching a NAT VM with forwards to LAN drops the forwards from the payload', async ({
  page
}) => {
  const consoleErrors = collectConsoleErrors(page);
  const withForwards = {
    ...baseVm,
    name: 'uitest-fwd',
    state: 'stopped',
    net: { mode: 'nat', forwards: [{ host: 5901, dst: 22 }] }
  };
  const puts: any[] = [];
  await mockVmPage(page, {
    capabilities: caps(true, [br0]),
    vms: [withForwards],
    onRequest: (method, _url, body) => {
      if (method === 'PUT' && body) {
        puts.push(body);
        return true;
      }
      return undefined;
    }
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.locator('tr').filter({ hasText: 'uitest-fwd' }).getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByText(/Port forwards \(node port/)).toBeVisible();

  await page.getByRole('radio', { name: /^LAN/ }).check();
  await expect(page.getByText(/Port forwards \(node port/)).toHaveCount(0);
  // The restart warning is only for a running VM.
  await expect(page.getByTestId('vm-mode-restart-warning')).toHaveCount(0);

  await page.getByRole('button', { name: 'Save changes' }).click();
  await expect.poll(() => puts.length).toBe(1);
  expect(puts[0].net).toEqual({ mode: 'lan', forwards: [], nic: 'br0' });
  expectNoConsoleErrors(consoleErrors);
});

test('list and detail render LAN via <bridge> and the guest MAC', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);
  const lanVm = {
    ...baseVm,
    name: 'uitest-lan',
    net: { mode: 'lan', forwards: [], nic: 'br0' }
  };
  await mockVmPage(page, { capabilities: caps(true, [br0]), vms: [lanVm] });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  const row = page.locator('tr').filter({ hasText: 'uitest-lan' });
  await expect(row).toContainText('LAN via br0');
  await expect(row).toContainText('52:54:00:65:b0:32');

  await row.getByRole('button', { name: 'Open' }).click();
  await expect(page.getByRole('heading', { name: 'uitest-lan', exact: true })).toBeVisible();
  await expect(page.getByTestId('vm-detail-mac')).toContainText('52:54:00:65:b0:32');
  await expect(page.locator('aside').getByText('LAN via br0')).toBeVisible();
  expectNoConsoleErrors(consoleErrors);
});

test('changing the bridge of a running LAN VM warns before restart', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);
  const br1 = { name: 'br1', members: ['eth1'], mtu: 1500, up: true };
  const runningLan = {
    ...baseVm,
    name: 'uitest-lan',
    state: 'running',
    net: { mode: 'lan', forwards: [], nic: 'br0' }
  };
  const puts: any[] = [];
  await mockVmPage(page, {
    capabilities: caps(true, [br0, br1]),
    vms: [runningLan],
    onRequest: (method, _url, body) => {
      if (method === 'PUT' && body) {
        puts.push(body);
        return true;
      }
      return undefined;
    }
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.locator('tr').filter({ hasText: 'uitest-lan' }).getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeHidden();

  await page.locator('#vm-lan-bridge').selectOption('br1');
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeVisible();
  await expect(page.getByTestId('vm-mode-restart-warning')).toContainText('bridge');
  await expect(page.getByTestId('vm-mode-restart-warning')).toContainText('port forwards');

  await page.getByRole('button', { name: 'Save changes' }).click();
  await expect.poll(() => puts.length).toBe(1);
  expect(puts[0].net).toEqual({ mode: 'lan', forwards: [], nic: 'br1' });
  expectNoConsoleErrors(consoleErrors);
});

test('NAT -> LAN -> NAT in one edit explains that the forwards were dropped', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);
  const withForwards = {
    ...baseVm,
    name: 'uitest-fwd',
    state: 'running',
    net: { mode: 'nat', forwards: [{ host: 5901, dst: 22 }] }
  };
  const puts: any[] = [];
  await mockVmPage(page, {
    capabilities: caps(true, [br0]),
    vms: [withForwards],
    onRequest: (method, _url, body) => {
      if (method === 'PUT' && body) {
        puts.push(body);
        return true;
      }
      return undefined;
    }
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.locator('tr').filter({ hasText: 'uitest-fwd' }).getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByTestId('vm-forward-reset-note')).toHaveCount(0);
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeHidden();
  await expect(page.getByText(/Port forwards \(node port/)).toBeVisible();

  await page.getByRole('radio', { name: /^LAN/ }).check();
  await page.getByRole('radio', { name: /^NAT/ }).check();
  await expect(page.getByTestId('vm-forward-reset-note')).toBeVisible();
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeVisible();
  await expect(page.getByTestId('vm-mode-restart-warning')).toContainText('port forwards');
  await expect(page.getByText(/Port forwards \(node port/)).toBeVisible();

  await page.getByRole('button', { name: 'Save changes' }).click();
  await expect.poll(() => puts.length).toBe(1);
  expect(puts[0].net).toEqual({ mode: 'nat', forwards: [] });
  expect(puts[0].net).not.toHaveProperty('nic');
  expectNoConsoleErrors(consoleErrors);
});

test('Save is disabled when the stored LAN bridge is not available on this node', async ({
  page
}) => {
  const consoleErrors = collectConsoleErrors(page);
  const missingBridgeVm = {
    ...baseVm,
    name: 'uitest-missing',
    net: { mode: 'lan', forwards: [], nic: 'br-missing' }
  };
  await mockVmPage(page, {
    capabilities: caps(true, [br0]),
    vms: [missingBridgeVm]
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.locator('tr').filter({ hasText: 'uitest-missing' }).getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByRole('heading', { name: 'Edit uitest-missing' })).toBeVisible();
  await expect(page.locator('#vm-lan-bridge')).toHaveValue('br-missing');
  await expect(page.locator('#vm-lan-bridge option')).toContainText([
    'br-missing (not available on this node)'
  ]);
  await expect(page.getByRole('button', { name: 'Save changes' })).toBeDisabled();
  expectNoConsoleErrors(consoleErrors);
});

test('editing port forwards of a running NAT VM warns before restart', async ({ page }) => {
  const consoleErrors = collectConsoleErrors(page);
  const runningNat = {
    ...baseVm,
    name: 'uitest-fwd',
    state: 'running',
    net: { mode: 'nat', forwards: [{ host: 5901, dst: 22 }] }
  };
  const puts: any[] = [];
  await mockVmPage(page, {
    capabilities: caps(false),
    vms: [runningNat],
    onRequest: (method, _url, body) => {
      if (method === 'PUT' && body) {
        puts.push(body);
        return true;
      }
      return undefined;
    }
  });

  await page.goto('/vms');
  await expect(page.getByText('Loading virtual machines…')).toBeHidden({ timeout: 10_000 });
  await page.locator('tr').filter({ hasText: 'uitest-fwd' }).getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeHidden();

  await page.getByLabel('Guest port for forward 1').fill('2222');
  await expect(page.getByTestId('vm-mode-restart-warning')).toBeVisible();
  await expect(page.getByTestId('vm-mode-restart-warning')).toContainText('port forwards');

  await page.getByRole('button', { name: 'Save changes' }).click();
  await expect.poll(() => puts.length).toBe(1);
  expect(puts[0].net).toEqual({ mode: 'nat', forwards: [{ host: 5901, dst: 2222 }] });
  expectNoConsoleErrors(consoleErrors);
});
