import { test, expect, type Page } from '@playwright/test';
import AxeBuilder from '@axe-core/playwright';

// File browser UI (FR-FILE-15) and role-filtered navigation. Every /api/ path
// is answered here so the spec is deterministic and never touches a live node.

test.use({ storageState: { cookies: [], origins: [] } });

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'files mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

interface Entry {
  name: string;
  path: string;
  kind: 'file' | 'dir' | 'symlink' | 'other';
  size: number;
  mtime: string;
  mime?: string;
}

interface TrashItem {
  id: string;
  dataset: string;
  name: string;
  originalPath: string;
  kind: 'file' | 'dir' | 'symlink' | 'other';
  size: number;
  deletedAt: string;
}

interface ShareLinkFixture {
  id: string;
  name: string;
  dataset: string;
  path: string;
  kind: 'file' | 'folder';
  createdAt: string;
  expiresAt: string;
  downloads: number;
  maxDownloads?: number;
  hasPassword?: boolean;
  owner?: string;
  url?: string;
}

interface UploadSession {
  id: string;
  dataset: string;
  path: string;
  name: string;
  size: number;
  uploaded: number;
  cancelled: boolean;
  committed: boolean;
}

const ROOTS = [
  {
    dataset: 'ds-docs',
    name: 'Documents',
    datasetName: 'tank/Documents',
    writable: true,
    scope: 'local',
    indexingEnabled: true
  },
  {
    dataset: 'ds-media',
    name: 'Media',
    datasetName: 'tank/Media',
    writable: true,
    scope: 'cloud',
    indexingEnabled: true
  }
];

const FIXED_TIME = '2026-12-20T10:00:00Z';

function initialEntries(): Record<string, Entry[]> {
  return {
    'ds-docs:': [
      { name: 'Projects', path: 'Projects', kind: 'dir', size: 0, mtime: FIXED_TIME },
      { name: 'notes.txt', path: 'notes.txt', kind: 'file', size: 12, mtime: FIXED_TIME, mime: 'text/plain' },
      { name: 'photo.png', path: 'photo.png', kind: 'file', size: 1024, mtime: FIXED_TIME, mime: 'image/png' },
      {
        name: 'vector.svg',
        path: 'vector.svg',
        kind: 'file',
        size: 50,
        mtime: FIXED_TIME,
        mime: 'image/svg+xml'
      }
    ],
    'ds-docs:Projects': [
      {
        name: 'plan.md',
        path: 'Projects/plan.md',
        kind: 'file',
        size: 30,
        mtime: FIXED_TIME,
        mime: 'text/plain'
      }
    ],
    'ds-media:': [
      { name: 'movie.mp4', path: 'movie.mp4', kind: 'file', size: 2048, mtime: FIXED_TIME, mime: 'video/mp4' }
    ]
  };
}

interface HoldChunk {
  name: string;
  offset: number;
  gate: Promise<void>;
}

interface MockOptions {
  mode?: 'easy' | 'advanced';
  groups?: string;
  username?: string;
  empty?: boolean;
  pageSize?: number;
  lockedDataset?: string;
  rootsFailures?: number;
  holdRoots?: Promise<void>;
  chunkSize?: number;
  holdChunk?: HoldChunk;
  returnMoveJob?: boolean;
  settingsFailures?: number;
  settingsInvalid?: number;
  previewFailures?: number;
  initialTrash?: TrashItem[];
  initialLinks?: ShareLinkFixture[];
  initialShareSettings?: {
    enabled: boolean;
    publicReach: boolean;
    maxExpiryDays: number;
    publicUrl?: string | null;
    publicDomain?: string | null;
  };
}

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function parentOf(path: string): string {
  const idx = path.lastIndexOf('/');
  return idx === -1 ? '' : path.slice(0, idx);
}

function nameOf(path: string): string {
  const idx = path.lastIndexOf('/');
  return idx === -1 ? path : path.slice(idx + 1);
}

function join(dir: string, name: string): string {
  return dir ? `${dir}/${name}` : name;
}

