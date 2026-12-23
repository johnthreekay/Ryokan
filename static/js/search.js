// ── Search options persistence ─────────────────────────────────────────
//
// Mounted through `ryokanRegisterPageInit` so it binds after htmx commits
// the swap (a bare IIFE could run before `search-form` existed).
//
// Only category and filter persist: they are global preferences. The
// uploader is per-search context, and a sticky value looked like Ryokan
// forcing it. Per-series uploader overrides cover "always this uploader".
var bindSearchOptionsPersistence = function () {
    const fields = ['search-category', 'search-filter'];
    const KEY = 'nyaa_search_opts';
    const form = document.getElementById('search-form');
    if (!form) return;
    if (form.dataset.ryokanOptsBound === '1') return;
    form.dataset.ryokanOptsBound = '1';
    const saved = JSON.parse(localStorage.getItem(KEY) || '{}');
    // Strip the `search-user` key older versions persisted for the
    // uploader.
    if ('search-user' in saved) {
        delete saved['search-user'];
        localStorage.setItem(KEY, JSON.stringify(saved));
    }
    // Only before a search: a results page's form states the search in
    // its address, and a shared link must not show the viewer's saved
    // filters over it.
    const searched = !!(window.searchState && window.searchState.searched);
    if (!searched) {
        for (const id of fields) {
            if (saved[id] !== undefined && saved[id] !== '') {
                const el = document.getElementById(id);
                if (el) el.value = saved[id];
            }
        }
    }
    // An empty uploader box stays out of the address.
    form.addEventListener('formdata', function (e) {
        if (!e.formData.get('uploader')) e.formData.delete('uploader');
    });
    form.addEventListener('submit', function () {
        const opts = {};
        for (const id of fields) {
            const el = document.getElementById(id);
            if (el) opts[id] = el.value;
        }
        localStorage.setItem(KEY, JSON.stringify(opts));
    });
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('search-options-persistence', {
        check: function () { return !!document.getElementById('search-form'); },
        mount: bindSearchOptionsPersistence,
    });
} else {
    bindSearchOptionsPersistence();
}

// ── Grab ────────────────────────────────────────────────────────────────
//
// The results themselves need no script: ordering and paging are links
// and a form (`GET /search`).

function grabRelease(url, btn) {
    // The row's data-* attributes let the server link the grab to a
    // library series and feed the picker's header. Without a row
    // (another template's caller) it is a URL-only grab.
    const row = btn.closest('tr[data-score]') || btn.closest('.result-card');
    const isBatch = !!(row && row.classList.contains('is-batch'));

    // Batches open the file picker unless `grab_preview_mode` is
    // `never`. Single files skip it (nothing to pick), and so does a page
    // without the picker or a row without an info hash.
    const previewMode = (window.searchState && window.searchState.grabPreviewMode) || 'batches_only';
    const canPicker = isBatch
        && previewMode !== 'never'
        && typeof window.openGrabPicker === 'function'
        && row && row.dataset.infoHash;
    if (canPicker) {
        // The picker confirms via `/api/grab/confirm`, so `onConfirm`
        // flips the row's button to Cancel as the direct path does. For a
        // BT release the row's info hash is the client's id.
        const cancelHashFromRow = row && row.dataset.infoHash || '';
        const grabUrlFromRow = url;
        window.openGrabPicker(url, {
            title: row.dataset.name || '',
            size: row.dataset.sizeHuman || '',
            seeders: Number(row.dataset.seeders) || 0,
            group: row.dataset.group || '',
            infoHash: row.dataset.infoHash || '',
            // The listing's batch flag, not a file-count guess (which
            // mis-flags .mkv+.ass+.srt single-episode releases).
            isBatch: isBatch,
            onConfirm: function (data) {
                // The server links the picker's grab as it does a
                // direct one.
                if (data && data.link_status) {
                    grabLinkToast(data.link_status, data.series_title, null, false);
                }
                if (!cancelHashFromRow) return;
                // A result is drawn twice (table row and narrow-window
                // card), each with its own button: flip both.
                grabButtonsFor(btn, cancelHashFromRow).forEach(function (b) {
                    flipGrabButtonToCancel(b, cancelHashFromRow, grabUrlFromRow);
                });
            },
        });
        return;
    }

    btn.disabled = true;
    btn.textContent = '...';
    const payload = {url: url};
    if (row) {
        if (row.dataset.name) payload.title = row.dataset.name;
        if (row.dataset.infoHash) payload.info_hash = row.dataset.infoHash;
        if (row.dataset.date) payload.posted = row.dataset.date;
        payload.is_batch = isBatch;
        // The result's indexer, for per-indexer client routing (the
        // server falls back to the Nyaa pin).
        if (row.dataset.indexerId) payload.indexer_id = Number(row.dataset.indexerId);
    }
    fetch('/api/grab', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify(payload),
    })
    .then(resp => resp.ok ? resp.json().then(body => ({ok: true, body})) : resp.text().then(text => ({ok: false, body: text})))
    .then(result => {
        if (!result.ok) {
            // Left enabled so a failed grab can be retried.
            btn.disabled = false;
            btn.textContent = 'Error';
            btn.classList.add('btn-error');
            if (window.ryokanToast) {
                window.ryokanToast({
                    kind: 'error',
                    title: 'Grab failed',
                    body: typeof result.body === 'string' ? result.body : 'Download client rejected the request.',
                    category: 'grab',
                });
            }
            return;
        }
        const {link_status, series_title, detail, hash} = result.body || {};
        // Grab becomes Cancel. The response's hash wins over the row's:
        // a SAB grab returns an `nzo_id`, not the info hash.
        const cancelHash = hash || (row && row.dataset.infoHash) || '';
        if (cancelHash) {
            grabButtonsFor(btn, cancelHash).forEach(function (b) {
                flipGrabButtonToCancel(b, cancelHash, url);
            });
        } else {
            // No id came back (rare): lock the button as "Sent" rather
            // than offer a cancel that can't work.
            btn.textContent = 'Sent';
            btn.classList.add('btn-success');
        }
        grabLinkToast(link_status, series_title, detail, true);
    })
    .catch(() => {
        btn.disabled = false;
        btn.textContent = 'Error';
        btn.classList.add('btn-error');
        if (window.ryokanToast) {
            window.ryokanToast({
                kind: 'error',
                title: 'Grab failed',
                body: 'Network error.',
                category: 'grab',
            });
        }
    });
}

