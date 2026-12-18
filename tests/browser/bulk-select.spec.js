// The library's bulk select: the page toolbar's Select with the Select
// all it brings out, Refresh all turning into Refresh selected, and
// the delete dialog's choices.
//
// The handler tests cover what each request does to the database. Only
// a browser shows that the toolbar and the dialog ask for the right
// thing: which buttons appear, what they are called at each step, and
// what the dialog sends for each combination of its switches.

import { test, expect, exec, assertHtmxLoaded, withMessage } from './harness.js';

async function openLibrary(app, page) {
  const keep = await app.seed('series', { anilist_id: 154587, title: 'Frieren' });
  const go = await app.seed('series', { anilist_id: 21, title: 'One Piece' });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  return { keep, go };
}

test('select_brings_out_select_all_and_refresh_follows_the_selection', async ({ app, page }) => {
  await openLibrary(app, page);
  const selectAll = page.locator('#bulk-select-all');
  const refresh = page.locator('#library-refresh-label');
  const cards = page.locator('a.series-card');

  // Select all is not there until Select is pressed.
  await expect(selectAll).toBeHidden();
  await expect(refresh).toHaveText('Refresh all');
  await page.locator('#bulk-select-toggle').click();
  await expect(selectAll).toBeVisible();
  await expect(selectAll).toHaveText('Select all');
  // Nothing selected yet: a click would still refresh everything.
  await expect(refresh).toHaveText('Refresh all');

  // One card: the button now refreshes that one.
  await cards.first().click();
  await expect(refresh).toHaveText('Refresh selected');
  await expect(page.locator('#bulk-action-count-num')).toHaveText('1');

  // Select all takes the rest and offers to undo itself.
  await selectAll.click();
  await expect(page.locator('#bulk-action-count-num')).toHaveText('2');
  await expect(selectAll).toHaveText('Unselect all');
  await selectAll.click();
  await expect(page.locator('#bulk-action-count-num')).toHaveText('0');
  await expect(selectAll).toHaveText('Select all');
  await expect(refresh).toHaveText('Refresh all');

  // Leaving the mode puts it all away.
  await cards.first().click();
  await expect(refresh).toHaveText('Refresh selected');
  await page.locator('#bulk-select-toggle').click();
  await expect(selectAll).toBeHidden();
  await expect(refresh).toHaveText('Refresh all');
});

// A click on the box itself is the same tick as a click on the card.
// The page's click listener cancelled the click, so the browser put the
// box back to what it was before: the card was selected with its box
// empty, and unselected with its box ticked.
test('a_click_on_a_cards_box_ticks_that_box', async ({ app, page }) => {
  const { go } = await openLibrary(app, page);
  await page.locator('#bulk-select-toggle').click();
  const card = page.locator(`#series-${go}`);
  const box = card.locator('.series-card-select');

  await box.click();
  await expect(card).toHaveClass(/selected/);
  await expect(page.locator('#bulk-action-count-num')).toHaveText('1');
  await expect(box).toBeChecked();
  await expect(card).toHaveAttribute('aria-checked', 'true');

  await box.click();
  await expect(card).not.toHaveClass(/selected/);
  await expect(page.locator('#bulk-action-count-num')).toHaveText('0');
  await expect(box).not.toBeChecked();

  // A click on the card ticks the same box, and the box unticks it.
  await card.locator('.series-cover').click();
  await expect(box).toBeChecked();
  await box.click();
  await expect(box).not.toBeChecked();
  await expect(card).not.toHaveClass(/selected/);
  expect(new URL(page.url()).pathname, 'no click followed the card').toBe('/');
});

test('refresh_selected_sends_only_the_selected_series', async ({ app, page }) => {
  const { go } = await openLibrary(app, page);
  // Answered here: the real refresh asks the metadata providers, which
  // a test must not reach. It is a background job: the request is
  // answered at once, and the page follows the job on a progress id
  // it made up, so that stream is answered here too, with the one
  // line a finished job ends on.
  let sent = null;
  let progressId = null;
  const done = { stage: 'done', kind: 'success', title: '1 series refreshed', body: null, terminal: true };
  await page.route('**/api/library/bulk/refresh?*', async (route) => {
    sent = route.request().postDataJSON();
    progressId = new URL(route.request().url()).searchParams.get('progress_id');
    await route.fulfill({ status: 202, json: { ok: true, queued: sent.series_ids.length } });
  });
  await page.route('**/api/progress/**', async (route) => {
    if (route.request().url().includes('/stream')) {
      await route.fulfill({
        status: 200,
        contentType: 'text/event-stream',
        body: `event: progress\ndata: ${JSON.stringify(done)}\n\n`,
      });
    } else {
      await route.fulfill({ json: { events: [done], next_cursor: 1, terminal: true } });
    }
  });
  await page.locator('#bulk-select-toggle').click();
  await page.locator(`#series-${go}`).click();
  await page.locator('#library-refresh-all').click();
  await expect.poll(() => sent, { timeout: 5000 }).not.toBeNull();
  expect(sent).toEqual({ series_ids: [go] });
  expect(progressId).toBeTruthy();
  await expect(page.locator('.ryokan-toast', { hasText: '1 series refreshed' })).toBeVisible();
  // A clean run ends the mode.
  await expect(page.locator('#bulk-select-all')).toBeHidden();
  await expect(page.locator('#library-refresh-label')).toHaveText('Refresh all');
});

