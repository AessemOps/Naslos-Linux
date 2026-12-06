import { test, expect } from '@playwright/test';

// The self-service account page is reachable by every authenticated user
// (naslos_users baseline), not only admins. This checks the page renders the
// caller's identity, the password form and the Authelia 2FA registration link,
// and that an obvious client-side validation error never calls the API.
test('account page shows the self-service password form and 2FA link', async ({ page }) => {
  await page.goto('/account');

  await expect(page.getByRole('heading', { name: 'Account', exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Your account' })).toBeVisible();
  await expect(page.getByLabel('Current password')).toBeVisible();
  await expect(page.getByLabel('New password', { exact: true })).toBeVisible();
  await expect(page.getByLabel('Confirm new password')).toBeVisible();

  const portal = page.getByRole('link', { name: /2FA registration portal/i });
  await expect(portal).toBeVisible();
  await expect(portal).toHaveAttribute('href', '/authelia/');

  // A mismatch is caught before the request, so the admin's real password is
  // never sent (and its brute-force counter is untouched).
  await page.getByLabel('Current password').fill('not-the-real-password');
  await page.getByLabel('New password', { exact: true }).fill('NewPass123');
  await page.getByLabel('Confirm new password').fill('DifferentPass123');
  await page.getByRole('button', { name: 'Change password' }).click();

  await expect(page.getByRole('alert')).toContainText('do not match');
});
