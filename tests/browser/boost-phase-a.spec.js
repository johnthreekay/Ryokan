// Boosted navigation and page stylesheets.
//
// A boosted navigation swaps `<body>` and leaves `<head>` alone. The
// first attempt at hx-boost died of exactly that: the new page arrived
// without its stylesheet and rendered unstyled. The fix that stuck is
// in `templates/base.html`: every `pages/*.css` sheet is linked on
// every page, so no head merge is needed (the htmx 2 head-support
// extension that once did it is gone).
//
// These tests pin what that buys. After a boosted navigation the
// destination page's own stylesheet is in force, the shared sheets are
// not linked twice, and the navigation really was boosted. Each
// stylesheet check reads a rule that only that page's sheet defines,
// so it fails if the sheet goes back to being linked per page.
//
// The first two tests were `boost_swaps_head_when_navigating_library_to_settings`
// and `boost_reapplies_origin_css_when_navigating_back` in the Rust
// suite. They were renamed when their checks were rewritten: the
// Settings one used to read a rule that had moved into a shared sheet.

import { test, expect, exec, assertHtmxLoaded, clickSidebarLink } from './harness.js';

// Set a phone-width viewport. At and below 900px the app sidebar is a
// drawer (per `topbar.css`), so these tests navigate the way a phone
// user does: `clickSidebarLink` opens the drawer through the top bar's
// menu button, then clicks the link. 480x800 is safely under the
// breakpoint and matches a typical phone.
async function setMobileViewport(page) {
  await page.setViewportSize({ width: 480, height: 800 });
}

// Set a desktop-width viewport, where the sidebar is docked and its
// links are clickable without opening anything.
async function setDesktopViewport(page) {
  await page.setViewportSize({ width: 1280, height: 900 });
}

// Library -> Settings through the boosted sidebar drawer.
//
// Marker: `pages/settings.css` is the only sheet that keeps Settings'
// page toolbar pinned on a phone (`.page-toolbar.settings-toolbar`,
// `position: sticky`). Without that sheet topbar.css leaves it
// `static` at this width.
test('settings_page_css_is_in_force_after_boosted_nav_from_library', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/');
  // The Rust original computed this and threw the result away
  // (`let _ =`). Enforced here.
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

// The other direction: Settings -> Library.
//
// Marker: `pages/index.css` is the only sheet with a rule for
// `.bulk-select-toggle-icon`, the icon inside the library toolbar's
// Select button, and it stops that icon shrinking. Without the sheet a
// flex item computes to `flex-shrink: 1`.
test('library_page_css_is_in_force_after_boosted_nav_from_settings', async ({ page }) => {
  await setMobileViewport(page);
  // Start on Settings, then nav to Library via the boosted sidebar.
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

// **desktop-nav-is-boosted-under-body-wide-opt-in**: under body-wide
// `hx-boost="true"` (Phase D), the docked sidebar's links are boost
// intercepted. Plant a window-scoped marker pre-click; if boost fires,
// the marker survives the swap (boost preserves window scope). A real
// document load would wipe it.
//
// Pre-Phase-D this test was named
// `desktop_nav_does_full_document_navigation_not_boosted_swap` and
// asserted the inverse (marker wiped, proving Phase A's narrow opt-in
// didn't widen onto the desktop nav). Phase D renamed it to match the
// new invariant.
test('desktop_nav_is_boosted_under_body_wide_opt_in', async ({ page }) => {
  await setDesktopViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);

  // Plant a window-scoped marker. A boosted swap preserves the
  // `window` object across navigation; a real document load creates a
  // fresh window and the marker is gone.
  await exec(page, "window.__ryokan_boost_phase_a_marker = 'planted';");

  await clickSidebarLink(page, '/settings', '/settings');

  // Read marker + boost state in one round trip; the failure message
  // below carries the full diagnostic so an unexpected outcome
  // surfaces with body[hx-boost] and typeof htmx for debugging without
  // spamming green runs with console output.
  const marker = await exec(
    page,
    "return {marker: typeof window.__ryokan_boost_phase_a_marker, hxBoost: document.body.getAttribute('hx-boost'), htmxLoaded: typeof window.htmx};",
  );
  const asStr = (v) => (typeof v === 'string' ? v : '(missing)');
  const markerField = asStr(marker?.marker);
  const hxBoost = asStr(marker?.hxBoost);
  const htmxLoaded = asStr(marker?.htmxLoaded);
  // Phase D update: under body-wide hx-boost, this test inverts. The
  // desktop nav IS now boosted, so the marker should SURVIVE the click.
  // Pre-Phase-D this test asserted the marker was wiped (proving
  // narrow-opt-in didn't widen). Now it asserts body-wide boost
  // successfully intercepts.
  expect(
    markerField,
    'under body-wide hx-boost (Phase D), a sidebar link ' +
      'should be boost-intercepted and the window-scoped marker ' +
      `should survive the swap. Got marker=${JSON.stringify(markerField)} ` +
      `body[hx-boost]=${JSON.stringify(hxBoost)} typeof htmx=${JSON.stringify(htmxLoaded)}: ` +
      'body-wide boost may not be wired correctly',
  ).toBe('string');
});

// **shared-css-deduped**: a boosted swap leaves the shared `<link>`
// tags (base.css, topbar.css, forms.css, etc.) alone. Each should
// appear exactly once afterwards.
test('boosted_swap_does_not_duplicate_shared_css_links', async ({ page }) => {
  await setMobileViewport(page);
  await page.goto('/');
  await assertHtmxLoaded(page);
  await clickSidebarLink(page, '/settings', '/settings');

  // Count the `forms.css` links in the document. Both `index.html`
  // and `settings.html` extend `base.html`, which links it once in
  // `<head>`. A second copy means the swap brought a stylesheet link
  // along (one moved into a page body, or a head merge switched back
  // on and re-adding what was already there).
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
