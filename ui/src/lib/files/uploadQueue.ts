import { get, writable } from 'svelte/store';
import { ApiError } from '$lib/api';
import { beginUpload, cancelUpload, commitUpload, uploadChunk } from './api';

export type UploadStatus =
  | 'queued'
  | 'uploading'
  | 'paused'
  | 'interrupted'
  | 'error'
  | 'conflict'
  | 'done'
  | 'cancelled';

export interface UploadItem {
  id: string;
  sessionId: string;
  dataset: string;
  dir: string;
  name: string;
  size: number;
  uploaded: number;
  chunkSize: number;
  status: UploadStatus;
  error: string;
}

interface Control {
  paused: boolean;
  cancelled: boolean;
}

const STORAGE_KEY = 'naslos:files:uploads';

export const uploadQueue = writable<UploadItem[]>([]);

const files = new Map<string, File>();
const controls = new Map<string, Control>();
const completionHandlers = new Map<string, () => void>();
let restored = false;
let counter = 0;

function nextId(): string {
  counter += 1;
  return `upload-${Date.now()}-${counter}`;
}

function updateItem(id: string, patch: Partial<UploadItem>): void {
  uploadQueue.update((list) => list.map((item) => (item.id === id ? { ...item, ...patch } : item)));
}

function persist(): void {
  if (typeof localStorage === 'undefined') return;
  try {
    const saved = get(uploadQueue)
      .filter((item) => item.sessionId && item.status !== 'done' && item.status !== 'cancelled')
      .map((item) => ({
        ...item,
        status: item.status === 'uploading' || item.status === 'paused' || item.status === 'queued'
          ? 'interrupted'
          : item.status
      }));
    localStorage.setItem(STORAGE_KEY, JSON.stringify(saved));
  } catch {
    // Storage failures only lose reload recovery.
  }
}

export function restoreUploadQueue(): void {
  if (restored || typeof localStorage === 'undefined') return;
  restored = true;
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return;
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return;
    const items: UploadItem[] = parsed
      .filter((item) => item && typeof item.id === 'string' && typeof item.sessionId === 'string')
      .map((item) => ({
        id: item.id,
        sessionId: item.sessionId,
        dataset: String(item.dataset ?? ''),
        dir: String(item.dir ?? ''),
        name: String(item.name ?? ''),
        size: Number(item.size) || 0,
        uploaded: Number(item.uploaded) || 0,
        chunkSize: Number(item.chunkSize) || 8 * 1024 * 1024,
        status: 'interrupted',
        error: typeof item.error === 'string' ? item.error : ''
      }));
    if (items.length > 0) uploadQueue.set(items);
  } catch {
    // Ignore a corrupt queue snapshot.
  }
}

function completion(itemId: string): void {
  const handler = completionHandlers.get(itemId);
  completionHandlers.delete(itemId);
  handler?.();
}

function errorMessage(error: unknown): string {
  if (error instanceof ApiError) return error.message;
  if (error instanceof Error) return error.message;
  return 'Upload failed.';
}

async function runItem(id: string, onDone?: () => void): Promise<void> {
  if (onDone) completionHandlers.set(id, onDone);
  const snapshot = get(uploadQueue).find((item) => item.id === id);
  const file = files.get(id);
  if (!snapshot) return;
  if (!file) {
    updateItem(id, { status: 'interrupted', error: 'Select the file again to resume.' });
    persist();
    return;
  }
  const control = controls.get(id) ?? { paused: false, cancelled: false };
  control.cancelled = false;
  control.paused = false;
  controls.set(id, control);

  updateItem(id, { status: 'uploading', error: '' });
  persist();

  try {
    const begun = await beginUpload({
      dataset: snapshot.dataset,
      path: snapshot.dir,
      name: snapshot.name,
      size: snapshot.size,
      ...(snapshot.sessionId ? { sessionId: snapshot.sessionId } : {})
    });
    if (control.cancelled) {
      try {
        await cancelUpload(begun.sessionId);
      } catch {
        // Best effort: the session expires on its own.
      }
      return;
    }
    const sessionId = begun.sessionId;
    const chunkSize = begun.chunkSize || snapshot.chunkSize;
    let offset = Math.max(0, begun.offset);
    updateItem(id, { sessionId, uploaded: offset, chunkSize });
    persist();

    while (offset < snapshot.size) {
      if (control.cancelled) return;
      if (control.paused) {
        updateItem(id, { status: 'paused' });
        persist();
        return;
      }
      const end = Math.min(offset + chunkSize, snapshot.size);
      const chunk = file.slice(offset, end);
      await uploadChunk(sessionId, offset, chunk);
      if (control.cancelled) return;
      offset = end;
      updateItem(id, { uploaded: offset });
      persist();
    }

    try {
      await commitUpload(sessionId, false);
    } catch (error) {
      if (error instanceof ApiError && error.status === 409) {
        updateItem(id, {
          status: 'conflict',
          error: 'A file with this name already exists. Overwrite it?'
        });
        persist();
        return;
      }
      throw error;
    }
    if (control.cancelled) return;
    updateItem(id, { status: 'done', uploaded: snapshot.size, error: '' });
    files.delete(id);
    controls.delete(id);
    persist();
    completion(id);
  } catch (error) {
    if (control.cancelled) return;
    updateItem(id, { status: 'error', error: errorMessage(error) });
    persist();
  }
}

