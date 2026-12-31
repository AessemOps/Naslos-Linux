<script lang="ts">
  import { ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import { createShareLink, type FileRoot, type ShareLink } from '$lib/files/api';

  export let roots: FileRoot[];
  export let initialDataset = '';
  export let initialPath = '';
  export let onCreated: (result: { link: ShareLink; url: string }) => void = () => {};
  export let onClose: () => void = () => {};

  let dataset = initialDataset || roots.find((root) => !root.locked)?.dataset || '';
  let path = initialPath;
  let expiresInDays: number | null = 7;
  let password = '';
  let maxDownloads: number | null = null;
  let error = '';
  let saving = false;

  $: availableRoots = roots.filter((root) => !root.locked);

  async function submit() {
    error = '';
    if (!dataset) {
      error = 'Choose a dataset.';
      return;
    }
    const days = expiresInDays === null ? NaN : Number(expiresInDays);
    if (!Number.isFinite(days) || days < 1 || Math.floor(days) !== days) {
      error = 'Enter a whole number of days (at least 1).';
      return;
    }
    const rawLimit = maxDownloads;
    const hasLimit = rawLimit !== null && String(rawLimit).trim() !== '';
    const limit = hasLimit ? Number(rawLimit) : undefined;
    if (limit !== undefined && (!Number.isFinite(limit) || limit < 1 || Math.floor(limit) !== limit)) {
      error = 'Enter a whole download limit of at least 1, or leave it empty.';
      return;
    }
    saving = true;
    try {
      const result = await createShareLink({
        dataset,
        path: path.trim(),
        expiresInDays: days,
        ...(password ? { password } : {}),
        ...(limit !== undefined ? { maxDownloads: limit } : {})
      });
      onCreated(result);
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Could not create the share link.';
    } finally {
      saving = false;
    }
  }
</script>

<Modal title="New share link" size="md" onClose={onClose}>
  <p class="text-sm text-gray-400">
    A share link is a download-only URL for one file or folder. The URL is shown once; a lost
    link must be replaced with a new one.
  </p>
  {#if error}
    <div role="alert" class="callout callout-bad">{error}</div>
  {/if}
  <form class="space-y-4" on:submit|preventDefault={submit}>
    <FormField label="Dataset" id="link-dataset" required>
      <select id="link-dataset" class="input w-full" bind:value={dataset} disabled={saving}>
        {#if availableRoots.length === 0}
          <option value="">No readable dataset</option>
        {/if}
        {#each availableRoots as root (root.dataset)}
          <option value={root.dataset}>{root.datasetName || root.name}</option>
        {/each}
      </select>
    </FormField>
    <FormField
      label="Path"
      id="link-path"
      hint="Relative to the dataset root. Leave empty to share the dataset root."
    >
      <input
        id="link-path"
        class="input w-full font-mono"
        autocomplete="off"
        spellcheck="false"
        bind:value={path}
        disabled={saving}
        placeholder="folder/file.pdf"
      />
    </FormField>
    <FormField
      label="Expires in days"
      id="link-expiry"
      required
      hint="Defaults to 7 days; the server enforces the admin maximum."
    >
      <input
        id="link-expiry"
        class="input w-full"
        type="number"
        min="1"
        step="1"
        bind:value={expiresInDays}
        disabled={saving}
      />
    </FormField>
    <FormField label="Password (optional)" id="link-password" hint="Required before download (at least 4 characters).">
      <input
        id="link-password"
        class="input w-full"
        type="password"
        minlength="4"
        autocomplete="new-password"
        bind:value={password}
        disabled={saving}
      />
    </FormField>
    <FormField
      label="Download limit (optional)"
      id="link-limit"
      hint="Leave empty for unlimited downloads."
    >
      <input
        id="link-limit"
        class="input w-full"
        type="number"
        min="1"
        step="1"
        bind:value={maxDownloads}
        disabled={saving}
      />
    </FormField>
    <div class="flex justify-end gap-2">
      <Button variant="secondary" on:click={onClose} disabled={saving}>Cancel</Button>
      <Button type="submit" loading={saving} disabled={saving}>Create link</Button>
    </div>
  </form>
</Modal>
