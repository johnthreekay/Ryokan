// Linking an account: what the Settings tab says to the broker page and
// what it answers (`startExternalAccountLink` in static/js/settings.js).
//
// The broker page lives on GitHub Pages and the consent screen in front
// of it is the provider's, so both are stood in for. `/start` is
// answered with a page that moves on by script to a stub at the
// broker's origin (a script's navigation is routed; a redirect's target
// is not), and the stub keeps every hello and receipt it hears and
// posts whatever the test hands it. Nothing leaves the machine, and no
// OAuth route of the app is reached.
//
// What only a browser shows: the hello carries `receipt: true`, so the
// broker knows this Ryokan answers; the answer goes out once the dialog
// has the values and for nothing else (a dialog that was closed, a page
// that was left, a window the attempt did not open); and leaving the
// page ends the hello.

import { test, expect, assertHtmxLoaded, clickSidebarLink, withMessage } from './harness.js';

const BROKER = 'https://johnthreekay.github.io';

const STUB = `<!doctype html><meta charset="utf-8"><title>stub broker</title><script>
  window.hellos = [];
  window.receipts = [];
  window.addEventListener('message', function (e) {
    var d = e.data || {};
    if (d.type === 'ryokan-oauth-hello') window.hellos.push({ origin: e.origin, fromOpener: e.source === window.opener, data: d });
    if (d.type === 'ryokan-oauth-received') window.receipts.push({ origin: e.origin, data: d });
  });
  window.handOff = function (payload, origin) { window.opener.postMessage(payload, origin); };
</script>`;

const TOKEN = { type: 'ryokan-oauth-anilist', access_token: 'tok-1', state: 'state-1' };

/** Route the broker's origin and the two OAuth routes; resolves to the submits seen. */
async function standIns(context) {
  const submits = [];
  await context.route(`${BROKER}/**`, (route) =>
    route.fulfill({ status: 200, contentType: 'text/html', body: STUB }),
  );
  await context.route('**/settings/oauth/*/start', (route) => {
    const provider = new URL(route.request().url()).pathname.split('/')[3];
    const to = `${BROKER}/Ryokan/auth/${provider}/`;
    return route.fulfill({
      status: 200,
      contentType: 'text/html',
      body: `<!doctype html><script>location.replace(${JSON.stringify(to)})</script>`,
    });
  });
  await context.route('**/settings/oauth/*/submit', (route) => {
    submits.push(JSON.parse(route.request().postData() || '{}'));
    return route.fulfill({ status: 400, contentType: 'text/plain', body: 'Stopped by the test' });
  });
  return submits;
}

/** Press Link AniList; resolves to the stub once it has heard a hello. */
async function startLink(context, page) {
  const [popup] = await Promise.all([
    context.waitForEvent('page'),
    page.locator(`button[onclick="startExternalAccountLink('anilist')"]`).click(),
  ]);
  await popup.waitForURL(`${BROKER}/**`);
  await expect
    .poll(() => popup.evaluate(() => window.hellos.length), { message: 'a hello reaches the broker' })
    .toBeGreaterThan(0);
  return popup;
}

const handOff = (popup, payload, origin) =>
  popup.evaluate(([p, o]) => window.handOff(p, o), [payload, origin]);
const receipts = (popup) => popup.evaluate(() => window.receipts);
const dialog = (page) => page.locator('#ext-accounts-paste-anilist');