export function enqueueUploads(
  selected: File[],
  dataset: string,
  dir: string,
  onDone?: () => void
): string[] {
  const items: UploadItem[] = selected.map((file) => ({
    id: nextId(),
    sessionId: '',
    dataset,
    dir,
    name: file.name,
    size: file.size,
    uploaded: 0,
    chunkSize: 8 * 1024 * 1024,
    status: 'queued',
    error: ''
  }));
  for (let i = 0; i < items.length; i += 1) {
    files.set(items[i].id, selected[i]);
    if (onDone) completionHandlers.set(items[i].id, onDone);
  }
  uploadQueue.update((list) => [...list, ...items]);
  for (const item of items) void runItem(item.id, onDone);
  return items.map((item) => item.id);
}

export function pauseItem(id: string): void {
  const item = get(uploadQueue).find((entry) => entry.id === id);
  if (!item || !['uploading', 'queued', 'paused'].includes(item.status)) return;
  const control = controls.get(id) ?? { paused: false, cancelled: false };
  control.paused = true;
  controls.set(id, control);
  if (item.status === 'queued' || item.status === 'paused') {
    updateItem(id, { status: 'paused' });
    persist();
  }
}

export function resumeUpload(id: string, onDone?: () => void): boolean {
  const item = get(uploadQueue).find((entry) => entry.id === id);
  if (!item) return false;
  if (!files.has(id)) return false;
  const control = controls.get(id);
  if (control) control.paused = false;
  void runItem(id, onDone);
  return true;
}

export function attachUploadFile(
  id: string,
  file: File,
  onDone?: () => void
): boolean {
  const item = get(uploadQueue).find((entry) => entry.id === id);
  if (!item) return false;
  if (file.name !== item.name || file.size !== item.size) {
    updateItem(id, {
      status: 'error',
      error: `Select the same file (${item.name}, ${item.size} bytes) to resume.`
    });
    persist();
    return false;
  }
  files.set(id, file);
  controls.delete(id);
  void runItem(id, onDone);
  return true;
}

export async function cancelItem(id: string): Promise<void> {
  const item = get(uploadQueue).find((entry) => entry.id === id);
  if (!item) return;
  const control = controls.get(id) ?? { paused: false, cancelled: false };
  control.cancelled = true;
  controls.set(id, control);
  files.delete(id);
  if (item.sessionId) {
    try {
      await cancelUpload(item.sessionId);
    } catch {
      // The local queue still drops the upload even if the broker already
      // forgot the session.
    }
  }
  updateItem(id, { status: 'cancelled', error: '' });
  controls.delete(id);
  persist();
}

export async function overwriteUpload(id: string, onDone?: () => void): Promise<void> {
  const item = get(uploadQueue).find((entry) => entry.id === id);
  if (!item || !item.sessionId) return;
  if (onDone) completionHandlers.set(id, onDone);
  updateItem(id, { status: 'uploading', error: '' });
  try {
    await commitUpload(item.sessionId, true);
    updateItem(id, { status: 'done', uploaded: item.size, error: '' });
    files.delete(id);
    controls.delete(id);
    persist();
    completion(id);
  } catch (error) {
    updateItem(id, { status: 'error', error: errorMessage(error) });
    persist();
  }
}

export function dismissItem(id: string): void {
  files.delete(id);
  controls.delete(id);
  completionHandlers.delete(id);
  uploadQueue.update((list) => list.filter((item) => item.id !== id));
  persist();
}

export function uploadPercent(item: UploadItem): number {
  if (item.size <= 0) return item.status === 'done' ? 100 : 0;
  return Math.min(100, Math.round((item.uploaded / item.size) * 100));
}
