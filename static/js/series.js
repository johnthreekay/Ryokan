// Series page: episode-row sync and download-progress polling. The
// page's other series_*.js files load as separate <script> tags and call
// each other through globals, resolved at call time.

function updateEpisodeRow(epNum, state, group) {
    const rows = document.querySelectorAll('.episode-table tbody tr');
    for (const row of rows) {
        const numCell = row.querySelector('.ep-col-num');
        if (!numCell || parseInt(numCell.textContent.trim()) !== epNum) continue;

        if (state === 'grabbed') {
            row.classList.remove('ep-row-missing', 'ep-row-unaired');
            row.classList.add('ep-row-queued');
            const qualityCell = row.querySelector('.ep-col-quality');
            if (qualityCell) {
                // A 0% bar at once; the download poller updates it.
                if (!qualityCell.dataset.originalHtml) {
                    qualityCell.dataset.originalHtml = qualityCell.innerHTML;
                }
                setQualityHtml(qualityCell, DL_PROGRESS_HTML_ZERO);
            }
        } else if (state === 'deleted') {
            // Strip both have and queued, or a cancelled pending row keeps
            // `ep-row-queued` beside `ep-row-missing` until the next force
            // refresh.
            row.classList.remove('ep-row-have', 'ep-row-queued');
            // A cancelled grab on an unaired episode goes back to Unaired,
            // not red Missing (`data-unaired`, kept fresh by
            // syncEpisodeDataset).
            var wasUnaired = row.dataset.unaired === 'true';
            row.classList.add(wasUnaired ? 'ep-row-unaired' : 'ep-row-missing');
            setStatusCell(row.querySelector('.ep-col-status'), wasUnaired ? 'unaired' : 'missing');
            const qualityCell = row.querySelector('.ep-col-quality');
            if (qualityCell) {
                setQualityLabel(qualityCell, wasUnaired, '');
                // Drop the stash so a later progress bar doesn't restore
                // the stale queued HTML.
                delete qualityCell.dataset.originalHtml;
            }
        }
        break;
    }
    // The open modal's Cancel and Delete buttons follow the row. No-ops
    // when the modal is closed or on another episode.
    syncCancelPendingButton(epNum);
    syncDeleteFileButton(epNum);
}

// The modal's Cancel download button shows while something downloads for
// the episode: the row is queued, or the last poll holds a download in
// flight (a row with a file is never drawn queued, so an upgrade in
// flight is only seen in the poll). No-op unless the modal is open
// (`display: flex`) on this episode.
function syncCancelPendingButton(epNum) {
    const modal = document.getElementById('ep-detail-modal');
    if (!modal || modal.style.display !== 'flex') return;
    if (_currentEpNum !== epNum) return;
    const cancelBtn = document.getElementById('btn-cancel-pending');
    if (!cancelBtn) return;
    let isPending = false;
    const rows = document.querySelectorAll('.episode-table tbody tr');
    for (const row of rows) {
        const numCell = row.querySelector('.ep-col-num');
        if (!numCell || parseInt(numCell.textContent.trim()) !== epNum) continue;
        isPending = row.classList.contains('ep-row-queued');
        break;
    }
    const item = (dlPoll.lastItems || {})[epNum];
    if (item && !item.imported) isPending = true;
    cancelBtn.style.display = isPending ? '' : 'none';
    syncEpisodeFooter();
}

// Hide the episode dialog's footer when neither of its buttons shows.
function syncEpisodeFooter() {
    const footer = document.getElementById('ep-detail-footer');
    if (!footer) return;
    footer.hidden = Array.from(footer.children).every(btn => btn.style.display === 'none');
}

// The episodes in the file `row` shows, its own included. A two-episode
// file is on both rows, and a delete takes it for both.
function episodesOfFile(rows, row) {
    const file = (r) => r.querySelector('.ep-col-file')?.getAttribute('title') || '';
    const name = file(row);
    return Array.from(rows)
        .filter((r) => r === row || (name && file(r) === name))
        .map((r) => parseInt(r.querySelector('.ep-col-num')?.textContent.trim(), 10))
        .filter((n) => !Number.isNaN(n))
        .sort((a, b) => a - b);
}

