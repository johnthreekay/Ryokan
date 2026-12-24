// ── Queue tab ───────────────────────────────────────────────────────────

// The notice above the queue; empty text hides it. Only for Ryokan itself
// not answering: a download client's failure is the server's notice.
function setQueueAlert(text) {
    const alert = document.getElementById('queue-alert');
    if (!alert) return;
    alert.textContent = text || '';
    alert.style.display = text ? '' : 'none';
}

// Re-fetch the server-rendered queue (partials/downloads/queue.html).
//
// One request at a time: a hung download client holds the answer past the
// 5 s tick, and overlapping requests could land out of order, an older
// queue over a newer one. A call made while one is out is remembered and
// runs when the answer is in, so a refresh after Pause or Remove sees the
// action. State is on `window` because this file re-runs on every visit
// while the last visit's request may still be out.
function loadQueue() {
    if (!document.getElementById('queue-panel')) return;
    if (window.__ryokanQueueLoad) {
        window.__ryokanQueueLoad = 'again';
        return;
    }
    window.__ryokanQueueLoad = 'busy';
    fetch('/downloads/queue')
        .then(async r => {
            const text = await r.text().catch(() => '');
            // 401 (base.js sends it to the login page) or an error.
            if (!r.ok) throw new Error(text || 'Could not load the queue.');
            return text;
        })
        .then(html => {
            // The page may have been left since.
            const panel = document.getElementById('queue-panel');
            if (!panel) return;
            // Most polls bring what is already shown. Leaving the rows
            // alone keeps hover, focus and scroll. Both sides are compared
            // as the browser serializes them, since the server's text
            // quotes and escapes differently.
            const next = document.createElement('template');
            next.innerHTML = html;
            if (next.innerHTML.trim() === panel.innerHTML.trim()) return;

            // The page is what scrolls: keep its position, since a briefly
            // shorter queue can pull it up.
            const pageX = window.scrollX;
            const pageY = window.scrollY;
            panel.innerHTML = html;
            window.scrollTo({left: pageX, top: pageY, behavior: 'instant'});
        })
        .catch(err => {
            // A TypeError means Ryokan itself was unreachable; anything
            // else carries the server's own sentence.
            const message = (err && err.message) || '';
            setQueueAlert(err instanceof TypeError || !message
                ? 'Could not load the queue' + (message ? ' (' + message + ').' : '.')
                : message);
            const c = document.getElementById('queue-container');
            if (c) c.innerHTML = '';
        })
        .then(() => {
            const again = window.__ryokanQueueLoad === 'again';
            window.__ryokanQueueLoad = '';
            if (again) loadQueue();
        });
}

// One queue action. `client` is the row's `data-client`, the client whose
// queue listed the item, which is where the action has to go. The queue
// is redrawn either way and a refusal is toasted.
function queueAction(action, failed, body) {
    fetch('/api/downloads/' + action, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify(body),
    })
        .then(async function (r) {
            if (r.ok) {
                const data = await r.json().catch(function () { return {}; });
                if (data.files_left || data.files_not_found) {
                    window.ryokanToast({
                        kind: 'warn',
                        category: 'download_client',
                        title: data.files_left
                            ? 'Removed, but its files are still there'
                            : 'Removed, but its files were not found',
                        body: data.files_left || `Looked for ${data.files_not_found}`,
                        sticky: true,
                    });
                }
                return;
            }
            const text = (await r.text().catch(function () { return ''; })).trim();
            throw new Error(text && text.charAt(0) !== '<' ? text.slice(0, 400) : 'The download client refused.');
        })
        .catch(function (err) {
            window.ryokanToast({
                kind: 'error',
                category: 'download_client',
                title: failed,
                body: err instanceof TypeError ? 'The request did not complete.' : err.message,
            });
        })
        .then(function () { setTimeout(loadQueue, 500); });
}

// `{hash, client_id}` for a row; no client when the row names none.
function queueTarget(hash, client) {
    const id = parseInt(client, 10);
    return id > 0 ? {hash: hash, client_id: id} : {hash: hash};
}

function pauseTorrent(hash, client) {
    queueAction('pause', 'Not paused', queueTarget(hash, client));
}

function resumeTorrent(hash, client) {
    queueAction('resume', 'Not resumed', queueTarget(hash, client));
}

function deleteTorrent(hash, client) {
    window.ryokanConfirm({
        title: 'Remove torrent',
        body: 'Remove this torrent from the download client?',
        yesLabel: 'Remove',
        noLabel: 'Cancel',
        extras: [{id: 'deleteFiles', label: 'Also delete downloaded files', default: false}],
    }).then(function(res) {
        if (!res.ok) return;
        const body = queueTarget(hash, client);
        body.delete_files = !!res.extras.deleteFiles;
        queueAction('delete', 'Not removed', body);
    });
}

