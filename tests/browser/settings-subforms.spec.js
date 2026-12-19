// Phase 1 completion (per-tab settings subforms).
//
// Each Phase 1 split (General / Quality / Integrations) replaced the
// bulk `<form action="/settings">` that posted ALL three tabs' fields
// together with a per-tab `<form hx-post="/settings/<tab>">` that posts
// only its own tab's fields. The split's load-bearing invariants:
//
//   1. Persistence: saving from a tab's subform writes that tab's
//      fields to `config`.
//   2. In-place swap: htmx swaps the form region without a full page
//      navigation; the URL stays at `/settings?tab=<tab>` and the
//      "Settings saved." toast / alert renders in the swapped region.
//   3. Cross-tab isolation: saving from one tab doesn't clobber the
//      other two tabs' fields. This is the property the per-tab split
//      was supposed to give us; the legacy bulk form would submit empty
//      defaults for any field whose tab panel wasn't currently active,
//      which silently re-saved with empty values.
//
// Each test seeds a config row with distinct values across all three
// tabs, navigates to one tab, mutates one field, submits, and asserts
// all three properties.

import {
  test,
  expect,
  exec,
  assertHtmxHandledInPlace,
  assertHtmxLoaded,
  clickSidebarLink,
  waitUntilSubstring,
} from './harness.js';

// ─── Seeding ────────────────────────────────────────────────────────

// `app.seed('config_distinct')` writes a `config` row with distinct,
// non-default values for each tab's fields (`distinct_config()` in
// host.rs), so the post-save assertions can tell which fields changed
// and which got carried through. The choices are arbitrary but each one
// is different from the form-default empty / coerced value, so a
// regression that re-saves with the form's default (rather than the
// existing) value flips the field and the test fails loudly.

// `get_config` reads the row with `id = 1`; so does this. Booleans and
// integers come back as numbers.
async function getConfig(app) {
  const rows = await app.sql('SELECT * FROM config WHERE id = 1');
  expect(rows.length, 'config row').toBe(1);
  return rows[0];
}

/** Navigate to /settings?tab=<name>. */
async function openTab(page, tab) {
  await page.goto(`/settings?tab=${tab}`);
}

/**
 * Press the page toolbar's Save, which belongs to the tab's form by
 * its `form=` (the forms no longer end on a button of their own), and
 * wait for "Settings saved." to arrive in the swapped region (the hidden
 * element the toast is made from; there is no banner for a save). This
 * captures the swap-completion signal: without waiting, the test could
 * read the DB / DOM before htmx has swung the response into place.
 */
async function submitAndWaitForSave(page, regionSelector) {
  await exec(
    page,
    `
            const region = document.querySelector(arguments[0]);
            if (!region) throw new Error('region not found: ' + arguments[0]);
            const form = region.querySelector('form');
            if (!form || !form.id) throw new Error('no form with an id in ' + arguments[0]);
            const btn = document.querySelector('.page-toolbar button[type="submit"][form="' + form.id + '"]');
            if (!btn) throw new Error('no Save in the page toolbar for #' + form.id);
            btn.click();
            `,
    regionSelector,
  );
  await waitUntilSubstring(page, `${regionSelector} [data-ryokan-toast="success"]`, 'Settings saved', 5000);
}

// ─── General tab ────────────────────────────────────────────────────

