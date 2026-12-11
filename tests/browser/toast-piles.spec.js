// Toast piles.
//
// Toasts that say the same kind of thing share one place in the stack
// (`static/js/base.js`, "Piles"): the newest card, the edges of the
// older ones under it, and a count. Five grabs in a row used to be five
// cards down the sidebar. What is held here:
//
// - plain reports of one category are one pile showing one card; an
//   error, a running job and a toast with a button stay cards of their
//   own, and a job that ends goes on its pile as the newest;
// - the same toast again makes no second card: the one on screen
//   counts it;
// - an error stays until it is dismissed, and `duration: 0` keeps any
//   toast;
// - a press on the card or on its count opens the pile into its cards
//   and another closes it; the X on a closed pile dismisses all of it
//   and nothing else;
// - a pile is still a pile after a boosted navigation and after a full
//   page load;
// - opening and closing are shown in motion: the cards come out from
//   behind the pile's card and go back, the pile's card itself stays
//   where it was pressed (the pile opens upward in the sidebar and
//   downward under the top bar), and nothing moves for someone who
//   asked for less motion;
// - watched frame by frame, the motion has no fault a viewer would
//   see: the cards stand in for the pile's edges at either end, so
//   there is never a frame with nothing behind the pile's card, no
//   card is see-through, none changes width, and the pressed card does
//   not move;
// - the pulse of a counted toast is played once, not again on every
//   page;
// - in the docked sidebar the toasts have an area of their own at its
//   foot: the room under the last entry, with the sidebar ending where
//   the area begins, so no entry is ever under a toast; more toasts
//   than it holds and it scrolls, the newest in view, with none hidden.
//
// Every toast here has a long life and writes no log row, so nothing
// runs out or goes to the server while a check is made.

import { test, expect, assertHtmxLoaded, clickSidebarLink, withMessage } from './harness.js';

// A window tall enough that the sidebar's foot has room for every
// toast a test here fires, so none of them has to be scrolled to. The
// last test is the one about a foot too small for them.
async function open(page, height = 1400) {
  await page.setViewportSize({ width: 1280, height });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
}

// Fire toasts; each is `{kind, category, title, body, ...}`.
async function fire(page, toasts) {
  await page.evaluate((list) => {
    for (const t of list) window.ryokanToast({ log: false, duration: 120000, ...t });
  }, toasts);
}

const grab = (n) => ({
  kind: 'success',
  category: 'grab',
  title: 'Grabbed',
  body: `[Group] A Show - 0${n} (1080p)`,
});

const stack = (page) => page.locator('#ryokan-toast-stack');
const pile = (page, key) => page.locator(`.ryokan-toast-pile[data-pile="${key}"]`);
// The cards of a pile that are drawn.
const shown = (page, key) => pile(page, key).locator('.ryokan-toast:visible');
const count = (locator) => locator.locator('.ryokan-toast-count');