function deleteFileBody(epNum, episodes, recycleOn) {
    const restore = ' You can restore it from the Recycle Bin page until it is purged.';
    if (episodes.length > 1) {
        const names = `${episodes.slice(0, -1).join(', ')} and ${episodes[episodes.length - 1]}`;
        return `Episodes ${names} are in one file. `
            + (recycleOn
                ? 'Move it to the recycle bin with all of them?' + restore
                : 'Delete it from disk with all of them? This cannot be undone.');
    }
    return recycleOn
        ? `Move the file for Episode ${epNum} to the recycle bin?` + restore
        : `Delete the file for Episode ${epNum} from disk? This cannot be undone.`;
}

// The modal's Delete File button follows the row's `ep-row-have` class,
// rerun after every row patch so a download that lands while the modal is
// open shows the button. Its hx-post URL and confirm text are per episode,
// so they are set and `htmx.process()`ed each time. No-op unless the modal
// is open on this episode.
function syncDeleteFileButton(epNum) {
    const modal = document.getElementById('ep-detail-modal');
    if (!modal || modal.style.display !== 'flex') return;
    if (_currentEpNum !== epNum) return;
    const deleteBtn = document.getElementById('btn-delete-file');
    if (!deleteBtn) return;
    let onDisk = false;
    let episodes = [];
    const rows = document.querySelectorAll('.episode-table tbody tr');
    for (const row of rows) {
        const numCell = row.querySelector('.ep-col-num');
        if (!numCell || parseInt(numCell.textContent.trim()) !== epNum) continue;
        onDisk = row.classList.contains('ep-row-have');
        episodes = episodesOfFile(rows, row);
        break;
    }
    deleteBtn.style.display = onDisk ? '' : 'none';
    syncEpisodeFooter();
    if (onDisk) {
        deleteBtn.setAttribute(
            'hx-post',
            `/api/series/${SD.id}/delete-file/${epNum}`,
        );
        const recycleOn = SD.recycleEnabled === 'true';
        deleteBtn.setAttribute(
            'data-ryokan-confirm-body',
            deleteFileBody(epNum, episodes, recycleOn),
        );
        deleteBtn.setAttribute(
            'data-ryokan-confirm-yes',
            recycleOn ? 'Move to recycle bin' : 'Delete',
        );
        if (window.htmx && typeof window.htmx.process === 'function') {
            window.htmx.process(deleteBtn);
        }
    }
}

// --- Relations carousel scroll buttons ---
// The horizontal-scroll list gets chevron buttons when it overflows (the
// native scrollbar is thin and easy to miss), and `.no-scroll` drops them
// when the cards fit. At an edge a button is made invisible with
// `.is-edge`, not `hidden`: base.css's `[hidden] { display: none
// !important }` takes it out of layout, so the cards jumped 36px at each
// end and a smooth scroll to the end stopped short.
//
// Mounted through `ryokanRegisterPageInit`, after the swap commits: an
// injected script can run before the swap settles and measure
// `scrollWidth` with no cards, leaving `.no-scroll` stuck.
var initRelationsCarousel = function (section) {
    const EDGE_SLOP = 2; // pixels of tolerance for "reached the edge"
    const row = section.querySelector('.relations-row');
    const track = section.querySelector('.relation-cards');
    const btnLeft = section.querySelector('.relation-scroll-btn-left');
    const btnRight = section.querySelector('.relation-scroll-btn-right');
    if (!row || !track || !btnLeft || !btnRight) return;
    // Guard: the immediate-mount path can run again after htmx.onLoad
    // already mounted, which would double the click listeners.
    if (section.dataset.ryokanRelationsBound === '1') return;
    section.dataset.ryokanRelationsBound = '1';

    // Invisible and inert at its end, but keeping its slot. `disabled`
    // takes it out of the tab order too.
    const setAtEdge = (btn, atEdge) => {
        btn.classList.toggle('is-edge', atEdge);
        btn.disabled = atEdge;
    };

    const updateButtons = () => {
        // Measured against the row, which keeps its width, not the
        // track, which narrows by two buttons once they show.
        const scrollable = track.scrollWidth > row.clientWidth + EDGE_SLOP;
        if (!scrollable) {
            row.classList.add('no-scroll');
            return;
        }
        row.classList.remove('no-scroll');
        const atStart = track.scrollLeft <= EDGE_SLOP;
        const atEnd = track.scrollLeft >= track.scrollWidth - track.clientWidth - EDGE_SLOP;
        // An arrow reaching its end while focused hands focus to the
        // other: disabling the focused button would drop a keyboard
        // user's place to the top of the page.
        if (atStart && document.activeElement === btnLeft && !atEnd) btnRight.focus();
        if (atEnd && document.activeElement === btnRight && !atStart) btnLeft.focus();
        setAtEdge(btnLeft, atStart);
        setAtEdge(btnRight, atEnd);
    };

    const scrollByViewport = direction => {
        // About one viewport minus a card, so the edge card stays
        // visible as an anchor.
        const delta = Math.max(track.clientWidth - 152, 200) * direction;
        track.scrollBy({ left: delta, behavior: 'smooth' });
    };

    btnLeft.addEventListener('click', () => scrollByViewport(-1));
    btnRight.addEventListener('click', () => scrollByViewport(1));
    track.addEventListener('scroll', updateButtons, { passive: true });
    // ResizeObserver, not a `window` resize listener: the observer goes
    // with the detached section, while window listeners stacked up on
    // every boosted visit.
    if (typeof ResizeObserver !== 'undefined') {
        new ResizeObserver(updateButtons).observe(track);
    }

    updateButtons();
};

