<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import Button from '../Button.svelte';
  import FormField from '../FormField.svelte';
  import StepActions from './StepActions.svelte';

  interface UserView {
    uid?: string;
    displayName?: string;
    email?: string;
  }

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void; working: boolean }>();

  let users: UserView[] = [];
  let usersError = '';
  let uid = '';
  let firstName = '';
  let lastName = '';
  let displayName = '';
  let email = '';
  let password = '';
  let saving = false;
  let formError = '';
  let notice = '';

  async function loadUsers(): Promise<boolean> {
    usersError = '';
    try {
      const data = await api<UserView[]>('/api/users');
      users = Array.isArray(data) ? data : [];
      return true;
    } catch (e) {
      users = [];
      usersError = e instanceof ApiError ? e.message : 'Could not load the household accounts.';
      return false;
    }
  }

  async function addPerson() {
    if (saving) return;
    formError = '';
    notice = '';
    if (!uid.trim()) {
      formError = 'Enter a username.';
      return;
    }
    if (!lastName.trim()) {
      formError = 'Enter a last name.';
      return;
    }
    if (!password) {
      formError = 'Enter a password.';
      return;
    }
    saving = true;
    dispatch('working', true);
    try {
      await api('/api/users', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          uid: uid.trim(),
          displayName: displayName.trim() || [firstName.trim(), lastName.trim()].filter(Boolean).join(' '),
          firstName: firstName.trim(),
          lastName: lastName.trim(),
          email: email.trim(),
          password,
          groups: ['naslos_users']
        })
      });
      notice = `${uid.trim()} can now sign in and use the household folders.`;
      uid = '';
      firstName = '';
      lastName = '';
      displayName = '';
      email = '';
      password = '';
      await loadUsers();
    } catch (e) {
      const message =
        e instanceof ApiError
          ? e.message
          : 'Could not add this person. Check the API connection.';
      const base = `Could not add this person: ${message}`;
      formError = base;
      const refreshed = await loadUsers();
      formError = `${base} (the account may have been created; the list ${
        refreshed ? 'was refreshed' : 'could not be refreshed'
      }).`;
    } finally {
      saving = false;
      dispatch('working', false);
    }
  }

  onMount(() => {
    void loadUsers();
  });
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Add the people in your household. Each person gets one account for the web interface and the
    file shares; the standard household group can use the folders you create.
  </p>

  {#if formError}
    <div role="alert" class="callout callout-bad mb-4">{formError}</div>
  {/if}
  {#if notice}
    <div role="status" class="callout callout-ok mb-4">{notice}</div>
  {/if}

  <form class="space-y-4" on:submit|preventDefault={addPerson}>
    <div class="grid gap-4 sm:grid-cols-2">
      <FormField label="Username" id="setup-person-uid" required>
        <input
          id="setup-person-uid"
          type="text"
          class="input w-full"
          autocomplete="off"
          spellcheck="false"
          bind:value={uid}
        />
      </FormField>
      <FormField label="Display name" id="setup-person-display">
        <input
          id="setup-person-display"
          type="text"
          class="input w-full"
          autocomplete="off"
          bind:value={displayName}
        />
      </FormField>
      <FormField label="First name" id="setup-person-first">
        <input
          id="setup-person-first"
          type="text"
          class="input w-full"
          autocomplete="off"
          bind:value={firstName}
        />
      </FormField>
      <FormField label="Last name" id="setup-person-last" required>
        <input
          id="setup-person-last"
          type="text"
          class="input w-full"
          autocomplete="off"
          bind:value={lastName}
        />
      </FormField>
      <FormField label="Email" id="setup-person-email">
        <input
          id="setup-person-email"
          type="email"
          class="input w-full"
          autocomplete="off"
          bind:value={email}
        />
      </FormField>
      <FormField
        label="Password"
        id="setup-person-password"
        required
        hint="Used for both web sign-in and file shares."
      >
        <input
          id="setup-person-password"
          type="password"
          class="input w-full"
          autocomplete="new-password"
          bind:value={password}
        />
      </FormField>
    </div>
    <div>
      <Button type="submit" loading={saving} disabled={saving}>Add person</Button>
    </div>
  </form>

  <section class="mt-6" aria-labelledby="setup-people-existing">
    <h3 id="setup-people-existing" class="text-base font-bold">People who can sign in</h3>
    {#if usersError}
      <p class="mt-1 text-sm text-red-300" role="alert">{usersError}</p>
    {:else if users.length === 0}
      <p class="mt-1 text-sm text-gray-400">No household accounts exist yet.</p>
    {:else}
      <ul class="mt-2 space-y-1 text-sm">
        {#each users as user, index (user.uid ?? `${user.displayName ?? 'user'}-${index}`)}
          <li class="flex flex-wrap justify-between gap-2 rounded border border-naslos-border px-3 py-2">
            <span class="font-medium">{user.displayName || user.uid}</span>
            {#if user.uid}<span class="font-mono text-xs text-gray-500">{user.uid}</span>{/if}
          </li>
        {/each}
      </ul>
    {/if}
  </section>

  <StepActions
    skippable
    busy={saving}
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>
