<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { page } from '$app/state';
  import { ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import EmptyState from '$lib/components/EmptyState.svelte';
  import ErrorState from '$lib/components/ErrorState.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import LoadingState from '$lib/components/LoadingState.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { listRoots, type FileRoot } from '$lib/files/api';
  import {
    askQuestion,
    buildAskHistory,
    citationLink,
    hitFileLink,
    hitFileName,
    nextPaging,
    searchFiles,
    type Citation,
    type SearchHit,
    type SearchNotice
  } from '$lib/search/api';

  interface ConversationTurn {
    id: number;
    question: string;
    answer: string;
    citations: Citation[];
    notices: SearchNotice[];
    pending: boolean;
    error: string;
    providerLabel?: string;
    model?: string;
  }

  const ALL_DATASETS = '__all__';
  const PAGE_LIMIT = 10;

  let roots: FileRoot[] = [];
  let rootsLoading = true;
  let rootsError = '';

  let selectedDataset = ALL_DATASETS;
  let query = '';
  let searchedQuery = '';
  let hits: SearchHit[] = [];
  let notices: SearchNotice[] = [];
  let hasMore = false;
  let nextOffset = 0;
  let searched = false;
  let loading = false;
  let loadingMore = false;
  let loadMoreError = '';
  let error = '';
  let pagingCapped = false;
  let searchSeq = 0;
  let searchAbort: AbortController | null = null;

  let askInput = '';
  let turns: ConversationTurn[] = [];
  let asking = false;
  let turnSeq = 0;
  let askSeq = 0;
  let askAbort: AbortController | null = null;

  $: readableRoots = roots.filter((root) => !root.locked && root.writable !== false);
  $: currentRoot =
    selectedDataset === ALL_DATASETS
      ? null
      : readableRoots.find((root) => root.dataset === selectedDataset) ?? null;
  $: askDataset = selectedDataset === ALL_DATASETS ? null : currentRoot;
  $: askAvailable = !!askDataset && askDataset.askAvailable === true;
  $: askDisabledReason =
    selectedDataset === ALL_DATASETS
      ? 'Choose one dataset to ask a question.'
      : !askDataset
        ? 'Ask is not available for this dataset.'
        : !askAvailable
          ? askDataset.askConsentRequired ||
            askDataset.askUnavailableReason === 'consent_required'
            ? "Ask is unavailable: cloud consent is required for this dataset's answer provider. Ask an admin to save indexing settings with cloud consent."
            : askDataset.askUnavailableReason === 'indexing_disabled'
              ? 'Ask is unavailable: indexing is disabled for this dataset.'
              : askDataset.askUnavailableReason === 'answer_provider_unavailable'
                ? 'Ask is unavailable: the configured answer provider is disabled.'
                : 'Ask is unavailable: no answer model is configured for this dataset.'
          : '';
  $: scopeLabel = (scope?: string | null) =>
    scope === 'cloud' ? 'Cloud' : scope === 'local' ? 'Local' : '';
  $: kindLabel = (kind: string) =>
    kind === 'hybrid'
      ? 'Keyword + semantic'
      : kind === 'semantic'
        ? 'Semantic'
        : kind === 'name'
          ? 'Name'
          : 'Keyword';

  onMount(() => {
    void loadRoots();
  });

  onDestroy(() => {
    searchAbort?.abort();
    askAbort?.abort();
  });

  async function loadRoots() {
    rootsLoading = true;
    rootsError = '';
    try {
      roots = await listRoots();
      const requested = page.url.searchParams.get('dataset') ?? '';
      if (
        requested &&
        roots.some(
          (root) => !root.locked && root.writable !== false && root.dataset === requested
        )
      ) {
        selectedDataset = requested;
      }
    } catch (e) {
      rootsError = e instanceof ApiError ? e.message : 'Could not load datasets.';
    } finally {
      rootsLoading = false;
    }
  }

  function resetSearchState() {
    hits = [];
    notices = [];
    hasMore = false;
    nextOffset = 0;
    searched = false;
    searchedQuery = '';
    loadMoreError = '';
    error = '';
    pagingCapped = false;
  }

  function onDatasetChange() {
    searchSeq += 1;
    askSeq += 1;
    searchAbort?.abort();
    searchAbort = null;
    askAbort?.abort();
    askAbort = null;
    loading = false;
    loadingMore = false;
    asking = false;
    resetSearchState();
    turns = [];
    askInput = '';
  }

  function mergeNotices(existing: SearchNotice[], incoming: SearchNotice[]): SearchNotice[] {
    const seen = new Set(existing.map((n) => `${n.code}|${n.message}|${n.dataset ?? ''}`));
    const merged = [...existing];
    for (const notice of incoming) {
      const key = `${notice.code}|${notice.message}|${notice.dataset ?? ''}`;
      if (!seen.has(key)) {
        seen.add(key);
        merged.push(notice);
      }
    }
    return merged;
  }

  async function submitSearch() {
    const trimmed = query.trim();
    if (!trimmed) {
      error = 'Enter a search query.';
      hits = [];
      searched = true;
      return;
    }
    searchAbort?.abort();
    const controller = new AbortController();
    searchAbort = controller;
    const seq = ++searchSeq;
    loading = true;
    error = '';
    loadMoreError = '';
    pagingCapped = false;
    try {
      const response = await searchFiles(
        {
          query: trimmed,
          dataset: selectedDataset === ALL_DATASETS ? undefined : selectedDataset,
          limit: PAGE_LIMIT,
          offset: 0
        },
        controller.signal
      );
      if (seq !== searchSeq) return;
      hits = response.hits;
      notices = response.notices;
      const paging = nextPaging(response.offset, response.hits.length, response.hasMore);
      hasMore = paging.hasMore;
      nextOffset = paging.nextOffset;
      pagingCapped = paging.capped;
      searchedQuery = response.query;
      searched = true;
    } catch (e) {
      if (e instanceof DOMException && e.name === 'AbortError') return;
      if (seq !== searchSeq) return;
      hits = [];
      notices = [];
      hasMore = false;
      nextOffset = 0;
      pagingCapped = false;
      error = e instanceof ApiError ? e.message : 'Search failed. Try again.';
      searched = true;
    } finally {
      if (seq === searchSeq) loading = false;
    }
  }

  async function loadMore() {
    if (loadingMore || !hasMore || loading) return;
    searchAbort?.abort();
    const controller = new AbortController();
    searchAbort = controller;
    const seq = searchSeq;
    loadingMore = true;
    loadMoreError = '';
    try {
      const response = await searchFiles(
        {
          query: searchedQuery,
          dataset: selectedDataset === ALL_DATASETS ? undefined : selectedDataset,
          limit: PAGE_LIMIT,
          offset: nextOffset
        },
        controller.signal
      );
      if (seq !== searchSeq) return;
      hits = [...hits, ...response.hits];
      notices = mergeNotices(notices, response.notices);
      const paging = nextPaging(response.offset, response.hits.length, response.hasMore);
      hasMore = paging.hasMore;
      nextOffset = paging.nextOffset;
      pagingCapped = paging.capped;
    } catch (e) {
      if (e instanceof DOMException && e.name === 'AbortError') return;
      if (seq !== searchSeq) return;
      loadMoreError = e instanceof ApiError ? e.message : 'Could not load more results.';
    } finally {
      loadingMore = false;
    }
  }

  function updateTurn(id: number, patch: (turn: ConversationTurn) => ConversationTurn) {
    turns = turns.map((turn) => (turn.id === id ? patch(turn) : turn));
  }

  async function submitAsk() {
    const question = askInput.trim();
    if (!askAvailable || !askDataset || !question || asking) return;
    askAbort?.abort();
    const controller = new AbortController();
    askAbort = controller;
    const seq = ++askSeq;
    const id = ++turnSeq;
    const history = buildAskHistory(turns);
    turns = [
      ...turns,
      {
        id,
        question,
        answer: '',
        citations: [],
        notices: [],
        pending: true,
        error: ''
      }
    ];
    askInput = '';
    asking = true;
    try {
      await askQuestion(
        { dataset: askDataset.dataset, question, history },
        {
          onMeta(meta) {
            updateTurn(id, (turn) => ({
              ...turn,
              citations: Array.isArray(meta.citations) ? meta.citations : [],
              notices: Array.isArray(meta.notices) ? meta.notices : [],
              providerLabel: meta.providerLabel || meta.provider,
              model: meta.model
            }));
          },
          onDelta(text) {
            updateTurn(id, (turn) => ({ ...turn, answer: turn.answer + text }));
          },
          onDone() {
            updateTurn(id, (turn) => ({ ...turn, pending: false }));
          },
          onError(message) {
            updateTurn(id, (turn) => ({ ...turn, pending: false, error: message }));
          }
        },
        controller.signal
      );
    } catch (e) {
      if (e instanceof DOMException && e.name === 'AbortError') return;
      const message = e instanceof ApiError ? e.message : 'Could not get an answer.';
      updateTurn(id, (turn) => ({ ...turn, pending: false, error: message }));
    } finally {
      if (seq === askSeq) asking = false;
      updateTurn(id, (turn) => ({ ...turn, pending: false }));
    }
  }

  function clearConversation() {
    turns = [];
    askInput = '';
  }
</script>

<div class="mx-auto max-w-5xl">
  <PageHeader
    title="Search"
    subtitle="Search files across the datasets you can read, or ask cited questions about one indexed dataset."
  >
    <Button href="/files" variant="secondary" slot="actions">
      <Icon name="folder" size={16} /> Open Files
    </Button>
  </PageHeader>

  {#if rootsLoading}
    <LoadingState label="Loading datasets..." />
  {:else if rootsError}
    <ErrorState message={rootsError} retry={() => void loadRoots()} />
  {:else}
    <section class="card" aria-labelledby="search-form-title">
      <h2 id="search-form-title" class="mb-4 text-lg font-bold">Find files</h2>
      <form on:submit|preventDefault={submitSearch} class="space-y-4">
        <div class="grid gap-4 md:grid-cols-[minmax(0,1fr)_minmax(12rem,18rem)]">
          <FormField
            label="Search query"
            id="search-query"
            required
            hint="Keywords, file names or a natural-language phrase (maximum 512 characters)."
          >
            <input
              id="search-query"
              type="search"
              class="input w-full"
              maxlength="512"
              placeholder="Search files..."
              autocomplete="off"
              bind:value={query}
              disabled={loading}
            />
          </FormField>
          <FormField
            label="Dataset"
            id="search-dataset"
            hint="All readable searches every dataset your account can open."
          >
            <select
              id="search-dataset"
              class="input w-full"
              bind:value={selectedDataset}
              on:change={onDatasetChange}
              disabled={asking}
            >
              <option value={ALL_DATASETS}>All readable datasets</option>
              {#each readableRoots as root (root.dataset)}
                <option value={root.dataset}>
                  {root.name}{root.datasetName && root.datasetName !== root.name
                    ? ` — ${root.datasetName}`
                    : ''}
                </option>
              {/each}
            </select>
          </FormField>
        </div>
        <div class="flex flex-wrap items-center gap-3">
          <Button type="submit" loading={loading} disabled={loading}>
            <Icon name="search" size={16} /> Search
          </Button>
          {#if selectedDataset !== ALL_DATASETS && currentRoot?.indexingEnabled === false}
            <span class="callout callout-neutral" data-testid="search-indexing-off">
              Indexing is disabled for this dataset.
            </span>
          {/if}
        </div>
      </form>
    </section>

    <section class="mt-6" aria-labelledby="search-results-title" data-testid="search-results">
      <h2 id="search-results-title" class="mb-3 text-lg font-bold">Results</h2>
      {#if loading}
        <LoadingState label="Searching..." />
      {:else if error}
        <ErrorState message={error} retry={() => void submitSearch()} />
      {:else if !searched}
        <EmptyState
          icon="search"
          title="Search your files"
          detail="Enter a query to search keywords and file names, plus semantic matches when an embedding model is configured."
        />
      {:else}
        {#if notices.length > 0}
          <div
            class="mb-4 space-y-2"
            role="status"
            data-testid="search-notices"
            aria-live="polite"
          >
            {#each notices as notice (`${notice.code}|${notice.message}|${notice.dataset ?? ''}`)}
              <p class="callout callout-warn flex items-start gap-2">
                <Icon name="triangle-alert" size={16} />
                <span class="break-words">{notice.message}</span>
              </p>
            {/each}
          </div>
        {/if}
        {#if hits.length === 0}
          <EmptyState
            icon="search"
            title="No matching files"
            detail={searchedQuery
              ? `Nothing readable matched “${searchedQuery}”. Try a different query or dataset.`
              : 'Nothing readable matched your query.'}
          />
        {:else}
          <p class="mb-3 text-sm text-gray-400" data-testid="search-summary">
            {hits.length} {hits.length === 1 ? 'result' : 'results'} for “{searchedQuery}”
          </p>
          <ul class="space-y-3">
            {#each hits as hit, index (`${hit.dataset}:${hit.path}:${index}`)}
              <li class="card p-4" data-testid="search-hit">
                <div class="mb-1 flex flex-wrap items-center gap-2">
                  <a
                    class="break-words font-semibold text-naslos-link hover:underline"
                    href={hitFileLink(hit)}
                    data-testid="search-hit-link"
                  >
                    {hitFileName(hit.path)}
                  </a>
                  <StatusBadge label={kindLabel(hit.kind)} state={hit.kind} tone={hit.kind === 'semantic' || hit.kind === 'hybrid' ? 'info' : 'neutral'} />
                  {#if scopeLabel(hit.scope)}
                    <StatusBadge
                      label={scopeLabel(hit.scope)}
                      state={hit.scope ?? ''}
                      tone={hit.scope === 'cloud' ? 'info' : 'ok'}
                    />
                  {/if}
                </div>
                <p class="mb-2 text-xs text-gray-500 break-all">
                  {hit.displayName}{hit.datasetName && hit.datasetName !== hit.displayName
                    ? ` (${hit.datasetName})`
                    : ''} · {hit.path}
                </p>
                <p class="whitespace-pre-wrap break-words text-sm text-gray-300">
                  {hit.snippet}
                </p>
                <div class="mt-3">
                  <a
                    class="text-sm font-medium text-naslos-link hover:underline"
                    href={hitFileLink(hit)}
                  >
                    Open in Files
                  </a>
                </div>
              </li>
            {/each}
          </ul>
          {#if loadMoreError}
            <div role="alert" class="callout callout-bad mt-4">{loadMoreError}</div>
          {/if}
          {#if pagingCapped}
            <p class="callout callout-neutral mt-4" role="status" data-testid="search-paging-cap">
              Showing the first {nextOffset} results. Refine the search to see more matches.
            </p>
          {/if}
          {#if hasMore}
            <div class="mt-4 flex justify-center">
              <Button
                variant="secondary"
                loading={loadingMore}
                disabled={loadingMore}
                on:click={() => void loadMore()}
                data-testid="search-load-more"
              >
                Load more
              </Button>
            </div>
          {/if}
        {/if}
      {/if}
    </section>

    <section class="card mt-8" aria-labelledby="ask-title" data-testid="ask-panel">
      <div class="mb-2 flex flex-wrap items-start justify-between gap-2">
        <div>
          <h2 id="ask-title" class="text-lg font-bold">Ask</h2>
          <p class="text-sm text-gray-400">
            Ask a question about one indexed dataset. Answers cite the files they use; prior
            turns stay in this browser tab only.
          </p>
        </div>
        {#if turns.length > 0}
          <Button
            variant="ghost"
            size="sm"
            on:click={clearConversation}
            disabled={asking}
            data-testid="ask-clear"
          >
            Clear conversation
          </Button>
        {/if}
      </div>

      {#if askDisabledReason}
        <p class="callout callout-neutral mb-4" data-testid="ask-unavailable">
          {askDisabledReason}
        </p>
      {/if}

      <form on:submit|preventDefault={submitAsk} class="space-y-3">
        <FormField
          label="Question"
          id="ask-question"
          required={askAvailable}
          hint="Only passages your account can read are sent to the answer model (maximum 2000 characters)."
        >
          <textarea
            id="ask-question"
            class="input w-full"
            rows="3"
            maxlength="2000"
            placeholder={askAvailable
              ? 'Ask a question about this dataset...'
              : 'Choose a dataset with an answer model to use Ask.'}
            bind:value={askInput}
            disabled={!askAvailable || asking}
          ></textarea>
        </FormField>
        <Button
          type="submit"
          loading={asking}
          disabled={!askAvailable || asking || !askInput.trim()}
          data-testid="ask-submit"
        >
          <Icon name="bot" size={16} /> Ask
        </Button>
      </form>

      {#if turns.length > 0}
        <div class="mt-6 space-y-4">
          {#each turns as turn (turn.id)}
            <article
              class="rounded-xl border border-naslos-border bg-naslos-dark/40 p-4"
              data-testid="ask-turn"
              aria-busy={turn.pending ? 'true' : undefined}
            >
              <h3 class="text-xs font-semibold uppercase tracking-wide text-gray-500">
                You asked
              </h3>
              <p class="mt-1 whitespace-pre-wrap break-words text-sm text-gray-200">
                {turn.question}
              </p>
              <h3 class="mt-4 text-xs font-semibold uppercase tracking-wide text-gray-500">
                Answer
              </h3>
              {#if turn.pending && !turn.answer}
                <p class="mt-1 text-sm text-gray-400" role="status">Answering…</p>
              {/if}
              <p
                class="mt-1 whitespace-pre-wrap break-words text-sm text-gray-200"
                data-testid="ask-answer"
                aria-live="polite"
              >
                {turn.answer}
              </p>
              {#if turn.providerLabel || turn.model}
                <p class="mt-2 text-xs text-gray-500">
                  {turn.providerLabel ?? ''}{turn.providerLabel && turn.model ? ' · ' : ''}{turn.model ?? ''}
                </p>
              {/if}
              {#if turn.error}
                <div role="alert" class="callout callout-bad mt-3" data-testid="ask-error">
                  {turn.error}
                </div>
              {/if}
              {#if turn.notices.length > 0}
                <div class="mt-3 space-y-2" role="status" data-testid="ask-notices">
                  {#each turn.notices as notice (`${notice.code}|${notice.message}`)}
                    <p class="callout callout-warn text-xs">{notice.message}</p>
                  {/each}
                </div>
              {/if}
              {#if turn.citations.length > 0}
                <div class="mt-4" data-testid="ask-citations">
                  <h4 class="mb-2 text-xs font-semibold uppercase tracking-wide text-gray-500">
                    Sources
                  </h4>
                  <ol class="space-y-2">
                    {#each turn.citations as citation (citation.index)}
                      <li class="rounded-lg border border-naslos-border p-3">
                        <a
                          class="break-words text-sm font-medium text-naslos-link hover:underline"
                          href={citationLink(citation)}
                          data-testid="ask-citation-link"
                        >
                          [{citation.index}] {citation.displayName} · {citation.path}
                        </a>
                        <p class="mt-1 whitespace-pre-wrap break-words text-xs text-gray-400">
                          {citation.snippet}
                        </p>
                      </li>
                    {/each}
                  </ol>
                </div>
              {/if}
            </article>
          {/each}
        </div>
      {/if}
    </section>
  {/if}
</div>
