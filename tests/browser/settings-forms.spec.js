// Settings around a save. A section that is one form is saved by the
// toolbar's Save; `static/js/settings.js` ("A
// section that is one form") marks unsaved changes, asks before leaving,
// dims settings another switches off, and toasts the save. Release Groups
// rows are edited in a dialog. All of it is page script, so only a browser
// can check it.

import {
  test,
  expect,
  exec,
  assertHtmxHandledInPlace,
  assertHtmxLoaded,
  assertModalText,
  waitForConfirmModal,
  waitForJsTruthy,
  waitUntilSubstring,
} from './harness.js';

async function getConfig(app) {
  const rows = await app.sql('SELECT * FROM config WHERE id = 1');
  expect(rows.length, 'config row').toBe(1);
  return rows[0];
}

async function setField(page, formId, name, value) {
  await exec(
    page,
    `
        const form = document.getElementById(arguments[0]);
        if (!form) throw new Error('no form #' + arguments[0]);
        const el = form.elements[arguments[1]];
        if (!el) throw new Error('no field ' + arguments[1]);
        el.value = arguments[2];
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
        `,
    formId,
    name,
    value,
  );
}

// The Save's two states. Unsaved: filled in the accent color, with
// "Unsaved changes" in a boxless status element for screen readers. Clean:
// the flat button. Each predicate needs all of it, so a wait rides out the
// color transition.
const saveState = `(() => {
  const save = document.getElementById('settings-save');
  const mark = document.getElementById('settings-unsaved');
  if (!save || !mark) return 'missing';
  if (mark.getBoundingClientRect().width > 1) return 'the words are drawn';
  const probe = document.createElement('i');
  probe.style.color = 'var(--accent)';
  document.body.append(probe);
  const accent = getComputedStyle(probe).color;
  probe.remove();
  const fill = getComputedStyle(save).backgroundColor;
  const filled = save.classList.contains('btn-flat') && save.classList.contains('btn-flat-primary');
  const flat = save.classList.contains('btn-flat') && !save.classList.contains('btn-flat-primary');
  if (filled && mark.textContent === 'Unsaved changes' && fill === accent) return 'unsaved';
  // Flat is anything but the accent (a hover fill may remain after a
  // press).
  if (flat && mark.textContent === '' && fill !== accent) return 'clean';
  return 'between';
})()`;
const unsavedShown = `(${saveState} === 'unsaved')`;
const cleanShown = `(${saveState} === 'clean')`;

async function pressSave(page) {
  await page.locator('.settings-toolbar button[type="submit"]').click();
}

test('settings_opens_on_general', async ({ page }) => {
  await page.goto('/settings');
  await expect(page.locator('.settings-toolbar h2')).toHaveText('General');
  await expect(page.locator('#settings-general-form')).toBeAttached();
  // The sidebar lists it first.
  const first = page.locator('#app-sidebar a[href^="/settings?tab="]').first();
  await expect(first).toHaveAttribute('href', '/settings?tab=general');
});

