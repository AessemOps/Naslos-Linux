// Easy-mode folders are datasets that have an SMB share (the same rule as the
// E4 `/api/folders` listing), derived UI-side from the existing datasets and
// shares APIs so Easy Apps does not depend on the unmerged folders endpoint.

export interface EasyFolder {
  name: string;
  mountpoint: string;
  share: string;
}

interface DatasetLike {
  name?: unknown;
  mountpoint?: unknown;
}

interface ShareLike {
  name?: unknown;
  path?: unknown;
  protocol?: unknown;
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

/**
 * Datasets that have an SMB share, sorted by dataset name.
 *
 * A share belongs to the deepest dataset whose mountpoint contains its path
 * (usually an exact match; a share on a subfolder still marks its dataset as a
 * folder). Non-SMB shares do not count. Either argument may be the raw JSON
 * from `/api/datasets` / `/api/shares`; malformed entries are ignored.
 */
export function foldersFromDatasetsAndShares(datasets: unknown, shares: unknown): EasyFolder[] {
  const datasetList: DatasetLike[] = Array.isArray(datasets) ? datasets : [];
  const shareList: ShareLike[] = Array.isArray(shares) ? shares : [];
  const folders = new Map<string, EasyFolder>();

  for (const share of shareList) {
    if (!share || share.protocol !== 'smb' || typeof share.path !== 'string') continue;
    const sharePath = cleanFolderPath(share.path);
    if (!sharePath) continue;

    let best: DatasetLike | null = null;
    let bestLength = -1;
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
      if (!mountpoint || mountpoint === '/') continue;
      if (
        (sharePath === mountpoint || sharePath.startsWith(`${mountpoint}/`)) &&
        mountpoint.length > bestLength
      ) {
        best = dataset;
        bestLength = mountpoint.length;
      }
    }

    if (best && typeof best.name === 'string' && !folders.has(best.name)) {
      folders.set(best.name, {
        name: best.name,
        mountpoint: cleanFolderPath(String(best.mountpoint ?? '')),
        share:
          typeof share.name === 'string' && share.name
            ? share.name
            : typeof share.path === 'string'
              ? share.path
              : ''
      });
    }
  }

  return [...folders.values()].sort((a, b) => a.name.localeCompare(b.name));
}