// The synopsis is cut to four lines by CSS: show More only when there is
// more, and measure again when the column resizes. Never write to an
// element with an id here: htmx restores such an element's attributes
// from the response when navigating between series pages
// (templates/AGENTS.md).
var initSynopsis = function () {
    var box = document.querySelector('.detail-synopsis');
    if (!box) return;
    var body = box.querySelector('.synopsis-body');
    var btn = box.querySelector('.synopsis-toggle');
    if (!body || !btn) return;
    var measure = function () {
        if (box.classList.contains('is-open')) return;
        btn.hidden = body.scrollHeight <= body.clientHeight + 1;
    };
    btn.addEventListener('click', function () {
        var open = box.classList.toggle('is-open');
        btn.textContent = open ? 'Less' : 'More';
        btn.setAttribute('aria-expanded', open ? 'true' : 'false');
    });
    if (typeof ResizeObserver !== 'undefined') {
        new ResizeObserver(measure).observe(body);
    }
    measure();
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('series-synopsis', {
        check: () => !!document.querySelector('.detail-synopsis'),
        mount: () => initSynopsis(),
        unmount: () => {
            // The observer goes with the element it watches.
        },
    });
}

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('series-relations-carousel', {
        check: () => !!document.querySelector('.relations-section'),
        mount: () => {
            document.querySelectorAll('.relations-section').forEach(section => {
                initRelationsCarousel(section);
            });
        },
        unmount: () => {
            // Nothing to clear: observers go with the old nodes, and the
            // new sections arrive without the bind guard.
        },
    });
}

// --- Episode download progress polling ---
//
// Poller state is on `window`, not a bare `var`: this script re-executes
// on every boosted visit, and a `var dlPollTimer = null` would lose the
// previous visit's timer handle, stacking one more poller per visit.
var dlPoll = (window.__ryokanSeriesDlPoll = window.__ryokanSeriesDlPoll || {
    // The waiting timer of the next poll, null once it has fired.
    timer: null,
    // The page (`seriesPage()`) a poll is on its way for, and how many
    // polls in a row got no answer.
    flight: null,
    failures: 0,
    // The page a row refresh is on its way for, else false.
    refreshing: false,
    // A force refresh asked for while a non-force one is in flight is
    // chained when that one settles, so a grab's force patch isn't lost.
    queuedForce: false,
    // Episode → item from the last /download-progress answer, for the
    // modal's grab history State column (seeding, paused).
    lastItems: {},
    lastByHash: {},
});

