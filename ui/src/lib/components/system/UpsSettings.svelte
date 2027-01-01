<script lang="ts">
  // UPS settings (FR-UPS-01/02). Follows the BuddyReceiveSettings pattern: load
  // the settings and the live status independently, never PUT a half-read form,
  // and keep credentials write-only (they are never echoed back).
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { confirmAction } from '$lib/stores/confirm';

  interface UpsSettings {
    enabled: boolean;
    host: string;
    port: number;
    upsName: string;
    credentialsSet: boolean;
    shutdownTrigger: 'batteryPercent' | 'secondsOnBattery';
    batteryPercent: number;
    onBatterySeconds: number;
    gracefulVmTimeoutSeconds: number;
    status: {
      connected: boolean;
      status: string;
      batteryPercent?: number | null;
      runtimeSeconds?: number | null;
      onBattery: boolean;
      lowBattery: boolean;
      phase: string;
      shuttingDown: boolean;
      lastError: string;
      updatedAt: number;
    };
  }

  interface SettingsResponse {
    ups: UpsSettings;
  }

  interface TestResponse {
    connected: boolean;
    status: string;
    batteryPercent?: number | null;
    runtimeSeconds?: number | null;
    onBattery: boolean;
    lowBattery: boolean;
  }

  let loading = true;
  let saving = false;
  let testing = false;
  let error = '';
  let saved = '';
  let testResult: TestResponse | null = null;

  let loaded = false;
  let enabled = false;
  let host = '';
  // Numeric fields stay raw strings so a cleared input is an error, never a
  // silent fallback to the server default (see `numberField`).
  let port = '3493';
  let upsName = '';
  let trigger: 'batteryPercent' | 'secondsOnBattery' = 'batteryPercent';
  let batteryPercent = '20';
  let onBatterySeconds = '300';
  let gracefulVmTimeoutSeconds = '120';
  let credentialsSet = false;
  let username = '';
  let password = '';
  let clearCredentials = false;
  let statusText = '';
  let statusConnected = false;
  let statusError = '';
  let shuttingDown = false;
  let cancelling = false;

  function message(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  // A cleared or non-integer numeric input is an error, never omitted (which
  // would let the server store a default the form still shows blank).
  function intField(raw: unknown, label: string): number | null {
    // A number input binds `number | null | undefined`; normalize to a string
    // before validating so a cleared field is an error, not a coercion.
    const trimmed = String(raw ?? '').trim();
    if (!/^-?\d+$/.test(trimmed)) {
      error = `${label} must be a whole number.`;
      return null;
    }
    const value = Number(trimmed);
    if (!Number.isInteger(value)) {
      error = `${label} must be a whole number.`;
      return null;
    }
    return value;
  }

  function applyStatus(status?: UpsSettings['status']) {
    if (!status) return;
    statusText = status.status ?? '';
    statusConnected = status.connected ?? false;
    statusError = status.lastError ?? '';
    shuttingDown = status.shuttingDown ?? false;
  }

  async function cancelShutdown() {
    if (
      !(await confirmAction({
        title: 'Cancel UPS shutdown',
        message: 'Stop the shutdown sequence and restore the VMs and apps it stopped?',
        confirmLabel: 'Cancel shutdown',
        tone: 'danger'
      }))
    )
      return;
    cancelling = true;
    error = '';
    try {
      await api('/api/system/ups/cancel', { method: 'POST' });
      const settings = await api<SettingsResponse>('/api/system/settings');
      const ups = settings.ups;
      applyStatus(ups.status);
      shuttingDown = ups.status?.shuttingDown ?? false;
      saved = 'Shutdown cancelled; workloads restored.';
    } catch (e) {
      error = message(e, 'Failed to cancel the shutdown');
    } finally {
      cancelling = false;
    }
  }

  async function load() {
    loading = true;
    error = '';
    loaded = false;
    try {
      const settings = await api<SettingsResponse>('/api/system/settings');
      const ups = settings.ups;
      enabled = ups.enabled;
      host = ups.host;
      port = String(ups.port || 3493);
      upsName = ups.upsName;
      trigger = ups.shutdownTrigger;
      batteryPercent = String(ups.batteryPercent);
      onBatterySeconds = String(ups.onBatterySeconds);
      gracefulVmTimeoutSeconds = String(ups.gracefulVmTimeoutSeconds);
      credentialsSet = ups.credentialsSet;
      statusText = ups.status?.status ?? '';
      statusConnected = ups.status?.connected ?? false;
      statusError = ups.status?.lastError ?? '';
      shuttingDown = ups.status?.shuttingDown ?? false;
      loaded = true;
    } catch (e) {
      error = message(e, 'Failed to load UPS settings');
    } finally {
      loading = false;
    }
  }

  function credentialsBody(): Record<string, string> {
    if (clearCredentials) return { username: '', password: '' };
    if (!username && !password) return {};
    return { username, password };
  }

  async function save() {
    if (!loaded) return;
    if (enabled && (!host.trim() || !upsName.trim())) {
      error = 'A UPS host and name are required when the client is enabled.';
      return;
    }
    if (!clearCredentials && (username || password) && (!username || !password)) {
      error = 'Enter both a username and a password, or leave both empty.';
      return;
    }
    const portValue = intField(port, 'Port');
    if (portValue === null) return;
    const batteryValue = intField(batteryPercent, 'Battery percent');
    if (batteryValue === null) return;
    const onBatteryValue = intField(onBatterySeconds, 'On-battery seconds');
    if (onBatteryValue === null) return;
    const gracefulValue = intField(gracefulVmTimeoutSeconds, 'Graceful VM timeout');
    if (gracefulValue === null) return;
    saving = true;
    error = '';
    saved = '';
    testResult = null;
    try {
      const body = {
        ups: {
          enabled,
          host,
          port: portValue,
          upsName,
          shutdownTrigger: trigger,
          batteryPercent: batteryValue,
          onBatterySeconds: onBatteryValue,
          gracefulVmTimeoutSeconds: gracefulValue,
          ...credentialsBody()
        }
      };
      const settings = await api<SettingsResponse>('/api/system/settings', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body)
      });
      credentialsSet = settings.ups.credentialsSet;
      applyStatus(settings.ups.status);
      username = '';
      password = '';
      clearCredentials = false;
      saved = 'UPS settings saved.';
    } catch (e) {
      error = message(e, 'Failed to save UPS settings');
    } finally {
      saving = false;
    }
  }

  async function test() {
    // Probe the *form* values so Test works before saving and never reports a
    // previously saved host. The server validates the body with the same
    // normalize as a save.
    const portValue = intField(port, 'Port');
    if (portValue === null) return;
    const credentials = credentialsBody();
    testing = true;
    error = '';
    testResult = null;
    try {
      testResult = await api<TestResponse>('/api/system/ups/test', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host, port: portValue, upsName, ...credentials })
      });
      // Refresh the status block so it agrees with the inline result.
      try {
        const settings = await api<SettingsResponse>('/api/system/settings');
        applyStatus(settings.ups.status);
      } catch {
        // A status refresh failure must not fail the successful probe.
      }
    } catch (e) {
      error = message(e, 'Failed to reach the UPS server');
    } finally {
      testing = false;
    }
  }

  onMount(load);