test('toasts_of_one_kind_share_a_pile', async ({ page }) => {
  await open(page);
  await fire(page, [grab(1), grab(2), grab(3)]);

  // One pile, three members, one card drawn: the newest.
  await expect(pile(page, 'grab')).toHaveCount(1);
  await expect(pile(page, 'grab')).toHaveAttribute('data-count', '3');
  await expect(pile(page, 'grab').locator('.ryokan-toast')).toHaveCount(3);
  await expect(shown(page, 'grab')).toHaveCount(1);
  await expect(shown(page, 'grab').locator('.ryokan-toast-body')).toHaveText('[Group] A Show - 03 (1080p)');
  // Its count says three and is the button that opens it.
  await expect(count(shown(page, 'grab'))).toHaveText('3');
  await expect(count(shown(page, 'grab'))).toBeEnabled();
  await expect(count(shown(page, 'grab'))).toHaveAttribute('aria-expanded', 'false');
  // Two edges under the card, drawn by the stylesheet.
  const edges = await pile(page, 'grab').evaluate((el) => [
    getComputedStyle(el, '::before').content,
    getComputedStyle(el, '::after').content,
  ]);
  expect(edges, 'the two edges of a pile of three').toEqual(['""', '""']);

  // What does not pile: an error of the same category, a running job,
  // and a toast with a button. Each is a card of its own in the stack.
  await fire(page, [
    { kind: 'error', category: 'grab', title: 'Grab failed', body: 'The client did not answer.' },
    { kind: 'info', category: 'grab', title: 'Searching', body: 'A Show', busy: true, sticky: true },
    { kind: 'success', category: 'grab', title: 'Deleted', body: 'One file.', actions: [{ label: 'Undo' }] },
  ]);
  await expect(stack(page).locator(':scope > .ryokan-toast')).toHaveCount(3);
  await expect(pile(page, 'grab')).toHaveAttribute('data-count', '3');

  // Another category is another pile, and a toast with no category
  // goes on the shared one.
  await fire(page, [
    { kind: 'info', category: 'library', title: 'Refreshed', body: 'A Show' },
    { kind: 'success', title: 'Copied', body: 'The key is on the clipboard.' },
  ]);
  await expect(pile(page, 'library')).toHaveAttribute('data-count', '1');
  await expect(pile(page, 'general')).toHaveAttribute('data-count', '1');
  // A pile of one is a plain card: no count, no edge.
  await expect(count(shown(page, 'library'))).toBeHidden();

  // A job that ends is a plain report, and goes on its pile as the
  // newest.
  await page.evaluate(() => {
    const job = window.ryokanToast({
      log: false,
      kind: 'info',
      category: 'library',
      title: 'Refreshing',
      body: 'B Show',
      busy: true,
      sticky: true,
    });
    job.finalize({ kind: 'success', title: 'Refresh complete', body: 'B Show', duration: 120000, log: false });
  });
  await expect(pile(page, 'library')).toHaveAttribute('data-count', '2');
  await expect(shown(page, 'library').locator('.ryokan-toast-title')).toHaveText('Refresh complete');
});

test('the_same_toast_again_counts_and_makes_no_card', async ({ page }) => {
  await open(page);
  const failed = { kind: 'error', category: 'grab', title: 'Grab failed', body: 'The client did not answer.' };
  await fire(page, [failed, failed, failed]);

  const cards = stack(page).locator('.ryokan-toast');
  await expect(cards).toHaveCount(1);
  await expect(count(cards)).toHaveText('3');
  // It opens nothing: there is one card, shown three times.
  await expect(count(cards)).toBeDisabled();

  // In a pile too: the card that says it again comes to the top, and
  // the pile counts every showing.
  await fire(page, [grab(1), grab(2), grab(1)]);
  await expect(pile(page, 'grab').locator('.ryokan-toast')).toHaveCount(2);
  await expect(shown(page, 'grab').locator('.ryokan-toast-body')).toHaveText('[Group] A Show - 01 (1080p)');
  await expect(count(shown(page, 'grab'))).toHaveText('3');

  // A different text is a different toast.
  await fire(page, [{ ...failed, body: 'The client refused the torrent.' }]);
  await expect(stack(page).locator(':scope > .ryokan-toast')).toHaveCount(2);
});

// An error with no time of its own stays until it is dismissed; a
// success, an info and a warning go after the usual 4 s. `duration: 0`
// keeps a toast of any kind (its comment said so and the code
// dismissed it at once).
test('an_error_stays_until_it_is_dismissed', async ({ page }) => {
  await page.clock.install();
  await open(page);
  await page.evaluate(() => {
    window.ryokanToast({ log: false, kind: 'error', title: 'Grab failed', body: 'The client refused the torrent.' });
    window.ryokanToast({ log: false, kind: 'success', category: 'grab', title: 'Grabbed', body: 'A release' });
    window.ryokanToast({ log: false, kind: 'warn', title: 'Indexer slow', body: 'It took 9 s.' });
    window.ryokanToast({ log: false, kind: 'info', title: 'Kept', body: 'No time of its own.', duration: 0 });
  });
  const cards = stack(page).locator('.ryokan-toast');
  await expect(cards).toHaveCount(4);

  await page.clock.runFor(10000);
  await expect(stack(page).locator('.ryokan-toast:not(.ryokan-toast-leaving)')).toHaveText([
    /Grab failed/,
    /Kept/,
  ]);

  await stack(page).locator('.ryokan-toast-error .ryokan-toast-close').click();
  await page.clock.runFor(1000);
  await expect(stack(page).locator('.ryokan-toast-error')).toHaveCount(0);
});