async function mockFiles(page: Page, options: MockOptions = {}) {
  const mode = options.mode ?? 'easy';
  const groups = options.groups ?? 'naslos_admins';
  const username = options.username ?? (groups.includes('naslos_admins') ? 'admin' : 'member');
  let entries = initialEntries();
  let rootsFailures = options.rootsFailures ?? 0;
  let settingsFailures = options.settingsFailures ?? 0;
  let settingsInvalid = options.settingsInvalid ?? 0;
  let previewFailures = options.previewFailures ?? 0;
  let trash: TrashItem[] = structuredClone(options.initialTrash ?? []);
  let links: ShareLinkFixture[] = structuredClone(options.initialLinks ?? []);
  let shareSettings = {
    enabled: true,
    publicReach: false,
    maxExpiryDays: 90,
    publicUrl: null as string | null,
    publicDomain: null as string | null,
    publicDns: null as unknown,
    publicDnsError: null as string | null,
    ...structuredClone(options.initialShareSettings ?? {})
  };
  const shareSettingsPuts: any[] = [];
  const sessions = new Map<string, UploadSession>();
  const jobs = new Map<string, { id: string; kind: string; state: string }>();
  const requests: Array<{ method: string; path: string }> = [];
  const listQueries: string[] = [];
  const chunkOffsets: number[] = [];
  const chunkWrites: Array<{ id: string; offset: number; size: number }> = [];
  const cancelRequests: string[] = [];
  const commitRequests: string[] = [];
  const previewRequests: string[] = [];
  const mkdirBodies: any[] = [];
  const renameBodies: any[] = [];
  const moveBodies: any[] = [];
  const copyBodies: any[] = [];
  const deleteBodies: any[] = [];
  const createLinkBodies: any[] = [];
  const revokedLinks: string[] = [];
  let sessionCounter = 0;
  let trashCounter = 0;
  let linkCounter = 0;
  let held = false;

  const json = (route: any, body: unknown, status = 200) =>
    route.fulfill({ status, json: body });

  const removeEntry = (dataset: string, path: string): Entry | null => {
    const key = `${dataset}:${parentOf(path)}`;
    const list = entries[key] ?? [];
    const found = list.find((entry) => entry.path === path) ?? null;
    if (found) entries[key] = list.filter((entry) => entry.path !== path);
    return found;
  };

  const addEntry = (dataset: string, dir: string, entry: Entry) => {
    const key = `${dataset}:${dir}`;
    entries[key] = [...(entries[key] ?? []), entry];
  };

  await page.route('**/api/**', async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const pathName = url.pathname;
    const method = request.method();
    requests.push({ method, path: pathName });

    if (pathName === '/api/auth/me') {
      return json(route, {
        username,
        groups,
        email: '',
        displayName: username === 'admin' ? 'Admin' : 'Household Member'
      });
    }
    if (pathName === '/api/setup/state') {
      return json(route, {
        completed: true,
        completedAt: '2026-12-18T10:00:00Z',
        steps: {},
        defaultMode: mode
      });
    }
    if (pathName === '/api/account/preferences') {
      return json(route, { mode, defaultMode: mode, explicit: true });
    }
    if (pathName === '/api/apps/updates') return json(route, { count: 0, apps: [] });
    if (pathName === '/api/system/updates') {
      return json(route, { enabled: false, available: null, stepping: { allowed: false } });
    }
    if (pathName === '/api/dashboard') {
      return json(route, {
        cpu: { usage: 0, cores: 1 },
        system: { hostname: 'test-node', uptime: 1 },
        updatedAt: new Date().toISOString()
      });
    }

    if (pathName === '/api/files/roots') {
      if (options.holdRoots) await options.holdRoots;
      if (rootsFailures > 0) {
        rootsFailures -= 1;
        return json(route, { error: 'files unavailable' }, 503);
      }
      return json(
        route,
        ROOTS.map((root) => (root.dataset === options.lockedDataset ? { ...root, locked: true } : root))
      );
    }

    if (pathName === '/api/files/list') {
      const dataset = url.searchParams.get('dataset') ?? '';
      const dir = url.searchParams.get('path') ?? '';
      const key = `${dataset}:${dir}`;
      const list = options.empty && key === 'ds-docs:' ? [] : entries[key] ?? [];
      const offset = Number(url.searchParams.get('offset') ?? '0') || 0;
      const requested = Number(url.searchParams.get('limit') ?? '100') || 100;
      const limit = options.pageSize ?? requested;
      listQueries.push(url.search);
      return json(route, {
        entries: list.slice(offset, offset + limit),
        total: list.length,
        offset,
        limit
      });
    }

    if (pathName === '/api/files/preview') {
      const dataset = url.searchParams.get('dataset') ?? '';
      const filePath = url.searchParams.get('path') ?? '';
      previewRequests.push(`${dataset}:${filePath}`);
      if (filePath === 'notes.txt' && previewFailures > 0) {
        previewFailures -= 1;
        return json(route, { error: 'preview unavailable' }, 503);
      }
      if (filePath === 'notes.txt') {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: 'hello world!' });
      }
      if (filePath === 'plan.md') {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: '# Plan' });
      }
      return json(route, { error: 'not found' }, 404);
    }

    if (pathName === '/api/files/mkdir' && method === 'POST') {
      const body = request.postDataJSON() as { dataset: string; path: string; name: string };
      mkdirBodies.push(body);
      addEntry(body.dataset, body.path, {
        name: body.name,
        path: join(body.path, body.name),
        kind: 'dir',
        size: 0,
        mtime: FIXED_TIME
      });
      return json(route, { ok: true });
    }

    if (pathName === '/api/files/rename' && method === 'POST') {
      const body = request.postDataJSON() as { dataset: string; path: string; name: string };
      renameBodies.push(body);
      const parent = parentOf(body.path);
      const list = entries[`${body.dataset}:${parent}`] ?? [];
      for (const entry of list) {
        if (entry.path !== body.path) continue;
        entry.name = body.name;
        entry.path = join(parent, body.name);
      }
      return json(route, { ok: true });
    }

    if ((pathName === '/api/files/move' || pathName === '/api/files/copy') && method === 'POST') {
      const body = request.postDataJSON() as {
        dataset: string;
        path: string;
        to: { dataset: string; path: string };
      };
      if (pathName.endsWith('/move')) moveBodies.push(body);
      else copyBodies.push(body);
      const sourceList = entries[`${body.dataset}:${parentOf(body.path)}`] ?? [];
      const found =
        sourceList.find((entry) => entry.path === body.path) ?? null;
      if (pathName.endsWith('/move')) removeEntry(body.dataset, body.path);
      if (found) {
        addEntry(body.to.dataset, parentOf(body.to.path), {
          ...found,
          name: nameOf(body.to.path),
          path: body.to.path
        });
      }
      if (pathName.endsWith('/move') && options.returnMoveJob) {
        jobs.set('job-1', { id: 'job-1', kind: 'move', state: 'succeeded' });
        return json(route, { jobId: 'job-1' });
      }
      return json(route, { ok: true });
    }

    if (pathName === '/api/files/delete' && method === 'POST') {
      const body = request.postDataJSON() as { dataset: string; path: string };
      deleteBodies.push(body);
      const found = removeEntry(body.dataset, body.path);
      if (found) {
        trashCounter += 1;
        trash.push({
          id: `trash-new-${trashCounter}`,
          dataset: body.dataset,
          name: found.name,
          originalPath: found.path,
          kind: found.kind,
          size: found.size,
          deletedAt: FIXED_TIME
        });
      }
      return json(route, { ok: true });
    }

    if (pathName === '/api/files/trash' && method === 'GET') {
      return json(route, trash);
    }

    if (pathName === '/api/files/trash/restore' && method === 'POST') {
      const body = request.postDataJSON() as { dataset: string; id: string };
      const item = trash.find((entry) => entry.id === body.id);
      if (item) {
        trash = trash.filter((entry) => entry.id !== body.id);
        addEntry(item.dataset, parentOf(item.originalPath), {
          name: item.name,
          path: item.originalPath,
          kind: item.kind,
          size: item.size,
          mtime: FIXED_TIME
        });
      }
      return json(route, { ok: true });
    }

    if (pathName === '/api/files/trash/empty' && method === 'POST') {
      trash = [];
      return json(route, { ok: true });
    }

    if (pathName === '/api/files/upload/begin' && method === 'POST') {
      const body = request.postDataJSON() as {
        dataset: string;
        path: string;
        name: string;
        size: number;
        sessionId?: string;
      };
      let session = body.sessionId ? sessions.get(body.sessionId) : undefined;
      if (!session) {
        sessionCounter += 1;
        session = {
          id: `sess-${sessionCounter}`,
          dataset: body.dataset,
          path: body.path,
          name: body.name,
          size: body.size,
          uploaded: 0,
          cancelled: false,
          committed: false
        };
        sessions.set(session.id, session);
      }
      return json(route, {
        sessionId: session.id,
        offset: session.uploaded,
        chunkSize: options.chunkSize ?? 4,
        size: session.size
      });
    }

    const chunkMatch = /^\/api\/files\/upload\/([^/]+)\/chunk$/.exec(pathName);
    if (chunkMatch && method === 'PUT') {
      const session = sessions.get(decodeURIComponent(chunkMatch[1]));
      const offset = Number(url.searchParams.get('offset') ?? '0');
      const body = request.postDataBuffer() ?? Buffer.alloc(0);
      chunkOffsets.push(offset);
      chunkWrites.push({ id: chunkMatch[1], offset, size: body.length });
      if (session && options.holdChunk && !held) {
        if (session.name === options.holdChunk.name && offset === options.holdChunk.offset) {
          held = true;
          await options.holdChunk.gate;
        }
      }
      if (session) session.uploaded = Math.max(session.uploaded, offset + body.length);
      return route.fulfill({ status: 204 });
    }

    const commitMatch = /^\/api\/files\/upload\/([^/]+)\/commit$/.exec(pathName);
    if (commitMatch && method === 'POST') {
      const id = decodeURIComponent(commitMatch[1]);
      commitRequests.push(id);
      const session = sessions.get(id);
      if (session) {
        session.committed = true;
        addEntry(session.dataset, session.path, {
          name: session.name,
          path: join(session.path, session.name),
          kind: 'file',
          size: session.size,
          mtime: FIXED_TIME,
          mime: 'text/plain'
        });
      }
      return json(route, { ok: true });
    }

    const cancelMatch = /^\/api\/files\/upload\/([^/]+)$/.exec(pathName);
    if (cancelMatch && method === 'DELETE') {
      const id = decodeURIComponent(cancelMatch[1]);
      cancelRequests.push(id);
      const session = sessions.get(id);
      if (session) session.cancelled = true;
      return route.fulfill({ status: 204 });
    }

    if (pathName.startsWith('/api/files/jobs/') && method === 'GET') {
      const id = decodeURIComponent(pathName.slice('/api/files/jobs/'.length));
      return json(route, jobs.get(id) ?? { id, kind: 'move', state: 'failed', error: 'unknown job' });
    }

    if (pathName === '/api/system/settings' && method === 'GET') {
      if (settingsFailures > 0) {
        settingsFailures -= 1;
        return json(route, { error: 'settings unavailable' }, 503);
      }
      if (settingsInvalid > 0) {
        settingsInvalid -= 1;
        return json(route, {});
      }
      return json(route, { shareLinks: shareSettings });
    }

    if (pathName === '/api/system/settings' && method === 'PUT') {
      const body = request.postDataJSON() as { shareLinks?: any };
      shareSettingsPuts.push(body);
      const next = body.shareLinks ?? {};
      shareSettings = {
        ...shareSettings,
        ...next,
        publicUrl:
          next.publicReach && shareSettings.publicUrl
            ? shareSettings.publicUrl
            : next.publicReach
              ? 'https://share.example.test/s/'
              : null
      };
      return json(route, { shareLinks: shareSettings });
    }

    if (pathName === '/api/share-links' && method === 'GET') {
      return json(route, links.map(({ url, ...rest }) => rest));
    }

    if (pathName === '/api/share-links' && method === 'POST') {
      const body = request.postDataJSON() as {
        dataset: string;
        path: string;
        expiresInDays?: number;
        password?: string;
        maxDownloads?: number;
      };
      createLinkBodies.push(body);
      linkCounter += 1;
      const id = `link-new-${linkCounter}`;
      const days = body.expiresInDays ?? 7;
      const link: ShareLinkFixture = {
        id,
        name: nameOf(body.path) || 'dataset root',
        dataset: body.dataset,
        path: body.path,
        kind: body.path.includes('.') ? 'file' : 'folder',
        createdAt: FIXED_TIME,
        expiresAt: new Date(Date.UTC(2026, 11, 20 + days)).toISOString(),
        downloads: 0,
        maxDownloads: body.maxDownloads,
        hasPassword: Boolean(body.password),
        owner: username
      };
      links.push(link);
      return json(route, { link, url: `https://nas.example.test/s/token-${id}` });
    }

    const linkMatch = /^\/api\/share-links\/([^/]+)$/.exec(pathName);
    if (linkMatch && method === 'DELETE') {
      const id = decodeURIComponent(linkMatch[1]);
      revokedLinks.push(id);
      links = links.filter((link) => link.id !== id);
      return json(route, { ok: true });
    }

    return json(route, {});
  });

  return {
    requests,
    listQueries,
    chunkOffsets,
    chunkWrites,
    cancelRequests,
    commitRequests,
    previewRequests,
    mkdirBodies,
    renameBodies,
    moveBodies,
    copyBodies,
    deleteBodies,
    createLinkBodies,
    revokedLinks,
    shareSettingsPuts,
    get shareSettings() {
      return shareSettings;
    },
    get rootsFailures() {
      return rootsFailures;
    }
  };
}

