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

  interface CloudConsentView {
    provider: string;
    connectionId: string;
    dataset: string;
    datasetName: string;
    acceptedAt?: string | null;
  }

  interface DatasetSettingsView {
    dataset: string;
    enabled: boolean;
    embeddingConnectionId: string;
    embeddingModel: string;
    answerConnectionId: string;
    answerModel: string;
    ocrLanguages: string[];
    excludedFolders: string[];
    maxFileBytes: number;
    monthlyTokenCap: number | null;
    cloudConsent?: CloudConsentView | null;
    answerCloudConsent?: CloudConsentView | null;
    answerConsentRequired?: boolean;
    scope?: 'cloud' | 'local' | null;
    provider?: string | null;
    providerLabel?: string | null;
    consentRequired?: boolean;
  }

  interface DatasetRuntimeView {
    phase?: string;
    reason?: string | null;
    backoffUntil?: string | null;
    consecutiveFailures?: number;
    alertSent?: boolean;
    building?: string | null;
    lastScanAt?: string | null;
    lastSuccessAt?: string | null;
    lastError?: string | null;
  }

  interface DatasetIndexCounts {
    files?: number;
    indexedFiles?: number;
    nameOnlyFiles?: number;
    failedFiles?: number;
    chunks?: number;
    embeddedChunks?: number;
  }

  interface DatasetIndexStatus {
    dataset?: string;
    exists?: boolean;
    signature?: string | null;
    dimension?: number;
    chunkCap?: number;
    counts?: DatasetIndexCounts;
    tokensThisMonth?: number;
    month?: string;
    needsRebuild?: boolean;
    corruptRecovered?: boolean;
    corruptMovedAside?: string | null;
    readOnly?: boolean;
    capReached?: boolean;
    keywordAvailable?: boolean;
    semanticAvailable?: boolean;
    fallback?: string | null;
    lastError?: string | null;
    building?: { buildId: string; signature: string; dimension: number } | null;
  }

  interface DatasetView {
    dataset: string;
    guid: string;
    name: string;
    displayName: string;
    mountpoint?: string;
    encrypted: boolean;
    encryptedWarning?: string | null;
    readOnly: boolean;
    settings: DatasetSettingsView;
    enabled: boolean;
    scope?: 'cloud' | 'local' | null;
    runtime: DatasetRuntimeView;
    index?: DatasetIndexStatus | null;
    statusError?: string | null;
  }

  interface OcrLanguage {
    code: string;
    label: string;
    default?: boolean;
  }

  interface DatasetsResponse {
    datasets: DatasetView[];
    connections: Connection[];
    ocrLanguages: OcrLanguage[];
    defaults: { maxFileBytes: number; ocrLanguages: string[] };
  }

  interface DryScanResult {
    dataset: string;
    datasetName: string;
    encrypted: boolean;
    encryptedWarning?: string | null;
    files: number;
    totalBytes: number;
    extractableFiles: number;
    nameOnlyFiles: number;
    tooLargeFiles: number;
    excludedEntries: number;
    estimatedTokens: number;
    readOnly: boolean;
    readOnlyRefused?: boolean;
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

  let datasets: DatasetView[] = [];
  let ocrLanguages: OcrLanguage[] = [];
  let indexingLoading = true;
  let indexingLoaded = false;
  let indexingError = '';
  let indexingActionError = '';
  let indexingSaved = '';
  let showIndexForm = false;
  let indexEditing: DatasetView | null = null;
  let idxEnabled = false;
  let idxEmbeddingId = '';
  let idxEmbeddingModel = '';
  let idxAnswerId = '';
  let idxAnswerModel = '';
  let idxOcrLanguages: string[] = ['eng'];
  let idxExcludedFolders = '';
  let idxMaxMb = '50';
  let idxTokenCap = '';
  let idxConsent = false;
  let idxDeleteIndex = false;
  let idxFormError = '';
  let idxSaving = false;
  let idxDryScanning = false;
  let idxDryScan: DryScanResult | null = null;
  let idxRescanning = '';
  let idxDeleting = '';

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

  async function loadDatasets(silent = false) {
    if (!silent) indexingLoading = true;
    indexingError = '';
    try {
      const data = await api<DatasetsResponse>('/api/ai/datasets');
      datasets = data.datasets ?? [];
      ocrLanguages =
        data.ocrLanguages && data.ocrLanguages.length > 0
          ? data.ocrLanguages
          : [
              { code: 'eng', label: 'English', default: true },
              { code: 'ukr', label: 'Ukrainian' },
              { code: 'fra', label: 'French' },
              { code: 'deu', label: 'German' },
              { code: 'spa', label: 'Spanish' },
              { code: 'ita', label: 'Italian' },
              { code: 'por', label: 'Portuguese' },
              { code: 'pol', label: 'Polish' },
              { code: 'nld', label: 'Dutch' }
            ];
      indexingLoaded = true;
    } catch (e) {
      const text = 'Failed to load dataset indexing: ' + message(e, 'request failed');
      if (silent && indexingLoaded) {
        indexingActionError = 'Could not refresh dataset indexing: ' + text;
      } else {
        indexingError = text;
        indexingLoaded = false;
      }
    } finally {
      indexingLoading = false;
    }
  }

  function formatBytes(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let value = bytes;
    let index = 0;
    while (value >= 1024 && index < units.length - 1) {
      value /= 1024;
      index += 1;
    }
    return `${value >= 10 || index === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[index]}`;
  }

  function scopeLabel(dataset: DatasetView): string {
    const scope = dataset.scope ?? dataset.settings.scope;
    return scope === 'local' ? 'Local' : scope === 'cloud' ? 'Cloud' : 'Not configured';
  }

  function openIndexConfigure(dataset: DatasetView) {
    indexEditing = dataset;
    const settings = dataset.settings;
    idxEnabled = settings.enabled;
    idxEmbeddingId = settings.embeddingConnectionId || '';
    idxEmbeddingModel = settings.embeddingModel || '';
    idxAnswerId = settings.answerConnectionId || '';
    idxAnswerModel = settings.answerModel || '';
    idxOcrLanguages =
      settings.ocrLanguages && settings.ocrLanguages.length > 0
        ? [...settings.ocrLanguages]
        : ['eng'];
    idxExcludedFolders = (settings.excludedFolders ?? []).join('\n');
    idxMaxMb = String(Math.round(((settings.maxFileBytes || 50 * 1024 * 1024) / (1024 * 1024)) * 1000) / 1000);
    idxTokenCap = settings.monthlyTokenCap == null ? '' : String(settings.monthlyTokenCap);
    idxConsent = false;
    idxDeleteIndex = false;
    idxFormError = '';
    idxDryScan = null;
    showIndexForm = true;
  }

  function onIndexEmbeddingChange(event: Event) {
    idxEmbeddingId = (event.currentTarget as HTMLSelectElement).value;
    const connection = connections.find((c) => c.id === idxEmbeddingId);
    if (connection) {
      idxEmbeddingModel = connection.embeddingModel;
    }
    idxConsent = false;
  }

  function onIndexAnswerChange(event: Event) {
    idxAnswerId = (event.currentTarget as HTMLSelectElement).value;
    const connection = connections.find((c) => c.id === idxAnswerId);
    idxAnswerModel = connection?.answerModel ?? '';
    idxConsent = false;
  }

  function toggleOcrLanguage(code: string, checked: boolean) {
    if (checked) {
      if (!idxOcrLanguages.includes(code)) idxOcrLanguages = [...idxOcrLanguages, code];
    } else {
      const next = idxOcrLanguages.filter((item) => item !== code);
      idxOcrLanguages = next;
    }
  }

  function indexParsedFolders(): string[] {
    return idxExcludedFolders
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line.length > 0);
  }

  function indexMaxBytes(): number | null {
    const raw = String(idxMaxMb ?? '').trim();
    if (!/^\d+(\.\d+)?$/.test(raw)) return null;
    const mb = Number(raw);
    if (!Number.isFinite(mb) || mb <= 0 || mb > 1024) return null;
    return Math.round(mb * 1024 * 1024);
  }

  function indexTokenCapValue(): number | null | 'invalid' {
    const raw = String(idxTokenCap ?? '').trim();
    if (!raw) return null;
    if (!/^\d+$/.test(raw) || Number(raw) < 1) return 'invalid';
    return Number(raw);
  }

  $: idxSelectedConnection = connections.find((c) => c.id === idxEmbeddingId);
  $: idxSelectedScope = idxSelectedConnection?.scope;
  $: idxAnswerConnection = connections.find((c) => c.id === idxAnswerId);
  $: idxAnswerScope = idxAnswerConnection?.scope;
  $: idxConsentMatches =
    indexEditing?.settings.cloudConsent?.provider === idxSelectedConnection?.provider &&
    indexEditing?.settings.cloudConsent?.datasetName === indexEditing?.name &&
    Boolean(indexEditing?.settings.cloudConsent?.acceptedAt);
  $: idxAnswerConsentMatches = Boolean(
    (indexEditing?.settings.answerCloudConsent?.provider === idxAnswerConnection?.provider &&
      indexEditing?.settings.answerCloudConsent?.datasetName === indexEditing?.name &&
      Boolean(indexEditing?.settings.answerCloudConsent?.acceptedAt)) ||
      (indexEditing?.settings.cloudConsent?.provider === idxAnswerConnection?.provider &&
        indexEditing?.settings.cloudConsent?.datasetName === indexEditing?.name &&
        Boolean(indexEditing?.settings.cloudConsent?.acceptedAt))
  );
  $: idxEmbeddingNeedsConsent =
    idxEnabled && idxSelectedScope === 'cloud' && !idxConsentMatches;
  $: idxAnswerNeedsConsent =
    idxEnabled && Boolean(idxAnswerId) && idxAnswerScope === 'cloud' && !idxAnswerConsentMatches;
  $: idxNeedsConsent = idxEmbeddingNeedsConsent || idxAnswerNeedsConsent;
  $: idxWasEnabled = Boolean(indexEditing?.enabled);

  async function runDryScan() {
    if (!indexEditing) return;
    idxFormError = '';
    const maxBytes = indexMaxBytes();
    if (maxBytes == null) {
      idxFormError = 'Maximum file size must be between 0.001 and 1024 MiB.';
      return;
    }
    idxDryScanning = true;
    idxDryScan = null;
    try {
      idxDryScan = await api<DryScanResult>(
        `/api/ai/datasets/${encodeURIComponent(indexEditing.dataset)}/dry-scan`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            excludedFolders: indexParsedFolders(),
            maxFileBytes: maxBytes,
            ocrLanguages: idxOcrLanguages.length > 0 ? idxOcrLanguages : ['eng']
          })
        }
      );
    } catch (e) {
      idxFormError = message(e, 'Failed to dry scan the dataset.');
    } finally {
      idxDryScanning = false;
    }
  }

  async function saveIndexing() {
    if (!indexEditing) return;
    idxFormError = '';
    if (idxEnabled && !idxEmbeddingId) {
      idxFormError = 'Choose an embedding connection to enable indexing.';
      return;
    }
    if (idxNeedsConsent && !idxConsent) {
      idxFormError = 'Cloud consent is required before enabling a cloud provider.';
      return;
    }
    const maxBytes = indexMaxBytes();
    if (maxBytes == null) {
      idxFormError = 'Maximum file size must be between 0.001 and 1024 MiB.';
      return;
    }
    const tokenCap = indexTokenCapValue();
    if (tokenCap === 'invalid') {
      idxFormError = 'Monthly token cap must be a positive whole number or empty.';
      return;
    }
    idxSaving = true;
    try {
      await api(`/api/ai/datasets/${encodeURIComponent(indexEditing.dataset)}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          enabled: idxEnabled,
          embeddingConnectionId: idxEmbeddingId,
          embeddingModel: idxEmbeddingModel.trim(),
          answerConnectionId: idxAnswerId,
          answerModel: idxAnswerModel.trim(),
          ocrLanguages: idxOcrLanguages.length > 0 ? idxOcrLanguages : ['eng'],
          excludedFolders: indexParsedFolders(),
          maxFileBytes: maxBytes,
          monthlyTokenCap: tokenCap,
          acceptCloudConsent: idxConsent,
          deleteIndex: idxWasEnabled && !idxEnabled && idxDeleteIndex
        })
      });
      indexingSaved = idxEnabled
        ? `Indexing saved for ${indexEditing.name}.`
        : `Indexing disabled for ${indexEditing.name}.`;
      showIndexForm = false;
      indexEditing = null;
      await loadDatasets(true);
    } catch (e) {
      idxFormError = message(e, 'Failed to save indexing settings.');
    } finally {
      idxSaving = false;
    }
  }

  async function rescanDataset(dataset: DatasetView) {
    idxRescanning = dataset.dataset;
    indexingActionError = '';
    try {
      await api(`/api/ai/datasets/${encodeURIComponent(dataset.dataset)}/rescan`, {
        method: 'POST'
      });
      indexingSaved = `Rescan queued for ${dataset.displayName}.`;
      await loadDatasets(true);
    } catch (e) {
      indexingActionError = 'Could not queue a rescan: ' + message(e, 'request failed');
    } finally {
      idxRescanning = '';
    }
  }

  async function deleteDatasetIndex(dataset: DatasetView) {
    const ok = await confirmAction({
      title: 'Delete dataset index',
      message: `Delete the search index for “${dataset.displayName}”? The files are not touched; the index is rebuilt from files when indexing runs again.`,
      confirmLabel: 'Delete index',
      tone: 'danger'
    });
    if (!ok) return;
    idxDeleting = dataset.dataset;
    indexingActionError = '';
    try {
      await api(`/api/ai/datasets/${encodeURIComponent(dataset.dataset)}/index`, {
        method: 'DELETE'
      });
      indexingSaved = `Deleted the index for ${dataset.displayName}.`;
      await loadDatasets(true);
    } catch (e) {
      indexingActionError = 'Could not delete the index: ' + message(e, 'request failed');
    } finally {
      idxDeleting = '';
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
      await loadDatasets(true);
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
      await loadDatasets(true);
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

  onMount(() => {
    void load();
    void loadDatasets();
  });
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

    <section class="card mb-6" aria-labelledby="dataset-indexing">
      <div class="mb-4 flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 id="dataset-indexing" class="text-lg font-bold">Dataset indexing</h2>
          <p class="mt-1 text-sm text-gray-400">
            Per-dataset extraction and search index. Dry scan first, then enable. Cloud datasets
            leave the encrypted boundary when a cloud provider is selected; local providers stay on
            the NAS.
          </p>
        </div>
        <Button variant="secondary" size="sm" loading={indexingLoading} on:click={() => loadDatasets()}>
          Refresh
        </Button>
      </div>

      {#if indexingActionError}
        <div class="callout callout-bad mb-3" role="alert">{indexingActionError}</div>
      {/if}
      {#if indexingSaved}
        <div class="callout mb-3 text-sm" role="status">{indexingSaved}</div>
      {/if}
      {#if indexingError && !indexingLoaded}
        <div class="callout callout-bad flex flex-wrap items-center justify-between gap-3" role="alert">
          <span>{indexingError}</span>
          <Button variant="secondary" size="sm" on:click={() => loadDatasets()}>Retry</Button>
        </div>
      {:else if indexingLoading && !indexingLoaded}
        <p class="text-sm text-gray-400">Loading dataset indexing…</p>
      {:else if datasets.length === 0}
        <div class="rounded border border-dashed border-naslos-border p-6 text-center">
          <p class="font-medium">No datasets yet</p>
          <p class="mt-1 text-sm text-gray-400">
            Create a dataset before configuring its search index.
          </p>
        </div>
      {:else}
        <div class="space-y-3">
          {#each datasets as dataset (dataset.dataset)}
            <div
              class="rounded-lg border border-naslos-border p-4"
              data-testid="ai-dataset"
              data-dataset-id={dataset.dataset}
            >
              <div class="flex flex-wrap items-start justify-between gap-3">
                <div class="min-w-0 flex-1">
                  <div class="flex flex-wrap items-center gap-2">
                    <h3 class="font-bold">{dataset.displayName}</h3>
                    <span class="font-mono text-xs text-gray-400">{dataset.name}</span>
                    <span data-testid="ai-dataset-scope">
                      <StatusBadge
                        label={scopeLabel(dataset)}
                        tone={dataset.scope === 'local' ? 'neutral' : dataset.scope === 'cloud' ? 'info' : 'neutral'}
                      />
                    </span>
                    <StatusBadge
                      label={dataset.enabled ? 'enabled' : 'disabled'}
                      tone={dataset.enabled ? 'ok' : 'neutral'}
                    />
                    {#if dataset.encrypted}
                      <StatusBadge label="encrypted" tone="warn" />
                    {/if}
                    {#if dataset.readOnly}
                      <StatusBadge label="read-only" tone="warn" />
                    {/if}
                  </div>
                  {#if dataset.encrypted}
                    <div class="callout callout-warn mt-3 flex items-start gap-2 text-xs" role="note">
                      <div class="mt-0.5 shrink-0" aria-hidden="true">
                        <Icon name="triangle-alert" size={16} />
                      </div>
                      <p>
                        {dataset.encryptedWarning ||
                          'This dataset is encrypted. Extracted text and embeddings leave the encrypted boundary and are stored outside the encrypted storage.'}
                      </p>
                    </div>
                  {/if}
                  {#if dataset.readOnly}
                    <p class="mt-2 text-xs text-amber-300">Read-only datasets are refused indexing.</p>
                  {/if}
                  <div
                    class="mt-3 grid gap-2 text-sm sm:grid-cols-2"
                    data-testid="ai-dataset-status"
                  >
                    <div>
                      <span class="text-xs text-gray-500">Status: </span>
                      <span>{dataset.runtime?.phase || (dataset.enabled ? 'idle' : 'disabled')}</span>
                      {#if dataset.runtime?.reason}
                        <span class="block text-xs text-gray-400">{dataset.runtime.reason}</span>
                      {/if}
                    </div>
                    <div class="text-xs text-gray-400">
                      {#if dataset.index?.counts}
                        {dataset.index.counts.indexedFiles ?? 0} indexed files ·
                        {dataset.index.counts.chunks ?? 0} chunks
                        {#if dataset.index.chunkCap}
                          / {dataset.index.chunkCap}
                        {/if}
                        {#if (dataset.index.counts.failedFiles ?? 0) > 0}
                          · {dataset.index.counts.failedFiles} failed
                        {/if}
                      {:else if dataset.statusError}
                        Index status unavailable: {dataset.statusError}
                      {:else}
                        No index yet
                      {/if}
                    </div>
                  </div>
                  {#if dataset.index?.capReached || dataset.runtime?.phase === 'cap_reached'}
                    <div class="callout callout-warn mt-3 text-xs" role="status" data-testid="ai-chunk-cap-warning">
                      Chunk cap reached. Name and keyword search stay available; embeddings are
                      stopped. Delete the index or change the embedding model to rebuild.
                    </div>
                  {/if}
                  {#if dataset.runtime?.phase === 'paused' && dataset.runtime?.reason}
                    <div class="callout callout-warn mt-3 text-xs" role="status" data-testid="ai-index-paused">
                      Indexing paused: {dataset.runtime.reason}
                      {#if dataset.runtime.backoffUntil}
                        (retry after {dataset.runtime.backoffUntil})
                      {/if}
                    </div>
                  {/if}
                  {#if dataset.index?.needsRebuild || dataset.index?.corruptRecovered}
                    <div class="callout callout-warn mt-3 text-xs" role="status">
                      The index was corrupt or needs a rebuild; keyword and semantic search are
                      unavailable until the rebuild completes.
                    </div>
                  {/if}
                  {#if dataset.index?.building}
                    <div class="callout mt-3 text-xs" role="status">
                      Rebuilding alongside the current index for a new embedding model (build
                      {dataset.index.building.buildId}). Keyword search remains available until the swap.
                    </div>
                  {/if}
                  {#if dataset.index?.fallback}
                    <p class="mt-2 text-xs text-gray-400">{dataset.index.fallback}</p>
                  {/if}
                </div>
                <div class="flex shrink-0 flex-wrap items-center gap-2">
                  <Button variant="secondary" size="sm" on:click={() => openIndexConfigure(dataset)}>
                    Configure
                  </Button>
                  <Button
                    variant="secondary"
                    size="sm"
                    loading={idxRescanning === dataset.dataset}
                    disabled={!dataset.enabled}
                    on:click={() => rescanDataset(dataset)}
                  >
                    Rescan now
                  </Button>
                  <Button
                    variant="danger"
                    size="sm"
                    loading={idxDeleting === dataset.dataset}
                    on:click={() => deleteDatasetIndex(dataset)}
                  >
                    Delete index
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

{#if showIndexForm && indexEditing}
  <Modal
    title={`Indexing for ${indexEditing.displayName}`}
    size="lg"
    onClose={() => {
      showIndexForm = false;
      indexEditing = null;
    }}
  >
    <form id="ai-index-form" class="space-y-4" on:submit|preventDefault={saveIndexing}>
      {#if idxFormError}
        <p role="alert" class="text-sm text-red-300">{idxFormError}</p>
      {/if}
      {#if indexEditing.readOnly}
        <div class="callout callout-warn text-xs" role="note">
          This dataset is read-only. Enabling indexing will be refused by the API.
        </div>
      {/if}
      {#if indexEditing.encrypted}
        <div class="callout callout-warn flex items-start gap-2 text-xs" role="note">
          <div class="mt-0.5 shrink-0" aria-hidden="true">
            <Icon name="triangle-alert" size={16} />
          </div>
          <p>
            {indexEditing.encryptedWarning ||
              'This dataset is encrypted. Extracted text and embeddings leave the encrypted boundary and are stored outside the encrypted storage.'}
          </p>
        </div>
      {/if}

      <label class="flex items-center gap-2 text-sm">
        <input
          type="checkbox"
          bind:checked={idxEnabled}
          disabled={indexEditing.readOnly}
          on:change={(event) => {
            if ((event.currentTarget as HTMLInputElement).checked) idxDeleteIndex = false;
          }}
        />
        Enable indexing for this dataset
      </label>

      <div class="grid gap-4 sm:grid-cols-2">
        <FormField label="Embedding connection" id="idx-embedding-connection" required={idxEnabled}>
          <select
            id="idx-embedding-connection"
            class="input w-full"
            bind:value={idxEmbeddingId}
            on:change={onIndexEmbeddingChange}
          >
            <option value="">Choose a connection…</option>
            {#each connections as connection (connection.id)}
              <option value={connection.id} disabled={!connection.enabled || !connection.embeddingModel}>
                {connection.name} ({connection.scope === 'local' ? 'Local' : 'Cloud'}
                {connection.enabled ? '' : ', disabled'}
                {connection.embeddingModel ? '' : ', no embeddings'})
              </option>
            {/each}
          </select>
        </FormField>
        <FormField
          label="Embedding model"
          id="idx-embedding-model"
          hint="Defaults to the connection's embedding model."
        >
          <input
            id="idx-embedding-model"
            class="input w-full"
            type="text"
            bind:value={idxEmbeddingModel}
          />
        </FormField>
      </div>

      <div class="grid gap-4 sm:grid-cols-2">
        <FormField label="Answer connection (optional)" id="idx-answer-connection">
          <select
            id="idx-answer-connection"
            class="input w-full"
            bind:value={idxAnswerId}
            on:change={onIndexAnswerChange}
          >
            <option value="">No answer model</option>
            {#each connections as connection (connection.id)}
              <option value={connection.id} disabled={!connection.enabled || !connection.answerModel}>
                {connection.name}
              </option>
            {/each}
          </select>
        </FormField>
        <FormField label="Answer model" id="idx-answer-model">
          <input
            id="idx-answer-model"
            class="input w-full"
            type="text"
            bind:value={idxAnswerModel}
            disabled={!idxAnswerId}
          />
        </FormField>
      </div>

      <fieldset>
        <legend class="label">OCR languages</legend>
        <div class="grid grid-cols-2 gap-2 sm:grid-cols-3">
          {#each ocrLanguages as language (language.code)}
            <label class="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={idxOcrLanguages.includes(language.code)}
                on:change={(event) =>
                  toggleOcrLanguage(language.code, (event.currentTarget as HTMLInputElement).checked)}
              />
              <span>{language.label} <span class="font-mono text-xs text-gray-500">{language.code}</span></span>
            </label>
          {/each}
        </div>
        <p class="mt-1 text-xs text-gray-500">English is the default OCR language.</p>
      </fieldset>

      <FormField
        label="Excluded folders"
        id="idx-excluded-folders"
        hint="One dataset-relative folder per line (for example Private or Archive/old)."
      >
        <textarea
          id="idx-excluded-folders"
          class="input min-h-20 w-full font-mono text-sm"
          bind:value={idxExcludedFolders}
        ></textarea>
      </FormField>

      <div class="grid gap-4 sm:grid-cols-2">
        <FormField
          label="Maximum file size (MiB)"
          id="idx-max-file-mb"
          hint="Files larger than this are searchable by name only."
        >
          <input
            id="idx-max-file-mb"
            class="input w-full"
            type="number"
            min="0.001"
            max="1024"
            step="any"
            bind:value={idxMaxMb}
          />
        </FormField>
        <FormField
          label="Monthly token cap (optional)"
          id="idx-token-cap"
          hint="Stops embeddings when reached; leave empty for no cap."
        >
          <input
            id="idx-token-cap"
            class="input w-full"
            type="number"
            min="1"
            step="1"
            bind:value={idxTokenCap}
          />
        </FormField>
      </div>

      {#if idxNeedsConsent}
        <div class="callout callout-warn space-y-2 text-xs" role="note">
          {#if idxEmbeddingNeedsConsent}
            <p>
              <strong>Cloud consent:</strong> allow extracted text from
              <span class="font-mono">{indexEditing.name}</span> to be sent to
              <strong>{idxSelectedConnection?.name} ({providerLabel(idxSelectedConnection?.provider ?? '')})</strong>.
              Leaving the NAS means the data leaves this dataset's encrypted boundary.
            </p>
          {/if}
          {#if idxAnswerNeedsConsent}
            <p>
              <strong>Cloud consent:</strong> allow questions and the passages used for answers from
              <span class="font-mono">{indexEditing.name}</span> to be sent to
              <strong>{idxAnswerConnection?.name} ({providerLabel(idxAnswerConnection?.provider ?? '')})</strong>
              for answers. Leaving the NAS means the data leaves this dataset's encrypted boundary.
            </p>
          {/if}
          <label class="flex items-start gap-2 text-sm">
            <input type="checkbox" class="mt-1" bind:checked={idxConsent} />
            <span>
              I consent to sending
              {#if idxEmbeddingNeedsConsent}
                extracted text from {indexEditing.name} to
                {providerLabel(idxSelectedConnection?.provider ?? '')} for indexing
              {/if}
              {#if idxEmbeddingNeedsConsent && idxAnswerNeedsConsent} and {/if}
              {#if idxAnswerNeedsConsent}
                questions and answer passages from {indexEditing.name} to
                {providerLabel(idxAnswerConnection?.provider ?? '')} for answers
              {/if}.
            </span>
          </label>
        </div>
      {/if}

      {#if idxWasEnabled && !idxEnabled}
        <div class="rounded border border-naslos-border p-3">
          <label class="flex items-start gap-2 text-sm">
            <input type="checkbox" class="mt-1" bind:checked={idxDeleteIndex} />
            <span>
              Delete the index when disabling
              <span class="mt-1 block text-xs text-gray-400">
                The files are untouched; the index is rebuilt from files if indexing is enabled again.
              </span>
            </span>
          </label>
        </div>
      {/if}

      {#if idxDryScan}
        <div
          class="rounded border border-naslos-border p-3 text-sm"
          role="status"
          data-testid="ai-dry-scan-result"
        >
          <p class="font-medium">Dry scan (no index written)</p>
          <dl class="mt-2 grid grid-cols-2 gap-2 text-xs sm:grid-cols-3">
            <div><dt class="text-gray-500">Files</dt><dd>{idxDryScan.files}</dd></div>
            <div><dt class="text-gray-500">Size</dt><dd>{formatBytes(idxDryScan.totalBytes)}</dd></div>
            <div><dt class="text-gray-500">Estimated tokens</dt><dd>{idxDryScan.estimatedTokens}</dd></div>
            <div><dt class="text-gray-500">Extractable</dt><dd>{idxDryScan.extractableFiles}</dd></div>
            <div><dt class="text-gray-500">Name only</dt><dd>{idxDryScan.nameOnlyFiles}</dd></div>
            <div><dt class="text-gray-500">Too large</dt><dd>{idxDryScan.tooLargeFiles}</dd></div>
            <div><dt class="text-gray-500">Excluded</dt><dd>{idxDryScan.excludedEntries}</dd></div>
          </dl>
          {#if idxDryScan.encrypted && idxDryScan.encryptedWarning}
            <p class="mt-2 text-xs text-amber-300">{idxDryScan.encryptedWarning}</p>
          {/if}
          {#if idxDryScan.readOnly}
            <p class="mt-2 text-xs text-amber-300">
              This dataset is read-only; indexing will be refused.
            </p>
          {/if}
        </div>
      {/if}
    </form>
    <div slot="footer">
      <Button
        variant="secondary"
        on:click={() => {
          showIndexForm = false;
          indexEditing = null;
        }}
      >
        Cancel
      </Button>
      <Button variant="secondary" loading={idxDryScanning} on:click={runDryScan}>Dry scan</Button>
      <Button loading={idxSaving} disabled={indexEditing.readOnly} on:click={saveIndexing}>
        Save indexing
      </Button>
    </div>
  </Modal>
{/if}
