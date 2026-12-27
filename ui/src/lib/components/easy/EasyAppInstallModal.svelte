<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import {
    PRIVATE_EXPOSURE_HINT,
    applyExposureLevel,
    defaultExposureLevel,
    exposureChoices,
    privateExposureSupported,
    type ExposureLevel
  } from '$lib/easy/exposure';
  import {
    folderBlockReason,
    foldersFromDatasetsAndShares,
    type EasyFolder
  } from '$lib/easy/folders';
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
    schema?: { properties?: Record<string, any>; required?: string[] };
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
  let appEmpty = false;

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
  let unsafeConfirmed = false;
  let installing = false;
  let installError = '';

  $: privateSupported = privateExposureSupported(app?.exposure);
  $: exposureAuth = app?.exposure?.auth !== false;
  $: exposureTls = app?.exposure?.tls !== false;
  $: publicBlocked = !exposureAuth && !exposureTls;
  $: if (publicBlocked && level !== 'local') level = defaultExposureLevel(false);
  $: choices = exposureChoices(exposureAuth).map((choice) => {
    const bothOffHint = 'TLS and login are both off — this app stays on your home network';
    const privateDisabled = choice.id === 'private' && (!privateSupported || publicBlocked);
    const publicDisabled = choice.id === 'public' && publicBlocked;
    let hint = '';
    if (privateDisabled) {
      hint = publicBlocked ? bothOffHint : PRIVATE_EXPOSURE_HINT;
    } else if (publicDisabled) {
      hint = bothOffHint;
    }
    return { ...choice, disabled: privateDisabled || publicDisabled, hint };
  });
  $: unsafePublic = level === 'public' && (!exposureAuth || !exposureTls);
  $: editableFolders = folders.map((folder) => ({
    folder,
    reason: folderBlockReason(folder, appName)
  }));
  $: hasUnregistered = folders.some((folder) => !folder.registered);
  $: sharedSelected = folders.filter(
    (folder) => folder.shared && selectedFolders.includes(folder.registryName)
  );
  $: canInstall =
    !!app &&
    !installing &&
    !loadingApp &&
    !foldersLoading &&
    !domainsLoading &&
    !domainsError &&
    (!unsafePublic || unsafeConfirmed) &&
    (!app.privileged || privilegedConfirmed);

  function futureProofDefault(data: CatalogAppDetail): ExposureLevel {
    // Only a reported Private level is seeded as the default; a catalog
    // 'local' or 'public' level still defaults to Local in Easy mode. With
    // both auth and TLS off the app is locked to Local (no level).
    const bothOff = data.exposure?.auth === false && data.exposure?.tls === false;
    if (
      !bothOff &&
      privateExposureSupported(data.exposure) &&
      data.exposure?.level === 'private'
    ) {
      return 'private';
    }
    return defaultExposureLevel(false);
  }

  async function loadApp() {
    loadingApp = true;
    appError = '';
    appEmpty = false;
    unsafeConfirmed = false;
    try {
      const data = await api<CatalogAppDetail | null>(
        `/api/catalog/${encodeURIComponent(appName)}`
      );
      if (
        !data ||
        typeof data !== 'object' ||
        Array.isArray(data) ||
        typeof (data as CatalogAppDetail).name !== 'string' ||
        !(data as CatalogAppDetail).name
      ) {
        app = null;
        appEmpty = true;
        return;
      }
      app = data as CatalogAppDetail;
      level = futureProofDefault(app);
    } catch (e) {
      app = null;
      if (e instanceof ApiError && e.status === 404) {
        appEmpty = true;
        appError = '';
      } else {
        appError =
          e instanceof ApiError && e.status === 403
            ? 'Only an administrator can install apps.'
            : 'Could not load this app. Try again.';
      }
    } finally {
      loadingApp = false;
    }
  }

  async function loadFolders() {
    foldersLoading = true;
    foldersError = '';
    try {
      const [datasets, shares, registry] = await Promise.all([
        api<unknown>('/api/datasets'),
        api<unknown>('/api/shares'),
        api<unknown>('/api/datasets/registry')
      ]);
      folders = foldersFromDatasetsAndShares(datasets, shares, registry);
      selectedFolders = selectedFolders.filter((name) =>
        folders.some(
          (folder) => folder.registryName === name && !folderBlockReason(folder, appName)
        )
      );
    } catch {
      folders = [];
      selectedFolders = [];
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
    // Authelia is never published beyond the LAN, and never carries a D9
    // Private level alongside the forced localOnly flag.
    if (!exposure.tls && !exposure.auth) {
      const { level: _level, ...rest } = exposure;
      exposure = { ...rest, localOnly: true };
    }
    return exposure;
  }

  function buildValues(): Record<string, any> {
    const raw = app?.defaultValues;
    const values =
      raw && typeof raw === 'object' && !Array.isArray(raw) ? { ...raw } : {};
    if (!app || selectedFolders.length === 0) return values;
    // Mirror the Advanced wizard (AppInstallModal.svelte): Naslos datasets
    // are owned `10001:10000`, so when the app exposes PUID/PGID schema fields
    // still at their catalog default, switch them to the dataset owner.
    const props = app.schema?.properties ?? {};
    if (props.pgid && Number(values.pgid ?? 0) === Number(props.pgid.default ?? 0)) {
      values.pgid = 10000;
    }
    if (props.puid && Number(values.puid ?? 0) === Number(props.puid.default ?? 0)) {
      values.puid = 10001;
    }
    return values;
  }

  async function install() {
    if (!app || !canInstall) return;
    installing = true;
    installError = '';
    try {
      const data = await api<{ jobId?: string }>('/api/apps', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name: app.name || appName,
          values: buildValues(),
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
    empty={appEmpty}
    loadingText="Loading app..."
    emptyTitle="This app is no longer available in the catalog"
    emptyDetail="It may have been removed or the catalog changed. Close this dialog and refresh Apps."
    emptyIcon="package"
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
          Only datasets with an enabled, browseable SMB share rooted at them are listed as
          folders. Choose one or more, or leave this empty to install without a folder.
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
            A folder is a dataset with an SMB share rooted at it. Create one before installing
            apps that need a data folder.
          </p>
          <a class="mt-1 inline-flex text-sm text-naslos-link hover:underline" href="/shares"
            >Go to folders</a
          >
        {:else}
          <div class="space-y-2">
            {#each editableFolders as item (item.folder.dataset)}
              <label
                class="flex items-start gap-2 {item.reason ? 'cursor-not-allowed' : 'cursor-pointer'}"
              >
                <input
                  type="checkbox"
                  class="mt-1"
                  value={item.folder.registryName || item.folder.dataset}
                  bind:group={selectedFolders}
                  disabled={!!item.reason}
                />
                <span class="text-sm">
                  <span class="font-mono">{item.folder.share || item.folder.dataset}</span>
                  {#if item.folder.registered}
                    <span class="text-gray-400">
                      · app dataset <span class="font-mono">{item.folder.registryName}</span>
                      {#if item.folder.shared} (shared){/if}
                    </span>
                  {/if}
                  <span class="block text-xs text-gray-500">
                    {item.folder.dataset} · {item.folder.mountpoint}
                  </span>
                  {#if item.reason}
                    <span class="block text-xs text-amber-300">{item.reason}</span>
                  {/if}
                </span>
              </label>
            {/each}
          </div>
          {#if hasUnregistered}
            <p class="mt-1 text-xs text-gray-500">
              Register a folder for apps in
              <a class="text-naslos-link underline hover:no-underline" href="/datasets"
                >Advanced → Datasets</a
              >.
            </p>
          {/if}
          {#each sharedSelected as folder (folder.dataset)}
            <p role="alert" class="mt-1 text-xs text-amber-300">
              Folder <span class="font-mono">{folder.registryName}</span> is shared: every app
              attached to it can read and modify its data.
            </p>
          {/each}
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
                on:change={() => (unsafeConfirmed = false)}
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
                  {choice.description}{#if choice.disabled && choice.hint}
                    <span class="font-medium"> {choice.hint}</span>{/if}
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

      {#if unsafePublic}
        <div class="callout callout-bad mt-5">
          <p class="font-medium">This app will be exposed to the Internet without full protection</p>
          <p class="mt-1 text-xs">
            {#if !exposureAuth}Without Naslos login (auth is off).{/if}
            {#if !exposureTls}Without TLS (traffic is cleartext).{/if}
            Anything that can reach it can use its admin interface.
          </p>
          <label class="mt-2 flex items-start gap-2">
            <input type="checkbox" class="mt-1" bind:checked={unsafeConfirmed} />
            <span class="text-sm font-medium text-red-300">
              I understand this app is reachable on the Internet without
              {#if !exposureAuth}Naslos login{/if}{#if !exposureAuth && !exposureTls} and {/if}{#if !exposureTls}encryption{/if}.
            </span>
          </label>
        </div>
      {/if}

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
