// The Calendar: a week or a month of airings, paged with the toolbar.
//
// The server draws every page of it (`handlers::calendar::page`) and
// the address says which: `view`, `date`, `monitored`. The toolbar's
// buttons are links to such addresses that swap `#calendar-grid`, and
// the handler sends the toolbar's own two groups with the grid, since
// their addresses change with the page. What this file holds:
//
// - the days asked for are the days shown, in a week and in a month;
// - back and forward move one page, the address and the heading follow,
//   the press is handled in place (the toolbar is there once, the box
//   is the same element), and Back and Forward in the browser bring
//   whole pages back;
// - the focus stays on the button that was pressed, so the keyboard can
//   page on;
// - the View menu (Week, Month) and Monitored only say their state and
//   keep each other's, and the view in force picked again turns the
//   grid into a list on a window of any width, and back;
// - a day begins at the browser's midnight, west and east of Greenwich
//   (the page learns the offset on a first visit and asks again);
// - the series box hides the other series and holds across pages;
// - on a phone the same days are a list, with nothing wider than the
//   screen;
// - a grid's rows share out the window's height, and a day with more
//   than its row holds makes that week taller and no other;
// - an address from before the views (`?range=`) still opens;
// - an entry says what its episode is, by a bar in the state's color
//   and in words in its tooltip: downloaded, downloading, missing, on
//   air, unaired, not monitored (Sonarr's key and its order);
// - the iCal dialog writes the feed's address from its options and the
//   picked key, and the address answers with the events it promises.
//
// The dates are fixed, in March 2027, so no test depends on the day it
// runs; the ones about today read today from the browser.

import { test, expect, assertHtmxLoaded } from './harness.js';

const at = (iso) => Math.floor(Date.parse(iso) / 1000);

// Two series: one monitored and one not. Their airings in and around
// March 2027, a month that begins on a Monday, so its grid starts on
// Sunday February 28 and is five weeks.
async function seed(app) {
  const first = await app.seed('series', { anilist_id: 9101, title: 'First Light' });
  const second = await app.seed('series', { anilist_id: 9102, title: 'Second Wind' });
  await app.sql("UPDATE series SET monitor_mode = 'all' WHERE id = ?", first);
  await app.sql("UPDATE series SET monitor_mode = 'none' WHERE id = ?", second);
  const airing = (series, episode, iso) =>
    app.sql(
      'INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, ?, ?)',
      series,
      episode,
      at(iso),
    );
  await airing(first, 1, '2027-03-03T18:00:00Z');
  await airing(first, 2, '2027-03-10T18:00:00Z');
  await airing(first, 3, '2027-03-17T18:00:00Z');
  await airing(first, 6, '2027-04-07T18:00:00Z');
  await airing(second, 4, '2027-02-28T18:00:00Z');
  await airing(second, 5, '2027-03-03T19:00:00Z');
  await airing(second, 9, '2027-04-08T18:00:00Z');
  return { first, second };
}

const cell = (page, date) => page.locator(`.calendar-cell[data-date="${date}"]`);
const heading = (page) => page.locator('#calendar-title');

// A row of the toolbar's View menu, and a pick of one: the menu is
// opened by its button first, as a person would.
const viewRow = (page, view) => page.locator(`#calendar-views .dropdown-item[data-view="${view}"]`);
const viewMenu = (page) => page.locator('#calendar-views .dropdown-menu');

async function pickView(page, view) {
  await page.locator('#calendar-view-btn').click();
  await expect(viewMenu(page)).toBeVisible();
  await viewRow(page, view).click();
}

// Marks the page so a later check can tell a swap from a page load: a
// load, or a boosted swap of the whole body, loses one or the other.
async function mark(page) {
  await page.evaluate(() => {
    window.__calendarStayed = true;
    window.__calendarBox = document.getElementById('calendar-series-search');
  });
}

async function expectSwappedInPlace(page) {
  const kept = await page.evaluate(() => ({
    window: window.__calendarStayed === true,
    box: window.__calendarBox === document.getElementById('calendar-series-search'),
    toolbars: document.querySelectorAll('.page-toolbar').length,
    grids: document.querySelectorAll('#calendar-grid').length,
    navs: document.querySelectorAll('#calendar-nav').length,
  }));
  expect(kept).toEqual({ window: true, box: true, toolbars: 1, grids: 1, navs: 1 });
}

test.use({ timezoneId: 'UTC' });

