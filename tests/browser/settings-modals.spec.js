// The Settings dialogs whose forms are fetched and rewired by script
// (`openIndexerEditModal` calls `htmx.ajax`): a JS typo or a missing data
// attribute breaks them while handler tests pass. Checks of server-rendered
// output alone belong in `tests/htmx_settings_modal_handlers.rs`.

import http from 'node:http';

import { test, expect, exec, assertHtmxLoaded } from './harness.js';

// Clicking an indexer card loads its edit form into the modal, filled with
// the row's values rather than a blank shell.
test('indexer_edit_modal_loads_populated_form', async ({ app, page }) => {
  const indexerId = await app.seed('indexer', { name: 'Test Indexer Alpha', api_key: 'k' });

  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);

  // The whole card body is the click target (`data-indexer-id`).
  const cardBody = page.locator(`[data-indexer-id="${indexerId}"]`).first();
  await cardBody.waitFor({ state: 'attached', timeout: 5000 });
  await cardBody.click();

  // Modal body should populate with the indexer's name pre-filled.
  const nameInput = page.locator('#indexer-modal-body input[name="name"]').first();
  await nameInput.waitFor({ state: 'attached', timeout: 5000 });
  const nameValue = await nameInput.evaluate((el) => el.value);
  expect(
    nameValue,
    'edit modal must populate Name from the indexer row, not render blank',
  ).toBe('Test Indexer Alpha');
});

// A stale id's edit form answers 200 with an inline error, and the
// `htmx.ajax` call actually swaps it into `#indexer-modal-body` instead of
// leaving the modal unchanged. The handler tests pin the response; this
// pins the swap and the target id.
test('indexer_edit_modal_stale_id_renders_error_partial', async ({ app, page }) => {
  await app.seed('indexer', { name: 'Real Indexer', api_key: 'k' });

  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);

  // As if the card was deleted in another tab before the click landed.
  const opened = await exec(
    page,
    `
            if (typeof window.openIndexerEditModal !== 'function') {
                return {ok:false, err:'openIndexerEditModal missing — settings.js not loaded'};
            }
            window.openIndexerEditModal(99999, 'Stale Indexer');
            return {ok:true};
            `,
  );
  expect(
    opened?.ok,
    `openIndexerEditModal entry-point must exist; got: ${JSON.stringify(opened)}`,
  ).toBe(true);

  const modalBody = page.locator('#indexer-modal-body');
  await modalBody.waitFor({ state: 'attached', timeout: 5000 });
  // The htmx.ajax round trip is async: poll, don't read once.
  await expect
    .poll(() => modalBody.innerText().catch(() => ''), {
      timeout: 2000,
      intervals: [100],
      message:
        'stale-id edit-form must render the inline error partial; modal body never showed ' +
        'the expected error string',
    })
    .toContain('no longer exists');
});

// The indexer form's Download Client dropdown offers only clients of the
// indexer's protocol (the handler also refuses a mismatch on save). The
// filter must be wired when the fetched form arrives, not at page load,
// where it silently binds to nothing.
test('indexer_form_offers_only_clients_of_its_protocol', async ({ app, page }) => {
  const clientId = await app.seed('download_client', { name: 'Torrent Box', is_default: true });

  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);
  await exec(page, 'openIndexerAddModal();');

  const kind = page.locator('#indexer-modal-body select[name="kind"]');
  const clients = page.locator('#indexer-modal-body select[name="download_client_id"]');
  const option = clients.locator(`option[value="${clientId}"]`);
  await kind.waitFor({ state: 'attached', timeout: 5000 });
  const state = () => option.evaluate((el) => ({ disabled: el.disabled, hidden: el.hidden }));

  // Torznab (the default kind) can pin to the torrent client.
  await expect(kind).toHaveValue('torznab');
  expect(await state(), 'a torrent client is offered to a torznab indexer').toEqual({
    disabled: false,
    hidden: false,
  });
  await clients.selectOption(String(clientId));

  // Newznab: the torrent client is gone and the pin falls back to default.
  await kind.selectOption('newznab');
  expect(await state(), 'a torrent client is not offered to a newznab indexer').toEqual({
    disabled: true,
    hidden: true,
  });
  await expect(clients).toHaveValue('');

  // And back.
  await kind.selectOption('torznab');
  expect(await state(), 'offered again once the indexer is torznab').toEqual({
    disabled: false,
    hidden: false,
  });
});

