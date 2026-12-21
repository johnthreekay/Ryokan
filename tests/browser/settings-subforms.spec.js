// Per-tab Settings forms (General, Quality, Integrations), each posting
// only its own fields to `/settings/<tab>`. Each test changes one field
// and checks that it is saved, that the region swaps in place, and that
// the other tabs' fields keep their seeded values (a bulk form re-saves
// fields it doesn't show as empty).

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

// `app.seed('config_distinct')` (`distinct_config()` in host.rs) writes a
// value different from each field's form default, so a save that falls
// back to the default flips the field.

// The row `get_config` reads. Booleans come back as numbers.
async function getConfig(app) {
  const rows = await app.sql('SELECT * FROM config WHERE id = 1');
  expect(rows.length, 'config row').toBe(1);
  return rows[0];
}

async function openTab(page, tab) {
  await page.goto(`/settings?tab=${tab}`);
}

/**
 * Press the toolbar's Save (tied to the tab's form by `form=`) and wait
 * for "Settings saved." in the swapped region's hidden toast source, so
 * nothing is read before the swap lands.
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

  // title_language: native -> english.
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

  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=general`);

  const cfg = await getConfig(app);
  expect(cfg.title_language, 'title_language should reflect the form mutation').toBe('english');

  // Other tabs untouched.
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

  // Other General fields untouched.
  expect(cfg.media_root).toBe('/srv/seed-media');
  expect(cfg.rss_enabled).toBe(0);
  expect(cfg.rss_interval_minutes).toBe(33);
  expect(cfg.disable_nyaa_rss).toBe(1);
});

// The title language is the saved setting, never a copy in localStorage,
// and a save shows on the next boosted page although boost leaves <html>
// as it was.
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

  // preferred_resolution: 720 -> 1080 (cutoff is seeded apart, so
  // bleeding between the two shows).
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

  // Other Quality fields untouched.
  expect(cfg.preferred_groups).toBe('SeedGroup1, SeedGroup2');
  expect(cfg.blocked_groups).toBe('SeedBlocked');
  // The checkbox renders checked from the row and posts back on.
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

  // Port 1 has nothing listening, so the save's connection check fails
  // and shows its warning with no live server. A new address needs the
  // key typed again: the stored key is never sent to an address it wasn't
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

  // The failed connection is a warning that stays on the page.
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
  // Other Integrations fields untouched.
  expect(cfg.sonarr_enabled).toBe(1);
  expect(cfg.sonarr_api_key).toBe('seed-sonarr-key-0123456789');
  expect(cfg.radarr_enabled).toBe(0);
  expect(cfg.radarr_api_key).toBe('seed-radarr-key-0123456789');
  expect(cfg.grab_preview_mode).toBe('never');
  expect(cfg.external_sync_interval_minutes).toBe(90);
});

// The Media Server files switch is one setting named per Type (NFOs, or
// Plex match files); settings_form.js shows the picked Type's name. Saved
// off it stays off, including through another section's save (an unticked
// box posts nothing).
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

  // Blank URL, so the save tries no server.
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
  // The returned form is named for the saved Type by the server.
  await expect(name).toHaveText('Write Plex match files');
  await expect(page.locator('#write_nfo_files')).not.toBeChecked();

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

  await openTab(page, 'integrations');
  await expect(name).toHaveText('Write Plex match files');
  await page.locator('#write_nfo_files').check();
  await submitAndWaitForSave(page, '#settings-integrations-region');
  expect((await getConfig(app)).write_nfo_files).toBe(1);
});

// ─── Form-shape regression guards ───────────────────────────────────

// Each form posts to `/settings/<tab>`. A typo pointing at the legacy bulk
// `/settings` handler would still save, so nothing else would notice.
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