test('a_week_and_a_month_show_the_days_asked_for', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  await expect(heading(page)).toHaveText('March 2027');
  await expect(page.locator('.calendar-cell')).toHaveCount(35);
  await expect(page.locator('.calendar-cell').first()).toHaveAttribute('data-date', '2027-02-28');
  await expect(page.locator('.calendar-cell').last()).toHaveAttribute('data-date', '2027-04-03');

  // A day holds what airs on it, in airing order, and names the episode.
  const third = cell(page, '2027-03-03').locator('.calendar-entry');
  await expect(third).toHaveCount(2);
  await expect(third.nth(0)).toContainText('First Light');
  await expect(third.nth(0).locator('.tag').first()).toHaveText('E01');
  await expect(third.nth(0).locator('.tag-premiere')).toHaveText('PREMIERE');
  await expect(third.nth(1)).toContainText('Second Wind');
  await expect(third.nth(1).locator('.tag')).toHaveText(['E05']);
  // An entry is a link to its series.
  await expect(third.nth(0)).toHaveAttribute('href', /\/series\/\d+$/);
  // A series that is not monitored is marked as such; a monitored one is not.
  await expect(third.nth(1)).toHaveClass(/is-unmonitored/);
  await expect(third.nth(0)).not.toHaveClass(/is-unmonitored/);
  // The time is written in the browser's zone (UTC here).
  await expect(third.nth(0).locator('.calendar-entry-time')).toHaveText(/6:00\s?PM|18:00/);

  // The grid's corner is a day of February's, drawn as one, with its episode.
  await expect(cell(page, '2027-02-28')).toHaveClass(/is-outside/);
  await expect(cell(page, '2027-02-28').locator('.calendar-entry')).toHaveCount(1);
  await expect(cell(page, '2027-03-01')).not.toHaveClass(/is-outside/);
  // The first of a month says which month begins.
  await expect(cell(page, '2027-03-01').locator('.calendar-cell-num')).toHaveText('Mar 1');
  await expect(cell(page, '2027-03-02').locator('.calendar-cell-num')).toHaveText('2');

  // The week of the same day is its Sunday to its Saturday.
  await page.goto('/calendar?view=week&date=2027-03-03');
  await expect(heading(page)).toHaveText('Feb 28 – Mar 6, 2027');
  await expect(page.locator('.calendar-cell')).toHaveCount(7);
  await expect(page.locator('.calendar-cell').first()).toHaveAttribute('data-date', '2027-02-28');
  await expect(page.locator('.calendar-entry')).toHaveCount(3);
  // A week's entries carry the cover's place; no day of a week is outside it.
  await expect(page.locator('.calendar-entry-cover')).toHaveCount(3);
  await expect(page.locator('.calendar-cell.is-outside')).toHaveCount(0);
});

test('back_and_forward_move_one_page_in_place', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  await mark(page);

  await page.locator('#calendar-next').click();
  await expect(heading(page)).toHaveText('April 2027');
  await expect(page).toHaveURL(/\/calendar\?view=month&date=2027-04-01$/);
  await expectSwappedInPlace(page);
  await expect(cell(page, '2027-04-07').locator('.calendar-entry')).toHaveCount(1);
  // The buttons lead on from the page they now stand on.
  await expect(page.locator('#calendar-next')).toHaveAttribute(
    'href',
    '/calendar?view=month&date=2027-05-01',
  );
  await expect(page.locator('#calendar-prev')).toHaveAttribute('aria-label', 'Previous month');

  await page.locator('#calendar-prev').click();
  await expect(heading(page)).toHaveText('March 2027');
  await page.locator('#calendar-prev').click();
  await expect(heading(page)).toHaveText('February 2027');
  await expect(page).toHaveURL(/date=2027-02-01$/);
  await expectSwappedInPlace(page);

  // The browser's Back is the page before, whole.
  await page.goBack();
  await expect(heading(page)).toHaveText('March 2027');
  await expect(page.locator('.page-toolbar')).toHaveCount(1);
  await expect(cell(page, '2027-03-03').locator('.calendar-entry')).toHaveCount(2);
  await page.goBack();
  await expect(heading(page)).toHaveText('April 2027');
  await page.goForward();
  await expect(heading(page)).toHaveText('March 2027');
  await expect(page.locator('.page-toolbar')).toHaveCount(1);
  await expect(viewRow(page, 'month')).toHaveAttribute('aria-current', 'true');

  // A week moves by seven days.
  await page.goto('/calendar?view=week&date=2027-03-03');
  await mark(page);
  await page.locator('#calendar-next').click();
  await expect(heading(page)).toHaveText('Mar 7 – 13, 2027');
  await expect(page).toHaveURL(/\/calendar\?view=week&date=2027-03-07$/);
  await expect(page.locator('#calendar-prev')).toHaveAttribute('aria-label', 'Previous week');
  await expectSwappedInPlace(page);
});

test('the_focus_stays_on_the_button_that_was_pressed', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  await page.locator('#calendar-next').focus();
  await page.keyboard.press('Enter');
  await expect(heading(page)).toHaveText('April 2027');
  await expect(page.locator('#calendar-next')).toBeFocused();
  // So Enter again goes on a month.
  await page.keyboard.press('Enter');
  await expect(heading(page)).toHaveText('May 2027');
  await expect(page.locator('#calendar-next')).toBeFocused();
});

