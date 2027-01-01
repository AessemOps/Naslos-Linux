<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import {
    connectRemoteAccess,
    disconnectRemoteAccess,
    fetchRemoteAccessStatus
  } from '$lib/easy/remoteAccess';
  import type { NetbirdSetupRequest, RemoteAccessStatus } from '$lib/remoteAccessTypes';
  import { confirmAction } from '$lib/stores/confirm';
  import { isAdmin, loadShell } from '$lib/stores/shell';
  import Button from './Button.svelte';
  import ErrorState from './ErrorState.svelte';
  import LoadingState from './LoadingState.svelte';

  const POLL_INTERVAL_MS = 1500;
  const MAX_POLLS = 80;

  let loading = true;
  let loadError = '';
  let actionError = '';
  let actionNotice = '';
  let status: RemoteAccessStatus | null = null;

  let setupKey = '';
  let managementUrl = '';
  let allowPrivateManagementUrl = false;
  let submitting = false;
  let disconnecting = false;
  let connecting = false;
  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let pollAttempts = 0;
  let pollGeneration = 0;
  let pollStopped = false;

  function message(e: unknown, fallback: string): string {
    return e instanceof Error && e.message ? e.message : fallback;
  }

  $: enabled = status?.enabled ?? false;
  // A disabled node is not connected even while stale wt0/service fields are
  // still being torn down (DELETE returns before wt0 disappears).
  $: connected = Boolean(status?.enabled && status?.connected && status?.netbirdIp);
  // Pending UI follows an active poll, not setupKeyPending alone: a leftover
  // key-cleanup pending flag on a disabled node must not trap the screen.
  $: working = connecting;
  $: cleanupFailed = Boolean(status?.cleanupFailed);
  $: canClearCleanup = Boolean(
    status && (status.cleanupFailed || (!status.enabled && status.setupKeyPending))
  );
  $: stateLabel = !status
    ? ''
    : working && !connected
      ? 'Connecting…'
      : connected
        ? 'Connected'
        : enabled
          ? 'Disconnected'
          : 'Not set up';
  $: stateTone = !status
    ? 'neutral'
    : connected
      ? 'ok'
      : working && !connected
        ? 'info'
        : enabled
          ? 'warn'
          : 'neutral';

  $: netbirdIp = status?.enabled ? (status?.netbirdIp ?? null) : null;
  $: rescueUrl = netbirdIp ? status?.rescueDashboardUrl || `https://${netbirdIp}` : null;
  $: managedDashboardUrl = status?.managedDomain
    ? status.dashboardUrl ||
      `https://${status.managementHostname || `nas.${status.managedDomain}`}`
    : null;
  $: dashboardUrl = managedDashboardUrl ?? rescueUrl;
  $: talosAddress = netbirdIp ? `${netbirdIp}:50000` : null;
  $: errorItems = status
    ? [
        { label: 'Managed DNS', error: status.managementDns?.error || '' },
        { label: 'Dashboard routes', error: status.managementRouteError || '' },
        { label: 'Talos certificate', error: status.managementCertSanError || '' },
        { label: 'Remote sign-in', error: status.managementAutheliaError || '' }
      ].filter((item) => item.error)
    : [];

  function clearPoll() {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  function schedulePoll(generation: number) {
    clearPoll();
    if (pollStopped || generation !== pollGeneration) return;
    pollTimer = setTimeout(() => {
      pollTimer = null;
      void pollStatus(generation);
    }, POLL_INTERVAL_MS);
  }

  function stopPolling() {
    pollGeneration += 1;
    connecting = false;
    clearPoll();
  }

  function startPolling() {
    pollGeneration += 1;
    connecting = true;
    pollAttempts = 0;
    schedulePoll(pollGeneration);
  }

  async function pollStatus(generation: number) {
    if (pollStopped || generation !== pollGeneration) return;
    let next: RemoteAccessStatus;
    try {
      next = await fetchRemoteAccessStatus();
    } catch (e) {
      if (pollStopped || generation !== pollGeneration) return;
      actionError = message(e, 'Could not refresh remote access status while connecting.');
      pollAttempts += 1;
      if (pollAttempts >= MAX_POLLS) {
        connecting = false;
        clearPoll();
        actionError = connected
          ? 'The setup key is still pending removal. Check the status again in a moment.'
          : 'Still waiting for NetBird to connect. Check the status again in a moment.';
        return;
      }
      schedulePoll(generation);
      return;
    }
    if (pollStopped || generation !== pollGeneration) return;
    status = next;
    actionError = '';
    const liveConnected = Boolean(next.enabled && next.connected && next.netbirdIp);
    if (next.cleanupFailed) {
      // A terminal Failed cleanup rejects PUT with 409 until DELETE runs; stop
      // polling so the UI does not claim it is still connecting.
      connecting = false;
      clearPoll();
      if (liveConnected) actionNotice = 'Remote access is connected.';
      return;
    }
    if (liveConnected) {
      actionNotice = 'Remote access is connected.';
      if (!next.setupKeyPending) {
        connecting = false;
        pollAttempts = 0;
        clearPoll();
        return;
      }
      // Connected while the bounded setup-key cleanup watchdog is still
      // finishing: keep polling quietly until setupKeyPending clears.
    } else if (!next.enabled) {
      connecting = false;
      clearPoll();
      return;
    }
    pollAttempts += 1;
    if (pollAttempts >= MAX_POLLS) {
      connecting = false;
      clearPoll();
      actionError = liveConnected
        ? 'The setup key is still pending removal. Check the status again in a moment.'
        : 'Still waiting for NetBird to connect. Check the status again in a moment.';
      return;
    }
    schedulePoll(generation);
  }

  async function loadStatus() {
    stopPolling();
    loading = true;
    loadError = '';
    actionError = '';
    try {
      const next = await fetchRemoteAccessStatus();
      status = next;
      if (next.enabled && next.setupKeyPending && !next.cleanupFailed) {
        startPolling();
      }
    } catch (e) {
      loadError = message(e, 'Could not check remote access. Check the API connection and try again.');
      status = null;
    } finally {
      loading = false;
    }
  }

  onMount(async () => {
    await loadShell();
    if (!$isAdmin) {
      loading = false;
      return;
    }
    await loadStatus();
  });

  onDestroy(() => {
    pollStopped = true;
    pollGeneration += 1;
    clearPoll();
  });

  function formatTimestamp(value: string | null | undefined): string {
    if (!value) return 'Never';
    const date = new Date(value);
    if (Number.isNaN(date.getTime())) return value;
    return date.toLocaleString();
  }

  function validateManagementUrl(): string {
    const raw = managementUrl.trim();
    if (!raw) return '';
    if (!/^https:\/\//i.test(raw)) {
      return 'Management URL must start with https://.';
    }
    try {
      const parsed = new URL(raw);
      if (!parsed.hostname) return 'Enter a valid https:// management URL.';
    } catch {
      return 'Enter a valid https:// management URL.';
    }
    return '';
  }

  async function connect() {
    if (submitting || connecting) return;
    actionError = '';
    actionNotice = '';
    const key = setupKey.trim();
    if (!key) {
      actionError = 'Paste a NetBird setup key first.';
      return;
    }
    // Validate the optional URL before discarding the one-time key so a typo
    // does not force the operator to generate a new setup key.
    const urlError = validateManagementUrl();
    if (urlError) {
      actionError = urlError;
      return;
    }
    const url = managementUrl.trim();
    // The key is write-only: clear the component state on submit and never
    // render, log or echo it afterwards.
    setupKey = '';
    const request: NetbirdSetupRequest = { setupKey: key };
    if (url) request.managementUrl = url;
    if (url && allowPrivateManagementUrl) request.allowPrivateManagementUrl = true;

    submitting = true;
    try {
      const result = await connectRemoteAccess(request);
      status = result;
      managementUrl = '';
      allowPrivateManagementUrl = false;
      if (result.cleanupFailed) {
        stopPolling();
        if (result.enabled && result.connected && result.netbirdIp) {
          actionNotice = 'Remote access is connected.';
        }
      } else if (result.enabled && result.connected && result.netbirdIp) {
        actionNotice = 'Remote access is connected.';
        if (result.setupKeyPending) startPolling();
        else stopPolling();
      } else {
        startPolling();
      }
    } catch (e) {
      actionError = message(e, 'Could not connect remote access. Try again.');
    } finally {
      submitting = false;
    }
  }

  async function disconnect() {
    if (disconnecting) return;
    const clearing = canClearCleanup;
    const confirmed = await confirmAction({
      title: clearing ? 'Clear remote access cleanup?' : 'Disconnect remote access?',
      message: clearing
        ? 'This stops the local NetBird client on this NAS, removes the dashboard and app DNS records, and clears the stuck remote access cleanup (including any local NetBird configuration or setup key that is left behind).\n\nThe peer may stay listed in your NetBird account: removing it needs a NetBird API token, which Naslos does not store.'
        : 'This stops the local NetBird client on this NAS and removes the dashboard and app DNS records. This NAS will no longer be reachable from outside your home.\n\nThe peer may stay listed in your NetBird account: removing it needs a NetBird API token, which Naslos does not store.',
      confirmLabel: clearing ? 'Clear cleanup' : 'Disconnect',
      tone: 'danger'
    });
    if (!confirmed) return;
    disconnecting = true;
    actionError = '';
    actionNotice = '';
    // Invalidate any poll already in flight so its stale status cannot land
    // after the DELETE result.
    stopPolling();
    try {
      const result = await disconnectRemoteAccess();
      status = result ?? (await fetchRemoteAccessStatus());
      actionNotice = clearing
        ? 'Remote access cleanup cleared.'
        : 'Remote access is disconnected.';
    } catch (e) {
      actionError = message(
        e,
        clearing
          ? 'Could not clear remote access cleanup. Try again.'
          : 'Could not disconnect remote access. Try again.'
      );
    } finally {
      disconnecting = false;
    }
  }
</script>

<div class="space-y-6" data-testid="remote-access-flow">
  {#if loading}
    <LoadingState label="Checking remote access..." />
  {:else if !$isAdmin}
    <div class="callout callout-neutral" role="status" data-testid="remote-access-admin-only">
      <p class="font-medium">Admin only</p>
      <p class="mt-1 text-sm text-gray-400">
        Only an administrator can set up or see remote access. Remote access settings are
        admin-only.
      </p>
    </div>
  {:else if loadError && !status}
    <ErrorState message={loadError} retry={loadStatus} />
  {:else}
    {#if actionError}
      <p role="alert" class="callout callout-bad mb-0" data-testid="remote-access-error">
        {actionError}
      </p>
    {/if}
    {#if actionNotice}
      <p role="status" class="callout callout-ok mb-0" data-testid="remote-access-notice">
        {actionNotice}
      </p>
    {/if}

    <section class="card" aria-labelledby="remote-access-status-title" data-testid="remote-access-status">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 id="remote-access-status-title" class="text-lg font-bold">Status</h2>
          <p class="mt-1 flex flex-wrap items-center gap-2 text-sm text-gray-400">
            <span class="badge badge-{stateTone}" data-testid="remote-access-state">{stateLabel}</span>
            {#if status?.managementUrl}
              <span>Management server: <span class="font-mono">{status.managementUrl}</span></span>
            {/if}
          </p>
        </div>
        {#if status?.enabled || canClearCleanup}
          <Button
            variant="danger"
            size="sm"
            loading={disconnecting}
            disabled={disconnecting}
            on:click={disconnect}
          >
            {canClearCleanup ? 'Clear cleanup' : 'Disconnect'}
          </Button>
        {/if}
      </div>

      {#if working && !connected}
        <div class="callout callout-info mt-4" role="status" aria-live="polite" data-testid="remote-access-pending">
          <p class="font-medium">Connecting…</p>
          <p class="mt-1 text-sm">
            NetBird is starting and joining your network. Connect takes effect immediately as a
            service restart (no reboot is required) and usually finishes in a few seconds. Keep
            this page open while we check for the NetBird address.
          </p>
        </div>
      {/if}

      {#if status?.setupKeyPending}
        <p role="status" class="callout callout-warn mt-4 mb-0" data-testid="remote-access-key-pending">
          Finishing setup: the setup key is still being removed from this NAS.
          {#if status.cleanupFailed || !status.enabled}
            If cleanup is stuck, use Clear cleanup above to run DELETE and clear it.
          {:else}
            This usually finishes automatically.
          {/if}
        </p>
      {/if}

      {#if cleanupFailed}
        <p role="alert" class="callout callout-bad mt-4 mb-0" data-testid="remote-access-cleanup-failed">
          A previous remote access cleanup failed and is blocking new connections. Use Clear
          cleanup to clear the stuck state before connecting again.
        </p>
      {/if}

      <dl class="mt-4 grid grid-cols-1 gap-3 text-sm sm:grid-cols-2">
        <div>
          <dt class="text-xs text-gray-500">NetBird IP</dt>
          <dd class="font-mono" data-testid="remote-access-ip">{netbirdIp || 'Not assigned yet'}</dd>
        </div>
        <div>
          <dt class="text-xs text-gray-500">Service</dt>
          <dd>{status?.serviceState || 'unknown'}</dd>
        </div>
        <div>
          <dt class="text-xs text-gray-500">Last applied</dt>
          <dd>{formatTimestamp(status?.lastApply)}</dd>
        </div>
        <div>
          <dt class="text-xs text-gray-500">Last poll</dt>
          <dd data-testid="remote-access-last-poll">{formatTimestamp(status?.lastPoll)}</dd>
        </div>
      </dl>

      {#if connected && dashboardUrl}
        <div class="mt-5 space-y-3 border-t border-naslos-border pt-4" data-testid="remote-access-dashboard">
          <div>
            <h3 class="text-sm font-semibold">Dashboard</h3>
            {#if status?.managedDomain}
              <p class="mt-1 text-sm text-gray-400">
                Dashboard URL for <span class="font-mono">{status.managementHostname || `nas.${status.managedDomain}`}</span>:
              </p>
            {:else}
              <p class="mt-1 text-sm text-gray-400">
                No managed domain is configured, so no DNS name can be published. Use the raw
                NetBird IP below and accept the certificate warning for rescue access.
              </p>
            {/if}
            <a
              class="mt-1 inline-block break-all font-mono text-sm text-naslos-link hover:underline"
              href={dashboardUrl}
              target="_blank"
              rel="noreferrer"
              data-testid="remote-access-dashboard-url"
            >{dashboardUrl}</a>
          </div>

          {#if !status?.managedDomain}
            <div class="callout callout-warn mb-0" data-testid="remote-access-rescue-caveat">
              <p class="font-medium">Rescue access by IP (no managed domain)</p>
              <p class="mt-1 text-sm">
                This node has no managed domain, so the dashboard cannot get a DNS name. Open the
                raw NetBird IP URL and accept the certificate warning. Sign-in works by IP with an
                exact-host rule; remote app hostnames are unavailable until a managed domain is
                added.
              </p>
            </div>
          {/if}

          {#if talosAddress}
            <div>
              <h3 class="text-sm font-semibold">Talos API rescue address</h3>
              <p class="mt-1">
                <span class="font-mono text-sm" data-testid="remote-access-talos-address">{talosAddress}</span>
                <span class="block text-xs text-gray-500">
                  Allow TCP 50000 to the naslos group only for admin devices (recommended policy).
                </span>
              </p>
            </div>
          {/if}
        </div>
      {/if}

      {#if status?.managedDomain && connected}
        <p class="mt-4 text-sm text-gray-400">
          Managed domain: <span class="font-mono">{status.managedDomain}</span>
        </p>
      {/if}

      {#if errorItems.length > 0}
        <div
          role="alert"
          class="callout callout-bad mt-4 mb-0"
          data-testid="remote-access-errors"
        >
          <p class="font-medium">Remote access needs attention</p>
          <ul class="mt-1 list-disc space-y-1 pl-5 text-sm">
            {#each errorItems as item (item.label)}
              <li><span class="font-medium">{item.label}:</span> {item.error}</li>
            {/each}
          </ul>
        </div>
      {/if}
    </section>

    {#if !connected && !working}
      <section class="card" aria-labelledby="remote-access-connect-title" data-testid="remote-access-connect">
        <h2 id="remote-access-connect-title" class="text-lg font-bold">Connect this NAS</h2>
        {#if enabled}
          <p class="mt-1 text-sm text-gray-400">
            Remote access is set up but not connected. Paste a fresh setup key to reconnect; a key
            is only needed again if the peer or login was invalidated.
          </p>
        {:else}
          <p class="mt-1 text-sm text-gray-400">
            Follow these steps to reach this NAS from outside your home. Creating an account and a
            setup key is free.
          </p>
        {/if}

        <ol class="mt-5 space-y-6">
          <li>
            <h3 class="font-semibold">1. Create a free NetBird account</h3>
            <p class="mt-1 text-sm text-gray-400">
              NetBird is the peer-to-peer network Naslos uses for remote access.
            </p>
            <p class="mt-2 flex flex-wrap gap-3 text-sm">
              <a
                class="text-naslos-link hover:underline"
                href="https://app.netbird.io"
                target="_blank"
                rel="noreferrer"
              >Create a free NetBird account</a>
              <a
                class="text-naslos-link hover:underline"
                href="https://netbird.io"
                target="_blank"
                rel="noreferrer"
              >netbird.io</a>
            </p>
          </li>

          <li>
            <h3 class="font-semibold">2. Create a setup key for this NAS</h3>
            <p class="mt-1 text-sm text-gray-400">
              In the NetBird app, create a <strong>one-off or limited-use</strong> setup key and
              set its auto-assigned group to <span class="font-mono">naslos</span>. A one-off key
              is safest because it cannot enrol another device later.
            </p>
            <div class="callout callout-neutral mt-3 mb-0" data-testid="remote-access-policy">
              <p class="font-medium">Recommended access policy</p>
              <ul class="mt-2 list-disc space-y-1 pl-5 text-sm text-gray-400">
                <li>
                  Create a dedicated group <span class="font-mono">naslos</span> for this NAS and
                  auto-assign it on the setup key. Never use the built-in
                  <span class="font-mono">All</span> group in a policy source or destination.
                </li>
                <li>
                  Remove or replace the default all-to-all policy with scoped rules; NetBird
                  policies are allow-only.
                </li>
                <li>
                  Required: source = your trusted user/device group → destination =
                  <span class="font-mono">naslos</span>, protocol <strong>TCP</strong>, port
                  <strong>443</strong>, unidirectional.
                </li>
                <li>
                  Optional (admin devices only): source = your admin device group → destination =
                  <span class="font-mono">naslos</span>, protocol <strong>TCP</strong>, port
                  <strong>50000</strong>, unidirectional, for Talos API rescue access. Keep 50000
                  off general user groups.
                </li>
              </ul>
              <p class="mt-2 text-xs text-gray-500">
                <a
                  class="text-naslos-link underline hover:no-underline"
                  href="https://docs.netbird.io/manage/access-control"
                  target="_blank"
                  rel="noreferrer"
                >NetBird access control documentation</a>
              </p>
            </div>
          </li>

          <li>
            <h3 class="font-semibold">3. Paste the setup key and connect</h3>
            <form class="mt-3 space-y-4" on:submit|preventDefault={connect} data-testid="remote-access-form">
              <div>
                <label class="label" for="remote-access-setup-key">Setup key</label>
                <input
                  id="remote-access-setup-key"
                  class="input w-full"
                  type="password"
                  name="setup-key"
                  autocomplete="off"
                  autocapitalize="off"
                  autocorrect="off"
                  spellcheck="false"
                  bind:value={setupKey}
                  aria-describedby="remote-access-setup-key-hint"
                  data-testid="remote-access-setup-key"
                />
                <p id="remote-access-setup-key-hint" class="mt-1 text-xs text-gray-500">
                  The key is sent once, is never shown again, and is removed automatically after
                  successful enrolment.
                </p>
              </div>

              <div>
                <label class="label" for="remote-access-management-url">Management URL (optional)</label>
                <input
                  id="remote-access-management-url"
                  class="input w-full font-mono"
                  type="text"
                  inputmode="url"
                  autocomplete="off"
                  spellcheck="false"
                  placeholder="https://api.netbird.io:443"
                  bind:value={managementUrl}
                  aria-describedby="remote-access-management-url-hint"
                />
                <p id="remote-access-management-url-hint" class="mt-1 text-xs text-gray-500">
                  Leave empty for NetBird Cloud. A self-hosted management server must use an
                  <span class="font-mono">https://</span> origin.
                </p>
                <label class="mt-2 flex cursor-pointer items-start gap-2 text-sm">
                  <input
                    type="checkbox"
                    class="mt-1"
                    bind:checked={allowPrivateManagementUrl}
                    data-testid="remote-access-allow-private"
                  />
                  <span>
                    Allow a private management URL
                    <span class="block text-xs text-gray-500">
                      Only enable this when your self-hosted management server runs on a private
                      or home-network address.
                    </span>
                  </span>
                </label>
              </div>

              <p class="text-xs text-gray-500">
                Connecting restarts the NetBird service right away; it usually takes a few seconds
                and does not restart the NAS.
              </p>
              <Button type="submit" loading={submitting} disabled={submitting}>
                {submitting ? 'Connecting…' : 'Connect'}
              </Button>
            </form>
          </li>
        </ol>
      </section>
    {:else if connected}
      <section class="card" aria-labelledby="remote-access-devices-title" data-testid="remote-access-devices">
        <h2 id="remote-access-devices-title" class="text-lg font-bold">Add a phone or laptop</h2>
        <ol class="mt-4 list-decimal space-y-3 pl-5 text-sm">
          <li>
            Download and install the official NetBird app on your phone or laptop:
            <a
              class="text-naslos-link underline hover:no-underline"
              href="https://netbird.io/download"
              target="_blank"
              rel="noreferrer"
            >netbird.io/download</a
            >
            (Windows, macOS, Linux, iOS and Android).
          </li>
          <li>
            Sign in to the same NetBird account and connect the device.
          </li>
          <li>
            Put the device in a group allowed by your access policy: TCP 443 from trusted
            devices to <span class="font-mono">naslos</span>; TCP 50000 only for admin devices.
          </li>
          <li>
            Open the dashboard URL above. {#if !status?.managedDomain}
              Without a managed domain, use the raw NetBird IP URL and accept the certificate
              warning; Talos API rescue is at
              <span class="font-mono">{talosAddress}</span>. {/if}
          </li>
        </ol>
      </section>
    {/if}

    <section class="card" aria-labelledby="remote-access-notes-title" data-testid="remote-access-notes">
      <h2 id="remote-access-notes-title" class="text-lg font-bold">Good to know</h2>
      <ul class="mt-3 list-disc space-y-2 pl-5 text-sm text-gray-400">
        <li>
          After successful enrolment the setup key is removed from the machine configuration and
          its Secret. You only need a fresh key if the peer or login is invalidated.
        </li>
        <li>
          <strong>Disconnect</strong> stops the local NetBird client and removes the dashboard and
          app DNS records. Server-side removal of the peer from your NetBird account needs a
          NetBird API token, which Naslos does not store.
        </li>
        <li>
          Connect is immediate (a service restart); it does not require a NAS restart.
        </li>
      </ul>
    </section>
  {/if}
</div>
