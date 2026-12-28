export type ExposureLevel = 'local' | 'private' | 'public';

export interface AppExposure {
  subdomain: string;
  tls: boolean;
  auth: boolean;
  level?: ExposureLevel;
  localOnly: boolean;
  internet: boolean;
  service?: string;
  port?: number;
  scheme?: string;
}

/** The installed-app view returned by `GET /api/apps`. */
/** The CNAME the platform maintains for an exposed app (FR-DNS-09). */
export interface AppDnsState {
  fqdn: string;
  target: string;
  provider: string;
  zone: string;
  recordId: string;
  owned: boolean;
  status: 'ok' | 'error' | string;
  error?: string;
  updatedAt?: string;
  baseDomain?: string;
}

/** One custom environment variable from `GET /api/apps/{name}`. */
export interface AppEnvVar {
  name: string;
  value: string | null;
  secret: boolean;
}

export interface AppView {
  name: string;
  namespace: string;
  chart: string;
  status: string;
  url: string;
  orphaned: boolean;
  description?: string;
  chartVersion?: string;
  chartPath?: string;
  source?: string;
  channel?: string;
  datasets?: string[];
  /** Stored Helm values, with catalog secrets masked as `null`. */
  values?: Record<string, unknown>;
  redactedKeys?: string[];
  lastError?: string;
  createdAt?: string | null;
  updatedAt?: string | null;
  exposure: AppExposure;
  displayName: string;
  icon: string;
  iconUrl: string;
  installedVersion: string;
  latestVersion: string;
  latestSource: string;
  latestChannel: string;
  updateAvailable: boolean;
  /** The registry serves a newer digest for the app's image tag. */
  imageUpdateAvailable?: boolean;
  imageCurrent?: string;
  imageLatest?: string;
  env?: AppEnvVar[];
  dns?: AppDnsState;
  /** The app's attached dataset is on a locked encrypted dataset, so its route
   * is withheld (FR-ENC-09). Also set when the lock state could not be read. */
  locked?: boolean;
  /** Why the app is locked when no dataset can be named, e.g. `lockStateUnknown`
   * after an agent read failure (FR-ENC-09). */
  lockedReason?: string;
  /** The locked encrypted datasets backing this app's attachments. */
  lockedDatasets?: string[];
}

/** Per-app namespace quota from `GET /api/apps/{name}/quota`. */
export interface AppResourceQuota {
  available: boolean;
  namespace?: string;
  hard?: {
    'requests.cpu'?: string;
    'requests.memory'?: string;
    'limits.cpu'?: string;
    'limits.memory'?: string;
  };
}

/** Slot accounting from `GET /api/apps/namespaces`. */
export interface NamespacePool {
  provisioned: number;
  limit: number;
  used: number;
  available: number;
}

export interface AppNamespaces {
  baseline: NamespacePool;
  privileged: NamespacePool;
}

/** Pods the drawer's live log stream can attach to (`GET /api/apps/{name}/pods`). */
export interface AppPodContainer {
  name: string;
  ready: boolean;
  restartCount: number;
}

export interface AppPod {
  name: string;
  phase: string;
  startedAt?: string | null;
  containers: AppPodContainer[];
}

export interface AppPods {
  namespace: string;
  pods: AppPod[];
}

/** One row of `GET /api/apps/usage`. */
export interface AppUsage {
  name: string;
  namespace: string;
  pods: number;
  cpuMillicores: number | null;
  memoryBytes: number | null;
  networkRxBytesPerSec: number | null;
  networkTxBytesPerSec: number | null;
}

export interface UsageReport {
  available: boolean;
  sampledAt: string;
  error: string;
  apps: AppUsage[];
}

/** Client-side 5-minute sparkline history for one app. */
export interface AppUsageHistory {
  cpu: number[];
  memory: number[];
  rx: number[];
  tx: number[];
}