test('the_hello_promises_a_receipt_and_a_hand_off_the_dialog_took_gets_one', async ({
  app,
  page,
  context,
}) => {
  const submits = await standIns(context);
  await page.goto('/settings?tab=integrations');
  const popup = await startLink(context, page);

  expect(await popup.evaluate(() => window.hellos[0])).toEqual({
    origin: app.baseURL,
    fromOpener: true,
    data: { type: 'ryokan-oauth-hello', provider: 'anilist', receipt: true },
  });

  await handOff(popup, TOKEN, app.baseURL);
  await expect
    .poll(() => receipts(popup), { message: 'the receipt' })
    .toEqual([{ origin: app.baseURL, data: { type: 'ryokan-oauth-received', provider: 'anilist' } }]);
  // The receipt means the dialog has the values, and the submit follows.
  await expect(dialog(page).locator('[data-ext-paste-value]')).toHaveValue('tok-1');
  await expect(dialog(page).locator('[data-ext-paste-state]')).toHaveValue('state-1');
  await expect(dialog(page).locator('[data-ext-paste-error]')).toHaveText('Stopped by the test');
  expect(submits).toEqual([{ access_token: 'tok-1', state: 'state-1' }]);

  // The attempt is over: no more hellos, and a second hand-off is not
  // answered or submitted again.
  const heard = await popup.evaluate(() => window.hellos.length);
  await handOff(popup, TOKEN, app.baseURL);
  await page.waitForTimeout(1200);
  expect(await popup.evaluate(() => window.hellos.length), 'the hello stopped').toBe(heard);
  expect(await receipts(popup)).toHaveLength(1);
  expect(submits).toHaveLength(1);
});

test('a_hand_off_the_dialog_cannot_take_gets_no_receipt', async ({ app, page, context }) => {
  const submits = await standIns(context);
  await page.goto('/settings?tab=integrations');
  const popup = await startLink(context, page);

  // Half a hand-off: nothing to submit, so nothing to confirm.
  await handOff(popup, { type: 'ryokan-oauth-anilist', access_token: 'tok-1' }, app.baseURL);
  // The right message from a window this attempt did not open. The
  // broker's origin hosts other pages too.
  const [stranger] = await Promise.all([
    context.waitForEvent('page'),
    page.evaluate((url) => { window.open(url, '_blank'); }, `${BROKER}/Ryokan/docs/`),
  ]);
  await stranger.waitForURL(`${BROKER}/**`);
  await handOff(stranger, TOKEN, app.baseURL);
  await page.waitForTimeout(600);
  expect(await receipts(popup), 'half a hand-off').toEqual([]);
  expect(await receipts(stranger), 'a window the attempt did not open').toEqual([]);
  await expect(dialog(page).locator('[data-ext-paste-value]')).toHaveValue('');
  expect(submits).toEqual([]);

  // Neither ended the attempt: the popup's whole hand-off still lands.
  await handOff(popup, TOKEN, app.baseURL);
  await expect.poll(() => receipts(popup), { message: 'the real one still lands' }).toHaveLength(1);
  await expect.poll(() => submits.length).toBe(1);
});

test('a_closed_dialog_gives_the_attempt_up', async ({ app, page, context }) => {
  const submits = await standIns(context);
  await page.goto('/settings?tab=integrations');
  const popup = await startLink(context, page);

  await page.keyboard.press('Escape');
  await expect(dialog(page)).toBeHidden();
  await handOff(popup, TOKEN, app.baseURL);
  await page.waitForTimeout(600);
  expect(await receipts(popup)).toEqual([]);
  expect(submits).toEqual([]);
});

// The review's case: Connections reached by a boosted link, Link
// pressed, then Back. The tab used to go on saying hello with the
// dialog gone, answer the hand-off, and lose the token.
test('leaving_the_page_gives_the_attempt_up', async ({ app, page, context }) => {
  const submits = await standIns(context);
  await page.goto('/settings?tab=general');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await clickSidebarLink(page, '/settings?tab=integrations', '/settings');
  const popup = await startLink(context, page);

  await page.goBack();
  await expect(dialog(page)).toHaveCount(0);
  // A hello already on its way may still land; after that, none.
  await page.waitForTimeout(600);
  const heard = await popup.evaluate(() => window.hellos.length);
  await handOff(popup, TOKEN, app.baseURL);
  await page.waitForTimeout(1200);
  expect(await popup.evaluate(() => window.hellos.length), 'the hello stopped').toBe(heard);
  expect(await receipts(popup)).toEqual([]);
  expect(submits).toEqual([]);
});
