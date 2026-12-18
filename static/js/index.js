// Library page (templates/index.html): the toolbar's Refresh all and
// the bulk-select mode. Sorting and filtering are plain links in the
// toolbar's menus (the handler builds them), and finding a series is
// the top bar search box's job, so neither needs script here.

// Toolbar "Refresh all": run the metadata refresh for every series now,
// the same task System > Scheduled Tasks runs. While series are
// selected the same button is "Refresh selected" and refreshes those
// only (`/api/library/bulk/refresh`: what Refresh and scan does on a
// series page, for each of them in turn).
//
// Refresh selected is a background job followed on a progress toast
// (`refreshSelectedSeries`). The Refresh all request stays open until
// the sweep ends, which can be many minutes; leaving the page does not
// stop it (the handler runs it detached). Two things follow from how
// long it runs. A full page load
// in the middle (F5, Add New's Confirm) would bring the busy toast back
// with nothing left to finish it, so on the way out the toast is
// turned into a plain note and the request dropped, as `forceRunTask`
// in system.js does. And the toolbar can be drawn again while it runs
// (a sort or filter choice, a visit to another page and back), so the
// "running" state is kept on `window` and every new button takes it
// from there (`syncRefreshAllButton`).
function refreshAllSeries(btn) {
    if (!btn || btn.disabled || window.__ryokanRefreshAllRunning) return;
    var ids = bulkSelectMode ? Array.from(bulkSelectedIds) : [];
    if (ids.length > 0) {
        refreshSelectedSeries(ids);
        return;
    }
    window.__ryokanRefreshAllRunning = true;
    syncRefreshAllButton();
    var toast = window.ryokanToast({
        kind: 'info',
        title: 'Refreshing all series',
        body: 'Fetching metadata for every series in the library.',
        sticky: true,
        busy: true,
    });
    var controller = new AbortController();
    var left = false;
    var onLeaving = function () {
        left = true;
        toast.finalize({
            kind: 'info',
            title: 'Refresh still running',
            body: 'It carries on in the background. System shows the result under Scheduled Tasks.',
        });
        controller.abort();
    };
    window.addEventListener('beforeunload', onLeaving, { once: true });
    window.addEventListener('pagehide', onLeaving, { once: true });
    fetch('/api/tasks/metadata-refresh', { method: 'POST', signal: controller.signal })
        .then(function (r) {
            return r.json().then(function (data) { return { ok: r.ok, data: data }; })
                .catch(function () { return { ok: r.ok, data: null }; });
        })
        .then(function (res) {
            // A 200 with `ok: false` means the sweep was skipped (one
            // is already running) or partly failed: a warning, not a
            // success.
            var good = res.ok && !(res.data && res.data.ok === false);
            toast.finalize({
                kind: good ? 'success' : (res.ok ? 'warn' : 'error'),
                title: good ? 'Refresh complete' : (res.ok ? 'Refresh not completed' : 'Refresh failed'),
                body: (res.data && res.data.message) || '',
            });
        })
        .catch(function () {
            if (left) return;
            toast.finalize({ kind: 'error', title: 'Refresh failed', body: 'The request did not complete.' });
        })
        .then(function () {
            window.removeEventListener('beforeunload', onLeaving);
            window.removeEventListener('pagehide', onLeaving);
            window.__ryokanRefreshAllRunning = false;
            syncRefreshAllButton();
        });
}

