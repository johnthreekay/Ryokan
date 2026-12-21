// Boosted navigation and page stylesheets. Boost swaps `<body>` and leaves
// `<head>` alone, so `templates/base.html` links every `pages/*.css` on
// every page. Each stylesheet check reads a rule only that page's sheet
// defines, so it fails if a sheet goes back to being linked per page.

import { test, expect, exec, assertHtmxLoaded, clickSidebarLink } from './harness.js';

// Under the 900px drawer breakpoint: `clickSidebarLink` opens the drawer.
async function setMobileViewport(page) {
  await page.setViewportSize({ width: 480, height: 800 });
}

// The sidebar is docked at this width.
async function setDesktopViewport(page) {
  await page.setViewportSize({ width: 1280, height: 900 });
}

// Marker: only `pages/settings.css` makes `.settings-toolbar` sticky on a
// phone; without it the toolbar is `static`.
test('settings_page_css_is_in_force_after_boosted_nav_from_library', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  await clickSidebarLink(page, '/settings', '/settings');
  const toolbar = page.locator('.settings-toolbar').first();
  await toolbar.waitFor({ state: 'attached', timeout: 5000 });

  const position = await toolbar.evaluate((el) =>
    getComputedStyle(el).getPropertyValue('position'),
  );
  expect(
    position,
    'pages/settings.css `.page-toolbar.settings-toolbar { position: sticky }` must apply ' +
      `after a boosted nav into Settings; got computed position=${position} (is the sheet ` +
      'still linked from base.html on every page?)',
  ).toBe('sticky');
});

// Marker: only `pages/index.css` gives `.bulk-select-toggle-icon`
// `flex-shrink: 0`; without it the flex item computes to 1.
test('library_page_css_is_in_force_after_boosted_nav_from_settings', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/settings');
  await assertHtmxLoaded(page);
  await clickSidebarLink(page, '/', '/');

  // The toolbar renders on every library page, with or without series.
  const icon = page.locator('.bulk-select-toggle-icon').first();
  await icon.waitFor({ state: 'attached', timeout: 5000 });
  const shrink = await icon.evaluate((el) => getComputedStyle(el).getPropertyValue('flex-shrink'));
  expect(
    shrink,
    'pages/index.css `.bulk-select-toggle-icon { flex-shrink: 0 }` must apply after a boosted ' +
      `nav into the Library; got computed flex-shrink=${shrink} (is the sheet still linked ` +
      'from base.html on every page?)',
  ).toBe('0');
});

// The docked sidebar's links are boosted: a window marker survives the
// click, where a real document load would wipe it.
test('desktop_nav_is_boosted_under_body_wide_opt_in', async ({ page }) => {
  await setDesktopViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  await exec(page, "window.__ryokan_boost_phase_a_marker = 'planted';");

  await clickSidebarLink(page, '/settings', '/settings');

  // The boost state is read only for the failure message.
  const marker = await exec(
    page,
    "return {marker: typeof window.__ryokan_boost_phase_a_marker, hxBoost: document.body.getAttribute('hx-boost'), htmxLoaded: typeof window.htmx};",
  );
  const asStr = (v) => (typeof v === 'string' ? v : '(missing)');
  const markerField = asStr(marker?.marker);
  const hxBoost = asStr(marker?.hxBoost);
  const htmxLoaded = asStr(marker?.htmxLoaded);
  expect(
    markerField,
    'under body-wide hx-boost (Phase D), a sidebar link ' +
      'should be boost-intercepted and the window-scoped marker ' +
      `should survive the swap. Got marker=${JSON.stringify(markerField)} ` +
      `body[hx-boost]=${JSON.stringify(hxBoost)} typeof htmx=${JSON.stringify(htmxLoaded)}: ` +
      'body-wide boost may not be wired correctly',
  ).toBe('string');
});

// A boosted swap leaves the shared `<link>` tags linked exactly once.
test('boosted_swap_does_not_duplicate_shared_css_links', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);
  await clickSidebarLink(page, '/settings', '/settings');

  // `base.html` links forms.css once in `<head>`. A second copy means
  // the swap brought a link along (one in a page body, or a head merge).
  const count = await exec(
    page,
    'return document.querySelectorAll(\'link[href*="forms.css"]\').length;',
  );
  const n = Number.isInteger(count) ? count : -1;
  expect(
    n,
    'shared forms.css link should appear exactly once after a boosted swap; ' +
      `got ${n} (a duplicate would flash unstyled content on every navigation)`,
  ).toBe(1);
});
