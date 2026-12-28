// Remote access (NetBird) seam for the UI.
//
// The status comes from the N2 API; the `nas.<domain>` management hostname and
// no-managed-domain rescue path are N3. The Easy Home card and the shared
// Remote access flow both use this seam so the API shape stays in one place.

import { api } from '$lib/api';
import type {
  NetbirdSetupRequest,
  RemoteAccessStatus as ApiStatus
} from '$lib/remoteAccessTypes';

export type RemoteAccessState = 'not-set-up' | 'connected' | 'disconnected';

export interface RemoteAccessRescue {
  /** Raw NetBird IP of this node. */
  ip: string;
  /** Dashboard URL by raw overlay IP (certificate warning accepted; Authelia gets an exact-host cookie/rule). */
  dashboardUrl: string;
  /** Talos API endpoint by raw overlay IP. */
  talosAddress: string;
}

export interface RemoteAccessStatus {
  state: RemoteAccessState;
  /** The managed dashboard URL, or the raw IP URL when no domain exists. */
  address?: string;
  /** Set when connected without a managed domain (D8 rescue path). */
  rescue?: RemoteAccessRescue;
}

/** Fetch the full admin-only NetBird status document. */
export async function fetchRemoteAccessStatus(): Promise<ApiStatus> {
  return api<ApiStatus>('/api/remote-access/netbird');
}

/** Enrol this node with a one-off setup key (the key is write-only). */
export async function connectRemoteAccess(request: NetbirdSetupRequest): Promise<ApiStatus> {
  return api<ApiStatus>('/api/remote-access/netbird', {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(request)
  });
}

/** Disconnect the local NetBird client and remove its DNS/routes. */
export async function disconnectRemoteAccess(): Promise<ApiStatus> {
  return api<ApiStatus>('/api/remote-access/netbird', { method: 'DELETE' });
}

/** The plain-language state used by the Easy Home card. */
export function remoteAccessView(status: ApiStatus): RemoteAccessStatus {
  if (!status.enabled) {
    return { state: 'not-set-up' };
  }
  if (!status.connected || !status.netbirdIp) {
    return { state: 'disconnected' };
  }
  const rawUrl = status.rescueDashboardUrl || `https://${status.netbirdIp}`;
  if (!status.managedDomain) {
    return {
      state: 'connected',
      address: rawUrl,
      rescue: {
        ip: status.netbirdIp,
        dashboardUrl: rawUrl,
        talosAddress: `${status.netbirdIp}:50000`
      }
    };
  }
  return {
    state: 'connected',
    address: status.dashboardUrl || `https://${status.managementHostname || status.netbirdIp}`
  };
}

export async function loadRemoteAccessStatus(): Promise<RemoteAccessStatus> {
  return remoteAccessView(await fetchRemoteAccessStatus());
}
