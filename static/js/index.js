// Library page (templates/index.html): Refresh all and bulk select. Sort
// and filter are plain links the handler builds.

// Toolbar "Refresh all": the metadata refresh task System > Scheduled
// Tasks runs. With series selected it is "Refresh selected"
// (`refreshSelectedSeries`).
//
// The request stays open until the sweep ends (minutes); the handler runs
// it detached, so leaving doesn't stop it. A full page load mid-run would
// bring the busy toast back with nothing to finish it, so on the way out
// the toast becomes a plain note and the request is dropped (as
// `forceRunTask` in system.js). The toolbar can be redrawn while it runs,
// so the running state is on `window` (`syncRefreshAllButton`).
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
            // A 200 with `ok: false`: skipped (one already running) or
            // partly failed.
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

// Refresh selected: a background job (`POST /api/library/bulk/refresh`,
// answered at once) followed on the progress toast. Held open as one
// request, a reverse proxy cut off long selections. When every series
// refreshed, the mode ends and the grid is redrawn (titles, posters and
// aired counts can change); after a failure the selection stays for a
// retry.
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

// Disabled while a refresh from this tab runs, whichever copy of the
// button this is.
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

// The top bar's search form carries the page's sort, list and filter as
// hidden fields from render time. A Sort or Filter pick swaps only
// `#library-page` and changes the address, so the fields follow the
// address (pushed before the swap).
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

// Redraw the grid from the server with the page's current choices.
function refreshLibraryGrid() {
    var page = document.getElementById('library-page');
    if (!window.htmx || !page) return;
    // With `#library-page` as source, the newest request replaces one
    // still out, in the queue the menus' links name (`hx-sync` in
    // index.html). With no source it queued on `document.body`, where
    // Back and Forward waited behind it (static/js/AGENTS.md).
    page.setAttribute('hx-sync', 'this:replace');
    window.htmx.ajax('GET', window.location.pathname + window.location.search, {
        source: page,
        target: page,
        select: '#library-page',
        swap: 'outerHTML',
    });
}

// ── Bulk select ─────────────────────────────────────────────────────
//
// The "Select" toggle enters a mode where every card is a checkbox
// instead of a link. Selection is client-side, keyed by integer series
// id, and cleared when the mode ends.

var bulkSelectMode = false;
var bulkSelectedIds = new Set();
var bulkPendingMode = null;

// This file re-executes when the library is swapped back in, resetting
// the state above, while the body may still carry the mode's class.
document.body.classList.remove('bulk-selecting');
// After the reset, or a return mid-selection reads "Refresh selected".
syncRefreshAllButton();

function toggleBulkSelectMode() {
    if (bulkSelectMode) {
        exitBulkSelectMode();
    } else {
        enterBulkSelectMode();
    }
}

// One card's selected state: its class, its chip's box, and
// `aria-checked` on the card (the focusable element; the chip is out of
// the tab order).
function setCardSelected(card, on) {
    card.classList.toggle('selected', on);
    var cb = card.querySelector('.series-card-select');
    if (cb) cb.checked = on;
    if (card.getAttribute('role') === 'checkbox') {
        card.setAttribute('aria-checked', on ? 'true' : 'false');
    }
}

// While selecting, a card is a checkbox to a screen reader, not a link.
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
    document.body.classList.add('bulk-selecting');
    var toggle = document.getElementById('bulk-select-toggle');
    if (toggle) {
        toggle.classList.add('active');
        var label = toggle.querySelector('.bulk-select-toggle-label');
        if (label) label.textContent = 'Cancel';
    }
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

// Called from the capture-phase click handler, which prevents the card
// link's navigation while selecting.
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

// True when every visible card is selected (and at least one is visible).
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

// Deselect all visible if all are selected, else select all visible.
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
    // Visible for the whole mode, even with nothing selected; the action
    // buttons disable at zero.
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
    syncRefreshAllButton();
    // Select all says what its next click does.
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
    // A previous successful Apply left the text at "Applying…".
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

// Whether the dialog opening a request was sent from is still the one
// shown. A bulk delete can take minutes, and the dialog may have been
// closed and reopened for another selection; only the sending opening is
// closed by the answer or gets its button back.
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
        renderBulkOutcome(outcome, 'Monitor mode updated', 'Bulk update failed');
        // Redraw: a card's bar and the Monitored filters depend on the
        // mode. Not after a failure: the failed series stay selected, and
        // a new grid would drop the selection.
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

// A BulkOutcome ({ succeeded: [], failed: [{series_id, reason}] }) as a
// toast. All succeeded: the mode ends. All failed: mode and selection
// stay for a retry. Partial: only the failed ids stay selected. The
// caller closes its own dialog (`bulkDialogShown`).
function renderBulkOutcome(outcome, verb, failed, action) {
    var ok = (outcome.succeeded || []).length;
    var bad = (outcome.failed || []).length;
    if (!window.ryokanToast) return;

    if (bad === 0) {
        window.ryokanToast({ kind: 'success', title: verb, body: ok + ' succeeded', log: false, duration: action ? 6000 : 3000, action: action });
        exitBulkSelectMode();
    } else if (ok === 0) {
        var first = outcome.failed[0];
        var summary = bad + ' failed';
        if (first) summary += '; ' + (first.reason || 'unknown error');
        window.ryokanToast({ kind: 'error', title: failed, body: summary, log: true });
    } else {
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
            duration: 6000,
            action: action
        });
    }
}

