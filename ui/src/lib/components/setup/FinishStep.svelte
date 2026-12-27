<script lang="ts">
  import { createEventDispatcher } from 'svelte';
  import { goto } from '$app/navigation';
  import { ApiError } from '$lib/api';
  import {
    PERSISTED_SETUP_STEPS,
    SETUP_STEPS,
    completedStepCount,
    stepStatus
  } from '$lib/easy/setup';
  import { completeSetup } from '$lib/stores/shell';
  import Button from '../Button.svelte';
  import StatusBadge from '../StatusBadge.svelte';

  export let steps: Record<string, string> = {};

  const dispatch = createEventDispatcher<{ back: void }>();

  let finishing = false;
  let error = '';

  $: total = PERSISTED_SETUP_STEPS.length;
  $: completed = completedStepCount(steps);
  $: percent = total > 0 ? Math.round((completed / total) * 100) : 0;
  $: reviewSteps = SETUP_STEPS.filter((step) => step.id !== 'finish');

  async function finish() {
    if (finishing) return;
    finishing = true;
    error = '';
    try {
      await completeSetup();
      await goto('/', { replaceState: true });
    } catch (e) {
      error =
        e instanceof ApiError
          ? e.message
          : 'Could not finish setup. Check the API connection and try again.';
      finishing = false;
    }
  }
</script>

<div>
  <p class="mb-4 text-sm text-gray-400">
    Here is where the wizard got to. Finish now and the dashboard opens; you can revisit any step
    from Settings later.
  </p>

  <div class="mb-4">
    <div class="mb-2 flex items-center justify-between text-sm">
      <span class="font-medium">Setup progress</span>
      <span class="text-gray-400">{completed} of {total} steps done or skipped</span>
    </div>
    <div
      class="h-2 overflow-hidden rounded-full bg-naslos-border"
      role="progressbar"
      aria-label="Setup progress"
      aria-valuemin="0"
      aria-valuemax={total}
      aria-valuenow={completed}
    >
      <div class="h-full rounded-full bg-naslos-primary" style={`width: ${percent}%`}></div>
    </div>
  </div>

  <ul class="space-y-2">
    {#each reviewSteps as step (step.id)}
      {@const status = stepStatus(steps, step.id)}
      <li class="flex items-center justify-between gap-3 rounded-lg border border-naslos-border px-3 py-2">
        <div class="min-w-0">
          <p class="font-medium">{step.label}</p>
          <p class="text-xs text-gray-500">{step.summary}</p>
        </div>
        <StatusBadge
          tone={status === 'done' ? 'ok' : status === 'skipped' ? 'neutral' : 'warn'}
          label={status === 'done' ? 'Done' : status === 'skipped' ? 'Skipped' : 'Not set up'}
        />
      </li>
    {/each}
  </ul>

  {#if error}
    <p role="alert" class="callout callout-bad mt-4">{error}</p>
  {/if}

  <div class="mt-6 flex flex-wrap items-center gap-3 border-t border-naslos-border pt-4">
    <Button variant="secondary" disabled={finishing} on:click={() => dispatch('back')}>Back</Button>
    <Button loading={finishing} disabled={finishing} on:click={finish}>Finish setup</Button>
  </div>
</div>