// The download client form changes shape with its Kind (SABnzbd: API key,
// no username; Deluge: password, no username). On a Kind change
// settings.js rewrites labels and hints from `data-` attributes on the
// picked option; the handler holds the only copy of that text.
test('download_client_form_follows_its_kind', async ({ page }) => {
  await page.goto('/settings?tab=downloads');
  await assertHtmxLoaded(page);
  await exec(page, 'openDcAddModal();');

  const form = page.locator('#dc-modal-body form');
  const kind = form.locator('select[name="kind"]');
  await kind.waitFor({ state: 'attached', timeout: 5000 });
  const secretLabel = form.locator('[data-dc-password-label]');
  const secret = form.locator('[data-dc-password-input]');
  const username = form.locator('[data-dc-username-group]');

  // As rendered: a qBittorrent form.
  await expect(kind).toHaveValue('qbittorrent');
  await expect(secretLabel).toHaveText('Password');
  await expect(secret).toHaveAttribute('type', 'password');
  await expect(username).toBeVisible();
  // Two boxes are SABnzbd's alone. Hidden, they stay ticked and are saved so.
  const removeFailed = form.locator('input[name="remove_failed"]');
  const removeMisgrabs = form.locator('input[name="remove_misgrabs"]');
  for (const box of [removeFailed, removeMisgrabs]) {
    await expect(box).toBeHidden();
    await expect(box).toBeChecked();
  }
  await expect(form.locator('[data-dc-label-label]')).toHaveText('Category');
  // An empty hint takes no room. Checked by `display`: Playwright counts
  // an empty inline element as hidden whatever the stylesheet says.
  await expect(form.locator('[data-dc-url-hint]')).toHaveCSS('display', 'none');
  await expect(form.locator('[data-dc-password-hint]')).toHaveCSS('display', 'none');
  await expect(form.locator('[data-dc-label-hint]')).toContainText('every torrent in qBittorrent');

  // SABnzbd: an API key typed in the open, no username. "undefined"
  // here means an attribute the script reads is not rendered.
  await kind.selectOption('sabnzbd');
  await expect(secretLabel).toHaveText('API key');
  await expect(secret).toHaveAttribute('type', 'text');
  await expect(username).toBeHidden();
  await expect(removeFailed).toBeVisible();
  await expect(removeMisgrabs).toBeVisible();
  await expect(form.locator('[data-dc-url-hint]')).toContainText('SABnzbd');
  await expect(form.locator('[data-dc-password-hint]')).toContainText('Security');
  await expect(form).not.toContainText('undefined');

  // Deluge: a password again, still no username, and a Label.
  await kind.selectOption('deluge');
  await expect(removeFailed).toBeHidden();
  await expect(secretLabel).toHaveText('Password');
  await expect(secret).toHaveAttribute('type', 'password');
  await expect(username).toBeHidden();
  await expect(form.locator('[data-dc-label-label]')).toHaveText('Label');
  await expect(form.locator('[data-dc-url-input]')).toHaveAttribute(
    'placeholder',
    'http://localhost:8112',
  );

  // And back to where it started.
  await kind.selectOption('qbittorrent');
  await expect(username).toBeVisible();
  await expect(form.locator('[data-dc-label-label]')).toHaveText('Category');
  await expect(form.locator('[data-dc-password-hint]')).toHaveCSS('display', 'none');
  await expect(form).not.toContainText('undefined');
});

// These dialogs use Settings card rows: name and description left, control
// right, for fields and tick boxes alike. On a phone the name goes over
// the field.
test('provider_dialogs_are_rows', async ({ page }) => {
  const rows = () =>
    page.evaluate(() => {
      const body = document.querySelector('#dc-modal-body .modal-body');
      const box = (el) => el.getBoundingClientRect();
      const fields = [...body.querySelectorAll('.form-group')].filter((g) => box(g).height > 0);
      const ticks = [...body.querySelectorAll('.setting-row')].filter((row) => box(row).height > 0);
      return {
        fields: fields.map((group) => {
          const label = box(group.querySelector('label'));
          const control = box(group.querySelector('input, select, .field-with-actions'));
          return {
            beside: label.right <= control.left && Math.abs(label.top - control.top) < 16,
            over: label.bottom <= control.top && Math.abs(label.left - control.left) < 1,
            controlRight: Math.round(control.right),
          };
        }),
        // A tick box stands at the right edge on its name's line.
        ticks: ticks.map((row) => {
          const name = box(row.querySelector('.setting-row-title'));
          const tick = box(row.querySelector('input'));
          return { beside: name.right <= tick.left && tick.top < name.bottom, right: Math.round(tick.right) };
        }),
        edge: Math.round(box(body).right - parseFloat(getComputedStyle(body).paddingRight)),
        capitals: getComputedStyle(body.querySelector('.form-group label')).textTransform,
      };
    });

  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/settings?tab=downloads');
  await assertHtmxLoaded(page);
  await exec(page, 'openDcAddModal();');
  await page.locator('#dc-modal-body select[name="kind"]').waitFor({ state: 'visible', timeout: 5000 });

  const wide = await rows();
  expect(wide.fields.length, 'every field of the form').toBeGreaterThanOrEqual(7);
  expect(wide.ticks.length).toBe(3);
  expect(wide.fields.every((f) => f.beside), 'each name stands beside its field').toBe(true);
  expect(wide.ticks.every((t) => t.beside), 'each tick box is on its name\'s line').toBe(true);
  // One right edge for every control, the dialog's.
  expect(new Set([...wide.fields.map((f) => f.controlRight), ...wide.ticks.map((t) => t.right)])).toEqual(
    new Set([wide.edge]),
  );
  // A name is written as it is, not as a caption in capitals.
  expect(wide.capitals).toBe('none');

  // SABnzbd's form has two more, and they line up with the others.
  await page.locator('#dc-modal-body select[name="kind"]').selectOption('sabnzbd');
  const usenet = await rows();
  expect(usenet.ticks.length).toBe(5);
  expect(usenet.ticks.every((t) => t.beside && t.right === usenet.edge)).toBe(true);

  await page.setViewportSize({ width: 375, height: 800 });
  const narrow = await rows();
  expect(narrow.fields.every((f) => f.over), 'on a phone each name goes over its field').toBe(true);
  expect(narrow.ticks.every((t) => t.beside), 'a tick box stays beside its name').toBe(true);
});

