// /wanted: Search selected / Search all and each row's Auto search start
// a progress toast and POST the series ids (and the tab, so a cutoff
// search reaches on-disk episodes) to /api/wanted/search, which runs the
// series' auto-searches in the background.
//
// A row's Interactive opens #wanted-isearch-modal with the series page's
// endpoints plus ?from=wanted, so the table's Grab buttons carry
// data-wanted-grab / data-wanted-grab-batch for the handlers here (the
// series page's inline calls need its globals). The "Search for" menu is
// server-rendered (/wanted/search-menu): batch releases, the whole
// wanted set, or one episode. A batch goes through the file picker with
// the wanted episodes preticked; the list refetches afterwards.
//
// Document listeners are bound once per tab (hx-boost re-executes this
// file and replaces #wanted-page) and find live nodes when they fire.
// The sync below runs on every visit, so ticks a browser restored get
// the matching button.
if (window.__ryokanWantedSyncSearch) window.__ryokanWantedSyncSearch();

(function () {
    if (window.__ryokanWantedDocListeners) return;
    window.__ryokanWantedDocListeners = true;

    function idsFrom(selector) {
        return Array.from(document.querySelectorAll(selector))
            .map(function (cb) { return parseInt(cb.value, 10); })
            .filter(function (n) { return n > 0; });
    }

    // Missing or Quality Cutoff Unmet. The page says which: an empty
    // list has no rows to ask.
    function activeTab() {
        var page = document.getElementById('wanted-page');
        return (page && page.getAttribute('data-tab')) || 'missing';
    }

    // One search button: every series, or only the ticked ones once any
    // is, with a label that says which.
    function syncSearchButton() {
        var btn = document.getElementById('wanted-search-btn');
        var label = document.getElementById('wanted-search-label');
        if (!btn || !label) return;
        var boxes = document.querySelectorAll('.wanted-select').length;
        var ticked = document.querySelectorAll('.wanted-select:checked').length;
        label.textContent = ticked ? 'Search selected' : 'Search all';
        btn.title = ticked ? 'Search for the ticked series' : 'Search for every series on this page';
        // Select all: hidden with nothing to tick, worded for its next
        // click.
        var all = document.getElementById('wanted-select-all');
        var allLabel = document.getElementById('wanted-select-all-label');
        if (all) all.hidden = boxes === 0;
        if (allLabel) allLabel.textContent = boxes > 0 && ticked === boxes ? 'Unselect all' : 'Select all';
    }
    window.__ryokanWantedSyncSearch = syncSearchButton;

    function startSearch(ids, title, body, emptyMessage) {
        if (!ids.length) {
            window.ryokanToast({
                kind: 'info',
                category: 'auto_search',
                title: 'Nothing to search',
                body: emptyMessage,
            });
            return;
        }
        var pid = window.ryokanNewProgressId();
        var toast = window.ryokanProgressToast({
            progressId: pid,
            kind: 'info',
            category: 'auto_search',
            title: title,
            body: body,
        });
        fetch('/api/wanted/search?progress_id=' + encodeURIComponent(pid), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ series_ids: ids, tab: activeTab() }),
        })
        .then(async function (resp) {
            var data = {};
            try { data = await resp.json(); } catch (_) {}
            if (!resp.ok) {
                throw new Error(data.message || 'Search failed');
            }
        })
        .catch(function (err) {
            toast.finalize({
                kind: 'error',
                title: 'Search failed',
                body: err && err.message ? err.message : 'Unknown error',
            });
        });
    }

    // ── Interactive search ─────────────────────────────────────
    // What the open modal is about, reset on every open. `episodes` is
    // every wanted episode the menu lists; `pickEpisodes` is what the
    // current pick is for (one episode, the set, or for the batch
    // search every wanted one), which a batch grab hands the picker.
    var isearch = { anilistId: 0, seriesId: null, title: '', episodes: [], pickEpisodes: [] };

    function isearchModal() { return document.getElementById('wanted-isearch-modal'); }

    function loadingHtml(message) {
        return '<div class="isearch-loading"><span class="isearch-loading-spinner" aria-hidden="true"></span><span>'
            + message + '</span></div>';
    }

    function emptyHtml(message, hint) {
        return '<div class="isearch-empty"><p>' + message + '</p>'
            + (hint ? '<p class="isearch-empty-hint">' + hint + '</p>' : '') + '</div>';
    }

    // Only the latest request may touch the modal: each menu load and
    // search takes a sequence number and an AbortController, a newer one
    // aborts the older, and a late answer is dropped. Closing stops both.
    var menuReq = { seq: 0, ctrl: null };
    var searchReq = { seq: 0, ctrl: null };

    function supersede(req) {
        req.seq += 1;
        if (req.ctrl) { try { req.ctrl.abort(); } catch (_) {} req.ctrl = null; }
        req.ctrl = new AbortController();
        return { seq: req.seq, signal: req.ctrl.signal };
    }

    function escapeText(text) {
        return typeof window.ryokanEscapeHtml === 'function' ? window.ryokanEscapeHtml(text) : '';
    }

    function openWantedInteractive(btn) {
        var modal = isearchModal();
        var pick = document.getElementById('wanted-isearch-pick');
        var titleEl = document.getElementById('wanted-isearch-title');
        var body = document.getElementById('wanted-isearch-body');
        if (!modal || !pick || !titleEl || !body) return;
        isearch.anilistId = parseInt(btn.getAttribute('data-wanted-isearch'), 10);
        isearch.seriesId = parseInt(btn.getAttribute('data-series-id'), 10) || null;
        isearch.title = btn.getAttribute('data-wanted-title') || '';
        isearch.episodes = [];
        isearch.pickEpisodes = [];
        titleEl.textContent = 'Interactive search: ' + isearch.title;
        closeDropdowns();
        supersede(searchReq);
        var req = supersede(menuReq);
        pick.innerHTML = '';
        body.innerHTML = loadingHtml('Loading');
        // Closing is base.js's. The close hook is bound to the element,
        // which is new on every visit.
        if (modal.dataset.wantedCloseBound !== '1') {
            modal.dataset.wantedCloseBound = '1';
            modal.addEventListener('ryokan:modal-close', function () {
                closeDropdowns();
                // Nothing may land in a closed modal.
                supersede(menuReq);
                supersede(searchReq);
            });
        }
        window.ryokanModal.open(modal);
        var url = '/wanted/search-menu?series_id=' + encodeURIComponent(isearch.seriesId || 0)
            + '&tab=' + encodeURIComponent(activeTab());
        // The default item names the first search to run.
        fetch(url, { headers: { 'HX-Request': 'true' }, signal: req.signal })
            .then(async function (resp) {
                if (sessionEnded(resp)) return;
                var html = await resp.text();
                if (req.seq !== menuReq.seq) return;
                if (!resp.ok) {
                    var why = html && html.trim() ? escapeText(html.trim()) : 'Nothing is wanted for this series on this page.';
                    body.innerHTML = emptyHtml(why, 'Reload the page to refresh the list.');
                    return;
                }
                pick.innerHTML = html;
                startFromMenu(pick, body);
            })
            .catch(function (err) {
                if (req.seq !== menuReq.seq || (err && err.name === 'AbortError')) return;
                body.innerHTML = emptyHtml('Could not load the search menu.', 'Check <a href="/system?tab=logs">System &rarr; Logs</a>, then try again.');
            });
    }

    function startFromMenu(pick, body) {
        var items = pick.querySelectorAll('[data-isearch-choice="episode"]');
        isearch.episodes = Array.from(items)
            .map(function (b) { return parseInt(b.getAttribute('data-episode'), 10); })
            .filter(function (n) { return n > 0; });
        var def = pick.querySelector('[data-default]') || pick.querySelector('.dropdown-item');
        if (def) {
            pickWantedChoice(def);
        } else {
            body.innerHTML = emptyHtml('Nothing is wanted for this series on this page.', 'Reload the page to refresh the list.');
        }
    }

    // A pick: mark it, label the trigger, run its search.
    function pickWantedChoice(item) {
        var menu = item.closest('.dropdown-menu');
        if (menu) menu.querySelectorAll('.dropdown-item').forEach(function (b) { b.classList.toggle('active', b === item); });
        var pick = document.getElementById('wanted-isearch-pick');
        var label = pick && pick.querySelector('[data-dropdown-label]');
        if (label) label.textContent = item.getAttribute('data-label') || item.textContent.trim();
        closeDropdowns();
        var kind = item.getAttribute('data-isearch-choice');
        var base = '/api/series/' + isearch.seriesId;
        if (kind === 'batch') {
            isearch.pickEpisodes = isearch.episodes.slice();
            loadWantedSearch(base + '/interactive-search-batch?from=wanted', 'Searching indexers for batch releases');
        } else if (kind === 'episodes') {
            var eps = item.getAttribute('data-episodes') || '';
            isearch.pickEpisodes = eps.split(',')
                .map(function (s) { return parseInt(s, 10); })
                .filter(function (n) { return n > 0; });
            loadWantedSearch(base + '/interactive-search-episodes?from=wanted&episodes=' + encodeURIComponent(eps),
                'Searching indexers for ' + (item.getAttribute('data-label') || 'the wanted episodes').toLowerCase());
        } else {
            var ep = item.getAttribute('data-episode');
            isearch.pickEpisodes = [parseInt(ep, 10)].filter(function (n) { return n > 0; });
            loadWantedSearch(base + '/interactive-search/' + ep + '?from=wanted', 'Searching indexers for episode ' + ep);
        }
    }

    function loadWantedSearch(url, message) {
        var body = document.getElementById('wanted-isearch-body');
        if (!body) return;
        var req = supersede(searchReq);
        body.innerHTML = loadingHtml(message);
        // A plain fetch with `HX-Request` (the handler answers with the
        // table partial), not htmx.ajax, so it can be aborted.
        fetch(url, { headers: { 'HX-Request': 'true' }, signal: req.signal })
            .then(async function (resp) {
                if (sessionEnded(resp)) return;
                var html = await resp.text();
                if (req.seq !== searchReq.seq) return;
                if (!resp.ok) {
                    body.innerHTML = emptyHtml('Search failed.', html && html.trim() ? escapeText(html.trim()) : 'Check <a href="/system?tab=logs">System &rarr; Logs</a> for the indexer error.');
                    return;
                }
                body.innerHTML = html;
                if (window.htmx && typeof window.htmx.process === 'function') window.htmx.process(body);
            })
            .catch(function (err) {
                if (req.seq !== searchReq.seq || (err && err.name === 'AbortError')) return;
                body.innerHTML = emptyHtml('Search failed.', 'Check <a href="/system?tab=logs">System &rarr; Logs</a> for the indexer error.');
            });
    }

    // ── Dropdown (the server-rendered menu recipe) ────────────────
    // The modal clips overflow, so an open menu moves under <body> with
    // fixed coordinates below its trigger, sized to the viewport and
    // scrolling on its own. Closing puts it back.
    var MENU_GAP = 4;
    var MENU_MARGIN = 8;

    // Only the menus this script opened (marked with their home). This
    // runs after base.js's menu handler on the same click, so shutting
    // every open `.dropdown-menu` closed the file picker's Select,
    // Deselect and View menus as base.js opened them.
    function closeDropdowns() {
        document.querySelectorAll('.dropdown-menu:not([hidden])').forEach(function (menu) {
            if (!menu.__dropdownHome) return;
            menu.hidden = true;
            ['position', 'top', 'left', 'maxHeight', 'minWidth', 'zIndex'].forEach(function (k) { menu.style[k] = ''; });
            var home = menu.__dropdownHome;
            if (home && menu.parentNode !== home) home.appendChild(menu);
            var trigger = home && home.querySelector('[data-dropdown-trigger]');
            if (trigger) trigger.setAttribute('aria-expanded', 'false');
        });
    }

    function openDropdown(dd) {
        var menu = dd.querySelector('.dropdown-menu');
        var trigger = dd.querySelector('[data-dropdown-trigger]');
        if (!menu || !trigger) return;
        var rect = trigger.getBoundingClientRect();
        menu.__dropdownHome = dd;
        document.body.appendChild(menu);
        var top = rect.bottom + MENU_GAP;
        menu.style.position = 'fixed';
        menu.style.top = top + 'px';
        menu.style.left = rect.left + 'px';
        menu.style.minWidth = rect.width + 'px';
        menu.style.maxHeight = Math.max(160, Math.min(420, window.innerHeight - top - MENU_MARGIN)) + 'px';
        menu.style.zIndex = '1100';
        menu.hidden = false;
        // Keep the right edge on screen now the width is known.
        var width = menu.offsetWidth;
        var left = rect.left;
        if (left + width + MENU_MARGIN > window.innerWidth) left = Math.max(MENU_MARGIN, window.innerWidth - width - MENU_MARGIN);
        menu.style.left = left + 'px';
        trigger.setAttribute('aria-expanded', 'true');
        var active = menu.querySelector('.dropdown-item.active');
        if (active && typeof active.scrollIntoView === 'function') active.scrollIntoView({ block: 'nearest' });
    }

    function toggleDropdown(dd) {
        var menu = dd && dd.querySelector('.dropdown-menu');
        var wasOpen = !!(menu && !menu.hidden);
        closeDropdowns();
        if (dd && !wasOpen) openDropdown(dd);
    }

    // A fixed menu doesn't follow its trigger: close it on resize or any
    // scroll outside it. Tab-long listeners, so they check for the page
    // first.
    window.addEventListener('resize', function () {
        if (!document.getElementById('wanted-page')) return;
        closeDropdowns();
    });
    document.addEventListener('scroll', function (ev) {
        if (!document.getElementById('wanted-page')) return;
        var t = ev.target;
        if (t && t.closest && t.closest('.dropdown-menu')) return;
        closeDropdowns();
    }, true);

    // These fetches carry `HX-Request`, so an ended session answers
    // htmx's way: an empty 200 with `HX-Redirect`, which `fetch` ignores
    // and which read as an empty menu. Follow it.
    function sessionEnded(resp) {
        var to = resp.headers.get('HX-Redirect');
        if (!to) return false;
        window.location.assign(to);
        return true;
    }

    function closeWantedInteractive() {
        window.ryokanModal.close(isearchModal());
    }

    // Refetch the tab's rows (a grabbed episode leaves the list). The
    // list is the source and a newer request replaces it; with no source
    // it queued on `document.body`, Back and Forward behind it
    // (static/js/AGENTS.md).
    function refreshWantedList() {
        var list = document.getElementById('wanted-list');
        if (!list) return;
        list.setAttribute('hx-sync', 'this:replace');
        window.htmx.ajax('GET', '/wanted?tab=' + encodeURIComponent(activeTab()), {
            source: list,
            target: list,
            swap: 'innerHTML',
        });
    }

    // epNum null = the batch flow. Mirrors the series page's
    // grabInteractiveResult / grabInteractiveBatchResult, minus the row
    // updates.
    function grabWantedResult(btn, epNum) {
        var result;
        try { result = JSON.parse(btn.dataset.result || '{}'); } catch (_) { result = null; }
        if (!result) return;
        var url = result.magnet || result.torrent || '';
        var isBatch = epNum === null || !!result.is_batch;
        var previewMode = window.GRAB_PREVIEW_MODE || 'batches_only';
        // The picker is where "only the wanted episodes" happens: their
        // files start ticked. Grab preview set to never skips it for a
        // plain batch grab (Sonarr has no picker), except for a pack
        // whose title names no episodes: its files are the only
        // evidence of what it holds.
        var unnumbered = btn.dataset.unnumbered === '1';
        if (isBatch
            && (previewMode !== 'never' || unnumbered)
            && typeof window.openGrabPicker === 'function'
            && result.info_hash) {
            window.openGrabPicker(url, {
                title: result.title || '',
                size: result.size || '',
                seeders: Number(result.seeders) || 0,
                group: result.group || '',
                infoHash: result.info_hash || '',
                indexerId: result.indexer_id != null ? result.indexer_id : null,
                seriesId: isearch.seriesId,
                isBatch: true,
                // One episode when one was picked, else the wanted set.
                wantedEpisodes: isearch.pickEpisodes.length ? isearch.pickEpisodes : isearch.episodes,
                onConfirm: function () {
                    // The picker can answer after the dialog moved on to
                    // another series.
                    if (btn.isConnected) closeWantedInteractive();
                    refreshWantedList();
                },
            });
            return;
        }
        btn.disabled = true;
        btn.textContent = 'Grabbing…';
        var endpoint = epNum === null || unnumbered
            ? '/api/series/' + isearch.seriesId + '/grab-batch'
            : '/api/series/' + isearch.seriesId + '/grab/' + epNum;
        fetch(endpoint, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
                url: url,
                torrent: result.torrent || '',
                title: result.title,
                group: result.group,
                resolution: result.resolution,
                info_hash: result.info_hash,
                size_bytes: result.size_bytes || 0,
                indexer_id: result.indexer_id == null ? null : result.indexer_id,
                usenet: result.usenet == null ? null : result.usenet,
                match_provenance: result.match_provenance == null ? null : result.match_provenance,
                unnumbered: unnumbered,
            }),
        })
        .then(async function (r) {
            // Errors are plain text: read text to keep the message.
            var text = await r.text();
            if (!r.ok) throw new Error(text && text.trim().length > 0 ? text : 'Grab failed');
            var data = {};
            try { data = JSON.parse(text); } catch (_) {}
            btn.textContent = 'Sent';
            btn.classList.add('btn-success');
            window.ryokanToast({
                kind: 'success',
                category: 'grab',
                title: data.already_in
                    ? (epNum === null ? 'Batch' : 'Episode ' + epNum + ':')
                        + ' already downloading in ' + data.already_in
                    : epNum === null ? 'Batch queued' : 'Episode ' + epNum + ' queued',
                body: result.title + (result.group ? ' (' + result.group + ')' : ''),
            });
            setTimeout(function () {
                // A new search may have replaced the rows (and this
                // button) by now.
                if (btn.isConnected) closeWantedInteractive();
                refreshWantedList();
            }, 600);
        })
        .catch(function (err) {
            btn.textContent = 'Error';
            btn.classList.add('btn-error');
            btn.disabled = false;
            window.ryokanToast({
                kind: 'error',
                category: 'grab',
                title: epNum === null ? 'Batch grab failed' : 'Grab failed for episode ' + epNum,
                body: err && err.message ? err.message : 'Unknown error',
            });
        });
    }

    document.addEventListener('click', function (ev) {
        if (!document.getElementById('wanted-page')) return;
        var isearchBtn = ev.target.closest('[data-wanted-isearch]');
        if (isearchBtn) { openWantedInteractive(isearchBtn); return; }
        var trigger = ev.target.closest('[data-dropdown-trigger]');
        if (trigger) { toggleDropdown(trigger.closest('[data-dropdown]')); return; }
        var item = ev.target.closest('.dropdown-item[data-isearch-choice]');
        if (item) { pickWantedChoice(item); return; }
        if (!ev.target.closest('[data-dropdown], .dropdown-menu')) closeDropdowns();
        var grab = ev.target.closest('[data-wanted-grab]');
        if (grab) { grabWantedResult(grab, parseInt(grab.getAttribute('data-wanted-grab'), 10)); return; }
        var grabBatch = ev.target.closest('[data-wanted-grab-batch]');
        if (grabBatch) { grabWantedResult(grabBatch, null); return; }
        if (ev.target.closest('#wanted-select-all')) {
            // Every row, or none once every row is ticked.
            var rowBoxes = document.querySelectorAll('.wanted-select');
            var allOn = rowBoxes.length > 0 && !document.querySelector('.wanted-select:not(:checked)');
            rowBoxes.forEach(function (cb) { cb.checked = !allOn; });
            syncSearchButton();
            return;
        }
        var bulk = ev.target.closest('[data-wanted-search]');
        if (bulk) {
            // As the button's label says: the ticked ones, else all.
            var picked = idsFrom('.wanted-select:checked');
            var ids = picked.length ? picked : idsFrom('.wanted-select');
            startSearch(
                ids,
                picked.length ? 'Searching selected series' : 'Searching all wanted series',
                ids.length + ' series',
                'Nothing to search on this page.'
            );
            return;
        }
        var one = ev.target.closest('[data-wanted-search-one]');
        if (one) {
            var id = parseInt(one.getAttribute('data-wanted-search-one'), 10);
            startSearch([id], 'Searching wanted episodes', one.getAttribute('data-wanted-title') || '', '');
        }
    });

    document.addEventListener('change', function (ev) {
        if (!document.getElementById('wanted-page')) return;
        var target = ev.target;
        if (target && target.classList && target.classList.contains('wanted-select')) {
            syncSearchButton();
        }
    });

    // Escape closes an open dropdown and claims the key, so base.js
    // leaves the dialog open. With none open the key is base.js's (the
    // file picker first if it is over the search).
    document.addEventListener('keydown', function (ev) {
        if (ev.key !== 'Escape' || ev.defaultPrevented) return;
        if (document.querySelector('.dropdown-menu:not([hidden])')) {
            closeDropdowns();
            ev.preventDefault();
        }
    });

    // The rows are refetched after a grab and when a search ends,
    // possibly mid-ticking: series still listed keep their ticks.
    var tickedBefore = [];
    document.body.addEventListener('htmx:before:swap', function (ev) {
        if (window.ryokanSwapTargetId(ev) !== 'wanted-list') return;
        tickedBefore = idsFrom('.wanted-select:checked');
    });
    document.body.addEventListener('htmx:after:swap', function (ev) {
        if (window.ryokanSwapTargetId(ev) !== 'wanted-list') return;
        document.querySelectorAll('.wanted-select').forEach(function (cb) {
            cb.checked = tickedBefore.indexOf(parseInt(cb.value, 10)) !== -1;
        });
        syncSearchButton();
    });

    // A search ended (here or on a series page): what it grabbed is
    // downloading, so refetch the list.
    document.addEventListener('ryokan:progress-ended', function (ev) {
        if (!ev.detail || ev.detail.category !== 'auto_search') return;
        refreshWantedList();
    });

    syncSearchButton();
})();
