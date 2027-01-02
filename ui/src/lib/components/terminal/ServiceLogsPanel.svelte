<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import Button from '$lib/components/Button.svelte';

  export let namespace = '';
  export let pod = '';
  export let container = '';

  const MAX_CHARS = 250_000;

  let socket: WebSocket | null = null;
  let connected = false;
  let paused = false;
  let follow = true;
  let filter = '';
  let error = '';
  let buffer = '';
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

  async function append(text: string) {
    if (paused) return;
    buffer += stripAnsi(text);
    if (buffer.length > MAX_CHARS) {
      buffer = buffer.slice(buffer.length - MAX_CHARS);
    }
    if (follow) {
      await tick();
      if (logEl) logEl.scrollTop = logEl.scrollHeight;
    }
  }

  export function connect() {
    closeSocket();
    if (!namespace || !pod) return;
    buffer = '';
    error = '';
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

  function downloadLogs() {
    if (!buffer) return;
    const blob = new Blob([buffer], { type: 'text/plain;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `${pod || 'service'}-${new Date().toISOString().slice(0, 19).replace(/:/g, '-')}.log`;
    a.click();
    URL.revokeObjectURL(url);
  }

  $: displayText = (() => {
    const q = filter.trim().toLowerCase();
    if (!q) return buffer;
    return buffer
      .split('\n')
      .filter((line) => line.toLowerCase().includes(q))
      .join('\n');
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
      <Button variant="secondary" size="sm" disabled={!connected} on:click={() => (paused = !paused)}>
        {paused ? 'Resume' : 'Pause'}
      </Button>
      <Button variant="secondary" size="sm" on:click={() => (buffer = '')} disabled={!buffer}>
        Clear
      </Button>
      <Button variant="secondary" size="sm" on:click={downloadLogs} disabled={!buffer}>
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
  >{displayText || (connected ? 'Waiting for log lines…' : 'Select a pod above and click "Stream Logs" to inspect live service output.')}</pre>
</div>
