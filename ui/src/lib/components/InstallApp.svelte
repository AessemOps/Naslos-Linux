<script lang="ts">
  import { onMount } from 'svelte';
  import { serviceWorkerActive } from '$lib/stores/pwa';
  import { sidebarCollapsed } from '$lib/stores/sidebar';
  import Icon from './Icon.svelte';

  interface BeforeInstallPromptEvent extends Event {
    readonly userChoice: Promise<{ outcome: 'accepted' | 'dismissed'; platform: string }>;
    prompt(): Promise<void>;
  }

  let promptEvent: BeforeInstallPromptEvent | null = null;
  let standalone = false;
  let ios = false;

  function isStandalone(): boolean {
    if (typeof window === 'undefined') return false;
    return (
      window.matchMedia?.('(display-mode: standalone)').matches === true ||
      (window.navigator as Navigator & { standalone?: boolean }).standalone === true
    );
  }

  function isIos(): boolean {
    if (typeof navigator === 'undefined') return false;
    const ua = navigator.userAgent;
    // iPadOS 13+ reports a desktop macOS user agent, so touch points decide.
    return (
      /iphone|ipad|ipod/i.test(ua) ||
      (/macintosh/i.test(ua) && navigator.maxTouchPoints > 1)
    );
  }

  function onBeforeInstallPrompt(event: Event) {
    event.preventDefault();
    promptEvent = event as BeforeInstallPromptEvent;
  }

  function onAppInstalled() {
    promptEvent = null;
    standalone = true;
  }

  async function install() {
    const event = promptEvent;
    if (!event) return;
    // The event can only prompt once; hide the affordance even when the user
    // dismisses the browser's sheet.
    promptEvent = null;
    try {
      await event.prompt();
      await event.userChoice;
    } catch {
      // A dismissed or unavailable prompt is not an error worth surfacing.
    }
  }

  onMount(() => {
    standalone = isStandalone();
    ios = isIos();
    window.addEventListener('beforeinstallprompt', onBeforeInstallPrompt);
    window.addEventListener('appinstalled', onAppInstalled);

    const displayMode = window.matchMedia?.('(display-mode: standalone)');
    const syncStandalone = () => {
      standalone = isStandalone();
    };
    displayMode?.addEventListener?.('change', syncStandalone);

    return () => {
      window.removeEventListener('beforeinstallprompt', onBeforeInstallPrompt);
      window.removeEventListener('appinstalled', onAppInstalled);
      displayMode?.removeEventListener?.('change', syncStandalone);
    };
  });
</script>

{#if !standalone}
  {#if promptEvent && $serviceWorkerActive}
    <button
      type="button"
      class="nav-link w-full text-gray-400 hover:bg-naslos-border/60 hover:text-naslos-strong {$sidebarCollapsed
        ? 'lg:justify-center lg:px-2'
        : ''}"
      aria-label="Install app"
      title="Install app"
      on:click={install}
    >
      <Icon name="download" />
      <span class="truncate {$sidebarCollapsed ? 'lg:sr-only' : ''}">Install app</span>
    </button>
  {:else if ios}
    <div
      class="flex items-start gap-2 px-3 py-1.5 text-[11px] leading-snug text-gray-500"
      role="note"
      title="Add Naslos to your Home Screen"
    >
      <span class="mt-0.5 shrink-0"><Icon name="share" size={14} /></span>
      <span class="{$sidebarCollapsed ? 'lg:sr-only' : ''}">
        Add to Home Screen: tap Share, then Add to Home Screen.
      </span>
    </div>
  {/if}
{/if}
