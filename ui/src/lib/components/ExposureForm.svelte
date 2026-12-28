<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { fetchRemoteAccessStatus } from '$lib/easy/remoteAccess';
  import Button from './Button.svelte';
  import FormField from './FormField.svelte';

  type ExposureLevel = 'local' | 'private' | 'public';

  interface Exposure {
    subdomain: string;
    tls: boolean;
    auth: boolean;
    level?: ExposureLevel;
    localOnly: boolean;
    internet: boolean;
    service?: string;
    port?: number;
    scheme?: string;
  }

  interface ServiceOption {
    name: string;
    port: number;
    scheme: string;
  }

  export let exposure: Exposure;
  export let baseDomain = '';
  export let selectableDomains: string[] = [];
  export let ssoDomains: string[] = [];
  export let services: ServiceOption[] = [];
  /** Whether the catalog/app exposure payload reports the D9 `levels` capability. */
  export let privateSupported = false;

  const dispatch = createEventDispatcher();

  // Set when changing the domain silently removes Authelia protection, so the
  // operator sees why the checkbox just cleared instead of finding out later.
  let domainAuthWarning = '';

  let remoteLoading = true;
  let remoteError = '';
  let remoteEnabled = false;
  let remoteConnected = false;
  let remoteManagedDomain: string | null = null;

  async function loadRemoteAccess() {
    remoteLoading = true;
    remoteError = '';
    try {
      const status = await fetchRemoteAccessStatus();
      remoteEnabled = Boolean(status?.enabled);
      remoteConnected = Boolean(status?.connected);
      remoteManagedDomain = status?.managedDomain || null;
    } catch (e) {
      remoteEnabled = false;
      remoteConnected = false;
      remoteManagedDomain = null;
      remoteError =
        e instanceof Error && e.message ? e.message : 'Could not check Remote access status.';
    } finally {
      remoteLoading = false;
    }
  }

  onMount(() => {
    void loadRemoteAccess();
  });

  function changed() {
    dispatch('change');
  }

  // Auth is only offered when the chosen domain is in the effective SSO list
  // (FR-APP-10). Derive it rather than reading it in a function called from the
  // template, which Svelte 5 would not track.
  $: authAllowed = ssoDomains.includes(baseDomain);

  function set<K extends keyof Exposure>(key: K, value: Exposure[K]) {
    exposure = { ...exposure, [key]: value };
    changed();
  }

  $: exposureLevel = exposure.level ?? (exposure.localOnly ? 'local' : 'public');

  function currentLevel(): ExposureLevel {
    return exposure.level ?? (exposure.localOnly ? 'local' : 'public');
  }

  // Private is usable only when the API reports the levels capability, TLS is
  // on, Remote access is connected, and a managed domain can publish its A
  // record. Otherwise it stays disabled with clear guidance (FR-NB-13/14).
  $: privateGuidance = !privateSupported
    ? 'not-supported'
    : !exposure.tls
      ? 'tls'
      : remoteLoading
        ? 'loading'
        : remoteError
          ? 'error'
          : !remoteEnabled || !remoteConnected
            ? 'not-connected'
            : !remoteManagedDomain
              ? 'no-managed-domain'
              : 'ready';
  $: privateUsable = privateGuidance === 'ready';

  function chooseLevel(value: ExposureLevel) {
    if (value === 'private' && !privateUsable) return;
    exposure = { ...exposure, level: value, localOnly: value === 'local' };
    changed();
  }

  // Private requires TLS (the API rejects Private without TLS). Turning TLS off
  // with Private selected falls back to Local so Save/Install never sends an
  // invalid level; the option stays disabled with TLS guidance.
  function setTls(value: boolean) {
    if (!value && currentLevel() === 'private') {
      exposure = { ...exposure, tls: false, level: 'local', localOnly: true };
    } else {
      exposure = { ...exposure, tls: value };
    }
    changed();
  }

  function setLocalOnly(value: boolean) {
    const level: ExposureLevel = value
      ? 'local'
      : exposure.level === 'local' || !exposure.level
        ? 'public'
        : exposure.level;
    exposure = { ...exposure, localOnly: value, level };
    changed();
  }

  function chooseTarget(value: string) {
    const svc = services.find((s) => `${s.name}:${s.port}` === value);
    if (svc) {
      exposure = { ...exposure, service: svc.name, port: svc.port, scheme: svc.scheme };
      changed();
    }
  }

  // Changing the domain must clear auth when the new domain is not SSO-protected
  // (the server rejects auth on a non-SSO domain). Done in the handler, not a
  // reactive statement, so it never rewrites the caller's exposure on load.
  function chooseDomain(value: string) {
    baseDomain = value;
    const wasProtected = exposure.auth;
    if (!ssoDomains.includes(value)) {
      exposure = { ...exposure, auth: false };
      domainAuthWarning = wasProtected
        ? `Authelia login was turned off because ${value} is not in the SSO domain list.`
        : '';
    } else {
      domainAuthWarning = '';
    }
    changed();
  }
