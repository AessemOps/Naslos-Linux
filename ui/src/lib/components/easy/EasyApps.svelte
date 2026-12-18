<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import AppIcon from '../AppIcon.svelte';
  import AsyncState from '../AsyncState.svelte';
  import Button from '../Button.svelte';
  import PageHeader from '../PageHeader.svelte';
  import StatusBadge from '../StatusBadge.svelte';
  import EasyAppInstallModal from './EasyAppInstallModal.svelte';

  interface CatalogEntry {
    name: string;
    displayName: string;
    description: string;
    category: string;
    icon: string;
    iconUrl: string;
    version: string;
    source: string;
    channel: string;
    channels?: string[];
  }

  // Curated household apps lead the grid when the catalog carries them; any
  // other catalog entry follows alphabetically so nothing becomes unreachable.
  const CURATED_APPS = [
    'jellyfin',
    'plex',
    'immich',
    'nextcloud',
    'home-assistant',
    'homeassistant',
    'audiobookshelf',
    'calibre-web',
    'paperless-ngx',
    'vaultwarden',
    'syncthing',
    'searxng',
    'radarr',
    'sonarr',
    'prowlarr',
    'qbittorrent',
    'bazarr',
    'seerr'
  ];

  let apps: CatalogEntry[] = [];
  let loading = true;
  let error = '';
  let installApp = '';
  let notice = '';

  function curatedRank(name: string): number {
    const index = CURATED_APPS.indexOf(name.toLowerCase());
    return index === -1 ? CURATED_APPS.length : index;
  }

  $: orderedApps = [...apps].sort((a, b) => {
    const rankDiff = curatedRank(a.name) - curatedRank(b.name);
    if (rankDiff !== 0) return rankDiff;
    return a.displayName.localeCompare(b.displayName);
  });

  async function loadCatalog() {
    loading = true;
    error = '';
    try {
      const data = await api<unknown>('/api/catalog');
      apps = Array.isArray(data) ? (data as CatalogEntry[]) : [];
    } catch (e) {
      apps = [];
      error =
        e instanceof ApiError && e.status === 403
          ? 'Only an administrator can install apps.'
          : 'Could not load the app catalog. Try again.';
    } finally {
      loading = false;
    }
  }

  function openInstall(name: string) {
    installErrorClear();
    installApp = name;
  }

  function installErrorClear() {
    notice = '';
  }

  function closeInstall() {
    installApp = '';
  }

  function onInstalled(event: CustomEvent<{ name: string; displayName: string }>) {
    notice = `Installing ${event.detail.displayName}…`;
    installApp = '';
  }

  onMount(loadCatalog);
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader
    title="Apps"
    subtitle="Install an app in one step. Recommended settings are applied for you."
  />

  {#if notice}
    <p role="status" class="callout callout-info">{notice}</p>
  {/if}

  <AsyncState
    {loading}
    {error}
    empty={!loading && apps.length === 0}
    loadingText="Loading apps..."
    emptyTitle="No apps available yet"
    emptyDetail="Add a chart source in Advanced mode, then refresh the catalog."
    emptyIcon="package"
    onRetry={loadCatalog}
  >
    <div class="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-3" data-testid="easy-apps-grid">
      {#each orderedApps as app (app.name)}
        <div class="card flex flex-col" data-testid="easy-app-card">
          <div class="flex items-start gap-4">
            <AppIcon icon={app.icon} iconUrl={app.iconUrl} alt={app.displayName} />
            <div class="min-w-0 flex-1">
              <h2 class="truncate text-lg font-bold">{app.displayName}</h2>
              <p class="mt-1 mb-2 line-clamp-2 text-sm text-gray-400">{app.description}</p>
              <div class="flex flex-wrap items-center gap-2">
                {#if app.category}
                  <StatusBadge state={app.category} label={app.category} tone="neutral" />
                {/if}
                {#if app.version}
                  <span class="text-xs text-gray-500">v{app.version}</span>
                {/if}
              </div>
            </div>
          </div>
          <div class="mt-4">
            <Button
              aria-label={`Install ${app.displayName}`}
              on:click={() => openInstall(app.name)}>Install</Button
            >
          </div>
        </div>
      {/each}
    </div>
  </AsyncState>
</div>

{#if installApp}
  <EasyAppInstallModal
    appName={installApp}
    on:close={closeInstall}
    on:installed={onInstalled}
  />
{/if}
