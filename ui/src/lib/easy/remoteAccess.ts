// Remote access (NetBird) state for the Easy Home card.
//
// The status comes from the N2 API; the `nas.<domain>` management hostname and
// no-managed-domain rescue path are N3. The card uses this seam so the loading,
// error and empty states do not depend on the API shape.

import { api } from '$lib/api';
import type { RemoteAccessStatus as ApiStatus } from '$lib/remoteAccessTypes';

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

export async function loadRemoteAccessStatus(): Promise<RemoteAccessStatus> {
  const status = await api<ApiStatus>('/api/remote-access/netbird');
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
