<script lang="ts">
  import { createEventDispatcher } from 'svelte';
  import Icon from '../Icon.svelte';
  import StepActions from './StepActions.svelte';

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void }>();
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    A backup keeps a second copy of your files somewhere else. You can set up Buddy or cloud
    backup now from its page, or skip this step and do it later.
  </p>

  <div class="grid gap-4 sm:grid-cols-2">
    <section class="card" aria-labelledby="setup-backup-buddy">
      <div class="flex items-center gap-2">
        <Icon name="cloud" size={20} />
        <h3 id="setup-backup-buddy" class="text-lg font-bold">Buddy backup</h3>
      </div>
      <p class="mt-2 text-sm text-gray-400">
        Copy your data to another Naslos node you trust. The other node only ever sees encrypted
        backups.
      </p>
      <div class="mt-4">
        <a class="btn btn-secondary btn-sm" href="/backups">Open Buddy backup</a>
      </div>
    </section>

    <section class="card" aria-labelledby="setup-backup-cloud">
      <div class="flex items-center gap-2">
        <Icon name="cloud" size={20} />
        <h3 id="setup-backup-cloud" class="text-lg font-bold">Cloud backup</h3>
      </div>
      <p class="mt-2 text-sm text-gray-400">
        Send encrypted backups to Backblaze B2, Amazon S3, Cloudflare R2 or MinIO.
      </p>
      <div class="mt-4">
        <a class="btn btn-secondary btn-sm" href="/backups/cloud">Open cloud backup</a>
      </div>
    </section>
  </div>

  <StepActions
    skippable
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>
