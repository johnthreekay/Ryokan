// A dialog against an answer that comes back after the dialog has moved
// on.
//
// A request sent from a dialog can take a while: a download client
// asked to delete, a file moved to the recycle bin, a pack confirmed in
// the file picker, a library's worth of files removed, a provider asked
// about an account. The dialog can be closed meanwhile and opened for
// something else, and the answer then closed that, or wrote into it.
// A dialog is closed by the request it shows (`ryokanModal.opening`),
// and the answer of an older one is a toast.

import { test, expect, exec, clickSidebarLink } from './harness.js';

// A gate a routed request waits at until the test opens it.
function gate() {
  let open;
  const opened = new Promise((resolve) => (open = resolve));
  return { opened, open };
}

function row(page, episode) {
  return page.locator('.episode-table tbody tr').filter({
    has: page.locator('.ep-col-num', { hasText: new RegExp(`^\\s*${episode}\\s*$`) }),
  });
}

// Time for an answer that was let through to act, if it is going to.
const settle = (page) => page.waitForTimeout(700);

// A series page with episodes 2 and 3 downloading, and a cancel whose
// download client takes its time over the delete: each episode's cancel
// waits at a gate of its own.
async function slowCancel(app, page, anilistId) {
  const seriesId = await app.seed('episode_series', { anilist_id: anilistId, title: 'Late Cancel', episodes: 3 });
  await app.sql(
    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES " +
      "(?, 2, 'WEB 1080p', 'grabbed'), (?, 3, 'WEB 1080p', 'grabbed')",
    seriesId,
    seriesId,
  );
  const held = { 2: gate(), 3: gate() };
  const state = { answered: [], fail: false };
  await page.route('**/api/series/*/cancel-pending/*', async (route) => {
    const url = new URL(route.request().url());
    if (url.searchParams.get('preview') === 'true') {
      return route.fulfill({ json: { ok: true, preview: true, downloads: 1, whole_download_needed: false } });
    }
    const episode = Number(url.pathname.split('/').pop());
    await held[episode].opened;
    if (state.fail) {
      await route.fulfill({ status: 502, contentType: 'text/plain', body: 'The client did not answer' });
    } else {
      await route.fulfill({ json: { ok: true, cancelled: 1, torrent_failures: [] } });
    }
    state.answered.push(episode);
  });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  return { held, state };
}

async function pressCancel(page, episode) {
  await row(page, episode).locator('.ep-title-btn').click();
  await page.locator('#btn-cancel-pending').click();
  await page.locator('#ryokan-confirm-yes').click();
  await expect(page.locator('#btn-cancel-pending')).toHaveText(/Canceling/);
}

test('a_late_cancel_does_not_close_another_episodes_dialog', async ({ app, page }) => {
  const { held, state } = await slowCancel(app, page, 7301);
  await pressCancel(page, 2);
  // The person does not wait: closes this dialog and opens episode 3's.
  await page.keyboard.press('Escape');
  await expect(page.locator('#ep-detail-modal')).toBeHidden();
  await row(page, 3).locator('.ep-title-btn').click();
  await expect(page.locator('#ep-detail-title')).toHaveText('Episode 3');

  held[2].open();
  await expect.poll(() => state.answered).toEqual([2]);
  await settle(page);
  await expect(page.locator('#ep-detail-modal'), "episode 3's dialog stays open").toBeVisible();
  await expect(page.locator('#ep-detail-title')).toHaveText('Episode 3');
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Episode 2 canceled');
});

// The same episode opened again is another opening: its buttons were
// given back, and it is not the dialog the cancel was pressed in.
test('a_late_cancel_does_not_close_its_own_episode_opened_again', async ({ app, page }) => {
  const { held, state } = await slowCancel(app, page, 7302);
  await pressCancel(page, 2);
  await page.keyboard.press('Escape');
  await expect(page.locator('#ep-detail-modal')).toBeHidden();
  await row(page, 2).locator('.ep-title-btn').click();
  await expect(page.locator('#btn-cancel-pending')).toHaveText(/Cancel download/);

  held[2].open();
  await expect.poll(() => state.answered).toEqual([2]);
  await settle(page);
  await expect(page.locator('#ep-detail-modal')).toBeVisible();
});

