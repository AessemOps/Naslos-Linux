<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import { fmtRelative, fmtTime } from '$lib/format';
  import { confirmAction } from '$lib/stores/confirm';

  interface EscrowItem {
    id: string;
    label: string;
    acknowledgedAt?: string | null;
  }

  interface DrSettings {
    enabled: boolean;
    cloudDestinations: string[];
    buddyReceivers: string[];
    targets: string[];
    cadence: string;
    runAt: string;
    keep: number;
    lastRun?: string | null;
    lastResult?: string;
    lastError?: string;
    lastTargets?: Record<string, string>;
    nextRun?: string | null;
    escrow: EscrowItem[];
    warnings?: string[];
  }

  interface SettingsResponse {
    dr: DrSettings;
  }

  interface CloudDestination {
    id: string;
    name: string;
  }

  interface RemoteBackup {
    target: string;
    targetKind: string;
    chain: string;
    sequence: number;
    createdAt: string;
    plainBytes: number;
    chunks: number;
  }

  interface ImportReport {
    dryRun?: boolean;
    applied?: boolean;
    partial?: boolean;
    sections?: Record<string, unknown>;
    totals?: Record<string, number>;
  }

  const dispatch = createEventDispatcher<{ changed: void }>();

  let loading = true;
  let loadError = '';
  let saving = false;
  let saveError = '';
  let saved = '';

  let settings: DrSettings | null = null;
  let destinations: CloudDestination[] = [];
  let formLoaded = false;

  let enabled = false;
  let cadence = 'daily';
  let runAt = '03:30';
  let keep = 7;
  let cloudTargets: string[] = [];
  let buddyText = '';

  let running = false;
  let runResult = '';
  let runError = '';
  let lastOutcome: Record<string, string> = {};

  let backups: RemoteBackup[] = [];
  let backupsError = '';
  let listing = false;
  let restoring = '';
  let restoreReport: ImportReport | null = null;
  let restoreError = '';

  function message(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  async function load() {
    loading = true;
    loadError = '';
    formLoaded = false;
    const [settingsResult, destinationsResult] = await Promise.allSettled([
      api<SettingsResponse>('/api/system/settings'),
      api<{ destinations?: CloudDestination[] }>('/api/cloud/destinations')
    ]);
    if (settingsResult.status === 'fulfilled') {
      settings = settingsResult.value.dr;
      enabled = settings.enabled;
      cadence = settings.cadence || 'daily';
      runAt = settings.runAt || '03:30';
      keep = settings.keep ?? 7;
      cloudTargets = [...(settings.cloudDestinations ?? [])];
      buddyText = (settings.buddyReceivers ?? []).join('\n');
      lastOutcome = settings.lastTargets ?? {};
      formLoaded = true;
    } else {
      loadError = message(settingsResult.reason, 'Failed to load disaster recovery settings.');
    }
    destinations =
      destinationsResult.status === 'fulfilled'
        ? destinationsResult.value.destinations ?? []
        : [];
    loading = false;
  }

  async function save() {
    saving = true;
    saveError = '';
    saved = '';
    const buddyReceivers = buddyText
      .split(/[\n,]+/)
      .map((v) => v.trim())
      .filter((v) => v.length > 0);
    try {
      const res = await api<SettingsResponse>('/api/system/settings', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          dr: {
            enabled,
            cadence,
            runAt: cadence === 'hourly' ? '' : runAt,
            keep: Number(keep) || 1,
            cloudDestinations: cloudTargets,
            buddyReceivers
          }
        })
      });
      settings = res.dr;
      lastOutcome = res.dr.lastTargets ?? {};
      saved = 'Saved.';
      dispatch('changed', undefined);
    } catch (e) {
      saveError = message(e, 'Saving failed.');
    } finally {
      saving = false;
    }
  }

  interface BackupNowResponse {
    result?: string;
    error?: string;
    targets?: Record<string, string>;
    settings?: DrSettings;
  }

  // A failed target makes the route answer 502 with a body that still carries
  // the per-target map and refreshed settings; read it rather than letting
  // api() collapse it into a string.
  async function backupNow() {
    running = true;
    runError = '';
    runResult = '';
    try {
      const res = await fetch('/api/system/dr/backup', { method: 'POST' });
      let body: BackupNowResponse | null = null;
      try {
        body = (await res.json()) as BackupNowResponse;
      } catch {
        body = null;
      }
      if (body?.targets) {
        lastOutcome = body.targets;
        if (body.settings) settings = body.settings;
      }
      const failed = (body?.result ?? (res.ok ? 'ok' : 'failed')) !== 'ok';
      if (res.ok && !failed) {
        runResult = 'Backup completed to every target.';
      } else if (failed) {
        const failing = Object.entries(body?.targets ?? {})
          .filter(([, outcome]) => outcome !== 'ok')
          .map(([target]) => target);
        runError = body?.error
          ? `Backup failed — ${body.error}`
          : failing.length > 0
            ? `Backup failed for: ${failing.join(', ')}`
            : 'Running a backup failed.';
      } else {
        runError = body?.error || `Running a backup failed (HTTP ${res.status}).`;
      }
    } catch (e) {
      runError = message(e, 'Running a backup failed.');
    } finally {
      running = false;
    }
  }

  async function listBackups() {
    listing = true;
    backupsError = '';
    try {
      const res = await api<{ backups?: RemoteBackup[] }>('/api/system/dr/backups');
      backups = res.backups ?? [];
    } catch (e) {
      backupsError = message(e, 'Listing remote config backups failed.');
      backups = [];
    } finally {
      listing = false;
    }
  }

  let dryRunBackupKey = '';

  function backupKey(backup: RemoteBackup): string {
    return `${backup.target}:${backup.chain}`;
  }

  async function restore(backup: RemoteBackup, apply: boolean) {
    const key = backupKey(backup);
    if (apply) {
      if (dryRunBackupKey !== key || !restoreReport?.dryRun) {
        restoreError = 'Run a dry run for this backup first to preview changes before restoring.';
        return;
      }
      const confirmed = await confirmAction({
        title: 'Restore disaster recovery backup',
        message: `Apply the sealed config backup from ${backup.target} (${backup.chain.slice(0, 8)}) to this node? Review the dry-run report first; this overwrites live configuration.`,
        confirmLabel: 'Restore config',
        tone: 'danger',
        typedConfirmation: 'apply'
      });
      if (!confirmed) return;
    }
    restoring = backup.chain + (apply ? ':apply' : ':dry');
    restoreError = '';
    restoreReport = null;
    try {
      const payload: Record<string, unknown> = {
        target: backup.target,
        chain: backup.chain,
        apply
      };
      if (apply) payload.confirm = 'apply';
      restoreReport = await api<ImportReport>('/api/system/dr/restore', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload)
      });
      dryRunBackupKey = !apply && restoreReport?.dryRun ? key : '';
    } catch (e) {
      restoreError = message(e, 'Restoring the config backup failed.');
    } finally {
      restoring = '';
    }
  }

  async function setAck(item: EscrowItem, acknowledged: boolean) {
    try {
      const res = await api<SettingsResponse>('/api/system/dr/ack', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ item: item.id, acknowledged })
      });
      if (settings) settings.escrow = res.dr.escrow;
    } catch (e) {
      saveError = message(e, 'Recording the acknowledgement failed.');
    }
  }

  function toggleCloud(id: string, checked: boolean) {
    if (checked) {
      if (!cloudTargets.includes(id)) cloudTargets = [...cloudTargets, id];
    } else {
      cloudTargets = cloudTargets.filter((v) => v !== id);
    }
  }

  function outcomeClass(value: string | undefined): string {
    if (value === 'ok') return 'text-green-300';
    if (value === 'failed') return 'text-red-300';
    return 'text-gray-400';
  }

  onMount(load);