// Refresh selected: the server runs it as a background job
// (`POST /api/library/bulk/refresh`, answered at once) and reports on
// a progress id, which the shared progress toast follows: a line per
// series, then how it went. It used to be one request held open for
// the whole list, which a reverse proxy cut off on a long selection;
// the page then said the refresh had failed while it carried on.
// When every series was refreshed the mode ends and the grid is drawn
// again, since a refresh can change a title, a poster or what has
// aired. With a failure the selection is left as it is, to try again.
function refreshSelectedSeries(ids) {
    window.__ryokanRefreshAllRunning = true;
    syncRefreshAllButton();
    var finished = function () {
        window.__ryokanRefreshAllRunning = false;
        syncRefreshAllButton();
    };
    var pid = window.ryokanNewProgressId();
    var toast = window.ryokanProgressToast({
        progressId: pid,
        title: 'Refreshing ' + ids.length + ' series',
        category: 'library',
        onTerminal: function (ev) {
            finished();
            if (ev && ev.kind === 'success' && document.getElementById('library-page')) {
                exitBulkSelectMode();
                refreshLibraryGrid();
            }
        },
    });
    var notStarted = function (message) {
        finished();
        toast.finalize({ kind: 'error', title: 'Refresh not started', body: message });
    };
    fetch('/api/library/bulk/refresh?progress_id=' + encodeURIComponent(pid), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ series_ids: ids }),
    })
        .then(function (r) {
            return r.json().catch(function () { return null; })
                .then(function (data) { return { ok: r.ok, data: data }; });
        })
        .then(function (res) {
            // Started: the toast follows the job from here.
            if (res.ok) return;
            notStarted((res.data && res.data.message) || 'The server refused the request.');
        })
        .catch(function () { notStarted('The request did not reach the server.'); });
}

// The Refresh all button as it should be now: disabled while a refresh
// started from this tab is running, whichever copy of the button this
// is.
function syncRefreshAllButton() {
    var btn = document.getElementById('library-refresh-all');
    if (!btn) return;
    btn.disabled = !!window.__ryokanRefreshAllRunning;
    // What a click would refresh: the selected series, or all of them.
    var selected = bulkSelectMode && bulkSelectedIds.size > 0;
    var label = document.getElementById('library-refresh-label');
    if (label) label.textContent = selected ? 'Refresh selected' : 'Refresh all';
    btn.title = selected
        ? 'Refresh metadata for the selected series'
        : 'Refresh metadata for every series';
}

// The top bar's search form carries this page's sort, list and filter
// as hidden fields, written when the page was rendered. A Sort or
// Filter choice swaps `#library-page` only and puts the new choice in
// the address, so the fields went stale: a search from the top bar
// after sorting by title came back sorted by Recent. They follow the
// address from here on (the address is pushed before the swap).
function syncTopbarSearchScope() {
    var box = document.getElementById('topbar-search-input');
    var form = box && box.form;
    if (!form) return;
    var params = new URLSearchParams(window.location.search);
    ['sort', 'list', 'filter'].forEach(function (key) {
        var field = form.querySelector('input[type="hidden"][name="' + key + '"]');
        var value = params.get(key);
        if (value) {
            if (!field) {
                field = document.createElement('input');
                field.type = 'hidden';
                field.name = key;
                form.insertBefore(field, document.getElementById('topbar-search-results'));
            }
            field.value = value;
        } else if (field) {
            field.remove();
        }
    });
}

// Draw the grid again from the server with the page's current choices,
// the same in-place swap the Sort and Filter menus do.
function refreshLibraryGrid() {
    var page = document.getElementById('library-page');
    if (!window.htmx || !page) return;
    // `#library-page` is the request's source, and the newest request
    // for it replaces one still out: the menus' links name the same
    // queue (`hx-sync` in index.html). With no source it waited in
    // `document.body`'s queue, where Back and Forward waited behind it
    // (static/js/AGENTS.md).
    page.setAttribute('hx-sync', 'this:replace');
    window.htmx.ajax('GET', window.location.pathname + window.location.search, {
        source: page,
        target: page,
        select: '#library-page',
        swap: 'outerHTML',
    });
}

// The add-series flow (search, add, choose what to monitor) lives on
// the Add New page now: templates/add.html and static/js/add_series.js.

