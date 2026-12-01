// Library Import's review: one row per series over a bar.
//
// What a row or the bar does to the preview (skip, monitor, mode,
// match) is covered where it is handled, in
// `handlers::system::manual_import`'s tests. Only a browser shows the
// part the page's script does, and that the forms are wired to htmx:
// - a row's file list, once opened, stays open when the row or the
//   whole list is swapped (the server does not know which were open);
// - the bar's box ticks and unticks every row, shows a dash when only
//   some are ticked, and its two selects apply as soon as they are
//   changed;
// - the match search opens in the row, one at a time, and closes on
//   Escape and on a click outside, like a menu.
//
// The preview is the `import_review` seed: Alpha (two candidates) and
// Beta would be new series, Gamma has no match. It lives in the app's
// memory, not its database, so a change is read back by loading the
// page again: the server draws the review from the preview it holds.
//
// A swap is waited for through something only the server's answer
// carries (an option's `selected` attribute, a row's class), never
// through the thing being checked, so a check cannot pass on the row
// from before the swap.

import {
  test,
  expect,
  assertDomContains,
  assertHtmxHandledInPlace,
  assertHtmxLoaded,
  withMessage,
} from './harness.js';

async function openReview(page, app) {
  const id = await app.seed('import_review');
  await page.goto(`/library/import?session=${id}`);
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await expect(page.locator('.import-group')).toHaveCount(3);
  return `${app.baseURL}/library/import?session=${id}`;
}

const row = (page, idx) => page.locator(`#import-group-${idx}`);
const files = (page, idx) => page.locator(`details[data-import-files="${idx}"]`);
const selectedCount = (page) => page.locator('#import-confirm .import-bar-select .checkbox-row');
// The bar's box in one of its three states. Part-ticked is a mark the
// server writes, a dash the stylesheet draws from it (read here as the
// pseudo-element's shape: wider than tall, where a tick is taller than
// wide), and the `indeterminate` property the page's script sets from
// it after each swap.
async function expectBox(page, state) {
  const box = page.locator('#import-select-all');
  await expect(box).toHaveJSProperty('checked', state === 'all');
  await expect(box).toHaveJSProperty('indeterminate', state === 'partial');
  if (state === 'partial') await expect(box).toHaveAttribute('data-partial');
  else await expect(box).not.toHaveAttribute('data-partial');
  const mark = await box.evaluate((el) => {
    const after = getComputedStyle(el, '::after');
    if (after.content === 'none') return 'none';
    return parseFloat(after.width) > parseFloat(after.height) ? 'dash' : 'tick';
  });
  expect(mark).toBe({ all: 'tick', partial: 'dash', none: 'none' }[state]);
}

// A pick list (Monitor on a row, Monitor and Files in the bar) is the
// app's dropdown on a <details>. `data-value` is the choice the server
// drew it with, and each row of its menu is the button that posts one.
const drawn = (page, id, value) => expect(page.locator(`#${id}`)).toHaveAttribute('data-value', value);
async function pick(page, id, value) {
  const list = page.locator(`#${id}`);
  await list.locator('summary').click();
  await expect(list).toHaveAttribute('open');
  await list.locator(`.dropdown-item[value="${value}"]`).click();
}

test('a_rows_open_files_stay_open_across_its_swaps', async ({ page, app }) => {
  const url = await openReview(page, app);
  await expect(selectedCount(page)).toHaveText('2 of 2 selected');

  // The files are behind the line that counts them.
  await expect(files(page, 0)).not.toHaveAttribute('open');
  await row(page, 0).locator('.import-files-summary').click();
  await expect(files(page, 0)).toHaveAttribute('open');
  await expect(files(page, 0).locator('tbody tr')).toHaveCount(2);

  // The row's monitor choice swaps the row. Its files are open after.
  await pick(page, 'import-monitor-0', 'missing');
  await drawn(page, 'import-monitor-0', 'missing');
  await expect(files(page, 0)).toHaveAttribute('open');

  // Unticking a file swaps the row too.
  await files(page, 0).locator('tbody input[type="checkbox"]').first().uncheck();
  await expect(files(page, 0).locator('.import-group-counts')).toContainText('1 excluded');
  await expect(files(page, 0)).toHaveAttribute('open');

  // Another row's box leaves this one alone, and the bar counts it.
  await page.locator('#import-pick-1').uncheck();
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  await expect(selectedCount(page)).toHaveText('1 of 2 selected');
  await withMessage(expectBox(page, 'partial'), 'one of two ticked');
  await expect(files(page, 1)).toHaveCount(0);
  await expect(files(page, 0)).toHaveAttribute('open');

  await withMessage(assertHtmxHandledInPlace(page, url), 'rows swapped in place');
  await withMessage(assertDomContains(page, 'Gamma'), 'the other rows are still there');

  // The server holds all of it.
  await page.reload();
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  await expect(page.locator('#import-pick-1')).not.toBeChecked();
  await drawn(page, 'import-monitor-0', 'missing');
  await expect(files(page, 0).locator('.import-group-counts')).toContainText('1 excluded');
});

