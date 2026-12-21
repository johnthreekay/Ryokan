// The basic htmx loop end to end: the vendored script loads, the episode
// bookmark's listener (series_episode_actions.js) posts form-encoded
// values through `htmx.ajax` to the `Form` extractor, and the answer
// replaces the button (`outerHTML`).

import { test, expect, exec, fixtureErrors } from './harness.js';

test('episode_monitor_button_swaps_in_browser', async ({ app, page }) => {
  // The fixture page holds one bookmark in a one-row table plus the
  // scripts that post its clicks.
  const seriesId = await app.seed('series', { anilist_id: 12345, title: 'BrowserTest Anime' });
  await app.seed('episode_monitored', { series_id: seriesId, episode: 1, monitored: true });

  await page.goto(`/__test/episode-monitor-fixture?series_id=${seriesId}&episode_number=1`);

  const button = page.locator('button.ep-mon-btn');
  expect(
    await button.getAttribute('aria-pressed'),
    'fixture should render the seeded monitored=true state',
  ).toBe('true');
  expect(
    await button.getAttribute('class'),
    'pre-click button should carry ep-mon-yes class',
  ).toContain('ep-mon-yes');

  const posted = page.waitForRequest((r) => r.url().endsWith('/api/library/episode-monitoring'));
  await button.click();
  expect(
    new URLSearchParams((await posted).postData() || '').toString(),
    'the listener sends the series, the episode and the opposite of what is shown',
  ).toBe(`series_id=${seriesId}&episode_number=1&monitored=false`);

  await expect(async () => {
    const swapped = page.locator('button.ep-mon-btn');
    // Only the handler's partial has `aria-pressed="false"` and a title,
    // and empty text (its icon is a CSS mask); the fixture's button reads
    // "bookmark".
    expect(await swapped.getAttribute('aria-pressed')).toBe('false');
    expect(await swapped.getAttribute('class')).toContain('ep-mon-no');
    expect(await swapped.getAttribute('title')).toBe('Not monitored');
    expect((await swapped.textContent()).trim()).toBe('');
    // The partial carries no htmx attributes: the listener sends the
    // next click too.
    expect(
      await swapped.evaluate((b) => [...b.attributes].map((a) => a.name).filter((n) => n.startsWith('hx-'))),
    ).toEqual([]);
  }, 'button did not swap to monitored=false within 3s').toPass({ timeout: 3000 });

  // The partial is rendered from the request, so read the row back: a
  // handler that skipped the write would look the same.
  const rows = await app.sql(
    'SELECT monitored FROM episode_monitor_state WHERE series_id = ? AND episode_number = ?',
    seriesId,
    1,
  );
  expect(rows, 'DB row must reflect the post-click state').toEqual([{ monitored: 0 }]);
});

// The series page's two `hx-on::` shapes under htmx 4's colon-separated
// event names: `hx-on::response:error` reverts a rejected checkbox, and
// `hx-on::after:request` reads `event.detail.ctx.response.status` (htmx 4
// has no `detail.successful`). htmx 2 spellings bind to events that never
// fire.
test('hx_on_handlers_fire_under_htmx_4_event_names', async ({ page }) => {
  await page.goto('/__test/hx-on-fixture');

  // A 400 makes the response:error handler flip the box back.
  await page.locator('#hx-on-toggle').click();
  let status = null;
  for (const deadline = Date.now() + 3000; ; ) {
    status = await exec(page, 'return window.__hxOnErrorStatus || null;');
    if (status === 400 || Date.now() > deadline) break;
    await page.waitForTimeout(50);
  }
  expect(
    status,
    'hx-on::response:error never fired for the rejected POST; fixture errors: ' +
      JSON.stringify(await fixtureErrors(page)),
  ).toBe(400);

  expect(
    await page.locator('#hx-on-toggle').evaluate((el) => el.checked),
    'the response:error handler must revert the checkbox to its server-side state',
  ).toBe(true);

  // Accepted POST: after:request sees the 200.
  await page.locator('#hx-on-accept').click();
  await expect
    .poll(() => exec(page, 'return window.__hxOnAfterRequestOk === true;'), {
      timeout: 3000,
      message: 'hx-on::after:request never saw a < 400 status for the accepted POST',
    })
    .toBe(true);
});
