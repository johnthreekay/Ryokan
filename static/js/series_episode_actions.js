// Per-episode action buttons (monitor toggle, auto search) and the shared
// button-state helpers.

// The "N monitored" line in the Episode monitoring menu. The "pinned"
// note beside it is the server's.
function setMonitoredCount(text) {
    const count = document.getElementById('monitor-count') || document.getElementById('monitor-summary');
    if (count) count.textContent = text;
}

// The Monitor all button's bookmark, filled while every episode is
// monitored. Row bookmarks are CSS masks (pages/series.css), not SVG.
var MONITOR_BOOKMARK_PATH = 'M19 21l-7-5-7 5V5a2 2 0 012-2h10a2 2 0 012 2z';

function monitorBookmarkSvg(filled) {
    return filled
        ? `<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" stroke="none" aria-hidden="true"><path d="${MONITOR_BOOKMARK_PATH}"/></svg>`
        : `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><path d="${MONITOR_BOOKMARK_PATH}"/></svg>`;
}

// One episode's bookmark, as in
// templates/partials/series/episode_monitor_button.html. Its next click
// follows from the class. Unchanged values aren't rewritten, so a
// whole-series change touches only the rows it moves.
function setEpisodePill(btn, monitored) {
    const cls = 'ep-mon-btn ' + (monitored ? 'ep-mon-yes' : 'ep-mon-no');
    const pressed = monitored ? 'true' : 'false';
    const title = monitored ? 'Monitored' : 'Not monitored';
    if (btn.className !== cls) btn.className = cls;
    if (btn.getAttribute('aria-pressed') !== pressed) btn.setAttribute('aria-pressed', pressed);
    if (btn.title !== title) btn.title = title;
}

// A bookmark click posts the opposite of what it shows and swaps in the
// answer. One page listener instead of hx-* on every row: htmx set up
// each of One Piece's 1,180 bookmarks on its own. Through `htmx.ajax` so
// the answer's `HX-Trigger` and htmx's error toasts still apply. Bound
// once per document (this script re-runs on every boosted visit).
if (!window.__ryokanMonitorClick) {
    window.__ryokanMonitorClick = true;
    document.addEventListener('click', function (ev) {
        const btn = ev.target instanceof Element ? ev.target.closest('.ep-mon-btn') : null;
        if (!btn || btn.disabled || !window.htmx) return;
        const numCell = btn.closest('tr') && btn.closest('tr').querySelector('.ep-col-num');
        const epNum = numCell ? parseInt(numCell.textContent, 10) : NaN;
        const seriesId = typeof SD !== 'undefined' ? parseInt(SD.dbId, 10) : NaN;
        if (isNaN(epNum) || isNaN(seriesId)) return;
        htmx.ajax('POST', '/api/library/episode-monitoring', {
            source: btn,
            target: btn,
            swap: 'outerHTML',
            values: {
                series_id: seriesId,
                episode_number: epNum,
                monitored: !btn.classList.contains('ep-mon-yes'),
            },
        });
    });
}

// The row's other buttons (title, auto search, interactive search, tag
// override) carry no onclick either: on One Piece those handlers were
// 214 KB of the page. The episode number comes from the row, the
// override's prefill from `data-class` (source|resolution|remux|bdmv|web
// kind; absent with no tag). Keyboard presses arrive as clicks. Bound
// once per document.
if (!window.__ryokanEpisodeRowClick) {
    window.__ryokanEpisodeRowClick = true;
    document.addEventListener('click', function (ev) {
        const btn = ev.target instanceof Element
            ? ev.target.closest('.episode-table .ep-title-btn, .episode-table .btn-episode-search, .episode-table .btn-episode-isearch, .episode-table .btn-episode-override')
            : null;
        if (!btn || btn.disabled) return;
        const numCell = btn.closest('tr') && btn.closest('tr').querySelector('.ep-col-num');
        const epNum = numCell ? parseInt(numCell.textContent, 10) : NaN;
        if (isNaN(epNum)) return;
        if (btn.classList.contains('ep-title-btn')) {
            showEpisodeDetail(epNum, btn);
        } else if (btn.classList.contains('btn-episode-search')) {
            autoSearchEpisode(epNum, btn);
        } else if (btn.classList.contains('btn-episode-isearch')) {
            openInteractiveSearch(epNum, btn);
        } else {
            const c = (btn.dataset.class || '').split('|');
            openManualOverride(epNum, c[0] || '', c[1] || '', c[2] === 'true', c[3] === 'true', c[4] || '');
        }
    });
}

