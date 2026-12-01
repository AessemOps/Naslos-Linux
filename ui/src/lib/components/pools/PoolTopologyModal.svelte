<script lang="ts">
  // Pool topology actions that are not "add a new vdev": RAIDZ expansion, a hot
  // spare, and a mirrored special (metadata) vdev. Every action states its
  // irreversibility before the button is pressed, and a changed selection
  // clears the typed confirmation.
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import { formatBytes } from '$lib/format';

  interface Disk {
    device: string;
    size: number;
    type?: string;
    inPool?: string;
    signatures?: string[];
  }

  export let poolName = '';
  export let mode: 'expand' | 'spare' | 'special' | 'log' = 'expand';
  /// The pool's top-level RAIDZ vdevs, from the health response.
  export let raidzVdevs: string[] = [];
  /// The pool's data-vdev failure tolerance (0 for a stripe).
  export let dataTolerance = 0;
  export let hasSpecial = false;
  export let onClose: () => void;
  export let onDone: () => void;

  let disks: Disk[] = [];
  let disksLoading = true;
  let disksError = '';
  let selected: string[] = [];
  let vdev = '';
  let confirm = '';
  let saving = false;
  let error = '';

  $: needed = mode === 'special' ? 2 : 1;
  $: title =
    mode === 'expand'
      ? `Expand RAIDZ vdev by one disk`
      : mode === 'spare'
        ? `Add a hot spare`
        : mode === 'log'
          ? `Add a separate log (SLOG) vdev`
          : `Add a mirrored special vdev`;

  async function loadDisks() {
    disksLoading = true;
    disksError = '';
    disks = [];
    selected = [];
    try {
      const data = await api<Disk[]>('/api/disks');
      disks = Array.isArray(data) ? data : [];
      if (mode === 'expand' && raidzVdevs.length === 1) vdev = raidzVdevs[0];
    } catch (e) {
      disksError =
        e instanceof ApiError ? `Failed to list disks (HTTP ${e.status})` : 'Failed to connect to the API';
    } finally {
      disksLoading = false;
    }
  }

  function isZfsMember(device: string): boolean {
    const sigs = disks.find((d) => d.device === device)?.signatures ?? [];
    return sigs.includes('zfs') || sigs.includes('zfs_member');
  }

  function usable(disk: Disk): boolean {
    return !disk.inPool && !isZfsMember(disk.device);
  }

  function toggle(device: string) {
    if (mode === 'special') {
      selected = selected.includes(device)
        ? selected.filter((d) => d !== device)
        : [...selected.filter((d) => d !== device), device].slice(-2);
    } else {
      selected = selected.includes(device) ? [] : [device];
    }
    confirm = '';
  }

  // The data vdevs of a RAIDZ2/3 pool tolerate more failures than a two-disk
  // special mirror, so its loss would lose the pool sooner than the data.
  $: specialNeedsConfirm = mode === 'special' && dataTolerance > 1;

  async function submit() {
    saving = true;
    error = '';
    try {
      if (mode === 'expand') {
        await api(`/api/volumes/zfs/${encodeURIComponent(poolName)}/raidz/expand`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ vdev, disk: selected[0], confirm: selected[0] })
        });
      } else if (mode === 'spare') {
        await api(`/api/volumes/zfs/${encodeURIComponent(poolName)}/spares`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ disk: selected[0] })
        });
      } else if (mode === 'log') {
        await api(`/api/volumes/zfs/${encodeURIComponent(poolName)}/log`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ disk: selected[0] })
        });
      } else {
        await api(`/api/volumes/zfs/${encodeURIComponent(poolName)}/special`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ disks: selected, confirm })
        });
      }
      onDone();
    } catch (e) {
      error =
        e instanceof ApiError ? e.message : 'Could not change the pool. Check the API connection.';
    } finally {
      saving = false;
    }
  }

  $: canSubmit =
    selected.length === needed &&
    !(specialNeedsConfirm && confirm !== poolName) &&
    !(mode === 'expand' && !vdev);

  onMount(loadDisks);
</script>

