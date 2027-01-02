<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import Button from '$lib/components/Button.svelte';

  export let namespace = '';
  export let pod = '';
  export let container = '';

  const MAX_LINES = 5000;

  let socket: WebSocket | null = null;
  let connected = false;
  let paused = false;
  let follow = true;
  let filter = '';
  let error = '';
  let lines: string[] = [];
  let pendingLines: string[] = [];
  let trailingFragment = '';
  let activeTarget = '';
  let streamedPod = '';
  let logEl: HTMLPreElement | null = null;

  function stripAnsi(text: string): string {
    return text.replace(/\u001b\[[0-9;?]*[a-zA-Z]/g, '');
  }

  function closeSocket() {
    if (socket) {
      const s = socket;
      socket = null;
      s.onopen = null;
      s.onmessage = null;
      s.onerror = null;
      s.onclose = null;
      if (s.readyState === WebSocket.OPEN || s.readyState === WebSocket.CONNECTING) {
        s.close();
      }
    }
    connected = false;
  }

  function trimLines(arr: string[]): string[] {
    return arr.length > MAX_LINES ? arr.slice(arr.length - MAX_LINES) : arr;
  }

  async function append(text: string) {
    const clean = stripAnsi(text);
    const combined = trailingFragment + clean;
    const parts = combined.split('\n');
    trailingFragment = parts.pop() ?? '';
    if (parts.length === 0) return;

    if (paused) {
      pendingLines = trimLines([...pendingLines, ...parts]);
      return;
    }

    lines = trimLines([...lines, ...parts]);
    if (follow) {
      await tick();
      if (logEl) logEl.scrollTop = logEl.scrollHeight;
    }
  }

  async function togglePause() {
    paused = !paused;
    if (!paused && pendingLines.length > 0) {
      lines = trimLines([...lines, ...pendingLines]);
      pendingLines = [];
      if (follow) {
        await tick();
        if (logEl) logEl.scrollTop = logEl.scrollHeight;
      }
    }
  }

  export function connect() {
    closeSocket();
    if (!namespace || !pod) return;
    lines = [];
    pendingLines = [];
    trailingFragment = '';
    paused = false;
    error = '';
    activeTarget = `${namespace}/${pod}/${container}`;
    streamedPod = pod;

    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const query = new URLSearchParams({ namespace, pod });
    if (container) query.set('container', container);
    const ws = new WebSocket(`${proto}//${window.location.host}/api/ws/logs?${query.toString()}`);
    socket = ws;
    ws.onopen = () => {
      if (socket !== ws) return;
      connected = true;
      error = '';
    };
    ws.onmessage = (event) => {
      if (socket === ws) void append(String(event.data));
    };
    ws.onerror = () => {
      if (socket !== ws) return;
      error = 'Log stream failed or disconnected.';
      connected = false;
    };
    ws.onclose = () => {
      if (socket !== ws) return;
      connected = false;
      socket = null;
    };
  }

  // Disconnect and clear buffered output if the operator switches namespace,
  // pod, or container so the panel never shows or exports logs from a stale pod.
  $: {
    const nextTarget = `${namespace}/${pod}/${container}`;
    if (activeTarget && nextTarget !== activeTarget) {
      closeSocket();
      clearLogs();
      paused = false;
      streamedPod = '';
      activeTarget = '';
    }
  }

  function clearLogs() {
    lines = [];
    pendingLines = [];
    trailingFragment = '';
  }

  function downloadLogs() {
    const allLines = [
      ...lines,
      ...pendingLines,
      ...(trailingFragment ? [trailingFragment] : [])
    ];
    if (allLines.length === 0) return;
    const blob = new Blob([allLines.join('\n') + '\n'], { type: 'text/plain;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `${streamedPod || pod || 'service'}-${new Date().toISOString().slice(0, 19).replace(/:/g, '-')}.log`;
    a.click();
    URL.revokeObjectURL(url);
  }

  $: hasBufferedLines = lines.length > 0 || trailingFragment.length > 0;
  $: displayText = (() => {
    const q = filter.trim().toLowerCase();
    const visible = trailingFragment ? [...lines, trailingFragment] : lines;
    if (!q) return visible.join('\n');
    return visible.filter((line) => line.toLowerCase().includes(q)).join('\n');
  })();

  onDestroy(closeSocket);
</script>

<div class="card p-0 overflow-hidden">
  <div class="flex flex-wrap items-center justify-between gap-2 border-b border-naslos-border px-4 py-2.5">
    <div class="flex flex-wrap items-center gap-2">
      {#if connected}
        <Button variant="danger" size="sm" on:click={closeSocket}>Disconnect</Button>
      {:else}
        <Button size="sm" disabled={!pod} on:click={connect}>Stream Logs</Button>
      {/if}
      <Button variant="secondary" size="sm" disabled={!connected} on:click={togglePause}>
        {paused
          ? pendingLines.length > 0
            ? `Resume (${pendingLines.length} buffered)`
            : 'Resume'
          : 'Pause'}
      </Button>
      <Button variant="secondary" size="sm" on:click={clearLogs} disabled={!hasBufferedLines && pendingLines.length === 0}>
        Clear
      </Button>
      <Button variant="secondary" size="sm" on:click={downloadLogs} disabled={!hasBufferedLines && pendingLines.length === 0}>
        Download
      </Button>
      <label class="ml-1 inline-flex items-center gap-1.5 text-xs text-gray-300">
        <input type="checkbox" bind:checked={follow} class="h-3.5 w-3.5 rounded" />
        Auto-scroll
      </label>
    </div>
    <input
      type="search"
      bind:value={filter}
      placeholder="Filter log lines…"
      aria-label="Filter log lines"
      class="input w-56 py-1 text-xs"
    />
  </div>

  {#if error}
    <div class="callout callout-bad m-3" role="alert">
      <p class="text-xs">{error}</p>
    </div>
  {/if}

  <pre
    bind:this={logEl}
    class="h-[56vh] overflow-auto bg-naslos-dark p-4 font-mono text-xs leading-relaxed text-gray-200 whitespace-pre-wrap break-words"
  >{displayText || (hasBufferedLines && filter.trim() ? 'No log lines match the current filter.' : connected ? 'Waiting for log lines…' : 'Select a pod above and click "Stream Logs" to inspect live service output.')}</pre>
</div>
