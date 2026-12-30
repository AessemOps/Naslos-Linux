<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { confirmAction } from '$lib/stores/confirm';

  interface ShareView {
    name: string;
    path: string;
    protocol: string;
    enabled: boolean;
    timeMachine?: boolean;
    description?: string;
    locked?: boolean;
  }

  interface ScheduleView {
    id: string;
    kind: string;
    target: string;
    cadence?: string;
    runAt?: string;
    keep?: number;
    enabled?: boolean;
  }

  interface FolderView {
    name: string;
    dataset: string;
    pool: string;
    path: string;
    used?: string;
    avail?: string;
    share: ShareView;
    timeMachine: boolean;
    keepVersions: boolean;
    schedule: ScheduleView | null;
  }

  interface AdvancedDataset {
    name: string;
    mountpoint?: string;
    used?: string;
    avail?: string;
  }

  interface FoldersResponse {
    folders: FolderView[];
    advanced: AdvancedDataset[];
  }

  type PermissionPreset = 'private' | 'group-read' | 'group-write';

  interface WizardPreset {
    id: string;
    label: string;
    detail: string;
    name: string;
    preset: PermissionPreset;
    timeMachine: boolean;
    keepVersions: boolean;
  }

  const PRESETS: WizardPreset[] = [
    {
      id: 'documents',
      label: 'Documents',
      detail: 'Text documents and spreadsheets',
      name: 'Documents',
      preset: 'group-write',
      timeMachine: false,
      keepVersions: true
    },
    {
      id: 'photos',
      label: 'Photos',
      detail: 'Pictures from phones and cameras',
      name: 'Photos',
      preset: 'group-write',
      timeMachine: false,
      keepVersions: true
    },
    {
      id: 'media',
      label: 'Media',
      detail: 'Music, films and recordings',
      name: 'Media',
      preset: 'group-read',
      timeMachine: false,
      keepVersions: false
    },
    {
      id: 'backups',
      label: 'Backups',
      detail: 'Copies of important files',
      name: 'Backups',
      preset: 'private',
      timeMachine: false,
      keepVersions: true
    },
    {
      id: 'timemachine',
      label: 'Time Machine',
      detail: 'Mac backups over the network',
      name: 'TimeMachine',
      preset: 'group-write',
      timeMachine: true,
      keepVersions: false
    }
  ];

  const PERMISSIONS: Array<{ id: PermissionPreset; label: string; detail: string }> = [
    {
      id: 'private',
      label: 'Only me',
      detail: 'Only the household administrator account can open it.'
    },
    {
      id: 'group-read',
      label: 'Household can read',
      detail: 'People in the household can open files but not change them.'
    },
    {
      id: 'group-write',
      label: 'Household can read and write',
      detail: 'People in the household can open, add and change files.'
    }
  ];

  let folders: FolderView[] = [];
  let advanced: AdvancedDataset[] = [];
  let loading = true;
  let loadError = '';
  let actionError = '';
  let deletingName = '';

  let wizardOpen = false;
  let saving = false;
  let formError = '';
  let nameError = '';
  let selectedPresetId = PRESETS[0].id;
  let folderName = PRESETS[0].name;
  let preset: PermissionPreset = PRESETS[0].preset;
  let pool = '';
  let timeMachine = PRESETS[0].timeMachine;
  let keepVersions = PRESETS[0].keepVersions;

  let pools: string[] = [];
  let poolsLoaded = false;
  let loadingPools = false;
  let poolsError = '';

  onMount(() => {
    void loadFolders();
  });

  function errorMessage(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  async function loadFolders() {
    loading = true;
    loadError = '';
    try {
      const data = await api<FoldersResponse>('/api/folders');
      folders = data.folders ?? [];
      advanced = data.advanced ?? [];
    } catch (e) {
      loadError = errorMessage(e, 'Could not load folders. Check the API connection.');
    } finally {
      loading = false;
    }
  }

  async function loadPools(force = false) {
    if (loadingPools || (poolsLoaded && !force)) return;
    loadingPools = true;
    poolsError = '';
    try {
      const data = await api<Array<{ name: string }>>('/api/volumes/zfs');
      pools = (data ?? []).map((p) => p.name).filter(Boolean);
      if (!pool && pools.length > 0) pool = pools[0];
      poolsLoaded = true;
    } catch (e) {
      poolsLoaded = false;
      poolsError = errorMessage(e, 'Could not load storage pools.');
    } finally {
      loadingPools = false;
    }
  }

  function applyPreset(choice: WizardPreset) {
    selectedPresetId = choice.id;
    folderName = choice.name;
    preset = choice.preset;
    timeMachine = choice.timeMachine;
    keepVersions = choice.keepVersions;
    nameError = '';
  }

  function openWizard() {
    const first = PRESETS[0];
    applyPreset(first);
    formError = '';
    nameError = '';
    wizardOpen = true;
    void loadPools();
  }

  function closeWizard() {
    if (saving) return;
    wizardOpen = false;
  }

  function validateFolderName(): string {
    const trimmed = folderName.trim();
    if (!trimmed) return 'Enter a folder name.';
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(trimmed)) {
      return 'Use letters, numbers, ".", "_" or "-", starting with a letter or number.';
    }
    return '';
  }

  async function createFolder() {
    if (saving) return;
    formError = '';
    nameError = validateFolderName();
    if (nameError) return;
    if (!pool) {
      formError = pools.length === 0 ? 'No storage pool is available yet.' : 'Choose a storage pool.';
      return;
    }
    saving = true;
    try {
      await api('/api/folders', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name: folderName.trim(),
          pool,
          preset,
          timeMachine,
          keepVersions
        })
      });
      wizardOpen = false;
      await loadFolders();
    } catch (e) {
      formError = errorMessage(e, 'Could not create the folder. Check the API connection.');
    } finally {
      saving = false;
    }
  }

  async function deleteFolder(folder: FolderView) {
    actionError = '';
    const extra = folder.keepVersions
      ? ', its snapshot schedule and its snapshots'
      : '';
    const protocol = protocolLabel(folder.share?.protocol || 'smb');
    const confirmed = await confirmAction({
      title: `Delete folder ${folder.name}?`,
      message: `This deletes the folder's ${protocol} share${extra}, and the data in dataset ${folder.dataset}. Apps or other shares still using it will block the delete. Type ${folder.name} to confirm.`,
      confirmLabel: 'Delete folder',
      tone: 'danger',
      typedConfirmation: folder.name
    });
    if (!confirmed) return;
    deletingName = folder.name;
    try {
      await api(
        `/api/folders/${encodeURIComponent(folder.name)}?confirm=${encodeURIComponent(folder.name)}`,
        { method: 'DELETE' }
      );
      await loadFolders();
    } catch (e) {
      actionError = errorMessage(e, 'Could not delete the folder. Check the API connection.');
    } finally {
      deletingName = '';
    }
  }

  function describedBy(id: string, hasError: boolean): string | undefined {
    const ids = [`${id}-hint`, hasError ? `${id}-error` : ''].filter(Boolean);
    return ids.length ? ids.join(' ') : undefined;
  }

  function protocolLabel(protocol: string): string {
    const value = (protocol || 'smb').toLowerCase();
    if (value === 'smb') return 'SMB';
    if (value === 'nfs') return 'NFS';
    if (value === 'afp') return 'AFP';
    return value.toUpperCase();
  }

  function versionsLabel(folder: FolderView): string {
    if (!folder.schedule) return 'Off';
    const keep = folder.schedule.keep ?? 0;
    const cadence = folder.schedule.cadence ?? 'daily';
    if (keep > 0) return `Last ${keep} ${cadence} snapshots`;
    return `All ${cadence} snapshots`;
  }
