// Interactive search: per-episode + per-series-batch flows. Both
// share the same `#isearch-modal` element so the user only sees one
// modal style; the difference is which endpoint feeds the table and
// where the Grab button posts. Also owns the score-breakdown
// expander positioning logic (the `.score-details` panel needs
// `position: fixed` lifting when its parent has `overflow:hidden`).
//
// Issue #166 — the table render and the score-breakdown expander
// moved server-side to `templates/partials/series/interactive_search_table.html`.
// JS now opens the modal + kicks off the swap via `htmx.ajax`; the
// per-row Grab buttons carry the full SearchResult JSON in
// `data-result` so the click handlers can read it without keeping a
// `_isearchResults` / `_ibatchResults` JS array in lockstep with the
// rendered DOM. `parseQualityFromTitle` (~30 lines), `renderPeers`,
// and `renderScoreDetails` (~30 lines) are gone — Askama auto-escape
// replaces the manual `escHtml` calls those helpers depended on.

// The score-breakdown expander handling (close on outside click /
// Escape, fixed positioning inside an overflow-clipping modal) lives
// in base.js: the same <details class="score-details"> renders on the
// search page and in the Wanted page's interactive-search modal.

function searchBatchReleases(btn) {
    setBusyButton(btn, true, 'Searching…');
    const pid = window.ryokanNewProgressId();
    const toast = window.ryokanProgressToast({
        progressId: pid,
        kind: 'info',
        category: 'auto_search',
        title: 'Searching for batch releases',
        body: SD.titleEnglish || SD.titleRomaji || '',
    });
    const page = seriesPage();
    fetch(`/api/series/${SD.id}/search-batch?progress_id=${encodeURIComponent(pid)}`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'}
    })
    .then(async resp => {
        if (resp.status === 404) {
            // The search ran and found nothing: an answer, not a failure.
            const said = await readAnswer(resp, 'No batch release found').catch(err => err.message);
            setBusyButton(btn, false);
            toast.finalize({ kind: 'warn', title: said });
            return;
        }
        const data = await readAnswer(resp, 'Batch search failed');
        const grabbed = Array.isArray(data.grabbed) ? data.grabbed.length : 0;
        setBusyButton(btn, false);
        if (grabbed > 0 && seriesPage() === page) {
            ensureDlPollRunning();
            refreshEpisodeRows({ force: true });
        }
    })
    .catch(err => {
        setBusyButton(btn, false);
        toast.finalize({
            kind: 'error',
            title: 'Batch search failed',
            body: err && err.message ? err.message : 'Unknown error',
        });
    });
}

function openInteractiveSearch(epNum, btn) {
    const modal = document.getElementById('isearch-modal');
    const titleEl = document.getElementById('isearch-title');
    const body = document.getElementById('isearch-body');
    // ASCII separator: house style bans em dashes in user-facing text.
    titleEl.textContent = `Interactive Search: Episode ${epNum}`;
    body.innerHTML = '<div class="isearch-loading"><span class="isearch-loading-spinner" aria-hidden="true"></span><span>Searching indexers for episode ' + epNum + '</span></div>';
    window.ryokanModal.open(modal);

    // HTMX-driven swap (issue #166). `htmx.ajax` sends `HX-Request: true`,
    // so the handler returns the rendered partial; HTMX swaps it into
    // `#isearch-body`. Per-row Grab buttons carry their full result JSON
    // in `data-result` for `grabInteractiveResult` to read on click.
    loadInteractiveSearch(body, `/api/series/${SD.id}/interactive-search/${epNum}`);
}

// The dialog's body is the request's source, and a new search replaces
// one still out (`hx-sync`), as `ryokanModal.load` does. With no source
// htmx queued these on `document.body`, one running and one waiting,
// and dropped the rest: a third search was never sent and its dialog
// showed the second's releases, whose Grab buttons grabbed for that
// other episode. Back and Forward go through the same queue, so neither
// did anything until the search answered.
function loadInteractiveSearch(body, url) {
    body.setAttribute('hx-sync', 'this:replace');
    window.htmx.ajax('GET', url, { source: body, target: body, swap: 'innerHTML' });
}

// What the dialog says when its search failed, in the empty state's
// markup. `htmx.ajax` settles the same way for an error answer and for
// no answer at all, so a `.catch` on it never ran and the spinner stayed
// for good.
function showInteractiveSearchFailure(message, reason) {
    const body = document.getElementById('isearch-body');
    if (!body) return;
    body.innerHTML = '<div class="isearch-empty"><p></p><p class="isearch-empty-hint"></p></div>';
    body.querySelector('p').textContent = message;
    body.querySelector('.isearch-empty-hint').textContent = reason || '';
}

