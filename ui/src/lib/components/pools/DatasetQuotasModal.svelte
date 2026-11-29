<script lang="ts">
  // Per-user and per-group ZFS quotas for one dataset (FR-QUO). The agent has
  // no NSS/LDAP resolution, so the API resolves the directory name the operator
  // picks to a numeric uid/gid and shows it back; this modal only ever sends a
  // name and a human size.
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import { formatBytes } from '$lib/format';
  import { confirmAction } from '$lib/stores/confirm';

  type Space = 'user' | 'group';

  interface QuotaRow {
    id: number;
    name: string;
    known: boolean;
    usedBytes: number;
    quotaBytes: number | null;
    used: string;
    quota: string | null;
  }

  interface QuotasResponse {
    dataset: string;
    users: QuotaRow[];
    groups: QuotaRow[];
  }

  interface Directory {
    uid?: string;
    cn?: string;
  }

  export let dataset = '';
  export let onClose: () => void;

  let space: Space = 'user';
  let quotas: QuotasResponse = { dataset, users: [], groups: [] };
  let directoryNames: Record<Space, string[]> = { user: [], group: [] };
  let loading = true;
  let error = '';
  let busy = '';
  let name = '';
  let size = '';
  let formError = '';

  // The dataset travels in the query: a second catch-all path would be
  // shadowed by the owner router's `/api/{*rest}` fallback.
  $: datasetParam = encodeURIComponent(dataset);
  $: path = `/api/datasets/quotas?dataset=${datasetParam}`;
  $: rows = space === 'user' ? quotas.users : quotas.groups;

  function message(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  async function load() {
    loading = true;
    error = '';
    try {
      quotas = await api<QuotasResponse>(path);
    } catch (e) {
      error = message(e, 'Could not load quotas. Check the API connection.');
    } finally {
      loading = false;
    }
  }

  // The directory lists are optional: a failed fetch leaves the name fields as
  // free text (the API still validates the name) instead of blocking the page.
  async function loadDirectory() {
    try {
      const [users, groups] = await Promise.all([
        api<Directory[]>('/api/users'),
        api<Directory[]>('/api/groups')
      ]);
      directoryNames = {
        user: users.map((u) => u.uid ?? '').filter(Boolean).sort(),
        group: groups.map((g) => g.cn ?? '').filter(Boolean).sort()
      };
    } catch {
      directoryNames = { user: [], group: [] };
    }
  }

  async function setQuota() {
    formError = '';
    if (!name.trim()) {
      formError = `Choose a ${space}.`;
      return;
    }
    if (!size.trim()) {
      formError = 'Enter a size such as 10G.';
      return;
    }
    busy = 'set';
    try {
      await api(path, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dataset, kind: space, name: name.trim(), size: size.trim() })
      });
      name = '';
      size = '';
      await load();
    } catch (e) {
      formError = message(e, 'Could not set the quota.');
    } finally {
      busy = '';
    }
  }

  async function clearQuota(row: QuotaRow) {
    if (
      !(await confirmAction({
        title: `Clear ${space} quota`,
        message: `Clear the quota for ${row.name} on ${dataset}? Its existing data is kept; new writes are no longer limited.`,
        confirmLabel: 'Clear quota',
        tone: 'danger'
      }))
    ) {
      return;
    }
    formError = '';
    busy = `${space}:${row.id}`;
    try {
      // Clear by numeric id: it also works for an id the directory no longer
      // has, so a stale quota can always be removed.
      await api(`${path}&kind=${space}&id=${row.id}`, { method: 'DELETE' });
      await load();
    } catch (e) {
      formError = message(e, 'Could not clear the quota.');
    } finally {
      busy = '';
    }
  }

  onMount(() => {
    void load();
    void loadDirectory();
  });
</script>

<Modal title={`Quotas for ${dataset}`} size="lg" {onClose}>
  <p class="text-sm text-gray-400">
    A quota limits how much a single directory user or group can store in this dataset. Usage is
    read from ZFS by numeric id; clearing a quota keeps the data.
  </p>

  <div class="mt-4 flex gap-2">
    <Button
      variant={space === 'user' ? 'primary' : 'secondary'}
      size="sm"
      on:click={() => {
        space = 'user';
        name = '';
        formError = '';
      }}
    >
      Users
    </Button>
    <Button
      variant={space === 'group' ? 'primary' : 'secondary'}
      size="sm"
      on:click={() => {
        space = 'group';
        name = '';
        formError = '';
      }}
    >
      Groups
    </Button>
  </div>

  {#if error}
    <p role="alert" class="mt-3 text-sm text-red-300">{error}</p>
  {:else if loading}
    <p class="mt-3 text-sm text-gray-400">Loading quotas…</p>
  {:else if rows.length === 0}
    <p class="mt-3 text-sm text-gray-400">
      No {space} usage recorded on this dataset yet. A quota appears here once the {space} writes
      data.
    </p>
  {:else}
    <div class="mt-3 space-y-2">
      {#each rows as row (row.id)}
        <div class="flex flex-wrap items-center justify-between gap-3 rounded-lg bg-naslos-dark p-3">
          <div class="min-w-0">
            <div class="flex flex-wrap items-center gap-2 font-medium">
              <span class="truncate">{row.name}</span>
              {#if !row.known}
                <span class="badge badge-warn" title="This id is no longer in the directory">
                  unknown id
                </span>
              {/if}
              <span class="font-mono text-xs text-gray-500">id {row.id}</span>
            </div>
            <div class="font-mono text-xs text-gray-400">
              {row.used || formatBytes(row.usedBytes)} used · quota
              {row.quota ?? 'none'}
            </div>
          </div>
          {#if row.quotaBytes !== null}
            <Button
              variant="danger"
              size="sm"
              loading={busy === `${space}:${row.id}`}
              on:click={() => clearQuota(row)}
            >
              Clear quota
            </Button>
          {:else}
            <span class="text-xs text-gray-500">No quota</span>
          {/if}
        </div>
      {/each}
    </div>
  {/if}

  <form on:submit|preventDefault={setQuota} class="mt-5 space-y-3 border-t border-naslos-border pt-4">
    <h3 class="font-bold">Set a {space} quota</h3>
    <div class="grid gap-3 sm:grid-cols-2">
      <FormField label={space === 'user' ? 'User' : 'Group'} id="quota-name" required>
        <input
          id="quota-name"
          class="input w-full"
          list="quota-directory"
          bind:value={name}
          placeholder={space === 'user' ? 'alice' : 'naslos_users'}
        />
        <datalist id="quota-directory">
          {#each directoryNames[space] as entry}
            <option value={entry}></option>
          {/each}
        </datalist>
      </FormField>
      <FormField label="Quota" id="quota-size" required hint="Binary size, e.g. 10G or 512M.">
        <input id="quota-size" class="input w-full" bind:value={size} placeholder="10G" />
      </FormField>
    </div>
    {#if formError}
      <div role="alert" class="callout callout-bad mb-0">{formError}</div>
    {/if}
    <div class="flex justify-end">
      <Button type="submit" loading={busy === 'set'} disabled={!name.trim() || !size.trim()}>
        Set quota
      </Button>
    </div>
  </form>

  <div slot="footer">
    <Button variant="secondary" on:click={onClose}>Close</Button>
  </div>
</Modal>
