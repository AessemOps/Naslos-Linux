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

  interface Spare {
    name: string;
    state: string;
  }

  export let poolName = '';
  export let kind: VdevActionKind = 'replace';
  /// The member being replaced/offlined/onlined/detached (as printed by
  /// `zpool status`), or the attach target vdev.
  export let device = '';
  /// The attach target vdev (a mirror name or a single-disk vdev).
  export let vdev = '';
  /// The pool's own hot spares. An `AVAIL` spare is a valid replace target:
  /// `zpool replace` consumes it into the vdev (B). It is marked `inPool` and
  /// `zfs_member` by `/api/disks`, so it is offered here explicitly.
  export let spares: Spare[] = [];
  export let onClose: () => void;
  export let onDone: () => void;

  let disks: Disk[] = [];
  let disksLoading = false;
  let disksError = '';
  let selected = '';
  let inPlace = false;
  let wipeConfirmed = false;
  let confirm = '';
  let saving = false;
  let error = '';

  $: needsDisk = kind === 'replace' || kind === 'attach';
  $: needsConfirm = kind === 'replace' || kind === 'attach' || kind === 'detach';
  // Replace may consume a same-pool AVAIL spare; attach does not.
  $: availableSpares =
    kind === 'replace' ? spares.filter((s) => s.state.toUpperCase() === 'AVAIL') : [];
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

  // A free disk is selectable when it is in no pool and holds no ZFS label. A
  // disk with another filesystem signature is shown but needs the wipe
  // confirmation, matching add-vdev (FR-STO-08).
  function usable(disk: Disk): boolean {
    return !disk.inPool && !isZfsMember(disk);
  }

  function needsWipe(device: string): boolean {
    const disk = disks.find((d) => d.device === device);
    return !!disk && (disk.signatures ?? []).length > 0;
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
    wipeConfirmed = false;
  }

  async function submit() {
    saving = true;
    error = '';
    const url = `/api/volumes/zfs/${encodeURIComponent(poolName)}`;
    const wipeList = wipeConfirmed ? [selected] : [];
    try {
      if (kind === 'replace') {
        await api(`${url}/replace`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            old: device,
            new: inPlace ? '' : selected,
            confirm,
            force: wipeConfirmed,
            wipeConfirmed: wipeList
          })
        });
      } else if (kind === 'attach') {
        await api(`${url}/attach`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            vdev,
            disk: selected,
            confirm,
            force: wipeConfirmed,
            wipeConfirmed: wipeList
          })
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

  $: needsWipeConfirm = needsDisk && !inPlace && needsWipe(selected);
  $: canSubmit =
    (!needsDisk || inPlace || selected !== '') &&
    (!needsWipeConfirm || wipeConfirmed) &&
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
    {#if availableSpares.length > 0}
      <div class="mb-3">
        <p class="mb-2 text-xs font-medium text-gray-400">Use this pool's hot spare</p>
        <div class="space-y-2">
          {#each availableSpares as spare (spare.name)}
            <label
              class="flex cursor-pointer items-center gap-3 rounded-lg border p-3 transition-colors {selected ===
              spare.name
                ? 'border-naslos-primary bg-naslos-primary/10'
                : 'border-naslos-border hover:bg-naslos-dark'}"
            >
              <input
                type="radio"
                name="vdev-replacement-disk"
                class="h-4 w-4 rounded"
                checked={selected === spare.name}
                on:change={() => (selected = selected === spare.name ? '' : spare.name)}
              />
              <span class="min-w-0 flex-1 font-mono font-medium">{spare.name}</span>
              <span class="badge badge-ok">hot spare</span>
            </label>
          {/each}
        </div>
        <p class="mt-1 text-xs text-gray-500">
          Replacing with a spare consumes it into the vdev; it is no longer a spare.
        </p>
      </div>
    {/if}

    <p class="mb-2 text-xs font-medium text-gray-400">Use a free disk</p>
    <AsyncState
      loading={disksLoading}
      error={disksError}
      empty={disks.length === 0}
      loadingText="Loading free disks…"
      emptyTitle={availableSpares.length > 0 ? 'No other free disks.' : 'No free disks.'}
      emptyDetail={availableSpares.length > 0
        ? 'The pool has a hot spare above; no other whole disk is free.'
        : 'Every whole disk is already in a pool or the node reports none.'}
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
            {#if (disk.signatures || []).length > 0}
              <span class="badge badge-warn">contains {(disk.signatures || []).join(', ')}</span>
            {:else}
              <span class="badge badge-ok">available</span>
            {/if}
          </label>
        {/each}
      </div>
    </AsyncState>

    {#if needsWipeConfirm}
      <label class="mt-3 flex cursor-pointer items-center gap-3">
        <input type="checkbox" bind:checked={wipeConfirmed} class="h-4 w-4 rounded" />
        <span class="text-sm text-gray-300">
          The selected disk contains data ({selected}); erase it and confirm the wipe
        </span>
      </label>
    {/if}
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
