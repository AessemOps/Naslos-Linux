import type { ConsoleMessage, Page } from '@playwright/test';

// Chromium logs its own diagnostic when a subresource cannot be fetched from an
// origin whose certificate it does not trust (the normal self-signed LAN case,
// where the operator clicked through the interstitial). The message carries no
// source URL and no page code can suppress it: it is emitted before the failed
// service-worker registration rejects. App-level "no console error" assertions
// ignore exactly that browser noise so they still catch every error the page
// itself logs.
const BROWSER_CERTIFICATE_DIAGNOSTIC =
  /An SSL certificate error occurred when fetching the script\./;

export function isBrowserCertificateNoise(message: ConsoleMessage): boolean {
  return message.location().url === '' && BROWSER_CERTIFICATE_DIAGNOSTIC.test(message.text());
}

/** Attach a console listener and return the live list of page console errors,
 * excluding Chromium's own untrusted-certificate diagnostic. */
export function collectConsoleErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on('console', (message) => {
    if (message.type() !== 'error') return;
    if (isBrowserCertificateNoise(message)) return;
    errors.push(message.text());
  });
  return errors;
}
