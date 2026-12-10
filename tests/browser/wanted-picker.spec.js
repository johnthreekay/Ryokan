// The file picker on the Wanted page.
//
// The picker is one dialog shared by the Search page, the series page
// and Wanted, and its toolbar menus (Select, Deselect, View) are the
// app's ordinary button menus, opened by `base.js`. Wanted has menus of
// its own, with its own script to close them, and that script used to
// shut every open menu on the page: it runs after `base.js` on the
// same click, so on this page the picker's menus were opened and shut
// again at once and never showed. Tree view and "deselect the extras"
// could not be reached from the one page whose picker starts with only
// some files ticked.
//
// Only a browser shows it: each script is right by itself, and the
// fault is in the order the two handle one click.

import { test, expect, exec, assertHtmxLoaded, withMessage } from './harness.js';

// The picker open with its toolbar on show, as it is once a release's
// file list has arrived. No preview is made: the menus are markup and
// two click handlers, and that is what is under test.
async function openPickerToolbar(page) {
  await exec(
    page,
    `
        window.ryokanModal.open('grab-picker-modal');
        const bar = document.getElementById('grab-picker-toolbar');
        bar.style.display = 'flex';
        bar.querySelectorAll('[data-menu]').forEach(function (menu) {
          for (let el = menu; el && el !== bar; el = el.parentElement) el.hidden = false;
        });
        return true;
        `,
  );
}

test('the_file_pickers_menus_open_on_the_wanted_page', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/wanted');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await expect
    .poll(() => exec(page, "return typeof window.openGrabPicker === 'function';").catch(() => false), {
      timeout: 5000,
      intervals: [100],
      message: 'grab_picker.js never loaded',
    })
    .toBe(true);
  await openPickerToolbar(page);

  const menus = page.locator('#grab-picker-toolbar [data-menu]');
  const count = await menus.count();
  expect(count, 'the picker has its toolbar menus').toBeGreaterThan(0);
  for (let n = 0; n < count; n++) {
    const menu = menus.nth(n);
    const trigger = menu.locator('[data-menu-trigger]');
    const panel = menu.locator('.dropdown-menu');
    await trigger.click();
    await expect(panel, `menu ${n} opens`).toBeVisible();
    await expect(trigger).toHaveAttribute('aria-expanded', 'true');
    // And the same button puts it away again.
    await trigger.click();
    await expect(panel, `menu ${n} closes`).toBeHidden();
  }
});
