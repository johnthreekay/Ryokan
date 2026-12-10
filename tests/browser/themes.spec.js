// Themes: the colors the interface is drawn in.
//
// A theme is a stylesheet that gives the tokens of base.css's theme
// block other values (`services::theme`). The server writes the one in
// force into every `<head>`: its id on `<html>`, its color scheme, its
// first paint, and its stylesheet after every other. What this file
// holds:
//
// - a page arrives in the default theme, with nothing added to it;
// - saving another in Settings draws the open page in it on the spot
//   (a `<head>` is never swapped, so a script does it), the next load
//   arrives drawn in it, and so does the sign-in page;
// - each theme that ships really is another set of colors, from the
//   page's fill to the accent, and the default comes back whole;
// - a `.css` file in the data folder's `themes/` is a theme of one's
//   own: listed, applied, and read again when it is edited;
// - the route that serves such a file serves nothing else.

import fs from 'node:fs';
import path from 'node:path';
import { test, expect, assertHtmxLoaded, dataDir } from './harness.js';

const themesDir = path.join(dataDir, 'themes');

// What the page is drawn in right now.
const drawn = (page) =>
  page.evaluate(() => {
    const root = document.documentElement;
    const link = document.getElementById('theme-css');
    return {
      id: root.dataset.theme,
      href: link ? link.getAttribute('href') : '',
      links: document.querySelectorAll('#theme-css').length,
      scheme: document.querySelector('meta[name="color-scheme"]').content,
      page: getComputedStyle(document.body).backgroundColor,
      text: getComputedStyle(document.body).color,
      canvas: getComputedStyle(root).backgroundColor,
      accent: getComputedStyle(root).getPropertyValue('--accent').trim(),
    };
  });

// What the server wrote for the first paint, before any stylesheet.
const firstPaint = (page) =>
  page.evaluate(() => {
    const style = [...document.querySelectorAll('head style')].find((s) =>
      s.textContent.includes('color-scheme'),
    );
    return style ? style.textContent.replace(/\s+/g, ' ') : '';
  });

async function pick(page, id) {
  await page.locator('#theme').selectOption(id);
  await page.locator('.page-toolbar [form="settings-general-form"]').click();
  await expect(page.locator('html')).toHaveAttribute('data-theme', id);
}

test('a_page_arrives_in_the_default_theme', async ({ page, app }) => {
  await app.seed('config_default');
  await page.goto('/settings');
  await assertHtmxLoaded(page);
  const dark = await drawn(page);
  expect(dark).toMatchObject({
    id: 'default',
    href: '',
    links: 0,
    scheme: 'dark',
    page: 'rgb(15, 15, 19)',
    accent: '#cba6f7',
  });
  expect(await firstPaint(page)).toContain('background: #0f0f13; color: #d4d4e0; color-scheme: dark;');
  // The picker lists the four that ship, the default first and chosen.
  await expect(page.locator('#theme option')).toHaveText(['Default', 'Light', 'Kuroblack', 'Kokuyo']);
  await expect(page.locator('#theme')).toHaveValue('default');
  // Nothing is said under it: what a theme picker does is plain, and
  // adding one's own is the docs' to describe.
  await expect(page.locator('.form-group:has(#theme) .form-hint')).toHaveCount(0);
});