// A qBittorrent that answers Test. `limits` are its seeding limits.
async function fakeQbittorrent(limits) {
  const answers = {
    '/api/v2/auth/login': 'Ok.',
    '/api/v2/app/version': 'v5.3.0',
    '/api/v2/app/preferences': JSON.stringify(limits),
  };
  const server = http.createServer((request, response) => {
    const answer = answers[request.url];
    response.writeHead(answer ? 200 : 404).end(answer || '');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { url: `http://127.0.0.1:${server.address().port}`, close: () => server.close() };
}

// A Test answer that asks for a setting to be changed is 40 words long: it
// stays until it is closed or the form is tested again, whole at the foot of a
// full sidebar. A plain answer goes by itself.
test('a_client_test_warning_stays_and_is_whole', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.clock.install();
  await page.goto('/settings?tab=downloads');
  await assertHtmxLoaded(page);
  await exec(page, 'openDcAddModal();');
  const form = page.locator('#dc-modal-body form');
  const toast = page.locator('#ryokan-toast-stack .ryokan-toast');
  const press = async (qbit) => {
    await form.locator('input[name="url"]').fill(qbit.url);
    await page.locator('#dc-modal').getByRole('button', { name: 'Test', exact: true }).click();
    await expect(toast.locator('.ryokan-toast-body')).toContainText('Connected: v5.3.0');
  };

  const removes = await fakeQbittorrent({ max_ratio_enabled: true, max_ratio: 0, max_ratio_act: 3 });
  const stops = await fakeQbittorrent({ max_ratio_enabled: true, max_ratio: 0, max_ratio_act: 0 });
  try {
    await press(removes);
    await expect(toast).toContainText('set it to stop them instead.');
    await expect(toast).toHaveClass(/ryokan-toast-warn/);
    await page.clock.fastForward(60_000);
    await expect(toast).toBeVisible();
    const seen = await page.evaluate(() => {
      const stack = document.getElementById('ryokan-toast-stack');
      const card = stack.querySelector('.ryokan-toast').getBoundingClientRect();
      return {
        above: stack.getBoundingClientRect().top - card.top,
        below: card.bottom - window.innerHeight,
        cut: stack.classList.contains('is-cut') && stack.scrollHeight > stack.clientHeight + 1,
      };
    });
    expect(seen.above, 'the card starts inside the stack').toBeLessThanOrEqual(0);
    expect(seen.below, 'and ends inside the window').toBeLessThanOrEqual(0);
    expect(seen.cut).toBe(false);
    // The same answer is counted, another one takes its place.
    await press(removes);
    await expect(toast.locator('.ryokan-toast-count')).toBeVisible();
    await press(stops);
    await page.clock.fastForward(1_000);
    await expect(toast).toHaveCount(1);
    await expect(toast).toHaveClass(/ryokan-toast-success/);
    await page.clock.fastForward(5_000);
    await expect(toast).toHaveCount(0);
  } finally {
    removes.close();
    stops.close();
  }
});

// The dialog brings a new form each time it opens, and an error stays until it
// is closed: an indexer's old answer stood beside its new one.
test('an_indexer_tested_again_after_reopening_shows_one_answer', async ({ app, page }) => {
  const alpha = await app.seed('indexer', { name: 'Alpha', api_key: 'k' });
  const beta = await app.seed('indexer', { name: 'Beta', api_key: 'k' });
  let answer;
  await page.route('**/api/indexers/test', (route) =>
    route.fulfill({
      status: 200,
      headers: { 'HX-Trigger': JSON.stringify({ 'ryokan-indexer-test-result': answer }) },
      body: '',
    }),
  );
  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);
  const testIt = async (id, ok, message) => {
    answer = { ok, message };
    await page.locator(`[data-indexer-id="${id}"]`).first().click();
    const dialog = page.locator('#indexer-modal');
    await expect(dialog.locator('input[name="id"]')).toHaveValue(String(id));
    await dialog.getByRole('button', { name: 'Test', exact: true }).click();
    await expect(page.locator('#ryokan-toast-stack')).toContainText(message);
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toBeHidden();
  };
  const toasts = page.locator('#ryokan-toast-stack .ryokan-toast');
  await testIt(alpha, false, 'Alpha refused the key.');
  await testIt(alpha, false, 'Alpha did not answer.');
  await expect(toasts).toHaveCount(1);
  // Another indexer's answer is its own.
  await testIt(beta, false, 'Beta did not answer.');
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Alpha did not answer.');
  await testIt(alpha, true, 'Alpha answered.');
  await expect(page.locator('#ryokan-toast-stack')).not.toContainText('Alpha did not answer.');
  await expect(page.locator('#ryokan-toast-stack')).toContainText('Beta did not answer.');
});

