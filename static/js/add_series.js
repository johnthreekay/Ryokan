// Add New page (templates/add.html): search AniList or MAL, click a
// result's poster, choose which episodes to monitor, and confirm. Nothing
// is added until the dialog's Add button, so leaving the dialog adds nothing.
//
// Under hx-boost this file re-executes on each swap-in, so module-scope
// names are `var` and listeners are registered once on `window` flags.

function getTitleByLang(entry, lang) {
    if (lang === 'native') return entry.title_native || entry.title_romaji || entry.title_english || '';
    if (lang === 'romaji') return entry.title_romaji || entry.title_english || entry.title_native || '';
    return entry.title_english || entry.title_romaji || entry.title_native || '';
}

// Per-search provider: AniList by default, MAL via the Source toggle.
// Kept for the session and in the address (`?source=mal`), not in
// localStorage: a new session starts on AniList by design. On `window` so
// the input's `hx-vals='js:...'` can read it across a boosted re-execute.
window.currentSearchSource = window.currentSearchSource || 'al';

function showSearchSource() {
    document.querySelectorAll('.search-source-toggle [data-source]').forEach(function (b) {
        var on = b.dataset.source === window.currentSearchSource;
        b.classList.toggle('btn-primary', on);
        b.classList.toggle('btn-secondary', !on);
        b.setAttribute('aria-pressed', on ? 'true' : 'false');
    });
}

// Keep the address in step with the page: the box's text as `?q=`, and
// `&source=mal` while MAL is the source. The entry is replaced, never
// pushed (a search per keystroke pause would bury Back). `history.state`
// is passed through because htmx keeps its own notes there.
function syncAddSearchUrl() {
    var input = document.getElementById('anilist-query');
    if (!input) return;
    var params = new URLSearchParams();
    var text = (input.value || '').trim();
    if (text) params.set('q', text);
    if (window.currentSearchSource === 'mal') params.set('source', 'mal');
    var query = params.toString();
    var url = window.location.pathname + (query ? '?' + query : '');
    if (url === window.location.pathname + window.location.search) return;
    try {
        window.history.replaceState(window.history.state, '', url);
    } catch (_) {}
}

// The input's `hx-on::config:request`: sync the address, and send no
// search for an empty box.
function beforeAddSearch(ev) {
    syncAddSearchUrl();
    var input = document.getElementById('anilist-query');
    if (!input || (input.value || '').trim()) return;
    ev.preventDefault();
    // The search for what was there a moment ago may still be out.
    window.htmx.trigger(input, 'htmx:abort');
    var results = document.getElementById('anilist-results');
    if (results) results.innerHTML = '';
}

function setSearchSource(btn) {
    window.currentSearchSource = btn.dataset.source;
    showSearchSource();
    syncAddSearchUrl();
    // `ryokan:search` is in the input's `hx-trigger`, so htmx re-issues
    // the `hx-get` with the updated `hx-vals`.
    var input = document.getElementById('anilist-query');
    if (input && (input.value || '').trim() && window.htmx) {
        window.htmx.trigger(input, 'ryokan:search');
    }
}

// The result whose poster opened the dialog, and the mode picked in it.
var _pendingEntry = null;
var _selectedMonitorMode = 'all';
// True from the dialog's Add until the server has answered.
var _addInFlight = false;

function setMonitorConfirmBusy(busy) {
    var btn = document.getElementById('monitor-confirm-btn');
    if (!btn) return;
    btn.disabled = busy;
    btn.textContent = busy ? 'Adding…' : 'Add';
}

// A result's poster: open the monitor dialog. The add request goes out
// from the dialog (`confirmAddSeries`), not here.
function addSeries(anilistId, btn) {
    // The entry is on the result card, whose poster calls this.
    const holder = btn.closest('[data-entry]') || btn;
    _pendingEntry = JSON.parse(holder.dataset.entry);
    // base.html sets this before first paint.
    const lang = document.documentElement.getAttribute('data-title-language') || 'english';
    const entry = _pendingEntry;
    const title = getTitleByLang(entry, lang) || entry.title_romaji || entry.title_english || 'this series';
    document.getElementById('monitor-series-title').textContent = title;
    // The rows are server-rendered; this only wires them on each open.
    const rows = document.querySelectorAll('#monitor-options .monitor-option-btn');
    rows.forEach(function (row) {
        row.onclick = function () { selectMonitorMode(row); };
    });
    const allRow = document.querySelector('#monitor-options .monitor-option-btn[data-mode="all"]');
    if (allRow) selectMonitorMode(allRow);
    setMonitorConfirmBusy(false);
    window.ryokanModal.open('monitor-modal');
}

function selectMonitorMode(btn) {
    document.querySelectorAll('#monitor-options .monitor-option-btn').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    _selectedMonitorMode = btn.dataset.mode;
}

