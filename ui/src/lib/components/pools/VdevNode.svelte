<script lang="ts">
  // One device row in the pool's vdev tree, with the per-vdev actions that are
  // valid for its state (FR-STO-16): replace a failed disk, take a member
  // offline/online, and attach/detach a mirror leg. The tree recurses so a
  // mirror/raidz member is visible rather than hidden under its group row.
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import Button from '$lib/components/Button.svelte';

  interface DeviceNode {
    name: string;
    state: string;
    read?: string;
    write?: string;
    cksum?: string;
    devices?: DeviceNode[];
  }

  export let node: DeviceNode;
  export let depth = 0;
  /// `data`, `log` or `special`.
  export let kind = 'data';
  /// The mirror vdev that contains this node, when it is a mirror leg.
  export let parentVdev: string | null = null;
  /// How many disks the containing mirror has (detach is only valid with > 1).
  export let mirrorSize = 0;
  export let onAction: (action: string, device: string, vdev: string) => void = () => {};

  $: state = (node.state || '').toUpperCase();
  $: leaf = !node.devices || node.devices.length === 0;
  $: isMirrorGroup = /^mirror/i.test(node.name);
  // A failed leaf of any group (data, log, special) can be replaced. A
  // mirrored log is replaced member-by-member, not removed wholesale (C).
  $: replaceable =
    leaf && kind !== 'spare' && ['FAULTED', 'UNAVAIL', 'REMOVED', 'DEGRADED', 'OFFLINE'].includes(state);
  // Offline only a member that has a redundant sibling: a leg inside a
  // mirror/raidz group (parentVdev !== null). A top-level stripe, plain log or
  // single special disk has no sibling, so the agent refuses it; the button is
  // not shown (the agent re-checks siblings server-side, D).
  $: canOffline = leaf && kind !== 'spare' && state === 'ONLINE' && parentVdev !== null;
  $: canOnline = leaf && kind !== 'spare' && state === 'OFFLINE';
  $: canAttach = kind === 'data' && (isMirrorGroup || (leaf && parentVdev === null));
  $: canDetach =
    leaf && kind === 'data' && !!parentVdev && /^mirror/i.test(parentVdev) && mirrorSize >= 2;
  $: indent = `${Math.min(depth, 6) * 1.25}rem`;

  function emit(action: string) {
    onAction(action, node.name, isMirrorGroup ? node.name : (parentVdev ?? node.name));
  }

  function act(action: string) {
    emit(action);
  }
</script>

<div class="rounded-lg bg-naslos-dark p-3" style="margin-left: {indent}">
  <div class="flex flex-wrap items-center justify-between gap-2">
    <div class="flex flex-wrap items-center gap-2">
      {#if depth > 0}
        <span class="text-gray-500" aria-hidden="true">└</span>
      {/if}
      <span class="font-mono {depth === 0 ? 'font-medium' : 'text-sm'}">{node.name}</span>
      <StatusBadge state={node.state} />
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <span class="font-mono text-xs text-gray-500">
        Read: {node.read || '0'} · Write: {node.write || '0'} · Cksum: {node.cksum || '0'}
      </span>
      {#if replaceable}
        <Button variant="danger" size="sm" on:click={() => act('replace')}>Replace disk</Button>
      {/if}
      {#if canOffline}
        <Button variant="secondary" size="sm" on:click={() => act('offline')}>Offline</Button>
      {/if}
      {#if canOnline}
        <Button variant="primary" size="sm" on:click={() => act('online')}>Online</Button>
      {/if}
      {#if canAttach}
        <Button variant="secondary" size="sm" on:click={() => act('attach')}>Attach disk</Button>
      {/if}
      {#if canDetach}
        <Button variant="danger" size="sm" on:click={() => act('detach')}>Detach</Button>
      {/if}
    </div>
  </div>
  {#if node.devices && node.devices.length > 0}
    <div class="mt-2 space-y-1 border-l-2 border-naslos-border pl-2">
      {#each node.devices as child (child.name)}
        <svelte:self
          node={child}
          depth={depth + 1}
          {kind}
          parentVdev={node.name}
          mirrorSize={node.devices?.length ?? 0}
          {onAction}
        />
      {/each}
    </div>
  {/if}
</div>
