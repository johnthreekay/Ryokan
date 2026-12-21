// What a file picker grab sends and says afterwards. The picker dialog is
// shared by the series page, Wanted and Search. It must send the result's
// indexer (or the grab is routed and recorded as Nyaa), and after a Search
// batch it must name the library series the server linked it to. The
// server side is tested in `handlers::grab` and `services::grab_commit`.

import { test, expect, exec, assertHtmxLoaded, withMessage } from './harness.js';

const HASH = 'a'.repeat(40);
const MAGNET = `magnet:?xt=urn:btih:${HASH}`;

async function pickerLoaded(page) {
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await expect
    .poll(() => exec(page, "return typeof window.openGrabPicker === 'function';").catch(() => false), {
      timeout: 5000,
      intervals: [100],
      message: 'grab_picker.js never loaded',
    })
    .toBe(true);
}

test('the_picker_opens_its_preview_with_the_results_indexer', async ({ page }) => {
  await page.goto('/wanted');
  await pickerLoaded(page);

  const bodies = [];
  await page.route('**/api/grab/preview', async (route) => {
    bodies.push(route.request().postDataJSON());
    await route.fulfill({ status: 500, contentType: 'text/plain', body: 'stopped by the test' });
  });

  // A result from indexer 7.
  await exec(
    page,
    `window.openGrabPicker(arguments[0], {
       title: '[Group] Show (01-12)', infoHash: arguments[1],
       indexerId: 7, seriesId: 3, isBatch: true,
     });
     return true;`,
    MAGNET,
    HASH,
  );
  await expect.poll(() => bodies.length, { message: 'the preview was asked for' }).toBe(1);
  expect(bodies[0].indexer_id, 'the indexer goes with the preview').toBe(7);
  expect(bodies[0].series_id).toBe(3);
  expect(bodies[0].info_hash).toBe(HASH);

  // A Nyaa result names no indexer. The picker shows the handler's own
  // sentence.
  await expect(page.locator('#grab-picker-modal')).toContainText('stopped by the test');
  await exec(page, "window.ryokanModal.close('grab-picker-modal'); return true;");
  await exec(
    page,
    `window.openGrabPicker(arguments[0], {
       title: '[Group] Show (01-12)', infoHash: arguments[1],
       indexerId: null, seriesId: 3, isBatch: true,
     });
     return true;`,
    MAGNET,
    HASH,
  );
  await expect.poll(() => bodies.length).toBe(2);
  expect('indexer_id' in bodies[1], 'no indexer for a Nyaa result').toBe(false);
});

test('a_picker_grab_from_the_search_page_says_what_it_was_linked_to', async ({ page }) => {
  await page.goto('/search');
  await pickerLoaded(page);

  // Answered here (no download client): the confirm answer is the one
  // for a batch linked to a library series.
  let confirmed = null;
  await page.route('**/api/grab/preview', (route) =>
    route.fulfill({ json: { preview_id: 'p1', status: 'fetching_metadata' } }),
  );
  await page.route('**/api/grab/preview/p1', (route) =>
    route.fulfill({
      json: {
        preview_id: 'p1',
        status: 'ready',
        release_metadata: { title: '[Group] Linked Show (01-02)' },
        file_list: [
          { name: '[Group] Linked Show - 01.mkv', size: 1000, episodes: [1], extra: [] },
          { name: '[Group] Linked Show - 02.mkv', size: 1000, episodes: [2], extra: [] },
        ],
      },
    }),
  );
  await page.route('**/api/grab/heartbeat/**', (route) => route.fulfill({ json: {} }));
  await page.route('**/api/grab/selection/**', (route) => route.fulfill({ json: {} }));
  await page.route('**/api/grab/cancel', (route) => route.fulfill({ json: { ok: true } }));
  await page.route('**/api/grab/confirm', async (route) => {
    confirmed = route.request().postDataJSON();
    await route.fulfill({ json: { ok: true, link_status: 'linked', series_title: 'Linked Show' } });
  });

  // One batch result, in the shape the results table draws it.
  await exec(
    page,
    `const table = document.createElement('table');
     table.innerHTML =
       '<tbody><tr class="is-batch" data-score="1" data-seeders="5" data-group="Group"'
       + ' data-name="[Group] Linked Show (01-02)" data-info-hash="' + arguments[1] + '">'
       + '<td><button type="button" class="btn btn-sm btn-secondary btn-grab" id="test-grab">Grab</button></td>'
       + '</tr></tbody>';
     document.body.appendChild(table);
     window.searchState = Object.assign(window.searchState || {}, { grabPreviewMode: 'batches_only' });
     grabRelease(arguments[0], document.getElementById('test-grab'));
     return true;`,
    MAGNET,
    HASH,
  );

  const confirm = page.locator('#grab-picker-confirm');
  await expect(confirm, 'the file list arrived').toBeEnabled();
  await confirm.click();

  await expect.poll(() => confirmed && confirmed.preview_id).toBe('p1');
  await expect(page.locator('.ryokan-toast-stack')).toContainText('Linked to Linked Show');
});
