import { test, expect, type Page, type Route } from '@playwright/test';

// Fully mocked per-dataset indexing admin UI (FR-RAG-05/06, C2). Runs against
// the local vite preview with no live node or provider network.

test.use({ storageState: { cookies: [], origins: [] } });
const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'ai indexing mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

const CONNECTIONS = [
  {
    id: 'aic-openai',
    name: 'OpenAI main',
    provider: 'openai',
    baseUrl: 'https://api.openai.com/v1',
    embeddingModel: 'text-embedding-3-small',
    embeddingDimension: 1536,
    answerModel: 'gpt-6-luna',
    privateNetwork: false,
    enabled: true,
    hasApiKey: true,
    scope: 'cloud'
  },
  {
    id: 'aic-local',
    name: 'Ollama LAN',
    provider: 'ollama',
    baseUrl: 'http://10.20.30.50:11434/v1',
    embeddingModel: 'embeddinggemma',
    embeddingDimension: 768,
    answerModel: 'gpt-oss:20b',
    privateNetwork: true,
    enabled: true,
    hasApiKey: false,
    scope: 'local'
  }
];

const OCR = [
  { code: 'eng', label: 'English', default: true },
  { code: 'ukr', label: 'Ukrainian' },
  { code: 'fra', label: 'French' },
  { code: 'deu', label: 'German' },
  { code: 'spa', label: 'Spanish' },
  { code: 'ita', label: 'Italian' },
  { code: 'por', label: 'Portuguese' },
  { code: 'pol', label: 'Polish' },
  { code: 'nld', label: 'Dutch' }
];

interface DatasetFixture {
  dataset: string;
  guid: string;
  name: string;
  displayName: string;
  mountpoint?: string;
  encrypted: boolean;
  encryptedWarning?: string | null;
  readOnly: boolean;
  enabled: boolean;
  scope?: 'cloud' | 'local' | null;
  runtime: Record<string, unknown>;
  index?: Record<string, unknown> | null;
  settings: {
    dataset: string;
    enabled: boolean;
    embeddingConnectionId: string;
    embeddingModel: string;
    answerConnectionId: string;
    answerModel: string;
    ocrLanguages: string[];
    excludedFolders: string[];
    maxFileBytes: number;
    monthlyTokenCap: number | null;
    cloudConsent?: Record<string, unknown> | null;
    answerCloudConsent?: Record<string, unknown> | null;
    scope?: string | null;
  };
}

function baseDataset(overrides: Partial<DatasetFixture> = {}): DatasetFixture {
  return {
    dataset: 'g-docs',
    guid: 'g-docs',
    name: 'tank/docs',
    displayName: 'Documents',
    mountpoint: '/var/mnt/tank/docs',
    encrypted: false,
    readOnly: false,
    enabled: false,
    scope: null,
    runtime: { phase: 'disabled' },
    index: null,
    settings: {
      dataset: 'g-docs',
      enabled: false,
      embeddingConnectionId: '',
      embeddingModel: '',
      answerConnectionId: '',
      answerModel: '',
      ocrLanguages: ['eng'],
      excludedFolders: [],
      maxFileBytes: 52428800,
      monthlyTokenCap: null,
      cloudConsent: null,
      answerCloudConsent: null,
      scope: null
    },
    ...overrides
  };
}