</script>

<div class="card">
  <h2 class="mb-2 text-lg font-bold">UPS</h2>
  <p class="mb-3 text-sm text-gray-400">
    Watch an external UPS over the network with the NUT protocol and shut this
    node down gracefully before the battery runs out. The API connects to an
    existing <code class="font-mono">upsd</code> — there is no USB handling. The
    UPS host must also be allowed by the operator's
    <code class="font-mono">networkPolicy.upsCIDR</code>.
  </p>

  {#if loading}
    <p class="text-sm text-gray-500">Loading UPS settings…</p>
  {:else if !loaded}
    {#if error}
      <p class="mb-3 text-sm text-red-400" role="alert">{error}</p>
    {/if}
    <button class="btn" on:click={load}>Retry</button>
  {:else}
    {#if error}
      <p class="mb-3 text-sm text-red-400" role="alert">{error}</p>
    {/if}
    {#if saved}
      <p class="mb-3 text-sm text-green-400" role="status">{saved}</p>
    {/if}

    <div class="mb-4 rounded border border-naslos-border p-3 text-sm">
      <div class="flex items-center gap-2">
        <span
          class="inline-block h-2.5 w-2.5 rounded-full {statusConnected
            ? statusText.toLowerCase().includes('battery')
              ? 'bg-amber-400'
              : 'bg-green-500'
            : 'bg-red-500'}"
        ></span>
        <span>Status: <strong>{statusConnected ? statusText || 'unknown' : 'not connected'}</strong></span>
      </div>
      {#if statusError}
        <p class="mt-1 text-xs text-red-400">{statusError}</p>
      {/if}
      {#if shuttingDown}
        <div class="mt-2 flex flex-wrap items-center gap-2">
          <button class="btn" on:click={cancelShutdown} disabled={cancelling}>
            {cancelling ? 'Cancelling…' : 'Cancel shutdown'}
          </button>
          <span class="text-xs text-gray-400">Stops the shutdown and restores VMs and apps.</span>
        </div>
      {/if}
    </div>

    <label class="mb-3 flex items-center gap-2 text-sm">
      <input type="checkbox" bind:checked={enabled} />
      Enable the network UPS client
    </label>

    <div class="mb-3 grid gap-3 sm:grid-cols-2">
      <label class="block text-sm">
        <span class="mb-1 block text-gray-400">UPS server host</span>
        <input class="input w-full" bind:value={host} placeholder="ups.lan or 10.0.0.5" />
      </label>
      <label class="block text-sm">
        <span class="mb-1 block text-gray-400">Port</span>
        <input class="input w-full" type="number" min="1" max="65535" bind:value={port} />
      </label>
      <label class="block text-sm">
        <span class="mb-1 block text-gray-400">UPS name</span>
        <input class="input w-full" bind:value={upsName} placeholder="nas" />
      </label>
      <label class="block text-sm">
        <span class="mb-1 block text-gray-400">Graceful VM timeout (seconds)</span>
        <input
          class="input w-full"
          type="number"
          min="30"
          max="1800"
          bind:value={gracefulVmTimeoutSeconds}
        />
      </label>
    </div>

    <fieldset class="mb-3">
      <legend class="mb-1 text-sm text-gray-400">Shut down when</legend>
      <label class="mr-4 inline-flex items-center gap-2 text-sm">
        <input type="radio" bind:group={trigger} value="batteryPercent" />
        Battery at or below
        <input
          class="input w-20"
          type="number"
          min="1"
          max="99"
          bind:value={batteryPercent}
          disabled={trigger !== 'batteryPercent'}
        />%
      </label>
      <label class="inline-flex items-center gap-2 text-sm">
        <input type="radio" bind:group={trigger} value="secondsOnBattery" />
        On battery for
        <input
          class="input w-24"
          type="number"
          min="30"
          bind:value={onBatterySeconds}
          disabled={trigger !== 'secondsOnBattery'}
        />s
      </label>
    </fieldset>

    <fieldset class="mb-4">
      <legend class="mb-1 text-sm text-gray-400">
        Credentials {credentialsSet ? '(set)' : '(optional, read-only variables need none)'}
      </legend>
      <div class="grid gap-3 sm:grid-cols-2">
        <label class="block text-sm">
          <span class="mb-1 block text-gray-400">Username</span>
          <input class="input w-full" bind:value={username} autocomplete="off" />
        </label>
        <label class="block text-sm">
          <span class="mb-1 block text-gray-400">Password</span>
          <input class="input w-full" type="password" bind:value={password} autocomplete="new-password" />
        </label>
      </div>
      {#if credentialsSet}
        <label class="mt-2 flex items-center gap-2 text-sm">
          <input type="checkbox" bind:checked={clearCredentials} />
          Clear the stored credentials
        </label>
      {/if}
    </fieldset>

    <div class="flex flex-wrap items-center gap-3">
      <button class="btn" on:click={save} disabled={saving || !loaded}>
        {saving ? 'Saving…' : 'Save'}
      </button>
      <button class="btn" on:click={test} disabled={!loaded || testing || !host || !upsName}>
        {testing ? 'Testing…' : 'Test connection'}
      </button>
      {#if testResult}
        <span class="text-sm text-green-400" role="status">
          {testResult.status}
          {#if testResult.batteryPercent != null}· {testResult.batteryPercent}%{/if}
          {#if testResult.runtimeSeconds != null}· {Math.round(testResult.runtimeSeconds / 60)}m runtime{/if}
        </span>
      {/if}
    </div>
  {/if}
</div>
