import { test, expect, type Page, type Route } from '@playwright/test';

// Fully mocked model-connections settings page (FR-RAG, C1). Every /api/ path
// is answered here so this spec runs against the local vite preview with no
// live node, Authelia session or provider network access.
//
// Run: npm run test:mocked

test.use({ storageState: { cookies: [], origins: [] } });

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

test.beforeAll(async ({ baseURL, request }) => {
  if (!baseURL || !/^http:\/\/(localhost|127\.0\.0\.1):\d+$/.test(baseURL)) {
    test.skip(true, 'ai settings mocks require the local vite preview');
  }
  try {
    const res = await request.get('/');
    if (!res.ok()) test.skip(true, 'the local vite preview is not serving the app');
  } catch {
    test.skip(true, 'the local vite preview is not running');
  }
});

interface PresetFixture {
  provider: string;
  label: string;
  baseUrl: string;
  embeddingModel: string;
  embeddingDimension: number | null;
  answerModel: string;
  supportsEmbeddings: boolean;
  allowPrivateNetwork: boolean;
  docsUrl: string;
}

const PRESETS: PresetFixture[] = [
  {
    provider: 'openai',
    label: 'OpenAI',
    baseUrl: 'https://api.openai.com/v1',
    embeddingModel: 'text-embedding-3-small',
    embeddingDimension: 1536,
    answerModel: 'gpt-6-luna',
    supportsEmbeddings: true,
    allowPrivateNetwork: false,
    docsUrl: 'https://platform.openai.com/docs/api-reference/embeddings'
  },
  {
    provider: 'mistral',
    label: 'Mistral',
    baseUrl: 'https://api.mistral.ai/v1',
    embeddingModel: 'mistral-embed',
    embeddingDimension: 1024,
    answerModel: 'mistral-small-latest',
    supportsEmbeddings: true,
    allowPrivateNetwork: false,
    docsUrl: 'https://docs.mistral.ai/inference/embeddings/text-embeddings'
  },
  {
    provider: 'gemini',
    label: 'Gemini',
    baseUrl: 'https://generativelanguage.googleapis.com/v1beta/openai',
    embeddingModel: 'gemini-embedding-2',
    embeddingDimension: 3072,
    answerModel: 'gemini-helium',
    supportsEmbeddings: true,
    allowPrivateNetwork: false,
    docsUrl: 'https://ai.google.dev/gemini-api/docs/openai'
  },
  {
    provider: 'openrouter',
    label: 'OpenRouter',
    baseUrl: 'https://openrouter.ai/api/v1',
    embeddingModel: 'openai/text-embedding-3-small',
    embeddingDimension: 1536,
    answerModel: 'openai/gpt-6-luna',
    supportsEmbeddings: true,
    allowPrivateNetwork: false,
    docsUrl: 'https://openrouter.ai/docs/api_reference/embeddings'
  },
  {
    provider: 'ollama',
    label: 'Ollama (own server)',
    baseUrl: 'http://localhost:11434/v1',
    embeddingModel: 'embeddinggemma',
    embeddingDimension: 768,
    answerModel: 'gpt-oss:20b',
    supportsEmbeddings: true,
    allowPrivateNetwork: true,
    docsUrl: 'https://docs.ollama.com/api/openai-compatibility'
  },
  {
    provider: 'custom',
    label: 'Custom (OpenAI-compatible)',
    baseUrl: '',
    embeddingModel: '',
    embeddingDimension: null,
    answerModel: '',
    supportsEmbeddings: true,
    allowPrivateNetwork: true,
    docsUrl: ''
  }
];

interface ConnectionFixture {
  id: string;
  name: string;
  provider: string;
  baseUrl: string;
  embeddingModel: string;
  embeddingDimension: number | null;
  answerModel: string;
  privateNetwork: boolean;
  enabled: boolean;
  hasApiKey: boolean;
  warning?: string;
}