// ── Bulk select (issue #125) ────────────────────────────────────────
//
// Sonarr-style "edit mode" pattern. The "Select" toggle in the filter
// row enters bulk-select mode, which makes every card a checkbox
// target instead of a navigation link. Default browsing is unaffected;
// the toolbar + checkboxes only appear when the user explicitly opts
// in. Selection state lives client-side; mode exit clears it.
//
// Keyed by integer series id; the card's `.selected` class is the
// visual projection of membership.

var bulkSelectMode = false;
var bulkSelectedIds = new Set();
var bulkPendingMode = null;

// This file re-executes when the library is swapped back in, and the
// lines above reset its state; the body, which survives the swap, may
// still carry the mode's marker from before. Drop it so the two agree.
document.body.classList.remove('bulk-selecting');
// And the Refresh button as it should be for this page: after the
// state above is back to "nothing selected", not before, or a return
// to the library mid-selection left it reading "Refresh selected".
syncRefreshAllButton();

// Enter / exit bulk-select mode. The mode flag drives:
//   - .library-grid.selecting class (CSS shows the chip on every card,
//     suppresses the card-hover transform).
//   - The "Select" toggle's appearance (becomes mauve-active when on).
//   - The bottom toolbar's visibility.
//   - The delegated click handler's preventDefault behavior on cards.
function toggleBulkSelectMode() {
    if (bulkSelectMode) {
        exitBulkSelectMode();
    } else {
        enterBulkSelectMode();
    }
}

// One card's selected state, everywhere it shows: the class the
// stylesheet reads, the chip's own box, and `aria-checked` on the card
// itself, which is the element the keyboard is on (the chip is out of
// the tab order).
function setCardSelected(card, on) {
    card.classList.toggle('selected', on);
    var cb = card.querySelector('.series-card-select');
    if (cb) cb.checked = on;
    if (card.getAttribute('role') === 'checkbox') {
        card.setAttribute('aria-checked', on ? 'true' : 'false');
    }
}

// While selecting, a card is not a link: Enter and Space tick it. Say
// so to a screen reader, and take it back when the mode ends.
function setCardsSelectable(on) {
    document.querySelectorAll('#library-grid .series-card').forEach(function (card) {
        if (on) {
            card.setAttribute('role', 'checkbox');
            card.setAttribute('aria-checked', card.classList.contains('selected') ? 'true' : 'false');
        } else {
            card.removeAttribute('role');
            card.removeAttribute('aria-checked');
        }
    });
}

function enterBulkSelectMode() {
    bulkSelectMode = true;
    var grid = document.getElementById('library-grid');
    if (grid) grid.classList.add('selecting');
    setCardsSelectable(true);
    // Marks the mode on the body for the page's own handlers.
    document.body.classList.add('bulk-selecting');
    var toggle = document.getElementById('bulk-select-toggle');
    if (toggle) {
        toggle.classList.add('active');
        var label = toggle.querySelector('.bulk-select-toggle-label');
        if (label) label.textContent = 'Cancel';
    }
    // Select all appears beside the button that started the mode.
    var selectAll = document.getElementById('bulk-select-all');
    if (selectAll) selectAll.hidden = false;
    renderBulkToolbar();
}

function exitBulkSelectMode() {
    bulkSelectMode = false;
    var grid = document.getElementById('library-grid');
    if (grid) grid.classList.remove('selecting');
    document.body.classList.remove('bulk-selecting');
    var toggle = document.getElementById('bulk-select-toggle');
    if (toggle) {
        toggle.classList.remove('active');
        var label = toggle.querySelector('.bulk-select-toggle-label');
        if (label) label.textContent = 'Select';
    }
    var selectAll = document.getElementById('bulk-select-all');
    if (selectAll) selectAll.hidden = true;
    clearBulkSelection();
    setCardsSelectable(false);
    renderBulkToolbar();
}

// Toggle one series's selection state. Called from the delegated
// click handler on the library grid (which preventDefaults the
// card's <a> navigation while in selecting mode).
function toggleSeriesSelectById(seriesId) {
    var card = document.getElementById('series-' + seriesId);
    if (!card) return;
    if (bulkSelectedIds.has(seriesId)) {
        bulkSelectedIds.delete(seriesId);
        setCardSelected(card, false);
    } else {
        bulkSelectedIds.add(seriesId);
        setCardSelected(card, true);
    }
    renderBulkToolbar();
}

