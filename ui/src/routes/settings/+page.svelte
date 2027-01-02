<script lang="ts">
  import Button from '$lib/components/Button.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import ThemeToggle from '$lib/components/ThemeToggle.svelte';
  import { onMount } from 'svelte';
  import {
    identityLoaded,
    isAdmin,
    loadShell,
    rerunSetup,
    setupState
  } from '$lib/stores/shell';
  import { theme } from '$lib/stores/theme';

  let rerunning = false;
  let setupError = '';

  onMount(() => {
    void loadShell();
  });

  async function runSetupAgain() {
    if (rerunning) return;
    rerunning = true;
    setupError = '';
    try {
      // Once completed flips false the layout's admin redirect takes over.
      await rerunSetup();
    } catch (e) {
      setupError = e instanceof Error ? e.message : String(e);
    } finally {
      rerunning = false;
    }
  }

  // A directory of every configuration area. The Appearance panel above the
  // grid is the only non-navigating entry: the theme toggle applies in place.
  const sections = [
    { href: '/system', title: 'System', detail: 'Versions and upgrades', icon: 'arrow-up' },
    { href: '/users', title: 'Users', detail: 'Accounts, passwords and status', icon: 'user' },
    { href: '/groups', title: 'Groups', detail: 'Group membership', icon: 'users' },
    { href: '/shares', title: 'Shares', detail: 'SMB and NFS exports', icon: 'folder' },
    { href: '/notifications', title: 'Notifications', detail: 'ntfy alerts and thresholds', icon: 'bell' },
    { href: '/settings/network', title: 'Network', detail: 'Links, addressing, MTU and DNS', icon: 'network' },
    { href: '/settings/ups', title: 'UPS', detail: 'Network NUT client and shutdown policy', icon: 'battery' },
    { href: '/dns', title: 'Dynamic DNS', detail: 'Providers and records', icon: 'earth' },
    { href: '/domains', title: 'Domains & TLS', detail: 'Base domains and certificates', icon: 'lock' },
    { href: '/pools', title: 'Pools', detail: 'ZFS pools and datasets', icon: 'database' },
    { href: '/disks', title: 'Disks', detail: 'Devices and pool creation', icon: 'hard-drive' },
    { href: '/disks/health', title: 'Disk Health', detail: 'SMART and vdev health', icon: 'heart-pulse' },
    { href: '/replication', title: 'Replication', detail: 'Local dataset copies', icon: 'copy' },
    { href: '/backups', title: 'Backups', detail: 'Buddy peers and schedules', icon: 'cloud' },
    { href: '/apps', title: 'Apps', detail: 'Catalog, installs and exposure', icon: 'puzzle' },
    { href: '/vms', title: 'Virtual Machines', detail: 'QEMU guests and consoles', icon: 'monitor' },
    { href: '/datasets', title: 'Datasets', detail: 'Datasets apps may mount', icon: 'folder-tree' },
    { href: '/settings/mcp', title: 'MCP', detail: 'AI assistant access and tokens', icon: 'bot' },
    { href: '/settings/share-links', title: 'Share links', detail: 'Download-only links and public reach', icon: 'link' },
    { href: '/settings/ai', title: 'Model connections', detail: 'OpenAI-compatible providers for search and answers', icon: 'bot' },
    { href: '/audit', title: 'Audit Log', detail: 'Hash-chained activity log and integrity verification', icon: 'lock' },
    { href: '/terminal', title: 'Terminal', detail: 'Pod logs and shells', icon: 'keyboard' }
  ];
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader title="Settings" subtitle="Every configuration area in one place." />

  <section class="card mb-6 flex flex-wrap items-center justify-between gap-4" aria-labelledby="settings-appearance">
    <div class="flex min-w-0 flex-1 items-center gap-4">
      <div
        class="flex h-12 w-12 shrink-0 items-center justify-center rounded-full border border-naslos-border bg-naslos-dark text-gray-400"
        aria-hidden="true"
      >
        <Icon name={$theme === 'light' ? 'sun' : 'moon'} size={24} />
      </div>
      <div class="min-w-0">
        <h2 id="settings-appearance" class="font-bold">Appearance</h2>
        <p class="mt-0.5 text-sm text-gray-400">
          Theme: {$theme === 'light' ? 'Light' : 'Dark'}. The choice is remembered on this
          browser; new visitors start from the system preference.
        </p>
      </div>
    </div>
    <ThemeToggle />
  </section>

  <section class="card mb-6 flex flex-wrap items-center justify-between gap-4" aria-labelledby="settings-setup">
    <div class="flex min-w-0 flex-1 items-center gap-4">
      <div
        class="flex h-12 w-12 shrink-0 items-center justify-center rounded-full border border-naslos-border bg-naslos-dark text-gray-400"
        aria-hidden="true"
      >
        <Icon name="compass" size={24} />
      </div>
      <div class="min-w-0">
        <h2 id="settings-setup" class="font-bold">First-time setup</h2>
        <p class="mt-0.5 text-sm text-gray-400">
          {#if $setupState?.completed}
            Setup is complete. Run it again to revisit storage, folders and household defaults.
          {:else if $setupState}
            Setup is in progress. Continue or skip it from the setup page.
          {:else}
            Check or re-run the guided first-time setup.
          {/if}
        </p>
        {#if setupError}
          <p role="alert" class="mt-1 text-sm text-red-300">{setupError}</p>
        {/if}
      </div>
    </div>
    {#if $identityLoaded && $isAdmin}
      <Button variant="secondary" loading={rerunning} disabled={rerunning} on:click={runSetupAgain}>
        Run setup again
      </Button>
    {:else if $identityLoaded}
      <p class="text-sm text-gray-400">Only an administrator can re-run setup.</p>
    {/if}
  </section>

  <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
    {#each sections as section (section.href)}
      <a
        href={section.href}
        class="card flex items-start gap-4 transition-colors hover:border-naslos-accent"
      >
        <div
          class="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg border border-naslos-border bg-naslos-dark text-gray-400"
          aria-hidden="true"
        >
          <Icon name={section.icon} size={20} />
        </div>
        <div class="min-w-0">
          <h2 class="font-bold">{section.title}</h2>
          <p class="mt-1 text-sm text-gray-400">{section.detail}</p>
        </div>
      </a>
    {/each}
  </div>
</div>
