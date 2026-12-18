// Per-episode action buttons (monitor toggle, auto-search) + the
// shared button-state helpers they all use. Split out from series.js
// 2026-05-08 to address the "find one of 51 functions" complaint
// (PR #164 frontend review): each per-feature file is small enough
// to grep through. Cross-file references resolve at invocation time
// against globals (function declarations hoist), so the split is
// behavior-preserving.

// The "N monitored" line at the top of the toolbar's Episode monitoring
// menu. Only the count span changes; the "pinned" note beside it is
// the server's.
function setMonitoredCount(text) {
    const count = document.getElementById('monitor-count') || document.getElementById('monitor-summary');
    if (count) count.textContent = text;
}

// The bookmark the Monitor all button draws: filled while every
// episode is monitored, an outline while not. An episode row's bookmark
// is a mask that pages/series.css picks by its class, so it has no SVG.
var MONITOR_BOOKMARK_PATH = 'M19 21l-7-5-7 5V5a2 2 0 012-2h10a2 2 0 012 2z';

function monitorBookmarkSvg(filled) {
    return filled
        ? `<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" stroke="none" aria-hidden="true"><path d="${MONITOR_BOOKMARK_PATH}"/></svg>`
        : `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><path d="${MONITOR_BOOKMARK_PATH}"/></svg>`;
}

// One episode's monitor bookmark: icon, state and tooltip. Same markup
// as templates/partials/series/episode_monitor_button.html. What its
// next click sends follows from the class (the listener below), so
// nothing else needs keeping in step. A value already there is not
// written again: a whole-series change touches only the rows it moves.
function setEpisodePill(btn, monitored) {
    const cls = 'ep-mon-btn ' + (monitored ? 'ep-mon-yes' : 'ep-mon-no');
    const pressed = monitored ? 'true' : 'false';
    const title = monitored ? 'Monitored' : 'Not monitored';
    if (btn.className !== cls) btn.className = cls;
    if (btn.getAttribute('aria-pressed') !== pressed) btn.setAttribute('aria-pressed', pressed);
    if (btn.title !== title) btn.title = title;
}

// A click on a bookmark posts the opposite of what it shows and swaps
// in the handler's answer (the same partial, in its new state). One
// listener for the page instead of hx-* attributes on every row's
// button: htmx set up each of One Piece's 1,180 bookmarks on its own.
// Through `htmx.ajax`, so the answer's `HX-Trigger` (the count and the
// Monitor-all button) and htmx's error toasts work as they did. Bound
// once per document: hx-boost runs this script again on every visit to
// a series page.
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

// The row's other buttons (the title, auto search, interactive search
// and the tag override) carry no onclick either: on One Piece the four
// handlers were 214 KB of the page. This listener reads the episode
// number off the row, as the bookmark's does, and the override's
// prefill off its `data-class` (source|resolution|remux|bdmv|web kind;
// absent with no tag, which prefills as an empty classification). A
// key that presses a button sends it a click too. Bound once per
// document, for the same reason.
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

// Which mode the Episode monitoring menu shows as chosen. The menu
// (`#monitor-mode`) keeps the value in `data-value`, and its rows carry
// `data-monitor-mode`.
function setMonitorModeValue(value) {
    const menu = document.getElementById('monitor-mode');
    if (!menu || !value) return;
    menu.dataset.value = value;
    menu.querySelectorAll('[data-monitor-mode]').forEach(function (row) {
        row.classList.toggle('active', row.dataset.monitorMode === value);
    });
    nameMonitorMode(menu);
}

// The mode in force, in the menu button's tooltip: the mode itself is
// only shown inside the menu, so this is how to see it without opening
// one on every series.
function nameMonitorMode(menu) {
    const trigger = menu.querySelector('[data-menu-trigger]');
    const active = menu.querySelector('[data-monitor-mode].active');
    if (trigger && active) trigger.title = 'Episode monitoring: ' + active.textContent.trim();
}
(function () {
    const menu = document.getElementById('monitor-mode');
    if (menu) nameMonitorMode(menu);
})();

