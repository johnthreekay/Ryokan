// Library Import's review: one row per series over a bar. What each
// choice does to the preview is tested in `handlers::system::manual_import`;
// these cover the page script and htmx wiring.
//
// The `import_review` seed: Alpha (two candidates) and Beta would be new
// series, Gamma has no match. The preview lives in memory, so a change is
// read back by reloading the page.
//
// A swap is waited for through something only the server's answer carries
// (a `selected` attribute, a row class), never the thing being checked, so
// a check can't pass on the row from before the swap.

import {
  test,
  expect,
  assertDomContains,
  assertHtmxHandledInPlace,
  assertHtmxLoaded,
  withMessage,
} from './harness.js';

async function openReview(page, app) {
  const id = await app.seed('import_review');
  await page.goto(`/library/import?session=${id}`);
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await expect(page.locator('.import-group')).toHaveCount(3);
  return `${app.baseURL}/library/import?session=${id}`;
}

const row = (page, idx) => page.locator(`#import-group-${idx}`);
const files = (page, idx) => page.locator(`details[data-import-files="${idx}"]`);
const selectedCount = (page) => page.locator('#import-confirm .import-bar-select .checkbox-row');
// The bar's box state. Part-ticked is a server mark, a dash drawn from it
// (a pseudo-element wider than tall; a tick is taller than wide), and the
// `indeterminate` property the script sets after each swap.
async function expectBox(page, state) {
  const box = page.locator('#import-select-all');
  await expect(box).toHaveJSProperty('checked', state === 'all');
  await expect(box).toHaveJSProperty('indeterminate', state === 'partial');
  if (state === 'partial') await expect(box).toHaveAttribute('data-partial');
  else await expect(box).not.toHaveAttribute('data-partial');
  const mark = await box.evaluate((el) => {
    const after = getComputedStyle(el, '::after');
    if (after.content === 'none') return 'none';
    return parseFloat(after.width) > parseFloat(after.height) ? 'dash' : 'tick';
  });
  expect(mark).toBe({ all: 'tick', partial: 'dash', none: 'none' }[state]);
}

// A pick list is the app's <details> dropdown: `data-value` is the
// server's choice, and each menu row is a button that posts one.
const drawn = (page, id, value) => expect(page.locator(`#${id}`)).toHaveAttribute('data-value', value);
async function pick(page, id, value) {
  const list = page.locator(`#${id}`);
  await list.locator('summary').click();
  await expect(list).toHaveAttribute('open');
  await list.locator(`.dropdown-item[value="${value}"]`).click();
}

test('a_rows_open_files_stay_open_across_its_swaps', async ({ page, app }) => {
  const url = await openReview(page, app);
  await expect(selectedCount(page)).toHaveText('2 of 2 selected');

  // The files are behind the line that counts them.
  await expect(files(page, 0)).not.toHaveAttribute('open');
  await row(page, 0).locator('.import-files-summary').click();
  await expect(files(page, 0)).toHaveAttribute('open');
  await expect(files(page, 0).locator('tbody tr')).toHaveCount(2);

  // The row's monitor choice swaps the row. Its files are open after.
  await pick(page, 'import-monitor-0', 'missing');
  await drawn(page, 'import-monitor-0', 'missing');
  await expect(files(page, 0)).toHaveAttribute('open');

  // Unticking a file swaps the row too.
  await files(page, 0).locator('tbody input[type="checkbox"]').first().uncheck();
  await expect(files(page, 0).locator('.import-group-counts')).toContainText('1 excluded');
  await expect(files(page, 0)).toHaveAttribute('open');

  // Another row's box leaves this one alone, and the bar counts it.
  await page.locator('#import-pick-1').uncheck();
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  await expect(selectedCount(page)).toHaveText('1 of 2 selected');
  await withMessage(expectBox(page, 'partial'), 'one of two ticked');
  await expect(files(page, 1)).toHaveCount(0);
  await expect(files(page, 0)).toHaveAttribute('open');

  await withMessage(assertHtmxHandledInPlace(page, url), 'rows swapped in place');
  await withMessage(assertDomContains(page, 'Gamma'), 'the other rows are still there');

  // The server holds all of it.
  await page.reload();
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  await expect(page.locator('#import-pick-1')).not.toBeChecked();
  await drawn(page, 'import-monitor-0', 'missing');
  await expect(files(page, 0).locator('.import-group-counts')).toContainText('1 excluded');
});

