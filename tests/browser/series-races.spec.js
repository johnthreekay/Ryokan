// The series page's requests against the page they were sent from.
//
// A boosted move from one series to another cancels nothing, and both
// pages have the same table: an answer for series A that landed after
// the move was drawn on series B's rows, by episode number, and stayed
// until a reload.
//
// The interactive search went out through `htmx.ajax` with no source,
// so it waited in `document.body`'s queue (one running, one waiting,
// the rest dropped): a third search was never sent and its dialog kept
// the second's releases, and Back, which htmx sends through the same
// queue, did nothing until the search answered.
//
// The progress poll scheduled its next tick only from an answer, so one
// request that never got one ended it for as long as the page was open.

import { test, expect, clickSidebarLink } from './harness.js';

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

// A gate a routed request waits at until the test opens it.
function gate() {
  let open;
  const opened = new Promise((resolve) => (open = resolve));
  return { opened, open };
}

// What every row of the table shows, oldest episode first.
async function rows(page) {
  return page.evaluate(() =>
    [...document.querySelectorAll('.episode-table tbody tr')]
      .map((tr) => {
        const quality = tr.querySelector('.ep-col-quality');
        return (
          tr.querySelector('.ep-col-num').textContent.trim() +
          ':' +
          [...tr.classList].filter((c) => c.startsWith('ep-row-')).join('+') +
          ':' +
          (quality.querySelector('.dl-progress-wrap') ? 'bar' : quality.textContent.trim())
        );
      })
      .sort(),
  );
}

async function openSeriesFromLibrary(page, seriesId) {
  await clickSidebarLink(page, '/', '/');
  await page.locator(`#library-grid a.series-card[href="/series/${seriesId}"]`).click();
  await expect(page.locator(`#series-data[data-db-id="${seriesId}"]`)).toBeAttached();
}

test('a_late_episode_list_is_not_drawn_on_another_series', async ({ app, page }) => {
  const errors = collectErrors(page);
  const first = await app.seed('episode_series', { anilist_id: 7301, title: 'First Rows', episodes: 3 });
  const second = await app.seed('episode_series', { anilist_id: 7302, title: 'Second Rows', episodes: 3 });
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES " +
      "(?, 1, 'WEB 1080p', 'completed'), (?, 3, 'WEB 1080p', 'completed')",
    first,
    first,
  );
  await page.goto(`/series/${first}`);
  await page.waitForLoadState('networkidle');

  // The first series' list is asked for, and held.
  const held = gate();
  let answered = false;
  await page.route(`**/api/series/${first}/episodes`, async (route) => {
    await held.opened;
    await route.continue();
    answered = true;
  });
  const asked = page.waitForRequest((r) => r.url().endsWith(`/api/series/${first}/episodes`));
  await page.evaluate(() => refreshEpisodeRows({ force: true }));
  await asked;

  await openSeriesFromLibrary(page, second);
  const drawn = await rows(page);
  expect(drawn).toHaveLength(3);
  expect(drawn.join(' '), 'the second series has nothing').not.toContain('ep-row-have');
  const badge = await page.locator('.season-header-left .season-badge').textContent();

  const landed = page.waitForResponse((r) => r.url().endsWith(`/api/series/${first}/episodes`));
  held.open();
  await landed;
  await expect.poll(() => answered).toBe(true);
  // The answer's handlers have run by the time the page can answer this.
  await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 100)));

  expect(await rows(page), "the first series' answer is dropped").toEqual(drawn);
  await expect(page.locator('.season-header-left .season-badge')).toHaveText(badge);

  // The second series' own refresh is not held up by the first's.
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES (?, 2, 'BD 1080p', 'completed')",
    second,
  );
  await page.evaluate(() => refreshEpisodeRows({ force: true }));
  await expect(row(page, 2)).toHaveClass(/ep-row-have/);
  expect(errors).toEqual([]);
});

