// Body-wide hx-boost (`<body hx-boost:inherited="true">`): navigation
// between the top-level pages, the logout opt-out, the session-expiry
// redirect from `require_auth`, and back / forward refetching.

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

async function setDesktopViewport(page) {
  // The sidebar is docked at this width, so no menu button is needed.
  await page.setViewportSize({ width: 1280, height: 900 });
}

// Every directed pair of the five top-level pages (20 hops, so a
// one-direction breakage shows) is a boosted swap: a window marker that a
// real document load would wipe survives each hop.
test('boost_navigates_pentagon_via_body_level_opt_in', async ({ page }) => {
  await setDesktopViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  await exec(page, "window.__phaseDMarker = 'boosted';");

  const pages = [
    ['/', 'library'],
    ['/search', 'search'],
    ['/downloads', 'downloads'],
    ['/settings', 'settings'],
    ['/system', 'system'],
  ];

  for (const [, originLabel] of pages) {
    for (const [destPath, destLabel] of pages) {
      if (originLabel === destLabel) {
        continue;
      }
      const originPath = pages.find((p) => p[1] === originLabel)[0];
      // Only when not already there: clicking the current page's link
      // starts a boosted reload whose path wait passes at once, and its
      // late response would undo the next click.
      const here = new URL(page.url()).pathname;
      if (here !== originPath) {
        await withMessage(
          clickSidebarLink(page, originPath, originPath),
          `nav to origin ${originLabel}`,
        );
      }
      await withMessage(
        clickSidebarLink(page, destPath, destPath),
        `nav ${originLabel}→${destLabel}`,
      );

      const marker = await exec(page, 'return window.__phaseDMarker || null;');
      const markerStr = typeof marker === 'string' ? marker : '';
      expect(
        markerStr,
        `transition ${originLabel}→${destLabel}: window marker ` +
          'was wiped: that hop did a real document load instead ' +
          `of boost-swapping. Got marker=${JSON.stringify(markerStr)}`,
      ).toBe('boosted');
    }
  }
});

// Logout submits `#logout-form` (`hx-boost="false"`) as a real document
// navigation: its 303 and cookie clear are not boost-friendly. A window
// marker planted before the click must be gone.
test('logout_button_opt_out_does_real_document_nav', async ({ page }) => {
  await setDesktopViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  await exec(page, "window.__logoutMarker = 'present';");

  const logoutButton = page.locator('button.nav-logout').first();
  await withMessage(
    logoutButton.waitFor({ state: 'attached', timeout: 5000 }),
    'logout button',
  );
  await logoutButton.click();

  await withMessage(waitForPath(page, '/login', 5000), 'logout redirected to /login');

  const marker = await exec(page, 'return typeof window.__logoutMarker;');
  const typeofStr = typeof marker === 'string' ? marker : '';
  expect(
    typeofStr,
    "after clicking logout, the prior window's marker should be gone " +
      `(real document nav). Got typeof=${JSON.stringify(typeofStr)}: boost may have ` +
      'intercepted the click despite the hx-boost="false" opt-out',
  ).toBe('undefined');
});

// A session deleted mid-visit: the next boosted click gets
// `HX-Redirect: /login` from `require_auth` and does a real navigation. A
// bare 303 would be followed by fetch and /login nested into the old page.
test('boosted_nav_to_protected_page_with_invalidated_session_lands_on_login', async ({
  app,
  page,
}) => {
  await setDesktopViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  // Through the model: the table holds the token's hash, so a raw
  // `WHERE token = ?` on the cookie value deletes nothing.
  await app.deleteSession();
  expect(await app.sessionValid(), 'the session is gone').toBe(false);

  const settingsLink = page.locator('#app-sidebar a[href="/settings"]').first();
  await withMessage(
    settingsLink.waitFor({ state: 'attached', timeout: 5000 }),
    'settings link',
  );
  await settingsLink.click();

  await withMessage(
    waitForPath(page, '/login', 5000),
    'invalidated-session click should land on /login',
  );

  await withMessage(
    page.locator('form[action="/login"]').first().waitFor({ state: 'attached', timeout: 5000 }),
    'login form visible at /login',
  );

  // The discriminating check: a nested swap would also land on /login
  // with the form shown, but would keep the old page's `header.topbar`,
  // which login.html (not based on base.html) never renders.
  const topbarCount = await exec(page, "return document.querySelectorAll('header.topbar').length;");
  const count = typeof topbarCount === 'number' ? topbarCount : 99;
  expect(
    count,
    'post-redirect /login must be a real document load: found ' +
      `${count} header.topbar element(s) leftover from the prior page, ` +
      "which means the auth middleware's redirect was followed " +
      'via boost (fetch + inline swap) instead of `HX-Redirect` ' +
      "triggering a real window.location. Phase C's " +
      '`htmx_aware_redirect_from_req` may have regressed.',
  ).toBe(0);
});

// Back / forward must refetch, never restore a stale snapshot (an old
// Downloads queue). htmx 4 refetches while `config.history` is true and
// no `hx-history-cache` extension is loaded; pin that config.
test('history_cache_is_disabled', async ({ page }) => {
  await setDesktopViewport(page);
  await page.goto('/');

  await withMessage(
    waitForJsTruthy(
      page,
      'window.htmx && window.htmx.config && window.htmx.config.history === true ' +
        "&& typeof window.htmx.config.historyEnableCache === 'undefined' " +
        '&& !document.querySelector(\'script[src*="hx-history-cache"]\')',
      5000,
    ),
    'htmx.config.history must stay true with no history-cache extension ' +
      'loaded (htmx 4 refetches on back / forward by default). Got: htmx ' +
      'loaded but the config was changed or a cache extension is present.',
  );
});
