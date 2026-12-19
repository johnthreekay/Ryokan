// /calendar: the airing schedule as a week or a month.
//
// The server draws all of it (`handlers::calendar::page`). The
// toolbar's buttons are links to the page's own addresses that swap
// `#calendar-grid`, and the handler sends the toolbar's two changing
// groups with it, so nothing here follows a click. What is left for
// the browser:
//
//   1. Where a day begins. The server cuts the days at the offset
//      from UTC in the `ryokan_tz` cookie, which this script keeps;
//      when the grid was cut at another offset (a first visit, a
//      clock change) it asks for the grid once more.
//   2. The time of day on each entry, in the browser's own format.
//   3. The series box, which hides the entries of every other series.
//   4. The iCal dialog: the feed's address, written from the dialog's
//      options and the picked key (read from /api/api-keys/{id}/reveal,
//      cookie-auth gated, as on Settings).
//
// Everything is bound to the page's own elements, and the grid is
// watched for the swap with an observer on the grid itself, so nothing
// is left on `document` once the page is gone. `var` at module scope
// per the hx-boost re-execution rule (templates/AGENTS.md).

(function () {
    var grid = document.getElementById('calendar-grid');
    if (!grid) return;

    // ── Where a day begins ──────────────────────────────────────
    // Minutes east of UTC, the sign the cookie's reader expects
    // (getTimezoneOffset counts the other way).
    var tzMinutes = -new Date().getTimezoneOffset();
    document.cookie = 'ryokan_tz=' + tzMinutes + '; path=/; max-age=31536000; samesite=lax';

    // Asked once per load of the page: with cookies refused the
    // server would answer in UTC every time.
    var askedAgain = false;

    function cutElsewhere() {
        var days = grid.querySelector('.calendar-days');
        if (!days || askedAgain || !window.htmx) return false;
        if (parseInt(days.dataset.tz, 10) === tzMinutes) return false;
        askedAgain = true;
        // The grid is the request's source, so `HX-Target` names it,
        // which the handler looks at, and the request is in the queue
        // the toolbar's links use (`hx-sync` in nav.html and
        // views.html): a press on one replaces it. In a queue of its
        // own it answered after the press and put the old days back,
        // and in `document.body`'s, where it was, Back waited for it.
        grid.setAttribute('hx-sync', 'this:replace');
        window.htmx.ajax('GET', window.location.pathname + window.location.search, {
            source: grid,
            target: grid,
            swap: 'innerHTML',
        });
        return true;
    }

    // ── The time on each entry ──────────────────────────────────
    function fmtTime(unixTs) {
        try {
            return new Date(unixTs * 1000).toLocaleTimeString(undefined, {
                hour: 'numeric',
                minute: '2-digit',
            });
        } catch (_) {
            return '';
        }
    }

    function writeTimes() {
        grid.querySelectorAll('.calendar-entry-time[data-airing-at]').forEach(function (el) {
            var ts = parseInt(el.dataset.airingAt, 10);
            if (ts > 0) el.textContent = fmtTime(ts);
        });
    }

    // ── The series box ──────────────────────────────────────────
    // Matches any of a series' titles (the server puts them all in
    // `data-series-name`, lower case). A day left with no entry is
    // marked, which the list layout reads to leave the day out; in
    // the grid a day keeps its place.
    var box = document.getElementById('calendar-series-search');

    function applyFilter() {
        var query = box ? box.value.trim().toLowerCase() : '';
        grid.querySelectorAll('.calendar-cell').forEach(function (cell) {
            var entries = cell.querySelectorAll('.calendar-entry');
            var shown = 0;
            entries.forEach(function (entry) {
                var hit = !query || (entry.dataset.seriesName || '').indexOf(query) !== -1;
                entry.hidden = !hit;
                if (hit) shown++;
            });
            cell.classList.toggle('is-filtered', entries.length > 0 && shown === 0);
        });
    }

    if (box) box.addEventListener('input', applyFilter);

    // ── A grid that just arrived ────────────────────────────────
    function settle() {
        if (cutElsewhere()) return;
        writeTimes();
        applyFilter();
    }

    settle();
    new MutationObserver(settle).observe(grid, { childList: true });

    // ── The View menu ───────────────────────────────────────────
    // A pick from the menu takes the menu away with it: the handler
    // sends the toolbar's group again, closed, and the row that had
    // the focus is gone. The focus goes to the menu's new button, so
    // the keyboard is not left on nothing. Watched where the group is
    // replaced (its parent stays), since the grid's own swap can land
    // before the group's.
    var toolEnd = document.querySelector('.calendar-toolbar .page-toolbar-end');
    var pickedView = false;
    if (toolEnd) {
        toolEnd.addEventListener('click', function (ev) {
            var el = ev.target instanceof Element ? ev.target : null;
            if (el && el.closest('#calendar-views .dropdown-item')) pickedView = true;
        });
        new MutationObserver(function () {
            if (!pickedView) return;
            pickedView = false;
            var btn = document.getElementById('calendar-view-btn');
            if (btn) btn.focus();
        }).observe(toolEnd, { childList: true });
    }

    // ── The iCal dialog ─────────────────────────────────────────
    // The feed's address is written here, from the dialog's three
    // ticks and the picked key, the way Sonarr's dialog writes its
    // own. A key's plaintext is asked for once and kept while the
    // page is open, so a tick redraws the address at once.

    var icalBtn = document.getElementById('calendar-ical-btn');
    var modal = document.getElementById('calendar-subscribe-modal');
    var keyPicker = document.getElementById('calendar-subscribe-key');
    var urlInput = document.getElementById('calendar-subscribe-url');
    var copyBtn = document.getElementById('calendar-subscribe-copy-btn');
    var webcal = document.getElementById('calendar-subscribe-webcal');
    var unmonitoredBox = document.getElementById('calendar-ical-unmonitored');
    var premieresBox = document.getElementById('calendar-ical-premieres');
    var allDayBox = document.getElementById('calendar-ical-allday');
    var keyTexts = {};

    function feedPath(key) {
        var parts = [];
        // The feed holds every series unless told otherwise (Sonarr's
        // holds the monitored ones), so the unticked box is said in
        // the address and a ticked one needs nothing.
        if (!(unmonitoredBox && unmonitoredBox.checked)) parts.push('monitored=true');
        if (premieresBox && premieresBox.checked) parts.push('seriesPremieresOnly=true');
        if (allDayBox && allDayBox.checked) {
            // With the day's own offset: the server knows no zone, and
            // an all-day event has to land on the viewer's day.
            parts.push('allDayEvents=true');
            parts.push('tz=' + tzMinutes);
        }
        parts.push('apikey=' + encodeURIComponent(key));
        return '/api/calendar.ics?' + parts.join('&');
    }

    function drawFeed(note) {
        if (!keyPicker || !urlInput) return;
        var key = keyTexts[keyPicker.value];
        var ready = typeof key === 'string';
        urlInput.value = ready ? window.location.origin + feedPath(key) : (note || 'Loading...');
        if (copyBtn) copyBtn.disabled = !ready;
        if (webcal) {
            if (ready) {
                webcal.setAttribute('href', 'webcal://' + window.location.host + feedPath(key));
                webcal.removeAttribute('aria-disabled');
            } else {
                webcal.removeAttribute('href');
                webcal.setAttribute('aria-disabled', 'true');
            }
        }
    }

    function loadKey() {
        if (!keyPicker || !keyPicker.value) return;
        var keyId = keyPicker.value;
        drawFeed();
        if (typeof keyTexts[keyId] === 'string') return;
        fetch('/api/api-keys/' + keyId + '/reveal', { credentials: 'same-origin' })
            .then(function (r) {
                if (!r.ok) throw new Error('reveal failed');
                return r.json();
            })
            .then(function (data) {
                if (!data || !data.plaintext) throw new Error('no key');
                keyTexts[keyId] = data.plaintext;
                drawFeed();
            })
            .catch(function () {
                if (keyPicker.value === keyId) drawFeed('The key could not be read.');
            });
    }

    // Closing is the dialog controller's (base.js).
    if (icalBtn && modal) {
        icalBtn.addEventListener('click', function () {
            window.ryokanModal.open(modal, icalBtn);
            loadKey();
        });
    }
    if (keyPicker) keyPicker.addEventListener('change', loadKey);
    [unmonitoredBox, premieresBox, allDayBox].forEach(function (box) {
        if (box) box.addEventListener('change', function () { drawFeed(); });
    });
    if (urlInput) {
        urlInput.addEventListener('focus', function () { urlInput.select(); });
    }
    if (copyBtn && urlInput) {
        copyBtn.addEventListener('click', function () {
            window.ryokanCopy(urlInput.value, copyBtn);
        });
    }
})();