test('a_late_progress_poll_is_not_drawn_on_another_series', async ({ app, page }) => {
  const errors = collectErrors(page);
  const first = await app.seed('episode_series', { anilist_id: 7303, title: 'First Bars', episodes: 3 });
  const second = await app.seed('episode_series', { anilist_id: 7304, title: 'Second Bars', episodes: 3 });
  const held = gate();
  let polls = 0;
  await page.route(`**/api/series/${first}/download-progress`, async (route) => {
    polls += 1;
    // The page's first poll answers at once; the next is held.
    if (polls > 1) await held.opened;
    await route.fulfill({
      json: [
        {
          episode: 2,
          progress: 0.4,
          speed: 0,
          state: 'downloading',
          state_kind: 'downloading',
          hash: 'c'.repeat(40),
          imported: false,
          seeding_done: false,
        },
      ],
    });
  });
  await page.route(`**/api/series/${second}/download-progress`, (route) => route.fulfill({ json: [] }));
  await page.goto(`/series/${first}`);
  await expect(row(page, 2).locator('.dl-progress-text')).toHaveText('40.0%');

  const asked = page.waitForRequest((r) => r.url().endsWith(`/api/series/${first}/download-progress`));
  await page.evaluate(() => pollDownloadProgress());
  await asked;

  await openSeriesFromLibrary(page, second);
  const landed = page.waitForResponse((r) => r.url().endsWith(`/api/series/${first}/download-progress`));
  held.open();
  await landed;
  await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 100)));

  await expect(row(page, 2).locator('.dl-progress-wrap'), "the first series' bar").toHaveCount(0);
  await expect(row(page, 2)).toHaveClass(/ep-row-missing/);
  expect(errors).toEqual([]);
});

// Each interactive search is answered `delay` ms after it is asked, with
// a row naming its episode.
async function slowSearches(page, delay) {
  const sent = [];
  await page.route('**/api/series/*/interactive-search/*', async (route) => {
    const episode = new URL(route.request().url()).pathname.split('/').pop();
    sent.push(episode);
    await new Promise((resolve) => setTimeout(resolve, delay));
    await route
      .fulfill({
        status: 200,
        contentType: 'text/html',
        body: `<p class="isearch-stub" data-episode="${episode}">Release for episode ${episode}</p>`,
      })
      .catch(() => {});
  });
  return sent;
}

test('each_interactive_search_shows_its_own_episode', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7305, title: 'Search Rows', episodes: 4 });
  const sent = await slowSearches(page, 1200);
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  for (const episode of [1, 2, 3]) {
    await row(page, episode).locator('.btn-episode-isearch').click();
    await expect(page.locator('#isearch-title')).toHaveText(`Interactive Search: Episode ${episode}`);
    if (episode < 3) {
      await page.keyboard.press('Escape');
      await expect(page.locator('#isearch-modal')).toBeHidden();
    }
  }
  // The third search is sent at once, not after the first two answer.
  await expect.poll(() => sent, { timeout: 600 }).toEqual(['1', '2', '3']);
  await expect(page.locator('#isearch-body .isearch-stub')).toHaveAttribute('data-episode', '3', { timeout: 3000 });

  // Nothing an earlier search answers is put under this heading later.
  await page.waitForTimeout(1500);
  await expect(page.locator('#isearch-body .isearch-stub')).toHaveCount(1);
  await expect(page.locator('#isearch-body .isearch-stub')).toHaveAttribute('data-episode', '3');
  expect(errors).toEqual([]);
});

