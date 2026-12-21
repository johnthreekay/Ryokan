// Shared helpers for the series page, loaded before the other
// `series_*.js` files so their module-scope code can use them. Top-level
// names are `var`: hx-boost re-executes this script, and a `let`/`const`
// redeclaration is a SyntaxError that kills the whole file.

// Per-series data, read from `#series-data` on every access. A snapshot
// taken at script load goes stale under hx-boost: a callback left over
// from series A's visit would keep using A's ids on series B's page.
var SD = new Proxy({}, {
    get(_target, prop) {
        const el = document.getElementById('series-data');
        return el ? el.dataset[prop] : undefined;
    },
});

// `&by=anilist` when `SD.id` is an AniList id (a series not in the
// library), else ''. Those endpoints read a bare id as a library id
// first. Append after a query string that already has a `?`.
function seriesIdKindParam() {
    return SD.idKind === 'anilist' ? '&by=anilist' : '';
}

// The page a request is sent from: `#series-data`, which every boosted
// navigation replaces. Navigation cancels no request and two series pages
// share their table's shape, so use an answer only while this is still
// the element it was when the request went out.
function seriesPage() {
    return document.getElementById('series-data');
}

// A JSON endpoint's answer: its JSON, or for an error status an Error
// holding the handler's own sentence (handlers answer errors as plain
// text, which `resp.json()` loses). Markup (a proxy's error page) falls
// back to `fallback`.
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

// Title language is pure CSS on `html[data-title-language]` (set in
// base.html's head): swapping titles in script flashed the wrong one.

// base.js's HTML escaper (quotes included), for every user-controlled
// string the series scripts put into innerHTML.
var escHtml = window.ryokanEscapeHtml;

// A file's size for the grab history and the episode facts.
function formatBytes(bytes) {
    if (!bytes || bytes <= 0) return '';
    const gb = bytes / (1024 * 1024 * 1024);
    if (gb >= 1) return gb.toFixed(1) + ' GiB';
    const mb = bytes / (1024 * 1024);
    if (mb >= 1) return Math.round(mb) + ' MiB';
    // Not "0 MiB" for a small file (a `.strm` stub, a subtitle).
    return Math.max(1, Math.round(bytes / 1024)) + ' KiB';
}

// A download's speed, with a decimal: whole MiB would show "0 MiB/s"
// under half a MiB a second, which looks stalled.
function formatSpeed(bytesPerSecond) {
    if (!bytesPerSecond || bytesPerSecond <= 0) return '';
    const mb = bytesPerSecond / (1024 * 1024);
    if (mb >= 1) return mb.toFixed(1) + ' MiB/s';
    return Math.max(1, Math.round(bytesPerSecond / 1024)) + ' KiB/s';
}

