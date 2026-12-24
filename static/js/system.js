// ── Logs tab ────────────────────────────────────────────────────────────

// This file re-runs on every boosted visit to the page. So document
// listeners are bound once, behind a `window` flag. Module-scope
// declarations are `var` or functions, since redeclaring a `let` /
// `const` is a SyntaxError that rejects the whole file. And state that
// must outlive a re-run (timers, the Live switch) lives on `window`: a
// module-scope timer handle would be reset while its interval kept
// running, so each return added another poller.

// Live (`#poll-toggle`) is in the toolbar, outside `#logs-panel`, so filter
// changes and page jumps leave it alone. Its state survives leaving the tab.
window.__ryokanLogsLive = window.__ryokanLogsLive !== false;

function showLogsLive() {
    const toggle = document.getElementById('poll-toggle');
    if (toggle) toggle.setAttribute('aria-pressed', window.__ryokanLogsLive ? 'true' : 'false');
}

function setLogsLive(on) {
    window.__ryokanLogsLive = !!on;
    showLogsLive();
    if (on) startPolling(); else stopPolling();
}

// Drop empty fields so the URL doesn't fill with `&category=&search=`.
function dropEmptyLogParams(ev) {
    const body = ev && ev.detail && ev.detail.ctx && ev.detail.ctx.request && ev.detail.ctx.request.body;
    if (!body || typeof body.delete !== 'function') return;
    for (const [key, value] of Array.from(body.entries())) {
        if (value === '') body.delete(key);
    }
}

// Re-render the panel for the current filters (page 1) via the form's hx-get.
function refreshLogsPanel() {
    const form = document.getElementById('logs-filter-form');
    if (form) form.requestSubmit();
}

// One entry as text for a bug report: time, level, category and message,
// then the detail. The detail's full text is in its `title` (the cell
// shows one line).
function copyLogEntry(btn) {
    const row = btn.closest('tr');
    if (!row) return;
    const cell = function (sel) {
        const el = row.querySelector(sel);
        return el ? el.textContent.trim() : '';
    };
    const detailEl = row.querySelector('.log-detail');
    const detail = detailEl ? (detailEl.getAttribute('title') || detailEl.textContent).trim() : '';
    let text = [cell('.log-col-time'), cell('.log-col-level').toUpperCase(), cell('.log-col-cat'), cell('.log-message')]
        .filter(Boolean).join(' ');
    if (detail) text += '\n' + detail;
    window.ryokanCopy(text, btn);
}

// Filter 300 ms after the last keystroke.
function filterLogsSoon() {
    clearTimeout(window.__ryokanLogsFilterTimer);
    window.__ryokanLogsFilterTimer = setTimeout(refreshLogsPanel, 300);
}

async function clearLogs() {
    const result = await window.ryokanConfirm({
        title: 'Clear logs',
        body: 'Clear all log entries?',
        yesLabel: 'Clear',
    });
    if (!result.ok) return;
    try {
        const r = await fetch('/api/logs/clear', {method: 'POST', headers: {'Content-Type': 'application/json'}});
        await r.json();
        refreshLogsPanel();
    } catch (err) {
        console.error('Failed to clear logs:', err);
        window.ryokanToast({kind: 'error', title: 'Clear logs failed', body: err && err.message ? err.message : 'Unknown error'});
    }
}

