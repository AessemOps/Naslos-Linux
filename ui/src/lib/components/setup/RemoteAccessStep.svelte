<script lang="ts">
  import { createEventDispatcher } from 'svelte';
  import RemoteAccessFlow from '../RemoteAccessFlow.svelte';
  import StepActions from './StepActions.svelte';

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void }>();
</script>

<div>
  <RemoteAccessFlow />
  <StepActions
    skippable
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>
