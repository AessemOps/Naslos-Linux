<script lang="ts">
  import Dashboard from '$lib/components/Dashboard.svelte';
  import EasyHome from '$lib/components/easy/EasyHome.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import { interfaceMode } from '$lib/stores/shell';
</script>

{#if $interfaceMode === 'easy'}
  <EasyHome />
{:else}
  <div class="mx-auto max-w-6xl">
    <PageHeader title="Dashboard" subtitle="Overview of your Naslos system." />
    <Dashboard />
  </div>
{/if}
