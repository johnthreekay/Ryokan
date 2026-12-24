// System, Health: Check Now changes the page in place, and the icon on a line
// goes to the setting it is about.

import { test, expect, clickSidebarLink } from './harness.js';

test('check_now_stays_on_the_page', async ({ page }) => {
  await page.goto('/system');
  await page.evaluate(() => (window.__stayed = true));
  const answered = page.waitForResponse((r) => r.url().endsWith('/system/health/check'));
  await page.locator('main button', { hasText: 'Check Now' }).click();
  await answered;
  // The fixture app has no media root and no download client.
  const line = page.locator('.health-issue', { hasText: 'No download client is set up.' });
  await expect(line).toBeVisible();
  const lines = await page.locator('.health-issue.alert-error, .health-issue.alert-warn').count();
  await expect(page.locator('#health-count')).toHaveText(String(lines));
  expect(await page.evaluate(() => window.__stayed)).toBe(true);
  // Closed, System has a mark instead.
  await expect(page.locator('.side-mark')).toHaveCount(0);
  await clickSidebarLink(page, '/calendar', '/calendar');
  await expect(page.locator('.side-link', { hasText: 'System' }).locator('.side-mark')).toBeVisible();
});

// A click whose line is replaced while the button is down goes nowhere.
test('a_line_that_stays_is_not_replaced', async ({ page }) => {
  await page.goto('/system');
  const check = async () => {
    const answered = page.waitForResponse((r) => r.url().endsWith('/system/health/check'));
    await page.locator('main button', { hasText: 'Check Now' }).click();
    await answered;
    await expect(page.locator('main form.htmx-request')).toHaveCount(0);
  };
  await check();
  const line = page.locator('.health-issue', { hasText: 'No download client is set up.' });
  await line.evaluate((el) => (el.__before = true));
  await check();
  expect(await line.evaluate((el) => el.__before)).toBe(true);
});

test('the_icon_goes_to_the_setting', async ({ page }) => {
  await page.goto('/system');
  await page.locator('main button', { hasText: 'Check Now' }).click();
  await page.locator('.health-issue').getByRole('link', { name: 'Go to Download Clients' }).click();
  await expect(page).toHaveURL(/\/settings\?tab=downloads$/);
  await expect(page.locator('#dc-section')).toBeVisible();
});

// By keyboard and screen reader: the button keeps the focus, the number found
// is said, and a line says how bad it is.
test('check_now_works_without_a_mouse', async ({ page }) => {
  await page.goto('/system');
  const button = page.getByRole('button', { name: 'Check Now' });
  await button.focus();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('status').filter({ hasText: /^\d+ problems? found\.$/ })).toBeAttached();
  const found = await page.locator('.health-issue.alert-error, .health-issue.alert-warn').count();
  await expect(page.locator('#health-said')).toContainText(`${found} problem`);
  await expect(button).toBeEnabled();
  await expect(button).toBeFocused();
  const line = page.locator('.health-issue', { hasText: 'No download client is set up.' });
  await expect(line).toHaveText(/^\s*(Error|Warning): /);
});
