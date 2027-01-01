<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let loading = true;
  // Fail closed: until a GET succeeds with a real `shareLinks` object, the
  // editable form and Save stay hidden so defaults can never be PUT over the
  // live settings (which would disable every share link).
  let loaded = false;
  let saving = false;
  let error = '';
  let success = '';
  let enabled = false;
  let publicReach = false;
  let maxExpiryDays = 90;
  let publicUrl = '';
  let publicDomain = '';
  let publicDnsError = '';

  function extractShareLinks(value: any): Record<string, any> | null {
    if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
    const s = value.shareLinks;
    if (!s || typeof s !== 'object' || Array.isArray(s)) return null;
    return s;
  }

  function applyShareLinks(s: Record<string, any>) {
    enabled = Boolean(s.enabled);
    publicReach = Boolean(s.publicReach);
    maxExpiryDays = Number.isFinite(Number(s.maxExpiryDays)) ? Number(s.maxExpiryDays) : 90;
    publicUrl = typeof s.publicUrl === 'string' ? s.publicUrl : '';
    publicDomain = typeof s.publicDomain === 'string' ? s.publicDomain : '';
    publicDnsError = typeof s.publicDnsError === 'string' ? s.publicDnsError : '';
  }

  async function load() {
    loading = true;
    loaded = false;
    error = '';
    success = '';
    try {
      const doc = await api<any>('/api/system/settings');
      const shareLinks = extractShareLinks(doc);
      if (!shareLinks) {
        throw new Error('The server returned an unexpected share link settings response.');
      }
      applyShareLinks(shareLinks);
      loaded = true;
    } catch (e) {
      error = e instanceof ApiError ? e.message : e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  async function save() {
    if (!loaded || saving) return;
    saving = true;
    error = '';
    success = '';
    try {
      const days = Number(maxExpiryDays);
      const doc = await api<any>('/api/system/settings', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          shareLinks: {
            enabled,
            publicReach: enabled ? publicReach : false,
            maxExpiryDays: Number.isFinite(days) ? Math.trunc(days) : 90
          }
        })
      });
      const shareLinks = extractShareLinks(doc);
      if (shareLinks) applyShareLinks(shareLinks);
      success = 'Share link settings saved.';
    } catch (e) {
      error = e instanceof ApiError ? e.message : e instanceof Error ? e.message : String(e);
    } finally {
      saving = false;
    }
  }

  onMount(() => {
    void load();
  });
</script>

<section class="card mb-4" aria-labelledby="share-links-admin-title" data-testid="share-links-admin">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div class="min-w-0">
      <h3 id="share-links-admin-title" class="flex items-center gap-2 font-bold">
        <Icon name="link" size={16} /> Share link settings
      </h3>
      <p class="mt-1 text-sm text-gray-400">
        Share links are off after an upgrade until an administrator enables them. Disabling
        them disables every existing link at once.
      </p>
    </div>
    {#if !loading}
      <Button size="sm" variant="secondary" on:click={load} disabled={saving}>
        Refresh
      </Button>
    {/if}
  </div>

  {#if loading}
    <p class="mt-3 text-sm text-gray-400" role="status">Loading share link settings…</p>
  {:else if !loaded}
    {#if error}
      <div role="alert" class="callout callout-bad mt-3">{error}</div>
    {/if}
    <div class="mt-3">
      <Button size="sm" variant="secondary" on:click={load}>Retry</Button>
    </div>
  {:else}
    {#if error}
      <div role="alert" class="callout callout-bad mt-3">{error}</div>
    {/if}
    {#if success}
      <div role="status" class="callout callout-ok mt-3">{success}</div>
    {/if}
    <div class="mt-4 space-y-4">
      <label class="flex items-start gap-3 text-sm">
        <input
          type="checkbox"
          aria-label="Enable share links"
          class="mt-1"
          checked={enabled}
          on:change={(e) => (enabled = e.currentTarget.checked)}
        />
        <span>
          <span class="font-medium">Enable share links</span>
          <span class="block text-xs text-gray-400">
            Allows creating download-only links served from the isolated /s listener.
          </span>
        </span>
      </label>

      <label class="flex items-start gap-3 text-sm">
        <input
          type="checkbox"
          aria-label="Public share reach"
          class="mt-1"
          checked={publicReach}
          disabled={!enabled || saving}
          on:change={(e) => (publicReach = e.currentTarget.checked)}
        />
        <span>
          <span class="font-medium">Public share reach (share.&lt;domain&gt;)</span>
          <span class="block text-xs text-gray-400">
            Publishes the share listener on the managed domain with public app records. Requires
            a domain with public app records enabled and no app using the reserved share label.
          </span>
          {#if enabled && publicReach && publicUrl}
            <span class="mt-1 block break-all font-mono text-xs text-naslos-link">{publicUrl}</span>
          {:else if enabled && publicReach && publicDomain}
            <span class="mt-1 block font-mono text-xs text-gray-400">share.{publicDomain}</span>
          {/if}
          {#if publicDnsError}
            <span class="mt-1 block text-xs text-red-300" role="alert">{publicDnsError}</span>
          {/if}
        </span>
      </label>

      <label class="block max-w-xs text-sm">
        <span class="font-medium">Maximum link lifetime (days)</span>
        <input
          type="number"
          aria-label="Maximum link lifetime (days)"
          min="1"
          max="3650"
          step="1"
          class="input mt-1 w-full"
          value={maxExpiryDays}
          disabled={saving}
          on:input={(e) => (maxExpiryDays = Number(e.currentTarget.value))}
        />
        <span class="mt-1 block text-xs text-gray-400">
          Default expiry is 7 days; administrators may allow up to this maximum (default 90).
        </span>
      </label>

      <div class="flex flex-wrap items-center gap-3">
        <Button size="sm" loading={saving} disabled={saving} on:click={save}>
          Save share link settings
        </Button>
      </div>
    </div>
  {/if}
</section>
