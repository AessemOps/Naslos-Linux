<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import { confirmAction } from '$lib/stores/confirm';

  interface ManagedDataset {
    name: string;
    hostPath: string;
    shared: boolean;
    warningAcknowledged: boolean;
    createdAt?: string;
    attachedTo?: string[];
  }

  interface ZfsDataset {
    name: string;
    mountpoint: string;
    mounted: boolean;
    encryption?: string;
    keystatus?: string;
  }

  interface SnapshotTarget {
    dataset: string;
    snapshot: SnapshotDetail;
  }

  interface SnapshotDetail {
    name: string;
    path: string;
    creation: number;
    usedBytes: number;
    referencedBytes: number;
    holds: string[];
    schedule: string;
    scheduleOwned: boolean;
    clones: string[];
  }

  let managed: ManagedDataset[] = [];
  let zfs: ZfsDataset[] = [];
  let loading = true;
  let saving = false;
  let registryError = '';
  let datasetsError = '';
  let formError = '';
  let success = '';

  let selectedPath = '';
  let name = '';
  let shared = false;
  let acknowledged = false;
  let removingName = '';

  // Dataset lifecycle (FR-STO-17…20).
  let lifecycleDataset = '';
  let snapshots: SnapshotDetail[] = [];
  let snapshotsLoading = false;
  let snapshotsError = '';
  let lifecycleError = '';
  let lifecycleSuccess = '';
  let lifecycleBusy = '';

  let snapshotName = '';
  let propertiesOpen = false;
  let propCompression = '';
  let propRecordsize = '';
  let propAtime = '';
  let propQuota = '';
  let propRefquota = '';
  let propReservation = '';
  let propSpecial = '';
  let propSnapdir = '';

  let holdTarget: SnapshotTarget | null = null;
  let holdTag = '';
  let destroyTarget: SnapshotTarget | null = null;
  let destroyConfirm = '';
  let rollbackTarget: SnapshotTarget | null = null;
  let rollbackConfirm = '';
  let rollbackDestroyNewer = false;
  let rollbackAcknowledgeWriters = false;
  let cloneTarget: SnapshotTarget | null = null;
  let cloneName = '';

  $: available = zfs
    .filter((d) => d.mounted && d.mountpoint && d.mountpoint.startsWith('/var/mnt/'))
    .sort((a, b) => a.mountpoint.localeCompare(b.mountpoint));

  $: lifecycleDatasets = zfs
    .filter((d) => d.name.includes('/'))
    .sort((a, b) => a.name.localeCompare(b.name));

  $: selectedZfs = zfs.find((d) => d.name === lifecycleDataset);

  function encoded(name: string): string {
    return encodeURIComponent(name);
  }

  function closeDialogs() {
    holdTarget = null;
    destroyTarget = null;
    rollbackTarget = null;
    cloneTarget = null;
    destroyConfirm = '';
    rollbackConfirm = '';
    rollbackDestroyNewer = false;
    rollbackAcknowledgeWriters = false;
    holdTag = '';
    cloneName = '';
  }

  function formatBytes(value: number): string {
    if (!value) return '0 B';
    const units = ['B', 'K', 'M', 'G', 'T', 'P'];
    let size = value;
    let unit = 0;
    while (size >= 1024 && unit < units.length - 1) {
      size /= 1024;
      unit += 1;
    }
    return `${size.toFixed(size < 10 && unit > 0 ? 1 : 0)} ${units[unit]}`;
  }

  function formatCreation(seconds: number): string {
    if (!seconds) return '—';
    return new Date(seconds * 1000).toLocaleString();
  }

  function apiMessage(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  function suggestName(path: string) {
    const part = path.split('/').filter(Boolean).pop() || '';
    return part
      .toLowerCase()
      .replace(/[^a-z0-9-]+/g, '-')
      .replace(/^-+|-+$/g, '')
      .slice(0, 63);
  }

  function pick(path: string) {
    selectedPath = path;
    if (!name) name = suggestName(path);
  }

  // The registry list and the dataset picker are independent: a failure on
  // one must not discard the other response or merge their error messages.
  async function loadRegistry() {
    try {
      const data = await api<unknown>('/api/datasets/registry');
      managed = Array.isArray(data) ? (data as ManagedDataset[]) : [];
      registryError = '';
    } catch (e) {
      registryError =
        e instanceof ApiError
          ? `Failed to load registered datasets (HTTP ${e.status})`
          : 'Failed to connect to the API';
    }
  }

  async function loadDatasets() {
    try {
      const data = await api<unknown>('/api/datasets');
      zfs = Array.isArray(data) ? (data as ZfsDataset[]) : [];
      datasetsError = '';
    } catch (e) {
      datasetsError =
        e instanceof ApiError
          ? `Failed to load mountable ZFS datasets (HTTP ${e.status})`
          : 'Failed to connect to the API';
    }
  }

  async function load() {
    // Retries set loading=true again; both requests still run independently.
    loading = true;
    await Promise.all([loadRegistry(), loadDatasets()]);
    loading = false;
  }

  async function save() {
    formError = '';
    success = '';
    if (!name || !selectedPath) {
      formError = 'Choose a ZFS dataset and a name.';
      return;
    }
    if (shared && !acknowledged) {
      formError = 'Acknowledge the shared-dataset warning first.';
      return;
    }
    saving = true;
    try {
      const data = await api<{ name: string }>('/api/datasets/registry', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name,
          hostPath: selectedPath,
          shared,
          warningAcknowledged: shared ? acknowledged : false
        })
      });
      success = `Registered ${data.name}.`;
      name = '';
      selectedPath = '';
      shared = false;
      acknowledged = false;
      await load();
    } catch (e) {
      formError = apiMessage(e, 'Registration failed. Check the API connection and try again.');
    } finally {
      saving = false;
    }
  }

  async function remove(datasetName: string) {
    if (
      !(await confirmAction({
        title: `Unregister ${datasetName}`,
        message: `Unregister “${datasetName}”? Apps already using it keep their claim.`,
        confirmLabel: 'Unregister',
        tone: 'danger'
      }))
    ) {
      return;
    }
    formError = '';
    success = '';
    removingName = datasetName;
    try {
      await api(`/api/datasets/registry/${encodeURIComponent(datasetName)}`, { method: 'DELETE' });
      success = `Unregistered ${datasetName}.`;
      await load();
    } catch (e) {
      formError = apiMessage(e, 'Unregister failed. Check the API connection and try again.');
    } finally {
      removingName = '';
    }
  }

  async function loadSnapshots() {
    if (!lifecycleDataset) {
      snapshots = [];
      return;
    }
    snapshotsLoading = true;
    try {
      const data = await api<SnapshotDetail[]>(`/api/datasets/${encoded(lifecycleDataset)}/snapshots`);
      snapshots = Array.isArray(data) ? data : [];
      snapshotsError = '';
    } catch (e) {
      snapshotsError = apiMessage(e, 'Failed to load snapshots.');
      snapshots = [];
    } finally {
      snapshotsLoading = false;
    }
  }

  async function selectLifecycleDataset() {
    lifecycleError = '';
    lifecycleSuccess = '';
    propertiesOpen = false;
    closeDialogs();
    await loadSnapshots();
  }

  function clearLifecycleMessages() {
    lifecycleError = '';
    lifecycleSuccess = '';
  }

  async function saveProperties() {
    clearLifecycleMessages();
    if (!lifecycleDataset) {
      lifecycleError = 'Choose a dataset first.';
      return;
    }
    const options: Record<string, string> = {};
    if (propCompression.trim()) options.compression = propCompression.trim();
    if (propRecordsize.trim()) options.recordsize = propRecordsize.trim();
    if (propAtime.trim()) options.atime = propAtime.trim();
    if (propQuota.trim()) options.quota = propQuota.trim();
    if (propRefquota.trim()) options.refquota = propRefquota.trim();
    if (propReservation.trim()) options.reservation = propReservation.trim();
    if (propSpecial.trim()) options.special_small_blocks = propSpecial.trim();
    if (propSnapdir.trim()) options.snapdir = propSnapdir.trim();
    if (Object.keys(options).length === 0) {
      lifecycleError = 'Enter at least one property to change.';
      return;
    }
    lifecycleBusy = 'properties';
    try {
      await api(`/api/datasets/${encoded(lifecycleDataset)}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ options })
      });
      lifecycleSuccess = `Updated properties on ${lifecycleDataset}.`;
      propertiesOpen = false;
      propCompression = '';
      propRecordsize = '';
      propAtime = '';
      propQuota = '';
      propRefquota = '';
      propReservation = '';
      propSpecial = '';
      propSnapdir = '';
      await loadDatasets();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Property update failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function createSnapshot() {
    clearLifecycleMessages();
    if (!snapshotName.trim()) {
      lifecycleError = 'Enter a snapshot name.';
      return;
    }
    lifecycleBusy = 'create-snapshot';
    try {
      await api(`/api/datasets/${encoded(lifecycleDataset)}/snapshots`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: snapshotName.trim() })
      });
      lifecycleSuccess = `Created snapshot ${lifecycleDataset}@${snapshotName.trim()}.`;
      snapshotName = '';
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Snapshot creation failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function submitHold() {
    if (!holdTarget || !holdTag.trim()) return;
    clearLifecycleMessages();
    lifecycleBusy = `hold:${holdTarget.snapshot.name}`;
    try {
      await api(
        `/api/datasets/${encoded(holdTarget.dataset)}/snapshots/${encodeURIComponent(holdTarget.snapshot.name)}/hold`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ tag: holdTag.trim() })
        }
      );
      lifecycleSuccess = `Held ${holdTarget.snapshot.path} (${holdTag.trim()}).`;
      holdTarget = null;
      holdTag = '';
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Hold failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function releaseHold(snapshot: SnapshotDetail, tag: string) {
    clearLifecycleMessages();
    lifecycleBusy = `release:${snapshot.name}:${tag}`;
    try {
      await api(
        `/api/datasets/${encoded(lifecycleDataset)}/snapshots/${encodeURIComponent(snapshot.name)}/release`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ tag })
        }
      );
      lifecycleSuccess = `Released ${tag} on ${snapshot.path}.`;
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Release failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function destroySnapshot() {
    if (!destroyTarget) return;
    const full = `${destroyTarget.dataset}@${destroyTarget.snapshot.name}`;
    if (destroyConfirm !== full) {
      lifecycleError = `Type ${full} to confirm.`;
      return;
    }
    clearLifecycleMessages();
    lifecycleBusy = `destroy:${destroyTarget.snapshot.name}`;
    try {
      await api(
        `/api/datasets/${encoded(destroyTarget.dataset)}/snapshots/${encodeURIComponent(destroyTarget.snapshot.name)}?confirm=${encodeURIComponent(full)}`,
        { method: 'DELETE' }
      );
      lifecycleSuccess = `Destroyed ${full}.`;
      destroyTarget = null;
      destroyConfirm = '';
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Snapshot destroy failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function rollbackSnapshot() {
    if (!rollbackTarget) return;
    if (rollbackConfirm !== rollbackTarget.snapshot.name) {
      lifecycleError = `Type ${rollbackTarget.snapshot.name} to confirm.`;
      return;
    }
    clearLifecycleMessages();
    lifecycleBusy = `rollback:${rollbackTarget.snapshot.name}`;
    try {
      await api(`/api/datasets/${encoded(rollbackTarget.dataset)}/rollback`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          snapshot: rollbackTarget.snapshot.name,
          confirm: rollbackConfirm,
          destroyNewer: rollbackDestroyNewer,
          acknowledgeWriters: rollbackAcknowledgeWriters
        })
      });
      lifecycleSuccess = `Rolled ${rollbackTarget.dataset} back to ${rollbackTarget.snapshot.name}.`;
      rollbackTarget = null;
      rollbackConfirm = '';
      rollbackDestroyNewer = false;
      rollbackAcknowledgeWriters = false;
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Rollback failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function cloneSnapshot() {
    if (!cloneTarget || !cloneName.trim()) return;
    clearLifecycleMessages();
    lifecycleBusy = `clone:${cloneTarget.snapshot.name}`;
    try {
      const target = `${cloneTarget.dataset.split('/')[0]}/${cloneName.trim()}`;
      await api(`/api/datasets/${encoded(cloneTarget.dataset)}/clone`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ snapshot: cloneTarget.snapshot.name, target })
      });
      lifecycleSuccess = `Cloned ${cloneTarget.snapshot.name} to ${target}.`;
      cloneTarget = null;
      cloneName = '';
      await loadDatasets();
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Clone failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  async function promoteSelected() {
    clearLifecycleMessages();
    if (!lifecycleDataset) return;
    lifecycleBusy = 'promote';
    try {
      await api(`/api/datasets/${encoded(lifecycleDataset)}/promote`, { method: 'POST' });
      lifecycleSuccess = `Promoted ${lifecycleDataset}.`;
      await loadDatasets();
      await loadSnapshots();
    } catch (e) {
      lifecycleError = apiMessage(e, 'Promote failed.');
    } finally {
      lifecycleBusy = '';
    }
  }

  onMount(load);
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader
    title="Datasets"
    subtitle="Register the ZFS datasets an installed app may mount. Apps never get the whole /var/mnt tree."
    breadcrumbs={[{ label: 'Storage' }, { label: 'Datasets' }]}
  >
    <div slot="actions" class="flex flex-wrap items-center gap-2">
      <Button href="/search" variant="secondary">Search files</Button>
      <Button href="/files" variant="secondary">Browse files</Button>
    </div>
  </PageHeader>

  {#if formError}<div role="alert" class="callout callout-bad">{formError}</div>{/if}
  {#if success}<div role="status" class="callout callout-ok">{success}</div>{/if}

  <div class="card mb-8">
    <h2 class="mb-4 text-xl font-bold">Dataset properties and snapshots</h2>
    <div class="grid gap-4 md:grid-cols-2">
      <FormField label="Dataset" id="lifecycle-dataset" hint="Edit properties, snapshots, rollback and clones.">
        <select
          id="lifecycle-dataset"
          class="input w-full"
          bind:value={lifecycleDataset}
          on:change={selectLifecycleDataset}
        >
          <option value="">Select a dataset…</option>
          {#each lifecycleDatasets as dataset (dataset.name)}
            <option value={dataset.name}>{dataset.name}</option>
          {/each}
        </select>
      </FormField>
      <div class="flex items-end gap-2">
        <Button
          on:click={() => (propertiesOpen = true)}
          disabled={!lifecycleDataset || selectedZfs?.keystatus === 'unavailable'}
        >
          Edit properties
        </Button>
        <Button
          variant="secondary"
          on:click={promoteSelected}
          loading={lifecycleBusy === 'promote'}
          disabled={!lifecycleDataset}
        >
          Promote dataset
        </Button>
      </div>
    </div>

    {#if selectedZfs?.keystatus === 'unavailable'}
      <div role="alert" class="callout callout-bad mt-4">
        {lifecycleDataset} is encrypted and locked. Unlock it (Encryption → Unlock)
        before editing it or its snapshots.
      </div>
    {/if}
    {#if lifecycleError}<div role="alert" class="callout callout-bad mt-4">{lifecycleError}</div>{/if}
    {#if lifecycleSuccess}<div role="status" class="callout callout-ok mt-4">{lifecycleSuccess}</div>{/if}

    {#if lifecycleDataset}
      <div class="mt-6 border-t border-naslos-border pt-4">
        <div class="mb-3 flex flex-wrap items-end justify-between gap-3">
          <h3 class="text-lg font-semibold">Snapshots</h3>
          <form class="flex items-end gap-2" on:submit|preventDefault={createSnapshot}>
            <label class="text-sm" for="snapshot-name">Snapshot name</label>
            <input
              id="snapshot-name"
              class="input"
              bind:value={snapshotName}
              placeholder="manual-1"
            />
            <Button type="submit" loading={lifecycleBusy === 'create-snapshot'}>
              Create snapshot
            </Button>
          </form>
        </div>

        {#if snapshotsError}
          <div role="alert" class="callout callout-bad">{snapshotsError}</div>
        {:else if snapshotsLoading}
          <p class="text-sm text-gray-400">Loading snapshots…</p>
        {:else if snapshots.length === 0}
          <p class="text-sm text-gray-400">No snapshots on this dataset yet.</p>
        {:else}
          <div class="space-y-3">
            {#each snapshots as snapshot (snapshot.path)}
              <div class="rounded border border-naslos-border p-3" data-testid="dataset-snapshot">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="min-w-0">
                    <p class="truncate font-mono text-sm font-semibold">{snapshot.name}</p>
                    <p class="text-xs text-gray-400">
                      {formatCreation(snapshot.creation)} · used {formatBytes(snapshot.usedBytes)} ·
                      referenced {formatBytes(snapshot.referencedBytes)}
                    </p>
                    <div class="mt-1 flex flex-wrap gap-1">
                      {#if snapshot.scheduleOwned}
                        <span class="badge badge-warn" title="Owned by a storage schedule">
                          Schedule {snapshot.schedule}
                        </span>
                      {/if}
                      {#each snapshot.holds as tag (tag)}
                        <span class="badge badge-neutral">Hold {tag}</span>
                      {/each}
                      {#each snapshot.clones as clone (clone)}
                        <span class="badge badge-neutral">Clone {clone}</span>
                      {/each}
                    </div>
                  </div>
                  <div class="flex flex-wrap gap-2">
                    <Button
                      variant="secondary"
                      on:click={() => {
                        holdTarget = { dataset: lifecycleDataset, snapshot };
                        holdTag = '';
                        clearLifecycleMessages();
                      }}
                    >
                      Hold
                    </Button>
                    {#each snapshot.holds as tag (tag)}
                      <Button
                        variant="secondary"
                        loading={lifecycleBusy === `release:${snapshot.name}:${tag}`}
                        on:click={() => releaseHold(snapshot, tag)}
                      >
                        Release {tag}
                      </Button>
                    {/each}
                    <Button
                      variant="secondary"
                      on:click={() => {
                        cloneTarget = { dataset: lifecycleDataset, snapshot };
                        cloneName = '';
                        clearLifecycleMessages();
                      }}
                    >
                      Clone
                    </Button>
                    <Button
                      variant="secondary"
                      on:click={() => {
                        rollbackTarget = { dataset: lifecycleDataset, snapshot };
                        rollbackConfirm = '';
                        rollbackDestroyNewer = false;
                        rollbackAcknowledgeWriters = false;
                        clearLifecycleMessages();
                      }}
                    >
                      Rollback
                    </Button>
                    <Button
                      variant="danger"
                      on:click={() => {
                        destroyTarget = { dataset: lifecycleDataset, snapshot };
                        destroyConfirm = '';
                        clearLifecycleMessages();
                      }}
                    >
                      Destroy
                    </Button>
                  </div>
                </div>
              </div>
            {/each}
          </div>
        {/if}
      </div>
    {/if}
  </div>

  <div class="card mb-8">
    <h2 class="mb-4 text-xl font-bold">Register a dataset</h2>
    <form on:submit|preventDefault={save} class="space-y-4">
      <div class="grid gap-4 md:grid-cols-2">
        <FormField label="ZFS dataset" id="dataset-path" required error={datasetsError}>
          <select
            id="dataset-path"
            class="input w-full"
            bind:value={selectedPath}
            on:change={() => pick(selectedPath)}
            required
          >
            <option value="">Select a mounted dataset…</option>
            {#each available as dataset (dataset.mountpoint)}
              <option value={dataset.mountpoint}>{dataset.name} — {dataset.mountpoint}</option>
            {/each}
          </select>
        </FormField>
        <FormField label="Name" id="dataset-name" required hint="DNS-like name apps use to request this dataset.">
          <input
            id="dataset-name"
            class="input w-full"
            bind:value={name}
            placeholder="e.g. media"
            required
          />
        </FormField>
      </div>

      <label class="flex cursor-pointer items-start gap-3">
        <input type="checkbox" class="mt-1" bind:checked={shared} />
        <span>Share this dataset with multiple apps</span>
      </label>

      {#if shared}
        <div role="alert" class="callout callout-bad">
          <p class="mb-1 font-medium">Shared datasets have no isolation</p>
          <p class="text-sm">
            Every app attached to this dataset can read, modify and delete all of
            its data. Only share a dataset that is meant to be common to those apps
            (for example a media library). Private datasets should be registered
            without this option and attached to one app.
          </p>
        </div>
        <label class="flex cursor-pointer items-start gap-3">
          <input type="checkbox" class="mt-1" bind:checked={acknowledged} />
          <span class="font-medium">
            I understand that every attached app can read and modify this dataset.
          </span>
        </label>
      {/if}

      <div class="flex justify-end">
        <Button type="submit" loading={saving} disabled={shared && !acknowledged}>
          Register dataset
        </Button>
      </div>
    </form>
  </div>

  <h2 class="mb-4 text-xl font-bold">Registered datasets</h2>
  {#if registryError && managed.length > 0}
    <div role="alert" class="callout callout-bad">
      Could not refresh the registry; showing the last known list. {registryError}
    </div>
  {/if}
  <AsyncState
    {loading}
    error={managed.length === 0 ? registryError : ''}
    empty={managed.length === 0}
    loadingText="Loading…"
    emptyTitle="No datasets are registered yet."
    emptyDetail="Register a dataset above to make it available to apps."
    emptyIcon="folder-tree"
    onRetry={load}
  >
    <div class="space-y-3">
      {#each managed as dataset (dataset.name)}
        <div class="card flex flex-wrap items-center justify-between gap-3">
          <div class="min-w-0">
            <div class="flex flex-wrap items-center gap-2">
              <h3 class="font-bold">{dataset.name}</h3>
              {#if dataset.shared}
                <span class="badge badge-warn">Shared</span>
              {:else}
                <span class="badge badge-neutral">Private</span>
              {/if}
            </div>
            <p class="truncate font-mono text-sm text-gray-400">{dataset.hostPath}</p>
            {#if dataset.attachedTo?.length}
              <p class="mt-1 text-xs text-gray-500">
                Attached to {dataset.attachedTo.join(', ')}
              </p>
            {/if}
          </div>
          <Button
            variant="danger"
            loading={removingName === dataset.name}
            disabled={removingName !== '' && removingName !== dataset.name}
            on:click={() => remove(dataset.name)}
          >
            Unregister
          </Button>
        </div>
      {/each}
    </div>
  </AsyncState>

  {#if propertiesOpen}
    <Modal title={`Edit ${lifecycleDataset}`} size="lg" onClose={() => (propertiesOpen = false)}>
      <form class="space-y-4" on:submit|preventDefault={saveProperties}>
        <div class="grid gap-4 md:grid-cols-2">
          <FormField label="Compression" id="prop-compression">
            <select id="prop-compression" class="input w-full" bind:value={propCompression}>
              <option value="">Unchanged</option>
              {#each ['lz4', 'zstd', 'zstd-fast', 'gzip', 'off'] as option (option)}
                <option value={option}>{option}</option>
              {/each}
            </select>
          </FormField>
          <FormField label="Recordsize" id="prop-recordsize" hint="For example 1M.">
            <input id="prop-recordsize" class="input w-full" bind:value={propRecordsize} />
          </FormField>
          <FormField label="Atime" id="prop-atime">
            <select id="prop-atime" class="input w-full" bind:value={propAtime}>
              <option value="">Unchanged</option>
              <option value="on">on</option>
              <option value="off">off</option>
            </select>
          </FormField>
          <FormField label="Snapdir" id="prop-snapdir">
            <select id="prop-snapdir" class="input w-full" bind:value={propSnapdir}>
              <option value="">Unchanged</option>
              <option value="hidden">hidden</option>
              <option value="visible">visible</option>
            </select>
          </FormField>
          <FormField label="Quota" id="prop-quota" hint="A size such as 500G, or none.">
            <input id="prop-quota" class="input w-full" bind:value={propQuota} />
          </FormField>
          <FormField label="Refquota" id="prop-refquota" hint="A size such as 500G, or none.">
            <input id="prop-refquota" class="input w-full" bind:value={propRefquota} />
          </FormField>
          <FormField label="Reservation" id="prop-reservation" hint="A size, or none.">
            <input id="prop-reservation" class="input w-full" bind:value={propReservation} />
          </FormField>
          <FormField
            label="Special small blocks"
            id="prop-special"
            hint="0/none or a power of two from 512 to 1M."
          >
            <input id="prop-special" class="input w-full" bind:value={propSpecial} />
          </FormField>
        </div>
        <div class="flex justify-end gap-2">
          <Button variant="secondary" on:click={() => (propertiesOpen = false)}>Cancel</Button>
          <Button type="submit" loading={lifecycleBusy === 'properties'}>Save properties</Button>
        </div>
      </form>
    </Modal>
  {/if}

  {#if holdTarget}
    <Modal title={`Hold ${holdTarget.snapshot.name}`} onClose={() => (holdTarget = null)}>
      <p class="mb-4 text-sm text-gray-400">
        A held snapshot cannot be destroyed or silently removed by a rollback
        until the tag is released.
      </p>
      <form class="space-y-4" on:submit|preventDefault={submitHold}>
        <FormField label="Hold tag" id="hold-tag" required>
          <input id="hold-tag" class="input w-full" bind:value={holdTag} placeholder="manual-keep" />
        </FormField>
        <div class="flex justify-end gap-2">
          <Button variant="secondary" on:click={() => (holdTarget = null)}>Cancel</Button>
          <Button type="submit" loading={lifecycleBusy === `hold:${holdTarget.snapshot.name}`}>
            Apply hold
          </Button>
        </div>
      </form>
    </Modal>
  {/if}

  {#if destroyTarget}
    {@const full = `${destroyTarget.dataset}@${destroyTarget.snapshot.name}`}
    <Modal title={`Destroy ${full}?`} onClose={() => (destroyTarget = null)}>
      <p class="mb-4 text-sm text-gray-400">
        This cannot be undone. A snapshot with a hold or clone is refused.
      </p>
      {#if lifecycleError}<div role="alert" class="callout callout-bad mb-2">{lifecycleError}</div>{/if}
      <form class="space-y-4" on:submit|preventDefault={destroySnapshot}>
        <label class="block text-sm" for="destroy-confirm">Type {full} to confirm</label>
        <input id="destroy-confirm" class="input w-full" bind:value={destroyConfirm} />
        <div class="flex justify-end gap-2">
          <Button variant="secondary" on:click={() => (destroyTarget = null)}>Cancel</Button>
          <Button
            type="submit"
            variant="danger"
            loading={lifecycleBusy === `destroy:${destroyTarget.snapshot.name}`}
            disabled={destroyConfirm !== full}
          >
            Destroy snapshot
          </Button>
        </div>
      </form>
    </Modal>
  {/if}

  {#if rollbackTarget}
    <Modal
      title={`Roll back ${rollbackTarget.dataset} to ${rollbackTarget.snapshot.name}?`}
      onClose={() => (rollbackTarget = null)}
    >
      <p class="mb-4 text-sm text-gray-400">
        Data written after this snapshot is lost. Newer snapshots are refused
        unless “Delete newer snapshots” is checked, and schedule-owned, held or
        cloned snapshots are never deleted silently.
      </p>
      {#if lifecycleError}<div role="alert" class="callout callout-bad mb-2">{lifecycleError}</div>{/if}
      <form class="space-y-4" on:submit|preventDefault={rollbackSnapshot}>
        <label class="block text-sm" for="rollback-confirm">Type the snapshot name to confirm</label>
        <input id="rollback-confirm" class="input w-full" bind:value={rollbackConfirm} />
        <label class="flex cursor-pointer items-start gap-3 text-sm">
          <input type="checkbox" class="mt-1" bind:checked={rollbackDestroyNewer} />
          <span>Delete newer snapshots (destroyNewer)</span>
        </label>
        <label class="flex cursor-pointer items-start gap-3 text-sm">
          <input type="checkbox" class="mt-1" bind:checked={rollbackAcknowledgeWriters} />
          <span>Acknowledge active shares/apps (acknowledgeWriters)</span>
        </label>
        <div class="flex justify-end gap-2">
          <Button variant="secondary" on:click={() => (rollbackTarget = null)}>Cancel</Button>
          <Button
            type="submit"
            variant="danger"
            loading={lifecycleBusy === `rollback:${rollbackTarget.snapshot.name}`}
            disabled={rollbackConfirm !== rollbackTarget.snapshot.name}
          >
            Roll back
          </Button>
        </div>
      </form>
    </Modal>
  {/if}

  {#if cloneTarget}
    <Modal title={`Clone ${cloneTarget.snapshot.name}`} onClose={() => (cloneTarget = null)}>
      <p class="mb-4 text-sm text-gray-400">
        Creates a new dataset in the same pool. Promote the clone to detach it
        from the origin snapshot.
      </p>
      <form class="space-y-4" on:submit|preventDefault={cloneSnapshot}>
        <FormField
          label="New dataset name"
          id="clone-target"
          required
          hint={`Created as ${cloneTarget.dataset.split('/')[0]}/<name>`}
        >
          <input id="clone-target" class="input w-full" bind:value={cloneName} />
        </FormField>
        <div class="flex justify-end gap-2">
          <Button variant="secondary" on:click={() => (cloneTarget = null)}>Cancel</Button>
          <Button type="submit" loading={lifecycleBusy === `clone:${cloneTarget.snapshot.name}`}>
            Clone snapshot
          </Button>
        </div>
      </form>
    </Modal>
  {/if}
</div>