// Bound once per document: hx-boost runs this script again on every
// visit to a series page. Both failures are raised on the request's
// source, the dialog's body (templates/AGENTS.md). Closing the dialog
// drops its search, so a late answer cannot fill the next one.
if (!window.__ryokanIsearchListeners) {
    window.__ryokanIsearchListeners = true;
    // `preventDefault()` tells base.js's report of failed requests that
    // this one is said here, in the dialog.
    document.addEventListener('htmx:response:error', function (ev) {
        if (!ev.target || ev.target.id !== 'isearch-body') return;
        ev.preventDefault();
        const text = ((ev.detail && ev.detail.ctx && ev.detail.ctx.text) || '').trim();
        showInteractiveSearchFailure('The search failed.', text);
    });
    document.addEventListener('htmx:error', function (ev) {
        if (!ev.target || ev.target.id !== 'isearch-body') return;
        ev.preventDefault();
        showInteractiveSearchFailure('The search did not complete.');
    });
    document.addEventListener('ryokan:modal-close', function (ev) {
        if (!ev.target || ev.target.id !== 'isearch-modal' || !window.htmx) return;
        const body = document.getElementById('isearch-body');
        if (body) window.htmx.trigger(body, 'htmx:abort');
    });
}

function grabInteractiveResult(epNum, btn) {
    // A pack whose title names no episodes is a batch grab from here
    // too: as this episode's, the import took the one file and left the
    // rest of the download.
    if (btn.dataset.unnumbered === '1') {
        grabInteractiveBatchResult(btn);
        return;
    }
    var result;
    try { result = JSON.parse(btn.dataset.result || '{}'); } catch (_) { result = null; }
    if (!result) return;
    const url = result.magnet || result.torrent || '';
    const page = seriesPage();

    // Issue #83 — batch releases open the file-picker modal so the
    // user can narrow to the episodes they actually want. Single-file
    // releases always take the direct /api/series/.../grab path
    // (nothing to pick). `grab_preview_mode = 'never'` opts out
    // globally and keeps 1.3.0-style one-click behavior.
    const previewMode = window.GRAB_PREVIEW_MODE || 'batches_only';
    if (result.is_batch
        && previewMode !== 'never'
        && typeof window.openGrabPicker === 'function'
        && result.info_hash) {
        window.openGrabPicker(url, {
            title: result.title || '',
            size: result.size || '',
            seeders: Number(result.seeders) || 0,
            group: result.group || '',
            infoHash: result.info_hash || '',
            indexerId: result.indexer_id != null ? result.indexer_id : null,
            seriesId: SD.dbId || null,
            isBatch: true,
            onConfirm: function () {
                if (seriesPage() !== page) return;
                updateEpisodeRow(epNum, 'grabbed', result.group);
                ensureDlPollRunning();
                refreshEpisodeRows({ force: true });
                // The picker's answer can come after it was closed:
                // the search dialog is closed only while it still
                // shows the search this release was picked from.
                if (btn.isConnected) window.ryokanModal.close('isearch-modal');
            },
        });
        return;
    }

    btn.disabled = true;
    btn.textContent = 'Grabbing…';
    fetch(`/api/series/${SD.id}/grab/${epNum}`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
            url,
            title: result.title,
            group: result.group,
            resolution: result.resolution,
            info_hash: result.info_hash,
            size_bytes: result.size_bytes || 0,
            indexer_id: result.indexer_id ?? null,
            match_provenance: result.match_provenance ?? null
        })
    })
    .then(async r => {
        // The server returns errors as `(StatusCode, String)`, which axum
        // serializes as plain-text bodies — NOT JSON. Reading r.json()
        // first returns `{}`, dropping the actual server error and leaving
        // the user with an unhelpful "Grab failed" toast (the JS-side
        // fallback). Read text first, parse JSON only on success
        // responses where the handler returns a JSON envelope.
        const text = await r.text();
        if (!r.ok) {
            throw new Error(text && text.trim().length > 0 ? text : 'Grab failed');
        }
        let data = {};
        try { data = JSON.parse(text); } catch (_) {}
        btn.textContent = 'Sent';
        btn.classList.add('btn-success');
        window.ryokanToast({
            kind: 'success',
            category: 'grab',
            title: `Episode ${epNum} queued`,
            body: result.title + (result.group ? ' (' + result.group + ')' : ''),
        });
        // The rows and the dialog are this series' only while its page
        // is showing.
        if (seriesPage() !== page) return;
        // Update the episode row to show grabbed state
        updateEpisodeRow(epNum, 'grabbed', result.group);
        ensureDlPollRunning();
        refreshEpisodeRows({ force: true });
        // Close the modal after a short delay, unless it shows another
        // search by now: a new one replaces the rows, this button with
        // them.
        setTimeout(() => {
            if (seriesPage() === page && btn.isConnected) window.ryokanModal.close('isearch-modal');
        }, 600);
    })
    .catch(err => {
        btn.textContent = 'Error';
        btn.classList.add('btn-error');
        btn.disabled = false;
        window.ryokanToast({
            kind: 'error',
            category: 'grab',
            title: `Grab failed for episode ${epNum}`,
            body: err && err.message ? err.message : 'Unknown error',
        });
    });
}