// Queue row actions: buttons name the action in `data-dl-action` and the
// row carries `data-hash`. Never build the id into an inline `onclick`:
// HTML-escaping doesn't help, the parser decodes `&#39;` back to `'`
// before the JS runs. One document listener, bound once, covers the rows
// of every poll.
if (!window.__ryokanDownloadsQueueActions) {
    window.__ryokanDownloadsQueueActions = true;
    document.addEventListener('click', function (ev) {
        const btn = ev.target.closest('#queue-container [data-dl-action]');
        const row = btn && btn.closest('tr[data-hash]');
        if (!row) return;
        const hash = row.dataset.hash;
        const client = row.dataset.client;
        switch (btn.dataset.dlAction) {
            case 'resume': resumeTorrent(hash, client); break;
            case 'pause': pauseTorrent(hash, client); break;
            case 'copy': window.ryokanCopy(hash, btn); break;
            case 'delete': deleteTorrent(hash, client); break;
        }
    });
}

// Queue poller, mounted and unmounted by `ryokanRegisterPageInit` on each
// load or boosted swap (boosted swaps fire no DOMContentLoaded, and a
// module-scope setInterval stacked a new poller on every visit). No
// immediate loadQueue(): the page arrives with the queue in it.
//
// A hidden tab doesn't poll (each tick asks every download client); it
// refreshes once when shown again. The visibility listener is kept on
// `window` so a later copy of this script can remove an earlier one's.
function startQueuePoll() {
    stopQueuePoll();
    if (!document.hidden) window.__downloadsQueuePoller = setInterval(loadQueue, 5000);
}

function stopQueuePoll() {
    if (window.__downloadsQueuePoller) {
        clearInterval(window.__downloadsQueuePoller);
        window.__downloadsQueuePoller = null;
    }
}

function onQueueVisibility() {
    if (document.hidden) {
        stopQueuePoll();
    } else {
        loadQueue();
        startQueuePoll();
    }
}

function unbindQueueVisibility() {
    if (window.__downloadsQueueVisibility) {
        document.removeEventListener('visibilitychange', window.__downloadsQueueVisibility);
        window.__downloadsQueueVisibility = null;
    }
}

window.ryokanRegisterPageInit('downloads-queue', {
    check: function () {
        return !!document.getElementById('queue-container');
    },
    mount: function () {
        // In case a path skipped unmount (e.g. a back-forward cache
        // restore).
        unbindQueueVisibility();
        startQueuePoll();
        window.__downloadsQueueVisibility = onQueueVisibility;
        document.addEventListener('visibilitychange', onQueueVisibility);
    },
    unmount: function () {
        unbindQueueVisibility();
        stopQueuePoll();
    },
});

// ── History tab ─────────────────────────────────────────────────────────

// Every grab is in the page, so the box and the state list filter rows in
// place and update the count ("3 of 28 grabs").
function filterHistory() {
    filterActivity('history', 'grab');
}

// In-place filter of a table whose rows carry `data-text` and
// `data-state`. `noun` is what the count above it counts.
function filterActivity(kind, noun) {
    const search = (document.getElementById(kind + '-filter')?.value || '').toLowerCase().trim();
    const state = document.getElementById(kind + '-state-filter')?.value || 'all';
    const table = document.getElementById(kind + '-table');
    if (!table) return;
    const rows = table.querySelectorAll('tbody tr');
    let shown = 0;
    rows.forEach(row => {
        const matchesState = state === 'all' || (row.dataset.state || '') === state;
        const matchesSearch = !search || (row.dataset.text || '').toLowerCase().includes(search);
        const show = matchesState && matchesSearch;
        row.style.display = show ? '' : 'none';
        if (show) shown += 1;
    });
    const total = rows.length;
    const count = document.getElementById(kind + '-count');
    if (count) {
        const nouns = ' ' + noun + (total === 1 ? '' : 's');
        count.textContent = (shown === total ? '' : shown + ' of ') + total + nouns;
    }
    table.hidden = shown === 0;
    const none = document.getElementById(kind + '-none');
    if (none) none.hidden = shown !== 0;
}

// ── Blocklist tab ───────────────────────────────────────────────────────
// Row removal is declarative (`hx-post` + `hx-target="closest tr"`), with
// the confirm through base.js's htmx:confirm bridge.

// ── RSS tab ─────────────────────────────────────────────────────────────

function filterRss() {
    filterActivity('rss', 'decision');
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
            setTimeout(() => window.ryokanReportAndReload(btn, {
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
