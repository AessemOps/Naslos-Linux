<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import {
    EXPOSURE_CHOICES,
    PRIVATE_EXPOSURE_HINT,
    applyExposureLevel,
    defaultExposureLevel,
    privateExposureSupported,
    type ExposureLevel
  } from '$lib/easy/exposure';
  import { foldersFromDatasetsAndShares, type EasyFolder } from '$lib/easy/folders';
  import { trackAppJob } from '$lib/stores/appJobs';
  import AppIcon from '../AppIcon.svelte';
  import AsyncState from '../AsyncState.svelte';
  import Button from '../Button.svelte';
  import Modal from '../Modal.svelte';

  interface CatalogAppDetail {
    name: string;
    displayName: string;
    description: string;
    icon: string;
    iconUrl: string;
    version: string;
    source: string;
    channel: string;
    chart: string;
    chartPath: string;
    defaultValues?: Record<string, any>;
    services?: { name: string; port: number; scheme: string }[];
    exposure?: Record<string, any>;
    privileged?: boolean;
  }

  export let appName: string;

  const dispatch = createEventDispatcher();

  let app: CatalogAppDetail | null = null;
  let loadingApp = true;
  let appError = '';

  let foldersLoading = true;
  let foldersError = '';
  let folders: EasyFolder[] = [];
  let selectedFolders: string[] = [];

  let domainsLoading = true;
  let domainsError = '';
  let baseDomain = '';
  let ssoDomains: string[] = [];

  let level: ExposureLevel = defaultExposureLevel(false);
  let privilegedConfirmed = false;
  let installing = false;
  let installError = '';

  $: privateSupported = privateExposureSupported(app?.exposure);
  $: choices = EXPOSURE_CHOICES.map((choice) => ({
    ...choice,
    disabled: choice.id === 'private' && !privateSupported
  }));
  $: canInstall =
    !!app &&
    !installing &&
    !loadingApp &&
    !foldersLoading &&
    !domainsLoading &&
    !domainsError &&
    (!app.privileged || privilegedConfirmed);

  function futureProofDefault(data: CatalogAppDetail): ExposureLevel {
    const fallback = defaultExposureLevel(false);
    if (!privateExposureSupported(data.exposure)) return fallback;
    const reported = data.exposure?.level;
    if (reported === 'local' || reported === 'private' || reported === 'public') {
      return reported;
    }
    return fallback;
  }

  async function loadApp() {
    loadingApp = true;
    appError = '';
    try {
      const data = await api<CatalogAppDetail>(`/api/catalog/${encodeURIComponent(appName)}`);
      if (!data || typeof data !== 'object') throw new Error('unexpected catalog response');
      app = data;
      level = futureProofDefault(data);
    } catch (e) {
      app = null;
      appError =
        e instanceof ApiError && e.status === 403
          ? 'Only an administrator can install apps.'
          : 'Could not load this app. Try again.';
    } finally {
      loadingApp = false;
    }
  }

  async function loadFolders() {
    foldersLoading = true;
    foldersError = '';
    try {
      const [datasets, shares] = await Promise.all([
        api<unknown>('/api/datasets'),
        api<unknown>('/api/shares')
      ]);
      folders = foldersFromDatasetsAndShares(datasets, shares);
      selectedFolders = selectedFolders.filter((name) =>
        folders.some((folder) => folder.name === name)
      );
    } catch {
      folders = [];
      foldersError = 'Could not load your folders. Try again.';
    } finally {
      foldersLoading = false;
    }
  }

  async function loadDomains() {
    domainsLoading = true;
    domainsError = '';
    try {
      const data = await api<{
        baseDomain?: string;
        domains?: Array<{ baseDomain?: string }>;
        selectableDomains?: string[];
        ssoDomains?: string[];
      }>('/api/domains');
      baseDomain =
        data?.baseDomain ||
        (Array.isArray(data?.selectableDomains) ? data.selectableDomains[0] : '') ||
        (Array.isArray(data?.domains) ? data.domains[0]?.baseDomain || '' : '');
      ssoDomains =
        Array.isArray(data?.ssoDomains) && data.ssoDomains.length > 0
          ? data.ssoDomains
          : baseDomain
            ? [baseDomain]
            : [];
    } catch {
      baseDomain = '';
      ssoDomains = [];
      domainsError = 'Domains are unavailable. Try again.';
    } finally {
      domainsLoading = false;
    }
  }

  function buildExposure() {
    const defaults = app?.exposure ?? {};
    const base = {
      subdomain:
        typeof defaults.subdomain === 'string' && defaults.subdomain
          ? defaults.subdomain
          : app?.name || appName,
      tls: defaults.tls ?? true,
      auth: defaults.auth ?? true,
      localOnly: false,
      internet: defaults.internet ?? true,
      service: app?.services?.[0]?.name,
      port: app?.services?.[0]?.port,
      scheme: app?.services?.[0]?.scheme || 'http'
    };
    let exposure = applyExposureLevel(level, base);
    // Mirror the advanced wizard's fail-safe: an app with neither TLS nor
    // Authelia is never published beyond the LAN.
    if (!exposure.tls && !exposure.auth) {
      exposure = { ...exposure, localOnly: true };
    }
    return exposure;
  }

  async function install() {
    if (!app || !canInstall) return;
    installing = true;
    installError = '';
    try {
      const values =
        app.defaultValues && typeof app.defaultValues === 'object' && !Array.isArray(app.defaultValues)
          ? app.defaultValues
          : {};
      const data = await api<{ jobId?: string }>('/api/apps', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name: app.name || appName,
          values,
          exposure: buildExposure(),
          baseDomain,
          confirmed: true,
          privilegedConfirmed: app.privileged ? privilegedConfirmed : false,
          datasets: selectedFolders,
          pool: '',
          env: []
        })
      });
      if (data?.jobId) trackAppJob(data.jobId);
      dispatch('installed', {
        name: app.name || appName,
        displayName: app.displayName || app.name || appName
      });
      dispatch('close');
    } catch (e) {
      installError =
        e instanceof ApiError ? e.message : 'Could not start the install. Try again.';
    } finally {
      installing = false;
    }
  }

  onMount(() => {
    void Promise.all([loadApp(), loadFolders(), loadDomains()]);
  });