// Every 3 s, fetch rows newer than the top one and prepend them. The
// server renders them with the tab's own row partial.
function pollLogs() {
    if (!window.__ryokanLogsLive || !document.getElementById('poll-toggle')) return;
    // Only page 1 takes live rows; on an older page they'd read as a
    // jump back to page 1.
    const panel = document.getElementById('logs-panel');
    if (!panel || panel.dataset.page !== '1') return;
    // Cursor: the top row currently shown, with the same filters.
    const firstRow = document.querySelector('#log-tbody tr[data-id]');
    const latestId = firstRow ? parseInt(firstRow.dataset.id, 10) || 0 : 0;

    const level = document.getElementById('filter-level').value;
    const category = document.getElementById('filter-category').value;
    const search = (document.getElementById('filter-search') || {}).value || '';
    const params = new URLSearchParams({after: latestId});
    if (level) params.set('level', level);
    if (category) params.set('category', category);
    if (search) params.set('search', search);
    // A time range in the address (no fields for it on the page) goes
    // along, so entries outside it are not added.
    const here = new URLSearchParams(location.search);
    for (const end of ['from', 'to']) {
        if (here.get(end)) params.set(end, here.get(end));
    }

    // One request at a time, or two from the same top row insert the same
    // rows twice. Abort after 15 s so a request that never answers (a
    // backup's VACUUM holding the database, a stalled proxy) can't leave
    // the flag set and stop Live for good.
    if (window.__ryokanLogsPolling) return;
    window.__ryokanLogsPolling = true;
    const abort = typeof AbortController === 'function' ? new AbortController() : null;
    const giveUp = abort ? setTimeout(() => abort.abort(), 15000) : null;
    fetch('/system/logs/rows?' + params.toString(), abort ? { signal: abort.signal } : undefined)
        .then(r => (r.ok ? r.text() : ''))
        .then(html => {
            // The panel was swapped (filter, page jump, Clear) while the
            // request was out: these rows belong to the old one.
            if (document.getElementById('logs-panel') !== panel) return;
            // `<tr>` only parses in a table context; a template allows it.
            const fresh = document.createElement('template');
            fresh.innerHTML = html;
            const rows = Array.from(fresh.content.querySelectorAll('tr[data-id]'));
            const tbody = document.getElementById('log-tbody');
            if (!rows.length || !tbody) return;
            // Remove the "No log entries match." line.
            const empty = panel.querySelector('#logs-container > .empty-state');
            if (empty) empty.remove();
            // The new-row highlight fades by CSS; drop the class after.
            rows.forEach(tr => {
                tr.classList.add('log-row-new');
                setTimeout(() => tr.classList.remove('log-row-new'), 2000);
            });
            // Newest first, like the table.
            tbody.prepend(...rows);
        })
        .catch(() => {}) // Silently fail polling.
        .then(() => {
            if (giveUp) clearTimeout(giveUp);
            window.__ryokanLogsPolling = false;
        });
}

// A hidden browser tab does not poll. Live stays on and polls at once when
// the tab is shown again (`onLogsVisibility`).
function startPolling() {
    stopPolling();
    if (!document.hidden) window.__ryokanLogsPollTimer = setInterval(pollLogs, 3000);
}

function onLogsVisibility() {
    if (document.hidden) {
        stopPolling();
    } else if (window.__ryokanLogsLive) {
        pollLogs();
        startPolling();
    }
}

// On `window` so a re-run of this script can remove an earlier run's listener.
function unbindLogsVisibility() {
    if (window.__ryokanLogsVisibility) {
        document.removeEventListener('visibilitychange', window.__ryokanLogsVisibility);
        window.__ryokanLogsVisibility = null;
    }
}

function stopPolling() {
    if (window.__ryokanLogsPollTimer) {
        clearInterval(window.__ryokanLogsPollTimer);
        window.__ryokanLogsPollTimer = null;
    }
}

// Logs poller tied to the page lifecycle, so leaving the tab stops it and
// returning doesn't stack intervals.
window.ryokanRegisterPageInit('system-logs-poll', {
    check: function () {
        return !!document.getElementById('poll-toggle');
    },
    mount: function () {
        // The button has its own `onclick` (setLogsLive); just show the
        // kept state.
        showLogsLive();
        if (window.__ryokanLogsLive) startPolling(); else stopPolling();
        unbindLogsVisibility();
        window.__ryokanLogsVisibility = onLogsVisibility;
        document.addEventListener('visibilitychange', onLogsVisibility);
    },
    unmount: function () {
        unbindLogsVisibility();
        stopPolling();
    },
});

// ── RSS tab ─────────────────────────────────────────────────────────────

function filterRssRows() {
    const search = (document.getElementById('rss-filter-search')?.value || '').toLowerCase().trim();
    const decision = document.getElementById('rss-filter-decision')?.value || 'all';
    const rows = document.querySelectorAll('#rss-decision-table tbody tr');
    rows.forEach(row => {
        const text = (row.dataset.rssText || '').toLowerCase();
        const rowDecision = row.dataset.rssDecision || '';
        const matchesDecision = decision === 'all' || rowDecision === decision;
        const matchesSearch = !search || text.includes(search);
        row.style.display = (matchesDecision && matchesSearch) ? '' : 'none';
    });
}