function selectAllVisibleSeries() {
    if (!bulkSelectMode) return;
    document.querySelectorAll('.series-card').forEach(function (card) {
        var id = parseInt(card.id.slice(7), 10);
        if (!id || bulkSelectedIds.has(id)) return;
        bulkSelectedIds.add(id);
        setCardSelected(card, true);
    });
    renderBulkToolbar();
}

// True when every visible card is in the selected set (and there's at
// least one visible card). Drives the Select-all toggle's label.
function areAllVisibleSelected() {
    var anyVisible = false;
    var allSelected = true;
    var cards = document.querySelectorAll('.series-card');
    for (var i = 0; i < cards.length; i++) {
        var card = cards[i];
        if (card.style.display === 'none') continue;
        anyVisible = true;
        var id = parseInt(card.id.slice(7), 10);
        if (!id || !bulkSelectedIds.has(id)) {
            allSelected = false;
            break;
        }
    }
    return anyVisible && allSelected;
}

// Toggle the Select-all action: if every visible card is already
// selected, deselect all visible. Otherwise select all visible.
// Bound to the page toolbar's #bulk-select-all.
function toggleSelectAllVisible() {
    if (!bulkSelectMode) return;
    if (areAllVisibleSelected()) {
        document.querySelectorAll('.series-card').forEach(function (card) {
            if (card.style.display === 'none') return;
            var id = parseInt(card.id.slice(7), 10);
            if (!id || !bulkSelectedIds.has(id)) return;
            bulkSelectedIds.delete(id);
            setCardSelected(card, false);
        });
    } else {
        selectAllVisibleSeries();
    }
    renderBulkToolbar();
}


function renderBulkToolbar() {
    var bar = document.getElementById('bulk-action-toolbar');
    var num = document.getElementById('bulk-action-count-num');
    var monitorBtn = document.getElementById('bulk-action-monitor-btn');
    var deleteBtn = document.getElementById('bulk-action-delete-btn');
    var selectAllLabel = document.getElementById('bulk-select-all-label');
    if (!bar || !num) return;
    num.textContent = String(bulkSelectedIds.size);
    // Toolbar visibility tracks selecting MODE, not selection count —
    // the user wants context that they're in select mode even with
    // nothing selected yet. Action buttons disable when N == 0.
    if (bulkSelectMode) {
        bar.hidden = false;
        bar.classList.add('visible');
    } else {
        bar.hidden = true;
        bar.classList.remove('visible');
    }
    var hasSelection = bulkSelectedIds.size > 0;
    if (monitorBtn) monitorBtn.disabled = !hasSelection;
    if (deleteBtn) deleteBtn.disabled = !hasSelection;
    // Refresh all is Refresh selected while there is a selection.
    syncRefreshAllButton();
    // The page toolbar's Select all says what its next click does.
    if (selectAllLabel) {
        selectAllLabel.textContent = areAllVisibleSelected() ? 'Unselect all' : 'Select all';
    }
}

function clearBulkSelection() {
    bulkSelectedIds.forEach(function (id) {
        var card = document.getElementById('series-' + id);
        if (card) setCardSelected(card, false);
    });
    bulkSelectedIds.clear();
    renderBulkToolbar();
}

