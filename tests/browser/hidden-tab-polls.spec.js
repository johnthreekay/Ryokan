// A hidden tab does not poll. The Queue page's poll asks every
// download client on each tick, and System's Logs in Live mode polls
// every three seconds; a tab left open in the background used to keep
// both going all day. Each poller stops while `document.hidden` and,
// when the tab is shown again, polls once at once and resumes.
//
// The page is made hidden by overriding `document.hidden` and
// `document.visibilityState` and dispatching `visibilitychange`, the
// same event a browser sends when a tab goes to the background.

import {
  test,
  expect,
  assertHtmxLoaded,
  clickSidebarLink,
  waitForJsTruthy,
  withMessage,
} from './harness.js';

async function setHidden(page, hidden) {
  await page.evaluate((h) => {
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => h });
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => (h ? 'hidden' : 'visible'),
    });
    document.dispatchEvent(new Event('visibilitychange'));
  }, hidden);
}

// Counts the requests whose path is `pathname`.
function countRequests(page, pathname) {
  const counter = { n: 0 };
  page.on('request', (req) => {
    if (new URL(req.url()).pathname === pathname) counter.n += 1;
  });
  return counter;
}

test.describe('queue', () => {
  test.use({ appOptions: { queueClient: true } });

  test('hidden_queue_tab_stops_polling_and_refreshes_when_shown', async ({ page }) => {
    await page.goto('/downloads');
    await assertHtmxLoaded(page);
    await withMessage(
      waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 5000),
      'the queue poller should be live on /downloads',
    );
    const polls = countRequests(page, '/downloads/queue');

    await setHidden(page, true);
    const before = polls.n;
    // Longer than one five-second tick.
    await page.waitForTimeout(6500);
    expect(polls.n, 'a hidden Queue tab must not poll').toBe(before);

    const shown = page.waitForRequest((r) => new URL(r.url()).pathname === '/downloads/queue', {
      timeout: 1500,
    });
    await setHidden(page, false);
    await withMessage(shown, 'showing the tab must refresh the queue at once');
    await withMessage(
      waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 2000),
      'the poll must resume once the tab is shown',
    );
  });

  // Each boosted visit runs downloads.js again. A listener left from an
  // earlier visit would refresh a second time on the same event (the
  // second call is queued behind the first, so it shows as a second
  // request).
  test('visibility_listener_does_not_pile_up_across_boosted_visits', async ({ page }) => {
    await page.setViewportSize({ width: 480, height: 800 });
    await page.goto('/downloads');
    await assertHtmxLoaded(page);
    await withMessage(clickSidebarLink(page, '/', '/'), 'nav to library');
    await withMessage(clickSidebarLink(page, '/downloads', '/downloads'), 'nav back to downloads');
    await withMessage(
      waitForJsTruthy(page, 'window.__downloadsQueuePoller != null', 5000),
      'the queue poller should be live after the boosted visit',
    );
    const polls = countRequests(page, '/downloads/queue');

    await setHidden(page, true);
    const before = polls.n;
    await setHidden(page, false);
    await page.waitForTimeout(1500);
    expect(polls.n - before, 'one refresh when the tab is shown, not one per visit').toBe(1);
  });
});

test('hidden_logs_tab_stops_live_poll_and_polls_when_shown', async ({ page }) => {
  await page.goto('/system?tab=logs');
  await assertHtmxLoaded(page);
  await withMessage(
    waitForJsTruthy(page, 'window.__ryokanLogsPollTimer != null', 5000),
    'Live should be polling on the Logs tab',
  );
  const polls = countRequests(page, '/system/logs/rows');

  await setHidden(page, true);
  const before = polls.n;
  // Longer than one three-second tick.
  await page.waitForTimeout(4000);
  expect(polls.n, 'a hidden Logs tab must not poll').toBe(before);

  const shown = page.waitForRequest((r) => new URL(r.url()).pathname === '/system/logs/rows', {
    timeout: 1500,
  });
  await setHidden(page, false);
  await withMessage(shown, 'showing the tab must poll the logs at once');
  await withMessage(
    waitForJsTruthy(page, 'window.__ryokanLogsPollTimer != null', 2000),
    'Live must resume once the tab is shown',
  );
});
