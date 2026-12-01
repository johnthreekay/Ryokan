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
    for (const id of fields) {
        if (saved[id] !== undefined && saved[id] !== '') {
            const el = document.getElementById(id);
            if (el) el.value = saved[id];
        }
    }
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

// ── Results-present block (load-more + grab) ────────────────────────────
//
// The original template rendered this block only when {% if searched %},
// and initialized `hasMore` / `totalResults` via Askama-templated number
// literals. The extracted version is always loaded; it reads the same
// server state from `window.searchState` (set inline in the template
// right before this file loads) and gates execution on the presence of
// the `#results-body` element.

var searchState = window.searchState || { hasMore: false, totalResults: 0, searched: false };
var nextPage = 2;
var hasMore = !!searchState.hasMore;
var totalResults = Number(searchState.totalResults) || 0;

// Handle prefill from library "Search Nyaa" button. Mounted via
// `ryokanRegisterPageInit` so the form lookup happens after htmx
// commits the swap. Pre-fix a deep link with `?prefill=Q` would
// silently no-op on boost-nav (the IIFE ran before `search-form`
// was in DOM), and only F5 fired the auto-search.
var bindSearchPrefill = function () {
    const params = new URLSearchParams(window.location.search);
    const prefill = params.get('prefill');
    if (!prefill) return;
    const form = document.getElementById('search-form');
    if (!form) return;
    if (form.dataset.ryokanPrefillBound === '1') return;
    form.dataset.ryokanPrefillBound = '1';
    const input = document.getElementById('search-query');
    if (input) input.value = prefill;
    if (!searchState.searched) {
        // Auto-submit so results load immediately.
        form.submit();
    }
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('search-prefill', {
        check: function () { return !!document.getElementById('search-form'); },
        mount: bindSearchPrefill,
    });
} else {
    bindSearchPrefill();
}

function getSearchParams() {
    return new URLSearchParams({
        query: document.getElementById('search-query').value,
        category: document.getElementById('search-category').value,
        filter: document.getElementById('search-filter').value,
        // Form field name is `uploader` (NOT `user`) to dodge
        // browser autofill heuristics that pool `name="user"`
        // across sites. The Rust `SearchForm` deserializes
        // `uploader`; Nyaa's URL param `?u=` is built server-side.
        uploader: document.getElementById('search-user').value,
    });
}