function openBulkMonitorModal() {
    if (bulkSelectedIds.size === 0) return;
    var modal = document.getElementById('bulk-monitor-modal');
    var count = document.getElementById('bulk-monitor-count');
    var confirmBtn = document.getElementById('bulk-monitor-confirm-btn');
    if (count) count.textContent = String(bulkSelectedIds.size);
    bulkPendingMode = null;
    // Reset both `disabled` AND `textContent` because a previous Apply
    // that succeeded left textContent at "Applying…" and the modal
    // close didn't reset it. Without this the second open shows the
    // stale text.
    if (confirmBtn) {
        confirmBtn.disabled = true;
        confirmBtn.textContent = 'Apply';
    }
    document.querySelectorAll('#bulk-monitor-options .monitor-option-btn').forEach(function (btn) {
        btn.classList.remove('active');
        btn.onclick = function () { selectBulkMonitorMode(btn); };
    });
    window.ryokanModal.open(modal);
}

function selectBulkMonitorMode(btn) {
    document.querySelectorAll('#bulk-monitor-options .monitor-option-btn').forEach(function (b) {
        b.classList.remove('active');
    });
    btn.classList.add('active');
    bulkPendingMode = btn.dataset.mode;
    var confirmBtn = document.getElementById('bulk-monitor-confirm-btn');
    if (confirmBtn) confirmBtn.disabled = false;
}

// Whether a dialog still shows what a request was sent from: asked as
// the request goes out, answered when it comes back. A bulk delete can
// take minutes, and by then its dialog may have been closed and this
// one or the other opened for another selection. Only the opening that
// sent a request is closed by its answer, or given its button back.
function bulkDialogShown(id) {
    var opening = window.ryokanModal.opening(id);
    return function () {
        return !!opening && window.ryokanModal.opening(id) === opening;
    };
}

function confirmBulkMonitor() {
    if (!bulkPendingMode || bulkSelectedIds.size === 0) return;
    var ids = Array.from(bulkSelectedIds);
    var mode = bulkPendingMode;
    var confirmBtn = document.getElementById('bulk-monitor-confirm-btn');
    if (confirmBtn) {
        confirmBtn.disabled = true;
        confirmBtn.textContent = 'Applying…';
    }
    var shown = bulkDialogShown('bulk-monitor-modal');
    fetch('/api/library/bulk/monitor', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ series_ids: ids, mode: mode })
    })
    .then(function (r) { return r.json(); })
    .then(function (outcome) {
        if (shown()) window.ryokanModal.close('bulk-monitor-modal');
        renderBulkOutcome(outcome, 'Monitor mode updated');
        // A card's bar says whether its missing episodes are monitored
        // (red or orange), and the Monitored / Unmonitored filters go
        // by the mode, so the grid is drawn again. Not when some
        // failed: those stay selected for the user to see, and a new
        // grid would drop the selection.
        if (!(outcome.failed || []).length) refreshLibraryGrid();
    })
    .catch(function (e) {
        if (confirmBtn && shown()) {
            confirmBtn.disabled = false;
            confirmBtn.textContent = 'Apply';
        }
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'error', title: 'Bulk update failed', body: (e && e.message) || 'Network error', log: true });
        }
    });
}

// Render a BulkOutcome ({ succeeded: [], failed: [{series_id, reason}] })
// as a toast. All-success → success toast. All-failure → error toast,
// selection preserved so the user can retry without re-selecting.
// Partial → warn toast; succeeded IDs cleared from selection,
// failed IDs remain selected so the user sees which ones to address.
//
// Reused across all bulk actions; the `verb` argument is the user-
// facing summary noun ("Monitor mode updated" / "Series deleted" / etc.).
function renderBulkOutcome(outcome, verb, action) {
    var ok = (outcome.succeeded || []).length;
    var bad = (outcome.failed || []).length;
    // The dialog is closed by the caller, which knows the one its
    // request was sent from (`bulkDialogShown`). Each dialog's button
    // is put right when it next opens.
    if (!window.ryokanToast) return;

    if (bad === 0) {
        // All succeeded: toast + exit mode (which clears selection).
        window.ryokanToast({ kind: 'success', title: verb, body: ok + ' succeeded', log: false, duration: action ? 6000 : 3000, action: action });
        exitBulkSelectMode();
    } else if (ok === 0) {
        // All failed: keep mode open + selection intact so the user
        // can retry without re-selecting.
        var first = outcome.failed[0];
        var summary = bad + ' failed';
        if (first) summary += '; ' + (first.reason || 'unknown error');
        window.ryokanToast({ kind: 'error', title: verb + ' failed', body: summary, log: true });
    } else {
        // Partial: succeeded IDs cleared from selection, failed IDs
        // remain so the user sees what still needs attention. Mode
        // stays on.
        var failedSet = new Set(outcome.failed.map(function (f) { return f.series_id; }));
        var stillSelected = new Set();
        bulkSelectedIds.forEach(function (id) {
            if (failedSet.has(id)) {
                stillSelected.add(id);
            } else {
                var c = document.getElementById('series-' + id);
                if (c) setCardSelected(c, false);
            }
        });
        bulkSelectedIds = stillSelected;
        renderBulkToolbar();
        window.ryokanToast({
            kind: 'warn',
            title: verb,
            body: ok + ' succeeded, ' + bad + ' failed (selection still shows the failures)',
            log: true,
            duration: 6000
        });
    }
}