// The dialog's Add: one request adds the series with the chosen
// `monitor_mode`. On success the page stays, a toast offers the series'
// page, and the search reruns so the card reads "In library". On failure
// the dialog stays with the choice made, so Add can be pressed again.
function confirmAddSeries() {
    const entry = _pendingEntry;
    if (!entry || _addInFlight) return;
    _addInFlight = true;
    setMonitorConfirmBusy(true);
    // The page can be left and returned to (Back/Forward) while the
    // request is out, with the dialog reopened for another series by the
    // time this one answers: only touch the dialog if it is still this one.
    const opening = window.ryokanModal.opening('monitor-modal');
    const shown = () => !!opening && window.ryokanModal.opening('monitor-modal') === opening;
    const lang = document.documentElement.getAttribute('data-title-language') || 'english';
    const shownTitle = getTitleByLang(entry, lang) || entry.title_romaji || entry.title_english || '';

    fetch('/api/library/add', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
            anilist_id: entry.id,
            mal_id: entry.id_mal || null,
            title: entry.title_english || entry.title_romaji || entry.title_native,
            title_romaji: entry.title_romaji || '',
            title_english: entry.title_english || '',
            title_native: entry.title_native || '',
            cover_url: entry.cover_url,
            format: entry.format,
            status: entry.status,
            episodes: entry.episodes,
            // The series folder is named once, at add time, and a
            // template with {series.year} (or two series sharing a title)
            // needs the year then.
            season_year: entry.season_year || null,
            monitor_mode: _selectedMonitorMode,
        })
    })
    .then(async r => {
        // The handler's errors are plain text.
        const text = await r.text();
        if (!r.ok) throw new Error(text.trim() || 'The server answered ' + r.status + '.');
        let data = {};
        try { data = JSON.parse(text); } catch (_) {}
        return data;
    })
    .then(data => {
        if (shown()) {
            _addInFlight = false;
            _pendingEntry = null;
            setMonitorConfirmBusy(false);
            window.ryokanModal.close('monitor-modal');
        }
        // `warning`: added, but something is not as asked (e.g. the
        // monitor mode could not be saved).
        const warning = data && data.warning ? String(data.warning) : '';
        const toast = {
            kind: warning ? 'warn' : 'success',
            category: 'library',
            title: 'Added to library',
            body: warning ? shownTitle + '. ' + warning : shownTitle,
        };
        if (data && data.id) {
            toast.actions = [{
                label: 'Open',
                onClick: function () { window.location.assign('/series/' + data.id); },
            }];
        }
        window.ryokanToast(toast);
        const input = document.getElementById('anilist-query');
        if (input && (input.value || '').trim() && window.htmx) {
            window.htmx.trigger(input, 'ryokan:search');
        }
    })
    .catch(err => {
        if (shown()) {
            _addInFlight = false;
            setMonitorConfirmBusy(false);
        }
        window.ryokanToast({
            kind: 'error',
            category: 'library',
            title: 'Series not added',
            body: err && err.message ? err.message : 'The request did not reach the server.',
        });
    });
}

// The dialog closes freely, except while its Add is on the way: closing
// then would hide a request that still adds the series. Registered once.
if (!window.__ryokanMonitorPickerBound) {
    window.__ryokanMonitorPickerBound = true;
    document.addEventListener('ryokan:modal-close', function (ev) {
        if (!ev.target || ev.target.id !== 'monitor-modal') return;
        if (window.__ryokanMonitorPickerClosing) window.__ryokanMonitorPickerClosing(ev);
    });
}
// The newest copy of this file answers for the listener above.
window.__ryokanMonitorPickerClosing = function (ev) {
    if (_addInFlight) ev.preventDefault();
};

// A click anywhere on a result card that is not on its own control is
// passed to the poster. Registered once.
if (!window.__ryokanAddResultClickBound) {
    window.__ryokanAddResultClickBound = true;
    document.addEventListener('click', function (ev) {
        var target = ev.target instanceof Element ? ev.target : null;
        if (!target || target.closest('a, button')) return;
        var card = target.closest('.add-result');
        var cover = card ? card.querySelector('.add-result-cover') : null;
        if (cover) cover.click();
    });
}

// `/library/add?q=...` arrives with the box filled: run that search on
// mount (also after a boosted swap, once htmx has processed the input).
var mountAddSeriesPage = function () {
    var input = document.getElementById('anilist-query');
    if (!input) return;
    if (input.dataset.ryokanAddMounted === '1') return;
    input.dataset.ryokanAddMounted = '1';
    // The source in the address wins (refresh, Back, a kept link).
    // Otherwise the session's choice stays and the address follows it, so
    // a top-bar search doesn't run on MAL under an AniList label.
    var asked = new URLSearchParams(window.location.search).get('source');
    if (asked === 'mal' || asked === 'al') window.currentSearchSource = asked;
    showSearchSource();
    syncAddSearchUrl();
    input.focus();
    // On a full load this runs before DOMContentLoaded, when htmx wires
    // the input, and a trigger sent earlier reaches no listener. The
    // timeout puts it after htmx's own handler in both cases.
    var runSearch = function () {
        if ((input.value || '').trim() && window.htmx) {
            window.htmx.trigger(input, 'ryokan:search');
        }
    };
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', function () {
            setTimeout(runSearch, 0);
        }, { once: true });
    } else {
        setTimeout(runSearch, 0);
    }
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('add-series', {
        check: function () { return !!document.getElementById('anilist-query'); },
        mount: mountAddSeriesPage,
    });
} else {
    mountAddSeriesPage();
}
