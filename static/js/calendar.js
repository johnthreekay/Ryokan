// /calendar: the airing schedule as a week or a month.
//
// The server draws all of it (`handlers::calendar::page`), and the
// toolbar's links swap `#calendar-grid` plus the toolbar's changing
// groups. What is left for the browser:
//
//   1. Where a day begins: the server cuts days at the UTC offset in the
//      `ryokan_tz` cookie, which this script sets, and a grid cut at
//      another offset (first visit, clock change) is asked for again.
//   2. Each entry's time of day, in the browser's format.
//   3. The series filter box.
//   4. The iCal dialog's feed address, built from its options and the
//      picked key's plaintext (/api/api-keys/{id}/reveal).
//
// Everything binds to the page's own elements (the grid swap is watched
// by an observer on the grid), so nothing stays on `document` once the
// page is gone.

(function () {
    var grid = document.getElementById('calendar-grid');
    if (!grid) return;

    // ── Where a day begins ──────────────────────────────────────
    // Minutes east of UTC (getTimezoneOffset counts the other way).
    var tzMinutes = -new Date().getTimezoneOffset();
    document.cookie = 'ryokan_tz=' + tzMinutes + '; path=/; max-age=31536000; samesite=lax';

    // Asked once per load: with cookies refused the server would answer
    // in UTC every time.
    var askedAgain = false;

    function cutElsewhere() {
        var days = grid.querySelector('.calendar-days');
        if (!days || askedAgain || !window.htmx) return false;
        if (parseInt(days.dataset.tz, 10) === tzMinutes) return false;
        askedAgain = true;
        // The grid as the source makes `HX-Target` name it (the handler
        // reads it), and `this:replace` puts the request in the queue
        // the toolbar's links use (`hx-sync` in nav.html and views.html),
        // so a press replaces it. In its own queue it answered after the
        // press and put the old days back; in `document.body`'s, Back
        // waited for it.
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
    // Matches any of a series' titles (`data-series-name`, lower case).
    // A day left empty is marked so the list layout can drop it. In the
    // grid it keeps its place.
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
    // Picking a view replaces the toolbar group, and the focused row with
    // it: move focus to the new menu button. Watched on the group's parent
    // (it stays), since the grid's swap can land before the group's.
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
    // A key's plaintext is fetched once and kept while the page is open,
    // so a tick redraws the address at once.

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
        // holds the monitored ones), so only the unticked box is sent.
        if (!(unmonitoredBox && unmonitoredBox.checked)) parts.push('monitored=true');
        if (premieresBox && premieresBox.checked) parts.push('seriesPremieresOnly=true');
        if (allDayBox && allDayBox.checked) {
            // The server knows no zone, and an all-day event has to land
            // on the viewer's day.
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
