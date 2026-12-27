/** NetBird remote-access status from `GET|PUT|DELETE /api/remote-access/netbird` (FR-NB, package N2). */
export type NetbirdServiceState = 'running' | 'stopped' | 'absent';

export interface RemoteAccessStatus {
  enabled: boolean;
  managementUrl: string;
  serviceState: NetbirdServiceState;
  netbirdIp: string | null;
  connected: boolean;
  lastApply: string | null;
  lastPoll: string | null;
  setupKeyPending: boolean;
}

/** Body of `PUT /api/remote-access/netbird`; the key is write-only and never returned. */
export interface NetbirdSetupRequest {
  setupKey: string;
  managementUrl?: string;
  allowPrivateManagementUrl?: boolean;
}

/** The netbird section of `GET /api/system/settings`. */
export interface RemoteAccessSettings {
  enabled: boolean;
  managementUrl: string;
  lastApply: string | null;
}

/** Remote-access alert event ids added in N2. */
export type RemoteAccessAlertEvent =
  | 'remote_access_lost'
  | 'remote_access_restored'
  | 'remote_access_cleanup_failed';
