// TypeScript contract for the guided storage setup endpoints (FR-SETUP).
// Package E2 adds the API types/helpers; the Easy-mode wizard UI is E3.

import { api } from './api';

export type SetupPlanId = 'most-space' | 'balanced' | 'most-protection';
export type SetupApplyAction = 'create' | 'import';

export interface SetupPlannedDisk {
  device: string;
  serial: string;
  size: number;
}

export interface SetupPlanWarning {
  code: string;
  message: string;
}

export interface SetupPlanPool {
  name: string;
  kind: string;
  topology: string;
  disks: SetupPlannedDisk[];
  usableBytes: number;
  toleratedFailures: number;
  warnings: SetupPlanWarning[];
}

export interface SetupStoragePlan {
  id: SetupPlanId;
  description: string;
  pools: SetupPlanPool[];
  usableBytes: number;
  warnings: SetupPlanWarning[];
  consentToken?: string;
}

export interface SetupDiskView {
  device: string;
  serial: string;
  model: string;
  size: number;
  kind: string;
  signatures: string[];
  hasData: boolean;
  inPool?: string;
  importablePool?: string;
  assigned: boolean;
  group?: string;
  reason?: string;
}

export interface SetupDiskGroup {
  id: string;
  kind: string;
  minSizeBytes: number;
  maxSizeBytes: number;
  disks: SetupPlannedDisk[];
}

export interface SetupUnassignedDisk {
  device: string;
  serial: string;
  size: number;
  hasData: boolean;
  reason: string;
}

export interface SetupPoolContents {
  datasets: string[];
  shares: string[];
  apps: string[];
  vms: string[];
}

export interface SetupImportablePool {
  name: string;
  state: string;
  topology: string;
  disks: string[];
  diskDetails: SetupPlannedDisk[];
  contents: SetupPoolContents;
  consentToken: string;
}

export interface SetupExistingPool {
  name: string;
  health: string;
  topology: string;
  disks: string[];
  contents: SetupPoolContents;
}

export interface SetupPlanRequest {
  poolName?: string;
  startFresh?: boolean;
}

export interface SetupPlanResponse {
  poolName: string;
  startFresh: boolean;
  generatedAt: string;
  disks: SetupDiskView[];
  groups: SetupDiskGroup[];
  plans: Partial<Record<SetupPlanId, SetupStoragePlan>>;
  unassigned: SetupUnassignedDisk[];
  warnings: SetupPlanWarning[];
  importablePools: SetupImportablePool[];
  existingPools: SetupExistingPool[];
  existingPoolsPresent: boolean;
  canCreate: boolean;
}

export interface SetupImportSelection {
  name: string;
  consentToken: string;
}

export interface SetupApplyRequest {
  action: SetupApplyAction;
  plan?: SetupPlanId;
  poolName?: string;
  consentToken?: string;
  /** Serials of data-bearing disks the operator explicitly consented to erase. */
  eraseConsent?: string[];
  startFresh?: boolean;
  /** Must be exactly 'start fresh' whenever startFresh is true (even with no existing pools). */
  confirm?: string;
  importPools?: SetupImportSelection[];
  checkDrives?: boolean;
}

export type SetupJobState = 'running' | 'succeeded' | 'failed';
export type SetupStepState =
  | 'pending'
  | 'running'
  | 'succeeded'
  | 'failed'
  | 'skipped';

export interface SetupJobStep {
  id: string;
  label: string;
  state: SetupStepState;
  message?: string;
  startedAt?: string;
  finishedAt?: string;
}

export interface SetupJob {
  id: string;
  action: SetupApplyAction;
  poolNames: string[];
  state: SetupJobState;
  startedAt: string;
  finishedAt?: string;
  error?: string;
  steps: SetupJobStep[];
  progress: { completed: number; total: number };
}

export interface SetupApplyResponse {
  jobId: string;
  job: SetupJob;
}

export interface SetupJobsResponse {
  jobs: SetupJob[];
}

/** The exact typed confirmation required by FR-SETUP-05 for start-fresh. */
export const START_FRESH_CONFIRMATION = 'start fresh';

export function getSetupPlan(
  request: SetupPlanRequest = {},
  signal?: AbortSignal
): Promise<SetupPlanResponse> {
  return api<SetupPlanResponse>('/api/setup/plan', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(request),
    signal,
  });
}

export function applySetupPlan(request: SetupApplyRequest): Promise<SetupApplyResponse> {
  return api<SetupApplyResponse>('/api/setup/apply', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(request),
  });
}

export function getSetupJob(id: string, signal?: AbortSignal): Promise<SetupJob> {
  return api<SetupJob>(`/api/setup/jobs/${encodeURIComponent(id)}`, { signal });
}

export function listSetupJobs(signal?: AbortSignal): Promise<SetupJobsResponse> {
  return api<SetupJobsResponse>('/api/setup/jobs', { signal });
}
