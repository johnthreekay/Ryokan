// The Add New page's "Monitor Episodes" dialog.
//
// A result's poster opens the dialog and sends nothing. The series is
// added by the dialog's own Add button, in one request that carries the
// chosen mode, and the page stays where it is, with a toast that
// offers the new series' page, so several can be added in a row. It
// used to be the other way round: the result was added at once and
// read "Added" before any choice was made, the dialog could not be
// left without the series staying in the library in a mode nobody
// chose, and every add ended on the library page.
//
// The handler tests cover what a choice does to the series. Only a
// browser shows the order of things: that opening the dialog sends
// nothing, that every way out of it sends nothing, which rows it
// offers, and what it sends for the one that was picked.

import { test, expect, exec, assertHtmxLoaded, withMessage, clickSidebarLink } from './harness.js';

const ENTRY = {
  id: 154587,
  id_mal: 52991,
  title_romaji: 'Sousou no Frieren',
  title_english: 'Frieren: Beyond Journey’s End',
  title_native: '',
  cover_url: '',
  format: 'TV',
  status: 'FINISHED',
  episodes: 28,
  season_year: 2023,
};

// The page with one search result on it, and every add request the
// page sends recorded and answered here: the real handler starts a
// metadata fetch, which a test must not send.
async function openAddPage(page, answer) {
  const sent = [];
  await page.route('**/api/library/add', async (route) => {
    sent.push(route.request().postDataJSON());
    await route.fulfill(answer);
  });
  await page.goto('/library/add');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await putResultOnPage(page);
  return sent;
}

// One result card, in the markup the search partial renders
// (`partials/library/anilist_search_results.html`): the entry is on
// the card, the card is a `.series-card` like the library's (that
// class is what the library's select mode listens for), and its poster
// is the button that adds it (a card has no other control).
async function putResultOnPage(page) {
  // add_series.js is deferred.
  await expect
    .poll(() => exec(page, "return typeof confirmAddSeries === 'function';").catch(() => false), {
      timeout: 5000,
      intervals: [100],
      message: 'add_series.js never loaded',
    })
    .toBe(true);
  await exec(
    page,
    `
        const grid = document.createElement('div');
        grid.className = 'library-grid add-results-grid';
        const card = document.createElement('div');
        card.className = 'series-card add-result';
        card.dataset.entry = arguments[0];
        const btn = document.createElement('button');
        btn.id = 'result-add';
        btn.type = 'button';
        btn.className = 'add-result-cover';
        btn.setAttribute('aria-label', 'Add Frieren');
        btn.setAttribute('onclick', 'addSeries(154587, this)');
        const cover = document.createElement('span');
        cover.className = 'series-cover';
        cover.innerHTML = '<span class="series-cover-placeholder">No Image</span>';
        btn.appendChild(cover);
        card.appendChild(btn);
        grid.appendChild(card);
        document.getElementById('anilist-results').appendChild(grid);
        return true;
        `,
    JSON.stringify(ENTRY),
  );
}

const OK = {
  status: 200,
  contentType: 'application/json',
  body: JSON.stringify({ ok: true, id: 7, created: true }),
};

