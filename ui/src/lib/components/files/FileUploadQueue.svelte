<script lang="ts">
  import Button from '$lib/components/Button.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import {
    attachUploadFile,
    cancelItem,
    dismissItem,
    overwriteUpload,
    pauseItem,
    resumeUpload,
    uploadPercent,
    uploadQueue,
    type UploadItem
  } from '$lib/files/uploadQueue';

  export let onDone: (() => void) | null = null;

  let reselectId = '';
  let reselectInput: HTMLInputElement;

  $: pieces = $uploadQueue;

  function statusLabel(item: UploadItem): string {
    switch (item.status) {
      case 'queued':
        return 'Queued';
      case 'uploading':
        return `Uploading ${uploadPercent(item)}%`;
      case 'paused':
        return 'Paused';
      case 'interrupted':
        return 'Interrupted';
      case 'error':
        return 'Failed';
      case 'conflict':
        return 'File exists';
      case 'done':
        return 'Uploaded';
      case 'cancelled':
        return 'Cancelled';
      default:
        return item.status;
    }
  }

  function statusTone(item: UploadItem): string {
    switch (item.status) {
      case 'done':
        return 'badge-ok';
      case 'error':
      case 'conflict':
        return 'badge-bad';
      case 'paused':
      case 'interrupted':
        return 'badge-warn';
      case 'uploading':
        return 'badge-info';
      default:
        return 'badge-neutral';
    }
  }

  function resume(item: UploadItem) {
    if (resumeUpload(item.id, onDone ?? undefined)) return;
    reselectId = item.id;
    reselectInput.click();
  }

  function retry(item: UploadItem) {
    if (resumeUpload(item.id, onDone ?? undefined)) return;
    reselectId = item.id;
    reselectInput.click();
  }

  function onReselectPicked(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (file && reselectId) attachUploadFile(reselectId, file, onDone ?? undefined);
    reselectId = '';
    input.value = '';
  }

  function destination(item: UploadItem): string {
    return item.dir ? item.dir : '/';
  }
</script>

<input
  bind:this={reselectInput}
  type="file"
  class="hidden"
  data-testid="reselect-file-input"
  tabindex="-1"
  aria-hidden="true"
  on:change={onReselectPicked}
/>

{#if pieces.length > 0}
  <section class="card mt-6" aria-labelledby="upload-queue-title" data-testid="upload-queue">
    <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
      <h2 id="upload-queue-title" class="text-lg font-bold">Upload queue</h2>
      <span class="text-xs text-gray-500">
        {pieces.length} item{pieces.length === 1 ? '' : 's'} · 8 MiB resumable chunks
      </span>
    </div>
    <ul class="space-y-3">
      {#each pieces as item (item.id)}
        {@const percent = uploadPercent(item)}
        <li
          class="rounded-lg border border-naslos-border bg-naslos-dark p-3"
          data-testid="upload-item"
          data-upload-name={item.name}
          data-upload-status={item.status}
        >
          <div class="flex flex-wrap items-start justify-between gap-2">
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-2">
                <Icon name="upload" size={16} />
                <span class="truncate text-sm font-medium">{item.name}</span>
                <span class="badge {statusTone(item)}">{statusLabel(item)}</span>
              </div>
              <p class="mt-1 text-xs text-gray-500">
                To {destination(item)} · {item.uploaded} / {item.size} bytes
              </p>
              {#if item.error}
                <p role="alert" class="mt-1 text-xs text-red-300">{item.error}</p>
              {/if}
            </div>
            <div class="flex flex-wrap items-center gap-1">
              {#if item.status === 'uploading'}
                <Button
                  size="sm"
                  variant="secondary"
                  aria-label={`Pause upload of ${item.name}`}
                  on:click={() => pauseItem(item.id)}
                >
                  <Icon name="pause" size={14} /> Pause
                </Button>
              {:else if item.status === 'paused' || item.status === 'interrupted'}
                <Button
                  size="sm"
                  variant="secondary"
                  aria-label={`Resume upload of ${item.name}`}
                  on:click={() => resume(item)}
                >
                  <Icon name="play" size={14} /> Resume
                </Button>
              {:else if item.status === 'error'}
                <Button
                  size="sm"
                  variant="secondary"
                  aria-label={`Retry upload of ${item.name}`}
                  on:click={() => retry(item)}
                >
                  <Icon name="rotate-ccw" size={14} /> Retry
                </Button>
              {:else if item.status === 'conflict'}
                <Button
                  size="sm"
                  variant="danger"
                  aria-label={`Overwrite ${item.name}`}
                  on:click={() => overwriteUpload(item.id, onDone ?? undefined)}
                >
                  Overwrite
                </Button>
              {/if}
              {#if ['uploading', 'paused', 'interrupted', 'error', 'conflict', 'queued'].includes(
                item.status
              )}
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label={`Cancel upload of ${item.name}`}
                  on:click={() => cancelItem(item.id)}
                >
                  Cancel
                </Button>
              {:else if ['done', 'cancelled'].includes(item.status)}
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label={`Dismiss ${item.name}`}
                  on:click={() => dismissItem(item.id)}
                >
                  Dismiss
                </Button>
              {/if}
            </div>
          </div>
          <div
            class="mt-2 h-2 overflow-hidden rounded bg-naslos-border"
            role="progressbar"
            aria-label={`Upload progress for ${item.name}`}
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow={percent}
          >
            <div
              class="h-full bg-naslos-primary transition-[width] duration-150 {item.status === 'error' ||
              item.status === 'conflict'
                ? 'bg-red-500'
                : ''}"
              style={`width: ${percent}%`}
            ></div>
          </div>
        </li>
      {/each}
    </ul>
  </section>
{/if}