// The case that must still work: nobody went anywhere, and the answer
// closes the dialog it was asked from.
test('a_cancel_closes_the_dialog_it_was_pressed_in', async ({ app, page }) => {
  const { held } = await slowCancel(app, page, 7303);
  await pressCancel(page, 2);
  held[2].open();
  await expect(page.locator('#ep-detail-modal')).toBeHidden();
});

// A cancel that fails late gives no button back to another episode's
// dialog, where a cancel of its own is under way.
test('a_late_failed_cancel_leaves_another_episodes_button_alone', async ({ app, page }) => {
  const { held, state } = await slowCancel(app, page, 7304);
  state.fail = true;
  await pressCancel(page, 2);
  await page.keyboard.press('Escape');
  await pressCancel(page, 3);

  held[2].open();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Cancel failed for episode 2');
  await settle(page);
  await expect(page.locator('#btn-cancel-pending'), "episode 3's cancel is still out").toHaveText(/Canceling/);
  await expect(page.locator('#btn-cancel-pending')).toBeDisabled();
  // Its own failure is what gives it back.
  held[3].open();
  await expect(page.locator('#btn-cancel-pending')).toHaveText(/Cancel download/);
  await expect(page.locator('#btn-cancel-pending')).toBeEnabled();
});

// Delete file is htmx's own request (`hx-post` on the footer's button),
// closed from its `hx-on::after:request`. Moving a file to the recycle
// bin can take as long as copying it.
test('a_late_delete_does_not_close_another_episodes_dialog', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7305, title: 'Late Delete', episodes: 3 });
  const held = gate();
  let answered = 0;
  await page.route('**/api/series/*/delete-file/*', async (route) => {
    await held.opened;
    await route.fulfill({
      status: 200,
      headers: {
        'HX-Trigger': JSON.stringify({
          'ryokan-episode-deleted': { ok: true, episode_number: 2, episode_numbers: [2], message: 'File removed.' },
        }),
      },
      body: '',
    });
    answered += 1;
  });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  // Episodes 2 and 3 as rows with a file, which is what offers Delete.
  await page.evaluate(() => {
    document.querySelectorAll('.episode-table tbody tr').forEach((tr) => {
      const n = parseInt(tr.querySelector('.ep-col-num').textContent.trim(), 10);
      if (n === 2 || n === 3) {
        tr.classList.remove('ep-row-missing', 'ep-row-queued', 'ep-row-unaired');
        tr.classList.add('ep-row-have');
      }
    });
  });

  await row(page, 2).locator('.ep-title-btn').click();
  await page.locator('#btn-delete-file').click();
  await page.locator('#ryokan-confirm-yes').click();
  await page.keyboard.press('Escape');
  await expect(page.locator('#ep-detail-modal')).toBeHidden();
  await page.evaluate(() => {
    // The poll has not drawn the rows again; episode 3 still has its file.
    const tr = Array.from(document.querySelectorAll('.episode-table tbody tr')).find(
      (r) => r.querySelector('.ep-col-num').textContent.trim() === '3',
    );
    tr.classList.add('ep-row-have');
  });
  await row(page, 3).locator('.ep-title-btn').click();
  await expect(page.locator('#ep-detail-title')).toHaveText('Episode 3');

  held.open();
  await expect.poll(() => answered).toBe(1);
  await settle(page);
  await expect(page.locator('#ep-detail-modal'), "episode 3's dialog stays open").toBeVisible();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Episode 2 deleted');
});