// Report a button-started run and reload to show its results. A run can
// take minutes and outlive a boosted navigation, so only reload if the
// button's page is still showing (the queued toast survives the reload).
// Elsewhere, just toast: a reload would drop whatever was typed there.
function reportAndReload(btn, toast) {
    if (!btn.isConnected) {
        window.ryokanToast(toast);
        return;
    }
    window.ryokanQueueToast(toast);
    window.location.reload();
}

function runRssSync(btn) {
    btn.disabled = true;
    window.ryokanToast({kind: 'info', title: 'RSS sync running', body: 'Checking the feed for new episodes.'});
    // Leaving the page ends this request silently (base.js); the sync
    // runs on detached on the server.
    fetch('/api/rss/sync', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
    })
        .then(async r => {
            const data = await r.json();
            if (!r.ok) throw new Error(data.message || 'RSS sync failed');
            setTimeout(() => reportAndReload(btn, {
                kind: 'success',
                title: 'RSS sync complete',
                body: data.message || 'Feed checked.',
            }), 600);
        })
        .catch(err => {
            window.ryokanToast({
                kind: 'error',
                title: 'RSS sync failed',
                body: err && err.message ? err.message : 'Unknown error',
            });
        })
        .finally(() => {
            btn.disabled = false;
        });
}

// ── Scheduled tasks tab ─────────────────────────────────────────────────

function forceRunTask(btn, taskKey) {
    const endpoints = {
        rss_sync: '/api/rss/sync',
        metadata_refresh: '/api/tasks/metadata-refresh',
        airing_refresh: '/api/tasks/airing-refresh',
        // Debug's Rebuild writes a `metadata_rebuild` task row, so the
        // task appears in this list once it has run.
        metadata_rebuild: '/api/system/rebuild-anilist-cache',
        cleanup: '/api/tasks/cleanup',
        post_processing: '/api/tasks/post-processing',
        library_classify: '/api/tasks/library-classify',
        upgrade_search: '/api/tasks/upgrade-search',
        anibridge_refresh: '/api/system/reload-anibridge',
        external_sync: '/api/tasks/external-sync',
        backup: '/api/tasks/backup',
    };
    const url = endpoints[taskKey];
    if (!url) {
        window.ryokanAlert({
            title: 'Unknown task',
            body: 'No run endpoint for task: ' + taskKey,
        });
        return;
    }
    btn.disabled = true;
    btn.textContent = 'Running...';
    // Leaving the page ends this request silently (base.js); the task
    // runs on detached.
    fetch(url, { method: 'POST' })
        .then(r => r.json().then(data => ({ ok: r.ok, data })).catch(() => ({ ok: r.ok, data: null })))
        .then(({ ok, data }) => {
            // A 200 with `ok: false` (task skipped as already running,
            // or partly failed) reads as a warning, not a success.
            const good = ok && !(data && data.ok === false);
            if (data && data.message) {
                reportAndReload(btn, {
                    kind: good ? 'success' : (ok ? 'warn' : 'error'),
                    title: good ? 'Task complete' : (ok ? 'Task not completed' : 'Task failed'),
                    body: data.message,
                });
            } else if (!ok) {
                reportAndReload(btn, {
                    kind: 'error',
                    title: 'Task failed',
                    body: 'The task did not report a reason.',
                });
            } else {
                reportAndReload(btn, {
                    kind: 'success',
                    title: 'Task complete',
                    body: taskKey + ' finished.',
                });
            }
        })
        .catch(err => {
            window.ryokanToast({
                kind: 'error',
                title: 'Task error',
                body: err && err.message ? err.message : String(err),
            });
        })
        .finally(() => {
            btn.disabled = false;
            btn.textContent = 'Run now';
        });
}

// ── Debug tab ───────────────────────────────────────────────────────────

// Debug-tab action: an info toast on start, a result toast on the end,
// the button disabled and reading "Running..." meanwhile. The server runs
// the work detached, so navigating away doesn't stop it; base.js keeps
// the aborted request from reading as a failure.
function runDebugAction(btn, opts) {
    const word = btn.textContent;
    btn.disabled = true;
    btn.textContent = 'Running...';
    window.ryokanToast({
        kind: 'info',
        title: opts.startTitle,
        body: opts.startBody || '',
    });
    fetch(opts.url, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
    })
    .then(async r => {
        const data = await r.json();
        if (!r.ok) throw new Error(data.message || opts.failureTitle);
        // A 200 with `ok: false`: partly failed, or skipped because the
        // sweep is already running.
        const partial = data.ok === false;
        window.ryokanToast({
            kind: partial ? 'warn' : 'success',
            title: partial ? (opts.warnTitle || opts.failureTitle) : opts.successTitle,
            body: data.message || opts.successBody || '',
        });
    })
    .catch(err => {
        window.ryokanToast({
            kind: 'error',
            title: opts.failureTitle,
            body: err && err.message ? err.message : 'Unknown error',
        });
    })
    .finally(() => {
        btn.disabled = false;
        btn.textContent = word;
    });
}

