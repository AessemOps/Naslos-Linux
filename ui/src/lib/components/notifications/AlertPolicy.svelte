<script lang="ts">
  import { onMount } from 'svelte';
  import Button from '../Button.svelte';
  import ErrorState from '../ErrorState.svelte';
  import FormField from '../FormField.svelte';
  import LoadingState from '../LoadingState.svelte';
  import ChannelMessage from './ChannelMessage.svelte';
  import { errorText } from './types';
  import { api } from '$lib/api';

  interface AlertPolicy {
    enabled: boolean;
    poolWarningPercent: number;
    poolCriticalPercent: number;
    poolEmergencyPercent: number;
    quotaPercent: number;
    rearmMarginPercent: number;
  }

  let policy: AlertPolicy = {
    enabled: true,
    poolWarningPercent: 80,
    poolCriticalPercent: 90,
    poolEmergencyPercent: 95,
    quotaPercent: 90,
    rearmMarginPercent: 5
  };
  let loading = true;
  let loaded = false;
  let saving = false;
  let loadError = '';
  let message = '';
  let messageType: 'success' | 'error' | 'info' = 'success';

  async function load() {
    loading = true;
    loadError = '';
    try {
      const next = await api<AlertPolicy>('/api/notifications/policy');
      policy = {
        enabled: next.enabled,
        poolWarningPercent: next.poolWarningPercent,
        poolCriticalPercent: next.poolCriticalPercent,
        poolEmergencyPercent: next.poolEmergencyPercent,
        quotaPercent: next.quotaPercent,
        rearmMarginPercent: next.rearmMarginPercent
      };
      loaded = true;
    } catch (e) {
      loadError = 'Failed to load the capacity alert policy: ' + errorText(e);
      loaded = false;
    } finally {
      loading = false;
    }
  }

  async function save() {
    if (!loaded) {
      message = 'The alert policy could not be loaded; retry before saving.';
      messageType = 'error';
      return;
    }
    const invalid = validate();
    if (invalid) {
      message = invalid;
      messageType = 'error';
      return;
    }
    saving = true;
    message = '';
    try {
      await api('/api/notifications/policy', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(policy)
      });
      message = 'Capacity alert policy saved.';
      messageType = 'success';
      await load();
    } catch (e) {
      message = 'Error: ' + errorText(e);
      messageType = 'error';
    } finally {
      saving = false;
    }
  }

  // A cleared numeric input binds as null/undefined; sending that would be
  // silently dropped by the server. Refuse to save instead.
  function numeric(value: unknown): boolean {
    return typeof value === 'number' && Number.isInteger(value);
  }

  function validate(): string {
    const fields: Array<[string, unknown, number, number]> = [
      ['Pool warning %', policy.poolWarningPercent, 1, 100],
      ['Pool critical %', policy.poolCriticalPercent, 1, 100],
      ['Pool emergency %', policy.poolEmergencyPercent, 1, 100],
      ['Dataset quota %', policy.quotaPercent, 1, 100],
      ['Re-arm margin %', policy.rearmMarginPercent, 0, 99]
    ];
    for (const [label, value, min, max] of fields) {
      if (!numeric(value)) {
        return `${label} is required.`;
      }
      if ((value as number) < min || (value as number) > max) {
        return `${label} must be between ${min} and ${max}.`;
      }
    }
    if (
      !(
        policy.poolWarningPercent < policy.poolCriticalPercent &&
        policy.poolCriticalPercent < policy.poolEmergencyPercent
      )
    ) {
      return 'Pool thresholds must be strictly ascending (warning < critical < emergency).';
    }
    if (policy.rearmMarginPercent >= policy.poolWarningPercent) {
      return 'Re-arm margin must be below the pool warning threshold.';
    }
    if (policy.rearmMarginPercent >= policy.quotaPercent) {
      return 'Re-arm margin must be below the dataset quota threshold.';
    }
    return '';
  }

  onMount(() => {
    load();
  });
</script>

<div class="card space-y-4">
  <div>
    <h2 class="text-lg font-bold">Capacity &amp; Quota Alerts</h2>
    <p class="text-sm text-gray-400">
      Alert through every enabled channel when a pool crosses a usage threshold, a dataset quota
      nears full, or a scrub finds errors. Each threshold alerts once and re-arms only after usage
      drops below the threshold minus the re-arm margin.
    </p>
  </div>

  {#if loading}
    <LoadingState label="Loading alert policy..." />
  {:else if !loaded}
    <ErrorState message={loadError || 'The alert policy could not be loaded.'} retry={load} />
  {:else}
    <form class="space-y-4" on:submit|preventDefault={save}>
      <label class="flex cursor-pointer items-center gap-4">
        <input type="checkbox" bind:checked={policy.enabled} class="h-5 w-5 rounded" />
        <span>
          <span class="block font-medium">Enable capacity alerts</span>
          <span class="block text-sm text-gray-400"
            >Pool usage, dataset quota and scrub-error alerts.</span
          >
        </span>
      </label>

      <div class="grid gap-4 sm:grid-cols-2">
        <FormField label="Pool warning %" id="policy-warning">
          <input
            id="policy-warning"
            type="number"
            required
            min="1"
            max="100"
            bind:value={policy.poolWarningPercent}
            class="input w-full"
            aria-describedby="policy-warning-hint"
          />
          <p id="policy-warning-hint" class="mt-1 text-xs text-gray-500">
            A warning alert when a pool reaches this usage.
          </p>
        </FormField>

        <FormField label="Pool critical %" id="policy-critical">
          <input
            id="policy-critical"
            type="number"
            required
            min="1"
            max="100"
            bind:value={policy.poolCriticalPercent}
            class="input w-full"
          />
        </FormField>

        <FormField label="Pool emergency %" id="policy-emergency">
          <input
            id="policy-emergency"
            type="number"
            required
            min="1"
            max="100"
            bind:value={policy.poolEmergencyPercent}
            class="input w-full"
          />
        </FormField>

        <FormField label="Dataset quota %" id="policy-quota">
          <input
            id="policy-quota"
            type="number"
            required
            min="1"
            max="100"
            bind:value={policy.quotaPercent}
            class="input w-full"
          />
        </FormField>

        <FormField label="Re-arm margin %" id="policy-margin">
          <input
            id="policy-margin"
            type="number"
            required
            min="0"
            max="99"
            bind:value={policy.rearmMarginPercent}
            class="input w-full"
            aria-describedby="policy-margin-hint"
          />
          <p id="policy-margin-hint" class="mt-1 text-xs text-gray-500">
            How far usage must fall below a threshold before it alerts again.
          </p>
        </FormField>
      </div>

      <div class="flex flex-wrap gap-3">
        <Button type="submit" variant="primary" loading={saving}>Save Policy</Button>
      </div>
      <ChannelMessage message={message} type={messageType} />
    </form>
  {/if}
</div>