// ── Interactive batch search ───────────────────────────────────────
// Parallel flow to openInteractiveSearch but for batch releases.
// Shares the isearch-modal element so the UI only has one modal to
// style. The results render is nearly identical but routes its Grab
// action to /grab-batch instead of the per-episode /grab endpoint.

function openInteractiveBatchSearch(btn) {
    const modal = document.getElementById('isearch-modal');
    const titleEl = document.getElementById('isearch-title');
    const body = document.getElementById('isearch-body');
    titleEl.textContent = 'Interactive Batch Search';
    body.innerHTML = '<div class="isearch-loading"><span class="isearch-loading-spinner" aria-hidden="true"></span><span>Searching indexers for batch releases</span></div>';
    window.ryokanModal.open(modal);

    loadInteractiveSearch(body, `/api/series/${SD.id}/interactive-search-batch`);
}

function grabInteractiveBatchResult(btn) {
    var result;
    try { result = JSON.parse(btn.dataset.result || '{}'); } catch (_) { result = null; }
    if (!result) return;
    const url = result.magnet || result.torrent || '';
    const page = seriesPage();

    // Issue #83 — every result in the interactive batch search is a
    // batch by definition, so the file-picker modal opens unless the
    // user has opted out globally via `grab_preview_mode = 'never'`.
    // A pack whose title names no episodes opens it regardless: its
    // files are the only evidence of what it holds.
    const previewMode = window.GRAB_PREVIEW_MODE || 'batches_only';
    const unnumbered = btn.dataset.unnumbered === '1';
    if ((previewMode !== 'never' || unnumbered)
        && typeof window.openGrabPicker === 'function'
        && result.info_hash) {
        window.openGrabPicker(url, {
            title: result.title || '',
            size: result.size || '',
            seeders: Number(result.seeders) || 0,
            group: result.group || '',
            infoHash: result.info_hash || '',
            indexerId: result.indexer_id != null ? result.indexer_id : null,
            seriesId: SD.dbId || null,
            isBatch: true,
            onConfirm: function () {
                if (seriesPage() !== page) return;
                ensureDlPollRunning();
                refreshEpisodeRows({ force: true });
                if (btn.isConnected) window.ryokanModal.close('isearch-modal');
            },
        });
        return;
    }

    btn.disabled = true;
    btn.textContent = 'Grabbing…';
    fetch(`/api/series/${SD.id}/grab-batch`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
            url,
            title: result.title,
            group: result.group,
            resolution: result.resolution,
            info_hash: result.info_hash,
            size_bytes: result.size_bytes || 0,
            indexer_id: result.indexer_id ?? null,
            match_provenance: result.match_provenance ?? null,
            unnumbered
        })
    })
    .then(async r => {
        // Same error-surfacing pattern as the single-episode grab —
        // axum's `(StatusCode, String)` errors come back as plain text,
        // not JSON, so reading r.json() first drops the actual server
        // message.
        const text = await r.text();
        if (!r.ok) {
            throw new Error(text && text.trim().length > 0 ? text : 'Grab failed');
        }
        btn.textContent = 'Sent';
        btn.classList.add('btn-success');
        window.ryokanToast({
            kind: 'success',
            category: 'grab',
            title: 'Batch queued',
            body: result.title + (result.group ? ' (' + result.group + ')' : ''),
        });
        if (seriesPage() !== page) return;
        ensureDlPollRunning();
        refreshEpisodeRows({ force: true });
        setTimeout(() => {
            if (seriesPage() === page && btn.isConnected) window.ryokanModal.close('isearch-modal');
        }, 600);
    })
    .catch(err => {
        btn.textContent = 'Error';
        btn.classList.add('btn-error');
        btn.disabled = false;
        window.ryokanToast({
            kind: 'error',
            category: 'grab',
            title: 'Batch grab failed',
            body: err && err.message ? err.message : 'Unknown error',
        });
    });
}