<Modal title={title} size="lg" {onClose}>
  {#if mode === 'expand'}
    <div role="alert" class="callout callout-warn">
      A RAIDZ vdev cannot shrink again:
      <code class="font-mono text-xs">zpool detach</code> is refused for a RAIDZ
      expansion. The disk is added permanently and the pool reflows in the
      background for hours or days. Take a backup first.
    </div>
  {:else if mode === 'spare'}
    <div role="alert" class="callout callout-warn">
      The siderolabs/zfs extension ships the ZED binary but starts no ZED
      service. A hot spare is <strong>NOT activated automatically</strong> when a
      disk fails. After a
      failure, replace the failed disk by hand with
      <code class="font-mono text-xs">zpool replace &lt;pool&gt; &lt;failed&gt; &lt;spare&gt;</code>.
    </div>
  {:else if mode === 'log'}
    <div role="alert" class="callout callout-warn">
      A separate log (SLOG/ZIL) absorbs synchronous writes. Losing it costs
      write performance, not data: ZFS falls back to the pool's main vdevs. A
      pool has <strong>only one</strong> logs group, and a mirrored log is
      replaced with <code class="font-mono text-xs">zpool replace</code>, never
      removed wholesale.
    </div>
  {:else}
    <div role="alert" class="callout callout-bad">
      A special (metadata) vdev cannot be removed from a RAIDZ pool, and losing
      it loses the whole pool. It must be a mirror of exactly two disks.
      {#if specialNeedsConfirm}
        This pool's data vdevs tolerate more failures than a two-disk mirror;
        losing the special mirror loses the pool. Type the pool name to confirm.
      {/if}
    </div>
  {/if}

  {#if mode === 'expand'}
    <FormField label="RAIDZ vdev" id="topology-vdev" required>
      <select id="topology-vdev" class="input w-full" bind:value={vdev}>
        <option value="">Select a RAIDZ vdev…</option>
        {#each raidzVdevs as name (name)}
          <option value={name}>{name}</option>
        {/each}
      </select>
    </FormField>
    {#if raidzVdevs.length === 0}
      <p class="text-sm text-amber-300">
        This pool has no RAIDZ vdev. Expansion only widens an existing RAIDZ
        group.
      </p>
    {/if}
  {/if}

  <AsyncState
    loading={disksLoading}
    error={disksError}
    empty={disks.length === 0}
    loadingText="Loading disks…"
    emptyTitle="No disks detected."
    emptyDetail="No whole disks were reported by the node."
    emptyIcon="hard-drive"
    onRetry={loadDisks}
  >
    <div class="space-y-2">
      {#each disks as disk (disk.device)}
        <label
          class="flex items-center gap-3 rounded-lg border p-3 transition-colors {!usable(disk)
            ? 'cursor-not-allowed border-naslos-border opacity-50'
            : selected.includes(disk.device)
              ? 'cursor-pointer border-naslos-primary bg-naslos-primary/10'
              : 'cursor-pointer border-naslos-border hover:bg-naslos-dark'}"
        >
          <input
            type={mode === 'special' ? 'checkbox' : 'radio'}
            name="topology-disk"
            class="h-4 w-4 rounded"
            disabled={!usable(disk)}
            checked={selected.includes(disk.device)}
            on:change={() => toggle(disk.device)}
          />
          <span class="min-w-0 flex-1">
            <span class="block font-mono font-medium">{disk.device}</span>
            <span class="block text-xs text-gray-500">
              {formatBytes(disk.size)} · {disk.type || 'disk'}
            </span>
          </span>
          {#if disk.inPool}
            <span class="badge badge-neutral">in pool {disk.inPool}</span>
          {:else if isZfsMember(disk.device)}
            <span class="badge badge-bad">holds a ZFS pool</span>
          {:else if (disk.signatures || []).length > 0}
            <span class="badge badge-warn">contains {(disk.signatures || []).join(', ')}</span>
          {:else}
            <span class="badge badge-ok">available</span>
          {/if}
        </label>
      {/each}
    </div>
  </AsyncState>

  {#if hasSpecial && mode === 'special'}
    <p class="text-sm text-amber-300">This pool already has a special vdev; ZFS allows only one.</p>
  {/if}

  {#if specialNeedsConfirm}
    <FormField label="Confirm pool name" id="topology-confirm" required>
      <input
        id="topology-confirm"
        type="text"
        class="input w-full"
        bind:value={confirm}
        placeholder={poolName}
      />
    </FormField>
  {/if}

  {#if error}
    <div role="alert" class="callout callout-bad mb-0">{error}</div>
  {/if}

  <div slot="footer">
    <Button variant="secondary" on:click={onClose}>Cancel</Button>
    <Button
      loading={saving}
      disabled={!canSubmit}
      variant={mode === 'special' ? 'danger' : 'primary'}
      on:click={submit}
    >
      {mode === 'expand'
        ? 'Expand vdev'
        : mode === 'spare'
          ? 'Add spare'
          : mode === 'log'
            ? 'Add log vdev'
            : 'Add special vdev'}
    </Button>
  </div>
</Modal>