function reconcileFallbacks(btn) {
    runDebugAction(btn, {
        url: '/api/library/reconcile-fallbacks',
        startTitle: 'Reconciling fallback entries',
        successTitle: 'Reconciliation complete',
        successBody: 'Fallback reconciliation complete.',
        failureTitle: 'Reconciliation failed',
    });
}

async function rebuildAniListCache(btn) {
    const confirmed = await window.ryokanConfirm({
        title: 'Rebuild metadata cache',
        body: 'Rebuild cached metadata, relations, episode data, and artwork for tracked series using the best currently available provider data? This can use MAL/Tenrai fallback when AniList is unavailable.',
        yesLabel: 'Rebuild',
    });
    if (!confirmed.ok) return;
    runDebugAction(btn, {
        url: '/api/system/rebuild-anilist-cache',
        startTitle: 'Rebuilding metadata cache',
        startBody: 'This can take a while for large libraries.',
        successTitle: 'Metadata cache rebuilt',
        successBody: 'Metadata cache rebuild complete.',
        warnTitle: 'Metadata cache rebuild',
        failureTitle: 'Rebuild failed',
    });
}

async function classifyLibrary(btn) {
    const confirmed = await window.ryokanConfirm({
        title: 'Classify library',
        body: 'Run the source/resolution classifier on every tracked series folder? Files that already have a structured classification row are skipped. This can take a while for large libraries because it runs ffprobe on each unclassified file.',
        yesLabel: 'Classify',
    });
    if (!confirmed.ok) return;
    runDebugAction(btn, {
        url: '/api/tasks/library-classify',
        startTitle: 'Classifying imported files',
        startBody: 'Running ffprobe on unclassified files.',
        successTitle: 'Library classify complete',
        successBody: 'Library classify complete.',
        failureTitle: 'Library classify failed',
    });
}

async function clearRssHistory(btn) {
    const confirmed = await window.ryokanConfirm({
        title: 'Clear RSS history',
        body: 'Clear all RSS grab history? Previously grabbed episodes will be re-evaluated on the next RSS sync.',
        yesLabel: 'Clear',
        danger: true,
    });
    if (!confirmed.ok) return;
    runDebugAction(btn, {
        url: '/api/rss/clear-history',
        startTitle: 'Clearing grab history',
        successTitle: 'Grab history cleared',
        successBody: 'Grab history cleared.',
        failureTitle: 'Clear failed',
    });
}

