<script lang="ts">
  import { interfaceMode, setInterfaceMode, shellLoaded, type InterfaceMode } from '$lib/stores/shell';
  import { sidebarCollapsed } from '$lib/stores/sidebar';
  import Icon from './Icon.svelte';

  let saving = false;
  let error = '';

  async function choose(mode: InterfaceMode) {
    if (saving || $interfaceMode === mode) return;
    saving = true;
    error = '';
    try {
      await setInterfaceMode(mode);
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      saving = false;
    }
  }
</script>

<div class="px-1 py-1">
  {#if $shellLoaded}
    <div
      class="flex items-center gap-1 rounded-lg border border-naslos-border bg-naslos-dark p-0.5 {$sidebarCollapsed
        ? 'lg:hidden'
        : ''}"
      role="group"
      aria-label="Interface mode"
    >
      <button
        type="button"
        class="min-h-8 flex-1 rounded-md px-2 py-1 text-xs font-medium {$interfaceMode === 'easy'
          ? 'bg-naslos-primary text-white'
          : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
        aria-pressed={$interfaceMode === 'easy'}
        disabled={saving}
        on:click={() => choose('easy')}
      >
        Easy
      </button>
      <button
        type="button"
        class="min-h-8 flex-1 rounded-md px-2 py-1 text-xs font-medium {$interfaceMode === 'advanced'
          ? 'bg-naslos-primary text-white'
          : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
        aria-pressed={$interfaceMode === 'advanced'}
        disabled={saving}
        on:click={() => choose('advanced')}
      >
        Advanced
      </button>
    </div>
    {#if $sidebarCollapsed}
      <button
        type="button"
        class="icon-btn hidden w-full text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong lg:inline-flex"
        aria-label={$interfaceMode === 'easy' ? 'Switch to Advanced mode' : 'Switch to Easy mode'}
        title={$interfaceMode === 'easy' ? 'Switch to Advanced mode' : 'Switch to Easy mode'}
        disabled={saving}
        on:click={() => choose($interfaceMode === 'easy' ? 'advanced' : 'easy')}
      >
        <Icon name={$interfaceMode === 'easy' ? 'layout-grid' : 'list'} />
      </button>
    {/if}
  {/if}
  {#if error}
    <p role="alert" class="mt-1 break-words px-1 text-xs text-red-300">{error}</p>
  {/if}
</div>
