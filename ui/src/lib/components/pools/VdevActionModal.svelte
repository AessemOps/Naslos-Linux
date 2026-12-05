<script lang="ts">
  // A single vdev lifecycle action (FR-STO-16): replace a failed disk,
  // offline/online a member, or attach/detach a mirror leg. Replace and attach
  // write a disk and start a resilver; detach removes redundancy. Every one of
  // those requires the pool name typed, matching the API's `confirm`.
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import { formatBytes } from '$lib/format';

  type VdevActionKind = 'replace' | 'offline' | 'online' | 'attach' | 'detach';

  interface Disk {
    device: string;
    size: number;
    type?: string;
    inPool?: string;
    signatures?: string[];
  }

  export let poolName = '';
  export let kind: VdevActionKind = 'replace';
  /// The member being replaced/offlined/onlined/detached (as printed by
  /// `zpool status`), or the attach target vdev.
  export let device = '';
  /// The attach target vdev (a mirror name or a single-disk vdev).
  export let vdev = '';
  export let onClose: () => void;
  export let onDone: () => void;

  let disks: Disk[] = [];
  let disksLoading = false;
  let disksError = '';
  let selected = '';
  let inPlace = false;
  let confirm = '';
  let saving = false;
  let error = '';

  $: needsDisk = kind === 'replace' || kind === 'attach';
  $: needsConfirm = kind === 'replace' || kind === 'attach' || kind === 'detach';
  $: title =
    kind === 'replace'
      ? 'Replace a failed disk'
      : kind === 'offline'
        ? 'Take a disk offline'
        : kind === 'online'
          ? 'Bring a disk online'
          : kind === 'attach'
            ? 'Attach a disk to a mirror'
            : 'Detach a mirror disk';
  $: submitLabel =
    kind === 'replace'
      ? 'Replace disk'
      : kind === 'offline'
        ? 'Take offline'
        : kind === 'online'
          ? 'Bring online'
          : kind === 'attach'
            ? 'Attach disk'
            : 'Detach disk';
  $: actionTarget = kind === 'attach' ? vdev || device : device;

  function isZfsMember(disk: Disk): boolean {
    const sigs = disk.signatures ?? [];
    return sigs.includes('zfs') || sigs.includes('zfs_member');
  }

  function usable(disk: Disk): boolean {
    return !disk.inPool && !isZfsMember(disk);
  }

  async function loadDisks() {
    disksLoading = true;
    disksError = '';
    try {
      const data = await api<Disk[]>('/api/disks');
      disks = Array.isArray(data) ? data.filter(usable) : [];
    } catch (e) {
      disksError =
        e instanceof ApiError ? `Failed to list disks (HTTP ${e.status})` : 'Failed to connect to the API';
    } finally {
      disksLoading = false;
    }
  }

  function select(device: string) {
    selected = selected === device ? '' : device;
    confirm = '';
  }

  async function submit() {
    saving = true;
    error = '';
    const url = `/api/volumes/zfs/${encodeURIComponent(poolName)}`;
    try {
      if (kind === 'replace') {
        await api(`${url}/replace`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ old: device, new: inPlace ? '' : selected, confirm })
        });
      } else if (kind === 'attach') {
        await api(`${url}/attach`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ vdev, disk: selected, confirm })
        });
      } else if (kind === 'detach') {
        await api(`${url}/detach`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ disk: device, confirm })
        });
      } else if (kind === 'offline') {
        await api(`${url}/offline`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ disk: device })
        });
      } else {
        await api(`${url}/online`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ disk: device })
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
    (!needsDisk || inPlace || selected !== '') &&
    (!needsConfirm || confirm === poolName) &&
    (kind !== 'attach' || (vdev || device) !== '');

  onMount(() => {
    if (needsDisk) void loadDisks();
  });
</script>

<Modal title={title} size="lg" {onClose}>
  {#if kind === 'replace'}
    <div role="alert" class="callout callout-warn">
      The selected disk replaces <code class="font-mono text-xs">{device}</code>. ZFS copies
      the pool's data onto it and starts a resilver; the pool stays usable. This cannot be
      undone: the failed disk is removed from the vdev. Type the pool name to confirm.
    </div>
  {:else if kind === 'attach'}
    <div role="alert" class="callout callout-warn">
      The selected disk is attached to <code class="font-mono text-xs">{actionTarget}</code>.
      A single-disk vdev becomes a mirror; an existing mirror gains another leg. A resilver
      starts and the disk is written. Type the pool name to confirm.
    </div>
  {:else if kind === 'detach'}
    <div role="alert" class="callout callout-bad">
      Detaching <code class="font-mono text-xs">{device}</code> removes a replica from the
      mirror. The pool loses that redundancy and the disk becomes free. Type the pool name
      to confirm.
    </div>
  {:else if kind === 'offline'}
    <div role="alert" class="callout callout-warn">
      Taking <code class="font-mono text-xs">{device}</code> offline removes it from service.
      The pool becomes degraded until it is brought back online with <strong>Online</strong>.
    </div>
  {:else}
    <div role="alert" class="callout callout-ok">
      Bringing <code class="font-mono text-xs">{device}</code> back online. If it was replaced
      or faulted, ZFS may start a resilver.
    </div>
  {/if}

  {#if kind === 'replace'}
    <label class="mb-3 flex items-center gap-2 text-sm text-gray-300">
      <input type="checkbox" class="h-4 w-4 rounded" bind:checked={inPlace} />
      Replace in place (I already swapped the disk in the same slot)
    </label>
  {/if}

  {#if needsDisk && !inPlace}
    <AsyncState
      loading={disksLoading}
      error={disksError}
      empty={disks.length === 0}
      loadingText="Loading free disks…"
      emptyTitle="No free disks."
      emptyDetail="Every whole disk is already in a pool or the node reports none."
      emptyIcon="hard-drive"
      onRetry={loadDisks}
    >
      <div class="space-y-2">
        {#each disks as disk (disk.device)}
          <label
            class="flex cursor-pointer items-center gap-3 rounded-lg border p-3 transition-colors {selected ===
            disk.device
              ? 'border-naslos-primary bg-naslos-primary/10'
              : 'border-naslos-border hover:bg-naslos-dark'}"
          >
            <input
              type="radio"
              name="vdev-replacement-disk"
              class="h-4 w-4 rounded"
              checked={selected === disk.device}
              on:change={() => select(disk.device)}
            />
            <span class="min-w-0 flex-1">
              <span class="block font-mono font-medium">{disk.device}</span>
              <span class="block text-xs text-gray-500">
                {formatBytes(disk.size)} · {disk.type || 'disk'}
              </span>
            </span>
            <span class="badge badge-ok">available</span>
          </label>
        {/each}
      </div>
    </AsyncState>
  {/if}

  {#if needsConfirm}
    <FormField label="Confirm pool name" id="vdev-action-confirm" required>
      <input
        id="vdev-action-confirm"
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
      variant={kind === 'replace' || kind === 'detach' ? 'danger' : 'primary'}
      on:click={submit}
    >
      {submitLabel}
    </Button>
  </div>
</Modal>
