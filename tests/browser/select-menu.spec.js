// The list a <select> opens.
//
// A select's own list is drawn by the browser and takes none of the
// theme, so `base.js` stops it from opening and shows the app's menu
// (`.select-menu`) at the select instead. The select stays the form's
// control: choosing a row has to be the `change` a real pick is, for
// inline handlers, htmx triggers and page scripts alike. Only a
// browser shows that: the press being stopped, the list drawn where
// the select is and on top of a dialog, the keys, and what a pick
// sets off.
//
// Playwright's `selectOption` sets a select directly and never opens
// a list, so the rest of the suite does not pass through this code.

import { test, expect, assertHtmxLoaded, exec } from './harness.js';

const menu = (page) => page.locator('.select-menu');
const rows = (page) => page.locator('.select-menu .dropdown-item');
const current = (page) => page.locator('.select-menu .dropdown-item.is-current');

// The options a select offers, as the list should show them.
const labels = (select) =>
  select.evaluate((el) =>
    Array.from(el.options)
      .filter((o) => !o.hidden)
      .map((o) => o.label),
  );

test('a_select_opens_the_apps_list_and_a_pick_is_a_real_change', async ({ page, app }) => {
  await app.seed('config_default');
  await page.goto('/settings?tab=general');
  await assertHtmxLoaded(page);
  const select = page.locator('#title_language');
  const before = await select.inputValue();
  const target = before === 'native' ? 'English' : 'Native';

  // Count what a pick sets off, and see whether the press that would
  // open the browser's list was stopped.
  await select.evaluate((el) => {
    window.__changes = 0;
    window.__inputs = 0;
    el.addEventListener('change', () => (window.__changes += 1));
    el.addEventListener('input', () => (window.__inputs += 1));
    el.addEventListener('mousedown', (ev) => (window.__pressStopped = ev.defaultPrevented));
  });

  await select.click();
  await expect(menu(page)).toBeVisible();
  expect(await page.evaluate(() => window.__pressStopped)).toBe(true);
  await expect(select).toBeFocused();
  await expect(rows(page)).toHaveText(await labels(select));
  // The option in force is marked, and the list starts on it.
  await expect(page.locator('.select-menu .dropdown-item.active')).toHaveCount(1);
  await expect(current(page)).toHaveClass(/active/);

  // Drawn at the select: under it, starting at its left edge, at
  // least as wide.
  const at = await select.boundingBox();
  const list = await menu(page).boundingBox();
  expect(list.y).toBeGreaterThanOrEqual(at.y + at.height);
  expect(Math.abs(list.x - at.x)).toBeLessThanOrEqual(1);
  expect(list.width).toBeGreaterThanOrEqual(at.width - 1);

  // A row is the pick: the select changes, its handler runs (this one
  // remembers the language in the browser), and the list is gone.
  await rows(page).filter({ hasText: target }).click();
  await expect(menu(page)).toHaveCount(0);
  await expect(select).toHaveValue(target.toLowerCase());
  await expect(select).toBeFocused();
  expect(await page.evaluate(() => [window.__inputs, window.__changes])).toEqual([1, 1]);
  expect(await page.evaluate(() => localStorage.getItem('titleLanguage'))).toBe(
    target.toLowerCase(),
  );

  // The row already in force changes nothing.
  await select.click();
  await rows(page).filter({ hasText: target }).click();
  await expect(menu(page)).toHaveCount(0);
  expect(await page.evaluate(() => window.__changes)).toBe(1);

  // A second press on the select closes it, and so does a click
  // anywhere else. Neither changes the select.
  await select.click();
  await expect(menu(page)).toBeVisible();
  await select.click();
  await expect(menu(page)).toHaveCount(0);
  await select.click();
  await expect(menu(page)).toBeVisible();
  await page.locator('.page-toolbar, h1, h2').first().click();
  await expect(menu(page)).toHaveCount(0);
  await expect(select).toHaveValue(target.toLowerCase());
});

