<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { loadRemoteAccessStatus, type RemoteAccessStatus } from '$lib/easy/remoteAccess';
  import StepActions from './StepActions.svelte';

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void }>();

  let status: RemoteAccessStatus | null = null;
  let error = '';

  onMount(async () => {
    try {
      status = await loadRemoteAccessStatus();
    } catch {
      error = 'Could not check remote access. You can set it up later.';
    }
  });
</script>

<div>
  <p class="mb-4 text-sm text-gray-400">
    Remote access lets you reach this NAS when you are away from home. It is not set up yet.
  </p>

  <div class="callout callout-neutral" data-testid="setup-remote-placeholder">
    <p class="font-medium">Set up later in Remote access</p>
    <p class="mt-1 text-sm text-gray-400">
      Once remote access is ready, open Remote access from the sidebar to connect your devices.
      Skipping this step now does not change anything on the server.
    </p>
    {#if status?.state === 'connected' && status.address}
      <p class="mt-2 text-sm text-gray-400">Connected at {status.address}.</p>
    {/if}
    {#if error}
      <p class="mt-2 text-sm text-red-300" role="alert">{error}</p>
    {/if}
  </div>

  <StepActions
    skippable
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>