test('add_opens_the_dialog_and_adds_only_when_it_is_confirmed', async ({ page }) => {
  const sent = await openAddPage(page, OK);
  const dialog = page.locator('#monitor-modal');
  const rows = page.locator('#monitor-options .monitor-option-btn');
  const resultAdd = page.locator('#result-add');

  await resultAdd.click();
  await expect(dialog).toBeVisible();
  await expect(page.locator('#monitor-series-title')).toHaveText(ENTRY.title_english);

  // The seven modes, in the agreed order, with "All Episodes" chosen.
  await expect(rows.locator('.monitor-option-label')).toHaveText([
    'All Episodes',
    'Future Episodes',
    'Missing Episodes',
    'Existing Episodes',
    'Sync from AL/MAL',
    'Future Seasons',
    'None',
  ]);
  await expect(page.locator('#monitor-options .monitor-option-btn.active')).toHaveAttribute(
    'data-mode',
    'all',
  );
  // No account is linked here, so the sync row is listed, cannot be
  // picked, and says what is missing.
  const sync = page.locator('#monitor-options .monitor-option-btn[data-mode="sync"]');
  await expect(sync).toBeDisabled();
  await expect(sync.locator('.monitor-option-desc')).toContainText('Link an AniList');

  // Opening it added nothing, and the poster can be pressed again.
  expect(sent, 'nothing is sent by opening the dialog').toHaveLength(0);
  await expect(resultAdd).toBeEnabled();

  // Every way out leaves the library as it was.
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await expect(dialog).toBeHidden();
  await resultAdd.click();
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await resultAdd.click();
  await dialog.getByRole('button', { name: 'Close' }).click();
  await expect(dialog).toBeHidden();
  expect(sent, 'nothing is sent by leaving the dialog').toHaveLength(0);

  // A choice made before leaving is not kept for the next time.
  await resultAdd.click();
  await page.locator('#monitor-options .monitor-option-btn[data-mode="none"]').click();
  await page.keyboard.press('Escape');
  await resultAdd.click();
  await expect(page.locator('#monitor-options .monitor-option-btn.active')).toHaveAttribute(
    'data-mode',
    'all',
  );

  // Pick a mode and confirm: one request, with the series and the mode.
  await page.locator('#monitor-options .monitor-option-btn[data-mode="future_seasons"]').click();
  await expect(page.locator('#monitor-options .monitor-option-btn.active')).toHaveCount(1);
  await page.locator('#monitor-confirm-btn').click();
  // The dialog goes, the page stays, and a toast says what happened
  // and offers the new series' page.
  await expect(dialog).toBeHidden();
  const toast = page.locator('.ryokan-toast', { hasText: 'Added to library' });
  await expect(toast).toBeVisible();
  await expect(toast).toContainText(ENTRY.title_english);
  expect(new URL(page.url()).pathname, 'the page does not leave Add New').toBe('/library/add');
  expect(sent, 'one add request').toHaveLength(1);
  expect(sent[0].anilist_id).toBe(ENTRY.id);
  expect(sent[0].mal_id).toBe(ENTRY.id_mal);
  expect(sent[0].season_year).toBe(2023);
  expect(sent[0].monitor_mode).toBe('future_seasons');

  // Another can be added straight away, and the dialog starts over.
  await resultAdd.click();
  await expect(dialog).toBeVisible();
  await expect(page.locator('#monitor-confirm-btn')).toBeEnabled();
  await expect(page.locator('#monitor-confirm-btn')).toHaveText('Add');
  await expect(page.locator('#monitor-options .monitor-option-btn.active')).toHaveAttribute(
    'data-mode',
    'all',
  );
  await page.keyboard.press('Escape');

  // The toast's Open goes to the series the server said it added.
  await toast.getByRole('button', { name: 'Open' }).click();
  await page.waitForURL((url) => url.pathname === '/series/7', { timeout: 5000 });
});

test('a_failed_add_keeps_the_dialog_and_the_choice', async ({ page }) => {
  const sent = await openAddPage(page, {
    status: 500,
    contentType: 'text/plain',
    body: 'database is locked',
  });
  const dialog = page.locator('#monitor-modal');
  const confirm = page.locator('#monitor-confirm-btn');

  await page.locator('#result-add').click();
  await page.locator('#monitor-options .monitor-option-btn[data-mode="missing"]').click();
  await confirm.click();

  // The server's own words reach the user, and the dialog is as it
  // was, so Add can be pressed again.
  const toast = page.locator('.ryokan-toast', { hasText: 'Series not added' });
  await expect(toast).toBeVisible();
  await expect(toast).toContainText('database is locked');
  await expect(dialog).toBeVisible();
  await expect(confirm).toBeEnabled();
  await expect(confirm).toHaveText('Add');
  await expect(page.locator('#monitor-options .monitor-option-btn.active')).toHaveAttribute(
    'data-mode',
    'missing',
  );
  expect(page.url()).toContain('/library/add');

  await confirm.click();
  await expect.poll(() => sent.length).toBe(2);
  expect(sent[1].monitor_mode).toBe('missing');

  // And it can still be left.
  await expect(confirm).toBeEnabled();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
});

