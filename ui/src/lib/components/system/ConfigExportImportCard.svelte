<script lang="ts">
  import Button from '$lib/components/Button.svelte';
  import { confirmAction } from '$lib/stores/confirm';
  import { isAdmin } from '$lib/stores/shell';

  interface ImportTotals {
    create?: number;
    created?: number;
    update?: number;
    updated?: number;
    unchanged?: number;
    failed?: number;
  }

  interface FailedEntry {
    entry: string;
    reason: string;
  }

  interface SectionReport {
    failed?: FailedEntry[];
  }

  interface ImportReport {
    schemaVersion?: number;
    dryRun?: boolean;
    applied?: boolean;
    partial?: boolean;
    totals?: ImportTotals;
    warnings?: string[];
    errors?: string[];
    sections?: Record<string, SectionReport>;
  }

  function extractFailures(rep: ImportReport): string[] {
    const out: string[] = [];
    if (Array.isArray(rep.errors)) {
      out.push(...rep.errors);
    }
    for (const [section, sec] of Object.entries(rep.sections ?? {})) {
      if (!Array.isArray(sec?.failed)) continue;
      for (const item of sec.failed) {
        const label = item.entry ? `${section} (${item.entry})` : section;
        out.push(`${label}: ${item.reason}`);
      }
    }
    return out;
  }

  let exporting = false;
  let importing = false;
  let selectedFileName = '';
  let selectedRaw = '';
  let report: ImportReport | null = null;
  let error = '';
  let statusMessage = '';

  async function exportConfig() {
    exporting = true;
    error = '';
    statusMessage = '';
    try {
      const res = await fetch('/api/system/config/export', {
        headers: { Accept: 'application/json' }
      });
      if (!res.ok) {
        throw new Error(`Export failed (HTTP ${res.status})`);
      }
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `naslos-config-${new Date().toISOString().slice(0, 10)}.json`;
      a.click();
      URL.revokeObjectURL(url);
      statusMessage = 'Downloaded configuration snapshot.';
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      exporting = false;
    }
  }

  async function onFileSelected(event: Event) {
    const target = event.currentTarget as HTMLInputElement;
    const file = target.files?.[0];
    report = null;
    error = '';
    statusMessage = '';
    if (!file) {
      selectedFileName = '';
      selectedRaw = '';
      return;
    }
    selectedFileName = file.name;
    selectedRaw = await file.text();
  }

  async function runImport(apply: boolean) {
    if (!selectedRaw) return;
    if (apply) {
      const ok = await confirmAction({
        title: 'Apply configuration import?',
        message:
          'This writes the validated configuration plan (shares, schedules, domains, settings) to the live node.',
        confirmLabel: 'Apply import',
        typedConfirmation: 'apply',
        tone: 'danger'
      });
      if (!ok) return;
    }
    importing = true;
    error = '';
    statusMessage = '';
    try {
      const qs = apply ? '?apply=true&confirm=apply' : '';
      const res = await fetch(`/api/system/config/import${qs}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
        body: selectedRaw
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        const details = Array.isArray(data?.details) ? `: ${data.details.join('; ')}` : '';
        throw new Error((data?.error || `Import failed (HTTP ${res.status})`) + details);
      }
      report = data as ImportReport;
      if (!apply) {
        statusMessage = 'Dry-run plan validated. Review the summary below before applying.';
      } else if (report.applied === false || report.partial || (report.totals?.failed ?? 0) > 0) {
        error = report.partial
          ? `Configuration import partially applied (${report.totals?.failed ?? 0} failure(s)). Review warnings/errors below.`
          : 'Configuration import was not applied. Review the report below.';
      } else {
        statusMessage = 'Configuration import applied.';
      }
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      importing = false;
    }
  }
</script>

{#if $isAdmin}
  <section class="card mt-4" aria-labelledby="config-export-import-heading">
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div>
        <h2 id="config-export-import-heading" class="text-lg font-bold">
          Configuration Export &amp; Import
        </h2>
        <p class="mt-0.5 text-sm text-gray-400">
          Download a secret-free JSON snapshot of shares, schedules, domains and settings, or
          dry-run and apply a saved configuration file.
        </p>
      </div>
      <Button variant="secondary" size="sm" on:click={exportConfig} disabled={exporting}>
        {exporting ? 'Exporting…' : 'Export JSON'}
      </Button>
    </div>

    {#if error}
      <div class="callout callout-bad mt-3" role="alert">
        <p class="text-sm">{error}</p>
      </div>
    {:else if statusMessage}
      <div class="callout callout-ok mt-3" role="status">
        <p class="text-sm">{statusMessage}</p>
      </div>
    {/if}

    <div class="mt-4 flex flex-wrap items-center gap-3 border-t border-naslos-border pt-4">
      <label class="text-sm text-gray-300" for="config-import-file">Import file:</label>
      <input
        id="config-import-file"
        type="file"
        accept="application/json,.json"
        class="text-xs text-gray-300 file:mr-3 file:rounded file:border-0 file:bg-naslos-dark file:px-3 file:py-1.5 file:text-xs file:font-medium file:text-gray-200 hover:file:bg-naslos-border"
        on:change={onFileSelected}
      />
      {#if selectedFileName}
        <Button
          variant="secondary"
          size="sm"
          disabled={importing}
          on:click={() => runImport(false)}
        >
          {importing ? 'Checking…' : 'Preview (Dry Run)'}
        </Button>
        {#if report && report.dryRun}
          <Button
            variant="danger"
            size="sm"
            disabled={importing}
            on:click={() => runImport(true)}
          >
            {importing ? 'Applying…' : 'Apply Import'}
          </Button>
        {/if}
      {/if}
    </div>

    {#if report}
      {@const created = report.totals?.created ?? report.totals?.create ?? 0}
      {@const updated = report.totals?.updated ?? report.totals?.update ?? 0}
      {@const unchanged = report.totals?.unchanged ?? 0}
      {@const failed = report.totals?.failed ?? 0}
      {@const failureDetails = extractFailures(report)}
      <div class="mt-3 rounded-lg border border-naslos-border bg-naslos-dark/70 p-3 text-xs">
        <p class="font-semibold text-gray-200">
          {report.dryRun
            ? 'Dry-run plan'
            : report.partial
              ? 'Partially applied import'
              : report.applied === false
                ? 'Import failed (not applied)'
                : 'Applied import'}
          (schema v{report.schemaVersion ?? '?'}) —
          created: {created}, updated: {updated}, unchanged: {unchanged}{failed > 0 ? `, failed: ${failed}` : ''}
        </p>
        {#if failureDetails.length}
          <ul class="mt-2 list-disc pl-5 text-red-300">
            {#each failureDetails as errMsg}
              <li>{errMsg}</li>
            {/each}
          </ul>
        {/if}
        {#if report.warnings?.length}
          <ul class="mt-2 list-disc pl-5 text-amber-300">
            {#each report.warnings as warning}
              <li>{warning}</li>
            {/each}
          </ul>
        {/if}
      </div>
    {/if}
  </section>
{/if}