// True when the menu's "Sync from" row can be picked: an account is
// linked. With none the row is there but disabled.
// While the Sync row is the chosen one, the row of the mode the series
// has at this moment says "in force": following a list does not say
// which episodes are monitored now, and a series the list does not
// hold keeps the mode it had. The server draws the same mark
// (templates/series.html).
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

function monitorModeCanSync() {
    return !!document.querySelector('#monitor-mode [data-monitor-mode="sync"]:not([disabled])');
}

// Apply the server's view of a whole series after a mode change: every
// bookmark from the monitored list, the count, the Monitor-all button,
// the "pinned" note (only meaningful when the series can follow a
// linked list, i.e. the "Sync from" row can be picked), and the menu
// itself.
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
        // shows Sync, not the mode the list last derived. With no
        // account linked there is no list, and the mode is shown.
        const chosen = detail.monitor_mode_manual_override || !canSync ? detail.monitor_mode : 'sync';
        setMonitorModeValue(chosen);
        showModeInForce(detail.monitor_mode, chosen);
    }
}

// The bookmark button in the season header: filled when every episode
// is monitored, outlined otherwise, and its click flips the whole set.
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
    // Issue #166 — `/api/library/monitoring` switched from a Json<>
    // extractor to Form<> when the dropdown + add-modal callers
    // migrated to declarative HTMX. This call site keeps imperative
    // DOM updates (the bookmark toggle changes many .ep-mon-btn
    // elements at once, which doesn't fit HTMX's per-element swap),
    // so we send URL-encoded form data and read JSON back from the
    // handler's non-HTMX path. No `HX-Request` header → server picks
    // the JSON branch unchanged.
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
        // The menu's "in force" hint belongs to the sync choice. This
        // is a mode chosen by hand, so it goes: it used to stay on its
        // old row beside the newly active one.
        showModeInForce(newMode, newMode);
        const pinned = document.getElementById('monitor-pinned');
        if (pinned) pinned.hidden = !monitorModeCanSync();
    })
    .catch(err => {
        setMonitoredCount(err.message || 'Failed to update monitoring');
        if (btn) btn.disabled = false;
    });
}

// Both monitoring writes answer with `HX-Trigger: ryokan-monitoring-
// changed`. A per-episode pill swaps only itself and sends the new
// count and all-monitored flag; the mode dropdown swaps nothing and
// sends the whole monitored list as well, so every pill, the count,
// the bookmark button, and the pinned note follow without a reload.
// One-shot guard, like the other module-scope listeners: hx-boost
// re-runs this script on every visit to a series page.
if (!window.__ryokanMonitoringListener) {
    window.__ryokanMonitoringListener = true;
    document.body.addEventListener('ryokan-monitoring-changed', function (ev) {
        applyMonitoringState(ev.detail || {});
    });
}

// HTMX migration (issue #129) — toggleEpisodeMonitor() removed; the
// per-episode monitor button posts through the click listener above.
// The handler at `/api/library/episode-monitoring` returns the swapped
// button HTML for HX-Request, JSON otherwise (preserving the API
// contract).

// Restore a footer button (Delete File / Cancel Pending) to its
// ready-to-click shape on every modal open. The fetch success path
// intentionally leaves the button with `disabled = true` + loading
// text so a double-click can't fire a second request in flight; but
// the modal closes immediately and the button lives on in the DOM
// (it's a singleton footer element, not re-rendered per episode),
// so without this reset the next modal opens with a stuck
// "Deleting…" / "Cancelling…" label and disabled state.
//
// The initial HTML snapshot is captured on first use via
// `dataset.defaultHtml` — avoids having to re-declare the SVG +
// label inline in the JS.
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

// How long to leave the success/error icon up before reverting to
// the default search icon. Picked to roughly match the toast
// auto-dismiss feel — long enough for the user to register the
// outcome, short enough that the button doesn't look "stuck" on a
// long-lived series page where they grabbed something an hour ago.
// Errors get a longer window so the user can read the tooltip.
var EPISODE_BTN_REVERT_SUCCESS_MS = 2500;
var EPISODE_BTN_REVERT_ERROR_MS = 4000;