test('the_bar_ticks_every_row_and_sets_their_defaults', async ({ page, app }) => {
  const url = await openReview(page, app);
  const all = page.locator('#import-select-all');
  const importButton = page.locator('#import-confirm .btn-primary');
  const note = page.locator('#import-confirm .import-bar-note');

  // A series with no match cannot be ticked and is not counted.
  await expect(page.locator('#import-pick-2')).toBeDisabled();
  await expect(all).toBeChecked();
  await withMessage(expectBox(page, 'all'), 'every series ticked');
  await expect(importButton).toHaveText('Import 3 files (3.0 KiB)');
  await expect(note).toHaveCount(0);

  await row(page, 1).locator('.import-files-summary').click();
  await expect(files(page, 1)).toHaveAttribute('open');

  // Untick everything. Nothing is left to import or to apply to.
  await all.uncheck();
  await expect(selectedCount(page)).toHaveText('0 of 2 selected');
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  await expect(importButton).toBeDisabled();
  await expect(note).toContainText('Nothing to import.');
  await withMessage(expectBox(page, 'none'), 'no series ticked');

  // And back. The list was drawn again whole, and the open files
  // are open in it.
  await all.check();
  await expect(selectedCount(page)).toHaveText('2 of 2 selected');
  await expect(row(page, 1)).not.toHaveClass(/import-group-skipped/);
  await expect(files(page, 1)).toHaveAttribute('open');
  await expect(files(page, 0)).not.toHaveAttribute('open');
  await expect(note).toHaveCount(0);

  // One monitor choice for every ticked series, as soon as it is
  // changed. A row that is not ticked keeps its own.
  await page.locator('#import-pick-0').uncheck();
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  // Some ticked and some not: the bar's box is a dash, and a click on
  // it ticks them all.
  await withMessage(expectBox(page, 'partial'), 'one of two ticked');
  await all.click();
  await expect(selectedCount(page)).toHaveText('2 of 2 selected');
  await withMessage(expectBox(page, 'all'), 'the dash ticks them all');
  await page.locator('#import-pick-0').uncheck();
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  await pick(page, 'import-bar-monitor', 'missing');
  await drawn(page, 'import-monitor-1', 'missing');
  await page.locator('#import-pick-0').check();
  await drawn(page, 'import-monitor-0', 'future');
  await pick(page, 'import-bar-monitor', 'all');
  await drawn(page, 'import-monitor-0', 'all');
  await drawn(page, 'import-monitor-1', 'all');
  await drawn(page, 'import-bar-monitor', 'all');
  await expect(files(page, 1)).toHaveAttribute('open');

  // How the files arrive applies as soon as it is changed.
  await pick(page, 'import-bar-mode', 'move');
  await drawn(page, 'import-bar-mode', 'move');

  await withMessage(assertHtmxHandledInPlace(page, url), 'the list swapped in place');

  await page.reload();
  await drawn(page, 'import-monitor-0', 'all');
  await drawn(page, 'import-monitor-1', 'all');
  await drawn(page, 'import-bar-monitor', 'all');
  await drawn(page, 'import-bar-mode', 'move');
});

