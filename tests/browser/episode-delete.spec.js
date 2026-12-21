// The episode delete's `ryokan-episode-deleted` HX-Trigger listener
// (singleton-guarded by `window.__ryokanSeriesListeners` in
// `series_episode_modal.js`) and the `updateEpisodeRow` call it makes.
// The rest of the delete flow is covered by
// `handlers::library::episodes` tests (`episodes_ci`).

import { test, expect, exec } from './harness.js';

test('ryokan_episode_deleted_event_flips_row_to_missing_state', async ({ page }) => {
  await page.goto('/__test/episode-delete-listener-fixture');

  const row = page.locator("tr[data-test-id='row-5']").first();
  await row.waitFor({ state: 'attached', timeout: 5000 });
  const preClass = (await row.getAttribute('class').catch(() => null)) ?? '';
  expect(
    preClass,
    `precondition: row must start in ep-row-have state; got class='${preClass}'`,
  ).toContain('ep-row-have');

  // The script is synchronous, so this should already hold; poll
  // briefly anyway.
  await expect
    .poll(() => exec(page, 'return !!window.__ryokanSeriesListeners;').catch(() => false), {
      timeout: 1500,
      intervals: [50],
      message:
        'series.js must register the singleton-guarded HX-Trigger listener; ' +
        '`window.__ryokanSeriesListeners` never became truthy. Likely a series.js ' +
        'load failure or the singleton-guard refactor lost its set-on-first-run.',
    })
    .toBe(true);

  // The shape `episode_delete_trigger` (`handlers::library::episodes`)
  // emits.
  await exec(
    page,
    `
    const ev = new CustomEvent('ryokan-episode-deleted', {
        detail: {
            ok: true,
            episode_number: 5,
            message: 'Episode 5 file removed.',
        }
    });
    document.body.dispatchEvent(ev);
    return true;
    `,
  );

  // `updateEpisodeRow` runs synchronously. The follow-up
  // `refreshEpisodeRows` fails silently against the fixture's stub
  // `series-data` (no `dbId`), which is fine.
  await expect
    .poll(
      async () => {
        const postClass = (await row.getAttribute('class').catch(() => null)) ?? '';
        return postClass.includes('ep-row-missing') && !postClass.includes('ep-row-have');
      },
      {
        timeout: 2000,
        intervals: [100],
        message:
          'row must flip from `ep-row-have` to `ep-row-missing` after the HX-Trigger event; ' +
          "indicates the listener didn't fire OR `updateEpisodeRow` lost its 'deleted' branch",
      },
    )
    .toBe(true);

  // The class flips first, so the check above passes even when the rest
  // of `updateEpisodeRow` throws (a missing constant left every live row
  // update half done). The status cell and error log pin the whole
  // function.
  const result = await exec(
    page,
    `
    const row = document.querySelector('[data-test-id="row-5"]');
    return [
        !!row.querySelector('.ep-col-status.ep-status-icon.ep-missing'),
        row.querySelector('.ep-col-quality').textContent.trim(),
        (window.__ryokanFixtureErrors || []).join(' | '),
    ];
    `,
  );
  const checks = Array.isArray(result) ? result : [];
  expect(checks[0], 'the status cell must show the missing icon').toBe(true);
  expect(checks[1], 'the status text must read Missing').toBe('Missing');
  expect(checks[2], 'the page must not throw while updating the row').toBe('');
});
