// What the series page says when something is refused or fails, and a
// few states it used to draw wrong.
//
// A handler answers an error as plain text on a 4xx or 5xx. htmx does
// not swap that (`noSwap`), and the page's own `fetch` calls read it
// with `resp.json()`, which gave nothing: a refused Re-classify looked
// like a dead button, and a failed search said "Auto search failed" and
// no more.

import { test, expect } from './harness.js';

function collectErrors(page) {
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  return errors;
}

function row(page, episode) {
  return page.locator('.episode-table tbody tr').filter({
    has: page.locator('.ep-col-num', { hasText: new RegExp(`^\\s*${episode}\\s*$`) }),
  });
}

async function forcedRefresh(page) {
  await page.evaluate(() => refreshEpisodeRows({ force: true }));
  await page.waitForFunction(() => !dlPoll.refreshing);
}

const toasts = (page) => page.locator('#ryokan-toast-stack .ryokan-toast');

async function tagged(app, seriesId, episode, state) {
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state, source, resolution) " +
      "VALUES (?, ?, 'WEB-1080p', ?, 'Web', '1080p')",
    seriesId,
    episode,
    state,
  );
}

test('a_refused_reclassify_and_apply_say_why', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7401, title: 'Refused Rows', episodes: 3 });
  await tagged(app, seriesId, 2, 'completed');
  await page.route('**/api/library/reclassify-episode', (route) =>
    route.fulfill({
      status: 409,
      contentType: 'text/plain',
      body: 'This episode has a manual override. Clear it to classify the file again.',
    }),
  );
  await page.route('**/api/library/manual-override', (route) =>
    route.fulfill({ status: 409, contentType: 'text/plain', body: 'Episode 2 has no file or download to tag.' }),
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await row(page, 2).locator('.btn-episode-override').click();
  await expect(page.locator('#override-modal')).toBeVisible();
  await page.locator('#override-modal button', { hasText: 'Re-classify' }).click();
  await expect(toasts(page).filter({ hasText: 'Clear it to classify the file again.' })).toHaveCount(1);
  await expect(toasts(page).first()).toHaveClass(/ryokan-toast-error/);

  await page.locator('#override-modal button', { hasText: 'Apply' }).click();
  await expect(toasts(page).filter({ hasText: 'Episode 2 has no file or download to tag.' })).toHaveCount(1);
  // The dialog stays: nothing was applied.
  await expect(page.locator('#override-modal')).toBeVisible();
  expect(errors).toEqual([]);
});

test('an_element_with_its_own_failure_handler_is_reported_once', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7402, title: 'Menu Rows', episodes: 3 });
  await page.route('**/api/library/monitoring', (route) =>
    route.fulfill({ status: 500, contentType: 'text/plain', body: 'database is locked' }),
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await page.locator('#monitor-mode [data-menu-trigger]').click();
  await page.locator('#monitor-mode [data-monitor-mode="all"]').click();
  await expect(toasts(page).filter({ hasText: 'Monitoring not changed' })).toHaveCount(1);
  await page.waitForTimeout(200);
  await expect(toasts(page)).toHaveCount(1);
});

test('the_override_button_is_off_with_nothing_to_tag', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7403, title: 'Empty Rows', episodes: 3 });
  await tagged(app, seriesId, 2, 'completed');
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  const empty = row(page, 1).locator('.btn-episode-override');
  await expect(empty).toBeDisabled();
  await expect(row(page, 2).locator('.btn-episode-override')).toBeEnabled();

  // A refresh that changes nothing writes nothing: the script's rule is
  // the template's.
  const rendered = await page.evaluate(() => document.querySelector('.episode-table tbody').innerHTML);
  await forcedRefresh(page);
  expect(await page.evaluate(() => document.querySelector('.episode-table tbody').innerHTML)).toBe(rendered);

  // A grab starts for episode 1: there is something to tag now.
  await page.route('**/api/series/*/download-progress', (route) => route.fulfill({ json: [] }));
  await tagged(app, seriesId, 1, 'failed');
  await forcedRefresh(page);
  await expect(empty).toBeEnabled();
  expect(errors).toEqual([]);
});

test('a_failed_search_gives_the_servers_reason', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7404, title: 'Search Reasons', episodes: 3 });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await page.route('**/api/series/*/auto-search?**', (route) =>
    route.fulfill({
      status: 502,
      contentType: 'text/plain',
      body: 'qbit login failed: error sending request for url (http://127.0.0.1:1/)',
    }),
  );
  await page.locator('#btn-auto-search').click();
  const failed = toasts(page).filter({ hasText: 'Auto search failed' });
  await expect(failed).toContainText('qbit login failed: error sending request');
  await expect(page.locator('#btn-auto-search')).toBeEnabled();

  await page.route('**/api/series/*/auto-search/2?**', (route) =>
    route.fulfill({ status: 400, contentType: 'text/plain', body: 'Download client not configured' }),
  );
  await row(page, 2).locator('.btn-episode-search').click();
  await expect(toasts(page).filter({ hasText: 'Episode 2 search failed' })).toContainText(
    'Download client not configured',
  );
});

