<script lang="ts">
  import PageHeader from '$lib/components/PageHeader.svelte';
  import RemoteAccessFlow from '$lib/components/RemoteAccessFlow.svelte';
</script>

<div class="mx-auto max-w-4xl">
  <PageHeader
    title="Remote access"
    subtitle="Reach this NAS from outside your home with NetBird."
    breadcrumbs={[{ label: 'Networking' }, { label: 'Remote access' }]}
  />
  <RemoteAccessFlow />
</div>
