import { ApiError, api } from '$lib/api';

// Isolated client for the C3 search and Ask contract (/api/search,
// /api/search/ask). UI components import only this module so payload, SSE
// parsing and Naslos-built citation links stay aligned with the backend.

export const MAX_SEARCH_OFFSET = 400;
export const MAX_HISTORY_MESSAGE_CHARS = 4000;
export const MAX_HISTORY_TOTAL_CHARS = 20000;
export const MAX_HISTORY_TURNS = 10;

export interface SearchNotice {
  code: string;
  message: string;
  dataset?: string;
}

export interface SearchHit {
  dataset: string;
  datasetName: string;
  displayName: string;
  scope?: 'cloud' | 'local' | null;
  path: string;
  kind: string;
  snippet: string;
  score: number;
}

export interface SearchDatasetSummary {
  dataset: string;
  name: string;
  displayName: string;
  scope?: 'cloud' | 'local' | null;
  indexingEnabled: boolean;
  keywordAvailable: boolean;
  semanticAvailable: boolean;
  capReached: boolean;
  notice?: string | null;
}

export interface SearchResponse {
  query: string;
  scope: 'dataset' | 'all';
  hits: SearchHit[];
  datasets: SearchDatasetSummary[];
  notices: SearchNotice[];
  offset: number;
  limit: number;
  hasMore: boolean;
}

export interface SearchInput {
  query: string;
  dataset?: string;
  limit?: number;
  offset?: number;
}

export interface Citation {
  index: number;
  dataset: string;
  datasetName: string;
  displayName: string;
  path: string;
  kind: string;
  snippet: string;
  scope?: 'cloud' | 'local' | null;
}

export interface AskMeta {
  dataset: string;
  datasetName: string;
  displayName: string;
  provider: string;
  providerLabel: string;
  connectionId: string;
  model: string;
  scope?: 'cloud' | 'local' | null;
  citations: Citation[];
  notices: SearchNotice[];
}

export interface AskHistoryTurn {
  role: 'user' | 'assistant';
  content: string;
}

export interface AskInput {
  dataset: string;
  question: string;
  history?: AskHistoryTurn[];
}

export interface AskHandlers {
  onMeta?: (meta: AskMeta) => void;
  onDelta?: (text: string) => void;
  onDone?: () => void;
  onError?: (message: string, code?: string) => void;
}

function jsonInit(body: unknown): RequestInit {
  return {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body)
  };
}

/** Search one dataset or all datasets the signed-in user can read. */
export async function searchFiles(
  input: SearchInput,
  signal?: AbortSignal
): Promise<SearchResponse> {
  const payload: Record<string, unknown> = {
    query: input.query,
    dataset: input.dataset ?? ''
  };
  if (input.limit !== undefined) payload.limit = input.limit;
  if (input.offset !== undefined) payload.offset = input.offset;
  const data = await api<Partial<SearchResponse>>('/api/search', {
    ...jsonInit(payload),
    signal
  });
  return {
    query: typeof data?.query === 'string' ? data.query : input.query,
    scope: data?.scope === 'all' ? 'all' : 'dataset',
    hits: Array.isArray(data?.hits) ? data.hits : [],
    datasets: Array.isArray(data?.datasets) ? data.datasets : [],
    notices: Array.isArray(data?.notices) ? data.notices : [],
    offset: typeof data?.offset === 'number' ? data.offset : input.offset ?? 0,
    limit: typeof data?.limit === 'number' ? data.limit : input.limit ?? 10,
    hasMore: data?.hasMore === true
  };
}

function citationSearchParams(citation: Pick<Citation, 'dataset' | 'path'>): string {
  const parent = citation.path.includes('/')
    ? citation.path.slice(0, citation.path.lastIndexOf('/'))
    : '';
  const params = new URLSearchParams();
  if (citation.dataset) params.set('dataset', citation.dataset);
  if (parent) params.set('path', parent);
  const query = params.toString();
  return query ? `/files?${query}` : '/files';
}

/** A Naslos-built internal link to the containing folder in the Files page. */
export function citationLink(citation: Pick<Citation, 'dataset' | 'path'>): string {
  return citationSearchParams(citation);
}

/** A Naslos-built internal link to a search hit's containing folder. */
export function hitFileLink(hit: Pick<SearchHit, 'dataset' | 'path'>): string {
  return citationSearchParams(hit);
}

function fileName(path: string): string {
  const clean = path.replace(/^\/+|\/+$/g, '');
  const idx = clean.lastIndexOf('/');
  return idx === -1 ? clean : clean.slice(idx + 1);
}

export function hitFileName(path: string): string {
  return fileName(path);
}

export interface PagingState {
  nextOffset: number;
  hasMore: boolean;
  capped: boolean;
}

/** Advance the page offset but stop at the API maximum offset. */
export function nextPaging(offset: number, returned: number, hasMore: boolean): PagingState {
  const nextOffset = offset + returned;
  const capped = hasMore && nextOffset > MAX_SEARCH_OFFSET;
  return { nextOffset, hasMore: hasMore && !capped, capped };
}

function truncateChars(text: string, maxChars: number): string {
  const chars = Array.from(text);
  return chars.length <= maxChars ? text : chars.slice(0, maxChars).join('');
}

/**
 * Build a bounded browser-only history compatible with the server limits:
 * at most 10 messages, each <=4000 characters and total <=20000 characters.
 * Recent whole turns are kept; oversized answers are truncated so one long
 * answer cannot make every following Ask fail with HTTP 400.
 */