test('the_bar_ticks_every_row_and_sets_their_defaults', async ({ page, app }) => {
  const url = await openReview(page, app);
  const all = page.locator('#import-select-all');
  const importButton = page.locator('#import-confirm .btn-primary');
  const note = page.locator('#import-confirm .import-bar-note');

  // A series with no match cannot be ticked and is not counted.
  await expect(page.locator('#import-pick-2')).toBeDisabled();
  await expect(all).toBeChecked();
  await withMessage(expectBox(page, 'all'), 'every series ticked');
  await expect(importButton).toHaveText('Import 3 files (3.0 KiB)');
  await expect(note).toHaveCount(0);

  await row(page, 1).locator('.import-files-summary').click();
  await expect(files(page, 1)).toHaveAttribute('open');

  // Untick everything. Nothing is left to import or to apply to.
  await all.uncheck();
  await expect(selectedCount(page)).toHaveText('0 of 2 selected');
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  await expect(importButton).toBeDisabled();
  await expect(note).toContainText('Nothing to import.');
  await withMessage(expectBox(page, 'none'), 'no series ticked');

  // The list was redrawn whole and the open files stay open (the
  // server doesn't know which were open).
  await all.check();
  await expect(selectedCount(page)).toHaveText('2 of 2 selected');
  await expect(row(page, 1)).not.toHaveClass(/import-group-skipped/);
  await expect(files(page, 1)).toHaveAttribute('open');
  await expect(files(page, 0)).not.toHaveAttribute('open');
  await expect(note).toHaveCount(0);

  // Applies to every ticked series on change; unticked rows keep theirs.
  await page.locator('#import-pick-0').uncheck();
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  // Part-ticked shows a dash, and a click ticks them all.
  await withMessage(expectBox(page, 'partial'), 'one of two ticked');
  await all.click();
  await expect(selectedCount(page)).toHaveText('2 of 2 selected');
  await withMessage(expectBox(page, 'all'), 'the dash ticks them all');
  await page.locator('#import-pick-0').uncheck();
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  await pick(page, 'import-bar-monitor', 'missing');
  await drawn(page, 'import-monitor-1', 'missing');
  await page.locator('#import-pick-0').check();
  await drawn(page, 'import-monitor-0', 'future');
  await pick(page, 'import-bar-monitor', 'all');
  await drawn(page, 'import-monitor-0', 'all');
  await drawn(page, 'import-monitor-1', 'all');
  await drawn(page, 'import-bar-monitor', 'all');
  await expect(files(page, 1)).toHaveAttribute('open');

  // How the files arrive applies as soon as it is changed.
  await pick(page, 'import-bar-mode', 'move');
  await drawn(page, 'import-bar-mode', 'move');

  await withMessage(assertHtmxHandledInPlace(page, url), 'the list swapped in place');

  await page.reload();
  await drawn(page, 'import-monitor-0', 'all');
  await drawn(page, 'import-monitor-1', 'all');
  await drawn(page, 'import-bar-monitor', 'all');
  await drawn(page, 'import-bar-mode', 'move');
});

