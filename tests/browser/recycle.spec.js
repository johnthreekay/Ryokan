// The recycle bin page (recycle.js), over a bin on disk. The deletes and
// restores themselves are tested in `handlers::library::recycle`.

import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, clickSidebarLink } from './harness.js';

const entryDir = (bin, id) => join(bin, '2026-01-02', id);

async function putInBin(bin, id, seriesId, series) {
  await mkdir(entryDir(bin, id), { recursive: true });
  await writeFile(join(entryDir(bin, id), 'file.mkv'), 'x'.repeat(2048));
  await writeFile(
    join(entryDir(bin, id), 'manifest.json'),
    JSON.stringify({
      kind: 'episode',
      series_id: seriesId,
      series_title: series,
      original_path: `/media/${series}/file.mkv`,
      recycled_at: 1767312000,
      size_bytes: 2048,
      files: ['file.mkv'],
    }),
  );
}

// Undo is on the delete's toast, which comes along to other pages: pressed on
// the bin's own page it left the item listed, and Empty still counted it.
for (const [name, filter, before] of [
  ['undo_takes_the_item_off_the_open_bin', '', 2],
  ['undo_of_an_item_the_filter_hides_changes_the_totals', '999', 1],
]) {
  test(name, async ({ app, page }) => {
    const seriesId = await app.seed('episode_series', { anilist_id: 7401, title: 'Slow Bin', episodes: 3 });
    await app.seed('config_default');
    const bin = await mkdtemp(join(tmpdir(), 'ryokan-bin-'));
    try {
      await putInBin(bin, 'aaaa1111', seriesId, 'Slow Bin');
      await putInBin(bin, 'bbbb2222', 999, 'Another Show');
      await app.sql('UPDATE config SET recycle_bin_path = ?', bin);
      await page.route('**/api/library/recycle/aaaa1111/restore', async (route) => {
        await rm(entryDir(bin, 'aaaa1111'), { recursive: true });
        await route.fulfill({ json: { ok: true, message: 'Restored.' } });
      });
      await page.goto(`/series/${seriesId}`);
      await page.waitForLoadState('networkidle');
      await page.evaluate(() =>
        window.htmx.trigger(document.body, 'ryokan-episode-deleted', {
          ok: true,
          episode_number: 2,
          episode_numbers: [2],
          message: 'File moved.',
          recycle_entry_id: 'aaaa1111',
        }),
      );
      await clickSidebarLink(page, '/library/recycle', '/library/recycle');
      const rows = page.locator('#recycle-groups tbody tr');
      const empty = page.locator('#recycle-empty-btn');
      await expect(rows).toHaveCount(2);
      if (filter) await page.locator('#recycle-filter-series').selectOption(filter, { force: true });
      await expect(rows).toHaveCount(before);
      await expect(empty).toHaveAttribute('data-bin-entries', '2');

      await page.locator('#ryokan-toast-stack').getByRole('button', { name: 'Undo' }).click();
      await expect(empty).toHaveAttribute('data-bin-entries', '1');
      await expect(rows).toHaveCount(1);
      await expect(rows).toContainText('Another Show');
      await expect(page.locator('#recycle-total-entries')).toHaveText('1');
      // The times are written by script.
      await expect(rows.locator('[data-ts]')).toBeVisible();
      await empty.click();
      await expect(page.locator('#ryokan-confirm-body')).toContainText('(1 item, 2.0 KiB). This');
    } finally {
      await rm(bin, { recursive: true });
    }
  });
}
