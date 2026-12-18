import { get, writable } from 'svelte/store';
import { api } from '$lib/api';

export type InterfaceMode = 'easy' | 'advanced';

export interface SetupState {
  completed: boolean;
  completedAt: string | null;
  steps: Record<string, string>;
  defaultMode: InterfaceMode;
}

/** Whether the shell's identity/setup/preference read has completed. */
export const shellLoaded = writable(false);
export const isAdmin = writable(false);
export const username = writable('');
export const setupState = writable<SetupState | null>(null);
/** The effective interface mode: the user's server-side preference, or the
 * node's `setup.defaultMode` when they have not picked one. */
export const interfaceMode = writable<InterfaceMode>('advanced');
export const preferenceExplicit = writable(false);

function normalizeMode(value: unknown): InterfaceMode | null {
  return value === 'easy' || value === 'advanced' ? value : null;
}

async function fetchJson(path: string): Promise<any | null> {
  try {
    const res = await fetch(path, { headers: { Accept: 'application/json' } });
    if (!res.ok) return null;
    return await res.json();
  } catch {
    return null;
  }
}

function normalizeSetup(value: any): SetupState | null {
  if (!value || typeof value !== 'object' || typeof value.completed !== 'boolean') return null;
  return {
    completed: value.completed,
    completedAt: typeof value.completedAt === 'string' ? value.completedAt : null,
    steps:
      value.steps && typeof value.steps === 'object' && !Array.isArray(value.steps)
        ? value.steps
        : {},
    defaultMode: normalizeMode(value.defaultMode) ?? 'advanced'
  };
}

export function setSetupStateFromResponse(value: any): void {
  const setup = normalizeSetup(value);
  if (!setup) return;
  setupState.set(setup);
  if (!get(preferenceExplicit)) {
    interfaceMode.set(setup.defaultMode);
  }
}

let inFlight: Promise<void> | null = null;

/**
 * Load the shell state once: identity (trusted headers via `/api/auth/me`),
 * setup state and the caller's effective interface preference. Failures are
 * conservative: an unreadable setup state never triggers the wizard and an
 * unreadable preference leaves the full Advanced navigation in place.
 */
export function loadShell(force = false): Promise<void> {
  if (inFlight && !force) return inFlight;
  inFlight = (async () => {
    const [me, setup, pref] = await Promise.all([
      fetchJson('/api/auth/me'),
      fetchJson('/api/setup/state'),
      fetchJson('/api/account/preferences')
    ]);

    if (me && typeof me === 'object') {
      username.set(typeof me.username === 'string' ? me.username : '');
      const rawGroups = Array.isArray(me.groups) ? me.groups.join(',') : String(me.groups ?? '');
      const groups = rawGroups.split(',').map((group: string) => group.trim());
      isAdmin.set(groups.includes('naslos_admins'));
    }

    const parsedSetup = normalizeSetup(setup);
    setupState.set(parsedSetup);
    const defaultMode = parsedSetup?.defaultMode ?? 'advanced';
    if (pref && typeof pref === 'object') {
      interfaceMode.set(normalizeMode(pref.mode) ?? defaultMode);
      preferenceExplicit.set(Boolean(pref.explicit));
    } else {
      interfaceMode.set(defaultMode);
      preferenceExplicit.set(false);
    }
    shellLoaded.set(true);
  })();
  return inFlight;
}

/** Persist the caller's own mode preference server-side (keyed by uid). */
export async function setInterfaceMode(mode: InterfaceMode): Promise<void> {
  const data = await api<{ mode?: string; defaultMode?: string; explicit?: boolean }>(
    '/api/account/preferences',
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ mode })
    }
  );
  interfaceMode.set(normalizeMode(data?.mode) ?? mode);
  preferenceExplicit.set(Boolean(data?.explicit));
}

/** Mark setup complete (also the wizard's "Skip setup"). */
export async function completeSetup(): Promise<void> {
  const data = await api<any>('/api/setup/complete', { method: 'POST' });
  setSetupStateFromResponse(data);
}

/** Re-open the wizard from Settings. */
export async function rerunSetup(): Promise<void> {
  const data = await api<any>('/api/setup/rerun', { method: 'POST' });
  setSetupStateFromResponse(data);
}
