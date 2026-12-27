<script lang="ts">
  import { createEventDispatcher } from 'svelte';
  import Button from '../Button.svelte';

  export let showBack = true;
  export let backDisabled = false;
  export let skippable = false;
  export let showNext = true;
  export let nextLabel = 'Continue';
  export let nextLoading = false;
  export let nextDisabled = false;
  export let skipLabel = 'Skip this step';
  export let busy = false;
  export let hint = '';

  const dispatch = createEventDispatcher<{ back: void; skip: void; next: void }>();
</script>

<div class="mt-6 flex flex-wrap items-center gap-3 border-t border-naslos-border pt-4">
  {#if showBack}
    <Button
      variant="secondary"
      disabled={busy || backDisabled}
      on:click={() => dispatch('back')}>Back</Button
    >
  {/if}
  {#if showNext}
    <Button
      loading={nextLoading}
      disabled={nextDisabled || busy}
      on:click={() => dispatch('next')}>{nextLabel}</Button
    >
  {/if}
  {#if skippable}
    <Button
      variant="ghost"
      disabled={busy || nextLoading}
      on:click={() => dispatch('skip')}>{skipLabel}</Button
    >
  {/if}
  {#if hint}
    <span class="text-sm text-gray-400">{hint}</span>
  {/if}
</div>
