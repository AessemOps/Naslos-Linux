<script lang="ts">
  import { createEventDispatcher } from 'svelte';
  import NtfyChannel from '../notifications/NtfyChannel.svelte';
  import SmtpChannel from '../notifications/SmtpChannel.svelte';
  import StepActions from './StepActions.svelte';

  type Channel = 'email' | 'ntfy';

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void }>();

  let channel: Channel = 'email';
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Choose how Naslos should let you know when a disk fails, a pool needs attention or a backup
    fails. You can test the channel right here, or set up more channels later.
  </p>

  <fieldset class="mb-5">
    <legend class="label">How should alerts reach you?</legend>
    <div class="grid gap-2 sm:grid-cols-2">
      <label
        class="flex cursor-pointer items-start gap-3 rounded-lg border p-3 {channel === 'email'
          ? 'border-naslos-accent bg-naslos-primary/10'
          : 'border-naslos-border'}"
      >
        <input type="radio" name="setup-alert-channel" value="email" bind:group={channel} class="mt-1" />
        <span>
          <span class="block text-sm font-medium">Email</span>
          <span class="block text-xs text-gray-400">Send alerts through your own SMTP relay.</span>
        </span>
      </label>
      <label
        class="flex cursor-pointer items-start gap-3 rounded-lg border p-3 {channel === 'ntfy'
          ? 'border-naslos-accent bg-naslos-primary/10'
          : 'border-naslos-border'}"
      >
        <input type="radio" name="setup-alert-channel" value="ntfy" bind:group={channel} class="mt-1" />
        <span>
          <span class="block text-sm font-medium">ntfy push</span>
          <span class="block text-xs text-gray-400">Push notifications to the ntfy app.</span>
        </span>
      </label>
    </div>
  </fieldset>

  {#if channel === 'email'}
    <SmtpChannel />
  {:else}
    <NtfyChannel />
  {/if}

  <p class="mt-3 text-xs text-gray-500">
    More channels and the event list are in
    <a class="text-naslos-link underline" href="/notifications">Notifications</a>.
  </p>

  <StepActions
    skippable
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>