test('a_delete_closes_the_dialog_it_was_pressed_in', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7306, title: 'Delete Here', episodes: 3 });
  await page.route('**/api/series/*/delete-file/*', (route) =>
    route.fulfill({
      status: 200,
      headers: {
        'HX-Trigger': JSON.stringify({
          'ryokan-episode-deleted': { ok: true, episode_number: 2, episode_numbers: [2], message: 'File removed.' },
        }),
      },
      body: '',
    }),
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await page.evaluate(() => {
    const tr = Array.from(document.querySelectorAll('.episode-table tbody tr')).find(
      (r) => r.querySelector('.ep-col-num').textContent.trim() === '2',
    );
    tr.classList.remove('ep-row-missing', 'ep-row-queued', 'ep-row-unaired');
    tr.classList.add('ep-row-have');
  });
  await row(page, 2).locator('.ep-title-btn').click();
  await page.locator('#btn-delete-file').click();
  await page.locator('#ryokan-confirm-yes').click();
  await expect(page.locator('#ep-detail-modal')).toBeHidden();
});

// A delete answered after its page was left. htmx raises the answer's
// event on `document` when the button that asked is gone, which the
// listener on `<body>` never heard: nothing was said, of a delete that
// failed either. The next page's rows are not this series'.
test('a_delete_answered_after_its_page_was_left_still_says_how_it_went', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7314, title: 'Left Delete', episodes: 3 });
  const other = await app.seed('episode_series', { anilist_id: 7315, title: 'Other Rows', episodes: 3 });
  const held = gate();
  await page.route('**/api/series/*/delete-file/*', async (route) => {
    await held.opened;
    await route.fulfill({
      status: 500,
      headers: {
        'HX-Trigger': JSON.stringify({
          'ryokan-episode-deleted': { ok: false, episode_number: 2, episode_numbers: [2], message: 'The recycle bin is not writable.' },
        }),
      },
      body: '',
    });
  });
  await page.goto('/');
  await page.locator(`#library-grid a.series-card[href="/series/${seriesId}"]`).click();
  await expect(page.locator('.episode-table')).toBeVisible();
  await page.evaluate(() => {
    const tr = Array.from(document.querySelectorAll('.episode-table tbody tr')).find(
      (r) => r.querySelector('.ep-col-num').textContent.trim() === '2',
    );
    tr.classList.remove('ep-row-missing', 'ep-row-queued', 'ep-row-unaired');
    tr.classList.add('ep-row-have');
  });
  await row(page, 2).locator('.ep-title-btn').click();
  await page.locator('#btn-delete-file').click();
  await page.locator('#ryokan-confirm-yes').click();
  await page.keyboard.press('Escape');
  // On to another series, whose table has an episode 2 of its own.
  await page.goBack();
  await page.locator(`#library-grid a.series-card[href="/series/${other}"]`).click();
  await expect(page.locator('#series-data')).toHaveAttribute('data-db-id', String(other));
  const before = await row(page, 2).getAttribute('class');

  held.open();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Delete failed for episode 2');
  await expect(page.locator('#ryokan-toast-stack')).toContainText('The recycle bin is not writable.');
  expect(await row(page, 2).getAttribute('class'), "the other series' row is as it was").toBe(before);
});

// The file picker, opened from an interactive search for a pack. Its
// Confirm can be answered after the picker was closed (that is not a
// cancel), and the search dialog under it may by then show another
// episode's search.
const HASH = 'c'.repeat(40);

async function pickerStandIns(page) {
  const confirm = gate();
  const state = { confirmed: 0 };
  await page.route('**/api/grab/preview', (route) => route.fulfill({ json: { preview_id: 'p1' } }));
  await page.route('**/api/grab/preview/p1', (route) =>
    route.fulfill({
      json: { status: 'ready', blocklisted: false, file_list: [{ name: 'Show - 01.mkv', size: 100, episodes: [1] }] },
    }),
  );
  await page.route('**/api/grab/heartbeat/*', (route) => route.fulfill({ json: {} }));
  await page.route('**/api/grab/selection/*', (route) => route.fulfill({ json: {} }));
  await page.route('**/api/grab/cancel', (route) => route.fulfill({ json: {} }));
  await page.route('**/api/grab/confirm', async (route) => {
    await confirm.opened;
    await route.fulfill({ json: {} });
    state.confirmed += 1;
  });
  return { confirm, state };
}

const packResult = JSON.stringify({
  title: '[Group] Show (01-12)',
  group: 'Group',
  is_batch: true,
  info_hash: HASH,
  magnet: `magnet:?xt=urn:btih:${HASH}`,
});