test('general_save_persists_swaps_in_place_and_isolates_other_tabs', async ({ app, page }) => {
  await app.seed('config_distinct');

  await openTab(page, 'general');
  await assertHtmxLoaded(page);

  // Mutate: title_language native -> english. Verifies that the form's
  // coerce-on-save logic picks up the user's choice rather than just
  // re-saving the existing value.
  await exec(
    page,
    `
                const sel = document.getElementById('title_language');
                if (!sel) throw new Error('title_language select not found');
                sel.value = 'english';
                sel.dispatchEvent(new Event('change', { bubbles: true }));
                `,
  );

  await submitAndWaitForSave(page, '#settings-general-region');

  // (1) URL stayed at /settings?tab=general: no full-page navigation.
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=general`);

  // (2) DB persisted the new title_language.
  const cfg = await getConfig(app);
  expect(cfg.title_language, 'title_language should reflect the form mutation').toBe('english');

  // (3) Cross-tab isolation: Integrations + Quality fields stayed at
  //     their seeded values. This is the property the per-tab split was
  //     supposed to deliver.
  expect(cfg.jellyfin_url).toBe('http://seed-integrations.local:8096');
  expect(cfg.jellyfin_api_key).toBe('seed-jellyfin-key');
  expect(cfg.sonarr_enabled).toBe(1);
  expect(cfg.sonarr_api_key).toBe('seed-sonarr-key-0123456789');
  expect(cfg.preferred_groups).toBe('SeedGroup1, SeedGroup2');
  expect(cfg.strict_preferred_groups).toBe(1);
  expect(cfg.preferred_resolution).toBe('720');
  expect(cfg.cutoff_source).toBe('bluray_remux');
  expect(cfg.finished_series_quality).toBe('bd_only');
  expect(cfg.default_custom_query_tokens).toBe('seed query');
  expect(cfg.default_restrict_to_uploader).toBe('SeedUploader');
  expect(cfg.grab_preview_mode).toBe('never');
  expect(cfg.external_sync_interval_minutes).toBe(90);

  // Other General fields stayed at their seeded values too: only the
  // title_language mutation should land.
  expect(cfg.media_root).toBe('/srv/seed-media');
  expect(cfg.rss_enabled).toBe(0);
  expect(cfg.rss_interval_minutes).toBe(33);
  expect(cfg.disable_nyaa_rss).toBe(1);
});

// The title language is the saved setting and nothing else: not a copy
// the browser kept (Ryokan once wrote one whenever the select changed,
// saved or not, and preferred it), and a save shows on the next page
// without a reload, though a boosted navigation leaves <html> as it was.
test('title_language_is_the_saved_setting_on_every_page', async ({ app, page }) => {
  await app.seed('config_distinct'); // title_language = native
  const id = await app.seed('series', { anilist_id: 4242, title: 'Romaji Name' });
  await app.sql(
    "UPDATE series SET title_english = 'English Name', title_native = 'Native Name' WHERE id = ?",
    id,
  );
  const shown = page.locator('#library-grid .series-title').first();

  await page.goto('/');
  await page.evaluate(() => localStorage.setItem('titleLanguage', 'english'));
  await page.reload();
  await assertHtmxLoaded(page);
  await expect(page.locator('html')).toHaveAttribute('data-title-language', 'native');
  await expect(shown).toHaveText('Native Name', { useInnerText: true });

  await openTab(page, 'general');
  await assertHtmxLoaded(page);
  await page.locator('#title_language').selectOption('romaji');
  await submitAndWaitForSave(page, '#settings-general-region');
  expect((await getConfig(app)).title_language).toBe('romaji');

  await clickSidebarLink(page, '/', '/');
  await expect(page.locator('html')).toHaveAttribute('data-title-language', 'romaji');
  await expect(shown).toHaveText('Romaji Name', { useInnerText: true });
});

// ─── Quality tab ────────────────────────────────────────────────────

test('quality_save_persists_swaps_in_place_and_isolates_other_tabs', async ({ app, page }) => {
  await app.seed('config_distinct');

  await openTab(page, 'quality');
  await assertHtmxLoaded(page);

  // Mutate: preferred_resolution 720 -> 1080. (Preferred and cutoff are
  // seeded with distinct values so any cross-field bleeding in the
  // handler shows.)
  await exec(
    page,
    `
                const sel = document.getElementById('preferred_resolution');
                if (!sel) throw new Error('preferred_resolution select not found');
                sel.value = '1080';
                sel.dispatchEvent(new Event('change', { bubbles: true }));
                `,
  );

  await submitAndWaitForSave(page, '#settings-quality-region');

  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=quality`);

  const cfg = await getConfig(app);
  expect(cfg.preferred_resolution).toBe('1080');

  // Cross-tab isolation.
  expect(cfg.jellyfin_url).toBe('http://seed-integrations.local:8096');
  expect(cfg.sonarr_enabled).toBe(1);
  expect(cfg.grab_preview_mode).toBe('never');
  expect(cfg.external_sync_interval_minutes).toBe(90);
  expect(cfg.title_language).toBe('native');
  expect(cfg.media_root).toBe('/srv/seed-media');
  expect(cfg.rss_enabled).toBe(0);
  expect(cfg.post_processing_mode).toBe('copy');

  // Other Quality fields stayed at their seeded values: only the
  // preferred_resolution mutation should land.
  expect(cfg.preferred_groups).toBe('SeedGroup1, SeedGroup2');
  expect(cfg.blocked_groups).toBe('SeedBlocked');
  // #330: the checkbox renders checked from the row and posts back on.
  expect(cfg.strict_preferred_groups).toBe(1);
  expect(cfg.preferred_source).toBe('bluray');
  expect(cfg.cutoff_source).toBe('bluray_remux');
  expect(cfg.cutoff_resolution).toBe('1080');
  expect(cfg.finished_series_quality).toBe('bd_only');
  expect(cfg.prefer_subs).toBe(0);
  expect(cfg.upgrade_search_enabled).toBe(1);
  expect(cfg.seadex_enabled).toBe(1);
});

