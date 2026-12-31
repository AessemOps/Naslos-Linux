<script lang="ts">
  import { onMount } from 'svelte';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { api, ApiError } from '$lib/api';
  import { confirmAction } from '$lib/stores/confirm';

  interface Preset {
    provider: string;
    label: string;
    baseUrl: string;
    embeddingModel: string;
    embeddingDimension: number | null;
    answerModel: string;
    supportsEmbeddings: boolean;
    allowPrivateNetwork: boolean;
    docsUrl: string;
  }

  interface Connection {
    id: string;
    name: string;
    provider: string;
    baseUrl: string;
    embeddingModel: string;
    embeddingDimension: number | null;
    answerModel: string;
    privateNetwork: boolean;
    enabled: boolean;
    hasApiKey: boolean;
    scope?: 'cloud' | 'local';
    warning?: string;
  }

  interface EmbeddingCheck {
    configured: boolean;
    ok: boolean;
    model?: string;
    expectedDimension?: number;
    actualDimension?: number;
    code?: string;
    error?: string;
  }

  interface AnswerCheck {
    configured: boolean;
    ok: boolean;
    model?: string;
    reply?: string;
    code?: string;
    error?: string;
  }

  interface TestResult {
    ok: boolean;
    error?: string;
    embeddings: EmbeddingCheck;
    answer: AnswerCheck;
  }

  interface ConnectionsResponse {
    connections: Connection[];
    presets: Preset[];
  }

  let connections: Connection[] = [];
  let presets: Preset[] = [];
  let loading = true;
  let loaded = false;
  let error = '';
  let actionError = '';
  let saved = '';

  let showForm = false;
  let editing: Connection | null = null;
  let formName = '';
  let formProvider = 'openai';
  let formBaseUrl = '';
  let formEmbeddingModel = '';
  let formEmbeddingDimension = '';
  let formAnswerModel = '';
  let formPrivateNetwork = false;
  let formEnabled = true;
  let formApiKey = '';
  let formClearApiKey = false;
  let formError = '';
  let submitting = false;
  let testing = false;
  let draftTest: TestResult | null = null;

  let testingId = '';
  let listTest: { id: string; result: TestResult } | null = null;
  let deletingId = '';

  function message(e: unknown, fallback: string): string {
    return e instanceof ApiError || e instanceof Error ? e.message : fallback;
  }

  function presetFor(provider: string): Preset | undefined {
    return presets.find((p) => p.provider === provider);
  }

  function providerLabel(provider: string): string {
    return presetFor(provider)?.label ?? provider;
  }

  function applyPreset(provider: string) {
    const preset = presetFor(provider);
    if (!preset) return;
    formBaseUrl = preset.baseUrl;
    formEmbeddingModel = preset.embeddingModel;
    formEmbeddingDimension =
      preset.embeddingDimension == null ? '' : String(preset.embeddingDimension);
    formAnswerModel = preset.answerModel;
    if (!preset.allowPrivateNetwork) formPrivateNetwork = false;
  }

  function onProviderChange(event: Event) {
    formProvider = (event.currentTarget as HTMLSelectElement).value;
    applyPreset(formProvider);
    draftTest = null;
    formError = '';
  }

  async function load(silent = false) {
    if (!silent) loading = true;
    error = '';
    try {
      const data = await api<ConnectionsResponse>('/api/ai/connections');
      connections = data.connections ?? [];
      presets = data.presets ?? [];
      loaded = true;
    } catch (e) {
      const text = 'Failed to load model connections: ' + message(e, 'request failed');
      if (silent && loaded) {
        actionError = 'Could not refresh model connections: ' + text;
      } else {
        error = text;
        loaded = false;
      }
    } finally {
      loading = false;
    }
  }

  function openCreate() {
    editing = null;
    formName = '';
    formProvider = presets[0]?.provider ?? 'openai';
    formPrivateNetwork = false;
    formEnabled = true;
    formApiKey = '';
    formClearApiKey = false;
    formError = '';
    draftTest = null;
    applyPreset(formProvider);
    showForm = true;
  }

  function openEdit(connection: Connection) {
    editing = connection;
    formName = connection.name;
    formProvider = connection.provider;
    formBaseUrl = connection.baseUrl;
    formEmbeddingModel = connection.embeddingModel;
    formEmbeddingDimension =
      connection.embeddingDimension == null ? '' : String(connection.embeddingDimension);
    formAnswerModel = connection.answerModel;
    formPrivateNetwork = connection.privateNetwork;
    formEnabled = connection.enabled;
    formApiKey = '';
    formClearApiKey = false;
    formError = '';
    draftTest = null;
    showForm = true;
  }

  function validateForm(): { dimension: number | null } | null {
    const embed = formEmbeddingModel.trim();
    const answer = formAnswerModel.trim();
    if (!formName.trim()) {
      formError = 'Name is required.';
      return null;
    }
    if (!formBaseUrl.trim()) {
      formError = 'Base URL is required.';
      return null;
    }
    if (!embed && !answer) {
      formError = 'Enter an embedding model, an answer model, or both.';
      return null;
    }
    let dimension: number | null = null;
    if (embed) {
      const raw = String(formEmbeddingDimension ?? '').trim();
      if (!/^\d+$/.test(raw) || Number(raw) < 1 || Number(raw) > 65536) {
        formError = 'Embedding dimension must be a whole number between 1 and 65536.';
        return null;
      }
      dimension = Number(raw);
    }
    if (formApiKey.trim() && formClearApiKey) {
      formError = 'Enter a new API key or check "Remove stored key", not both.';
      return null;
    }
    return { dimension };
  }

  function payload(dimension: number | null): Record<string, unknown> {
    const body: Record<string, unknown> = {
      name: formName.trim(),
      provider: formProvider,
      baseUrl: formBaseUrl.trim(),
      embeddingModel: formEmbeddingModel.trim(),
      embeddingDimension: dimension,
      answerModel: formAnswerModel.trim(),
      privateNetwork: formPrivateNetwork,
      enabled: formEnabled
    };
    if (formApiKey.trim()) body.apiKey = formApiKey.trim();
    if (editing && formClearApiKey) body.clearApiKey = true;
    return body;
  }

  async function save() {
    formError = '';
    const valid = validateForm();
    if (!valid) return;
    submitting = true;
    try {
      const body = payload(valid.dimension);
      if (editing) {
        await api(`/api/ai/connections/${encodeURIComponent(editing.id)}`, {
          method: 'PUT',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body)
        });
        saved = `Saved ${formName.trim()}.`;
      } else {
        await api('/api/ai/connections', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body)
        });
        saved = `Added ${formName.trim()}.`;
      }
      showForm = false;
      editing = null;
      await load(true);
    } catch (e) {
      formError = message(e, 'Failed to save the model connection.');
    } finally {
      submitting = false;
    }
  }

  async function testDraft() {
    formError = '';
    const valid = validateForm();
    if (!valid) return;
    testing = true;
    draftTest = null;
    try {
      const body = payload(valid.dimension);
      if (editing) body.id = editing.id;
      // A clear-Key checkbox must not be sent to a draft test; the server
      // reuses the stored key only when apiKey is blank.
      delete body.clearApiKey;
      draftTest = await api<TestResult>('/api/ai/connections/test', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body)
      });
    } catch (e) {
      formError = message(e, 'Failed to test the connection.');
    } finally {
      testing = false;
    }
  }

  async function testSaved(connection: Connection) {
    testingId = connection.id;
    actionError = '';
    listTest = null;
    try {
      const result = await api<TestResult>(
        `/api/ai/connections/${encodeURIComponent(connection.id)}/test`,
        { method: 'POST' }
      );
      listTest = { id: connection.id, result };
    } catch (e) {
      actionError = 'Test failed: ' + message(e, 'request failed');
    } finally {
      testingId = '';
    }
  }

  async function remove(connection: Connection) {
    const ok = await confirmAction({
      title: 'Delete model connection',
      message: `Delete “${connection.name}”? Its stored API key is removed too. Datasets indexed with it will need a replacement before re-indexing.`,
      confirmLabel: 'Delete',
      tone: 'danger'
    });
    if (!ok) return;
    deletingId = connection.id;
    actionError = '';
    try {
      await api(`/api/ai/connections/${encodeURIComponent(connection.id)}`, {
        method: 'DELETE'
      });
      saved = `Deleted ${connection.name}.`;
      await load(true);
    } catch (e) {
      actionError = 'Could not delete the connection: ' + message(e, 'request failed');
    } finally {
      deletingId = '';
    }
  }

  $: currentPreset = presetFor(formProvider);
  $: privateAllowed = currentPreset?.allowPrivateNetwork ?? false;
  $: httpWarning =
    formPrivateNetwork && formBaseUrl.trim().toLowerCase().startsWith('http://');

  onMount(() => load());
