// ── localStorage search options persistence (always-present block) ─────
//
// Mounted via `ryokanRegisterPageInit` so the prefill + form-submit
// listener fire AFTER htmx commits the body swap. Pre-fix this was
// a bare IIFE that ran at script-load; under boost the script
// could finish loading before `search-form` was committed (per the
// relations-carousel diagnosis), the form lookup returned null,
// and the localStorage save-on-submit listener never bound → the
// user's category/filter choice didn't persist across boost-
// nav-driven searches until F5.
//
// Persists only the dropdown-shaped knobs (category, filter): those
// are global preferences the user sets once and reuses. The
// uploader field deliberately stays OUT of the persistence list —
// it's a per-search context, not a global preference, and stickying
// `SubsPlease` (or whatever) across every future search confused
// users on docker-fresh installs into thinking Ryokan was forcing
// the value. Per-series uploader overrides on the series page are
// the right surface for "always use this uploader for this show."
var bindSearchOptionsPersistence = function () {
    const fields = ['search-category', 'search-filter'];
    const KEY = 'nyaa_search_opts';
    const form = document.getElementById('search-form');
    if (!form) return;
    if (form.dataset.ryokanOptsBound === '1') return;
    form.dataset.ryokanOptsBound = '1';
    const saved = JSON.parse(localStorage.getItem(KEY) || '{}');
    // One-shot cleanup for users with the legacy `search-user` key
    // already in localStorage from an older Ryokan version that
    // persisted the uploader field. Without this, the stale value
    // would sit in localStorage forever (the rewrite below only
    // writes the current `fields` list, but legacy keys stick
    // around since `setItem` writes the whole object). Strip on
    // first visit post-upgrade so the value doesn't keep
    // reappearing if any future code path ever reads the raw
    // localStorage entry.
    if ('search-user' in saved) {
        delete saved['search-user'];
        localStorage.setItem(KEY, JSON.stringify(saved));
    }
    // Only on the page before a search. A results page's form states
    // the search in its address (the server renders it), and a link
    // someone was sent must not show their own saved filters over it.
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
// The results themselves need no script: the order and the pages are
// links and a form (`GET /search`, with the search in its address),
// which is why "Load more" and the click-to-sort headings that used to
// live here are gone.

function grabRelease(url, btn) {
    // Pull the row's data-* attributes so the backend can link the
    // grab to a library series (#6d) and so we can feed the file-
    // picker modal a useful header when we route that way. Falls
    // back to a URL-only grab when the button wasn't mounted inside
    // a result row — e.g. a caller from a different template.
    const row = btn.closest('tr[data-score]') || btn.closest('.result-card');
    const isBatch = !!(row && row.classList.contains('is-batch'));

    // Issue #83 — batch releases open the interactive file picker
    // unless the user's `grab_preview_mode` config is `never`, in
    // which case the Grab button takes the direct /api/grab path
    // for 1.3.0-style one-click behavior. Single-file releases
    // always bypass the picker (nothing to pick). If the picker
    // isn't available on this page (no modal DOM, no info_hash
    // on the row), fall through to the direct grab so the button
    // keeps working.
    const previewMode = (window.searchState && window.searchState.grabPreviewMode) || 'batches_only';
    const canPicker = isBatch
        && previewMode !== 'never'
        && typeof window.openGrabPicker === 'function'
        && row && row.dataset.infoHash;
    if (canPicker) {
        // Capture the row's hash + URL for the post-picker Cancel
        // wire-up. The picker confirms via `/api/grab/confirm` (not
        // `/api/grab`), so the post-`/api/grab` Cancel logic below
        // wouldn't otherwise fire — we hand `onConfirm` to the
        // picker so the original row's Grab button still flips into
        // Cancel state once a batch grab lands. For BT releases
        // `row.dataset.infoHash` IS the canonical id qBit knows the
        // torrent by, so cancel via /api/downloads/delete with this
        // hash works the same as the direct-grab path.
        const cancelHashFromRow = row && row.dataset.infoHash || '';
        const grabUrlFromRow = url;
        window.openGrabPicker(url, {
            title: row.dataset.name || '',
            size: row.dataset.sizeHuman || '',
            seeders: Number(row.dataset.seeders) || 0,
            group: row.dataset.group || '',
            infoHash: row.dataset.infoHash || '',
            // Carry the search-hit's batch classification through to
            // the preview POST so the backend's grab-row write uses
            // the listing's flag instead of a file-count proxy (which
            // mis-flags .mkv+.ass+.srt single-episode releases).
            isBatch: isBatch,
            onConfirm: function (data) {
                // The picker's grab is linked to its series (or the
                // series added) by the server, as a direct grab is.
                if (data && data.link_status) {
                    grabLinkToast(data.link_status, data.series_title, null, false);
                }
                if (!cancelHashFromRow) return;
                // A result is on the page twice, as a table row and as
                // a card for a narrow window, each with its own button.
                // Only the one that was pressed used to change, so the
                // other still offered Grab for a release already in
                // the client.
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
        payload.is_batch = isBatch;
        // Multi-client routing — round-trip the result's indexer_id so
        // the backend can dispatch through the per-indexer pin. Falls
        // through to the Nyaa pin server-side when absent.
        if (row.dataset.indexerId) payload.indexer_id = Number(row.dataset.indexerId);
    }
    fetch('/api/grab', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify(payload),
    })
    .then(resp => resp.ok ? resp.json().then(body => ({ok: true, body})) : resp.text().then(text => ({ok: false, body: text})))
    .then(result => {
        // Outcome → button copy + toast. The `link_status` tag comes
        // from the `LibraryLinkOutcome::tag()` impl in
        // `services::library_link.rs`; new tags there MUST be added
        // here too or the toast falls through to the generic "Sent"
        // copy. Series title (when applicable) is rendered into the
        // toast body so the user sees what got linked or added.
        if (!result.ok) {
            // Enabled again: a grab that failed can be tried again
            // without reloading the page.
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
        // Convert the Grab button into a Cancel button so users can
        // unwind a manual-search grab without leaving the page. The
        // canonical hash from the response is preferred over the
        // row's pre-add `data-info-hash` because BT hashes happen to
        // be the same shape but SAB grabs return an `nzo_id` that
        // wouldn't match the row's hash.
        const cancelHash = hash || (row && row.dataset.infoHash) || '';
        if (cancelHash) {
            grabButtonsFor(btn, cancelHash).forEach(function (b) {
                flipGrabButtonToCancel(b, cancelHash, url);
            });
        } else {
            // Empty canonical id (rare — magnet add that returned
            // nothing). Fall back to the legacy "Sent" lock so the
            // button isn't clickable into a useless cancel call.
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
// the `LibraryLinkOutcome::tag()` from `services::library_link.rs`; new
// tags there MUST be added here too. `bare` shows the plain "Grabbed"
// for a grab with no link status; the file picker has said as much
// itself and passes false.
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
        // 'not_attempted' (no title/hash on the form) — bare grab.
        window.ryokanToast({
            kind: 'success',
            title: 'Grabbed',
            category: 'grab',
        });
    }
}

// Every Grab button of one release: the pressed one, and its twin in
// the other of the two shapes a result is drawn in (table row, card).
function grabButtonsFor(btn, hash) {
    var buttons = /^[0-9a-f]+$/i.test(hash)
        ? Array.from(document.querySelectorAll('[data-info-hash="' + hash + '"] .btn-grab'))
        : [];
    if (buttons.indexOf(btn) === -1) buttons.push(btn);
    return buttons;
}

// Convert a Grab button into the post-grab Cancel state. Used by
// both the direct `/api/grab` path and the picker `onConfirm`
// callback so a search-row Grab button gets the same Cancel UX
// regardless of which grab pipeline served the request. Captures
// the original URL on the button so the post-cancel reset can
// rewire a fresh "Grab" click — assigning `btn.onclick` clobbers
// the inline `onclick="grabRelease(...)"` from the template.
//
// **Re-render assumption:** this works because the search results
// table appends new rows on `loadMore()` paginated load but never
// re-renders existing ones; the swapped-in onclick survives for the
// life of the row. If a future change ever re-renders existing
// rows in place (e.g. live-update of seed counts via SSE), the
// post-grab Cancel state would silently revert to a fresh Grab
// button mid-operation. Re-binding the onclick from a row-mutation
// observer would fix that — but until such a change lands, the
// simpler shape is fine. `cancelGrabbedRelease` correctly re-wires
// `onclick` back to `grabRelease` after a successful cancel, so
// the round-trip is intact.
function flipGrabButtonToCancel(btn, cancelHash, grabUrl) {
    btn.disabled = false;
    btn.classList.remove('btn-success');
    btn.classList.add('btn-cancel');
    btn.textContent = 'Cancel';
    btn.dataset.cancelHash = cancelHash;
    btn.dataset.grabUrl = grabUrl || '';
    btn.onclick = function () { cancelGrabbedRelease(cancelHash, btn); };
}

// Cancel a release the user just grabbed via the search-page Grab
// button. Hits the same endpoint the Downloads-page delete button
// uses (`/api/downloads/delete`), routed by hash. The handler's
// `resolve_client_for_hash` will dispatch to whichever client the
// grab landed in (BT default, SAB by `SABnzbd_nzo_` prefix, or the
// per-grab `download_client_id` stamp written when the grab linked
// to a library series). The confirm modal includes a checkbox for
// removing files; for an in-flight torrent / queued NZB the file
// barely exists yet so the default (off) is the safe pick — a
// re-grab of the same release re-uses the same path.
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
            // Reset the button so the user can re-grab if they want.
            // Re-wiring `onclick` is necessary because the conversion
            // to Cancel replaced the inline `onclick="grabRelease(..)"`;
            // setting it to null would leave the button inert.
            const grabUrl = btn.dataset.grabUrl || '';
            btn.disabled = false;
            btn.textContent = 'Grab';
            btn.classList.remove('btn-cancel', 'btn-success', 'btn-error');
            btn.onclick = function () { grabRelease(grabUrl, btn); };
            delete btn.dataset.cancelHash;
            // The row no longer has a grab on its way: drop the mark
            // the server drew, from the table row and from its card.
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
        // Fallback for the (impossible-in-practice) case where base.js
        // hasn't loaded — behave like a plain confirm dialog so the
        // button still works.
        if (window.confirm('Remove this release from the download client?')) {
            doDelete(false);
        }
    }
}

// The score-breakdown expander handling (close on outside click /
// Escape, fixed positioning inside an overflow-clipping ancestor)
// lives in base.js; it used to be duplicated here.


// A result the library already has a grab on its way for (the server
// marks its row and card `data-grab-state="pending"`) gets its button
// as Cancel, the state the button is left in right after a grab. Before
// this a reload, or coming back from another page of results, showed a
// plain Grab on a release that was already downloading.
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