// ─── Integrations tab ───────────────────────────────────────────────

test('integrations_save_persists_swaps_in_place_and_isolates_other_tabs', async ({ app, page }) => {
  await app.seed('config_distinct');

  await openTab(page, 'integrations');
  await assertHtmxLoaded(page);

  // Mutate: jellyfin_url. Use a localhost-shaped value that will fail
  // the connection test (port 1 is reserved / unbound) so the
  // integrations side effect surfaces a failure notice in the toast.
  // That verifies the side effect fires without depending on a live
  // Jellyfin instance. A new address needs the key typed again: the
  // stored key is write-only and never sent to an address it wasn't
  // saved for.
  await exec(
    page,
    `
                const inp = document.getElementById('jellyfin_url');
                if (!inp) throw new Error('jellyfin_url input not found');
                inp.value = 'http://127.0.0.1:1';
                inp.dispatchEvent(new Event('input', { bubbles: true }));
                const key = document.getElementById('jellyfin_api_key');
                if (!key) throw new Error('jellyfin_api_key input not found');
                if (key.value !== '') throw new Error('the stored key rendered into the page');
                key.value = 'retyped-jellyfin-key';
                `,
  );

  await submitAndWaitForSave(page, '#settings-integrations-region');

  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=integrations`);

  const cfg = await getConfig(app);
  expect(cfg.jellyfin_url).toBe('http://127.0.0.1:1');

  // Cross-tab isolation.
  expect(cfg.preferred_resolution).toBe('720');
  expect(cfg.preferred_source).toBe('bluray');
  expect(cfg.finished_series_quality).toBe('bd_only');
  expect(cfg.default_custom_query_tokens).toBe('seed query');
  expect(cfg.title_language).toBe('native');
  expect(cfg.media_root).toBe('/srv/seed-media');
  expect(cfg.rss_enabled).toBe(0);
  expect(cfg.post_processing_mode).toBe('copy');

  // Integrations-tab side effect: the save went through, and the
  // failed Jellyfin connection is a warning that stays on the page (the
  // confirmation itself is a toast and nothing on the page). The
  // wait-for-save keyed on "Settings saved", so the answer is in.
  const alertResult = await exec(
    page,
    `
                const el = document.querySelector('#settings-integrations-region .alert-warn');
                return el ? (el.textContent || '') : '';
                `,
  );
  const alertText = typeof alertResult === 'string' ? alertResult : '';
  expect(
    alertText.toLowerCase(),
    `expected the Jellyfin connection failure as a warning on the page; got \`${alertText}\``,
  ).toContain('jellyfin connection failed');

  expect(cfg.jellyfin_api_key).toBe('retyped-jellyfin-key');
  // The files switch is drawn ticked from the row and posts back on.
  expect(cfg.write_nfo_files).toBe(1);
  // Other Integrations fields stayed at their seeded values.
  expect(cfg.sonarr_enabled).toBe(1);
  expect(cfg.sonarr_api_key).toBe('seed-sonarr-key-0123456789');
  expect(cfg.radarr_enabled).toBe(0);
  expect(cfg.radarr_api_key).toBe('seed-radarr-key-0123456789');
  expect(cfg.grab_preview_mode).toBe('never');
  expect(cfg.external_sync_interval_minutes).toBe(90);
});

