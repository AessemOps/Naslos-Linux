// Starter packs for the first-run setup wizard's Apps step (FR-EASY-15).
//
// The definitions are UI-side on purpose: the live catalog is authoritative.
// A starter pack is shown only when at least one of its charts exists in the
// live `GET /api/catalog` snapshot, and an app that is absent is never offered.

export interface StarterPackDefinition {
  id: string;
  title: string;
  description: string;
  apps: string[];
}

export interface StarterPackApp {
  name: string;
  displayName: string;
  description: string;
  category: string;
  version: string;
  icon: string;
  iconUrl: string;
}

export interface StarterPackView extends Omit<StarterPackDefinition, 'apps'> {
  apps: StarterPackApp[];
}

export const STARTER_PACKS: readonly StarterPackDefinition[] = [
  {
    id: 'media',
    title: 'Movie night',
    description: 'Stream films and shows, and let the household request what to watch next.',
    apps: ['jellyfin', 'radarr', 'sonarr', 'prowlarr', 'qbittorrent', 'bazarr', 'seerr']
  },
  {
    id: 'photos-docs',
    title: 'Photos & documents',
    description: 'Keep family photos, scanned paperwork and work files in one safe place.',
    apps: ['immich', 'paperless-ngx', 'nextcloud', 'syncthing']
  },
  {
    id: 'home',
    title: 'Home & reading',
    description: 'A smarter home, audiobooks, e-books and a private search page.',
    apps: ['home-assistant', 'homeassistant', 'audiobookshelf', 'calibre-web', 'searxng']
  },
  {
    id: 'passwords',
    title: 'Passwords & privacy',
    description: 'A household password vault that stays on your own hardware.',
    apps: ['vaultwarden']
  }
];

interface CatalogLike {
  name?: unknown;
  displayName?: unknown;
  description?: unknown;
  category?: unknown;
  version?: unknown;
  icon?: unknown;
  iconUrl?: unknown;
}

export function filterStarterPacks(
  catalog: unknown,
  packs: readonly StarterPackDefinition[] = STARTER_PACKS
): StarterPackView[] {
  const entries = new Map<string, CatalogLike>();
  if (Array.isArray(catalog)) {
    for (const raw of catalog) {
      if (!raw || typeof raw !== 'object') continue;
      const entry = raw as CatalogLike;
      if (typeof entry.name !== 'string' || !entry.name) continue;
      entries.set(entry.name, entry);
    }
  }

  const views: StarterPackView[] = [];
  for (const pack of packs) {
    const seen = new Set<string>();
    const apps: StarterPackApp[] = [];
    for (const slug of pack.apps) {
      const entry = entries.get(slug);
      if (!entry || seen.has(slug)) continue;
      seen.add(slug);
      apps.push({
        name: slug,
        displayName: typeof entry.displayName === 'string' && entry.displayName ? entry.displayName : slug,
        description: typeof entry.description === 'string' ? entry.description : '',
        category: typeof entry.category === 'string' ? entry.category : '',
        version: typeof entry.version === 'string' ? entry.version : '',
        icon: typeof entry.icon === 'string' ? entry.icon : '',
        iconUrl: typeof entry.iconUrl === 'string' ? entry.iconUrl : ''
      });
    }
    if (apps.length > 0) {
      views.push({
        id: pack.id,
        title: pack.title,
        description: pack.description,
        apps
      });
    }
  }
  return views;
}
