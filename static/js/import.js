// Manual import wizard (/library/import).
//
// While a preview scans or an import runs, follow its progress job in the
// sticky toast and reload on the terminal event. The review's controls
// are plain htmx forms; this adds file lists that stay open across row
// swaps, menu behavior for the match search, and the folder picker's
// path field. Document listeners are bound once behind `window` flags,
// since this file re-runs on each boosted visit.

// Both running states render `data-import-progress` (the progress id) and
// `data-session` (the wizard session to come back to).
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
                // An empty descriptor means the job was swept before the
                // first poll (very fast job, or a stale tab): reload once
                // to pick up the session's state, but never loop on a
                // session that stays put with no job behind it.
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
// doesn't bubble, so it is caught in the capture phase.
if (!window.__importPickerFocusBound) {
    window.__importPickerFocusBound = true;
    // Only for one the user just opened (a click on its summary, which a
    // key press is too). A row with no match renders open, and browsers
    // fire `toggle` for a <details> that arrives open: without this the
    // page jumped to the last such row on every load and swap.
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

// The folder picker's "Use this folder": no request behind it, it puts
// the shown folder into the start form's field and closes the dialog.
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
// Each row control posts and gets the row (or, from the bar, the whole
// list) back, so which rows had their files open is put back in each swap.

// Rows whose file list is open, by row index, for the preview in the
// address.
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

// A row's pick list opens upward when it would run past the sticky bar
// (or the window) and there is room above. The bar's own always open up.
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

// The match search opens under its magnifier, moved left when it would run
// past the row's right edge.
function importPlacePicker(pop) {
    var body = pop.querySelector('.import-picker-body');
    var row = pop.closest('.import-row');
    if (!body || !row) return;
    body.style.left = '';
    var past = body.getBoundingClientRect().right - row.getBoundingClientRect().right;
    if (past > 0) body.style.left = -past + 'px';
}

// The server marks a part-ticked box with `data-partial`. Only script can
// set `indeterminate` (what a screen reader hears), so it is set on load
// and after each swap.
function importMarkPartial() {
    document.querySelectorAll('input[type="checkbox"][data-partial]').forEach(function (box) {
        box.indeterminate = true;
    });
}
importMarkPartial();

if (!window.__ryokanImportReviewBound) {
    window.__ryokanImportReviewBound = true;

    document.addEventListener('htmx:after:swap', function () { importMarkPartial(); });

    // `toggle` doesn't bubble: capture phase.
    document.addEventListener('toggle', function (ev) {
        var panel = ev.target;
        if (!(panel instanceof Element)) return;
        if (panel.matches('details[data-import-files]')) {
            var rows = importOpenFiles();
            var idx = panel.getAttribute('data-import-files');
            if (panel.open) rows.add(idx); else rows.delete(idx);
        } else if (panel.matches('details.import-pick') && panel.open) {
            importPlaceMenu(panel);
        } else if (panel.matches('details.import-picker-pop') && panel.open) {
            importPlacePicker(panel);
        }
    }, true);

    // A row comes back with its files closed. Opened before it is drawn, as
    // htmx gives the focus back during the swap and a closed list takes none.
    document.addEventListener('htmx:before:swap', function (ev) {
        var rows = importOpenFiles();
        if (!rows.size) return;
        ((ev.detail && ev.detail.tasks) || []).forEach(function (task) {
            if (!task.fragment) return;
            task.fragment.querySelectorAll('details[data-import-files]').forEach(function (panel) {
                if (rows.has(panel.getAttribute('data-import-files'))) panel.open = true;
            });
        });
    });

    // The changes on their way are counted on the review they were made in,
    // and asked after through `ctx`: by the time one is answered its form can
    // be gone from the page, and htmx raises its events on `document`.
    document.addEventListener('htmx:config:request', function (ev) {
        var review = document.getElementById('import-review');
        if (!review) return;
        var ctx = ev.detail.ctx;
        var form = ctx.sourceElement;
        if (form.matches('.import-bar-go')) {
            // The question names the bar's count, so it waits for them.
            review.importWanted = !!review.changesOut;
            if (review.importWanted) ev.preventDefault();
        } else if (form.matches('form[hx-sync^="#import-review"]')) {
            ctx.importReview = review;
            review.changesOut = (review.changesOut || 0) + 1;
        }
    });
    // A queued change was aimed at a row that has been replaced since.
    document.addEventListener('htmx:before:request', function (ev) {
        var ctx = ev.detail.ctx;
        if (ctx.importReview && !ctx.target.isConnected) {
            ctx.target = document.getElementById(ctx.target.id) || ctx.target;
        }
    });
    document.addEventListener('htmx:finally:request', function (ev) {
        var review = ev.detail.ctx.importReview;
        if (!review) return;
        review.changesOut -= 1;
        if (review.changesOut || !review.importWanted) return;
        review.importWanted = false;
        var go = review.isConnected && document.querySelector('.import-bar-go');
        if (go && !go.querySelector('button').disabled) go.requestSubmit();
    });
    // A change that failed is not in the preview: the box goes back to what
    // the server last said, and Import is not asked about by itself.
    var importChangeFailed = function (ev) {
        var ctx = (ev.detail && ev.detail.ctx) || {};
        if (!ctx.importReview) return;
        ctx.importReview.importWanted = false;
        ctx.sourceElement.reset();
        importMarkPartial();
    };
    document.addEventListener('htmx:response:error', importChangeFailed);
    document.addEventListener('htmx:error', importChangeFailed);

    // The match search and the pick lists close on a click outside and
    // on Escape, like a menu. Opening another one is a click outside this
    // one (a key press on a <summary> arrives as a click), which keeps it
    // to one open at a time.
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
        // Spent here: it must not also close a dialog behind the panel.
        ev.preventDefault();
    });

    // The folder picker's path field follows the server's answer when a
    // row or Browse asked. When the field asked (by typing), it is left
    // alone: the list follows the text, not the other way round.
    document.addEventListener('htmx:after:swap', function (ev) {
        var field = document.getElementById('import-browse-path');
        var shown = document.querySelector('#import-browse-content [data-browse-path]');
        if (!field || !shown) return;
        if (ev.target === field) return;
        field.value = shown.getAttribute('data-browse-path') || '';
    });
}