// The Media Server card's switch for the files Ryokan writes for the
// server (NFOs, or Plex's match file) is one setting with two names.
// The server writes the row's name for the saved Type and each Type's
// name on its option; settings_form.js shows the picked one's. Then the
// box itself: unticked and saved it is stored off, the page that comes
// back shows it off, and a save of another section leaves it off (an
// unticked box posts nothing, which is what the stored value has to
// survive).
test('media_server_files_switch_is_named_for_the_type_and_saved', async ({ app, page }) => {
  await app.seed('config_distinct');
  expect((await getConfig(app)).write_nfo_files, 'on until somebody turns it off').toBe(1);

  await openTab(page, 'integrations');
  await assertHtmxLoaded(page);
  const row = page.locator('label.setting-row', { has: page.locator('#write_nfo_files') });
  const name = row.locator('.setting-row-title');
  await expect(name).toHaveText('Write NFO files');
  await expect(page.locator('#write_nfo_files')).toBeChecked();

  const pick = (kind) =>
    exec(
      page,
      `
                const sel = document.getElementById('media_server_kind');
                sel.value = arguments[0];
                sel.dispatchEvent(new Event('change', { bubbles: true }));
                `,
      kind,
    );
  await pick('plex');
  await expect(name).toHaveText('Write Plex match files');
  await pick('emby');
  await expect(name).toHaveText('Write NFO files');
  await pick('plex');

  // The connection is not the test's subject: blank, so the save tries
  // no server.
  await exec(
    page,
    `
                const url = document.getElementById('jellyfin_url');
                url.value = '';
                url.dispatchEvent(new Event('input', { bubbles: true }));
                `,
  );
  await page.locator('#write_nfo_files').uncheck();
  await submitAndWaitForSave(page, '#settings-integrations-region');
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=integrations`);

  let cfg = await getConfig(app);
  expect(cfg.write_nfo_files).toBe(0);
  expect(cfg.media_server_kind).toBe('plex');
  // The form the save answered with: named for the saved Type by the
  // server, the box as stored.
  await expect(name).toHaveText('Write Plex match files');
  await expect(page.locator('#write_nfo_files')).not.toBeChecked();

  // Another section's save does not carry the box and keeps it.
  await openTab(page, 'general');
  await exec(
    page,
    `
                const sel = document.getElementById('title_language');
                sel.value = 'english';
                sel.dispatchEvent(new Event('change', { bubbles: true }));
                `,
  );
  await submitAndWaitForSave(page, '#settings-general-region');
  cfg = await getConfig(app);
  expect(cfg.title_language).toBe('english');
  expect(cfg.write_nfo_files).toBe(0);

  // Ticked again and saved, it is back on.
  await openTab(page, 'integrations');
  await expect(name).toHaveText('Write Plex match files');
  await page.locator('#write_nfo_files').check();
  await submitAndWaitForSave(page, '#settings-integrations-region');
  expect((await getConfig(app)).write_nfo_files).toBe(1);
});

// ─── Form-shape regression guards ───────────────────────────────────

// Regression guard: each tab's subform must POST to `/settings/<tab>`,
// not the legacy `/settings` bulk handler. A typo in the partial (e.g.
// `hx-post="/settings"` instead of `hx-post="/settings/general"`) would
// silently route through the legacy bulk handler, which still works
// thanks to the field-by-field `tab` checks but defeats the per-tab
// split's whole point. Pin the wire-up.
test('each_subform_targets_its_dedicated_endpoint', async ({ app, page }) => {
  await app.seed('config_distinct');

  for (const tab of ['integrations', 'quality', 'general']) {
    await openTab(page, tab);
    const region = `#settings-${tab}-region`;
    const actionAttrs = await exec(
      page,
      `
                    const region = document.querySelector(arguments[0]);
                    if (!region) return null;
                    const form = region.querySelector('form');
                    if (!form) return null;
                    return {
                        action: form.getAttribute('action') || '',
                        hxPost: form.getAttribute('hx-post') || '',
                    };
                    `,
      region,
    );

    const want = `/settings/${tab}`;
    const action = typeof actionAttrs?.action === 'string' ? actionAttrs.action : '';
    const hxPost = typeof actionAttrs?.hxPost === 'string' ? actionAttrs.hxPost : '';
    if (action !== want) {
      throw new Error(
        `tab=${tab}: form action \`${action}\` != expected \`${want}\`: ` +
          'subform is wired to the wrong endpoint',
      );
    }
    if (hxPost !== want) {
      throw new Error(
        `tab=${tab}: form hx-post \`${hxPost}\` != expected \`${want}\`: ` +
          "subform's HTMX target is wrong",
      );
    }
  }
});
