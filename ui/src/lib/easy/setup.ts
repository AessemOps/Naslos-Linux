// First-run setup wizard step model and storage consent helpers (FR-EASY-10..15).
//
// The wizard reads and writes its done/skipped state through the E1 endpoints
// (`GET /api/setup/state`, `PUT /api/setup/steps/{step}`), so a reload resumes
// at the first incomplete step. Storage consent is built here so the UI can
// never send a serial the operator did not explicitly tick.

import type {
  SetupApplyRequest,
  SetupDiskView,
  SetupPlanId,
  SetupPlanResponse
} from '$lib/setup';
import { START_FRESH_CONFIRMATION } from '$lib/setup';

export type SetupStepId =
  | 'welcome'
  | 'server'
  | 'storage'
  | 'folders'
  | 'people'
  | 'alerts'
  | 'remote'
  | 'backup'
  | 'apps'
  | 'finish';

export interface SetupStep {
  id: SetupStepId;
  label: string;
  summary: string;
}

export const SETUP_STEPS: readonly SetupStep[] = [
  {
    id: 'welcome',
    label: 'Welcome',
    summary: 'A quick health check of this node'
  },
  {
    id: 'server',
    label: 'Server basics',
    summary: 'Name this server and choose its display timezone'
  },
  {
    id: 'storage',
    label: 'Storage',
    summary: 'Set up pools or import existing storage'
  },
  {
    id: 'folders',
    label: 'Folders',
    summary: 'Create ready-made folders for the household'
  },
  {
    id: 'people',
    label: 'People',
    summary: 'Add household accounts'
  },
  {
    id: 'alerts',
    label: 'Alerts',
    summary: 'Email or push notifications when something needs attention'
  },
  {
    id: 'remote',
    label: 'Remote access',
    summary: 'Reach this NAS from outside your home (later)'
  },
  {
    id: 'backup',
    label: 'Backup',
    summary: 'Buddy or cloud backup for your data'
  },
  {
    id: 'apps',
    label: 'Apps',
    summary: 'Install a starter pack of household apps'
  },
  {
    id: 'finish',
    label: 'Finish',
    summary: 'Review and open the dashboard'
  }
];

export const PERSISTED_SETUP_STEPS: readonly SetupStepId[] = SETUP_STEPS.map((step) => step.id).filter(
  (id): id is SetupStepId => id !== 'finish'
);

/** Steps after Storage can be skipped; the earlier steps must be completed. */
const SKIPPABLE_STEPS: ReadonlySet<SetupStepId> = new Set([
  'folders',
  'people',
  'alerts',
  'remote',
  'backup',
  'apps'
]);

export function isSkippableStep(id: SetupStepId): boolean {
  return SKIPPABLE_STEPS.has(id);
}

export function stepStatus(
  statuses: Record<string, string> | null | undefined,
  id: SetupStepId
): 'done' | 'skipped' | 'pending' {
  const status = statuses?.[id];
  if (status === 'done' || status === 'skipped') return status;
  return 'pending';
}

/** The first step that is neither done nor skipped; `finish` once all are. */
export function firstIncompleteStep(
  statuses: Record<string, string> | null | undefined
): SetupStepId {
  for (const step of SETUP_STEPS) {
    if (step.id === 'finish') return 'finish';
    if (stepStatus(statuses, step.id) === 'pending') return step.id;
  }
  return 'finish';
}

export function previousStepId(id: SetupStepId): SetupStepId | null {
  const index = SETUP_STEPS.findIndex((step) => step.id === id);
  return index > 0 ? SETUP_STEPS[index - 1].id : null;
}

export function nextStepId(id: SetupStepId): SetupStepId | null {
  const index = SETUP_STEPS.findIndex((step) => step.id === id);
  return index >= 0 && index < SETUP_STEPS.length - 1 ? SETUP_STEPS[index + 1].id : null;
}

export function completedStepCount(statuses: Record<string, string> | null | undefined): number {
  return PERSISTED_SETUP_STEPS.filter(
    (id) => stepStatus(statuses, id) !== 'pending'
  ).length;
}

/**
 * The data-bearing disks in a selected plan, in plan order.
 *
 * Mirrors the API's `check_erase_consent` rule (FR-SETUP-03): a disk needs
 * explicit consent when it carries signatures, or when a start-fresh plan
 * includes a member of an existing pool (even without signatures).
 */