// Bound once (this file re-runs on each visit to /). Listeners are on
// `document` because the grid is replaced on swaps.
if (!window.__ryokanBulkSelectInit) {
    window.__ryokanBulkSelectInit = true;

    // While selecting, a click inside a library card toggles it instead
    // of navigating. Capture phase is load-bearing: htmx's boost handler
    // listens in the bubble phase, and stopPropagation here keeps the
    // click from reaching it.
    document.addEventListener('click', function (ev) {
        if (!bulkSelectMode) return;
        // The library's own cards only: the mode flag survives leaving the
        // library, and Add New's results are `.series-card`s too.
        var card = ev.target.closest && ev.target.closest('#library-grid .series-card');
        if (!card) return;
        // A click on the box itself is left to tick it: the browser puts
        // a cancelled checkbox click back after this listener has set it,
        // so the card ended up selected with its box empty. Clicking the
        // box activates the box, not the link, so nothing navigates.
        var onBox = ev.target.matches && ev.target.matches('.series-card-select');
        if (!onBox) ev.preventDefault();
        ev.stopPropagation();
        var id = parseInt(card.id.slice(7), 10);
        if (!id) return;
        toggleSeriesSelectById(id);
    }, true);

    // Which toolbar menu a Sort or Filter pick came from, until its swap
    // lands. A modified or middle click swaps nothing here.
    document.addEventListener('click', function (ev) {
        if (ev.button !== 0 || ev.ctrlKey || ev.metaKey || ev.shiftKey || ev.altKey) return;
        var item = ev.target.closest && ev.target.closest('#library-page [data-menu] .dropdown-item');
        if (!item) return;
        var trigger = item.closest('[data-menu]').querySelector('[data-menu-trigger]');
        window.__ryokanLibraryMenuPick = trigger ? trigger.id : '';
    });

    // A sort or filter swap redraws toolbar and grid, dropping the
    // selection: leave select mode with it.
    document.addEventListener('htmx:after:swap', function (ev) {
        var id = typeof window.ryokanSwapTargetId === 'function' ? window.ryokanSwapTargetId(ev) : '';
        if (id !== 'library-page') return;
        syncRefreshAllButton();
        syncTopbarSearchScope();
        if (bulkSelectMode) exitBulkSelectMode();
        // The picked link went with the old toolbar, and the focus with
        // it: return focus to that menu's button.
        var picked = window.__ryokanLibraryMenuPick;
        window.__ryokanLibraryMenuPick = '';
        var trigger = picked ? document.getElementById(picked) : null;
        if (trigger) {
            try { trigger.focus({ preventScroll: true }); } catch (_) {}
        }
    });

    // Esc leaves selecting mode, unless something else claimed it: a menu,
    // the drawer or the search dropdown (`defaultPrevented`; base.js's
    // handlers are registered first), or an open dialog.
    document.addEventListener('keydown', function (ev) {
        // Space ticks a card while selecting, as Enter does (a link takes
        // Enter as a click). A link ignores Space, so it scrolled.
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
    // Each opening starts from the same choice (remove, keep files, no
    // exclusion): the page never reloads between bulk deletes, so a tick
    // would ride along onto the next set.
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

// The button names what it will do and is off when nothing is chosen;
// the list exclusion is only offered when series are removed.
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
    // Files sent to the recycle bin: the toast links there.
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
    .then(function (r) { return window.ryokanProxyTimeout(r) ? null : r.json(); })
    .then(function (outcome) {
        if (shown()) window.ryokanModal.close('bulk-delete-modal');
        if (!outcome) {
            if (window.ryokanToast) {
                window.ryokanToast({
                    kind: 'warn',
                    title: 'Still deleting',
                    body: 'The connection timed out, but Ryokan goes on with the delete. Reload the library in a few minutes.',
                    category: 'library',
                    sticky: true
                });
            }
            return;
        }
        // A failure flagged `removed` or `files_deleted` was carried out
        // (only a file or a download was left behind): it counts as done,
        // and a toast of its own says what stayed.
        var gone = (outcome.succeeded || []).slice();
        var leftovers = [];
        var stillThere = [];
        (outcome.failed || []).forEach(function (f) {
            if (f && (f.removed || f.files_deleted)) {
                gone.push(f.series_id);
                leftovers.push(f);
            } else {
                stillThere.push(f);
            }
        });
        outcome = { succeeded: gone, failed: stillThere };
        // Drop removed cards directly. Files only: every series stays.
        if (choice.remove) {
            gone.forEach(function (id) {
                var card = document.getElementById('series-' + id);
                if (card) card.remove();
            });
        }
        var done = choice.remove ? 'Removed from library' : 'Files deleted';
        if (leftovers.length && window.ryokanToast) {
            var more = leftovers.length > 1 ? ' (and ' + (leftovers.length - 1) + ' more series)' : '';
            window.ryokanToast({
                kind: 'warn',
                title: (choice.remove ? 'Removed' : 'Files deleted') + ', but not everything was cleaned up',
                body: (leftovers[0].reason || 'files were left behind') + more,
                category: 'library',
                sticky: true,
                log: true
            });
        }
        renderBulkOutcome(outcome, done, choice.remove ? 'Remove failed' : 'Delete files failed', action);
        // Redraw, or removing every card leaves an empty grid without its
        // "library is empty" / "No series match" line. After a files-only
        // delete the bars change: its episodes are missing now.
        if (!stillThere.length) refreshLibraryGrid();
    })
    .catch(function (e) {
        if (shown()) syncBulkDeleteChoices();
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'error', title: 'Bulk delete failed', body: (e && e.message) || 'Network error', log: true });
        }
    });
}
