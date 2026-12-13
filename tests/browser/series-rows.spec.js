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

import { test, expect, assertHtmxHandledInPlace, assertDomContains } from './harness.js';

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

// Row `n`'s classes, status tooltip and quality cell.
async function rowState(page, n) {
  return page.evaluate((n) => {
    for (const row of document.querySelectorAll('.episode-table tbody tr')) {
      if (row.querySelector('.ep-col-num').textContent !== String(n)) continue;
      const quality = row.querySelector('.ep-col-quality');
      return {
        row: row.className,
        status: row.querySelector('.ep-status-icon').title,
        quality: quality.className,
        html: quality.innerHTML,
      };
    }
    return null;
  }, n);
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
    status: 'Missing',
    quality: 'ep-col-quality ep-q-missing',
    html: 'Missing',
  });
  expect(await rowState(page, 5)).toMatchObject({ row: 'ep-row-unaired', quality: 'ep-col-quality ep-q-unaired', html: 'Unaired' });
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
    status: 'Downloaded, not imported',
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
