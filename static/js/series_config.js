// Series-level configuration: the manual classification override, the
// Edit series dialog, and the Table options dialog. The monitoring menu
// is declarative in series.html (see `applyMonitoringState` in
// series_episode_actions.js).

var overrideTargetEpisode = null;

// Dropdown key to the {source, is_remux, is_bdmv, web_kind} payload the
// manual-override handler expects, kept in one place so the options and
// the POST body can't drift. Copied in needs_review.js.
var OVERRIDE_SOURCE_MAP = {
    bluray_bdmv: { source: 'BluRay', is_remux: false, is_bdmv: true,  web_kind: '' },
    bluray_remux:{ source: 'BluRay', is_remux: true,  is_bdmv: false, web_kind: '' },
    bluray:      { source: 'BluRay', is_remux: false, is_bdmv: false, web_kind: '' },
    // WebDl and bare WEB are one option: the picker offers only WEB vs
    // WEBRip, though the backend still tracks `web_kind` for CFs.
    web:         { source: 'Web',    is_remux: false, is_bdmv: false, web_kind: '' },
    webrip:      { source: 'Web',    is_remux: false, is_bdmv: false, web_kind: 'WEBRip' },
    dvd:         { source: 'DVD',    is_remux: false, is_bdmv: false, web_kind: '' },
    hdtv:        { source: 'HDTV',   is_remux: false, is_bdmv: false, web_kind: '' },
    tv:          { source: 'TV',     is_remux: false, is_bdmv: false, web_kind: '' },
    // No `unknown`: the handler rejects Source::Unknown with 400, so
    // fallbacks go to `bluray`.
};

// The dropdown key for an episode's current classification, 'bluray'
// when the tag is missing or unrecognized.
function overrideKeyFromClassification(source, isRemux, isBdmv, webKind) {
    const src = (source || '').toLowerCase();
    if (src === 'bluray' || src === 'blu-ray') {
        if (isBdmv) return 'bluray_bdmv';
        if (isRemux) return 'bluray_remux';
        return 'bluray';
    }
    if (src === 'web') {
        // WEBRip has its own key; WEB, WebDl and unknown sub-kinds share
        // 'web'.
        const wk = (webKind || '').toLowerCase();
        if (wk === 'webrip') return 'webrip';
        return 'web';
    }
    if (src === 'dvd') return 'dvd';
    if (src === 'hdtv') return 'hdtv';
    if (src === 'tv') return 'tv';
    // Not 'unknown': the dropdown has no such option, so setting it
    // would fail silently and show the first option (BD-RAW).
    return 'bluray';
}

function openManualOverride(epNumber, currentSource, currentResolution, isRemux, isBdmv, webKind) {
    overrideTargetEpisode = epNumber;
    const modal = document.getElementById('override-modal');
    const title = document.getElementById('override-title');
    const srcSelect = document.getElementById('override-source');
    const resSelect = document.getElementById('override-resolution');
    const status = document.getElementById('override-status');
    if (title) title.textContent = `Override classification: Episode ${epNumber}`;
    if (srcSelect) {
        const key = overrideKeyFromClassification(currentSource, isRemux, isBdmv, webKind);
        srcSelect.value = OVERRIDE_SOURCE_MAP[key] ? key : 'bluray';
    }
    // 'Unknown' isn't an option either: setting it would show the first
    // option (2160p), so use 1080p.
    if (resSelect) {
        const resCandidate = currentResolution || '1080p';
        resSelect.value = resCandidate.toLowerCase() === 'unknown' ? '1080p' : resCandidate;
    }
    if (status) status.textContent = '';
    window.ryokanModal.open(modal);
}