test('unsaved_mark_follows_the_form_and_a_save_says_so_in_a_toast', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=library');
  await assertHtmxLoaded(page);

  expect(await page.evaluate(cleanShown), 'nothing is unsaved on arrival').toBe(true);

  const before = (await getConfig(app)).import_stall_hours;
  await setField(page, 'settings-library-form', 'import_stall_hours', String(before + 7));
  await waitForJsTruthy(page, unsavedShown);

  // Typed back to what is saved, there is nothing to save.
  await setField(page, 'settings-library-form', 'import_stall_hours', String(before));
  await waitForJsTruthy(page, cleanShown);

  // Saved from the bottom, where the form's banner is out of sight.
  await setField(page, 'settings-library-form', 'import_stall_hours', String(before + 7));
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await pressSave(page);
  await waitUntilSubstring(page, '#ryokan-toast-stack', 'Settings saved', 5000);
  await waitForJsTruthy(page, cleanShown);

  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=library`);
  expect((await getConfig(app)).import_stall_hours).toBe(before + 7);
});

// An error toast made from a refused save's banner goes when the next
// save's answer removes the banner, instead of staying beside "Settings
// saved". Leaving the page fixes nothing, so then it stays.
test('a_refused_saves_error_goes_with_its_banner', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=library');
  await assertHtmxLoaded(page);
  const errors = page.locator('#ryokan-toast-stack .ryokan-toast-error');
  const before = (await getConfig(app)).series_folder_format;

  await setField(page, 'settings-library-form', 'series_folder_format', 'Show/Name');
  await pressSave(page);
  await expect(page.locator('#settings-library-region .alert-error')).toBeVisible();
  await expect(errors).toHaveCount(1);

  await setField(page, 'settings-library-form', 'series_folder_format', before);
  await pressSave(page);
  await waitUntilSubstring(page, '#ryokan-toast-stack', 'Settings saved', 5000);
  await expect(errors).toHaveCount(0);

  await setField(page, 'settings-library-form', 'series_folder_format', 'Show/Name');
  await pressSave(page);
  await expect(errors).toHaveCount(1);
  await page.locator('#app-sidebar a[href="/settings?tab=quality"]').first().click();
  await waitForConfirmModal(page);
  await page.locator('#ryokan-confirm-yes').click();
  await expect(page.locator('.settings-toolbar h2')).toHaveText('Quality');
  await expect(errors).toHaveCount(1);
  expect((await getConfig(app)).series_folder_format).toBe(before);
});

test('leaving_with_unsaved_changes_asks_first', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=library');
  await assertHtmxLoaded(page);

  const before = (await getConfig(app)).import_stall_hours;
  await setField(page, 'settings-library-form', 'import_stall_hours', String(before + 3));
  await waitForJsTruthy(page, unsavedShown);

  const toQuality = page.locator('#app-sidebar a[href="/settings?tab=quality"]').first();
  await toQuality.click();
  await waitForConfirmModal(page);
  await assertModalText(page, 'title', 'Leave without saving?');
  await assertModalText(page, 'yes', 'Leave');
  await assertModalText(page, 'no', 'Stay');

  // Stay: the page, and what was typed, are still there.
  await page.locator('#ryokan-confirm-no').click();
  expect(page.url()).toBe(`${app.baseURL}/settings?tab=library`);
  expect(await page.evaluate(unsavedShown), 'still unsaved after Stay').toBe(true);

  // Leave: the link goes through, and nothing was saved.
  await toQuality.click();
  await waitForConfirmModal(page);
  await page.locator('#ryokan-confirm-yes').click();
  await expect(page.locator('.settings-toolbar h2')).toHaveText('Quality');
  expect(await page.evaluate(cleanShown), 'the next section starts clean').toBe(true);
  expect((await getConfig(app)).import_stall_hours).toBe(before);
});

// Back, Forward and a top-bar search leave the page too. A boosted page
// unloads nothing, so the browser's own prompt never fires for them.
test('back_and_a_top_bar_search_ask_first_too', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=quality');
  await assertHtmxLoaded(page);
  await page.locator('#app-sidebar a[href="/settings?tab=library"]').first().click();
  await expect(page.locator('.settings-toolbar h2')).toHaveText('Media Library');
  const library = `${app.baseURL}/settings?tab=library`;

  const before = (await getConfig(app)).import_stall_hours;
  await setField(page, 'settings-library-form', 'import_stall_hours', String(before + 3));
  await waitForJsTruthy(page, unsavedShown);

  // Back, then Stay: the page, its address and what was typed.
  await page.evaluate(() => history.back());
  await waitForConfirmModal(page);
  await assertModalText(page, 'title', 'Leave without saving?');
  await page.locator('#ryokan-confirm-no').click();
  await expect(page.locator('.settings-toolbar h2')).toHaveText('Media Library');
  expect(page.url()).toBe(library);
  expect(await page.evaluate(unsavedShown), 'still unsaved after Stay').toBe(true);

  // A search from the top bar, then Stay.
  const search = page.locator('.topbar-search input[type="search"]');
  await search.fill('anything');
  await search.press('Enter');
  await waitForConfirmModal(page);
  await page.locator('#ryokan-confirm-no').click();
  expect(page.url()).toBe(library);
  expect(await page.evaluate(unsavedShown), 'still unsaved after Stay').toBe(true);

  // Back, then Leave: the section before, and nothing saved.
  await page.evaluate(() => history.back());
  await waitForConfirmModal(page);
  await page.locator('#ryokan-confirm-yes').click();
  await expect(page.locator('.settings-toolbar h2')).toHaveText('Quality');
  expect(page.url()).toBe(`${app.baseURL}/settings?tab=quality`);
  expect((await getConfig(app)).import_stall_hours).toBe(before);
});

// System → Debug is a one-form section too.
test('system_debug_marks_unsaved_changes_and_asks_before_leaving', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/system?tab=debug');
  await assertHtmxLoaded(page);
  await waitForJsTruthy(page, cleanShown);
  const before = (await getConfig(app)).force_kitsu_fallback;

  await page.locator('#force_kitsu_fallback').click();
  await waitForJsTruthy(page, unsavedShown);
  await page.locator('#app-sidebar a[href="/system?tab=logs"]').first().click();
  await waitForConfirmModal(page);
  await page.locator('#ryokan-confirm-no').click();
  expect(page.url()).toBe(`${app.baseURL}/system?tab=debug`);

  await pressSave(page);
  await waitForJsTruthy(page, cleanShown);
  expect((await getConfig(app)).force_kitsu_fallback).toBe(before ? 0 : 1);
});

test('a_setting_another_switches_off_is_dimmed_not_disabled', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=library');

  const state = () =>
    page.evaluate(() => {
      const form = document.getElementById('settings-library-form');
      const mode = form.elements.post_processing_mode;
      const row = mode.closest('.form-group, .setting-row');
      return {
        on: form.elements.post_processing_enabled.checked,
        dimmed: row.classList.contains('is-off'),
        disabled: mode.disabled,
        why: row.title,
      };
    });

  // Whichever way the seed left the switch, the row follows it.
  let s = await state();
  expect(s.dimmed, 'the row follows the switch on arrival').toBe(!s.on);

  await page.locator('#post_processing_enabled').click();
  s = await state();
  expect(s.dimmed, 'the row follows the switch after a click').toBe(!s.on);

  if (s.on) {
    await page.locator('#post_processing_enabled').click();
    s = await state();
  }
  expect(s.dimmed, 'dimmed while post-processing is off').toBe(true);
  expect(s.why).toContain('Enable post-processing');
  // Dimmed, never disabled: a disabled field isn't posted, so the save
  // would write its default over what is stored.
  expect(s.disabled).toBe(false);
});

test('a_blank_minimum_score_is_saved_as_none', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=quality');
  await assertHtmxLoaded(page);

  await setField(page, 'settings-quality-form', 'custom_format_minimum_score', '25');
  await pressSave(page);
  await waitUntilSubstring(page, '#settings-quality-region [data-ryokan-toast="success"]', 'Settings saved', 5000);
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=quality`);

  let cfg = await getConfig(app);
  expect(cfg.custom_format_minimum_score).toBe(25);
  // The answer shows what was saved.
  await expect(page.locator('#custom_format_minimum_score')).toHaveValue('25');

  // Blank is no minimum.
  await setField(page, 'settings-quality-form', 'custom_format_minimum_score', '');
  await pressSave(page);
  await waitForJsTruthy(page, `document.getElementById('custom_format_minimum_score').value === ''`);
  await waitForJsTruthy(page, cleanShown);
  cfg = await getConfig(app);
  expect(cfg.custom_format_minimum_score).toBe(-2147483648);
});