function setEpisodeButtonState(btn, state, title) {
    if (!btn) return;
    // series.html names the button by its title alone (no aria-label in
    // the row). The states below rewrite the title, so the first one
    // keeps that name as the label, as the row used to carry it.
    if (!btn.hasAttribute('aria-label') && btn.title) btn.setAttribute('aria-label', btn.title);
    // Cancel any pending auto-revert from a prior terminal state —
    // the new state takes over the button, and a leftover revert
    // would otherwise stomp it mid-display (e.g. user grabbed,
    // success → revert-pending; user grabs again 1s later → loading
    // briefly, then the original revert fires and resets back to
    // default while the new request is still in flight).
    if (btn._ryokanRevertTimer) {
        clearTimeout(btn._ryokanRevertTimer);
        btn._ryokanRevertTimer = null;
    }
    btn.disabled = state === 'loading';
    btn.classList.remove('is-loading', 'is-success', 'is-error');
    // The search, tick and cross icons are masks pages/series.css picks
    // by these classes, on a button as empty as series.html renders it.
    // Only the spinner is an element.
    btn.textContent = '';
    if (state === 'loading') {
        btn.classList.add('is-loading');
        btn.innerHTML = '<span class="ep-search-spinner"></span>';
        btn.title = title || 'Searching...';
    } else if (state === 'success') {
        btn.classList.add('is-success');
        btn.title = title || 'Queued';
        // Auto-revert: without this, the success checkmark sat on
        // the button forever (until F5). The persistence looked
        // intentional in a brief test session but felt stuck on a
        // page kept open across multiple grab cycles — user report
        // 2026-05-02. Stash the timer id on the element so the
        // top-of-function clear can cancel it on the next state
        // change.
        btn._ryokanRevertTimer = setTimeout(() => {
            btn._ryokanRevertTimer = null;
            setEpisodeButtonState(btn, 'default');
        }, EPISODE_BTN_REVERT_SUCCESS_MS);
    } else if (state === 'error') {
        btn.classList.add('is-error');
        btn.title = title || 'Search failed';
        setBusyButton(btn, false);
        // Same auto-revert as success but with a longer window so
        // the user has time to read the tooltip explaining what
        // went wrong before the icon flips back to "search".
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
    const leaving = watchPageLeaving();
    fetch(`/api/series/${SD.id}/auto-search/${episodeNumber}?progress_id=${encodeURIComponent(pid)}${seriesIdKindParam()}`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'}
    })
    .then(async resp => {
        const data = await readAnswer(resp, 'Episode search failed');
        const first = Array.isArray(data.grabbed) ? data.grabbed[0] : null;
        if (first) {
            setEpisodeButtonState(btn, 'success', `Queued: ${first.release_title}`);
            // The rows are this series' only while its page is showing.
            if (seriesPage() !== page) return;
            updateEpisodeRow(episodeNumber, 'grabbed', first.release_group);
            ensureDlPollRunning();
            refreshEpisodeRows({ force: true });
        } else {
            setEpisodeButtonState(btn, 'error', 'No matching release found');
        }
    })
    .catch(err => {
        if (leaving.left) return;
        setEpisodeButtonState(btn, 'error', err.message || 'Episode search failed');
        toast.finalize({
            kind: 'error',
            title: `Episode ${episodeNumber} search failed`,
            body: err && err.message ? err.message : 'Unknown error',
        });
    })
    .finally(leaving.done);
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
    const leaving = watchPageLeaving();
    fetch(`/api/series/${SD.id}/auto-search?progress_id=${encodeURIComponent(pid)}${seriesIdKindParam()}`, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'}
    })
    .then(async resp => {
        const data = await readAnswer(resp, 'Auto search failed');
        const grabbed = Array.isArray(data.grabbed) ? data.grabbed.length : 0;
        setBusyButton(btn, false);
        if (grabbed > 0 && seriesPage() === page) {
            // A series that was not in the library is added when its
            // search takes a release: load its page as the library's.
            // The search's toast is restored on the new page.
            if (!SD.dbId) {
                window.location.reload();
                return;
            }
            ensureDlPollRunning();
            refreshEpisodeRows({ force: true });
        }
    })
    .catch(err => {
        if (leaving.left) return;
        setBusyButton(btn, false);
        toast.finalize({
            kind: 'error',
            title: 'Auto search failed',
            body: err && err.message ? err.message : 'Unknown error',
        });
    })
    .finally(leaving.done);
}
