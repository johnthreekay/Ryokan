// The series page's episode rows, on a real series page.
//
// A row's bookmark carries no hx-* attributes: one click listener in
// series_episode_actions.js posts its clicks through `htmx.ajax` and
// swaps in the handler's partial. htmx used to set up each of One
// Piece's 1,180 bookmarks on its own.
//
// A forced refresh (`refreshEpisodeRows({ force: true })`, after every
// grab, search, delete and cancel) writes only what changed: it used to
// rewrite every row's status and quality cells and its file facts, over
// 100 ms on One Piece. The markup the page's script writes has to be
// the markup series.html renders, or the first refresh after a load
// rewrites the rows that differ.
//
// The table carries `hx-ignore`, and a listener in base.html's head
// keeps htmx's processing walk out of it (One Piece: 15 ms of a load),
// on a full load and on a boosted one.
//
// The row's other buttons (title, auto search, interactive search, tag
// override) carry no onclick: one listener in series_episode_actions.js
// takes their clicks, and the override's prefill is its `data-class`,
// which a forced refresh keeps current. The status cell draws its icon
// itself: its classes and title are the status.

import {
  test,
  expect,
  assertHtmxHandledInPlace,
  assertDomContains,
  clickSidebarLink,
  waitForPath,
} from './harness.js';

// The page's own script errors (a real page, not a fixture: nothing
// installs `__ryokanFixtureErrors` on it).
function collectErrors(page) {
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  return errors;
}

// A forced refresh, and the tbody mutations it made, each as
// "<episode>:<type>[:<attribute>]".
async function forcedRefreshMutations(page) {
  return page.evaluate(
    () =>
      new Promise((resolve) => {
        const tbody = document.querySelector('.episode-table tbody');
        const seen = [];
        const observer = new MutationObserver((list) => seen.push(...list));
        observer.observe(tbody, { subtree: true, childList: true, attributes: true, characterData: true });
        refreshEpisodeRows({ force: true });
        const started = Date.now();
        const tick = setInterval(() => {
          if (dlPoll.refreshing && Date.now() - started < 5000) return;
          clearInterval(tick);
          seen.push(...observer.takeRecords());
          observer.disconnect();
          resolve(
            seen.map((m) => {
              const el = m.target.nodeType === 1 ? m.target : m.target.parentElement;
              const row = el && el.closest('tr');
              const num = row ? row.querySelector('.ep-col-num').textContent : '?';
              return `${num}:${m.type}${m.attributeName ? ':' + m.attributeName : ''}`;
            }),
          );
        }, 10);
      }),
  );
}

// Row `n`'s classes, status cell (its classes and tooltip) and quality
// cell.
async function rowState(page, n) {
  return page.evaluate((n) => {
    for (const row of document.querySelectorAll('.episode-table tbody tr')) {
      if (row.querySelector('.ep-col-num').textContent !== String(n)) continue;
      const quality = row.querySelector('.ep-col-quality');
      const status = row.querySelector('.ep-col-status');
      return {
        row: row.className,
        statusClass: status.className,
        status: status.title,
        statusHtml: status.innerHTML,
        quality: quality.className,
        html: quality.innerHTML,
      };
    }
    return null;
  }, n);
}

// Row `n` of the episode table.
function row(page, n) {
  return page
    .locator('.episode-table tbody tr')
    .filter({ has: page.locator('td.ep-col-num', { hasText: new RegExp(`^${n}$`) }) });
}

// A forced refresh, waited out.
async function forcedRefresh(page) {
  await page.evaluate(() => refreshEpisodeRows({ force: true }));
  await page.waitForFunction(() => !dlPoll.refreshing);
}

