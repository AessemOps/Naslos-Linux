<script lang="ts">
  import { onMount } from 'svelte';
  import { loadRemoteAccessStatus, type RemoteAccessRescue } from '$lib/easy/remoteAccess';
  import { isAdmin } from '$lib/stores/shell';
  import { safeExternalHref } from '$lib/url';
  import type { Tone } from '$lib/status';
  import EasyCard from './EasyCard.svelte';

  let loading = true;
  let error = '';
  let tone: Tone = 'neutral';
  let statusLabel = '';
  let detail = '';
  let rescue: RemoteAccessRescue | null = null;

  async function load() {
    if (!$isAdmin) {
      loading = false;
      error = '';
      rescue = null;
      tone = 'neutral';
      statusLabel = 'Admin only';
      detail = 'Only an administrator can see remote access status.';
      return;
    }
    loading = true;
    error = '';
    rescue = null;
    try {
      const status = await loadRemoteAccessStatus();
      if (status.state === 'connected') {
        statusLabel = 'Connected';
        if (status.rescue) {
          tone = 'warn';
          detail =
            'Remote access is connected, but no managed domain is configured, so no DNS name can be published. Use the raw NetBird IP for rescue access (accept the certificate warning).';
          rescue = status.rescue;
        } else {
          tone = 'ok';
          detail = status.address
            ? `Remote access is ready at ${status.address}.`
            : 'Remote access is ready.';
        }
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
    } catch (e) {
      error = e instanceof Error ? e.message : 'Could not check remote access. Try again.';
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
  linkHref="/remote-access"
  linkLabel="Open remote access"
>
  {#if rescue}
    {@const safeDashboardUrl = safeExternalHref(rescue.dashboardUrl)}
    <ul class="mt-2 space-y-1 text-sm text-gray-400">
      <li>
        Dashboard:
        {#if safeDashboardUrl}
          <a class="font-mono text-naslos-link hover:underline" href={safeDashboardUrl}
            >{safeDashboardUrl}</a
          >
        {:else}
          <span class="font-mono">{rescue.dashboardUrl}</span>
        {/if} (certificate warning accepted)
      </li>
      <li>Talos API: <span class="font-mono">{rescue.talosAddress}</span></li>
    </ul>
  {/if}
</EasyCard>