async function expectAxeClean(page: Page, label: string) {
  const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
  const summary = results.violations
    .map(
      (v) =>
        `${v.id} (${v.nodes.length}): ${v.nodes
          .slice(0, 3)
          .map((n) => n.target.join(' '))
          .join(' | ')}`
    )
    .join('\n');
  expect(summary, `axe violations in ${label}`).toBe('');
}

function fileButton(page: Page, name: string) {
  return page.getByTestId('files-dropzone').getByRole('button', { name, exact: true });
}

function preferTheme(page: Page, theme: 'dark' | 'light') {
  return page.addInitScript((value) => {
    try {
      localStorage.setItem('naslos:theme', value);
    } catch {
      // Storage unavailable: the pre-paint default applies.
    }
  }, theme);
}

test('files page shows loading, error with retry, and empty states', async ({ page }) => {
  const held = deferred();
  const mock = await mockFiles(page, { holdRoots: held.promise });
  await page.goto('/files');
  await expect(page.getByTestId('page-loading')).toBeVisible();
  held.resolve();
  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  expect(mock.requests.some((r) => r.path === '/api/files/roots')).toBe(true);

  await page.unrouteAll();
  const failing = await mockFiles(page, { rootsFailures: 1 });
  await page.goto('/files');
  await expect(page.getByRole('alert')).toContainText('files unavailable');
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  expect(failing.rootsFailures).toBe(0);

  await page.unrouteAll();
  await mockFiles(page, { empty: true });
  await page.goto('/files');
  await expect(page.getByRole('heading', { name: 'This folder is empty' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Upload files' })).toBeVisible();
  await expect(
    page.getByTestId('files-dropzone').getByRole('button', { name: 'New folder' })
  ).toBeVisible();
});

test('browse folders, switch views, keyboard navigation, preview and multi-select', async ({ page }) => {
  await mockFiles(page);
  await page.goto('/files');

  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  await expect(fileButton(page, 'Projects')).toBeVisible();

  await fileButton(page, 'Projects').click();
  await expect(fileButton(page, 'plan.md')).toBeVisible();
  const pathNav = page.getByRole('navigation', { name: 'Folder path' });
  await expect(pathNav.getByRole('button', { name: 'Documents' })).toBeVisible();
  await expect(pathNav.getByText('Projects', { exact: true })).toBeVisible();
  await pathNav.getByRole('button', { name: 'Documents' }).click();
  await expect(fileButton(page, 'notes.txt')).toBeVisible();

  await page.getByRole('button', { name: 'Grid view' }).click();
  await expect(page.getByRole('list', { name: 'Files' }).getByRole('listitem')).toHaveCount(4);
  await page.getByRole('button', { name: 'Table view' }).click();

  const notes = fileButton(page, 'notes.txt');
  await notes.focus();
  await page.keyboard.press('ArrowDown');
  await expect(fileButton(page, 'photo.png')).toBeFocused();
  await page.keyboard.press(' ');
  await expect(page.getByText('1 selected')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.getByText('1 selected')).toHaveCount(0);

  await notes.focus();
  await page.keyboard.press('Enter');
  const preview = page.getByRole('dialog');
  await expect(preview.getByRole('heading', { name: 'Preview notes.txt' })).toBeVisible();
  await expect(preview.getByText('hello world!')).toBeVisible();
  await preview.getByRole('button', { name: 'Done' }).click();
  await expect(preview).toHaveCount(0);

  await page.getByRole('checkbox', { name: 'Select notes.txt' }).check();
  await page.getByRole('checkbox', { name: 'Select photo.png' }).check();
  await expect(page.getByText('2 selected')).toBeVisible();
  await page.getByRole('button', { name: 'Clear selection' }).click();
  await expect(page.getByText('2 selected')).toHaveCount(0);
});

test('paged folder listings reach entries past the first page with Load more', async ({ page }) => {
  const mock = await mockFiles(page, { pageSize: 2 });
  await page.goto('/files');
  await expect(fileButton(page, 'Projects')).toBeVisible();
  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  await expect(fileButton(page, 'photo.png')).toHaveCount(0);
  await expect(page.getByText('Showing 2 of 4 items in this folder.')).toBeVisible();

  await page.getByRole('button', { name: 'Load more (2 of 4)' }).click();
  await expect(fileButton(page, 'photo.png')).toBeVisible();
  await expect(fileButton(page, 'vector.svg')).toBeVisible();
  await expect(page.getByRole('button', { name: /Load more/ })).toHaveCount(0);
  await expect(page.getByText('Showing 4 of 4 items in this folder.')).toBeVisible();
  expect(mock.requests.filter((r) => r.path === '/api/files/list').length).toBe(2);
});

test('shows the Cloud/Local indexing badge for the selected dataset', async ({ page }) => {
  await mockFiles(page);
  await page.goto('/files');
  const badge = page.getByTestId('dataset-scope-badge');
  await expect(badge).toBeVisible();
  await expect(badge).toContainText('Local');
  await page.getByLabel('Dataset').selectOption('ds-media');
  await expect(badge).toContainText('Cloud');
});

test('a locked dataset deep link shows the lock without requesting its contents', async ({
  page
}) => {
  const mock = await mockFiles(page, { lockedDataset: 'ds-media' });
  await page.goto('/files?dataset=ds-media&path=secret');
  await expect(page.getByRole('alert')).toContainText('This dataset is locked');
  await expect(page.getByRole('button', { name: 'Upload' })).toBeDisabled();
  expect(mock.listQueries.some((query) => query.includes('ds-media'))).toBe(false);

  const dataTransfer = await page.evaluateHandle(() => {
    const dt = new DataTransfer();
    dt.items.add(new File(['locked'], 'locked.txt', { type: 'text/plain' }));
    return dt;
  });
  await page.getByTestId('files-dropzone').dispatchEvent('drop', { dataTransfer });
  await page.getByTestId('files-dropzone').dispatchEvent('dragenter', { dataTransfer });
  await page.waitForTimeout(50);
  expect(mock.requests.some((r) => r.path === '/api/files/upload/begin')).toBe(false);
});

test('folder, rename, copy, move job, delete and safe preview operations', async ({ page }) => {
  const mock =   await mockFiles(page, { returnMoveJob: true });
  await page.goto('/files');
  await expect(fileButton(page, 'notes.txt')).toBeVisible();

  await page.getByRole('button', { name: 'New folder' }).click();
  let dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'New folder' })).toBeVisible();
  await dialog.getByLabel('Folder name *').fill('Archive');
  await dialog.getByRole('button', { name: 'Create folder' }).click();
  await expect(fileButton(page, 'Archive')).toBeVisible();
  expect(mock.mkdirBodies).toEqual([{ dataset: 'ds-docs', path: '', name: 'Archive' }]);

  await page.getByRole('checkbox', { name: 'Select notes.txt' }).check();
  await page.getByRole('button', { name: 'Rename' }).click();
  dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Rename notes.txt' })).toBeVisible();
  await dialog.getByLabel('New name *').fill('readme.txt');
  await dialog.getByRole('button', { name: 'Rename' }).click();
  await expect(fileButton(page, 'readme.txt')).toBeVisible();
  expect(mock.renameBodies[0]).toEqual({ dataset: 'ds-docs', path: 'notes.txt', name: 'readme.txt' });

  await page.getByRole('checkbox', { name: 'Select readme.txt' }).check();
  await page.getByRole('button', { name: 'Copy' }).click();
  dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Copy 1 item' })).toBeVisible();
  await dialog.getByLabel('Destination folder').fill('Archive');
  await dialog.getByRole('button', { name: 'Copy here' }).click();
  await expect(dialog).toHaveCount(0);
  expect(mock.copyBodies).toEqual([
    { dataset: 'ds-docs', path: 'readme.txt', to: { dataset: 'ds-docs', path: 'Archive/readme.txt' } }
  ]);
  await fileButton(page, 'Archive').click();
  await expect(fileButton(page, 'readme.txt')).toBeVisible();
  await page.getByRole('navigation', { name: 'Folder path' }).getByRole('button', { name: 'Documents' }).click();
  await expect(fileButton(page, 'readme.txt')).toBeVisible();

  await page.getByRole('checkbox', { name: 'Select readme.txt' }).check();
  await page.getByRole('button', { name: 'Move', exact: true }).click();
  dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Move 1 item' })).toBeVisible();
  await dialog.getByLabel('Destination dataset *').selectOption('ds-media');
  await dialog.getByRole('button', { name: 'Move here' }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText('Moved 1 item.')).toBeVisible();
  expect(mock.moveBodies).toEqual([
    { dataset: 'ds-docs', path: 'readme.txt', to: { dataset: 'ds-media', path: 'readme.txt' } }
  ]);
  expect(mock.requests.some((r) => r.path === '/api/files/jobs/job-1')).toBe(true);
  await expect(fileButton(page, 'readme.txt')).toHaveCount(0);
  await page.locator('#files-root').selectOption('ds-media');
  await expect(fileButton(page, 'readme.txt')).toBeVisible();

  await page.locator('#files-root').selectOption('ds-docs');
  await expect(fileButton(page, 'photo.png')).toBeVisible();
  await page.getByRole('checkbox', { name: 'Select photo.png' }).check();
  await page.getByRole('button', { name: 'Move to trash' }).click();
  dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Move to trash' })).toBeVisible();
  await dialog.getByRole('button', { name: 'Move to trash' }).click();
  await expect(fileButton(page, 'photo.png')).toHaveCount(0);
  expect(mock.deleteBodies).toEqual([{ dataset: 'ds-docs', path: 'photo.png' }]);

  await fileButton(page, 'vector.svg').click();
  dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Preview vector.svg' })).toBeVisible();
  await expect(dialog.getByText(/HTML and SVG files always download/)).toBeVisible();
  await expect(dialog.getByRole('link', { name: 'Download' })).toHaveAttribute(
    'href',
    '/api/files/download?dataset=ds-docs&path=vector.svg'
  );
  expect(mock.previewRequests).not.toContain('ds-docs:vector.svg');
  await dialog.getByRole('button', { name: 'Done' }).click();
});