</script>

<div class="mx-auto max-w-5xl">
  <PageHeader
    title="Model connections"
    subtitle="OpenAI-compatible providers for dataset search: embeddings and answers stay inside this node's egress policy."
  >
    <svelte:fragment slot="actions">
      <Button on:click={openCreate} disabled={!loaded}>Add connection</Button>
    </svelte:fragment>
  </PageHeader>

  <AsyncState
    loading={loading}
    error={loaded ? '' : error}
    onRetry={() => load()}
    loadingText="Loading model connections…"
  >
    {#if actionError}
      <div class="callout callout-bad mb-4" role="alert">{actionError}</div>
    {/if}
    {#if saved}
      <div class="callout mb-4 text-sm" role="status">{saved}</div>
    {/if}

    <section class="card mb-6" aria-labelledby="model-connections-list">
      <div class="mb-4 flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 id="model-connections-list" class="text-lg font-bold">Connections</h2>
          <p class="mt-1 text-sm text-gray-400">
            API keys are write-only: stored in Kubernetes Secrets, never shown again, and never
            included in config exports. Cloud presets require HTTPS on port 443 to public
            addresses. Status and per-dataset indexing settings are managed on each dataset.
          </p>
        </div>
      </div>

      {#if connections.length === 0}
        <div class="rounded border border-dashed border-naslos-border p-6 text-center">
          <p class="font-medium">No model connections yet</p>
          <p class="mt-1 text-sm text-gray-400">
            Add an OpenAI, Mistral, Gemini, OpenRouter, Ollama or custom OpenAI-compatible endpoint.
          </p>
          <div class="mt-4">
            <Button variant="secondary" on:click={openCreate}>Add connection</Button>
          </div>
        </div>
      {:else}
        <div class="space-y-3">
          {#each connections as connection (connection.id)}
            <div
              class="rounded-lg border border-naslos-border p-4"
              data-testid="ai-connection"
              data-connection-id={connection.id}
            >
              <div class="flex flex-wrap items-start justify-between gap-3">
                <div class="min-w-0 flex-1">
                  <div class="flex flex-wrap items-center gap-2">
                    <h3 class="font-bold">{connection.name}</h3>
                    <StatusBadge
                      label={providerLabel(connection.provider)}
                      tone="info"
                    />
                    <StatusBadge
                      label={connection.enabled ? 'enabled' : 'disabled'}
                      tone={connection.enabled ? 'ok' : 'neutral'}
                    />
                    {#if connection.scope}
                      <StatusBadge
                        label={connection.scope === 'local' ? 'local' : 'cloud'}
                        tone={connection.scope === 'local' ? 'neutral' : 'info'}
                      />
                    {/if}
                    {#if connection.privateNetwork}
                      <StatusBadge label="private network" tone="warn" />
                    {/if}
                    {#if connection.hasApiKey}
                      <StatusBadge label="key stored" tone="neutral" />
                    {/if}
                  </div>
                  <p class="mt-1 break-all font-mono text-xs text-gray-400">
                    {connection.baseUrl}
                  </p>
                  <dl class="mt-2 grid gap-1 text-sm sm:grid-cols-3">
                    <div>
                      <dt class="text-xs text-gray-500">Embeddings</dt>
                      <dd>
                        {#if connection.embeddingModel}
                          {connection.embeddingModel}
                          {#if connection.embeddingDimension}
                            · {connection.embeddingDimension} dims
                          {/if}
                        {:else}
                          <span class="text-gray-500">answers only</span>
                        {/if}
                      </dd>
                    </div>
                    <div>
                      <dt class="text-xs text-gray-500">Answers</dt>
                      <dd>{connection.answerModel || '—'}</dd>
                    </div>
                    <div>
                      <dt class="text-xs text-gray-500">API key</dt>
                      <dd>
                        {connection.hasApiKey
                          ? 'Stored (hidden; enter a new one to replace)'
                          : 'Not set'}
                      </dd>
                    </div>
                  </dl>
                  {#if connection.warning}
                    <div class="callout callout-warn mt-3 flex items-start gap-2 text-xs" role="note">
                      <div class="mt-0.5 shrink-0" aria-hidden="true">
                        <Icon name="triangle-alert" size={16} />
                      </div>
                      <p>{connection.warning}</p>
                    </div>
                  {/if}
                  {#if listTest && listTest.id === connection.id}
                    <div
                      class="mt-3 rounded border border-naslos-border p-3 text-sm"
                      role={listTest.result.ok ? 'status' : 'alert'}
                      data-testid="ai-list-test-result"
                    >
                      {#if listTest.result.ok}
                        <p class="text-green-400">Connection OK.</p>
                      {:else}
                        <p class="text-red-400">{listTest.result.error || 'Connection test failed.'}</p>
                      {/if}
                      {#if listTest.result.embeddings.configured}
                        <p class="mt-1 text-xs text-gray-400">
                          Embeddings: {listTest.result.embeddings.ok
                            ? `${listTest.result.embeddings.actualDimension ?? '?'} dimensions ✓`
                            : listTest.result.embeddings.error}
                        </p>
                      {/if}
                      {#if listTest.result.answer.configured}
                        <p class="mt-1 text-xs text-gray-400">
                          Answer: {listTest.result.answer.ok
                            ? listTest.result.answer.reply || 'OK'
                            : listTest.result.answer.error}
                        </p>
                      {/if}
                    </div>
                  {/if}
                </div>
                <div class="flex shrink-0 flex-wrap items-center gap-2">
                  <Button
                    variant="secondary"
                    size="sm"
                    loading={testingId === connection.id}
                    on:click={() => testSaved(connection)}
                  >
                    Test connection
                  </Button>
                  <Button variant="secondary" size="sm" on:click={() => openEdit(connection)}>
                    Edit
                  </Button>
                  <Button
                    variant="danger"
                    size="sm"
                    loading={deletingId === connection.id}
                    on:click={() => remove(connection)}
                  >
                    Delete
                  </Button>
                </div>
              </div>
            </div>
          {/each}
        </div>
      {/if}
    </section>

    <section class="card" aria-labelledby="ai-egress-policy">
      <h2 id="ai-egress-policy" class="text-lg font-bold">Network policy</h2>
      <ul class="mt-2 list-disc space-y-1 pl-5 text-sm text-gray-400">
        <li>
          Cloud presets: HTTPS on port 443 to public addresses only. HTTP, loopback, link-local
          and metadata addresses, the node IP, cluster addresses and other private ranges are
          refused; every redirect target is revalidated.
        </li>
        <li>
          Own server (<code class="font-mono">ollama</code> / <code class="font-mono">custom</code>):
          enable “Private network” to allow the node CIDR or a Service in a Naslos app namespace.
          Plaintext HTTP is allowed only on that private path and shows a warning.
        </li>
        <li>
          Loopback, metadata, the node IP and other cluster addresses stay blocked even with the
          opt-in. The chart always renders <code class="font-mono">naslos-api-ai-egress</code>.
        </li>
      </ul>
    </section>
  </AsyncState>
</div>

{#if showForm}
  <Modal
    title={editing ? `Edit connection ${editing.name}` : 'Add model connection'}
    size="lg"
    onClose={() => {
      showForm = false;
      editing = null;
    }}
  >
    <form id="ai-connection-form" class="space-y-4" on:submit|preventDefault={save}>
      {#if formError}
        <p role="alert" class="text-sm text-red-300">{formError}</p>
      {/if}

      <div class="grid gap-4 sm:grid-cols-2">
        <FormField label="Name" id="ai-name" required>
          <input
            id="ai-name"
            class="input w-full"
            type="text"
            placeholder="e.g. OpenAI main"
            bind:value={formName}
          />
        </FormField>
        <FormField label="Provider preset" id="ai-provider" required>
          <select
            id="ai-provider"
            class="input w-full"
            bind:value={formProvider}
            on:change={onProviderChange}
          >
            {#each presets as preset (preset.provider)}
              <option value={preset.provider}>{preset.label}</option>
            {/each}
          </select>
          {#if currentPreset?.docsUrl}
            <p class="mt-1 break-all text-xs text-gray-500">
              Docs: <span class="font-mono">{currentPreset?.docsUrl}</span>
            </p>
          {/if}
        </FormField>
      </div>

      <FormField
        label="Base URL"
        id="ai-base-url"
        required
        hint="Include the OpenAI-compatible prefix (for example /v1). Trailing slash is optional."
      >
        <input
          id="ai-base-url"
          class="input w-full font-mono"
          type="url"
          placeholder="https://api.openai.com/v1"
          bind:value={formBaseUrl}
        />
      </FormField>
      {#if formProvider === 'ollama' && /^https?:\/\/(localhost|127\.0\.0\.1)/.test(formBaseUrl.trim())}
        <p class="text-xs text-amber-300">
          Loopback is always blocked from the API pod. Replace this with the Ollama host reachable
          from the NAS (a LAN address in the node CIDR or a Service in a Naslos app namespace) and
          enable Private network.
        </p>
      {/if}

      <div class="grid gap-4 sm:grid-cols-3">
        <FormField
          label="Embedding model"
          id="ai-embedding-model"
          hint="Leave empty for an answers-only connection."
        >
          <input
            id="ai-embedding-model"
            class="input w-full"
            type="text"
            placeholder="text-embedding-3-small"
            bind:value={formEmbeddingModel}
          />
        </FormField>
        <FormField
          label="Embedding dimension"
          id="ai-embedding-dimension"
          hint="Verified by Test connection."
        >
          <input
            id="ai-embedding-dimension"
            class="input w-full"
            type="number"
            min="1"
            max="65536"
            bind:value={formEmbeddingDimension}
            disabled={!formEmbeddingModel.trim()}
          />
        </FormField>
        <FormField
          label="Answer model"
          id="ai-answer-model"
          hint="Leave empty for embeddings only."
        >
          <input
            id="ai-answer-model"
            class="input w-full"
            type="text"
            placeholder="gpt-6-luna"
            bind:value={formAnswerModel}
          />
        </FormField>
      </div>

      <FormField
        label="API key"
        id="ai-api-key"
        hint={editing?.hasApiKey
          ? 'A key is stored and hidden. Leave blank to keep it, or type a new key to replace it.'
          : 'Write-only: stored in a Kubernetes Secret and never returned by the API.'}
      >
        <input
          id="ai-api-key"
          class="input w-full"
          type="password"
          autocomplete="new-password"
          placeholder={editing?.hasApiKey ? 'Stored — leave blank to keep' : 'Optional for keyless servers'}
          bind:value={formApiKey}
        />
      </FormField>
      {#if editing?.hasApiKey}
        <label class="flex items-center gap-2 text-sm">
          <input type="checkbox" bind:checked={formClearApiKey} />
          Remove stored key
        </label>
      {/if}

      {#if privateAllowed}
        <div class="rounded border border-naslos-border p-3">
          <label class="flex items-start gap-2 text-sm">
            <input type="checkbox" class="mt-1" bind:checked={formPrivateNetwork} />
            <span>
              <span class="font-medium">Private network (own server)</span>
              <span class="mt-1 block text-xs text-gray-400">
                Allow only the node CIDR or a Service in a Naslos app namespace. Loopback,
                metadata, the node IP and other cluster addresses stay blocked. Plaintext HTTP is
                allowed only with this opt-in and shows a warning.
              </span>
            </span>
          </label>
          {#if formPrivateNetwork}
            <div class="callout callout-warn mt-3 flex items-start gap-2 text-xs" role="note">
              <div class="mt-0.5 shrink-0" aria-hidden="true">
                <Icon name="triangle-alert" size={16} />
              </div>
              <p>
                Private network egress enabled. Use HTTPS when possible; HTTP exposes the API key
                and prompts on the local network.
                {#if httpWarning}
                  <strong> This URL uses plaintext HTTP.</strong>
                {/if}
              </p>
            </div>
          {/if}
        </div>
      {/if}

      <label class="flex items-center gap-2 text-sm">
        <input type="checkbox" bind:checked={formEnabled} />
        Enabled for new indexing and answer requests
      </label>

      {#if draftTest}
        <div
          class="rounded border border-naslos-border p-3 text-sm"
          role={draftTest.ok ? 'status' : 'alert'}
          data-testid="ai-draft-test-result"
        >
          {#if draftTest.ok}
            <p class="font-medium text-green-400">Connection OK</p>
          {:else}
            <p class="font-medium text-red-400">
              {draftTest.error || 'Connection test failed'}
            </p>
          {/if}
          {#if draftTest.embeddings.configured}
            <p class="mt-1 text-xs text-gray-400">
              Embeddings ({draftTest.embeddings.model}):
              {#if draftTest.embeddings.ok}
                returned {draftTest.embeddings.actualDimension} dimensions ✓
              {:else}
                {draftTest.embeddings.error}
              {/if}
            </p>
          {:else}
            <p class="mt-1 text-xs text-gray-500">Embeddings: not configured (answers only).</p>
          {/if}
          {#if draftTest.answer.configured}
            <p class="mt-1 text-xs text-gray-400">
              Answer ({draftTest.answer.model}):
              {#if draftTest.answer.ok}
                “{draftTest.answer.reply}”
              {:else}
                {draftTest.answer.error}
              {/if}
            </p>
          {:else}
            <p class="mt-1 text-xs text-gray-500">Answer: not configured (embeddings only).</p>
          {/if}
        </div>
      {/if}
    </form>
    <div slot="footer">
      <Button
        variant="secondary"
        on:click={() => {
          showForm = false;
          editing = null;
        }}
      >
        Cancel
      </Button>
      <Button variant="secondary" loading={testing} on:click={testDraft}>Test connection</Button>
      <Button loading={submitting} on:click={save}>
        {editing ? 'Save changes' : 'Add connection'}
      </Button>
    </div>
  </Modal>
{/if}
