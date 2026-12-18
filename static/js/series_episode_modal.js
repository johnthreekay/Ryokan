// Episode-detail modal: history, mark-failed, cancel-pending, and
// the cross-file-shared `_currentEpNum` cursor used by the modal-
// footer button-sync helpers in series.js. Per-row Delete File button
// is wired declaratively via `hx-post` (URL set per-modal-open in
// `showEpisodeDetail`); the `ryokan-episode-deleted` listener at the
// bottom handles the row update + toast.

// Shared cursor for the currently-open modal — also read by the
// modal-footer sync helpers in series.js (`syncCancelPendingButton`,
// `syncDeleteFileButton`) so a poll-tick that flips the row state
// can update the buttons live without the modal re-opening.
var _currentEpNum = null;

function showEpisodeDetail(epNum, btn) {
    // The file's name, its size and whether it is there, read off the
    // row's own cells (the File name column's tooltip, the Size column,
    // the row's class), which `patchEpisodeRows` keeps current.
    const row = btn.closest('tr');
    const fileCell = row && row.querySelector('td.ep-col-file');
    const sizeCell = row && row.querySelector('td.ep-col-size');
    const filename = (fileCell && fileCell.getAttribute('title')) || '';
    const size = sizeCell ? sizeCell.textContent.trim() : '';
    const onDisk = !!row && row.classList.contains('ep-row-have');
    const modal = document.getElementById('ep-detail-modal');
    const titleEl = document.getElementById('ep-detail-title');
    const body = document.getElementById('ep-detail-body');
    const deleteBtn = document.getElementById('btn-delete-file');
    const cancelBtn = document.getElementById('btn-cancel-pending');
    _currentEpNum = epNum;
    titleEl.textContent = 'Episode ' + epNum;

    // Reset both footer buttons before toggling visibility so a button
    // that was mid-request when its modal was closed shows up clean in
    // the next episode's modal.
    resetFooterButton(deleteBtn);
    resetFooterButton(cancelBtn);

    // Delete-file and Cancel-Pending button visibility are both synced
    // after the modal is shown (below). The actual logic lives in
    // `syncDeleteFileButton` / `syncCancelPendingButton` (series.js)
    // so updateEpisodeRow / patchEpisodeRows can re-run them after
    // they mutate the row class — without that, a download finishing
    // mid-modal-open would leave the Delete File button hidden (it
    // was set from the row's state when the modal opened), and a
    // Mark-Failed → re-grab cycle would leave Cancel Pending hidden
    // for the same reason.

    // What is known about the episode's file, as a list of name and
    // value like the series header's, and under it what was grabbed
    // for it. A line is there only when it has something to say: an
    // episode with no file used to read "Library path: Not in library
    // root" and "Size: —". The history fills in the rest when it
    // arrives (`renderGrabHistory`): where the download client keeps
    // the files, which with hardlinks is worth seeing beside the
    // library's path, and a pack's whole size.
    _currentFacts = {
        library: (onDisk && filename) ? episodeLibraryPath(filename) : '',
        client: '',
        size: size ? escHtml(size) : '',
    };
    body.innerHTML =
        '<dl class="detail-facts ep-detail-facts" id="ep-detail-facts"></dl>' +
        '<div id="grab-history-body" class="ep-detail-history">Loading…</div>';
    renderEpisodeFacts();
    window.ryokanModal.open(modal);
    // Now that the modal is open, sync the footer Delete File and
    // Cancel-Pending button visibilities. Both helpers gate on
    // `modal.style.display === 'flex'`, so calling them before the
    // display flip would be a no-op. They're shared with the
    // refresh path so a download finishing mid-modal-open updates
    // both buttons live.
    syncDeleteFileButton(epNum);
    syncCancelPendingButton(epNum);
    // Ask the download client once now, so the grab history's State
    // column shows "seeding" / "paused" on open even when the poller
    // is idle; the poller keeps ticking while the modal stays open.
    _currentEntries = null;
    _currentRowState = episodeRowState(row);
    if (SD.dbId && typeof pollDownloadProgress === 'function') pollDownloadProgress();

    // Load grab history. The answer is drawn only if the dialog still
    // shows this episode of this series: a slow one used to land in the
    // dialog opened after it.
    if (SD.dbId) {
        const page = seriesPage();
        const current = () => _currentEpNum === epNum && seriesPage() === page;
        fetch(`/api/series/${SD.id}/grab-history/${epNum}`)
            .then(r => r.json())
            .then(entries => { if (current()) renderGrabHistory(entries, epNum); })
            .catch(() => {
                const el = document.getElementById('grab-history-body');
                if (el && current()) el.textContent = 'The history could not be loaded.';
            });
    } else {
        // A series that is not in the library has no history to fetch.
        renderGrabHistory([], epNum);
    }
}