test('the_view_menu_and_monitored_only_keep_each_others_choice', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  await mark(page);
  const week = viewRow(page, 'week');
  const month = viewRow(page, 'month');
  const monitored = page.locator('#calendar-monitored');
  // One button for the view, and its menu says which is in force.
  await expect(page.locator('#calendar-views [data-menu-trigger]')).toHaveCount(1);
  await expect(viewMenu(page)).toBeHidden();
  await expect(month).toHaveAttribute('aria-current', 'true');
  await expect(week).not.toHaveAttribute('aria-current', 'true');
  await expect(monitored).toHaveAttribute('aria-pressed', 'false');
  await expect(page.locator('.calendar-entry')).toHaveCount(5);

  // Monitored only takes the unmonitored series' entries away.
  await monitored.click();
  await expect(monitored).toHaveAttribute('aria-pressed', 'true');
  await expect(page).toHaveURL(/view=month&date=2027-03-01&monitored=true$/);
  await expect(page.locator('.calendar-entry')).toHaveCount(3);
  await expect(page.locator('.calendar-entry.is-unmonitored')).toHaveCount(0);
  await expectSwappedInPlace(page);

  // The other view of the same stretch, the choice kept: a month that
  // is not today's opens at its first week.
  await pickView(page, 'week');
  await expect(week).toHaveAttribute('aria-current', 'true');
  await expect(month).not.toHaveAttribute('aria-current', 'true');
  await expect(monitored).toHaveAttribute('aria-pressed', 'true');
  await expect(heading(page)).toHaveText('Feb 28 – Mar 6, 2027');
  await expect(page).toHaveURL(/view=week&date=2027-02-28&monitored=true$/);
  await expect(page.locator('.calendar-entry')).toHaveCount(1);
  // The menu went with the pick, and the focus is on its button.
  await expect(viewMenu(page)).toBeHidden();
  await expect(page.locator('#calendar-view-btn')).toBeFocused();
  await expect(page.locator('#calendar-view-btn')).toHaveAttribute('aria-expanded', 'false');

  // And paging keeps it too.
  await page.locator('#calendar-next').click();
  await expect(page).toHaveURL(/view=week&date=2027-03-07&monitored=true$/);
  await expect(monitored).toHaveAttribute('aria-pressed', 'true');

  // Off again, and back to the month most of that week is in.
  await monitored.click();
  await expect(monitored).toHaveAttribute('aria-pressed', 'false');
  await expect(page).toHaveURL(/view=week&date=2027-03-07$/);
  await pickView(page, 'month');
  await expect(heading(page)).toHaveText('March 2027');
  await expectSwappedInPlace(page);
});

test('the_view_in_force_picked_again_is_a_list', async ({ page, app }) => {
  await seed(app);
  await page.setViewportSize({ width: 1300, height: 900 });
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  await mark(page);
  const view = page.locator('.calendar-view');
  const widthOf = () => view.evaluate((el) => Math.round(el.getBoundingClientRect().width));
  // A grid to begin with: seven columns across a wide window.
  await expect(page.locator('.calendar-dow')).toBeVisible();
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(35);
  expect(await widthOf()).toBeGreaterThan(900);
  // The row in force says how it is laid out.
  await page.locator('#calendar-view-btn').click();
  await expect(viewRow(page, 'month').locator('.dropdown-item-hint')).toHaveText('Grid');
  await expect(viewRow(page, 'week').locator('.dropdown-item-hint')).toHaveCount(0);

  // Picked again, the same month is a list: the days that have
  // something, one under another, in a column a list reads at.
  await viewRow(page, 'month').click();
  await expect(page).toHaveURL(/\/calendar\?view=month&layout=list&date=2027-03-01$/);
  await expect(heading(page)).toHaveText('March 2027');
  await expect(view).toHaveClass(/\bis-list\b/);
  await expect(page.locator('.calendar-dow')).toBeHidden();
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(3);
  await expect(cell(page, '2027-03-03').locator('.calendar-cell-name')).toHaveText(
    'Wednesday, Mar 3',
  );
  await expect(cell(page, '2027-02-28')).toBeHidden();
  expect(await widthOf()).toBeLessThanOrEqual(720);
  const stacked = await page.evaluate(() => {
    const shown = [...document.querySelectorAll('.calendar-cell')].filter((c) => c.offsetParent);
    const lefts = new Set(shown.map((c) => Math.round(c.getBoundingClientRect().left)));
    const tops = shown.map((c) => c.getBoundingClientRect().top);
    return { columns: lefts.size, descending: tops.every((t, i) => i === 0 || t > tops[i - 1]) };
  });
  expect(stacked).toEqual({ columns: 1, descending: true });
  await expectSwappedInPlace(page);
  await expect(viewMenu(page)).toBeHidden();
  await expect(page.locator('#calendar-view-btn')).toBeFocused();

  // It stays a list from page to page, and on a reload.
  await page.locator('#calendar-next').click();
  await expect(page).toHaveURL(/view=month&layout=list&date=2027-04-01$/);
  await expect(page.locator('.calendar-dow')).toBeHidden();
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(2);
  await page.reload();
  await expect(view).toHaveClass(/\bis-list\b/);
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(2);

  // The other view keeps the layout: a week, as a list.
  await page.locator('#calendar-view-btn').click();
  await expect(viewRow(page, 'month').locator('.dropdown-item-hint')).toHaveText('List');
  await viewRow(page, 'week').click();
  await expect(page).toHaveURL(/view=week&layout=list&date=2027-03-28$/);
  await expect(view).toHaveClass(/\bis-list\b/);
  await expect(page.locator('.calendar-dow')).toBeHidden();

  // And the view in force picked once more is the grid again.
  await pickView(page, 'week');
  await expect(page).toHaveURL(/\/calendar\?view=week&date=2027-03-28$/);
  await expect(view).toHaveClass(/\bis-grid\b/);
  await expect(page.locator('.calendar-dow')).toBeVisible();
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(7);
  expect(await widthOf()).toBeGreaterThan(900);
});

