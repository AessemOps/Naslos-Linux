<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { isAdmin } from '$lib/stores/shell';
  import type { Tone } from '$lib/status';
  import EasyCard from './EasyCard.svelte';

  interface UpdatesResponse {
    enabled?: boolean;
    upgradable?: boolean;
    current?: string;
    checkedAt?: string;
    available?: { version?: string } | null;
    stepping?: { allowed?: boolean; reason?: string };
    blocked?: string;
    error?: string;
  }

  let loading = true;
  let error = '';
  let tone: Tone = 'neutral';
  let statusLabel = '';
  let detail = '';

  async function load() {
    if (!$isAdmin) {
      loading = false;
      error = '';
      tone = 'neutral';
      statusLabel = 'Admin only';
      detail = 'Only an administrator can check for updates.';
      return;
    }
    loading = true;
    error = '';
    try {
      const data = await api<UpdatesResponse>('/api/system/updates');
      if (data?.error) {
        tone = 'warn';
        statusLabel = 'Update check failed';
        detail = 'The last update check did not finish. Open System for details.';
        return;
      }
      if (data?.enabled === false) {
        tone = 'neutral';
        statusLabel = 'Update checks are off';
        detail = 'Automatic update checks are disabled on this node.';
        return;
      }
      if (data?.available && data.available.version) {
        tone = data.stepping?.allowed ? 'info' : 'warn';
        statusLabel = 'Update available';
        detail = data.stepping?.allowed
          ? `Version ${data.available.version} is ready to install.`
          : `Version ${data.available.version} is available but cannot be installed right now${
              data.stepping?.reason ? `: ${data.stepping.reason}` : '.'
            }`;
        return;
      }
      if (data?.available) {
        tone = 'info';
        statusLabel = 'Update available';
        detail = 'A newer release is ready to install.';
        return;
      }
      const blocked = (data?.blocked ?? '').trim();
      if (!data?.checkedAt || blocked === 'no update check has run yet') {
        const reason = blocked || data?.stepping?.reason || '';
        tone = 'neutral';
        statusLabel = 'No update check has run yet';
        detail =
          reason && reason !== 'no update check has run yet'
            ? reason
            : 'Open System to check for a newer release.';
        return;
      }
      if (blocked && blocked !== 'no newer release') {
        tone = 'warn';
        statusLabel = 'Update blocked';
        detail = blocked;
        return;
      }
      tone = 'ok';
      statusLabel = 'Up to date';
      detail = data?.current
        ? `Naslos ${data.current} is the latest version.`
        : 'No newer release is available.';
    } catch (e) {
      error =
        e instanceof ApiError && e.status === 403
          ? 'Only an administrator can check for updates.'
          : 'Could not check for updates. Try again.';
    } finally {
      loading = false;
    }
  }

  onMount(load);
</script>

<EasyCard
  id="updates"
  title="Updates"
  icon="arrow-up"
  {loading}
  loadingText="Checking for updates…"
  {error}
  onRetry={load}
  {tone}
  {statusLabel}
  {detail}
  linkHref="/system"
  linkLabel="Open system"
/>