test('upload queue shows progress, pauses and resumes a chunked upload', async ({ page }) => {
  const gate = deferred();
  const mock = await mockFiles(page, {
    chunkSize: 4,
    holdChunk: { name: 'big.txt', offset: 4, gate: gate.promise }
  });
  await page.goto('/files');
  await expect(fileButton(page, 'notes.txt')).toBeVisible();

  await page
    .getByTestId('upload-input')
    .setInputFiles({ name: 'big.txt', mimeType: 'text/plain', buffer: Buffer.from('hello world!') });

  await expect.poll(() => mock.chunkOffsets.length).toBeGreaterThanOrEqual(2);
  const item = page.locator('[data-testid="upload-item"][data-upload-name="big.txt"]');
  await expect(item.getByRole('progressbar', { name: 'Upload progress for big.txt' })).toBeVisible();
  await item.getByRole('button', { name: 'Pause upload of big.txt' }).click();
  gate.resolve();
  await expect(item).toHaveAttribute('data-upload-status', 'paused');
  await item.getByRole('button', { name: 'Resume upload of big.txt' }).click();
  await expect(item).toHaveAttribute('data-upload-status', 'done');
  await expect(item.getByText('Uploaded', { exact: true })).toBeVisible();
  await expect(fileButton(page, 'big.txt')).toBeVisible();
  expect(mock.chunkOffsets).toEqual([0, 4, 8]);
  expect(mock.commitRequests).toEqual(['sess-1']);
});

