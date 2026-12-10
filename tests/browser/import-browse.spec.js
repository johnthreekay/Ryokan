// Library Import's folder picker: the Browse button beside "Folder to
// scan", and the dialog it opens.
//
// The listing itself (folders only, sorted, hidden names left out, the
// nearest folder above one that is not there) is covered where it is
// built, in `services::manual_import::browse`. Only a browser shows the
// wiring: that Browse sends what is typed, that a row's own folder
// comes back when it is clicked (its path rides in an attribute as
// JSON, so a quote in a folder name is the case to try), and that
// "Use this folder" fills the field and closes the dialog without
// submitting the scan.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { test, expect, assertHtmxLoaded, withMessage } from './harness.js';

// A small tree the picker can walk, removed when the test is done.
function makeTree() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'ryokan-browse-'));
  const quoted = `It's "quoted" & more`;
  fs.mkdirSync(path.join(root, 'Show A', 'Season 01'), { recursive: true });
  fs.mkdirSync(path.join(root, 'show b'));
  fs.mkdirSync(path.join(root, quoted, 'inside'), { recursive: true });
  fs.mkdirSync(path.join(root, '.hidden'));
  fs.writeFileSync(path.join(root, 'episode.mkv'), 'x');
  return { root, quoted };
}

test('browse_lists_folders_walks_them_and_fills_the_field', async ({ page }) => {
  const { root, quoted } = makeTree();
  try {
    await page.goto('/library/import');
    await withMessage(assertHtmxLoaded(page), 'htmx loaded');
    const field = page.locator('#import-path');
    const dialog = page.locator('#import-browse-modal');
    // The folder being shown is the dialog's own path field.
    const shown = page.locator('#import-browse-path');
    const rows = dialog.locator('.import-browse-row span');
    const row = (name) => dialog.locator('.import-browse-row', { hasText: name });

    // Browse opens on the folder that is typed.
    await field.fill(root);
    await page.locator('#import-browse-btn').click();
    await expect(dialog).toBeVisible();
    await expect(shown).toHaveValue(root);
    // Folders only, sorted without regard to case, no hidden one, and
    // a way up first.
    await expect(rows).toHaveText(['Up one level', quoted, 'Show A', 'show b']);

    // Into a folder and back out.
    await row('Show A').click();
    await expect(shown).toHaveValue(path.join(root, 'Show A'));
    await expect(rows).toHaveText(['Up one level', 'Season 01']);
    await row('Up one level').click();
    await expect(shown).toHaveValue(root);

    // A name with quotes and an ampersand arrives whole.
    await row(quoted).click();
    await expect(shown).toHaveValue(path.join(root, quoted));
    await expect(rows).toHaveText(['Up one level', 'inside']);

    // The path can be typed: the list follows the text, narrowing to
    // the folders it could become, and the text is left as typed.
    await shown.fill(path.join(root, 'sho'));
    await expect(rows).toHaveText(['Up one level', 'Show A', 'show b']);
    await expect(shown).toHaveValue(path.join(root, 'sho'));
    await expect(dialog.locator('.import-browse-note')).toHaveCount(0);
    await shown.fill(path.join(root, quoted));
    await expect(rows).toHaveText(['Up one level', 'inside']);

    // The dialog's footer is its own: the list scrolls above it.
    const use = dialog.getByRole('button', { name: 'Use this folder' });
    await expect(use).toBeVisible();

    // Taking the folder fills the field and closes the dialog. The
    // scan is not started: the page is still the start form.
    await use.click();
    await expect(dialog).toBeHidden();
    await expect(field).toHaveValue(path.join(root, quoted));
    await expect(field).toBeFocused();
    expect(new URL(page.url()).pathname).toBe('/library/import');
    expect(new URL(page.url()).search).toBe('');
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('browse_shows_the_nearest_folder_when_the_typed_one_is_not_there', async ({ page }) => {
  const { root } = makeTree();
  try {
    await page.goto('/library/import');
    await withMessage(assertHtmxLoaded(page), 'htmx loaded');
    const field = page.locator('#import-path');
    const dialog = page.locator('#import-browse-modal');

    const missing = path.join(root, 'Show A', 'not', 'here');
    await field.fill(missing);
    await page.locator('#import-browse-btn').click();
    await expect(page.locator('#import-browse-path')).toHaveValue(path.join(root, 'Show A'));
    await expect(dialog.locator('.import-browse-note')).toContainText(
      'is not a folder Ryokan can see',
    );
    await expect(dialog.locator('.import-browse-note')).toContainText(missing);

    // Cancel leaves what was typed alone.
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toBeHidden();
    await expect(field).toHaveValue(missing);

    // Nothing typed starts at the top, which has no way up.
    await field.fill('');
    await page.locator('#import-browse-btn').click();
    await expect(page.locator('#import-browse-path')).toHaveValue('/');
    await expect(dialog.locator('.import-browse-up')).toHaveCount(0);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
