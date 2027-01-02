<script lang="ts">
  import { goto } from '$app/navigation';
  import { onDestroy, onMount, tick } from 'svelte';
  import { hasPrivilegedView, identityLoaded, isAdmin } from '$lib/stores/shell';

  interface CommandEntry {
    label: string;
    detail: string;
    path: string;
    keywords: string;
    /** Visible to admins, operators, and read-only viewers (hidden from baseline users). */
    privileged?: boolean;
    /** Visible to admins only. */
    adminOnly?: boolean;
  }

  const allCommands: CommandEntry[] = [
    { label: 'Dashboard', detail: 'System overview and health', path: '/', keywords: 'home status overview' },
    { label: 'Reports', detail: 'Historical metrics, CSV export & Prometheus', path: '/reports', keywords: 'metrics charts csv prometheus', privileged: true },
    { label: 'Files', detail: 'Browse, upload and manage files', path: '/files', keywords: 'browser folders download' },
    { label: 'Search', detail: 'Full-text and cited search', path: '/search', keywords: 'ask rag index' },
    { label: 'Account', detail: 'Password and preferences', path: '/account', keywords: 'profile password theme' },
    { label: 'Pools', detail: 'ZFS storage pools and scrubs', path: '/pools', keywords: 'zfs storage raidz', privileged: true },
    { label: 'Datasets', detail: 'ZFS datasets, snapshots and quotas', path: '/datasets', keywords: 'zfs snapshots encryption', privileged: true },
    { label: 'Disks', detail: 'Block devices and pool creation', path: '/disks', keywords: 'drives nvme sata', privileged: true },
    { label: 'Disk Health', detail: 'SMART metrics and self-tests', path: '/disks/health', keywords: 'smart temperature', privileged: true },
    { label: 'Replication', detail: 'Local dataset replication jobs', path: '/replication', keywords: 'zfs send receive', privileged: true },
    { label: 'Shares', detail: 'SMB and NFS shares and status', path: '/shares', keywords: 'smb nfs samba cifs', privileged: true },
    { label: 'Apps', detail: 'Catalog, installed apps and exposure', path: '/apps', keywords: 'helm containers catalog', privileged: true },
    { label: 'Virtual Machines', detail: 'QEMU VMs and VNC consoles', path: '/vms', keywords: 'kvm qemu vnc', privileged: true },
    { label: 'Backups', detail: 'Buddy Backup peers and schedules', path: '/backups', keywords: 'buddy restore peers', privileged: true },
    { label: 'Cloud Backup', detail: 'S3 / cloud destinations and jobs', path: '/backups/cloud', keywords: 's3 r2 b2 cloud', privileged: true },
    { label: 'Domains & TLS', detail: 'Base domains and ACME certificates', path: '/domains', keywords: 'acme tls cert', privileged: true },
    { label: 'Dynamic DNS', detail: 'DDNS providers and records', path: '/dns', keywords: 'ddns cloudflare ovh', privileged: true },
    { label: 'Remote Access', detail: 'NetBird mesh VPN', path: '/remote-access', keywords: 'vpn netbird', privileged: true },
    { label: 'Users', detail: 'LDAP user accounts', path: '/users', keywords: 'ldap identity accounts', adminOnly: true },
    { label: 'Groups', detail: 'LDAP groups and roles', path: '/groups', keywords: 'rbac roles groups', adminOnly: true },
    { label: 'Notifications', detail: 'ntfy, webhook, SMTP and syslog alerts', path: '/notifications', keywords: 'alerts email webhook', adminOnly: true },
    { label: 'System', detail: 'Versions, upgrades, reboot and shutdown', path: '/system', keywords: 'upgrade reboot shutdown config', privileged: true },
    { label: 'Audit Log', detail: 'Hash-chained audit trail and verification', path: '/audit', keywords: 'audit verify log', adminOnly: true },
    { label: 'Terminal & Logs', detail: 'Web shell and live service logs', path: '/terminal', keywords: 'shell bash logs pods', adminOnly: true },
    { label: 'Settings', detail: 'All configuration areas', path: '/settings', keywords: 'network ups mcp ai', privileged: true }
  ];

  let open = false;
  let query = '';
  let selectedIndex = 0;
  let inputEl: HTMLInputElement | null = null;

  $: available = allCommands.filter((c) => {
    if (!$identityLoaded) return !c.adminOnly && !c.privileged;
    if (c.adminOnly) return $isAdmin;
    if (c.privileged) return $hasPrivilegedView;
    return true;
  });
  $: filtered = query.trim()
    ? available.filter((c) => {
        const q = query.trim().toLowerCase();
        return (
          c.label.toLowerCase().includes(q) ||
          c.detail.toLowerCase().includes(q) ||
          c.keywords.toLowerCase().includes(q) ||
          c.path.toLowerCase().includes(q)
        );
      })
    : available;
  $: if (selectedIndex >= filtered.length) selectedIndex = Math.max(0, filtered.length - 1);

  async function openPalette() {
    open = true;
    query = '';
    selectedIndex = 0;
    await tick();
    inputEl?.focus();
  }

  function closePalette() {
    open = false;
  }

  function select(entry: CommandEntry) {
    open = false;
    void goto(entry.path);
  }

  function onGlobalKeydown(event: KeyboardEvent) {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
      event.preventDefault();
      if (open) {
        closePalette();
      } else {
        void openPalette();
      }
    } else if (open && event.key === 'Escape') {
      event.preventDefault();
      closePalette();
    }
  }

  function onInputKeydown(event: KeyboardEvent) {
    if (event.key === 'ArrowDown') {
      event.preventDefault();
      if (filtered.length > 0) selectedIndex = (selectedIndex + 1) % filtered.length;
    } else if (event.key === 'ArrowUp') {
      event.preventDefault();
      if (filtered.length > 0) selectedIndex = (selectedIndex - 1 + filtered.length) % filtered.length;
    } else if (event.key === 'Enter' && filtered[selectedIndex]) {
      event.preventDefault();
      select(filtered[selectedIndex]);
    }
  }

  onMount(() => {
    window.addEventListener('keydown', onGlobalKeydown);
  });

  onDestroy(() => {
    if (typeof window !== 'undefined') {
      window.removeEventListener('keydown', onGlobalKeydown);
    }
  });
