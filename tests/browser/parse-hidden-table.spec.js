// The episode table hidden while a full load parses the page.
//
// base.html's opening script puts `ep-parsing` on <html> during a full
// load, and pages/series.css hides the episode table under it so a long
// table isn't painted half-parsed. `<html>` outlives a boosted navigation,
// so every full load must take the class off (the table's script, or
// DOMContentLoaded) and a boosted navigation must never set it.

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