// The menu (`#monitor-mode`) keeps the chosen mode in `data-value`; its
// rows carry `data-monitor-mode`.
function setMonitorModeValue(value) {
    const menu = document.getElementById('monitor-mode');
    if (!menu || !value) return;
    menu.dataset.value = value;
    menu.querySelectorAll('[data-monitor-mode]').forEach(function (row) {
        row.classList.toggle('active', row.dataset.monitorMode === value);
    });
    nameMonitorMode(menu);
}

// The mode in force, in the menu button's tooltip, so it shows without
// opening the menu.
function nameMonitorMode(menu) {
    const trigger = menu.querySelector('[data-menu-trigger]');
    const active = menu.querySelector('[data-monitor-mode].active');
    if (trigger && active) trigger.title = 'Episode monitoring: ' + active.textContent.trim();
}
(function () {
    const menu = document.getElementById('monitor-mode');
    if (menu) nameMonitorMode(menu);
})();

// While Sync is chosen, the row of the series' current mode says "in
// force": following a list doesn't say which episodes are monitored now,
// and a series the list doesn't hold keeps its mode. series.html draws
// the same mark.
function showModeInForce(mode, chosen) {
    const menu = document.getElementById('monitor-mode');
    if (!menu) return;
    menu.querySelectorAll('[data-in-force]').forEach(function (el) { el.remove(); });
    if (chosen !== 'sync' || !mode) return;
    const row = menu.querySelector('[data-monitor-mode="' + mode + '"]');
    if (!row) return;
    const hint = document.createElement('span');
    hint.className = 'dropdown-item-hint';
    hint.setAttribute('data-in-force', '');
    hint.textContent = 'in force';
    row.appendChild(hint);
}

// The "Sync from" row is enabled only when an account is linked.
function monitorModeCanSync() {
    return !!document.querySelector('#monitor-mode [data-monitor-mode="sync"]:not([disabled])');
}

// Apply the server's view of a whole series after a mode change: every
// bookmark, the count, Monitor all, the "pinned" note (meaningful only
// when a linked list can be followed), and the menu.
function applyMonitoringState(detail) {
    if (Array.isArray(detail.monitored_episodes)) {
        const monitored = new Set(detail.monitored_episodes.map(Number));
        for (const row of document.querySelectorAll('.episode-table tbody tr')) {
            const numCell = row.querySelector('.ep-col-num');
            const btn = row.querySelector('.ep-mon-btn');
            if (!numCell || !btn) continue;
            setEpisodePill(btn, monitored.has(parseInt(numCell.textContent.trim(), 10)));
        }
    }
    if (typeof detail.monitored_count === 'number') setMonitoredCount(`${detail.monitored_count} monitored`);
    if (typeof detail.all_monitored === 'boolean' && typeof SD !== 'undefined') setMonitorAllButton(SD.dbId, detail.all_monitored);
    if (typeof detail.monitor_mode_manual_override === 'boolean') {
        const pinned = document.getElementById('monitor-pinned');
        const canSync = monitorModeCanSync();
        if (pinned) pinned.hidden = !(detail.monitor_mode_manual_override && canSync);
        // A cleared override means "follow the linked list": the menu
        // shows Sync. With no account linked, the mode itself.
        const chosen = detail.monitor_mode_manual_override || !canSync ? detail.monitor_mode : 'sync';
        setMonitorModeValue(chosen);
        showModeInForce(detail.monitor_mode, chosen);
    }
}