test('a_late_picker_confirm_does_not_close_the_next_search', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7307, title: 'Late Pack', episodes: 3 });
  const { confirm, state } = await pickerStandIns(page);
  await page.route('**/api/series/*/interactive-search/*', (route) => {
    const episode = new URL(route.request().url()).pathname.split('/').pop();
    return route.fulfill({
      status: 200,
      contentType: 'text/html',
      body: `<button type="button" class="isearch-stub" data-episode="${episode}" data-result='${packResult}'
               onclick="grabInteractiveResult(${episode}, this)">Grab</button>`,
    });
  });
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');

  await row(page, 1).locator('.btn-episode-isearch').click();
  await page.locator('#isearch-body .isearch-stub').click();
  await page.locator('#grab-picker-confirm').click();
  await expect(page.locator('#grab-picker-confirm')).toHaveText(/Sending/);
  // Closed while Confirm is on its way, then the search under it, and
  // another episode's search opened.
  await page.keyboard.press('Escape');
  await expect(page.locator('#grab-picker-modal')).toBeHidden();
  await page.keyboard.press('Escape');
  await expect(page.locator('#isearch-modal')).toBeHidden();
  await row(page, 2).locator('.btn-episode-isearch').click();
  await expect(page.locator('#isearch-body .isearch-stub')).toHaveAttribute('data-episode', '2');

  confirm.open();
  await expect.poll(() => state.confirmed).toBe(1);
  await settle(page);
  await expect(page.locator('#isearch-modal'), "episode 2's search stays open").toBeVisible();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Grab sent');
});

test('a_picker_confirm_closes_the_search_it_was_opened_from', async ({ app, page }) => {
  const seriesId = await app.seed('episode_series', { anilist_id: 7308, title: 'Pack Here', episodes: 3 });
  const { confirm } = await pickerStandIns(page);
  await page.route('**/api/series/*/interactive-search/*', (route) =>
    route.fulfill({
      status: 200,
      contentType: 'text/html',
      body: `<button type="button" class="isearch-stub" data-result='${packResult}'
               onclick="grabInteractiveResult(1, this)">Grab</button>`,
    }),
  );
  await page.goto(`/series/${seriesId}`);
  await page.waitForLoadState('networkidle');
  await row(page, 1).locator('.btn-episode-isearch').click();
  await page.locator('#isearch-body .isearch-stub').click();
  await page.locator('#grab-picker-confirm').click();
  confirm.open();
  await expect(page.locator('#grab-picker-modal')).toBeHidden();
  await expect(page.locator('#isearch-modal')).toBeHidden();
});

// The Wanted page's search dialog, the same way.
test('a_late_picker_confirm_does_not_close_the_next_wanted_search', async ({ app, page }) => {
  const id = await app.seed('episode_series', { anilist_id: 7309, title: 'Wanted Pack', episodes: 3 });
  for (const episode of [1, 2, 3]) {
    await app.seed('episode_monitored', { series_id: id, episode, monitored: true });
  }
  const { confirm, state } = await pickerStandIns(page);
  await page.route(
    (url) => url.pathname.includes('/interactive-search'),
    (route) =>
      route.fulfill({
        status: 200,
        contentType: 'text/html',
        body: `<button type="button" data-wanted-grab-batch data-result='${packResult}'>Grab</button>`,
      }),
  );
  await page.goto('/wanted?tab=missing');
  await page.locator('[data-wanted-isearch]').first().click();
  await page.locator('#wanted-isearch-body [data-wanted-grab-batch]').click();
  await page.locator('#grab-picker-confirm').click();
  await expect(page.locator('#grab-picker-confirm')).toHaveText(/Sending/);
  await page.keyboard.press('Escape');
  await expect(page.locator('#grab-picker-modal')).toBeHidden();
  await page.keyboard.press('Escape');
  await expect(page.locator('#wanted-isearch-modal')).toBeHidden();
  await page.locator('[data-wanted-isearch]').first().click();
  await expect(page.locator('#wanted-isearch-body [data-wanted-grab-batch]')).toBeVisible();

  confirm.open();
  await expect.poll(() => state.confirmed).toBe(1);
  await settle(page);
  await expect(page.locator('#wanted-isearch-modal'), 'the search opened since stays open').toBeVisible();
});