// Which of its states a row is drawn in (`ep-row-have`, `ep-row-queued`
// and so on), as one word.
function episodeRowState(row) {
    if (!row) return '';
    return EP_ROW_STATES.find(function (cls) { return row.classList.contains(cls); }) || '';
}

// The open dialog's episode row, as it was when its grab history was
// last asked for.
var _currentRowState = '';

// The open dialog's grab history is fetched again when its row changed
// state under it (the import landed, the download was removed): the
// table is drawn once per fetch, and a row kept the Mark failed button
// it was drawn with after its grab had ended.
function syncGrabHistoryRows(epNum) {
    const modal = document.getElementById('ep-detail-modal');
    if (!modal || modal.style.display !== 'flex' || epNum == null || epNum !== _currentEpNum) return;
    let state = _currentRowState;
    for (const row of document.querySelectorAll('.episode-table tbody tr')) {
        const numCell = row.querySelector('.ep-col-num');
        if (!numCell || parseInt(numCell.textContent.trim()) !== epNum) continue;
        state = episodeRowState(row);
        break;
    }
    if (state === _currentRowState) return;
    _currentRowState = state;
    reloadGrabHistory(epNum);
}

// Grab-history entries of the open modal, kept so a poll tick can
// re-render the State column with the client's live state without
// refetching the history.
var _currentEntries = null;

// The open dialog's facts: the library file's path, where the download
// client keeps it, and the size (already HTML, since a pack's carries
// a note). Drawn by `renderEpisodeFacts`, which leaves out what is
// empty.
var _currentFacts = { library: '', client: '', size: '' };

// A library file's whole path: the media root, the series' folder, and
// the file's own path inside it.
function episodeLibraryPath(filename) {
    const data = document.getElementById('series-data').dataset;
    return [data.mediaRoot || '', data.folderName || '', filename].filter(Boolean).join('/');
}

function renderEpisodeFacts() {
    const list = document.getElementById('ep-detail-facts');
    if (!list) return;
    const facts = _currentFacts;
    list.innerHTML =
        (facts.library ? '<dt>Library path</dt><dd class="ep-detail-path">' + escHtml(facts.library) + '</dd>' : '') +
        (facts.client ? '<dt>Output path</dt><dd class="ep-detail-path">' + escHtml(facts.client) + '</dd>' : '') +
        (facts.size ? '<dt>Size</dt><dd>' + facts.size + '</dd>' : '');
}

// A state as a label, the way the rest of the app draws one, with what
// the download client adds under it. The words are the Search page's:
// a grab is GRABBED until it is IMPORTED.
function grabStateHtml(st) {
    const words = { completed: 'imported' };
    const text = (words[st.text] || st.text).toUpperCase();
    return '<span class="tag ' + st.cls + '">' + escHtml(text) + '</span>' +
        (st.detail ? '<div class="grab-state-detail">' + escHtml(st.detail) + '</div>' : '');
}

// The live client item for each history row, keyed by row id. A row
// matches by torrent hash when both sides carry one, else the pending
// item goes to the `grabbed` row and the imported item to the
// `completed` row. Each client item is handed to one row only, the
// newest (entries arrive newest first): the same torrent can have an
// older row that is a record of the grab, not the torrent's present.
function assignLiveItems(entries, epNum) {
    const byHash = dlPoll.lastByHash || {};
    const forEpisode = (dlPoll.lastItems || {})[epNum] || null;
    const used = new Set();
    const out = new Map();
    for (const entry of entries) {
        const hash = (entry.grab_hash || '').toLowerCase();
        let item = null;
        if (hash && byHash[hash]) {
            item = byHash[hash];
        } else if (forEpisode && !hash) {
            if (entry.state === 'grabbed' && !forEpisode.imported) item = forEpisode;
            if (entry.state === 'completed' && forEpisode.imported) item = forEpisode;
        }
        if (!item || used.has(item.hash)) continue;
        used.add(item.hash);
        out.set(entry.id, item);
    }
    return out;
}

