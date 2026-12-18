// Add / remove series — the flows hit when an untracked series page
// renders (Add Series button) or when an already-tracked series's
// Remove Series button is clicked. The remove path opens a custom
// confirmation modal (rather than the generic ryokanConfirm) because
// it needs to surface concrete stakes — folder path, file count,
// total bytes — that the generic confirm primitive can't represent.

function addSeries() {
    const btn = document.getElementById('btn-track');
    setBusyButton(btn, true, 'Adding…');
    // Only the page that asked is loaded again: by then another may be
    // showing, and a reload there would drop what is typed in it.
    const page = seriesPage();
    const showAsAdded = () => {
        if (seriesPage() === page) location.reload();
    };

    fetch('/api/library/add', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
            anilist_id: parseInt(SD.providerId),
            mal_id: SD.malId ? parseInt(SD.malId) : null,
            title: SD.titleEnglish || SD.titleRomaji || SD.titleNative,
            title_romaji: SD.titleRomaji,
            title_english: SD.titleEnglish,
            title_native: SD.titleNative,
            cover_url: SD.coverUrl,
            format: SD.format,
            status: SD.status,
            episodes: SD.episodes ? parseInt(SD.episodes) : null,
            // Needed at add time for the folder name; see add_series.js.
            season_year: SD.seasonYear ? parseInt(SD.seasonYear) : null,
        })
    })
    .then(r => readAnswer(r, 'Add failed'))
    .then(data => {
        // Stays disabled: the page reloads into the tracked view.
        btn.classList.remove('is-loading');
        const label = btn.querySelector('.btn-label');
        if (label) label.textContent = 'Added';
        if (data.hydrating) {
            window.ryokanToast({
                kind: 'info',
                category: 'library',
                title: 'Added to library',
                body: 'Fetching metadata…',
            });
            setTimeout(showAsAdded, 4000);
        } else {
            setTimeout(showAsAdded, 400);
        }
    })
    .catch(err => {
        setBusyButton(btn, false);
        window.ryokanToast({
            kind: 'error',
            category: 'library',
            title: 'Failed to add series',
            body: err && err.message ? err.message : 'Unknown error',
        });
    });
}

function removeSeries(dbId) {
    // Open the dedicated destructive modal. This is a one-off rather than
    // a ryokanConfirm call because library-remove needs to render concrete
    // stakes (path, file count, size) that the generic confirm primitive
    // can't represent. See the #remove-series-modal block above.
    const cancelBtn = document.getElementById('remove-series-cancel');
    const confirmBtn = document.getElementById('remove-series-confirm');
    // A fresh open starts with both boxes unticked; a tick from a
    // dialog that was cancelled must not carry over. Unticked, the
    // files stay, as in Sonarr and the library's bulk delete.
    const excludeBox = document.getElementById('remove-series-exclude');
    if (excludeBox) excludeBox.checked = false;
    const filesBox = document.getElementById('remove-series-files');
    if (filesBox) {
        filesBox.checked = false;
        filesBox.onchange = syncRemoveSeriesChoice;
    }
    syncRemoveSeriesChoice();

    // Cancel, the X, Escape and a click outside are the dialog
    // controller's (base.js). Assigned, not added, so opening it twice
    // leaves one handler.
    if (confirmBtn) {
        confirmBtn.onclick = function () {
            window.ryokanModal.close('remove-series-modal');
            performRemoveSeries(dbId);
        };
    }
    window.ryokanModal.open('remove-series-modal');
    // Focus Cancel by default so a stray Enter keypress can't
    // surprise-trigger the destructive action.
    setTimeout(function() { if (cancelBtn) cancelBtn.focus(); }, 10);
}

// What deleting the files means is shown while the box is ticked, and
// the button says which of the two it will do.
function syncRemoveSeriesChoice() {
    const files = !!(document.getElementById('remove-series-files') || {}).checked;
    const detail = document.getElementById('remove-series-files-detail');
    if (detail) detail.hidden = !files;
    const confirmBtn = document.getElementById('remove-series-confirm');
    if (confirmBtn) confirmBtn.textContent = files ? 'Remove and delete files' : 'Remove from library';
}