// The library's bulk dialogs. A delete with files can run for minutes;
// its dialog can be closed and Set monitor mode opened meanwhile.
test('a_late_bulk_delete_does_not_close_the_monitor_dialog', async ({ app, page }) => {
  const one = await app.seed('series', { anilist_id: 7310, title: 'Alpha Show' });
  await app.seed('series', { anilist_id: 7311, title: 'Beta Show' });
  const held = gate();
  let answered = 0;
  await page.route('**/api/library/bulk/delete', async (route) => {
    await held.opened;
    // Refused, so the cards and the selection stay as they are.
    await route.fulfill({ json: { succeeded: [], failed: [{ series_id: one, reason: 'being imported right now' }] } });
    answered += 1;
  });
  await page.goto('/');
  await page.locator('#bulk-select-toggle').click();
  await page.locator(`#series-${one}`).click();
  await page.locator('#bulk-action-delete-btn').click();
  await page.locator('#bulk-delete-confirm-btn').click();
  await expect(page.locator('#bulk-delete-confirm-btn')).toHaveText(/Removing/);
  await page.keyboard.press('Escape');
  await expect(page.locator('#bulk-delete-modal')).toBeHidden();
  await page.locator('#bulk-action-monitor-btn').click();
  await expect(page.locator('#bulk-monitor-modal')).toBeVisible();

  held.open();
  await expect.poll(() => answered).toBe(1);
  await settle(page);
  await expect(page.locator('#bulk-monitor-modal'), 'the dialog opened since stays open').toBeVisible();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('being imported right now');
});

test('a_bulk_delete_closes_the_dialog_it_was_confirmed_in', async ({ app, page }) => {
  const one = await app.seed('series', { anilist_id: 7312, title: 'Alpha Show' });
  await app.seed('series', { anilist_id: 7313, title: 'Beta Show' });
  await page.route('**/api/library/bulk/delete', (route) =>
    route.fulfill({ json: { succeeded: [], failed: [{ series_id: one, reason: 'being imported right now' }] } }),
  );
  await page.goto('/');
  await page.locator('#bulk-select-toggle').click();
  await page.locator(`#series-${one}`).click();
  await page.locator('#bulk-action-delete-btn').click();
  await page.locator('#bulk-delete-confirm-btn').click();
  await expect(page.locator('#bulk-delete-modal')).toBeHidden();
  // Opened again, its button is the one for a new choice.
  await page.locator('#bulk-action-delete-btn').click();
  await expect(page.locator('#bulk-delete-confirm-btn')).toHaveText('Remove');
  await expect(page.locator('#bulk-delete-confirm-btn')).toBeEnabled();
});

// Add New's monitor dialog cannot be closed while its Add is on the way,
// but the page can be left and come back to, and the dialog opened for
// another series before the first add answers.
async function resultCard(page, id) {
  await expect
    .poll(() => exec(page, "return typeof confirmAddSeries === 'function';").catch(() => false), { timeout: 5000 })
    .toBe(true);
  await page.evaluate((id) => {
    const card = document.createElement('div');
    card.className = 'series-card add-result';
    card.dataset.entry = JSON.stringify({ id, title_romaji: 'Show ' + id, title_english: 'Show ' + id, format: 'TV' });
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.id = 'result-' + id;
    btn.className = 'add-result-cover';
    btn.textContent = 'Show ' + id;
    btn.setAttribute('onclick', `addSeries(${id}, this)`);
    card.appendChild(btn);
    document.getElementById('anilist-results').appendChild(card);
  }, id);
}