export function planDataDisks(
  plan: SetupPlanResponse,
  planId: SetupPlanId,
  startFresh: boolean
): SetupDiskView[] {
  const storagePlan = plan.plans?.[planId];
  if (!storagePlan) return [];
  const viewsByDevice = new Map<string, SetupDiskView>();
  for (const disk of Array.isArray(plan.disks) ? plan.disks : []) {
    if (disk && typeof disk.device === 'string') viewsByDevice.set(disk.device, disk);
  }
  const existingDevices = new Set<string>();
  for (const pool of Array.isArray(plan.existingPools) ? plan.existingPools : []) {
    for (const device of Array.isArray(pool.disks) ? pool.disks : []) {
      existingDevices.add(device);
    }
  }
  const seen = new Set<string>();
  const out: SetupDiskView[] = [];
  for (const pool of Array.isArray(storagePlan.pools) ? storagePlan.pools : []) {
    for (const disk of Array.isArray(pool.disks) ? pool.disks : []) {
      const view = viewsByDevice.get(disk.device);
      if (seen.has(disk.device)) continue;
      seen.add(disk.device);
      const signatures = Array.isArray(view?.signatures) ? view!.signatures : [];
      const inExistingPool = Boolean(view?.inPool) || existingDevices.has(disk.device);
      const hasData =
        Boolean(view?.hasData) || signatures.length > 0 || (startFresh && inExistingPool);
      if (!hasData) continue;
      out.push({
        device: disk.device,
        serial: disk.serial ?? view?.serial ?? '',
        model: view?.model ?? '',
        size: disk.size ?? view?.size ?? 0,
        kind: view?.kind ?? '',
        signatures,
        hasData: true,
        inPool: view?.inPool,
        importablePool: view?.importablePool,
        assigned: view?.assigned ?? true,
        group: view?.group,
        reason: view?.reason
      });
    }
  }
  return out;
}

/**
 * Build the exact create-apply body. `eraseConsent` contains ONLY the serials
 * of disks whose checkbox is ticked; an unticked disk is never sent.
 */
export function buildCreateApplyRequest(input: {
  planId: SetupPlanId;
  poolName: string;
  consentToken: string;
  startFresh: boolean;
  confirm: string;
  checkDrives: boolean;
  dataDisks: SetupDiskView[];
  checkedSerials: Record<string, boolean> | Set<string>;
}): SetupApplyRequest {
  const isChecked = (serial: string) =>
    input.checkedSerials instanceof Set
      ? input.checkedSerials.has(serial)
      : Boolean(input.checkedSerials[serial]);
  const eraseConsent = input.dataDisks
    .map((disk) => (disk.serial ?? '').trim())
    .filter((serial) => serial !== '' && isChecked(serial));
  const request: SetupApplyRequest = {
    action: 'create',
    plan: input.planId,
    poolName: input.poolName,
    consentToken: input.consentToken,
    startFresh: input.startFresh,
    checkDrives: input.checkDrives
  };
  if (eraseConsent.length > 0) request.eraseConsent = eraseConsent;
  if (input.startFresh) request.confirm = input.confirm;
  return request;
}

/** Whether every data disk is consented and the start-fresh phrase matches. */
export function createApplyBlockedReason(input: {
  planId: SetupPlanId | '';
  consentToken: string;
  startFresh: boolean;
  confirm: string;
  dataDisks: SetupDiskView[];
  checkedSerials: Record<string, boolean> | Set<string>;
  existingPoolsPresent: boolean;
  keepExistingPools: boolean;
}): string {
  if (!input.planId || !input.consentToken) return 'Choose a storage plan first.';
  if (input.existingPoolsPresent && !input.startFresh && !input.keepExistingPools) {
    return 'Tick the box to keep your existing pools before continuing.';
  }
  for (const disk of input.dataDisks) {
    const serial = (disk.serial ?? '').trim();
    if (!serial) {
      return `Disk ${disk.device} contains data but has no serial, so it cannot be erased with explicit consent.`;
    }
    const checked = input.checkedSerials instanceof Set
      ? input.checkedSerials.has(serial)
      : Boolean(input.checkedSerials[serial]);
    if (!checked) return 'Tick every disk you agree to erase.';
  }
  if (input.startFresh && input.confirm !== START_FRESH_CONFIRMATION) {
    return `Type "${START_FRESH_CONFIRMATION}" exactly to confirm.`;
  }
  return '';
}
