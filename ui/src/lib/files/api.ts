import { api, ApiError } from '$lib/api';

// Isolated client for the planned /api/files/* and /api/share-links/* contract
// (FR-FILE-08/10/13, FR-LINK-04/08). UI components import only this module so
// route or payload adjustments stay in one place while the broker/API land.

export type FileEntryKind = 'file' | 'dir' | 'symlink' | 'other';

export interface FileRoot {
  /** Dataset GUID used by every per-dataset file route. */
  dataset: string;
  /** Display name (usually the folder/share or dataset name). */
  name: string;
  /** ZFS dataset path for display and deep links, when returned. */
  datasetName?: string;
  locked?: boolean;
  writable?: boolean;
  /** Cloud/Local indexing scope badge (FR-RAG-05), when indexing is configured. */
  scope?: 'cloud' | 'local';
  indexingEnabled?: boolean;
  /** Whether an answer model is configured for this dataset (FR-RAG-18). */
  askAvailable?: boolean;
  /** True when Ask is blocked only by missing/mismatched cloud answer consent. */
  askConsentRequired?: boolean;
  /** Explicit disabled reason code: indexing_disabled | no_answer_model | answer_provider_unavailable | consent_required. */
  askUnavailableReason?: string | null;
}

export interface FileEntry {
  name: string;
  path: string;
  kind: FileEntryKind;
  size: number;
  mtime: string;
  mime?: string;
  previewable?: boolean;
  target?: string;
}

export interface FileListResponse {
  entries: FileEntry[];
  total: number;
  offset: number;
  limit: number;
}

export interface FileListQuery {
  dataset: string;
  path?: string;
  offset?: number;
  limit?: number;
}

export interface FileEvent {
  dataset: string;
  path: string;
}

export interface FileJob {
  id: string;
  kind: string;
  state: 'running' | 'succeeded' | 'failed' | 'cancelled';
  progress?: { bytes: number; estimatedBytes?: number };
  error?: string;
}

export type FileOperationResult = { ok: true } | { jobId: string };

export interface FileTrashItem {
  id: string;
  dataset: string;
  name: string;
  originalPath: string;
  kind: FileEntryKind;
  size: number;
  deletedAt: string;
}

export interface UploadBeginInput {
  dataset: string;
  path: string;
  name: string;
  size: number;
  overwrite?: boolean;
  sessionId?: string;
}

export interface UploadBeginResponse {
  sessionId: string;
  offset: number;
  chunkSize: number;
  size?: number;
}

export interface ShareLink {
  id: string;
  name: string;
  dataset: string;
  path: string;
  kind: 'file' | 'folder';
  createdAt: string;
  expiresAt: string;
  downloads: number;
  maxDownloads?: number;
  hasPassword?: boolean;
  owner?: string;
  /** Present only in the creation response (shown once, FR-LINK-04). */
  url?: string;
}

export interface ShareLinkInput {
  dataset: string;
  path: string;
  expiresInDays?: number;
  password?: string;
  maxDownloads?: number;
}

function jsonInit(method: string, body: unknown): RequestInit {
  return {
    method,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body)
  };
}

function queryString(params: Record<string, string | number | undefined>): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value === undefined) continue;
    search.set(key, String(value));
  }
  const text = search.toString();
  return text ? `?${text}` : '';
}

export function joinPath(dir: string, name: string): string {
  const base = (dir ?? '').replace(/^\/+|\/+$/g, '');
  return base ? `${base}/${name}` : name;
}

export function parentPath(path: string): string {
  const clean = (path ?? '').replace(/^\/+|\/+$/g, '');
  const idx = clean.lastIndexOf('/');
  return idx === -1 ? '' : clean.slice(0, idx);
}

export function baseName(path: string): string {
  const clean = (path ?? '').replace(/^\/+|\/+$/g, '');
  const idx = clean.lastIndexOf('/');
  return idx === -1 ? clean : clean.slice(idx + 1);
}

export async function listRoots(signal?: AbortSignal): Promise<FileRoot[]> {
  const data = await api<FileRoot[] | { roots?: FileRoot[] }>('/api/files/roots', { signal });
  const roots = Array.isArray(data) ? data : data?.roots ?? [];
  return roots.filter((root) => root && typeof root.dataset === 'string');
}