test('episode_bookmark_posts_from_one_listener', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7101, title: 'Bookmark Rows', episodes: 3 });
  await page.goto(`/series/${seriesId}`);

  const buttons = page.locator('.episode-table tbody .ep-mon-btn');
  await expect(buttons).toHaveCount(3);
  const attrs = await buttons.evaluateAll((all) =>
    all.flatMap((b) => [...b.attributes].map((a) => a.name)).filter((n) => n.startsWith('hx-') || n === 'type'),
  );
  expect(attrs, 'a bookmark carries no hx-* attribute and no type').toEqual([]);

  // Rows run newest first: episode 2 is the second row.
  const second = page.locator('.episode-table tbody tr:nth-child(2) .ep-mon-btn');
  const first = page.locator('.episode-table tbody tr:nth-child(3) .ep-mon-btn');
  const before = await second.getAttribute('aria-pressed');
  const firstBefore = await first.getAttribute('aria-pressed');
  const countBefore = parseInt(await page.locator('#monitor-count').textContent(), 10);
  const flipped = before === 'true' ? 'false' : 'true';

  const posted = page.waitForRequest((r) => r.url().endsWith('/api/library/episode-monitoring'));
  await second.click();
  expect(
    new URLSearchParams((await posted).postData() || '').toString(),
    'the series, the episode read off the row, and the opposite of what is shown',
  ).toBe(`series_id=${seriesId}&episode_number=2&monitored=${flipped}`);

  await expect(second, 'the partial swapped in, in its new state').toHaveAttribute('aria-pressed', flipped);
  await expect(second).toHaveClass(flipped === 'true' ? /ep-mon-yes/ : /ep-mon-no/);
  // The answer's HX-Trigger moved the count.
  await expect(page.locator('#monitor-count')).toHaveText(
    `${countBefore + (flipped === 'true' ? 1 : -1)} monitored`,
  );
  await expect(first, 'the neighbor is left alone').toHaveAttribute('aria-pressed', firstBefore);
  await assertHtmxHandledInPlace(page, `${app.baseURL}/series/`);
  await assertDomContains(page, 'Chapter 1');
  const rows = await app.sql(
    'SELECT monitored FROM episode_monitor_state WHERE series_id = ? AND episode_number = ?',
    seriesId,
    2,
  );
  expect(rows, 'the write landed').toEqual([{ monitored: flipped === 'true' ? 1 : 0 }]);

  // The swapped-in button posts the next click itself, back again.
  await second.click();
  await expect(second).toHaveAttribute('aria-pressed', before);
  expect(errors, 'the page threw').toEqual([]);
});

test('forced_refresh_writes_only_what_changed', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7102, title: 'Refresh Rows', episodes: 5 });
  // Every state a row can be in: a failed grab with a tag to review,
  // one downloading, one downloaded and not imported, one missing, and
  // the last one unaired with no title.
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state, needs_review) VALUES " +
      "(?, 1, 'BD 1080p', 'failed', 1), (?, 2, 'WEB 1080p', 'grabbed', 0), (?, 3, 'WEB 720p', 'completed', 0)",
    seriesId,
    seriesId,
    seriesId,
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  expect(await rowState(page, 4)).toEqual({
    row: 'ep-row-missing',
    statusClass: 'ep-col-status ep-status-icon ep-missing',
    status: 'Missing',
    statusHtml: '',
    quality: 'ep-col-quality ep-q-missing',
    html: 'Missing',
  });
  expect(await rowState(page, 5)).toMatchObject({
    row: 'ep-row-unaired',
    statusClass: 'ep-col-status ep-status-icon ep-unaired',
    status: 'Unaired',
    quality: 'ep-col-quality ep-q-unaired',
    html: 'Unaired',
  });
  await expect(page.locator('.episode-table tbody tr:nth-child(1) .ep-title-btn')).toHaveText('Episode 5');

  expect(await forcedRefreshMutations(page), 'a refresh that changes nothing writes nothing').toEqual([]);
  // Twice: the first refresh did not leave anything to settle either.
  expect(await forcedRefreshMutations(page)).toEqual([]);

  // Episode 4 is downloaded: only its row changes, to what the server
  // renders for it.
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES (?, 4, 'BD 720p', 'completed')",
    seriesId,
  );
  const changed = await forcedRefreshMutations(page);
  expect(changed.length, 'episode 4 changed').toBeGreaterThan(0);
  expect(changed.filter((m) => !m.startsWith('4:')), 'no other row is written').toEqual([]);
  expect(await rowState(page, 4)).toEqual({
    row: 'ep-row-have',
    statusClass: 'ep-col-status ep-status-icon ep-have',
    status: 'Downloaded, not imported',
    statusHtml: '',
    quality: 'ep-col-quality',
    html: '<span class="tag tag-quality">BD 720p</span>',
  });

  // A fresh load renders the same row: the script wrote what the server
  // writes.
  const live = await page.evaluate(() => document.querySelector('.episode-table tbody').innerHTML);
  await page.reload();
  await page.waitForLoadState('networkidle');
  expect(await page.evaluate(() => document.querySelector('.episode-table tbody').innerHTML)).toBe(live);
  expect(errors, 'the page threw').toEqual([]);
});