test('the_list_is_worked_from_the_keyboard', async ({ page, app }) => {
  await app.seed('config_default');
  await page.goto('/settings?tab=general');
  await assertHtmxLoaded(page);
  const select = page.locator('#title_language');
  const names = await labels(select);
  await select.evaluate((el, value) => {
    el.value = value;
  }, 'english');
  await select.focus();

  // Space opens it on the option in force.
  await page.keyboard.press('Space');
  await expect(menu(page)).toBeVisible();
  await expect(current(page)).toHaveText('English');

  // The arrows move the mark and stop at either end.
  await page.keyboard.press('ArrowDown');
  await expect(current(page)).toHaveText(names[1]);
  // The focus stays on the select, so the row the keys land on is
  // spoken through a live region, and the list says what it is.
  await expect(menu(page)).toHaveAttribute('role', 'listbox');
  await expect(current(page)).toHaveAttribute('role', 'option');
  await expect(page.locator('#select-menu-live')).toHaveText(`${names[1]}, 2 of ${names.length}`);
  await page.keyboard.press('End');
  await expect(current(page)).toHaveText(names[names.length - 1]);
  await page.keyboard.press('ArrowDown');
  await expect(current(page)).toHaveText(names[names.length - 1]);
  await page.keyboard.press('Home');
  await expect(current(page)).toHaveText(names[0]);

  // Escape closes it and changes nothing.
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('Escape');
  await expect(menu(page)).toHaveCount(0);
  await expect(select).toHaveValue('english');
  await expect(select).toBeFocused();

  // Typing goes to the row that starts with it, and Enter takes it.
  await page.keyboard.press('Alt+ArrowDown');
  await expect(menu(page)).toBeVisible();
  await page.keyboard.type('n');
  await expect(current(page)).toHaveText('Native');
  await page.keyboard.press('Enter');
  await expect(menu(page)).toHaveCount(0);
  await expect(select).toHaveValue('native');

  // Tab closes it and moves on.
  await page.keyboard.press('Space');
  await expect(menu(page)).toBeVisible();
  await page.keyboard.press('Tab');
  await expect(menu(page)).toHaveCount(0);
  await expect(select).not.toBeFocused();
  await expect(select).toHaveValue('native');
});

test('in_a_dialog_the_list_is_on_top_and_escape_closes_it_first', async ({ page, app }) => {
  await app.seed('download_client', { name: 'Torrent Box', is_default: true });
  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);
  await exec(page, 'openIndexerAddModal();');
  const kind = page.locator('#indexer-modal-body select[name="kind"]');
  const clients = page.locator('#indexer-modal-body select[name="download_client_id"]');
  await kind.waitFor({ state: 'visible', timeout: 5000 });
  const dialog = page.locator('.modal-backdrop', { has: kind });
  await expect(dialog).toBeVisible();

  // The list opens over the dialog, and a row in it can be pressed.
  await clients.click();
  await expect(menu(page)).toBeVisible();
  await expect(rows(page).filter({ hasText: 'Torrent Box' })).toHaveCount(1);
  await rows(page).filter({ hasText: 'Torrent Box' }).click();
  await expect(menu(page)).toHaveCount(0);
  await expect(clients.locator('option:checked')).toContainText('Torrent Box');
  await expect(dialog).toBeVisible();

  // The form's own script hears a pick: a newznab indexer cannot use
  // a torrent client, so that option is taken away, and the list
  // leaves a hidden option out.
  await kind.click();
  await rows(page).filter({ hasText: /newznab/i }).first().click();
  await expect(kind).toHaveValue('newznab');
  await clients.click();
  await expect(menu(page)).toBeVisible();
  await expect(rows(page)).toHaveText(await labels(clients));
  await expect(rows(page).filter({ hasText: 'Torrent Box' })).toHaveCount(0);

  // Escape closes the list and leaves the dialog. The next one
  // closes the dialog.
  await page.keyboard.press('Escape');
  await expect(menu(page)).toHaveCount(0);
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
});

test('a_filter_that_submits_on_change_still_does', async ({ page }) => {
  await page.goto('/system?tab=logs');
  await assertHtmxLoaded(page);
  const level = page.locator('#filter-level');
  await level.click();
  await expect(menu(page)).toBeVisible();
  await rows(page).filter({ hasText: 'Warn' }).click();
  await expect(page).toHaveURL(/level=warn/);
  await expect(page.locator('#filter-level')).toHaveValue('warn');
  await expect(menu(page)).toHaveCount(0);
});
