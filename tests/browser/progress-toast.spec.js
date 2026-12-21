// The SSE progress toast (`ryokanProgressToast` in `static/js/base.js`)
// against `/api/progress/{id}/stream`. Handler tests can't see the
// EventSource, the `progress` listener or update / finalize; this can.

import { test, expect, exec, fixtureErrors } from './harness.js';

/**
 * Pre-seed info, info, success (terminal) under `progressId` through
 * `__test/progress-emit`. The POST needs an Origin for the CSRF check.
 */
function emitProgress(app, progressId) {
  return fetch(`${app.baseURL}/__test/progress-emit?progress_id=${progressId}`, {
    method: 'POST',
    headers: { Cookie: `session=${app.session}`, Origin: app.baseURL },
  });
}

/**
 * Read `read()` up to `tries` times, `intervalMs` apart, until `done`
 * holds. Resolves to whether it did; asserts nothing.
 */
async function sawWithin(page, tries, intervalMs, read, done) {
  for (let i = 0; i < tries; i++) {
    const text = await read().catch(() => '');
    if (done(text)) return true;
    await page.waitForTimeout(intervalMs);
  }
  return false;
}

// Three buffered events reach the toast and the terminal one finalizes it.
// Only the terminal title is checked: intermediate ones may arrive batched
// depending on the browser's chunk buffering.
test('progress_toast_streams_buffered_events_and_finalizes_on_terminal', async ({ app, page }) => {
  const progressId = `p_test_${Date.now()}`;

  // Emit everything first so the stream drains and closes at once, with
  // no timing to race.
  const resp = await emitProgress(app, progressId);
  expect(resp.status, 'fixture pre-seed must succeed').toBe(200);

  // The fixture calls `ryokanProgressToast` at DOMContentLoaded.
  await page.goto(`/__test/progress-toast-fixture?progress_id=${progressId}`);

  const stack = page.locator('#ryokan-toast-stack');
  await stack.waitFor({ state: 'attached', timeout: 5000 });

  const sawTerminal = await sawWithin(
    page,
    40,
    150,
    () => stack.innerText(),
    (text) => text.includes('All done'),
  );
  const errors = await fixtureErrors(page);
  expect(
    sawTerminal,
    "SSE toast must surface the terminal event title; toast stack never showed 'All done': " +
      "indicates EventSource didn't open, message listener didn't fire, or finalize() didn't run; " +
      `fixture script errors: ${JSON.stringify(errors)}`,
  ).toBe(true);
});

test('finished_progress_toast_follows_a_full_navigation_exactly_once', async ({ app, page }) => {
  // Live toasts are recorded in sessionStorage and rebuilt on the next
  // full load. A finished one with time left appears exactly once: the
  // old follower dies with the document and restore consumes the record.
  const progressId = `p_follow_${process.hrtime.bigint()}`;

  const resp = await emitProgress(app, progressId);
  expect(resp.status).toBe(200);

  await page.goto(`/__test/progress-toast-fixture?progress_id=${progressId}`);
  const stack = page.locator('#ryokan-toast-stack');
  await stack.waitFor({ state: 'attached', timeout: 5000 });
  await sawWithin(
    page,
    30,
    100,
    () => stack.innerText(),
    (text) => text.includes('All done'),
  );

  const newId = `p_follow_b_${progressId}`;
  await page.goto(`/__test/progress-toast-fixture?progress_id=${newId}`);

  const newStack = page.locator('#ryokan-toast-stack');
  await newStack.waitFor({ state: 'attached', timeout: 5000 });
  const text = await newStack.innerText().catch(() => '');
  expect(
    text.split('All done').length - 1,
    `the finished toast follows the user to the next page exactly once; got: ${JSON.stringify(text)}`,
  ).toBe(1);
  expect(
    text.includes('Initializing'),
    `the new page's own toast opens next to it; got: ${JSON.stringify(text)}`,
  ).toBe(true);
  // The restored toast is a plain finished toast: no spinner, and it
  // still dismisses on its own.
  const spinners = await exec(
    page,
    "return Array.from(document.querySelectorAll('.ryokan-toast')).map(function (t) { var s = t.querySelector('.ryokan-toast-spinner'); return getComputedStyle(s).display; });",
  );
  const states = Array.isArray(spinners) ? spinners : [];
  expect(
    states.filter((d) => d === 'none').length,
    `the finished toast shows no spinner; spinner states: ${JSON.stringify(states)}`,
  ).toBeGreaterThanOrEqual(1);
  const gone = await sawWithin(
    page,
    60,
    150,
    () => newStack.innerText(),
    (t) => !t.includes('All done'),
  );
  expect(gone, 'the restored toast keeps its auto-dismiss').toBe(true);
});

test('running_progress_toast_survives_a_boosted_swap_with_its_follower', async ({ app, page }) => {
  // A running toast is carried across a boosted swap with its
  // EventSource open, and later events finish it there.
  const progressId = `p_boost_${process.hrtime.bigint()}`;

  // Not seeded yet: the toast opens on "Initializing" with the spinner
  // and waits.
  await page.goto(`/__test/progress-toast-fixture?progress_id=${progressId}`);
  await page
    .locator('#ryokan-toast-stack .ryokan-toast')
    .first()
    .waitFor({ state: 'attached', timeout: 5000 });
  const spinnerBefore = await exec(
    page,
    "return getComputedStyle(document.querySelector('.ryokan-toast-spinner')).display;",
  );
  expect(
    typeof spinnerBefore === 'string' ? spinnerBefore : '',
    'a running progress toast shows its spinner',
  ).not.toBe('none');

  // Follow the boosted link. The new body carries the old toast.
  await page.locator('#fixture-nav').click();
  await page
    .locator('#fixture-page[data-fixture-progress$="-hop"]')
    .first()
    .waitFor({ state: 'attached', timeout: 5000 });
  const stack = page.locator('#ryokan-toast-stack .ryokan-toast').first();
  await stack.waitFor({ state: 'attached', timeout: 5000 });
  const text = await stack.innerText().catch(() => '');
  expect(
    text.includes('Initializing'),
    `the running toast is still on screen after the swap; got: ${JSON.stringify(text)}`,
  ).toBe(true);

  const resp = await emitProgress(app, progressId);
  expect(resp.status).toBe(200);

  const whole = page.locator('#ryokan-toast-stack');
  const sawTerminal = await sawWithin(
    page,
    40,
    150,
    () => whole.innerText(),
    (t) => t.includes('All done'),
  );
  const errors = await fixtureErrors(page);
  expect(
    sawTerminal,
    'the follower carried across the swap must receive the terminal event; ' +
      `fixture script errors: ${JSON.stringify(errors)}`,
  ).toBe(true);
  const count = await exec(
    page,
    "return document.querySelectorAll('#ryokan-toast-stack .ryokan-toast').length;",
  );
  expect(count, 'one toast, not a carried one plus a new one').toBe(1);
  const spinnerAfter = await exec(
    page,
    "return getComputedStyle(document.querySelector('.ryokan-toast-spinner')).display;",
  );
  expect(
    typeof spinnerAfter === 'string' ? spinnerAfter : '',
    'the spinner goes with the terminal event',
  ).toBe('none');
});
