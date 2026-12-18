<script lang="ts">
  import PageHeader from '../PageHeader.svelte';
  import AlertsCard from './AlertsCard.svelte';
  import LastBackupCard from './LastBackupCard.svelte';
  import RemoteAccessCard from './RemoteAccessCard.svelte';
  import StorageCard from './StorageCard.svelte';
  import UpdatesCard from './UpdatesCard.svelte';
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader title="Home" subtitle="How your NAS is doing, in plain words." />
  <div class="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-3" data-testid="easy-home-cards">
    <StorageCard />
    <LastBackupCard />
    <RemoteAccessCard />
    <UpdatesCard />
    <AlertsCard />
  </div>
</div>
