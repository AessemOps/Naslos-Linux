<script lang="ts">
  import { goto } from '$app/navigation';
  import { onMount } from 'svelte';
  import Button from '$lib/components/Button.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import { completeSetup, loadShell, setupState } from '$lib/stores/shell';

  let skipping = false;
  let error = '';

  onMount(() => {
    void loadShell();
  });

  async function skipSetup() {
    if (skipping) return;
    skipping = true;
    error = '';
    try {
      await completeSetup();
      await goto('/', { replaceState: true });
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      skipping = false;
    }
  }
</script>

<div class="mx-auto max-w-3xl">
  <PageHeader
    title="First-time setup"
    subtitle="A guided path to a ready-to-use node."
    breadcrumbs={[{ label: 'Setup' }]}
  />

  {#if $setupState?.completed}
    <section class="card" aria-labelledby="setup-complete-title">
      <div class="mb-3 flex items-center gap-3">
        <Icon name="circle-check" size={28} label="Setup complete" />
        <h2 id="setup-complete-title" class="text-xl font-bold">Setup is complete</h2>
      </div>
      <p class="mb-5 text-sm text-gray-400">
        This node has finished first-time setup. You can run setup again from Settings whenever you
        want to revisit storage or the household defaults.
      </p>
      <Button href="/">Go to dashboard</Button>
    </section>
  {:else}
    <section class="card" aria-labelledby="setup-welcome-title">
      <div class="mb-3 flex items-center gap-3">
        <Icon name="compass" size={28} label="Setup" />
        <h2 id="setup-welcome-title" class="text-xl font-bold">Welcome to Naslos</h2>
      </div>
      <p class="mb-4 text-sm text-gray-400">
        The guided setup wizard will walk through storage, folders, people, alerts, remote access,
        backups and starter apps. Until then you can skip setup and configure the node from the
        full interface; setup can be run again from Settings at any time.
      </p>
      {#if $setupState && Object.keys($setupState.steps).length > 0}
        <dl class="mb-5 grid gap-2 sm:grid-cols-2">
          {#each Object.entries($setupState.steps) as [step, status]}
            <div class="flex items-center justify-between rounded-lg border border-naslos-border px-3 py-2">
              <dt class="text-sm capitalize">{step.replace(/[-_]/g, ' ')}</dt>
              <dd class="badge {status === 'done' ? 'badge-ok' : 'badge-neutral'}">{status}</dd>
            </div>
          {/each}
        </dl>
      {/if}
      {#if error}
        <div role="alert" class="callout callout-bad">{error}</div>
      {/if}
      <div class="flex flex-wrap items-center gap-3">
        <Button loading={skipping} disabled={skipping} on:click={skipSetup}>Skip setup</Button>
        <span class="text-sm text-gray-400">You can finish the wizard later from Settings.</span>
      </div>
    </section>
  {/if}
</div>
