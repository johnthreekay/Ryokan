// A boosted navigation's scripts run in the order they are written.

import { test, expect } from './harness.js';

// htmx recreates an answer's scripts and the browser runs each as soon as
// it arrives, so a slow helper would let the series page's script run
// first and fail on a missing name.
test('a_boosted_page_runs_its_scripts_in_order', async ({ app, page }) => {
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  const id = await app.seed('episode_series', { anilist_id: 7320, title: 'Script Order', episodes: 3 });
  await page.route('**/static/js/series_helpers.js*', async (route) => {
    await new Promise((done) => setTimeout(done, 500));
    await route.continue();
  });
  let polls = 0;
  await page.route(`**/api/series/${id}/download-progress*`, async (route) => {
    polls += 1;
    await route.fulfill({ json: [] });
  });

  await page.goto('/');
  await page.locator(`#library-grid a.series-card[href="/series/${id}"]`).click();
  await expect(page.locator('.episode-table')).toBeVisible();

  await expect.poll(() => polls, { timeout: 5000 }).toBeGreaterThan(0);
  expect(errors).toEqual([]);
});
