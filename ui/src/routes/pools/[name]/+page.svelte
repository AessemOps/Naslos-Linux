<script lang="ts">
  import { onMount } from 'svelte';
  import { page } from '$app/state';
  import { api, ApiError } from '$lib/api';
  import AddDriveModal from '$lib/components/pools/AddDriveModal.svelte';
  import DatasetQuotasModal from '$lib/components/pools/DatasetQuotasModal.svelte';
  import NewDatasetModal from '$lib/components/pools/NewDatasetModal.svelte';
  import NewZvolModal from '$lib/components/pools/NewZvolModal.svelte';
  import PoolDatasetsCard from '$lib/components/pools/PoolDatasetsCard.svelte';
  import PoolHealthSummary from '$lib/components/pools/PoolHealthSummary.svelte';
  import PoolSchedulesCard from '$lib/components/pools/PoolSchedulesCard.svelte';
  import PoolLogsCard from '$lib/components/pools/PoolLogsCard.svelte';
  import PoolSparesCard from '$lib/components/pools/PoolSparesCard.svelte';
  import PoolTopologyModal from '$lib/components/pools/PoolTopologyModal.svelte';
  import PoolZvolsCard from '$lib/components/pools/PoolZvolsCard.svelte';
  import ResizeZvolModal from '$lib/components/pools/ResizeZvolModal.svelte';
  import ScheduleModal from '$lib/components/pools/ScheduleModal.svelte';
  import RotateKeyModal from '$lib/components/pools/RotateKeyModal.svelte';
  import UnlockDatasetModal from '$lib/components/pools/UnlockDatasetModal.svelte';
  import VdevActionModal from '$lib/components/pools/VdevActionModal.svelte';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import ErrorState from '$lib/components/ErrorState.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import { isEncryptedDataset } from '$lib/storage';
  import { confirmAction } from '$lib/stores/confirm';

  interface PoolHealth {
    name: string;
    state: string;
    scan: string;
    errors: string;
    config: Array<{
      name: string;
      state: string;
      read: string;
      write: string;
      cksum: string;
      devices?: Array<{ name: string; state: string; read: string; write: string; cksum: string }>;
    }>;
    ioStats: { readOps: string; writeOps: string; readBW: string; writeBW: string };
    expand?: {
      vdev: string;
      state: string;
      inProgress: boolean;
      copied: string;
      total: string;
      percent: string;
      rate: string;
      remaining: string;
      detail: string;
    };
    special?: {
      name: string;
      state: string;
      read: string;
      write: string;
      cksum: string;
      devices?: Array<{
        name: string;
        state: string;
        read: string;
        write: string;
        cksum: string;
      }>;
    };
    spares?: Array<{ name: string; state: string }>;
    logs?: Array<{
      name: string;
      state: string;
      read?: string;
      write?: string;
      cksum?: string;
      devices?: Array<{ name: string; state: string }>;
    }>;
  }

  interface Dataset {
    name: string;
    used: string;
    avail: string;
    refer: string;
    mountpoint: string;
    mounted?: boolean;
    encryption?: string;
    keystatus?: string;
    encryptionRoot?: string;
    keyFormat?: string;
  }

  interface Zvol {
    name: string;
    volsize: string;
    volsizeBytes: number;
    volblocksize: string;
    compression: string;
    used: string;
    avail: string;
    refer: string;
  }

  interface StorageSchedule {
    id: string;
    kind: 'snapshot' | 'scrub';
    target: string;
    cadence: 'hourly' | 'daily' | 'weekly';
    runAt: string;
    keep: number;
    recursive: boolean;
    enabled: boolean;
    lastRun?: string;
    lastResult?: string;
    lastError?: string;
    nextRun?: string;
  }

  let health: PoolHealth | null = null;
  let loading = true;
  let error = '';

  let datasets: Dataset[] = [];
  let datasetsError = '';

  let zvols: Zvol[] = [];
  let zvolsError = '';

  let schedules: StorageSchedule[] = [];
  let schedulesError = '';
  // True once /api/storage/schedules answered for this pool. Until then the
  // maintenance card is not rendered: an empty list would read as
  // "No scrub schedule" and offer create actions for existing schedules.
  let schedulesLoaded = false;

  let actionError = '';
  let scrubRunning = false;
  let scrubMessage = '';
  let scrubError = false;

  let showDatasetModal = false;
  let showZvolModal = false;
  let quotasDataset = '';
  let resizeZvol: Zvol | null = null;
  let showScheduleModal = false;
  let scheduleKind: 'snapshot' | 'scrub' = 'snapshot';
  let scheduleTarget = '';
  let scheduleExisting: StorageSchedule | null = null;
  let showAddDriveModal = false;
  let topologyMode: 'expand' | 'spare' | 'special' | 'log' | null = null;
  type VdevActionKind = 'replace' | 'offline' | 'online' | 'attach' | 'detach';
  let vdevAction: VdevActionKind | null = null;
  let vdevActionDevice = '';
  let vdevActionTarget = '';
  let spareBusy = false;
  let logBusy = false;
  // The pool's hot-spare auto-replace opt-in (FR-STO-13). `null` until loaded.
  let spareAutoReplace: boolean | null = null;
  let spareAutoReplaceBusy = false;

  // The pool's top-level RAIDZ vdevs and data-vdev tolerance, from the health
  // snapshot. The server repeats every check; these only drive the dialog.
  $: raidzVdevs = (health?.config[0]?.devices ?? [])
    .filter((d) => d.name.toLowerCase().startsWith('raidz'))
    .map((d) => d.name);
  $: hasSpecial = !!health?.special;
  $: spares = health?.spares ?? [];
  $: logs = health?.logs ?? [];
  $: hasLog = logs.length > 0;
  $: dataTolerance = Math.max(0, ...(health?.config[0]?.devices ?? []).map((d) => {
    const n = d.name.toLowerCase();
    if (n.startsWith('raidz3')) return 3;
    if (n.startsWith('raidz2')) return 2;
    if (n.startsWith('raidz')) return 1;
    if (n.startsWith('mirror')) return 1;
    return 0;
  }));

  // SvelteKit reuses this component when the route param changes, so the
  // pool name must stay reactive; a captured `const` kept showing (and
  // mutating) the pool the page was first opened on.
  let poolName = page.params.name ?? '';
  let loadedPool = '';
  let mounted = false;

  function message(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  function resetPoolView() {
    health = null;
    loading = true;
    error = '';
    datasets = [];
    datasetsError = '';
    zvols = [];
    zvolsError = '';
    schedules = [];
    schedulesError = '';
    schedulesLoaded = false;
    actionError = '';
    scrubMessage = '';
    scrubError = false;
    showDatasetModal = false;
    showZvolModal = false;
    quotasDataset = '';
    passphraseUnlock = '';
    rotateKey = '';
    resizeZvol = null;
    showScheduleModal = false;
    showAddDriveModal = false;
    topologyMode = null;
    vdevAction = null;
    vdevActionDevice = '';
    vdevActionTarget = '';
    spareAutoReplace = null;
    spareAutoReplaceBusy = false;
  }

  async function loadHealth(background = false) {
    const requested = poolName;
    // A refresh after scrub/add-drive keeps the last good snapshot visible; a
    // retry or pool change shows the loader.
    if (!background || !health) loading = true;
    error = '';
    try {
      const data = await api<PoolHealth>(`/api/volumes/zfs/${encodeURIComponent(requested)}/health`);
      if (poolName !== requested) return;
      health = data;
    } catch (e) {
      if (poolName !== requested) return;
      error =
        e instanceof ApiError
          ? `Failed to load health data (HTTP ${e.status})`
          : 'Failed to connect to the API';
    } finally {
      if (poolName === requested) loading = false;
    }
  }

  // Datasets come from the API (every dataset) filtered to this pool, so the
  // page shows what actually exists rather than what was requested.
  async function loadDatasets() {
    const requested = poolName;
    try {
      const data = await api<unknown>('/api/datasets');
      if (poolName !== requested) return;
      const all = Array.isArray(data) ? (data as Dataset[]) : [];
      const prefix = `${requested}/`;
      datasets = all.filter((d) => d.name === requested || d.name.startsWith(prefix));
      datasetsError = '';
    } catch (e) {
      if (poolName === requested) {
        datasetsError =
          e instanceof ApiError
            ? `Failed to load datasets (HTTP ${e.status})`
            : 'Failed to connect to the API';
      }
    }
  }

  async function loadZvols() {
    const requested = poolName;
    try {
      const data = await api<Zvol[]>(`/api/zvols?pool=${encodeURIComponent(requested)}`);
      if (poolName !== requested) return;
      zvols = Array.isArray(data) ? data : [];
      zvolsError = '';
    } catch (e) {
      if (poolName === requested) {
        zvolsError =
          e instanceof ApiError
            ? `Failed to load zvols (HTTP ${e.status})`
            : 'Failed to connect to the API';
      }
    }
  }

  async function loadSchedules() {
    try {
      const data = await api<{ schedules?: StorageSchedule[] }>('/api/storage/schedules');
      schedules = Array.isArray(data.schedules) ? data.schedules : [];
      schedulesError = '';
      schedulesLoaded = true;
    } catch (e) {
      schedulesError =
        e instanceof ApiError
          ? `Failed to load schedules (HTTP ${e.status})`
          : 'Failed to connect to the API';
    }
  }

  async function loadSpareAutoReplace() {
    const requested = poolName;
    try {
      const data = await api<{ enabled?: boolean }>(
        `/api/volumes/zfs/${encodeURIComponent(requested)}/spare-autoreplace`
      );
      if (poolName !== requested) return;
      spareAutoReplace = data.enabled === true;
    } catch {
      if (poolName !== requested) return;
      // Unknown is shown as loading-disabled, never as a wrong "Off".
      spareAutoReplace = null;
    }
  }

  async function setSpareAutoReplace(enabled: boolean) {
    const requested = poolName;
    spareAutoReplaceBusy = true;
    actionError = '';
    const previous = spareAutoReplace;
    spareAutoReplace = enabled;
    try {
      await api(`/api/volumes/zfs/${encodeURIComponent(requested)}/spare-autoreplace`, {
        method: 'PUT',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ enabled })
      });
    } catch (e) {
      // A pool switch cleared the view; do not write pool A's result onto B.
      if (poolName !== requested) return;
      spareAutoReplace = previous;
      actionError = message(e, 'Could not change the auto-replace setting.');
    } finally {
      if (poolName === requested) spareAutoReplaceBusy = false;
    }
  }

  $: scheduleableDatasets = datasets.filter((d) => d.name !== poolName);

  // ---- Dataset actions ---------------------------------------------------

  // A passphrase-keyed dataset cannot be unlocked from its Secret: prompt for
  // the one-time passphrase (FR-ENC-05). A raw-key dataset unlocks directly.
  let passphraseUnlock = '';
  let rotateKey = '';

  async function unlockDataset(name: string) {
    const ds = datasets.find((d) => d.name === name);
    if (ds?.keyFormat === 'passphrase') {
      passphraseUnlock = name;
      return;
    }
    actionError = '';
    try {
      await api('/api/datasets/unlock', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name })
      });
      await loadDatasets();
    } catch (e) {
      actionError = message(e, 'Unlock failed. Check the API connection.');
    }
  }

  async function lockDataset(name: string) {
    if (
      !(await confirmAction({
        title: 'Lock dataset',
        message: `Lock ${name}?\n\nIts data stays on disk but is unreadable until an administrator unlocks it. Stop shares and apps using it first.`,
        confirmLabel: 'Lock dataset'
      }))
    ) {
      return;
    }
    actionError = '';
    try {
      await api('/api/datasets/lock', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name })
      });
      await loadDatasets();
    } catch (e) {
      actionError = message(e, 'Lock failed. Check the API connection.');
    }
  }

  function datasetIsEncrypted(name: string): boolean {
    return datasets
      .filter((d) => d.name === name || d.name.startsWith(`${name}/`))
      .some((d) => isEncryptedDataset(d));
  }

  async function deleteDataset(name: string) {
    const encrypted = datasetIsEncrypted(name);
    const confirmed = await confirmAction({
      title: `Destroy dataset ${name}?`,
      message: encrypted
        ? `Destroy encrypted dataset ${name} and its key Secret?\n\nAll data and snapshots in this subtree become unrecoverable without a backup. Type the dataset name to confirm.`
        : `Destroy dataset ${name}?\n\nThis permanently deletes the dataset; if it is not empty, its snapshots and child datasets are deleted too. Type the dataset name to confirm.`,
      confirmLabel: 'Destroy dataset',
      tone: 'danger',
      typedConfirmation: name
    });
    if (!confirmed) return;
    await destroyDataset(name, false, encrypted);
  }

  async function destroyDataset(name: string, recursive: boolean, encrypted: boolean) {
    actionError = '';
    try {
      const url = `/api/datasets?name=${encodeURIComponent(name)}${recursive ? '&recursive=true' : ''}&confirm=${encodeURIComponent(name)}`;
      await api(url, { method: 'DELETE' });
      await loadDatasets();
    } catch (e) {
      const detail = message(e, 'Could not destroy the dataset.');
      // A non-empty dataset needs the recursive flag. Ask rather than guess:
      // recursive also destroys snapshots and child datasets. An encrypted
      // subtree was already covered by the typed confirmation.
      if (!recursive && /not empty|has children|snapshot/i.test(detail)) {
        if (!encrypted) {
          const go = await confirmAction({
            title: 'Destroy recursively?',
            message: `${name} is not empty.\n\nDestroy it recursively? This also destroys its snapshots and child datasets and cannot be undone.`,
            confirmLabel: 'Destroy recursively',
            tone: 'danger'
          });
          if (!go) return;
        }
        await destroyDataset(name, true, encrypted);
        return;
      }
      actionError = detail;
    }
  }

  // ---- Block volumes -----------------------------------------------------

  async function deleteZvol(zvol: Zvol) {
    const confirmed = await confirmAction({
      title: `Destroy zvol ${zvol.name}?`,
      message: `The block device and everything stored on it are destroyed. Type the full name to confirm.`,
      confirmLabel: 'Destroy zvol',
      tone: 'danger',
      typedConfirmation: zvol.name
    });
    if (!confirmed) return;
    actionError = '';
    try {
      await api(
        `/api/zvols?name=${encodeURIComponent(zvol.name)}&confirm=${encodeURIComponent(zvol.name)}`,
        { method: 'DELETE' }
      );
      await loadZvols();
    } catch (e) {
      actionError = message(e, 'Could not destroy the zvol.');
    }
  }

  // ---- Schedules ---------------------------------------------------------

  function openSchedule(
    kind: 'snapshot' | 'scrub',
    target: string,
    existing?: StorageSchedule | null
  ) {
    // Both entry points resolve the same way: opening an existing schedule must
    // edit it instead of silently creating a duplicate for the same target.
    const current =
      existing ??
      (kind === 'snapshot'
        ? schedules.find((s) => s.kind === 'snapshot' && s.target === target)
        : schedules.find((s) => s.kind === 'scrub' && s.target === target)) ??
      null;
    scheduleKind = kind;
    scheduleTarget = target;
    scheduleExisting = current;
    showScheduleModal = true;
  }

  function openScheduleForDataset(name: string) {
    const existing = schedules.find((s) => s.kind === 'snapshot' && s.target === name) ?? null;
    openSchedule('snapshot', name, existing);
  }

  async function removeSchedule(id: string) {
    if (
      !(await confirmAction({
        title: 'Delete schedule',
        message:
          'Delete this schedule? Snapshots it already created are kept unless their retention limit is reached while the schedule still exists.',
        confirmLabel: 'Delete schedule',
        tone: 'danger'
      }))
    ) {
      return;
    }
    actionError = '';
    try {
      await api(`/api/storage/schedules?id=${encodeURIComponent(id)}`, { method: 'DELETE' });
      await loadSchedules();
    } catch (e) {
      actionError = message(e, 'Could not delete the schedule.');
    }
  }

  async function removeSpare(disk: string) {
    if (
      !(await confirmAction({
        title: 'Remove hot spare',
        message: `Remove ${disk} from ${poolName}? The disk becomes free; a failed disk is then replaced by hand.`,
        confirmLabel: 'Remove spare',
        tone: 'danger'
      }))
    ) {
      return;
    }
    spareBusy = true;
    actionError = '';
    try {
      await api(
        `/api/volumes/zfs/${encodeURIComponent(poolName)}/spares?disk=${encodeURIComponent(disk)}`,
        { method: 'DELETE' }
      );
      await loadHealth(true);
    } catch (e) {
      actionError = message(e, 'Could not remove the spare.');
    } finally {
      spareBusy = false;
    }
  }

  async function removeLog(disk: string) {
    if (
      !(await confirmAction({
        title: 'Remove SLOG vdev',
        message: `Remove the separate log device ${disk} from ${poolName}? The ZIL moves back to the main pool; the disk becomes free. A mirrored log is replaced, not removed.`,
        confirmLabel: 'Remove log vdev',
        tone: 'danger'
      }))
    ) {
      return;
    }
    logBusy = true;
    actionError = '';
    try {
      await api(
        `/api/volumes/zfs/${encodeURIComponent(poolName)}/log?disk=${encodeURIComponent(disk)}`,
        { method: 'DELETE' }
      );
      await loadHealth(true);
    } catch (e) {
      actionError = message(e, 'Could not remove the log vdev.');
    } finally {
      logBusy = false;
    }
  }

  async function runScrubNow() {
    scrubRunning = true;
    scrubMessage = '';
    scrubError = false;
    try {
      await api(`/api/volumes/zfs/${encodeURIComponent(poolName ?? '')}/scrub`, {
        method: 'POST'
      });
      scrubMessage = 'Scrub started. Its result appears in the scan status above.';
      await loadHealth(true);
    } catch (e) {
      scrubMessage = message(e, 'Could not start the scrub.');
      scrubError = true;
    } finally {
      scrubRunning = false;
    }
  }

  // A vdev action button (FR-STO-16). The modal states the consequence and,
  // for replace/attach/detach, requires the pool name typed before it posts.
  function openVdevAction(action: string, device: string, vdev: string) {
    vdevAction = action as VdevActionKind;
    vdevActionDevice = device;
    vdevActionTarget = vdev;
  }

  onMount(() => {
    mounted = true;
  });

  $: poolName = page.params.name ?? '';
  $: if (mounted && poolName && poolName !== loadedPool) {
    loadedPool = poolName;
    resetPoolView();
    void loadHealth();
    void loadDatasets();
    void loadZvols();
    void loadSchedules();
    void loadSpareAutoReplace();
  }
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader
    title={poolName}
    subtitle="Pool health, datasets and devices."
    breadcrumbs={[{ label: 'Storage' }, { label: 'Pools', href: '/pools' }, { label: poolName }]}
  >
    <div slot="actions" class="flex flex-wrap gap-2">
      <Button variant="secondary" loading={scrubRunning} on:click={runScrubNow}>Scrub Now</Button>
      <Button variant="secondary" on:click={() => (showAddDriveModal = true)}>Add Drive</Button>
      <Button
        variant="secondary"
        disabled={raidzVdevs.length === 0}
        on:click={() => (topologyMode = 'expand')}
      >
        Expand RAIDZ vdev by one disk
      </Button>
      <Button variant="secondary" on:click={() => (topologyMode = 'spare')}>Add Hot Spare</Button>
      <Button
        variant="secondary"
        disabled={hasSpecial}
        on:click={() => (topologyMode = 'special')}
      >
        Add Special Vdev
      </Button>
      <Button
        variant="secondary"
        disabled={hasLog}
        on:click={() => (topologyMode = 'log')}
      >
        Add SLOG (log) Vdev
      </Button>
      <Button on:click={() => (showDatasetModal = true)}>New Dataset</Button>
    </div>
  </PageHeader>

  {#if scrubMessage}
    <div
      role={scrubError ? 'alert' : 'status'}
      class={scrubError ? 'callout callout-bad' : 'callout callout-ok'}
    >
      {scrubMessage}
    </div>
  {/if}
  {#if actionError}
    <div role="alert" class="callout callout-bad">{actionError}</div>
  {/if}
  {#if schedulesError && schedulesLoaded}
    <div role="alert" class="callout callout-bad">
      Could not refresh schedules; showing the last loaded list. {schedulesError}
      <button type="button" class="ml-2 underline" on:click={loadSchedules}>Retry</button>
    </div>
  {:else if schedulesError}
    <ErrorState message={schedulesError} retry={loadSchedules} />
  {/if}
  {#if health && error}
    <div role="alert" class="callout callout-bad">
      Could not refresh the health snapshot; showing the last known state. {error}
    </div>
  {/if}

  <AsyncState
    {loading}
    error={health ? '' : error}
    loadingText="Loading health data..."
    onRetry={() => loadHealth()}
  >
    {#if health}
      <PoolHealthSummary {health} onAction={openVdevAction} />

      <PoolDatasetsCard
        {datasets}
        error={datasetsError}
        {poolName}
        {schedules}
        on:new={() => (showDatasetModal = true)}
        on:delete={(e) => deleteDataset(e.detail)}
        on:unlock={(e) => unlockDataset(e.detail)}
        on:rotate={(e) => (rotateKey = e.detail)}
        on:lock={(e) => lockDataset(e.detail)}
        on:schedule={(e) => openScheduleForDataset(e.detail)}
        on:quotas={(e) => (quotasDataset = e.detail)}
      />

      <PoolSparesCard
        {spares}
        {poolName}
        busy={spareBusy}
        autoReplace={spareAutoReplace}
        autoReplaceBusy={spareAutoReplaceBusy}
        onAdd={() => (topologyMode = 'spare')}
        on:remove={(e) => removeSpare(e.detail.name)}
        on:autoReplace={(e) => setSpareAutoReplace(e.detail)}
      />

      <PoolLogsCard
        {logs}
        {poolName}
        busy={logBusy}
        onAdd={() => (topologyMode = 'log')}
        onAction={openVdevAction}
        on:remove={(e) => removeLog(e.detail.name)}
      />

      <PoolZvolsCard
        {zvols}
        error={zvolsError}
        {poolName}
        on:new={() => (showZvolModal = true)}
        on:resize={(e) => (resizeZvol = e.detail)}
        on:delete={(e) => deleteZvol(e.detail)}
      />

      {#if schedulesLoaded}
      <PoolSchedulesCard
        {schedules}
        {poolName}
        {scheduleableDatasets}
        {scrubRunning}
        on:scrub={runScrubNow}
        on:scrubEdit={() =>
          openSchedule(
            'scrub',
            poolName,
            schedules.find((s) => s.kind === 'scrub' && s.target === poolName) ?? null
          )}
        on:addSnapshot={() => openSchedule('snapshot', scheduleableDatasets[0]?.name ?? '', null)}
        on:edit={(e) => openSchedule(e.detail.kind, e.detail.target, e.detail)}
        on:remove={(e) => removeSchedule(e.detail)}
      />
      {/if}
    {/if}
  </AsyncState>
</div>

{#if showDatasetModal}
  <NewDatasetModal
    {poolName}
    onClose={() => (showDatasetModal = false)}
    onCreated={() => {
      showDatasetModal = false;
      void loadDatasets();
    }}
  />
{/if}

{#if rotateKey && datasets.some((d) => d.name === rotateKey)}
  <RotateKeyModal
    dataset={rotateKey}
    currentFormat={datasets.find((d) => d.name === rotateKey)?.keyFormat ?? ''}
    onClose={() => (rotateKey = '')}
    onRotated={() => {
      rotateKey = '';
      void loadDatasets();
    }}
  />
{/if}

<!-- FR-ENC-05: passphraseUnlock is set by unlockDataset(); this mount is the
     only place a passphrase-keyed dataset can be unlocked, so a refactor must
     not remove it without adding another entry point. -->
{#if passphraseUnlock && datasets.some((d) => d.name === passphraseUnlock)}
  <UnlockDatasetModal
    dataset={passphraseUnlock}
    onClose={() => (passphraseUnlock = '')}
    onUnlocked={() => {
      passphraseUnlock = '';
      void loadDatasets();
    }}
  />
{/if}

{#if quotasDataset}
  <DatasetQuotasModal dataset={quotasDataset} onClose={() => (quotasDataset = '')} />
{/if}

{#if showZvolModal}
  <NewZvolModal
    {poolName}
    onClose={() => (showZvolModal = false)}
    onCreated={() => {
      showZvolModal = false;
      void loadZvols();
    }}
  />
{/if}

{#if resizeZvol}
  <ResizeZvolModal
    zvol={resizeZvol}
    onClose={() => (resizeZvol = null)}
    onResized={() => {
      resizeZvol = null;
      void loadZvols();
    }}
  />
{/if}

{#if showScheduleModal}
  <ScheduleModal
    kind={scheduleKind}
    target={scheduleTarget}
    existing={scheduleExisting}
    {scheduleableDatasets}
    {schedules}
    onClose={() => (showScheduleModal = false)}
    onSaved={() => {
      showScheduleModal = false;
      void loadSchedules();
    }}
    on:remove={(e) => removeSchedule(e.detail)}
  />
{/if}

{#if topologyMode}
  <PoolTopologyModal
    {poolName}
    mode={topologyMode}
    {raidzVdevs}
    {dataTolerance}
    {hasSpecial}
    onClose={() => (topologyMode = null)}
    onDone={() => {
      topologyMode = null;
      void loadHealth(true);
    }}
  />
{/if}

{#if vdevAction}
  <VdevActionModal
    {poolName}
    kind={vdevAction}
    device={vdevActionDevice}
    vdev={vdevActionTarget}
    {spares}
    onClose={() => (vdevAction = null)}
    onDone={() => {
      vdevAction = null;
      void loadHealth(true);
    }}
  />
{/if}

{#if showAddDriveModal}
  <AddDriveModal
    {poolName}
    onClose={() => (showAddDriveModal = false)}
    onAdded={() => {
      showAddDriveModal = false;
      void Promise.all([loadHealth(true), loadDatasets()]);
    }}
  />
{/if}
