// The Library, Calendar and Wanted pages' own requests against each
// other, and against Back.
//
// Each page fetches its grid again from script: the library after a
// bulk action, the Calendar when the browser's time zone is not the one
// the days were cut at, Wanted after a grab. Sent through `htmx.ajax`
// with no source they waited in `document.body`'s queue (one running,
// one waiting, the rest dropped), which is the queue Back and Forward
// go through: while one was out, Back changed the address and nothing
// else, and a newer fetch waited for the older.
//
// The toolbar's links swap the same grid, and each had a queue of its
// own. A pick that answered after the script's fetch was thrown away
// with the grid it was meant for, and one that answered before it was
// drawn over.

import { test, expect, clickSidebarLink } from './harness.js';

function collectErrors(page) {
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  return errors;
}

// A gate a routed request waits at until the test opens it.
function gate() {
  let open;
  const opened = new Promise((resolve) => (open = resolve));
  return { opened, open };
}

// Holds the first htmx request for `path` that swaps a part of the page
// (a boosted link and Back ask for the whole page and pass), and lets
// the later ones through. `sent` lists all of them, in order.
async function holdFirst(page, path) {
  const held = gate();
  const sent = [];
  await page.route(
    (url) => url.pathname === path,
    async (route) => {
      const headers = route.request().headers();
      const part =
        headers['hx-request'] === 'true' &&
        headers['hx-boosted'] !== 'true' &&
        headers['hx-history-restore-request'] !== 'true';
      if (!part) return route.continue();
      const url = new URL(route.request().url());
      sent.push(url.pathname + url.search);
      if (sent.length === 1) await held.opened;
      return route.continue().catch(() => {});
    },
  );
  return { sent, open: held.open };
}

// Time for an answer that was let through to be drawn, if it is going
// to be.
const settle = (page) => page.waitForTimeout(400);

async function seedTwo(app) {
  await app.seed('series', { anilist_id: 9501, title: 'Alpha Show' });
  await app.seed('series', { anilist_id: 9502, title: 'Beta Show' });
}

const cardTitles = (page) => page.locator('#library-grid .series-card .series-title').allInnerTexts();

test('back_works_while_the_library_is_redrawn', async ({ app, page }) => {
  const errors = collectErrors(page);
  await seedTwo(app);
  await page.goto('/wanted');
  await clickSidebarLink(page, '/', '/');
  await expect(page.locator('#library-grid')).toBeVisible();

  const redraw = await holdFirst(page, '/');
  await page.evaluate(() => refreshLibraryGrid());
  await expect.poll(() => redraw.sent.length).toBe(1);
  await page.goBack();
  await expect(page.locator('#wanted-list')).toBeVisible({ timeout: 3000 });
  await expect(page.locator('#library-grid')).toHaveCount(0);

  // Nor does the answer put the library back.
  redraw.open();
  await settle(page);
  await expect(page.locator('#library-grid')).toHaveCount(0);
  expect(errors).toEqual([]);
});

test('the_newest_library_redraw_is_the_one_shown', async ({ app, page }) => {
  await seedTwo(app);
  await page.goto('/');
  const redraw = await holdFirst(page, '/');
  await page.evaluate(() => refreshLibraryGrid());
  await expect.poll(() => redraw.sent.length).toBe(1);
  await app.seed('series', { anilist_id: 9503, title: 'Gamma Show' });
  await page.evaluate(() => refreshLibraryGrid());
  // Sent at once, with the first still out.
  await expect(page.locator('#library-grid .series-card')).toHaveCount(3, { timeout: 3000 });
  redraw.open();
  await settle(page);
  await expect(page.locator('#library-grid .series-card')).toHaveCount(3);
  // The page still redraws after a redraw.
  await app.seed('series', { anilist_id: 9504, title: 'Delta Show' });
  await page.evaluate(() => refreshLibraryGrid());
  await expect(page.locator('#library-grid .series-card')).toHaveCount(4);
});

// The pick's own request, held until `open`: it answers after the
// script's fetch would have.
async function holdPick(page, matches) {
  const held = gate();
  await page.route(matches, async (route) => {
    await held.opened;
    await route.continue().catch(() => {});
  });
  return held;
}

test('a_sort_pick_is_not_lost_to_a_redraw_already_out', async ({ app, page }) => {
  await seedTwo(app);
  await page.goto('/?sort=title_asc');
  const redraw = await holdFirst(page, '/');
  const pick = await holdPick(page, (url) => url.searchParams.get('sort') === 'title_desc');
  await page.evaluate(() => refreshLibraryGrid());
  await expect.poll(() => redraw.sent.length).toBe(1);

  await page.locator('#library-sort-trigger').click();
  await page.locator('#library-page .dropdown-item[href*="sort=title_desc"]').click();
  redraw.open();
  await settle(page);
  pick.open();
  await expect(page).toHaveURL(/sort=title_desc/);
  await expect.poll(() => cardTitles(page)).toEqual(['Beta Show', 'Alpha Show']);
});