// The State cell: the client's word when it still holds the torrent
// ("seeding", "paused"), else the grab's own state; a dim second line
// carries progress, speed, or why it is paused.
function grabStateCell(entry, item) {
    const dbClass = entry.state === 'failed' ? 'grab-state-failed'
        : entry.state === 'removed' ? 'grab-state-removed'
        : entry.state === 'replaced' ? 'grab-state-replaced'
        : entry.state === 'completed' ? 'grab-state-completed'
        : 'grab-state-grabbed';
    if (!item) return { cls: dbClass, text: entry.state, title: '', detail: '' };
    const label = clientStateLabel(item);
    const pct = (item.progress * 100).toFixed(1) + '%';
    if (label.key === 'seeding') {
        return {
            cls: 'grab-state-seeding', text: 'seeding',
            title: item.imported ? 'Imported; the torrent is still seeding in the download client' : 'Download complete; seeding while it waits for import',
            detail: item.imported ? '' : (window.POST_PROCESSING_ENABLED ? 'waiting for import' : 'complete'),
        };
    }
    if (label.key === 'paused') {
        return {
            cls: 'grab-state-paused', text: 'paused',
            title: item.seeding_done ? 'Stopped by the download client at its seeding limit' : 'Paused in the download client',
            detail: item.seeding_done ? 'seeding limit reached' : (item.imported || item.progress >= 1 ? '' : 'at ' + pct),
        };
    }
    if (label.key === 'error') {
        return { cls: 'grab-state-failed', text: 'error', title: 'The download client reports an error for this torrent', detail: '' };
    }
    // Still downloading: the grab's own state, with the client's numbers under it.
    let detail = label.key === 'downloading' ? pct : label.text.toLowerCase() + ' at ' + pct;
    if (label.key === 'downloading' && item.speed > 0) detail += ', ' + formatSpeed(item.speed);
    return { cls: dbClass, text: entry.state, title: '', detail: detail };
}

// Re-render the open modal's State cells from the poller's latest
// response. Returns true when the modal is open on an episode the
// client still holds, so the poller keeps its 5s cadence for it.
function syncGrabHistoryState(epNum) {
    const modal = document.getElementById('ep-detail-modal');
    if (!modal || modal.style.display !== 'flex' || epNum == null || epNum !== _currentEpNum) return false;
    if (!_currentEntries) return !!(dlPoll.lastItems || {})[epNum];
    const live = assignLiveItems(_currentEntries, epNum);
    for (const cell of document.querySelectorAll('#grab-history-body td[data-history-id]')) {
        const entry = _currentEntries.find(function(e) { return String(e.id) === cell.dataset.historyId; });
        if (!entry) continue;
        const st = grabStateCell(entry, live.get(entry.id) || null);
        cell.title = st.title;
        cell.innerHTML = grabStateHtml(st);
    }
    return live.size > 0;
}

function renderGrabHistory(entries, epNum) {
    const el = document.getElementById('grab-history-body');
    if (!el) return;
    _currentEntries = entries || [];
    if (!entries || !entries.length) {
        el.textContent = _currentFacts.library ? 'No grab history for this file.' : 'Nothing has been grabbed for this episode.';
        return;
    }
    // One row a grab, newest first: the release, what it was read as,
    // its size, when, and where it stands. The file's name and the
    // group each had a column too; the group is in the release's name
    // and the file's is the library path over the table. Blocks on a
    // phone (`table-stacks`, base.css). The table scrolls inside the
    // dialog past ten or so rows.
    const live = assignLiveItems(entries, epNum);
    let html = '<div class="grab-history-scroll"><table class="grab-history-table table-stacks"><thead><tr><th>Release</th><th>Quality</th><th>Size</th><th>Grabbed</th><th>State</th><th></th></tr></thead><tbody>';
    for (const e of entries) {
        // What the download client is doing with the torrent while it
        // still has it (seeding, paused, how far along); the grab's own
        // state otherwise.
        const st = grabStateCell(e, live.get(e.id) || null);
        // Mark failed is for a grab still under way that has quietly
        // died: it fails the grab in Ryokan and searches again, without
        // touching the download client. Cancel, in the footer, is the
        // one that removes the download.
        const canFail = e.state === 'grabbed';
        // A pack's size is the whole pack's, and says so.
        const sizeText = formatBytes(e.size_bytes);
        const sizeCell = sizeText
            ? escHtml(sizeText) + (e.is_batch ? ' <span class="grab-history-note">pack</span>' : '')
            : '';
        html += `<tr>
            <td class="grab-history-release stack-first" title="${escHtml(e.release_title)}">${escHtml(e.release_title)}${e.grab_match_summary ? `<div class="grab-history-note">${escHtml(e.grab_match_summary)}</div>` : ''}</td>
            <td>${escHtml(e.quality_tag)}</td>
            <td class="grab-history-dim">${sizeCell}</td>
            <td class="grab-history-dim" data-label="Grabbed"><span data-ts="${escHtml(e.grabbed_at)}">${escHtml(e.grabbed_at)}</span></td>
            <td data-history-id="${e.id}"${st.title ? ` title="${escHtml(st.title)}"` : ''}>${grabStateHtml(st)}</td>
            <td class="stack-last">${canFail ? `<button class="btn btn-sm btn-flat btn-flat-danger" onclick="markEpisodeFailed(${e.id}, ${epNum}, this)">Mark failed</button>` : ''}</td>
        </tr>`;
    }
    html += '</tbody></table></div>';
    el.innerHTML = html;
    if (window.ryokanRefreshTimestamps) window.ryokanRefreshTimestamps();

    // The newest grab that still stands: a `completed` row before an
    // older `grabbed` one behind a failed upgrade.
    const current = entries.find(function(e) { return e.state === 'completed' || e.state === 'grabbed'; });
    // When that grab was a pack, the size is the pack's.
    if (current && current.is_batch && current.size_bytes > 0) {
        _currentFacts.size = escHtml(formatBytes(current.size_bytes)) + ' <span class="grab-history-note">whole pack</span>';
    }
    // Where the download client keeps it, once post-processing has
    // seen the download finished.
    if (current && current.client_content_path) {
        _currentFacts.client = current.client_content_path;
    }
    renderEpisodeFacts();
}