// The season header's bookmark: its click flips the whole set.
function setMonitorAllButton(dbId, allMonitored) {
    const btn = document.getElementById('btn-monitor-all');
    if (!btn) return;
    btn.disabled = false;
    btn.classList.toggle('is-active', allMonitored);
    btn.onclick = function() { toggleMonitorAll(dbId, allMonitored); };
    btn.title = allMonitored ? 'Unmonitor all' : 'Monitor all';
    btn.innerHTML = monitorBookmarkSvg(allMonitored);
}

function toggleMonitorAll(dbId, currentlyAllMonitored) {
    if (!dbId) return;
    const btn = document.getElementById('btn-monitor-all');
    const newMode = currentlyAllMonitored ? 'none' : 'all';
    if (btn) btn.disabled = true;
    setMonitoredCount('Updating…');
    // Imperative, since one change flips many bookmarks. Form-encoded
    // without `HX-Request`, so the handler answers JSON.
    fetch('/api/library/monitoring', {
        method: 'POST',
        headers: {'Content-Type': 'application/x-www-form-urlencoded'},
        body: new URLSearchParams({ series_id: dbId, monitor_mode: newMode }),
    })
    .then(async r => {
        const data = await readAnswer(r, 'Failed');
        const newState = newMode === 'all';
        document.querySelectorAll('.ep-mon-btn').forEach(monBtn => setEpisodePill(monBtn, newState));
        setMonitorAllButton(dbId, newState);
        setMonitoredCount(`${data.monitored_count || 0} monitored`);
        setMonitorModeValue(newMode);
        // A hand-picked mode: the sync choice's "in force" hint goes.
        showModeInForce(newMode, newMode);
        const pinned = document.getElementById('monitor-pinned');
        if (pinned) pinned.hidden = !monitorModeCanSync();
    })
    .catch(err => {
        setMonitoredCount(err.message || 'Failed to update monitoring');
        if (btn) btn.disabled = false;
    });
}

// Both monitoring writes answer with `HX-Trigger:
// ryokan-monitoring-changed`. A single bookmark sends the count and the
// all-monitored flag; the mode menu also sends the whole monitored list,
// so everything follows without a reload. Bound once.
if (!window.__ryokanMonitoringListener) {
    window.__ryokanMonitoringListener = true;
    document.body.addEventListener('ryokan-monitoring-changed', function (ev) {
        applyMonitoringState(ev.detail || {});
    });
}

// Restore a footer button (Delete File / Cancel) on each modal open. The
// success path leaves it disabled with its busy label to block a second
// request, and the singleton footer button outlives the modal. The
// default markup is snapshotted on first use.
function resetFooterButton(btn) {
    if (!btn) return;
    if (!btn.dataset.defaultHtml) {
        btn.dataset.defaultHtml = btn.innerHTML;
    }
    btn.innerHTML = btn.dataset.defaultHtml;
    btn.disabled = false;
}

function setBusyButton(btn, busy, busyLabel) {
    if (!btn) return;
    btn.disabled = busy;
    btn.classList.toggle('is-loading', busy);
    const label = btn.querySelector('.btn-label');
    if (label) {
        if (!btn.dataset.originalLabel) btn.dataset.originalLabel = label.textContent;
        label.textContent = busy ? busyLabel : btn.dataset.originalLabel;
    }
}

// How long the success or error icon stays before reverting. Errors stay
// longer so the tooltip can be read.
var EPISODE_BTN_REVERT_SUCCESS_MS = 2500;
var EPISODE_BTN_REVERT_ERROR_MS = 4000;

