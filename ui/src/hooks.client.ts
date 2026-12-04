import { installSessionExpiryGuard } from '$lib/sessionExpiry';

// `init` runs once in the browser before the app renders, so the guard is in
// place before any page `onMount` fetch. Installing it from a component would
// leave the first poll (and the sidebar's identity read) unguarded.
export function init(): void {
  installSessionExpiryGuard();
}