// The open dialog's grab history, fetched again and redrawn.
function reloadGrabHistory(epNum) {
    if (!SD.dbId) return;
    const page = seriesPage();
    fetch(`/api/series/${SD.id}/grab-history/${epNum}`)
        .then(r => r.json())
        .then(entries => { if (_currentEpNum === epNum && seriesPage() === page) renderGrabHistory(entries, epNum); })
        .catch(() => {});
}

function markEpisodeFailed(historyId, epNum, btn) {
    // A pack is given up on whole, which the question has to say.
    const entry = (_currentEntries || []).find(function(e) { return e.id === historyId; });
    const isPack = !!(entry && entry.is_batch);
    window.ryokanConfirm({
        title: `Mark episode ${epNum}'s grab as failed`,
        body: (isPack
            ? 'Ryokan gives up on this pack, for every episode it holds, and searches for another release of this episode.'
            : 'Ryokan gives up on this grab and searches for another release.')
            + ' The download itself is left in the download client.',
        yesLabel: 'Mark failed',
        noLabel: 'Cancel',
        extras: [{id: 'blocklist', label: 'Also add this release to the blocklist', default: false}],
    }).then(function(res) {
        if (!res.ok) return;
        const addToBlocklist = !!res.extras.blocklist;
        btn.disabled = true;
        btn.textContent = 'Searching…';
        const page = seriesPage();
        fetch(`/api/series/${SD.id}/mark-failed/${epNum}`, {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({ history_id: historyId, blocklist: addToBlocklist })
        })
        .then(async r => {
            // A refusal is the server's own sentence, not JSON.
            const data = await readAnswer(r, 'Failed');
            const grabbed = Array.isArray(data.grabbed) ? data.grabbed.length : 0;
            btn.textContent = grabbed > 0 ? 'Re-grabbed' : 'No result';
            // The rows are this series' only while its page is showing.
            const showing = seriesPage() === page;
            if (grabbed > 0) {
                const first = data.grabbed[0];
                if (showing) {
                    updateEpisodeRow(epNum, 'grabbed', first.release_group);
                    ensureDlPollRunning();
                    refreshEpisodeRows({ force: true });
                }
                window.ryokanToast({
                    kind: 'success',
                    category: 'auto_search',
                    title: `Episode ${epNum} re-grabbed`,
                    body: first.release_title + (first.release_group ? ' (' + first.release_group + ')' : ''),
                });
            } else {
                // The grab is over either way: the row goes back to
                // what the episode has.
                if (showing) refreshEpisodeRows({ force: true });
                window.ryokanToast({
                    kind: 'warn',
                    category: 'auto_search',
                    title: `No replacement for episode ${epNum}`,
                    body: 'No other release was found.',
                });
            }
            reloadGrabHistory(epNum);
        })
        .catch(err => {
            btn.disabled = false;
            btn.textContent = 'Mark failed';
            window.ryokanToast({
                kind: 'error',
                category: 'auto_search',
                title: `Mark-failed error for episode ${epNum}`,
                body: err && err.message ? err.message : 'Unknown error',
            });
            // A grab that ended while the dialog was open loses its button.
            reloadGrabHistory(epNum);
        });
    });
}