// Toasts stand at the docked sidebar's foot, over a dialog. In a window too
// narrow for a centered dialog to clear the sidebar, they covered its Test.
test('a_dialog_keeps_clear_of_the_toasts', async ({ page }) => {
  await page.goto('/settings?tab=downloads');
  await assertHtmxLoaded(page);
  await exec(page, 'openDcAddModal();');
  await page.locator('#dc-modal-body form').waitFor();
  await exec(
    page,
    `for (const n of [1, 2]) {
       window.ryokanToast({ kind: 'error', title: 'Connection failed ' + n, body: 'No answer', log: false });
     }`,
  );
  const toasts = page.locator('#ryokan-toast-stack');
  await expect(toasts.locator('.ryokan-toast')).toHaveCount(2);
  for (const width of [901, 1000, 1100, 1280, 1600]) {
    await page.setViewportSize({ width, height: 800 });
    const [dialog, backdrop, stack] = await Promise.all(
      ['#dc-modal .modal', '#dc-modal', '#ryokan-toast-stack'].map((s) => page.locator(s).boundingBox()),
    );
    expect(dialog.x, `${width}`).toBeGreaterThanOrEqual(stack.x + stack.width);
    expect(dialog.x + dialog.width, `${width}`).toBeLessThan(backdrop.width - 23);
    if (width === 1600) {
      expect(dialog.x + dialog.width / 2, 'centered where there is room').toBeCloseTo(backdrop.width / 2, 0);
    }
  }
});

// The indexer form by type: the API key hint and URL placeholder follow
// it, and torrent-only fields (seeders, seed time, private tracker) show
// for torznab alone.
test('indexer_form_copy_follows_its_kind', async ({ page }) => {
  await page.goto('/settings?tab=indexers');
  await assertHtmxLoaded(page);
  await exec(page, 'openIndexerAddModal();');

  const form = page.locator('#indexer-modal-body form');
  const kind = form.locator('select[name="kind"]');
  await kind.waitFor({ state: 'attached', timeout: 5000 });
  const hint = form.locator('[data-indexer-api-key-hint]');
  const url = form.locator('[data-indexer-url-input]');

  const torrentOnly = form.locator('[data-indexer-torrent-only]');
  const seeders = form.locator('input[name="min_seeders"]');

  await expect(kind).toHaveValue('torznab');
  await expect(kind.locator('option')).toHaveText(['Torznab', 'Newznab']);
  await expect(hint).toContainText('Jackett');
  await expect(url).toHaveAttribute('placeholder', 'https://prowlarr.local/{N}/api');
  await expect(torrentOnly).toHaveCount(4);
  await expect(seeders).toBeVisible();
  await expect(form.locator('input[name="is_private_tracker"]')).toBeVisible();
  await expect(form.locator('input[name="whole_torrents"]')).toBeVisible();

  await kind.selectOption('newznab');
  await expect(hint).toContainText('its address');
  await expect(url).toHaveAttribute('placeholder', 'https://nzb.indexer.example/api');
  for (const name of [
    'min_seeders', 'seed_ratio', 'seed_time_minutes', 'is_private_tracker', 'whole_torrents',
  ]) {
    await expect(form.locator(`input[name="${name}"]`), `${name} is a torrent's`).toBeHidden();
  }
  // What stays is what a usenet indexer has too.
  await expect(form.locator('input[name="priority"]')).toBeVisible();
  await expect(form.locator('input[name="rss_enabled"]')).toBeVisible();

  await kind.selectOption('torznab');
  await expect(hint).toContainText('Jackett');
  await expect(url).toHaveAttribute('placeholder', 'https://prowlarr.local/{N}/api');
  await expect(seeders).toBeVisible();
});