// What became of a grab in the library, as a toast. `link_status` is
// `LibraryLinkOutcome::tag()` (services/library_link.rs): a new tag there
// needs a branch here. `bare` toasts plain "Grabbed" for a grab with no
// link status; the file picker passes false since it already said so.
function grabLinkToast(link_status, series_title, detail, bare) {
    if (!window.ryokanToast) return;
    if (link_status === 'linked' && series_title) {
        window.ryokanToast({
            kind: 'success',
            title: 'Grabbed',
            body: 'Linked to ' + series_title,
            category: 'grab',
        });
    } else if (link_status === 'added' && series_title) {
        window.ryokanToast({
            kind: 'success',
            title: 'Grabbed and added to library',
            body: series_title,
            category: 'grab',
        });
    } else if (link_status === 'auto_add_disabled') {
        window.ryokanToast({
            kind: 'warn',
            title: 'Grabbed (no library link)',
            body: detail || 'Auto-add toggle is off in Settings.',
            category: 'grab',
        });
    } else if (link_status === 'ambiguous') {
        window.ryokanToast({
            kind: 'warn',
            title: 'Grabbed (no library link)',
            body: detail || 'AniList match was ambiguous.',
            category: 'grab',
        });
    } else if (link_status === 'holds_more') {
        window.ryokanToast({
            kind: 'warn',
            title: 'Grabbed (no library link)',
            body: 'The closest match, ' + series_title + ', has only one episode. This download will not be imported.',
            category: 'grab',
        });
    } else if (link_status === 'detail_fetch_failed') {
        window.ryokanToast({
            kind: 'warn',
            title: 'Grabbed (link pending)',
            body: detail || 'AniList match found but detail fetch failed; will retry on next sync.',
            category: 'grab',
        });
    } else if (link_status === 'search_failed') {
        window.ryokanToast({
            kind: 'warn',
            title: 'Grabbed (no library link)',
            body: detail || 'AniList and MyAnimeList could not be searched, so this download will not be imported. Cancel it and grab it again later.',
            category: 'grab',
        });
    } else if (link_status === 'no_match') {
        window.ryokanToast({
            kind: 'warn',
            title: 'Grabbed (no library link)',
            body: detail || 'No library or AniList match.',
            category: 'grab',
        });
    } else if (bare) {
        // 'not_attempted' (no title or hash on the form).
        window.ryokanToast({
            kind: 'success',
            title: 'Grabbed',
            category: 'grab',
        });
    }
}

