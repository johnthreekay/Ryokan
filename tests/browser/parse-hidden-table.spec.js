// The episode table hidden while a full load parses the page.
//
// The opening script in templates/base.html puts `ep-parsing` on
// <html> while a full load is still parsing, and pages/series.css hides
// the episode table under it: on One Piece's 1,180 rows the browser
// painted the half-parsed table four or five times. `<html>` outlives a
// boosted navigation, so a page that kept the class would hide the next
// series page's table for good. Every full load takes it off (the
// table's own script, or DOMContentLoaded on a page without one), and a
// boosted navigation never sets it.

import { test, expect, assertHtmxLoaded, clickSidebarLink } from './harness.js';

test('no_page_keeps_the_parsing_class', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  for (const path of ['/', '/settings', '/calendar', '/wanted']) {
    await page.goto(path);
    await expect(page.locator('html'), `full load of ${path}`).not.toHaveClass(/ep-parsing/);
  }
  await assertHtmxLoaded(page);
  expect(await page.evaluate(() => typeof window.ryokanShowEpisodes)).toBe('function');

  // A boosted navigation runs the opening script again, with the
  // document complete: nothing to hide.
  await clickSidebarLink(page, '/', '/');
  await expect(page.locator('html'), 'after a boosted navigation').not.toHaveClass(/ep-parsing/);

  // While the class is there, an episode table is not drawn.
  const display = await page.evaluate(() => {
    const table = document.createElement('table');
    table.className = 'episode-table';
    document.body.append(table);
    document.documentElement.classList.add('ep-parsing');
    const hidden = getComputedStyle(table).display;
    window.ryokanShowEpisodes();
    const shown = getComputedStyle(table).display;
    table.remove();
    return { hidden, shown };
  });
  expect(display).toEqual({ hidden: 'none', shown: 'table' });
});