test('a_search_is_kept_in_the_address_so_a_refresh_repeats_it', async ({ page }) => {
  // The search itself is answered here: the real one asks AniList.
  const searches = [];
  await page.route('**/api/anilist/search**', async (route) => {
    const url = new URL(route.request().url());
    searches.push({ q: url.searchParams.get('q'), source: url.searchParams.get('source') });
    await route.fulfill({ status: 200, contentType: 'text/html', body: '<p>results</p>' });
  });
  const address = () => {
    const url = new URL(page.url());
    return url.pathname + url.search;
  };

  await page.goto('/library/add');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  const box = page.locator('#anilist-query');
  const al = page.locator('.search-source-toggle [data-source="al"]');
  const mal = page.locator('.search-source-toggle [data-source="mal"]');
  expect(address()).toBe('/library/add');

  // Typing a search writes it into the address once the search goes
  // out, without adding a history entry for it.
  const entries = await page.evaluate(() => history.length);
  await box.pressSequentially('frieren');
  await expect.poll(address, { timeout: 5000 }).toBe('/library/add?q=frieren');
  await expect.poll(() => searches.length).toBeGreaterThan(0);
  expect(searches.at(-1)).toEqual({ q: 'frieren', source: 'al' });
  expect(await page.evaluate(() => history.length), 'the entry is replaced').toBe(entries);

  // The source is part of what the page shows, so it is in there too.
  await mal.click();
  await expect.poll(address).toBe('/library/add?q=frieren&source=mal');
  await expect.poll(() => searches.at(-1)).toEqual({ q: 'frieren', source: 'mal' });

  // A refresh comes back with the box filled, MAL chosen from the
  // first paint, and that search sent again.
  searches.length = 0;
  await page.reload();
  await withMessage(assertHtmxLoaded(page), 'htmx loaded after the reload');
  await expect(box).toHaveValue('frieren');
  await expect(mal).toHaveAttribute('aria-pressed', 'true');
  await expect(al).toHaveAttribute('aria-pressed', 'false');
  await expect.poll(() => searches.at(-1), { timeout: 5000 }).toEqual({
    q: 'frieren',
    source: 'mal',
  });
  expect(address()).toBe('/library/add?q=frieren&source=mal');

  // Back to AniList, then an emptied box: the address follows each.
  await al.click();
  await expect.poll(address).toBe('/library/add?q=frieren');
  await box.fill('');
  await box.press('Backspace');
  await expect.poll(address, { timeout: 5000 }).toBe('/library/add');
});


// The library's select mode listens on the whole document for a click
// on a `.series-card`, and stays switched on when the library is left
// with it on. Add New's results are such cards, with no id, so every
// click on a poster was swallowed there: nothing could be added until
// the page was reloaded.
test('select_mode_left_on_in_the_library_does_not_swallow_the_posters', async ({ app, page }) => {
  await app.seed('series', { anilist_id: 21, title: 'One Piece' });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await page.locator('#bulk-select-toggle').click();
  await expect(page.locator('#bulk-select-all')).toBeVisible();

  // A boosted move, so the page's scripts and their state carry over.
  await clickSidebarLink(page, '/library/add', '/library/add');
  await putResultOnPage(page);
  await page.locator('#result-add').click();
  await expect(page.locator('#monitor-modal')).toBeVisible();
  await expect(page.locator('#monitor-series-title')).toHaveText(ENTRY.title_english);
});

// An emptied box used to be searched for all the same: the provider was
// asked for nothing, and the page said "No results found." under it.
test('an_emptied_search_box_asks_nothing_and_clears_the_results', async ({ page }) => {
  const asked = [];
  let hold = null;
  await page.route('**/api/anilist/search?*', async (route) => {
    const q = new URL(route.request().url()).searchParams.get('q').trim();
    asked.push(q);
    if (q === 'slow') await new Promise((resolve) => (hold = resolve));
    await route
      .fulfill({ contentType: 'text/html', body: `<p class="stub-result">Result for ${q}</p>` })
      .catch(() => {});
  });
  await page.goto('/library/add?q=frieren');
  await expect(page.locator('#anilist-results .stub-result')).toHaveText('Result for frieren');

  const box = page.locator('#anilist-query');
  await box.press('ControlOrMeta+a');
  await box.press('Delete');
  await expect(page.locator('#anilist-results .stub-result')).toHaveCount(0);
  await expect(page).toHaveURL(/\/library\/add$/);
  // Spaces alone are nothing either.
  await box.pressSequentially('  ');
  await page.waitForTimeout(600);
  expect(asked).toEqual(['frieren']);

  // Nor does a search still out fill the page after the box is emptied.
  await box.pressSequentially('slow');
  await expect.poll(() => hold !== null).toBe(true);
  await box.press('ControlOrMeta+a');
  await box.press('Delete');
  await page.waitForTimeout(600);
  hold();
  await page.waitForTimeout(300);
  await expect(page.locator('#anilist-results')).toBeEmpty();
  expect(asked).toHaveLength(2);

  // And the next text is searched for as ever.
  await box.pressSequentially('bebop');
  await expect(page.locator('#anilist-results .stub-result')).toHaveText('Result for bebop');
});