test('the_search_page_order_saves_with_the_grabbing_form', async ({ app, page }) => {
  await app.seed('config_distinct');
  await page.goto('/settings?tab=grabbing');
  await assertHtmxLoaded(page);
  await setField(page, 'settings-grabbing-form', 'search_default_sort', 'date');
  await pressSave(page);
  await waitForJsTruthy(page, cleanShown);
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=grabbing`);
  expect((await getConfig(app)).search_default_sort).toBe('date');
  await expect(page.locator('#search_default_sort')).toHaveValue('date');
});

test('release_group_row_is_edited_from_the_row', async ({ app, page }) => {
  await app.seed('group', { name: 'RowEdit-Group' });
  await app.seed('group', { name: 'RowEdit-Neighbor' });
  await page.goto('/settings?tab=groups');
  await assertHtmxLoaded(page);

  // The pencil opens the dialog filled, the name locked (it is the key).
  await page.locator('[data-group-name="RowEdit-Group"]').click();
  const dialog = page.locator('#group-edit-modal');
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('.modal-header h3')).toHaveText('Edit group');
  const name = page.locator('#group_edit_name');
  await expect(name).toHaveValue('RowEdit-Group');
  expect(await name.evaluate((el) => el.readOnly)).toBe(true);
  await expect(page.locator('#group_edit_source')).toHaveValue('bluray');
  await expect(page.locator('#group_edit_notes')).toHaveValue('test seed');

  await exec(
    page,
    `
        const form = document.getElementById('group-edit-form');
        form.elements.source.value = 'web';
        form.elements.notes.value = 'edited from the row';
        `,
  );
  await dialog.locator('button[type="submit"]').click();
  await waitUntilSubstring(page, '[data-ryokan-toast="success"]', 'Saved RowEdit-Group', 5000);

  const rows = await app.sql(
    'SELECT source, notes FROM group_source_map WHERE group_name = ?',
    'RowEdit-Group',
  );
  expect(rows.length, 'one row, updated in place').toBe(1);
  expect(String(rows[0].source).toLowerCase()).toBe('web');
  expect(rows[0].notes).toBe('edited from the row');
  const neighbor = await app.sql(
    'SELECT notes FROM group_source_map WHERE group_name = ?',
    'RowEdit-Neighbor',
  );
  expect(neighbor[0].notes, 'the neighbor is untouched').toBe('test seed');

  // Add Group opens the same dialog empty, the name free.
  await page.getByRole('button', { name: 'Add Group' }).click();
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('.modal-header h3')).toHaveText('Add group');
  await expect(name).toHaveValue('');
  expect(await name.evaluate((el) => el.readOnly)).toBe(false);
});

// The linked account's import options are Connections form fields, saved
// by Save like the rest, not on tick.
test('linked_account_import_options_save_with_the_form', async ({ app, page }) => {
  await app.seed('config_distinct');
  await app.seed('external_account');
  await page.goto('/settings?tab=integrations');
  await assertHtmxLoaded(page);

  const account = async () =>
    (
      await app.sql(
        'SELECT import_watching, import_dropped, skip_already_watched FROM external_accounts',
      )
    )[0];
  const before = await account();

  // Flip two of them. Nothing is written until Save.
  await page.locator('input[name="ext_import_watching"]').click();
  await page.locator('input[name="ext_import_dropped"]').click();
  await waitForJsTruthy(page, unsavedShown);
  expect(await account(), 'a tick alone saves nothing').toEqual(before);

  await pressSave(page);
  await waitUntilSubstring(
    page,
    '#settings-integrations-region [data-ryokan-toast="success"]',
    'Settings saved',
    5000,
  );
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=integrations`);

  const after = await account();
  expect(after.import_watching).toBe(before.import_watching ? 0 : 1);
  expect(after.import_dropped).toBe(before.import_dropped ? 0 : 1);
  expect(after.skip_already_watched, 'an option left alone keeps its value').toBe(
    before.skip_already_watched,
  );
  await waitForJsTruthy(page, cleanShown);
});

