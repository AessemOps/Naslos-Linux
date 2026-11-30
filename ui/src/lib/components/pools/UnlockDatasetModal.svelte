<script lang="ts">
  // One-time passphrase entry for a passphrase-keyed dataset (FR-ENC-05).
  // The passphrase is forwarded once to the API and never stored in the
  // browser beyond this request; a reboot requires re-entry and a lost
  // passphrase is unrecoverable.
  import { api, ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Modal from '$lib/components/Modal.svelte';

  export let dataset = '';
  export let onClose: () => void;
  export let onUnlocked: () => void;

  let passphrase = '';
  let saving = false;
  let error = '';

  async function unlock() {
    saving = true;
    error = '';
    try {
      await api('/api/datasets/unlock', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: dataset, passphrase })
      });
      passphrase = '';
      onUnlocked();
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Unlock failed. Check the API connection.';
    } finally {
      saving = false;
    }
  }
</script>

<Modal title="Unlock dataset" {onClose}>
  <p class="text-sm text-gray-400">
    <span class="text-naslos-link">{dataset}</span> is keyed by a passphrase. Enter it to load the
    key for this boot only. It is never stored by Naslos and must be re-entered after every reboot.
  </p>

  <form id="unlock-dataset-form" on:submit|preventDefault={unlock} class="space-y-4">
    <FormField
      label="Passphrase"
      id="unlock-passphrase"
      required
      hint="A forgotten passphrase cannot be recovered: the encrypted data stays unreadable."
    >
      <input
        id="unlock-passphrase"
        type="password"
        bind:value={passphrase}
        autocomplete="current-password"
        class="input w-full"
        required
      />
    </FormField>

    {#if error}
      <div role="alert" class="callout callout-bad mb-0">{error}</div>
    {/if}
  </form>

  <div slot="footer">
    <Button variant="secondary" on:click={onClose}>Cancel</Button>
    <Button type="submit" form="unlock-dataset-form" loading={saving} disabled={!passphrase}>
      Unlock
    </Button>
  </div>
</Modal>