export async function listFiles(
  query: FileListQuery,
  signal?: AbortSignal
): Promise<FileListResponse> {
  const qs = queryString({
    dataset: query.dataset,
    path: query.path ?? '',
    offset: query.offset,
    limit: query.limit
  });
  const data = await api<FileListResponse>(`/api/files/list${qs}`, { signal });
  return {
    entries: Array.isArray(data?.entries) ? data.entries : [],
    total: typeof data?.total === 'number' ? data.total : Array.isArray(data?.entries) ? data.entries.length : 0,
    offset: typeof data?.offset === 'number' ? data.offset : 0,
    limit: typeof data?.limit === 'number' ? data.limit : 0
  };
}

export async function statEntry(
  dataset: string,
  path: string,
  signal?: AbortSignal
): Promise<FileEntry> {
  const qs = queryString({ dataset, path });
  return api<FileEntry>(`/api/files/stat${qs}`, { signal });
}

export function downloadUrl(dataset: string, path: string): string {
  return `/api/files/download${queryString({ dataset, path })}`;
}

export function previewUrl(dataset: string, path: string): string {
  return `/api/files/preview${queryString({ dataset, path })}`;
}

export async function fetchPreview(
  dataset: string,
  path: string,
  signal?: AbortSignal
): Promise<{ blob: Blob; contentType: string }> {
  const res = await fetch(previewUrl(dataset, path), {
    headers: { Accept: '*/*' },
    signal
  });
  if (!res.ok) {
    let message = `HTTP ${res.status}${res.statusText ? ` ${res.statusText}` : ''}`;
    try {
      const text = await res.text();
      const parsed = JSON.parse(text);
      if (typeof parsed?.error === 'string' && parsed.error) message = parsed.error;
    } catch {
      // Keep the status-line message.
    }
    throw new ApiError(res.status, message);
  }
  return {
    blob: await res.blob(),
    contentType: res.headers.get('content-type') ?? ''
  };
}

export async function mkdir(dataset: string, parent: string, name: string): Promise<void> {
  await api('/api/files/mkdir', jsonInit('POST', { dataset, path: parent, name }));
}

export async function renameEntry(dataset: string, path: string, name: string): Promise<void> {
  await api('/api/files/rename', jsonInit('POST', { dataset, path, name }));
}

export async function moveEntry(
  dataset: string,
  path: string,
  to: FileEvent
): Promise<FileOperationResult> {
  const data = await api<FileOperationResult>('/api/files/move', jsonInit('POST', { dataset, path, to }));
  return data && 'jobId' in data ? data : { ok: true };
}

export async function copyEntry(
  dataset: string,
  path: string,
  to: FileEvent
): Promise<FileOperationResult> {
  const data = await api<FileOperationResult>('/api/files/copy', jsonInit('POST', { dataset, path, to }));
  return data && 'jobId' in data ? data : { ok: true };
}

export async function deleteEntry(dataset: string, path: string): Promise<void> {
  await api('/api/files/delete', jsonInit('POST', { dataset, path }));
}

export async function listTrash(signal?: AbortSignal): Promise<FileTrashItem[]> {
  const data = await api<FileTrashItem[] | { items?: FileTrashItem[] }>('/api/files/trash', { signal });
  const items = Array.isArray(data) ? data : data?.items ?? [];
  return items.filter((item) => item && typeof item.id === 'string');
}

export async function restoreTrashItem(dataset: string, id: string): Promise<void> {
  await api('/api/files/trash/restore', jsonInit('POST', { dataset, id }));
}

export async function emptyTrash(dataset?: string): Promise<void> {
  await api('/api/files/trash/empty', jsonInit('POST', dataset ? { dataset } : {}));
}

export async function beginUpload(input: UploadBeginInput): Promise<UploadBeginResponse> {
  const body: UploadBeginInput = { ...input };
  if (!body.sessionId) delete body.sessionId;
  const data = await api<UploadBeginResponse>('/api/files/upload/begin', jsonInit('POST', body));
  if (!data || typeof data.sessionId !== 'string') {
    throw new ApiError(502, 'The upload session response was missing a sessionId.');
  }
  return {
    sessionId: data.sessionId,
    offset: typeof data.offset === 'number' ? data.offset : 0,
    chunkSize: typeof data.chunkSize === 'number' && data.chunkSize > 0 ? data.chunkSize : 8 * 1024 * 1024,
    size: data.size
  };
}