// ── Notifications tab ───────────────────────────────────────────────
function openNotificationEditModal(id, name) {
    window.ryokanModal.load(
        'notif-modal',
        '/system/notifications/' + encodeURIComponent(id) + '/edit-form',
        'Editing ' + (name || 'notification provider')
    );
}
function openNotificationAddModal() {
    window.ryokanModal.load(
        'notif-modal',
        '/system/notifications/add-form',
        'Add notification provider'
    );
}
// Kind switch, clear-secret and Send test, bound on each form loaded
// into `#notif-modal-body`.
function bindNotifModalForm(form) {
    if (!form || form.dataset.ryokanNotifFormBound === '1') return;
    form.dataset.ryokanNotifFormBound = '1';

    var kindSelect = form.querySelector('[data-notif-kind-select]');
    if (kindSelect) {
        // The rows of events the picked kind does nothing with are hidden.
        var offerEvents = function () {
            var only = kindSelect.selectedOptions[0].dataset.events;
            form.querySelectorAll('input[type="checkbox"][name^="event_"]').forEach(function (cb) {
                var offered = !only || only.split(' ').indexOf(cb.name.slice('event_'.length)) !== -1;
                cb.closest('.setting-row').style.display = offered ? '' : 'none';
            });
            return !!only;
        };
        // The browser checks a hidden field too, and then refuses the save
        // without a word: it has nowhere to say why. A disabled one it skips.
        var showFields = function () {
            form.querySelectorAll('[data-notif-field-group]').forEach(function (g) {
                var picked = g.dataset.notifFieldGroup === kindSelect.value;
                g.style.display = picked ? '' : 'none';
                g.querySelectorAll('input, textarea, select').forEach(function (field) { field.disabled = !picked; });
            });
        };
        showFields();
        offerEvents();
        kindSelect.addEventListener('change', function () {
            var k = kindSelect.value;
            showFields();
            var fewEvents = offerEvents();
            // Add form only (no hidden id): a new custom script starts
            // with only Imported checked, since a script that processes
            // a file has nothing to do on a grab or failure. A kind with
            // few events (Kodi) starts with all of them, and its own
            // switches decide. Other kinds get the form's defaults back.
            if (!form.querySelector('input[name="id"]')) {
                form.querySelectorAll('input[type="checkbox"][name^="event_"]').forEach(function (cb) {
                    if (k === 'script') cb.checked = cb.name === 'event_Imported';
                    else if (fewEvents) cb.checked = cb.closest('.setting-row').style.display !== 'none';
                    else cb.checked = cb.defaultChecked;
                });
            }
        });
    }

    form.querySelectorAll('[data-notif-clear-secret]').forEach(function (btn) {
        btn.addEventListener('click', function () {
            var id = btn.getAttribute('data-notif-clear-secret');
            var input = document.getElementById(id);
            if (!input) return;
            input.value = '__CLEAR__';
            input.placeholder = '[will be cleared on save]';
            input.type = 'text';   // unmask so the user sees the sentinel
        });
    });

    form.querySelectorAll('[data-test-provider]').forEach(function (btn) {
        btn.addEventListener('click', notifTestClickHandler);
    });
}
// The modal's Send test. Not an arrow function: it reads the button
// from `this`.
async function notifTestClickHandler() {
    var btn = this;
    var id = btn.getAttribute('data-test-provider');
    var out = document.getElementById('notif-modal-test-result-' + id);
    if (out) {
        out.textContent = 'Sending...';
        out.className = 'notif-modal-test-result';
    }
    try {
        var r = await fetch('/api/notifications/' + id + '/test', { method: 'POST' });
        var data = await r.json();
        if (out) {
            // A 200 only means the receiver was reached; its own answer
            // is `status`, and a dead webhook URL gives 401 / 404 / 500.
            var receiver = Number(data.status || 200);
            if (r.ok && typeof data.exit_code === 'number') {
                // A custom script reports its exit code and output. Show
                // the output's end: that's where a failing script says why.
                var wrote = data.output ? ': ' + String(data.output).slice(-200) : '';
                if (data.exit_code === 0) {
                    out.textContent = 'OK (exit 0)' + wrote;
                    out.className += ' ok';
                } else {
                    out.textContent = 'The script exited with code ' + data.exit_code + wrote;
                    out.className += ' err';
                }
            } else if (r.ok && receiver >= 200 && receiver < 300) {
                out.textContent = 'OK (' + receiver + ')';
                out.className += ' ok';
            } else if (r.ok) {
                var said = data.body ? ': ' + String(data.body).slice(0, 200) : '';
                out.textContent = 'The receiver answered ' + receiver + said;
                out.className += ' err';
            } else {
                out.textContent = 'Error: ' + (data.error || data.body || r.statusText);
                out.className += ' err';
            }
        }
    } catch (e) {
        if (out) {
            out.textContent = 'Network error: ' + e.message;
            out.className += ' err';
        }
    }
}
// Bound once across re-runs.
if (!window.__ryokanSystemNotifModule) {
    window.__ryokanSystemNotifModule = true;
    document.body.addEventListener('htmx:after:settle', function(ev) {
        if (ev.target && ev.target.id === 'notif-modal-body') {
            var form = ev.target.querySelector('form');
            if (form) bindNotifModalForm(form);
            var firstInput = ev.target.querySelector('input[type="text"], input[type="url"]');
            if (firstInput) firstInput.focus();
        }
    });
}
// A form already in the page (first paint, boosted re-entry) gets no
// settle event, so bind it here.
function applyNotifInitialBindings() {
    document.querySelectorAll('#notif-modal-body form').forEach(bindNotifModalForm);
}
window.addEventListener('DOMContentLoaded', applyNotifInitialBindings);
applyNotifInitialBindings();

