<script lang="ts">
  import { onMount } from 'svelte';
  import { page } from '$app/state';
  import { ApiError } from '$lib/api';
  import AsyncState from '$lib/components/AsyncState.svelte';
  import Button from '$lib/components/Button.svelte';
  import DataTable from '$lib/components/DataTable.svelte';
  import EmptyState from '$lib/components/EmptyState.svelte';
  import ErrorState from '$lib/components/ErrorState.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import LoadingState from '$lib/components/LoadingState.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import FileLinkModal from '$lib/components/files/FileLinkModal.svelte';
  import FilePreviewModal from '$lib/components/files/FilePreviewModal.svelte';
  import FileUploadQueue from '$lib/components/files/FileUploadQueue.svelte';
  import ShareLinksAdmin from '$lib/components/files/ShareLinksAdmin.svelte';
  import { isAdmin } from '$lib/stores/shell';
  import { confirmAction } from '$lib/stores/confirm';
  import {
    baseName,
    copyEntry,
    createShareLink,
    deleteEntry,
    downloadUrl,
    emptyTrash,
    entryIcon,
    getFileJob,
    joinPath,
    listFiles,
    listRoots,
    listShareLinks,
    listTrash,
    mkdir,
    moveEntry,
    renameEntry,
    restoreTrashItem,
    revokeShareLink,
    type FileEntry,
    type FileJob,
    type FileRoot,
    type FileTrashItem,
    type ShareLink
  } from '$lib/files/api';
  import { enqueueUploads, restoreUploadQueue } from '$lib/files/uploadQueue';
  import { fmtTime, formatBytes } from '$lib/format';

  type Tab = 'browser' | 'trash' | 'links';
  type TransferMode = 'move' | 'copy';

  interface Crumb {
    name: string;
    path: string;
  }

  let activeTab: Tab = 'browser';
  let roots: FileRoot[] = [];
  let rootsLoading = true;
  let rootsError = '';
  let selectedDataset = '';
  let currentPath = '';
  let entries: FileEntry[] = [];
  let listLoading = false;
  let listLoadingMore = false;
  let listError = '';
  let listTotal = 0;
  let listSeq = 0;
  const LIST_LIMIT = 100;
  let selected = new Set<string>();
  let view: 'table' | 'grid' = 'table';
  let actionError = '';
  let actionSuccess = '';
  let busy = '';

  let dragging = false;
  let dragDepth = 0;
  let uploadInput: HTMLInputElement;
  let listRegion: HTMLDivElement;

  let previewEntry: FileEntry | null = null;

  let newFolderOpen = false;
  let newFolderName = '';
  let newFolderError = '';
  let newFolderSaving = false;

  let renameTarget: FileEntry | null = null;
  let renameName = '';
  let renameError = '';
  let renameSaving = false;

  let transferMode: TransferMode | null = null;
  let transferDataset = '';
  let transferPath = '';
  let transferError = '';
  let transferSaving = false;

  let linkModalOpen = false;
  let linkInitialDataset = '';
  let linkInitialPath = '';

  let trash: FileTrashItem[] = [];
  let trashLoading = false;
  let trashLoaded = false;
  let trashError = '';
  let trashActionError = '';
  let trashActionSuccess = '';
  let trashBusyId = '';
  let emptyingTrash = false;

  let links: ShareLink[] = [];
  let linksLoading = false;
  let linksLoaded = false;
  let linksError = '';
  let linkActionError = '';
  let linkActionSuccess = '';
  let revokingLinkId = '';
  let createdLink: { link: ShareLink; url: string } | null = null;
  let copiedLink = '';

  $: currentRoot = roots.find((root) => root.dataset === selectedDataset) ?? null;
  $: selectedEntries = entries.filter((entry) => selected.has(entry.path));
  $: allSelected = entries.length > 0 && selectedEntries.length === entries.length;
  $: someSelected = selectedEntries.length > 0 && !allSelected;
  $: breadcrumbs = buildCrumbs(currentRoot, currentPath);

  function buildCrumbs(root: FileRoot | null, path: string): Crumb[] {
    const crumbs: Crumb[] = [{ name: root?.name || 'Root', path: '' }];
    let acc = '';
    for (const part of path.split('/').filter(Boolean)) {
      acc = acc ? `${acc}/${part}` : part;
      crumbs.push({ name: part, path: acc });
    }
    return crumbs;
  }

  function errorMessage(e: unknown, fallback: string): string {
    if (e instanceof ApiError) return e.message;
    if (e instanceof Error) return e.message;
    return fallback;
  }

  function kindLabel(entry: FileEntry): string {
    if (entry.kind === 'dir') return 'Folder';
    if (entry.kind === 'symlink') return 'Symbolic link';
    if (entry.kind === 'file') return 'File';
    return 'Other';
  }

  function setIndeterminate(node: HTMLInputElement, value: boolean) {
    node.indeterminate = value;
    return {
      update(next: boolean) {
        node.indeterminate = next;
      }
    };
  }

  function clearMessages() {
    actionError = '';
    actionSuccess = '';
  }

  async function loadRoots() {
    rootsLoading = true;
    rootsError = '';
    try {
      roots = await listRoots();
    } catch (e) {
      roots = [];
      rootsError = errorMessage(e, 'Could not load file locations. Check the API connection.');
      rootsLoading = false;
      return;
    }
    rootsLoading = false;
    const params = page.url.searchParams;
    const requestedDataset = params.get('dataset') ?? '';
    const requestedPath = params.get('path') ?? '';
    if (!selectedDataset || !roots.some((root) => root.dataset === selectedDataset)) {
      const match = requestedDataset
        ? roots.find(
            (root) =>
              root.dataset === requestedDataset ||
              root.datasetName === requestedDataset ||
              root.name === requestedDataset
          )
        : undefined;
      selectedDataset = match?.dataset ?? roots.find((root) => !root.locked)?.dataset ?? roots[0]?.dataset ?? '';
      currentPath = match ? requestedPath : '';
    }
    if (selectedDataset) await loadList();
    else {
      entries = [];
      listLoading = false;
      listError = '';
    }
  }

  async function loadList() {
    const dataset = selectedDataset;
    if (!dataset) {
      entries = [];
      listLoading = false;
      listError = '';
      return;
    }
    const root = roots.find((entry) => entry.dataset === dataset);
    if (root?.locked) {
      entries = [];
      listLoading = false;
      listLoadingMore = false;
      listError = '';
      listTotal = 0;
      selected = new Set();
      return;
    }
    const seq = ++listSeq;
    listLoading = true;
    listLoadingMore = false;
    listError = '';
    try {
      const data = await listFiles({ dataset, path: currentPath, offset: 0, limit: LIST_LIMIT });
      if (seq !== listSeq) return;
      entries = data.entries;
      listTotal = data.total;
      selected = new Set();
    } catch (e) {
      if (seq !== listSeq) return;
      entries = [];
      listTotal = 0;
      selected = new Set();
      listError = errorMessage(e, 'Could not load this folder.');
    } finally {
      if (seq === listSeq) listLoading = false;
    }
  }

  async function loadMore() {
    if (!selectedDataset || listLoadingMore || entries.length >= listTotal) return;
    const seq = listSeq;
    listLoadingMore = true;
    clearMessages();
    try {
      const data = await listFiles({
        dataset: selectedDataset,
        path: currentPath,
        offset: entries.length,
        limit: LIST_LIMIT
      });
      if (seq !== listSeq) return;
      const seen = new Set(entries.map((entry) => entry.path));
      entries = [...entries, ...data.entries.filter((entry) => !seen.has(entry.path))];
      listTotal = data.total;
    } catch (e) {
      if (seq !== listSeq) return;
      actionError = errorMessage(e, 'Could not load more files.');
    } finally {
      if (seq === listSeq) listLoadingMore = false;
    }
  }

  function onRootChange() {
    currentPath = '';
    selected = new Set();
    clearMessages();
    void loadList();
  }

  function openPath(path: string) {
    if (path === currentPath) return;
    currentPath = path;
    selected = new Set();
    clearMessages();
    void loadList();
  }

  function openEntry(entry: FileEntry) {
    if (entry.kind === 'dir') {
      openPath(entry.path);
      return;
    }
    previewEntry = entry;
  }

  function toggle(path: string) {
    const next = new Set(selected);
    if (next.has(path)) next.delete(path);
    else next.add(path);
    selected = next;
  }

  function toggleAll() {
    if (allSelected) selected = new Set();
    else selected = new Set(entries.map((entry) => entry.path));
  }

  function clearSelection() {
    selected = new Set();
  }

  function setView(next: 'table' | 'grid') {
    view = next;
    try {
      localStorage.setItem('naslos:files:view', next);
    } catch {
      // Storage failures just drop the preference.
    }
  }

  function onUploadFinished() {
    trashLoaded = false;
    if (selectedDataset) void loadList();
  }

  function triggerUpload() {
    uploadInput?.click();
  }

  function onUploadPicked(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const files = Array.from(input.files ?? []);
    input.value = '';
    if (files.length === 0) return;
    if (!selectedDataset) {
      actionError = 'Choose a dataset before uploading files.';
      return;
    }
    clearMessages();
    enqueueUploads(files, selectedDataset, currentPath, onUploadFinished);
  }

  function hasFiles(event: DragEvent): boolean {
    return Array.from(event.dataTransfer?.types ?? []).includes('Files');
  }

  function onDragEnter(event: DragEvent) {
    if (!hasFiles(event) || currentRoot?.locked) return;
    event.preventDefault();
    dragDepth += 1;
    dragging = true;
  }

  function onDragOver(event: DragEvent) {
    if (!hasFiles(event) || currentRoot?.locked) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy';
    dragging = true;
  }

  function onDragLeave(event: DragEvent) {
    if (!hasFiles(event)) return;
    event.preventDefault();
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) dragging = false;
  }

  function onDrop(event: DragEvent) {
    event.preventDefault();
    dragDepth = 0;
    dragging = false;
    if (currentRoot?.locked) return;
    const files = Array.from(event.dataTransfer?.files ?? []);
    if (files.length === 0) return;
    if (!selectedDataset) {
      actionError = 'Choose a dataset before uploading files.';
      return;
    }
    clearMessages();
    enqueueUploads(files, selectedDataset, currentPath, onUploadFinished);
  }

  function onListKeydown(event: KeyboardEvent) {
    if (event.key === 'Escape') {
      clearSelection();
      return;
    }
    const target = event.target as HTMLElement | null;
    const focused = target?.closest<HTMLElement>('[data-file-focus]');
    if (!focused) return;
    const items = Array.from(listRegion?.querySelectorAll<HTMLElement>('[data-file-focus]') ?? []);
    const index = items.indexOf(focused);
    if (index === -1) return;
    if (event.key === ' ') {
      event.preventDefault();
      const row = focused.closest<HTMLElement>('[data-file-entry]');
      const path = row?.getAttribute('data-file-entry');
      if (path) toggle(path);
      return;
    }
    if (!['ArrowDown', 'ArrowRight', 'ArrowUp', 'ArrowLeft', 'Home', 'End'].includes(event.key)) return;
    if (view === 'table' && (event.key === 'ArrowLeft' || event.key === 'ArrowRight')) return;
    event.preventDefault();
    let next = index;
    if (event.key === 'ArrowDown' || event.key === 'ArrowRight') next = Math.min(items.length - 1, index + 1);
    else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') next = Math.max(0, index - 1);
    else if (event.key === 'Home') next = 0;
    else if (event.key === 'End') next = items.length - 1;
    items[next]?.focus();
  }

  function validateName(value: string): string {
    const trimmed = value.trim();
    if (!trimmed) return 'Enter a name.';
    if (trimmed === '.' || trimmed === '..' || trimmed === '.naslos') return 'That name is reserved.';
    if (trimmed.includes('/')) return 'Enter a single name without slashes.';
    return '';
  }

  function openNewFolder() {
    newFolderName = '';
    newFolderError = '';
    newFolderOpen = true;
  }

  async function submitNewFolder() {
    newFolderError = validateName(newFolderName);
    if (newFolderError) return;
    if (!selectedDataset) {
      newFolderError = 'Choose a dataset first.';
      return;
    }
    newFolderSaving = true;
    clearMessages();
    try {
      await mkdir(selectedDataset, currentPath, newFolderName.trim());
      newFolderOpen = false;
      await loadList();
      actionSuccess = `Created folder ${newFolderName.trim()}.`;
    } catch (e) {
      newFolderError = errorMessage(e, 'Could not create the folder.');
    } finally {
      newFolderSaving = false;
    }
  }

  function openRename(entry: FileEntry) {
    renameTarget = entry;
    renameName = entry.name;
    renameError = '';
  }

  async function submitRename() {
    if (!renameTarget) return;
    renameError = validateName(renameName);
    if (renameError) return;
    if (renameName.trim() === renameTarget.name) {
      renameError = 'Enter a different name.';
      return;
    }
    renameSaving = true;
    clearMessages();
    try {
      await renameEntry(selectedDataset, renameTarget.path, renameName.trim());
      const oldName = renameTarget.name;
      renameTarget = null;
      await loadList();
      actionSuccess = `Renamed ${oldName} to ${renameName.trim()}.`;
    } catch (e) {
      renameError = errorMessage(e, 'Could not rename the item.');
    } finally {
      renameSaving = false;
    }
  }

  function openTransfer(mode: TransferMode) {
    transferMode = mode;
    transferDataset = selectedDataset;
    transferPath = currentPath;
    transferError = '';
  }

  function waitForJob(id: string): Promise<void> {
    return new Promise((resolve, reject) => {
      let attempts = 0;
      const check = async () => {
        attempts += 1;
        try {
          const job: FileJob = await getFileJob(id);
          if (job.state === 'succeeded') {
            resolve();
            return;
          }
          if (job.state === 'failed' || job.state === 'cancelled') {
            reject(new Error(job.error || `The operation ${job.state}.`));
            return;
          }
          if (attempts >= 240) {
            reject(new Error('The operation did not finish in time.'));
            return;
          }
          setTimeout(() => void check(), 250);
        } catch (e) {
          reject(e);
        }
      };
      void check();
    });
  }

  async function submitTransfer() {
    if (!transferMode) return;
    transferError = '';
    const targetDataset = transferDataset;
    const targetDir = transferPath.trim().replace(/^\/+|\/+$/g, '');
    if (!targetDataset) {
      transferError = 'Choose a destination dataset.';
      return;
    }
    if (!selectedDataset || selectedEntries.length === 0) {
      transferError = 'Select at least one item.';
      return;
    }
    transferSaving = true;
    clearMessages();
    const items = [...selectedEntries];
    const mode = transferMode;
    try {
      for (const entry of items) {
        const destination = joinPath(targetDir, entry.name);
        if (targetDataset === selectedDataset && destination === entry.path) {
          throw new Error('Choose a different destination folder or dataset.');
        }
        const result =
          mode === 'move'
            ? await moveEntry(selectedDataset, entry.path, { dataset: targetDataset, path: destination })
            : await copyEntry(selectedDataset, entry.path, { dataset: targetDataset, path: destination });
        if ('jobId' in result && result.jobId) await waitForJob(result.jobId);
      }
      transferMode = null;
      await loadList();
      actionSuccess =
        mode === 'move'
          ? `Moved ${items.length} item${items.length === 1 ? '' : 's'}.`
          : `Copied ${items.length} item${items.length === 1 ? '' : 's'}.`;
    } catch (e) {
      transferError = errorMessage(e, `Could not ${mode} the selected items.`);
      await loadList();
    } finally {
      transferSaving = false;
    }
  }

  async function deleteSelected() {
    const items = [...selectedEntries];
    if (items.length === 0 || !selectedDataset) return;
    const label = items.length === 1 ? `“${items[0].name}”` : `${items.length} items`;
    const confirmed = await confirmAction({
      title: 'Move to trash',
      message: `Move ${label} to the trash? Items stay in the trash for 30 days and can be restored.`,
      confirmLabel: 'Move to trash',
      tone: 'danger'
    });
    if (!confirmed) return;
    clearMessages();
    busy = 'delete';
    try {
      for (const item of items) await deleteEntry(selectedDataset, item.path);
      trashLoaded = false;
      await loadList();
      actionSuccess = `Moved ${items.length} item${items.length === 1 ? '' : 's'} to trash.`;
    } catch (e) {
      actionError = errorMessage(e, 'Could not move the selected items to trash.');
      await loadList();
    } finally {
      busy = '';
    }
  }

  function downloadSelected() {
    for (const entry of selectedEntries) {
      const anchor = document.createElement('a');
      anchor.href = downloadUrl(selectedDataset, entry.path);
      anchor.download = entry.name;
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
    }
  }

  function openLinkModalForSelection() {
    if (selectedEntries.length !== 1) return;
    linkInitialDataset = selectedDataset;
    linkInitialPath = selectedEntries[0].path;
    linkModalOpen = true;
  }

  function openLinkModal() {
    linkInitialDataset = selectedDataset || roots.find((root) => !root.locked)?.dataset || '';
    linkInitialPath = selectedEntries.length === 1 ? selectedEntries[0].path : currentPath;
    linkModalOpen = true;
  }

  function onLinkCreated(result: { link: ShareLink; url: string }) {
    linkModalOpen = false;
    createdLink = result;
    copiedLink = '';
    links = [result.link, ...links.filter((link) => link.id !== result.link.id)];
    linksLoaded = false;
    linksError = '';
    linkActionError = '';
    linkActionSuccess = `Created link for ${result.link.name}.`;
    activeTab = 'links';
    void loadLinks();
  }

  async function loadTrash() {
    trashLoading = true;
    trashError = '';
    try {
      trash = await listTrash();
      trashLoaded = true;
    } catch (e) {
      trashError = errorMessage(e, 'Could not load the trash.');
    } finally {
      trashLoading = false;
    }
  }

  async function restoreTrash(item: FileTrashItem) {
    trashActionError = '';
    trashActionSuccess = '';
    trashBusyId = item.id;
    try {
      await restoreTrashItem(item.dataset, item.id);
      await loadTrash();
      if (item.dataset === selectedDataset) await loadList();
      trashActionSuccess = `Restored ${item.name}.`;
    } catch (e) {
      trashActionError = errorMessage(e, `Could not restore ${item.name}.`);
    } finally {
      trashBusyId = '';
    }
  }

  async function emptyTrashAction() {
    if (trash.length === 0) return;
    const confirmed = await confirmAction({
      title: 'Empty trash',
      message: 'Permanently delete every item in the trash? This cannot be undone.',
      confirmLabel: 'Empty trash',
      tone: 'danger',
      typedConfirmation: 'EMPTY'
    });
    if (!confirmed) return;
    trashActionError = '';
    trashActionSuccess = '';
    emptyingTrash = true;
    try {
      await emptyTrash();
      await loadTrash();
      trashActionSuccess = 'Trash emptied.';
    } catch (e) {
      trashActionError = errorMessage(e, 'Could not empty the trash.');
    } finally {
      emptyingTrash = false;
    }
  }

  async function loadLinks() {
    linksLoading = true;
    linksError = '';
    try {
      links = await listShareLinks();
      linksLoaded = true;
    } catch (e) {
      linksError = errorMessage(e, 'Could not load your share links.');
    } finally {
      linksLoading = false;
    }
  }

  async function revokeLink(link: ShareLink) {
    const confirmed = await confirmAction({
      title: 'Revoke share link',
      message: `Revoke the link for “${link.name}”? Anyone with the URL will get a 404.`,
      confirmLabel: 'Revoke',
      tone: 'danger'
    });
    if (!confirmed) return;
    linkActionError = '';
    linkActionSuccess = '';
    revokingLinkId = link.id;
    try {
      await revokeShareLink(link.id);
      links = links.filter((entry) => entry.id !== link.id);
      if (createdLink?.link.id === link.id) createdLink = null;
      linkActionSuccess = `Revoked link for ${link.name}.`;
    } catch (e) {
      linkActionError = errorMessage(e, `Could not revoke the link for ${link.name}.`);
    } finally {
      revokingLinkId = '';
    }
  }

  async function copyCreatedLink() {
    if (!createdLink) return;
    try {
      await navigator.clipboard.writeText(createdLink.url);
      copiedLink = createdLink.url;
    } catch {
      copiedLink = '';
    }
  }

  function selectTab(tab: Tab) {
    activeTab = tab;
    if (tab === 'trash' && !trashLoaded) void loadTrash();
    if (tab === 'links' && !linksLoaded) void loadLinks();
  }

  onMount(() => {
    restoreUploadQueue();
    try {
      const saved = localStorage.getItem('naslos:files:view');
      if (saved === 'grid' || saved === 'table') view = saved;
    } catch {
      // Storage unavailable: keep the default table view.
    }
    void loadRoots();
  });
