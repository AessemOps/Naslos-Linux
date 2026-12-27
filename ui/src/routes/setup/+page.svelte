<script lang="ts">
  import { goto } from '$app/navigation';
  import { onMount, tick } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import {
    SETUP_STEPS,
    completedStepCount,
    firstIncompleteStep,
    isSkippableStep,
    nextStepId,
    previousStepId,
    stepStatus,
    type SetupStepId
  } from '$lib/easy/setup';
  import Button from '$lib/components/Button.svelte';
  import ErrorState from '$lib/components/ErrorState.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import AlertsStep from '$lib/components/setup/AlertsStep.svelte';
  import AppsStep from '$lib/components/setup/AppsStep.svelte';
  import BackupStep from '$lib/components/setup/BackupStep.svelte';
  import FinishStep from '$lib/components/setup/FinishStep.svelte';
  import FoldersStep from '$lib/components/setup/FoldersStep.svelte';
  import PeopleStep from '$lib/components/setup/PeopleStep.svelte';
  import RemoteAccessStep from '$lib/components/setup/RemoteAccessStep.svelte';
  import ServerBasicsStep from '$lib/components/setup/ServerBasicsStep.svelte';
  import StorageStep from '$lib/components/setup/StorageStep.svelte';
  import WelcomeStep from '$lib/components/setup/WelcomeStep.svelte';
  import {
    completeSetup,
    loadShell,
    setSetupStateFromResponse,
    setupState,
    shellLoaded
  } from '$lib/stores/shell';

  let skipping = false;
  let skipError = '';
  let stepError = '';
  let busy = false;
  let stepWorking = false;
  let initialized = false;
  let currentId: SetupStepId = 'welcome';
  let headingEl: HTMLHeadingElement | null = null;
  let pendingStorageDone: Promise<boolean> | null = null;

  $: steps = $setupState?.steps ?? {};
  $: persistedTotal = SETUP_STEPS.length - 1;
  $: persistedDone = completedStepCount(steps);
  $: navigationLocked = busy || stepWorking;

  function stepFor(id: SetupStepId) {
    return SETUP_STEPS.find((step) => step.id === id) ?? SETUP_STEPS[0];
  }

  function stepIndex(id: SetupStepId) {
    return SETUP_STEPS.findIndex((step) => step.id === id);
  }

  onMount(() => {
    void loadShell();
  });

  $: if ($setupState && !initialized) {
    initialized = true;
    void goToStep(firstIncompleteStep($setupState.steps));
  }

  async function goToStep(id: SetupStepId) {
    currentId = id;
    stepError = '';
    await tick();
    headingEl?.focus();
  }

  async function markStep(id: SetupStepId, status: 'done' | 'skipped', advance: boolean) {
    if (busy) return false;
    busy = true;
    stepError = '';
    try {
      const data = await api<any>(`/api/setup/steps/${encodeURIComponent(id)}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ status })
      });
      setSetupStateFromResponse(data);
      if (advance && currentId === id) {
        const next = nextStepId(id) ?? 'finish';
        await goToStep(next);
      }
      return true;
    } catch (e) {
      stepError =
        e instanceof ApiError
          ? e.message
          : 'Could not save setup progress. Check the API connection and try again.';
      return false;
    } finally {
      busy = false;
    }
  }

  async function onNext(id: SetupStepId) {
    if (currentId !== id) return;
    await markStep(id, 'done', true);
  }

  async function onSkip(id: SetupStepId) {
    if (currentId !== id) return;
    if (!isSkippableStep(id)) return;
    await markStep(id, 'skipped', true);
  }

  async function onStorageComplete(id: SetupStepId) {
    if (currentId !== id) return;
    await markStep(id, 'done', true);
  }

  async function onStorageJobSucceeded(id: SetupStepId) {
    if (currentId !== id) return;
    pendingStorageDone = markStep(id, 'done', false);
    await pendingStorageDone;
  }

  async function advanceFromStorage(id: SetupStepId) {
    if (currentId !== id) return;
    let saved = false;
    if (pendingStorageDone) {
      saved = await pendingStorageDone;
    } else {
      saved = stepStatus(steps, 'storage') === 'done';
    }
    if (!saved) {
      saved = await markStep('storage', 'done', false);
    }
    if (!saved) return;
    const next = nextStepId('storage') ?? 'finish';
    await goToStep(next);
  }

  function onStepWorking(active: boolean) {
    stepWorking = active;
  }

  async function back() {
    if (navigationLocked) return;
    const previous = previousStepId(currentId);
    if (previous) await goToStep(previous);
  }

  function jumpTo(id: SetupStepId) {
    if (navigationLocked) return;
    void goToStep(id);
  }

  async function skipSetup() {
    if (skipping || navigationLocked) return;
    skipping = true;
    skipError = '';
    try {
      await completeSetup();
      await goto('/', { replaceState: true });
    } catch (e) {
      skipError = e instanceof Error ? e.message : String(e);
    } finally {
      skipping = false;
    }
  }

  async function retryShell() {
    await loadShell(true);
  }
</script>

<div class="mx-auto max-w-4xl">
  <PageHeader
    title="First-time setup"
    subtitle="A guided path to a ready-to-use node."
    breadcrumbs={[{ label: 'Setup' }]}
  >
    <svelte:fragment slot="actions">
      {#if $setupState && !$setupState.completed}
        <div class="flex flex-wrap items-center gap-2">
          <span class="text-sm text-gray-400" aria-live="polite">
            Step {stepIndex(currentId) + 1} of {SETUP_STEPS.length}
          </span>
          <Button
            variant="secondary"
            loading={skipping}
            disabled={skipping || navigationLocked}
            on:click={skipSetup}
          >
            Skip setup
          </Button>
        </div>
      {/if}
    </svelte:fragment>
  </PageHeader>

  {#if skipError}
    <p role="alert" class="callout callout-bad mb-4">{skipError}</p>
  {/if}

  {#if !$shellLoaded}
    <div class="card">
      <p class="text-sm text-gray-400" role="status" aria-busy="true">Loading setup…</p>
    </div>
  {:else if $setupState === null}
    <ErrorState message="Could not load the setup state. Check the API connection." retry={retryShell} />
  {:else if $setupState.completed}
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
    <nav aria-label="Setup steps" class="mb-5">
      <ol class="flex flex-wrap gap-2">
        {#each SETUP_STEPS as step, index (step.id)}
          {@const status = stepStatus(steps, step.id)}
          <li>
            <button
              type="button"
              class="rounded-lg border px-3 py-1.5 text-sm disabled:cursor-not-allowed disabled:opacity-50 {step.id === currentId
                ? 'border-naslos-accent bg-naslos-primary/10 font-medium text-naslos-strong'
                : 'border-naslos-border text-gray-400 hover:border-naslos-accent'}"
              aria-current={step.id === currentId ? 'step' : undefined}
              disabled={navigationLocked}
              on:click={() => jumpTo(step.id)}
            >
              {index + 1}. {step.label}{#if status === 'done'}<span class="sr-only"> (done)</span>{:else if status === 'skipped'}<span class="sr-only"> (skipped)</span>{/if}
            </button>
          </li>
        {/each}
      </ol>
      <p class="mt-2 text-xs text-gray-500">
        {persistedDone} of {persistedTotal} steps done or skipped
      </p>
      <p class="sr-only" aria-live="polite">
        Step {stepIndex(currentId) + 1} of {SETUP_STEPS.length}: {stepFor(currentId).label}
      </p>
    </nav>

    {#if stepError}
      <p role="alert" class="callout callout-bad mb-4">{stepError}</p>
    {/if}

    <section class="card" aria-labelledby="setup-step-heading">
      <h2 id="setup-step-heading" tabindex="-1" bind:this={headingEl} class="mb-1 text-xl font-bold focus:outline-none">
        {stepFor(currentId).label}
      </h2>
      <p class="mb-5 text-sm text-gray-400">{stepFor(currentId).summary}</p>

      {#if currentId === 'welcome'}
        <WelcomeStep
          on:next={() => onNext('welcome')}
          on:back={back}
        />
      {:else if currentId === 'server'}
        <ServerBasicsStep
          on:working={(event) => onStepWorking(event.detail)}
          on:next={() => onNext('server')}
          on:back={back}
        />
      {:else if currentId === 'storage'}
        <StorageStep
          busy={busy}
          on:working={(event) => onStepWorking(event.detail)}
          on:back={back}
          on:complete={() => onStorageComplete('storage')}
          on:next={() => advanceFromStorage('storage')}
          on:job-succeeded={() => onStorageJobSucceeded('storage')}
        />
      {:else if currentId === 'folders'}
        <FoldersStep
          on:working={(event) => onStepWorking(event.detail)}
          on:next={() => onNext('folders')}
          on:skip={() => onSkip('folders')}
          on:back={back}
        />
      {:else if currentId === 'people'}
        <PeopleStep
          on:working={(event) => onStepWorking(event.detail)}
          on:next={() => onNext('people')}
          on:skip={() => onSkip('people')}
          on:back={back}
        />
      {:else if currentId === 'alerts'}
        <AlertsStep
          on:next={() => onNext('alerts')}
          on:skip={() => onSkip('alerts')}
          on:back={back}
        />
      {:else if currentId === 'remote'}
        <RemoteAccessStep
          on:next={() => onNext('remote')}
          on:skip={() => onSkip('remote')}
          on:back={back}
        />
      {:else if currentId === 'backup'}
        <BackupStep
          on:next={() => onNext('backup')}
          on:skip={() => onSkip('backup')}
          on:back={back}
        />
      {:else if currentId === 'apps'}
        <AppsStep
          on:next={() => onNext('apps')}
          on:skip={() => onSkip('apps')}
          on:back={back}
        />
      {:else}
        <FinishStep steps={steps} on:back={back} />
      {/if}
    </section>
  {/if}
</div>