test('today_is_the_browsers_day_and_its_address_has_no_date', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar');
  await assertHtmxLoaded(page);
  const today = await page.evaluate(() => {
    const d = new Date();
    const two = (n) => String(n).padStart(2, '0');
    return `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())}`;
  });
  await expect(viewRow(page, 'week')).toHaveAttribute('aria-current', 'true');
  await expect(page.locator('.calendar-cell.is-today')).toHaveCount(1);
  await expect(page.locator('.calendar-cell.is-today')).toHaveAttribute('data-date', today);

  // From anywhere, Today comes back to it, and the address is the one
  // that means "now".
  await page.goto('/calendar?view=month&date=2027-03-15');
  await expect(page.locator('.calendar-cell.is-today')).toHaveCount(0);
  await expect(page.locator('#calendar-today')).toHaveAttribute('href', '/calendar?view=month');
  await page.locator('#calendar-today').click();
  await expect(page).toHaveURL(/\/calendar\?view=month$/);
  await expect(page.locator('.calendar-cell.is-today')).toHaveAttribute('data-date', today);
  // A step away and back is today's page again, with no date.
  await page.locator('#calendar-next').click();
  await expect(page).toHaveURL(/view=month&date=\d{4}-\d{2}-01$/);
  await page.locator('#calendar-prev').click();
  await expect(page).toHaveURL(/\/calendar\?view=month$/);
});

test('the_series_box_hides_other_series_and_holds_across_pages', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  const box = page.locator('#calendar-series-search');
  await box.fill('second');
  await expect(page.locator('.calendar-entry:visible')).toHaveCount(2);
  await expect(page.locator('.calendar-entry:visible').first()).toContainText('Second Wind');
  // A day left with nothing is marked (the list layout leaves it out).
  await expect(cell(page, '2027-03-10')).toHaveClass(/is-filtered/);
  await expect(cell(page, '2027-03-03')).not.toHaveClass(/is-filtered/);

  // The next page comes with what was typed still there and applied.
  await page.locator('#calendar-next').click();
  await expect(heading(page)).toHaveText('April 2027');
  await expect(box).toHaveValue('second');
  await expect(page.locator('.calendar-entry')).toHaveCount(2);
  await expect(page.locator('.calendar-entry:visible')).toHaveCount(1);
  await expect(page.locator('.calendar-entry:visible')).toContainText('Second Wind');

  await box.fill('');
  await expect(page.locator('.calendar-entry:visible')).toHaveCount(2);
  await expect(page.locator('.calendar-cell.is-filtered')).toHaveCount(0);
});

test('an_address_from_before_the_views_still_opens', async ({ page, app }) => {
  await seed(app);
  await page.goto('/calendar?range=month');
  await expect(viewRow(page, 'month')).toHaveAttribute('aria-current', 'true');
  await expect(page.locator('.calendar-cell.is-today')).toHaveCount(1);
  await page.goto('/calendar?range=this_week&monitored=true');
  await expect(viewRow(page, 'week')).toHaveAttribute('aria-current', 'true');
  await expect(page.locator('#calendar-monitored')).toHaveAttribute('aria-pressed', 'true');
  await expect(page.locator('.calendar-cell')).toHaveCount(7);
  // Next week was a week on from today's.
  await page.goto('/calendar?range=next_week');
  await expect(page.locator('.calendar-cell')).toHaveCount(7);
  await expect(page.locator('.calendar-cell.is-today')).toHaveCount(0);
  await expect(page.locator('#calendar-prev')).toHaveAttribute('href', '/calendar?view=week');
});

test('on_a_phone_the_days_are_a_list', async ({ page, app }) => {
  await seed(app);
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  // No weekday row, and only the month's own days that have something.
  await expect(page.locator('.calendar-dow')).toBeHidden();
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(3);
  await expect(cell(page, '2027-02-28')).toBeHidden();
  await expect(cell(page, '2027-03-04')).toBeHidden();
  // A day is named in full, since no column says which it is.
  await expect(cell(page, '2027-03-03').locator('.calendar-cell-name')).toHaveText(
    'Wednesday, Mar 3',
  );
  await expect(cell(page, '2027-03-03').locator('.calendar-cell-num')).toBeHidden();
  const sideways = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(sideways, 'the page scrolls sideways').toBeLessThanOrEqual(1);

  // A day the box leaves empty goes too.
  await page.locator('#calendar-series-search').fill('second');
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(1);
  await page.locator('#calendar-series-search').fill('');

  // A page with nothing on it says so, where the grid would show its
  // empty days.
  await page.goto('/calendar?view=month&date=2027-08-15');
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(0);
  await expect(page.locator('.calendar-note')).toHaveText('No episodes air this month.');
  await expect(page.locator('.calendar-note')).toBeVisible();
  await page.setViewportSize({ width: 1300, height: 900 });
  await expect(page.locator('.calendar-note')).toBeHidden();
  await expect(page.locator('.calendar-cell:visible')).toHaveCount(35);
});

