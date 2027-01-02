<script lang="ts">
  import '../app.css';
  // Self-hosted fonts: no CDN and no network access at runtime, so the
  // appliance still renders correctly offline (CSP font-src 'self').
  import '@fontsource/fira-sans/400.css';
  import '@fontsource/fira-sans/500.css';
  import '@fontsource/fira-sans/600.css';
  import '@fontsource/fira-sans/700.css';
  import '@fontsource/fira-code/400.css';
  import '@fontsource/fira-code/500.css';
  import { afterNavigate, goto } from '$app/navigation';
  import { get } from 'svelte/store';
  import { onMount } from 'svelte';
  import AppJobsDrawer from '$lib/components/AppJobsDrawer.svelte';
  import CommandPalette from '$lib/components/CommandPalette.svelte';
  import ConfirmDialog from '$lib/components/ConfirmDialog.svelte';
  import LoadingState from '$lib/components/LoadingState.svelte';
  import Sidebar from '$lib/components/Sidebar.svelte';
  import { resolveConfirm } from '$lib/stores/confirm';
  import { serviceWorkerActive } from '$lib/stores/pwa';
  import Toast from '$lib/components/Toast.svelte';
  import { closeMobileNav, sidebarCollapsed } from '$lib/stores/sidebar';
  import {
    identityLoaded,
    isAdmin,
    loadShell,
    refreshShellGate,
    setupState
  } from '$lib/stores/shell';

  // First-run setup gate (FR-EASY-04): the admin is redirected to /setup
  // while setup is incomplete; a non-admin sees the "setup in progress" page
  // instead of any route. Only a positively reported `completed: false` gates
  // a node, and an unreadable `/api/auth/me` is neither admin nor non-admin
  // (neither gate applies until identity is read).
  let shellReady = false;
  let currentPath = typeof location !== 'undefined' ? location.pathname : '';
  let redirecting = false;

  // Move focus to the content on every client-side navigation, but not on the
  // initial load: stealing focus there would skip the page the browser is
  // still painting. The drawer always closes on navigation.
  afterNavigate((navigation) => {
    closeMobileNav();
    resolveConfirm(false);
    currentPath =
      navigation.to?.url.pathname ??
      (typeof location !== 'undefined' ? location.pathname : currentPath);
    if (navigation.type === 'enter') return;
    document.getElementById('main-content')?.focus();
  });

  $: if (
    shellReady &&
    $identityLoaded &&
    $setupState &&
    $setupState.completed === false &&
    $isAdmin &&
    currentPath !== '/setup' &&
    !redirecting
  ) {
    redirecting = true;
    void goto('/setup', { replaceState: true }).finally(() => {
      redirecting = false;
    });
  }

  $: setupInProgress =
    shellReady && $identityLoaded && $setupState?.completed === false && !$isAdmin;

  // Recover without a reload: refresh the gate state when the page regains
  // focus/visibility, and poll while setup is incomplete or identity was not
  // readable (the non-admin progress page releases once the admin finishes;
  // an admin whose identity was unavailable reaches /setup on the retry).
  onMount(() => {
    const refresh = () => {
      if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
      void refreshShellGate();
    };
    window.addEventListener('focus', refresh);
    document.addEventListener('visibilitychange', refresh);
    const timer = window.setInterval(() => {
      if (get(setupState)?.completed === false || !get(identityLoaded)) refresh();
    }, 5000);
    return () => {
      window.removeEventListener('focus', refresh);
      document.removeEventListener('visibilitychange', refresh);
      window.clearInterval(timer);
    };
  });

  // Register the PWA service worker for built sites only. The dev server has
  // no sw.js and HMR must not be shadowed by a stale worker, so registration
  // is skipped there. Registration is best-effort: an https origin whose
  // certificate the browser does not accept (the normal self-signed LAN case)
  // is refused by the browser, which logs its own diagnostic before JS sees
  // the rejection, so it is skipped when the context is not secure and a
  // failure is only ever a debug line, never an error or an unhandled
  // rejection. The app still works without installability or the offline page.
  onMount(async () => {
    await loadShell();
    shellReady = true;
    if (!import.meta.env.PROD || !('serviceWorker' in navigator)) return;
    if (!window.isSecureContext) return;

    // Publish only a worker that is (or becomes) active, so the install
    // affordance cannot offer a prompt the browser will never issue.
    const publish = (registration: ServiceWorkerRegistration) => {
      if (registration.active) {
        serviceWorkerActive.set(true);
        return;
      }
      const worker = registration.installing ?? registration.waiting;
      worker?.addEventListener('statechange', () => {
        if (worker.state === 'activated') serviceWorkerActive.set(true);
      });
    };

    // getRegistration also covers a worker left by an earlier visit; a fresh
    // register() resolves with it once the update check settles.
    navigator.serviceWorker.getRegistration('/').then((existing) => {
      if (existing) publish(existing);
    }, () => {});

    navigator.serviceWorker
      .register('/sw.js')
      .then(publish, (error) => console.debug('PWA service worker registration skipped:', error));
  });
</script>

<a href="#main-content" class="skip-link">Skip to main content</a>

<Sidebar />

<div
  class="min-h-screen transition-[padding] duration-200 {$sidebarCollapsed
    ? 'lg:pl-16'
    : 'lg:pl-64'}"
>
  <main id="main-content" tabindex="-1" class="p-4 focus:outline-none sm:p-6 lg:p-8">
    {#if !shellReady}
      <LoadingState label="Loading..." />
    {:else if setupInProgress}
      <div class="mx-auto max-w-2xl">
        <section class="card" aria-labelledby="setup-progress-title">
          <h1 id="setup-progress-title" class="mb-2 text-2xl font-bold">Setup in progress</h1>
          <p class="text-gray-400">
            An administrator is completing the first-time setup of this Naslos node. Pages will be
            available once setup is finished.
          </p>
        </section>
      </div>
    {:else}
      <slot />
    {/if}
  </main>
</div>

<AppJobsDrawer />
<CommandPalette />
<Toast />
<ConfirmDialog />
