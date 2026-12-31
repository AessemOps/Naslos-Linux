<script lang="ts">
  import { onMount } from 'svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import ShareLinksAdmin from '$lib/components/files/ShareLinksAdmin.svelte';
  import { identityLoaded, isAdmin, loadShell } from '$lib/stores/shell';

  onMount(() => {
    void loadShell();
  });
</script>

<div class="mx-auto max-w-4xl">
  <PageHeader
    title="Share links"
    subtitle="Download-only file and folder links, public reach and link lifetime limits."
  />
  {#if $identityLoaded && $isAdmin}
    <ShareLinksAdmin />
  {:else if $identityLoaded}
    <div role="alert" class="callout callout-bad">Administrator access is required.</div>
  {:else}
    <p role="status" class="text-sm text-gray-400">Loading…</p>
  {/if}
</div>