// Where the page ends (the key's line under the grid) and how tall
// the grid's rows are, one number per week.
async function rows(page) {
  return page.evaluate(() => {
    const days = document.querySelector('.page-key').getBoundingClientRect();
    const cells = [...document.querySelectorAll('.calendar-cell')];
    const heights = [];
    for (let i = 0; i < cells.length; i += 7) {
      heights.push(Math.round(cells[i].getBoundingClientRect().height));
    }
    return {
      bottomGap: Math.round(window.innerHeight - days.bottom),
      scrolls: document.documentElement.scrollHeight - window.innerHeight,
      heights,
    };
  });
}

test('a_month_fills_the_window_under_the_bars', async ({ page, app }) => {
  await seed(app);
  await page.setViewportSize({ width: 1300, height: 900 });
  // April 2027: five weeks, and no day with more than one episode.
  await page.goto('/calendar?view=month&date=2027-04-15');
  await assertHtmxLoaded(page);
  const april = await rows(page);
  // The grid, and the key's line under it, end at the page's bottom
  // margin, the page does not scroll, and the five rows share the
  // height out evenly.
  expect(april.heights).toHaveLength(5);
  expect(Math.abs(april.bottomGap - 24)).toBeLessThanOrEqual(1);
  expect(april.scrolls).toBeLessThanOrEqual(1);
  expect(Math.min(...april.heights)).toBeGreaterThan(130);
  expect(Math.max(...april.heights) - Math.min(...april.heights)).toBeLessThanOrEqual(1);

  // A taller window is taller days, not an empty stretch under the grid.
  await page.setViewportSize({ width: 1300, height: 1200 });
  const taller = await rows(page);
  expect(Math.abs(taller.bottomGap - 24)).toBeLessThanOrEqual(1);
  expect(Math.min(...taller.heights)).toBeGreaterThan(Math.min(...april.heights) + 50);

  // A month of six weeks has six shorter rows in the same height.
  await page.goto('/calendar?view=month&date=2027-05-15');
  const may = await rows(page);
  expect(may.heights).toHaveLength(6);
  expect(Math.abs(may.bottomGap - 24)).toBeLessThanOrEqual(1);
  expect(Math.max(...may.heights)).toBeLessThan(Math.min(...taller.heights));

  // And a week is one row of all of it.
  await page.goto('/calendar?view=week&date=2027-05-15');
  const week = await rows(page);
  expect(week.heights).toHaveLength(1);
  expect(Math.abs(week.bottomGap - 24)).toBeLessThanOrEqual(1);
});

test('a_busy_day_makes_only_its_own_week_taller', async ({ page, app }) => {
  const { first } = await seed(app);
  // Six more episodes on March 3, which had two: more than a row of a
  // 700px window holds.
  for (let episode = 30; episode < 36; episode += 1) {
    await app.sql(
      'INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, ?, ?)',
      first,
      episode,
      at('2027-03-03T20:00:00Z') + episode,
    );
  }
  await page.setViewportSize({ width: 1300, height: 700 });
  await page.goto('/calendar?view=month&date=2027-03-15');
  await assertHtmxLoaded(page);
  await expect(cell(page, '2027-03-03').locator('.calendar-entry')).toHaveCount(8);
  const march = await rows(page);
  const [busy, ...rest] = march.heights;
  // Every entry of the busy day is inside its cell.
  const inside = await page.evaluate(() => {
    const day = document.querySelector('.calendar-cell[data-date="2027-03-03"]');
    const last = day.querySelector('.calendar-entry:last-child').getBoundingClientRect();
    return last.bottom <= day.getBoundingClientRect().bottom + 1;
  });
  expect(inside, 'the last entry is inside its day').toBe(true);
  // The other four weeks keep the share they would have had anyway.
  expect(busy).toBeGreaterThan(Math.max(...rest) + 100);
  expect(Math.max(...rest) - Math.min(...rest)).toBeLessThanOrEqual(1);
  expect(Math.max(...rest)).toBeLessThan(130);
});

// The entry of one episode, by its label.
const entryOf = (page, label) =>
  page.locator('.calendar-entry').filter({ has: page.locator('.tag', { hasText: label }) });

// What the entry's bar is drawn in, and what the token for that state is.
async function bar(entry, token) {
  return entry.evaluate((el, token) => {
    const before = getComputedStyle(el, '::before');
    // The token is one color (a hex); a probe turns it into the form a
    // computed style is written in.
    const probe = document.createElement('i');
    probe.style.color = `var(${token})`;
    document.body.append(probe);
    const rgb = getComputedStyle(probe).color;
    probe.remove();
    return {
      color: before.backgroundColor.replace(/\s+/g, ''),
      token: rgb.replace(/\s+/g, ''),
      width: before.width,
      height: before.height,
      order: before.order,
      opacity: before.opacity,
    };
  }, token);
}

