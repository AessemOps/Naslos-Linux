/** NetBird remote-access status from `GET|PUT|DELETE /api/remote-access/netbird` (FR-NB, packages N2/N3). */
export type NetbirdServiceState = 'running' | 'stopped' | 'absent';

/** Persisted ownership state for the managed `nas.<domain>` A record. */
export interface ManagementDnsState {
  fqdn?: string;
  target?: string;
  provider?: string;
  zone?: string;
  recordId?: string;
  owned?: boolean;
  status?: string;
  error?: string;
  updatedAt?: string | null;
  baseDomain?: string;
  credentialsSecret?: string;
  providerConfig?: Record<string, string>;
  refreshPending?: boolean;
}

export interface RemoteAccessStatus {
  enabled: boolean;
  managementUrl: string;
  serviceState: NetbirdServiceState;
  netbirdIp: string | null;
  connected: boolean;
  lastApply: string | null;
  lastPoll: string | null;
  setupKeyPending: boolean;
  /** True when a terminal cleanup failure awaits DELETE to clear it (FR-NB-17). */
  cleanupFailed: boolean;
  managedDomain: string | null;
  managementHostname: string | null;
  dashboardUrl: string | null;
  rescueDashboardUrl: string | null;
  managementDns: ManagementDnsState | null;
  managementRouteError: string | null;
  managementCertSanError: string | null;
  managementAutheliaError: string | null;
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