test('a_press_opens_the_pile_and_the_x_takes_all_of_a_closed_one', async ({ page }) => {
  await open(page);
  await fire(page, [
    grab(1),
    grab(2),
    grab(3),
    { kind: 'info', category: 'library', title: 'Refreshed', body: 'A Show' },
  ]);
  await expect(shown(page, 'grab')).toHaveCount(1);

  // A press on the card opens it into its three cards, oldest first.
  await shown(page, 'grab').locator('.ryokan-toast-body').click();
  await expect(pile(page, 'grab')).toHaveClass(/is-open/);
  await expect(shown(page, 'grab')).toHaveCount(3);
  await expect(shown(page, 'grab').locator('.ryokan-toast-body')).toHaveText([
    '[Group] A Show - 01 (1080p)',
    '[Group] A Show - 02 (1080p)',
    '[Group] A Show - 03 (1080p)',
  ]);
  await expect(count(shown(page, 'grab').last())).toHaveAttribute('aria-expanded', 'true');

  // Open, the X on a card takes that card alone.
  await shown(page, 'grab').first().hover();
  await shown(page, 'grab').first().locator('.ryokan-toast-close').click();
  await expect(pile(page, 'grab').locator('.ryokan-toast')).toHaveCount(2);
  await expect(count(shown(page, 'grab').last())).toHaveText('2');

  // A press on any of its cards closes it again; the count does both
  // from the keyboard.
  await shown(page, 'grab').first().locator('.ryokan-toast-body').click();
  await expect(pile(page, 'grab')).not.toHaveClass(/is-open/);
  await expect(shown(page, 'grab')).toHaveCount(1);
  await count(shown(page, 'grab')).focus();
  await page.keyboard.press('Enter');
  await expect(pile(page, 'grab')).toHaveClass(/is-open/);
  await page.keyboard.press('Enter');
  await expect(pile(page, 'grab')).not.toHaveClass(/is-open/);
  // The cards going back are drawn until they have arrived.
  await expect(shown(page, 'grab')).toHaveCount(1);

  // Closed, the X takes the whole pile, and nothing else.
  await shown(page, 'grab').hover();
  await shown(page, 'grab').locator('.ryokan-toast-close').click();
  await expect(pile(page, 'grab')).toHaveCount(0);
  await expect(stack(page).locator('.ryokan-toast')).toHaveCount(1);
  await expect(pile(page, 'library')).toHaveCount(1);
});

test('a_pile_follows_a_boosted_navigation_and_a_page_load', async ({ page }) => {
  await open(page);
  const failed = { kind: 'error', category: 'grab', title: 'Grab failed', body: 'The client did not answer.' };
  await fire(page, [grab(1), grab(2), grab(3), failed, failed]);
  await expect(pile(page, 'grab')).toHaveAttribute('data-count', '3');

  // A boosted navigation swaps the body; the stack stays as it stood.
  await clickSidebarLink(page, '/wanted', '/wanted');
  await expect(pile(page, 'grab')).toHaveAttribute('data-count', '3');
  await expect(shown(page, 'grab')).toHaveCount(1);
  await expect(count(shown(page, 'grab'))).toHaveText('3');
  // And the pile still works there.
  await shown(page, 'grab').locator('.ryokan-toast-body').click();
  await expect(shown(page, 'grab')).toHaveCount(3);
  await shown(page, 'grab').last().locator('.ryokan-toast-body').click();
  await expect(shown(page, 'grab')).toHaveCount(1);

  // A full load rebuilds the stack from the stored record: the pile is
  // a pile again, and the error still says it was shown twice.
  await page.reload();
  await withMessage(assertHtmxLoaded(page), 'htmx loaded after the reload');
  await expect(pile(page, 'grab')).toHaveAttribute('data-count', '3');
  await expect(shown(page, 'grab')).toHaveCount(1);
  await expect(shown(page, 'grab').locator('.ryokan-toast-body')).toHaveText('[Group] A Show - 03 (1080p)');
  const error = stack(page).locator(':scope > .ryokan-toast');
  await expect(error).toHaveCount(1);
  await expect(count(error)).toHaveText('2');
});

