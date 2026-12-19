// The tap size: on a phone-sized window every control is at least 44px
// tall, and 44px wide when it has no label to make it wider.
//
// The size is one token, `--tap` (`static/css/base.css`), set only on a
// window 640px wide or less and on a touch screen. The recipes read it
// as a floor (`min-height: var(--tap, auto)`), so with a mouse it is no
// floor at all and a control keeps its recipe's size. `static/AGENTS.md`
// ("Tap size") has the rules; this file holds them:
//
// - every page of the fixture app at phone width has no control under
//   the size, and nothing wider than the screen, the page itself or a
//   table inside it;
// - the states a plain load does not show (the drawer, a menu, a
//   dialog, select mode, an opened file list) have none either;
// - a mouse-driven desktop window still gets the recipes' own sizes;
// - the token is set under both conditions, the width and the touch
//   screen (read from the stylesheet: a test browser is neither a
//   phone nor a tablet, and only one of the two engines can pretend).
//
// What counts as a control's tap box is what a finger can press to
// work it, which is not always the element's own box:
// - a tick box or a radio inside a label is pressed through the label;
// - a control that stays small where it sits (the X on a toast, a
//   score that opens its breakdown, a tick box with no label) carries
//   a pseudo-element the tap size around it;
// - a library card in select mode is pressed anywhere on it.
// A link in running text is not a control and keeps the text's size,
// as does a release's name on the Search page.

import fs from 'node:fs';
import { test, expect, assertHtmxLoaded, withMessage } from './harness.js';

const TAP = 44;

// Every control on the page whose tap box is under the size, as
// `tag.class WxH "label"` lines, plus how far the page scrolls sideways.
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
    // A table or a panel wider than the screen, scrolled sideways inside
    // the page: what is past its edge is out of sight (a row's buttons,
    // on the Release Groups table). A block of code may be.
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
  // Rows for the three System tables that are empty in a new app. Each
  // is a table of five or six columns that a phone shows as blocks
  // (`.table-stacks`); as tables they were wider than the screen.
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
  '/search',
  '/calendar',
  '/calendar?view=month',
  '/wanted',
  '/downloads',
  '/downloads?tab=history',
  '/downloads?tab=blocklist',
  '/settings',
  '/settings?tab=quality',
  '/settings?tab=integrations',
  '/settings?tab=downloads',
  '/settings?tab=indexers',
  '/settings?tab=custom_formats',
  '/settings?tab=groups',
  '/settings?tab=api_keys',
  '/system',
  '/system?tab=tasks',
  '/system?tab=rss',
  '/system?tab=review',
  '/system?tab=misgrabs',
  '/system?tab=backup',
  '/system?tab=debug',
  '/system?tab=notifications',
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
  await page.goto('/system?tab=rss');
  await expect(page.locator('#rss-decision-table tbody tr')).toHaveCount(1);
  await page.goto('/system?tab=misgrabs');
  await expect(page.locator('.misgrab-table tbody tr')).toHaveCount(1);
  await page.goto('/system?tab=review');
  await expect(page.locator('.review-table tbody tr')).toHaveCount(1);
  // And a row is a block there: its last cell starts under its first,
  // not beside it.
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

  // Library Import's review, every file list open: its row and file
  // boxes have no label, and its file table is laid out as blocks.
  const session = await app.seed('import_review');
  await page.goto(`/library/import?session=${session}`);
  await expect(page.locator('.import-group')).toHaveCount(3);
  for (const summary of await page.locator('.import-files-summary').all()) await summary.click();
  await expectTapSized(page, 'the Library Import review');
});

// The interactive search's table, from its own template with its values
// filled in: the fixture app has no indexer to search. Every branch of
// the template is kept, so the row holds all its labels at once.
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
  // As a table it was wider than the screen, with Grab past its edge.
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

  await page.goto('/settings');
  expect(await height(page.locator('#media_root')), 'a form field').toBe(41);
});

test('the_tap_size_is_set_for_a_narrow_window_and_for_a_touch_screen', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/');
  // The rule that sets the token, wherever it is: its condition names
  // both the width and the coarse pointer.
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