test('episode_table_is_left_out_of_htmx_processing', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7103, title: 'Pruned Rows', episodes: 3 });
  // Every element htmx's processing walk starts from: the context of
  // its `hx-on` XPath, which visits each element under it.
  await page.addInitScript(() => {
    window.__htmxWalked = [];
    const evaluate = XPathExpression.prototype.evaluate;
    XPathExpression.prototype.evaluate = function (node, ...rest) {
      window.__htmxWalked.push(node);
      return evaluate.call(this, node, ...rest);
    };
  });

  // What htmx sets up around the table is still set up: the top bar's
  // search box, and the bookmark, which posts through `htmx.ajax`.
  async function check(how) {
    await expect(page.locator('.episode-table'), `${how}: the table is marked`).toHaveAttribute('hx-ignore', '');
    await page.waitForFunction(() => !!(document.getElementById('topbar-search-input')._htmx || {}).initialized);
    expect(
      await page.evaluate(() => {
        const table = document.querySelector('.episode-table');
        return window.__htmxWalked.filter((n) => n.contains(table)).length;
      }),
      `${how}: no processing walk took in the table`,
    ).toBe(0);

    await page.fill('#topbar-search-input', 'Pruned');
    await expect(
      page.locator(`#topbar-search-results a[href="/series/${seriesId}"]`),
      `${how}: the search box fetched its matches`,
    ).toHaveCount(1);
    await page.fill('#topbar-search-input', '');
    await expect(page.locator('#topbar-search-results')).toBeEmpty();

    const bookmark = page.locator('.episode-table tbody tr:nth-child(1) .ep-mon-btn');
    const pressed = await bookmark.getAttribute('aria-pressed');
    await bookmark.click();
    await expect(bookmark, `${how}: the bookmark flipped`).toHaveAttribute(
      'aria-pressed',
      pressed === 'true' ? 'false' : 'true',
    );
  }

  await page.goto(`/series/${seriesId}`);
  await check('full load');

  // Boosted links on the page still go by boost: the document, and this
  // marker on its window, stay.
  await page.evaluate(() => {
    window.__sameDocument = true;
  });
  await clickSidebarLink(page, '/', '/');
  expect(await page.evaluate(() => window.__sameDocument), 'the sidebar link went by boost').toBe(true);
  await page.locator(`a.series-card[href="/series/${seriesId}"]`).click();
  await waitForPath(page, `/series/${seriesId}`);
  expect(await page.evaluate(() => window.__sameDocument), 'the library card went by boost').toBe(true);
  await check('boosted load');

  await clickSidebarLink(page, '/', '/');
  expect(
    await page.evaluate(() => window.__sameDocument),
    'a link on the boosted series page went by boost',
  ).toBe(true);
  expect(errors, 'the page threw').toEqual([]);
});