// The modal's footer buttons are declarative `hx-post`s; these build
// their `hx-vals='js:'` payloads at click time. The composite key is
// unpacked here so the map needs no Rust twin. `overrideTargetEpisode`
// is set by each open before any click can fire.
function manualOverrideApplyVals() {
    const key = document.getElementById('override-source').value;
    // A stray key falls back to `bluray`; `unknown` would be a 400.
    const mapped = OVERRIDE_SOURCE_MAP[key] || OVERRIDE_SOURCE_MAP.bluray;
    return {
        series_id: parseInt(SD.dbId),
        episode_number: overrideTargetEpisode,
        source: mapped.source,
        resolution: document.getElementById('override-resolution').value,
        is_remux: mapped.is_remux,
        is_bdmv: mapped.is_bdmv,
        web_kind: mapped.web_kind,
    };
}

function manualOverrideClearVals() {
    return {
        series_id: parseInt(SD.dbId),
        episode_number: overrideTargetEpisode,
        source: '',
        resolution: '',
        is_remux: false,
        is_bdmv: false,
        web_kind: '',
    };
}

function manualOverrideReclassifyVals() {
    return {
        series_id: parseInt(SD.dbId),
        episode_number: overrideTargetEpisode,
    };
}

// ── Edit series dialog (#series-edit-modal): the upgrade boxes and search
// settings, one form that `hx-post`s to `/api/library/search-overrides`
// on Save. The answer (`partials/series/save_status_pill.html`) lands in
// `#series-search-overrides-status`.
function openSeriesEdit() {
    // Clear the last visit's refusal.
    const status = document.getElementById('series-search-overrides-status');
    if (status) status.replaceChildren();
    // Back to what is saved: values abandoned with Cancel must not look
    // stored.
    const form = document.getElementById('series-edit-form');
    if (form) form.reset();
    window.ryokanModal.open('series-edit-modal');
}

// After a save: success closes the dialog with a toast and makes the
// current values the form's defaults (what `reset()` goes back to). A
// refusal stays beside Save with the dialog open.
function seriesOverridesSaved(form) {
    const status = document.getElementById('series-search-overrides-status');
    if (!status || !status.querySelector('.save-status-pill-ok')) return;
    Array.prototype.forEach.call(form.elements, function (el) {
        if (el.type === 'checkbox' || el.type === 'radio') {
            el.defaultChecked = el.checked;
        } else if (el.tagName === 'SELECT') {
            Array.prototype.forEach.call(el.options, function (o) { o.defaultSelected = o.selected; });
        } else if ('defaultValue' in el) {
            el.defaultValue = el.value;
        }
    });
    status.replaceChildren();
    window.ryokanModal.close('series-edit-modal');
    window.ryokanToast({ kind: 'success', category: 'library', title: 'Series settings saved' });
}

// A toolbar monitoring choice failed to save. The menu has closed and
// nothing changed, so say so.
function monitorModeFailed() {
    window.ryokanToast({ kind: 'error', category: 'library', title: 'Monitoring not changed', body: 'The mode could not be saved.', log: true });
}

// ── Table options dialog (#table-options-modal): which episode columns
// show, in which order. The state, its defaults, and applying it to the
// table belong to `window.ryokanEpisodeColumns` (templates/base.html);
// this is only the dialog. Every change saves at once.

// Put the dialog's rows in the saved order and tick the shown ones.
function syncTableOptions() {
    const list = document.getElementById('table-options-list');
    if (!list || !window.ryokanEpisodeColumns) return;
    const state = window.ryokanEpisodeColumns.read();
    state.order.forEach(function (key) {
        const item = list.querySelector('[data-col-option="' + key + '"]');
        if (item) list.appendChild(item);
    });
    list.querySelectorAll('input[data-col]').forEach(function (box) {
        box.checked = !!state.show[box.dataset.col];
        box.closest('.col-item').classList.toggle('is-off', !box.checked);
    });
}

// Save the order the dialog's rows are in now.
function commitColumnOrder(list) {
    if (!window.ryokanEpisodeColumns) return;
    const state = window.ryokanEpisodeColumns.read();
    state.order = Array.from(list.children).map(function (item) { return item.dataset.colOption; });
    window.ryokanEpisodeColumns.save(state);
}

