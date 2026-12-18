<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { fmtRelative } from '$lib/format';
  import { isAdmin } from '$lib/stores/shell';
  import type { Tone } from '$lib/status';
  import EasyCard from './EasyCard.svelte';

  interface JobLike {
    id?: string;
    kind?: string;
    state?: string;
    startedAt?: string;
    finishedAt?: string;
    dataset?: string;
    source?: string;
    receiver?: string;
    destination?: string;
    error?: string;
  }

  interface BackupEntry {
    label: string;
    dataset: string;
    state: string;
    timestamp: string;
    time: number;
  }

  interface SourceResult {
    jobs: JobLike[];
    failed: boolean;
  }

  let loading = true;
  let error = '';
  let tone: Tone = 'neutral';
  let statusLabel = '';
  let detail = '';

  async function fetchJobs(
    path: string,
    filter?: (job: JobLike) => boolean
  ): Promise<SourceResult> {
    try {
      const data = await api<{ jobs?: JobLike[] }>(path);
      const jobs = Array.isArray(data?.jobs)
        ? data.jobs.filter((job) => !filter || filter(job))
        : [];
      return { jobs, failed: false };
    } catch (e) {
      // A 503 means that backup feature is not configured on this node; it is
      // not an error ("Buddy/cloud/replication, whichever exist").
      if (e instanceof ApiError && e.status === 503) return { jobs: [], failed: false };
      return { jobs: [], failed: true };
    }
  }

  async function load() {
    if (!$isAdmin) {
      loading = false;
      error = '';
      tone = 'neutral';
      statusLabel = 'Admin only';
      detail = 'Only an administrator can see backup status.';
      return;
    }
    loading = true;
    error = '';
    try {
      const [buddy, cloud, replication] = await Promise.all([
        fetchJobs('/api/buddy/jobs'),
        fetchJobs('/api/cloud/jobs', (job) => !job.kind || job.kind === 'send'),
        fetchJobs('/api/replication/jobs')
      ]);
      const results = [
        { label: 'Buddy', ...buddy },
        { label: 'Cloud', ...cloud },
        { label: 'Replication', ...replication }
      ];
      const failedCount = results.filter((source) => source.failed).length;
      if (failedCount === results.length) {
        error = 'Could not check backup status. Try again.';
        return;
      }

      const entries: BackupEntry[] = [];
      for (const source of results) {
        for (const job of source.jobs) {
          const timestamp = job.finishedAt || job.startedAt || '';
          const time = timestamp ? new Date(timestamp).getTime() : 0;
          entries.push({
            label: source.label,
            dataset: job.dataset || job.source || 'Unknown dataset',
            state: (job.state || '').toLowerCase(),
            timestamp,
            time: Number.isFinite(time) ? time : 0
          });
        }
      }
      const partialNote =
        failedCount > 0 ? ' Some backup sources could not be checked.' : '';

      if (entries.length === 0) {
        tone = 'neutral';
        statusLabel = 'No backups yet';
        detail = `Nothing has been backed up yet.${partialNote}`;
        return;
      }

      entries.sort((a, b) => b.time - a.time);
      const latest = entries[0];
      const when = latest.timestamp ? fmtRelative(latest.timestamp) : '';
      const context = `${latest.label}: ${latest.dataset}`;
      if (latest.state === 'running') {
        tone = 'info';
        statusLabel = 'Backup in progress';
        detail = `${context} is being backed up.${partialNote}`;
      } else if (latest.state === 'succeeded') {
        tone = 'ok';
        statusLabel = 'Last backup succeeded';
        detail = `${when ? `${when} · ` : ''}${context}.${partialNote}`;
      } else if (latest.state === 'failed') {
        tone = 'bad';
        statusLabel = 'Last backup failed';
        detail = `${when ? `${when} · ` : ''}${context}. Open Backups for what to do next.${partialNote}`;
      } else if (latest.state === 'cancelled') {
        tone = 'neutral';
        statusLabel = 'Last backup was cancelled';
        detail = `${when ? `${when} · ` : ''}${context}.${partialNote}`;
      } else {
        tone = 'neutral';
        statusLabel = 'Backup status unavailable';
        detail = `${context}.${partialNote}`;
      }
    } catch {
      error = 'Could not check backup status. Try again.';
    } finally {
      loading = false;
    }
  }

  onMount(load);
</script>

<EasyCard
  id="backup"
  title="Last backup"
  icon="cloud"
  {loading}
  loadingText="Checking backups…"
  {error}
  onRetry={load}
  {tone}
  {statusLabel}
  {detail}
  linkHref="/backups"
  linkLabel="Open backups"
/>