function setEpisodeButtonState(btn, state, title) {
    if (!btn) return;
    // series.html names the button by its title alone; the states below
    // rewrite it, so keep the first title as the aria-label.
    if (!btn.hasAttribute('aria-label') && btn.title) btn.setAttribute('aria-label', btn.title);
    // A pending revert from a previous state would reset this one
    // mid-flight.
    if (btn._ryokanRevertTimer) {
        clearTimeout(btn._ryokanRevertTimer);
        btn._ryokanRevertTimer = null;
    }
    btn.disabled = state === 'loading';
    btn.classList.remove('is-loading', 'is-success', 'is-error');
    // The search, tick and cross icons are CSS masks picked by these
    // classes (pages/series.css); only the spinner is an element.
    btn.textContent = '';
    if (state === 'loading') {
        btn.classList.add('is-loading');
        btn.innerHTML = '<span class="ep-search-spinner"></span>';
        btn.title = title || 'Searching...';
    } else if (state === 'success') {
        btn.classList.add('is-success');
        btn.title = title || 'Queued';
        btn._ryokanRevertTimer = setTimeout(() => {
            btn._ryokanRevertTimer = null;
            setEpisodeButtonState(btn, 'default');
        }, EPISODE_BTN_REVERT_SUCCESS_MS);
    } else if (state === 'error') {
        btn.classList.add('is-error');
        btn.title = title || 'Search failed';
        setBusyButton(btn, false);
        btn._ryokanRevertTimer = setTimeout(() => {
            btn._ryokanRevertTimer = null;
            setEpisodeButtonState(btn, 'default');
        }, EPISODE_BTN_REVERT_ERROR_MS);
    } else {
        btn.title = title || btn.title;
        setBusyButton(btn, false);
    }
}

function autoSearchEpisode(episodeNumber, btn) {
    const seriesTitle = SD.titleEnglish || SD.titleRomaji || SD.titleNative || '';
    setEpisodeButtonState(btn, 'loading', `Searching episode ${episodeNumber}...`);
    const pid = window.ryokanNewProgressId();
    const toast = window.ryokanProgressToast({
        progressId: pid,
        kind: 'info',
        category: 'auto_search',
        title: `Searching episode ${episodeNumber}`,
        body: seriesTitle,
    });

    const page = seriesPage();
    fetch(`/api/series/${SD.id}/auto-search/${episodeNumber}?progress_id=${encodeURIComponent(pid)}${seriesIdKindParam()}`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'}
    })
    .then(async resp => {
        const data = await readAnswer(resp, 'Episode search failed');
        const first = Array.isArray(data.grabbed) ? data.grabbed[0] : null;
        if (first) {
            setEpisodeButtonState(btn, 'success', `Queued: ${first.release_title}`);
            // The rows are this series' only while its page shows.
            if (seriesPage() !== page) return;
            updateEpisodeRow(episodeNumber, 'grabbed', first.release_group);
            ensureDlPollRunning();
            refreshEpisodeRows({ force: true });
        } else {
            setEpisodeButtonState(btn, 'error', 'No matching release found');
        }
    })
    .catch(err => {
        setEpisodeButtonState(btn, 'error', err.message || 'Episode search failed');
        toast.finalize({
            kind: 'error',
            title: `Episode ${episodeNumber} search failed`,
            body: err && err.message ? err.message : 'Unknown error',
        });
    });
}

function autoSearchSeries(btn) {
    const seriesTitle = SD.titleEnglish || SD.titleRomaji || SD.titleNative || '';
    setBusyButton(btn, true, 'Searching…');
    const pid = window.ryokanNewProgressId();
    const toast = window.ryokanProgressToast({
        progressId: pid,
        kind: 'info',
        category: 'auto_search',
        title: 'Searching monitored episodes',
        body: seriesTitle,
    });

    const page = seriesPage();
    fetch(`/api/series/${SD.id}/auto-search?progress_id=${encodeURIComponent(pid)}${seriesIdKindParam()}`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'}
    })
    .then(async resp => {
        const data = await readAnswer(resp, 'Auto search failed');
        const grabbed = Array.isArray(data.grabbed) ? data.grabbed.length : 0;
        setBusyButton(btn, false);
        if (grabbed > 0 && seriesPage() === page) {
            // A series not in the library is added when its search takes
            // a release: reload as the library's page (the toast is
            // restored there).
            if (!SD.dbId) {
                window.location.reload();
                return;
            }
            ensureDlPollRunning();
            refreshEpisodeRows({ force: true });
        }
    })
    .catch(err => {
        setBusyButton(btn, false);
        toast.finalize({
            kind: 'error',
            title: 'Auto search failed',
            body: err && err.message ? err.message : 'Unknown error',
        });
    });
}
