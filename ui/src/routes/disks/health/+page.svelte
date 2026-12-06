<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import DataTable from '$lib/components/DataTable.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { formatBytes, fmtTime } from '$lib/format';
  import { parseJsonSafe } from '$lib/storage';
  import type { Tone } from '$lib/status';

  interface SmartInfo {
    available: boolean;
    enabled: boolean;
    health: string;
    temperatureC?: number;
    powerOnHours?: number;
    wearPercent?: number;
    reallocatedSectors?: number;
    pendingSectors?: number;
    uncorrectableSectors?: number;
    mediaErrors?: number;
    errorCount?: number;
    standby: boolean;
    message: string;
  }

  interface ZfsDiskHealth {
    pool: string;
    vdev: string;
    state: string;
    readErrors: number;
    writeErrors: number;
    cksumErrors: number;
  }

  interface SelfTestOutcome {
    kind: string;
    status: string;
    passed: boolean;
    hours?: number;
    result: string;
    finishedAt: string;
  }

  interface PendingTest {
    kind: string;
    startedAt: string;
  }

  interface DiskSelfTestState {
    device: string;
    lastShortStarted?: string;
    lastLongStarted?: string;
    lastShort?: SelfTestOutcome;
    lastLong?: SelfTestOutcome;
    pending?: PendingTest;
  }

  interface DiskHealthEntry {
    device: string;
    size: number;
    isSystemDisk: boolean;
    model: string;
    serial: string;
    busPath: string;
    type: string;
    signatures: string[];
    inPool?: string;
    smart: SmartInfo;
    zfs?: ZfsDiskHealth;
    selfTest?: DiskSelfTestState;
  }

  interface DiskHealthResponse {
    smartctlAvailable: boolean;
    error: string;
    temperatureWarningC: number;
    wearWarningPercent: number;
    disks: DiskHealthEntry[];
  }

  let data: DiskHealthResponse | null = null;
  let loading = true;
  let refreshing = false;
  let error = '';
  let lastUpdated = '';
  let timer: ReturnType<typeof setInterval> | undefined;

  // Run-test-now state per device: a spinner while the POST is in flight and a
  // one-line notice (success or refusal) keyed by device.
  let runningTest: Record<string, string | null> = {};
  let testNotice: Record<string, string> = {};

  // The scheduler settings live in the API-owned node settings store. Only the
  // five editable fields are kept here; the GET also returns per-disk runtime
  // state that the PUT body must not echo (the request type rejects unknown
  // fields).
  interface SmartSettings {
    enabled: boolean;
    shortRunAt: string;
    longRunAt: string;
    skipStandby: boolean;
    skipDuringScrub: boolean;
  }
  let smartSettings: SmartSettings | null = null;
  let settingsSaving = false;
  let settingsError = '';
  let settingsSaved = '';

  // `background` is a poll or the Refresh button: keep the last good table on
  // screen. A retry after a failed first load (no data yet) shows the loader,
  // so the empty state never flashes while SMART data is still in flight.
  async function load(background = false) {
    if (background && data) {
      refreshing = true;
    } else {
      loading = true;
      refreshing = true;
    }
    error = '';
    try {
      const res = await fetch('/api/disks/health');
      data = await parseJsonSafe<DiskHealthResponse>(res, 'Loading disk health');
      lastUpdated = fmtTime(new Date());
    } catch (e: any) {
      error = e?.message || String(e);
    } finally {
      loading = false;
      refreshing = false;
    }
  }

  onMount(() => {
    void load();
    void loadSettings();
    timer = setInterval(() => void load(true), 60_000);
  });
  onDestroy(() => {
    if (timer) clearInterval(timer);
  });

  interface SettingsResponse {
    smartSelfTests: SmartSettings & { disks: DiskSelfTestState[] };
  }

  async function loadSettings() {
    try {
      const res = await fetch('/api/system/settings');
      if (!res.ok) return;
      const body = (await res.json()) as SettingsResponse;
      const section = body.smartSelfTests;
      if (!section) {
        smartSettings = null;
        return;
      }
      // Keep only the editable fields; the runtime `disks` array must never be
      // sent back (the PUT request is deny_unknown_fields).
      smartSettings = {
        enabled: section.enabled,
        shortRunAt: section.shortRunAt,
        longRunAt: section.longRunAt,
        skipStandby: section.skipStandby,
        skipDuringScrub: section.skipDuringScrub
      };
    } catch {
      // The page still works without the settings panel.
    }
  }

  async function saveSettings() {
    if (!smartSettings) return;
    settingsSaving = true;
    settingsError = '';
    settingsSaved = '';
    try {
      // Send only the writable fields, never the GET's `disks` state.
      const payload: SmartSettings = {
        enabled: smartSettings.enabled,
        shortRunAt: smartSettings.shortRunAt,
        longRunAt: smartSettings.longRunAt,
        skipStandby: smartSettings.skipStandby,
        skipDuringScrub: smartSettings.skipDuringScrub
      };
      const res = await fetch('/api/system/settings', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ smartSelfTests: payload })
      });
      if (!res.ok) {
        const body = await res.json().catch(() => ({}));
        settingsError = body?.error || `HTTP ${res.status}`;
        return;
      }
      settingsSaved = 'Self-test schedule saved.';
    } catch (e: any) {
      settingsError = e?.message || String(e);
    } finally {
      settingsSaving = false;
    }
  }

  async function runTestNow(disk: DiskHealthEntry, kind: 'short' | 'long') {
    runningTest = { ...runningTest, [disk.device]: kind };
    testNotice = { ...testNotice, [disk.device]: '' };
    try {
      const res = await fetch('/api/disks/selftest', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ device: disk.device, kind })
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) {
        testNotice = { ...testNotice, [disk.device]: body?.error || `HTTP ${res.status}` };
        return;
      }
      if (body?.skippedStandby) {
        testNotice = {
          ...testNotice,
          [disk.device]: 'Disk is in standby; the test was skipped.'
        };
      } else {
        testNotice = {
          ...testNotice,
          [disk.device]: `${kind === 'short' ? 'Short' : 'Long'} test started.`
        };
      }
      void load(true);
    } catch (e: any) {
      testNotice = { ...testNotice, [disk.device]: e?.message || String(e) };
    } finally {
      runningTest = { ...runningTest, [disk.device]: null };
    }
  }

  function outcomeLabel(outcome: SelfTestOutcome | undefined): string {
    if (!outcome) return '—';
    if (outcome.status === 'completed') {
      return outcome.passed ? 'passed' : 'FAILED';
    }
    return outcome.status || 'unknown';
  }

  function outcomeTone(outcome: SelfTestOutcome | undefined): Tone {
    if (!outcome) return 'neutral';
    if (outcome.status === 'completed') {
      return outcome.passed ? 'ok' : 'bad';
    }
    if (outcome.status === 'in progress') return 'warn';
    return 'neutral';
  }

  function stateUpper(disk: DiskHealthEntry): string {
    return (disk.zfs?.state || '').toUpperCase();
  }

  // One tone per disk from its SMART health, ZFS vdev state, and the warning
  // thresholds the API returned. Badges render the computed tone through the
  // shared StatusBadge so there is no per-page colour table.
  function tone(disk: DiskHealthEntry): Tone {
    const health = (disk.smart.health || '').toUpperCase();
    const zfs = stateUpper(disk);
    if (
      health === 'FAILED' ||
      zfs.includes('FAULTED') ||
      zfs.includes('OFFLINE') ||
      zfs.includes('UNAVAIL') ||
      zfs.includes('REMOVED')
    ) {
      return 'bad';
    }
    if (
      zfs.includes('DEGRADED') ||
      (disk.smart.temperatureC !== undefined &&
        disk.smart.temperatureC > (data?.temperatureWarningC ?? 55)) ||
      (disk.smart.wearPercent !== undefined &&
        disk.smart.wearPercent >= (data?.wearWarningPercent ?? 80))
    ) {
      return 'warn';
    }
    if (!disk.smart.available || health === 'UNKNOWN' || health === '') {
      return 'neutral';
    }
    return 'ok';
  }

  function severityRank(t: Tone): number {
    switch (t) {
      case 'bad':
        return 0;
      case 'warn':
        return 1;
      case 'neutral':
        return 2;
      default:
        return 3;
    }
  }

  function smartLabel(disk: DiskHealthEntry): string {
    if (!disk.smart.available) {
      if (disk.smart.standby) return 'standby';
      return 'unavailable';
    }
    return disk.smart.health || 'unknown';
  }

  function zfsLabel(disk: DiskHealthEntry): string {
    return disk.zfs?.state || '—';
  }

  function valueOrDash(value: number | undefined): string {
    return value === undefined ? '—' : String(value);
  }

  $: disks = data?.disks ?? [];
  $: sortedDisks = [...disks].sort(
    (a, b) => severityRank(tone(a)) - severityRank(tone(b)) || a.device.localeCompare(b.device)
  );
  $: healthy = disks.filter((d) => tone(d) === 'ok').length;
  $: warning = disks.filter((d) => tone(d) === 'warn').length;
  $: failed = disks.filter((d) => tone(d) === 'bad').length;
  $: neutral = disks.filter((d) => tone(d) === 'neutral').length;
