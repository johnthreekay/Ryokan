// Add New page (templates/add.html): search AniList or MAL, add a result,
// then choose which episodes to monitor. This was the Add Series dialog
// on the library page; it moved here with the page so a search has a
// URL.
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
// session, reset by a hard reload (no localStorage: explicit each
// session by design). It lives on `window` so the input's
// `hx-vals='js:...'` expression can read it without reaching for a
// module-scope name across a boosted re-execute.
window.currentSearchSource = window.currentSearchSource || 'al';

function setSearchSource(btn) {
    window.currentSearchSource = btn.dataset.source;
    document.querySelectorAll('.search-source-toggle .btn-pill').forEach(b => {
        b.classList.toggle('active', b === btn);
    });
    // Re-fire the search with the new source: `ryokan:search` is in
    // the input's `hx-trigger`, so htmx re-issues the `hx-get` with
    // the updated `hx-vals`.
    var input = document.getElementById('anilist-query');
    if (input && (input.value || '').trim() && window.htmx) {
        window.htmx.trigger(input, 'ryokan:search');
    }
}

var _pendingSeriesId = null;
var _selectedMonitorMode = 'all';

function addSeries(anilistId, btn) {
    const entry = JSON.parse(btn.dataset.entry);
    btn.disabled = true;
    btn.textContent = '...';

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
        })
    })
    .then(async r => {
        let data = {};
        try { data = await r.json(); } catch (_) {}
        if (!r.ok) throw new Error(data.message || 'Add failed');
        return data;
    })
    .then(data => {
        btn.textContent = 'Added';
        btn.classList.add('btn-success');
        _pendingSeriesId = data.id;
        _selectedMonitorMode = 'all';
        // The language the page is showing titles in: base.html sets
        // the attribute before first paint, from the browser's saved
        // choice or the server's setting.
        const lang = document.documentElement.getAttribute('data-title-language') || 'english';
        const title = getTitleByLang(entry, lang) || entry.title_romaji || entry.title_english || 'this series';
        document.getElementById('monitor-series-title').textContent = title;
        document.querySelectorAll('.monitor-option-btn').forEach(b => b.classList.remove('active'));
        const allBtn = document.querySelector('.monitor-option-btn[data-mode="all"]');
        if (allBtn) allBtn.classList.add('active');
        window.ryokanModal.open('monitor-modal');
    })
    .catch(() => {
        btn.textContent = 'Error';
        btn.classList.add('btn-error');
        btn.disabled = false;
    });
}

function selectMonitorMode(btn) {
    document.querySelectorAll('.monitor-option-btn').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    _selectedMonitorMode = btn.dataset.mode;
}

// Payload for the Confirm button's declarative `hx-post`
// (`hx-vals='js:'` in templates/add.html). With no series pending the
// server answers 400 and the button's error handler goes to the
// library.
function confirmMonitoringVals() {
    return {
        series_id: _pendingSeriesId,
        monitor_mode: _selectedMonitorMode,
        auto_grab: true,
    };
}

// The monitor picker has no way out but Confirm, on purpose (no X): by
// the time it shows, the series is in the library, and leaving by
// Escape or a click outside left it there in its default mode with no
// search started and the page still saying "Added". The dialog
// controller asks before it closes one; this says no.
if (!window.__ryokanMonitorPickerStays) {
    window.__ryokanMonitorPickerStays = true;
    document.addEventListener('ryokan:modal-close', function (ev) {
        if (ev.target && ev.target.id === 'monitor-modal') ev.preventDefault();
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
    // The Source choice is kept for the session while the page always
    // arrives with AniList marked: show the one that is in force, or a
    // search opened from the top bar ran on MAL under an AniList label.
    document.querySelectorAll('.search-source-toggle .btn-pill').forEach(function (b) {
        b.classList.toggle('active', b.dataset.source === window.currentSearchSource);
    });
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
