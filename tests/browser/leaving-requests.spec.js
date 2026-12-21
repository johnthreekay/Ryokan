// A request cut off because its page is being left must not be reported
// as failed, while a real failure still is.
//
// A reload, plain link, `location.assign` or `HX-Redirect` ends every open
// request (Firefox when the navigation starts, Chromium as the next page
// arrives), rejecting the `fetch` like a dead connection, so htmx raises
// `htmx:error`. A navigation can also start and not happen (a 204, as a
// download answers), and Firefox drops the requests anyway: those, and
// later failures, are reported.

import http from 'node:http';
import { test, expect } from './harness.js';

// A gate a routed request waits at until the test opens it.
function gate() {
  let open;
  const opened = new Promise((resolve) => (open = resolve));
  return { opened, open };
}

const toasts = (page) => page.locator('#ryokan-toast-stack');

// The top bar's search, typed and not answered until the gate opens;
// then it fails, as a dropped connection does.
async function searchHeldThenDropped(page) {
  const held = gate();
  let sent = 0;
  await page.route(
    (url) => url.pathname === '/shell/search',
    async (route) => {
      sent += 1;
      await held.opened;
      return route.abort('connectionreset').catch(() => {});
    },
  );
  return { open: held.open, sent: () => sent };
}

async function typeInSearch(page, search, text) {
  const before = search.sent();
  await page.locator('#topbar-search-input').pressSequentially(text);
  await expect.poll(() => search.sent()).toBeGreaterThan(before);
}

// None of the toasts the next page restores is a failure.
async function expectNoFailureOn(page, landmark) {
  await expect(page.locator(landmark)).toBeVisible();
  await page.waitForTimeout(500);
  await expect(toasts(page)).not.toContainText('Request failed');
}

test('a_reload_during_a_slow_boosted_navigation_leaves_no_error_toast', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 9601, title: 'Alpha Show' });
  await page.goto('/');
  let hold = true;
  let sent = false;
  await page.route(
    (url) => url.pathname === '/wanted',
    (route) => {
      // Never answered while held: a page that is slow to come.
      if (hold && route.request().headers()['hx-request'] === 'true') {
        sent = true;
        return;
      }
      return route.continue();
    },
  );
  await page.locator('#app-sidebar a[href="/wanted"]').first().click();
  await expect.poll(() => sent).toBe(true);
  hold = false;
  await page.reload();
  await expectNoFailureOn(page, '#library-grid');
});

test('a_reload_with_the_search_request_out_leaves_no_error_toast', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 9602, title: 'Beta Show' });
  await page.goto('/');
  const search = await searchHeldThenDropped(page);
  await typeInSearch(page, search, 'bet');
  await page.reload();
  await expectNoFailureOn(page, '#library-grid');
  search.open();
});

// The reload's page is slower than the cut request's error: the old page
// is still up and must stay quiet.
test('a_reload_to_a_slow_page_leaves_no_error_toast', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 9606, title: 'Zeta Show' });
  await page.goto('/');
  const search = await searchHeldThenDropped(page);
  await typeInSearch(page, search, 'zet');
  let slow = true;
  await page.route(
    (url) => url.pathname === '/',
    async (route) => {
      if (slow && route.request().isNavigationRequest()) {
        slow = false;
        await new Promise((resolve) => setTimeout(resolve, 2500));
      }
      return route.continue().catch(() => {});
    },
  );
  await page.reload();
  await expectNoFailureOn(page, '#library-grid');
  search.open();
});

// Headers arrived, body not: the body read is cut too (Firefox throws an
// `AbortError` no caller asked for). A stand-in server, since a routed
// answer comes whole.
test('a_reload_while_an_answer_is_still_arriving_leaves_no_error_toast', async ({ app, page }) => {
  const server = http.createServer((_request, response) => {
    response.writeHead(200, { 'Content-Type': 'text/plain', 'Access-Control-Allow-Origin': '*' });
    response.write('the first half');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    await app.seed('series', { anilist_id: 9609, title: 'Iota Show' });
    await page.goto('/');
    await page.evaluate((url) => {
      window.__answer = 'asked';
      fetch(url)
        .then((r) => {
          window.__answer = 'arriving';
          return r.text();
        })
        .catch((err) => window.ryokanToast({ kind: 'error', title: 'Read failed', body: String(err) }));
    }, `http://127.0.0.1:${server.address().port}/slow`);
    await expect.poll(() => page.evaluate(() => window.__answer)).toBe('arriving');
    await page.reload();
    await expect(page.locator('#library-grid')).toBeVisible();
    await page.waitForTimeout(500);
    await expect(toasts(page)).not.toContainText('Read failed');
  } finally {
    server.closeAllConnections();
    server.close();
  }
});

test('leaving_by_a_full_navigation_with_a_request_out_leaves_no_error_toast', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 9603, title: 'Gamma Show' });
  await page.goto('/');
  const search = await searchHeldThenDropped(page);
  await typeInSearch(page, search, 'gam');
  await page.evaluate(() => window.location.assign('/wanted'));
  await expectNoFailureOn(page, '#wanted-list');
  search.open();
});

