// Manual import wizard (/library/import, issue #122).
//
// While a preview is scanning or an import is running, watch its
// progress job through the shared sticky toast and reload the page
// when the terminal event lands, so the user sees "Matching 12 of 50" /
// "Importing S01E07" tick up and then the finished preview or report
// without touching anything.
// Every control on the review is a plain form with hx-* attributes and
// htmx swaps the row. What the script adds there is further down: file
// lists that stay open across those swaps, the match search behaving
// like a menu, and the folder picker's path field.
//
// Registered through the page-lifecycle helper so a boosted nav away
// from the page tears the watcher down and a nav back re-arms it.

// Both long-running states (scanning, importing) render a block with
// `data-import-progress` (the job's progress id) and `data-session`
// (the wizard URL to come back to).
ryokanRegisterPageInit('import-progress', {
    check: function () { return !!document.querySelector('[data-import-progress]'); },
    mount: function () {
        var el = document.querySelector('[data-import-progress]');
        var progressId = el ? el.getAttribute('data-import-progress') : '';
        var id = el ? el.getAttribute('data-session') : '';
        if (!id || !progressId || !window.ryokanProgressToast) return;
        var importing = el.id === 'import-importing';
        window.__importScanToast = window.ryokanProgressToast({
            progressId: progressId,
            title: importing ? 'Importing...' : 'Scanning library...',
            category: 'library',
            onTerminal: function (ev) {
                window.__importScanToast = null;
                // A real terminal event: the session moved on;
                // re-render. An empty descriptor means the job was
                // already swept before we polled (very fast job, or a
                // stale tab): reload once to pick up whatever state
                // the session is in, but never loop on a session
                // that stays put with no job behind it.
                var key = 'ryokan-import-reload-' + progressId;
                var stage = ev && ev.stage;
                var already = false;
                try { already = sessionStorage.getItem(key) === '1'; } catch (_) {}
                if (!stage && already) return;
                try { sessionStorage.setItem(key, '1'); } catch (_) {}
                window.location.href = '/library/import?session=' + encodeURIComponent(id);
            }
        });
    },
    unmount: function () {
        var t = window.__importScanToast;
        window.__importScanToast = null;
        if (t && typeof t.dismiss === 'function') {
            try { t.dismiss(); } catch (_) {}
        }
    }
});

// Focus the picker's search box when a card's <details> opens. `toggle`
// doesn't bubble, so listen in the capture phase on the document; the
// handler is idempotent across boost re-executions because
// document-level listeners are replaced with the page's script.
if (!window.__importPickerFocusBound) {
    window.__importPickerFocusBound = true;
    // Only for one the user has just opened (a click on its summary,
    // which a key press on it also is). A row with no match is
    // rendered open, and a browser fires `toggle` for a `details` that
    // arrives open: the page jumped to the last such row and selected
    // its text on load and after every bar action.
    window.__importPickerOpenedAt = 0;
    document.addEventListener('click', function (ev) {
        var t = ev.target;
        if (t && t.closest && t.closest('details.import-picker > summary')) window.__importPickerOpenedAt = Date.now();
    }, true);
    document.addEventListener('toggle', function (ev) {
        var d = ev.target;
        if (!d || !d.matches || !d.matches('details.import-picker') || !d.open) return;
        if (Date.now() - window.__importPickerOpenedAt > 1000) return;
        var input = d.querySelector('input[type="search"]');
        if (input) { try { input.focus(); input.select(); } catch (_) {} }
    }, true);
}

// The folder picker (the start form's Browse button). The dialog and
// its rows are htmx's; this is the one step with no request behind it:
// "Use this folder" puts the folder shown into the form's field and
// closes the dialog. One listener on `document`, registered once (this
// file runs again with each visit), finding the field at click time.
if (!window.__ryokanImportBrowseBound) {
    window.__ryokanImportBrowseBound = true;
    document.addEventListener('click', function (ev) {
        var target = ev.target instanceof Element ? ev.target.closest('[data-use-folder]') : null;
        if (!target) return;
        var field = document.getElementById('import-path');
        if (field) {
            field.value = target.getAttribute('data-use-folder') || '';
            field.dispatchEvent(new Event('input', { bubbles: true }));
        }
        window.ryokanModal.close('import-browse-modal');
        if (field) field.focus();
    });
}

// ── The review's rows ───────────────────────────────────────────────
// Every control on a row is a form htmx posts, and the answer is the
// row again (or, from the bar, the whole list). Two things live in
// the browser and would be lost with the old markup, so they are put
// back after each swap: which rows have their files open, and nothing
// else. Both listeners sit on `document` and are registered once (this
// file runs again with each visit).