// The animations the pile's script started, by the id it gives them.
const pileMotion = (page) =>
  page.evaluate(() => document.getAnimations().filter((a) => a.id === 'ryokan-pile').length);
const motionDone = (page) =>
  page.evaluate(() =>
    Promise.all(
      document
        .getAnimations()
        .filter((a) => a.id === 'ryokan-pile')
        .map((a) => a.finished.catch(() => {})),
    ).then(() => true),
  );
// Press the pile's card and say, in the same breath, what was set in
// motion: how many of the cards behind it, and from where.
const pressPile = (page, key) =>
  page.evaluate((k) => {
    const pile = document.querySelector(`.ryokan-toast-pile[data-pile="${k}"]`);
    pile.querySelector('.ryokan-toast:not(.is-under) .ryokan-toast-body').click();
    const mine = (el) => el.getAnimations().filter((a) => a.id === 'ryokan-pile');
    const moving = [...pile.querySelectorAll('.ryokan-toast.is-under')].map(mine);
    const stack = document.getElementById('ryokan-toast-stack');
    // The toasts beside the pile, which make room or take it up.
    const beside = [...stack.querySelectorAll('.ryokan-toast')].filter((el) => !pile.contains(el)).flatMap(mine);
    const clock = (a) => `${a.effect.getTiming().duration}ms ${a.effect.getTiming().easing}`;
    return {
      under: moving.filter((list) => list.length === 1).length,
      from: moving.flat().map((a) => a.effect.getKeyframes()[0].transform),
      beside: beside.length,
      clocks: [...new Set([...moving.flat(), ...beside].map(clock))],
      // Whether the stack cuts off what is outside its box right now.
      cut: getComputedStyle(stack).overflowY,
    };
  }, key);
const topOf = (locator) => locator.evaluate((el) => Math.round(el.getBoundingClientRect().top));

test('opening_and_closing_a_pile_is_shown_in_motion', async ({ page }) => {
  await open(page);
  await fire(page, [
    { kind: 'info', category: 'library', title: 'Refreshed', body: 'A Show' },
    grab(1),
    grab(2),
    grab(3),
  ]);
  const card = pile(page, 'grab').locator('.ryokan-toast:not(.is-under)');
  // It slides in when it is first shown: where it stands is where it
  // is once that is over.
  await expect(card).not.toHaveClass(/ryokan-toast-entering/);
  const stood = await topOf(card);

  // Opening: both cards behind it are set moving, from the pile's
  // place (a shift, not where they end up).
  const opening = await pressPile(page, 'grab');
  expect(opening.under, 'cards set moving on opening').toBe(2);
  for (const from of opening.from) expect(from).toContain('translate(');
  // The toast over the pile glides out of the way, on the cards' own
  // time and curve.
  expect(opening.beside, 'toasts beside the pile set gliding').toBe(1);
  expect(opening.clocks, 'clocks in an opening pile').toHaveLength(1);
  // The stack goes on cutting off what is outside it, moving or not.
  expect(opening.cut, 'the stack while a pile opens').toBe('auto');
  await motionDone(page);
  expect(await pileMotion(page), 'animations left running after opening').toBe(0);
  await expect(shown(page, 'grab')).toHaveCount(3);
  // In the sidebar the stack stands on the window's foot, so the pile
  // opens upward: its card has not moved, and the older ones are over
  // it.
  expect(await topOf(card)).toBe(stood);
  expect(await topOf(shown(page, 'grab').first())).toBeLessThan(stood);

  // Closing: the cards going back are still drawn while they move,
  // out of the layout, and are put away when they have arrived.
  const closing = await pressPile(page, 'grab');
  expect(closing.under, 'cards set moving on closing').toBe(2);
  await expect(pile(page, 'grab')).toHaveClass(/is-closing/);
  // The layout is already the closed one, and the cards going back
  // are still where they stood in the taller stack: it is held at that
  // height, cutting off what it did, until they have arrived. They and
  // the toast following them down keep one time and one curve, so it
  // does not run into them.
  expect(closing.cut, 'the stack while a pile closes').toBe('auto');
  await expect(stack(page)).toHaveClass(/is-holding/);
  expect(closing.beside).toBe(1);
  expect(closing.clocks, 'clocks in a closing pile').toHaveLength(1);
  await motionDone(page);
  await expect(stack(page)).not.toHaveClass(/is-holding/);
  await expect(pile(page, 'grab')).not.toHaveClass(/is-closing/);
  await expect(shown(page, 'grab')).toHaveCount(1);
  expect(await pileMotion(page), 'animations left over after closing').toBe(0);
  expect(await topOf(card)).toBe(stood);

  // Asked for less motion: the pile is open at once and nothing moves.
  await page.emulateMedia({ reducedMotion: 'reduce' });
  const still = await pressPile(page, 'grab');
  expect(still.under).toBe(0);
  expect(await pileMotion(page)).toBe(0);
  await expect(shown(page, 'grab')).toHaveCount(3);
});