// The app's own case: a bulk delete's toast offers "View recycle bin" (a
// full navigation) while the library grid redraw is still out.
test('view_recycle_bin_pressed_while_the_grid_is_redrawn_leaves_no_error_toast', async ({ app, page }) => {
  const id = await app.seed('series', { anilist_id: 9604, title: 'Delta Show' });
  await app.seed('series', { anilist_id: 9605, title: 'Epsilon Show' });
  await app.seed('config_default');
  await app.sql("UPDATE config SET recycle_bin_path = '/recycle'");
  await page.goto('/');
  await expect(page.locator('#bulk-delete-modal')).toHaveAttribute('data-recycle-enabled', 'true');
  await page.route('**/api/library/bulk/delete', (route) => route.fulfill({ json: { succeeded: [id], failed: [] } }));
  // The redraw never answers.
  let redraws = true;
  await page.route(
    (url) => url.pathname === '/',
    (route) => {
      const headers = route.request().headers();
      if (redraws && headers['hx-request'] === 'true' && headers['hx-boosted'] !== 'true') return;
      return route.continue();
    },
  );
  await page.locator('#bulk-select-toggle').click();
  await page.locator(`#series-${id}`).click();
  await page.locator('#bulk-action-delete-btn').click();
  await page.locator('#bulk-delete-remove').uncheck();
  await page.locator('#bulk-delete-files').check();
  await page.locator('#bulk-delete-confirm-btn').click();
  await page.locator('#ryokan-toast-stack button', { hasText: 'View recycle bin' }).click();
  await page.waitForURL('**/library/recycle');
  // The fixture app does not mount the recycle page, so the stored
  // toasts are read on the next page that has the shell.
  redraws = false;
  await page.goto('/wanted');
  await expectNoFailureOn(page, '#wanted-list');
});

// A navigation that started and didn't happen (a 204). Firefox has ended
// the open request, Chromium drops it a moment later; either way the page
// reports it once it knows it stayed.
test('a_request_lost_to_a_navigation_that_did_not_happen_is_reported', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 9607, title: 'Eta Show' });
  await page.clock.install();
  await page.goto('/');
  await page.route((url) => url.pathname === '/nothing', (route) => route.fulfill({ status: 204 }));
  const search = await searchHeldThenDropped(page);
  await typeInSearch(page, search, 'eta');

  await page.evaluate(() => window.location.assign('/nothing'));
  await page.waitForTimeout(200);
  search.open();
  await page.waitForTimeout(500);
  // Not yet: for all the page knows it is on its way out.
  await expect(toasts(page)).not.toContainText('Request failed');

  await page.clock.fastForward(31_000);
  await expect(toasts(page)).toContainText('Request failed');
  await expect(page.locator('#library-grid')).toBeVisible();
});

// A failure well after such a navigation is reported at once: the page
// stops treating itself as leaving.
test('a_request_that_fails_after_a_navigation_that_did_not_happen_is_reported_at_once', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 9608, title: 'Theta Show' });
  await page.goto('/');
  await page.route((url) => url.pathname === '/nothing', (route) => route.fulfill({ status: 204 }));
  await page.evaluate(() => window.location.assign('/nothing'));
  // Past the moment in which a failure is taken for the navigation's.
  await page.waitForTimeout(1500);

  const search = await searchHeldThenDropped(page);
  await typeInSearch(page, search, 'the');
  search.open();
  await expect(toasts(page)).toContainText('Request failed', { timeout: 3000 });
});

// A page script's own request (a task's Run now), both ways.
test('a_task_run_cut_off_by_a_reload_is_not_a_failure_and_a_dropped_one_is', async ({ page }) => {
  const held = gate();
  let sent = 0;
  await page.route('**/api/tasks/cleanup', async (route) => {
    sent += 1;
    await held.opened;
    return route.abort('connectionreset').catch(() => {});
  });
  // The fixture app runs no task, so its table has no row to press.
  const runNow = () =>
    page.evaluate(() => {
      const btn = document.createElement('button');
      btn.id = 'run-cleanup';
      btn.textContent = 'Run now';
      btn.onclick = () => forceRunTask(btn, 'cleanup');
      document.querySelector('main').append(btn);
      btn.click();
    });
  await page.goto('/system?tab=tasks');
  await runNow();
  await expect.poll(() => sent).toBe(1);
  await page.reload();
  await expect(page.locator('#run-cleanup')).toHaveCount(0);
  await page.waitForTimeout(500);
  await expect(toasts(page)).not.toContainText('Task error');

  await runNow();
  await expect(page.locator('#run-cleanup')).toHaveText('Running...');
  held.open();
  await expect(toasts(page)).toContainText('Task error');
  await expect(page.locator('#run-cleanup')).toHaveText('Run now');
});