test('upload queue cancels an in-flight upload and removes the session', async ({ page }) => {
  const gate = deferred();
  const mock = await mockFiles(page, {
    chunkSize: 4,
    holdChunk: { name: 'cancel.txt', offset: 4, gate: gate.promise }
  });
  await page.goto('/files');
  await page
    .getByTestId('upload-input')
    .setInputFiles({ name: 'cancel.txt', mimeType: 'text/plain', buffer: Buffer.from('hello world!') });

  await expect.poll(() => mock.chunkOffsets.length).toBeGreaterThanOrEqual(2);
  const item = page.locator('[data-testid="upload-item"][data-upload-name="cancel.txt"]');
  await item.getByRole('button', { name: 'Cancel upload of cancel.txt' }).click();
  await expect(item).toHaveAttribute('data-upload-status', 'cancelled');
  await expect.poll(() => mock.cancelRequests.length).toBe(1);
  expect(mock.cancelRequests).toEqual(['sess-1']);
  gate.resolve();
  await expect.poll(() => mock.commitRequests.length).toBe(0);
  await expect(fileButton(page, 'cancel.txt')).toHaveCount(0);
});

test('interrupted upload survives reload and resumes after reselecting the file', async ({ page }) => {
  const gate = deferred();
  const mock = await mockFiles(page, {
    chunkSize: 4,
    holdChunk: { name: 'resume.txt', offset: 4, gate: gate.promise }
  });
  await page.goto('/files');
  await page
    .getByTestId('upload-input')
    .setInputFiles({ name: 'resume.txt', mimeType: 'text/plain', buffer: Buffer.from('hello world!') });

  await expect.poll(() => mock.chunkOffsets.length).toBeGreaterThanOrEqual(2);
  let item = page.locator('[data-testid="upload-item"][data-upload-name="resume.txt"]');
  await item.getByRole('button', { name: 'Pause upload of resume.txt' }).click();
  gate.resolve();
  await expect(item).toHaveAttribute('data-upload-status', 'paused');

  await page.reload();
  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  item = page.locator('[data-testid="upload-item"][data-upload-name="resume.txt"]');
  await expect(item).toHaveAttribute('data-upload-status', 'interrupted');
  const chooserPromise = page.waitForEvent('filechooser');
  await item.getByRole('button', { name: 'Resume upload of resume.txt' }).click();
  const chooser = await chooserPromise;
  await chooser.setFiles({
    name: 'resume.txt',
    mimeType: 'text/plain',
    buffer: Buffer.from('hello world!')
  });
  await expect(item).toHaveAttribute('data-upload-status', 'done');
  await expect(fileButton(page, 'resume.txt')).toBeVisible();
  expect(mock.chunkOffsets).toEqual([0, 4, 8]);
  expect(mock.commitRequests).toEqual(['sess-1']);
});