</script>

<div class="mx-auto max-w-5xl">
  <PageHeader
    title="Folders"
    subtitle="One folder for documents, photos, media or backups — with sharing, permissions and versions set up for you."
  >
    <div slot="actions" class="flex flex-wrap items-center gap-2">
      <Button href="/files" variant="secondary">Browse files</Button>
      <Button on:click={openWizard}>
        <Icon name="plus" size={18} />
        New folder
      </Button>
    </div>
  </PageHeader>

  {#if actionError}
    <div role="alert" class="callout callout-bad mb-4">{actionError}</div>
  {/if}

  <AsyncState
    {loading}
    error={loadError}
    loadingText="Loading folders..."
    onRetry={loadFolders}
  >
    {#if folders.length === 0}
      <div class="card py-10 text-center">
        <div
          class="mx-auto mb-4 flex h-12 w-12 items-center justify-center rounded-full border border-naslos-border bg-naslos-dark text-gray-400"
          aria-hidden="true"
        >
          <Icon name="folder" size={24} />
        </div>
        <h2 class="mb-1 text-lg font-bold">No folders yet</h2>
        <p class="mx-auto mb-4 max-w-md text-sm text-gray-400">
          Create a folder for documents, photos, media or backups. Naslos sets up the dataset,
          SMB share, permissions and optional versions for you.
        </p>
        <Button on:click={openWizard}>Create your first folder</Button>
      </div>
    {:else}
      <div class="grid gap-4 sm:grid-cols-2">
        {#each folders as folder (folder.name)}
          <article class="card flex flex-col gap-3">
            <div class="flex items-start justify-between gap-3">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-2">
                  <Icon name="folder" size={20} />
                  <h2 class="truncate text-lg font-bold">{folder.name}</h2>
                  {#if folder.timeMachine}
                    <StatusBadge tone="info" label="Time Machine" />
                  {/if}
                  {#if folder.keepVersions}
                    <StatusBadge tone="ok" label="Keep versions" />
                  {/if}
                  {#if folder.share?.locked}
                    <StatusBadge tone="warn" label="Locked" />
                  {/if}
                </div>
                <p class="mt-1 truncate font-mono text-xs text-gray-500">{folder.path}</p>
              </div>
              <Button
                variant="secondary"
                size="sm"
                loading={deletingName === folder.name}
                disabled={deletingName === folder.name}
                aria-label={`Delete folder ${folder.name}`}
                on:click={() => deleteFolder(folder)}
              >
                Delete
              </Button>
            </div>

            <div class="grid grid-cols-2 gap-2 text-sm">
              <div>
                <div class="text-xs text-gray-500">Shared over</div>
                <div>
                  {protocolLabel(folder.share?.protocol || 'smb')}{folder.timeMachine
                    ? ' · Time Machine'
                    : ''}
                </div>
              </div>
              <div>
                <div class="text-xs text-gray-500">Versions</div>
                <div>{versionsLabel(folder)}</div>
              </div>
            </div>

            <div
              class="flex flex-wrap items-center justify-between gap-2 border-t border-naslos-border pt-3 text-xs text-gray-400"
            >
              <span class="truncate font-mono">{folder.dataset}</span>
              <span class="whitespace-nowrap font-mono">
                {folder.used || '0'} used · {folder.avail || '0'} free
              </span>
            </div>
          </article>
        {/each}
      </div>
    {/if}

    {#if advanced.length > 0}
      <section class="mt-10" aria-labelledby="advanced-datasets-title">
        <div class="mb-3 flex flex-wrap items-end justify-between gap-2">
          <div>
            <h2 id="advanced-datasets-title" class="text-xl font-bold">
              Other datasets (advanced)
            </h2>
            <p class="text-sm text-gray-400">
              Datasets without a folder share at their root. Manage them in Advanced mode.
            </p>
          </div>
          <Button href="/datasets" variant="secondary" size="sm">Open Datasets</Button>
        </div>
        <div class="space-y-2">
          {#each advanced as ds (ds.name)}
            <div
              class="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-naslos-border bg-naslos-dark p-3"
            >
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-2 font-medium">
                  <Icon name="database" size={16} />
                  <span class="truncate">{ds.name}</span>
                  <StatusBadge tone="neutral" label="Advanced" />
                </div>
                <div class="truncate font-mono text-xs text-gray-500">
                  {ds.mountpoint || '—'}
                </div>
              </div>
              <span class="whitespace-nowrap font-mono text-xs text-gray-400">
                {ds.used || '0'} used · {ds.avail || '0'} free
              </span>
            </div>
          {/each}
        </div>
      </section>
    {/if}
  </AsyncState>
</div>

{#if wizardOpen}
  <Modal open title="New folder" size="lg" onClose={closeWizard}>
    {#if formError}
      <div role="alert" class="callout callout-bad">{formError}</div>
    {/if}

    <p class="text-sm text-gray-400">
      A folder is a ZFS dataset, an SMB share, a permission preset and optional daily versions
      created together. If any step fails, Naslos undoes the steps it already made.
    </p>

    <fieldset>
      <legend class="label">What is it for?</legend>
      <div class="grid gap-2 sm:grid-cols-2">
        {#each PRESETS as choice (choice.id)}
          <button
            type="button"
            class="rounded-lg border p-3 text-left transition-colors {selectedPresetId === choice.id
              ? 'border-naslos-accent bg-naslos-primary/10'
              : 'border-naslos-border hover:border-naslos-accent'}"
            aria-pressed={selectedPresetId === choice.id ? 'true' : 'false'}
            on:click={() => applyPreset(choice)}
          >
            <span class="flex items-center gap-2 text-sm font-medium">
              <Icon name="folder" size={16} />
              {choice.label}
            </span>
            <span class="mt-1 block text-xs text-gray-400">{choice.detail}</span>
          </button>
        {/each}
      </div>
    </fieldset>

    <FormField
      label="Folder name"
      id="folder-name"
      required
      hint="Letters, numbers, '.', '_' or '-'."
      error={nameError}
    >
      <input
        id="folder-name"
        class="input w-full"
        autocomplete="off"
        spellcheck="false"
        bind:value={folderName}
        aria-describedby={describedBy('folder-name', !!nameError)}
        aria-invalid={nameError ? 'true' : undefined}
        on:input={() => {
          if (nameError) nameError = '';
        }}
      />
    </FormField>

    <FormField
      label="Storage pool"
      id="folder-pool"
      required
      hint={loadingPools ? 'Loading storage pools…' : 'The new folder becomes a dataset in this pool.'}
      error={poolsError}
    >
      <select
        id="folder-pool"
        class="input w-full"
        bind:value={pool}
        disabled={loadingPools || pools.length === 0}
        aria-describedby={describedBy('folder-pool', !!poolsError)}
        aria-invalid={poolsError ? 'true' : undefined}
      >
        {#if pools.length === 0}
          <option value="">{loadingPools ? 'Loading…' : 'No storage pool available'}</option>
        {/if}
        {#each pools as name (name)}
          <option value={name}>{name}</option>
        {/each}
      </select>
    </FormField>
    {#if poolsError}
      <div class="flex items-center justify-between gap-2">
        <span class="text-xs text-gray-400">The storage pool list could not be loaded.</span>
        <Button
          variant="secondary"
          size="sm"
          loading={loadingPools}
          disabled={loadingPools}
          on:click={() => loadPools(true)}
        >
          Retry
        </Button>
      </div>
    {/if}
    {#if !loadingPools && poolsLoaded && pools.length === 0 && !poolsError}
      <p class="text-sm text-gray-400">
        No storage pool exists yet. <a class="text-naslos-link underline" href="/pools">Create a pool</a>
        before making a folder.
      </p>
    {/if}

    <fieldset>
      <legend class="label">Who can access it?</legend>
      <div class="space-y-2">
        {#each PERMISSIONS as permission (permission.id)}
          <label
            class="flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border p-3"
          >
            <input
              type="radio"
              class="mt-1"
              name="folder-permission"
              value={permission.id}
              bind:group={preset}
            />
            <span>
              <span class="block text-sm font-medium">{permission.label}</span>
              <span class="block text-xs text-gray-400">{permission.detail}</span>
            </span>
          </label>
        {/each}
      </div>
    </fieldset>

    <fieldset class="space-y-2">
      <legend class="label">Options</legend>
      <label class="flex cursor-pointer items-start gap-3">
        <input type="checkbox" class="mt-1" bind:checked={keepVersions} />
        <span>
          <span class="block text-sm font-medium">Keep versions</span>
          <span class="block text-xs text-gray-400">
            Save a daily snapshot and keep the newest 7.
          </span>
        </span>
      </label>
      <label class="flex cursor-pointer items-start gap-3">
        <input type="checkbox" class="mt-1" bind:checked={timeMachine} />
        <span>
          <span class="block text-sm font-medium">Use for Time Machine</span>
          <span class="block text-xs text-gray-400">
            Mark the SMB share for Apple Time Machine backups.
          </span>
        </span>
      </label>
    </fieldset>

    <svelte:fragment slot="footer">
      <Button variant="secondary" disabled={saving} on:click={closeWizard}>Cancel</Button>
      <Button
        loading={saving}
        disabled={saving || loadingPools || pools.length === 0}
        on:click={createFolder}
      >
        Create folder
      </Button>
    </svelte:fragment>
  </Modal>
{/if}