// Per-episode delete is wired declaratively: the `#btn-delete-file`
// in the modal footer carries `hx-post` (URL set per-modal-open in
// `showEpisodeDetail`), `data-ryokan-confirm-*` (routed through the
// htmx:confirm bridge in `base.js`), `hx-on::after:request` (closes
// the modal on success), and `hx-swap="none"` (the empty 200 response
// from the handler has no body to swap — the row update happens via
// the `ryokan-episode-deleted` listener below). The handler emits an
// `HX-Trigger: ryokan-episode-deleted` header on both success and
// failure so a single listener handles toast + row state.
//
// One-shot guard: hx-boost re-evaluates this script on every nav-back
// to a series page. Without the guard, each visit adds another copy of
// the listener and a single delete fires N toasts on the Nth visit
// ("Episode 10 deleted × 7" was the symptom). Same pattern repeated
// at the other module-scope listeners across system.js / settings.js.
//
//
// Heard on `document` too: htmx raises the answer's event on the button
// that sent the request, and when that button has left the page with a
// navigation, on `document` itself, which a listener on `<body>` never
// hears. A delete answered after its page was left said nothing at
// all, a failed one included. The toast follows the user; the rows are
// touched only while the button is still on the page, since the next
// series page has rows with the same numbers.
if (!window.__ryokanSeriesListeners) {
    window.__ryokanSeriesListeners = true;
    const episodeDeleted = function (ev) {
        const detail = ev.detail || {};
        const epNum = parseInt(detail.episode_number, 10);
        const onPage = ev.target !== document;
        if (!detail.ok) {
            window.ryokanToast({
                kind: 'error',
                category: 'library',
                title: epNum ? `Delete failed for episode ${epNum}` : 'Delete failed',
                body: detail.message || 'Unknown error',
            });
            return;
        }
        // A multi-episode file lists every episode it held; each row
        // gets the stamp.
        const held = Array.isArray(detail.episode_numbers) && detail.episode_numbers.length
            ? detail.episode_numbers.map(function (n) { return parseInt(n, 10); }).filter(Boolean)
            : (epNum ? [epNum] : []);
        if (onPage) {
            held.forEach(function (n) { updateEpisodeRow(n, 'deleted'); });
            if (held.length) refreshEpisodeRows({ force: true });
        }
        const label = held.length > 1
            ? `Episodes ${held[0]}-${held[held.length - 1]}`
            : (epNum ? `Episode ${epNum}` : '');
        // Recycle bin (#123): when the file went to the bin the payload
        // carries the entry id, and the toast gets an Undo that restores
        // it in place. Longer duration so there's time to change your mind.
        const entryId = detail.recycle_entry_id;
        window.ryokanToast({
            kind: 'success',
            category: 'library',
            title: label
                ? (entryId ? `${label} moved to the recycle bin` : `${label} deleted`)
                : 'Episode deleted',
            body: detail.message || 'File removed from disk.',
            duration: entryId ? 10000 : 4000,
            action: entryId ? {
                label: 'Undo',
                onClick: function (handle) {
                    fetch('/api/library/recycle/' + encodeURIComponent(entryId) + '/restore', {
                        method: 'POST',
                        headers: { 'Content-Type': 'application/json' },
                    })
                        .then(function (r) {
                            return r.json().catch(function () { return { ok: false, message: 'HTTP ' + r.status }; });
                        })
                        .then(function (res) {
                            if (res && res.ok) {
                                handle.update({
                                    kind: 'success',
                                    title: label ? `${label} restored` : 'Restored',
                                    body: res.message || 'The file is back where it was.',
                                });
                                if (epNum) refreshEpisodeRows({ force: true });
                            } else {
                                handle.update({ kind: 'error', title: 'Restore failed', body: (res && res.message) || 'Unknown error' });
                            }
                        })
                        .catch(function (e) {
                            handle.update({ kind: 'error', title: 'Restore failed', body: (e && e.message) || 'Network error' });
                        });
                },
            } : undefined,
        });
    };
    document.body.addEventListener('ryokan-episode-deleted', episodeDeleted);
    document.addEventListener('ryokan-episode-deleted', function (ev) {
        if (ev.target === document) episodeDeleted(ev);
    });
}

