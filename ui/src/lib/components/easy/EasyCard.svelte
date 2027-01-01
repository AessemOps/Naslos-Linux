<script lang="ts">
  import Button from '../Button.svelte';
  import Icon from '../Icon.svelte';
  import StatusBadge from '../StatusBadge.svelte';
  import { isAdmin } from '$lib/stores/shell';
  import type { Tone } from '$lib/status';

  export let id: string;
  export let title: string;
  export let icon = 'info';
  export let loading = false;
  export let loadingText = 'Checking…';
  export let error = '';
  export let onRetry: (() => void) | null = null;
  export let tone: Tone = 'neutral';
  export let statusLabel = '';
  export let detail = '';
  export let linkHref = '';
  export let linkLabel = '';

  $: titleId = `easy-${id}-title`;
</script>

<section class="card flex flex-col" aria-labelledby={titleId} data-testid={`easy-card-${id}`}>
  <div class="flex items-start gap-3">
    <div
      class="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg border border-naslos-border bg-naslos-dark text-gray-400"
      aria-hidden="true"
    >
      <Icon name={icon} size={20} />
    </div>
    <div class="min-w-0 flex-1">
      <h2 id={titleId} class="text-lg font-bold">{title}</h2>
      {#if loading}
        <p class="mt-1 text-sm text-gray-400" role="status" aria-busy="true">{loadingText}</p>
      {:else if error}
        <p class="mt-1 text-sm text-red-300" role="alert">{error}</p>
        {#if onRetry}
          <div class="mt-2">
            <Button variant="secondary" size="sm" on:click={onRetry}>Retry</Button>
          </div>
        {/if}
      {:else}
        {#if statusLabel}
          <div class="mt-2">
            <StatusBadge state="status" label={statusLabel} {tone} />
          </div>
        {/if}
        {#if detail}
          <p class="mt-2 text-sm text-gray-400">{detail}</p>
        {/if}
        <slot />
      {/if}
    </div>
  </div>
  {#if $isAdmin && linkHref && linkLabel}
    <a class="mt-4 inline-flex text-sm font-medium text-naslos-link hover:underline" href={linkHref}
      >{linkLabel}</a
    >
  {/if}
</section>
