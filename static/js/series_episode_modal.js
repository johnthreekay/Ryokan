// Episode-detail modal: facts, grab history, Mark failed, and Cancel.
// Delete File is a declarative `hx-post` (URL set on each open by
// `syncDeleteFileButton`); the `ryokan-episode-deleted` listener at the
// bottom updates rows and toasts.

// The open modal's episode, also read by the footer sync helpers in
// series.js so a poll tick can update the buttons live.
var _currentEpNum = null;

function showEpisodeDetail(epNum, btn) {
    // File name, size and presence come from the row's own cells, which
    // `patchEpisodeRows` keeps current.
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

    // A button mid-request when its modal closed must open clean.
    resetFooterButton(deleteBtn);
    resetFooterButton(cancelBtn);

    // The file's facts (only lines that have something to say), then
    // the grab history, which fills in the client's path and a pack's
    // whole size when it arrives (`renderGrabHistory`).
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
    // After open: both helpers no-op until the modal shows.
    syncDeleteFileButton(epNum);
    syncCancelPendingButton(epNum);
    // Ask the client once now so the history's State column is live on
    // open even when the poller is idle.
    _currentEntries = null;
    _currentRowState = episodeRowState(row);
    if (SD.dbId && typeof pollDownloadProgress === 'function') pollDownloadProgress();

    // Drawn only if the dialog still shows this episode of this series.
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
        // Not in the library: no history to fetch.
        renderGrabHistory([], epNum);
    }
}

// Which `EP_ROW_STATES` class a row has.
function episodeRowState(row) {
    if (!row) return '';
    return EP_ROW_STATES.find(function (cls) { return row.classList.contains(cls); }) || '';
}

// The open dialog's row state when its history was last fetched.
var _currentRowState = '';

// Refetch the open dialog's history when its row changed state (import
// landed, download removed): the table is drawn once per fetch, so a row
// kept a stale Mark failed button.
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

// The open modal's history entries, so a poll tick can redraw the State
// column without refetching.
var _currentEntries = null;

// The open dialog's facts: library path, client path, and size (already
// HTML, since a pack's carries a note). Empty ones are left out.
var _currentFacts = { library: '', client: '', size: '' };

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

// A state as a label, with the client's detail under it. Words as on the
// Search page: GRABBED until IMPORTED.
function grabStateHtml(st) {
    const words = { completed: 'imported' };
    const text = (words[st.text] || st.text).toUpperCase();
    return '<span class="tag ' + st.cls + '">' + escHtml(text) + '</span>' +
        (st.detail ? '<div class="grab-state-detail">' + escHtml(st.detail) + '</div>' : '');
}

// The live client item for each history row, by row id: by hash when both
// sides carry one, else the pending item to the `grabbed` row and the
// imported one to the `completed` row. Each item goes to the newest
// matching row only (entries come newest first): an older row for the
// same torrent is a record, not its present.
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

// The State cell: the client's word while it holds the torrent
// ("seeding", "paused"), else the grab's own state, with progress, speed
// or the pause reason on a dim second line.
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
    // Still downloading: the grab's state, the client's numbers under it.
    let detail = label.key === 'downloading' ? pct : label.text.toLowerCase() + ' at ' + pct;
    if (label.key === 'downloading' && item.speed > 0) detail += ', ' + formatSpeed(item.speed);
    return { cls: dbClass, text: entry.state, title: '', detail: detail };
}

// Redraw the open modal's State cells from the last poll. True while the
// client still holds this episode, so the poller keeps its 5 s cadence.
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
    // One row per grab, newest first. Stacks on a phone (`table-stacks`)
    // and scrolls inside the dialog past ten or so rows.
    const live = assignLiveItems(entries, epNum);
    let html = '<div class="grab-history-scroll"><table class="grab-history-table table-stacks"><thead><tr><th>Release</th><th>Quality</th><th>Size</th><th>Grabbed</th><th>State</th><th></th></tr></thead><tbody>';
    for (const e of entries) {
        const st = grabStateCell(e, live.get(e.id) || null);
        // Mark failed is for a grab still under way that quietly died:
        // fails it in Ryokan and searches again, leaving the client
        // alone. Cancel, in the footer, removes the download.
        const canFail = e.state === 'grabbed';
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

    // The newest grab that still stands (a `completed` row ahead of an
    // older `grabbed` one behind a failed upgrade).
    const current = entries.find(function(e) { return e.state === 'completed' || e.state === 'grabbed'; });
    if (current && current.is_batch && current.size_bytes > 0) {
        _currentFacts.size = escHtml(formatBytes(current.size_bytes)) + ' <span class="grab-history-note">whole pack</span>';
    }
    // The client's path, once post-processing saw the download finish.
    if (current && current.client_content_path) {
        _currentFacts.client = current.client_content_path;
    }
    renderEpisodeFacts();
}

function reloadGrabHistory(epNum) {
    if (!SD.dbId) return;
    const page = seriesPage();
    fetch(`/api/series/${SD.id}/grab-history/${epNum}`)
        .then(r => r.json())
        .then(entries => { if (_currentEpNum === epNum && seriesPage() === page) renderGrabHistory(entries, epNum); })
        .catch(() => {});
}