test('the_match_search_opens_in_the_row_and_closes_like_a_menu', async ({ page, app }) => {
  const url = await openReview(page, app);
  const pop = (idx) => row(page, idx).locator('details.import-picker-pop');
  const toggle = (idx) => pop(idx).locator('summary');

  // A row with no match has its search open in place.
  await expect(pop(2)).toHaveCount(0);
  await expect(row(page, 2).locator('details.import-picker')).toHaveAttribute('open');

  // The magnifier opens the search with the cursor in its box.
  await toggle(0).click();
  await expect(pop(0)).toHaveAttribute('open');
  await expect(page.locator('#import-picker-q-0')).toBeFocused();

  // Escape closes it and hands the focus back.
  await page.keyboard.press('Escape');
  await expect(pop(0)).not.toHaveAttribute('open');
  await expect(toggle(0)).toBeFocused();

  // So does a click anywhere else.
  await toggle(0).click();
  await expect(pop(0)).toHaveAttribute('open');
  await page.locator('.page-toolbar h2').click();
  await expect(pop(0)).not.toHaveAttribute('open');

  // One at a time. The lower row first: an open panel covers the row
  // under it.
  await toggle(1).click();
  await expect(pop(1)).toHaveAttribute('open');
  await toggle(0).click();
  await expect(pop(0)).toHaveAttribute('open');
  await expect(pop(1)).not.toHaveAttribute('open');

  const lines = pop(0).locator('.import-pick-row');
  await expect(lines).toHaveCount(2);
  await expect(lines.nth(0)).toBeDisabled();
  await expect(lines.nth(0).locator('.import-pick-state')).toHaveText('Current');
  await lines.nth(1).click();
  await expect(row(page, 0).locator('.import-match-title')).toHaveText('Alpha Returns');
  await expect(pop(0)).not.toHaveAttribute('open');
  await expect(row(page, 0).locator('.import-row-from')).toContainText('Alpha');

  await withMessage(assertHtmxHandledInPlace(page, url), 'the row swapped in place');
  await withMessage(assertDomContains(page, 'Beta'), 'the other rows are still there');

  // "None of these" drops the match: search open, row not counted.
  await toggle(1).click();
  await pop(1).getByRole('button', { name: 'None of these' }).click();
  await expect(row(page, 1)).toHaveClass(/import-group-nomatch/);
  await expect(row(page, 1).locator('details.import-picker')).toHaveAttribute('open');
  await expect(page.locator('#import-pick-1')).toBeDisabled();
  await expect(selectedCount(page)).toHaveText('1 of 1 selected');

  await page.reload();
  await expect(row(page, 0).locator('.import-match-title')).toHaveText('Alpha Returns');
  await expect(row(page, 1)).toHaveClass(/import-group-nomatch/);
});

test('the_choices_of_a_match_show_their_whole_names', async ({ page, app }) => {
  // Two seasons of one show, alike up to their last words.
  const names = [
    "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
    "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
  ];
  const card = row(page, 0);
  const expectWhole = async (where) => {
    await expect(card.locator('.import-pick-row')).toHaveCount(2);
    const lines = await card.locator('.import-pick-row').evaluateAll(
      (rows, texts) =>
        rows.map((el, i) => {
          const title = el.querySelector('.import-pick-title');
          title.textContent = texts[i];
          const line = el.getBoundingClientRect();
          const inside = (part) => {
            const box = part.getBoundingClientRect();
            return box.right <= line.right && box.bottom <= line.bottom;
          };
          return {
            cut: title.scrollWidth > title.clientWidth,
            roomy: title.clientWidth > line.width / 2,
            inside: [...el.children].every(inside),
          };
        }),
      names,
    );
    const whole = { cut: false, roomy: true, inside: true };
    expect(lines, where).toEqual([whole, whole]);
  };

  for (const width of [390, 1280]) {
    await page.setViewportSize({ width, height: 844 });
    await openReview(page, app);
    // A long title puts the magnifier near the row's right edge.
    await card.locator('.import-match-title a').evaluate((el, text) => {
      el.textContent = text;
    }, names[1]);
    await card.locator('details.import-picker-pop > summary').click();
    await expectWhole(`the search behind the magnifier at ${width}px`);
    await expect
      .poll(() =>
        card.locator('.import-picker-body').evaluate((el) => {
          const panel = el.getBoundingClientRect();
          const around = el.closest('.import-group').getBoundingClientRect();
          return panel.left >= around.left && panel.right <= around.right;
        }),
      )
      .toBe(true);

    await card.getByRole('button', { name: 'None of these' }).click();
    await expect(card).toHaveClass(/import-group-nomatch/);
    await expectWhole(`the open search at ${width}px`);
  }
});

