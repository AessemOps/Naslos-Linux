import { writable } from 'svelte/store';

/**
 * True once a service worker is active for this origin.
 *
 * The sidebar install affordance only makes sense when one is: browsers fire
 * `beforeinstallprompt` only for an installable PWA, which requires an active
 * worker. `+layout.svelte` owns registration (a single attempt per page load)
 * and publishes the result here, so the affordance never prompts for an
 * install that cannot complete because the worker was refused.
 */
export const serviceWorkerActive = writable(false);
