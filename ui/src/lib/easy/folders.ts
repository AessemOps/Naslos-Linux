// Easy-mode folders are datasets with an enabled, browseable SMB share rooted
// exactly at the dataset mountpoint (the same rule as the E4 `/api/folders`
// listing), derived UI-side from the existing datasets, shares and dataset
// registry APIs so Easy Apps does not depend on the unmerged folders endpoint.

export interface EasyFolder {
  /** ZFS dataset name (for example `tank/media`). */
  dataset: string;
  /** Cleaned dataset mountpoint. */
  mountpoint: string;
  /** Share name of the lexicographically first matching share. */
  share: string;
  /** Locked encrypted dataset (`keystatus: unavailable`) or locked share. */
  locked: boolean;
  /** Whether a registry record exists for this mountpoint. */
  registered: boolean;
  /** Registry record name, which is what `POST /api/apps` accepts in `datasets`. */
  registryName: string;
  /** Registry record is shared across apps. */
  shared: boolean;
  /** Apps the registry record is already attached to. */
  attachedTo: string[];
}

interface DatasetLike {
  name?: unknown;
  mountpoint?: unknown;
  keystatus?: unknown;
}

interface ShareLike {
  name?: unknown;
  path?: unknown;
  protocol?: unknown;
  enabled?: unknown;
  browseable?: unknown;
  locked?: unknown;
}

interface RegistryLike {
  name?: unknown;
  hostPath?: unknown;
  shared?: unknown;
  attachedTo?: unknown;
}

/** Clean a Unix path like `filepath.Clean`: collapse slashes and dots. */
export function cleanFolderPath(value: string): string {
  const trimmed = (value ?? '').trim();
  if (!trimmed) return '';
  const rooted = trimmed.startsWith('/');
  const parts: string[] = [];
  for (const part of trimmed.split('/')) {
    if (!part || part === '.') continue;
    if (part === '..') {
      parts.pop();
      continue;
    }
    parts.push(part);
  }
  const joined = parts.join('/');
  if (rooted) return `/${joined}`;
  return joined || '.';
}

function usableMountpoint(path: string): boolean {
  return path !== '' && path !== '.' && path !== '/';
}

/** Compare strings by Unicode code point (Rust `str::cmp`), not UTF-16 units or locale. */
function codePointCompare(a: string, b: string): number {
  const aPoints = Array.from(a);
  const bPoints = Array.from(b);
  const shared = Math.min(aPoints.length, bPoints.length);
  for (let index = 0; index < shared; index += 1) {
    const aPoint = aPoints[index].codePointAt(0) ?? 0;
    const bPoint = bPoints[index].codePointAt(0) ?? 0;
    if (aPoint !== bPoint) return aPoint < bPoint ? -1 : 1;
  }
  return aPoints.length < bPoints.length ? -1 : aPoints.length > bPoints.length ? 1 : 0;
}

/**
 * Datasets that have an enabled, browseable SMB share rooted exactly at their
 * mounted path, sorted by dataset name. A share rooted in a subfolder does not
 * classify its dataset as a folder. When several shares match one dataset the
 * lexicographically first share names the folder (matching FR-EASY-06).
 *
 * Each folder carries its dataset-registry record (matched by a normalised
 * `hostPath === mountpoint`) because `POST /api/apps` expects registry names,
 * not ZFS dataset names. Locked datasets/shares and unregistered folders are
 * still returned so the picker can show them disabled with a reason. Malformed
 * entries are ignored.
 */
export function foldersFromDatasetsAndShares(
  datasets: unknown,
  shares: unknown,
  registry: unknown
): EasyFolder[] {
  const datasetList: DatasetLike[] = Array.isArray(datasets) ? datasets : [];
  const shareList: ShareLike[] = Array.isArray(shares) ? shares : [];
  const registryList: RegistryLike[] = Array.isArray(registry) ? registry : [];

  const sharesByPath = new Map<string, ShareLike[]>();
  for (const share of shareList) {
    if (
      !share ||
      share.protocol !== 'smb' ||
      share.enabled !== true ||
      share.browseable !== true ||
      typeof share.path !== 'string'
    ) {
      continue;
    }
    const sharePath = cleanFolderPath(share.path);
    if (!usableMountpoint(sharePath)) continue;
    const list = sharesByPath.get(sharePath) ?? [];
    list.push(share);
    sharesByPath.set(sharePath, list);
  }
  for (const list of sharesByPath.values()) {
    list.sort((a, b) =>
      codePointCompare(
        String(typeof a.name === 'string' ? a.name : ''),
        String(typeof b.name === 'string' ? b.name : '')
      )
    );
  }

  const registryByPath = new Map<string, RegistryLike>();
  const sortedRegistry = registryList
    .filter(
      (record) =>
        record && typeof record.name === 'string' && record.name && typeof record.hostPath === 'string'
    )
    .slice()
    .sort((a, b) => codePointCompare(String(a.name), String(b.name)));
  for (const record of sortedRegistry) {
    const hostPath = cleanFolderPath(record.hostPath as string);
    if (!usableMountpoint(hostPath) || registryByPath.has(hostPath)) continue;
    registryByPath.set(hostPath, record);
  }

  const folders: EasyFolder[] = [];
  for (const dataset of datasetList) {
    if (
      !dataset ||
      typeof dataset.name !== 'string' ||
      !dataset.name ||
      typeof dataset.mountpoint !== 'string'
    ) {
      continue;
    }
    const mountpoint = cleanFolderPath(dataset.mountpoint);
    if (!usableMountpoint(mountpoint)) continue;
    const matches = sharesByPath.get(mountpoint);
    if (!matches || matches.length === 0) continue;
    const share = matches[0];
    const record = registryByPath.get(mountpoint);
    const locked =
      String(dataset.keystatus ?? '')
        .trim()
        .toLowerCase() === 'unavailable' || share.locked === true;
    folders.push({
      dataset: dataset.name,
      mountpoint,
      share: typeof share.name === 'string' ? share.name : '',
      locked,
      registered: !!record && typeof record.name === 'string' && record.name.length > 0,
      registryName: record ? String(record.name) : '',
      shared: record?.shared === true,
      attachedTo: Array.isArray(record?.attachedTo)
        ? record.attachedTo.filter((app): app is string => typeof app === 'string')
        : []
    });
  }

  return folders.sort((a, b) => codePointCompare(a.dataset, b.dataset));
}

/**
 * Why a folder cannot be selected in the Easy install picker; empty when it can.
 * Mirrors the Advanced wizard's `datasetBlocked` rule: a private registry
 * dataset can attach to one app only.
 */
export function folderBlockReason(folder: EasyFolder, appName: string): string {
  if (folder.locked) return 'Locked — unlock this dataset first';
  if (!folder.registered) {
    return 'Not registered for apps — register it in Advanced → Datasets';
  }
  if (
    !folder.shared &&
    folder.attachedTo.length > 0 &&
    !folder.attachedTo.includes(appName)
  ) {
    return `Attached to ${folder.attachedTo.join(', ')} — detach it or register it as shared`;
  }
  return '';
}
