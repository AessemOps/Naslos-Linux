<script lang="ts">
  import { onMount } from 'svelte';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import { formatBytes } from '$lib/format';

  interface SeriesMeta {
    id: number;
    key: string;
    kind: string;
    unit: string;
  }

  interface ReportRangeMeta {
    range: string;
    resolution: number;
    window_seconds: number;
    max_points: number;
  }

  interface ReportMetadata {
    enabled: boolean;
    available: boolean;
    error: string | null;
    max_bytes: number;
    max_series: number;
    max_series_per_query: number;
    ranges: ReportRangeMeta[];
    series: SeriesMeta[];
  }

  // [bucket_unix_s, min, max, avg, last, count]
  type SeriesPoint = [number, number, number, number, number, number];

  interface ReportSeries {
    key: string;
    kind: string;
    unit: string;
    points: SeriesPoint[];
  }

  interface ReportSeriesResponse {
    range: string;
    resolution: number;
    sample_interval_seconds: number;
    from: string;
    to: string;
    available: boolean;
    error: string | null;
    series: ReportSeries[];
    ignored: string[];
  }

  let meta: ReportMetadata | null = null;
  let loadingMeta = true;
  let metaError = '';

  let range: '24h' | '7d' | '30d' = '24h';
  let selectedKeys: string[] = [];
  let seriesData: ReportSeriesResponse | null = null;
  let loadingSeries = false;
  let seriesError = '';
  let seriesRequestSeq = 0;
  let copiedProm = false;

  const CHART_W = 640;
  const CHART_H = 160;
  const PAD_X = 8;
  const PAD_Y = 12;

  $: maxSelectable = meta?.max_series_per_query ?? 8;
  $: promUrl =
    typeof window !== 'undefined'
      ? `${window.location.origin}/api/metrics/prometheus`
      : '/api/metrics/prometheus';

  async function loadMetadata() {
    loadingMeta = true;
    metaError = '';
    try {
      const res = await fetch('/api/reports', { headers: { Accept: 'application/json' } });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        throw new Error(data?.error || `HTTP ${res.status}`);
      }
      meta = data as ReportMetadata;
      if (selectedKeys.length === 0 && meta.series.length > 0) {
        selectedKeys = meta.series.slice(0, Math.min(4, maxSelectable)).map((s) => s.key);
      }
      if (selectedKeys.length > 0) {
        await loadSeries();
      }
    } catch (e) {
      metaError = e instanceof Error ? e.message : String(e);
    } finally {
      loadingMeta = false;
    }
  }

  async function loadSeries() {
    const reqSeq = ++seriesRequestSeq;
    if (selectedKeys.length === 0) {
      seriesData = null;
      seriesError = '';
      loadingSeries = false;
      return;
    }
    loadingSeries = true;
    seriesError = '';
    try {
      const qs = new URLSearchParams({
        range,
        metric: selectedKeys.join(',')
      });
      const res = await fetch(`/api/reports/series?${qs.toString()}`, {
        headers: { Accept: 'application/json' }
      });
      const data = await res.json().catch(() => ({}));
      if (reqSeq !== seriesRequestSeq) return;
      if (!res.ok) {
        throw new Error(data?.error || `HTTP ${res.status}`);
      }
      seriesData = data as ReportSeriesResponse;
    } catch (e) {
      if (reqSeq !== seriesRequestSeq) return;
      seriesError = e instanceof Error ? e.message : String(e);
    } finally {
      if (reqSeq === seriesRequestSeq) {
        loadingSeries = false;
      }
    }
  }

  function setRange(next: '24h' | '7d' | '30d') {
    if (range === next) return;
    range = next;
    loadSeries();
  }

  function toggleMetric(key: string) {
    if (selectedKeys.includes(key)) {
      selectedKeys = selectedKeys.filter((k) => k !== key);
    } else if (selectedKeys.length < maxSelectable) {
      selectedKeys = [...selectedKeys, key];
    } else {
      return;
    }
    loadSeries();
  }

  function selectPreset(filter: (s: SeriesMeta) => boolean) {
    if (!meta) return;
    const picked = meta.series.filter(filter).slice(0, maxSelectable).map((s) => s.key);
    if (picked.length > 0) {
      selectedKeys = picked;
      loadSeries();
    }
  }

  function formatValue(value: number, unit: string): string {
    if (!Number.isFinite(value)) return '—';
    switch (unit) {
      case 'percent':
      case '%':
        return `${value.toFixed(1)}%`;
      case 'bytes':
        return formatBytes(value);
      case 'bytes_per_s':
      case 'bytes_per_sec':
      case 'B/s':
        return `${formatBytes(value)}/s`;
      case 'celsius':
      case 'C':
        return `${value.toFixed(1)} °C`;
      default:
        return `${value.toFixed(2)}${unit ? ` ${unit}` : ''}`;
    }
  }

  function seriesStats(points: SeriesPoint[]) {
    if (points.length === 0) return null;
    let min = Infinity;
    let max = -Infinity;
    let sum = 0;
    for (const p of points) {
      if (p[1] < min) min = p[1];
      if (p[2] > max) max = p[2];
      sum += p[3];
    }
    const last = points[points.length - 1][4];
    return { min, max, avg: sum / points.length, last };
  }

  function polylinePath(points: SeriesPoint[]): string {
    if (points.length === 0) return '';
    if (points.length === 1) {
      const y = CHART_H / 2;
      return `${PAD_X},${y} ${CHART_W - PAD_X},${y}`;
    }
    const tMin = points[0][0];
    const tMax = points[points.length - 1][0];
    const tSpan = Math.max(1, tMax - tMin);
    let vMin = Infinity;
    let vMax = -Infinity;
    for (const p of points) {
      if (p[3] < vMin) vMin = p[3];
      if (p[3] > vMax) vMax = p[3];
    }
    const vSpan = vMax - vMin;
    const innerW = CHART_W - PAD_X * 2;
    const innerH = CHART_H - PAD_Y * 2;
    return points
      .map((p) => {
        const x = PAD_X + ((p[0] - tMin) / tSpan) * innerW;
        const norm = vSpan > 0 ? (p[3] - vMin) / vSpan : 0.5;
        const y = CHART_H - PAD_Y - norm * innerH;
        return `${x.toFixed(1)},${y.toFixed(1)}`;
      })
      .join(' ');
  }

  function csvCell(raw: string | number): string {
    let s = String(raw);
    if (/^[=+\-@\t\r]/.test(s)) {
      s = `'${s}`;
    }
    if (/[",\r\n]/.test(s)) {
      return `"${s.replace(/"/g, '""')}"`;
    }
    return s;
  }

  function exportCsv() {
    if (!seriesData || seriesData.series.length === 0) return;
    const lines = ['timestamp,series,unit,min,avg,max,last,samples'];
    for (const s of seriesData.series) {
      for (const [bucket, min, max, avg, last, count] of s.points) {
        const iso = new Date(bucket * 1000).toISOString();
        lines.push(
          [
            csvCell(iso),
            csvCell(s.key),
            csvCell(s.unit),
            csvCell(min),
            csvCell(avg),
            csvCell(max),
            csvCell(last),
            csvCell(count)
          ].join(',')
        );
      }
    }
    const blob = new Blob([lines.join('\n') + '\n'], { type: 'text/csv;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `naslos-reports-${range}-${new Date().toISOString().slice(0, 10)}.csv`;
    a.click();
    URL.revokeObjectURL(url);
  }

  async function copyPromUrl() {
    try {
      await navigator.clipboard.writeText(promUrl);
      copiedProm = true;
      setTimeout(() => (copiedProm = false), 2000);
    } catch {
      copiedProm = false;
    }
  }

  onMount(loadMetadata);
</script>

<div class="mx-auto max-w-6xl">
  <PageHeader
    title="Reporting & Metrics"
    subtitle="Compare historical CPU, memory, network, pool, and disk metrics, export CSV, or scrape Prometheus."
  >
    <div slot="actions" class="flex flex-wrap items-center gap-2">
      <div class="inline-flex rounded-lg border border-naslos-border bg-naslos-dark p-0.5 text-xs">
        {#each ['24h', '7d', '30d'] as r (r)}
          <button
            type="button"
            class={`rounded-md px-3 py-1 font-medium transition-colors ${
              range === r
                ? 'bg-naslos-primary text-white'
                : 'text-gray-300 hover:text-naslos-strong'
            }`}
            on:click={() => setRange(r as '24h' | '7d' | '30d')}
          >
            {r}
          </button>
        {/each}
      </div>
      <Button
        variant="secondary"
        size="sm"
        disabled={!seriesData || seriesData.series.length === 0}
        on:click={exportCsv}
      >
        Export CSV
      </Button>
      <Button variant="secondary" size="sm" disabled={loadingSeries} on:click={loadSeries}>
        Refresh
      </Button>
    </div>
  </PageHeader>

  <AsyncState
    loading={loadingMeta}
    error={metaError}
    empty={!meta || !meta.available}
    loadingText="Loading reporting metadata…"
    emptyTitle="Historical reporting is not available"
    emptyDetail={meta?.error || 'No historical metrics have been recorded yet.'}
    onRetry={loadMetadata}
  >
    {#if meta}
      <section class="card mb-4">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h2 class="text-sm font-semibold text-gray-200">
              Metrics ({selectedKeys.length}/{maxSelectable} selected)
            </h2>
            <p class="text-xs text-gray-400">
              Choose up to {maxSelectable} series to chart and export.
            </p>
          </div>
          <div class="flex flex-wrap gap-1.5">
            <Button
              variant="secondary"
              size="sm"
              on:click={() =>
                selectPreset((s) => s.key.startsWith('cpu.') || s.key.startsWith('memory.'))}
            >
              CPU &amp; Memory
            </Button>
            <Button
              variant="secondary"
              size="sm"
              on:click={() =>
                selectPreset((s) => s.key.startsWith('network.') || s.key.startsWith('net.'))}
            >
              Network
            </Button>
            <Button
              variant="secondary"
              size="sm"
              on:click={() =>
                selectPreset((s) => s.key.startsWith('zfs.') || s.key.startsWith('pool.'))}
            >
              Pools
            </Button>
            <Button
              variant="secondary"
              size="sm"
              on:click={() => selectPreset((s) => s.key.startsWith('disk.'))}
            >
              Disks
            </Button>
          </div>
        </div>

        {#if meta.series.length === 0}
          <p class="mt-3 text-xs text-gray-400">
            No series recorded yet. Samples are written every minute.
          </p>
        {:else}
          <div class="mt-3 flex flex-wrap gap-2">
            {#each meta.series as s (s.key)}
              {@const checked = selectedKeys.includes(s.key)}
              {@const disabled = !checked && selectedKeys.length >= maxSelectable}
              <label
                class={`inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1 text-xs ${
                  checked
                    ? 'border-naslos-primary bg-naslos-primary/15 text-naslos-strong'
                    : disabled
                      ? 'cursor-not-allowed border-naslos-border/60 text-gray-500'
                      : 'cursor-pointer border-naslos-border text-gray-300 hover:border-gray-500'
                }`}
              >
                <input
                  type="checkbox"
                  {checked}
                  {disabled}
                  on:change={() => toggleMetric(s.key)}
                />
                <span class="font-mono">{s.key}</span>
              </label>
            {/each}
          </div>
        {/if}
      </section>

      {#if seriesError}
        <div class="callout callout-bad mb-4" role="alert">
          <p class="text-sm">{seriesError}</p>
        </div>
      {/if}

      {#if loadingSeries}
        <div class="card py-8 text-center text-sm text-gray-400">Loading series data…</div>
      {:else if seriesData && seriesData.series.length > 0}
        <div class="grid gap-4 md:grid-cols-2">
          {#each seriesData.series as s (s.key)}
            {@const stats = seriesStats(s.points)}
            <article class="card">
              <div class="flex items-baseline justify-between gap-2">
                <h3 class="font-mono text-sm font-semibold text-naslos-strong">{s.key}</h3>
                <span class="text-xs text-gray-400">{s.points.length} samples</span>
              </div>
              {#if stats}
                <div class="mt-2 grid grid-cols-4 gap-2 text-xs">
                  <div>
                    <span class="block text-gray-400">Last</span>
                    <span class="font-mono text-gray-200">{formatValue(stats.last, s.unit)}</span>
                  </div>
                  <div>
                    <span class="block text-gray-400">Avg</span>
                    <span class="font-mono text-gray-200">{formatValue(stats.avg, s.unit)}</span>
                  </div>
                  <div>
                    <span class="block text-gray-400">Min</span>
                    <span class="font-mono text-gray-200">{formatValue(stats.min, s.unit)}</span>
                  </div>
                  <div>
                    <span class="block text-gray-400">Max</span>
                    <span class="font-mono text-gray-200">{formatValue(stats.max, s.unit)}</span>
                  </div>
                </div>
                <svg
                  viewBox={`0 0 ${CHART_W} ${CHART_H}`}
                  class="mt-3 h-36 w-full rounded border border-naslos-border/70 bg-naslos-dark/60"
                  role="img"
                  aria-label={`${s.key} trend over ${range}`}
                >
                  <polyline
                    fill="none"
                    stroke="currentColor"
                    class="text-naslos-primary"
                    stroke-width="2"
                    points={polylinePath(s.points)}
                  />
                </svg>
              {:else}
                <p class="mt-4 text-xs text-gray-400">No samples in the selected {range} window.</p>
              {/if}
            </article>
          {/each}
        </div>
      {:else}
        <div class="card py-8 text-center text-sm text-gray-400">
          Select one or more metrics above to display charts.
        </div>
      {/if}
    {/if}
  </AsyncState>

  <section class="card mt-6">
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div>
        <h2 class="text-sm font-semibold text-gray-200">Prometheus Scrape Endpoint</h2>
        <p class="mt-0.5 text-xs text-gray-400">
          Exposes live CPU, memory, ZFS ARC, pool capacity/health, and network counters in
          Prometheus text format (<code>0.0.4</code>).
        </p>
      </div>
      <div class="flex items-center gap-2">
        <code class="rounded bg-naslos-dark px-2.5 py-1 text-xs text-gray-200">
          /api/metrics/prometheus
        </code>
        <Button variant="secondary" size="sm" on:click={copyPromUrl}>
          {copiedProm ? 'Copied' : 'Copy URL'}
        </Button>
      </div>
    </div>
  </section>
</div>