</script>

<div class="space-y-5">
  <FormField
    label="Subdomain"
    id="exposure-subdomain"
    hint="Leave empty to keep the app cluster-internal (no route is created)."
  >
    <div class="flex flex-wrap items-center gap-2">
      <input
        id="exposure-subdomain"
        class="input flex-1"
        type="text"
        value={exposure.subdomain}
        placeholder="jellyfin"
        on:input={(e) => set('subdomain', (e.currentTarget as HTMLInputElement).value)}
      />
      {#if selectableDomains.length > 0}
        <span class="text-gray-400 text-sm">.</span>
        <select
          id="exposure-domain"
          class="input w-auto max-w-[14rem]"
          aria-label="Exposure base domain"
          value={baseDomain}
          on:change={(e) => chooseDomain((e.currentTarget as HTMLSelectElement).value)}
        >
          {#each selectableDomains as domain}
            <option value={domain}>{domain}</option>
          {/each}
        </select>
      {:else}
        <span class="text-gray-400 text-sm whitespace-nowrap">.{baseDomain}</span>
      {/if}
    </div>
    {#if domainAuthWarning}
      <p role="alert" class="text-xs text-amber-300 mt-2">{domainAuthWarning}</p>
    {/if}
  </FormField>

  {#if services.length > 0}
    <div>
      <label class="label" for="exposure-service">Route target</label>
      <select
        id="exposure-service"
        class="input"
        value={`${exposure.service ?? ''}:${exposure.port ?? ''}`}
        on:change={(e) => chooseTarget((e.currentTarget as HTMLSelectElement).value)}
      >
        {#if exposure.service}
          <option value={`${exposure.service}:${exposure.port ?? ''}`}>
            {exposure.service}:{exposure.port} ({exposure.scheme || 'http'}) — current
          </option>
        {/if}
        {#each services as svc}
          <option value={`${svc.name}:${svc.port}`}>{svc.name}:{svc.port} ({svc.scheme})</option>
        {/each}
      </select>
      <p class="text-xs text-gray-500 mt-1">
        The Service in the release this route forwards to.
      </p>
    </div>
  {:else if exposure.service}
    <div class="text-xs text-gray-500 border-t border-naslos-border pt-3">
      Routed to <span class="text-gray-300">{exposure.service}:{exposure.port}</span>
      ({exposure.scheme || 'http'}).
    </div>
  {/if}

  <label class="flex items-start gap-3 cursor-pointer">
    <input
      type="checkbox"
      class="mt-1"
      checked={exposure.tls}
      on:change={(e) => setTls((e.currentTarget as HTMLInputElement).checked)}
    />
    <span>
      <span class="font-medium">TLS</span>
      <span class="block text-xs text-gray-500">
        Serve over HTTPS using the domain's certificate Secret.
      </span>
    </span>
  </label>

  <label class={`flex items-start gap-3 ${authAllowed ? 'cursor-pointer' : 'opacity-60'}`}>
    <input
      type="checkbox"
      class="mt-1"
      checked={exposure.auth}
      disabled={!authAllowed}
      on:change={(e) => set('auth', (e.currentTarget as HTMLInputElement).checked)}
    />
    <span>
      <span class="font-medium">Require Authelia login</span>
      <span class="block text-xs {authAllowed ? 'text-gray-500' : 'text-amber-400'}">
        {authAllowed
          ? 'Protect this app with single sign-on.'
          : `Unavailable: ${baseDomain} is not in the SSO domain list.`}
      </span>
    </span>
  </label>

  <div>
    <label class="label" for="exposure-level">Exposure level</label>
    <select
      id="exposure-level"
      class="input"
      value={exposureLevel}
      aria-describedby="exposure-level-guidance"
      on:change={(e) => chooseLevel((e.currentTarget as HTMLSelectElement).value as ExposureLevel)}
    >
      <option value="local">Only at home</option>
      <option value="private" disabled={!privateUsable}>Home + my devices</option>
      <option value="public">Anyone on the Internet</option>
    </select>
    <div id="exposure-level-guidance" class="mt-1 space-y-1 text-xs">
      {#if privateGuidance === 'not-supported'}
        <p class="text-amber-300" data-testid="exposure-private-guidance">
          Needs Remote access: Home + my devices is not available on this server.
        </p>
      {:else if privateGuidance === 'tls'}
        <p class="text-amber-300" data-testid="exposure-private-guidance">
          Home + my devices requires TLS. Turn on TLS above to use it.
        </p>
      {:else if privateGuidance === 'loading'}
        <p class="text-gray-500" role="status" data-testid="exposure-private-guidance">
          Checking Remote access…
        </p>
      {:else if privateGuidance === 'error'}
        <p class="text-amber-300" data-testid="exposure-private-guidance">
          Could not check Remote access status, so Home + my devices is unavailable right now.
        </p>
        <Button variant="ghost" size="sm" on:click={loadRemoteAccess}>Retry</Button>
      {:else if privateGuidance === 'not-connected'}
        <p class="text-amber-300" data-testid="exposure-private-guidance">
          Remote access is not connected. <a class="text-naslos-link underline" href="/remote-access">Open Remote access</a>
          to connect it before using Home + my devices.
        </p>
      {:else if privateGuidance === 'no-managed-domain'}
        <p class="text-amber-300" data-testid="exposure-private-guidance">
          No managed domain is configured, so Home + my devices cannot publish a remote address.
          <a class="text-naslos-link underline" href="/domains">Add a managed domain</a>
          to use it.
        </p>
      {:else}
        <p class="text-gray-500" data-testid="exposure-private-guidance">
          Private publishes <span class="font-mono">{exposure.subdomain || 'app'}.{remoteManagedDomain}</span>
          to the NetBird address only and allows the LAN and NetBird ranges. Local allows only
          the LAN CIDR; Public uses the public route and DNS record.
        </p>
      {/if}
    </div>
  </div>

  <label class="flex items-start gap-3 cursor-pointer">
    <input
      type="checkbox"
      class="mt-1"
      checked={exposure.localOnly}
      on:change={(e) => setLocalOnly((e.currentTarget as HTMLInputElement).checked)}
    />
    <span>
      <span class="font-medium">Local network only</span>
      <span class="block text-xs text-gray-500">
        Allow only clients from the configured LAN CIDR.
      </span>
    </span>
  </label>

  <label class="flex items-start gap-3 cursor-pointer">
    <input
      type="checkbox"
      class="mt-1"
      checked={exposure.internet}
      on:change={(e) => set('internet', (e.currentTarget as HTMLInputElement).checked)}
    />
    <span>
      <span class="font-medium">Internet access</span>
      <span class="block text-xs text-gray-500">
        Let the app reach the public Internet (search engines, APIs, updates).
        Turn it off to keep it isolated to cluster DNS and other apps.
      </span>
    </span>
  </label>
</div>
