<script lang="ts">
  import { onMount } from 'svelte';
  import { loadRemoteAccessStatus } from '$lib/easy/remoteAccess';
  import type { Tone } from '$lib/status';
  import EasyCard from './EasyCard.svelte';

  let loading = true;
  let error = '';
  let tone: Tone = 'neutral';
  let statusLabel = '';
  let detail = '';

  async function load() {
    loading = true;
    error = '';
    try {
      const status = await loadRemoteAccessStatus();
      if (status.state === 'connected') {
        tone = 'ok';
        statusLabel = 'Connected';
        detail = status.address
          ? `Remote access is ready at ${status.address}.`
          : 'Remote access is ready.';
      } else if (status.state === 'disconnected') {
        tone = 'warn';
        statusLabel = 'Disconnected';
        detail = 'Remote access is set up but not connected right now.';
      } else {
        tone = 'neutral';
        statusLabel = 'Not set up';
        detail =
          'Remote access lets you reach this NAS from outside your home. It is not set up yet.';
      }
    } catch {
      error = 'Could not check remote access. Try again.';
    } finally {
      loading = false;
    }
  }

  onMount(load);
</script>

<EasyCard
  id="remote-access"
  title="Remote access"
  icon="globe"
  {loading}
  loadingText="Checking remote access…"
  {error}
  onRetry={load}
  {tone}
  {statusLabel}
  {detail}
  linkHref="/dns"
  linkLabel="Open remote access"
/>