test('row_buttons_act_through_one_listener', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7104, title: 'Listener Rows', episodes: 4 });
  // Episode 2 has a classification for the override dialog to prefill.
  // Episode 1 has a tag row with none (the button is off for a row with
  // nothing to tag: no file and no row).
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state, source, resolution, web_kind) " +
      "VALUES (?, 2, 'WEBRip 720p', 'failed', 'Web', '720p', 'WEBRip'), (?, 1, 'UNKNOWN', 'failed', '', '', '')",
    seriesId,
    seriesId,
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  const handlers = await page
    .locator('.episode-table tbody button')
    .evaluateAll((all) => all.filter((b) => b.hasAttribute('onclick')).length);
  expect(handlers, 'no row button carries an onclick').toBe(0);
  await expect(row(page, 2).locator('.btn-episode-override')).toHaveAttribute('data-class', 'Web|720p|false|false|WEBRip');
  await expect(row(page, 1).locator('.btn-episode-override'), 'no classification, no prefill').not.toHaveAttribute('data-class');
  await expect(row(page, 3).locator('.btn-episode-override'), 'nothing to tag').toBeDisabled();

  // A click on a title opens the episode dialog for that row.
  await row(page, 3).locator('.ep-title-btn').click();
  await expect(page.locator('#ep-detail-modal')).toBeVisible();
  await expect(page.locator('#ep-detail-title')).toHaveText('Episode 3');
  await page.keyboard.press('Escape');
  await expect(page.locator('#ep-detail-modal')).toBeHidden();

  // So does Enter on a focused title.
  await row(page, 2).locator('.ep-title-btn').focus();
  await page.keyboard.press('Enter');
  await expect(page.locator('#ep-detail-modal')).toBeVisible();
  await expect(page.locator('#ep-detail-title')).toHaveText('Episode 2');
  await page.keyboard.press('Escape');
  await expect(page.locator('#ep-detail-modal')).toBeHidden();

  // The override dialog, prefilled with the row's classification, and
  // with the defaults for a row that has none.
  await row(page, 2).locator('.btn-episode-override').click();
  await expect(page.locator('#override-modal')).toBeVisible();
  await expect(page.locator('#override-title')).toHaveText('Override classification: Episode 2');
  await expect(page.locator('#override-source')).toHaveValue('webrip');
  await expect(page.locator('#override-resolution')).toHaveValue('720p');
  await page.keyboard.press('Escape');
  await expect(page.locator('#override-modal')).toBeHidden();
  await row(page, 1).locator('.btn-episode-override').click();
  await expect(page.locator('#override-title')).toHaveText('Override classification: Episode 1');
  await expect(page.locator('#override-source')).toHaveValue('bluray');
  await expect(page.locator('#override-resolution')).toHaveValue('1080p');
  await page.keyboard.press('Escape');
  await expect(page.locator('#override-modal')).toBeHidden();

  // The two searches ask for the row's episode (answered here, so no
  // search leaves the host).
  await page.route('**/auto-search/**', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: '{"grabbed":[]}' }),
  );
  await page.route('**/interactive-search/**', (route) =>
    route.fulfill({ status: 200, contentType: 'text/html', body: '<p id="isearch-stub">No results</p>' }),
  );
  // The auto search button keeps its name while its title shows the
  // search's outcome: the row names it by the title alone.
  const autoButton = row(page, 3).locator('.btn-episode-search');
  await expect(autoButton).toHaveAccessibleName('Auto search episode 3');
  const auto = page.waitForRequest((r) => r.url().includes('/auto-search/'));
  await autoButton.click();
  expect(new URL((await auto).url()).pathname).toMatch(/\/auto-search\/3$/);
  await expect(autoButton).toHaveAttribute('title', 'No matching release found');
  await expect(autoButton).toHaveAccessibleName('Auto search episode 3');
  const interactive = page.waitForRequest((r) => r.url().includes('/interactive-search/'));
  await row(page, 4).locator('.btn-episode-isearch').click();
  expect(new URL((await interactive).url()).pathname).toMatch(/\/interactive-search\/4$/);
  await expect(page.locator('#isearch-title')).toHaveText('Interactive Search: Episode 4');
  await expect(page.locator('#isearch-stub')).toBeVisible();
  expect(errors, 'the page threw').toEqual([]);
});

test('forced_refresh_keeps_override_prefill_current', async ({ app, page }) => {
  const errors = collectErrors(page);
  const seriesId = await app.seed('episode_series', { anilist_id: 7105, title: 'Prefill Rows', episodes: 3 });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  const override = row(page, 2).locator('.btn-episode-override');
  await expect(override).not.toHaveAttribute('data-class');
  await expect(override).not.toHaveClass(/is-manual-override/);
  const rendered = await page.evaluate(() => document.querySelector('.episode-table tbody').innerHTML);

  // Episode 2 is pinned to DVD 480p (the episodes JSON says so here).
  await page.route('**/api/series/*/episodes', async (route) => {
    const response = await route.fetch();
    const episodes = await response.json();
    for (const ep of episodes) {
      if (ep.number !== 2) continue;
      Object.assign(ep, {
        quality: 'DVD-480p',
        class_source: 'DVD',
        class_resolution: '480p',
        class_is_remux: false,
        class_is_bdmv: false,
        class_web_kind: '',
        manual_override: true,
      });
    }
    await route.fulfill({ response, json: episodes });
  });
  await forcedRefresh(page);
  await expect(override).toHaveAttribute('data-class', 'DVD|480p|false|false|');
  await expect(override).toHaveClass(/is-manual-override/);
  await expect(override).toHaveAttribute('title', 'Edit pinned tag');
  await expect(override).toHaveAttribute('aria-label', 'Edit pinned source/resolution tag for episode 2');
  await override.click();
  await expect(page.locator('#override-source')).toHaveValue('dvd');
  await expect(page.locator('#override-resolution')).toHaveValue('480p');
  await page.keyboard.press('Escape');
  await expect(page.locator('#override-modal')).toBeHidden();

  // And back: the rows are again what the server renders.
  await page.unroute('**/api/series/*/episodes');
  await forcedRefresh(page);
  await expect(override).not.toHaveAttribute('data-class');
  await expect(override).not.toHaveClass(/is-manual-override/);
  expect(await page.evaluate(() => document.querySelector('.episode-table tbody').innerHTML)).toBe(rendered);
  expect(errors, 'the page threw').toEqual([]);
});
