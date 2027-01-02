import { get, writable } from 'svelte/store';
import { api } from '$lib/api';

export type InterfaceMode = 'easy' | 'advanced';
export type UserRole = 'admin' | 'operator' | 'read-only' | 'baseline';

export interface SetupState {
  completed: boolean;
  completedAt: string | null;
  steps: Record<string, string>;
  defaultMode: InterfaceMode;
}

/** Whether the shell's identity/setup/preference read has completed. */
export const shellLoaded = writable(false);
/** Whether `/api/auth/me` has been read successfully; an unreadable identity
 * is neither admin nor non-admin and must not trigger the non-admin gate. */
export const identityLoaded = writable(false);
export const isAdmin = writable(false);
export const userRole = writable<UserRole>('baseline');
export const hasPrivilegedView = writable(false);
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

function applyIdentity(me: any): boolean {
  if (!me || typeof me !== 'object') return false;
  username.set(typeof me.username === 'string' ? me.username : '');
  const rawGroups = Array.isArray(me.groups) ? me.groups.join(',') : String(me.groups ?? '');
  const groups = rawGroups.split(',').map((group: string) => group.trim().toLowerCase());
  const admin = groups.includes('naslos_admins');
  const operator = groups.includes('naslos_operators');
  const readOnly = groups.includes('naslos_readonly');
  const role: UserRole = admin ? 'admin' : operator ? 'operator' : readOnly ? 'read-only' : 'baseline';
  isAdmin.set(admin);
  userRole.set(role);
  hasPrivilegedView.set(admin || operator || readOnly);
  identityLoaded.set(true);
  return true;
}

function applySetup(value: any): SetupState | null {
  const setup = normalizeSetup(value);
  if (!setup) return null;
  setupState.set(setup);
  if (!get(preferenceExplicit)) {
    interfaceMode.set(setup.defaultMode);
  }
  return setup;
}

export function setSetupStateFromResponse(value: any): void {
  applySetup(value);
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

    applyIdentity(me);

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

/**
 * Re-fetch just the setup state (and the identity when it has not been read
 * yet). Called on focus/visibility and while setup is incomplete so an admin
 * redirect and the non-admin progress page both recover without a reload.
 */
export async function refreshShellGate(): Promise<void> {
  const [setup, me] = await Promise.all([
    fetchJson('/api/setup/state'),
    get(identityLoaded) ? Promise.resolve(null) : fetchJson('/api/auth/me')
  ]);
  if (me) applyIdentity(me);
  const parsed = normalizeSetup(setup);
  if (parsed) {
    setupState.set(parsed);
    if (!get(preferenceExplicit)) {
      interfaceMode.set(parsed.defaultMode);
    }
  }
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