test('under_the_top_bar_a_pile_opens_downward', async ({ page }) => {
  // A phone: no docked sidebar, the stack hangs from the top bar.
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto('/');
  await withMessage(assertHtmxLoaded(page), 'htmx loaded');
  await fire(page, [grab(1), grab(2), grab(3)]);
  const card = pile(page, 'grab').locator('.ryokan-toast:not(.is-under)');
  await expect(card).not.toHaveClass(/ryokan-toast-entering/);
  const stood = await topOf(card);
  await pressPile(page, 'grab');
  await motionDone(page);
  await expect(shown(page, 'grab')).toHaveCount(3);
  // The pressed card is still where the finger is; the older ones are
  // under it, the oldest lowest.
  expect(await topOf(card)).toBe(stood);
  const older = pile(page, 'grab').locator('.ryokan-toast.is-under');
  expect(await topOf(older.last())).toBeGreaterThan(stood);
  expect(await topOf(older.first())).toBeGreaterThan(await topOf(older.last()));
});

// Without the docked sidebar the stack floats, under the page toolbar
// and not over it: an error stays until it is dismissed, and over the
// toolbar it covered Settings' Save or Wanted's Search all that long.
test('a_floating_stack_leaves_the_page_toolbar_free', async ({ page }) => {
  for (const width of [375, 800]) {
    await page.setViewportSize({ width, height: 812 });
    await page.goto('/');
    await withMessage(assertHtmxLoaded(page), 'htmx loaded');
    await fire(page, [{ kind: 'error', category: 'grab', title: 'Grab failed', body: 'The client did not answer.' }]);
    await expect(stack(page).locator('.ryokan-toast')).toHaveCount(1);
    const at = await page.evaluate(() => ({
      toolbar: document.querySelector('.page-toolbar').getBoundingClientRect().bottom,
      stack: document.getElementById('ryokan-toast-stack').getBoundingClientRect().top,
    }));
    expect(at.stack, `the stack's top at ${width}px`).toBeGreaterThanOrEqual(at.toolbar);
  }
});

test('a_counted_toast_pulses_once', async ({ page }) => {
  await open(page);
  const failed = { kind: 'error', category: 'grab', title: 'Grab failed', body: 'The client did not answer.' };
  await fire(page, [failed, failed]);
  const card = stack(page).locator(':scope > .ryokan-toast');
  await expect(count(card)).toHaveText('2');
  // The pulse is a class the card carries only while it plays. Left on
  // the card, it played again each time the stack was carried to the
  // next page.
  await expect(card).toHaveClass(/ryokan-toast-again/);
  await expect(card).not.toHaveClass(/ryokan-toast-again/);
  await clickSidebarLink(page, '/wanted', '/wanted');
  await expect(card).not.toHaveClass(/ryokan-toast-again/);
  const playing = await card.evaluate((el) => el.getAnimations().length);
  expect(playing, 'animations on the card after a navigation').toBe(0);
});

