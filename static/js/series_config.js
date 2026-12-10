// Series-level configuration controls: manual classification override,
// allow-upgrades, allow-pt-upgrades, per-series search overrides. Each
// is a thin helper that builds the `hx-vals` payload for a declarative
// `hx-post` on the corresponding `/api/library/...` endpoint.
//
// Issue #166 — `setMonitoring` was here too; the monitoring mode is now
// the toolbar's Episode monitoring menu in `templates/series.html`, each
// row a declarative `hx-post`. The handler answers with the
// `ryokan-monitoring-changed` event, which `applyMonitoringState`
// (series_episode_actions.js) applies without a reload.

var overrideTargetEpisode = null;

// Composite dropdown key ↔ backend quartet. Each entry maps the <select>'s
// value to the {source, is_remux, is_bdmv, web_kind} payload that the
// /api/library/manual-override handler expects. Centralising the mapping
// here means the HTML options and the POST body can't drift apart.
var OVERRIDE_SOURCE_MAP = {
    bluray_bdmv: { source: 'BluRay', is_remux: false, is_bdmv: true,  web_kind: '' },
    bluray_remux:{ source: 'BluRay', is_remux: true,  is_bdmv: false, web_kind: '' },
    bluray:      { source: 'BluRay', is_remux: false, is_bdmv: false, web_kind: '' },
    // Issue #48: WebDl and bare WEB collapse into a single user-
    // selectable option. The backend still tracks `web_kind` for CF
    // matching, but the manual override picker only offers WEB vs
    // WEBRip — if the user wants to pin a classification, they
    // shouldn't have to reason about the WebDl distinction.
    web:         { source: 'Web',    is_remux: false, is_bdmv: false, web_kind: '' },
    webrip:      { source: 'Web',    is_remux: false, is_bdmv: false, web_kind: 'WEBRip' },
    dvd:         { source: 'DVD',    is_remux: false, is_bdmv: false, web_kind: '' },
    hdtv:        { source: 'HDTV',   is_remux: false, is_bdmv: false, web_kind: '' },
    tv:          { source: 'TV',     is_remux: false, is_bdmv: false, web_kind: '' },
    // Note: no `unknown` entry. The <select> no longer offers Unknown
    // (the handler rejects Source::Unknown with 400), so a map entry
    // for it would be dead state — and worse, a footgun for any
    // `map[key] || map.unknown` fallback that outlives the dropdown
    // change. Fallbacks elsewhere now route to `map.bluray`.
};

// Reverse lookup: given the current classification quartet on the episode,
// pick the dropdown key that best represents it. Falls back to 'bluray' so
// a freshly-opened modal has a sensible default even when the tag is
// missing or unrecognized.
function overrideKeyFromClassification(source, isRemux, isBdmv, webKind) {
    const src = (source || '').toLowerCase();
    if (src === 'bluray' || src === 'blu-ray') {
        if (isBdmv) return 'bluray_bdmv';
        if (isRemux) return 'bluray_remux';
        return 'bluray';
    }
    if (src === 'web') {
        // WebRip gets its own key; everything else (bare WEB, WebDl,
        // Unknown sub-kind) maps to the unified 'web' key.
        const wk = (webKind || '').toLowerCase();
        if (wk === 'webrip') return 'webrip';
        return 'web';
    }
    if (src === 'dvd') return 'dvd';
    if (src === 'hdtv') return 'hdtv';
    if (src === 'tv') return 'tv';
    // Unknown-verdict rows fall back to 'bluray' as the pre-fill
    // default, matching reviewKeyFromClassification in
    // needs_review.html. Don't return 'unknown' — the dropdown no
    // longer offers that option (the handler rejects Source::Unknown
    // with 400), so `srcSelect.value = 'unknown'` would silently fail
    // and the <select> would render its first option (BD-RAW) as the
    // effective pre-fill for every Unknown-verdict episode.
    return 'bluray';
}

function openManualOverride(epNumber, currentSource, currentResolution, isRemux, isBdmv, webKind) {
    overrideTargetEpisode = epNumber;
    const modal = document.getElementById('override-modal');
    const title = document.getElementById('override-title');
    const srcSelect = document.getElementById('override-source');
    const resSelect = document.getElementById('override-resolution');
    const status = document.getElementById('override-status');
    // ASCII separator: house style bans em dashes in user-facing text.
    if (title) title.textContent = `Override classification: Episode ${epNumber}`;
    if (srcSelect) {
        const key = overrideKeyFromClassification(currentSource, isRemux, isBdmv, webKind);
        srcSelect.value = OVERRIDE_SOURCE_MAP[key] ? key : 'bluray';
    }
    // Guard against currentResolution='Unknown': the dropdown no longer
    // offers that option, so a direct `.value = 'Unknown'` would fail
    // silently and the <select> would render its first option (2160p).
    // Fall through to 1080p, matching the default we use elsewhere.
    if (resSelect) {
        const resCandidate = currentResolution || '1080p';
        resSelect.value = resCandidate.toLowerCase() === 'unknown' ? '1080p' : resCandidate;
    }
    if (status) status.textContent = '';
    window.ryokanModal.open(modal);
}