test('an_entry_says_what_its_episode_is', async ({ page, app }) => {
  const { first, second } = await seed(app);
  const now = Math.floor(Date.now() / 1000);
  const hour = 3600;
  const airing = (series, episode, at) =>
    app.sql(
      'INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, ?, ?)',
      series,
      episode,
      at,
    );
  // Around now, for the states the clock decides: aired three hours
  // ago, five minutes into its 24, and three hours off. Each is looked
  // for on the week of its own day, whichever that turns out to be.
  await airing(first, 40, now - 3 * hour);
  await airing(first, 41, now - 5 * 60);
  await airing(first, 42, now + 3 * hour);
  // An unmonitored series' episode that aired is not missing.
  await airing(second, 43, now - 3 * hour);
  // And for the states the clock does not decide, in March 2027:
  // episode 1 has its file, 2 is downloading, 3 was unticked by hand.
  await app.sql(
    `INSERT INTO episode_quality_tags (series_id, episode_number, state) VALUES (?, 1, 'completed')`,
    first,
  );
  await app.sql(
    `INSERT INTO episode_quality_tags (series_id, episode_number, state) VALUES (?, 2, 'grabbed')`,
    first,
  );
  await app.sql(
    'INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, 3, 0)',
    first,
  );

  const day = (at) => new Date(at * 1000).toISOString().slice(0, 10);
  const expectState = async (entry, state, words, token) => {
    await expect(entry).toHaveCount(1);
    await expect(entry).toHaveClass(new RegExp(`\\bis-${state}\\b`));
    await expect(entry).toHaveAttribute('data-state', state);
    await expect(entry).toHaveAttribute('title', new RegExp(`\\(${words}\\)$`));
    const drawn = await bar(entry, token);
    expect(drawn.color, `${state} bar`).toBe(drawn.token);
    return drawn;
  };

  await page.setViewportSize({ width: 1300, height: 900 });
  await page.goto(`/calendar?view=week&date=${day(now - 3 * hour)}`);
  await assertHtmxLoaded(page);
  const missing = await expectState(entryOf(page, 'E40'), 'missing', 'missing', '--signal-missing');
  // In a week's grid the bar lies under the poster.
  expect(missing.order).toBe('1');
  expect(missing.height).toBe('4px');
  const stranger = await expectState(
    entryOf(page, 'E43'),
    'unmonitored',
    'not monitored',
    '--text-dim',
  );
  expect(Number(stranger.opacity)).toBeLessThan(1);

  await page.goto(`/calendar?view=week&date=${day(now - 5 * 60)}`);
  await expectState(entryOf(page, 'E41'), 'on-air', 'on air', '--signal-unmonitored');
  await page.goto(`/calendar?view=week&date=${day(now + 3 * hour)}`);
  await expectState(entryOf(page, 'E42'), 'unaired', 'unaired', '--signal-continuing');

  await page.goto('/calendar?view=month&date=2027-03-15');
  const downloaded = await expectState(
    cell(page, '2027-03-03').locator('.calendar-entry').first(),
    'downloaded',
    'downloaded',
    '--signal-ended',
  );
  // In a month it stands at the entry's left edge.
  expect(downloaded.width).toBe('3px');
  expect(downloaded.order).toBe('0');
  await expectState(
    cell(page, '2027-03-10').locator('.calendar-entry'),
    'downloading',
    'downloading',
    '--signal-downloading',
  );
  // Unticked by hand: not asked for, so not something to wait for.
  await expectState(
    cell(page, '2027-03-17').locator('.calendar-entry'),
    'unmonitored',
    'not monitored',
    '--text-dim',
  );
  // The six states are six colors.
  const colors = await page.evaluate(() =>
    ['continuing', 'ended', 'missing', 'unmonitored', 'downloading'].map((name) =>
      getComputedStyle(document.documentElement).getPropertyValue(`--signal-${name}`).trim(),
    ),
  );
  expect(new Set(colors).size).toBe(5);
});

// A calendar-scoped key as Settings would have made it.
const addKey = (app, name, key) =>
  app.sql(`INSERT INTO api_keys (name, key, scopes) VALUES (?, ?, '["calendar"]')`, name, key);

const events = (body) => body.split('BEGIN:VEVENT').slice(1);