function markEpisodeFailed(historyId, epNum, btn) {
    // A pack is given up on whole, which the question must say.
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
            const data = await readAnswer(r, 'Failed');
            const grabbed = Array.isArray(data.grabbed) ? data.grabbed.length : 0;
            btn.textContent = grabbed > 0 ? 'Re-grabbed' : 'No result';
            // The rows are this series' only while its page shows.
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
                // The grab is over either way: redraw the row.
                if (showing) refreshEpisodeRows({ force: true });
                window.ryokanToast({
                    kind: 'warn',
                    category: 'auto_search',
                    title: `No replacement for episode ${epNum}`,
                    body: (Array.isArray(data.skipped) && data.skipped[0]) || 'No other release was found.',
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
            // A grab that ended meanwhile loses its button.
            reloadGrabHistory(epNum);
        });
    });
}

// For a delete or restore whose request a reverse proxy gave up on: it goes
// on in Ryokan (`ryokanProxyTimeout`).
function stillAtIt(title, what) {
    window.ryokanToast({
        kind: 'warn',
        category: 'library',
        title: title,
        body: `The connection timed out, but Ryokan goes on with the ${what}. Reload the page in a few minutes.`,
        sticky: true,
    });
}

// Delete File's answer: the handler sends `HX-Trigger:
// ryokan-episode-deleted` on success and failure (the 200 has no body,
// `hx-swap="none"`). Bound once, or each boosted visit adds a copy.
//
// Also heard on `document`: once the button has left the page, htmx
// raises the event on `document`, which a `<body>` listener never hears.
// The toast always shows; rows are touched only while the button is on
// the page, since the next series page has rows with the same numbers.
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
        // A multi-episode file lists every episode it held.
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
        // When the file went to the recycle bin, the toast offers Undo
        // (restore in place) and stays longer. One that says a download is
        // still in its client stays until it is closed, as after a series
        // is removed.
        const entryId = detail.recycle_entry_id;
        const left = !!detail.download_left;
        window.ryokanToast({
            kind: left ? 'warn' : 'success',
            category: 'library',
            title: left
                ? `${label || 'Episode'} deleted, but not everything was cleaned up`
                : label
                    ? (entryId ? `${label} moved to the recycle bin` : `${label} deleted`)
                    : 'Episode deleted',
            body: detail.message || 'File removed from disk.',
            duration: left ? 0 : (entryId ? 10000 : 4000),
            action: entryId ? {
                label: 'Undo',
                onClick: function (handle) {
                    // The answer gets a toast of its own: this one can have
                    // closed long before it comes.
                    const answered = function (toast) {
                        handle.dismiss();
                        window.ryokanToast(Object.assign({ category: 'library' }, toast));
                    };
                    fetch('/api/library/recycle/' + encodeURIComponent(entryId) + '/restore', {
                        method: 'POST',
                        headers: { 'Content-Type': 'application/json' },
                    })
                        .then(function (r) {
                            if (window.ryokanProxyTimeout(r)) return { timedOut: true };
                            return r.json().catch(function () { return { ok: false, message: 'HTTP ' + r.status }; });
                        })
                        .then(function (res) {
                            if (res && res.timedOut) {
                                handle.dismiss();
                                stillAtIt('Still restoring', 'restore');
                            } else if (res && res.ok) {
                                answered({
                                    kind: 'success',
                                    title: label ? `${label} restored` : 'Restored',
                                    body: res.message || 'The file is back where it was.',
                                });
                                if (epNum) refreshEpisodeRows({ force: true });
                                // The recycle bin can be the page on screen by now.
                                document.dispatchEvent(new CustomEvent('ryokan-recycle-restored'));
                            } else {
                                answered({ kind: 'error', title: 'Restore failed', body: (res && res.message) || 'Unknown error' });
                            }
                        })
                        .catch(function (e) {
                            answered({ kind: 'error', title: 'Restore failed', body: (e && e.message) || 'Network error' });
                        });
                },
            } : undefined,
        });
    };
    document.body.addEventListener('ryokan-episode-deleted', episodeDeleted);
    document.addEventListener('ryokan-episode-deleted', function (ev) {
        if (ev.target === document) episodeDeleted(ev);
    });
    // The answer never came, so there is no trigger. Asked by the source
    // element and not the event's target, which is `document` once the
    // button has left the page. `preventDefault()` keeps base.js from
    // calling it a failure.
    document.addEventListener('htmx:response:error', function (ev) {
        const ctx = (ev.detail && ev.detail.ctx) || {};
        if (!ctx.sourceElement || ctx.sourceElement.id !== 'btn-delete-file') return;
        if (!ctx.response || !window.ryokanProxyTimeout(ctx.response)) return;
        ev.preventDefault();
        stillAtIt('Still deleting', 'delete');
    });
}

// Cancel the open episode's downloads: each is removed from its client
// with its data, its grab marked removed and its rows undone (an episode
// with a file goes back to that file). No new search. A download can
// hold more than this episode (a pack, maybe other series' files) and
// goes whole, so the server is asked first what would go, and the
// question names it all.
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

// What an answered cancel did. With `torrent_failures` the grab is over
// in Ryokan but the client kept the download, which only a person can
// remove.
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
    const filesLeft = data.files_left || [];
    const notFound = data.files_not_found || [];
    if (filesLeft.length || notFound.length) {
        return {
            kind: 'warn',
            category: 'library',
            title: `Episode ${epNum} canceled, but the downloaded files `
                + (filesLeft.length ? 'are still there' : 'were not found'),
            body: filesLeft[0] || `Looked for ${notFound[0]}`,
            sticky: true,
        };
    }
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
    // The client can be slow to delete, and the dialog may show another
    // episode (or a reopened one) by the answer.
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
            // Rows only while this series' page shows; the dialog only
            // while it is the opening the cancel came from.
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