function performRemoveSeries(dbId) {
    const btn = document.getElementById('btn-track');
    const deleteFiles = !!(document.getElementById('remove-series-files') || {}).checked;
    setBusyButton(btn, true, deleteFiles ? 'Deleting…' : 'Removing…');

    fetch('/api/library/remove', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
            id: dbId,
            delete_files: deleteFiles,
            add_exclusion: !!(document.getElementById('remove-series-exclude') || {}).checked,
        })
    })
    .then(async r => {
        // Backend always replies with JSON now — success body is the
        // cleanup summary, error body is {ok:false, stage, message}.
        // Best-effort parse so a malformed body still shows *something*
        // useful instead of silently collapsing to a generic 'Error'.
        let data = {};
        try { data = await r.json(); } catch (_) {}
        if (!r.ok) {
            const stage = data.stage ? ' [' + data.stage + ']' : '';
            throw new Error((data.message || 'Remove failed') + stage);
        }
        return data;
    })
    .then(data => {
        // The series is gone either way; what the cleanup left behind
        // is said on the library page this navigates to (one queued
        // toast, since the queue holds one). A folder another series
        // also uses is kept with its files. A folder that could not be
        // deleted (permissions, an unreachable media root) or a
        // download the client would not drop used to pass without a
        // word, leaving orphans nothing pointed at.
        const leftovers = [];
        const folderFailed = !!data && (data.folder === 'error' || data.folder === 'refused');
        if (data && data.folder === 'shared') {
            leftovers.push(`The files were left in place because ${data.folder_detail || 'another series'} uses the same folder.`);
        } else if (folderFailed) {
            leftovers.push(`The series folder was not deleted: ${data.folder_detail || 'unknown error'}. Its files are still on disk.`);
        }
        const torrentErrors = (data && data.torrent_errors) || [];
        if (torrentErrors.length) {
            const more = torrentErrors.length > 1 ? ` (and ${torrentErrors.length - 1} more)` : '';
            leftovers.push(`A download could not be removed from the download client: ${torrentErrors[0]}${more}.`);
        }
        if (leftovers.length) {
            const kept = !folderFailed && !torrentErrors.length;
            window.ryokanQueueToast({
                title: kept ? 'Files kept' : 'Removed, but not everything was cleaned up',
                body: leftovers.join('\n'),
                kind: 'warn',
                category: 'library',
                sticky: !kept,
            });
        }
        // `replace` rather than `href = '/'` because:
        //   * The series we just removed has its detail URL
        //     (`/series/<id>`) at the top of history; leaving it
        //     there means a stray Back press lands on a 404.
        //   * `replace` does not interact with bfcache the way an
        //     assignment can — the destination is a fresh load,
        //     never a snapshot of the pre-delete library.
        // The reported 2026-05-02 symptom of "removed series didn't
        // disappear from /" matched a forward-cache restore: the
        // browser served a snapshot of `/` from before the delete
        // because we'd visited `/` earlier in the session and the
        // navigation looked snapshot-able to the bfcache heuristic.
        window.location.replace('/');
    })
    .catch(err => {
        // Surface the real reason instead of the old generic 'Error'
        // button state — this was the bug where rss_seen's missing
        // ON DELETE CASCADE silently blocked every remove with
        // "FOREIGN KEY constraint failed" and the user had no way to
        // see it without devtools.
        window.ryokanAlert({
            title: 'Remove failed',
            body: err && err.message ? err.message : 'unknown error',
        });
        setBusyButton(btn, false);
    });
}

// Refresh and scan (the toolbar's first button): this series' metadata
// and air dates fetched again and the classify scan started, then a
// reload so the page shows what came back. The toast outlives the reload (live
// toasts are restored on a full load), so the result is read on the
// refreshed page. A failure keeps the page as it is: there is nothing
// new to show, and the message says why.
// Whether the page on screen is still the series page for this library
// id (`#series-data` carries it; see series_helpers.js).
function seriesPageShowing(dbId) {
    const data = document.getElementById('series-data');
    return !!data && String(data.dataset.dbId || '') === String(dbId);
}

function refreshAndScanSeries(btn) {
    if (!SD.dbId || (btn && btn.disabled)) return;
    const refreshedId = SD.dbId;
    setBusyButton(btn, true, 'Refreshing…');
    const toast = window.ryokanToast({
        kind: 'info',
        category: 'library',
        title: 'Refreshing series',
        body: SD.titleEnglish || SD.titleRomaji || SD.titleNative || '',
        sticky: true,
        busy: true,
    });
    const leaving = watchPageLeaving();
    fetch('/api/library/refresh', {
        method: 'POST',
        headers: {'Content-Type': 'application/x-www-form-urlencoded'},
        body: new URLSearchParams({ series_id: SD.dbId }),
    })
    .then(async r => {
        // Success is JSON, a failure is the handler's plain-text reason.
        if (!r.ok) throw new Error((await r.text()) || 'Refresh failed');
        return r.json().catch(() => ({}));
    })
    .then(() => {
        toast.finalize({
            kind: 'success',
            title: 'Series refreshed',
            body: 'Metadata and air dates updated. Files with no quality tag yet are being classified in the background.',
        });
        // Reload to show what came back, but only this series' own
        // page: the request can take a while, and by now the user may
        // be somewhere else (a boosted navigation does not cancel a
        // fetch). Reloading that page would throw away whatever they
        // were doing there.
        if (seriesPageShowing(refreshedId)) {
            window.location.reload();
        } else {
            setBusyButton(btn, false);
        }
    })
    .catch(err => {
        // A reload in the middle ends the request, and with it the
        // refresh: nothing failed, and nothing is left to report.
        if (leaving.left) {
            toast.dismiss();
            return;
        }
        setBusyButton(btn, false);
        toast.finalize({
            kind: 'error',
            title: 'Refresh failed',
            body: err && err.message ? err.message : 'The request did not complete.',
        });
    })
    .finally(leaving.done);
}