// Where the stack and the sidebar stand, and whether any entry the
// sidebar shows is under the stack.
const area = (page) =>
  page.evaluate(() => {
    const stack = document.getElementById('ryokan-toast-stack');
    const nav = document.getElementById('app-sidebar');
    const s = stack.getBoundingClientRect();
    const n = nav.getBoundingClientRect();
    const under = [...nav.querySelectorAll('.side-link')].filter((link) => {
      const r = link.getBoundingClientRect();
      // The part of the entry the sidebar shows.
      const top = Math.max(r.top, n.top);
      const bottom = Math.min(r.bottom, n.bottom);
      return bottom > top && bottom > s.top + 0.5 && top < s.bottom - 0.5;
    }).length;
    return {
      under,
      stackTop: Math.round(s.top),
      stackHeight: Math.round(s.height),
      sidebarBottom: Math.round(n.bottom),
      windowHeight: window.innerHeight,
      sidebarScrolls: nav.scrollHeight > nav.clientHeight + 1,
      stackScrolls: stack.scrollHeight > stack.clientHeight + 1,
      atNewest: Math.abs(stack.scrollTop + stack.clientHeight - stack.scrollHeight) < 2,
      drawn: [...stack.querySelectorAll('.ryokan-toast')].filter((t) => t.offsetHeight > 0).length,
      reserved: nav.style.getPropertyValue('--toast-area'),
      // Written on the sidebar, its one reader: on `<html>` it
      // restyled the whole document.
      onRoot: document.documentElement.style.getPropertyValue('--toast-area'),
    };
  });

// With no toast up, nothing is written: not on a page load, and not
// on the swaps of a boosted navigation, which run the toasts' sizing
// once for each element htmx processes.
test('no_toast_writes_no_toast_area', async ({ page }) => {
  await open(page);
  await clickSidebarLink(page, '/wanted', '/wanted');
  await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));
  const now = await area(page);
  expect(now.onRoot).toBe('');
  expect(now.reserved).toBe('');
  expect(now.sidebarBottom).toBe(now.windowHeight);
});

test('toasts_keep_to_their_area_at_the_sidebars_foot', async ({ page }) => {
  // A window where the sidebar's foot holds two or three cards.
  await open(page, 900);
  const failed = (n) => ({ kind: 'error', category: 'grab', title: 'Grab failed', body: `Release ${n} was refused.` });
  await fire(page, [1, 2, 3, 4, 5, 6, 7, 8].map(failed));
  await expect(stack(page).locator('.ryokan-toast')).toHaveCount(8);

  // No entry is under a toast: the sidebar ends where the area begins,
  // and its entries all still fit over it.
  let now = await area(page);
  expect(now.under, 'sidebar entries under the toasts').toBe(0);
  expect(now.sidebarBottom).toBe(now.stackTop);
  expect(now.reserved).toBe(`${now.stackHeight}px`);
  expect(now.onRoot).toBe('');
  expect(now.sidebarScrolls, 'the sidebar scrolls, with room for its entries').toBe(false);
  expect(now.stackTop + now.stackHeight).toBe(now.windowHeight);
  // Eight cards do not fit there. None is hidden: the area scrolls,
  // and shows the newest.
  expect(now.drawn).toBe(8);
  expect(now.stackScrolls).toBe(true);
  expect(now.atNewest).toBe(true);
  // Anywhere in the area, not only over a toast (the strip beside the
  // cards here).
  const scrolled = () => page.evaluate(() => document.getElementById('ryokan-toast-stack').scrollTop);
  const from = await scrolled();
  await page.mouse.move(5, now.stackTop + 40);
  await page.mouse.wheel(0, -200);
  await expect.poll(scrolled).toBeLessThan(from - 50);

  // A pile pressed in a stack that scrolls: its card stays where it is.
  await fire(page, [grab(1), grab(2), grab(3)]);
  const card = pile(page, 'grab').locator('.ryokan-toast:not(.is-under)');
  await expect(card).not.toHaveClass(/ryokan-toast-entering/);
  const stood = await topOf(card);
  await pressPile(page, 'grab');
  await motionDone(page);
  await expect(shown(page, 'grab')).toHaveCount(3);
  // To the pixel or one off: a card's height is not a whole number of
  // pixels, and how far a stack can scroll is.
  expect(Math.abs((await topOf(card)) - stood), 'how far the pressed card moved').toBeLessThanOrEqual(1);

  // A short window: the entries leave no room, the area takes its
  // least all the same, and the entries scroll over it. Still none is
  // under a toast.
  await page.setViewportSize({ width: 1280, height: 620 });
  await expect.poll(async () => (await area(page)).stackHeight).toBe(150);
  now = await area(page);
  expect(now.sidebarScrolls).toBe(true);
  expect(now.sidebarBottom).toBe(now.stackTop);
  expect(now.under).toBe(0);

  // The last toast gone, the sidebar has its whole height back.
  await page.evaluate(() => {
    const first = () => document.querySelector('.ryokan-toast:not(.ryokan-toast-leaving) .ryokan-toast-close');
    for (let x = first(); x; x = first()) x.click();
  });
  await expect(stack(page).locator('.ryokan-toast')).toHaveCount(0);
  now = await area(page);
  expect(now.reserved).toBe('0px');
  expect(now.sidebarBottom).toBe(now.windowHeight);
});