test('the_ical_dialog_writes_the_feeds_address', async ({ page, app, baseURL }) => {
  const { first, second } = await seed(app);
  // The feed answers 503 until the app has its settings row.
  await app.seed('config_default');
  await addKey(app, 'Phone', 'phone-key');
  const now = Math.floor(Date.now() / 1000);
  const day = 86400;
  const airing = (series, episode, at) =>
    app.sql(
      'INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, ?, ?)',
      series,
      episode,
      at,
    );
  // Inside the feed's usual days: the monitored series' episodes 1 and
  // 12 (12 with its file), and the unmonitored series' 14.
  await airing(first, 50, now + day);
  await airing(first, 51, now - 2 * day);
  await airing(second, 14, now + day);
  await app.sql('DELETE FROM episode_airings WHERE series_id = ? AND episode = 1', first);
  await airing(first, 1, now + 2 * day);
  await app.sql(
    `INSERT INTO episode_quality_tags (series_id, episode_number, state) VALUES (?, 51, 'completed')`,
    first,
  );

  await page.goto('/calendar?view=month');
  await assertHtmxLoaded(page);
  await page.locator('#calendar-ical-btn').click();
  const dialog = page.locator('#calendar-subscribe-modal');
  await expect(dialog).toBeVisible();
  const url = dialog.locator('#calendar-subscribe-url');
  const feed = `${baseURL}/api/calendar.ics`;
  // Sonarr's dialog starts with every box unticked; here that is said
  // in the address, since this feed's own default is every series.
  await expect(url).toHaveValue(`${feed}?monitored=true&apikey=phone-key`);
  await expect(dialog.locator('#calendar-subscribe-copy-btn')).toBeEnabled();
  const host = new URL(baseURL).host;
  await expect(dialog.locator('#calendar-subscribe-webcal')).toHaveAttribute(
    'href',
    `webcal://${host}/api/calendar.ics?monitored=true&apikey=phone-key`,
  );
  // One key: nothing to pick, so no picker.
  await expect(dialog.locator('#calendar-subscribe-key')).toBeHidden();

  // The feed's row is split like the options over it: its name and
  // what it is for at the left, the address and its two buttons at the
  // right, on one line.
  const row = await dialog.evaluate(() => {
    const box = (el) => el.getBoundingClientRect();
    const input = document.getElementById('calendar-subscribe-url');
    const group = input.closest('.form-group');
    const label = box(group.querySelector('label'));
    const hint = group.querySelector('.form-hint');
    const copy = box(document.getElementById('calendar-subscribe-copy-btn'));
    const subscribe = box(document.getElementById('calendar-subscribe-webcal'));
    const field = box(input);
    return {
      nameAtTheLeft: label.right <= field.left,
      hintAtTheLeft: box(hint).right <= field.left,
      hintUnderTheName: box(hint).top >= label.bottom - 1,
      oneLine: Math.abs(field.top - copy.top) <= 1 && Math.abs(copy.top - subscribe.top) <= 1,
      inOrder: field.right <= copy.left && copy.right <= subscribe.left,
      hint: hint.textContent.trim(),
    };
  });
  expect(row).toEqual({
    nameAtTheLeft: true,
    hintAtTheLeft: true,
    hintUnderTheName: true,
    oneLine: true,
    inOrder: true,
    hint: 'Add it to your calendar app as a subscription by URL.',
  });
  await expect(
    dialog.locator('.setting-row', { hasText: 'Premieres only' }).locator('.setting-row-desc'),
  ).toHaveText('Only the first episode of each series gets put in the feed.');

  // The address answers with the monitored series' episodes, a week
  // back included.
  const fetchFeed = async () => {
    const response = await page.request.get(await url.inputValue());
    expect(response.status()).toBe(200);
    expect(response.headers()['content-type']).toContain('text/calendar');
    return response.text();
  };
  let body = await fetchFeed();
  expect(body).toContain('NAME:Ryokan\r\n');
  expect(events(body)).toHaveLength(3);
  expect(body).toContain('SUMMARY:First Light - 50\r\n');
  expect(body).not.toContain('Second Wind');
  // Confirmed once it is downloaded, tentative until then.
  const of = (summary) => events(body).find((e) => e.includes(`SUMMARY:${summary}\r\n`));
  expect(of('First Light - 51')).toContain('STATUS:CONFIRMED');
  expect(of('First Light - 51')).toContain('DESCRIPTION:Downloaded');
  expect(of('First Light - 50')).toContain('STATUS:TENTATIVE');
  expect(of('First Light - 50')).toContain('DESCRIPTION:Unaired');
  expect(of('First Light - 50')).toMatch(/DTSTART:\d{8}T\d{6}Z/);

  await dialog.locator('#calendar-ical-unmonitored').check();
  await expect(url).toHaveValue(`${feed}?apikey=phone-key`);
  body = await fetchFeed();
  expect(events(body)).toHaveLength(4);
  expect(body).toContain('SUMMARY:Second Wind - 14\r\n');

  await dialog.locator('#calendar-ical-premieres').check();
  await expect(url).toHaveValue(`${feed}?seriesPremieresOnly=true&apikey=phone-key`);
  body = await fetchFeed();
  expect(events(body)).toHaveLength(1);
  expect(body).toContain('SUMMARY:First Light - 01\r\n');

  // All-day events carry the browser's offset (UTC in this file), so
  // the day is the viewer's.
  await dialog.locator('#calendar-ical-allday').check();
  await expect(url).toHaveValue(`${feed}?seriesPremieresOnly=true&allDayEvents=true&tz=0&apikey=phone-key`);
  body = await fetchFeed();
  expect(body).toMatch(/DTSTART;VALUE=DATE:\d{8}\r\n/);
  expect(body).not.toMatch(/DTSTART:\d/);
  await expect(dialog.locator('#calendar-subscribe-webcal')).toHaveAttribute(
    'href',
    `webcal://${host}/api/calendar.ics?seriesPremieresOnly=true&allDayEvents=true&tz=0&apikey=phone-key`,
  );

  // The address is selected when the field is focused, as Sonarr's is.
  await url.focus();
  const selected = await url.evaluate((el) => el.selectionEnd - el.selectionStart);
  expect(selected).toBe((await url.inputValue()).length);
});