test('the_match_search_opens_in_the_row_and_closes_like_a_menu', async ({ page, app }) => {
  const url = await openReview(page, app);
  const pop = (idx) => row(page, idx).locator('details.import-picker-pop');
  const toggle = (idx) => pop(idx).locator('summary');

  // A row with no match has its search open in place, not behind the
  // magnifier.
  await expect(pop(2)).toHaveCount(0);
  await expect(row(page, 2).locator('details.import-picker')).toHaveAttribute('open');

  // The magnifier opens the search with the cursor in its box.
  await toggle(0).click();
  await expect(pop(0)).toHaveAttribute('open');
  await expect(page.locator('#import-picker-q-0')).toBeFocused();

  // Escape closes it and hands the focus back.
  await page.keyboard.press('Escape');
  await expect(pop(0)).not.toHaveAttribute('open');
  await expect(toggle(0)).toBeFocused();

  // So does a click anywhere else.
  await toggle(0).click();
  await expect(pop(0)).toHaveAttribute('open');
  await page.locator('.page-toolbar h2').click();
  await expect(pop(0)).not.toHaveAttribute('open');

  // One at a time. (The lower row's first: an open panel hangs over
  // the row under it.)
  await toggle(1).click();
  await expect(pop(1)).toHaveAttribute('open');
  await toggle(0).click();
  await expect(pop(0)).toHaveAttribute('open');
  await expect(pop(1)).not.toHaveAttribute('open');

  // The match in force is marked and cannot be pressed. Any other
  // line is the button that takes it.
  const lines = pop(0).locator('.import-pick-row');
  await expect(lines).toHaveCount(2);
  await expect(lines.nth(0)).toBeDisabled();
  await expect(lines.nth(0).locator('.import-pick-state')).toHaveText('Current');
  await lines.nth(1).click();
  await expect(row(page, 0).locator('.import-match-title')).toHaveText('Alpha Returns');
  await expect(pop(0)).not.toHaveAttribute('open');
  await expect(row(page, 0).locator('.import-row-from')).toContainText('Alpha');

  await withMessage(assertHtmxHandledInPlace(page, url), 'the row swapped in place');
  await withMessage(assertDomContains(page, 'Beta'), 'the other rows are still there');

  // "None of these" drops the match: the row waits for one, with its
  // search open, and no longer counts.
  await toggle(1).click();
  await pop(1).getByRole('button', { name: 'None of these' }).click();
  await expect(row(page, 1)).toHaveClass(/import-group-nomatch/);
  await expect(row(page, 1).locator('details.import-picker')).toHaveAttribute('open');
  await expect(page.locator('#import-pick-1')).toBeDisabled();
  await expect(selectedCount(page)).toHaveText('1 of 1 selected');

  await page.reload();
  await expect(row(page, 0).locator('.import-match-title')).toHaveText('Alpha Returns');
  await expect(row(page, 1)).toHaveClass(/import-group-nomatch/);
});

test('the_pick_lists_are_the_apps_own_dropdown', async ({ page, app }) => {
  await openReview(page, app);
  // No <select> on the review: each choice here applies the moment
  // its row is chosen, so the rows are the buttons that post it.
  await expect(page.locator('.subpage select')).toHaveCount(0);

  // The bar's two stand beside its Import button and are as tall.
  const height = (selector) =>
    page.locator(selector).evaluate((el) => el.getBoundingClientRect().height);
  const button = await height('#import-confirm .btn-primary');
  expect(await height('#import-bar-monitor summary')).toBe(button);
  expect(await height('#import-bar-mode summary')).toBe(button);

  // The bar sits at the bottom of the window, so its menus open
  // upward: the whole menu is above its trigger.
  const monitor = page.locator('#import-bar-monitor');
  const mode = page.locator('#import-bar-mode');
  await monitor.locator('summary').click();
  const menu = monitor.locator('.dropdown-menu');
  await expect(menu).toBeVisible();
  const menuBox = await menu.boundingBox();
  const triggerBox = await monitor.locator('summary').boundingBox();
  expect(menuBox.y + menuBox.height).toBeLessThanOrEqual(triggerBox.y);
  expect(menuBox.y).toBeGreaterThanOrEqual(0);

  // Every mode is a row, the one in force is marked, and the sync row
  // cannot be chosen while no account is linked.
  await expect(menu.locator('.dropdown-item')).toHaveCount(7);
  await expect(menu.locator('.dropdown-item.active')).toHaveText('Future Episodes');
  await expect(menu.locator('.dropdown-item[value="sync"]')).toBeDisabled();

  // It closes like a menu: Escape (the focus goes back to it), opening
  // another one, a click anywhere else.
  await page.keyboard.press('Escape');
  await expect(monitor).not.toHaveAttribute('open');
  await expect(monitor.locator('summary')).toBeFocused();
  await monitor.locator('summary').click();
  await expect(monitor).toHaveAttribute('open');
  await mode.locator('summary').click();
  await expect(mode).toHaveAttribute('open');
  await expect(monitor).not.toHaveAttribute('open');
  await page.locator('.page-toolbar h2').click();
  await expect(mode).not.toHaveAttribute('open');

  // A row's opens under its trigger while there is room for it.
  const rowList = page.locator('#import-monitor-0');
  await rowList.locator('summary').click();
  await expect(rowList.locator('.dropdown-menu')).toBeVisible();
  const rowMenu = await rowList.locator('.dropdown-menu').boundingBox();
  const rowTrigger = await rowList.locator('summary').boundingBox();
  expect(rowMenu.y).toBeGreaterThanOrEqual(rowTrigger.y + rowTrigger.height);
});