export function buildAskHistory(
  turns: Array<{ question: string; answer: string }>
): AskHistoryTurn[] {
  const out: AskHistoryTurn[] = [];
  let total = 0;
  const recent = turns.slice(-Math.floor(MAX_HISTORY_TURNS / 2));
  for (let index = recent.length - 1; index >= 0; index--) {
    const turn = recent[index];
    const messages: AskHistoryTurn[] = [];
    const question = truncateChars(turn.question.trim(), MAX_HISTORY_MESSAGE_CHARS);
    if (question) messages.push({ role: 'user', content: question });
    const answer = truncateChars(turn.answer.trim(), MAX_HISTORY_MESSAGE_CHARS);
    if (answer) messages.push({ role: 'assistant', content: answer });
    if (!messages.length || out.length + messages.length > MAX_HISTORY_TURNS) continue;
    const cost = messages.reduce((sum, message) => sum + Array.from(message.content).length, 0);
    if (total + cost > MAX_HISTORY_TOTAL_CHARS) continue;
    out.unshift(...messages);
    total += cost;
  }
  return out;
}

async function readErrorResponse(res: Response): Promise<ApiError> {
  const statusLine = `HTTP ${res.status}${res.statusText ? ` ${res.statusText}` : ''}`;
  if ((res.headers.get('content-type') ?? '').toLowerCase().includes('text/html')) {
    return new ApiError(res.status, statusLine);
  }
  let text = '';
  try {
    text = await res.text();
  } catch {
    // Keep the status line.
  }
  try {
    const body = JSON.parse(text);
    const message =
      typeof body?.error === 'string' && body.error
        ? body.error
        : typeof body?.message === 'string' && body.message
          ? body.message
          : statusLine;
    const code = typeof body?.code === 'string' && body.code ? body.code : undefined;
    return new ApiError(res.status, message, code);
  } catch {
    return new ApiError(res.status, text.trim() || statusLine);
  }
}

function dispatchSseBlock(block: string, handlers: AskHandlers): boolean {
  let event = 'message';
  const dataLines: string[] = [];
  for (const line of block.split(/\r?\n/)) {
    if (line.startsWith('event:')) event = line.slice(6).trim();
    else if (line.startsWith('data:')) dataLines.push(line.slice(5).trimStart());
  }
  if (!dataLines.length) return false;
  let payload: any;
  try {
    payload = JSON.parse(dataLines.join('\n'));
  } catch {
    return false;
  }
  switch (event) {
    case 'meta':
      handlers.onMeta?.({
        dataset: typeof payload?.dataset === 'string' ? payload.dataset : '',
        datasetName: typeof payload?.datasetName === 'string' ? payload.datasetName : '',
        displayName: typeof payload?.displayName === 'string' ? payload.displayName : '',
        provider: typeof payload?.provider === 'string' ? payload.provider : '',
        providerLabel: typeof payload?.providerLabel === 'string' ? payload.providerLabel : '',
        connectionId: typeof payload?.connectionId === 'string' ? payload.connectionId : '',
        model: typeof payload?.model === 'string' ? payload.model : '',
        scope: payload?.scope === 'cloud' || payload?.scope === 'local' ? payload.scope : null,
        citations: Array.isArray(payload?.citations) ? payload.citations : [],
        notices: Array.isArray(payload?.notices) ? payload.notices : []
      });
      return false;
    case 'delta':
      if (typeof payload?.text === 'string') handlers.onDelta?.(payload.text);
      return false;
    case 'done':
      handlers.onDone?.();
      return true;
    case 'error':
      handlers.onError?.(
        typeof payload?.error === 'string' && payload.error
          ? payload.error
          : 'The answer could not be completed.',
        typeof payload?.code === 'string' ? payload.code : undefined
      );
      return true;
    default:
      return false;
  }
}

/**
 * Ask one question and stream the answer (SSE: `meta`, `delta`, `done`,
 * `error`). Prior turns are passed from the browser caller; the server stores
 * no chat history. Rendered text is always plain text; links are built only
 * from `citationLink`/`hitFileLink` for real citations/hits.
 */
export async function askQuestion(
  input: AskInput,
  handlers: AskHandlers,
  signal?: AbortSignal
): Promise<void> {
  const res = await fetch('/api/search/ask', {
    ...jsonInit({
      dataset: input.dataset,
      question: input.question,
      history: input.history ?? []
    }),
    headers: {
      'Content-Type': 'application/json',
      Accept: 'text/event-stream'
    },
    signal
  });
  if (!res.ok) throw await readErrorResponse(res);
  if (!res.body) throw new ApiError(502, 'The answer stream is unavailable.');
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let terminal = false;
  try {
    while (!terminal) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let boundary = buffer.search(/\r?\n\r?\n/);
      while (boundary !== -1) {
        const block = buffer.slice(0, boundary);
        const match = /\r?\n\r?\n/.exec(buffer.slice(boundary));
        const sep = match ? match[0].length : 2;
        buffer = buffer.slice(boundary + sep);
        if (dispatchSseBlock(block, handlers)) terminal = true;
        boundary = buffer.search(/\r?\n\r?\n/);
      }
    }
    buffer += decoder.decode();
    if (!terminal && buffer.trim()) {
      terminal = dispatchSseBlock(buffer, handlers);
    }
  } finally {
    if (terminal) await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
  if (!terminal) {
    handlers.onError?.('The answer stream ended unexpectedly.');
  }
}