function createIndexMock(initial: DatasetFixture[]) {
  let datasets = structuredClone(initial);
  const puts: Array<{ id: string; body: any }> = [];
  const dryScans: any[] = [];
  const deletes: string[] = [];
  const rescans: string[] = [];

  function view(dataset: DatasetFixture) {
    const connection = CONNECTIONS.find((c) => c.id === dataset.settings.embeddingConnectionId);
    return {
      ...dataset,
      scope: dataset.scope ?? connection?.scope ?? null
    };
  }

  async function handle(route: Route) {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();
    const json = (body: unknown, status = 200) => route.fulfill({ status, json: body });
    let body: any = null;
    try {
      body = request.postDataJSON();
    } catch {
      body = null;
    }
    if (path === '/api/auth/me') {
      return json({ username: 'admin', groups: ['naslos_admins'], email: '', displayName: 'Admin' });
    }
    if (path === '/api/setup/state') {
      return json({ completed: true, completedAt: '2026-01-01T00:00:00Z', steps: {}, defaultMode: 'advanced' });
    }
    if (path === '/api/account/preferences') {
      return json({ mode: 'advanced', defaultMode: 'advanced', explicit: true });
    }
    if (path === '/api/ai/connections' && method === 'GET') {
      return json({
        connections: CONNECTIONS,
        presets: [
          { provider: 'openai', label: 'OpenAI' },
          { provider: 'ollama', label: 'Ollama (own server)' }
        ]
      });
    }
    if (path === '/api/ai/datasets' && method === 'GET') {
      return json({
        datasets: datasets.map(view),
        connections: CONNECTIONS,
        ocrLanguages: OCR,
        defaults: { maxFileBytes: 52428800, ocrLanguages: ['eng'] }
      });
    }
    const dry = /^\/api\/ai\/datasets\/([^/]+)\/dry-scan$/.exec(path);
    if (dry && method === 'POST') {
      dryScans.push({ id: dry[1], body });
      const dataset = datasets.find((d) => d.dataset === dry[1])!;
      return json({
        dataset: dry[1],
        datasetName: dataset.name,
        encrypted: dataset.encrypted,
        encryptedWarning: dataset.encrypted ? dataset.encryptedWarning : null,
        files: 12,
        totalBytes: 2048,
        extractableFiles: 8,
        nameOnlyFiles: 3,
        tooLargeFiles: 1,
        excludedEntries: 2,
        estimatedTokens: 512,
        readOnly: dataset.readOnly,
        readOnlyRefused: dataset.readOnly
      });
    }
    const rescan = /^\/api\/ai\/datasets\/([^/]+)\/rescan$/.exec(path);
    if (rescan && method === 'POST') {
      rescans.push(rescan[1]);
      const dataset = datasets.find((d) => d.dataset === rescan[1])!;
      dataset.runtime = { phase: 'scanning' };
      return json({ status: 'queued', dataset: rescan[1], datasetName: dataset.name }, 202);
    }
    const del = /^\/api\/ai\/datasets\/([^/]+)\/index$/.exec(path);
    if (del && method === 'DELETE') {
      deletes.push(del[1]);
      const dataset = datasets.find((d) => d.dataset === del[1])!;
      dataset.index = null;
      return json({ deleted: true, dataset: view(dataset) });
    }
    const item = /^\/api\/ai\/datasets\/([^/]+)$/.exec(path);
    if (item && method === 'PUT') {
      const id = decodeURIComponent(item[1]);
      puts.push({ id, body });
      const dataset = datasets.find((d) => d.dataset === id);
      if (!dataset) return json({ error: 'dataset not found' }, 404);
      if (dataset.readOnly && body.enabled) {
        return json({ error: 'dataset is read-only; indexing is refused' }, 409);
      }
      const connection = CONNECTIONS.find((c) => c.id === body.embeddingConnectionId);
      if (body.enabled && connection?.scope === 'cloud' && !body.acceptCloudConsent) {
        return json(
          {
            error: `cloud consent is required to index ${dataset.name} with OpenAI`,
            consentRequired: true,
            provider: connection.provider,
            providerLabel: 'OpenAI',
            dataset: dataset.name,
            datasetGuid: id
          },
          409
        );
      }
      const answerConnection = CONNECTIONS.find((c) => c.id === body.answerConnectionId);
      const answerConsentMatches = Boolean(
        dataset.settings.answerCloudConsent?.provider === answerConnection?.provider ||
          dataset.settings.cloudConsent?.provider === answerConnection?.provider
      );
      if (
        body.enabled &&
        answerConnection?.scope === 'cloud' &&
        !answerConsentMatches &&
        !body.acceptCloudConsent
      ) {
        return json(
          {
            error: `cloud consent is required to send questions and passages from ${dataset.name} to ${answerConnection.provider} for answers`,
            consentRequired: true,
            answerConsentRequired: true,
            answerProvider: answerConnection.provider,
            provider: answerConnection.provider,
            providerLabel: 'OpenAI',
            dataset: dataset.name,
            datasetGuid: id
          },
          409
        );
      }
      dataset.settings = {
        ...dataset.settings,
        enabled: body.enabled,
        embeddingConnectionId: body.embeddingConnectionId,
        embeddingModel: body.embeddingModel,
        answerConnectionId: body.answerConnectionId,
        answerModel: body.answerModel,
        ocrLanguages: body.ocrLanguages,
        excludedFolders: body.excludedFolders,
        maxFileBytes: body.maxFileBytes,
        monthlyTokenCap: body.monthlyTokenCap,
        cloudConsent:
          body.enabled && connection?.scope === 'cloud'
            ? {
                provider: connection.provider,
                connectionId: connection.id,
                dataset: id,
                datasetName: dataset.name,
                acceptedAt: '2026-12-31T00:00:00Z'
              }
            : null,
        answerCloudConsent:
          body.enabled && answerConnection?.scope === 'cloud'
            ? {
                provider: answerConnection.provider,
                connectionId: answerConnection.id,
                dataset: id,
                datasetName: dataset.name,
                acceptedAt: '2026-12-31T00:00:00Z'
              }
            : null
      };
      dataset.enabled = body.enabled;
      dataset.scope = (connection?.scope as 'local' | 'cloud' | null | undefined) ?? null;
      if (body.deleteIndex) dataset.index = null;
      if (body.enabled) {
        dataset.runtime = { phase: 'scanning' };
        dataset.index = {
          dataset: id,
          exists: true,
          signature: `${connection?.id}:model:3`,
          dimension: 3,
          chunkCap: 25000,
          counts: { files: 1, indexedFiles: 1, nameOnlyFiles: 0, failedFiles: 0, chunks: 2, embeddedChunks: 2 },
          tokensThisMonth: 14,
          month: '2026-12',
          capReached: false,
          keywordAvailable: true,
          semanticAvailable: true
        };
      } else {
        dataset.runtime = { phase: 'disabled' };
      }
      return json(view(dataset));
    }
    return json({ error: `unmocked ${method} ${path}` }, 404);
  }

  return {
    install: (page: Page) => page.route('**/api/**', handle),
    state: { get datasets() { return datasets; }, puts, dryScans, deletes, rescans }
  };
}