export async function uploadChunk(
  sessionId: string,
  offset: number,
  chunk: Blob
): Promise<void> {
  await api<void>(
    `/api/files/upload/${encodeURIComponent(sessionId)}/chunk${queryString({ offset })}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/octet-stream' },
      body: chunk
    }
  );
}

export async function commitUpload(sessionId: string, overwrite = false): Promise<void> {
  await api(`/api/files/upload/${encodeURIComponent(sessionId)}/commit`, jsonInit('POST', { overwrite }));
}

export async function cancelUpload(sessionId: string): Promise<void> {
  await api(`/api/files/upload/${encodeURIComponent(sessionId)}`, { method: 'DELETE' });
}

export async function getFileJob(id: string): Promise<FileJob> {
  return api<FileJob>(`/api/files/jobs/${encodeURIComponent(id)}`);
}

export async function cancelFileJob(id: string): Promise<void> {
  await api(`/api/files/jobs/${encodeURIComponent(id)}`, { method: 'DELETE' });
}

export async function listShareLinks(signal?: AbortSignal): Promise<ShareLink[]> {
  const data = await api<ShareLink[] | { links?: ShareLink[] }>('/api/share-links', { signal });
  const links = Array.isArray(data) ? data : data?.links ?? [];
  return links.filter((link) => link && typeof link.id === 'string');
}

export async function createShareLink(
  input: ShareLinkInput
): Promise<{ link: ShareLink; url: string }> {
  const data = await api<{ link: ShareLink; url: string }>('/api/share-links', jsonInit('POST', input));
  if (!data?.link || !data.url) {
    throw new ApiError(502, 'The share-link response did not include the one-time URL.');
  }
  return data;
}

export async function revokeShareLink(id: string): Promise<void> {
  await api(`/api/share-links/${encodeURIComponent(id)}`, { method: 'DELETE' });
}

const MIME_BY_EXT: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
  bmp: 'image/bmp',
  avif: 'image/avif',
  mp3: 'audio/mpeg',
  wav: 'audio/wav',
  ogg: 'audio/ogg',
  flac: 'audio/flac',
  m4a: 'audio/mp4',
  mp4: 'video/mp4',
  webm: 'video/webm',
  ogv: 'video/ogg',
  mov: 'video/quicktime',
  pdf: 'application/pdf',
  txt: 'text/plain',
  md: 'text/plain',
  markdown: 'text/plain',
  csv: 'text/plain',
  tsv: 'text/plain',
  json: 'text/plain',
  log: 'text/plain',
  yaml: 'text/plain',
  yml: 'text/plain',
  toml: 'text/plain',
  ini: 'text/plain',
  conf: 'text/plain',
  sh: 'text/plain',
  rs: 'text/plain',
  ts: 'text/plain',
  js: 'text/plain',
  py: 'text/plain',
  css: 'text/plain'
};

function extension(name: string): string {
  const idx = name.lastIndexOf('.');
  return idx === -1 ? '' : name.slice(idx + 1).toLowerCase();
}

export function isAlwaysDownload(name: string, mime?: string): boolean {
  const type = (mime ?? '').toLowerCase();
  if (type.includes('text/html') || type.includes('image/svg+xml') || type.startsWith('application/xhtml')) {
    return true;
  }
  const ext = extension(name);
  return ext === 'html' || ext === 'htm' || ext === 'xhtml' || ext === 'svg' || ext === 'svgz';
}

export type PreviewKind = 'image' | 'audio' | 'video' | 'pdf' | 'text' | 'download';

export function previewKind(name: string, mime?: string): PreviewKind {
  if (isAlwaysDownload(name, mime)) return 'download';
  const type = (mime ?? MIME_BY_EXT[extension(name)] ?? '').toLowerCase();
  if (type.startsWith('image/')) return 'image';
  if (type.startsWith('audio/')) return 'audio';
  if (type.startsWith('video/')) return 'video';
  if (type === 'application/pdf') return 'pdf';
  if (type.startsWith('text/')) return 'text';
  return 'download';
}

export function entryIcon(entry: Pick<FileEntry, 'kind' | 'name' | 'mime'>): string {
  if (entry.kind === 'dir') return 'folder';
  if (entry.kind === 'symlink') return 'link';
  const kind = previewKind(entry.name, entry.mime);
  switch (kind) {
    case 'image':
      return 'image';
    case 'audio':
      return 'music';
    case 'video':
      return 'film';
    case 'text':
    case 'pdf':
      return 'file-text';
    default:
      return 'file';
  }
}