// `/settings?tab=<section>#<control id>`: `base.js` scrolls that row into
// view clear of the pinned bars and tints it, on a page load and a boosted
// navigation alike. The browser's fragment scroll hides it under the bars
// on a load and does nothing on a boost.
async function expectJumpedTo(page, id) {
  await waitForJsTruthy(
    page,
    `(() => {
      const el = document.getElementById(${JSON.stringify(id)});
      const row = el && el.closest('.form-group, .setting-row');
      return !!row && row.classList.contains('is-jump-target');
    })()`,
  );
  const where = await page.evaluate((target) => {
    const row = document.getElementById(target).closest('.form-group, .setting-row');
    const r = row.getBoundingClientRect();
    const bar = document.querySelector('.settings-toolbar').getBoundingClientRect();
    return { top: r.top, bottom: r.bottom, bar: bar.bottom, view: window.innerHeight };
  }, id);
  expect(where.top, `the row for #${id} is clear of the pinned bars`).toBeGreaterThanOrEqual(
    where.bar,
  );
  expect(where.bottom, `the row for #${id} is inside the view`).toBeLessThanOrEqual(where.view);
}

test('a_link_to_one_setting_jumps_to_it', async ({ app, page }) => {
  await app.seed('config_distinct');
  // The Indexers section's notice, and its link to the RSS switch, are
  // there while the switch is off.
  await app.sql('UPDATE config SET rss_master_enabled = 0 WHERE id = 1');

  // By address: a page load.
  await page.goto('/settings?tab=quality#cutoff_resolution');
  await expectJumpedTo(page, 'cutoff_resolution');

  // By a link in the app: a boosted navigation, which loads no page.
  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);
  await page.locator('a[href="/settings?tab=grabbing#rss_master_enabled"]').click();
  await expect(page.locator('.settings-toolbar h2')).toHaveText('Grabbing');
  expect(page.url()).toBe(`${app.baseURL}/settings?tab=grabbing#rss_master_enabled`);
  await expectJumpedTo(page, 'rss_master_enabled');

  // A save while the address still names a setting doesn't scroll back.
  await page.goto('/settings?tab=library#recycle_bin_age_days');
  await expectJumpedTo(page, 'recycle_bin_age_days');
  await page.evaluate(() => window.scrollTo(0, 0));
  const before = (await getConfig(app)).import_stall_hours;
  await setField(page, 'settings-library-form', 'import_stall_hours', String(before + 1));
  await pressSave(page);
  await waitUntilSubstring(
    page,
    '#settings-library-region [data-ryokan-toast="success"]',
    'Settings saved',
    5000,
  );
  // Wait past the deferred scroll. A warning banner arriving above may
  // move the page by its own height, no more (the row is >800px down).
  await page.waitForTimeout(150);
  expect(
    await page.evaluate(() => window.scrollY),
    'the save did not scroll back to the setting in the address',
  ).toBeLessThan(400);
});

