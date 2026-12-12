// Settings → API Keys, on the real `/settings` page.
//
// The list of keys is the server's. Creating a key, switching one off
// and deleting one are htmx posts to `/settings/api-keys/*`, and each
// answer is the cards rendered again from the table
// (`partials/settings/api_keys_cards.html`). Before, the page's script
// rebuilt each card from JSON, a second copy of that template's
// markup. The handler tests cover what each answer holds; only a
// browser shows that the answers land where they should: the new key
// in the dialog, its card in the list behind the dialog in the same
// response, a validation error beside the form with what was typed
// still there, and none of it with a page load.

import {
  test,
  expect,
  exec,
  assertHtmxLoaded,
  assertModalText,
  waitForConfirmModal,
  withMessage,
} from './harness.js';

test('an_api_key_is_created_switched_off_and_deleted_in_place', async ({ app, page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto('/settings?tab=api_keys');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  // Gone after any full page load; still there at the end of the test.
  await exec(page, 'window.__apiKeysSamePage = true;');

  const dialog = page.locator('#api-keys-create-modal');
  const cards = page.locator('article.api-key-card');
  const error = page.locator('#api-keys-create-error');
  await expect(cards).toHaveCount(0);

  // The tile opens the dialog by attribute, on an empty form.
  await page.locator('#api-keys-create-btn').click();
  await expect(dialog).toBeVisible();
  await expect(page.locator('#api-keys-create-name')).toBeFocused();

  // No scope picked: the server's message shows beside the form, the
  // form stays with the name still in it, and no key is made.
  await page.locator('#api-keys-create-name').fill('Phone calendar');
  await page.locator('#api-keys-create-submit').click();
  await expect(error).toBeVisible();
  await expect(error).toContainText('Pick at least one scope');
  await expect(page.locator('#api-keys-create-form-step')).toBeVisible();
  await expect(page.locator('#api-keys-create-name')).toHaveValue('Phone calendar');
  await expect(cards).toHaveCount(0);

  // With a scope: the dialog turns to the new key, the error goes, and
  // the list behind the dialog already has the card, from the same
  // response.
  await page.locator('.api-keys-scope-tile', { hasText: 'calendar' }).first().click();
  await page.locator('#api-keys-create-submit').click();
  const key = page.locator('#api-keys-plaintext');
  await expect(key).toBeVisible();
  await expect(key).toHaveValue(/^\S{64}$/);
  // The line over it says that and no more.
  await expect(page.locator('.api-keys-reveal .api-keys-form-hint')).toHaveText('Key created.');
  await expect(page.locator('#api-keys-create-form-step')).toBeHidden();
  await expect(error).toBeHidden();
  await expect(cards).toHaveCount(1);
  await expect(cards.first().locator('.api-key-card-name')).toHaveText('Phone calendar');
  await expect(cards.first().locator('.api-key-scope-chip')).toHaveText('calendar');
  const created = await key.inputValue();

  await page.locator('#api-keys-saved-btn').click();
  await expect(dialog).toBeHidden();
  // The tile that opened the dialog was replaced with the list; the
  // focus goes to the one that took its place, not to the page top.
  await expect(page.locator('#api-keys-create-btn')).toBeFocused();

  // Copy with no clipboard to write to shows the key in the row, to
  // copy by hand, and the row's other button then offers to hide it.
  await exec(
    page,
    "Clipboard.prototype.writeText = function () { return Promise.reject(new Error('denied')); };",
  );
  await cards.first().locator('.api-key-copy-btn').click();
  await expect(cards.first().locator('[data-api-key-reveal-input]')).toHaveValue(created);
  await expect(cards.first().locator('.api-key-show-btn')).toHaveText('Hide');
  await cards.first().locator('.api-key-show-btn').click();
  await expect(cards.first().locator('.api-key-show-btn')).toHaveText('Show');
  await expect(cards.first().locator('[data-api-key-reveal-input]')).not.toHaveValue(created);

  // Show fetches the key for that card: the one the dialog showed.
  await cards.first().locator('.api-key-show-btn').click();
  await expect(cards.first().locator('[data-api-key-reveal-input]')).toHaveValue(created);
  await expect(cards.first().locator('.api-key-show-btn')).toHaveText('Hide');

  // A second key, straight into the table: the one that must come
  // through the changes below untouched. It shows up with the next
  // answer, since every answer is the cards rendered from the table.
  await app.sql(
    "INSERT INTO api_keys (name, key, scopes) VALUES ('Survivor', 'survivor-key', '[\"calendar\"]')",
  );
  const phone = page.locator('article.api-key-card', { hasText: 'Phone calendar' });
  const survivor = page.locator('article.api-key-card', { hasText: 'Survivor' });
  const enabledInDb = async (name) =>
    (await app.sql('SELECT enabled FROM api_keys WHERE name = ?', name)).map((r) => r.enabled);

  // A post that never reaches the server puts the switch back and
  // says so. (htmx raises `htmx:error` for this, not the
  // `htmx:response:error` an error answer gets.)
  await page.route('**/settings/api-keys/*/toggle', (route) => route.abort());
  await phone.locator('.api-key-switch-track').click();
  await expect(page.locator('.ryokan-toast', { hasText: 'API key not changed' })).toBeVisible();
  await expect(phone.locator('.api-key-enabled-toggle')).toBeChecked();
  await expect(phone).not.toHaveClass(/api-key-card-disabled/);
  await page.unroute('**/settings/api-keys/*/toggle');
  expect(await enabledInDb('Phone calendar'), 'nothing was written').toEqual([1]);

  // The switch posts as it is flipped, and the card that comes back is
  // the disabled one. Read back from the table too: the answer is
  // rendered from it, but a handler that wrote nothing and a script
  // that only flipped the box would look the same on screen.
  await phone.locator('.api-key-switch-track').click();
  await expect(phone).toHaveClass(/api-key-card-disabled/);
  await expect(phone.locator('.api-key-status-pill')).toHaveText('Disabled');
  await expect(phone.locator('.api-key-enabled-toggle')).not.toBeChecked();
  expect(await enabledInDb('Phone calendar')).toEqual([0]);
  // The other key came with the answer and was not touched by it.
  await expect(survivor).toHaveCount(1);
  await expect(survivor.locator('.api-key-enabled-toggle')).toBeChecked();
  expect(await enabledInDb('Survivor')).toEqual([1]);

  // The X asks first, with this key's name. Cancel keeps the card.
  await phone.locator('.api-key-delete-btn').click();
  await waitForConfirmModal(page, 2000);
  await assertModalText(page, 'title', 'Delete API key');
  await assertModalText(page, 'body', 'Phone calendar');
  await page.locator('#ryokan-confirm-no').click();
  await expect(phone).toHaveCount(1);

  // Delete removes that key, in the table as on the page, and leaves
  // the other one and the create tile.
  await phone.locator('.api-key-delete-btn').click();
  await waitForConfirmModal(page, 2000);
  await page.locator('#ryokan-confirm-yes').click();
  await expect(phone).toHaveCount(0);
  await expect(survivor).toHaveCount(1);
  await expect(cards).toHaveCount(1);
  expect(await enabledInDb('Phone calendar'), 'the row is gone').toEqual([]);
  expect(await enabledInDb('Survivor'), 'the other row is still there').toEqual([1]);
  await expect(page.locator('#api-keys-create-btn')).toBeVisible();

  expect(
    await exec(page, 'return window.__apiKeysSamePage === true;'),
    'every step swapped markup in; none loaded a page',
  ).toBe(true);

  // Opening the dialog again starts from an empty form, not from the
  // key that was just shown.
  await page.locator('#api-keys-create-btn').click();
  await expect(page.locator('#api-keys-create-form-step')).toBeVisible();
  await expect(page.locator('#api-keys-create-name')).toHaveValue('');
  await expect(page.locator('#api-keys-plaintext')).toHaveCount(0);
});