</script>

<div class="mx-auto max-w-7xl">
  <PageHeader
    title="Disk Health"
    subtitle="SMART health, ZFS vdev state and self-test results for every whole disk. Health reads never wake a sleeping disk."
    breadcrumbs={[{ label: 'Storage' }, { label: 'Disks', href: '/disks' }, { label: 'Health' }]}
  >
    <div slot="actions" class="flex flex-wrap items-center gap-3">
      {#if lastUpdated}<span class="text-xs text-gray-500">Updated {lastUpdated}</span>{/if}
      <Button variant="secondary" loading={refreshing} on:click={() => load(true)}>Refresh</Button>
    </div>
  </PageHeader>

  {#if data && !data.smartctlAvailable}
    <div role="alert" class="callout callout-warn">
      <p class="font-medium">SMART is unavailable on this node.</p>
      <p class="mt-1 text-sm">
        {data.error || 'The agent could not read SMART data; ZFS state is still shown.'}
      </p>
    </div>
  {/if}

  {#if data && error}
    <div role="alert" class="callout callout-bad">
      Refresh failed; showing the last successful reading. {error}
    </div>
  {/if}

  {#if smartSettings}
    <section class="card mb-6" aria-labelledby="selftest-settings">
      <div class="mb-4 flex items-start justify-between gap-3">
        <div>
          <h2 id="selftest-settings" class="font-bold">Scheduled self-tests</h2>
          <p class="mt-1 text-sm text-gray-400">
            A short test runs weekly and a long test monthly, both in UTC. Tests do not start
            during a scrub or resilver by default, and a disk that is asleep is skipped by default.
          </p>
        </div>
        <Button variant="secondary" loading={settingsSaving} on:click={saveSettings}>Save</Button>
      </div>
      <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
        <label class="flex items-center gap-2 text-sm">
          <input type="checkbox" bind:checked={smartSettings.enabled} />
          Enable scheduled tests
        </label>
        <label class="text-sm">
          <span class="mb-1 block text-gray-400">Weekly short (UTC)</span>
          <input
            class="input w-full font-mono"
            bind:value={smartSettings.shortRunAt}
            placeholder="Sun 02:00"
          />
        </label>
        <label class="text-sm">
          <span class="mb-1 block text-gray-400">Monthly long (UTC)</span>
          <input
            class="input w-full font-mono"
            bind:value={smartSettings.longRunAt}
            placeholder="1 03:00"
          />
        </label>
        <div class="space-y-2 text-sm">
          <label class="flex items-center gap-2">
            <input type="checkbox" bind:checked={smartSettings.skipStandby} />
            Skip disks in standby
          </label>
          <label class="flex items-center gap-2">
            <input type="checkbox" bind:checked={smartSettings.skipDuringScrub} />
            Skip during scrub/resilver
          </label>
        </div>
      </div>
      {#if settingsError}
        <p role="alert" class="mt-3 text-sm text-red-300">Save failed: {settingsError}</p>
      {/if}
      {#if settingsSaved}
        <p role="status" class="mt-3 text-sm text-green-300">{settingsSaved}</p>
      {/if}
    </section>
  {/if}

  <AsyncState
    {loading}
    error={data ? '' : error}
    empty={!!data && disks.length === 0}
    loadingText="Loading disk health…"
    emptyTitle="No whole disks were reported by the node."
    emptyDetail="Only whole disks are listed; partitions and virtual devices are not."
    emptyIcon="hard-drive"
    onRetry={() => load()}
  >
    <div class="mb-6 grid grid-cols-2 gap-3 sm:grid-cols-5">
      <div class="rounded-lg border border-naslos-border bg-naslos-surface p-4">
        <p class="text-xs text-gray-500">Total</p>
        <p class="text-2xl font-semibold">{disks.length}</p>
      </div>
      <div class="rounded-lg border border-naslos-border bg-naslos-surface p-4">
        <p class="mb-1 text-xs text-gray-500">Healthy</p>
        <StatusBadge tone="ok" label={String(healthy)} />
      </div>
      <div class="rounded-lg border border-naslos-border bg-naslos-surface p-4">
        <p class="mb-1 text-xs text-gray-500">Warning</p>
        <StatusBadge tone="warn" label={String(warning)} />
      </div>
      <div class="rounded-lg border border-naslos-border bg-naslos-surface p-4">
        <p class="mb-1 text-xs text-gray-500">Failed</p>
        <StatusBadge tone="bad" label={String(failed)} />
      </div>
      <div class="rounded-lg border border-naslos-border bg-naslos-surface p-4">
        <p class="mb-1 text-xs text-gray-500">Unknown</p>
        <StatusBadge tone="neutral" label={String(neutral)} />
      </div>
    </div>

    <DataTable label="Disk health">
      <table>
        <thead>
          <tr>
            <th scope="col">Disk</th>
            <th scope="col">Model / serial</th>
            <th scope="col">Pool / vdev</th>
            <th scope="col">ZFS</th>
            <th scope="col">SMART</th>
            <th scope="col" class="text-right">Temp</th>
            <th scope="col" class="text-right">Hours</th>
            <th scope="col" class="text-right">Wear</th>
            <th scope="col" class="text-right">SMART errors (R/P/U)</th>
            <th scope="col">Self-tests</th>
            <th scope="col">Details</th>
          </tr>
        </thead>
        <tbody>
          {#each sortedDisks as disk}
            {@const t = tone(disk)}
            <tr class="align-top">
              <td class="whitespace-nowrap">
                <span class="font-mono font-medium">{disk.device}</span>
                {#if disk.isSystemDisk}
                  <span class="ml-2"><StatusBadge tone="neutral" label="system" /></span>
                {/if}
                <div class="text-xs text-gray-500">
                  {disk.type || '—'} · {formatBytes(disk.size)}
                </div>
              </td>
              <td>
                <div>{disk.model || 'Unknown model'}</div>
                <div class="font-mono text-xs text-gray-500">{disk.serial || 'no serial'}</div>
              </td>
              <td class="whitespace-nowrap">
                {#if disk.zfs}
                  <a class="text-naslos-link hover:underline" href={`/pools/${disk.zfs.pool}`}>
                    {disk.zfs.pool}
                  </a>
                  <div class="font-mono text-xs text-gray-500">{disk.zfs.vdev}</div>
                {:else if disk.inPool}
                  {disk.inPool}
                {:else}
                  <span class="text-gray-500">—</span>
                {/if}
              </td>
              <td>
                <StatusBadge tone={t} label={zfsLabel(disk)} />
                {#if disk.zfs}
                  <div class="mt-1 font-mono text-xs text-gray-500">
                    {disk.zfs.readErrors}/{disk.zfs.writeErrors}/{disk.zfs.cksumErrors}
                  </div>
                {/if}
              </td>
              <td>
                <StatusBadge tone={t} label={smartLabel(disk)} />
                {#if disk.smart.enabled === false && disk.smart.available}
                  <div class="mt-1 text-xs text-gray-500">SMART disabled</div>
                {/if}
              </td>
              <td class="text-right font-mono">
                {disk.smart.temperatureC !== undefined ? `${disk.smart.temperatureC}°C` : '—'}
              </td>
              <td class="text-right font-mono">{valueOrDash(disk.smart.powerOnHours)}</td>
              <td class="text-right font-mono">
                {disk.smart.wearPercent !== undefined ? `${disk.smart.wearPercent}%` : '—'}
              </td>
              <td class="whitespace-nowrap text-right font-mono">
                {valueOrDash(disk.smart.reallocatedSectors)} /
                {valueOrDash(disk.smart.pendingSectors)} /
                {valueOrDash(disk.smart.uncorrectableSectors)}
              </td>
              <td class="max-w-[14rem] text-xs">
                {#if disk.selfTest?.pending}
                  <p class="mb-1 flex items-center gap-1 text-amber-300">
                    <span class="h-2 w-2 animate-pulse rounded-full bg-amber-400" aria-hidden="true"
                    ></span>
                    {disk.selfTest.pending.kind} test running
                  </p>
                {/if}
                <p class="flex items-center gap-1">
                  <span class="text-gray-500">Short:</span>
                  <StatusBadge
                    tone={outcomeTone(disk.selfTest?.lastShort)}
                    label={outcomeLabel(disk.selfTest?.lastShort)}
                  />
                  {#if disk.selfTest?.lastShort?.finishedAt}
                    <span class="text-gray-500">{fmtTime(disk.selfTest.lastShort.finishedAt)}</span>
                  {/if}
                </p>
                <p class="mt-1 flex items-center gap-1">
                  <span class="text-gray-500">Long:</span>
                  <StatusBadge
                    tone={outcomeTone(disk.selfTest?.lastLong)}
                    label={outcomeLabel(disk.selfTest?.lastLong)}
                  />
                  {#if disk.selfTest?.lastLong?.finishedAt}
                    <span class="text-gray-500">{fmtTime(disk.selfTest.lastLong.finishedAt)}</span>
                  {/if}
                </p>
                <div class="mt-2 flex flex-wrap gap-1">
                  <Button
                    size="sm"
                    variant="secondary"
                    loading={runningTest[disk.device] === 'short'}
                    disabled={!disk.smart.available || !!disk.selfTest?.pending}
                    on:click={() => runTestNow(disk, 'short')}
                  >
                    Run short
                  </Button>
                  <Button
                    size="sm"
                    variant="secondary"
                    loading={runningTest[disk.device] === 'long'}
                    disabled={!disk.smart.available || !!disk.selfTest?.pending}
                    on:click={() => runTestNow(disk, 'long')}
                  >
                    Run long
                  </Button>
                </div>
                {#if testNotice[disk.device]}
                  <p
                    role="status"
                    class="mt-1 text-gray-400"
                    class:text-red-300={testNotice[disk.device].toLowerCase().includes('fail') ||
                      testNotice[disk.device].toLowerCase().includes('http')}
                  >
                    {testNotice[disk.device]}
                  </p>
                {/if}
              </td>
              <td class="max-w-xs text-xs text-gray-400">
                {#if disk.smart.message}
                  <p>{disk.smart.message}</p>
                {/if}
                {#if disk.smart.mediaErrors !== undefined}
                  <p>Media errors: {disk.smart.mediaErrors}</p>
                {/if}
                {#if disk.smart.errorCount !== undefined}
                  <p>Error log: {disk.smart.errorCount}</p>
                {/if}
                {#if !disk.smart.message && disk.smart.mediaErrors === undefined && disk.smart.errorCount === undefined}
                  <span class="text-gray-500">—</span>
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </DataTable>

    {#if neutral > 0}
      <p role="status" class="mt-3 text-xs text-gray-500">
        {neutral} disk{neutral === 1 ? '' : 's'} {neutral === 1 ? 'has' : 'have'} no usable SMART
        data (virtio, USB bridges and some RAID controllers do not expose it).
      </p>
    {/if}
    {#if failed > 0}
      <p role="alert" class="mt-3 text-xs text-red-300">
        A failed disk should be replaced and the pool resilvered. Do not run a destructive test on a
        disk that holds data.
      </p>
    {/if}
  </AsyncState>
</div>