// On a phone the Save's bar stays under the top bar while the form
// scrolls. `overflow-x: hidden` on `body` makes it a scroll container that
// never scrolls and silently defeats `position: sticky`, so this scrolls
// and measures instead of reading the computed `position`.
test('settings_toolbar_stays_under_the_top_bar_on_a_phone', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 700 });
  await page.goto('/settings?tab=library');
  await assertHtmxLoaded(page);

  const bars = () =>
    page.evaluate(() => {
      const box = (el) => {
        const b = el.getBoundingClientRect();
        return { top: b.top, bottom: b.bottom, left: b.left, right: b.right };
      };
      const save = document.getElementById('settings-save');
      const at = save.getBoundingClientRect();
      const hit = document.elementFromPoint(at.left + at.width / 2, at.top + at.height / 2);
      return {
        scrolled: window.scrollY,
        topbar: box(document.querySelector('.topbar')),
        toolbar: box(document.querySelector('.settings-toolbar')),
        saveInReach: !!hit && (hit === save || save.contains(hit)),
        wider: document.documentElement.scrollWidth - window.innerWidth,
      };
    });

  const atTop = await bars();
  expect(atTop.toolbar.top, 'the bar starts right under the top bar').toBeCloseTo(atTop.topbar.bottom, 0);

  // Far enough down that a bar which scrolls with the page is long gone.
  await page.mouse.wheel(0, 900);
  await expect.poll(async () => (await bars()).scrolled, 'the page scrolled').toBeGreaterThan(600);
  const down = await bars();
  expect(down.toolbar.top, 'the bar is still right under the top bar').toBeCloseTo(down.topbar.bottom, 0);
  expect(down.saveInReach, 'Save can be pressed from down the form').toBe(true);
  // No horizontal overflow without the `overflow-x: hidden`.
  expect(down.wider, 'the page is no wider than the screen').toBeLessThanOrEqual(0);

  // And a change made down here shows on the Save without scrolling up.
  await setField(page, 'settings-library-form', 'import_stall_hours', '31');
  await waitForJsTruthy(page, unsavedShown);
  expect((await bars()).saveInReach).toBe(true);
});

// Save fills in without moving. Swapping the flat class for the primary
// one moves it, because the two are laid out differently at a bar's end.
for (const [where, size] of [
  ['at_a_desk', { width: 1280, height: 800 }],
  ['on_a_phone', { width: 375, height: 700 }],
]) {
  test(`save_fills_in_without_moving_${where}`, async ({ page }) => {
    await page.setViewportSize(size);
    await page.goto('/settings?tab=library');
    await assertHtmxLoaded(page);

    const boxes = () =>
      page.evaluate(() => {
        const box = (el) => {
          const b = el.getBoundingClientRect();
          return [b.left, b.top, b.width, b.height].map((n) => Math.round(n * 100) / 100);
        };
        const save = document.getElementById('settings-save');
        return {
          button: box(save),
          icon: box(save.querySelector('svg')),
          label: box(save.querySelector('span')),
          title: box(document.querySelector('.settings-toolbar h2')),
        };
      });

    expect(await page.evaluate(cleanShown)).toBe(true);
    const flat = await boxes();
    await setField(page, 'settings-library-form', 'import_stall_hours', '31');
    await waitForJsTruthy(page, unsavedShown);
    expect(await boxes(), 'filled in, everything is where it was').toEqual(flat);
  });
}