// One-shot global listeners. The `__ryokan*` boot guard pattern keeps
// hx-boost re-execs of this file from accumulating duplicate handlers
// on every nav-back into /. Delegated click + keydown listeners are
// attached to `document` rather than the library grid because the
// grid element gets replaced on hx-boost navigation; document-level
// listeners survive the swap.
if (!window.__ryokanBulkSelectInit) {
    window.__ryokanBulkSelectInit = true;

    // Document-level capture-phase click delegation. In selecting
    // mode, intercepts every click that lands inside a .series-card
    // (chip OR card body), preventDefaults the parent <a>'s
    // navigation, and toggles selection.
    //
    // Capture phase (third arg `true`) is load-bearing: HTMX's body-
    // wide hx-boost listener handles clicks in the bubble phase, so
    // a bubble-phase listener here would race with HTMX. Capture
    // fires outermost-in (document → body → ... → target), so our
    // capture listener runs BEFORE any element-level listener,
    // including HTMX's body-level one. preventDefault + stopPropagation
    // here means the click never reaches HTMX or the <a>'s default
    // navigation — the chip click works regardless of what happened
    // before us.
    document.addEventListener('click', function (ev) {
        if (!bulkSelectMode) return;
        // The library's own cards only. This listener lives for the
        // whole tab, and the flag stays set when the library is left
        // with select mode on (this script does not run on other
        // pages to reset it). Add New's results are `.series-card`s
        // too, with no id: every click on one was swallowed here, so
        // its posters did nothing until a reload.
        var card = ev.target.closest && ev.target.closest('#library-grid .series-card');
        if (!card) return;
        // A click on the box itself is left to tick the box: a
        // cancelled click on a checkbox is put back by the browser to
        // what it was before, after this listener has set it, so the
        // card was selected with its box empty. The box, not the link
        // around it, is what such a click activates, so nothing
        // navigates.
        var onBox = ev.target.matches && ev.target.matches('.series-card-select');
        if (!onBox) ev.preventDefault();
        ev.stopPropagation();
        var id = parseInt(card.id.slice(7), 10);
        if (!id) return;
        toggleSeriesSelectById(id);
    }, true);

    // Which toolbar menu a Sort or Filter pick came from, by its
    // button's id, until the swap that pick starts has landed. A click
    // that opens the link somewhere else (a modifier key, the middle
    // button) swaps nothing here.
    document.addEventListener('click', function (ev) {
        if (ev.button !== 0 || ev.ctrlKey || ev.metaKey || ev.shiftKey || ev.altKey) return;
        var item = ev.target.closest && ev.target.closest('#library-page [data-menu] .dropdown-item');
        if (!item) return;
        var trigger = item.closest('[data-menu]').querySelector('[data-menu-trigger]');
        window.__ryokanLibraryMenuPick = trigger ? trigger.id : '';
    });

    // A sort or filter choice swaps #library-page in place, which
    // re-renders the toolbar and the grid and so drops any selection.
    // Leave select mode with it, or the floating bar would count
    // cards that are no longer marked.
    document.addEventListener('htmx:after:swap', function (ev) {
        var id = typeof window.ryokanSwapTargetId === 'function' ? window.ryokanSwapTargetId(ev) : '';
        if (id !== 'library-page') return;
        // The toolbar is new too.
        syncRefreshAllButton();
        syncTopbarSearchScope();
        if (bulkSelectMode) exitBulkSelectMode();
        // The link that was picked went with the old toolbar, and the
        // focus with it: the next Tab started from the top of the
        // page. It goes to the button of the menu the pick came from.
        var picked = window.__ryokanLibraryMenuPick;
        window.__ryokanLibraryMenuPick = '';
        var trigger = picked ? document.getElementById(picked) : null;
        if (trigger) {
            try { trigger.focus({ preventScroll: true }); } catch (_) {}
        }
    });

    // Esc leaves selecting mode (clearing the selection on the way
    // out), unless the key already had another job. A toolbar menu,
    // the sidebar drawer and the search dropdown close on Escape and
    // claim it (`defaultPrevented`; base.js's handlers are registered
    // before this one), and an open dialog is the dialog controller's
    // to close. In both cases the selection stays.
    document.addEventListener('keydown', function (ev) {
        // Space on a card ticks it while selecting, as Enter does (a
        // link takes Enter as a click, which the listener above turns
        // into a tick). A link does nothing with Space, so the key
        // scrolled the page instead.
        if (ev.key === ' ' && bulkSelectMode && !ev.defaultPrevented
            && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
            var card = ev.target.closest && ev.target.closest('#library-grid .series-card');
            if (!card) return;
            ev.preventDefault();
            var id = parseInt(card.id.slice(7), 10);
            if (id && !ev.repeat) toggleSeriesSelectById(id);
            return;
        }
        if (ev.key !== 'Escape' || ev.defaultPrevented) return;
        if (window.ryokanModal.anyOpen()) return;
        if (bulkSelectMode) {
            exitBulkSelectMode();
        }
    });
}

