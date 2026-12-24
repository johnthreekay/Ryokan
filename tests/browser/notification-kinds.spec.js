// Settings → Notifications: what the Kind menu does to the form is
// `bindNotifModalForm` alone (system.js), so handler tests can't see it.

import { test, expect, assertHtmxLoaded } from './harness.js';

const events = (page) =>
  page.locator('#notif-modal-body .setting-row:visible input[name^="event_"]');
const names = (boxes) => boxes.evaluateAll((all) => all.map((box) => box.name));

test('a_kodi_is_offered_the_events_it_can_use', async ({ app, page }) => {
  await page.setViewportSize({ width: 1280, height: 1000 });
  await page.goto('/settings?tab=notifications');
  await assertHtmxLoaded(page);
  await page.locator('.notif-card-add').click();
  const kind = page.locator('#notif-add-kind');
  await expect(kind).toBeVisible();
  const all = await names(events(page));
  expect(all).toContain('event_HealthIssue');
  await expect(page.locator('#notif-add-kodi-host')).toBeHidden();

  // All of Kodi's are ticked: its own switches say what they do.
  await kind.selectOption('kodi');
  const kodi = ['event_Grabbed', 'event_Imported', 'event_Deleted'];
  expect(await names(events(page))).toEqual(kodi);
  await expect(events(page).and(page.locator(':checked'))).toHaveCount(3);

  // Another kind gets every event and the defaults back.
  await kind.selectOption('discord');
  expect(await names(events(page))).toEqual(all);
  await expect(page.locator('input[name="event_Deleted"]')).not.toBeChecked();
  await expect(page.locator('input[name="event_ImportFailed"]')).toBeChecked();

  await kind.selectOption('kodi');
  await page.locator('#notif-add-name').fill('Living room');
  await page.locator('#notif-add-kodi-host').fill('192.168.1.20');
  await page.locator('#notif-add-kodi-password').fill('made-up-pass');
  await page.locator('#notif-modal button[type="submit"]').click();
  const card = page.locator('.notif-card', { hasText: 'Living room' });
  await expect(card).toContainText('http://192.168.1.20:8080');

  // The edit form opens on the same events, the password unsent.
  await card.locator('.notif-card-body').click();
  const password = page.locator('#notif-edit-kodi-1-password');
  await expect(password).toHaveValue('');
  expect(await names(events(page))).toEqual(kodi);
  await page.getByRole('button', { name: 'Clear password' }).click();
  await expect(password).toHaveValue('__CLEAR__');
});

// The browser refused the save over a field of the kind picked before, which
// it could not point at: Add did nothing and said nothing.
test('a_field_of_another_kind_does_not_block_the_save', async ({ app, page }) => {
  await page.goto('/settings?tab=notifications');
  await assertHtmxLoaded(page);
  await page.locator('.notif-card-add').click();
  const kind = page.locator('#notif-add-kind');
  await kind.selectOption('kodi');
  await page.locator('input[name="kodi_port"]').fill('99999');
  await kind.selectOption('webhook');
  await page.locator('#notif-add-name').fill('My receiver');
  await page.locator('#notif-add-webhook-url').fill('https://example.com/hook');
  await page.locator('#notif-modal button[type="submit"]').click();
  const card = page.locator('.notif-card', { hasText: 'My receiver' });
  await expect(card).toBeVisible();

  // And in the edit form, before the kind is touched and after.
  await card.locator('.notif-card-body').click();
  const port = page.locator('input[name="kodi_port"]');
  await expect(port).toBeDisabled();
  await page.locator('#notif-modal select[name="kind"]').selectOption('kodi');
  await expect(port).toBeEnabled();
  await expect(page.locator('input[name="webhook_url"]')).toBeDisabled();
});