test('a_batch_search_that_finds_nothing_is_not_an_error', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7412, title: 'Batch Rows', episodes: 3 });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await page.route('**/api/series/*/search-batch?**', (route) =>
    route.fulfill({ status: 404, contentType: 'text/plain', body: 'No batch release found' }),
  );
  await page.evaluate(() => searchBatchReleases(document.getElementById('btn-auto-search')));
  await expect(toasts(page).filter({ hasText: 'No batch release found' })).toHaveCount(1);
  await expect(page.locator('#ryokan-toast-stack .ryokan-toast-error')).toHaveCount(0);
});

test('a_reload_during_a_search_leaves_no_failure_behind', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7405, title: 'Reload Rows', episodes: 3 });
  // The search is still out when the page is loaded again.
  await page.route('**/api/series/*/auto-search?**', () => {});
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await page.locator('#btn-auto-search').click();
  await expect(toasts(page).filter({ hasText: 'Searching monitored episodes' })).toHaveCount(1);

  await page.reload();
  await page.waitForLoadState('domcontentloaded');
  await expect(page.locator('.episode-table')).toBeVisible();
  await page.waitForTimeout(500);
  await expect(toasts(page).filter({ hasText: 'Auto search failed' })).toHaveCount(0);
  await expect(page.locator('#ryokan-toast-stack .ryokan-toast-error')).toHaveCount(0);
});

test('a_search_that_ends_draws_the_rows_again', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7406, title: 'Ended Rows', episodes: 3 });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await expect(row(page, 1)).toHaveClass(/ep-row-missing/);

  // The search grabbed episode 1 while the page had no request of its
  // own to hear it from (it was loaded again meanwhile).
  await page.route('**/api/series/*/download-progress', (route) => route.fulfill({ json: [] }));
  await tagged(app, seriesId, 1, 'grabbed');
  await page.evaluate(() =>
    document.dispatchEvent(
      new CustomEvent('ryokan:progress-ended', { detail: { progressId: 'p_x', category: 'auto_search', event: null } }),
    ),
  );
  await expect(row(page, 1)).toHaveClass(/ep-row-queued/);
});

test('the_season_badge_counts_downloads_that_were_not_imported', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7407, title: 'Badge Rows', episodes: 3 });
  // Finished in the client, never moved into the library
  // (post-processing off).
  for (const episode of [1, 2, 3]) await tagged(app, seriesId, episode, 'completed');
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  const badge = page.locator('.season-header-left .season-badge');
  await expect(badge).toHaveText('3 / 3');
  await forcedRefresh(page);
  await expect(badge).toHaveText('3 / 3');
  await expect(badge).toHaveClass(/season-badge-complete/);

  // A speed under a MiB a second is not "0 MiB/s".
  expect(await page.evaluate(() => [formatSpeed(33 * 1024), formatSpeed(3.5 * 1024 * 1024), formatSpeed(0)])).toEqual([
    '33 KiB/s',
    '3.5 MiB/s',
    '',
  ]);
});

test('an_open_dialog_drops_mark_failed_once_the_grab_has_ended', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7408, title: 'History Rows', episodes: 3 });
  await tagged(app, seriesId, 2, 'grabbed');
  let imported = false;
  await page.route('**/api/series/*/download-progress', (route) => route.fulfill({ json: [] }));
  await page.route('**/api/series/*/grab-history/2', (route) =>
    route.fulfill({
      json: [
        {
          id: 5,
          release_title: '[Group] History Rows - 02 (1080p)',
          quality_tag: 'WEB-1080p',
          size_bytes: 0,
          grabbed_at: '2026-12-01 10:00:00',
          state: imported ? 'completed' : 'grabbed',
          is_batch: false,
          grab_hash: '',
          grab_match_summary: '',
          client_content_path: '',
        },
      ],
    }),
  );
  await page.goto(`/series/${seriesId}`);
  await expect(row(page, 2)).toHaveClass(/ep-row-queued/);
  await row(page, 2).locator('.ep-title-btn').click();
  const markFailed = page.locator('#grab-history-body button', { hasText: 'Mark failed' });
  await expect(markFailed).toHaveCount(1);

  // The import lands while the dialog is open.
  imported = true;
  await app.sql(
    "UPDATE episode_quality_tags SET state = 'completed' WHERE series_id = ? AND episode_number = 2",
    seriesId,
  );
  await forcedRefresh(page);
  await expect(row(page, 2)).toHaveClass(/ep-row-have/);
  await expect(markFailed).toHaveCount(0);
  await expect(page.locator('#grab-history-body')).toContainText('IMPORTED');
  expect(errors).toEqual([]);
});