// Markup the live row updates write, the same series.html renders.
// tests/js_constants_audit.rs fails on an all-caps name used here but
// defined nowhere (a missing one threw on every in-place update).
//
// The status cell's icon: a state class picks the mask and color in
// pages/series.css, and the title names the state.
var EP_STATUS = {
    have: ['ep-have', 'On disk'],
    downloaded: ['ep-have', 'Downloaded, not imported'],
    missing: ['ep-missing', 'Missing'],
    unaired: ['ep-unaired', 'Unaired'],
};
var EP_STATUS_CLASSES = ['ep-have', 'ep-missing', 'ep-unaired'];
var DL_PROGRESS_HTML_ZERO = '<div class="dl-progress-wrap"><div class="dl-progress-bar"><div class="dl-progress-fill" style="width:0%"></div></div><span class="dl-progress-text">0.0%</span></div>';
var REVIEW_TAG_HTML = ' <span class="tag tag-needs-review" title="Low-confidence tag">⚠ review</span>';

// Text as the browser serializes it from `innerHTML`, so built markup
// compares equal to what a cell holds.
function escCellText(value) {
    return String(value).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/\u00a0/g, '&nbsp;');
}

// The quality cell holds markup (a tag, a progress bar) or the label
// Missing or Unaired, styled by `ep-q-missing` / `ep-q-unaired`. A cell
// is written only when it changes: a forced refresh runs after every
// grab, search and delete, and rewriting 1,180 unchanged rows cost One
// Piece's page over 100 ms of main-thread work.
function setQualityHtml(cell, html) {
    cell.classList.toggle('ep-q-missing', false);
    cell.classList.toggle('ep-q-unaired', false);
    if (cell.innerHTML !== html) cell.innerHTML = html;
}

function setQualityLabel(cell, unaired, suffix) {
    cell.classList.toggle('ep-q-missing', !unaired);
    cell.classList.toggle('ep-q-unaired', unaired);
    const html = (unaired ? 'Unaired' : 'Missing') + suffix;
    if (cell.innerHTML !== html) cell.innerHTML = html;
}

// A row's state class, one of four. Unchanged, nothing is written.
var EP_ROW_STATES = ['ep-row-have', 'ep-row-queued', 'ep-row-unaired', 'ep-row-missing'];
function setRowState(row, state) {
    for (const cls of EP_ROW_STATES) row.classList.toggle(cls, cls === state);
}

// The status cell in one `EP_STATUS` state, writing only what changed.
function setStatusCell(cell, state) {
    if (!cell) return;
    const [cls, title] = EP_STATUS[state];
    for (const c of EP_STATUS_CLASSES) cell.classList.toggle(c, c === cls);
    if (cell.getAttribute('title') !== title) cell.setAttribute('title', title);
}

// The client's state in the Downloads page's words. `paused` covers a
// torrent stopped at the client's own seeding limit (`seeding_done`) too:
// to the user both mean the client isn't moving it.
function clientStateLabel(item) {
    const kind = item.state_kind || '';
    if (kind === 'errored' || kind === 'not-fetched') return { key: 'error', text: 'Error' };
    if (kind === 'warning') return { key: 'warning', text: 'Warning' };
    if (kind === 'paused' || kind === 'paused-complete' || item.seeding_done) return { key: 'paused', text: 'Paused' };
    if (kind.startsWith('seeding') || kind === 'checking-seed') return { key: 'seeding', text: 'Seeding' };
    if (kind === 'downloading-stalled') return { key: 'stalled', text: 'Stalled' };
    if (kind === 'downloading-queued') return { key: 'queued', text: 'Queued' };
    if (kind === 'checking-download') return { key: 'checking', text: 'Checking' };
    return { key: 'downloading', text: 'Downloading' };
}

