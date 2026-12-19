// System's long runs against the page that is showing when they end.
//
// Sync RSS Now, a task's Run now and a restore's upload each load the
// page again when they are done, to show what they did. They can take
// minutes, a boosted navigation does not cancel them, and the reload hit
// whatever page was showing by then: a Settings form half filled in, or
// the file picker, whose preview a reload cancels.

import { test, expect, clickSidebarLink } from './harness.js';

// A gate a routed request waits at until the test opens it.
function gate() {
  let open;
  const opened = new Promise((resolve) => (open = resolve));
  return { opened, open };
}

// The routed request is held until `open`, then answered with `json`.
async function hold(page, url, json) {
  const held = gate();
  await page.route(url, async (route) => {
    await held.opened;
    await route.fulfill({ json });
  });
  return held;
}

// Away from System to a form, something typed in it, the run ends: the
// form is as it was, and a toast says how the run went.
async function typeElsewhereWhile(page, held, toast) {
  await clickSidebarLink(page, '/settings', '/settings');
  const field = page.locator('[name="rss_interval_minutes"]');
  await field.fill('77');
  held.open();
  await expect(page.locator('#ryokan-toast-stack')).toContainText(toast);
  await page.waitForTimeout(1800);
  expect(new URL(page.url()).pathname).toBe('/settings');
  await expect(field).toHaveValue('77');
}

test('an_rss_sync_that_ends_elsewhere_reloads_nothing', async ({ page }) => {
  const held = await hold(page, '**/api/rss/sync', { ok: true, message: 'Processed 3 items' });
  await page.goto('/system?tab=rss');
  await page.locator('main button', { hasText: 'Sync RSS Now' }).click();
  await typeElsewhereWhile(page, held, 'Processed 3 items');
});

test('an_rss_sync_that_ends_on_its_page_draws_it_again', async ({ page }) => {
  const held = await hold(page, '**/api/rss/sync', { ok: true, message: 'Processed 3 items' });
  await page.goto('/system?tab=rss');
  await page.locator('main button', { hasText: 'Sync RSS Now' }).click();
  await page.evaluate(() => (window.__stayed = true));
  held.open();
  await expect.poll(() => page.evaluate(() => window.__stayed).catch(() => true)).toBeUndefined();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Processed 3 items');
});

test('a_task_that_ends_elsewhere_reloads_nothing', async ({ page }) => {
  const held = await hold(page, '**/api/tasks/cleanup', { ok: true, message: 'Removed 2 rows' });
  await page.goto('/system?tab=tasks');
  // The fixture app runs no task, so its table has no row to press.
  await page.evaluate(() => {
    const btn = document.createElement('button');
    btn.id = 'run-cleanup';
    btn.textContent = 'Run now';
    btn.onclick = () => forceRunTask(btn, 'cleanup');
    document.querySelector('main').append(btn);
    btn.click();
  });
  await typeElsewhereWhile(page, held, 'Removed 2 rows');
});

test('a_restore_staged_elsewhere_stays_there', async ({ page }) => {
  const held = await hold(page, '**/api/restore/upload', {
    ok: true,
    backup_time: 'now',
    version: '1.0.0',
    pre_restore_backup: 'before.tar.gz',
  });
  await page.goto('/system?tab=backup');
  await page.locator('#restore-file').setInputFiles({
    name: 'backup.tar.gz',
    mimeType: 'application/gzip',
    buffer: Buffer.from('not read by the test'),
  });
  await page.locator('#restore-upload').click();
  await typeElsewhereWhile(page, held, 'Restart Ryokan to apply it');
});

// The third way an upload can end: with no answer at all (the connection
// dropped, a proxy cut a large body). On its own page that is written
// under the button; with the page left there is nowhere to write it,
// and nothing said the restore had not been staged.
test('a_restore_upload_that_fails_elsewhere_says_so', async ({ page }) => {
  const held = gate();
  await page.route('**/api/restore/upload', async (route) => {
    await held.opened;
    await route.abort('connectionreset');
  });
  await page.goto('/system?tab=backup');
  await page.locator('#restore-file').setInputFiles({
    name: 'backup.tar.gz',
    mimeType: 'application/gzip',
    buffer: Buffer.from('not read by the test'),
  });
  await page.locator('#restore-upload').click();
  await clickSidebarLink(page, '/settings', '/settings');
  await expect(page.locator('[name="rss_interval_minutes"]')).toBeVisible();
  held.open();
  await expect(page.locator('#ryokan-toast-stack'), 'the failed upload is reported').toContainText(
    'Restore upload failed',
    { timeout: 3000 },
  );
});

// On the page that asked it is still written under the button, which
// is given back for another try.
test('a_restore_upload_that_fails_on_its_page_says_so_there', async ({ page }) => {
  await page.route('**/api/restore/upload', (route) => route.abort('connectionreset'));
  await page.goto('/system?tab=backup');
  await page.locator('#restore-file').setInputFiles({
    name: 'backup.tar.gz',
    mimeType: 'application/gzip',
    buffer: Buffer.from('not read by the test'),
  });
  await page.locator('#restore-upload').click();
  await expect(page.locator('#restore-result')).toContainText('Upload failed');
  await expect(page.locator('#restore-upload')).toBeEnabled();
  await expect(page.locator('#ryokan-toast-stack')).not.toContainText('Restore upload failed');
});

// What a restore staged from elsewhere warns of is in its toast: the
// page's own line, which lists it, is not there to be read.
test('a_restore_staged_elsewhere_keeps_its_warnings', async ({ page }) => {
  const held = await hold(page, '**/api/restore/upload', {
    ok: true,
    backup_time: 'now',
    version: '1.0.0',
    pre_restore_backup: 'before.tar.gz',
    warnings: ['This is a sanitized backup.'],
  });
  await page.goto('/system?tab=backup');
  await page.locator('#restore-file').setInputFiles({
    name: 'backup.tar.gz',
    mimeType: 'application/gzip',
    buffer: Buffer.from('not read by the test'),
  });
  await page.locator('#restore-upload').click();
  await typeElsewhereWhile(page, held, 'This is a sanitized backup.');
});