// ── Bulk delete modal ──────────────────────────────────────────────

function openBulkDeleteModal() {
    if (bulkSelectedIds.size === 0) return;
    var modal = document.getElementById('bulk-delete-modal');
    var heading = document.getElementById('bulk-delete-modal-title');
    if (heading) heading.textContent = 'Delete ' + bulkSelectedIds.size + ' series';
    // Each opening starts from the same choice: out of the library,
    // files left where they are, no exclusion. The page never reloads
    // between bulk deletes, so a tick from the last one would
    // otherwise ride along onto the next set without a word.
    var remove = document.getElementById('bulk-delete-remove');
    var files = document.getElementById('bulk-delete-files');
    var exclude = document.getElementById('bulk-delete-exclude');
    if (remove) remove.checked = true;
    if (files) files.checked = false;
    if (exclude) exclude.checked = false;
    syncBulkDeleteChoices();
    window.ryokanModal.open(modal);
}

// What the dialog's two main switches ask for.
function bulkDeleteChoices() {
    return {
        remove: !!(document.getElementById('bulk-delete-remove') || {}).checked,
        files: !!(document.getElementById('bulk-delete-files') || {}).checked,
    };
}

// The words for a choice: on the button before, and while it runs.
function bulkDeleteLabel(choice, running) {
    if (choice.remove && choice.files) return running ? 'Removing…' : 'Remove and delete files';
    if (choice.files) return running ? 'Deleting…' : 'Delete files';
    return running ? 'Removing…' : 'Remove';
}