// Press the pile's card and watch the stack for `ms`, a look a frame.
// Counts what a viewer would see as a fault.
const watchPile = (page, key, ms = 600) =>
  page.evaluate(
    ([k, time]) =>
      new Promise((resolve) => {
        const stack = document.getElementById('ryokan-toast-stack');
        const pile = stack.querySelector(`.ryokan-toast-pile[data-pile="${k}"]`);
        const front = pile.querySelector('.ryokan-toast:not(.is-under)');
        const cards = [...stack.querySelectorAll('.ryokan-toast')];
        const widths = new Map();
        const stood = front.getBoundingClientRect().top;
        const tall = stack.getBoundingClientRect().height;
        const seen = { frames: 0, blinks: 0, faint: 0, reflows: 0, moved: 0, loose: 0, shrankAt: null };
        const start = performance.now();
        const look = () => {
          seen.frames += 1;
          // The stack cuts off what is outside its box on every frame,
          // and, when it is to be shorter, is not until the cards that
          // were in the taller box have left it.
          if (getComputedStyle(stack).overflowY === 'visible') seen.loose += 1;
          if (seen.shrankAt === null && stack.getBoundingClientRect().height < tall - 1) {
            seen.shrankAt = performance.now() - start;
          }
          const f = front.getBoundingClientRect();
          seen.moved = Math.max(seen.moved, Math.abs(f.top - stood));
          // The drawn edges, or a card of the pile showing past its
          // front card: one of the two is always there.
          const edge = ['::before', '::after'].some((pseudo) => {
            const style = getComputedStyle(pile, pseudo);
            return style.content !== 'none' && Number(style.opacity) > 0.05;
          });
          let beside = false;
          for (const card of cards) {
            const style = getComputedStyle(card);
            if (style.display === 'none') continue;
            if (!widths.has(card)) widths.set(card, card.offsetWidth);
            if (card.offsetWidth !== widths.get(card)) seen.reflows += 1;
            if (!pile.contains(card) || card === front) continue;
            if (Number(style.opacity) < 0.99) seen.faint += 1;
            const r = card.getBoundingClientRect();
            if (r.top < f.top - 1 || r.bottom > f.bottom + 1) beside = true;
          }
          if (!edge && !beside) seen.blinks += 1;
          if (performance.now() - start < time) requestAnimationFrame(look);
          else resolve(seen);
        };
        front.querySelector('.ryokan-toast-body').click();
        look();
      }),
    [key, ms],
  );

function expectNoFault(seen, when) {
  expect(seen.frames, `${when}: frames watched`).toBeGreaterThan(10);
  expect(seen.blinks, `${when}: frames with nothing behind the pile's card`).toBe(0);
  expect(seen.faint, `${when}: looks at a see-through card`).toBe(0);
  expect(seen.reflows, `${when}: looks at a card whose width had changed`).toBe(0);
  expect(seen.moved, `${when}: how far the pressed card moved`).toBeLessThanOrEqual(1);
  expect(seen.loose, `${when}: frames in which the stack cut nothing off`).toBe(0);
}

