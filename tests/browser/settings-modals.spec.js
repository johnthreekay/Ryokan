// The indexer Edit-card -> modal flow. That flow is JS-driven
// (`openIndexerEditModal` calls `htmx.ajax`), so the browser layer adds
// value: a typo in the JS, a missing data attribute on the card, or htmx
// itself failing to load would all break this in production but pass at
// the handler layer.
//
// The two non-JS-interactive checks that were here (indexer Test
// endpoint HX-Trigger header + DC add-form data-first-* attributes)
// moved to `tests/htmx_settings_modal_handlers.rs` since they validate
// server-rendered output and don't benefit from a real browser. The
// browser variants were observably flaky against geckodriver (in-page
// `fetch` and `goto`-then-`source` both intermittently returned empty
// bodies under parallel test execution); the handler-direct variant is
// deterministic.

import { test, expect, exec, assertHtmxLoaded } from './harness.js';

// Clicking the Edit button on an indexer card fires an
// `hx-get="/settings/indexers/{id}/edit-form"` that swaps the modal
// body. The handler must return a populated form (Name, URL, API Key,
// Priority, etc.) bound to the row's existing values, not a blank
// shell. Pin the wire shape so a regex-replace refactor of the partial
// doesn't silently nullify the populated values.
test('indexer_edit_modal_loads_populated_form', async ({ app, page }) => {
  const indexerId = await app.seed('indexer', { name: 'Test Indexer Alpha', api_key: 'k' });

  await page.goto('/settings?tab=indexers');
  // The Rust original computed this and threw the result away
  // (`let _ =`). Enforced here: the card click below goes through
  // `htmx.ajax`, so the test cannot pass without htmx anyway.
  await assertHtmxLoaded(page);

  // Click the indexer card body: the whole card is a click target
  // (`role="button"` on the body div with `data-indexer-id`), and
  // `openIndexerEditModal` fetches the edit-form partial via `htmx.ajax`
  // into `#indexer-modal-body`.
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

// A stale-id edit-form fetch must render the inline modal-error
// partial, NOT silently leave the modal body unchanged. Pins the
// browser-side observable behavior of the "always-200 with error
// rendered inline" pattern shipped in PR `0b1757c`.
//
// Why browser-driven: handler-level tests (in
// `tests/htmx_settings_modal_handlers.rs`) already pin the response
// wire shape (200 + error string in body). The browser test adds value
// by verifying that:
//   1. the JS-driven `htmx.ajax()` call from `openIndexerEditModal`
//      actually swaps the response into `#indexer-modal-body` (htmx 2.x's
//      default policy skips the swap on non-2xx: a future regression that
//      puts the handler back to 404 would surface here as "modal body
//      unchanged" while the handler test passes if it checks only the
//      wire shape on 200).
//   2. the swap target id (`#indexer-modal-body`) actually exists in the
//      rendered settings page; a typo in either side would break the
//      test deterministically.
test('indexer_edit_modal_stale_id_renders_error_partial', async ({ app, page }) => {
  // Seed a real indexer so the page has something to render; the
  // stale-id modal trigger uses a hardcoded 99999 below.
  await app.seed('indexer', { name: 'Real Indexer', api_key: 'k' });

  await page.goto('/settings?tab=indexers');
  // Enforced, as above.
  await assertHtmxLoaded(page);

  // Bypass the card click and JS-trigger the edit-modal opener directly
  // with a known-stale id (99999). Functionally equivalent to the user
  // clicking Edit on a card that was deleted in another tab before their
  // click landed: the row no longer exists.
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

  // Wait for the modal body to populate with the error partial. The
  // error blurb's copy comes from the handler in
  // `src/handlers/settings/indexers.rs`; the first sentence is the
  // load-bearing user-visible string we pin.
  const modalBody = page.locator('#indexer-modal-body');
  await modalBody.waitFor({ state: 'attached', timeout: 5000 });
  // Poll the body's text until the error blurb arrives: the htmx.ajax()
  // round trip is async and the test must not race against it. The
  // original polled 20 times, 100 ms apart.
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

// The Download Client dropdown in the indexer form offers only clients
// of the indexer's protocol: a newznab indexer cannot be pinned to a
// torrent client. The handler refuses a mismatch on save anyway; the
// filter in settings.js is there so the doomed option cannot be picked.
//
// It has to be wired when the form arrives in the dialog, since the
// form is fetched on demand. It used to be wired once at page load, to
// forms that were no longer on the page, and so did nothing at all,
// with no error anywhere. Only a browser shows whether it runs.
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

  // A torznab indexer (the form's default kind) can use the torrent
  // client, and pin to it.
  await expect(kind).toHaveValue('torznab');
  expect(await state(), 'a torrent client is offered to a torznab indexer').toEqual({
    disabled: false,
    hidden: false,
  });
  await clients.selectOption(String(clientId));

  // Switch to newznab: the torrent client is no longer offered, and
  // the pin to it falls back to the default.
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

// The download client form changes shape with its Kind: SABnzbd takes
// an API key and no username, Deluge a password and no username, and
// the names and hints of the fields follow. The form arrives rendered
// for its kind; when the user picks another one, settings.js rewrites
// it from `data-` attributes the server put on the picked option.
// There is one copy of that text, in the handler. The script used to
// hold a second one, so the handler tests cannot show that the two
// agree on screen; this does.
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
  // No torrent client reports a download as failed, so the box for it
  // is SABnzbd's alone. It is ticked all the same, and saved so.
  const removeFailed = form.locator('input[name="remove_failed"]');
  await expect(removeFailed).toBeHidden();
  await expect(removeFailed).toBeChecked();
  await expect(form.locator('[data-dc-label-label]')).toHaveText('Category');
  // A field whose name says it all has no line under it: qBittorrent's
  // URL and password have nothing to add, and an empty hint takes no
  // room (it used to be a sentence under every field).
  // (`display`, since an empty inline element counts as hidden to
  // Playwright whatever the stylesheet says.)
  await expect(form.locator('[data-dc-url-hint]')).toHaveCSS('display', 'none');
  await expect(form.locator('[data-dc-password-hint]')).toHaveCSS('display', 'none');
  await expect(form.locator('[data-dc-label-hint]')).toContainText('every torrent in qBittorrent');

  // SABnzbd: the secret is an API key, typed in the open, and there is
  // no username. The words come from the option, so "undefined" here
  // would mean an attribute the script reads is not being rendered.
  await kind.selectOption('sabnzbd');
  await expect(secretLabel).toHaveText('API key');
  await expect(secret).toHaveAttribute('type', 'text');
  await expect(username).toBeHidden();
  await expect(removeFailed).toBeVisible();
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

// These dialogs are rows, as a Settings card is: the name with its
// description under it at the left, the control at the right, one
// shape for a field and a tick box alike. They were a caption over a
// full-width field, two side by side where they were short, then tick
// box rows. A phone's sheet has no room beside a field, so there the
// name goes over it.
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

  // SABnzbd's form has one more, and it lines up with the others.
  await page.locator('#dc-modal-body select[name="kind"]').selectOption('sabnzbd');
  const usenet = await rows();
  expect(usenet.ticks.length).toBe(4);
  expect(usenet.ticks.every((t) => t.beside && t.right === usenet.edge)).toBe(true);

  await page.setViewportSize({ width: 375, height: 800 });
  const narrow = await rows();
  expect(narrow.fields.every((f) => f.over), 'on a phone each name goes over its field').toBe(true);
  expect(narrow.ticks.every((t) => t.beside), 'a tick box stays beside its name').toBe(true);
});

// The same for the indexer form's two types: the API key's hint says
// where each keeps its key, the URL placeholder follows, and what only
// means something for a torrent (seeders, how long to seed, a private
// tracker) is shown for torznab alone.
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

  await kind.selectOption('newznab');
  await expect(hint).toContainText('its address');
  await expect(url).toHaveAttribute('placeholder', 'https://nzb.indexer.example/api');
  for (const name of ['min_seeders', 'seed_ratio', 'seed_time_minutes', 'is_private_tracker']) {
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