function announceColumnMove(list, item) {
    const live = document.getElementById('table-options-live');
    if (!live) return;
    const items = Array.from(list.children);
    live.textContent = item.dataset.colName + ' moved to position ' + (items.indexOf(item) + 1) + ' of ' + items.length + '.';
}

// Drag a row by its grip. The row steps into each slot as the pointer
// crosses that slot's middle. Pointer capture makes mouse, pen and
// finger work alike, and a release outside the dialog still ends it.
//
// The dragged row itself is never moved, only the others around it:
// re-inserting an element releases its pointer capture, the release
// event goes elsewhere, and the drag never ends.
function startColumnDrag(ev) {
    const grip = ev.target.closest('.col-grip');
    if (!grip || ev.button !== 0) return;
    const item = grip.closest('.col-item');
    const list = item.parentElement;
    const before = Array.from(list.children).indexOf(item);
    ev.preventDefault();
    grip.focus();
    try { grip.setPointerCapture(ev.pointerId); } catch (_) {}
    item.classList.add('is-dragging');
    list.classList.add('is-sorting');

    function onMove(e) {
        const others = Array.from(list.children).filter(function (el) { return el !== item; });
        // The slot: one past every other row whose middle is above.
        let slot = 0;
        others.forEach(function (other) {
            const box = other.getBoundingClientRect();
            if (e.clientY > box.top + box.height / 2) slot += 1;
        });
        if (slot === Array.from(list.children).indexOf(item)) return;
        others.forEach(function (other, i) {
            if (i < slot) list.insertBefore(other, item);
            else list.appendChild(other);
        });
    }
    function onEnd() {
        grip.removeEventListener('pointermove', onMove);
        grip.removeEventListener('pointerup', onEnd);
        grip.removeEventListener('pointercancel', onEnd);
        item.classList.remove('is-dragging');
        list.classList.remove('is-sorting');
        if (Array.from(list.children).indexOf(item) !== before) {
            commitColumnOrder(list);
            announceColumnMove(list, item);
        }
    }
    grip.addEventListener('pointermove', onMove);
    grip.addEventListener('pointerup', onEnd);
    grip.addEventListener('pointercancel', onEnd);
}

// Up and Down on a focused grip. The neighbor moves, not the row, so the
// grip keeps focus.
function moveColumnWithKeys(ev) {
    const grip = ev.target.closest('.col-grip');
    if (!grip || (ev.key !== 'ArrowUp' && ev.key !== 'ArrowDown')) return;
    const item = grip.closest('.col-item');
    const list = item.parentElement;
    const up = ev.key === 'ArrowUp';
    const other = up ? item.previousElementSibling : item.nextElementSibling;
    ev.preventDefault();
    if (!other) return;
    list.insertBefore(other, up ? item.nextSibling : item);
    commitColumnOrder(list);
    announceColumnMove(list, item);
}

function openTableOptions() {
    const modal = document.getElementById('table-options-modal');
    if (!modal) return;
    const list = document.getElementById('table-options-list');
    // Bound per element: a boosted navigation brings a new list.
    if (list && !list.dataset.bound) {
        list.dataset.bound = '1';
        list.addEventListener('pointerdown', startColumnDrag);
        list.addEventListener('keydown', moveColumnWithKeys);
    }
    syncTableOptions();
    window.ryokanModal.open(modal);
}

function setEpisodeColumn(box) {
    if (!window.ryokanEpisodeColumns) return;
    const state = window.ryokanEpisodeColumns.read();
    state.show[box.dataset.col] = box.checked;
    window.ryokanEpisodeColumns.save(state);
    box.closest('.col-item').classList.toggle('is-off', !box.checked);
}

function resetEpisodeColumns() {
    if (!window.ryokanEpisodeColumns) return;
    window.ryokanEpisodeColumns.reset();
    syncTableOptions();
}
