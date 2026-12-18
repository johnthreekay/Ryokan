// The episode dialog's Cancel download and Mark failed, on a real
// series page.
//
// Cancel download used to show only for a row drawn as queued, which a
// row with a file never is: an upgrade downloading for an episode that
// is on disk could not be cancelled from its dialog. The button now
// follows the progress poll, which is what knows a download is under
// way.
//
// A download can hold more than the episode it is cancelled from. The
// dialog asks the server what the cancel would remove before it asks
// the person, and names a pack whole.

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

// What the download client holds for the series, as the progress poll
// reports it: one download under way for `episode`.
async function downloading(page, episode) {
  await page.route('**/api/series/*/download-progress', (route) =>
    route.fulfill({
      json: [
        {
          episode,
          progress: 0.4,
          speed: 0,
          state: 'downloading',
          state_kind: 'downloading',
          hash: 'b'.repeat(40),
          imported: false,
          seeding_done: false,
        },
      ],
    }),
  );
}

test('cancel_download_is_offered_for_an_upgrade_in_flight', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7201, title: 'Upgrade Rows', episodes: 3 });
  // Episode 2 has a file as far as the page knows, and episode 3 has
  // one with nothing downloading.
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES " +
      "(?, 2, 'WEB 720p', 'completed'), (?, 3, 'WEB 720p', 'completed')",
    seriesId,
    seriesId,
  );
  await downloading(page, 2);
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await expect(row(page, 2)).toHaveClass(/ep-row-have/);

  await row(page, 2).locator('.ep-title-btn').click();
  await expect(page.locator('#ep-detail-modal')).toBeVisible();
  await expect(page.locator('#btn-cancel-pending')).toBeVisible();
  await page.keyboard.press('Escape');

  await row(page, 3).locator('.ep-title-btn').click();
  await expect(page.locator('#ep-detail-title')).toHaveText('Episode 3');
  await expect(page.locator('#btn-cancel-pending')).toBeHidden();
  expect(errors).toEqual([]);
});

test('cancel_names_a_pack_before_it_removes_it', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7202, title: 'Pack Rows', episodes: 3 });
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES " +
      "(?, 2, 'BD 1080p', 'grabbed'), (?, 3, 'BD 1080p', 'grabbed')",
    seriesId,
    seriesId,
  );
  const asked = [];
  await page.route('**/api/series/*/cancel-pending/*', (route) => {
    const url = new URL(route.request().url());
    asked.push(url.search);
    if (url.searchParams.get('preview') === 'true') {
      return route.fulfill({
        json: {
          ok: true,
          preview: true,
          downloads: 1,
          whole_download_needed: true,
          episodes: ['E02-E03'],
          other_series: [{ title: 'Pack Rows Specials', episodes: ['E01'] }],
        },
      });
    }
    return route.fulfill({ json: { ok: true, cancelled: 1, torrent_failures: [] } });
  });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await row(page, 2).locator('.ep-title-btn').click();
  await page.locator('#btn-cancel-pending').click();
  const question = page.locator('#ryokan-confirm-modal');
  await expect(question).toBeVisible();
  await expect(question).toContainText('E02-E03');
  await expect(question).toContainText('Pack Rows Specials');
  expect(asked, 'nothing is cancelled before the answer').toEqual(['?preview=true']);

  await page.locator('#ryokan-confirm-yes').click();
  await expect.poll(() => asked).toEqual(['?preview=true', '?whole_download=true']);
  await expect(page.locator('#ep-detail-modal')).toBeHidden();
  await expect(page.locator('.ryokan-toast-success')).toContainText('The pack was removed from the download client.');
  expect(errors).toEqual([]);
});

// The answer of a cancel whose download client would not delete the
// download lists it in `torrent_failures`. The page said "Episode 2
// canceled" and nothing about the download that carried on.
test('a_cancel_the_client_refused_says_the_download_is_still_there', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7203, title: 'Refused Rows', episodes: 3 });
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES " +
      "(?, 2, 'WEB 1080p', 'grabbed'), (?, 3, 'WEB 1080p', 'grabbed')",
    seriesId,
    seriesId,
  );
  await page.route('**/api/series/*/cancel-pending/*', (route) => {
    const url = new URL(route.request().url());
    if (url.searchParams.get('preview') === 'true') {
      return route.fulfill({ json: { ok: true, preview: true, downloads: 1, whole_download_needed: false } });
    }
    return route.fulfill({
      json: url.pathname.endsWith('/2')
        ? { ok: true, cancelled: 1, torrent_failures: ['[Group] Show - 02: connection refused'] }
        : { ok: true, cancelled: 0, torrent_failures: [], note: "Nothing was downloading. The episode's state was corrected." },
    });
  });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await row(page, 2).locator('.ep-title-btn').click();
  await page.locator('#btn-cancel-pending').click();
  await page.locator('#ryokan-confirm-yes').click();
  const warning = page.locator('.ryokan-toast-warn');
  await expect(warning).toContainText('the download is still in the client');
  await expect(warning).toContainText('[Group] Show - 02: connection refused');

  // Nor is a cancel that found nothing to cancel a success.
  await row(page, 3).locator('.ep-title-btn').click();
  await page.locator('#btn-cancel-pending').click();
  await page.locator('#ryokan-confirm-yes').click();
  await expect(page.locator('.ryokan-toast', { hasText: 'Nothing to cancel for episode 3' })).toContainText(
    'Nothing was downloading.',
  );
  await expect(page.locator('.ryokan-toast-success')).toHaveCount(0);
});

// With neither of its buttons showing, the dialog's footer was an empty
// strip under it.
test('the_footer_is_there_only_for_its_buttons', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7204, title: 'Footer Rows', episodes: 3 });
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES (?, 2, 'WEB 1080p', 'grabbed')",
    seriesId,
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  const footer = page.locator('#ep-detail-footer');

  await row(page, 1).locator('.ep-title-btn').click();
  await expect(page.locator('#ep-detail-modal')).toBeVisible();
  await expect(footer).toBeHidden();
  await page.keyboard.press('Escape');

  await row(page, 2).locator('.ep-title-btn').click();
  await expect(footer).toBeVisible();
  await expect(page.locator('#btn-cancel-pending')).toBeVisible();
  // The grab ends while the dialog is open: the button goes, and the
  // strip with it.
  await app.sql("UPDATE episode_quality_tags SET state = 'failed' WHERE series_id = ?", seriesId);
  await page.evaluate(() => refreshEpisodeRows({ force: true }));
  await expect(page.locator('#btn-cancel-pending')).toBeHidden();
  await expect(footer).toBeHidden();
});

test('a_small_files_size_is_in_kib', async ({ page, app }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7205, title: 'Small Rows', episodes: 2 });
  await page.route('**/api/series/*/grab-history/*', (route) =>
    route.fulfill({
      json: [40, 300 * 1024, 5 * 1024 * 1024].map((size, i) => ({
        id: i + 1,
        release_title: `Release ${i}`,
        quality_tag: 'WEB 1080p',
        size_bytes: size,
        is_batch: false,
        grabbed_at: '2026-01-01 00:00:00',
        state: 'removed',
        grab_hash: '',
      })),
    }),
  );
  await page.goto(`/series/${seriesId}`);
  await row(page, 1).locator('.ep-title-btn').click();
  await expect(page.locator('#grab-history-body tbody td:nth-child(3)')).toHaveText(['1 KiB', '300 KiB', '5 MiB']);
  // The season's total is worked out in the page too, after a refresh.
  expect(await page.evaluate(() => [formatSeasonSize(40), formatSeasonSize(1048576)])).toEqual(['1 KiB', '1 MiB']);
});