for (const [room, height] of [
  ['with room for it', 1400],
  // Closed the stack fits, open it does not: it starts to scroll, and
  // gets its bar, in the middle of the opening.
  ['in a stack it makes scroll', 900],
]) {
  test(`a_pile_in_motion_shows_no_fault ${room}`, async ({ page }) => {
    await open(page, height);
    await fire(page, [
      { kind: 'warn', category: 'library', title: 'Media root not reachable', body: '/mnt/media is not mounted.' },
      grab(1),
      grab(2),
      grab(3),
      grab(4),
    ]);
    const card = pile(page, 'grab').locator('.ryokan-toast:not(.is-under)');
    await expect(card).not.toHaveClass(/ryokan-toast-entering/);
    expectNoFault(await watchPile(page, 'grab'), 'opening');
    await expect(shown(page, 'grab')).toHaveCount(4);
    expectNoFault(await watchPile(page, 'grab'), 'closing');
    await expect(shown(page, 'grab')).toHaveCount(1);
  });
}

test('the_x_stands_beside_the_count', async ({ page }) => {
  await open(page);
  // A count of two figures, the widest there usually is.
  const failed = { kind: 'error', category: 'grab', title: 'Grab failed', body: 'The client did not answer.' };
  await fire(page, Array(12).fill(failed));
  const card = stack(page).locator(':scope > .ryokan-toast');
  await expect(count(card)).toHaveText('12');
  const x = card.locator('.ryokan-toast-close');
  const places = () =>
    card.evaluate((el) => {
      const n = el.querySelector('.ryokan-toast-count').getBoundingClientRect();
      const c = el.querySelector('.ryokan-toast-close').getBoundingClientRect();
      const style = (sel) => getComputedStyle(el.querySelector(sel)).opacity;
      return {
        countEnds: n.right,
        xStarts: c.left,
        // On one line: each one's middle is within the other's height.
        level: (c.top + c.bottom) / 2 > n.top && (c.top + c.bottom) / 2 < n.bottom,
        shown: [style('.ryokan-toast-count'), style('.ryokan-toast-close')],
      };
    });
  // In the sidebar, away from the pointer and under it: both are
  // there, the X after the count, neither over the other.
  await page.mouse.move(700, 300);
  let at = await places();
  expect(at.shown).toEqual(['1', '1']);
  expect(at.xStarts).toBeGreaterThanOrEqual(at.countEnds);
  expect(at.level).toBe(true);
  await card.hover();
  at = await places();
  expect(at.shown).toEqual(['1', '1']);
  expect(at.xStarts).toBeGreaterThanOrEqual(at.countEnds);
  await expect(x).toBeVisible();

  // And under the top bar on a phone, the same.
  await page.setViewportSize({ width: 375, height: 812 });
  at = await places();
  expect(at.shown).toEqual(['1', '1']);
  expect(at.xStarts).toBeGreaterThanOrEqual(at.countEnds);
  expect(at.level).toBe(true);
});

test('a_tall_pile_closing_stays_inside_a_stack_that_scrolled', async ({ page }) => {
  // The sidebar's foot holds two or three cards here. A pile of twelve
  // open, the stack scrolls; closed, it is one card and fits. Its cards
  // were drawn coming down across the sidebar from far over the stack,
  // because for as long as a pile moved the stack cut nothing off.
  await open(page, 900);
  await fire(page, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12].map((n) => ({ ...grab(1), body: `Release ${n}` })));
  const card = pile(page, 'grab').locator('.ryokan-toast:not(.is-under)');
  await expect(card).not.toHaveClass(/ryokan-toast-entering/);
  const scrolls = () =>
    page.evaluate(() => {
      const el = document.getElementById('ryokan-toast-stack');
      return el.scrollHeight > el.clientHeight + 1;
    });
  expect(await scrolls()).toBe(false);

  const opening = await watchPile(page, 'grab');
  expectNoFault(opening, 'opening');
  await expect(shown(page, 'grab')).toHaveCount(12);
  expect(await scrolls()).toBe(true);

  const closing = await watchPile(page, 'grab');
  expectNoFault(closing, 'closing');
  // The stack is the closed pile's height in the end, and was not
  // before its cards had come back under its edge: the motion takes a
  // quarter of a second.
  expect(closing.shrankAt, 'when the stack gave up the height it had').toBeGreaterThan(200);
  await expect(shown(page, 'grab')).toHaveCount(1);
  await expect(stack(page)).not.toHaveClass(/is-holding/);
  expect(await scrolls()).toBe(false);
});
