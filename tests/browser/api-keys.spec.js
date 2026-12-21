// Settings → API Keys. Create, disable and delete are htmx posts to
// `/settings/api-keys/*`, each answered with the cards re-rendered from
// the table (`partials/settings/api_keys_cards.html`). This checks the
// answers land in place: the new key in the dialog, its card behind it
// from the same response, a validation error beside the kept form, and no
// page load.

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

  // No scope: the error shows beside the form, the name is kept, no key.
  await page.locator('#api-keys-create-name').fill('Phone calendar');
  await page.locator('#api-keys-create-submit').click();
  await expect(error).toBeVisible();
  await expect(error).toContainText('Pick at least one scope');
  await expect(page.locator('#api-keys-create-form-step')).toBeVisible();
  await expect(page.locator('#api-keys-create-name')).toHaveValue('Phone calendar');
  await expect(cards).toHaveCount(0);

  // With a scope: the dialog shows the key and the list behind it has the
  // card, from the same response.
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
  // The opener tile was replaced, so focus goes to its replacement, not
  // the page top.
  await expect(page.locator('#api-keys-create-btn')).toBeFocused();

  // With no clipboard, Copy shows the key in the row for copying by hand.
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

  // A bystander key, inserted directly; it appears with the next answer.
  await app.sql(
    "INSERT INTO api_keys (name, key, scopes) VALUES ('Survivor', 'survivor-key', '[\"calendar\"]')",
  );
  const phone = page.locator('article.api-key-card', { hasText: 'Phone calendar' });
  const survivor = page.locator('article.api-key-card', { hasText: 'Survivor' });
  const enabledInDb = async (name) =>
    (await app.sql('SELECT enabled FROM api_keys WHERE name = ?', name)).map((r) => r.enabled);

  // A post that never reaches the server reverts the switch and says so
  // (`htmx:error`, not `htmx:response:error`).
  await page.route('**/settings/api-keys/*/toggle', (route) => route.abort());
  await phone.locator('.api-key-switch-track').click();
  await expect(page.locator('.ryokan-toast', { hasText: 'API key not changed' })).toBeVisible();
  await expect(phone.locator('.api-key-enabled-toggle')).toBeChecked();
  await expect(phone).not.toHaveClass(/api-key-card-disabled/);
  await page.unroute('**/settings/api-keys/*/toggle');
  expect(await enabledInDb('Phone calendar'), 'nothing was written').toEqual([1]);

  // The switch posts on flip. Read the table too: a handler that wrote
  // nothing would look the same on screen.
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

  // Reopened, the dialog starts empty, not on the last key shown.
  await page.locator('#api-keys-create-btn').click();
  await expect(page.locator('#api-keys-create-form-step')).toBeVisible();
  await expect(page.locator('#api-keys-create-name')).toHaveValue('');
  await expect(page.locator('#api-keys-plaintext')).toHaveCount(0);
});
