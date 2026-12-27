<script lang="ts">
  import { createEventDispatcher, onDestroy, onMount } from 'svelte';
  import { ApiError } from '$lib/api';
  import { formatBytes } from '$lib/format';
  import {
    buildCreateApplyRequest,
    createApplyBlockedReason,
    planDataDisks
  } from '$lib/easy/setup';
  import {
    START_FRESH_CONFIRMATION,
    applySetupPlan,
    getSetupJob,
    getSetupPlan,
    type SetupApplyRequest,
    type SetupDiskView,
    type SetupImportablePool,
    type SetupJob,
    type SetupPlanId,
    type SetupPlanResponse,
    type SetupStoragePlan
  } from '$lib/setup';
  import Button from '../Button.svelte';
  import ErrorState from '../ErrorState.svelte';
  import FormField from '../FormField.svelte';
  import LoadingState from '../LoadingState.svelte';
  import StatusBadge from '../StatusBadge.svelte';

  export let busy = false;

  const dispatch = createEventDispatcher<{
    back: void;
    complete: void;
    next: void;
    'job-succeeded': void;
    working: boolean;
  }>();

  const PLAN_ORDER: SetupPlanId[] = ['most-space', 'balanced', 'most-protection'];
  const PLAN_LABELS: Record<SetupPlanId, string> = {
    'most-space': 'Most space',
    balanced: 'Balanced',
    'most-protection': 'Most protection'
  };
  const PLAN_DETAILS: Record<SetupPlanId, string> = {
    'most-space': 'Use as much disk space as possible. There is no protection if a disk fails.',
    balanced: 'Good usable space with protection against a disk failure where the disks allow it.',
    'most-protection': 'Keep your data safe even if more than one disk fails.'
  };

  type Mode = 'existing' | 'decide' | 'custom' | 'import';

  let loading = true;
  let loadError = '';
  let plan: SetupPlanResponse | null = null;
  let poolName = 'tank';
  let startFresh = false;
  let stage: 'choose' | 'review' | 'job' = 'choose';
  let mode: Mode = 'decide';
  let selectedPlanId: SetupPlanId = 'balanced';
  let selectedImports: string[] = [];
  let eraseChecked = new Set<string>();
  let keepExistingPools = false;
  let confirmText = '';
  let checkDrives = false;
  let applying = false;
  let applyError = '';
  let replanNotice = '';
  let job: SetupJob | null = null;
  let jobError = '';
  let pollError = '';
  let jobSucceeded = false;
  let succeededNotified = false;
  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let pollToken = 0;
  let destroyed = false;

  function errorText(e: unknown, fallback: string): string {
    return e instanceof Error && e.message ? e.message : fallback;
  }

  function isRunningJobConflict(e: unknown): boolean {
    return (
      e instanceof ApiError &&
      e.status === 409 &&
      e.message.toLowerCase().includes('storage setup job is already running')
    );
  }

  function isExpiredConsentError(e: unknown): boolean {
    if (!(e instanceof ApiError) || e.status !== 400) return false;
    const message = e.message.toLowerCase();
    return (
      message.includes('consent token') &&
      (message.includes('expired') ||
        message.includes('invalid') ||
        message.includes('malformed') ||
        message.includes('version') ||
        message.includes('issue time'))
    );
  }

  function stopPolling() {
    if (pollTimer) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
    pollToken += 1;
  }

  function availablePlanIds(source: SetupPlanResponse | null): SetupPlanId[] {
    if (!source?.plans) return [];
    return PLAN_ORDER.filter((id) => Boolean(source.plans![id]));
  }

  async function loadPlan(nextStartFresh = startFresh, nextPoolName = poolName) {
    loading = true;
    loadError = '';
    stopPolling();
    try {
      const data = await getSetupPlan({
        poolName: nextPoolName.trim() || undefined,
        startFresh: nextStartFresh
      });
      plan = data;
      startFresh = Boolean(data.startFresh);
      poolName = data.poolName || nextPoolName || 'tank';
      const importableNames = new Set((data.importablePools ?? []).map((pool) => pool.name));
      selectedImports = selectedImports.filter((name) => importableNames.has(name));
      const ids = availablePlanIds(data);
      if (!ids.includes(selectedPlanId)) {
        selectedPlanId = ids.includes('balanced') ? 'balanced' : ids[0] ?? 'balanced';
      }
      if (data.existingPoolsPresent && !startFresh) {
        mode = 'existing';
      } else if (mode === 'existing') {
        mode = 'decide';
      }
    } catch (e) {
      loadError = errorText(e, 'Could not plan storage. Check the API connection.');
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    void loadPlan();
  });

  onDestroy(() => {
    destroyed = true;
    stopPolling();
  });

  $: selectedPlan = plan?.plans?.[selectedPlanId] ?? null;
  $: selectedImportPools = (plan?.importablePools ?? []).filter((pool) =>
    selectedImports.includes(pool.name)
  );
  $: dataDisks = plan && selectedPlan ? planDataDisks(plan, selectedPlanId, startFresh) : [];
  $: existingNames = (plan?.existingPools ?? []).map((pool) => pool.name);
  $: planBlockedReason =
    plan && mode !== 'import'
      ? createApplyBlockedReason({
          planId: selectedPlan?.consentToken && selectedPlan ? selectedPlanId : '',
          consentToken: selectedPlan?.consentToken ?? '',
          startFresh,
          confirm: confirmText,
          dataDisks,
          checkedSerials: eraseChecked,
          existingPoolsPresent: Boolean(plan.existingPoolsPresent),
          keepExistingPools
        })
      : '';
  $: importBlockedReason = (() => {
    if (mode !== 'import') return '';
    if (!plan) return 'The plan is not loaded yet.';
    if (selectedImportPools.length === 0) return 'Choose at least one pool to import.';
    if (plan.existingPoolsPresent && !keepExistingPools) {
      return 'Tick the box to keep your existing pools untouched before importing.';
    }
    return '';
  })();

  function toggleImport(name: string) {
    selectedImports = selectedImports.includes(name)
      ? selectedImports.filter((entry) => entry !== name)
      : [...selectedImports, name];
  }

  function toggleErase(serial: string) {
    const next = new Set(eraseChecked);
    if (next.has(serial)) next.delete(serial);
    else next.add(serial);
    eraseChecked = next;
  }

  function openReview() {
    applyError = '';
    if (mode === 'import') {
      if (selectedImportPools.length === 0) {
        applyError = 'Choose at least one pool to import.';
        return;
      }
    } else if (!selectedPlan || !selectedPlan.consentToken) {
      applyError = 'Choose a storage plan first.';
      return;
    }
    stage = 'review';
  }

  async function beginStartFresh() {
    replanNotice = '';
    eraseChecked = new Set();
    keepExistingPools = false;
    confirmText = '';
    selectedImports = [];
    stage = 'choose';
    mode = 'decide';
    startFresh = true;
    await loadPlan(true, poolName);
  }

  async function apply() {
    if (applying || !plan) return;
    if (mode === 'import' ? importBlockedReason : planBlockedReason) return;
    applying = true;
    dispatch('working', true);
    let startedJob = false;
    applyError = '';
    replanNotice = '';
    let body: SetupApplyRequest;
    if (mode === 'import') {
      body = {
        action: 'import',
        importPools: selectedImportPools.map((entry) => ({
          name: entry.name,
          consentToken: entry.consentToken
        })),
        checkDrives
      };
    } else {
      if (!selectedPlan?.consentToken) {
        applying = false;
        dispatch('working', false);
        return;
      }
      body = buildCreateApplyRequest({
        planId: selectedPlanId,
        poolName: plan.poolName || poolName,
        consentToken: selectedPlan.consentToken,
        startFresh,
        confirm: confirmText,
        checkDrives,
        dataDisks,
        checkedSerials: eraseChecked
      });
    }
    try {
      const response = await applySetupPlan(body);
      job = response.job;
      jobError = '';
      pollError = '';
      jobSucceeded = false;
      succeededNotified = false;
      stage = 'job';
      startedJob = true;
      pollJob(response.jobId);
    } catch (e) {
      const message = errorText(e, 'Could not start storage setup. Check the API connection.');
      if (isRunningJobConflict(e)) {
        // Another setup job is still running: keep the reviewed plan and the
        // operator's ticks so Apply can be retried without re-consenting.
        applyError = `A storage setup job is already running. Wait for it to finish, then try again. (${message})`;
      } else if (isExpiredConsentError(e)) {
        eraseChecked = new Set();
        keepExistingPools = false;
        confirmText = '';
        replanNotice = `Storage plan expired, refreshed: review and confirm again. (${message})`;
        stage = 'choose';
        await loadPlan(startFresh, poolName);
      } else if (e instanceof ApiError && e.status === 409) {
        eraseChecked = new Set();
        keepExistingPools = false;
        confirmText = '';
        replanNotice = `A disk or pool changed since planning. Naslos refreshed the plan — please review and confirm again. (${message})`;
        stage = 'choose';
        await loadPlan(startFresh, poolName);
      } else {
        applyError = message;
      }
    } finally {
      applying = false;
      if (!startedJob) dispatch('working', false);
    }
  }

  function pollJob(jobId: string) {
    stopPolling();
    const token = pollToken;
    const schedule = (fn: () => void, delay: number) => {
      if (destroyed || token !== pollToken) return;
      pollTimer = setTimeout(fn, delay);
    };
    const tick = async () => {
      if (destroyed || token !== pollToken) return;
      try {
        const next = await getSetupJob(jobId);
        if (destroyed || token !== pollToken) return;
        pollError = '';
        job = next;
        jobError = '';
        if (next.state === 'running') {
          schedule(tick, 300);
          return;
        }
        if (next.state === 'succeeded') {
          jobSucceeded = true;
          dispatch('working', false);
          if (!succeededNotified) {
            succeededNotified = true;
            dispatch('job-succeeded');
          }
          return;
        }
        jobError = next.error || 'The storage setup job failed.';
        dispatch('working', false);
      } catch (e) {
        if (destroyed || token !== pollToken) return;
        if (e instanceof ApiError && (e.status === 404 || e.status === 410)) {
          jobError = errorText(e, 'The storage setup job is no longer available.');
          dispatch('working', false);
          return;
        }
        pollError = errorText(e, 'Could not read the storage setup job.');
        schedule(tick, 1000);
      }
    };
    pollTimer = setTimeout(tick, 150);
  }

  function backToPlan() {
    stopPolling();
    job = null;
    jobError = '';
    pollError = '';
    jobSucceeded = false;
    stage = 'choose';
    dispatch('working', false);
  }

  function diskLabel(disk: SetupDiskView): string {
    const model = disk.model?.trim() || 'unknown model';
    const serial = disk.serial?.trim() || 'unknown serial';
    return `Erase ${model} — serial ${serial} (${disk.device})`;
  }

  function contentsSummary(pool: SetupImportablePool): string {
    const parts: string[] = [];
    const datasets = pool.contents?.datasets?.length ?? 0;
    const shares = pool.contents?.shares?.length ?? 0;
    const apps = pool.contents?.apps?.length ?? 0;
    const vms = pool.contents?.vms?.length ?? 0;
    if (datasets) parts.push(`${datasets} dataset${datasets === 1 ? '' : 's'}`);
    if (shares) parts.push(`${shares} share${shares === 1 ? '' : 's'}`);
    if (apps) parts.push(`${apps} app${apps === 1 ? '' : 's'}`);
    if (vms) parts.push(`${vms} VM${vms === 1 ? '' : 's'}`);
    return parts.length > 0 ? parts.join(' · ') : 'No datasets, shares, apps or VMs recorded';
  }

  function contentsLines(pool: SetupImportablePool): Array<{ label: string; items: string[] }> {
    const contents = pool.contents;
    if (!contents) return [];
    const lines: Array<{ label: string; items: string[] }> = [];
    if (contents.datasets?.length) lines.push({ label: 'Datasets', items: contents.datasets });
    if (contents.shares?.length) lines.push({ label: 'Shares', items: contents.shares });
    if (contents.apps?.length) lines.push({ label: 'Apps', items: contents.apps });
    if (contents.vms?.length) lines.push({ label: 'VMs', items: contents.vms });
    return lines;
  }
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Naslos can plan your pools for you or import a pool that already exists on the disks. Nothing is
    changed until you review the plan and press Apply.
  </p>

  {#if replanNotice}
    <div role="alert" class="callout callout-warn mb-4" data-testid="setup-storage-replan">
      {replanNotice}
    </div>
  {/if}

  {#if loading}
    <LoadingState label="Checking disks and planning storage…" />
  {:else if loadError}
    <ErrorState message={loadError} retry={() => loadPlan()} />
  {:else if plan}
    {#if stage === 'job' && job}
      <section aria-labelledby="setup-storage-job-title" data-testid="setup-storage-job">
        <h3 id="setup-storage-job-title" class="text-lg font-bold">
          {jobSucceeded ? 'Storage is ready' : job.state === 'failed' ? 'Storage setup failed' : 'Setting up storage…'}
        </h3>
        <div class="mt-3">
          <div class="mb-2 flex items-center justify-between text-sm">
            <span aria-live="polite" role="status">
              {job.progress.completed} of {job.progress.total} steps complete
            </span>
            <span class="font-mono text-xs text-gray-500">{job.action}</span>
          </div>
          <div
            class="h-2 overflow-hidden rounded-full bg-naslos-border"
            role="progressbar"
            aria-label="Storage setup progress"
            aria-valuemin="0"
            aria-valuemax={job.progress.total}
            aria-valuenow={job.progress.completed}
          >
            <div
              class="h-full rounded-full bg-naslos-primary"
              style={`width: ${job.progress.total > 0 ? Math.round((job.progress.completed / job.progress.total) * 100) : 0}%`}
            ></div>
          </div>
        </div>

        <ol class="mt-4 space-y-2">
          {#each job.steps as step (step.id)}
            <li class="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-naslos-border px-3 py-2">
              <div class="min-w-0">
                <p class="font-medium">{step.label}</p>
                {#if step.message}
                  <p class="text-xs text-gray-400">{step.message}</p>
                {/if}
              </div>
              <StatusBadge
                state={step.state}
                label={step.state === 'succeeded'
                  ? 'Done'
                  : step.state === 'running'
                    ? 'Working…'
                    : step.state === 'failed'
                      ? 'Failed'
                      : step.state === 'skipped'
                        ? 'Skipped'
                        : 'Waiting'}
                tone={step.state === 'succeeded'
                  ? 'ok'
                  : step.state === 'failed'
                    ? 'bad'
                    : step.state === 'running'
                      ? 'info'
                      : 'neutral'}
              />
            </li>
          {/each}
        </ol>

        {#if pollError && !jobSucceeded && !jobError && job.state === 'running'}
          <p role="alert" class="callout callout-warn mt-4">
            Could not read job progress: {pollError} Retrying…
          </p>
        {/if}

        {#if jobError || job.state === 'failed'}
          <p role="alert" class="callout callout-bad mt-4">{jobError || job.error || 'The storage setup job failed.'}</p>
          <div class="mt-4">
            <Button variant="secondary" disabled={busy} on:click={backToPlan}>Back to plan</Button>
          </div>
        {:else if jobSucceeded}
          <p role="status" class="callout callout-ok mt-4">Your storage pools are ready.</p>
          <div class="mt-4 flex flex-wrap gap-3 border-t border-naslos-border pt-4">
            <Button disabled={busy} loading={busy} on:click={() => dispatch('next')}>Continue</Button>
          </div>
        {/if}
      </section>
    {:else if stage === 'review'}
      <section aria-labelledby="setup-storage-almost-done" data-testid="setup-storage-summary">
        <h3 id="setup-storage-almost-done" class="text-xl font-bold">Almost done</h3>

        {#if applyError}
          <p role="alert" class="callout callout-bad mt-3">{applyError}</p>
        {/if}

        {#if mode === 'import'}
          <p class="mt-2 text-sm text-gray-400">
            These existing pools will be imported without changing their data:
          </p>
          <ul class="mt-3 space-y-2">
            {#each selectedImportPools as pool (pool.name)}
              <li class="rounded-lg border border-naslos-border bg-naslos-dark p-3">
                <p class="font-medium">{pool.name}</p>
                <p class="text-sm text-gray-400">
                  {pool.topology} · {pool.disks.length} disk{pool.disks.length === 1 ? '' : 's'} · {contentsSummary(pool)}
                </p>
                {#each contentsLines(pool) as line (line.label)}
                  <p class="mt-1 break-words text-xs text-gray-400">
                    <span class="font-medium text-gray-300">{line.label}:</span>
                    {line.items.join(', ')}
                  </p>
                {/each}
              </li>
            {/each}
          </ul>
          {#if plan.existingPoolsPresent}
            <label class="mt-4 flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border p-3">
              <input type="checkbox" class="mt-1 h-4 w-4 rounded" bind:checked={keepExistingPools} />
              <span>
                <span class="block text-sm font-medium">Keep existing pools untouched</span>
                <span class="block text-xs text-gray-400">
                  Existing pools ({existingNames.join(', ')}) are never modified by an import.
                </span>
              </span>
            </label>
          {/if}
        {:else if selectedPlan && plan}
          <p class="mt-2 text-sm text-gray-400">{selectedPlan.description}</p>
          <div class="mt-3 grid gap-2 sm:grid-cols-2">
            <div class="rounded-lg border border-naslos-border p-3">
              <p class="text-xs text-gray-500">Total usable space</p>
              <p class="text-lg font-bold">{formatBytes(selectedPlan.usableBytes)}</p>
            </div>
            <div class="rounded-lg border border-naslos-border p-3">
              <p class="text-xs text-gray-500">Pools to create</p>
              <p class="text-lg font-bold">{selectedPlan.pools.length}</p>
            </div>
          </div>

          <ul class="mt-3 space-y-2">
            {#each selectedPlan.pools as pool (pool.name)}
              <li class="rounded-lg border border-naslos-border bg-naslos-dark p-3">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <p class="font-medium">{pool.name}</p>
                  <StatusBadge
                    tone={pool.toleratedFailures > 0 ? 'ok' : 'warn'}
                    label={`Tolerates ${pool.toleratedFailures} disk failure${pool.toleratedFailures === 1 ? '' : 's'}`}
                  />
                </div>
                <p class="mt-1 text-sm text-gray-400">
                  {pool.kind} · {pool.topology} · {formatBytes(pool.usableBytes)} usable
                </p>
                <ul class="mt-2 space-y-1 text-xs text-gray-400">
                  {#each pool.disks as disk (disk.device)}
                    <li class="font-mono">{disk.device} · {disk.serial || 'no serial'} · {formatBytes(disk.size)}</li>
                  {/each}
                </ul>
              </li>
            {/each}
          </ul>

          {#if startFresh && plan.existingPoolsPresent}
            <div class="callout callout-warn mt-4" role="alert">
              Start fresh will permanently destroy the existing pools
              ({existingNames.join(', ')}) and erase the data on their disks.
            </div>
          {/if}

          {#if dataDisks.length > 0}
            <fieldset class="mt-4 rounded-lg border border-naslos-border p-3">
              <legend class="px-1 text-sm font-medium">Disks that will be erased</legend>
              <p class="mb-2 text-xs text-gray-400">
                Tick each disk you agree to erase. Each tick is sent as that disk's serial.
              </p>
              <div class="space-y-2">
                {#each dataDisks as disk, index (disk.device)}
                  <label class="flex cursor-pointer items-start gap-3">
                    <input
                      type="checkbox"
                      class="mt-1 h-4 w-4 rounded"
                      disabled={!disk.serial?.trim()}
                      checked={Boolean(disk.serial && eraseChecked.has(disk.serial))}
                      on:change={() => disk.serial && toggleErase(disk.serial)}
                      data-testid={`setup-erase-${index}`}
                    />
                    <span class="text-sm">
                      <span class="block font-medium">{diskLabel(disk)}</span>
                      <span class="block text-xs text-gray-400">
                        {formatBytes(disk.size)}
                        {disk.signatures?.length
                          ? ` · data found: ${disk.signatures.join(', ')}`
                          : startFresh && disk.inPool
                            ? ` · member of pool ${disk.inPool}`
                            : ''}
                      </span>
                    </span>
                  </label>
                {/each}
              </div>
            </fieldset>
          {/if}

          {#if plan.existingPoolsPresent && !startFresh}
            <label class="mt-4 flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border p-3">
              <input type="checkbox" class="mt-1 h-4 w-4 rounded" bind:checked={keepExistingPools} />
              <span>
                <span class="block text-sm font-medium">Keep existing pools untouched</span>
                <span class="block text-xs text-gray-400">
                  Existing pools ({existingNames.join(', ')}) stay as they are.
                </span>
              </span>
            </label>
          {/if}

          {#if startFresh}
            <div class="mt-4">
              <FormField
                label={`Type "${START_FRESH_CONFIRMATION}" to confirm`}
                id="setup-start-fresh-confirm"
                required
                hint={`Type ${START_FRESH_CONFIRMATION} exactly (lowercase, with a space).`}
              >
                <input
                  id="setup-start-fresh-confirm"
                  type="text"
                  class="input w-full"
                  autocomplete="off"
                  spellcheck="false"
                  bind:value={confirmText}
                />
              </FormField>
            </div>
          {/if}

          {#if selectedPlan.warnings.length > 0 || plan.warnings.length > 0}
            <ul class="mt-4 space-y-1 text-xs text-amber-300">
              {#each [...plan.warnings, ...selectedPlan.warnings] as warning, index (`${warning.code}-${index}`)}
                <li>{warning.message}</li>
              {/each}
            </ul>
          {/if}
        {/if}

        <label class="mt-4 flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border p-3">
          <input type="checkbox" class="mt-1 h-4 w-4 rounded" bind:checked={checkDrives} />
          <span>
            <span class="block text-sm font-medium">Check drives first</span>
            <span class="block text-xs text-gray-400">
              Run a quick SMART test on the disks before changing anything. A failing disk stops the
              job; a sleeping disk is skipped.
            </span>
          </span>
        </label>

        <p class="mt-3 text-sm text-gray-400">
          {mode === 'import' ? importBlockedReason : planBlockedReason}
        </p>

        <div class="mt-4 flex flex-wrap items-center gap-3 border-t border-naslos-border pt-4">
          <Button variant="secondary" disabled={applying || busy} on:click={() => (stage = 'choose')}>
            Back
          </Button>
          <Button
            loading={applying}
            disabled={applying || busy || Boolean(mode === 'import' ? importBlockedReason : planBlockedReason)}
            on:click={apply}
          >
            {mode === 'import' ? 'Import pool' : startFresh ? 'Start fresh and apply' : 'Apply storage plan'}
          </Button>
        </div>
      </section>
    {:else if plan.existingPoolsPresent && !startFresh}
      <section aria-labelledby="setup-storage-existing" data-testid="setup-storage-existing">
        <div class="callout callout-info">
          <h3 id="setup-storage-existing" class="font-medium">Storage is already set up</h3>
          <p class="mt-1 text-sm text-gray-400">
            This node already has storage pool{existingNames.length === 1 ? '' : 's'}:
            {existingNames.join(', ')}. The wizard will keep
            {existingNames.length === 1 ? 'it' : 'them'} and continue with folders and apps next.
          </p>
          <div class="mt-3">
            <Button variant="secondary" size="sm" disabled={busy} on:click={beginStartFresh}>Start fresh instead</Button>
          </div>
        </div>

        {#if (plan.importablePools ?? []).length > 0}
          <fieldset class="mt-4">
            <legend class="label">Import an existing pool</legend>
            <div class="space-y-2">
              {#each plan.importablePools as pool (pool.name)}
                <label class="flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border bg-naslos-dark p-3">
                  <input
                    type="checkbox"
                    class="mt-1 h-4 w-4 rounded"
                    checked={selectedImports.includes(pool.name)}
                    on:change={() => toggleImport(pool.name)}
                  />
                  <span class="min-w-0 flex-1">
                    <span class="block font-medium">{pool.name}</span>
                    <span class="block text-xs text-gray-400">
                      {pool.state} · {pool.topology} · {pool.disks.length} disk{pool.disks.length === 1 ? '' : 's'}
                    </span>
                    <span class="block text-xs text-gray-400">{contentsSummary(pool)}</span>
                    {#each contentsLines(pool) as line (line.label)}
                      <span class="block break-words text-xs text-gray-500">
                        {line.label}: {line.items.join(', ')}
                      </span>
                    {/each}
                  </span>
                </label>
              {/each}
            </div>
            {#if applyError}
              <p role="alert" class="callout callout-bad mt-3">{applyError}</p>
            {/if}
            <div class="mt-3 flex flex-wrap items-center gap-3">
              <Button
                variant="secondary"
                disabled={selectedImportPools.length === 0}
                on:click={() => {
                  mode = 'import';
                  openReview();
                }}
              >
                Review import
              </Button>
            </div>
          </fieldset>
        {/if}

        <div class="mt-6 flex flex-wrap items-center gap-3 border-t border-naslos-border pt-4">
          <Button variant="secondary" disabled={busy} on:click={() => dispatch('back')}>Back</Button>
          <Button disabled={busy} on:click={() => dispatch('complete')}>Continue with existing storage</Button>
        </div>
      </section>
    {:else}
      <section aria-labelledby="setup-storage-choose">
        <h3 id="setup-storage-choose" class="text-lg font-bold">How do you want to set up storage?</h3>

        {#if startFresh && plan.existingPoolsPresent}
          <div class="callout callout-warn mt-3" role="alert">
            Start fresh is selected. Existing pools ({existingNames.join(', ')}) will be destroyed
            after you type the confirmation.
          </div>
        {/if}

        <fieldset class="mt-4">
          <legend class="sr-only">Storage setup choice</legend>
          <div class="space-y-2">
            <label class="flex cursor-pointer items-start gap-3 rounded-lg border p-3 {mode === 'decide' ? 'border-naslos-accent bg-naslos-primary/10' : 'border-naslos-border'}">
              <input type="radio" name="setup-storage-mode" value="decide" bind:group={mode} class="mt-1" />
              <span>
                <span class="block text-sm font-medium">Let Naslos decide</span>
                <span class="block text-xs text-gray-400">Answer one question about what matters most and we pick the layout.</span>
              </span>
            </label>
            <label class="flex cursor-pointer items-start gap-3 rounded-lg border p-3 {mode === 'custom' ? 'border-naslos-accent bg-naslos-primary/10' : 'border-naslos-border'}">
              <input type="radio" name="setup-storage-mode" value="custom" bind:group={mode} class="mt-1" />
              <span>
                <span class="block text-sm font-medium">Custom</span>
                <span class="block text-xs text-gray-400">Pick a plan yourself and see every pool and disk group it creates.</span>
              </span>
            </label>
            {#if (plan.importablePools ?? []).length > 0}
              <label class="flex cursor-pointer items-start gap-3 rounded-lg border p-3 {mode === 'import' ? 'border-naslos-accent bg-naslos-primary/10' : 'border-naslos-border'}">
                <input type="radio" name="setup-storage-mode" value="import" bind:group={mode} class="mt-1" />
                <span>
                  <span class="block text-sm font-medium">Import an existing pool</span>
                  <span class="block text-xs text-gray-400">Bring a pool that already exists on the disks back online without erasing it.</span>
                </span>
              </label>
            {/if}
          </div>
        </fieldset>

        {#if mode === 'import'}
          <fieldset class="mt-4">
            <legend class="label">Pools to import</legend>
            <div class="space-y-2">
              {#each plan.importablePools as pool (pool.name)}
                <label class="flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border bg-naslos-dark p-3">
                  <input
                    type="checkbox"
                    class="mt-1 h-4 w-4 rounded"
                    checked={selectedImports.includes(pool.name)}
                    on:change={() => toggleImport(pool.name)}
                  />
                  <span class="min-w-0 flex-1">
                    <span class="block font-medium">{pool.name}</span>
                    <span class="block text-xs text-gray-400">
                      {pool.state} · {pool.topology} · {pool.disks.length} disk{pool.disks.length === 1 ? '' : 's'}
                    </span>
                    <span class="block text-xs text-gray-400">{contentsSummary(pool)}</span>
                    {#each contentsLines(pool) as line (line.label)}
                      <span class="block break-words text-xs text-gray-500">
                        {line.label}: {line.items.join(', ')}
                      </span>
                    {/each}
                  </span>
                </label>
              {/each}
            </div>
          </fieldset>
        {:else if availablePlanIds(plan).length === 0}
          <div class="callout callout-warn mt-4">
            No free disks were found for a new pool. You can check Disks in Advanced mode after
            setup, or skip setup and add storage later.
          </div>
          {#if (plan.unassigned ?? []).length > 0}
            <ul class="mt-3 space-y-1 text-xs text-gray-400">
              {#each plan.unassigned as disk (disk.device)}
                <li class="font-mono">{disk.device}: {disk.reason}</li>
              {/each}
            </ul>
          {/if}
        {:else}
          <fieldset class="mt-4">
            <legend class="label">{mode === 'decide' ? 'What matters most?' : 'Choose a plan'}</legend>
            <div class="space-y-2">
              {#each availablePlanIds(plan) as id (id)}
                {@const candidate = plan.plans[id] as SetupStoragePlan}
                <label class="flex cursor-pointer items-start gap-3 rounded-lg border p-3 {selectedPlanId === id ? 'border-naslos-accent bg-naslos-primary/10' : 'border-naslos-border'}">
                  <input type="radio" name="setup-storage-plan" value={id} bind:group={selectedPlanId} class="mt-1" />
                  <span class="min-w-0 flex-1">
                    <span class="flex flex-wrap items-center justify-between gap-2">
                      <span class="text-sm font-medium">{PLAN_LABELS[id]}</span>
                      <span class="text-xs text-gray-400">{formatBytes(candidate.usableBytes)} usable</span>
                    </span>
                    <span class="mt-1 block text-xs text-gray-400">{PLAN_DETAILS[id]}</span>
                    <span class="mt-1 block text-xs text-gray-500">
                      {candidate.pools.length} pool{candidate.pools.length === 1 ? '' : 's'} · tolerates
                      {candidate.pools.reduce((min, pool) => Math.min(min, pool.toleratedFailures), 99)} disk
                      failure{candidate.pools.reduce((min, pool) => Math.min(min, pool.toleratedFailures), 99) === 1 ? '' : 's'}
                    </span>
                  </span>
                </label>
              {/each}
            </div>
          </fieldset>

          {#if mode === 'custom' && (plan.groups ?? []).length > 0}
            <section class="mt-4" aria-labelledby="setup-storage-groups">
              <h4 id="setup-storage-groups" class="text-sm font-bold">Disk groups (shown for reference)</h4>
              <p class="mt-1 text-xs text-gray-500">A plan builds one pool per disk group below.</p>
              <ul class="mt-2 space-y-1 text-xs text-gray-400">
                {#each plan.groups as group (group.id)}
                  <li class="rounded border border-naslos-border px-3 py-2">
                    <span class="font-medium text-gray-300">{group.kind}</span> · {group.disks.length} disk{group.disks.length === 1 ? '' : 's'}
                    · {formatBytes(group.minSizeBytes)}–{formatBytes(group.maxSizeBytes)}
                    <span class="block font-mono">
                      {group.disks.map((disk) => disk.device).join(', ')}
                    </span>
                  </li>
                {/each}
              </ul>
            </section>
          {/if}

          {#if (plan.unassigned ?? []).length > 0}
            <details class="mt-4 text-xs text-gray-400">
              <summary class="cursor-pointer">Disks not used by a plan ({plan.unassigned.length})</summary>
              <ul class="mt-2 space-y-1">
                {#each plan.unassigned as disk (disk.device)}
                  <li class="font-mono">{disk.device}: {disk.reason}</li>
                {/each}
              </ul>
            </details>
          {/if}
        {/if}

        {#if applyError}
          <p role="alert" class="callout callout-bad mt-4">{applyError}</p>
        {/if}

        <div class="mt-6 flex flex-wrap items-center gap-3 border-t border-naslos-border pt-4">
          <Button variant="secondary" disabled={busy} on:click={() => dispatch('back')}>Back</Button>
          {#if mode === 'import'}
            <Button disabled={busy || selectedImportPools.length === 0} on:click={openReview}>
              Review import
            </Button>
          {:else}
            <Button
              disabled={busy || availablePlanIds(plan).length === 0 || !selectedPlan?.consentToken}
              on:click={openReview}
            >
              Review plan
            </Button>
          {/if}
        </div>
      </section>
    {/if}
  {/if}
</div>
