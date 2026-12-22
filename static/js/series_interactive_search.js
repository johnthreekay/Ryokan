// Interactive search, per episode and per-series batch. Both use
// `#isearch-modal`; the server renders the table
// (templates/partials/series/interactive_search_table.html) and each
// row's Grab button carries its result JSON in `data-result`. The score
// breakdown expander is base.js's.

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
    titleEl.textContent = `Interactive Search: Episode ${epNum}`;
    body.innerHTML = '<div class="isearch-loading"><span class="isearch-loading-spinner" aria-hidden="true"></span><span>Searching indexers for episode ' + epNum + '</span></div>';
    window.ryokanModal.open(modal);

    // `htmx.ajax` sends `HX-Request`, so the handler returns the
    // rendered partial.
    loadInteractiveSearch(body, `/api/series/${SD.id}/interactive-search/${epNum}`);
}

// The dialog's body is the request's source, so a new search replaces one
// still out (`hx-sync`), as `ryokanModal.load` does. With no source htmx
// queued these on `document.body` (one running, one waiting, the rest
// dropped): a third search was never sent and its dialog showed the
// second's releases, Grab buttons included. Back and Forward wait in the
// same queue.
function loadInteractiveSearch(body, url) {
    body.setAttribute('hx-sync', 'this:replace');
    window.htmx.ajax('GET', url, { source: body, target: body, swap: 'innerHTML' });
}

// The dialog's failure message, in the empty state's markup. `htmx.ajax`
// settles the same for an error answer and for none, so its `.catch`
// never runs; the listeners below call this.
function showInteractiveSearchFailure(message, reason) {
    const body = document.getElementById('isearch-body');
    if (!body) return;
    body.innerHTML = '<div class="isearch-empty"><p></p><p class="isearch-empty-hint"></p></div>';
    body.querySelector('p').textContent = message;
    body.querySelector('.isearch-empty-hint').textContent = reason || '';
}

// Bound once per document. Both failures are raised on the request's
// source, the dialog's body. Closing the dialog aborts its search, so a
// late answer can't fill the next one.
if (!window.__ryokanIsearchListeners) {
    window.__ryokanIsearchListeners = true;
    // `preventDefault()` tells base.js this failure is reported here.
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
    // A pack whose title names no episodes is a batch grab: as this
    // episode's, the import would take one file and leave the rest.
    if (btn.dataset.unnumbered === '1') {
        grabInteractiveBatchResult(btn);
        return;
    }
    var result;
    try { result = JSON.parse(btn.dataset.result || '{}'); } catch (_) { result = null; }
    if (!result) return;
    const url = result.magnet || result.torrent || '';
    const page = seriesPage();

    // Batches open the file picker unless `grab_preview_mode` is
    // `never`; single files grab directly (nothing to pick).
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
                // The picker can answer after a new search replaced the
                // rows: close only if this button is still shown.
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
            torrent: result.torrent || '',
            title: result.title,
            group: result.group,
            resolution: result.resolution,
            info_hash: result.info_hash,
            size_bytes: result.size_bytes || 0,
            indexer_id: result.indexer_id ?? null,
            usenet: result.usenet ?? null,
            match_provenance: result.match_provenance ?? null
        })
    })
    .then(async r => {
        // Errors are plain text, not JSON: read the text first so the
        // server's message reaches the toast.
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
            title: data.already_in
                ? `Episode ${epNum}: already downloading in ${data.already_in}`
                : `Episode ${epNum} queued`,
            body: result.title + (result.group ? ' (' + result.group + ')' : ''),
        });
        // Rows and dialog are this series' only while its page shows.
        if (seriesPage() !== page) return;
        updateEpisodeRow(epNum, 'grabbed', result.group);
        ensureDlPollRunning();
        refreshEpisodeRows({ force: true });
        // Close after a moment, unless a new search has replaced the
        // rows (and this button).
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
// Same dialog; Grab posts to /grab-batch.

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

    // Every result here is a batch, so the picker opens unless
    // `grab_preview_mode` is `never`. A pack whose title names no
    // episodes opens it regardless: its files are the only evidence of
    // what it holds.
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
            torrent: result.torrent || '',
            title: result.title,
            group: result.group,
            resolution: result.resolution,
            info_hash: result.info_hash,
            size_bytes: result.size_bytes || 0,
            indexer_id: result.indexer_id ?? null,
            usenet: result.usenet ?? null,
            match_provenance: result.match_provenance ?? null,
            unnumbered
        })
    })
    .then(async r => {
        // Plain-text errors, as in the single-episode grab.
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
            title: data.already_in
                ? `Batch already downloading in ${data.already_in}`
                : 'Batch queued',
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