// Cancel the downloads under way for the open episode: each is removed
// from its client with its data, its grab is marked removed and the rows
// it wrote are undone, so an episode with a file goes back to that file.
// Ryokan does not search again. A download can hold more than this
// episode (a pack, maybe with files of another series) and goes whole,
// so the server is asked first what the cancel would remove, and the
// question names all of it.
function cancelPendingBody(epNum, holds) {
    const tail = ' Ryokan does not search for another release.';
    if (!holds || !holds.whole_download_needed) {
        return `Episode ${epNum}'s download is removed from the download client, with what it has downloaded so far.` + tail;
    }
    const episodes = (holds.episodes || []).join(', ');
    let body = `Episode ${epNum} is part of a pack` + (episodes ? ` (${episodes})` : '')
        + '. The whole pack is removed from the download client, with what it has downloaded so far.';
    const others = (holds.other_series || []).map(function(s) { return s.title; }).filter(Boolean);
    if (others.length) body += ` That includes its episodes of ${others.join(', ')}.`;
    return body + tail;
}

// What a cancel that was answered did. The grab is over in Ryokan even
// when its client would not delete the download (`torrent_failures`),
// and then the download is still there and only a person can remove it.
function canceledToast(epNum, data, holds) {
    const failures = data.torrent_failures || [];
    if (failures.length) {
        return {
            kind: 'warn',
            category: 'library',
            title: `Episode ${epNum} canceled, but the download is still in the client`,
            body: failures[0],
            sticky: true,
        };
    }
    if (!data.cancelled) {
        return {
            kind: 'info',
            category: 'library',
            title: `Nothing to cancel for episode ${epNum}`,
            body: data.note || 'The download had already ended.',
        };
    }
    const what = data.cancelled > 1 ? `${data.cancelled} downloads were`
        : (holds && holds.whole_download_needed ? 'The pack was' : 'The download was');
    return {
        kind: 'success',
        category: 'library',
        title: `Episode ${epNum} canceled`,
        body: `${what} removed from the download client.`,
    };
}

async function cancelPendingEpisode() {
    const epNum = _currentEpNum;
    if (!epNum) return;
    // The dialog as it is open now. The client can take a while over
    // the delete, and by the answer the dialog may show another
    // episode, or this one opened again with its buttons given back.
    const opening = window.ryokanModal.opening('ep-detail-modal');
    const shown = () => window.ryokanModal.opening('ep-detail-modal') === opening;
    const url = `/api/series/${SD.id}/cancel-pending/${epNum}`;
    let holds = null;
    try {
        const r = await fetch(url + '?preview=true', { method: 'POST' });
        if (r.ok) holds = await r.json();
    } catch (_) {}
    if (!shown()) return;
    const confirmed = await window.ryokanConfirm({
        title: 'Cancel download',
        body: cancelPendingBody(epNum, holds),
        yesLabel: 'Cancel download',
        noLabel: 'Keep',
    });
    if (!confirmed.ok) return;
    const btn = document.getElementById('btn-cancel-pending');
    if (btn) { btn.disabled = true; btn.textContent = 'Canceling…'; }
    // An episode with a file keeps its row: only the download goes.
    const deleteBtn = document.getElementById('btn-delete-file');
    const hasFile = !!deleteBtn && deleteBtn.style.display !== 'none';
    const page = seriesPage();
    fetch(url + (holds && holds.whole_download_needed ? '?whole_download=true' : ''), { method: 'POST' })
        .then(async r => {
            const data = await readAnswer(r, 'Cancel failed');
            // The rows are this series' only while its page is showing,
            // and the dialog is this cancel's only while it is the
            // opening the cancel was pressed in.
            if (shown()) window.ryokanModal.close('ep-detail-modal');
            if (seriesPage() === page) {
                if (!hasFile) updateEpisodeRow(epNum, 'deleted');
                refreshEpisodeRows({ force: true });
            }
            window.ryokanToast(canceledToast(epNum, data, holds));
        })
        .catch(err => {
            if (btn && shown()) resetFooterButton(btn);
            window.ryokanToast({
                kind: 'error',
                category: 'library',
                title: `Cancel failed for episode ${epNum}`,
                body: err && err.message ? err.message : 'Unknown error',
            });
        });
}