test('a_full_list_of_choices_keeps_the_current_match_whole', async ({ page, app }) => {
  // One AniList search. Six choices are more than the list shows at once.
  const names = [
    ['BLEACH: Thousand-Year Blood War', 'BLEACH: Sennen Kessen-hen'],
    ['BLEACH: Thousand-Year Blood War - The Separation', 'BLEACH: Sennen Kessen-hen - Ketsubetsu-tan'],
    ['BLEACH: Thousand-Year Blood War - The Conflict', 'BLEACH: Sennen Kessen-hen - Soukoku-tan'],
    ['Bleach the Movie: Memories of Nobody', 'BLEACH: MEMORIES OF NOBODY'],
    ['Bleach the Movie: Fade to Black', 'BLEACH: Fade to Black - Kimi no Na wo Yobu'],
    ['Bleach: Hell Verse', 'BLEACH: Jigoku-hen'],
  ];
  await page.setViewportSize({ width: 390, height: 844 });
  await openReview(page, app);
  const card = row(page, 0);
  await card.locator('details.import-picker-pop > summary').click();
  const list = card.locator('.import-picker-results');
  await expect(list).toBeVisible();
  await expect(list.locator('.import-pick-row').first()).toHaveClass(/import-picker-current/);

  const measured = await list.evaluate((el, texts) => {
    const form = el.querySelector('form');
    while (el.querySelectorAll('.import-pick-row').length < texts.length) {
      el.append(form.cloneNode(true));
    }
    const rows = [...el.querySelectorAll('.import-pick-row')];
    rows.forEach((line, i) => {
      line.querySelector('.import-pick-title').textContent = texts[i][0];
      let sub = line.querySelector('.import-pick-sub');
      if (!sub) {
        sub = document.createElement('span');
        sub.className = 'import-pick-sub';
        line.querySelector('.import-pick-text').append(sub);
      }
      sub.textContent = texts[i][1];
    });
    return {
      scrolls: el.scrollHeight > el.clientHeight,
      whole: rows.map((line) => {
        const around = line.getBoundingClientRect();
        return [...line.children].every((part) => {
          const box = part.getBoundingClientRect();
          return box.top >= around.top && box.bottom <= around.bottom;
        });
      }),
    };
  }, names);
  expect(measured).toEqual({ scrolls: true, whole: names.map(() => true) });
});

test('the_pick_lists_are_the_apps_own_dropdown', async ({ page, app }) => {
  await openReview(page, app);
  // No <select>: each menu row is a button that posts its choice.
  await expect(page.locator('.subpage select')).toHaveCount(0);

  // The bar's two stand beside its Import button and are as tall.
  const height = (selector) =>
    page.locator(selector).evaluate((el) => el.getBoundingClientRect().height);
  const button = await height('#import-confirm .btn-primary');
  expect(await height('#import-bar-monitor summary')).toBe(button);
  expect(await height('#import-bar-mode summary')).toBe(button);

  // The bar is at the window's bottom, so its menus open upward.
  const monitor = page.locator('#import-bar-monitor');
  const mode = page.locator('#import-bar-mode');
  await monitor.locator('summary').click();
  const menu = monitor.locator('.dropdown-menu');
  await expect(menu).toBeVisible();
  const menuBox = await menu.boundingBox();
  const triggerBox = await monitor.locator('summary').boundingBox();
  expect(menuBox.y + menuBox.height).toBeLessThanOrEqual(triggerBox.y);
  expect(menuBox.y).toBeGreaterThanOrEqual(0);

  // Every mode is a row, the one in force is marked, and the sync row
  // cannot be chosen while no account is linked.
  await expect(menu.locator('.dropdown-item')).toHaveCount(7);
  await expect(menu.locator('.dropdown-item.active')).toHaveText('Future Episodes');
  await expect(menu.locator('.dropdown-item[value="sync"]')).toBeDisabled();

  // Closes on Escape (focus returns), on opening another, on a click
  // elsewhere.
  await page.keyboard.press('Escape');
  await expect(monitor).not.toHaveAttribute('open');
  await expect(monitor.locator('summary')).toBeFocused();
  await monitor.locator('summary').click();
  await expect(monitor).toHaveAttribute('open');
  await mode.locator('summary').click();
  await expect(mode).toHaveAttribute('open');
  await expect(monitor).not.toHaveAttribute('open');
  await page.locator('.page-toolbar h2').click();
  await expect(mode).not.toHaveAttribute('open');

  // A row's opens under its trigger while there is room for it.
  const rowList = page.locator('#import-monitor-0');
  await rowList.locator('summary').click();
  await expect(rowList.locator('.dropdown-menu')).toBeVisible();
  const rowMenu = await rowList.locator('.dropdown-menu').boundingBox();
  const rowTrigger = await rowList.locator('summary').boundingBox();
  expect(rowMenu.y).toBeGreaterThanOrEqual(rowTrigger.y + rowTrigger.height);
});

const importButton = (page) => page.locator('#import-confirm .import-bar-go button');

