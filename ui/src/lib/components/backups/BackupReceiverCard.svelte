<script lang="ts">
  import { createEventDispatcher } from 'svelte';
  import { api } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import DataTable from '$lib/components/DataTable.svelte';
  import ErrorState from '$lib/components/ErrorState.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { formatBytes } from '$lib/format';
  import { confirmAction } from '$lib/stores/confirm';
  import { isAdmin } from '$lib/stores/shell';
  import type { ReceiverStatus } from './types';

  export let receiver: ReceiverStatus | null = null;
  export let missing = false;
  export let error = '';

  const dispatch = createEventDispatcher<{ retry: void }>();

  let showAddPeer = false;
  let peerName = '';
  let peerPublicKey = '';
  let peerAllowedSources = '';
  let peerQuotaGiB = '';
  let busy = false;
  let actionMessage = '';
  let actionError = '';

  async function addPeer() {
    if (!peerName.trim() || !peerPublicKey.trim()) {
      actionError = 'Peer name and public key are required.';
      return;
    }
    busy = true;
    actionError = '';
    actionMessage = '';
    try {
      const allowedSources = peerAllowedSources
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      const quotaGiB = Number(peerQuotaGiB);
      const quotaBytes =
        peerQuotaGiB.trim() && Number.isFinite(quotaGiB) && quotaGiB > 0
          ? Math.round(quotaGiB * 1024 ** 3)
          : 0;
      await api('/api/buddy/peers', {
        method: 'POST',
        body: JSON.stringify({
          name: peerName.trim(),
          publicKey: peerPublicKey.trim(),
          allowedSources,
          quotaBytes,
          enabled: true
        })
      });
      actionMessage = `Authorized peer "${peerName.trim()}".`;
      peerName = '';
      peerPublicKey = '';
      peerAllowedSources = '';
      peerQuotaGiB = '';
      showAddPeer = false;
      dispatch('retry');
    } catch (e) {
      actionError = e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }

  async function revokePeer(name: string) {
    const ok = await confirmAction({
      title: `Revoke peer "${name}"?`,
      message: `This immediately blocks "${name}" from pushing or pulling backups from this receiver. Stored ciphertext chains remain on disk until pruned.`,
      confirmLabel: 'Revoke peer',
      tone: 'danger'
    });
    if (!ok) return;
    busy = true;
    actionError = '';
    actionMessage = '';
    try {
      await api(`/api/buddy/peers?name=${encodeURIComponent(name)}`, { method: 'DELETE' });
      actionMessage = `Revoked peer "${name}".`;
      dispatch('retry');
    } catch (e) {
      actionError = e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }
</script>

<div class="card">
  <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
    <h2 class="text-lg font-bold">This buddy receives</h2>
    {#if receiver && $isAdmin}
      <Button
        variant="secondary"
        size="sm"
        on:click={() => {
          showAddPeer = !showAddPeer;
          actionError = '';
        }}
      >
        {showAddPeer ? 'Cancel' : 'Authorize peer'}
      </Button>
    {/if}
  </div>

  {#if actionError}
    <div class="callout callout-bad mb-3" role="alert">
      <p class="text-sm">{actionError}</p>
    </div>
  {:else if actionMessage}
    <div class="callout callout-ok mb-3" role="status">
      <p class="text-sm">{actionMessage}</p>
    </div>
  {/if}

  {#if error}
    <ErrorState message={error} retry={() => dispatch('retry')} />
  {:else if missing}
    <p class="text-sm text-gray-400">
      Buddy Backup receive is not configured on this instance. Choose a mounted,
      unencrypted dataset in <strong>Receive settings</strong> above; the API
      validates it through the agent.
    </p>
  {:else if receiver}
    <p class="text-sm text-gray-400">
      Free: {formatBytes(receiver.freeBytes)} · Stored: {formatBytes(receiver.usedBytes)}
      {#if receiver.enrollmentOpen}
        <span class="badge badge-ok ml-2">enrollment open</span>
      {/if}
    </p>

    {#if showAddPeer && $isAdmin}
      <form
        class="mt-3 space-y-3 rounded-lg border border-naslos-border bg-naslos-dark/60 p-3"
        on:submit|preventDefault={addPeer}
      >
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <label class="label" for="peer-name">Peer name</label>
            <input
              id="peer-name"
              class="input w-full"
              type="text"
              placeholder="e.g. offsite-nas"
              bind:value={peerName}
              required
            />
          </div>
          <div>
            <label class="label" for="peer-quota">Quota (GiB, optional)</label>
            <input
              id="peer-quota"
              class="input w-full"
              type="number"
              min="0"
              step="1"
              placeholder="0 = unlimited"
              bind:value={peerQuotaGiB}
            />
          </div>
        </div>
        <div>
          <label class="label" for="peer-pubkey">Ed25519 Public Key</label>
          <input
            id="peer-pubkey"
            class="input w-full font-mono text-xs"
            type="text"
            placeholder="Base64 or hex public key from the sender's Buddy identity"
            bind:value={peerPublicKey}
            required
          />
        </div>
        <div>
          <label class="label" for="peer-sources">Allowed sources (comma-separated, optional)</label>
          <input
            id="peer-sources"
            class="input w-full font-mono text-xs"
            type="text"
            placeholder="Leave empty to allow all sources from this peer"
            bind:value={peerAllowedSources}
          />
        </div>
        <div class="flex justify-end gap-2">
          <Button variant="primary" size="sm" type="submit" disabled={busy}>
            {busy ? 'Saving…' : 'Save peer'}
          </Button>
        </div>
      </form>
    {/if}

    <h3 class="mb-1 mt-3 text-sm font-bold">Peers</h3>
    {#if receiver.peers.length === 0}
      <p class="text-sm text-gray-500">No peers authorized.</p>
    {:else}
      <DataTable label="Authorized backup peers">
        <table class="w-full">
          <thead>
            <tr>
              <th scope="col">Peer</th>
              <th scope="col">Fingerprint</th>
              <th scope="col">Status</th>
              {#if $isAdmin}
                <th scope="col" class="text-right">Actions</th>
              {/if}
            </tr>
          </thead>
          <tbody>
            {#each receiver.peers as peer (peer.name)}
              <tr>
                <td class="truncate" title={peer.name}>{peer.name}</td>
                <td class="truncate font-mono text-gray-400" title={peer.fingerprint}>{peer.fingerprint}</td>
                <td>
                  <StatusBadge
                    tone={peer.enabled ? 'ok' : ''}
                    label={peer.enabled ? 'enabled' : 'disabled'}
                  />
                </td>
                {#if $isAdmin}
                  <td class="text-right">
                    <Button
                      variant="danger"
                      size="sm"
                      disabled={busy}
                      on:click={() => revokePeer(peer.name)}
                    >
                      Revoke
                    </Button>
                  </td>
                {/if}
              </tr>
            {/each}
          </tbody>
        </table>
      </DataTable>
    {/if}
    <h3 class="mb-1 mt-3 text-sm font-bold">Stored backups</h3>
    {#if receiver.backups.length === 0}
      <p class="text-sm text-gray-500">Nothing stored yet.</p>
    {:else}
      <DataTable label="Backup chains stored on this receiver">
        <table class="w-full">
          <thead>
            <tr>
              <th scope="col">Source</th>
              <th scope="col">Chain</th>
              <th scope="col" class="text-right">Stored</th>
            </tr>
          </thead>
          <tbody>
            {#each receiver.backups as backup (backup.source + backup.chain)}
              <tr>
                <td class="truncate font-mono" title={backup.source}>{backup.source}</td>
                <td class="truncate font-mono" title={backup.chain}>{backup.chain}</td>
                <td class="text-right font-mono">{formatBytes(backup.storedBytes ?? 0)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </DataTable>
    {/if}
  {:else}
    <p class="text-sm text-gray-500">Receiver status is unavailable.</p>
  {/if}
</div>
