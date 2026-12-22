// Add and remove from the series page. Remove has its own dialog, not
// ryokanConfirm, because it shows the folder, file count and size at
// stake.

function addSeries() {
    const btn = document.getElementById('btn-track');
    setBusyButton(btn, true, 'Adding…');
    // Reload only the page that asked: another may be showing by then,
    // with something typed in it.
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
    const cancelBtn = document.getElementById('remove-series-cancel');
    const confirmBtn = document.getElementById('remove-series-confirm');
    // Each open starts unticked (files stay, as in Sonarr and the
    // library's bulk delete).
    const excludeBox = document.getElementById('remove-series-exclude');
    if (excludeBox) excludeBox.checked = false;
    const filesBox = document.getElementById('remove-series-files');
    if (filesBox) {
        filesBox.checked = false;
        filesBox.onchange = syncRemoveSeriesChoice;
    }
    syncRemoveSeriesChoice();

    // Closing is base.js's. Assigned, not added, so reopening leaves one
    // handler.
    if (confirmBtn) {
        confirmBtn.onclick = function () {
            window.ryokanModal.close('remove-series-modal');
            performRemoveSeries(dbId);
        };
    }
    window.ryokanModal.open('remove-series-modal');
    // Focus Cancel so a stray Enter can't trigger the destructive action.
    setTimeout(function() { if (cancelBtn) cancelBtn.focus(); }, 10);
}

// Show what deleting files means while the box is ticked, and name the
// action on the button.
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
        if (window.ryokanProxyTimeout(r)) {
            window.ryokanAlert({
                title: 'Still removing',
                body: 'The connection timed out, but Ryokan goes on with the removal. The series is gone from the library when it has finished.',
            });
            setBusyButton(btn, false);
            return null;
        }
        // JSON either way: the cleanup summary, or {ok:false, stage,
        // message}. A malformed body still yields a message.
        let data = {};
        try { data = await r.json(); } catch (_) {}
        if (!r.ok) {
            const stage = data.stage ? ' [' + data.stage + ']' : '';
            throw new Error((data.message || 'Remove failed') + stage);
        }
        return data;
    })
    .then(data => {
        if (!data) return;
        // The series is gone either way. What the cleanup left behind (a
        // folder shared with another series, a folder that couldn't be
        // deleted, a download the client wouldn't drop) is toasted on the
        // library page (one queued toast, as the queue holds one).
        const leftovers = [];
        const folderPartly = !!data && (data.folder === 'recycled_partly' || data.folder === 'removed_partly');
        const folderFailed = folderPartly || (!!data && (data.folder === 'error' || data.folder === 'refused'));
        if (data && data.folder === 'shared') {
            leftovers.push(`The files were left in place because ${data.folder_detail || 'another series'} uses the same folder.`);
        } else if (folderPartly) {
            const went = data.folder === 'recycled_partly'
                ? 'The series folder is in the recycle bin, but part of it could not be removed from the library'
                : 'Part of the series folder could not be deleted';
            leftovers.push(`${went}: ${data.folder_detail || 'unknown error'}.`);
        } else if (data && data.folder === 'kept') {
            leftovers.push(`The series folder was kept: ${data.folder_detail}.`);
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
        // `replace`: the removed series' URL leaves history (a stray Back
        // would 404), and the library is a fresh load rather than a
        // back-forward cache snapshot from before the delete.
        window.location.replace('/');
    })
    .catch(err => {
        // Show the real reason.
        window.ryokanAlert({
            title: 'Remove failed',
            body: err && err.message ? err.message : 'unknown error',
        });
        setBusyButton(btn, false);
    });
}

// Whether the page on screen is still this library id's series page.
function seriesPageShowing(dbId) {
    const data = document.getElementById('series-data');
    return !!data && String(data.dataset.dbId || '') === String(dbId);
}

// Refresh and scan: refetch metadata and air dates, start the classify
// scan, then reload. A failure leaves the page as it is.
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
    fetch('/api/library/refresh', {
        method: 'POST',
        headers: {'Content-Type': 'application/x-www-form-urlencoded'},
        body: new URLSearchParams({ series_id: SD.dbId }),
    })
    .then(async r => {
        // Success is JSON; a failure is the handler's plain-text reason.
        if (!r.ok) throw new Error((await r.text()) || 'Refresh failed');
        return r.json().catch(() => ({}));
    })
    .then(() => {
        toast.finalize({
            kind: 'success',
            title: 'Series refreshed',
            body: 'Metadata and air dates updated. Files with no quality tag yet are being classified in the background.',
        });
        // Reload only this series' page (a boosted navigation doesn't
        // cancel the fetch); the toast is restored after the reload.
        if (seriesPageShowing(refreshedId)) {
            window.location.reload();
        } else {
            setBusyButton(btn, false);
        }
    })
    .catch(err => {
        setBusyButton(btn, false);
        toast.finalize({
            kind: 'error',
            title: 'Refresh failed',
            body: err && err.message ? err.message : 'The request did not complete.',
        });
    });
}
