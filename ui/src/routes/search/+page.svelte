<script lang="ts">
  import PageHeader from '$lib/components/PageHeader.svelte';
</script>

<div class="mx-auto max-w-4xl">
  <PageHeader
    title="Search"
    subtitle="Search files across the datasets you can read."
  />
  <section class="card max-w-2xl" aria-labelledby="search-status-title">
    <h2 id="search-status-title" class="mb-2 text-lg font-bold">Search is not enabled yet</h2>
    <p class="text-sm text-gray-400">
      Search across datasets becomes available once an administrator enables indexing for a
      dataset. You can still browse and preview your files from
      <a class="text-naslos-link hover:underline" href="/files">Files</a>.
    </p>
  </section>
</div>
