<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import Button from '$lib/components/Button.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import {
    downloadUrl,
    fetchPreview,
    isAlwaysDownload,
    previewKind,
    type FileEntry,
    type PreviewKind
  } from '$lib/files/api';
  import { ApiError } from '$lib/api';

  export let entry: FileEntry;
  export let dataset: string;
  export let onClose: () => void = () => {};

  let kind: PreviewKind = previewKind(entry.name, entry.mime);
  let loading = false;
  let error = '';
  let text = '';
  let objectUrl = '';
  let notice = '';
  let controller: AbortController | null = null;

  function close() {
    controller?.abort();
    if (objectUrl) URL.revokeObjectURL(objectUrl);
    objectUrl = '';
    onClose();
  }

  function load() {
    controller?.abort();
    error = '';
    text = '';
    loading = false;
    if (objectUrl) URL.revokeObjectURL(objectUrl);
    objectUrl = '';
    notice = '';

    if (entry.kind === 'symlink') {
      kind = 'download';
      notice = 'Symbolic links are shown but never followed.';
      return;
    }
    kind = previewKind(entry.name, entry.mime);
    if (kind === 'download') {
      notice = isAlwaysDownload(entry.name, entry.mime)
        ? 'For safety, HTML and SVG files always download instead of opening in the browser.'
        : 'This file type cannot be previewed inline.';
      return;
    }

    // Keep the controller per request: a retry aborts the previous fetch, and
    // only the request still owning `controller` may update state or clear
    // `loading`.
    const request = new AbortController();
    controller = request;
    loading = true;
    fetchPreview(dataset, entry.path, request.signal)
      .then(async ({ blob, contentType }) => {
        if (request.signal.aborted || controller !== request) return;
        const actual = previewKind(entry.name, contentType || entry.mime);
        if (actual === 'download') {
          kind = 'download';
          notice = isAlwaysDownload(entry.name, contentType || entry.mime)
            ? 'For safety, HTML and SVG files always download instead of opening in the browser.'
            : 'This file type cannot be previewed inline.';
          return;
        }
        kind = actual;
        if (actual === 'text') {
          const value = await blob.text();
          if (request.signal.aborted || controller !== request) return;
          text = value;
        } else {
          const url = URL.createObjectURL(blob);
          if (request.signal.aborted || controller !== request) {
            URL.revokeObjectURL(url);
            return;
          }
          objectUrl = url;
        }
      })
      .catch((e) => {
        if (request.signal.aborted || controller !== request) return;
        error =
          e instanceof ApiError
            ? e.message
            : 'Preview could not be loaded. Download the file instead.';
      })
      .finally(() => {
        if (controller === request) loading = false;
      });
  }

  onMount(load);
  onDestroy(() => {
    controller?.abort();
    if (objectUrl) URL.revokeObjectURL(objectUrl);
  });
</script>

<Modal title={`Preview ${entry.name}`} size="xl" onClose={close}>
  <p class="break-all font-mono text-xs text-gray-500">
    {dataset} / {entry.path}
  </p>

  {#if notice}
    <div class="callout callout-warn" role="note">{notice}</div>
  {:else if loading}
    <div role="status" aria-live="polite" class="py-8 text-center text-sm text-gray-400">
      Loading preview…
    </div>
  {:else if error}
    <div role="alert" class="callout callout-bad">
      {error}
      <button type="button" class="ml-2 text-naslos-link underline" on:click={load}>Retry</button>
    </div>
  {:else if kind === 'text'}
    <pre
      class="max-h-[60vh] overflow-auto whitespace-pre-wrap break-words rounded-lg border border-naslos-border bg-naslos-dark p-3 font-mono text-sm text-gray-200">{text}</pre>
  {:else if kind === 'image' && objectUrl}
    <div class="flex max-h-[60vh] justify-center overflow-auto rounded-lg bg-naslos-dark p-2">
      <img src={objectUrl} alt={`Preview of ${entry.name}`} class="max-h-[56vh] max-w-full object-contain" />
    </div>
  {:else if kind === 'audio' && objectUrl}
    <audio controls src={objectUrl} class="w-full">
      Your browser cannot play {entry.name}. Download it instead.
    </audio>
  {:else if kind === 'video' && objectUrl}
    <video controls src={objectUrl} class="max-h-[60vh] w-full rounded-lg bg-black">
      <track kind="captions" />
      Your browser cannot play {entry.name}. Download it instead.
    </video>
  {:else if kind === 'pdf' && objectUrl}
    <!-- sandbox is omitted because Chromium refuses to render a PDF in a
         sandboxed frame; the source is a same-origin blob: URL and
         referrerpolicy keeps the document from leaking the page referrer. -->
    <iframe
      title={`Preview of ${entry.name}`}
      src={objectUrl}
      referrerpolicy="no-referrer"
      class="h-[60vh] w-full rounded-lg border border-naslos-border"
    ></iframe>
  {/if}

  <svelte:fragment slot="footer">
    <Button href={downloadUrl(dataset, entry.path)} variant="secondary" download>
      Download
    </Button>
    <Button variant="primary" on:click={close}>Done</Button>
  </svelte:fragment>
</Modal>
