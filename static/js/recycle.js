// Recycle Bin page (/library/recycle).
//
// Plain fetch POSTs against handlers/library/recycle.rs. Rows are removed
// client-side and the summary is recomputed from the remaining rows'
// `data-bytes`, so no reload wipes the outcome toast. `var` at module
// scope: this file re-executes on every boosted swap.

var recycleInFlight = false;

function recycleHumanBytes(n) {
    var units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    var v = Number(n) || 0;
    var i = 0;
    while (v >= 1024 && i < units.length - 1) {
        v /= 1024;
        i += 1;
    }
    return i === 0 ? Math.round(v) + ' B' : v.toFixed(1) + ' ' + units[i];
}

function recyclePost(url) {
    return fetch(url, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' }
    }).then(function (r) {
        return r.json().catch(function () {
            return { ok: false, message: 'HTTP ' + r.status };
        }).then(function (body) {
            return { status: r.status, body: body };
        });
    });
}

function recycleToast(kind, title, body) {
    if (!window.ryokanToast) return;
    window.ryokanToast({ kind: kind, title: title, body: body, log: kind === 'error' });
}

function recycleSetRowBusy(id, busy) {
    var row = document.getElementById('recycle-' + id);
    if (!row) return;
    row.classList.toggle('recycle-busy', busy);
    row.querySelectorAll('button').forEach(function (b) { b.disabled = busy; });
}

// What the whole bin holds, kept on the Empty button: a filter hides rows,
// and Empty deletes those too.
function recycleBinTotals() {
    var btn = document.getElementById('recycle-empty-btn');
    return {
        entries: (btn && Number(btn.dataset.binEntries)) || 0,
        bytes: (btn && Number(btn.dataset.binBytes)) || 0
    };
}

function recycleSetBinTotals(entries, bytes) {
    var btn = document.getElementById('recycle-empty-btn');
    if (!btn) return;
    btn.dataset.binEntries = String(Math.max(0, entries));
    btn.dataset.binBytes = String(Math.max(0, bytes));
}

function recycleFailed(title, res) {
    if (window.ryokanProxyTimeout(res)) {
        recycleToast('warn', 'Still working on it', 'The connection timed out, but Ryokan goes on. Reload the page in a few minutes.');
    } else {
        recycleToast('error', title, (res.body && res.body.message) || ('HTTP ' + res.status));
    }
}

// Part of the bin could not be deleted. What is still listed has to be read
// again, so the page reloads and the toast is shown on the new one.
function recycleReloadWithLeft(body) {
    window.ryokanQueueToast({
        kind: 'warn',
        title: 'Not everything could be deleted',
        body: body.message,
        category: 'library',
        sticky: true
    });
    window.location.reload();
}

// Drop a row (and its date section once empty), then recount.
function recycleRemoveRow(id) {
    var row = document.getElementById('recycle-' + id);
    if (row) {
        var bin = recycleBinTotals();
        recycleSetBinTotals(bin.entries - 1, bin.bytes - (Number(row.getAttribute('data-bytes')) || 0));
        var section = row.closest('.recycle-group');
        row.remove();
        if (section && !section.querySelector('tbody tr')) section.remove();
    }
    recycleRefreshSummary();
}

function recycleRefreshSummary() {
    var rows = document.querySelectorAll('#recycle-groups tbody tr');
    var count = rows.length;
    var bytes = 0;
    rows.forEach(function (r) { bytes += Number(r.getAttribute('data-bytes')) || 0; });
    var countEl = document.getElementById('recycle-total-entries');
    var nounEl = document.getElementById('recycle-total-noun');
    var sizeEl = document.getElementById('recycle-total-size');
    if (countEl) countEl.textContent = String(count);
    if (nounEl) nounEl.textContent = count === 1 ? 'item' : 'items';
    if (sizeEl) sizeEl.textContent = recycleHumanBytes(bytes);
    var emptyBtn = document.getElementById('recycle-empty-btn');
    var binIsEmpty = recycleBinTotals().entries === 0;
    if (emptyBtn) emptyBtn.disabled = binIsEmpty;
    if (count === 0) {
        var groups = document.getElementById('recycle-groups');
        if (!document.getElementById('recycle-empty-state') && groups) {
            var empty = document.createElement('div');
            empty.className = 'empty-state';
            empty.id = 'recycle-empty-state';
            empty.innerHTML = binIsEmpty
                ? '<p>The recycle bin is empty.</p>'
                : '<p>Nothing matches these filters.</p>';
            groups.parentNode.insertBefore(empty, groups);
        }
    }
}

