// The shell's bars and the page share one side margin (24px, 16px on a
// phone): the top bar's end icons, the toolbar's title and last tool, and
// the content. Traps: padding on both the top bar and its buttons in the
// drawer layout, and a toolbar width from `100vw`, which counts the
// scrollbar.

import { test, expect, assertHtmxLoaded } from './harness.js';

const WIDTHS = [1280, 901, 900, 700, 641, 640, 375];

function measure(page) {
  return page.evaluate(() => {
    const box = (el) => el.getBoundingClientRect();
    const shown = (el) => !!el && box(el).width > 0;
    const topbar = box(document.querySelector('.topbar'));
    const sidebar = document.querySelector('#app-sidebar');
    const docked = getComputedStyle(sidebar).transform === 'none' && window.innerWidth > 900;
    const area = { left: docked ? box(sidebar).right : 0, right: topbar.right };

    const bar = document.querySelector('.page-toolbar');
    const barCs = getComputedStyle(bar);
    const margin = { left: parseFloat(barCs.paddingLeft), right: parseFloat(barCs.paddingRight) };
    const content = document.querySelector('.content');
    const contentCs = getComputedStyle(content);

    const menu = document.querySelector('.topbar .shell-menu-btn');
    const tools = [...bar.querySelectorAll('.page-toolbar-end > *')].filter(shown);
    const last = tools[tools.length - 1];
    const lastLabel = last && [...last.querySelectorAll('span')].filter(shown).pop();
    return {
      scrollbar: window.innerWidth - document.documentElement.getBoundingClientRect().width,
      bar: { left: box(bar).left - area.left, right: area.right - box(bar).right },
      margin,
      contentMargin: {
        left: box(content).left + parseFloat(contentCs.paddingLeft) - area.left,
        right: area.right - (box(content).right - parseFloat(contentCs.paddingRight)),
      },
      title: box(bar.querySelector('h2')).left - area.left,
      menuIcon: shown(menu) ? box(menu.querySelector('svg')).left - area.left : null,
      logoutIcon: area.right - box(document.querySelector('.topbar .nav-logout svg')).right,
      lastTool: lastLabel ? area.right - box(lastLabel).right : null,
      wider: document.documentElement.scrollWidth - window.innerWidth,
    };
  });
}

for (const where of ['/settings?tab=general', '/']) {
  test(`the_bars_and_the_page_share_their_edges ${where}`, async ({ page }) => {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: 700 });
      await page.goto(where);
      await assertHtmxLoaded(page);
      const m = await measure(page);
      const at = `${where} at ${width}px (scrollbar ${m.scrollbar}px)`;
      const margin = width <= 640 ? 16 : 24;

      expect(m.bar.left, `${at}: the toolbar starts where the area does`).toBeCloseTo(0, 0);
      expect(m.bar.right, `${at}: the toolbar ends where the area does`).toBeCloseTo(0, 0);
      expect(m.margin, `${at}: the toolbar's margin`).toEqual({ left: margin, right: margin });

      // Left: the menu icon (when there is one), the title, the content.
      expect(m.title, `${at}: the title is on the margin`).toBeCloseTo(margin, 0);
      expect(m.contentMargin.left, `${at}: the content starts on the margin`).toBeCloseTo(margin, 0);
      if (width <= 900) {
        expect(m.menuIcon, `${at}: the menu icon is on the margin`).toBeCloseTo(margin, 0);
      } else {
        expect(m.menuIcon, `${at}: no menu button beside a docked sidebar`).toBeNull();
      }

      // Right: the logout icon, the toolbar's last tool, the content.
      expect(m.logoutIcon, `${at}: the logout icon is on the margin`).toBeCloseTo(margin, 0);
      expect(m.contentMargin.right, `${at}: the content ends on the margin`).toBeCloseTo(margin, 0);
      if (m.lastTool !== null) {
        expect(m.lastTool, `${at}: the last tool's label is on the margin`).toBeCloseTo(margin, 0);
      }
      expect(m.wider, `${at}: nothing is wider than the window`).toBeLessThanOrEqual(0);
    }
  });
}

test('a_sidebar_too_long_for_the_window_keeps_its_place', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 500 });
  const nav = page.locator('#app-sidebar');
  const open = nav.locator('.side-link.active');
  const scrolled = () => nav.evaluate((el) => el.scrollTop);
  // Not Playwright's click, which scrolls the sidebar itself.
  const press = (href) => nav.locator(`a[href="${href}"]`).evaluate((el) => el.click());

  // A page load shows the open entry.
  await page.goto('/settings?tab=api_keys');
  await assertHtmxLoaded(page);
  await expect(open).toHaveText('API Keys');
  await expect(open).toBeInViewport({ ratio: 1 });

  // A navigation leaves the sidebar where it was.
  await nav.evaluate((el) => el.scrollTo(0, el.scrollHeight));
  const from = await scrolled();
  expect(from).toBeGreaterThan(100);
  await press('/settings?tab=notifications');
  await expect(open).toHaveText('Notifications');
  await expect.poll(scrolled).toBe(from);

  // An open entry above the part in view is scrolled to.
  await press('/');
  await expect(open).toHaveText('Library');
  await expect(open).toBeInViewport({ ratio: 1 });
});