function connection(overrides: Partial<ConnectionFixture> = {}): ConnectionFixture {
  return {
    id: 'aic-1',
    name: 'OpenAI main',
    provider: 'openai',
    baseUrl: 'https://api.openai.com/v1',
    embeddingModel: 'text-embedding-3-small',
    embeddingDimension: 1536,
    answerModel: 'gpt-6-luna',
    privateNetwork: false,
    enabled: true,
    hasApiKey: true,
    ...overrides
  };
}

function viewFromBody(body: any, id: string, existing?: ConnectionFixture): ConnectionFixture {
  const hasApiKey =
    typeof body.apiKey === 'string' && body.apiKey.trim()
      ? true
      : body.clearApiKey
        ? false
        : (existing?.hasApiKey ?? false);
  const privateNetwork = Boolean(body.privateNetwork);
  const warning =
    privateNetwork && String(body.baseUrl ?? '').toLowerCase().startsWith('http://')
      ? 'Plaintext HTTP is allowed only for a private own server; the API key and prompts cross the network unencrypted.'
      : undefined;
  return {
    id,
    name: body.name,
    provider: body.provider,
    baseUrl: body.baseUrl,
    embeddingModel: body.embeddingModel ?? '',
    embeddingDimension: body.embeddingDimension ?? null,
    answerModel: body.answerModel ?? '',
    privateNetwork,
    enabled: body.enabled ?? true,
    hasApiKey,
    ...(warning ? { warning } : {})
  };
}

