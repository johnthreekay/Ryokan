// The shared file picker on the Wanted page. Its toolbar menus (Select,
// Deselect, View) are opened by `base.js`; Wanted's own menu-closing
// script runs after it on the same click and must not shut the picker's
// menus. Each script is right alone; the fault would be in their order.

import { test, expect, exec, assertHtmxLoaded, withMessage } from './harness.js';

// The picker with its toolbar shown, no preview made: the menus are markup
// and two click handlers.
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
