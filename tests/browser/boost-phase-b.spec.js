// Per-page JS lifecycle under boost (`ryokanRegisterPageInit` in
// `static/js/page_lifecycle.js`): pollers mount on entry and unmount on
// exit, so boosted re-entries never stack intervals, and `[data-ts]`
// refreshes on `htmx.onLoad`.

import {
  test,
  expect,
  assertHtmxLoaded,
  clickSidebarLink,
  exec,
  waitForJsTruthy,
  waitForPath,
  withMessage,
} from './harness.js';

// Phone width: the sidebar is a drawer, opened by `clickSidebarLink`.
async function setMobileViewport(page) {
  await page.setViewportSize({ width: 480, height: 800 });
}

// A boosted entry into Downloads starts the queue poller
// (`window.__downloadsQueuePoller` set by the lifecycle mount).
test('boosted_nav_into_downloads_starts_queue_poller', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  const initialTypeof = await withMessage(
    exec(page, 'return typeof window.__downloadsQueuePoller;'),
    'read pre-nav poller',
  );
  expect(
    initialTypeof === 'undefined' || initialTypeof === 'object',
    'before navigating to Downloads, the poller handle must be ' +
      `undefined OR null (=== object); got: ${JSON.stringify(initialTypeof)}`,
  ).toBe(true);

  await withMessage(clickSidebarLink(page, '/downloads', '/downloads'), 'nav to downloads');

  // The mount runs after the swap settles; poll, don't sleep.
  await withMessage(
    waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 5000),
    'after boosted nav into /downloads, window.__downloadsQueuePoller ' +
      'must be a live interval handle; got null/undefined, meaning the ' +
      "lifecycle mount didn't fire (or page_lifecycle.js didn't load)",
  );
});

// A boosted exit from Downloads stops the poller; otherwise every visit
// adds an interval and the polling rate compounds.
test('boosted_nav_out_of_downloads_clears_queue_poller', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/downloads');
  await assertHtmxLoaded(page);

  await withMessage(
    waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 5000),
    'poller should be live on direct /downloads load',
  );

  // The unmount fires when the page's `check()` turns falsy after the swap.
  await withMessage(clickSidebarLink(page, '/', '/'), 'nav to library');

  await withMessage(
    waitForJsTruthy(page, 'window.__downloadsQueuePoller === null', 5000),
    'after navigating away from /downloads, the queue poller ' +
      'handle must be null (cleared by lifecycle unmount); got ' +
      'non-null value, meaning the interval is still firing in ' +
      'the background: leak',
  );
});

// After four Downloads landings with Library in between, exactly one
// loadQueue interval is alive, and it is the current handle.
test('pingpong_nav_does_not_stack_pollers', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  // Count opened minus cleared loadQueue intervals. The raw call count
  // varies with script re-execution; the net must be 0 or 1.
  await withMessage(
    exec(
      page,
      `window.__loadQueueIntervalCalls__ = 0;
       window.__loadQueueClearedHandles__ = new Set();
       window.__loadQueueOpenedHandles__ = new Set();
       const origSet = window.setInterval;
       const origClear = window.clearInterval;
       window.setInterval = function (fn, ms) {
           const h = origSet(fn, ms);
           if (fn === window.loadQueue) {
               window.__loadQueueIntervalCalls__++;
               window.__loadQueueOpenedHandles__.add(h);
           }
           return h;
       };
       window.clearInterval = function (h) {
           if (window.__loadQueueOpenedHandles__.has(h)) {
               window.__loadQueueClearedHandles__.add(h);
           }
           return origClear(h);
       };`,
    ),
    'instrument set/clearInterval',
  );

  for (let i = 0; i < 3; i++) {
    await withMessage(clickSidebarLink(page, '/downloads', '/downloads'), 'nav to downloads');
    await withMessage(
      waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 3000),
      'poller mounted',
    );
    await withMessage(clickSidebarLink(page, '/', '/'), 'nav to library');
    await withMessage(
      waitForJsTruthy(page, 'window.__downloadsQueuePoller === null', 3000),
      'poller cleared',
    );
  }
  await withMessage(clickSidebarLink(page, '/downloads', '/downloads'), 'final nav to downloads');
  await withMessage(
    waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 3000),
    'final poller mounted',
  );

  const net = await withMessage(
    exec(
      page,
      `return window.__loadQueueOpenedHandles__.size -
              window.__loadQueueClearedHandles__.size;`,
    ),
    'read net',
  );
  const n = Number.isInteger(net) ? net : -1;
  expect(
    n,
    'after 4 ping-pong navs ending on /downloads, exactly one ' +
      `loadQueue interval should be alive; got net=${n} live ` +
      "handles. A net > 1 means the unmount didn't fire on " +
      'every leave (memory leak). A net < 1 means the mount ' +
      "didn't fire on the final entry.",
  ).toBe(1);

  const activeMatches = await withMessage(
    exec(
      page,
      `return window.__loadQueueOpenedHandles__.has(window.__downloadsQueuePoller) &&
              !window.__loadQueueClearedHandles__.has(window.__downloadsQueuePoller);`,
    ),
    'compare active',
  );
  expect(
    activeMatches,
    'the currently-active __downloadsQueuePoller must be tracked ' +
      'as opened-but-not-cleared in our instrumentation',
  ).toBe(true);
});

