<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { formatInTimezone, isValidIanaTimezone } from '$lib/easy/timezone';
  import Button from '../Button.svelte';
  import ErrorState from '../ErrorState.svelte';
  import FormField from '../FormField.svelte';
  import LoadingState from '../LoadingState.svelte';
  import StepActions from './StepActions.svelte';

  interface ServerSettings {
    displayName: string;
    timezone: string;
  }

  interface SettingsResponse {
    server?: Partial<ServerSettings> | null;
  }

  const TIMEZONE_OPTIONS = [
    'UTC',
    'Europe/London',
    'Europe/Berlin',
    'Europe/Paris',
    'Europe/Madrid',
    'Europe/Rome',
    'Europe/Warsaw',
    'Europe/Stockholm',
    'Europe/Athens',
    'Europe/Moscow',
    'America/New_York',
    'America/Chicago',
    'America/Denver',
    'America/Los_Angeles',
    'America/Toronto',
    'America/Sao_Paulo',
    'Asia/Dubai',
    'Asia/Kolkata',
    'Asia/Singapore',
    'Asia/Tokyo',
    'Asia/Seoul',
    'Australia/Sydney',
    'Pacific/Auckland'
  ];

  const dispatch = createEventDispatcher<{ next: void; back: void; working: boolean }>();

  let loading = true;
  let loadError = '';
  let displayName = '';
  let timezone = '';
  let saving = false;
  let error = '';

  async function load() {
    loading = true;
    loadError = '';
    try {
      const data = await api<SettingsResponse>('/api/system/settings');
      displayName = typeof data?.server?.displayName === 'string' ? data.server.displayName : '';
      timezone = typeof data?.server?.timezone === 'string' ? data.server.timezone : '';
    } catch (e) {
      loadError =
        e instanceof ApiError
          ? e.message
          : 'Could not load the server settings. Check the API connection.';
    } finally {
      loading = false;
    }
  }

  function validateTimezone(value: string): string {
    const trimmed = value.trim();
    if (!trimmed) return '';
    if (trimmed.length > 64) return 'Use a timezone name of at most 64 characters.';
    if (!isValidIanaTimezone(trimmed)) {
      return 'Use a valid IANA timezone such as Europe/Berlin or UTC.';
    }
    return '';
  }

  async function save() {
    if (saving) return;
    error = '';
    const tzError = validateTimezone(timezone);
    if (tzError) {
      error = tzError;
      return;
    }
    if (displayName.trim().length > 64) {
      error = 'Use a display name of at most 64 characters.';
      return;
    }
    saving = true;
    dispatch('working', true);
    let saved = false;
    try {
      await api('/api/system/settings', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          server: { displayName: displayName.trim(), timezone: timezone.trim() }
        })
      });
      saved = true;
    } catch (e) {
      error =
        e instanceof ApiError
          ? e.message
          : 'Could not save the server settings. Check the API connection.';
    } finally {
      saving = false;
      dispatch('working', false);
    }
    if (saved) dispatch('next');
  }

  onMount(load);

  $: tzInvalid = Boolean(timezone.trim()) && !isValidIanaTimezone(timezone);
  $: tzPreview =
    timezone.trim() && !tzInvalid
      ? formatInTimezone(new Date(), timezone, { dateStyle: 'medium', timeStyle: 'short' })
      : '';
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Give this server a friendly name and choose the timezone new schedules start from. The preview
    below uses this timezone; normal timestamps stay in your browser's timezone and the node itself
    keeps running on UTC.
  </p>

  {#if loading}
    <LoadingState label="Loading server settings…" />
  {:else if loadError}
    <ErrorState message={loadError} retry={load} />
  {:else}
    {#if error}
      <div role="alert" class="callout callout-bad mb-4">{error}</div>
    {/if}

    <form class="space-y-4" on:submit|preventDefault={save}>
      <FormField
        label="Server display name"
        id="setup-display-name"
        hint="A friendly name for this node (stored in node settings; leave blank to unset)."
      >
        <input
          id="setup-display-name"
          type="text"
          class="input w-full"
          autocomplete="off"
          bind:value={displayName}
        />
      </FormField>

      <FormField
        label="Timezone"
        id="setup-timezone"
        hint="An IANA timezone name, for example Europe/Berlin or UTC."
      >
        <input
          id="setup-timezone"
          type="text"
          class="input w-full"
          list="setup-timezone-options"
          autocomplete="off"
          spellcheck="false"
          placeholder="UTC"
          bind:value={timezone}
        />
        <datalist id="setup-timezone-options">
          {#each TIMEZONE_OPTIONS as option (option)}
            <option value={option}></option>
          {/each}
        </datalist>
      </FormField>
      {#if tzInvalid}
        <p class="text-sm text-amber-300" aria-live="polite" data-testid="setup-timezone-invalid">
          Enter a valid IANA timezone to see the local time preview.
        </p>
      {:else if tzPreview}
        <p class="text-sm text-gray-400" aria-live="polite">Current time there: {tzPreview}</p>
      {/if}

      <StepActions
        showNext={false}
        busy={saving}
        on:back={() => dispatch('back')}
      />
      <div class="mt-3 flex flex-wrap items-center gap-3">
        <Button type="submit" loading={saving} disabled={saving}>Continue</Button>
      </div>
    </form>
  {/if}
</div>
