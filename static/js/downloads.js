// ── Queue tab ───────────────────────────────────────────────────────────

// The notice above the queue. Empty text hides it. Only for the one
// case the server cannot word: Ryokan itself not answering. A download
// client that did not answer is the server's notice, in the markup.
function setQueueAlert(text) {
    const alert = document.getElementById('queue-alert');
    if (!alert) return;
    alert.textContent = text || '';
    alert.style.display = text ? '' : 'none';
}

// The queue is rendered by the server (partials/downloads/queue.html).
// The poll fetches that markup again and puts it in place of the last.
// There is no second copy of the rows here: the script used to build
// them from JSON, and its copy had drifted from the template's.
//
// One request at a time. A download client that hangs holds the answer
// until its timeout, well past the five seconds between ticks, and
// requests sent meanwhile each asked every client again and could
// answer out of order, an older queue landing over a newer one. A call
// made while one is out (a tick, or the refresh after Pause or Remove)
// is remembered and runs as soon as the answer is in, so what it
// wanted to see is fetched after the action, not before. The state is
// on `window`: this file runs again on every visit while a request
// from the last one may still be out.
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
            // Not the queue: the session ended (401, which base.js
            // answers by going to the login page), or an error.
            if (!r.ok) throw new Error(text || 'Could not load the queue.');
            return text;
        })
        .then(html => {
            // The page may have been left and come back to since.
            const panel = document.getElementById('queue-panel');
            if (!panel) return;
            // Most polls bring what is already shown (nothing moves
            // once a download is done or waiting). Leaving the rows
            // alone then keeps the pointer's hover, the keyboard's
            // focus and the scroll position. Both sides are compared
            // as the browser writes them back out, since the text the
            // server sent and the page's own serialization of it differ
            // in how they quote and escape.
            const next = document.createElement('template');
            next.innerHTML = html;
            if (next.innerHTML.trim() === panel.innerHTML.trim()) return;

            // The page is what scrolls (the table is set on it, with
            // no box of its own), and its position is kept: a queue
            // that is briefly shorter can pull the page up.
            const pageX = window.scrollX;
            const pageY = window.scrollY;
            panel.innerHTML = html;
            window.scrollTo({left: pageX, top: pageY, behavior: 'instant'});
        })
        .catch(err => {
            // A TypeError is the browser failing to reach Ryokan itself;
            // anything else carries the server's own sentence.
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

// One queue action. `client` is the row's `data-client`: the client
// whose queue listed the item, which is where the action has to go (an
// item Ryokan has no grab for used to be sent to the default client,
// which does not hold it). The queue is drawn again either way, and a
// refusal is said: these never looked at the answer.
function queueAction(action, failed, body) {
    fetch('/api/downloads/' + action, {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify(body),
    })
        .then(async function (r) {
            if (r.ok) return;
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

// Queue row actions. Each button names its action in `data-dl-action`
// and the row carries the id in `data-hash`; neither is built into an
// inline `onclick`, where HTML-escaping the id doesn't help: the parser
// decodes `&#39;` back to `'` before the handler's JS runs. One document
// listener, bound once since this script re-runs on every boosted
// visit, covers the rows of the first paint and of every poll.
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

// Page-lifecycle-aware queue poller. Phase B of the hx-boost rollout:
// boost-swaps don't trigger DOMContentLoaded, so the previous
// module-scope `if (...) setInterval(loadQueue, 5000)` would run
// once on initial document load and never again. Worse, on
// Library → Downloads → Library → Downloads ping-pong the second
// Downloads landing started a SECOND interval on top of the first
// (never the same handle, no way to clear), creating a multiplicative
// poller leak.
//
// `ryokanRegisterPageInit` (page_lifecycle.js) wires `mount` /
// `unmount` to htmx.onLoad: every load OR boosted swap re-checks
// the registered pages, calls `mount` when entering and `unmount`
// when leaving. No immediate loadQueue(): the page arrives with the
// queue already in it, and the interval takes it from there.
//
// A hidden tab does not poll: each tick asks every download client, so
// a forgotten tab cost hundreds of client calls an hour. The poll
// stops while `document.hidden` and comes back with one refresh at
// once when the tab is shown. The listener is kept on `window` so a
// later copy of this script can remove the one an earlier copy added.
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
        // Defensive: if some unexpected path left a handle or a
        // listener behind (e.g., a back-forward cache restore skipped
        // the unmount), drop it before starting fresh.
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

// Every grab is in the page, so the box and the list filter the rows
// in place. The count over the table follows ("3 of 28 grabs"), and
// when nothing matches the table gives way to the line that says so.
function filterHistory() {
    const search = (document.getElementById('history-filter')?.value || '').toLowerCase().trim();
    const state = document.getElementById('history-state-filter')?.value || 'all';
    const table = document.getElementById('history-table');
    if (!table) return;
    const rows = table.querySelectorAll('tbody tr');
    let shown = 0;
    rows.forEach(row => {
        const text = (row.dataset.text || '').toLowerCase();
        const rowState = row.dataset.state || '';
        const matchesState = state === 'all' || rowState === state;
        const matchesSearch = !search || text.includes(search);
        const show = matchesState && matchesSearch;
        row.style.display = show ? '' : 'none';
        if (show) shown += 1;
    });
    const total = rows.length;
    const count = document.getElementById('history-count');
    if (count) {
        const noun = total === 1 ? ' grab' : ' grabs';
        count.textContent = shown === total ? total + noun : shown + ' of ' + total + noun;
    }
    table.hidden = shown === 0;
    const none = document.getElementById('history-none');
    if (none) none.hidden = shown !== 0;
}

// ── Blocklist tab ───────────────────────────────────────────────────────
// HTMX migration (issue #129) — removeFromBlocklist() removed; the
// row form's `hx-post` + `hx-target="closest tr"` + `hx-swap="outerHTML"`
// fires the request and strips the row in one declarative shot. The
// `data-ryokan-confirm-*` attrs route through the htmx:confirm bridge
// in base.js so cancelling leaves the row alone (same pattern as
// Phase 1 settings deletes).
