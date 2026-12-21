// Per-row deletes on the real `/settings` page, where template attributes,
// the `htmx:confirm` bridge in `base.js` and the swap all meet.

import {
  test,
  expect,
  exec,
  assertDomContains,
  assertHtmxHandledInPlace,
  assertHtmxLoaded,
  assertModalText,
  clickDeleteFor,
  waitForConfirmModal,
  waitForRowRemoved,
} from './harness.js';

test('indexers_delete_confirm_removes_row', async ({ app, page }) => {
  // Two indexers: the survivor catches an over-broad `hx-target`.
  await app.seed('indexer', { name: 'Phase1Test-IndexerA' });
  const survivor = await app.seed('indexer', { name: 'Phase1Test-IndexerSurvivor' });

  await page.goto('/settings?tab=indexers');
  await page.locator('button[type="submit"].btn-icon-danger').first().waitFor({ state: 'attached' });
  await clickDeleteFor(page, 'Phase1Test-IndexerA');
  await waitForConfirmModal(page, 2000);

  // `data-ryokan-confirm-*` reaches the modal through
  // `ryokanConfirmFromAttrs`; a typo leaves the default copy.
  await assertModalText(page, 'title', 'Delete indexer?');
  await assertModalText(page, 'body', 'Phase1Test-IndexerA');

  await page.locator('#ryokan-confirm-yes').click();

  await waitForRowRemoved(page, 'Phase1Test-IndexerA', 3000);
  await assertDomContains(page, 'Phase1Test-IndexerSurvivor');
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=indexers`);

  // The delete replaced `#indexer-section`, dialog included. The dialog
  // controller in base.js listens on `document`, so the new dialog must
  // still close on a backdrop click.
  await page.locator(`[data-indexer-id="${survivor}"]`).first().click();
  await page.locator('#indexer-modal-body input[name="name"]').first().waitFor({ state: 'attached', timeout: 5000 });
  await page.locator('#indexer-modal').click({ position: { x: 5, y: 5 } });
  await expect
    .poll(() => exec(page, "return document.getElementById('indexer-modal').style.display;"), {
      timeout: 2000,
      message: 'a click on the backdrop did not close the re-rendered indexer dialog',
    })
    .toBe('none');

  const remaining = await app.sql('SELECT name FROM indexers ORDER BY priority ASC, id ASC');
  expect(remaining, 'exactly one indexer (the survivor) must remain').toEqual([
    { name: 'Phase1Test-IndexerSurvivor' },
  ]);
});

test('indexers_delete_cancel_keeps_row', async ({ app, page }) => {
  // Cancel must send nothing. A plain submit listener runs after htmx's
  // and is too late to stop the request; the `htmx:confirm` bridge isn't.
  await app.seed('indexer', { name: 'Phase1Test-IndexerB' });

  await page.goto('/settings?tab=indexers');
  // Without htmx there is no modal and the form submits natively.
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=indexers`);

  await clickDeleteFor(page, 'Phase1Test-IndexerB');
  await waitForConfirmModal(page, 2000);
  await page.locator('#ryokan-confirm-no').click();

  // Give htmx a beat to misbehave if the bridge is broken.
  await page.waitForTimeout(300);

  const stillPresent = await exec(
    page,
    `return Array.from(document.querySelectorAll('tr, article'))
        .some(el => el.textContent.includes('Phase1Test-IndexerB'));`,
  );
  expect(stillPresent, 'cancel must leave the row in the DOM; modal-bridge regression?').toBe(true);

  const remaining = await app.sql('SELECT name FROM indexers');
  expect(remaining.length, 'cancel must NOT delete the indexer row').toBe(1);
});

test('download_clients_delete_default_auto_promotes_next', async ({ app, page }) => {
  await app.seed('download_client', { name: 'Phase1Test-DcA', is_default: true });
  await app.seed('download_client', { name: 'Phase1Test-DcB', is_default: false });

  await page.goto('/settings?tab=downloads');
  await clickDeleteFor(page, 'Phase1Test-DcA');
  await waitForConfirmModal(page, 2000);
  await page.locator('#ryokan-confirm-yes').click();

  await waitForRowRemoved(page, 'Phase1Test-DcA', 3000);
  await assertDomContains(page, 'Phase1Test-DcB');
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=downloads`);

  // The card swap doesn't repaint sibling cards; reload to see the badge.
  await page.goto('/settings?tab=downloads');

  // The database check alone would pass a template that lost the badge.
  const badgeOnSurvivor = await exec(
    page,
    `const card = Array.from(document.querySelectorAll('article.dc-card'))
        .find(c => c.textContent.includes('Phase1Test-DcB'));
    if (!card) return false;
    return card.textContent.toLowerCase().includes('default');`,
  );
  expect(
    badgeOnSurvivor,
    'surviving DC card does not show the `default` badge after auto-promote: ' +
      "template render path didn't reflect the DB change?",
  ).toBe(true);

  const surviving = await app.sql('SELECT name, is_default FROM download_clients');
  expect(
    surviving,
    'deleted A should leave only B, auto-promoted to default',
  ).toEqual([{ name: 'Phase1Test-DcB', is_default: 1 }]);
});

test('custom_formats_delete_last_triggers_hx_refresh', async ({ app, page }) => {
  // Deleting the last Custom Format sends `HX-Refresh: true` so the
  // empty state ("Install bundled defaults") renders, not an empty tbody.
  await app.seed('custom_format', { name: 'Phase1Test-CfSolo' });

  await page.goto('/settings?tab=custom_formats');
  // HX-Refresh navigates, so only check htmx loaded.
  await assertHtmxLoaded(page);

  await clickDeleteFor(page, 'Phase1Test-CfSolo');
  await waitForConfirmModal(page, 2000);

  // The yes label comes from `data-ryokan-confirm-yes`; any other name
  // leaves the default "Yes".
  await assertModalText(page, 'yes', 'Delete');

  await page.locator('#ryokan-confirm-yes').click();

  await waitForRowRemoved(page, 'Phase1Test-CfSolo', 5000);
  await expect
    .poll(
      async () => {
        try {
          return await exec(
            page,
            "return document.body.textContent.toLowerCase().includes('install bundled defaults');",
          );
        } catch {
          // The refresh is tearing the old document down.
          return false;
        }
      },
      { timeout: 3000, message: 'empty-state CTA did not appear after HX-Refresh' },
    )
    .toBe(true);
});

test('groups_delete_removes_row_directly', async ({ app, page }) => {
  // No confirm modal on purpose: a group is cheap to recreate.
  await app.seed('group', { name: 'Phase1Test-GroupDoomed' });
  await app.seed('group', { name: 'Phase1Test-GroupSurvivor' });

  await page.goto('/settings?tab=groups');
  await clickDeleteFor(page, 'Phase1Test-GroupDoomed');
  await waitForRowRemoved(page, 'Phase1Test-GroupDoomed', 3000);
  await assertDomContains(page, 'Phase1Test-GroupSurvivor');
  await assertHtmxHandledInPlace(page, `${app.baseURL}/settings?tab=groups`);

  const doomed = await app.sql(
    'SELECT group_name FROM group_source_map WHERE group_name = ?',
    'Phase1Test-GroupDoomed',
  );
  expect(doomed, 'doomed group must be removed from DB').toEqual([]);
  const survivor = await app.sql(
    'SELECT group_name FROM group_source_map WHERE group_name = ?',
    'Phase1Test-GroupSurvivor',
  );
  expect(survivor.length, 'survivor group must still be in DB').toBe(1);
});
