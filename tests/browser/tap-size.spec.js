// The tap size (`static/AGENTS.md`, "Tap size"): at phone width or on a
// touch screen every control is at least 44px tall, and 44px wide when no
// label widens it. The `--tap` token (`static/css/base.css`) is a floor
// the recipes read, unset with a mouse on a wide window.
//
// A control's tap box is what a finger presses, not always its own box: a
// tick box or radio in a label is pressed through the label, a small
// control (a toast's X, a score, an unlabeled tick box) carries a
// pseudo-element of the tap size, and a library card in select mode is
// pressed anywhere. Links in running text and a release's name on Search
// are not controls.

import fs from 'node:fs';
import { test, expect, assertHtmxLoaded, withMessage } from './harness.js';

const TAP = 44;

// Controls whose tap box is under the size, as `tag.class WxH "label"`
// lines, plus how far the page scrolls sideways.
async function measure(page) {
  return page.evaluate((TAP) => {
    const small = [];
    const seen = new Set();
    const controls =
      'button, a[href], input:not([type=hidden]), select, summary, ' +
      '[role=button], [role=tab], [role=menuitem], [role=option], [tabindex]:not([tabindex="-1"])';
    for (const el of document.querySelectorAll(controls)) {
      if (el.disabled) continue;
      const cs = getComputedStyle(el);
      if (cs.visibility === 'hidden' || cs.display === 'none' || cs.pointerEvents === 'none') {
        continue;
      }
      if (!el.checkVisibility({ checkVisibilityCSS: true })) continue;
      // Text, not a control.
      if (el.tagName === 'A' && (cs.display === 'inline' || el.matches('.result-card-title'))) {
        continue;
      }
      let target = el;
      if (el.tagName === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
        target =
          el.closest('label, a.series-card') ||
          (el.id && document.querySelector(`label[for="${CSS.escape(el.id)}"]`)) ||
          el;
      } else if (el.tagName === 'INPUT' && el.type === 'file') {
        // A hidden file input is pressed through the button beside it.
        target = el.parentElement.querySelector('.btn') || el;
      }
      if (seen.has(target)) continue;
      seen.add(target);
      const r = target.getBoundingClientRect();
      if (r.width === 0 || r.height === 0) continue;
      const box = { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
      for (const pseudo of ['::before', '::after']) {
        const ps = getComputedStyle(target, pseudo);
        if (ps.content === 'none' || ps.position !== 'absolute') continue;
        const px = (v) => parseFloat(v) || 0;
        box.left = Math.min(box.left, r.left + px(ps.left));
        box.top = Math.min(box.top, r.top + px(ps.top));
        box.right = Math.max(box.right, r.right - px(ps.right));
        box.bottom = Math.max(box.bottom, r.bottom - px(ps.bottom));
      }
      const w = box.right - box.left;
      const h = box.bottom - box.top;
      if (w >= TAP - 0.5 && h >= TAP - 0.5) continue;
      const cls = typeof target.className === 'string' ? target.className.trim() : '';
      const label = (
        target.innerText ||
        target.getAttribute('aria-label') ||
        target.getAttribute('name') ||
        ''
      )
        .trim()
        .slice(0, 30);
      small.push(
        `${target.tagName.toLowerCase()}${cls ? '.' + cls.split(/\s+/).join('.') : ''} ` +
          `${Math.round(w)}x${Math.round(h)} "${label}"`,
      );
    }
    // A table or panel wider than the screen hides what is past its edge
    // (a row's buttons). A code block may overflow.
    const panels = [];
    for (const el of document.querySelectorAll('main *')) {
      if (el.clientWidth === 0 || el.scrollWidth <= el.clientWidth + 1) continue;
      if (el.tagName === 'PRE' || !el.checkVisibility()) continue;
      if (!/auto|scroll/.test(getComputedStyle(el).overflowX)) continue;
      const cls = typeof el.className === 'string' ? el.className.trim() : '';
      panels.push(
        `${el.tagName.toLowerCase()}${cls ? '.' + cls.split(/\s+/).join('.') : ''} ` +
          `+${el.scrollWidth - el.clientWidth}px`,
      );
    }
    const root = document.documentElement;
    return {
      small: [...new Set(small)],
      panels: [...new Set(panels)],
      sideways: Math.max(0, root.scrollWidth - root.clientWidth),
    };
  }, TAP);
}

async function expectTapSized(page, where) {
  const found = await measure(page);
  expect(found.small, `${where}: controls under the tap size`).toEqual([]);
  expect(found.sideways, `${where}: the page scrolls sideways`).toBeLessThanOrEqual(1);
  expect(found.panels, `${where}: panels that scroll sideways inside the page`).toEqual([]);
}

async function phone(page) {
  await page.setViewportSize({ width: 375, height: 812 });
}

// Something on every page that lists things.
async function seedAll(app) {
  const series = await app.seed('series', { anilist_id: 154587, title: 'Tap Size Show' });
  await app.seed('indexer', { name: 'tap-indexer' });
  await app.seed('download_client', { name: 'tap-client', is_default: true });
  await app.seed('custom_format', { name: 'tap-format' });
  await app.seed('group', { name: 'TapGroup' });
  await app.seed('grab', {
    hash: 'a'.repeat(40),
    name: '[TapGroup] Tap Size Show - 01 (1080p).mkv',
    series_id: series,
    episodes: [1],
    batch: false,
  });
  // An episode airing now, so the Calendar has an entry to press.
  await app.sql(
    `INSERT INTO episode_airings (series_id, episode, airing_at)
     VALUES (?, 4, strftime('%s', 'now'))`,
    series,
  );
  // Rows for three System tables empty in a new app. Too wide as tables,
  // they show as blocks on a phone (`.table-stacks`).
  await app.sql(
    `INSERT INTO rss_seen (item_key, title, series_id, series_title, group_name, decision, reason)
     VALUES ('tap-1', '[TapGroup] Tap Size Show - 02 (1080p) [ABCD1234].mkv', ?, 'Tap Size Show',
             'TapGroup', 'skipped', 'episode 2 is not monitored')`,
    series,
  );
  await app.seed('grab', {
    hash: 'b'.repeat(40),
    name: '[Other] Another Show Entirely - 01 [BD 1080p HEVC x265 10bit].mkv',
    series_id: series,
    episodes: [1],
    batch: false,
  });
  await app.sql(
    `UPDATE grabbed_torrents
        SET verification = 'misgrab', verified_at = CURRENT_TIMESTAMP, misgrab_action = 'removed',
            verification_detail = '{"files":["Another Show Entirely - 01.mkv"],"file_count":1}'
      WHERE hash = ?`,
    'b'.repeat(40),
  );
  await app.sql(
    `INSERT INTO episode_quality_tags
       (series_id, episode_number, quality_tag, release_title, release_group, state,
        source, resolution, classification_confidence, needs_review)
     VALUES (?, 3, 'WEB-1080p', '[TapGroup] Tap Size Show - 03 (1080p) [EF012345].mkv',
             'TapGroup', 'completed', 'web', '1080p', 0.4, 1)`,
    series,
  );
  return series;
}

const PAGES = [
  '/',
  '/library/add',
  '/library/import',
  '/library/needs-review',
  '/search',
  '/calendar',
  '/calendar?view=month',
  '/wanted',
  '/downloads',
  '/downloads?tab=history',
  '/downloads?tab=blocklist',
  '/downloads?tab=misgrabs',
  '/downloads?tab=rss',
  '/settings',
  '/settings?tab=library',
  '/settings?tab=grabbing',
  '/settings?tab=notifications',
  '/settings?tab=quality',
  '/settings?tab=integrations',
  '/settings?tab=downloads',
  '/settings?tab=indexers',
  '/settings?tab=custom_formats',
  '/settings?tab=groups',
  '/settings?tab=api_keys',
  '/system',
  '/system?tab=tasks',
  '/system?tab=backup',
  '/system?tab=debug',
];

test('every_control_on_a_phone_is_the_tap_size', async ({ page, app }) => {
  await phone(page);
  await seedAll(app);
  for (const url of PAGES) {
    await page.goto(url);
    await withMessage(assertHtmxLoaded(page), `htmx loaded on ${url}`);
    await expectTapSized(page, url);
  }
  // The seeded rows are there: a table with no rows fits any screen.
  await page.goto('/downloads?tab=rss');
  await expect(page.locator('#rss-table tbody tr')).toHaveCount(1);
  await page.goto('/downloads?tab=misgrabs');
  await expect(page.locator('.misgrab-table tbody tr')).toHaveCount(1);
  await page.goto('/library/needs-review');
  await expect(page.locator('.review-table tbody tr')).toHaveCount(1);
  // A row is a block: its last cell starts under its first.
  const stacked = await page.evaluate(() => {
    const row = document.querySelector('.review-table tbody tr');
    const cells = [...row.children].filter((td) => td.getBoundingClientRect().height > 0);
    return cells[cells.length - 1].getBoundingClientRect().top > cells[1].getBoundingClientRect().top;
  });
  expect(stacked, 'a Needs Review row is a block on a phone').toBe(true);
});

test('what_a_phone_opens_is_the_tap_size_too', async ({ page, app }) => {
  await phone(page);
  await seedAll(app);

  // The drawer.
  await page.goto('/');
  await page.locator('[data-sidebar-toggle]').click();
  await expect(page.locator('#app-sidebar')).toHaveClass(/is-open/);
  await expectTapSized(page, 'the drawer');

  // A menu of links, and select mode's boxes and bar.
  await page.goto('/');
  await page.locator('.page-toolbar [data-menu-trigger]').first().click();
  await expect(page.locator('.page-toolbar .dropdown-menu').first()).toBeVisible();
  await expectTapSized(page, 'the Sort menu');
  await page.goto('/');
  await page.locator('#bulk-select-toggle').click();
  await page.locator('#library-grid .series-card').first().click();
  await expectTapSized(page, 'select mode');

  // A dialog that is a form, fetched when it opens.
  await page.goto('/settings?tab=indexers');
  await page.locator('[aria-label="Add Generic Torznab indexer"]').click();
  await expect(page.locator('#indexer-modal .modal')).toBeVisible();
  await expect(page.locator('#indexer-modal-body input[name="name"]')).toBeVisible();
  await expectTapSized(page, 'the indexer dialog');

  // A toast and its X, and a pile of two with the count that opens it.
  await page.goto('/');
  await page.evaluate(() => {
    const toast = (o) => window.ryokanToast({ kind: 'success', log: false, duration: 120000, ...o });
    toast({ title: 'Saved', body: 'A toast.', sticky: true });
    toast({ category: 'grab', title: 'Grabbed', body: 'One release.' });
    toast({ category: 'grab', title: 'Grabbed', body: 'Another release.' });
  });
  await expect(page.locator('.ryokan-toast:visible')).toHaveCount(2);
  await expect(page.locator('.ryokan-toast-count:visible')).toBeEnabled();
  await expectTapSized(page, 'toasts');

  // Library Import's review with every file list open: unlabeled boxes
  // and a file table laid out as blocks.
  const session = await app.seed('import_review');
  await page.goto(`/library/import?session=${session}`);
  await expect(page.locator('.import-group')).toHaveCount(3);
  for (const summary of await page.locator('.import-files-summary').all()) await summary.click();
  await expectTapSized(page, 'the Library Import review');
});

// The interactive search's table, from its own template with values
// filled in (the fixture app has no indexer). Every branch is kept, so the
// row holds all its labels at once.
function interactiveSearchTable() {
  const values = {
    title: '[LongGroupName] Interactive Search Show - 01 (BD 1920x1080 HEVC-10bit FLAC) [ABCD1234].mkv',
    indexer_display: 'Generic Newznab',
    group: 'LongGroupName',
    quality_label: 'BD-Remux-1080p',
    size: '16.1 GiB',
    seeders: '1200',
    leechers: '345',
    score: '185',
    episode_label: 'E01-E02',
  };
  return fs
    .readFileSync(new URL('../../templates/partials/series/interactive_search_table.html', import.meta.url), 'utf8')
    .replace(/\{#[\s\S]*?#\}/g, '')
    .replace(/\{%[\s\S]*?%\}/g, '')
    .replace(/\{\{([\s\S]*?)\}\}/g, (_, expr) => values[expr.trim().split('.').pop()] || '');
}

test('the_interactive_search_fits_a_phone', async ({ page, app }) => {
  const series = await app.seed('episode_series', { anilist_id: 7320, title: 'Interactive Search Show', episodes: 2 });
  await page.route('**/api/series/*/interactive-search/*', (route) =>
    route.fulfill({ contentType: 'text/html', body: interactiveSearchTable() }),
  );
  await phone(page);
  await page.goto(`/series/${series}`);
  await page.locator('.btn-episode-isearch').first().click();
  // As a table it would be wider than the screen, Grab past its edge.
  const grab = page.locator('#isearch-body .btn-grab').first();
  await expect(grab).toBeInViewport({ ratio: 1 });
  await expect(page.locator('#isearch-body .isearch-release-link')).toBeInViewport({ ratio: 1 });
  await expectTapSized(page, 'the interactive search');

  // With the room for it, it is the table it was.
  await page.setViewportSize({ width: 1366, height: 768 });
  await expect(page.locator('#isearch-body thead')).toBeVisible();
});

test('a_mouse_keeps_the_recipes_own_sizes', async ({ page, app }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await seedAll(app);

  // The token does not exist here, so nothing has a floor.
  await page.goto('/');
  expect(
    await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--tap')),
    '--tap with a mouse on a desktop window',
  ).toBe('');
  const height = (locator) => locator.evaluate((el) => el.getBoundingClientRect().height);
  expect(await height(page.locator('.page-toolbar .btn-sm').first()), 'a small button').toBe(32);
  expect(await height(page.locator('.topbar-search input')), 'the top bar search box').toBe(32);

  await page.goto('/settings?tab=groups');
  const edit = page.locator('.group-source-table .icon-btn').first();
  await expect(edit).toBeVisible();
  expect(await height(edit), 'a table row icon button').toBe(28);

  await page.goto('/settings?tab=library');
  expect(await height(page.locator('#media_root')), 'a form field').toBe(41);
});

test('the_tap_size_is_set_for_a_narrow_window_and_for_a_touch_screen', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  // Read from the stylesheet: a test browser is no touch screen, and only
  // one engine can pretend. The rule's condition names both the width and
  // the coarse pointer.
  const conditions = await page.evaluate(() => {
    const found = [];
    const walk = (rules, media) => {
      for (const rule of rules) {
        if (rule.media) walk(rule.cssRules, rule.media.mediaText);
        else if (rule.style && rule.style.getPropertyValue('--tap')) {
          found.push({ media: media || '', value: rule.style.getPropertyValue('--tap').trim() });
        }
      }
    };
    for (const sheet of document.styleSheets) walk(sheet.cssRules, '');
    return found;
  });
  expect(conditions, 'rules that set --tap').toHaveLength(1);
  expect(conditions[0].value).toBe('44px');
  expect(conditions[0].media).toContain('max-width: 640px');
  expect(conditions[0].media).toContain('pointer: coarse');

  // And the width arm is live: the same page at phone width has it.
  await phone(page);
  expect(
    await page.evaluate(() =>
      getComputedStyle(document.documentElement).getPropertyValue('--tap').trim(),
    ),
  ).toBe('44px');
});
