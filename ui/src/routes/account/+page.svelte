<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';

  interface Me {
    username: string;
    groups: string;
    email: string;
    displayName: string;
  }

  let me: Me | null = null;
  let currentPassword = '';
  let newPassword = '';
  let confirmPassword = '';
  let saving = false;
  let error = '';
  let success = '';

  // The uid is never editable: the API takes it from the trusted proxy header.
  // Showing it here only reassures the user which account is being changed.
  onMount(async () => {
    try {
      me = await api<Me>('/api/auth/me');
    } catch {
      me = null;
    }
  });

  async function submit() {
    error = '';
    success = '';
    if (!currentPassword) {
      error = 'Enter your current password.';
      return;
    }
    if (!newPassword) {
      error = 'Enter a new password.';
      return;
    }
    if (newPassword !== confirmPassword) {
      error = 'The new passwords do not match.';
      return;
    }
    saving = true;
    try {
      await api('/api/account/password', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          currentPassword,
          newPassword
        })
      });
      currentPassword = '';
      newPassword = '';
      confirmPassword = '';
      success =
        'Password changed. Use the new password the next time you sign in and for file shares.';
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      saving = false;
    }
  }
</script>

<div class="mx-auto max-w-3xl">
  <PageHeader
    title="Account"
    subtitle="Manage your own password and sign-in security."
    breadcrumbs={[{ label: 'Account' }]}
  />

  <section class="card mb-6" aria-labelledby="account-identity">
    <h2 id="account-identity" class="mb-3 text-lg font-bold">Your account</h2>
    {#if me}
      <dl class="grid gap-3 sm:grid-cols-2">
        <div>
          <dt class="label">Username</dt>
          <dd class="font-mono">{me.username}</dd>
        </div>
        <div>
          <dt class="label">Groups</dt>
          <dd class="text-gray-300">{me.groups || '—'}</dd>
        </div>
        {#if me.email}
          <div>
            <dt class="label">Email</dt>
            <dd class="text-gray-300">{me.email}</dd>
          </div>
        {/if}
      </dl>
    {:else}
      <p class="text-sm text-gray-400">Your identity is read from the trusted sign-in headers.</p>
    {/if}
  </section>

  <section class="card mb-6" aria-labelledby="account-password">
    <h2 id="account-password" class="mb-1 text-lg font-bold">Change password</h2>
    <p class="mb-4 text-sm text-gray-400">
      One password grants access to the web interface and file shares. Changing it takes a moment
      to reach SMB; clients already connected keep the old password until they reconnect.
    </p>

    {#if error}
      <div role="alert" class="callout callout-bad">{error}</div>
    {/if}
    {#if success}
      <div role="status" class="callout callout-ok">{success}</div>
    {/if}

    <form on:submit|preventDefault={submit} class="space-y-4">
      <div>
        <label class="label" for="current-password">Current password</label>
        <input
          id="current-password"
          class="input w-full"
          type="password"
          autocomplete="current-password"
          bind:value={currentPassword}
          disabled={saving}
        />
      </div>
      <div>
        <label class="label" for="new-password">New password</label>
        <input
          id="new-password"
          class="input w-full"
          type="password"
          autocomplete="new-password"
          minlength="8"
          bind:value={newPassword}
          disabled={saving}
        />
      </div>
      <div>
        <label class="label" for="confirm-password">Confirm new password</label>
        <input
          id="confirm-password"
          class="input w-full"
          type="password"
          autocomplete="new-password"
          minlength="8"
          bind:value={confirmPassword}
          disabled={saving}
        />
      </div>
      <Button type="submit" loading={saving} disabled={saving}>Change password</Button>
    </form>
  </section>

  <section class="card" aria-labelledby="account-2fa">
    <h2 id="account-2fa" class="mb-1 text-lg font-bold">Two-factor authentication</h2>
    <p class="mb-4 text-sm text-gray-400">
      Add a time-based one-time password (TOTP) app or a WebAuthn passkey/security key in the
      Authelia portal. Administrators are prompted on every sign-in; other accounts can enrol
      voluntarily.
    </p>
    <a class="btn btn-secondary" href="/authelia/" data-sveltekit-reload>
      Open the 2FA registration portal
    </a>
  </section>
</div>