// ── Backup tab ──────────────────────────────────────────────────────
//
// The Download link takes the option checkboxes as query params, and the
// restore upload sends the file as a raw gzip body (no multipart, no
// server-side buffering) and shows the verdict inline. The rest of the
// tab is plain forms.
var bindBackupTab = function () {
    const tab = document.getElementById('backup-tab');
    if (!tab || tab.dataset.ryokanBound === '1') return;
    tab.dataset.ryokanBound = '1';

    const link = document.getElementById('backup-download');
    const options = Array.from(tab.querySelectorAll('[data-backup-option]'));
    const syncLink = () => {
        if (!link) return;
        const params = [];
        options.forEach((o) => { if (o.checked) params.push(o.getAttribute('data-backup-option') + '=1'); });
        link.href = '/api/backup/download' + (params.length ? '?' + params.join('&') : '');
    };
    options.forEach((o) => o.addEventListener('change', syncLink));
    syncLink();

    const fileInput = document.getElementById('restore-file');
    const button = document.getElementById('restore-upload');
    const out = document.getElementById('restore-result');
    if (!fileInput || !button || !out) return;
    // Upload is disabled until a file is chosen, and always while a
    // restore is staged (data-pending).
    const nameEl = document.getElementById('restore-file-name');
    const pending = button.getAttribute('data-pending') === '1';
    const syncFile = () => {
        const file = fileInput.files && fileInput.files[0];
        if (nameEl) {
            nameEl.textContent = file ? file.name : 'No file chosen';
            nameEl.classList.toggle('has-file', !!file);
        }
        button.disabled = pending || !file;
    };
    fileInput.addEventListener('change', syncFile);
    syncFile();
    // Server strings (errors, manifest fields) go in as text nodes, never
    // markup: an uploaded archive must not reach innerHTML.
    const show = (parts) => {
        out.textContent = '';
        parts.forEach((p) => {
            out.appendChild(typeof p === 'string' ? document.createTextNode(p) : p);
        });
    };
    button.addEventListener('click', async () => {
        const file = fileInput.files && fileInput.files[0];
        if (!file) {
            out.hidden = false;
            out.textContent = 'Choose a backup file first.';
            return;
        }
        button.disabled = true;
        out.hidden = false;
        out.textContent = 'Uploading ' + file.name + ' (' + Math.round(file.size / 1048576) + ' MiB)...';
        try {
            const r = await fetch('/api/restore/upload', {
                method: 'POST',
                headers: {'Content-Type': 'application/gzip'},
                credentials: 'same-origin',
                body: file,
            });
            const data = await r.json().catch(() => ({}));
            if (!r.ok || !data.ok) {
                const why = String(data.error || ('HTTP ' + r.status));
                // An upload can outlast the stay on this page.
                if (!button.isConnected) {
                    window.ryokanToast({ kind: 'error', category: 'system', title: 'Restore not staged', body: why });
                    return;
                }
                show(['Not staged: ' + why]);
                button.disabled = false;
                return;
            }
            if (!button.isConnected) {
                const said = ['Restart Ryokan to apply it.'].concat((data.warnings || []).map(String));
                window.ryokanToast({ kind: 'success', category: 'system', title: 'Restore staged', body: said.join(' '), sticky: true });
                return;
            }
            const strong = document.createElement('strong');
            strong.textContent = 'Restart Ryokan to apply it.';
            const parts = [
                'Restore staged from a backup made ' + String(data.backup_time) + ' (Ryokan ' + String(data.version) + '). '
                + 'A backup of the current state was saved as ' + String(data.pre_restore_backup) + '. ',
                strong,
            ];
            (data.warnings || []).forEach((w) => {
                parts.push(document.createElement('br'));
                parts.push(String(w));
            });
            show(parts);
            // Re-render the tab so the staged banner and Cancel appear.
            setTimeout(() => {
                if (button.isConnected) window.location.href = '/system?tab=backup';
            }, 1500);
        } catch (e) {
            const why = String(e && e.message ? e.message : e);
            if (!button.isConnected) {
                window.ryokanToast({ kind: 'error', category: 'system', title: 'Restore upload failed', body: why });
                return;
            }
            out.textContent = 'Upload failed: ' + why;
            button.disabled = false;
        }
    });
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('system-backup', {
        check: function () { return !!document.getElementById('backup-tab'); },
        mount: bindBackupTab,
        unmount: function () {},
    });
} else {
    bindBackupTab();
}