test('saving_a_theme_draws_the_page_in_it_at_once_and_from_then_on', async ({
  page,
  app,
  browser,
  baseURL,
}) => {
  await app.seed('config_default');
  await page.goto('/settings');
  await assertHtmxLoaded(page);
  await page.evaluate(() => {
    window.__themeStayed = true;
  });

  await pick(page, 'light');
  // On the spot: the id, the stylesheet, the browser's own look, and
  // with them the page's colors. No reload did it.
  await expect.poll(async () => (await drawn(page)).page).toBe('rgb(244, 244, 247)');
  const light = await drawn(page);
  expect(light.href).toMatch(/^\/static\/css\/themes\/light\.css\?v=/);
  expect(light.links).toBe(1);
  expect(light.scheme).toBe('light');
  expect(light.canvas).toBe('rgb(244, 244, 247)');
  expect(light.accent).toBe('#7040d6');
  expect(await page.evaluate(() => window.__themeStayed)).toBe(true);
  // It is saved, not only shown.
  expect((await app.sql('SELECT theme FROM config WHERE id = 1'))[0].theme).toBe('light');

  // The next load arrives drawn in it: in the `<head>`, first paint included.
  await page.reload();
  expect(await drawn(page)).toMatchObject({
    id: 'light',
    links: 1,
    scheme: 'light',
    page: 'rgb(244, 244, 247)',
  });
  expect(await firstPaint(page)).toContain('background: #f4f4f7;');
  expect(await firstPaint(page)).toContain('color-scheme: light;');
  await expect(page.locator('#theme')).toHaveValue('light');
  // A boosted page keeps it (the `<head>` stays as it is).
  await page.locator('.sidebar a[href="/"]').first().click();
  await expect(page).toHaveURL(/\/$/);
  expect((await drawn(page)).page).toBe('rgb(244, 244, 247)');

  // The sign-in page, with no session, is drawn in it too.
  const visitor = await browser.newContext({ baseURL });
  const signIn = await visitor.newPage();
  await signIn.goto('/login');
  expect(await drawn(signIn)).toMatchObject({ id: 'light', scheme: 'light', page: 'rgb(244, 244, 247)' });
  await visitor.close();

  // And the default comes back whole: its stylesheet is base.css
  // itself, so the theme's link goes.
  await page.goto('/settings');
  await pick(page, 'default');
  await expect.poll(async () => (await drawn(page)).page).toBe('rgb(15, 15, 19)');
  expect(await drawn(page)).toMatchObject({ id: 'default', href: '', links: 0, scheme: 'dark', accent: '#cba6f7' });
});

test('each_theme_that_ships_is_its_own_colors', async ({ page, app }) => {
  await app.seed('config_default');
  await page.goto('/settings');
  await assertHtmxLoaded(page);
  const seen = new Map();
  for (const [id, fill, scheme] of [
    ['kuroblack', 'rgb(0, 0, 0)', 'dark'],
    ['kokuyo', 'rgb(243, 236, 220)', 'light'],
    ['light', 'rgb(244, 244, 247)', 'light'],
  ]) {
    await pick(page, id);
    await expect.poll(async () => (await drawn(page)).page).toBe(fill);
    const now = await drawn(page);
    expect(now.scheme).toBe(scheme);
    expect(now.links, `${id}: one theme stylesheet, the last one gone`).toBe(1);
    seen.set(id, now);
    // A card is told from the page, by its fill or at least its edge.
    const card = await page.locator('.cf-section').first().evaluate((el) => {
      const cs = getComputedStyle(el);
      return { fill: cs.backgroundColor, edge: cs.borderTopColor };
    });
    expect(card.edge, `${id}: a card's edge shows on the page`).not.toBe(fill);
    // And the text reads on it: the two are far apart.
    const [text, ground] = await page.evaluate(() => {
      const channels = (v) => v.match(/[\d.]+/g).slice(0, 3).map(Number);
      const lum = (c) => 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
      return [
        lum(channels(getComputedStyle(document.body).color)),
        lum(channels(getComputedStyle(document.body).backgroundColor)),
      ];
    });
    expect(Math.abs(text - ground), `${id}: text against the page`).toBeGreaterThan(120);
  }
  // Three themes, three accents or three grounds: none is another renamed.
  expect(new Set([...seen.values()].map((t) => t.page)).size).toBe(3);
  expect(seen.get('kokuyo').accent).not.toBe(seen.get('light').accent);
  // A light theme's text is dark, a dark one's light.
  expect(seen.get('light').text).not.toBe(seen.get('kuroblack').text);
});

