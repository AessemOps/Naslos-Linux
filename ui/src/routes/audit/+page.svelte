<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import DataTable from '$lib/components/DataTable.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { isAdmin } from '$lib/stores/shell';

  interface AuditRecord {
    seq?: number;
    ts?: string;
    actor?: { name?: string; role?: string };
    action?: { name?: string; method?: string; path?: string; target?: string };
    outcome?: { state?: string; httpStatus?: number; error?: string };
  }

  interface AuditResponse {
    records: AuditRecord[];
    count: number;
    firstSeq?: number | null;
    lastSeq?: number | null;
    truncated: boolean;
  }

  interface VerifyReport {
    ok: boolean;
    firstSeq?: number | null;
    lastSeq?: number | null;
    firstHash?: string | null;
    lastHash?: string | null;
    records: number;
    errors: string[];
  }

  let records: AuditRecord[] = [];
  let truncated = false;
  let loading = true;
  let loadError = '';

  let actorFilter = '';
  let actionFilter = '';
  let outcomeFilter = '';
  let limitFilter = '100';

  let verifying = false;
  let verifyReport: VerifyReport | null = null;
  let verifyError = '';
  let exporting = false;
  let exportError = '';

  function buildParams(includeLimit = true): URLSearchParams {
    const params = new URLSearchParams();
    if (actorFilter.trim()) params.set('actor', actorFilter.trim());
    if (actionFilter.trim()) params.set('action', actionFilter.trim());
    if (outcomeFilter) params.set('outcome', outcomeFilter);
    if (includeLimit && limitFilter) params.set('limit', limitFilter);
    return params;
  }

  async function loadAudit() {
    loading = true;
    loadError = '';
    try {
      const qs = buildParams().toString();
      const res = await api<AuditResponse>(`/api/audit${qs ? `?${qs}` : ''}`);
      records = Array.isArray(res?.records) ? res.records : [];
      truncated = Boolean(res?.truncated);
    } catch (e) {
      records = [];
      loadError = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  async function runVerify() {
    verifying = true;
    verifyError = '';
    try {
      verifyReport = await api<VerifyReport>('/api/audit/verify');
    } catch (e) {
      verifyError = e instanceof Error ? e.message : String(e);
      verifyReport = null;
    } finally {
      verifying = false;
    }
  }

  async function exportJsonl() {
    exporting = true;
    exportError = '';
    try {
      const qs = buildParams(false).toString();
      const res = await fetch(`/api/audit/export${qs ? `?${qs}` : ''}`, {
        headers: { Accept: 'application/x-ndjson' }
      });
      if (!res.ok) {
        throw new Error(`Export failed (${res.status})`);
      }
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `naslos-audit-${new Date().toISOString().slice(0, 10)}.jsonl`;
      a.click();
      URL.revokeObjectURL(url);
    } catch (e) {
      exportError = e instanceof Error ? e.message : String(e);
    } finally {
      exporting = false;
    }
  }

  function outcomeTone(state?: string): 'ok' | 'bad' | 'warn' | '' {
    if (state === 'succeeded') return 'ok';
    if (state === 'denied' || state === 'failed') return 'bad';
    if (state === 'attempted') return 'warn';
    return '';
  }

  onMount(loadAudit);
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader
    title="Audit Log"
    subtitle="Tamper-evident hash-chained activity log across storage, shares, apps and identity."
  >
    <div slot="actions" class="flex flex-wrap gap-2">
      {#if $isAdmin}
        <Button variant="secondary" size="sm" on:click={runVerify} disabled={verifying}>
          {verifying ? 'Verifying…' : 'Verify Chain'}
        </Button>
        <Button variant="secondary" size="sm" on:click={exportJsonl} disabled={exporting}>
          {exporting ? 'Exporting…' : 'Export JSONL'}
        </Button>
      {/if}
    </div>
  </PageHeader>

  {#if verifyError}
    <div class="callout callout-bad mb-4" role="alert">
      <p class="text-sm">Chain verification failed: {verifyError}</p>
    </div>
  {:else if verifyReport}
    <div
      class={`callout mb-4 ${verifyReport.ok ? 'callout-ok' : 'callout-bad'}`}
      role={verifyReport.ok ? 'status' : 'alert'}
    >
      <p class="text-sm font-semibold">
        {verifyReport.ok
          ? `Audit chain verified (${verifyReport.records} records, seq ${verifyReport.firstSeq ?? '—'}–${verifyReport.lastSeq ?? '—'}).`
          : `Audit chain integrity error (${verifyReport.errors.length} issue(s)).`}
      </p>
      {#if verifyReport.lastHash}
        <p class="mt-1 break-all font-mono text-xs text-gray-300">
          Head hash: {verifyReport.lastHash}
        </p>
      {/if}
      {#if verifyReport.errors?.length}
        <ul class="mt-2 list-disc pl-5 text-xs">
          {#each verifyReport.errors as err}
            <li>{err}</li>
          {/each}
        </ul>
      {/if}
    </div>
  {/if}

  {#if exportError}
    <div class="callout callout-bad mb-4" role="alert">
      <p class="text-sm">{exportError}</p>
    </div>
  {/if}

  <form
    class="card mb-4 grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-5"
    on:submit|preventDefault={loadAudit}
  >
    <div>
      <label class="label" for="audit-actor">Actor</label>
      <input
        id="audit-actor"
        class="input w-full"
        type="text"
        placeholder="e.g. admin"
        bind:value={actorFilter}
      />
    </div>
    <div>
      <label class="label" for="audit-action">Action</label>
      <input
        id="audit-action"
        class="input w-full"
        type="text"
        placeholder="e.g. shares.create"
        bind:value={actionFilter}
      />
    </div>
    <div>
      <label class="label" for="audit-outcome">Outcome</label>
      <select id="audit-outcome" class="input w-full" bind:value={outcomeFilter}>
        <option value="">All outcomes</option>
        <option value="succeeded">succeeded</option>
        <option value="denied">denied</option>
        <option value="failed">failed</option>
        <option value="attempted">attempted</option>
      </select>
    </div>
    <div>
      <label class="label" for="audit-limit">Limit</label>
      <select id="audit-limit" class="input w-full" bind:value={limitFilter}>
        <option value="50">50</option>
        <option value="100">100</option>
        <option value="250">250</option>
        <option value="500">500</option>
      </select>
    </div>
    <div class="flex items-end">
      <Button variant="primary" size="sm" type="submit" disabled={loading}>
        {loading ? 'Loading…' : 'Filter'}
      </Button>
    </div>
  </form>

  <AsyncState {loading} error={loadError} onRetry={loadAudit} loadingText="Loading audit log…">
    <div class="card">
      {#if records.length === 0}
        <p class="text-sm text-gray-400">No audit records match the current filter.</p>
      {:else}
        <DataTable label="Audit log records">
          <table class="w-full text-sm">
            <thead>
              <tr>
                <th scope="col">Seq</th>
                <th scope="col">Time</th>
                <th scope="col">Actor</th>
                <th scope="col">Action</th>
                <th scope="col">Outcome</th>
                <th scope="col">Detail</th>
              </tr>
            </thead>
            <tbody>
              {#each records as rec, idx (rec.seq ?? idx)}
                <tr>
                  <td class="font-mono text-xs text-gray-400">{rec.seq ?? '—'}</td>
                  <td class="whitespace-nowrap font-mono text-xs text-gray-300">
                    {rec.ts ? rec.ts.replace('T', ' ').slice(0, 19) : '—'}
                  </td>
                  <td class="font-mono text-xs">{rec.actor?.name ?? '—'}</td>
                  <td class="font-mono text-xs">{rec.action?.name ?? rec.action?.path ?? '—'}</td>
                  <td>
                    <StatusBadge
                      tone={outcomeTone(rec.outcome?.state)}
                      label={rec.outcome?.state ?? 'unknown'}
                    />
                  </td>
                  <td
                    class="max-w-xs truncate text-xs text-gray-400"
                    title={rec.outcome?.error ?? rec.action?.target ?? ''}
                  >
                    {rec.outcome?.error ||
                      rec.action?.target ||
                      (rec.outcome?.httpStatus ? `HTTP ${rec.outcome.httpStatus}` : '—')}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </DataTable>
        {#if truncated}
          <p class="mt-3 text-xs text-gray-400">
            Showing the first {records.length} matching records (results truncated; narrow filters or raise the limit).
          </p>
        {/if}
      {/if}
    </div>
  </AsyncState>
</div>