// Sync the episode table with the server's state.
//
// By default only rows showing a progress bar are patched (the poll path:
// a download left the progress answer because it imported or failed).
// `{ force: true }`, from grab, delete and search handlers, patches every
// row. The season summary is always recomputed, since an import can land
// mid-poll.
function refreshEpisodeRows(options) {
    const opts = options || {};
    const force = !!opts.force;
    if (!SD.dbId) return;
    const page = seriesPage();
    if (dlPoll.refreshing === page) {
        // One is in flight: don't duplicate it, but chain a force
        // refresh if asked.
        if (force) dlPoll.queuedForce = true;
        return;
    }
        // The page this refresh is for. One still out for a page that was
        // left doesn't block this one, and its answer is dropped.
    dlPoll.refreshing = page;
    dlPoll.queuedForce = false;
    fetch(`/api/series/${SD.id}/episodes`)
        .then(r => r.ok ? r.json() : null)
        .then(episodes => {
            if (!episodes || seriesPage() !== page) return;
            patchEpisodeRows(episodes, force);
            updateSeasonSummary(episodes);
            // The open modal's footer and history follow the patched rows.
            syncDeleteFileButton(_currentEpNum);
            syncCancelPendingButton(_currentEpNum);
            syncGrabHistoryRows(_currentEpNum);
        })
        .catch(() => {})
        .finally(() => {
            if (dlPoll.refreshing !== page) return;
            dlPoll.refreshing = false;
            if (dlPoll.queuedForce) {
                dlPoll.queuedForce = false;
                if (seriesPage() === page) refreshEpisodeRows({ force: true });
            }
        });
}

// Sync the row's file facts (unaired marker, size, file name, override
// button) with the /episodes payload. `showEpisodeDetail` reads size and
// file name from the row's cells, so without this a modal opened after a
// download landed showed the stale values. Writes only what changed.
function syncEpisodeDataset(row, ep) {
    // The unaired marker, for updateEpisodeRow's 'deleted' flip.
    if (typeof ep.unaired === 'boolean') {
        const unaired = ep.unaired ? 'true' : 'false';
        if (row.dataset.unaired !== unaired) row.dataset.unaired = unaired;
    }
    // The optional File name and Size columns, which the dialog reads
    // too.
    if (typeof ep.size_display === 'string') {
        const sizeCell = row.querySelector('.ep-col-size');
        if (sizeCell && sizeCell.textContent !== ep.size_display) sizeCell.textContent = ep.size_display;
    }
    if (typeof ep.filename === 'string') {
        const fileCell = row.querySelector('.ep-col-file');
        if (fileCell) syncFileCell(fileCell, ep.filename);
    }
    // The override button's prefill `data-class` (absent with no tag)
    // and its pinned mark, which an import or classify pass can change.
    const override = row.querySelector('.btn-episode-override');
    if (override && typeof ep.class_source === 'string') {
        const cls = ep.class_source
            ? [ep.class_source, ep.class_resolution, ep.class_is_remux, ep.class_is_bdmv, ep.class_web_kind].join('|')
            : null;
        if (override.getAttribute('data-class') !== cls) {
            if (cls === null) override.removeAttribute('data-class');
            else override.setAttribute('data-class', cls);
        }
        // Off while there is nothing to tag, as series.html renders it.
        const nothingToTag = !ep.on_disk && !ep.quality && !ep.quality_state;
        if (override.disabled !== nothingToTag) override.disabled = nothingToTag;
        const pinned = !!ep.manual_override;
        if (override.classList.contains('is-manual-override') !== pinned) {
            override.classList.toggle('is-manual-override', pinned);
            override.title = pinned ? 'Edit pinned tag' : 'Override tag';
            override.setAttribute('aria-label', (pinned ? 'Edit pinned' : 'Override') + ' source/resolution tag for episode ' + ep.number);
        }
    }
}

// The File name cell as series.html renders it: the name in a span (width
// limit, ellipsis) and as the cell's tooltip; empty with no file.
function syncFileCell(cell, filename) {
    let name = cell.querySelector('.ep-file-name');
    if (filename) {
        if (!name) {
            name = document.createElement('span');
            name.className = 'ep-file-name';
            name.textContent = filename;
            cell.appendChild(name);
        } else if (name.textContent !== filename) {
            name.textContent = filename;
        }
        if (cell.getAttribute('title') !== filename) cell.setAttribute('title', filename);
    } else {
        if (name) name.remove();
        if (cell.hasAttribute('title')) cell.removeAttribute('title');
    }
}