function createAiMock() {
  const state = {
    connections: [] as ConnectionFixture[],
    posts: [] as any[],
    puts: [] as Array<{ id: string; body: any }>,
    deletes: [] as string[],
    draftTests: [] as any[],
    savedTests: [] as string[],
    nextId: 1,
    draftResult: null as any,
    savedResult: null as any
  };

  function defaultResult(ok = true, dimension = 3) {
    return {
      ok,
      embeddings: {
        configured: true,
        ok,
        model: 'embed-model',
        expectedDimension: dimension,
        actualDimension: ok ? dimension : dimension + 1,
        ...(ok ? {} : { code: 'dimension_mismatch', error: `embedding dimension mismatch: expected ${dimension + 1}, provider returned ${dimension}` })
      },
      answer: { configured: true, ok, model: 'answer-model', reply: 'OK', ...(ok ? {} : { code: 'auth', error: 'the provider rejected the credentials (HTTP 401)' }) },
      ...(ok ? {} : { error: 'Embeddings: mismatch; Answer: rejected' })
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
    if (path === '/api/ai/connections') {
      if (method === 'GET') {
        return json({ connections: state.connections, presets: PRESETS });
      }
      if (method === 'POST') {
        state.posts.push(body);
        const id = `aic-${state.nextId++}`;
        const created = viewFromBody(body, id);
        state.connections.push(created);
        return json({ connection: created }, 201);
      }
    }
    if (path === '/api/ai/datasets' && method === 'GET') {
      return json({
        datasets: [],
        connections: state.connections,
        ocrLanguages: [
          { code: 'eng', label: 'English', default: true },
          { code: 'ukr', label: 'Ukrainian' }
        ],
        defaults: { maxFileBytes: 52428800, ocrLanguages: ['eng'] }
      });
    }
    if (path === '/api/ai/connections/test' && method === 'POST') {
      state.draftTests.push(body);
      return json(state.draftResult ?? defaultResult());
    }
    const savedTest = /^\/api\/ai\/connections\/([^/]+)\/test$/.exec(path);
    if (savedTest && method === 'POST') {
      state.savedTests.push(savedTest[1]);
      return json(state.savedResult ?? defaultResult());
    }
    const item = /^\/api\/ai\/connections\/([^/]+)$/.exec(path);
    if (item) {
      const id = decodeURIComponent(item[1]);
      const existing = state.connections.find((c) => c.id === id);
      if (method === 'PUT') {
        state.puts.push({ id, body });
        if (!existing) return json({ error: 'no such model connection' }, 404);
        const updated = viewFromBody(body, id, existing);
        state.connections = state.connections.map((c) => (c.id === id ? updated : c));
        return json({ connection: updated });
      }
      if (method === 'DELETE') {
        state.deletes.push(id);
        state.connections = state.connections.filter((c) => c.id !== id);
        return json({ status: 'deleted' });
      }
    }
    return json({ error: `unmocked ${method} ${path}` }, 404);
  }

  async function install(page: Page) {
    await page.route('**/api/**', handle);
  }

  return { state, install };
}

async function openPage(page: Page) {
  await page.goto('/settings/ai');
  await expect(page.getByRole('heading', { name: 'Model connections' })).toBeVisible();
}

test.describe('model connections ui (mocked)', () => {
  test('the settings hub links to the model connections page', async ({ page }) => {
    const mock = createAiMock();
    await mock.install(page);
    await page.goto('/settings');
    await page.getByRole('link', { name: /Model connections/ }).click();
    await expect(page).toHaveURL(/\/settings\/ai$/);
    await expect(page.getByRole('heading', { name: 'Model connections' })).toBeVisible();
    await expect(page.getByText('No model connections yet')).toBeVisible();
    await expect(page.getByRole('heading', { name: 'Network policy' })).toBeVisible();
  });

  test('add an own-server connection with private opt-in warning and write-only key', async ({
    page
  }) => {
    const mock = createAiMock();
    await mock.install(page);
    await openPage(page);

    await page.getByRole('button', { name: 'Add connection' }).first().click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('heading', { name: 'Add model connection' })).toBeVisible();

    await dialog.getByLabel('Name').fill('Ollama LAN');
    await dialog.getByLabel('Provider preset').selectOption('ollama');
    await expect(dialog.getByLabel('Base URL')).toHaveValue('http://localhost:11434/v1');
    await expect(dialog.getByLabel('Embedding model')).toHaveValue('embeddinggemma');
    await expect(dialog.getByLabel('Embedding dimension')).toHaveValue('768');
    await expect(dialog.getByText(/Loopback is always blocked/)).toBeVisible();

    await dialog.getByLabel('Base URL').fill('http://10.20.30.50:11434/v1');
    await dialog.getByRole('checkbox', { name: /Private network/ }).check();
    await expect(dialog.getByText(/Private network egress enabled/)).toBeVisible();
    await expect(dialog.getByText(/This URL uses plaintext HTTP/)).toBeVisible();
    await expect(dialog.getByText(/other cluster addresses stay blocked/)).toBeVisible();

    await dialog.getByLabel('API key').fill('sk-ollama-secret');
    await dialog.getByRole('button', { name: 'Test connection' }).click();
    const draftResult = dialog.getByTestId('ai-draft-test-result');
    await expect(draftResult).toContainText('Connection OK');
    await expect(draftResult).toContainText('returned 3 dimensions');
    expect(mock.state.draftTests).toHaveLength(1);
    expect(mock.state.draftTests[0]).toMatchObject({
      name: 'Ollama LAN',
      provider: 'ollama',
      baseUrl: 'http://10.20.30.50:11434/v1',
      embeddingModel: 'embeddinggemma',
      embeddingDimension: 768,
      answerModel: 'gpt-oss:20b',
      privateNetwork: true,
      enabled: true,
      apiKey: 'sk-ollama-secret'
    });

    await dialog.getByRole('button', { name: 'Add connection' }).click();
    await expect(dialog).toBeHidden();
    const card = page.getByTestId('ai-connection').filter({ hasText: 'Ollama LAN' });
    await expect(card).toBeVisible();
    await expect(card).toContainText('private network');
    await expect(card).toContainText('key stored');
    await expect(card).toContainText('Plaintext HTTP is allowed only for a private own server');
    expect(await page.content()).not.toContain('sk-ollama-secret');
    expect(mock.state.posts[0].apiKey).toBe('sk-ollama-secret');
  });

  test('edit keeps the stored key masked, omits it when blank, and shows a dimension mismatch', async ({
    page
  }) => {
    const mock = createAiMock();
    mock.state.connections = [connection()];
    await mock.install(page);
    await openPage(page);

    const card = page.getByTestId('ai-connection').filter({ hasText: 'OpenAI main' });
    await expect(card).toContainText('Stored (hidden; enter a new one to replace)');
    await card.getByRole('button', { name: 'Edit' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('heading', { name: /Edit connection OpenAI main/ })).toBeVisible();
    const keyInput = dialog.getByLabel('API key');
    await expect(keyInput).toHaveValue('');
    await expect(keyInput).toHaveAttribute('placeholder', 'Stored — leave blank to keep');
    await expect(keyInput).toHaveAttribute('autocomplete', 'new-password');
    await expect(dialog.getByRole('checkbox', { name: 'Remove stored key' })).toBeVisible();

    await dialog.getByLabel('Name').fill('OpenAI renamed');
    await dialog.getByRole('button', { name: 'Save changes' }).click();
    await expect(dialog).toBeHidden();
    expect(mock.state.puts).toHaveLength(1);
    expect(mock.state.puts[0].body).toMatchObject({ name: 'OpenAI renamed' });
    expect(mock.state.puts[0].body).not.toHaveProperty('apiKey');
    await expect(
      page.getByTestId('ai-connection').filter({ hasText: 'OpenAI renamed' })
    ).toContainText('key stored');

    // A draft test on an edit reuses the stored key by passing the id with no key.
    mock.state.connections[0].id = 'aic-1';
    await page.getByRole('button', { name: 'Edit' }).click();
    await dialog.getByRole('button', { name: 'Test connection' }).click();
    await expect(dialog.getByTestId('ai-draft-test-result')).toContainText('Connection OK');
    expect(mock.state.draftTests[0].id).toBe('aic-1');
    expect(mock.state.draftTests[0]).not.toHaveProperty('apiKey');
    await dialog.getByRole('button', { name: 'Cancel' }).click();

    mock.state.savedResult = {
      ok: false,
      error: 'Embeddings: embedding dimension mismatch: expected 1536, provider returned 768',
      embeddings: {
        configured: true,
        ok: false,
        model: 'text-embedding-3-small',
        expectedDimension: 1536,
        actualDimension: 768,
        code: 'dimension_mismatch',
        error: 'embedding dimension mismatch: expected 1536, provider returned 768'
      },
      answer: { configured: false, ok: true }
    };
    const renamed = page.getByTestId('ai-connection').filter({ hasText: 'OpenAI renamed' });
    await renamed.getByRole('button', { name: 'Test connection' }).click();
    await expect(renamed.getByTestId('ai-list-test-result')).toContainText('dimension mismatch');
    await expect(renamed.getByTestId('ai-list-test-result')).toContainText('expected 1536');
    expect(mock.state.savedTests).toEqual(['aic-1']);

    // Remove stored key sends the explicit clear flag and never a key.
    await renamed.getByRole('button', { name: 'Edit' }).click();
    await dialog.getByRole('checkbox', { name: 'Remove stored key' }).check();
    await dialog.getByRole('button', { name: 'Save changes' }).click();
    await expect(dialog).toBeHidden();
    expect(mock.state.puts.at(-1)?.body).toMatchObject({ clearApiKey: true });
    expect(mock.state.puts.at(-1)?.body).not.toHaveProperty('apiKey');
    await expect(
      page.getByTestId('ai-connection').filter({ hasText: 'OpenAI renamed' })
    ).toContainText('Not set');
  });

  test('delete confirms and removes the connection', async ({ page }) => {
    const mock = createAiMock();
    mock.state.connections = [connection()];
    await mock.install(page);
    await openPage(page);

    await page.getByRole('button', { name: 'Delete' }).click();
    const confirm = page.getByRole('dialog');
    await expect(confirm.getByRole('heading', { name: 'Delete model connection' })).toBeVisible();
    await confirm.getByRole('button', { name: 'Delete', exact: true }).click();
    await expect(page.getByTestId('ai-connection')).toHaveCount(0);
    expect(mock.state.deletes).toEqual(['aic-1']);
    await expect(page.getByText('No model connections yet')).toBeVisible();
  });

  test('the page passes an automated accessibility scan', async ({ page }) => {
    const mock = createAiMock();
    mock.state.connections = [connection()];
    await mock.install(page);
    await openPage(page);
    const { default: AxeBuilder } = await import('@axe-core/playwright');
    const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
    expect(results.violations).toEqual([]);
  });
});