test('a_closed_interactive_search_does_not_fill_the_next_dialog', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7306, title: 'Closed Search', episodes: 3 });
  await page.route('**/api/series/*/interactive-search/*', async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 600));
    await route
      .fulfill({ status: 200, contentType: 'text/html', body: '<p class="isearch-stub">Release</p>' })
      .catch(() => {});
  });
  // The batch search never answers within the test.
  await page.route('**/api/series/*/interactive-search-batch', () => {});
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await row(page, 1).locator('.btn-episode-isearch').click();
  await page.keyboard.press('Escape');
  await page.locator('#btn-toolbar-isearch').click();
  await expect(page.locator('#isearch-title')).toHaveText('Interactive Batch Search');
  await page.waitForTimeout(1200);
  await expect(page.locator('#isearch-body .isearch-stub'), "episode 1's answer").toHaveCount(0);
  await expect(page.locator('#isearch-body .isearch-loading')).toBeVisible();
});

test('back_works_while_an_interactive_search_runs', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7307, title: 'Back Rows', episodes: 3 });
  // Never answered: Back has to work with the search still out.
  await page.route('**/api/series/*/interactive-search/*', () => {});
  await page.goto('/');
  await page.locator(`#library-grid a.series-card[href="/series/${seriesId}"]`).click();
  await expect(page.locator('.episode-table')).toBeVisible();

  await row(page, 2).locator('.btn-episode-isearch').click();
  await expect(page.locator('#isearch-body .isearch-loading')).toBeVisible();
  await page.goBack();
  await expect(page.locator('#library-grid')).toBeVisible({ timeout: 3000 });
  await expect(page.locator('.episode-table')).toHaveCount(0);
  expect(new URL(page.url()).pathname).toBe('/');
  expect(errors).toEqual([]);
});

test('a_failed_interactive_search_says_why', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7308, title: 'Failed Search', episodes: 3 });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await page.route('**/api/series/*/interactive-search/1', (route) =>
    route.fulfill({ status: 502, contentType: 'text/plain', body: 'AniList unavailable (timeout)' }),
  );
  await row(page, 1).locator('.btn-episode-isearch').click();
  await expect(page.locator('#isearch-body')).toContainText('AniList unavailable (timeout)');
  await expect(page.locator('#isearch-body .isearch-loading')).toHaveCount(0);
  await page.keyboard.press('Escape');

  // A request that never reached the server.
  await page.route('**/api/series/*/interactive-search/2', (route) => route.abort('connectionreset'));
  await row(page, 2).locator('.btn-episode-isearch').click();
  await expect(page.locator('#isearch-body .isearch-loading')).toHaveCount(0);
  await expect(page.locator('#isearch-body')).toContainText('The search did not complete');
});

test('one_failed_progress_poll_does_not_stop_the_poller', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7309, title: 'Poll Rows', episodes: 3 });
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES (?, 2, 'WEB 1080p', 'grabbed')",
    seriesId,
  );
  let polls = 0;
  await page.route('**/api/series/*/download-progress', (route) => {
    polls += 1;
    // The second poll gets no answer at all.
    if (polls === 2) return route.abort('connectionreset');
    return route.fulfill({
      json: [
        {
          episode: 2,
          progress: polls / 10,
          speed: 0,
          state: 'downloading',
          state_kind: 'downloading',
          hash: 'd'.repeat(40),
          imported: false,
          seeding_done: false,
        },
      ],
    });
  });
  await page.clock.install();
  await page.goto(`/series/${seriesId}`);
  await expect(row(page, 2).locator('.dl-progress-text')).toHaveText('10.0%');

  await page.clock.fastForward(5000);
  await expect.poll(() => polls, 'the poll that fails').toBe(2);
  // Let the failed request's handlers run before the clock moves again.
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => resolve())));
  await page.clock.fastForward(5000);
  await page.clock.fastForward(5000);
  await expect.poll(() => polls, 'the poller goes on after it').toBeGreaterThanOrEqual(3);
  await expect(row(page, 2).locator('.dl-progress-text')).not.toHaveText('10.0%');

  // A poll that failed leaves nothing a later grab has to restart.
  const before = polls;
  await page.evaluate(() => ensureDlPollRunning());
  await page.clock.fastForward(5000);
  await expect.poll(() => polls).toBeGreaterThan(before);
  expect(errors).toEqual([]);
});