// If the dialog is open on this episode, update its facts so the import
// shows (path, size) without reopening. A pack's whole size, once the
// history has put it there, stays.
function maybeUpdateOpenModalSize(epNum, ep) {
    const modal = document.getElementById('ep-detail-modal');
    if (!modal || modal.style.display !== 'flex') return;
    if (_currentEpNum !== epNum) return;
    if (!_currentFacts.size.includes('whole pack')) {
        _currentFacts.size = ep.size_display ? escHtml(ep.size_display) : '';
    }
    _currentFacts.library = (ep.on_disk && ep.filename) ? episodeLibraryPath(ep.filename) : '';
    renderEpisodeFacts();
}

function patchEpisodeRows(episodes, force) {
    const byNum = {};
    for (const ep of episodes) byNum[ep.number] = ep;
    const rows = document.querySelectorAll('.episode-table tbody tr');
    for (const row of rows) {
        const numCell = row.querySelector('.ep-col-num');
        if (!numCell) continue;
        const n = parseInt(numCell.textContent.trim());
        const ep = byNum[n];
        if (!ep) continue;

        // Runs for every row; only the visual changes below are gated,
        // so in-flight progress bars aren't blown away on the poll path.
        syncEpisodeDataset(row, ep);
        maybeUpdateOpenModalSize(n, ep);

        const qualityCell = row.querySelector('.ep-col-quality');
        if (!qualityCell) continue;

        const showingProgress = qualityCell.querySelector('.dl-progress-wrap') !== null;
        // Poll path: only rows showing a bar. Force path: every row.
        if (!force && !showingProgress) continue;

        const statusCell = row.querySelector('.ep-col-status');
        // The low-confidence tag series.html draws after the quality.
        const review = ep.needs_review && !ep.manual_override ? REVIEW_TAG_HTML : '';

        // The setters below skip anything already as asked.
        if (ep.on_disk) {
            setRowState(row, 'ep-row-have');
            setStatusCell(statusCell, 'have');
            const quality = ep.quality || 'UNKNOWN';
            setQualityHtml(qualityCell, `<span class="tag tag-quality">${escCellText(quality)}</span>` + review);
            delete qualityCell.dataset.originalHtml;
        } else if (ep.quality_state === 'grabbed') {
            // Just grabbed or still queued: a 0% bar until the poller has
            // real progress.
            setRowState(row, 'ep-row-queued');
            if (!showingProgress) {
                if (!qualityCell.dataset.originalHtml) {
                    qualityCell.dataset.originalHtml = qualityCell.innerHTML;
                }
                setQualityHtml(qualityCell, DL_PROGRESS_HTML_ZERO + review);
            }
        } else if (ep.quality_state === 'completed') {
            // Post-processing off: the sweep flipped the tag to
            // 'completed' but the file won't reach media_root. Mirrors
            // series.html's `ep.downloaded` branch; without it the row
            // falls to Missing mid-poll.
            setRowState(row, 'ep-row-have');
            setStatusCell(statusCell, 'downloaded');
            setQualityHtml(qualityCell, `<span class="tag tag-quality">${escCellText(ep.quality || 'UNKNOWN')}</span>` + review);
            delete qualityCell.dataset.originalHtml;
        } else if (ep.quality_state === 'failed') {
            // Failed stays red even when unaired: a grab existed, so
            // there's something to act on.
            setRowState(row, 'ep-row-missing');
            setStatusCell(statusCell, 'missing');
            setQualityHtml(qualityCell, `<span class="tag tag-quality-failed">${escCellText(ep.quality || '')} ✗</span>` + review);
            delete qualityCell.dataset.originalHtml;
        } else {
            // Missing: the tag was cleared server-side (cancel, the stale
            // grab reconcile in episode_download_progress, a Downloads
            // page delete). Always clear the bar, or a 0% bar lingers
            // under Missing. Unaired episodes get the neutral state.
            setRowState(row, ep.unaired ? 'ep-row-unaired' : 'ep-row-missing');
            setStatusCell(statusCell, ep.unaired ? 'unaired' : 'missing');
            setQualityLabel(qualityCell, !!ep.unaired, review);
            delete qualityCell.dataset.originalHtml;
        }
    }
}