test('drag and drop uploads files into the current folder', async ({ page }) => {
  const mock = await mockFiles(page);
  await page.goto('/files');
  await expect(fileButton(page, 'notes.txt')).toBeVisible();

  const dataTransfer = await page.evaluateHandle(() => {
    const dt = new DataTransfer();
    dt.items.add(new File(['dropped data'], 'dropped.txt', { type: 'text/plain' }));
    return dt;
  });
  await page.getByTestId('files-dropzone').dispatchEvent('drop', { dataTransfer });
  await expect(fileButton(page, 'dropped.txt')).toBeVisible();
  const item = page.locator('[data-testid="upload-item"][data-upload-name="dropped.txt"]');
  await expect(item).toHaveAttribute('data-upload-status', 'done');
  expect(mock.commitRequests.length).toBe(1);
});

test('trash lists items, restores one and empties the rest', async ({ page }) => {
  const mock = await mockFiles(page, {
    initialTrash: [
      {
        id: 't-1',
        dataset: 'ds-docs',
        name: 'old.txt',
        originalPath: 'old.txt',
        kind: 'file',
        size: 10,
        deletedAt: FIXED_TIME
      },
      {
        id: 't-2',
        dataset: 'ds-docs',
        name: 'old-folder',
        originalPath: 'old-folder',
        kind: 'dir',
        size: 0,
        deletedAt: FIXED_TIME
      }
    ]
  });
  await page.goto('/files');
  await page.getByRole('button', { name: 'Trash' }).click();
  await expect(page.getByRole('heading', { name: 'Trash', exact: true })).toBeVisible();
  await expect(page.getByTestId('trash-item')).toHaveCount(2);
  await page.getByRole('button', { name: 'Restore old.txt' }).click();
  await expect(page.getByTestId('trash-item')).toHaveCount(1);
  await expect(page.getByText('Restored old.txt.')).toBeVisible();

  await page.getByRole('button', { name: 'Files', exact: true }).click();
  await expect(fileButton(page, 'old.txt')).toBeVisible();

  await page.getByRole('button', { name: 'Trash', exact: true }).click();
  await page.getByRole('button', { name: 'Empty trash' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Empty trash' })).toBeVisible();
  await expect(dialog.getByRole('button', { name: 'Empty trash' })).toBeDisabled();
  await dialog.getByLabel('Type EMPTY to confirm *').fill('EMPTY');
  await dialog.getByRole('button', { name: 'Empty trash' }).click();
  await expect(page.getByRole('heading', { name: 'Trash is empty' })).toBeVisible();
  expect(mock.requests.some((r) => r.path === '/api/files/trash/empty')).toBe(true);
});

test('My links creates a link with a one-time URL, lists it and revokes it', async ({ page }) => {
  const mock = await mockFiles(page, {
    initialLinks: [
      {
        id: 'link-old',
        name: 'photo.png',
        dataset: 'ds-docs',
        path: 'photo.png',
        kind: 'file',
        createdAt: FIXED_TIME,
        expiresAt: '2026-12-27T10:00:00Z',
        downloads: 2,
        owner: 'admin'
      }
    ]
  });
  await page.goto('/files');
  await page.getByRole('checkbox', { name: 'Select notes.txt' }).check();
  await page.getByRole('button', { name: 'Share link' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'New share link' })).toBeVisible();
  await expect(dialog.getByLabel('Path')).toHaveValue('notes.txt');
  await dialog.getByLabel('Expires in days *').fill('3');
  await dialog.getByLabel('Password (optional)').fill('secret');
  await dialog.getByLabel('Download limit (optional)').fill('5');
  await dialog.getByRole('button', { name: 'Create link' }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByTestId('created-link-url')).toHaveText(
    'https://nas.example.test/s/token-link-new-1'
  );
  await expect(page.getByText(/shown once/)).toBeVisible();
  await expect(page.getByTestId('share-link')).toHaveCount(2);
  await expect(page.getByRole('button', { name: 'Revoke link photo.png' })).toBeVisible();
  expect(mock.createLinkBodies).toEqual([
    {
      dataset: 'ds-docs',
      path: 'notes.txt',
      expiresInDays: 3,
      password: 'secret',
      maxDownloads: 5
    }
  ]);

  await page.getByRole('button', { name: 'Revoke link notes.txt' }).click();
  const confirm = page.getByRole('dialog');
  await expect(confirm.getByRole('heading', { name: 'Revoke share link' })).toBeVisible();
  await confirm.getByRole('button', { name: 'Revoke' }).click();
  await expect(page.getByTestId('share-link')).toHaveCount(1);
  await expect(page.getByRole('button', { name: 'Revoke link notes.txt' })).toHaveCount(0);
  expect(mock.revokedLinks).toEqual(['link-new-1']);
});

test('admin share-link controls save enable, public reach and max expiry', async ({ page }) => {
  const mock = await mockFiles(page, {
    initialShareSettings: {
      enabled: true,
      publicReach: false,
      maxExpiryDays: 90
    }
  });
  await page.goto('/files');
  await page.getByRole('button', { name: 'My links' }).click();
  const admin = page.getByTestId('share-links-admin');
  await expect(admin.getByRole('heading', { name: 'Share link settings' })).toBeVisible();
  const enabled = admin.getByLabel('Enable share links');
  const publicReach = admin.getByLabel('Public share reach');
  const maxDays = admin.getByLabel('Maximum link lifetime (days)');
  await expect(enabled).toBeChecked();
  await expect(publicReach).not.toBeChecked();
  await expect(publicReach).toBeEnabled();
  await publicReach.check();
  await maxDays.fill('30');
  await admin.getByRole('button', { name: 'Save share link settings' }).click();
  await expect(admin.getByRole('status')).toContainText('Share link settings saved');
  expect(mock.shareSettingsPuts).toEqual([
    { shareLinks: { enabled: true, publicReach: true, maxExpiryDays: 30 } }
  ]);
  await expect(admin.getByText('https://share.example.test/s/')).toBeVisible();

  await enabled.uncheck();
  await expect(publicReach).toBeDisabled();
  await admin.getByRole('button', { name: 'Save share link settings' }).click();
  await expect.poll(() => mock.shareSettingsPuts.length).toBe(2);
  expect(mock.shareSettingsPuts[1]).toEqual({
    shareLinks: { enabled: false, publicReach: false, maxExpiryDays: 30 }
  });
});

test('admin share-link settings fail closed on settings load errors and recover on Retry', async ({
  page
}) => {
  const mock = await mockFiles(page, { settingsFailures: 1 });
  await page.goto('/files');
  await page.getByRole('button', { name: 'My links' }).click();
  const admin = page.getByTestId('share-links-admin');
  await expect(admin.getByRole('alert')).toContainText('settings unavailable');
  await expect(admin.getByRole('button', { name: 'Save share link settings' })).toHaveCount(0);
  expect(mock.shareSettingsPuts).toHaveLength(0);

  await admin.getByRole('button', { name: 'Retry' }).click();
  await expect(admin.getByRole('button', { name: 'Save share link settings' })).toBeVisible();
  await expect(admin.getByLabel('Enable share links')).toBeChecked();
  expect(mock.shareSettingsPuts).toHaveLength(0);
});

test('admin share-link settings reject a 200 response without a shareLinks object', async ({
  page
}) => {
  const mock = await mockFiles(page, { settingsInvalid: 1 });
  await page.goto('/files');
  await page.getByRole('button', { name: 'My links' }).click();
  const admin = page.getByTestId('share-links-admin');
  await expect(admin.getByRole('alert')).toContainText('unexpected share link settings response');
  await expect(admin.getByRole('button', { name: 'Save share link settings' })).toHaveCount(0);
  expect(mock.shareSettingsPuts).toHaveLength(0);

  await admin.getByRole('button', { name: 'Retry' }).click();
  await expect(admin.getByRole('button', { name: 'Save share link settings' })).toBeVisible();
  await expect(admin.getByLabel('Enable share links')).toBeChecked();
});

test('a failed preview can be retried and recovers', async ({ page }) => {
  const mock = await mockFiles(page, { previewFailures: 1 });
  await page.goto('/files');
  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  await fileButton(page, 'notes.txt').click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('alert')).toContainText('preview unavailable');
  await dialog.getByRole('button', { name: 'Retry' }).click();
  await expect(dialog.getByText('hello world!')).toBeVisible();
  expect(mock.previewRequests).toEqual(['ds-docs:notes.txt', 'ds-docs:notes.txt']);
});