// Undo on a delete's toast, which stays while another page opens, restores
// an item without this page's buttons. Drawn again, since the item can be one
// the filter hides, which the totals count all the same.
if (!window.__ryokanRecycleRestoredBound) {
    window.__ryokanRecycleRestoredBound = true;
    document.addEventListener('ryokan-recycle-restored', function () {
        var list = document.getElementById('recycle-page');
        if (!window.htmx || !list) return;
        window.htmx.ajax('GET', window.location.pathname + window.location.search, {
            source: list,
            target: list,
            select: '#recycle-page',
            selectOOB: '#recycle-empty-btn',
            swap: 'outerHTML'
        });
    });
}

function recycleRestore(id) {
    if (recycleInFlight) return;
    recycleInFlight = true;
    recycleSetRowBusy(id, true);
    recyclePost('/api/library/recycle/' + encodeURIComponent(id) + '/restore')
        .then(function (res) {
            if (res.body && res.body.ok) {
                recycleToast('success', 'Restored', res.body.message || 'Restored');
                recycleRemoveRow(id);
            } else {
                recycleFailed('Restore failed', res);
                recycleSetRowBusy(id, false);
            }
        })
        .catch(function (e) {
            recycleToast('error', 'Restore failed', (e && e.message) || 'Network error');
            recycleSetRowBusy(id, false);
        })
        .then(function () { recycleInFlight = false; });
}

function recycleDeleteNow(id) {
    if (recycleInFlight || !window.ryokanConfirm) return;
    var row = document.getElementById('recycle-' + id);
    var label = row ? (row.getAttribute('data-bytes-label') || '') : '';
    window.ryokanConfirm({
        title: 'Delete permanently?',
        body: 'Delete this item from the recycle bin now' + (label ? ' (' + label + ')' : '') + '. This cannot be undone.',
        yesLabel: 'Delete now',
        noLabel: 'Cancel',
        danger: true
    }).then(function (result) {
        if (!result || !result.ok) return;
        recycleInFlight = true;
        recycleSetRowBusy(id, true);
        return recyclePost('/api/library/recycle/' + encodeURIComponent(id) + '/purge')
            .then(function (res) {
                if (res.body && res.body.ok && res.body.left) {
                    recycleReloadWithLeft(res.body);
                } else if (res.body && res.body.ok) {
                    recycleToast('success', 'Deleted', res.body.message || 'Deleted permanently');
                    recycleRemoveRow(id);
                } else {
                    recycleFailed('Delete failed', res);
                    recycleSetRowBusy(id, false);
                }
            })
            .catch(function (e) {
                recycleToast('error', 'Delete failed', (e && e.message) || 'Network error');
                recycleSetRowBusy(id, false);
            })
            .then(function () { recycleInFlight = false; });
    });
}

// The Empty button is an icon beside a `.btn-label`: only the label
// changes while it works.
function recycleSetEmptyLabel(btn, text) {
    var label = btn.querySelector('.btn-label') || btn;
    label.textContent = text;
}

function recycleEmpty(btn) {
    if (recycleInFlight || !window.ryokanConfirm) return;
    var bin = recycleBinTotals();
    var hidden = bin.entries - document.querySelectorAll('#recycle-groups tbody tr').length;
    window.ryokanConfirm({
        title: 'Empty recycle bin?',
        body: 'Permanently delete every recycled item (' + bin.entries + ' item' + (bin.entries === 1 ? '' : 's') + ', ' + recycleHumanBytes(bin.bytes) + ')'
            + (hidden > 0 ? ', including ' + hidden + ' the filter hides' : '')
            + '. This cannot be undone.',
        yesLabel: 'Empty recycle bin',
        noLabel: 'Cancel',
        danger: true
    }).then(function (result) {
        if (!result || !result.ok) return;
        recycleInFlight = true;
        if (btn) { btn.disabled = true; recycleSetEmptyLabel(btn, 'Emptying...'); }
        return recyclePost('/api/library/recycle/empty')
            .then(function (res) {
                if (res.body && res.body.ok && res.body.left) {
                    recycleReloadWithLeft(res.body);
                } else if (res.body && res.body.ok) {
                    recycleToast('success', 'Recycle bin emptied', res.body.message || '');
                    document.querySelectorAll('#recycle-groups .recycle-group').forEach(function (s) { s.remove(); });
                    recycleSetBinTotals(0, 0);
                    recycleRefreshSummary();
                } else {
                    recycleFailed('Empty failed', res);
                }
            })
            .catch(function (e) {
                recycleToast('error', 'Empty failed', (e && e.message) || 'Network error');
            })
            .then(function () {
                recycleInFlight = false;
                if (btn) { recycleSetEmptyLabel(btn, 'Empty recycle bin'); btn.disabled = false; recycleRefreshSummary(); }
            });
    });
}