// Mirrors the server's `services::media::format_size` (X.X GiB, N MiB,
// N KiB, at least 1) so a live update looks like a fresh render; empty
// for zero so the span vanishes.
function formatSeasonSize(bytes) {
    if (!bytes || bytes <= 0) return '';
    const gb = bytes / (1024 * 1024 * 1024);
    if (gb >= 1) return gb.toFixed(1) + ' GiB';
    const mb = bytes / (1024 * 1024);
    if (mb >= 1) return Math.round(mb) + ' MiB';
    return Math.max(1, Math.round(bytes / 1024)) + ' KiB';
}

// Recompute the season badge ("N / total") and the total-size span from
// the server's episode list.
function updateSeasonSummary(episodes) {
    // `downloaded` as series.html counts it: on disk, or finished with
    // post-processing off (not `on_disk` alone).
    const onDisk = episodes.filter(ep => ep.downloaded).length;
    const total = episodes.length;
    const badge = document.querySelector('.season-header-left .season-badge');
    if (badge) {
        const text = total > 0 ? `${onDisk} / ${total}` : `${onDisk} files`;
        if (badge.textContent !== text) badge.textContent = text;
        const tone = total > 0 && onDisk >= total ? 'season-badge-complete'
            : onDisk > 0 ? 'season-badge-partial' : 'season-badge-missing';
        for (const cls of ['season-badge-complete', 'season-badge-partial', 'season-badge-missing']) {
            badge.classList.toggle(cls, cls === tone);
        }
    }

    const sizeSpan = document.querySelector('.season-header-left .season-size');
    if (sizeSpan) {
        let totalBytes = 0;
        for (const ep of episodes) {
            if (typeof ep.size_bytes === 'number' && ep.size_bytes > 0) {
                totalBytes += ep.size_bytes;
            }
        }
        const size = formatSeasonSize(totalBytes);
        if (sizeSpan.textContent !== size) sizeSpan.textContent = size;
    }
}

// Start the poller after a grab. Nothing to do while a poll is out or one
// is due (`dlPoll.timer`), unless failures put it off: whoever calls this
// has just heard from the server.
function ensureDlPollRunning() {
    if (!SD.dbId) return;
    if (dlPoll.flight === seriesPage()) return;
    if (dlPoll.timer && !dlPoll.failures) return;
    pollDownloadProgress();
}

// 5 s while anything downloads, a row needs patching, or the modal shows
// an episode the client still holds; stops when nothing is left. Imported
// torrents that are only seeding don't keep it running.
function scheduleNextPoll(delay) {
    if (dlPoll.timer) clearTimeout(dlPoll.timer);
    dlPoll.timer = setTimeout(function () {
        dlPoll.timer = null;
        pollDownloadProgress();
    }, delay);
}

function stopDlPoll() {
    if (dlPoll.timer) {
        clearTimeout(dlPoll.timer);
        dlPoll.timer = null;
    }
}