</script>

<div class="mx-auto max-w-7xl">
  <PageHeader
    title="Files"
    subtitle="Browse your datasets, upload files, preview documents, manage the trash and share links."
  >
    <div slot="actions" class="flex flex-wrap items-center gap-2">
      <Button href="/search" variant="secondary">Search files</Button>
    </div>
  </PageHeader>

  <div
    class="mb-4 inline-flex max-w-full flex-wrap rounded-lg border border-naslos-border bg-naslos-surface p-0.5"
    role="group"
    aria-label="Files sections"
  >
    <button
      type="button"
      class="inline-flex min-h-9 items-center gap-1.5 rounded-md px-3 py-1 text-sm font-medium {activeTab ===
      'browser'
        ? 'bg-naslos-primary text-white'
        : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
      aria-pressed={activeTab === 'browser'}
      on:click={() => selectTab('browser')}
    >
      <Icon name="folder" size={16} /> Files
    </button>
    <button
      type="button"
      class="inline-flex min-h-9 items-center gap-1.5 rounded-md px-3 py-1 text-sm font-medium {activeTab ===
      'trash'
        ? 'bg-naslos-primary text-white'
        : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
      aria-pressed={activeTab === 'trash'}
      on:click={() => selectTab('trash')}
    >
      <Icon name="trash" size={16} /> Trash
    </button>
    <button
      type="button"
      class="inline-flex min-h-9 items-center gap-1.5 rounded-md px-3 py-1 text-sm font-medium {activeTab ===
      'links'
        ? 'bg-naslos-primary text-white'
        : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
      aria-pressed={activeTab === 'links'}
      on:click={() => selectTab('links')}
    >
      <Icon name="link" size={16} /> My links
    </button>
  </div>

  {#if actionError}
    <div role="alert" class="callout callout-bad">{actionError}</div>
  {/if}
  {#if actionSuccess}
    <div role="status" class="callout callout-ok">{actionSuccess}</div>
  {/if}

  {#if activeTab === 'browser'}
    {#if rootsLoading}
      <LoadingState label="Loading files..." />
    {:else if rootsError}
      <ErrorState message={rootsError} retry={loadRoots} />
    {:else if roots.length === 0}
      <EmptyState
        icon="folder"
        title="No files available"
        detail="No datasets are readable for your account yet."
      />
    {:else}
      <div class="card mb-4 space-y-3">
        <div class="flex flex-col gap-3 lg:flex-row lg:items-end lg:justify-between">
          <div class="min-w-0 flex-1">
            <div class="flex items-center justify-between gap-2">
              <label class="label" for="files-root">Dataset</label>
              {#if currentRoot?.scope}
                <span data-testid="dataset-scope-badge">
                  <StatusBadge
                    label={currentRoot.scope === 'local' ? 'Local' : 'Cloud'}
                    tone={currentRoot.scope === 'local' ? 'neutral' : 'info'}
                  />
                </span>
              {/if}
            </div>
            <select
              id="files-root"
              class="input w-full lg:max-w-md"
              bind:value={selectedDataset}
              on:change={onRootChange}
            >
              {#each roots as root (root.dataset)}
                <option value={root.dataset} disabled={root.locked}>
                  {root.name}{root.datasetName ? ` — ${root.datasetName}` : ''}{root.locked
                    ? ' (locked)'
                    : ''}
                </option>
              {/each}
            </select>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <div
              class="inline-flex rounded-lg border border-naslos-border bg-naslos-dark p-0.5"
              role="group"
              aria-label="View"
            >
              <button
                type="button"
                class="inline-flex min-h-8 items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium {view ===
                'table'
                  ? 'bg-naslos-primary text-white'
                  : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
                aria-pressed={view === 'table'}
                aria-label="Table view"
                title="Table view"
                on:click={() => setView('table')}
              >
                <Icon name="list" size={14} /><span class="hidden sm:inline">Table</span>
              </button>
              <button
                type="button"
                class="inline-flex min-h-8 items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium {view ===
                'grid'
                  ? 'bg-naslos-primary text-white'
                  : 'text-gray-300 hover:bg-naslos-border/60 hover:text-naslos-strong'}"
                aria-pressed={view === 'grid'}
                aria-label="Grid view"
                title="Grid view"
                on:click={() => setView('grid')}
              >
                <Icon name="layout-grid" size={14} /><span class="hidden sm:inline">Grid</span>
              </button>
            </div>
            <Button
              variant="secondary"
              size="sm"
              loading={listLoading}
              on:click={() => loadList()}
            >
              <Icon name="refresh-cw" size={16} /> Refresh
            </Button>
            <Button
              variant="secondary"
              size="sm"
              disabled={!selectedDataset || !!currentRoot?.locked}
              on:click={openNewFolder}
            >
              <Icon name="folder-plus" size={16} /> New folder
            </Button>
            <Button
              size="sm"
              disabled={!selectedDataset || !!currentRoot?.locked}
              on:click={triggerUpload}
            >
              <Icon name="upload" size={16} /> Upload
            </Button>
            <input
              bind:this={uploadInput}
              type="file"
              multiple
              class="hidden"
              data-testid="upload-input"
              tabindex="-1"
              aria-hidden="true"
              on:change={onUploadPicked}
            />
          </div>
        </div>

        <nav aria-label="Folder path" class="min-w-0">
          <ol class="flex flex-wrap items-center gap-1.5 text-sm">
            {#each breadcrumbs as crumb, i (crumb.path)}
              <li class="flex items-center gap-1.5">
                {#if i < breadcrumbs.length - 1}
                  <button
                    type="button"
                    class="rounded px-1 py-0.5 text-naslos-link hover:underline"
                    on:click={() => openPath(crumb.path)}
                  >
                    {crumb.name}
                  </button>
                {:else}
                  <span aria-current="page" class="font-medium text-gray-200">{crumb.name}</span>
                {/if}
                {#if i < breadcrumbs.length - 1}<span aria-hidden="true" class="text-gray-500">/</span>{/if}
              </li>
            {/each}
          </ol>
        </nav>

        {#if selectedEntries.length > 0}
          <div
            class="flex flex-wrap items-center gap-2 border-t border-naslos-border pt-3"
            role="region"
            aria-label="Selected items"
          >
            <span class="text-sm font-medium">
              {selectedEntries.length} selected
            </span>
            {#if selectedEntries.length === 1}
              <Button
                size="sm"
                variant="secondary"
                on:click={() => openRename(selectedEntries[0])}
              >
                <Icon name="pencil" size={14} /> Rename
              </Button>
              <Button
                size="sm"
                variant="secondary"
                on:click={openLinkModalForSelection}
              >
                <Icon name="link" size={14} /> Share link
              </Button>
            {/if}
            <Button size="sm" variant="secondary" on:click={downloadSelected}>
              <Icon name="download" size={14} /> Download
            </Button>
            <Button size="sm" variant="secondary" on:click={() => openTransfer('move')}>
              <Icon name="folder" size={14} /> Move
            </Button>
            <Button size="sm" variant="secondary" on:click={() => openTransfer('copy')}>
              <Icon name="copy" size={14} /> Copy
            </Button>
            <Button
              size="sm"
              variant="danger"
              loading={busy === 'delete'}
              on:click={deleteSelected}
            >
              <Icon name="trash" size={14} /> Move to trash
            </Button>
            <Button size="sm" variant="ghost" on:click={clearSelection}>Clear selection</Button>
          </div>
        {/if}
      </div>

      <div
        class="relative min-h-24"
        role="region"
        aria-label="File browser"
        data-testid="files-dropzone"
        on:dragenter|preventDefault={onDragEnter}
        on:dragover|preventDefault={onDragOver}
        on:dragleave|preventDefault={onDragLeave}
        on:drop|preventDefault={onDrop}
      >
        {#if dragging}
          <div
            class="pointer-events-none absolute inset-0 z-10 flex items-center justify-center rounded-xl border-2 border-dashed border-naslos-accent bg-naslos-dark/85 p-6 text-center text-sm font-medium text-naslos-link"
            role="status"
          >
            Drop files to upload to {currentRoot?.name ?? 'this dataset'} / {currentPath || '/'}
          </div>
        {/if}

        {#if currentRoot?.locked}
          <div class="callout callout-warn" role="alert">
            This dataset is locked. Unlock it from Pools before browsing its files.
          </div>
        {:else}
          <div
            bind:this={listRegion}
            role="region"
            aria-label="File list"
            on:keydown={onListKeydown}
          >
            <AsyncState
              loading={listLoading}
              error={listError}
              empty={entries.length === 0}
              loadingText="Loading files..."
              emptyIcon="folder"
              emptyTitle="This folder is empty"
              emptyDetail="Upload files or create a folder to get started."
              onRetry={loadList}
            >
              <svelte:fragment slot="emptyAction">
                <div class="flex flex-wrap justify-center gap-2">
                  <Button size="sm" on:click={triggerUpload}>
                    <Icon name="upload" size={14} /> Upload files
                  </Button>
                  <Button size="sm" variant="secondary" on:click={openNewFolder}>
                    <Icon name="folder-plus" size={14} /> New folder
                  </Button>
                </div>
              </svelte:fragment>

              {#if view === 'table'}
                <DataTable label={`Files in ${currentRoot?.name ?? ''}${currentPath ? ` / ${currentPath}` : ''}`}>
                  <table>
                    <thead>
                      <tr>
                        <th scope="col" class="w-10">
                          <input
                            type="checkbox"
                            aria-label="Select all files"
                            checked={allSelected}
                            use:setIndeterminate={someSelected}
                            on:change={toggleAll}
                          />
                        </th>
                        <th scope="col">Name</th>
                        <th scope="col" class="text-right">Size</th>
                        <th scope="col">Modified</th>
                        <th scope="col">Kind</th>
                        <th scope="col" class="text-right">Actions</th>
                      </tr>
                    </thead>
                    <tbody>
                      {#each entries as entry (entry.path)}
                        <tr
                          data-file-entry={entry.path}
                          class={selected.has(entry.path) ? 'bg-naslos-primary/10' : ''}
                        >
                          <td>
                            <input
                              type="checkbox"
                              aria-label={`Select ${entry.name}`}
                              checked={selected.has(entry.path)}
                              on:change={() => toggle(entry.path)}
                            />
                          </td>
                          <td>
                            <button
                              type="button"
                              class="flex min-h-8 max-w-full items-center gap-2 text-left font-medium text-naslos-link hover:underline"
                              data-file-focus
                              on:click={() => openEntry(entry)}
                            >
                              <Icon name={entryIcon(entry)} size={16} />
                              <span class="min-w-0 break-all">{entry.name}</span>
                            </button>
                          </td>
                          <td class="whitespace-nowrap text-right font-mono">
                            {entry.kind === 'dir' ? '—' : formatBytes(entry.size)}
                          </td>
                          <td class="whitespace-nowrap font-mono text-xs">{fmtTime(entry.mtime)}</td>
                          <td class="whitespace-nowrap text-xs text-gray-400">{kindLabel(entry)}</td>
                          <td class="whitespace-nowrap text-right">
                            {#if entry.kind === 'file'}
                              <a
                                class="icon-btn text-gray-400 hover:bg-naslos-border hover:text-naslos-strong"
                                href={downloadUrl(selectedDataset, entry.path)}
                                download
                                aria-label={`Download ${entry.name}`}
                                title={`Download ${entry.name}`}
                              >
                                <Icon name="download" size={16} />
                              </a>
                            {/if}
                          </td>
                        </tr>
                      {/each}
                    </tbody>
                  </table>
                </DataTable>
              {:else}
                <div
                  class="grid gap-3 sm:grid-cols-2 xl:grid-cols-3"
                  role="list"
                  aria-label="Files"
                >
                  {#each entries as entry (entry.path)}
                    <div
                      class="rounded-xl border p-3 transition-colors {selected.has(entry.path)
                        ? 'border-naslos-accent bg-naslos-primary/10'
                        : 'border-naslos-border bg-naslos-surface'}"
                      role="listitem"
                      data-file-entry={entry.path}
                    >
                      <div class="flex items-start gap-2">
                        <input
                          type="checkbox"
                          class="mt-2"
                          aria-label={`Select ${entry.name}`}
                          checked={selected.has(entry.path)}
                          on:change={() => toggle(entry.path)}
                        />
                        <button
                          type="button"
                          class="flex min-h-10 min-w-0 flex-1 items-center gap-2 text-left text-sm font-medium text-naslos-link hover:underline"
                          data-file-focus
                          on:click={() => openEntry(entry)}
                        >
                          <Icon name={entryIcon(entry)} size={18} />
                          <span class="min-w-0 break-all">{entry.name}</span>
                        </button>
                      </div>
                      <p class="mt-2 flex flex-wrap justify-between gap-2 text-xs text-gray-500">
                        <span>{entry.kind === 'dir' ? 'Folder' : formatBytes(entry.size)}</span>
                        <span class="font-mono">{fmtTime(entry.mtime)}</span>
                      </p>
                      {#if entry.kind === 'file'}
                        <div class="mt-2 flex justify-end">
                          <a
                            class="icon-btn text-gray-400 hover:bg-naslos-border hover:text-naslos-strong"
                            href={downloadUrl(selectedDataset, entry.path)}
                            download
                            aria-label={`Download ${entry.name}`}
                            title={`Download ${entry.name}`}
                          >
                            <Icon name="download" size={16} />
                          </a>
                        </div>
                      {/if}
                    </div>
                  {/each}
                </div>
              {/if}
              {#if entries.length < listTotal}
                <div class="mt-4 flex justify-center">
                  <Button
                    variant="secondary"
                    size="sm"
                    loading={listLoadingMore}
                    disabled={listLoadingMore}
                    on:click={loadMore}
                  >
                    Load more ({entries.length} of {listTotal})
                  </Button>
                </div>
              {/if}
            </AsyncState>
          </div>
        {/if}
      </div>

      <p class="mt-2 text-xs text-gray-500">
        Showing {entries.length} of {listTotal} item{listTotal === 1 ? '' : 's'} in this folder.
        Drag files here or choose Upload.
      </p>
    {/if}

    <FileUploadQueue onDone={onUploadFinished} />
  {:else if activeTab === 'trash'}
    <section aria-labelledby="files-trash-title">
      <div class="mb-4 flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 id="files-trash-title" class="text-xl font-bold">Trash</h2>
          <p class="text-sm text-gray-400">
            Deleted files and folders stay in the dataset trash for 30 days.
          </p>
        </div>
        <Button
          variant="danger"
          loading={emptyingTrash}
          disabled={trash.length === 0 || trashLoading}
          on:click={emptyTrashAction}
        >
          Empty trash
        </Button>
      </div>
      {#if trashActionError}
        <div role="alert" class="callout callout-bad">{trashActionError}</div>
      {/if}
      {#if trashActionSuccess}
        <div role="status" class="callout callout-ok">{trashActionSuccess}</div>
      {/if}
      {#if trashError && trash.length > 0}
        <div role="alert" class="callout callout-bad">
          Could not refresh the trash; showing the last known items. {trashError}
        </div>
      {/if}
      <AsyncState
        loading={trashLoading && trash.length === 0}
        error={trashError && trash.length === 0 ? trashError : ''}
        empty={trash.length === 0}
        loadingText="Loading trash..."
        emptyIcon="trash"
        emptyTitle="Trash is empty"
        emptyDetail="Deleted files and folders will appear here for 30 days."
        onRetry={loadTrash}
      >
        <div class="space-y-2">
          {#each trash as item (item.id)}
            <div
              class="card flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between"
              data-testid="trash-item"
            >
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-2">
                  <Icon name={item.kind === 'dir' ? 'folder' : 'file'} size={16} />
                  <span class="break-all font-medium">{item.name}</span>
                  <span class="badge badge-neutral">{item.kind === 'dir' ? 'Folder' : 'File'}</span>
                </div>
                <p class="mt-1 break-all font-mono text-xs text-gray-500">
                  {item.dataset} / {item.originalPath}
                </p>
                <p class="mt-1 text-xs text-gray-400">
                  Deleted {fmtTime(item.deletedAt)} · {formatBytes(item.size)}
                </p>
              </div>
              <Button
                size="sm"
                variant="secondary"
                loading={trashBusyId === item.id}
                disabled={!!trashBusyId && trashBusyId !== item.id}
                aria-label={`Restore ${item.name}`}
                on:click={() => restoreTrash(item)}
              >
                <Icon name="rotate-ccw" size={14} /> Restore
              </Button>
            </div>
          {/each}
        </div>
      </AsyncState>
    </section>
  {:else}
    <section aria-labelledby="files-links-title">
      <div class="mb-4 flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 id="files-links-title" class="text-xl font-bold">My links</h2>
          <p class="text-sm text-gray-400">
            Download-only share links you created. Links expire; revoking one disables it
            immediately.
          </p>
        </div>
        <Button size="sm" on:click={openLinkModal}>
          <Icon name="link" size={14} /> New link
        </Button>
      </div>
      {#if $isAdmin}
        <ShareLinksAdmin />
      {/if}
      {#if linkActionError}
        <div role="alert" class="callout callout-bad">{linkActionError}</div>
      {/if}
      {#if linkActionSuccess}
        <div role="status" class="callout callout-ok">{linkActionSuccess}</div>
      {/if}
      {#if createdLink}
        <div class="card mb-4 border-naslos-accent" role="status" data-testid="created-link">
          <div class="flex flex-wrap items-start justify-between gap-3">
            <div class="min-w-0">
              <h3 class="font-bold">Link created — copy it now</h3>
              <p class="mt-1 text-sm text-gray-400">
                This URL is shown once. If you lose it, create a new link.
              </p>
              <div class="mt-2 flex flex-wrap items-center gap-2">
                <code
                  class="break-all rounded border border-naslos-border bg-naslos-dark px-2 py-1 text-xs text-naslos-link"
                  data-testid="created-link-url">{createdLink.url}</code
                >
                <Button size="sm" variant="secondary" on:click={copyCreatedLink}>
                  <Icon name="copy" size={14} /> {copiedLink === createdLink.url ? 'Copied' : 'Copy'}
                </Button>
              </div>
              <p class="mt-2 break-all font-mono text-xs text-gray-500">
                {createdLink.link.dataset} / {createdLink.link.path || '/'}
              </p>
            </div>
            <Button size="sm" variant="ghost" on:click={() => (createdLink = null)}>Dismiss</Button>
          </div>
        </div>
      {/if}
      {#if linksError && links.length > 0}
        <div role="alert" class="callout callout-bad">
          Could not refresh your links; showing the last known list. {linksError}
        </div>
      {/if}
      <AsyncState
        loading={linksLoading && links.length === 0}
        error={linksError && links.length === 0 ? linksError : ''}
        empty={links.length === 0}
        loadingText="Loading share links..."
        emptyIcon="link"
        emptyTitle="No share links yet"
        emptyDetail="Select a file or folder and choose Share link, or create a link here."
        onRetry={loadLinks}
      >
        <svelte:fragment slot="emptyAction">
          <Button size="sm" on:click={openLinkModal}>New link</Button>
        </svelte:fragment>
        <div class="space-y-2">
          {#each links as link (link.id)}
            <div
              class="card flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between"
              data-testid="share-link"
            >
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-2">
                  <Icon name={link.kind === 'folder' ? 'folder' : 'file'} size={16} />
                  <span class="break-all font-medium">{link.name}</span>
                  <span class="badge badge-neutral">{link.kind === 'folder' ? 'Folder' : 'File'}</span>
                  {#if link.hasPassword}
                    <span class="badge badge-info">Password</span>
                  {/if}
                  {#if link.owner}
                    <span class="badge badge-neutral">by {link.owner}</span>
                  {/if}
                </div>
                <p class="mt-1 break-all font-mono text-xs text-gray-500">
                  {link.dataset} / {link.path || '/'}
                </p>
                <p class="mt-1 text-xs text-gray-400">
                  Expires {fmtTime(link.expiresAt)} · {link.downloads} download{link.downloads === 1
                    ? ''
                    : 's'}{link.maxDownloads ? ` / ${link.maxDownloads}` : ''}
                </p>
              </div>
              <Button
                size="sm"
                variant="danger"
                loading={revokingLinkId === link.id}
                disabled={revokingLinkId === link.id}
                aria-label={`Revoke link ${link.name}`}
                on:click={() => revokeLink(link)}
              >
                Revoke
              </Button>
            </div>
          {/each}
        </div>
      </AsyncState>
    </section>
  {/if}
</div>

{#if previewEntry}
  <FilePreviewModal
    entry={previewEntry}
    dataset={selectedDataset}
    onClose={() => (previewEntry = null)}
  />
{/if}

{#if newFolderOpen}
  <Modal
    title="New folder"
    size="sm"
    onClose={() => {
      if (!newFolderSaving) newFolderOpen = false;
    }}
  >
    {#if newFolderError}
      <div role="alert" class="callout callout-bad">{newFolderError}</div>
    {/if}
    <form class="space-y-4" on:submit|preventDefault={submitNewFolder}>
      <FormField label="Folder name" id="new-folder-name" required>
        <input
          id="new-folder-name"
          class="input w-full"
          autocomplete="off"
          spellcheck="false"
          bind:value={newFolderName}
          disabled={newFolderSaving}
        />
      </FormField>
      <div class="flex justify-end gap-2">
        <Button
          variant="secondary"
          disabled={newFolderSaving}
          on:click={() => (newFolderOpen = false)}
        >
          Cancel
        </Button>
        <Button type="submit" loading={newFolderSaving} disabled={newFolderSaving}>
          Create folder
        </Button>
      </div>
    </form>
  </Modal>
{/if}

{#if renameTarget}
  <Modal
    title={`Rename ${renameTarget.name}`}
    size="sm"
    onClose={() => {
      if (!renameSaving) renameTarget = null;
    }}
  >
    {#if renameError}
      <div role="alert" class="callout callout-bad">{renameError}</div>
    {/if}
    <form class="space-y-4" on:submit|preventDefault={submitRename}>
      <FormField label="New name" id="rename-name" required>
        <input
          id="rename-name"
          class="input w-full"
          autocomplete="off"
          spellcheck="false"
          bind:value={renameName}
          disabled={renameSaving}
        />
      </FormField>
      <div class="flex justify-end gap-2">
        <Button
          variant="secondary"
          disabled={renameSaving}
          on:click={() => (renameTarget = null)}
        >
          Cancel
        </Button>
        <Button type="submit" loading={renameSaving} disabled={renameSaving}>Rename</Button>
      </div>
    </form>
  </Modal>
{/if}

{#if transferMode}
  <Modal
    title={`${transferMode === 'move' ? 'Move' : 'Copy'} ${selectedEntries.length} item${selectedEntries.length === 1 ? '' : 's'}`}
    size="md"
    onClose={() => {
      if (!transferSaving) transferMode = null;
    }}
  >
    {#if transferError}
      <div role="alert" class="callout callout-bad">{transferError}</div>
    {/if}
    <form class="space-y-4" on:submit|preventDefault={submitTransfer}>
      <FormField label="Destination dataset" id="transfer-dataset" required>
        <select
          id="transfer-dataset"
          class="input w-full"
          bind:value={transferDataset}
          disabled={transferSaving}
        >
          {#each roots.filter((root) => !root.locked) as root (root.dataset)}
            <option value={root.dataset}>{root.datasetName || root.name}</option>
          {/each}
        </select>
      </FormField>
      <FormField
        label="Destination folder"
        id="transfer-path"
        hint="Relative to the dataset root. Leave empty for the root folder."
      >
        <input
          id="transfer-path"
          class="input w-full font-mono"
          autocomplete="off"
          spellcheck="false"
          bind:value={transferPath}
          disabled={transferSaving}
          placeholder="archive"
        />
      </FormField>
      <p class="text-xs text-gray-500">
        Items keep their names. {transferMode === 'move'
          ? 'Cross-dataset moves run as cancellable jobs and delete the source only after a verified copy.'
          : 'Cross-dataset copies run as cancellable jobs and leave the source untouched.'}
      </p>
      <div class="flex justify-end gap-2">
        <Button
          variant="secondary"
          disabled={transferSaving}
          on:click={() => (transferMode = null)}
        >
          Cancel
        </Button>
        <Button type="submit" loading={transferSaving} disabled={transferSaving}>
          {transferMode === 'move' ? 'Move here' : 'Copy here'}
        </Button>
      </div>
    </form>
  </Modal>
{/if}

{#if linkModalOpen}
  <FileLinkModal
    roots={roots}
    initialDataset={linkInitialDataset}
    initialPath={linkInitialPath}
    onCreated={onLinkCreated}
    onClose={() => (linkModalOpen = false)}
  />
{/if}