// "Load more": the next page of results, already rendered. The server
// answers with the rows for the table and the cards for the phone
// layout, built by the same partials as the first page
// (`handlers::search::search_more`), and this appends them. It used to
// fetch JSON and build both in here.
function loadMore() {
    if (!hasMore) return;

    const btn = document.getElementById('load-more-btn');
    const status = document.getElementById('load-more-status');
    btn.disabled = true;
    btn.textContent = `Loading page ${nextPage}...`;

    const params = getSearchParams();
    params.set('p', nextPage);

    fetch(`/search/more?${params}`)
        .then(r => {
            if (!r.ok) throw new Error(`HTTP ${r.status}`);
            return r.json();
        })
        .then(data => {
            hasMore = data.has_next;

            if (data.count === 0) {
                hasMore = false;
                document.getElementById('load-more-area').style.display = 'none';
                status.textContent = `All ${totalResults} results loaded`;
                return;
            }

            // The table and the card list are two layouts of one list
            // (pages/search.css shows one or the other by width), so a
            // page goes into both.
            document.getElementById('results-body').insertAdjacentHTML('beforeend', data.rows);
            const cards = document.getElementById('results-cards');
            if (cards) cards.insertAdjacentHTML('beforeend', data.cards);
            // The new rows go where the column sort in force puts
            // them, not under the rows already there.
            if (typeof window.__ryokanSearchResort === 'function') window.__ryokanSearchResort();

            totalResults += data.count;
            nextPage++;
            document.getElementById('results-count').textContent = `${totalResults} results`;
            status.textContent = `${totalResults} results total`;

            if (hasMore) {
                btn.disabled = false;
                btn.textContent = `Load page ${nextPage}`;
            } else {
                document.getElementById('load-more-area').style.display = 'none';
                status.textContent = `All ${totalResults} results loaded`;
            }
        })
        .catch(err => {
            btn.disabled = false;
            btn.textContent = `Load page ${nextPage}`;
            // Say so: the button going back to its label alone looked
            // like nothing had been pressed.
            status.textContent = 'The next page could not be loaded. Try again.';
            console.error('Load more failed:', err);
        });
}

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
            onConfirm: function () {
                if (!cancelHashFromRow) return;
                flipGrabButtonToCancel(btn, cancelHashFromRow, grabUrlFromRow);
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
            flipGrabButtonToCancel(btn, cancelHash, url);
        } else {
            // Empty canonical id (rare — magnet add that returned
            // nothing). Fall back to the legacy "Sent" lock so the
            // button isn't clickable into a useless cancel call.
            btn.textContent = 'Sent';
            btn.classList.add('btn-success');
        }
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
        } else if (link_status === 'no_match') {
            window.ryokanToast({
                kind: 'warn',
                title: 'Grabbed (no library link)',
                body: detail || 'No library or AniList match.',
                category: 'grab',
            });
        } else {
            // 'not_attempted' (no title/hash on the form) — bare grab.
            window.ryokanToast({
                kind: 'success',
                title: 'Grabbed',
                category: 'grab',
            });
        }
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
        btn.textContent = 'Cancelling...';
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
            if (window.ryokanToast) {
                window.ryokanToast({
                    kind: 'success',
                    title: 'Cancelled',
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

// #6a — click-to-sort columns on the results table. Each row carries
// data-* attributes populated server-side (data-score, data-name,
// data-size, data-date, data-seeders, data-leechers, data-downloads).
// Clicking a sortable header toggles between asc/desc and re-orders
// the tbody rows in place. State is purely client-side — no URL
// params, no server round-trip.
(function () {
    function parseValue(raw, key) {
        if (raw == null) return null;
        // Numeric columns.
        if (key === 'score' || key === 'size' || key === 'seeders' || key === 'leechers' || key === 'downloads') {
            const n = parseFloat(raw);
            return isNaN(n) ? 0 : n;
        }
        // Date is sortable as a string in "YYYY-MM-DD HH:MM" shape;
        // empty → sort last.
        if (key === 'date') {
            return raw || '';
        }
        // Name — case-insensitive string compare.
        return String(raw).toLowerCase();
    }

    function sortRows(tbody, key, dir) {
        const rows = Array.from(tbody.children);
        const sign = dir === 'asc' ? 1 : -1;
        rows.sort(function (a, b) {
            const av = parseValue(a.dataset[key], key);
            const bv = parseValue(b.dataset[key], key);
            // Empty-date rows sort to the end regardless of direction.
            if (key === 'date') {
                if (!av && !bv) return 0;
                if (!av) return 1;
                if (!bv) return -1;
            }
            if (av < bv) return -1 * sign;
            if (av > bv) return 1 * sign;
            return 0;
        });
        const frag = document.createDocumentFragment();
        rows.forEach(function (r) { frag.appendChild(r); });
        tbody.appendChild(frag);
    }

    function bindSortHandlers() {
        const table = document.getElementById('results-table');
        if (!table) return;
        const tbody = document.getElementById('results-body');
        if (!tbody) return;
        table.querySelectorAll('th.sortable').forEach(function (th) {
            // Per-th `dataset.bound` guard: under hx-boost the IIFE
            // re-runs and we'd otherwise add another click listener
            // every visit.
            if (th.dataset.sortBound === '1') return;
            th.dataset.sortBound = '1';
            th.addEventListener('click', function () {
                const key = th.dataset.sortKey;
                const wasAsc = th.classList.contains('sort-asc');
                const wasDesc = th.classList.contains('sort-desc');
                // Clear other headers.
                table.querySelectorAll('th.sortable').forEach(function (other) {
                    other.classList.remove('sort-asc', 'sort-desc');
                });
                // Flip direction: no current sort → desc for numeric
                // columns (more is usually better), asc for name/date.
                let dir;
                if (wasAsc) dir = 'desc';
                else if (wasDesc) dir = 'asc';
                else dir = (key === 'name' || key === 'date') ? 'asc' : 'desc';
                th.classList.add(dir === 'asc' ? 'sort-asc' : 'sort-desc');
                sortRows(tbody, key, dir);
            });
        });

        // Template ships `sort-desc` on the Score column as the default
        // visual state, but the server hands us rows in Nyaa's natural
        // order (upload date descending) — not sorted by score. Without
        // this initial sort the arrow lies about the column state,
        // which read as "sort-by-score gives weird results" on page
        // load. Run the same sort the click handler would so the
        // rendered rows match whatever initial class the server set.
        const initial = table.querySelector('th.sortable.sort-asc, th.sortable.sort-desc');
        if (initial) {
            const key = initial.dataset.sortKey;
            const dir = initial.classList.contains('sort-asc') ? 'asc' : 'desc';
            sortRows(tbody, key, dir);
        }
    }
    // The sort in force, run again: for rows "Load more" has added.
    window.__ryokanSearchResort = function () {
        const table = document.getElementById('results-table');
        const tbody = document.getElementById('results-body');
        const current = table && table.querySelector('th.sortable.sort-asc, th.sortable.sort-desc');
        if (!tbody || !current) return;
        sortRows(tbody, current.dataset.sortKey, current.classList.contains('sort-asc') ? 'asc' : 'desc');
    };

    // Use the page-lifecycle helper so the bind fires AFTER htmx
    // settles each body swap. Direct script-execution-time binding
    // was racy under boost: the script tag runs as part of htmx's
    // swap evaluation and the table elements aren't always queryable
    // yet by the time the script reaches the binding code. The
    // lifecycle helper wires through `htmx.onLoad`, which fires
    // *after* the swap completes and the DOM is settled.
    //
    // `dataset.sortBound` per-th guard inside `bindSortHandlers`
    // makes the mount idempotent, so re-firing on every htmx.onLoad
    // (including on this same page if the user does an in-place
    // refresh of just the results table) doesn't accumulate listeners.
    if (typeof window.ryokanRegisterPageInit === 'function') {
        window.ryokanRegisterPageInit('search-sort', {
            check: function () { return !!document.getElementById('results-table'); },
            mount: bindSortHandlers,
        });
    } else if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', bindSortHandlers);
    } else {
        bindSortHandlers();
    }
})();