test('a_css_file_in_the_themes_folder_is_a_theme_of_ones_own', async ({ page, app }) => {
  await app.seed('config_default');
  fs.mkdirSync(themesDir, { recursive: true });
  const id = `e2e-ink-${process.pid}-${Date.now().toString(36)}`;
  const file = path.join(themesDir, `${id}.css`);
  // Not themes: a shipped theme's name, and a name that is not an id.
  const taken = path.join(themesDir, 'light.css');
  const loud = path.join(themesDir, `Loud ${process.pid}.css`);
  fs.writeFileSync(file, ':root { color-scheme: light; --bg: #123456; --text: #fedcba; --accent: #00ffaa; }');
  fs.writeFileSync(taken, ':root { --bg: #ff0000; }');
  fs.writeFileSync(loud, ':root { --bg: #ff0000; }');
  try {
    await page.goto('/settings');
    await assertHtmxLoaded(page);
    // Listed under a name made from the file's, after the ones that ship.
    const option = page.locator(`#theme option[value="${id}"]`);
    await expect(option).toHaveCount(1);
    await expect(option).toHaveText(/^E2e Ink /);
    await expect(page.locator('#theme option[value="light"]')).toHaveCount(1);
    await expect(page.locator('#theme option', { hasText: 'Loud' })).toHaveCount(0);

    await pick(page, id);
    await expect.poll(async () => (await drawn(page)).page).toBe('rgb(18, 52, 86)');
    const own = await drawn(page);
    expect(own).toMatchObject({ href: `/themes/${id}.css`, links: 1, scheme: 'light', accent: '#00ffaa' });
    expect(own.text).toBe('rgb(254, 220, 186)');
    // What the file leaves out is the default theme's.
    expect(
      await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--green').trim()),
    ).toBe('#7dd393');

    // The next load paints first in the file's own fill.
    await page.reload();
    expect(await firstPaint(page)).toContain('background: #123456; color: #fedcba; color-scheme: light;');

    // An edit shows on the next load, with no restart: the file is
    // asked for again every time.
    fs.writeFileSync(file, ':root { color-scheme: dark; --bg: #654321; --text: #fedcba; }');
    await page.reload();
    await expect.poll(async () => (await drawn(page)).page).toBe('rgb(101, 67, 33)');
    // And the load after that paints first in the new fill.
    await page.reload();
    expect(await firstPaint(page)).toContain('background: #654321;');
    expect(await firstPaint(page)).toContain('color-scheme: dark;');

    // The shipped Light was not replaced by the file of its name.
    await pick(page, 'light');
    await expect.poll(async () => (await drawn(page)).page).toBe('rgb(244, 244, 247)');
  } finally {
    for (const f of [file, taken, loud]) fs.rmSync(f, { force: true });
  }
});

test('the_theme_route_serves_theme_files_and_nothing_else', async ({ page, app, baseURL }) => {
  await app.seed('config_default');
  fs.mkdirSync(themesDir, { recursive: true });
  const id = `e2e-route-${process.pid}-${Date.now().toString(36)}`;
  const file = path.join(themesDir, `${id}.css`);
  const note = path.join(themesDir, `${id}.txt`);
  fs.writeFileSync(file, ':root { --bg: #010203; }');
  fs.writeFileSync(note, 'not a stylesheet');
  try {
    const ok = await page.request.get(`${baseURL}/themes/${id}.css`);
    expect(ok.status()).toBe(200);
    expect(ok.headers()['content-type']).toBe('text/css; charset=utf-8');
    expect(ok.headers()['cache-control']).toBe('no-cache');
    expect(await ok.text()).toBe(':root { --bg: #010203; }');
    for (const name of [`${id}.txt`, id, 'light.css', 'default.css', 'kokuyo.css', 'missing.css', '..%2Fryokan.db', '%2e%2e%2f%2e%2e%2fCargo.toml']) {
      const refused = await page.request.get(`${baseURL}/themes/${name}`);
      expect(refused.status(), name).toBe(404);
    }
    // A name the picker never offered is not saved as the theme.
    await page.goto('/settings');
    await page.locator('#theme').evaluate((select) => {
      const option = document.createElement('option');
      option.value = 'no-such-theme';
      option.textContent = 'Nope';
      select.append(option);
      select.value = 'no-such-theme';
    });
    await page.locator('.page-toolbar [form="settings-general-form"]').click();
    await expect(page.locator('#settings-general-region .alert-warn')).toContainText(
      'There is no theme named',
    );
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'default');
    expect((await app.sql('SELECT theme FROM config WHERE id = 1'))[0].theme).toBe('default');
  } finally {
    fs.rmSync(file, { force: true });
    fs.rmSync(note, { force: true });
  }
});