// `[data-ts]` nodes that arrive in a boosted swap are re-rendered on that
// swap (`htmx.onLoad`), not only on DOMContentLoaded and the 30 s tick.
// The server already writes the span humanized, so the browser clock is
// set three days ahead: only the page's refresh turns "just now" into
// "3d ago".
test('data_ts_rebinds_after_boosted_nav', async ({ app, page }) => {
  const seriesId = await app.seed('series', { anilist_id: 1, title: 'Test Show' });
  await withMessage(
    app.seed('grab', {
      hash: 'abc123def456abc123def456abc123def4567890',
      name: '[Group] Test Show - 01.mkv',
      series_id: seriesId,
      episodes: [1],
      batch: false,
    }),
    'seed grab',
  );

  // Timers keep running, so htmx and the poller behave as usual.
  const threeDaysMs = 3 * 24 * 60 * 60 * 1000;
  await page.clock.setFixedTime(Date.now() + threeDaysMs);

  await setMobileViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  // A full load would refresh from DOMContentLoaded and hide a broken
  // onLoad hook, so both hops must be boosted.
  await exec(page, "window.__dataTsBoostMarker = 'planted';");

  // Queue first (no history rows), then History.
  await withMessage(clickSidebarLink(page, '/downloads', '/downloads'), 'nav to downloads');
  await withMessage(
    clickSidebarLink(page, '/downloads?tab=history', '/downloads'),
    'nav to history',
  );
  await withMessage(
    page.locator('[data-ts]').first().waitFor({ state: 'attached', timeout: 5000 }),
    'data-ts span present',
  );

  const marker = await exec(page, 'return typeof window.__dataTsBoostMarker;');
  expect(
    marker,
    'both navigations must be boosted swaps: a full document load refreshes ' +
      'timestamps from DOMContentLoaded and would hide a broken htmx.onLoad hook',
  ).toBe('string');

  const readText = () =>
    exec(
      page,
      `const el = document.querySelector('[data-ts]');
       return el ? el.textContent.trim() : '';`,
    );
  await expect
    .poll(readText, {
      timeout: 3000,
      intervals: [50],
      message:
        '[data-ts] must be re-rendered by the page after a boosted nav: the server wrote ' +
        'its own "just now", and with the browser clock three days ahead the refresh in ' +
        "base.js turns it into \"3d ago\". Anything else means the `htmx.onLoad` hook didn't run it",
    })
    .toBe('3d ago');
});

// htmx loads once, from the `<head>`, which boost never swaps. Loaded in
// the body, every boosted page would run it again and leave another
// instance listening, so one Back fires several history restores.
test('htmx_loads_once_however_many_pages_are_boosted', async ({ page }) => {
  await page.goto('/');
  await assertHtmxLoaded(page);
  await page.evaluate(() => {
    window.__firstHtmx = window.htmx;
    window.__restores = 0;
    document.addEventListener('htmx:before:history:restore', () => {
      window.__restores += 1;
    });
  });

  await clickSidebarLink(page, '/calendar', '/calendar');
  await clickSidebarLink(page, '/wanted', '/wanted');
  await clickSidebarLink(page, '/search', '/search');
  expect(
    await page.evaluate(() => window.htmx === window.__firstHtmx),
    'the htmx the first page loaded is the one in use',
  ).toBe(true);

  await page.evaluate(() => history.back());
  await waitForPath(page, '/wanted');
  await expect(page.locator('.page-toolbar h2')).toHaveText('Missing');
  // Long enough for a second instance's restore to have fired too.
  await page.waitForTimeout(300);
  expect(await page.evaluate(() => window.__restores), 'restores for one Back').toBe(1);
});