// Keeps the rest of the dialog in step with those two: the button
// names what it will do and is off when nothing is chosen, and the
// list exclusion is only on offer for series that are being removed.
function syncBulkDeleteChoices() {
    var choice = bulkDeleteChoices();
    var confirmBtn = document.getElementById('bulk-delete-confirm-btn');
    if (confirmBtn) {
        confirmBtn.disabled = !(choice.remove || choice.files);
        confirmBtn.textContent = bulkDeleteLabel(choice, false);
    }
    var exclude = document.getElementById('bulk-delete-exclude');
    if (exclude) {
        exclude.disabled = !choice.remove;
        if (!choice.remove) exclude.checked = false;
    }
}

function confirmBulkDelete() {
    if (bulkSelectedIds.size === 0) return;
    var ids = Array.from(bulkSelectedIds);
    var choice = bulkDeleteChoices();
    if (!(choice.remove || choice.files)) return;
    var confirmBtn = document.getElementById('bulk-delete-confirm-btn');
    if (confirmBtn) {
        confirmBtn.disabled = true;
        confirmBtn.textContent = bulkDeleteLabel(choice, true);
    }
    // Recycle bin (#123): when files went to the bin, the toast gets a
    // way there.
    var modal = document.getElementById('bulk-delete-modal');
    var recycleOn = !!(modal && modal.dataset.recycleEnabled === 'true');
    var action = (choice.files && recycleOn)
        ? { label: 'View recycle bin', onClick: function () { window.location.href = '/library/recycle'; } }
        : undefined;
    var shown = bulkDialogShown('bulk-delete-modal');
    fetch('/api/library/bulk/delete', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
            series_ids: ids,
            remove_series: choice.remove,
            delete_files: choice.files,
            add_exclusion: choice.remove && !!(document.getElementById('bulk-delete-exclude') || {}).checked
        })
    })
    .then(function (r) { return r.json(); })
    .then(function (outcome) {
        if (shown()) window.ryokanModal.close('bulk-delete-modal');
        if (!choice.remove) {
            // Files only: every series is still in the library, so no
            // card goes. The grid is drawn again for the bars, which
            // now count those episodes as missing; with a failure
            // among them it is left alone, so the failed ones stay
            // selected (a new grid would drop the selection).
            renderBulkOutcome(outcome, 'Files deleted', action);
            if (!(outcome.failed || []).length) refreshLibraryGrid();
            return;
        }
        // Remove succeeded cards from the DOM directly — they're
        // gone server-side, so leaving them in the grid would be
        // misleading. Failed cards stay (per renderBulkOutcome's
        // partial-failure logic), except a failure flagged `removed`:
        // that series is gone too, only its files or a download were
        // left behind, so its card goes and a toast of its own says
        // what stayed. Kept as a selected "failure" it was a card for
        // a series that no longer exists.
        var gone = (outcome.succeeded || []).slice();
        var leftovers = [];
        var stillThere = [];
        (outcome.failed || []).forEach(function (f) {
            if (f && f.removed) {
                gone.push(f.series_id);
                leftovers.push(f);
            } else {
                stillThere.push(f);
            }
        });
        outcome = { succeeded: gone, failed: stillThere };
        gone.forEach(function (id) {
            var card = document.getElementById('series-' + id);
            if (card) card.remove();
        });
        if (leftovers.length && window.ryokanToast) {
            var more = leftovers.length > 1 ? ' (and ' + (leftovers.length - 1) + ' more series)' : '';
            window.ryokanToast({
                kind: 'warn',
                title: 'Removed, but not everything was cleaned up',
                body: (leftovers[0].reason || 'files were left behind') + more,
                category: 'library',
                sticky: true,
                log: true
            });
        }
        renderBulkOutcome(outcome, 'Removed from library', action);
        // Drawn again by the server, as after the other bulk actions:
        // with every card on screen removed, the page was an empty
        // grid without its "Your library is empty" or "No series
        // match" line, which sits outside the cards.
        if (!stillThere.length) refreshLibraryGrid();
    })
    .catch(function (e) {
        if (shown()) syncBulkDeleteChoices();
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'error', title: 'Bulk delete failed', body: (e && e.message) || 'Network error', log: true });
        }
    });
}