// Issue #166 — applyManualOverride / clearManualOverride / reclassifyEpisode
// moved to declarative `hx-post` on the modal-footer buttons in
// `templates/series.html`. The three helpers below build the form-
// values payload at click time via `hx-vals='js:'`. The composite
// dropdown key (`bluray_remux`, etc.) is unpacked here via
// OVERRIDE_SOURCE_MAP rather than server-side so the existing source-
// map (which doubles as the dropdown ↔ wire-shape mapping) doesn't
// need a parallel Rust port.
//
// `overrideTargetEpisode` is set when the modal opens via
// `openManualOverride` above. The helpers read it from module scope —
// the modal closes before the request lands, so a stale value can't
// race a fresh open: each open assigns the new value before the new
// click could fire.
function manualOverrideApplyVals() {
    const key = document.getElementById('override-source').value;
    // Defensive fallback: the dropdown can only produce keys that
    // exist in OVERRIDE_SOURCE_MAP, but a future refactor could pass
    // a stale/garbage key through. Use `bluray` (matches the dropdown
    // default that actually exists) instead of `unknown` — the latter
    // would build `{source: 'Unknown'}` which the handler 400s on.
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

// Issue #166 — `setAllowUpgrades`, `setAllowPtUpgrades`, and
// `saveSeriesSearchOverrides` moved to declarative HTMX attributes
// on the inputs/form in `templates/series.html`. The checkbox toggles
// post against `/api/library/allow-upgrades` and
// `/api/library/allow-pt-upgrades` with `hx-swap="none"`; an
// `hx-on::response:error` handler reverts the checkbox and fires a
// toast on 4xx/5xx. The search-overrides form posts to
// `/api/library/search-overrides` and swaps the rendered
// `partials/series/save_status_pill.html` into
// `#series-search-overrides-status`.

// ── Edit series dialog (#series-edit-modal in templates/series.html):
// the folder, the two upgrade switches and the search overrides. Opened
// by the toolbar's Edit button. The switches and the form post on their
// own (`hx-post` in the template), and closing is the dialog
// controller's (base.js), so this only clears the status and opens it.
function openSeriesEdit() {
    // A "Saved" pill from the last visit says nothing about this one.
    const status = document.getElementById('series-search-overrides-status');
    if (status) status.replaceChildren();
    // Back to what is saved: text typed and then abandoned with Close
    // must not sit in the fields looking like the stored values.
    const form = document.getElementById('series-edit-form');
    if (form) form.reset();
    window.ryokanModal.open('series-edit-modal');
}

// A save of the overrides form went through: what the fields hold now
// is what `reset()` goes back to (it restores each control's default,
// which is otherwise the value the page was rendered with).
//
// Called once the answer is in the status line. A refused save is also
// a 200 (the error pill is swapped into the same place), so the pill
// is what says which it was.
function seriesOverridesSaved(form) {
    if (!document.querySelector('#series-search-overrides-status .save-status-pill-ok')) return;
    Array.prototype.forEach.call(form.elements, function (el) {
        if (el.type === 'checkbox' || el.type === 'radio') {
            el.defaultChecked = el.checked;
        } else if (el.tagName === 'SELECT') {
            Array.prototype.forEach.call(el.options, function (o) { o.defaultSelected = o.selected; });
        } else if ('defaultValue' in el) {
            el.defaultValue = el.value;
        }
    });
}

// The Edit dialog's two switches post as they are flipped. The state
// the server last confirmed is kept as the box's `defaultChecked`, so a
// failed post puts the box back to it: by returning to that state, not
// by toggling, since an error answer and an unreachable server reach
// here through different events and must not undo each other.
function seriesSwitchSaved(box, event) {
    const response = event && event.detail && event.detail.ctx && event.detail.ctx.response;
    if (response && response.status < 400) box.defaultChecked = box.checked;
}
function seriesSwitchFailed(box, title) {
    box.checked = box.defaultChecked;
    window.ryokanToast({ kind: 'error', category: 'library', title: title, body: 'The setting could not be saved.', log: true });
}

// A monitoring mode chosen from the toolbar's menu could not be saved.
// The menu has closed and nothing on the page changed, so without this
// there was no sign the choice did not take.
function monitorModeFailed() {
    window.ryokanToast({ kind: 'error', category: 'library', title: 'Monitoring not changed', body: 'The mode could not be saved.', log: true });
}

// ── Table options dialog (#table-options-modal): which columns the
// episodes table shows and in which order. The choice itself, its
// defaults, the `<html data-ep-hide>` attribute the stylesheet reads
// and the moving of the table's cells all belong to
// `window.ryokanEpisodeColumns` (templates/base.html); this is only the
// dialog. Every change is saved as it is made, so the table behind the
// dialog follows along.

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

// Dragging a row by its grip. The row does not float under the
// pointer: it steps into each slot as the pointer crosses that slot's
// middle, so the list always shows the order a release would leave.
// Pointer events with capture, so it works the same for a mouse, a
// pen and a finger, and a release outside the dialog still ends it.
//
// The dragged row itself is never moved in the document: the other
// rows are moved around it. Re-inserting an element releases its
// pointer capture, and the release event then goes to whatever is
// under the pointer, so a drag that moved its own row never ended.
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
        // The slot the pointer is in: one past every other row whose
        // middle is above it.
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

// The same move from the keyboard: Up and Down while a grip has focus.
// The neighbor steps over the row, for the same reason as above: the
// grip keeps its focus because it is not the element that moved.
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
    // A boosted navigation brings a new list element, so the listeners
    // are bound per element and not once per page load.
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
