// Library page (templates/index.html): the toolbar's Refresh all and
// the bulk-select mode. Sorting and filtering are plain links in the
// toolbar's menus (the handler builds them), and finding a series is
// the top bar search box's job, so neither needs script here.

// Toolbar "Refresh all": run the metadata refresh for every series now,
// the same task System > Scheduled Tasks runs. The request stays open
// until the sweep ends; leaving the page does not stop the sweep (the
// handler runs it detached), so the toast's follow-up is best effort.
function refreshAllSeries(btn) {
    if (!btn || btn.disabled) return;
    btn.disabled = true;
    var toast = window.ryokanToast({
        kind: 'info',
        title: 'Refreshing all series',
        body: 'Fetching metadata for every series in the library.',
        sticky: true,
        busy: true,
    });
    fetch('/api/tasks/metadata-refresh', { method: 'POST' })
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
            toast.finalize({ kind: 'error', title: 'Refresh failed', body: 'The request did not complete.' });
        })
        .then(function () {
            // The toolbar may have been re-rendered by a sort or filter
            // while this ran; re-enable whichever button is there now.
            var now = document.getElementById('library-refresh-all');
            if (now) now.disabled = false;
            btn.disabled = false;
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

function enterBulkSelectMode() {
    bulkSelectMode = true;
    var grid = document.getElementById('library-grid');
    if (grid) grid.classList.add('selecting');
    // Marks the mode on the body for the page's own handlers.
    document.body.classList.add('bulk-selecting');
    var toggle = document.getElementById('bulk-select-toggle');
    if (toggle) {
        toggle.classList.add('active');
        var label = toggle.querySelector('.bulk-select-toggle-label');
        if (label) label.textContent = 'Cancel';
    }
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
    clearBulkSelection();
    renderBulkToolbar();
}

// Toggle one series's selection state. Called from the delegated
// click handler on the library grid (which preventDefaults the
// card's <a> navigation while in selecting mode).
function toggleSeriesSelectById(seriesId) {
    var card = document.getElementById('series-' + seriesId);
    if (!card) return;
    var checkbox = card.querySelector('.series-card-select');
    if (bulkSelectedIds.has(seriesId)) {
        bulkSelectedIds.delete(seriesId);
        card.classList.remove('selected');
        if (checkbox) checkbox.checked = false;
    } else {
        bulkSelectedIds.add(seriesId);
        card.classList.add('selected');
        if (checkbox) checkbox.checked = true;
    }
    renderBulkToolbar();
}

function selectAllVisibleSeries() {
    if (!bulkSelectMode) return;
    document.querySelectorAll('.series-card').forEach(function (card) {
        var id = parseInt(card.id.slice(7), 10);
        if (!id || bulkSelectedIds.has(id)) return;
        bulkSelectedIds.add(id);
        card.classList.add('selected');
        var cb = card.querySelector('.series-card-select');
        if (cb) cb.checked = true;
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
// Bound to the toolbar's #bulk-action-select-all-btn.
function toggleSelectAllVisible() {
    if (!bulkSelectMode) return;
    if (areAllVisibleSelected()) {
        document.querySelectorAll('.series-card').forEach(function (card) {
            if (card.style.display === 'none') return;
            var id = parseInt(card.id.slice(7), 10);
            if (!id || !bulkSelectedIds.has(id)) return;
            bulkSelectedIds.delete(id);
            card.classList.remove('selected');
            var cb = card.querySelector('.series-card-select');
            if (cb) cb.checked = false;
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
    var selectAllBtn = document.getElementById('bulk-action-select-all-btn');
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
    if (selectAllBtn) {
        // The button now contains an inline SVG icon plus a `.bulk-action-label`
        // span; don't `textContent =` the whole button (that would wipe the
        // icon). Update just the label span.
        var selectAllLabel = selectAllBtn.querySelector('.bulk-action-label');
        var label = areAllVisibleSelected() ? 'Deselect all' : 'Select all';
        if (selectAllLabel) {
            selectAllLabel.textContent = label;
        } else {
            selectAllBtn.textContent = label;
        }
    }
}

function clearBulkSelection() {
    bulkSelectedIds.forEach(function (id) {
        var card = document.getElementById('series-' + id);
        if (card) {
            card.classList.remove('selected');
            var cb = card.querySelector('.series-card-select');
            if (cb) cb.checked = false;
        }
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

function confirmBulkMonitor() {
    if (!bulkPendingMode || bulkSelectedIds.size === 0) return;
    var ids = Array.from(bulkSelectedIds);
    var mode = bulkPendingMode;
    var confirmBtn = document.getElementById('bulk-monitor-confirm-btn');
    if (confirmBtn) {
        confirmBtn.disabled = true;
        confirmBtn.textContent = 'Applying…';
    }
    fetch('/api/library/bulk/monitor', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ series_ids: ids, mode: mode })
    })
    .then(function (r) { return r.json(); })
    .then(function (outcome) {
        renderBulkOutcome(outcome, 'Monitor mode updated');
        // No reload necessary — the library page doesn't render
        // per-episode monitor state. Series-detail pages will reflect
        // the new monitor mode on next visit. Future bulk actions
        // that affect visible badges (delete, upgrades) will refresh
        // their per-card state in place from the response.
    })
    .catch(function (e) {
        if (confirmBtn) {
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
    // Close any open bulk modal FIRST — the early-return below on
    // missing toast helper would otherwise leave the modal open with
    // a stuck "Applying…" button. Modal cleanup is independent of
    // toast availability.
    ['bulk-monitor-modal', 'bulk-delete-modal'].forEach(function (id) {
        window.ryokanModal.close(id);
    });
    // Defensive: reset the bulk-monitor confirm button so a subsequent
    // openBulkMonitorModal opens with "Apply", not stale "Applying…".
    var confirmBtn = document.getElementById('bulk-monitor-confirm-btn');
    if (confirmBtn) {
        confirmBtn.disabled = true;
        confirmBtn.textContent = 'Apply';
    }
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
                if (c) {
                    c.classList.remove('selected');
                    var cb = c.querySelector('.series-card-select');
                    if (cb) cb.checked = false;
                }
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
        var card = ev.target.closest && ev.target.closest('.series-card');
        if (!card) return;
        ev.preventDefault();
        ev.stopPropagation();
        var id = parseInt(card.id.slice(7), 10);
        if (!id) return;
        toggleSeriesSelectById(id);
    }, true);

    // A sort or filter choice swaps #library-page in place, which
    // re-renders the toolbar and the grid and so drops any selection.
    // Leave select mode with it, or the floating bar would count
    // cards that are no longer marked.
    document.addEventListener('htmx:after:swap', function (ev) {
        if (!bulkSelectMode) return;
        var id = typeof window.ryokanSwapTargetId === 'function' ? window.ryokanSwapTargetId(ev) : '';
        if (id === 'library-page') exitBulkSelectMode();
    });

    // Esc leaves selecting mode (clearing the selection on the way
    // out), unless the key already had another job. A toolbar menu,
    // the sidebar drawer and the search dropdown close on Escape and
    // claim it (`defaultPrevented`; base.js's handlers are registered
    // before this one), and an open dialog is the dialog controller's
    // to close. In both cases the selection stays.
    document.addEventListener('keydown', function (ev) {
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
    var count = document.getElementById('bulk-delete-count');
    var confirmBtn = document.getElementById('bulk-delete-confirm-btn');
    if (count) count.textContent = String(bulkSelectedIds.size);
    if (confirmBtn) {
        confirmBtn.disabled = false;
        confirmBtn.textContent = 'Remove from library';
    }
    // The page never reloads between bulk removals, so a tick from the
    // last one would otherwise ride along and exclude the next set
    // from the watch-list sync without a word.
    var exclude = document.getElementById('bulk-delete-exclude');
    if (exclude) exclude.checked = false;
    window.ryokanModal.open(modal);
}

function confirmBulkDelete() {
    if (bulkSelectedIds.size === 0) return;
    var ids = Array.from(bulkSelectedIds);
    // Files always go the way the recycle-bin setting says, as a single
    // remove from the series page does; the modal copy states which.
    var deleteFiles = true;
    var confirmBtn = document.getElementById('bulk-delete-confirm-btn');
    if (confirmBtn) {
        confirmBtn.disabled = true;
        confirmBtn.textContent = 'Removing…';
    }
    fetch('/api/library/bulk/delete', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
            series_ids: ids,
            delete_files: deleteFiles,
            add_exclusion: !!(document.getElementById('bulk-delete-exclude') || {}).checked
        })
    })
    .then(function (r) { return r.json(); })
    .then(function (outcome) {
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
        // Recycle bin (#123): when files went to the bin, give the toast
        // a way there.
        var modal = document.getElementById('bulk-delete-modal');
        var recycleOn = !!(modal && modal.dataset.recycleEnabled === 'true');
        var action = (deleteFiles && recycleOn)
            ? { label: 'View recycle bin', onClick: function () { window.location.href = '/library/recycle'; } }
            : undefined;
        renderBulkOutcome(outcome, 'Removed from library', action);
    })
    .catch(function (e) {
        if (confirmBtn) {
            confirmBtn.disabled = false;
            confirmBtn.textContent = 'Remove from library';
        }
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'error', title: 'Bulk delete failed', body: (e && e.message) || 'Network error', log: true });
        }
    });
}