</script>

<section class="card mb-6" aria-labelledby="dr-heading">
  <div class="mb-3">
    <h2 id="dr-heading" class="text-lg font-bold">Disaster recovery</h2>
    <p class="text-sm text-gray-400">
      Schedule a sealed copy of the secret-free config export. Copies land in a
      cloud destination and/or Buddy peers, encrypted so the remote side cannot
      read them, and are restorable through the same config import flow.
    </p>
  </div>

  {#if loading}
    <p class="text-sm text-gray-400">Loading disaster recovery settings...</p>
  {:else if loadError}
    <p role="alert" class="text-sm text-red-300">{loadError}</p>
    <Button variant="secondary" size="sm" on:click={load}>Retry</Button>
  {:else}
    <div class="grid gap-4 md:grid-cols-2">
      <div class="space-y-3">
        <label class="flex items-center gap-2 text-sm">
          <input type="checkbox" class="checkbox" bind:checked={enabled} disabled={!formLoaded} />
          Run the config backup on a schedule
        </label>

        <div class="grid grid-cols-2 gap-3">
          <FormField label="Cadence" id="dr-cadence">
            <select id="dr-cadence" class="input w-full" bind:value={cadence} disabled={!formLoaded}>
              <option value="hourly">Hourly</option>
              <option value="daily">Daily</option>
              <option value="weekly">Weekly</option>
            </select>
          </FormField>
          <FormField
            label="Run at (UTC)"
            id="dr-run-at"
            hint={cadence === 'weekly' ? 'e.g. Mon 03:30' : cadence === 'hourly' ? 'ignored' : 'HH:MM'}
          >
            <input
              id="dr-run-at"
              class="input w-full"
              bind:value={runAt}
              disabled={!formLoaded || cadence === 'hourly'}
              placeholder="03:30"
            />
          </FormField>
        </div>

        <FormField label="Keep copies per target" id="dr-keep">
          <input id="dr-keep" type="number" min="1" max="100" class="input w-full" bind:value={keep} disabled={!formLoaded} />
        </FormField>

        <FormField label="Cloud destinations" id="dr-cloud" hint="Copies are sealed with the cloud key hierarchy">
          {#if destinations.length === 0}
            <p class="text-xs text-gray-500">No cloud destinations configured.</p>
          {:else}
            {#each destinations as dest (dest.id)}
              <label class="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  class="checkbox"
                  checked={cloudTargets.includes(dest.id)}
                  on:change={(e) => toggleCloud(dest.id, e.currentTarget.checked)}
                  disabled={!formLoaded}
                />
                {dest.name || dest.id}
              </label>
            {/each}
          {/if}
        </FormField>

        <FormField label="Buddy receivers" id="dr-buddy" hint="One base URL per line; the receiver stores ciphertext only">
          <textarea id="dr-buddy" class="input w-full" rows="2" bind:value={buddyText} disabled={!formLoaded}></textarea>
        </FormField>

        <div class="flex items-center gap-2">
          <Button size="sm" loading={saving} disabled={!formLoaded} on:click={save}>Save schedule</Button>
          <Button size="sm" variant="secondary" loading={running} disabled={!formLoaded} on:click={backupNow}>
            Back up now
          </Button>
        </div>
        {#if saved}<p class="text-xs text-green-300">{saved}</p>{/if}
        {#if saveError}<p role="alert" class="text-xs text-red-300">{saveError}</p>{/if}
        {#each settings?.warnings ?? [] as warning (warning)}
          <p class="text-xs text-amber-300">{warning}</p>
        {/each}
        {#if runResult}<p class="text-xs text-green-300">{runResult}</p>{/if}
        {#if runError}<p role="alert" class="text-xs text-red-300">{runError}</p>{/if}
      </div>

      <div class="space-y-3">
        <div>
          <h3 class="text-sm font-semibold">Last run</h3>
          {#if settings?.lastRun}
            <p class="text-sm">
              <span class={outcomeClass(settings.lastResult)}>{settings.lastResult || 'unknown'}</span>
              — {fmtTime(settings.lastRun)} ({fmtRelative(settings.lastRun)})
            </p>
            {#if settings.nextRun}
              <p class="text-xs text-gray-500">Next run {fmtTime(settings.nextRun)}</p>
            {/if}
            {#if settings.lastError}
              <p class="text-xs text-red-300">{settings.lastError}</p>
            {/if}
            {#if Object.keys(lastOutcome).length > 0}
              <ul class="mt-1 space-y-0.5 text-xs">
                {#each Object.entries(lastOutcome) as [target, outcome] (target)}
                  <li class={outcomeClass(outcome)}>{target}: {outcome}</li>
                {/each}
              </ul>
            {/if}
          {:else}
            <p class="text-sm text-gray-500">No run yet.</p>
          {/if}
        </div>

        <div>
          <div class="flex items-center justify-between">
            <h3 class="text-sm font-semibold">Restore from a backup</h3>
            <Button size="sm" variant="secondary" loading={listing} on:click={listBackups}>Refresh</Button>
          </div>
          {#if backupsError}<p role="alert" class="text-xs text-red-300">{backupsError}</p>{/if}
          {#if backups.length === 0 && !listing}
            <p class="text-xs text-gray-500">No remote config backups listed yet.</p>
          {/if}
          <ul class="mt-1 space-y-2">
            {#each backups as backup (backup.target + backup.chain)}
              {@const canApply = dryRunBackupKey === backupKey(backup) && restoreReport?.dryRun === true}
              <li class="rounded border border-naslos-border p-2 text-xs">
                <div class="flex items-center justify-between gap-2">
                  <span class="truncate">{backup.target} · {backup.chain.slice(0, 8)}</span>
                  <span class="text-gray-500">{fmtTime(backup.createdAt)}</span>
                </div>
                <div class="mt-1 flex gap-2">
                  <Button
                    size="sm"
                    variant="secondary"
                    loading={restoring === backup.chain + ':dry'}
                    on:click={() => restore(backup, false)}
                  >
                    Dry run
                  </Button>
                  <Button
                    size="sm"
                    variant="danger"
                    disabled={!canApply}
                    title={canApply
                      ? 'Apply this backup after typed confirmation'
                      : 'Run Dry run first to preview changes'}
                    loading={restoring === backup.chain + ':apply'}
                    on:click={() => restore(backup, true)}
                  >
                    Restore
                  </Button>
                </div>
              </li>
            {/each}
          </ul>
          {#if restoreError}<p role="alert" class="text-xs text-red-300">{restoreError}</p>{/if}
          {#if restoreReport}
            {@const tone = restoreReport.dryRun
              ? 'neutral'
              : restoreReport.partial
                ? 'error'
                : restoreReport.applied
                  ? 'ok'
                  : 'warn'}
            <p
              class="mt-2 text-xs"
              class:text-green-300={tone === 'ok'}
              class:text-red-300={tone === 'error'}
              class:text-amber-300={tone === 'warn'}
              class:text-gray-400={tone === 'neutral'}
            >
              {restoreReport.dryRun
                ? 'Dry run complete'
                : restoreReport.partial
                  ? 'Config applied with failures'
                  : restoreReport.applied
                    ? 'Config applied'
                    : 'Import did not apply'} — review the import report below.
            </p>
            <pre class="mt-1 max-h-48 overflow-auto rounded border border-naslos-border bg-naslos-dark p-2 text-[11px]">{JSON.stringify(
              restoreReport,
              null,
              2
            )}</pre>
          {/if}
        </div>
      </div>
    </div>

    <div class="mt-5 border-t border-naslos-border pt-4">
      <h3 class="text-sm font-semibold">Buddy identity and KEK escrow checklist</h3>
      <p class="mb-2 text-xs text-gray-400">
        The config export holds no secrets. A full restore needs these out-of-band
        copies — tick each one once it is stored somewhere other than this node.
      </p>
      <ul class="space-y-1.5">
        {#each settings?.escrow ?? [] as item (item.id)}
          <li>
            <label class="flex items-start gap-2 text-sm">
              <input
                type="checkbox"
                class="checkbox mt-0.5"
                checked={Boolean(item.acknowledgedAt)}
                on:change={(e) => setAck(item, e.currentTarget.checked)}
              />
              <span>
                {item.label}
                {#if item.acknowledgedAt}
                  <span class="text-xs text-green-300">— acknowledged {fmtTime(item.acknowledgedAt)}</span>
                {/if}
              </span>
            </label>
          </li>
        {/each}
      </ul>
    </div>
  {/if}
</section>
