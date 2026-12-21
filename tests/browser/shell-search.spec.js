// The top bar's search: typing fetches `/shell/search` into the dropdown
// (library matches, then a row opening Add New with the text). Handler
// tests cover the fragment; this covers the trigger, the in-place swap,
// and base.js's keys.

import { test, expect, assertHtmxLoaded, exec, withMessage } from './harness.js';

test('top_bar_search_lists_library_matches_and_offers_to_add', async ({ app, page }) => {
  const frieren = await app.seed('series', { anilist_id: 154587, title: 'Frieren' });
  await app.seed('series', { anilist_id: 21, title: 'One Piece' });

  // Desktop width keeps the dropdown under the box.
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');

  const box = page.locator('#topbar-search-input');
  const results = page.locator('#topbar-search-results');
  // Nothing typed, nothing shown: the stylesheet hides the empty box.
  await expect(results).toBeHidden();

  // Real key events, so the box's own `input` trigger is what fires.
  await box.click();
  await box.pressSequentially('frier');
  await expect(results.locator('.tsr-item').first()).toBeVisible({ timeout: 5000 });

  // The matching series only, linked by library id.
  await expect(results.locator('a[href^="/series/"]')).toHaveCount(1);
  await expect(results.locator(`a[href="/series/${frieren}"]`)).toHaveCount(1);
  // The last row hands the same text to the Add New page.
  await expect(results.locator('a.tsr-add')).toHaveAttribute('href', '/library/add?q=frier');
  await expect(results.locator('a.tsr-add')).toHaveText('Search for frier');

  // Typing fetched a fragment; it did not navigate or touch the URL.
  const here = new URL(page.url());
  expect(here.pathname + here.search, 'still on the library, no query').toBe('/');

  // Arrow keys walk from the box into the rows; Escape closes the
  // dropdown and puts the cursor back in the box.
  await box.press('ArrowDown');
  expect(
    await exec(page, "return document.activeElement.getAttribute('href');"),
    'ArrowDown focuses the first row',
  ).toBe(`/series/${frieren}`);
  await page.keyboard.press('Escape');
  await expect(results.locator('.tsr-item')).toHaveCount(0);
  await expect(results).toBeHidden();
  expect(await exec(page, 'return document.activeElement.id;'), 'focus back in the box').toBe(
    'topbar-search-input',
  );
});

test('a_click_outside_closes_the_search_dropdown', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 154587, title: 'Frieren' });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');

  const box = page.locator('#topbar-search-input');
  const results = page.locator('#topbar-search-results');
  await box.click();
  await box.pressSequentially('frier');
  await expect(results.locator('.tsr-item').first()).toBeVisible({ timeout: 5000 });

  // A click inside leaves it open; one elsewhere closes it (a sidebar
  // section label, which does nothing of its own).
  await box.click();
  await expect(results.locator('.tsr-item').first()).toBeVisible();
  await page.locator('#app-sidebar .side-heading').first().click();
  await expect(results.locator('.tsr-item')).toHaveCount(0);
});
