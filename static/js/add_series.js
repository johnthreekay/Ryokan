// Add New page (templates/add.html): search AniList or MAL, click a
// result's poster, choose which episodes to monitor, and confirm. The series
// is added by the dialog's Add button and not before, so leaving the
// dialog adds nothing. This was the Add Series dialog on the library
// page; it moved here with the page so a search has a URL.
//
// Under hx-boost this file re-executes each time the page is swapped
// in, so module-scope names are `var` and the one listener it needs is
// registered through the page lifecycle helper.

function getTitleByLang(entry, lang) {
    if (lang === 'native') return entry.title_native || entry.title_romaji || entry.title_english || '';
    if (lang === 'romaji') return entry.title_romaji || entry.title_english || entry.title_native || '';
    return entry.title_english || entry.title_romaji || entry.title_native || '';
}

// Per-search provider override. Defaults to AniList; the Source toggle
// flips it to MAL. Remembered across visits to the page within the
// session, and written into the page's address (`?source=mal`), so a
// reload keeps it. Not in localStorage: a new session starts on
// AniList by design. It lives on `window` so the input's
// `hx-vals='js:...'` expression can read it without reaching for a
// module-scope name across a boosted re-execute.
window.currentSearchSource = window.currentSearchSource || 'al';

// Draw the pair of source buttons for the source in force: that one
// filled, the other outlined, and `aria-pressed` to match.
function showSearchSource() {
    document.querySelectorAll('.search-source-toggle [data-source]').forEach(function (b) {
        var on = b.dataset.source === window.currentSearchSource;
        b.classList.toggle('btn-primary', on);
        b.classList.toggle('btn-secondary', !on);
        b.setAttribute('aria-pressed', on ? 'true' : 'false');
    });
}

// Keep the page's address in step with what it is showing: the text in
// the box as `?q=`, and `&source=mal` while MyAnimeList is the source
// (AniList, the default, is left out). Called as each search goes out
// (`beforeAddSearch`), when the source changes, and
// when the page opens. Typing used to leave the address as it was, so
// a refresh brought back an empty page, or whatever search the page
// had been opened with. The entry is replaced, never added to: a
// search per keystroke pause would otherwise bury Back. `history.state`
// is passed through, since htmx keeps its own notes there.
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

// As a search goes out (the input's `hx-on::config:request`): the
// address follows it, and a box with nothing in it searches for
// nothing. That used to be asked of the provider all the same, and the
// page said "No results found." under an empty box.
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
    // Re-fire the search with the new source: `ryokan:search` is in
    // the input's `hx-trigger`, so htmx re-issues the `hx-get` with
    // the updated `hx-vals`.
    var input = document.getElementById('anilist-query');
    if (input && (input.value || '').trim() && window.htmx) {
        window.htmx.trigger(input, 'ryokan:search');
    }
}

// The result whose poster opened the dialog, and the mode picked
// in it. Nothing has been sent yet while these are set.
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

// A result's poster: open the monitor dialog for it. The request
// goes out from the dialog (`confirmAddSeries`). It used to go out
// here, so the result read "Added" before any choice was made and
// the dialog could not be left without the series staying in the
// library.
function addSeries(anilistId, btn) {
    // The entry is on the result card, whose poster calls this.
    const holder = btn.closest('[data-entry]') || btn;
    _pendingEntry = JSON.parse(holder.dataset.entry);
    // The language the page is showing titles in: base.html sets
    // the attribute before first paint, from the browser's saved
    // choice or the server's setting.
    const lang = document.documentElement.getAttribute('data-title-language') || 'english';
    const entry = _pendingEntry;
    const title = getTitleByLang(entry, lang) || entry.title_romaji || entry.title_english || 'this series';
    document.getElementById('monitor-series-title').textContent = title;
    // The rows are rendered by the server (one list for every monitor
    // picker); this only wires them, each time the dialog opens.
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

// The dialog's Add button: one request adds the series with the chosen
// mode (`monitor_mode` on `/api/library/add`). On success the page
// stays: the dialog closes, a toast says so and offers the new series'
// page, and the search runs again so the server draws the result as
// "In library". (It used to go to the library after every add, which
// made adding several a round trip each.) On failure the dialog stays
// with the choice still made, so Add can be pressed again.
function confirmAddSeries() {
    const entry = _pendingEntry;
    if (!entry || _addInFlight) return;
    _addInFlight = true;
    setMonitorConfirmBusy(true);
    // The dialog as it is open now. It cannot be closed while the
    // request is out, but the page can be left and come back to (Back
    // and Forward), with the dialog open for another series by the
    // time this one answers.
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
            // template with {series.year} (or two series sharing a
            // title) needs the year then: left out, the folder had
            // no year for good although the search result carried it.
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
        // `warning`: the series is in, and something about it is not
        // as asked (its monitor mode could not be saved).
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
        // The results again, from the server, which now knows the
        // series: its card comes back as "In library".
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

// The dialog closes freely (Cancel, the X, Escape, a click outside),
// since nothing was added by opening it. Only while its Add is on the
// way does it stay: closing then would hide a request that still adds
// the series. Registered once; this file runs again with each visit.
if (!window.__ryokanMonitorPickerBound) {
    window.__ryokanMonitorPickerBound = true;
    document.addEventListener('ryokan:modal-close', function (ev) {
        if (!ev.target || ev.target.id !== 'monitor-modal') return;
        if (window.__ryokanMonitorPickerClosing) window.__ryokanMonitorPickerClosing(ev);
    });
}
// The newest copy of this file answers for the listener above: it
// holds the state, and its functions are the ones on the page.
window.__ryokanMonitorPickerClosing = function (ev) {
    if (_addInFlight) ev.preventDefault();
};

// A result card is one target, as a library card is: a click anywhere
// on it that is not on a control of its own (the poster, the title's
// link) is passed on to the poster, which opens the dialog or, for a
// result already in the library, follows its link. Registered once.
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

// `/library/add?q=toaru` arrives with the box filled in by the server:
// run that search as the page opens, and put the cursor in the box.
// Through the lifecycle helper so it also runs when a boosted
// navigation swaps the page in, after htmx has processed the input.
var mountAddSeriesPage = function () {
    var input = document.getElementById('anilist-query');
    if (!input) return;
    if (input.dataset.ryokanAddMounted === '1') return;
    input.dataset.ryokanAddMounted = '1';
    // The source in the address wins (a refresh, Back, a link someone
    // kept). Without one, the choice made earlier in the session stays
    // in force, and the address is brought in step with it: the page
    // arrives drawn for AniList, and a search opened from the top bar
    // would otherwise run on MAL under an AniList label.
    var asked = new URLSearchParams(window.location.search).get('source');
    if (asked === 'mal' || asked === 'al') window.currentSearchSource = asked;
    showSearchSource();
    syncAddSearchUrl();
    input.focus();
    // Not before htmx has wired the input. On a full load this file
    // runs ahead of DOMContentLoaded, which is when htmx processes the
    // page, and a trigger sent before that reaches no listener; the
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