// The second pick is the slow one. The other way round (the first held,
// the second let through) says nothing about the shared queue: the
// second pick's answer replaces the region, and the first's late answer
// is dropped with the region it was for, queue or no queue. Here the
// first pick answers while the second is still out, and without the
// links' `hx-sync="#library-page:replace"` it was drawn and the newest
// pick thrown away with the region it had been sent for.
test('the_newest_of_two_sort_picks_is_the_one_shown', async ({ app, page }) => {
  await seedTwo(app);
  await page.goto('/?sort=title_asc');
  let firstSent = false;
  await page.route(
    (url) => url.searchParams.get('sort') === 'title_desc',
    async (route) => {
      firstSent = true;
      await new Promise((resolve) => setTimeout(resolve, 300));
      await route.continue().catch(() => {});
    },
  );
  const second = await holdPick(page, (url) => url.searchParams.get('filter') === 'unmonitored');
  await page.locator('#library-sort-trigger').click();
  await page.locator('#library-page .dropdown-item[href*="sort=title_desc"]').click();
  await expect.poll(() => firstSent).toBe(true);
  await page.locator('#library-filter-trigger').click();
  await page.locator('#library-page .dropdown-item[href*="filter=unmonitored"]').click();
  // Time for the first pick's answer to arrive and be drawn, if it is
  // going to be.
  await page.waitForTimeout(700);
  second.open();
  await expect(page, 'the newest pick is the one shown').toHaveURL(/filter=unmonitored/, { timeout: 3000 });
  await expect(page.locator('#library-filter-trigger')).toHaveClass(/active/);
});

test.describe('the calendar in another time zone than it was cut in', () => {
  // A first visit has no `ryokan_tz` cookie: the days arrive cut in
  // UTC, and the page asks for them again.
  test.use({ timezoneId: 'Asia/Tokyo' });

  test('back_works_while_the_days_are_cut_again', async ({ app, page }) => {
    const errors = collectErrors(page);
    await seedTwo(app);
    await page.goto('/');
    await expect(page.locator('#library-grid')).toBeVisible();
    const recut = await holdFirst(page, '/calendar');
    await clickSidebarLink(page, '/calendar', '/calendar');
    await expect.poll(() => recut.sent.length).toBe(1);
    await page.goBack();
    await expect(page.locator('#library-grid')).toBeVisible({ timeout: 3000 });
    await expect(page.locator('#calendar-grid')).toHaveCount(0);
    recut.open();
    await settle(page);
    await expect(page.locator('#library-grid')).toBeVisible();
    expect(errors).toEqual([]);
  });

  test('next_is_not_undone_by_the_days_being_cut_again', async ({ app, page }) => {
    await seedTwo(app);
    const recut = await holdFirst(page, '/calendar');
    await page.goto('/calendar?view=week&date=2027-03-03');
    await expect.poll(() => recut.sent.length).toBe(1);
    await page.locator('#calendar-next').click();
    await expect(page.locator('#calendar-title')).toHaveText('Mar 7 – 13, 2027', { timeout: 3000 });
    recut.open();
    await settle(page);
    await expect(page.locator('#calendar-title')).toHaveText('Mar 7 – 13, 2027');
    await expect(page.locator('.calendar-cell').first()).toHaveAttribute('data-date', '2027-03-07');
    // Cut at this browser's midnight, since it was asked for later.
    await expect(page.locator('.calendar-days')).toHaveAttribute('data-tz', '540');
  });
});

test('the_newest_press_on_the_calendars_buttons_is_the_one_shown', async ({ app, page }) => {
  await seedTwo(app);
  await page.goto('/calendar?view=week&date=2027-03-03');
  await page.waitForLoadState('networkidle');
  const entries = await page.evaluate(() => history.length);
  const weeks = await holdFirst(page, '/calendar');
  await page.locator('#calendar-next').click();
  await expect.poll(() => weeks.sent.length).toBe(1);
  // The other way, pressed while the first is out, is what is shown.
  await page.locator('#calendar-prev').click();
  await expect(page.locator('#calendar-title')).toHaveText('Feb 21 – 27, 2027', { timeout: 3000 });
  weeks.open();
  await settle(page);
  await expect(page.locator('#calendar-title')).toHaveText('Feb 21 – 27, 2027');
  await expect(page).toHaveURL(/date=2027-02-21$/);
  expect(await page.evaluate(() => history.length)).toBe(entries + 1);
});

// One wanted episode, its interactive search answered with one release
// whose grab goes through: what makes the page fetch its list again.
async function grabFromWanted(page) {
  await page.locator('[data-wanted-isearch]').first().click();
  await page.locator('#wanted-isearch-body [data-wanted-grab]').click();
  await expect(page.locator('#wanted-isearch-modal')).toBeHidden();
}

