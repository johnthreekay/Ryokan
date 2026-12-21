// Source key to wire shape, a copy of OVERRIDE_SOURCE_MAP in
// series_config.js (most pages don't need it, so it isn't in base.js).
//
// Module scope uses `var`: htmx re-executes this script on a return
// visit, and a `let`/`const` redeclaration is a parse-time SyntaxError
// that rejects the whole file.
var REVIEW_OVERRIDE_SOURCE_MAP = {
    bluray_bdmv: { source: 'BluRay', is_remux: false, is_bdmv: true,  web_kind: '' },
    bluray_remux:{ source: 'BluRay', is_remux: true,  is_bdmv: false, web_kind: '' },
    bluray:      { source: 'BluRay', is_remux: false, is_bdmv: false, web_kind: '' },
    web:         { source: 'Web',    is_remux: false, is_bdmv: false, web_kind: '' },
    webrip:      { source: 'Web',    is_remux: false, is_bdmv: false, web_kind: 'WEBRip' },
    dvd:         { source: 'DVD',    is_remux: false, is_bdmv: false, web_kind: '' },
    hdtv:        { source: 'HDTV',   is_remux: false, is_bdmv: false, web_kind: '' },
    tv:          { source: 'TV',     is_remux: false, is_bdmv: false, web_kind: '' },
};

// ── Bulk actions ────────────────────────────────────────────────────
// Row checkboxes, a header "select all", and a sticky bar that applies a
// source and resolution to every selected row in one request. Rows that
// succeed fade out, as in the single-row flow.
//
// Mounted through `ryokanRegisterPageInit` so it binds after htmx commits
// the swap: an injected `<script src>` is async and can finish before the
// swap settles, leaving the bar not yet in the DOM.
var bindReviewBulkActions = function () {
    const bar = document.getElementById('review-bulk-bar');
    const countEl = document.getElementById('review-bulk-count-n');
    const selectAll = document.getElementById('review-select-all');
    const applyBtn = document.getElementById('review-bulk-apply');
    const clearBtn = document.getElementById('review-bulk-clear');
    const bulkSource = document.getElementById('review-bulk-source');
    const bulkResolution = document.getElementById('review-bulk-resolution');
    if (!bar || !selectAll || !applyBtn) return;
    // Guard: the lifecycle helper's immediate mount can run before
    // htmx.onLoad mounts the same DOM again, which would double every
    // click listener.
    if (bar.dataset.ryokanReviewBound === '1') return;
    bar.dataset.ryokanReviewBound = '1';

    function rowChecks() {
        return Array.from(document.querySelectorAll('.review-row-check'));
    }
    function selectedRows() {
        return rowChecks().filter(cb => cb.checked).map(cb => cb.closest('tr'));
    }
    function refresh() {
        const n = selectedRows().length;
        countEl.textContent = n;
        bar.hidden = n === 0;
        const total = rowChecks().length;
        selectAll.checked = total > 0 && n === total;
        selectAll.indeterminate = n > 0 && n < total;
    }

    // Document listeners, bound once per tab. They find the live bar on
    // each event because every visit brings a fresh bar node.
    if (!window.__ryokanReviewDocListeners) {
        window.__ryokanReviewDocListeners = true;
        document.addEventListener('change', function (ev) {
            if (ev.target && ev.target.classList && ev.target.classList.contains('review-row-check')) {
                const liveBar = document.getElementById('review-bulk-bar');
                if (liveBar) liveBar.dispatchEvent(new CustomEvent('ryokan-review-refresh'));
            }
        });
        document.addEventListener('keydown', function (ev) {
            // Not when the key already had a job (the drawer, a menu)
            // or a dialog is open: the selection stays.
            if (ev.key !== 'Escape' || ev.defaultPrevented) return;
            if (window.ryokanModal && window.ryokanModal.anyOpen()) return;
            const liveBar = document.getElementById('review-bulk-bar');
            if (!liveBar || liveBar.hidden) return;
            document.querySelectorAll('.review-row-check').forEach(function (cb) {
                cb.checked = false;
            });
            liveBar.dispatchEvent(new CustomEvent('ryokan-review-refresh'));
        });
    }
    // The document listeners reach the current mount's `refresh()`
    // through this event.
    bar.addEventListener('ryokan-review-refresh', function () { refresh(); });

    selectAll.addEventListener('change', function () {
        const on = selectAll.checked;
        rowChecks().forEach(cb => { cb.checked = on; });
        refresh();
    });
    clearBtn.addEventListener('click', function () {
        rowChecks().forEach(cb => { cb.checked = false; });
        refresh();
    });

    applyBtn.addEventListener('click', function () {
        const rows = selectedRows();
        if (rows.length === 0) return;
        const key = bulkSource.value;
        const mapped = REVIEW_OVERRIDE_SOURCE_MAP[key] || REVIEW_OVERRIDE_SOURCE_MAP.bluray;
        const resolution = bulkResolution.value;
        const items = rows.map(function (row) {
            return {
                series_id: parseInt(row.dataset.seriesId, 10),
                episode_number: parseInt(row.dataset.episode, 10),
                source: mapped.source,
                resolution: resolution,
                is_remux: mapped.is_remux,
                is_bdmv: mapped.is_bdmv,
                web_kind: mapped.web_kind,
            };
        });
        applyBtn.disabled = true;
        fetch('/api/library/bulk-manual-override', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({items: items}),
        })
        .then(async function (r) {
            let data = {};
            try { data = await r.json(); } catch (_) {}
            if (!r.ok) throw new Error(data.message || 'Bulk apply failed');
            return data;
        })
        .then(function (data) {
            const appliedIds = new Set();
            (data.failed || []).forEach(function (f) {
                appliedIds.add(f.series_id + ':' + f.episode_number);
            });
            // Fade out the rows that succeeded; failed rows stay.
            rows.forEach(function (row) {
                const key = row.dataset.seriesId + ':' + row.dataset.episode;
                if (appliedIds.has(key)) return;
                row.style.transition = 'opacity 0.2s';
                row.style.opacity = '0';
                setTimeout(function () {
                    if (row.parentNode) row.parentNode.removeChild(row);
                    refresh();
                    const tbody = document.querySelector('.review-table tbody');
                    if (tbody && tbody.children.length === 0) {
                        // Show the pre-rendered empty state: a reload
                        // would wipe the toast.
                        const list = document.querySelector('.review-list');
                        const emptyState = document.getElementById('review-empty-state');
                        if (list) list.hidden = true;
                        bar.hidden = true;
                        if (emptyState) emptyState.hidden = false;
                    }
                }, 200);
            });
            const kind = (data.failed && data.failed.length > 0) ? 'warn' : 'success';
            const title = data.applied + ' of ' + data.requested + ' applied';
            window.ryokanToast({
                kind: kind,
                title: title,
                body: data.failed && data.failed.length > 0 ? (data.failed.length + ' failed') : '',
                category: 'library',
            });
        })
        .catch(function (err) {
            window.ryokanToast({
                kind: 'error',
                title: 'Bulk apply failed',
                body: err.message || String(err),
                category: 'library',
            });
        })
        .finally(function () {
            applyBtn.disabled = false;
        });
    });

    refresh();
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('needs-review-bulk', {
        check: function () { return !!document.getElementById('review-bulk-bar'); },
        mount: bindReviewBulkActions,
    });
} else {
    // page_lifecycle.js failed to load.
    bindReviewBulkActions();
}