test('a_late_add_does_not_close_the_dialog_opened_for_another_series', async ({ page }) => {
  const held = gate();
  let answered = 0;
  await page.route('**/api/library/add', async (route) => {
    const id = route.request().postDataJSON().anilist_id;
    if (id === 501) await held.opened;
    await route.fulfill({ json: { ok: true, id, created: true } });
    answered += 1;
  });
  await page.goto('/');
  await clickSidebarLink(page, '/library/add', '/library/add');
  await resultCard(page, 501);
  await page.locator('#result-501').click();
  await page.locator('#monitor-confirm-btn').click();
  await expect(page.locator('#monitor-confirm-btn')).toHaveText(/Adding/);

  // Away and back, with the add still out.
  await page.goBack();
  await expect(page.locator('#library-page')).toBeVisible();
  await page.goForward();
  await expect(page.locator('#anilist-query')).toBeVisible();
  await resultCard(page, 502);
  await page.locator('#result-502').click();
  await expect(page.locator('#monitor-modal')).toBeVisible();
  await expect(page.locator('#monitor-series-title')).toHaveText('Show 502');

  held.open();
  await expect.poll(() => answered).toBe(1);
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Added to library');
  await settle(page);
  await expect(page.locator('#monitor-modal'), 'the dialog for the other series stays open').toBeVisible();
  // And it still adds the series it is open for.
  await page.locator('#monitor-confirm-btn').click();
  await expect(page.locator('#monitor-modal')).toBeHidden();
  expect(answered).toBe(2);
});

// Linking an account asks the provider before it answers. The dialog
// closed and the page left meanwhile: the answer is a toast, and the
// page showing by then is not loaded again under what was typed in it.
async function pasteAndLink(page) {
  await page.goto('/settings?tab=integrations');
  await exec(page, "openExternalAccountPasteModal('anilist'); return true;");
  const dialog = page.locator('#ext-accounts-paste-anilist');
  await dialog.locator('[data-ext-paste-value]').fill('token');
  await dialog.locator('[data-ext-paste-state]').fill('state');
  await dialog.locator('[data-ext-paste-submit]').click();
  return dialog;
}

test('a_link_answered_after_its_page_was_left_reloads_nothing', async ({ page }) => {
  const held = gate();
  await page.route('**/settings/oauth/anilist/submit', async (route) => {
    await held.opened;
    await route.fulfill({ json: { ok: true } });
  });
  const dialog = await pasteAndLink(page);
  await expect(dialog.locator('[data-ext-paste-submit]')).toHaveText(/Linking/);
  await page.keyboard.press('Escape');
  await clickSidebarLink(page, '/settings', '/settings');
  const field = page.locator('[name="rss_interval_minutes"]');
  await field.fill('77');

  held.open();
  await expect(page.locator('#ryokan-toast-stack')).toContainText('AniList account linked');
  await settle(page);
  await expect(field, 'the page was not loaded again').toHaveValue('77');
});

test('a_link_refused_after_its_dialog_was_opened_again_is_a_toast', async ({ page }) => {
  const held = gate();
  let answered = 0;
  await page.route('**/settings/oauth/anilist/submit', async (route) => {
    await held.opened;
    await route.fulfill({ status: 400, contentType: 'text/plain', body: 'AniList did not accept the token' });
    answered += 1;
  });
  const dialog = await pasteAndLink(page);
  await expect(dialog.locator('[data-ext-paste-submit]')).toHaveText(/Linking/);
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  // A new attempt, with nothing sent yet.
  await exec(page, "openExternalAccountPasteModal('anilist'); return true;");
  await expect(dialog.locator('[data-ext-paste-submit]')).toHaveText('Link');

  held.open();
  await expect.poll(() => answered).toBe(1);
  await expect(page.locator('#ryokan-toast-stack')).toContainText('AniList account not linked');
  await expect(dialog.locator('[data-ext-paste-error]'), 'nothing is written into the new attempt').toBeHidden();
  await expect(dialog.locator('[data-ext-paste-submit]')).toBeEnabled();
});

test('a_link_refused_in_its_dialog_says_so_there', async ({ page }) => {
  await page.route('**/settings/oauth/anilist/submit', (route) =>
    route.fulfill({ status: 400, contentType: 'text/plain', body: 'AniList did not accept the token' }),
  );
  const dialog = await pasteAndLink(page);
  await expect(dialog.locator('[data-ext-paste-error]')).toHaveText('AniList did not accept the token');
  await expect(dialog.locator('[data-ext-paste-submit]')).toHaveText('Link');
});