function pollDownloadProgress() {
    if (!SD.dbId) return;
    const page = seriesPage();
    dlPoll.flight = page;
    fetch(`/api/series/${SD.id}/download-progress`)
        .then(r => r.ok ? r.json() : [])
        .then(items => {
            // An answer for a series that was left is dropped.
            if (seriesPage() !== page) return;
            dlPoll.failures = 0;
            items = items || [];
            const epMap = {};
            for (const item of items) {
                // A pending grab (an upgrade) outranks the imported
                // torrent still seeding for the same episode.
                const cur = epMap[item.episode];
                if (!cur || (cur.imported && !item.imported)) epMap[item.episode] = item;
            }
            dlPoll.lastItems = epMap;
            // By hash, for the modal's grab history, so an imported
            // torrent shows as seeding while an upgrade downloads.
            const byHash = {};
            for (const item of items) if (item.hash) byHash[item.hash.toLowerCase()] = item;
            dlPoll.lastByHash = byHash;

            const rows = document.querySelectorAll('.episode-table tbody tr');
            let needsRefresh = false;

            for (const row of rows) {
                const numCell = row.querySelector('.ep-col-num');
                if (!numCell) continue;
                const ep = parseInt(numCell.textContent.trim());
                const qualityCell = row.querySelector('.ep-col-quality');
                if (!qualityCell) continue;

                const item = epMap[ep];
                const showingProgress = qualityCell.querySelector('.dl-progress-wrap') !== null;

                if (item && item.imported) {
                    // Imported, torrent still in the client. A bar still
                    // showing means the import landed since the last tick.
                    if (showingProgress) needsRefresh = true;
                } else if (item) {
                    if (!qualityCell.dataset.originalHtml) {
                        qualityCell.dataset.originalHtml = qualityCell.innerHTML;
                    }
                    const kind = item.state_kind || '';
                    // SABnzbd reports a job it had no room to unpack at
                    // 100%: downloaded, and not on its way in.
                    const warned = kind === 'warning';
                    const isComplete = !warned && (kind.startsWith('seeding') || kind === 'paused-complete'
                        || kind === 'checking-seed' || item.progress >= 1.0);
                    if (isComplete) {
                        if (window.POST_PROCESSING_ENABLED) {
                            // Finished, not yet imported: a full bar
                            // reading "Importing…".
                            setQualityHtml(qualityCell, '<div class="dl-progress-wrap"><div class="dl-progress-bar"><div class="dl-progress-fill" style="width:100%"></div></div><span class="dl-progress-text">Importing…</span></div>');
                        } else {
                            // Post-processing off: no import to wait for.
                            // The sweep (advance_state_without_import)
                            // flips the tag to 'completed'; refresh rather
                            // than show an "Importing…" that never ends.
                            needsRefresh = true;
                        }
                    } else {
                        const pct = (item.progress * 100).toFixed(1);
                        // A paused download says so on its bar.
                        const paused = kind === 'paused';
                        const text = warned ? 'Warning' : paused ? 'Paused at ' + pct + '%' : pct + '%';
                        setQualityHtml(qualityCell, `<div class="dl-progress-wrap${paused || warned ? ' dl-progress-paused' : ''}"><div class="dl-progress-bar"><div class="dl-progress-fill" style="width:${pct}%"></div></div><span class="dl-progress-text">${text}</span></div>`);
                    }
                } else if (showingProgress) {
                    // The download left the answer: fetch fresh state.
                    needsRefresh = true;
                }
            }

            // The open modal's grab history and Cancel button follow.
            const modalWatching = typeof syncGrabHistoryState === 'function' && syncGrabHistoryState(_currentEpNum);
            syncCancelPendingButton(_currentEpNum);

            if (needsRefresh) {
                refreshEpisodeRows();
            }

            // Keep polling while anything is in flight, a row needs
            // patching, or the modal is watching; else stop.
            const stillShowingProgress = document.querySelector('.episode-table tbody .ep-col-quality .dl-progress-wrap') !== null;
            const anyPending = items.some(i => !i.imported);
            if (anyPending || needsRefresh || stillShowingProgress || modalWatching) {
                scheduleNextPoll(5000);
            } else {
                stopDlPoll();
            }
        })
        .catch(() => {
            // No answer (network drop, restart): back off, up to a
            // minute.
            if (seriesPage() !== page) return;
            dlPoll.failures = (dlPoll.failures || 0) + 1;
            scheduleNextPoll(Math.min(5000 * Math.pow(2, dlPoll.failures - 1), 60000));
        })
        .finally(() => {
            if (dlPoll.flight === page) dlPoll.flight = null;
        });
}

// A finished search may have grabbed for this series: restart the bars
// and redraw the rows. The search's own request does this, but a page
// reloaded mid-search only has its toast, restored by id. Bound once.
if (!window.__ryokanSeriesProgressEnded) {
    window.__ryokanSeriesProgressEnded = true;
    document.addEventListener('ryokan:progress-ended', function (ev) {
        if (!ev.detail || ev.detail.category !== 'auto_search' || !SD.dbId) return;
        ensureDlPollRunning();
        refreshEpisodeRows({ force: true });
    });
}

// Each visit: forget the last series' poll results, cancel the previous
// visit's timer (`dlPoll` lives on `window`, so the handle survives
// re-execution), and poll once.
dlPoll.lastItems = {};
dlPoll.lastByHash = {};
if (SD.dbId) {
    stopDlPoll();
    dlPoll.failures = 0;
    pollDownloadProgress();
}