// Holds the first change's answer, which the server has already made, until
// `open` is called. `sent` counts the changes that left the page.
async function holdFirstAnswer(page) {
  let open;
  const opened = new Promise((resolve) => (open = resolve));
  const held = { sent: 0, open };
  await page.route(/\/library\/import\/[^/]+\/(group\/\d+|bulk)$/, async (route) => {
    held.sent += 1;
    const first = held.sent === 1;
    const response = await route.fetch();
    if (first) await opened;
    await route.fulfill({ response });
  });
  return held;
}

// Every answer carries the whole bar. Drawn out of order, an older one left
// the count from before the last change, in the question before the import too.
test('quick_changes_end_on_the_right_count', async ({ page, app }) => {
  await openReview(page, app);
  await expect(importButton(page)).toContainText('Import 3 files');
  const held = await holdFirstAnswer(page);
  await page.locator('#import-pick-1').click();
  await page.locator('#import-pick-0').click();
  await expect.poll(() => held.sent).toBe(1);
  held.open();
  await expect(importButton(page)).toContainText('Import 0 files');
  await expect(row(page, 0)).toHaveClass(/import-group-skipped/);
  await expect(row(page, 1)).toHaveClass(/import-group-skipped/);
  expect(held.sent).toBe(2);
});

// The second change's form is gone when its turn comes: the first answer
// replaced the row it is in.
test('two_quick_changes_to_one_row_both_count', async ({ page, app }) => {
  await openReview(page, app);
  await files(page, 0).locator('summary').click();
  const held = await holdFirstAnswer(page);
  const ticks = files(page, 0).locator('tbody input[type="checkbox"]');
  await ticks.nth(0).click();
  await ticks.nth(1).click();
  await expect.poll(() => held.sent).toBe(1);
  held.open();
  await expect(importButton(page)).toContainText('Import 1 file ');
  await expect(files(page, 0).locator('input[type="checkbox"]:checked')).toHaveCount(0);

  // A box pressed twice is as it was.
  await page.locator('#import-pick-1').click();
  await page.locator('#import-pick-1').click();
  await expect.poll(() => held.sent).toBe(4);
  await expect(importButton(page)).toContainText('Import 1 file ');
  await expect(page.locator('#import-pick-1')).toBeChecked();
});

test('import_asks_once_the_changes_are_in', async ({ page, app }) => {
  await openReview(page, app);
  const held = await holdFirstAnswer(page);
  await page.locator('#import-pick-1').click();
  await importButton(page).click();
  const question = page.locator('#ryokan-confirm-body');
  await page.waitForTimeout(300);
  await expect(question).toBeHidden();
  held.open();
  await expect(question).toContainText('2 files will be hardlinked');
});

// The box stayed as clicked, while the preview and the bar still had it.
test('a_change_that_failed_is_taken_back', async ({ page, app }) => {
  await openReview(page, app);
  await page.route('**/library/import/*/group/*', (route) => route.abort());
  await page.route('**/library/import/*/bulk', (route) => route.fulfill({ status: 502, body: 'Bad Gateway' }));
  const toasts = page.locator('#ryokan-toast-stack .ryokan-toast');
  await files(page, 0).locator('summary').click();
  const tick = files(page, 0).locator('tbody input[type="checkbox"]').first();
  await tick.click();
  await expect(toasts).toHaveCount(1);
  await expect(tick).toBeChecked();
  await page.locator('#import-pick-1').click();
  await expect(page.locator('#import-pick-1')).toBeChecked();
  await page.locator('#import-select-all').click();
  await expectBox(page, 'all');
  await expect(importButton(page)).toContainText('Import 3 files');

  // The next one is not held up by it.
  await page.unrouteAll();
  await page.locator('#import-pick-1').click();
  await expect(importButton(page)).toContainText('Import 2 files');
});

test('a_ticked_file_keeps_the_focus', async ({ page, app }) => {
  await openReview(page, app);
  await files(page, 0).locator('summary').click();
  const tick = files(page, 0).locator('tbody input[type="checkbox"]').first();
  await tick.focus();
  await page.keyboard.press('Space');
  await expect(importButton(page)).toContainText('Import 2 files');
  await expect(tick).not.toBeChecked();
  await expect(tick).toBeFocused();
  await page.keyboard.press('Space');
  await expect(importButton(page)).toContainText('Import 3 files');
  await expect(tick).toBeFocused();
});