test('the_delete_dialog_asks_for_what_its_switches_say', async ({ app, page }) => {
  const { keep, go } = await openLibrary(app, page);
  const dialog = page.locator('#bulk-delete-modal');
  const remove = page.locator('#bulk-delete-remove');
  const files = page.locator('#bulk-delete-files');
  const exclude = page.locator('#bulk-delete-exclude');
  const confirm = page.locator('#bulk-delete-confirm-btn');

  await page.locator('#bulk-select-toggle').click();
  await page.locator(`#series-${go}`).click();
  await page.locator('#bulk-action-delete-btn').click();
  await expect(dialog).toBeVisible();
  await expect(page.locator('#bulk-delete-modal-title')).toHaveText('Delete 1 series');

  // It opens on the least it can do: out of the library, files kept.
  await expect(remove).toBeChecked();
  await expect(files).not.toBeChecked();
  await expect(exclude).not.toBeChecked();
  await expect(confirm).toHaveText('Remove');

  // The button names each combination, and the exclusion is only on
  // offer while the series are being removed.
  await files.check();
  await expect(confirm).toHaveText('Remove and delete files');
  await exclude.check();
  await remove.uncheck();
  await expect(confirm).toHaveText('Delete files');
  await expect(exclude).toBeDisabled();
  await expect(exclude, 'an exclusion ticked earlier does not ride along').not.toBeChecked();
  await files.uncheck();
  await expect(confirm, 'nothing chosen, nothing to do').toBeDisabled();

  // Remove only: the request says so, the card goes, the row goes, and
  // the other series is untouched.
  await remove.check();
  await expect(confirm).toBeEnabled();
  const posted = page.waitForRequest('**/api/library/bulk/delete');
  await confirm.click();
  expect((await posted).postDataJSON()).toEqual({
    series_ids: [go],
    remove_series: true,
    delete_files: false,
    add_exclusion: false,
  });
  await expect(dialog).toBeHidden();
  await expect(page.locator(`#series-${go}`)).toHaveCount(0);
  await expect(page.locator(`#series-${keep}`)).toHaveCount(1);
  const rows = await app.sql('SELECT id FROM series ORDER BY id');
  expect(rows.map((r) => r.id)).toEqual([keep]);

  // The next opening starts from the same choice again.
  await page.locator('#bulk-select-toggle').click();
  await page.locator(`#series-${keep}`).click();
  await page.locator('#bulk-action-delete-btn').click();
  await expect(remove).toBeChecked();
  await expect(files).not.toBeChecked();
  await expect(confirm).toHaveText('Remove');
  expect(await exec(page, 'return bulkSelectedIds.size;')).toBe(1);
});

test('the_monitor_dialog_offers_the_seven_modes_and_sends_the_one_picked', async ({ app, page }) => {
  const { keep, go } = await openLibrary(app, page);
  const dialog = page.locator('#bulk-monitor-modal');
  const rows = page.locator('#bulk-monitor-options .monitor-option-btn');
  const apply = page.locator('#bulk-monitor-confirm-btn');
  let sent = null;
  // Answered here, so the choice's follow-up (a watch-list sync, the
  // sequel check) does not start in a test.
  await page.route('**/api/library/bulk/monitor', async (route) => {
    sent = route.request().postDataJSON();
    await route.fulfill({ json: { succeeded: sent.series_ids, failed: [] } });
  });

  await page.locator('#bulk-select-toggle').click();
  await page.locator('#bulk-select-all').click();
  await page.locator('#bulk-action-monitor-btn').click();
  await expect(dialog).toBeVisible();

  // The same rows as the Add New dialog, in the same order.
  await expect(rows.locator('.monitor-option-label')).toHaveText([
    'All Episodes',
    'Future Episodes',
    'Missing Episodes',
    'Existing Episodes',
    'Sync from AL/MAL',
    'Future Seasons',
    'None',
  ]);
  // Nothing is chosen for a whole selection until one is clicked.
  await expect(page.locator('#bulk-monitor-options .monitor-option-btn.active')).toHaveCount(0);
  await expect(apply).toBeDisabled();
  // No account is linked: the sync row cannot be picked.
  await expect(rows.nth(4)).toBeDisabled();

  await rows.nth(5).click();
  await expect(rows.nth(5)).toHaveClass(/active/);
  await expect(apply).toBeEnabled();
  await apply.click();
  await expect.poll(() => sent, { timeout: 5000 }).not.toBeNull();
  expect(sent.mode).toBe('future_seasons');
  expect([...sent.series_ids].sort((a, b) => a - b)).toEqual([keep, go].sort((a, b) => a - b));
});