// Every Grab button of one release: the pressed one and its twin in the
// other shape a result is drawn in (table row, card).
function grabButtonsFor(btn, hash) {
    var buttons = /^[0-9a-f]+$/i.test(hash)
        ? Array.from(document.querySelectorAll('[data-info-hash="' + hash + '"] .btn-grab'))
        : [];
    if (buttons.indexOf(btn) === -1) buttons.push(btn);
    return buttons;
}

// Grab button to Cancel, for both the direct grab and the picker's
// `onConfirm`. Assigning `onclick` replaces the template's inline
// `grabRelease(...)`, so the grab URL is kept on the button for
// `cancelGrabbedRelease` to wire it back. Results are never re-rendered
// in place; if that changes, a redraw would silently revert this state.
function flipGrabButtonToCancel(btn, cancelHash, grabUrl) {
    btn.disabled = false;
    btn.classList.remove('btn-success');
    btn.classList.add('btn-cancel');
    btn.textContent = 'Cancel';
    btn.dataset.cancelHash = cancelHash;
    btn.dataset.grabUrl = grabUrl || '';
    btn.onclick = function () { cancelGrabbedRelease(cancelHash, btn); };
}

// Cancel a release just grabbed here, through `/api/downloads/delete`
// (the server's `resolve_client_for_hash` finds the client). Deleting
// files is off by default: an in-flight download has barely any.
function cancelGrabbedRelease(hash, btn) {
    if (!hash) return;
    const doDelete = function (deleteFiles) {
        btn.disabled = true;
        btn.textContent = 'Canceling…';
        fetch('/api/downloads/delete', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({hash: hash, delete_files: !!deleteFiles}),
        })
        .then(function (resp) {
            if (!resp.ok) throw new Error('cancel failed');
            // Back to Grab. `onclick` must be re-wired: the inline
            // handler was replaced, and null would leave it inert.
            const grabUrl = btn.dataset.grabUrl || '';
            btn.disabled = false;
            btn.textContent = 'Grab';
            btn.classList.remove('btn-cancel', 'btn-success', 'btn-error');
            btn.onclick = function () { grabRelease(grabUrl, btn); };
            delete btn.dataset.cancelHash;
            // No grab on its way anymore: drop the server's mark from the
            // row and its card.
            document.querySelectorAll('[data-grab-state][data-info-hash="' + CSS.escape(hash) + '"]').forEach(function (el) {
                el.removeAttribute('data-grab-state');
                const mark = el.querySelector('[data-grab-mark]');
                if (mark) mark.remove();
            });
            if (window.ryokanToast) {
                window.ryokanToast({
                    kind: 'success',
                    title: 'Canceled',
                    body: 'Removed from download client',
                    category: 'grab',
                });
            }
        })
        .catch(function () {
            btn.disabled = false;
            btn.textContent = 'Cancel';
            if (window.ryokanToast) {
                window.ryokanToast({
                    kind: 'error',
                    title: 'Cancel failed',
                    body: 'Could not remove from download client. Try the Downloads page.',
                    category: 'grab',
                });
            }
        });
    };
    if (window.ryokanConfirm) {
        window.ryokanConfirm({
            title: 'Cancel grab',
            body: 'Remove this release from the download client?',
            yesLabel: 'Cancel grab',
            noLabel: 'Keep',
            extras: [{id: 'deleteFiles', label: 'Also delete downloaded files', default: false}],
        }).then(function (res) {
            if (!res.ok) return;
            doDelete(res.extras && res.extras.deleteFiles);
        });
    } else {
        // base.js not loaded: a plain confirm.
        if (window.confirm('Remove this release from the download client?')) {
            doDelete(false);
        }
    }
}

// A result with a grab already on its way (the server marks it
// `data-grab-state="pending"`) shows Cancel, as right after a grab, also
// after a reload or paging.
var markPendingGrabs = function () {
    document.querySelectorAll('[data-grab-state="pending"]').forEach(function (el) {
        const btn = el.querySelector('.btn-grab');
        const hash = el.dataset.infoHash;
        if (!btn || !hash || btn.dataset.cancelHash) return;
        flipGrabButtonToCancel(btn, hash, btn.dataset.grabUrl || '');
    });
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('search-pending-grabs', {
        check: function () { return !!document.getElementById('results-body'); },
        mount: markPendingGrabs,
    });
} else if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', markPendingGrabs);
} else {
    markPendingGrabs();
}