</script>

<Modal
  title={app ? `Install ${app.displayName}` : 'Install app'}
  size="lg"
  onClose={() => dispatch('close')}
>
  <AsyncState
    loading={loadingApp}
    error={appError}
    loadingText="Loading app..."
    onRetry={loadApp}
  >
    {#if app}
      {#if installError}
        <p role="alert" class="callout callout-bad">{installError}</p>
      {/if}

      <div class="flex items-start gap-4">
        <AppIcon icon={app.icon} iconUrl={app.iconUrl} alt={app.displayName} />
        <div class="min-w-0">
          <p class="text-sm text-gray-400">{app.description}</p>
          <p class="mt-1 text-xs text-gray-500">
            Recommended settings from the catalog are applied automatically.
          </p>
        </div>
      </div>

      <fieldset class="mt-5">
        <legend class="label">Folder for this app's data</legend>
        <p class="mb-2 text-xs text-gray-500">
          Only datasets shared over SMB are listed as folders. Choose one or more, or leave this
          empty to install without a folder.
        </p>
        {#if foldersError}
          <p role="alert" class="text-sm text-red-300">{foldersError}</p>
          <div class="mt-2">
            <Button variant="secondary" size="sm" on:click={loadFolders}>Retry folders</Button>
          </div>
        {:else if foldersLoading}
          <p role="status" aria-busy="true" class="text-sm text-gray-400">Loading folders…</p>
        {:else if folders.length === 0}
          <p class="text-sm text-gray-400">No folders yet.</p>
          <p class="mt-1 text-xs text-gray-500">
            A folder is a dataset with an SMB share. Create one before installing apps that need a
            data folder.
          </p>
          <a class="mt-1 inline-flex text-sm text-naslos-link hover:underline" href="/shares"
            >Go to folders</a
          >
        {:else}
          <div class="space-y-2">
            {#each folders as folder (folder.name)}
              <label class="flex items-start gap-2">
                <input
                  type="checkbox"
                  class="mt-1"
                  value={folder.name}
                  bind:group={selectedFolders}
                />
                <span class="text-sm">
                  <span class="font-mono">{folder.name}</span>
                  {#if folder.mountpoint}
                    <span class="block text-xs text-gray-500">{folder.mountpoint}</span>
                  {/if}
                </span>
              </label>
            {/each}
          </div>
        {/if}
      </fieldset>

      <fieldset class="mt-5">
        <legend class="label">Who can use this app?</legend>
        <div class="space-y-2">
          {#each choices as choice (choice.id)}
            <label
              class="flex items-start gap-3 {choice.disabled
                ? 'cursor-not-allowed'
                : 'cursor-pointer'}"
            >
              <input
                type="radio"
                name="easy-exposure"
                class="mt-1"
                value={choice.id}
                bind:group={level}
                disabled={choice.disabled}
                aria-describedby={choice.disabled ? `easy-exposure-${choice.id}-hint` : undefined}
              />
              <span>
                <span
                  class="block text-sm font-medium {choice.disabled ? 'text-gray-400' : ''}"
                  >{choice.label}</span
                >
                <span
                  id={`easy-exposure-${choice.id}-hint`}
                  class="block text-xs text-gray-400"
                >
                  {choice.description}{#if choice.disabled}
                    <span class="font-medium"> {PRIVATE_EXPOSURE_HINT}</span>{/if}
                </span>
              </span>
            </label>
          {/each}
        </div>
        {#if domainsError}
          <p role="alert" class="mt-2 text-xs text-red-300">{domainsError}</p>
          <div class="mt-2">
            <Button variant="secondary" size="sm" on:click={loadDomains}>Retry domains</Button>
          </div>
        {:else if domainsLoading}
          <p role="status" aria-busy="true" class="mt-2 text-xs text-gray-400">
            Checking your domain…
          </p>
        {:else if !baseDomain}
          <p class="mt-2 text-xs text-gray-500">
            No base domain is configured, so the app will not get a public address until one is
            added.
          </p>
        {/if}
      </fieldset>

      {#if app.privileged}
        <div class="callout callout-warn mt-5">
          <p class="text-sm font-medium">This app asks for privileged access</p>
          <p class="mt-1 text-xs text-gray-400">
            It runs in the privileged app namespace and may access the host.
          </p>
          <label class="mt-2 flex items-start gap-2">
            <input type="checkbox" class="mt-1" bind:checked={privilegedConfirmed} />
            <span class="text-sm">I understand this app runs privileged and may access the host.</span>
          </label>
        </div>
      {/if}
    {/if}
  </AsyncState>

  <svelte:fragment slot="footer">
    <Button variant="secondary" on:click={() => dispatch('close')}>Cancel</Button>
    {#if app}
      <Button loading={installing} disabled={!canInstall} on:click={install}>
        Install {app.displayName}
      </Button>
    {/if}
  </svelte:fragment>
</Modal>