// Rows whose file list is open, by row index, for the preview in the
// address. A different preview starts empty.
function importOpenFiles() {
    var key = window.location.search;
    var store = window.__ryokanImportOpenFiles;
    if (!store || store.key !== key) {
        store = window.__ryokanImportOpenFiles = { key: key, rows: new Set() };
    }
    return store.rows;
}

// What closes like a menu: the match search and the pick lists.
function importPopSelector() {
    return 'details.import-picker-pop[open], details.import-pick[open]';
}

// A row's pick list opens under its trigger. Where that would run
// past the bar stuck to the bottom of the window (or past the window),
// and there is room above, it opens upward. The bar's own always do,
// from their markup.
function importPlaceMenu(pick) {
    var menu = pick.querySelector('.dropdown-menu');
    if (!menu || pick.closest('#import-confirm')) return;
    menu.classList.remove('dropdown-menu-up');
    var bar = document.getElementById('import-confirm');
    var stuck = bar && getComputedStyle(bar).position === 'sticky';
    var floor = stuck ? bar.getBoundingClientRect().top : window.innerHeight;
    var box = menu.getBoundingClientRect();
    var room = pick.getBoundingClientRect().top - box.height;
    if (box.bottom > floor - 4 && room > 60) menu.classList.add('dropdown-menu-up');
}

// The bar's box is drawn part-ticked from a mark the server writes
// (`data-partial`). `indeterminate` is the same state as a screen
// reader hears it, and only script can set it, so it is set from the
// mark when the page arrives and after each swap brings a new bar.
function importMarkPartial() {
    document.querySelectorAll('input[type="checkbox"][data-partial]').forEach(function (box) {
        box.indeterminate = true;
    });
}
importMarkPartial();

if (!window.__ryokanImportReviewBound) {
    window.__ryokanImportReviewBound = true;

    document.addEventListener('htmx:after:swap', function () { importMarkPartial(); });

    // `toggle` does not bubble, so it is caught on the way down.
    document.addEventListener('toggle', function (ev) {
        var panel = ev.target;
        if (!(panel instanceof Element)) return;
        if (panel.matches('details[data-import-files]')) {
            var rows = importOpenFiles();
            var idx = panel.getAttribute('data-import-files');
            if (panel.open) rows.add(idx); else rows.delete(idx);
        } else if (panel.matches('details.import-pick') && panel.open) {
            importPlaceMenu(panel);
        }
    }, true);

    // A swapped row comes back with its files closed: open the ones
    // that were open.
    document.addEventListener('htmx:after:swap', function () {
        var rows = importOpenFiles();
        if (!rows.size) return;
        document.querySelectorAll('details[data-import-files]').forEach(function (panel) {
            if (rows.has(panel.getAttribute('data-import-files'))) panel.open = true;
        });
    });

    // The match search behind the magnifier, and the pick lists
    // (Monitor on a row, Monitor and Files in the bar), close on a
    // click outside them and on Escape, like a menu. Opening another
    // one is a click outside this one (a key press on a <summary>
    // arrives as a click too), which is what keeps it to one open at
    // a time.
    document.addEventListener('click', function (ev) {
        var target = ev.target instanceof Element ? ev.target : null;
        document.querySelectorAll(importPopSelector()).forEach(function (panel) {
            if (!target || !panel.contains(target)) panel.open = false;
        });
    });
    document.addEventListener('keydown', function (ev) {
        if (ev.key !== 'Escape' || ev.defaultPrevented) return;
        var open = document.querySelector(importPopSelector());
        if (!open) return;
        open.open = false;
        var toggle = open.querySelector('summary');
        if (toggle) toggle.focus();
        // The key is spent here: it must not also close a dialog or
        // leave a mode behind the panel.
        ev.preventDefault();
    });

    // The folder picker's path field shows the folder the list is of.
    // When a row was clicked (or Browse opened the dialog) the server's
    // answer says which folder that is, and it is written into the
    // field. When the field itself asked, by being typed in, it is left
    // alone: the list follows the text, not the other way round.
    document.addEventListener('htmx:after:swap', function (ev) {
        var field = document.getElementById('import-browse-path');
        var shown = document.querySelector('#import-browse-content [data-browse-path]');
        if (!field || !shown) return;
        if (ev.target === field) return;
        field.value = shown.getAttribute('data-browse-path') || '';
    });
}