async function seedWanted(app, page) {
  const id = await app.seed('episode_series', { anilist_id: 9511, title: 'Wanted Show', episodes: 3 });
  for (const episode of [1, 2, 3]) {
    await app.seed('episode_monitored', { series_id: id, episode, monitored: true });
  }
  await page.route(
    (url) => url.pathname.includes('/interactive-search'),
    (route) =>
      route.fulfill({
        status: 200,
        contentType: 'text/html',
        body: `<button type="button" data-wanted-grab="1" data-result='{"title":"Release"}'>Grab</button>`,
      }),
  );
  return id;
}

test('back_works_while_the_wanted_list_is_fetched_again', async ({ app, page }) => {
  const errors = collectErrors(page);
  await seedWanted(app, page);
  await page.route('**/api/series/*/grab/*', (route) => route.fulfill({ json: {} }));
  await page.goto('/');
  await clickSidebarLink(page, '/wanted', '/wanted');
  const refetch = await holdFirst(page, '/wanted');
  await grabFromWanted(page);
  await expect.poll(() => refetch.sent.length).toBe(1);
  await page.goBack();
  await expect(page.locator('#library-grid')).toBeVisible({ timeout: 3000 });
  refetch.open();
  await settle(page);
  await expect(page.locator('#wanted-list')).toHaveCount(0);
  expect(errors).toEqual([]);
});

test('a_second_grab_fetches_the_wanted_list_at_once', async ({ app, page }) => {
  const id = await seedWanted(app, page);
  let grabs = 0;
  await page.route('**/api/series/*/grab/*', async (route) => {
    grabs += 1;
    // Nothing is wanted any more once the second has gone through.
    if (grabs === 2) await app.sql('UPDATE episode_monitor_state SET monitored = 0 WHERE series_id = ?', id);
    await route.fulfill({ json: {} });
  });
  await page.goto('/wanted?tab=missing');
  await expect(page.locator(`.wanted-row[data-series-id="${id}"]`)).toBeVisible();
  const refetch = await holdFirst(page, '/wanted');
  await grabFromWanted(page);
  await expect.poll(() => refetch.sent.length).toBe(1);
  await grabFromWanted(page);
  await expect(page.locator('#wanted-list .wanted-empty')).toBeVisible({ timeout: 3000 });
  refetch.open();
  await settle(page);
  await expect(page.locator('#wanted-list .wanted-empty')).toBeVisible();
  await expect(page.locator('#wanted-select-all')).toBeHidden();
});

test('a_wanted_grab_closes_its_own_search_and_not_the_next_one', async ({ app, page }) => {
  await seedWanted(app, page);
  const held = gate();
  let answered = 0;
  await page.route('**/api/series/*/grab/*', async (route) => {
    await held.opened;
    await route.fulfill({ json: {} });
    answered += 1;
  });
  await page.goto('/wanted?tab=missing');
  await page.locator('[data-wanted-isearch]').first().click();
  await page.locator('#wanted-isearch-body [data-wanted-grab]').click();
  await page.keyboard.press('Escape');
  await expect(page.locator('#wanted-isearch-modal')).toBeHidden();
  await page.locator('[data-wanted-isearch]').first().click();
  await expect(page.locator('#wanted-isearch-body [data-wanted-grab]')).toHaveText('Grab');
  held.open();
  await expect.poll(() => answered).toBe(1);
  await page.waitForTimeout(1000);
  await expect(page.locator('#wanted-isearch-modal')).toBeVisible();
});

// The search runs in the background and reports on its toast. What it
// grabbed stayed on the list as missing until the page was loaded again.
test('the_wanted_list_follows_a_search_that_ended', async ({ app, page }) => {
  const errors = collectErrors(page);
  const first = await seedWanted(app, page);
  const second = await app.seed('episode_series', { anilist_id: 9512, title: 'Ticked Show', episodes: 3 });
  await app.seed('episode_monitored', { series_id: second, episode: 1, monitored: true });
  let progressId = null;
  await page.route('**/api/wanted/search?*', async (route) => {
    progressId = new URL(route.request().url()).searchParams.get('progress_id');
    await route.fulfill({ json: { ok: true } });
  });
  await page.goto('/wanted?tab=missing');
  await page.locator(`.wanted-row[data-series-id="${first}"] [data-wanted-search-one]`).click();
  await expect.poll(() => progressId).not.toBeNull();
  // Another series is ticked while the search runs.
  await page.locator(`.wanted-select[value="${second}"]`).check();

  // The search takes the first series' episodes and ends.
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES " +
      "(?, 1, 'WEB 1080p', 'grabbed'), (?, 2, 'WEB 1080p', 'grabbed')",
    first,
    first,
  );
  await page.evaluate(
    (id) =>
      document.dispatchEvent(
        new CustomEvent('ryokan:progress-ended', { detail: { progressId: id, category: 'auto_search', event: null } }),
      ),
    progressId,
  );
  await expect(page.locator(`.wanted-row[data-series-id="${first}"]`)).toHaveCount(0);
  await expect(page.locator(`.wanted-select[value="${second}"]`)).toBeChecked();
  await expect(page.locator('#wanted-search-label')).toHaveText('Search selected');
  expect(errors).toEqual([]);
});