</script>

{#if open}
  <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
  <div
    class="fixed inset-0 z-50 flex items-start justify-center bg-black/60 p-4 pt-20"
    role="dialog"
    aria-modal="true"
    aria-label="Command palette"
    tabindex="-1"
    on:click|self={closePalette}
  >
    <div class="w-full max-w-lg overflow-hidden rounded-xl border border-naslos-border bg-naslos-surface shadow-2xl">
      <div class="border-b border-naslos-border p-3">
        <input
          bind:this={inputEl}
          type="search"
          class="input w-full"
          placeholder="Jump to page… (Esc to close)"
          aria-label="Search Naslos pages"
          bind:value={query}
          on:keydown={onInputKeydown}
        />
      </div>
      <ul class="max-h-80 overflow-y-auto p-2" role="listbox" aria-label="Matching pages">
        {#if filtered.length === 0}
          <li class="px-3 py-4 text-center text-sm text-gray-400">No matching pages.</li>
        {:else}
          {#each filtered as entry, idx (entry.path)}
            <li role="option" aria-selected={idx === selectedIndex}>
              <button
                type="button"
                class="flex w-full items-center justify-between rounded-lg px-3 py-2 text-left text-sm transition-colors {idx === selectedIndex
                  ? 'bg-naslos-primary/20 text-naslos-strong'
                  : 'text-gray-200 hover:bg-naslos-dark/60'}"
                on:mouseenter={() => (selectedIndex = idx)}
                on:click={() => select(entry)}
              >
                <span class="font-medium">{entry.label}</span>
                <span class="text-xs text-gray-400">{entry.detail}</span>
              </button>
            </li>
          {/each}
        {/if}
      </ul>
    </div>
  </div>
{/if}
