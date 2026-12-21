// The dialog component: `ui::modal` (templates/ui.html) and its one
// controller (`ryokanModal` in base.js), which gives every macro-built
// dialog its open, close and focus behavior. The library's "Set monitor
// mode" dialog is just a convenient real instance.

import { test, expect, assertHtmxLoaded, exec, withMessage } from './harness.js';

test('a_dialog_closes_by_its_x_its_cancel_escape_and_the_backdrop', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 154587, title: 'Frieren' });

  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');

  const dialog = page.locator('#bulk-monitor-modal');
  const opener = page.locator('#bulk-action-monitor-btn');
  const selecting = page.locator('#bulk-select-toggle');

  // Select a series, which is what enables the button that opens it.
  await selecting.click();
  await page.locator('a.series-card').first().click();
  await expect(opener).toBeEnabled();

  // Written only by the macro: the controller's marker, and the dialog
  // role labeled by its heading.
  await expect(dialog).toHaveAttribute('data-modal', '');
  await expect(dialog.locator('.modal')).toHaveAttribute('role', 'dialog');
  await expect(dialog.locator('.modal')).toHaveAttribute(
    'aria-labelledby',
    'bulk-monitor-modal-title',
  );
  await expect(dialog.locator('#bulk-monitor-modal-title')).toHaveText('Set monitor mode');

  // The X in the header. Focus moves into the dialog while it is open
  // and goes back to the button that opened it.
  await opener.click();
  await expect(dialog).toBeVisible();
  expect(
    await exec(page, "return document.getElementById('bulk-monitor-modal').contains(document.activeElement);"),
    'focus is inside the open dialog',
  ).toBe(true);
  await dialog.locator('.modal-header [data-modal-close]').click();
  await expect(dialog).toBeHidden();
  expect(await exec(page, 'return document.activeElement.id;'), 'focus back on the opener').toBe(
    'bulk-action-monitor-btn',
  );

  // Escape closes the dialog and nothing else: the page's own Escape
  // (leave select mode) must not fire on the same key.
  await opener.click();
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(selecting, 'still selecting after Escape closed the dialog').toHaveClass(/active/);

  // A click on the backdrop, outside the box.
  await opener.click();
  await expect(dialog).toBeVisible();
  await dialog.click({ position: { x: 5, y: 5 } });
  await expect(dialog).toBeHidden();

  // A click inside the box is not a click outside it.
  await opener.click();
  await expect(dialog).toBeVisible();
  await dialog.locator('.modal-body .form-hint').click();
  await expect(dialog).toBeVisible();

  // Any other button marked `data-modal-close`, here Cancel.
  await dialog.locator('.modal-footer [data-modal-close]').click();
  await expect(dialog).toBeHidden();
});

// Enter presses the focused button. Focus starts on No so Enter can't
// confirm by surprise; a document-level Enter handler would still answer
// Yes.
test('enter_in_a_confirm_presses_the_button_that_has_the_focus', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');

  const ask =
    "window.__answer = 'pending';" +
    "window.ryokanConfirm({title: 'Delete it', body: 'Sure?', danger: true})" +
    '.then(function (r) { window.__answer = r.ok; });';
  const dialog = page.locator('#ryokan-confirm-modal');
  const no = page.locator('#ryokan-confirm-no');

  await exec(page, ask);
  await expect(no).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(dialog).toBeHidden();
  expect(await exec(page, 'return window.__answer;'), 'Enter on No answers No').toBe(false);

  await exec(page, ask);
  await expect(no).toBeFocused();
  await page.locator('#ryokan-confirm-yes').focus();
  await page.keyboard.press('Enter');
  await expect(dialog).toBeHidden();
  expect(await exec(page, 'return window.__answer;'), 'Enter on Yes answers Yes').toBe(true);
});

// "/" focuses the top bar's search, but not under a dialog, where the
// box is behind the backdrop.
test('the_slash_shortcut_stands_down_while_a_dialog_is_open', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  const search = page.locator('#topbar-search-input');
  const no = page.locator('#ryokan-confirm-no');

  await exec(page, "window.ryokanConfirm({title: 'Check', body: 'x'});");
  await expect(no).toBeFocused();
  await page.keyboard.press('/');
  await expect(no, 'the focus stays in the dialog').toBeFocused();
  await expect(search).toHaveValue('');
  await page.keyboard.press('Escape');
  await expect(page.locator('#ryokan-confirm-modal')).toBeHidden();

  // With no dialog open the shortcut does its job.
  await page.keyboard.press('/');
  await expect(search).toBeFocused();
});

// Escape closes an open toolbar menu without also firing the library's
// own Escape (leave select mode, dropping the selection).
test('escape_on_an_open_menu_keeps_the_bulk_selection', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 154587, title: 'Frieren' });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');

  const selecting = page.locator('#bulk-select-toggle');
  await selecting.click();
  await page.locator('a.series-card').first().click();
  expect(await exec(page, 'return bulkSelectedIds.size;')).toBe(1);

  const menu = page.locator('.library-toolbar [data-menu]').first();
  await menu.locator('[data-menu-trigger]').click();
  await expect(menu.locator('.dropdown-menu')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(menu.locator('.dropdown-menu')).toBeHidden();
  await expect(selecting, 'still selecting after Escape closed the menu').toHaveClass(/active/);
  expect(await exec(page, 'return bulkSelectedIds.size;'), 'the selection is kept').toBe(1);

  // With nothing else open, Escape is the page's again.
  await page.keyboard.press('Escape');
  await expect(selecting).not.toHaveClass(/active/);
  expect(await exec(page, 'return bulkSelectedIds.size;')).toBe(0);
});

// Enter belongs to the focused OK button. A document-level Enter handler
// closes the alert, returns focus to its opener, and the same key press
// then reopens it.
test('enter_dismisses_an_alert_without_pressing_what_opened_it', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await exec(
    page,
    `var b = document.createElement('button');
     b.id = 'alert-probe';
     b.type = 'button';
     b.textContent = 'probe';
     window.__alertOpens = 0;
     b.addEventListener('click', function () {
       window.__alertOpens += 1;
       window.ryokanAlert({ title: 'Probe', body: 'x' });
     });
     document.querySelector('main.content').appendChild(b);
     b.focus();`,
  );
  await page.keyboard.press('Enter');
  const alert = page.locator('#ryokan-alert-modal');
  await expect(alert).toBeVisible();
  await expect(page.locator('#ryokan-alert-ok')).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(alert).toBeHidden();
  await expect(page.locator('#alert-probe'), 'focus is back on the opener').toBeFocused();
  // Give a repeated key press the time it would need to reopen it.
  await page.waitForTimeout(200);
  await expect(alert).toBeHidden();
  expect(await exec(page, 'return window.__alertOpens;'), 'opened once').toBe(1);
});

// Tab stays inside the top dialog, never reaching links behind the
// backdrop.
test('tab_stays_inside_the_open_dialog', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await exec(page, "window.ryokanConfirm({title: 'Check', body: 'x'});");
  const dialog = page.locator('#ryokan-confirm-modal');
  await expect(page.locator('#ryokan-confirm-no')).toBeFocused();
  const inside = () =>
    exec(page, "return document.getElementById('ryokan-confirm-modal').contains(document.activeElement);");
  for (let i = 0; i < 6; i++) {
    await page.keyboard.press('Tab');
    expect(await inside(), `after Tab ${i + 1}`).toBe(true);
  }
  for (let i = 0; i < 6; i++) {
    await page.keyboard.press('Shift+Tab');
    expect(await inside(), `after Shift+Tab ${i + 1}`).toBe(true);
  }
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
});