test('the_ical_dialog_picks_between_keys_and_says_when_there_is_none', async ({
  page,
  app,
  baseURL,
}) => {
  await seed(app);
  await page.goto('/calendar?view=month');
  await assertHtmxLoaded(page);
  await page.locator('#calendar-ical-btn').click();
  const dialog = page.locator('#calendar-subscribe-modal');
  // No key: where to make one, and no options to tick for an address
  // that cannot be written.
  await expect(dialog.locator('.modal-message')).toContainText('calendar');
  await expect(dialog.locator('.modal-message a')).toHaveAttribute(
    'href',
    '/settings?tab=api_keys',
  );
  await expect(dialog.locator('.setting-row')).toHaveCount(0);
  await expect(dialog.locator('#calendar-subscribe-url')).toHaveCount(0);

  await app.seed('config_default');
  await addKey(app, 'Phone', 'phone-key');
  await addKey(app, 'Laptop', 'laptop-key');
  await page.reload();
  await page.locator('#calendar-ical-btn').click();
  const picker = dialog.locator('#calendar-subscribe-key');
  await expect(picker).toBeVisible();
  const url = dialog.locator('#calendar-subscribe-url');
  const first = await picker.inputValue();
  const firstKey = (await picker.locator('option').first().textContent()).trim() === 'Phone' ? 'phone-key' : 'laptop-key';
  expect(first).not.toBe('');
  await expect(url).toHaveValue(`${baseURL}/api/calendar.ics?monitored=true&apikey=${firstKey}`);
  const other = firstKey === 'phone-key' ? 'Laptop' : 'Phone';
  await picker.selectOption({ label: other });
  await expect(url).toHaveValue(
    `${baseURL}/api/calendar.ics?monitored=true&apikey=${other.toLowerCase()}-key`,
  );
  // A wrong key gets nothing from the feed.
  const refused = await page.request.get(`${baseURL}/api/calendar.ics?apikey=not-a-key`);
  expect(refused.status()).toBe(401);
});

test.describe('west of Greenwich', () => {
  test.use({ timezoneId: 'America/Chicago' });

  test('a_day_begins_at_the_browsers_midnight', async ({ page, app }) => {
    const { first } = await seed(app);
    // 00:30 UTC on Sunday March 7 is 6:30 on Saturday evening in
    // Chicago (six hours behind until the clocks change on the 14th).
    await app.sql(
      'INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, 20, ?)',
      first,
      at('2027-03-07T00:30:00Z'),
    );
    // A first visit: the server has no offset yet and cuts the days in
    // UTC; the page tells it and asks for the grid again.
    await page.goto('/calendar?view=month&date=2027-03-15');
    await assertHtmxLoaded(page);
    await expect(page.locator('.calendar-days')).toHaveAttribute('data-tz', '-360');
    const saturday = cell(page, '2027-03-06').locator('.calendar-entry');
    await expect(saturday).toHaveCount(1);
    await expect(saturday.locator('.tag')).toHaveText(['E20']);
    await expect(saturday.locator('.calendar-entry-time')).toHaveText(/6:30\s?PM/);
    await expect(cell(page, '2027-03-07').locator('.calendar-entry')).toHaveCount(0);
    // Asking again put nothing on the page twice.
    await expect(page.locator('.page-toolbar')).toHaveCount(1);
    await expect(page.locator('#calendar-nav')).toHaveCount(1);

    // From then on a page arrives cut at the right hour, with no second
    // request: the week of the 28th ends on that Saturday.
    let again = 0;
    page.on('request', (r) => {
      if (new URL(r.url()).pathname === '/calendar') again += 1;
    });
    await page.goto('/calendar?view=week&date=2027-03-06');
    await expect(page.locator('.calendar-days')).toHaveAttribute('data-tz', '-360');
    await expect(cell(page, '2027-03-06').locator('.calendar-entry')).toHaveCount(1);
    await page.waitForTimeout(300);
    expect(again, 'requests for the calendar on a later visit').toBe(1);
  });
});

test.describe('east of Greenwich', () => {
  test.use({ timezoneId: 'Asia/Tokyo' });

  test('a_late_night_episode_is_on_the_next_morning', async ({ page, app }) => {
    const { first } = await seed(app);
    // 16:00 UTC on Saturday March 6 is 1:00 on Sunday morning in Tokyo.
    await app.sql(
      'INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, 21, ?)',
      first,
      at('2027-03-06T16:00:00Z'),
    );
    await page.goto('/calendar?view=month&date=2027-03-15');
    await assertHtmxLoaded(page);
    await expect(page.locator('.calendar-days')).toHaveAttribute('data-tz', '540');
    const sunday = cell(page, '2027-03-07').locator('.calendar-entry');
    await expect(sunday).toHaveCount(1);
    await expect(sunday.locator('.tag')).toHaveText(['E21']);
    await expect(sunday.locator('.calendar-entry-time')).toHaveText(/1:00\s?AM/);
    await expect(cell(page, '2027-03-06').locator('.calendar-entry')).toHaveCount(0);
  });
});