test('non-admin sidebar shows only Dashboard, Files, Search and Account in both modes', async ({
  page
}) => {
  for (const mode of ['easy', 'advanced'] as const) {
    await page.unrouteAll();
    await mockFiles(page, { mode, groups: 'naslos_users', username: 'member' });
    await page.goto('/files');
    await expect(page.getByRole('heading', { name: 'Files', exact: true })).toBeVisible();
    const nav = page.getByRole('navigation', { name: 'Main navigation' });
    await expect(nav.getByRole('link')).toHaveCount(4);
    for (const [name, href] of [
      ['Dashboard', '/'],
      ['Files', '/files'],
      ['Search', '/search'],
      ['Account', '/account']
    ]) {
      const link = nav.getByRole('link', { name, exact: true });
      await expect(link).toBeVisible();
      await expect(link).toHaveAttribute('href', href);
    }
    await expect(nav.getByRole('link', { name: 'Settings', exact: true })).toHaveCount(0);
    await expect(nav.getByRole('link', { name: 'Pools', exact: true })).toHaveCount(0);
    await expect(nav.getByRole('link', { name: 'Folders', exact: true })).toHaveCount(0);

    await nav.getByRole('link', { name: 'Search', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Search', exact: true })).toBeVisible();
    await nav.getByRole('link', { name: 'Files', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Files', exact: true })).toBeVisible();
  }
});

test('admin navigation keeps the existing items and adds Files and Search in both modes', async ({
  page
}) => {
  for (const mode of ['easy', 'advanced'] as const) {
    await page.unrouteAll();
    await mockFiles(page, { mode, groups: 'naslos_admins', username: 'admin' });
    await page.goto('/files');
    await expect(page.getByRole('heading', { name: 'Files', exact: true })).toBeVisible();
    const nav = page.getByRole('navigation', { name: 'Main navigation' });
    await expect(nav.getByRole('link', { name: 'Files', exact: true })).toBeVisible();
    await expect(nav.getByRole('link', { name: 'Search', exact: true })).toBeVisible();
    if (mode === 'easy') {
      await expect(nav.getByRole('link', { name: 'Folders', exact: true })).toBeVisible();
      await expect(nav.getByRole('link', { name: 'Settings', exact: true })).toBeVisible();
    } else {
      await expect(nav.getByRole('link', { name: 'Pools', exact: true })).toBeVisible();
      await expect(nav.getByRole('link', { name: 'Datasets', exact: true })).toBeVisible();
      await expect(nav.getByRole('link', { name: 'Shares', exact: true })).toBeVisible();
    }
  }
});

test('Datasets, Folders and Shares pages link to /files', async ({ page }) => {
  await mockFiles(page);
  for (const route of ['/datasets', '/folders', '/shares']) {
    await page.goto(route);
    const link = page.getByRole('link', { name: 'Browse files' });
    await expect(link).toBeVisible();
    await expect(link).toHaveAttribute('href', '/files');
  }
  await page.goto('/folders');
  await page.getByRole('link', { name: 'Browse files' }).click();
  await page.waitForURL((url) => url.pathname === '/files');
  await expect(page.getByRole('heading', { name: 'Files', exact: true })).toBeVisible();
});

test('the files browser, preview, trash and My links are axe-clean in both themes', async ({
  page,
  baseURL
}) => {
  test.skip(!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL), 'needs preview');
  for (const theme of ['dark', 'light'] as const) {
    await page.unrouteAll();
    await preferTheme(page, theme);
    await mockFiles(page);
    await page.goto('/files');
    await expect(fileButton(page, 'notes.txt')).toBeVisible();
    await expectAxeClean(page, `files browser (${theme} theme)`);

    await fileButton(page, 'notes.txt').click();
    const preview = page.getByRole('dialog');
    await expect(preview.getByRole('heading', { name: 'Preview notes.txt' })).toBeVisible();
    await expect(preview.getByText('hello world!')).toBeVisible();
    await expectAxeClean(page, `preview dialog (${theme} theme)`);
    await preview.getByRole('button', { name: 'Done' }).click();

    await page.getByRole('button', { name: 'Trash', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Trash is empty' })).toBeVisible();
    await expectAxeClean(page, `trash (${theme} theme)`);

    await page.getByRole('button', { name: 'My links' }).click();
    await expect(page.getByRole('heading', { name: 'No share links yet' })).toBeVisible();
    await expectAxeClean(page, `My links (${theme} theme)`);

    await page.goto('/settings/share-links');
    await expect(page.getByTestId('share-links-admin')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Save share link settings' })).toBeVisible();
    await expectAxeClean(page, `share links settings (${theme} theme)`);
  }
});

test('mobile layout stays usable and does not overflow horizontally', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await mockFiles(page);
  await page.goto('/files');
  await expect(page.getByRole('heading', { name: 'Files', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Upload' })).toBeVisible();
  await expect(fileButton(page, 'notes.txt')).toBeVisible();
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - window.innerWidth
  );
  expect(overflow).toBeLessThanOrEqual(1);

  await page.getByRole('button', { name: 'Open navigation' }).click();
  const drawer = page.getByRole('dialog', { name: 'Navigation' });
  await expect(drawer).toBeVisible();
  await expect(drawer.getByRole('link', { name: 'Files', exact: true })).toBeVisible();
  await drawer.getByRole('button', { name: 'Close navigation' }).click();
  await expect(drawer).toHaveCount(0);
});
