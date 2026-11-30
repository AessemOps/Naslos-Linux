<script lang="ts">
  // Rotate an encrypted dataset's key (FR-ENC-10). The key never leaves the
  // API: for the raw target the API mints it into the dataset's Secret; for the
  // passphrase target the operator enters it once and it is never stored.
  import { api, ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';

  export let dataset = '';
  export let currentFormat = '';
  export let onClose: () => void;
  export let onRotated: () => void;

  let keyFormat: 'raw' | 'passphrase' = currentFormat === 'passphrase' ? 'passphrase' : 'raw';
  let passphrase = '';
  let saving = false;
  let error = '';

  async function rotate() {
    saving = true;
    error = '';
    try {
      const body: { name: string; keyformat: string; passphrase?: string } = {
        name: dataset,
        keyformat: keyFormat
      };
      if (keyFormat === 'passphrase') body.passphrase = passphrase;
      await api('/api/datasets/change-key', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body)
      });
      passphrase = '';
      onRotated();
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Key rotation failed. Check the API connection.';
    } finally {
      saving = false;
    }
  }
</script>

<Modal title="Rotate dataset key" {onClose}>
  <p class="text-sm text-gray-400">
    Generate a new wrapping key for <span class="text-naslos-link">{dataset}</span>. ZFS rewraps
    the key without re-encrypting data, so this is fast, but the old key stops working: back up the
    new key Secret afterwards.
  </p>

  <form id="rotate-key-form" on:submit|preventDefault={rotate} class="space-y-4">
    <FormField
      label="New key type"
      id="rotate-key-format"
      hint="A raw key is stored in a Kubernetes Secret. A passphrase is never stored and must be re-entered after every reboot."
    >
      <select id="rotate-key-format" bind:value={keyFormat} class="input w-full">
        <option value="raw">Raw key in a Secret (recommended)</option>
        <option value="passphrase">Passphrase (not stored)</option>
      </select>
    </FormField>

    {#if keyFormat === 'passphrase'}
      <FormField
        label="New passphrase"
        id="rotate-passphrase"
        required
        hint="At least 8 characters. It is never stored: if you forget it, the encrypted data cannot be recovered."
      >
        <input
          id="rotate-passphrase"
          type="password"
          bind:value={passphrase}
          autocomplete="new-password"
          class="input w-full"
        />
      </FormField>
    {/if}

    {#if error}
      <div role="alert" class="callout callout-bad mb-0">{error}</div>
    {/if}
  </form>

  <div slot="footer">
    <Button variant="secondary" on:click={onClose}>Cancel</Button>
    <Button
      type="submit"
      form="rotate-key-form"
      loading={saving}
      disabled={keyFormat === 'passphrase' && passphrase.length < 8}
    >
      Rotate key
    </Button>
  </div>
</Modal>
