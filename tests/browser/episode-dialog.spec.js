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
  expect(errors).toEqual([]);
});
