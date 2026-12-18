// Shared helpers for the series page. Loaded BEFORE every other
// `series_*.js` file so the SD Proxy + escape/format helpers are
// guaranteed-available when the per-feature files run their own
// module-scope bootstrap code (the score-breakdown panel
// position-on-open IIFE in series_interactive_search.js, etc).
//
// Per CLAUDE.md "Per-page JS quirks under hx-boost": every top-level
// declaration is `var` (not `let` / `const`) because hx-boost re-
// executes this script on every body-swap nav-back. Top-level `let`
// / `const` would throw "redeclaration" SyntaxError on the second
// execution and silently kill the whole script.

// Per-series data lookup. Was previously a module-scope const that
// snapshotted `series-data`'s dataset at script-load time. That broke
// under body-wide hx-boost (PR 140): navigating from Series A to Series
// B swaps the body in place — and even though hx-boost re-runs this
// script on every nav-back, leaked `setInterval` callbacks (e.g. an
// older download-progress poller from a prior visit) close over the
// SD reference captured at THEIR script-load time, not the current
// dataset. With a `const` snapshot, those leaked callbacks would keep
// hitting Series A's API while the user was on Series B (cross-series
// grab history, wrong-target deletes, etc.).
//
// A Proxy that reads `document.getElementById('series-data')?.dataset`
// fresh on every property access keeps all the existing `SD.foo`
// callsites unchanged while making them safe regardless of which
// closure scope they were captured in. The element lookup is
// microsecond-fast and dataset returns a live DOMStringMap, so the
// performance cost is negligible compared to the network calls these
// values feed into. The poller leak itself is fixed in series.js by
// stashing the timer handle on `window`; this Proxy is defense-in-depth.
var SD = new Proxy({}, {
    get(_target, prop) {
        const el = document.getElementById('series-data');
        return el ? el.dataset[prop] : undefined;
    },
});

// `&by=anilist` for an `/api/series/${SD.id}/...` call when `SD.id` is
// an AniList id (the page of a series not in the library), else ''.
// Those endpoints read a bare id as a library id first, so an untracked
// page's search ran for whichever library series had that internal id.
// Append after a query string that already has a `?`.
function seriesIdKindParam() {
    return SD.idKind === 'anilist' ? '&by=anilist' : '';
}

// The page a request is sent from: `#series-data`, an element a boosted
// navigation replaces. A move from one series to another cancels no
// request, and both pages have the same table, so an answer is used
// only while this is still the element it was when the request went
// out. An answer for the series that was left used to be drawn on the
// rows of the one on screen, by episode number, until a reload.
function seriesPage() {
    return document.getElementById('series-data');
}

// What one of the page's JSON endpoints answered: its JSON, or for an
// error status an Error holding the handler's own sentence. A handler
// answers an error as plain text ("Download client not configured",
// "AniList unavailable ..."), which `resp.json()` reads as nothing, so
// a failed search, add or cancel said "Auto search failed" and no more.
// A page of markup (a proxy's error page) is not a sentence.
async function readAnswer(resp, fallback) {
    const text = await resp.text();
    let data = null;
    try { data = JSON.parse(text); } catch (_) {}
    if (!resp.ok) {
        const plain = text.trim();
        const said = (data && data.message) || (plain && plain.charAt(0) !== '<' ? plain.slice(0, 400) : '');
        throw new Error(said || fallback);
    }
    return data || {};
}

// Whether the document is on its way out (a reload, a full navigation)
// while a request is open: `left` turns true, and `done()` ends the
// watch. The browser fails every open request on the way out, and a
// search's `.catch` then turned its progress toast into "Auto search
// failed / Failed to fetch", which the next page restored as a sticky
// error for a search that carried on and grabbed. Left alone, a
// progress toast is restored by its id and follows the job to its end
// (the library's Refresh all does the same, index.js).
function watchPageLeaving() {
    const watch = { left: false };
    const mark = function () { watch.left = true; };
    window.addEventListener('beforeunload', mark, { once: true });
    window.addEventListener('pagehide', mark, { once: true });
    watch.done = function () {
        window.removeEventListener('beforeunload', mark);
        window.removeEventListener('pagehide', mark);
    };
    return watch;
}

// Title-language switching is handled entirely by CSS via the
// `html[data-title-language]` attribute set by the inline head script
// in base.html. No DOM walking here — doing it post-parse caused a
// visible flash of the english titles before they were swapped to
// romaji.

// Used by every `series_*.js` file that renders user-controlled strings
// into innerHTML: release titles, group names, file paths. The one
// HTML escaper is base.js's (quotes included, for attribute values);
// this is its name on this page.
var escHtml = window.ryokanEscapeHtml;

// Per-file size renderer for grab-history rows + episode-detail "Size"
// column. Diverges from `formatSeasonSize` in series.js (which mirrors
// the server's `services::media::format_size` shape exactly so JS-driven
// updates look identical to a fresh render). This one is the older
// frontend convention used in the modal table; both end up reading
// "GiB" / "MiB" but with slightly different rounding rules and the
// difference is load-bearing for the snapshot tests on those rows.
// Don't unify them.
function formatBytes(bytes) {
    if (!bytes || bytes <= 0) return '';
    const gb = bytes / (1024 * 1024 * 1024);
    if (gb >= 1) return gb.toFixed(1) + ' GiB';
    const mb = bytes / (1024 * 1024);
    if (mb >= 1) return Math.round(mb) + ' MiB';
    // A small file (a `.strm` stub, a subtitle) read "0 MiB".
    return Math.max(1, Math.round(bytes / 1024)) + ' KiB';
}

// A download's speed, with a decimal where a size has none. In whole
// MiB anything under half a MiB a second read "0 MiB/s", which looks
// stalled.
function formatSpeed(bytesPerSecond) {
    if (!bytesPerSecond || bytesPerSecond <= 0) return '';
    const mb = bytesPerSecond / (1024 * 1024);
    if (mb >= 1) return mb.toFixed(1) + ' MiB/s';
    return Math.max(1, Math.round(bytesPerSecond / 1024)) + ' KiB/s';
}