async function openPage(page: Page) {
  await page.goto('/settings/ai');
  await expect(page.getByRole('heading', { name: 'Model connections' })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Dataset indexing' })).toBeVisible();
}

test.describe('dataset indexing ui (mocked)', () => {
  test('dry scan, encrypted warning, cloud consent naming provider+dataset, and save', async ({ page }) => {
    const encryptedWarning =
      'This dataset is encrypted. Extracted text and embeddings leave the encrypted boundary and are stored outside the encrypted storage.';
    const mock = createIndexMock([
      baseDataset({ encrypted: true, encryptedWarning })
    ]);
    await mock.install(page);
    await openPage(page);

    const card = page.getByTestId('ai-dataset').filter({ hasText: 'Documents' });
    await expect(card).toContainText(encryptedWarning);
    await expect(card.getByTestId('ai-dataset-scope')).toContainText('Not configured');
    await card.getByRole('button', { name: 'Configure' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('heading', { name: 'Indexing for Documents' })).toBeVisible();
    await expect(dialog).toContainText(encryptedWarning);

    await dialog.getByRole('checkbox', { name: /Enable indexing/ }).check();
    await dialog.getByLabel('Embedding connection').selectOption('aic-openai');
    await dialog.getByRole('checkbox', { name: 'Ukrainian' }).check();
    await dialog.getByLabel('Excluded folders').fill('Private\nArchive/old');
    await dialog.getByLabel('Maximum file size (MiB)').fill('10');
    await dialog.getByLabel('Monthly token cap (optional)').fill('100000');

    await dialog.getByRole('button', { name: 'Dry scan' }).click();
    const scan = dialog.getByTestId('ai-dry-scan-result');
    await expect(scan).toContainText('12');
    await expect(scan).toContainText('2.0 KiB');
    await expect(scan).toContainText('512');
    await expect(scan).toContainText('encrypted');
    expect(mock.state.dryScans[0].body).toMatchObject({
      excludedFolders: ['Private', 'Archive/old'],
      maxFileBytes: 10 * 1024 * 1024,
      ocrLanguages: ['eng', 'ukr']
    });
    expect(await dialog.textContent()).not.toMatch(/price|\$/i);

    // Cloud consent names the provider and dataset and is required.
    await expect(dialog).toContainText(/allow extracted text from\s+tank\/docs\s+to be sent to/i);
    await expect(dialog).toContainText('OpenAI main');
    await dialog.getByRole('button', { name: 'Save indexing' }).click();
    await expect(dialog.getByRole('alert')).toContainText('Cloud consent is required');
    expect(mock.state.puts).toHaveLength(0);

    await dialog.getByRole('checkbox', { name: /I consent to sending extracted text/ }).check();
    await dialog.getByRole('button', { name: 'Save indexing' }).click();
    await expect(dialog).toBeHidden();
    expect(mock.state.puts).toHaveLength(1);
    expect(mock.state.puts[0].body).toMatchObject({
      enabled: true,
      embeddingConnectionId: 'aic-openai',
      embeddingModel: 'text-embedding-3-small',
      ocrLanguages: ['eng', 'ukr'],
      excludedFolders: ['Private', 'Archive/old'],
      maxFileBytes: 10 * 1024 * 1024,
      monthlyTokenCap: 100000,
      acceptCloudConsent: true,
      deleteIndex: false
    });
    await expect(card.getByTestId('ai-dataset-scope')).toContainText('Cloud');
    await expect(card).toContainText('enabled');
    await expect(card).toContainText('1 indexed files');
  });

  test('re-enabling clears the hidden delete-index option from the payload', async ({ page }) => {
    const mock = createIndexMock([
      baseDataset({
        enabled: true,
        scope: 'local',
        runtime: { phase: 'idle' },
        settings: {
          dataset: 'g-docs',
          enabled: true,
          embeddingConnectionId: 'aic-local',
          embeddingModel: 'embeddinggemma',
          answerConnectionId: '',
          answerModel: '',
          ocrLanguages: ['eng'],
          excludedFolders: [],
          maxFileBytes: 52428800,
          monthlyTokenCap: null,
          cloudConsent: null,
          scope: 'local'
        }
      })
    ]);
    await mock.install(page);
    await openPage(page);
    const card = page.getByTestId('ai-dataset').filter({ hasText: 'Documents' });
    await card.getByRole('button', { name: 'Configure' }).click();
    const dialog = page.getByRole('dialog');
    const enable = dialog.getByRole('checkbox', { name: /Enable indexing/ });
    await enable.uncheck();
    await dialog.getByRole('checkbox', { name: /Delete the index when disabling/ }).check();
    await enable.check();
    await expect(dialog.getByText(/Delete the index when disabling/)).toHaveCount(0);
    await dialog.getByRole('button', { name: 'Save indexing' }).click();
    await expect(dialog).toBeHidden();
    expect(mock.state.puts).toHaveLength(1);
    expect(mock.state.puts[0].body).toMatchObject({ enabled: true, deleteIndex: false });
  });

  test('local embedding with a cloud answer provider asks for answer consent', async ({ page }) => {
    const mock = createIndexMock([
      baseDataset({
        enabled: true,
        scope: 'local',
        runtime: { phase: 'idle' },
        settings: {
          dataset: 'g-docs',
          enabled: true,
          embeddingConnectionId: 'aic-local',
          embeddingModel: 'embeddinggemma',
          answerConnectionId: '',
          answerModel: '',
          ocrLanguages: ['eng'],
          excludedFolders: [],
          maxFileBytes: 52428800,
          monthlyTokenCap: null,
          cloudConsent: null,
          answerCloudConsent: null,
          scope: 'local'
        }
      })
    ]);
    await mock.install(page);
    await openPage(page);
    const card = page.getByTestId('ai-dataset').filter({ hasText: 'Documents' });
    await card.getByRole('button', { name: 'Configure' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel('Answer connection').selectOption('aic-openai');
    await expect(dialog).toContainText(/allow questions and the passages used for answers/i);
    await expect(dialog).toContainText(/for answers/i);
    await dialog.getByRole('button', { name: 'Save indexing' }).click();
    await expect(dialog.getByRole('alert')).toContainText('Cloud consent is required');
    expect(mock.state.puts).toHaveLength(0);

    await dialog
      .getByRole('checkbox', { name: /I consent to sending questions and answer passages/ })
      .check();
    await dialog.getByRole('button', { name: 'Save indexing' }).click();
    await expect(dialog).toBeHidden();
    expect(mock.state.puts).toHaveLength(1);
    expect(mock.state.puts[0].body).toMatchObject({
      enabled: true,
      embeddingConnectionId: 'aic-local',
      answerConnectionId: 'aic-openai',
      acceptCloudConsent: true
    });
    const saved = mock.state.datasets[0].settings;
    expect(saved.cloudConsent).toBeNull();
    expect((saved.answerCloudConsent as Record<string, unknown>).provider).toBe('openai');
  });

  test('local provider needs no cloud consent, disabling offers to delete the index', async ({ page }) => {
    const mock = createIndexMock([
      baseDataset({
        enabled: true,
        scope: 'local',
        runtime: { phase: 'idle' },
        index: {
          dataset: 'g-docs',
          exists: true,
          chunkCap: 50000,
          counts: { files: 2, indexedFiles: 2, chunks: 4, failedFiles: 0 },
          capReached: false,
          keywordAvailable: true,
          semanticAvailable: true
        },
        settings: {
          dataset: 'g-docs',
          enabled: true,
          embeddingConnectionId: 'aic-local',
          embeddingModel: 'embeddinggemma',
          answerConnectionId: '',
          answerModel: '',
          ocrLanguages: ['eng'],
          excludedFolders: [],
          maxFileBytes: 52428800,
          monthlyTokenCap: null,
          cloudConsent: null,
          scope: 'local'
        }
      })
    ]);
    await mock.install(page);
    await openPage(page);
    const card = page.getByTestId('ai-dataset').filter({ hasText: 'Documents' });
    await expect(card.getByTestId('ai-dataset-scope')).toContainText('Local');
    await card.getByRole('button', { name: 'Rescan now' }).click();
    await expect.poll(() => mock.state.rescans).toEqual(['g-docs']);

    await card.getByRole('button', { name: 'Configure' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText(/Cloud consent/)).toHaveCount(0);
    await dialog.getByRole('checkbox', { name: /Enable indexing/ }).uncheck();
    await expect(dialog.getByText(/Delete the index when disabling/)).toBeVisible();
    await dialog.getByRole('checkbox', { name: /Delete the index when disabling/ }).check();
    await dialog.getByRole('button', { name: 'Save indexing' }).click();
    await expect(dialog).toBeHidden();
    expect(mock.state.puts[0].body).toMatchObject({ enabled: false, deleteIndex: true });
    await expect(card).toContainText('disabled');

    // Dedicated delete-index button confirms and calls DELETE.
    await card.getByRole('button', { name: 'Delete index' }).click();
    const confirm = page.getByRole('dialog');
    await confirm.getByRole('button', { name: 'Delete index', exact: true }).click();
    await expect.poll(() => mock.state.deletes).toEqual(['g-docs']);
  });

  test('read-only datasets are refused and chunk cap warning is shown', async ({ page }) => {
    const mock = createIndexMock([
      baseDataset({
        dataset: 'g-ro',
        guid: 'g-ro',
        name: 'tank/ro',
        displayName: 'Read Only',
        readOnly: true
      }),
      baseDataset({
        dataset: 'g-cap',
        guid: 'g-cap',
        name: 'tank/cap',
        displayName: 'Capped',
        enabled: true,
        scope: 'local',
        runtime: { phase: 'cap_reached', reason: 'chunk cap reached; embeddings stopped' },
        index: {
          dataset: 'g-cap',
          exists: true,
          chunkCap: 25000,
          capReached: true,
          counts: { files: 10, indexedFiles: 10, chunks: 25000, failedFiles: 0 },
          keywordAvailable: true,
          semanticAvailable: false
        },
        settings: {
          dataset: 'g-cap',
          enabled: true,
          embeddingConnectionId: 'aic-local',
          embeddingModel: 'embeddinggemma',
          answerConnectionId: '',
          answerModel: '',
          ocrLanguages: ['eng'],
          excludedFolders: [],
          maxFileBytes: 52428800,
          monthlyTokenCap: null,
          cloudConsent: null,
          scope: 'local'
        }
      })
    ]);
    await mock.install(page);
    await openPage(page);

    const ro = page.getByTestId('ai-dataset').filter({ hasText: 'Read Only' });
    await expect(ro).toContainText('Read-only datasets are refused indexing');
    await ro.getByRole('button', { name: 'Configure' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('checkbox', { name: /Enable indexing/ })).toBeDisabled();
    await expect(dialog.getByRole('button', { name: 'Save indexing' })).toBeDisabled();
    await dialog.getByRole('button', { name: 'Cancel' }).click();

    const cap = page.getByTestId('ai-dataset').filter({ hasText: 'Capped' });
    await expect(cap.getByTestId('ai-chunk-cap-warning')).toContainText('Chunk cap reached');
    await expect(cap.getByTestId('ai-chunk-cap-warning')).toContainText('keyword search');
    await expect(cap.getByTestId('ai-chunk-cap-warning')).toContainText('embeddings are');
  });

  test('the indexing page passes an automated accessibility scan', async ({ page }) => {
    const mock = createIndexMock([baseDataset({ enabled: false })]);
    await mock.install(page);
    await openPage(page);
    const { default: AxeBuilder } = await import('@axe-core/playwright');
    const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
    expect(results.violations).toEqual([]);
  });
});
