<script lang="ts">
  import PageHeader from '$lib/components/PageHeader.svelte';
  import UpsSettings from '$lib/components/system/UpsSettings.svelte';
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader title="UPS" subtitle="Network NUT client and shutdown policy." />
  <UpsSettings />
</div>
