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
