<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { filterStarterPacks, type StarterPackView } from '$lib/easy/starterPacks';
  import AppIcon from '../AppIcon.svelte';
  import AsyncState from '../AsyncState.svelte';
  import Button from '../Button.svelte';
  import EasyAppInstallModal from '../easy/EasyAppInstallModal.svelte';
  import StepActions from './StepActions.svelte';

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void }>();

  let loading = true;
  let error = '';
  let installedError = '';
  let installedLoading = false;
  let packs: StarterPackView[] = [];
  let installed = new Set<string>();
  let installApp = '';
  let notice = '';

  function applyInstalled(installedList: unknown) {
    installed = new Set(
      (Array.isArray(installedList) ? installedList : [])
        .map((entry) => entry?.name ?? '')
        .filter(Boolean)
    );
  }

  async function loadInstalled() {
    installedLoading = true;
    try {
      const installedList = await api<Array<{ name?: string }>>('/api/apps');
      applyInstalled(installedList);
      installedError = '';
    } catch (e) {
      installedError =
        e instanceof ApiError && e.status === 403
          ? 'Only an administrator can check installed apps.'
          : 'Could not check which apps are already installed. Retry before installing.';
    } finally {
      installedLoading = false;
    }
  }

  async function load() {
    loading = true;
    error = '';
    installedError = '';
    installedLoading = true;
    const [catalogResult, installedResult] = await Promise.allSettled([
      api<unknown>('/api/catalog'),
      api<Array<{ name?: string }>>('/api/apps')
    ]);
    if (catalogResult.status === 'fulfilled') {
      packs = filterStarterPacks(catalogResult.value);
    } else {
      packs = [];
      const e = catalogResult.reason;
      error =
        e instanceof ApiError && e.status === 403
          ? 'Only an administrator can install apps.'
          : 'Could not load the app catalog. Try again.';
    }
    if (installedResult.status === 'fulfilled') {
      applyInstalled(installedResult.value);
      installedError = '';
    } else {
      installed = new Set();
      installedError = 'Could not check which apps are already installed. Retry before installing.';
    }
    installedLoading = false;
    loading = false;
  }

  function openInstall(name: string) {
    notice = '';
    installApp = name;
  }

  function closeInstall() {
    installApp = '';
  }

  function onInstalled(event: CustomEvent<{ name: string; displayName: string }>) {
    notice = `Installing ${event.detail.displayName}… It will appear in Apps when it is ready.`;
    installed = new Set([...installed, event.detail.name]);
    installApp = '';
  }

  onMount(load);
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Pick a starter pack for your household. Only apps that exist in the live catalog right now are
    shown, and installing one uses the recommended settings you can change later.
  </p>

  {#if notice}
    <p role="status" class="callout callout-info mb-4">{notice}</p>
  {/if}
  {#if installedError}
    <div
      role="alert"
      class="callout callout-warn mb-4 flex flex-wrap items-center justify-between gap-2"
      data-testid="setup-apps-installed-error"
    >
      <span>{installedError}</span>
      <Button
        variant="secondary"
        size="sm"
        loading={installedLoading}
        disabled={installedLoading}
        on:click={loadInstalled}>Retry installed apps</Button
      >
    </div>
  {/if}

  <AsyncState
    {loading}
    {error}
    empty={!loading && packs.length === 0}
    loadingText="Loading the app catalog…"
    emptyTitle="No starter apps are available yet"
    emptyDetail="Add a chart source in Advanced mode, then refresh the catalog."
    emptyIcon="package"
    onRetry={load}
  >
    <div class="space-y-5" data-testid="setup-starter-packs">
      {#each packs as pack (pack.id)}
        <section class="card" aria-labelledby={`setup-pack-${pack.id}`} data-testid={`setup-pack-${pack.id}`}>
          <h3 id={`setup-pack-${pack.id}`} class="text-lg font-bold">{pack.title}</h3>
          <p class="mt-1 text-sm text-gray-400">{pack.description}</p>
          <ul class="mt-3 space-y-2">
            {#each pack.apps as app (app.name)}
              <li class="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-naslos-border bg-naslos-dark p-3">
                <div class="flex min-w-0 items-start gap-3">
                  <AppIcon icon={app.icon} iconUrl={app.iconUrl} alt={app.displayName} />
                  <div class="min-w-0">
                    <p class="truncate font-medium">{app.displayName}</p>
                    <p class="line-clamp-2 text-xs text-gray-400">{app.description}</p>
                    {#if app.version}
                      <p class="mt-1 text-xs text-gray-500">v{app.version}</p>
                    {/if}
                  </div>
                </div>
                {#if installed.has(app.name)}
                  <span class="badge badge-ok">Installed</span>
                {:else}
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={installedLoading || Boolean(installedError)}
                    aria-label={`Install ${app.displayName}`}
                    on:click={() => openInstall(app.name)}>Install</Button
                  >
                {/if}
              </li>
            {/each}
          </ul>
        </section>
      {/each}
    </div>
  </AsyncState>

  <StepActions
    skippable
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>

{#if installApp}
  <EasyAppInstallModal appName={installApp} on:close={closeInstall} on:installed={onInstalled} />
{/if}
