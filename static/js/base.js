// fetch wrapper, installed once.
//
// Session end: a script's request after the session ended gets 401 with
// `X-Ryokan-Session: ended` (`handlers::auth::login_required`) instead of
// a redirect, which fetch would follow and report as success. The page
// then goes to /login. The response is still returned, so the caller's
// error path runs first.
//
// Leaving the page: a full load cuts every open request (Firefox when the
// navigation starts, Chromium when the next page arrives), and both
// reject like a dead connection, so callers and `htmx:error` reported
// "failed" in a sticky toast the next page restored. A failure right
// after a navigation starts (`SUSPECT_MS`; Firefox cuts within a few ms)
// or after `pagehide` is held: dropped if the page goes, delivered once it
// is known to have stayed. A navigation can be abandoned (a download
// link, Stop, "Stay") with Firefox's requests cut anyway, and no event
// says so, so the page counts as staying `STAYED_MS` after it began. A
// caller's own abort is never held.
if (!window.__ryokanFetchSessionWrapped && typeof window.fetch === 'function') {
    window.__ryokanFetchSessionWrapped = true;
    const SUSPECT_MS = 1000;
    const STAYED_MS = 30000;
    // `until`: up to when a failure counts as the navigation's doing.
    const leaving = { until: 0, gone: false, held: [], timer: null };
    const stayed = function () {
        clearTimeout(leaving.timer);
        leaving.timer = null;
        leaving.until = 0;
        leaving.gone = false;
        leaving.held.splice(0).forEach(function (deliver) { deliver(); });
    };
    window.addEventListener('beforeunload', function () {
        leaving.until = Infinity;
        clearTimeout(leaving.timer);
        // Timers don't run while the browser's leave prompt is up, so
        // this fires when the navigation proceeds or is refused. Firefox
        // cuts the open requests right after.
        leaving.timer = setTimeout(function () {
            leaving.until = Date.now() + SUSPECT_MS;
            leaving.timer = setTimeout(stayed, STAYED_MS);
        }, 0);
    });
    window.addEventListener('pagehide', function () {
        leaving.gone = true;
        clearTimeout(leaving.timer);
        leaving.timer = null;
    });
    // Brought back from the browser's page cache: its requests are gone.
    window.addEventListener('pageshow', function (ev) {
        if (ev.persisted) stayed();
    });
    const nativeFetch = window.fetch.bind(window);
    window.fetch = function (input, init) {
        const signal = (init && init.signal) || (input && input.signal) || null;
        const unanswered = function (err) {
            // Not a cut connection: the caller's abort, or bad JSON.
            if ((signal && signal.aborted) || err instanceof SyntaxError) throw err;
            return new Promise(function (_, reject) {
                const deliver = function () { reject(err); };
                if (leaving.gone || Date.now() <= leaving.until) leaving.held.push(deliver);
                else deliver();
            });
        };
        return nativeFetch.apply(null, arguments).then(function (resp) {
            if (resp.status === 401 && resp.headers.get('X-Ryokan-Session') === 'ended'
                && !window.__ryokanSessionEnded) {
                window.__ryokanSessionEnded = true;
                setTimeout(function () { window.location.assign('/login'); }, 0);
            }
            ['text', 'json', 'blob', 'arrayBuffer', 'formData'].forEach(function (read) {
                const native = resp[read];
                resp[read] = function () { return native.apply(resp, arguments).catch(unanswered); };
            });
            return resp;
        }, unanswered);
    };
}

// This file is in the swapped body and re-runs on every boosted
// navigation, so a document keydown listener per run would pile up and
// hold old pages' nodes. Each kind is bound once and calls the newest
// run's handler.
function bindModalKeys(kind, handler) {
    const handlers = window.__ryokanModalKeyHandlers || (window.__ryokanModalKeyHandlers = {});
    const bound = kind in handlers;
    handlers[kind] = handler;
    if (bound) return;
    document.addEventListener('keydown', function (ev) {
        const current = window.__ryokanModalKeyHandlers[kind];
        if (current) current(ev);
    });
}

(function () {
    // In-app confirm(). Resolves to {ok, extras: {id: checked}}; any
    // dismissal is ok=false.
    let current = null;
    const modal = document.getElementById('ryokan-confirm-modal');
    const titleEl = document.getElementById('ryokan-confirm-title');
    const bodyEl = document.getElementById('ryokan-confirm-body');
    const extrasEl = document.getElementById('ryokan-confirm-extras');
    const yesBtn = document.getElementById('ryokan-confirm-yes');
    const noBtn = document.getElementById('ryokan-confirm-no');
    // Pages without the modal (fixtures, error pages) must not break the
    // rest of this file.
    if (!modal || !titleEl || !bodyEl || !extrasEl || !yesBtn || !noBtn) return;

    function collectExtras() {
        const out = {};
        if (!current || !current.extras) return out;
        for (const e of current.extras) {
            const cb = document.getElementById('ryokan-confirm-extra-' + e.id);
            if (cb) out[e.id] = cb.checked;
        }
        return out;
    }

    // A button records its answer and closes; the close event resolves,
    // with No when nothing was recorded (X, Escape, click outside).
    let answer = null;
    function settle() {
        if (!current) return;
        const resolve = current.resolve;
        const result = answer || {ok: false, extras: {}};
        current = null;
        answer = null;
        resolve(result);
    }
    function close(result) {
        if (!current) return;
        answer = result;
        if (!window.ryokanModal.close(modal)) settle();
    }
    modal.addEventListener('ryokan:modal-close', settle);

    yesBtn.addEventListener('click', function () {
        close({ok: true, extras: collectExtras()});
    });
    noBtn.addEventListener('click', function () { close({ok: false, extras: {}}); });
    // No key handler: Enter presses the focused button (No on open). A
    // document Enter-means-Yes handler would run before the focused
    // button's click and confirm with focus on No.

    window.ryokanConfirm = function (opts) {
        opts = opts || {};
        return new Promise(function (resolve) {
            // A new question answers an open one with No, so its
            // caller isn't left waiting forever.
            if (current) {
                const earlier = current.resolve;
                current = null;
                answer = null;
                earlier({ok: false, extras: {}});
            }
            current = {resolve: resolve, extras: opts.extras || []};
            titleEl.textContent = opts.title || 'Confirm';
            bodyEl.textContent = opts.body || 'Are you sure?';
            yesBtn.textContent = opts.yesLabel || 'Yes';
            noBtn.textContent = opts.noLabel || 'No';
            yesBtn.classList.toggle('btn-danger', !!opts.danger);
            yesBtn.classList.toggle('btn-primary', !opts.danger);
            // `checkbox-row` is forms.css's inline tick box recipe.
            extrasEl.innerHTML = '';
            for (const e of current.extras) {
                const label = document.createElement('label');
                label.className = 'checkbox-row';
                const cb = document.createElement('input');
                cb.type = 'checkbox';
                cb.id = 'ryokan-confirm-extra-' + e.id;
                cb.checked = !!e.default;
                label.appendChild(cb);
                label.appendChild(document.createTextNode(e.label || e.id));
                extrasEl.appendChild(label);
            }
            window.ryokanModal.open(modal);
            // Focus No so Enter doesn't confirm by surprise.
            setTimeout(function () { noBtn.focus(); }, 10);
        });
    };
})();

(function () {
    // In-app alert(). Resolves when the dialog closes, however.
    let current = null;
    const modal = document.getElementById('ryokan-alert-modal');
    const titleEl = document.getElementById('ryokan-alert-title');
    const bodyEl = document.getElementById('ryokan-alert-body');
    const okBtn = document.getElementById('ryokan-alert-ok');
    if (!modal || !titleEl || !bodyEl || !okBtn) return;

    function settle() {
        if (!current) return;
        const resolve = current.resolve;
        current = null;
        resolve();
    }
    function close() {
        if (!current) return;
        if (!window.ryokanModal.close(modal)) settle();
    }
    modal.addEventListener('ryokan:modal-close', settle);

    okBtn.addEventListener('click', close);
    // No key handler: OK has focus, so Enter presses it. A keydown
    // handler would close the dialog, focus would return to the opener,
    // and the same key press would then click the opener again.

    window.ryokanAlert = function (opts) {
        opts = opts || {};
        return new Promise(function (resolve) {
            current = {resolve: resolve};
            titleEl.textContent = opts.title || 'Notice';
            bodyEl.textContent = opts.body || '';
            okBtn.textContent = opts.okLabel || 'OK';
            window.ryokanModal.open(modal);
            setTimeout(function () { okBtn.focus(); }, 10);
        });
    };
})();

(function () {
    // In-app prompt(). Resolves to the string, or null if cancelled.
    // Optional validator: (value) => errorString | null.
    let current = null;
    const modal = document.getElementById('ryokan-prompt-modal');
    const titleEl = document.getElementById('ryokan-prompt-title');
    const bodyEl = document.getElementById('ryokan-prompt-body');
    const labelEl = document.getElementById('ryokan-prompt-label');
    const inputEl = document.getElementById('ryokan-prompt-input');
    const errorEl = document.getElementById('ryokan-prompt-error');
    const okBtn = document.getElementById('ryokan-prompt-ok');
    const cancelBtn = document.getElementById('ryokan-prompt-cancel');
    if (!modal || !titleEl || !bodyEl || !labelEl || !inputEl || !errorEl || !okBtn || !cancelBtn) return;

    // As for confirm: null when nothing was recorded.
    let answer = null;
    function settle() {
        if (!current) return;
        const resolve = current.resolve;
        const result = answer;
        current = null;
        answer = null;
        errorEl.style.display = 'none';
        errorEl.textContent = '';
        resolve(result);
    }
    function close(result) {
        if (!current) return;
        answer = result;
        if (!window.ryokanModal.close(modal)) settle();
    }
    modal.addEventListener('ryokan:modal-close', settle);

    function submit() {
        if (!current) return;
        const value = inputEl.value;
        if (current.validator) {
            const err = current.validator(value);
            if (err) {
                errorEl.textContent = err;
                errorEl.style.display = 'block';
                return;
            }
        }
        close(value);
    }

    okBtn.addEventListener('click', submit);
    cancelBtn.addEventListener('click', function () { close(null); });
    bindModalKeys('prompt', function (ev) {
        if (!current) return;
        if (ev.key === 'Enter' && ev.target === inputEl) {
            ev.preventDefault();
            submit();
        }
    });

    window.ryokanPrompt = function (opts) {
        opts = opts || {};
        return new Promise(function (resolve) {
            current = {resolve: resolve, validator: opts.validator || null};
            titleEl.textContent = opts.title || 'Enter value';
            if (opts.body) {
                bodyEl.textContent = opts.body;
                bodyEl.style.display = 'block';
            } else {
                bodyEl.textContent = '';
                bodyEl.style.display = 'none';
            }
            if (opts.label) {
                labelEl.textContent = opts.label;
                labelEl.style.display = 'block';
            } else {
                labelEl.textContent = '';
                labelEl.style.display = 'none';
            }
            inputEl.value = opts.defaultValue != null ? String(opts.defaultValue) : '';
            inputEl.placeholder = opts.placeholder || '';
            okBtn.textContent = opts.okLabel || 'OK';
            cancelBtn.textContent = opts.cancelLabel || 'Cancel';
            errorEl.style.display = 'none';
            errorEl.textContent = '';
            window.ryokanModal.open(modal);
            setTimeout(function () { inputEl.focus(); inputEl.select(); }, 10);
        });
    };
})();

(function () {
    // Toasts. window.ryokanToast({kind, title, body, category, duration,
    // sticky, busy, log, actions}); kind is info, success, warn or error.
    // Auto-dismiss after `duration` ms (default 4000; errors stay until
    // dismissed; 0 or `sticky: true` disables it), paused on hover.
    // `busy: true` shows a spinner until `update({busy: false})` or
    // `finalize()`. Each toast is also written to POST /api/logs/client
    // (System > Logs) under `category` (server default `system`) unless
    // `log: false`. Similar toasts share a pile (below), and a repeat of a
    // toast on screen bumps its count.
    //
    // Toasts follow the user across pages. The stack is in the swapped
    // body, so live toasts are kept on `window.__ryokanToastRuntime` and
    // re-appended to each new stack with timers, actions and progress
    // followers intact. A full load restores them from sessionStorage:
    // transient ones with their remaining time, progress toasts
    // re-attached to their job. Action buttons don't survive a full load.
    const STORAGE_KEY = 'ryokanLiveToasts';
    const KINDS = ['info', 'success', 'warn', 'error'];
    const runtime = window.__ryokanToastRuntime || (window.__ryokanToastRuntime = {
        live: [],
        restored: false,
    });
    // Piles by key (`pileKey`). On the runtime: they outlive a re-run.
    runtime.piles = runtime.piles || {};

    // Looked up each time: a saved reference goes stale after a swap.
    function getStack() {
        return document.getElementById('ryokan-toast-stack');
    }

    function persistToast(kind, category, title, body) {
        // A failed log write must never toast: that loops on an outage.
        try {
            fetch('/api/logs/client', {
                method: 'POST',
                headers: {'Content-Type': 'application/json'},
                body: JSON.stringify({
                    kind: kind,
                    category: category || null,
                    title: title || '',
                    body: body || '',
                }),
                credentials: 'same-origin',
                keepalive: true,
            }).catch(function (err) {
                console.warn('[ryokanToast] log persist failed:', err);
            });
        } catch (err) {
            console.warn('[ryokanToast] log persist threw:', err);
        }
    }

    // Saves the live set to sessionStorage (per tab) on every change, so
    // a reload at any moment restores it.
    function save() {
        try {
            const records = [];
            runtime.live.forEach(function (e) {
                if (e.dismissed) return;
                records.push({
                    id: e.id,
                    kind: e.kind,
                    title: e.titleEl.textContent,
                    body: e.bodyEl.textContent,
                    category: e.category || null,
                    sticky: e.sticky,
                    busy: e.busy,
                    times: e.times,
                    // Armed: absolute deadline. Paused (hovered): what
                    // is left. Sticky: neither.
                    expiresAt: !e.sticky && e.timer ? e.timerStart + e.remaining : null,
                    remaining: !e.sticky && !e.timer ? e.remaining : null,
                    progressId: e.progressId || null,
                });
            });
            if (records.length) {
                sessionStorage.setItem(STORAGE_KEY, JSON.stringify(records));
            } else {
                sessionStorage.removeItem(STORAGE_KEY);
            }
        } catch (_) {
            // Storage unavailable: toasts just won't survive a reload.
        }
    }

    function forget(entry) {
        const i = runtime.live.indexOf(entry);
        if (i >= 0) runtime.live.splice(i, 1);
        save();
    }

    // ── The stack's room ─────────────────────────────────────────
    // The stack never covers anything. Docked in the sidebar, its room is
    // what is left under the last entry, and the sidebar ends where the
    // stack begins (`--toast-area`, topbar.css). If that is less than
    // `TOAST_FLOOR` (two short cards) or the tallest card up to half the
    // window, the stack takes that much anyway and the entries scroll.
    // Floating, the stylesheet sizes it, hung under the page toolbar's
    // current height (`--toolbar-now`, modals.css; a phone toolbar can
    // wrap). Overflow scrolls, newest in view.
    const TOAST_FLOOR = 150;

    function isDocked() {
        return !!(window.matchMedia && window.matchMedia('(min-width: 901px)').matches);
    }

    function stackLimit(stack) {
        const nav = isDocked() ? document.getElementById('app-sidebar') : null;
        if (!nav) {
            stack.style.maxHeight = '';
            const bar = document.querySelector('.page-toolbar');
            if (bar && bar.offsetHeight) stack.style.setProperty('--toolbar-now', bar.offsetHeight + 'px');
            else stack.style.removeProperty('--toolbar-now');
            return;
        }
        // Where the entries end from the sidebar's top, scroll included.
        let last = nav.lastElementChild;
        while (last && !last.offsetHeight) last = last.previousElementSibling;
        const top = nav.getBoundingClientRect().top;
        const end = last ? last.getBoundingClientRect().bottom - top + nav.scrollTop : 0;
        const under = parseFloat(getComputedStyle(nav).paddingBottom) || 0;
        const box = getComputedStyle(stack);
        let card = 0;
        stack.querySelectorAll('.ryokan-toast').forEach(function (el) { card = Math.max(card, el.offsetHeight); });
        const whole = Math.ceil(card + parseFloat(box.paddingTop) + parseFloat(box.paddingBottom)
            + parseFloat(box.borderTopWidth));
        const limit = Math.max(
            Math.floor(window.innerHeight - top - end - under),
            TOAST_FLOOR,
            Math.min(whole, Math.floor(window.innerHeight / 2))
        );
        stack.style.maxHeight = limit + 'px';
    }

    // Give the stack its room, and end the sidebar where it begins.
    function sizeStack() {
        const stack = getStack();
        if (!stack) return;
        // No toast: give the sidebar its height back without reading
        // layout (this runs on every swap; a page can be 60,000 elements).
        if (!stack.querySelector('.ryokan-toast')) {
            setToastArea(0);
            if (stack.classList.contains('is-cut')) stack.classList.remove('is-cut');
            return;
        }
        stackLimit(stack);
        // Scrollbar room is always reserved out of the margin
        // (modals.css), so a bar appearing mid-animation doesn't narrow
        // the cards. Measured on the stack itself: a probe box reported 0
        // where the stack kept 10px.
        const box = getComputedStyle(stack);
        const kept = stack.offsetWidth - stack.clientWidth
            - (parseFloat(box.borderLeftWidth) || 0) - (parseFloat(box.borderRightWidth) || 0);
        stack.style.setProperty('--toast-bar', Math.max(0, kept) + 'px');
        const docked = isDocked();
        setToastArea(docked ? stack.offsetHeight : 0);
        // A rule over the stack while its toasts or the sidebar's entries
        // are cut off. While held (`togglePile`) it keeps its rule.
        if (stack.classList.contains('is-holding')) return;
        const nav = docked ? document.getElementById('app-sidebar') : null;
        stack.classList.toggle('is-cut', stack.scrollHeight > stack.clientHeight + 1
            || !!(nav && nav.scrollHeight > nav.clientHeight + 1));
    }
    // `--toast-area` (topbar.css), set on the sidebar (its only reader)
    // and only on change: on `<html>` it restyles the whole document.
    function setToastArea(px) {
        const nav = document.getElementById('app-sidebar');
        if (!nav) return;
        const had = nav.style.getPropertyValue('--toast-area');
        if (had === px + 'px' || (!px && !had)) return;
        nav.style.setProperty('--toast-area', px + 'px');
    }

    // htmx runs the per-swap hooks once per processed element (18 times
    // for one series page), so size at most once a frame.
    function sizeStackSoon() {
        if (runtime.sizeQueued) return;
        runtime.sizeQueued = true;
        requestAnimationFrame(function () {
            runtime.sizeQueued = false;
            window.__ryokanSizeToasts();
        });
    }

    // The watchers below outlive this run and call the newest run's.
    window.__ryokanSizeToasts = sizeStack;
    if (!runtime.watching) {
        runtime.watching = true;
        window.addEventListener('resize', function () { window.__ryokanSizeToasts(); });
        if (typeof ResizeObserver === 'function') {
            runtime.observer = new ResizeObserver(function () { window.__ryokanSizeToasts(); });
        }
    }

    // `instant` skips the leaving animation (for a toast replaced by its
    // successor). Returns whether one was on screen.
    function dismiss(entry, instant) {
        if (!entry || entry.dismissed) return false;
        entry.dismissed = true;
        if (entry.timer) { clearTimeout(entry.timer); entry.timer = null; }
        forget(entry);
        const pile = entry.pile;
        if (instant) {
            if (entry.el.parentNode) entry.el.parentNode.removeChild(entry.el);
            syncPile(pile);
            sizeStack();
            return true;
        }
        entry.el.classList.add('ryokan-toast-leaving');
        syncPile(pile);
        setTimeout(function () {
            if (entry.el.parentNode) entry.el.parentNode.removeChild(entry.el);
            syncPile(pile);
            sizeStack();
        }, 200);
        return true;
    }

    // ── Piles ────────────────────────────────────────────────────
    // Similar toasts form one pile: the newest card, the edges of up to
    // two older ones under it (CSS, from `data-count`), and a count. A
    // press on the card or count opens or closes it; X on a closed pile
    // dismisses all of it.
    //
    // Only plain reports pile: info or success, no actions, no job, keyed
    // by category. Errors and warnings never hide under another card.
    function pileKey(entry) {
        if (entry.sticky || entry.busy || entry.progressId || entry.hasActions) return null;
        if (entry.kind !== 'info' && entry.kind !== 'success') return null;
        return entry.category || 'general';
    }

    // The count by the title: on a pile's top card, the pile's total (a
    // button that opens it); elsewhere, how many times it was shown.
    function paintCount(entry, n, opensPile, open) {
        const b = entry.countEl;
        // A toast from an older script (tab open over an upgrade) has none.
        if (!b) return;
        b.hidden = !(n > 1);
        b.textContent = String(n);
        b.disabled = !opensPile;
        if (opensPile) {
            b.setAttribute('aria-expanded', open ? 'true' : 'false');
            b.title = open ? 'Show the newest only' : 'Show all ' + n;
            b.setAttribute('aria-label', n + ' notifications. ' + b.title);
        } else {
            b.removeAttribute('aria-expanded');
            b.title = 'Shown ' + n + ' times';
            b.setAttribute('aria-label', b.title);
        }
        paintTitleRow(entry);
    }

    // The title row shows for a title or a count.
    function paintTitleRow(entry) {
        const shown = !!entry.titleEl.textContent || !!(entry.countEl && !entry.countEl.hidden);
        entry.titleRow.style.display = shown ? '' : 'none';
    }

    // Redraws a pile. An empty one goes once its last card has left.
    function syncPile(pile) {
        if (!pile) return;
        pile.members = pile.members.filter(function (e) { return !e.dismissed; });
        const n = pile.members.length;
        if (!n) {
            if (!pile.el.children.length) {
                if (pile.el.parentNode) pile.el.parentNode.removeChild(pile.el);
                if (runtime.piles[pile.key] === pile) delete runtime.piles[pile.key];
            }
            return;
        }
        if (n < 2) pile.open = false;
        pile.el.classList.toggle('is-open', pile.open);
        pile.el.dataset.count = String(Math.min(n, 3));
        const top = pile.members[n - 1];
        let total = 0;
        pile.members.forEach(function (e) { total += e.times; });
        pile.members.forEach(function (e) {
            const onTop = e === top;
            e.el.classList.toggle('is-under', !onTop);
            paintCount(e, onTop && n > 1 ? total : e.times, onTop && n > 1, pile.open);
        });
    }

    // Places a toast as the newest: on its pile (which moves to the
    // newest place) or straight into the stack.
    function place(entry) {
        const stack = getStack();
        const key = pileKey(entry);
        const was = entry.pile;
        if (was && was.key !== key) {
            entry.pile = null;
            was.members = was.members.filter(function (e) { return e !== entry; });
        }
        // Order stamp, for rebuilding the stack (`carryOver`).
        runtime.placed = (runtime.placed || 0) + 1;
        if (!key) {
            entry.el.dataset.placed = String(runtime.placed);
            if (stack) stack.appendChild(entry.el);
            entry.el.classList.remove('is-under');
            paintCount(entry, entry.times, false, false);
            syncPile(was);
        } else {
            let pile = runtime.piles[key];
            if (!pile) {
                pile = runtime.piles[key] = {key: key, el: document.createElement('div'), members: [], open: false};
                pile.el.className = 'ryokan-toast-pile';
                pile.el.dataset.pile = key;
            }
            pile.members = pile.members.filter(function (e) { return e !== entry; });
            pile.members.push(entry);
            entry.pile = pile;
            pile.el.appendChild(entry.el);
            pile.el.dataset.placed = String(runtime.placed);
            if (stack) stack.appendChild(pile.el);
            if (was && was !== pile) syncPile(was);
            syncPile(pile);
        }
        sizeStack();
        // The newest is lowest; scroll to it.
        if (stack) stack.scrollTop = stack.scrollHeight;
    }

    // A toast and the ones piled with it.
    function mates(entry) {
        return entry.pile ? entry.pile.members.slice() : [entry];
    }

    function togglePile(pile) {
        if (!pile || pile.members.length < 2) return;
        const stack = getStack();
        // Where every card is drawn now (possibly mid-animation), so the
        // cards turn round from there.
        const before = stack && motionAllowed() ? cardRects(stack) : null;
        if (stack) stopPileMotion(stack);
        // Release the previous press's hold; this one re-holds if needed.
        if (stack && stack.classList.contains('is-holding')) {
            runtime.holding = (runtime.holding || 0) + 1;
            stack.style.minHeight = '';
            stack.classList.remove('is-holding');
        }
        // The pressed card's position, kept in a scrolling stack (below).
        const card = pile.members[pile.members.length - 1].el;
        const stood = card.getBoundingClientRect().top;
        // Unrounded: a rounded hold height shifts the edge.
        const tall = stack ? stack.getBoundingClientRect().height : 0;
        pile.el.classList.remove('is-closing');
        pile.open = !pile.open;
        // Opened to be read: give each at least 6 s.
        if (pile.open) {
            pile.members.forEach(function (e) {
                if (e.sticky || e.dismissed) return;
                const left = e.timer ? e.remaining - (Date.now() - e.timerStart) : e.remaining;
                if (e.timer) { clearTimeout(e.timer); e.timer = null; }
                e.remaining = Math.max(left, 6000);
                armTimer(e);
            });
        }
        syncPile(pile);
        // A stack that got shorter is held at its old height until the
        // cards finish moving: they are still drawn where they stood, and
        // must be clipped at the old edge, not slide across the sidebar.
        let held = 0;
        if (stack && before && stack.getBoundingClientRect().height < tall - 0.5) {
            runtime.holding = (runtime.holding || 0) + 1;
            held = runtime.holding;
            stack.style.minHeight = tall + 'px';
            stack.classList.add('is-holding');
        }
        sizeStack();
        // Keep the pressed card in place by scrolling the stack.
        if (stack) stack.scrollTop += card.getBoundingClientRect().top - stood;
        const played = before ? playPileMotion(stack, pile, before) : [];
        if (!held) return;
        Promise.all(played.map(function (a) { return a.finished.catch(function () {}); })).then(function () {
            // Pressed again meanwhile: that press owns the hold.
            if (runtime.holding !== held) return;
            const now = getStack();
            if (now) {
                now.style.minHeight = '';
                now.classList.remove('is-holding');
            }
            sizeStack();
        });
    }

    // ── A pile opening and closing ───────────────────────────────
    // The final layout is applied at once (`syncPile`), then cards are
    // animated from where they stood (FLIP). Nothing moves under
    // prefers-reduced-motion.
    //
    // Closed, the edges are two CSS strips. In motion each under-card
    // stands in for its strip: opening, it starts as the strip and grows
    // into place; closing, it ends as the strip and the CSS strips take
    // over. So no frame has nothing behind the top card, and no card is
    // see-through (cross-fading blinked at each end).
    //
    // Everything shares one duration and curve so nothing overtakes
    // anything. The curve starts gently: at full speed a card visibly
    // jumped 60px on the first frame.
    const PILE_MOTION = 'ryokan-pile';
    // Strip geometry (modals.css): each shows 5px past the one before
    // and is 6px narrower on each side.
    const EDGE_STEP = 5;
    const EDGE_INSET = 6;

    function motionAllowed() {
        return typeof Element.prototype.animate === 'function'
            && !(window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
    }

    function cardRects(stack) {
        const rects = new Map();
        stack.querySelectorAll('.ryokan-toast').forEach(function (el) {
            const r = el.getBoundingClientRect();
            if (r.width && r.height) rects.set(el, r);
        });
        return rects;
    }

    function stopPileMotion(stack) {
        stack.querySelectorAll('.ryokan-toast').forEach(function (el) {
            if (!el.getAnimations) return;
            el.getAnimations().forEach(function (a) { if (a.id === PILE_MOTION) a.cancel(); });
        });
    }

    // The transform that makes a card laid out at `now` look like the
    // strip at `depth` (1 nearest) behind the top card at `front`.
    function asEdge(now, front, depth, below) {
        const level = Math.min(depth, 2);
        const sx = Math.max(now.width - 2 * EDGE_INSET * level, 1) / now.width;
        const sy = Math.min(1, front.height / now.height);
        const tall = now.height * sy;
        const cy = below
            ? front.bottom + EDGE_STEP * level - tall / 2
            : front.top - EDGE_STEP * level + tall / 2;
        const dx = (front.left + front.width / 2) - (now.left + now.width / 2);
        const dy = cy - (now.top + now.height / 2);
        return 'translate(' + dx + 'px, ' + dy + 'px) scale(' + sx + ', ' + sy + ')';
    }

    function playPileMotion(stack, pile, before) {
        const top = pile.members[pile.members.length - 1];
        const under = pile.members.slice(0, -1);
        const home = before.get(top.el);
        if (!home) return [];
        const opening = pile.open;
        // Edges are under the card where the pile opens downward, over
        // it in the sidebar.
        const below = getComputedStyle(pile.el).flexDirection === 'column-reverse';
        const shift = function (was, now) {
            return 'translate(' + (was.left - now.left) + 'px, ' + (was.top - now.top) + 'px) scale(1, 1)';
        };
        const still = 'translate(0px, 0px) scale(1, 1)';
        const clock = opening
            ? {duration: 320, easing: 'cubic-bezier(0.3, 0.2, 0.2, 1)', id: PILE_MOTION}
            : {duration: 260, easing: 'cubic-bezier(0.4, 0, 0.2, 1)', id: PILE_MOTION};
        // Closing: the under-cards are out of the layout, so `is-closing`
        // keeps them drawn until they reach the edges.
        if (!opening) pile.el.classList.add('is-closing');
        // Read before starting anything: a moving card reports where it
        // is drawn.
        const after = cardRects(stack);
        const played = [];
        // Everything else that moved glides to its new place.
        stack.querySelectorAll('.ryokan-toast').forEach(function (el) {
            if (under.some(function (e) { return e.el === el; })) return;
            const was = before.get(el);
            const now = after.get(el);
            if (!was || !now) return;
            if (Math.abs(was.left - now.left) < 0.5 && Math.abs(was.top - now.top) < 0.5) return;
            played.push(el.animate([{transform: shift(was, now)}, {transform: still}], clock));
        });
        pile.motion = (pile.motion || 0) + 1;
        const turn = pile.motion;
        // Nearest first: it is the first strip.
        const nearest = under.slice().reverse();
        if (opening) {
            const front = home;
            nearest.forEach(function (e, i) {
                const now = after.get(e.el);
                if (!now) return;
                // Reversed mid-flight: continue from where it is.
                const was = before.get(e.el);
                const from = was ? shift(was, now) : asEdge(now, front, i + 1, below);
                played.push(e.el.animate([{transform: from}, {transform: still}], clock));
            });
        } else {
            const front = after.get(top.el);
            const going = [];
            nearest.forEach(function (e, i) {
                const was = before.get(e.el);
                const now = after.get(e.el);
                if (!was || !now || !front) return;
                going.push(e.el.animate(
                    [{transform: shift(was, now)}, {transform: asEdge(now, front, i + 1, below)}],
                    {duration: clock.duration, easing: clock.easing, fill: 'forwards', id: PILE_MOTION},
                ));
            });
            Promise.all(going.map(function (a) { return a.finished.catch(function () {}); })).then(function () {
                // Pressed again meanwhile: that press took over.
                if (pile.motion !== turn) return;
                pile.el.classList.remove('is-closing');
                going.forEach(function (a) { a.cancel(); });
            });
            going.forEach(function (a) { played.push(a); });
        }
        return played;
    }

    // The X: one card, or the whole of a closed pile.
    function closeFrom(entry) {
        const pile = entry.pile;
        if (!pile || pile.open || pile.members.length < 2) {
            dismiss(entry);
            return;
        }
        pile.members.slice().forEach(function (e) { dismiss(e, e !== entry); });
    }

    // The toast on screen that says exactly this, if any. Jobs and
    // toasts with actions never repeat.
    function findRepeat(kind, opts, hasActions) {
        if (opts.busy || opts.progressId || hasActions) return null;
        const title = opts.title || '';
        const body = opts.body || '';
        if (!title && !body) return null;
        const category = opts.category || null;
        for (let i = runtime.live.length - 1; i >= 0; i--) {
            const e = runtime.live[i];
            if (e.dismissed || e.busy || e.progressId || e.hasActions) continue;
            if (e.kind === kind && (e.category || null) === category
                && e.titleEl.textContent === title && e.bodyEl.textContent === body) return e;
        }
        return null;
    }

    function setKind(entry, kind) {
        if (KINDS.indexOf(kind) < 0) return;
        KINDS.forEach(function (k) { entry.el.classList.remove('ryokan-toast-' + k); });
        entry.el.classList.add('ryokan-toast-' + kind);
        entry.el.setAttribute('role', kind === 'error' || kind === 'warn' ? 'alert' : 'status');
        entry.kind = kind;
    }

    function setBusy(entry, busy) {
        entry.busy = !!busy;
        entry.spinner.style.display = entry.busy ? '' : 'none';
        entry.el.classList.toggle('is-busy', entry.busy);
    }

    function applyPatch(entry, patch) {
        patch = patch || {};
        if (patch.kind) setKind(entry, patch.kind);
        if (patch.title != null) {
            entry.titleEl.textContent = patch.title;
            paintTitleRow(entry);
        }
        if (patch.body != null) {
            entry.bodyEl.textContent = patch.body;
            entry.bodyEl.style.display = patch.body ? '' : 'none';
        }
        if (patch.busy != null) setBusy(entry, patch.busy);
        save();
    }

    function armTimer(entry) {
        if (entry.sticky || entry.dismissed || entry.timer) return;
        entry.timerStart = Date.now();
        entry.timer = setTimeout(function () { dismiss(entry); }, Math.max(entry.remaining, 0));
        save();
    }

    function pauseTimer(entry) {
        if (!entry.timer) return;
        clearTimeout(entry.timer);
        entry.timer = null;
        // Keep some time left, or the toast would never re-arm.
        entry.remaining = Math.max(entry.remaining - (Date.now() - entry.timerStart), 250);
        save();
    }

    function newId() {
        return 't_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 8);
    }

    window.ryokanToast = function (opts) {
        opts = opts || {};
        const kind = KINDS.indexOf(opts.kind) >= 0 ? opts.kind : 'info';
        // Sticky: no auto-dismiss (live job state, until `finalize()`).
        // Errors are sticky by default; a "Grab failed" gone after 4 s is
        // easy to miss. `duration <= 0` makes any kind sticky.
        const sticky = !!opts.sticky
            || (opts.duration != null ? !(Number(opts.duration) > 0) : kind === 'error');
        const duration = sticky ? 0 : (opts.duration != null ? Number(opts.duration) : 4000);

        if (opts.log !== false) {
            persistToast(kind, opts.category, opts.title, opts.body);
        }

        // `opts.action` or `opts.actions: [...]`, e.g. Undo.
        const actionList = (Array.isArray(opts.actions) ? opts.actions : (opts.action ? [opts.action] : []))
            .filter(function (a) { return a && a.label; });

        // A repeat: the toast on screen counts it, restarts its time and
        // comes to the front. (Each showing is still logged above.)
        const again = findRepeat(kind, opts, actionList.length > 0);
        if (again) {
            again.times = (again.times || 1) + (Number(opts.times) > 0 ? Number(opts.times) : 1);
            if (again.timer) { clearTimeout(again.timer); again.timer = null; }
            again.sticky = again.sticky || sticky;
            again.remaining = duration;
            place(again);
            // Remove the pulse class after it plays: a re-inserted
            // element replays any animation it still carries, so it
            // would pulse on every navigation.
            again.el.classList.remove('ryokan-toast-again');
            void again.el.offsetWidth;
            again.el.classList.add('ryokan-toast-again');
            clearTimeout(again.againTimer);
            again.againTimer = setTimeout(function () {
                again.el.classList.remove('ryokan-toast-again');
            }, 650);
            armTimer(again);
            save();
            return handleFor(again);
        }

        const toast = document.createElement('div');
        toast.className = 'ryokan-toast ryokan-toast-' + kind;
        // Enter animation once: the class is removed after it plays so
        // re-insertion (`carryOver`) doesn't replay it. A toast restored
        // after a full load gets none.
        if (!opts.restored) {
            toast.classList.add('ryokan-toast-entering');
            setTimeout(function () { toast.classList.remove('ryokan-toast-entering'); }, 260);
        }
        toast.setAttribute('role', kind === 'error' || kind === 'warn' ? 'alert' : 'status');

        // The kind's icon (CSS), and the spinner that replaces it while
        // busy.
        const accent = document.createElement('span');
        accent.className = 'ryokan-toast-accent';
        accent.setAttribute('aria-hidden', 'true');
        toast.appendChild(accent);
        const spinner = document.createElement('span');
        spinner.className = 'ryokan-toast-spinner';
        spinner.setAttribute('aria-hidden', 'true');
        toast.appendChild(spinner);

        const content = document.createElement('div');
        content.className = 'ryokan-toast-content';
        const titleRow = document.createElement('div');
        titleRow.className = 'ryokan-toast-title-row';
        const titleEl = document.createElement('div');
        titleEl.className = 'ryokan-toast-title';
        titleEl.textContent = opts.title || '';
        titleRow.appendChild(titleEl);
        // The count (`paintCount`), hidden at one.
        const countEl = document.createElement('button');
        countEl.type = 'button';
        countEl.className = 'ryokan-toast-count';
        countEl.hidden = true;
        countEl.disabled = true;
        titleRow.appendChild(countEl);
        if (!opts.title) titleRow.style.display = 'none';
        content.appendChild(titleRow);
        const bodyEl = document.createElement('div');
        bodyEl.className = 'ryokan-toast-body';
        bodyEl.textContent = opts.body || '';
        if (!opts.body) bodyEl.style.display = 'none';
        content.appendChild(bodyEl);

        const entry = {
            id: opts.id || newId(),
            el: toast,
            titleRow: titleRow,
            titleEl: titleEl,
            bodyEl: bodyEl,
            countEl: countEl,
            spinner: spinner,
            kind: kind,
            category: opts.category || null,
            sticky: sticky,
            busy: false,
            remaining: duration,
            timerStart: 0,
            timer: null,
            dismissed: false,
            progressId: opts.progressId || null,
            times: Number(opts.times) > 0 ? Number(opts.times) : 1,
            hasActions: actionList.length > 0,
            pile: null,
        };
        setBusy(entry, opts.busy);

        // Each button removes itself on click so it can't fire twice, and
        // its handler gets {dismiss, update}.
        if (actionList.length) {
            const actionsEl = document.createElement('div');
            actionsEl.className = 'ryokan-toast-actions';
            actionList.forEach(function (a) {
                const b = document.createElement('button');
                b.type = 'button';
                b.className = 'btn btn-sm ' + (a.primary ? 'btn-primary' : 'btn-secondary');
                b.textContent = a.label;
                b.addEventListener('click', function () {
                    b.remove();
                    if (!actionsEl.children.length) actionsEl.remove();
                    if (typeof a.onClick !== 'function') return;
                    a.onClick({
                        dismiss: function () { dismiss(entry); },
                        update: function (patch) { applyPatch(entry, patch); },
                    });
                });
                actionsEl.appendChild(b);
            });
            content.appendChild(actionsEl);
        }
        toast.appendChild(content);

        const close = document.createElement('button');
        close.type = 'button';
        close.className = 'ryokan-toast-close';
        close.setAttribute('aria-label', 'Dismiss');
        close.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>';
        close.addEventListener('click', function () { closeFrom(entry); });
        toast.appendChild(close);

        runtime.live.push(entry);
        place(entry);

        // A press on a pile's card or its count toggles the pile; the X
        // and action buttons don't.
        toast.addEventListener('click', function (ev) {
            const pressed = ev.target.closest('button, a');
            if (pressed && pressed !== countEl) return;
            togglePile(entry.pile);
        });
        // Hover pauses the card and its pile-mates, whose expiry would
        // change the count and edges while it is read.
        toast.addEventListener('mouseenter', function () { mates(entry).forEach(pauseTimer); });
        toast.addEventListener('mouseleave', function () { mates(entry).forEach(armTimer); });
        armTimer(entry);
        save();

        return handleFor(entry);
    };

    // What a caller holds of a toast.
    function handleFor(entry) {
        return {
            dismiss: function (instant) { return dismiss(entry, instant === true); },
            // Repaints in place without re-arming the timer: a sticky
            // toast stays sticky until `finalize()`.
            update: function (patch) { applyPatch(entry, patch); },
            // Ends a sticky toast: auto-dismiss after `duration` ms
            // (default 4000 for success/info; warn/error stay), spinner
            // off, and the final state logged once.
            finalize: function (final) {
                final = final || {};
                applyPatch(entry, {kind: final.kind, title: final.title, body: final.body, busy: false});
                entry.progressId = null;
                if (final.log !== false) {
                    persistToast(entry.kind, entry.category, entry.titleEl.textContent, entry.bodyEl.textContent);
                }
                const finalDuration = final.duration != null
                    ? Number(final.duration)
                    : (entry.kind === 'error' || entry.kind === 'warn' ? 0 : 4000);
                if (entry.timer) { clearTimeout(entry.timer); entry.timer = null; }
                entry.sticky = finalDuration <= 0;
                entry.remaining = finalDuration;
                // Now a plain report: it may join its category's pile.
                if (!entry.dismissed && pileKey(entry) !== (entry.pile ? entry.pile.key : null)) {
                    place(entry);
                }
                armTimer(entry);
                save();
            },
        };
    }

    // After a boosted swap, put every live toast into the new stack with
    // timers and followers untouched. Runs now and on every htmx.onLoad,
    // so it doesn't depend on script order.
    function carryOver() {
        const stack = getStack();
        if (!stack) return;
        // Toasts and piles go back in their placed order (not creation
        // order, once a pile has moved to the front).
        const nodes = [];
        runtime.live.forEach(function (e) {
            if (e.dismissed) return;
            const node = e.pile ? e.pile.el : e.el;
            if (node.parentNode === stack || nodes.indexOf(node) >= 0) return;
            // No entry or pulse animation on re-insertion.
            e.el.classList.remove('ryokan-toast-entering', 'ryokan-toast-again');
            nodes.push(node);
        });
        nodes.sort(function (a, b) {
            return (Number(a.dataset.placed) || 0) - (Number(b.dataset.placed) || 0);
        });
        nodes.forEach(function (node) { stack.appendChild(node); });
        if (runtime.observer && runtime.observed !== stack) {
            runtime.observer.disconnect();
            runtime.observer.observe(stack);
            runtime.observed = stack;
        }
        sizeStackSoon();
    }
    carryOver();
    if (!runtime.onLoadBound && window.htmx && typeof window.htmx.onLoad === 'function') {
        runtime.onLoadBound = true;
        window.htmx.onLoad(function () { carryOver(); });
    }

    // Full page load: rebuild the live set from sessionStorage. Called
    // once per document from further down, after `ryokanProgressToast`
    // exists (progress toasts re-attach through it).
    window.__ryokanRestoreToasts = function () {
        if (runtime.restored) return;
        runtime.restored = true;
        let records = [];
        try {
            records = JSON.parse(sessionStorage.getItem(STORAGE_KEY) || '[]');
        } catch (_) {
            records = [];
        }
        try { sessionStorage.removeItem(STORAGE_KEY); } catch (_) {}
        if (!Array.isArray(records)) return;
        const now = Date.now();
        records.forEach(function (r) {
            if (!r || typeof r !== 'object' || !r.id) return;
            if (runtime.live.some(function (e) { return e.id === r.id; })) return;
            let duration = 0;
            if (!r.sticky) {
                duration = r.remaining != null ? Number(r.remaining) : Number(r.expiresAt) - now;
                if (!(duration > 0)) return;
            }
            const base = {
                id: r.id,
                kind: r.kind,
                title: r.title || '',
                body: r.body || '',
                category: r.category || undefined,
                times: r.times,
                log: false,
                restored: true,
            };
            if (r.sticky && r.progressId && window.ryokanProgressToast) {
                base.progressId = r.progressId;
                window.ryokanProgressToast(base);
            } else if (r.sticky && r.busy) {
                // A spinner waiting on a request of the old page: nothing
                // would ever end it. The server finishes the work anyway.
                return;
            } else {
                base.sticky = !!r.sticky;
                base.duration = duration;
                base.busy = !!r.busy;
                window.ryokanToast(base);
            }
        });
    };
})();

(function () {
    // ryokanQueueToast({...}): use instead of ryokanToast right before a
    // reload or `location.href = ...`. The toast is stored in
    // sessionStorage (this tab only) and shown on the next page load.
    const KEY = 'ryokanPendingToast';

    window.ryokanQueueToast = function (opts) {
        if (!opts || typeof opts !== 'object') return;
        try {
            sessionStorage.setItem(KEY, JSON.stringify(opts));
        } catch (_) {
            // No storage: show it now, briefly, before the reload.
            if (window.ryokanToast) window.ryokanToast(opts);
        }
    };

    // Reports a run a button started and reloads to show its results. A
    // run can take minutes and outlive a boosted navigation, so the reload
    // is only for a button whose page is still showing: elsewhere it would
    // drop whatever was typed there.
    window.ryokanReportAndReload = function (btn, toast) {
        if (!btn.isConnected) {
            window.ryokanToast(toast);
            return;
        }
        window.ryokanQueueToast(toast);
        window.location.reload();
    };

    try {
        const raw = sessionStorage.getItem(KEY);
        if (raw) {
            sessionStorage.removeItem(KEY);
            const opts = JSON.parse(raw);
            if (opts && typeof opts === 'object' && window.ryokanToast) {
                window.ryokanToast(opts);
            }
        }
    } catch (_) {
        // Drop a malformed entry so it can't fail on every load.
        try { sessionStorage.removeItem(KEY); } catch (_) {}
    }
})();

// A reverse proxy stopped waiting for the answer (504, or Cloudflare's 524).
// A delete or a restore goes on in Ryokan all the same, so its caller says
// that and not that it failed.
window.ryokanProxyTimeout = function (response) {
    return response.status === 504 || response.status === 524;
};

// Sticky progress toast backed by /api/progress/{id}. The caller mints a
// `progressId`, passes it to the trigger endpoint, and hands it here; the
// toast follows the job's events to its terminal state.
//
// Usage:
//     const id = ryokanNewProgressId();
//     const toast = ryokanProgressToast({
//         progressId: id,
//         title: 'Searching…',
//         category: 'auto_search',
//     });
//     fetch('/api/series/123/auto-search?progress_id=' + id, {method: 'POST'})
//         .then(r => r.json())
//         .catch(e => toast.finalize({kind: 'error', title: 'Failed', body: String(e)}));
//     // The toast follows stage events and closes on the terminal one.
window.ryokanNewProgressId = function () {
    return 'p_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 10);
};

window.ryokanProgressToast = function (opts) {
    opts = opts || {};
    if (!opts.progressId) throw new Error('ryokanProgressToast requires opts.progressId');
    // One toast per job. A full load re-attaches a stored toast
    // (`__ryokanRestoreToasts`) before the page's own script follows the
    // same job, and a page returning to a running job asks again. The
    // newer call wins (it carries the page's `onTerminal`), replacing the
    // old toast in place without animation.
    const followers = window.__ryokanProgressFollowers = window.__ryokanProgressFollowers || {};
    const previous = followers[opts.progressId];
    let replaced = false;
    if (previous) {
        try { replaced = previous.dismiss(true) === true; } catch (_) {}
    }
    const toast = window.ryokanToast({
        id: opts.id,
        kind: opts.kind || 'info',
        title: opts.title || 'Working…',
        body: opts.body || null,
        category: opts.category || 'system',
        sticky: true,
        busy: true,
        // Lets a full load re-attach: the stream replays the buffer from
        // the start (`poll` is non-destructive).
        progressId: opts.progressId,
        restored: !!opts.restored || replaced,
        // `finalize()` logs the outcome; no "Working…" row.
        log: false,
    });
    let stopped = false;
    let lastTerminal = null;
    let handle = null;
    function consumeEvent(ev) {
        toast.update({kind: ev.kind, title: ev.title, body: ev.body || ''});
        if (ev.terminal) lastTerminal = ev;
    }
    function release() {
        if (followers[opts.progressId] === handle) delete followers[opts.progressId];
    }
    function close() {
        if (stopped) return;
        stopped = true;
        release();
        // Always finalize, even when the stream ended with no terminal
        // event (job swept while disconnected): otherwise the sticky toast
        // stays for the whole session.
        if (lastTerminal) {
            toast.finalize({kind: lastTerminal.kind, title: lastTerminal.title, body: lastTerminal.body || ''});
        } else {
            toast.finalize({});
        }
        if (typeof opts.onTerminal === 'function') {
            try { opts.onTerminal(lastTerminal || {}); }
            catch (e) { console.warn('[ryokanProgressToast] onTerminal threw:', e); }
        }
        // For pages that didn't start the job or were reloaded meanwhile
        // (`onTerminal` doesn't survive a full load), e.g. the series page
        // redrawing rows when a search ends.
        document.dispatchEvent(new CustomEvent('ryokan:progress-ended', {
            detail: { progressId: opts.progressId, category: opts.category || '', event: lastTerminal },
        }));
    }

    // SSE first (`stream_progress`), polling as the fallback. Both read
    // the same buffer, so falling back loses no state.
    let es = null;
    let fellBackToPolling = false;
    function startPolling() {
        if (fellBackToPolling || stopped) return;
        fellBackToPolling = true;
        let cursor = 0;
        function schedule(ms) {
            if (stopped) return;
            setTimeout(tick, ms);
        }
        function tick() {
            if (stopped) return;
            fetch('/api/progress/' + encodeURIComponent(opts.progressId) + '?since=' + cursor, {
                credentials: 'same-origin',
            }).then(function (r) {
                if (r.status === 404) { close(); return null; }
                if (!r.ok) throw new Error('progress poll HTTP ' + r.status);
                return r.json();
            }).then(function (payload) {
                if (!payload) return;
                cursor = payload.next_cursor;
                for (let i = 0; i < payload.events.length; i++) {
                    consumeEvent(payload.events[i]);
                }
                if (payload.terminal || lastTerminal) { close(); return; }
                schedule(500);
            }).catch(function (err) {
                console.warn('[ryokanProgressToast] poll failed:', err);
                schedule(2000);
            });
        }
        schedule(500);
    }

    if (typeof EventSource === 'function') {
        try {
            es = new EventSource('/api/progress/' + encodeURIComponent(opts.progressId) + '/stream');
            // Each event is `event: progress` with a JSON payload.
            es.addEventListener('progress', function (msg) {
                if (stopped) return;
                let ev;
                try { ev = JSON.parse(msg.data); }
                catch (e) { console.warn('[ryokanProgressToast] bad SSE payload:', e); return; }
                consumeEvent(ev);
                if (ev.terminal) {
                    if (es) { es.close(); es = null; }
                    close();
                }
            });
            // `error` fires for any error, including the server's clean
            // end of stream (Firefox and Chrome then set CLOSED). After
            // the terminal event that's expected; otherwise fall back to
            // polling so a 404, proxy cut or 500 can't strand the toast.
            es.addEventListener('error', function () {
                if (stopped) return;
                // 2 = CLOSED: server EOF or an unrecoverable error.
                if (es && es.readyState === 2) {
                    es.close();
                    es = null;
                    if (lastTerminal) {
                        close();
                    } else {
                        // No terminal event yet: poll for it.
                        startPolling();
                    }
                }
            });
        } catch (e) {
            console.warn('[ryokanProgressToast] EventSource construct failed:', e);
            startPolling();
        }
    } else {
        startPolling();
    }
    handle = {
        dismiss: function () {
            stopped = true;
            release();
            if (es) { es.close(); es = null; }
            toast.dismiss();
        },
        update: function (p) { toast.update(p); },
        finalize: function (p) {
            stopped = true;
            release();
            if (es) { es.close(); es = null; }
            toast.finalize(p);
        },
    };
    followers[opts.progressId] = handle;
    return handle;
};

// Default report for a failed htmx request. Error answers are plain text
// and not swapped (`noSwap`, base.html), so without this an element with
// no handler of its own looks like a dead button. Stands down for an
// element with `hx-on::response:error` / `hx-on::error`, a failure a
// page's listener claimed with `preventDefault()` (checked a tick later,
// so listener order doesn't matter), and an answer with `HX-Trigger` (the
// handler's own report).
if (!window.__ryokanHtmxFailuresBound) {
    window.__ryokanHtmxFailuresBound = true;
    var ryokanReportHtmxFailure = function (ev, attr, describe) {
        var ctx = (ev.detail && ev.detail.ctx) || {};
        var src = ctx.sourceElement;
        if (src && src.hasAttribute && src.hasAttribute(attr)) return;
        setTimeout(function () {
            if (ev.defaultPrevented) return;
            window.ryokanToast({ kind: 'error', title: 'Request failed', body: describe(ctx) });
        }, 0);
    };
    document.addEventListener('htmx:response:error', function (ev) {
        var response = (ev.detail && ev.detail.ctx && ev.detail.ctx.response) || {};
        if (response.headers && response.headers.get && response.headers.get('HX-Trigger')) return;
        ryokanReportHtmxFailure(ev, 'hx-on::response:error', function (ctx) {
            // The handler's text, unless it is markup.
            var text = String(ctx.text || '').trim();
            if (text && text.charAt(0) !== '<') return text.slice(0, 400);
            return 'The server answered with an error (' + response.status + ').';
        });
    });
    document.addEventListener('htmx:error', function (ev) {
        ryokanReportHtmxFailure(ev, 'hx-on::error', function () {
            return 'The request did not complete.';
        });
    });
}

// A button that `hx-disable` disables while its request is out loses the
// keyboard focus. It gets it back, unless it went elsewhere meanwhile.
if (!window.__ryokanDisabledFocusBound) {
    window.__ryokanDisabledFocusBound = true;
    document.addEventListener('htmx:before:request', function (ev) {
        var ctx = ev.detail.ctx;
        var focused = document.activeElement;
        if ((ctx.disabledElements || []).includes(focused)) ctx.ryokanFocus = focused;
    });
    document.addEventListener('htmx:finally:request', function (ev) {
        var button = ev.detail.ctx.ryokanFocus;
        if (!button) return;
        // htmx enables it right after this event.
        setTimeout(function () {
            if (document.activeElement === document.body && !button.disabled) button.focus({ preventScroll: true });
        }, 0);
    });
}

// Restore toasts after a full load (needs `ryokanProgressToast`; a no-op
// on a boosted swap).
if (typeof window.__ryokanRestoreToasts === 'function') {
    window.__ryokanRestoreToasts();
}

// ─── Jump to what a link names ───────────────────────────────────
//
// A link can name one setting: `/settings?tab=quality#cutoff_resolution`
// (every control has an id). Arriving with a fragment centers that
// setting's row and tints it briefly. The browser's own fragment scroll
// puts it under the two pinned bars and does nothing for a boosted
// navigation.
//
// Runs only when the address changes to one with a fragment, never on a
// swap that leaves the address alone: a save must not scroll back.
(function () {
    window.__ryokanJumpToFragment = function () {
        let id = '';
        try { id = decodeURIComponent(location.hash.slice(1)); } catch (_) { return false; }
        if (!id) return false;
        const el = document.getElementById(id);
        if (!el) return false;
        const row = el.closest('.form-group, .setting-row') || el;
        // A card taller than the view starts under the bars
        // (`scroll-margin-top`, base.css) instead of centering.
        const tall = row.getBoundingClientRect().height > window.innerHeight * 0.6;
        row.scrollIntoView({ block: tall ? 'start' : 'center' });
        row.classList.remove('is-jump-target');
        void row.offsetWidth; // so the tint starts over
        row.classList.add('is-jump-target');
        // One timer per row, so a repeat jump isn't cut short.
        clearTimeout(row.__ryokanJumpTimer);
        row.__ryokanJumpTimer = setTimeout(function () { row.classList.remove('is-jump-target'); }, 1400);
        return true;
    };
    if (window.__ryokanJumpBound) return;
    window.__ryokanJumpBound = true;
    let seen = null;
    const check = function () {
        if (location.href === seen) return;
        seen = location.href;
        window.__ryokanJumpToFragment();
    };
    const later = function () { setTimeout(check, 0); };
    window.addEventListener('DOMContentLoaded', check);
    // The browser's own fragment scroll can come at `load`, putting the
    // row back under the bars.
    window.addEventListener('load', function () {
        if (location.hash && location.href === seen) window.__ryokanJumpToFragment();
    });
    document.addEventListener('htmx:after:swap', later);
    document.addEventListener('htmx:after:settle', later);
    // A link to the current address doesn't change it, so forget the
    // address and let the following swap jump again (htmx's own scroll
    // would leave the row under the bars).
    document.addEventListener('click', function (ev) {
        const link = ev.target instanceof Element ? ev.target.closest('a[href]') : null;
        if (link && link.hash && link.href === location.href) seen = null;
    });
    // Back and Forward restore the scroll position: don't jump.
    window.addEventListener('popstate', function () { seen = location.href; });
    // An in-page link fires popstate first, so `check` would find the
    // address already noted.
    window.addEventListener('hashchange', function () {
        seen = location.href;
        window.__ryokanJumpToFragment();
    });
})();

// Promotes each `[data-ryokan-toast]` element to a toast, once, on load
// and after every swap (a Settings save swaps only its region). This is
// how server-rendered answers report: an error is a banner plus a toast,
// a Settings success only a toast (its element is `hidden`). Longer
// messages stay up longer. `log: false`: the server already logged it.
//
// An error toast made from a banner goes when an in-place swap removes
// the banner (the next save succeeded or failed differently, with its own
// toast). A boosted navigation also removes the banner but keeps the
// toast: leaving fixed nothing.
//
// State and listeners live on `window`, made once; this file re-runs on
// every boosted page.
(function () {
    const promoted = window.__ryokanPromotedFlash
        || (window.__ryokanPromotedFlash = new WeakSet());
    const fromBanners = window.__ryokanBannerToasts
        || (window.__ryokanBannerToasts = []);
    window.__ryokanPromoteFlashToasts = function (ev) {
        const ctx = ev && ev.detail && ev.detail.ctx;
        const inPlace = !!(ctx && ctx.target && ctx.target !== document.body);
        for (let i = fromBanners.length - 1; i >= 0; i--) {
            if (fromBanners[i].banner.isConnected) continue;
            if (inPlace) fromBanners[i].toast.dismiss();
            fromBanners.splice(i, 1);
        }
        let shown = false;
        document.querySelectorAll('[data-ryokan-toast]').forEach(function (el) {
            if (promoted.has(el)) return;
            promoted.add(el);
            const kind = el.getAttribute('data-ryokan-toast') || 'info';
            const title = el.getAttribute('data-ryokan-toast-title') || '';
            const body = (el.textContent || '').trim();
            if (!body) return;
            // About 60 ms a character, 4 to 12 s. Errors stay.
            const duration = kind === 'error'
                ? undefined
                : Math.min(12000, Math.max(4000, body.length * 60));
            const toast = window.ryokanToast({kind: kind, title: title, body: body, log: false, duration: duration});
            if (kind === 'error' && toast) fromBanners.push({banner: el, toast: toast});
            shown = true;
        });
        // Strip `?msg=` and friends from the address once shown, or Back
        // and reload would announce an old "Saved" again.
        if (!shown) return;
        try {
            const url = new URL(location.href);
            let changed = false;
            ['msg', 'err', 'message', 'error'].forEach(function (key) {
                if (url.searchParams.has(key)) { url.searchParams.delete(key); changed = true; }
            });
            if (changed) history.replaceState(history.state, '', url.pathname + url.search + url.hash);
        } catch (_) { /* an address that will not parse is left alone */ }
    };
    if (window.__ryokanFlashToastsBound) return;
    window.__ryokanFlashToastsBound = true;
    const run = function (ev) { window.__ryokanPromoteFlashToasts(ev); };
    window.addEventListener('DOMContentLoaded', run);
    document.addEventListener('htmx:after:swap', run);
})();

// The theme. The server writes it into `<head>`
// (`partials/shell/theme_*.html`), which is never swapped, so a Settings
// save that changes it names the new one in a hidden `[data-ryokan-theme]`
// element and this applies it: the id on `<html>`, the color scheme, and
// the stylesheet. The old stylesheet is removed only once the new one has
// loaded, so the page never flashes the default. Bound once on `window`.
(function () {
    window.ryokanApplyTheme = function (theme) {
        const root = document.documentElement;
        const old = document.getElementById('theme-css');
        const href = theme.href || '';
        if (root.dataset.theme === theme.id && (old ? old.getAttribute('href') : '') === href) return;
        root.dataset.theme = theme.id;
        // The first-paint rule pinned `<html>` to the old theme's colors.
        root.style.background = 'var(--bg)';
        root.style.color = 'var(--text)';
        const meta = document.querySelector('meta[name="color-scheme"]');
        if (meta && theme.scheme) meta.setAttribute('content', theme.scheme);
        if (!href) {
            if (old) old.remove();
            return;
        }
        const link = document.createElement('link');
        link.rel = 'stylesheet';
        link.href = href;
        const settle = function () {
            if (old && old.isConnected) old.remove();
            link.id = 'theme-css';
        };
        link.addEventListener('load', settle);
        link.addEventListener('error', settle);
        document.head.appendChild(link);
    };
    window.__ryokanReadTheme = function () {
        const el = document.querySelector('[data-ryokan-theme]');
        if (!el) return;
        window.ryokanApplyTheme({
            id: el.getAttribute('data-ryokan-theme'),
            href: el.getAttribute('data-theme-href') || '',
            scheme: el.getAttribute('data-theme-scheme') || '',
        });
    };
    if (window.__ryokanThemeBound) return;
    window.__ryokanThemeBound = true;
    document.addEventListener('htmx:after:swap', function () { window.__ryokanReadTheme(); });
})();

// Declarative confirm: an element with data-ryokan-confirm-title asks
// through ryokanConfirm before its request or submit goes ahead.
// Attributes:
//   data-ryokan-confirm-title    (required; its presence opts in)
//   data-ryokan-confirm-body     ("Are you sure?")
//   data-ryokan-confirm-yes      ("Yes")
//   data-ryokan-confirm-no       ("Cancel")
//   data-ryokan-confirm-danger   (truthy: red Yes button)
function ryokanConfirmFromAttrs(elt) {
    return window.ryokanConfirm({
        title: elt.getAttribute('data-ryokan-confirm-title') || 'Confirm',
        body: elt.getAttribute('data-ryokan-confirm-body') || 'Are you sure?',
        yesLabel: elt.getAttribute('data-ryokan-confirm-yes') || 'Yes',
        noLabel: elt.getAttribute('data-ryokan-confirm-no') || 'Cancel',
        danger: !!elt.getAttribute('data-ryokan-confirm-danger'),
    });
}

// Forms htmx drives (an hx-* verb, or boosted) are gated by the
// `htmx:confirm` bridge below: htmx's submit handler runs before a submit
// listener could stop it. Forms htmx leaves alone (`hx-boost="false"`)
// go through the submit listener, which calls `form.submit()` on confirm.
// Decided at submit time: `_htmx.boosted` isn't set yet at
// DOMContentLoaded.
function ryokanFormIsHtmxDriven(form) {
    if (form._htmx && form._htmx.boosted) return true;
    return form.matches('[hx-get], [hx-post], [hx-put], [hx-patch], [hx-delete]');
}

// htmx 4 fires `htmx:confirm` only when `ctx.confirm` is set (normally
// by `hx-confirm`). `htmx:config:request`, which fires before that check,
// sets a marker for opted-in elements. The marker is never shown: the
// `htmx:confirm` listener always `preventDefault()`s for them, so htmx
// waits for `issueRequest()` / `dropRequest()` instead of calling
// `window.confirm`.
//
// Delegated from <body> (covers swapped-in content) and bound once, since
// <body> outlives the re-runs; a listener per run would ask once per page
// visited. The top-level functions they call resolve to the newest run's.
if (!window.__ryokanConfirmBridgeBound) {
    window.__ryokanConfirmBridgeBound = true;
    document.body.addEventListener('htmx:config:request', function (ev) {
        var ctx = ev.detail && ev.detail.ctx;
        var elt = ctx && ctx.sourceElement;
        if (elt && elt.hasAttribute && elt.hasAttribute('data-ryokan-confirm-title')) {
            ctx.confirm = 'ryokan';
        }
    });
    document.body.addEventListener('htmx:confirm', function (ev) {
        var detail = ev.detail || {};
        var elt = detail.ctx && detail.ctx.sourceElement;
        if (!elt || !elt.hasAttribute || !elt.hasAttribute('data-ryokan-confirm-title')) return;
        ev.preventDefault();
        ryokanConfirmFromAttrs(elt).then(function (result) {
            if (result && result.ok) {
                detail.issueRequest();
            } else {
                detail.dropRequest();
            }
        });
    });
    // Forms htmx doesn't drive submit natively; ask here. Delegated, not
    // bound per form at DOMContentLoaded, which never re-runs after a
    // boosted navigation (forms reached that way submitted unasked).
    document.addEventListener('submit', function (ev) {
        var form = ev.target;
        if (!form || !form.matches || !form.matches('form[data-ryokan-confirm-title]')) return;
        if (ryokanFormIsHtmxDriven(form)) return; // htmx:confirm bridge owns it
        ev.preventDefault();
        ryokanConfirmFromAttrs(form).then(function (result) {
            if (!result || !result.ok) return;
            // submit() fires no submit event, so no second ask.
            form.submit();
        });
    }, true);
}

// Run a swapped page's scripts in document order. htmx recreates each
// `<script>` before swapping, and a script-created script runs as soon as
// it loads regardless of `defer` (Firefox sometimes ran series.js before
// series_helpers.js). `async = false` restores the order.
if (!window.__ryokanScriptsInOrder) {
    window.__ryokanScriptsInOrder = true;
    document.addEventListener('htmx:before:swap', function (ev) {
        ((ev.detail && ev.detail.tasks) || []).forEach(function (task) {
            if (!task.fragment || !task.fragment.querySelectorAll) return;
            task.fragment.querySelectorAll('script[src]').forEach(function (script) {
                script.async = false;
            });
        });
    });
}

// The id of the element an `htmx:after:swap` swapped. htmx 4 dispatches
// the event on the request's source element (the target if the source
// was detached, `document` if both are gone), so `ev.target` doesn't
// identify the swapped region.
window.ryokanSwapTargetId = function (ev) {
    var ctx = ev && ev.detail && ev.detail.ctx;
    var target = ctx && ctx.target;
    return (target && target.id) || '';
};

// Escapes a value for an HTML string bound for `innerHTML`. Prefer DOM
// APIs (textContent, createElement) in new code.
window.ryokanEscapeHtml = function (value) {
    if (value == null) return '';
    return String(value)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
};

// Copies `text` and reports with a toast. Without the clipboard API (an
// insecure origin) it falls back to execCommand. `btn` is unused, kept
// for existing callers: flashing text in an icon button squashed it.
window.ryokanCopy = function (text, btn) {
    if (text == null || text === '') return Promise.resolve();
    void btn;
    const success = function () {
        window.ryokanToast({kind: 'success', title: 'Copied to clipboard', body: '', log: false, duration: 1500});
    };
    const failure = function (err) {
        window.ryokanToast({kind: 'error', title: 'Copy failed', body: (err && err.message) || 'Browser denied clipboard access', log: false});
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
        return navigator.clipboard.writeText(String(text)).then(success).catch(failure);
    }
    try {
        const ta = document.createElement('textarea');
        ta.value = String(text);
        ta.setAttribute('readonly', '');
        ta.style.position = 'fixed';
        ta.style.left = '-9999px';
        document.body.appendChild(ta);
        ta.select();
        const ok = document.execCommand('copy');
        document.body.removeChild(ta);
        if (ok) { success(); return Promise.resolve(); }
        failure(new Error('execCommand rejected'));
        return Promise.reject();
    } catch (e) {
        failure(e);
        return Promise.reject(e);
    }
};

// Relative timestamps: an element with `data-ts` shows "3m ago" / "in
// 58s" (a date past 30 days) with the absolute UTC time as its title,
// refreshed every 30 s. `data-ts` takes SQLite CURRENT_TIMESTAMP (UTC),
// ISO 8601, or Unix seconds (10 digits) or ms (13).
(function () {
    function parseTimestamp(raw) {
        if (!raw) return null;
        const s = raw.trim();
        if (!s) return null;
        if (/^\d{10}$/.test(s)) return new Date(parseInt(s, 10) * 1000);
        if (/^\d{13}$/.test(s)) return new Date(parseInt(s, 10));
        const m = s.match(/^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2}):(\d{2})(?:\.\d+)?(Z|[+-]\d{2}:?\d{2})?$/);
        if (m) {
            const [, y, mo, d, h, mi, se, tz] = m;
            if (!tz) {
                return new Date(Date.UTC(+y, +mo - 1, +d, +h, +mi, +se));
            }
            return new Date(s.replace(' ', 'T'));
        }
        const d = new Date(s);
        return isNaN(d.getTime()) ? null : d;
    }

    function pad2(n) { return n < 10 ? '0' + n : '' + n; }

    function formatAbsolute(d) {
        return d.getUTCFullYear() + '-' + pad2(d.getUTCMonth() + 1) + '-' + pad2(d.getUTCDate())
            + ' ' + pad2(d.getUTCHours()) + ':' + pad2(d.getUTCMinutes()) + ' UTC';
    }

    function humanize(deltaSec) {
        const abs = Math.abs(deltaSec);
        const future = deltaSec < 0;
        if (abs < 5) return future ? 'just now' : 'just now';
        let value, unit;
        if (abs < 60) { value = abs; unit = 's'; }
        else if (abs < 3600) { value = Math.round(abs / 60); unit = 'm'; }
        else if (abs < 86400) { value = Math.round(abs / 3600); unit = 'h'; }
        else if (abs < 30 * 86400) { value = Math.round(abs / 86400); unit = 'd'; }
        else { return null; }
        return future ? 'in ' + value + unit : value + unit + ' ago';
    }

    function refresh() {
        const now = Date.now();
        document.querySelectorAll('[data-ts]').forEach(function (el) {
            const d = parseTimestamp(el.getAttribute('data-ts'));
            if (!d) return;
            const deltaSec = Math.round((now - d.getTime()) / 1000);
            const rel = humanize(deltaSec);
            const abs = formatAbsolute(d);
            const text = rel === null ? abs.slice(0, 10) : rel;
            // Write only on change: replacing a text node with the same
            // words still triggers layout.
            if (el.textContent !== text) el.textContent = text;
            if (el.getAttribute('title') !== abs) el.setAttribute('title', abs);
            // base.css hides `[data-ts]` until this marker is set, so the
            // raw value never flashes after a swap (visibility keeps the
            // layout stable).
            if (!el.hasAttribute('data-ts-rendered')) el.setAttribute('data-ts-rendered', '1');
        });
    }

    window.ryokanRefreshTimestamps = refresh;

    // Bound once per document (this file re-runs on every boosted
    // navigation). The hooks call the newest run's function via `window`.
    if (!window.__ryokanTimestampRefreshBound) {
        window.__ryokanTimestampRefreshBound = true;
        const run = function () { window.ryokanRefreshTimestamps(); };
        // onLoad fires once per processed element: refresh once a frame.
        let queued = false;
        const runSoon = function () {
            if (queued) return;
            queued = true;
            requestAnimationFrame(function () { queued = false; run(); });
        };
        window.addEventListener('DOMContentLoaded', run);
        if (window.htmx && typeof window.htmx.onLoad === 'function') {
            window.htmx.onLoad(runSoon);
        }
        setInterval(run, 30000);
    }
})();

// ── Click outside a dialog dismisses it ───────────────────────────
// A click whose target is the `.modal-backdrop` itself was outside the
// box. A `ui::modal` dialog closes through the controller below. A
// backdrop without the macro (a fixture) gets its X pressed, so its own
// teardown runs, or is hidden. The mousedown check keeps a text
// selection dragged out of the box from dismissing it.
(function () {
    if (window.__ryokanBackdropDismiss) return;
    window.__ryokanBackdropDismiss = true;
    var pressedOn = null;
    document.addEventListener('mousedown', function (ev) { pressedOn = ev.target; }, true);
    document.addEventListener('click', function (ev) {
        var el = ev.target;
        if (!el || !el.classList || !el.classList.contains('modal-backdrop')) return;
        if (pressedOn !== el) return;
        if (el.style.display === 'none' || el.hidden) return;
        if (el.hasAttribute('data-modal')) {
            window.ryokanModal.close(el);
            return;
        }
        var close = el.querySelector('.modal-header .btn-icon[aria-label="Close"], .modal-header .btn-icon');
        if (close) {
            close.click();
        } else {
            el.style.display = 'none';
        }
    });
})();

// ── Dialogs: one controller for every `ui::modal` ────────────────
// A `modal` macro dialog (templates/ui.html) is a
// `.modal-backdrop[data-modal]` and needs no script of its own:
//
//   - `data-modal-open="<id>"` on a button opens it;
//   - `data-modal-close` on anything inside closes it (the header's X
//     has it);
//   - Escape or a backdrop click closes the one on top;
//   - scripts call `ryokanModal.open(id)` / `close(id)`, or
//     `load(id, url, title)` to fetch content first; `isOpen(id)` and
//     `anyOpen()` say what is showing;
//   - `ryokanModal.opening(id)` is a token, new on each open and null
//     while closed. A request from a dialog keeps it, and its answer
//     closes or writes into the dialog only if the token still matches
//     (it may have been reopened for something else meanwhile).
//
// Pages listen on the backdrop for `ryokan:modal-open` /
// `ryokan:modal-close` (both bubble). `preventDefault()` on close keeps
// the dialog open (e.g. mid-save).
//
// Open state is read from `style.display`, so code that sets it directly
// (an `hx-on` hiding a dialog after save) keeps working.
(function () {
    function resolve(target) {
        return typeof target === 'string' ? document.getElementById(target) : target;
    }
    function isOpen(target) {
        var m = resolve(target);
        return !!m && m.style.display !== 'none' && !m.hidden;
    }
    function open(target, opener) {
        var m = resolve(target);
        if (!m) return null;
        // Where focus returns on close, kept on the element (survives a
        // re-run). An already-open dialog keeps its opener: focus is now
        // inside it.
        if (!isOpen(m)) {
            m.__ryokanOpener = opener || document.activeElement;
            m.__ryokanOpening = {};
        }
        m.style.display = 'flex';
        var box = m.querySelector('.modal');
        var first = m.querySelector('[autofocus]');
        if (!first && box) {
            if (!box.hasAttribute('tabindex')) box.setAttribute('tabindex', '-1');
            first = box;
        }
        if (first) {
            try { first.focus({ preventScroll: true }); } catch (_) {}
        }
        m.dispatchEvent(new CustomEvent('ryokan:modal-open', { bubbles: true }));
        return m;
    }
    function close(target) {
        var m = resolve(target);
        if (!m || !isOpen(m)) return false;
        var go = m.dispatchEvent(new CustomEvent('ryokan:modal-close', { bubbles: true, cancelable: true }));
        if (!go) return false;
        m.style.display = 'none';
        var opener = m.__ryokanOpener;
        m.__ryokanOpener = null;
        // The opener may have been swapped out (e.g. the API key list
        // re-rendered); its replacement has the same id.
        if (opener && !opener.isConnected && opener.id) opener = document.getElementById(opener.id);
        if (opener && opener.isConnected && typeof opener.focus === 'function') {
            try { opener.focus({ preventScroll: true }); } catch (_) {}
        }
        return true;
    }
    function opening(target) {
        var m = resolve(target);
        return m && isOpen(m) ? (m.__ryokanOpening || null) : null;
    }
    // For page-wide shortcuts that must not act under a dialog.
    function anyOpen() {
        var all = document.querySelectorAll('.modal-backdrop');
        for (var i = 0; i < all.length; i++) if (isOpen(all[i])) return true;
        return false;
    }
    // Opens a dialog whose content is fetched each time (an Add form or a
    // row's Edit form) into `#<id>-body`, titled in `#<id>-title`. The
    // body is emptied first so the last form doesn't show, and the dialog
    // opens before the fetch returns.
    function load(target, url, title) {
        var m = resolve(target);
        if (!m) return null;
        var heading = document.getElementById(m.id + '-title');
        if (heading && typeof title === 'string' && title.length > 0) heading.textContent = title;
        var body = document.getElementById(m.id + '-body');
        if (body) body.innerHTML = '';
        open(m);
        if (body && window.htmx) {
            // The body is the source, and a new load replaces one still
            // out. With no source htmx queues on `document.body` (one
            // running, one waiting, the rest dropped), so quick clicks
            // left a dialog empty or showed another row's form.
            body.setAttribute('hx-sync', 'this:replace');
            window.htmx.ajax('GET', url, { source: body, target: body, swap: 'innerHTML' });
        }
        return m;
    }
    window.ryokanModal = { open: open, close: close, isOpen: isOpen, opening: opening, anyOpen: anyOpen, load: load };

    if (window.__ryokanModalBound) return;
    window.__ryokanModalBound = true;
    document.addEventListener('click', function (ev) {
        if (!ev.target || !ev.target.closest) return;
        var opener = ev.target.closest('[data-modal-open]');
        if (opener) {
            window.ryokanModal.open(opener.getAttribute('data-modal-open'), opener);
            return;
        }
        var closer = ev.target.closest('[data-modal-close]');
        if (!closer) return;
        var named = closer.getAttribute('data-modal-close');
        var m = named ? document.getElementById(named) : closer.closest('.modal-backdrop');
        if (m && m.hasAttribute('data-modal')) window.ryokanModal.close(m);
    });
    // On `window`, after every `document` listener: a popover or menu in
    // the dialog that closes on Escape claims the key first
    // (`preventDefault`) regardless of script order. The top dialog is the
    // last open backdrop (they share a z-index); one without `data-modal`
    // is left to its own script.
    function topOpen() {
        var all = document.querySelectorAll('.modal-backdrop');
        for (var i = all.length - 1; i >= 0; i--) {
            if (window.ryokanModal.isOpen(all[i])) return all[i];
        }
        return null;
    }
    window.addEventListener('keydown', function (ev) {
        // Keys during IME composition belong to the IME (Escape cancels
        // a conversion).
        if (ev.isComposing || ev.keyCode === 229) return;
        if (ev.key === 'Tab') {
            // Trap Tab in the top dialog, so focus can't reach the page
            // behind it.
            var top = topOpen();
            if (!top || !top.hasAttribute('data-modal')) return;
            var stops = Array.prototype.filter.call(
                top.querySelectorAll('a[href], button, input, select, textarea, summary, [tabindex]:not([tabindex="-1"])'),
                function (el) { return !el.disabled && el.type !== 'hidden' && el.getClientRects().length > 0; }
            );
            if (!stops.length) { ev.preventDefault(); return; }
            var first = stops[0];
            var last = stops[stops.length - 1];
            var at = document.activeElement;
            if (!top.contains(at) || stops.indexOf(at) === -1) {
                // Focus on the box itself (where open puts it) or outside.
                ev.preventDefault();
                (ev.shiftKey ? last : first).focus();
            } else if (ev.shiftKey && at === first) {
                ev.preventDefault();
                last.focus();
            } else if (!ev.shiftKey && at === last) {
                ev.preventDefault();
                first.focus();
            }
            return;
        }
        if (ev.key !== 'Escape' || ev.defaultPrevented) return;
        var open = topOpen();
        if (open && open.hasAttribute('data-modal') && window.ryokanModal.close(open)) ev.preventDefault();
    });
})();

// ── Score-breakdown expander ──────────────────────────────────────
// `details.score-details` closes on an outside click or Escape. Inside
// an overflow-clipping ancestor (a modal body) its panel is lifted to
// `position: fixed` so it isn't clipped. Document listeners, bound once
// (this file re-runs on every boosted navigation).
(function () {
    if (window.__ryokanScoreBreakdownInit) return;
    window.__ryokanScoreBreakdownInit = true;
    function closeAllOpenBreakdowns(except) {
        document.querySelectorAll('details.score-details[open]').forEach(function (d) {
            if (d !== except) d.removeAttribute('open');
            const panel = d.querySelector('.score-components');
            if (panel && d !== except) resetPanelPosition(panel);
        });
    }
    function resetPanelPosition(panel) {
        panel.style.position = '';
        panel.style.top = '';
        panel.style.left = '';
        panel.style.width = '';
        panel.style.minWidth = '';
        panel.style.maxWidth = '';
        panel.style.maxHeight = '';
        panel.style.overflowY = '';
    }
    function positionPanelIfClipped(details) {
        const panel = details.querySelector('.score-components');
        if (!panel) return;
        let clipped = false;
        let node = details.parentElement;
        while (node && node !== document.body) {
            const cs = window.getComputedStyle(node);
            if (cs.overflow !== 'visible' || cs.overflowX !== 'visible' || cs.overflowY !== 'visible') {
                clipped = true;
                break;
            }
            node = node.parentElement;
        }
        if (!clipped) {
            resetPanelPosition(panel);
            return;
        }
        // Always below the badge, no flip: max-height with internal
        // scroll for height, a clamped left and capped width for width.
        const GAP = 6;
        const MARGIN = 8;
        const rect = details.getBoundingClientRect();
        const vw = window.innerWidth;
        const vh = window.innerHeight;

        const top = rect.bottom + GAP;
        const maxHeight = Math.max(120, vh - top - MARGIN);
        const maxWidth = Math.max(240, vw - 2 * MARGIN);
        let left = rect.left;
        const desiredWidth = Math.min(360, maxWidth);
        if (left + desiredWidth + MARGIN > vw) {
            left = Math.max(MARGIN, vw - desiredWidth - MARGIN);
        }
        if (left < MARGIN) left = MARGIN;

        panel.style.position = 'fixed';
        panel.style.top = top + 'px';
        panel.style.left = left + 'px';
        panel.style.minWidth = '240px';
        panel.style.maxWidth = maxWidth + 'px';
        panel.style.maxHeight = maxHeight + 'px';
        panel.style.overflowY = 'auto';
    }
    document.addEventListener('click', function (evt) {
        const inside = evt.target.closest('details.score-details');
        closeAllOpenBreakdowns(inside);
    });
    // Escape closes a breakdown and claims the key, so the modal around
    // it doesn't close on the same press.
    document.addEventListener('keydown', function (evt) {
        if (evt.key !== 'Escape' || evt.defaultPrevented) return;
        if (!document.querySelector('details.score-details[open]')) return;
        closeAllOpenBreakdowns(null);
        evt.preventDefault();
    });
    // `toggle` doesn't bubble: capture it.
    document.addEventListener('toggle', function (evt) {
        const d = evt.target;
        if (!(d instanceof HTMLDetailsElement)) return;
        if (!d.classList.contains('score-details')) return;
        if (d.open) positionPanelIfClipped(d);
        else {
            const panel = d.querySelector('.score-components');
            if (panel) resetPanelPosition(panel);
        }
    }, true);
})();

// App sidebar as a drawer at 900px and under (topbar.css). The top bar's
// menu button opens it; the scrim, its close button and Escape close it.
// A boosted navigation brings a closed sidebar. Listeners are on
// `document`, bound once, and look elements up on each event.
(function () {
    if (window.__ryokanSidebarBound) return;
    window.__ryokanSidebarBound = true;

    function sidebarEl() {
        return document.getElementById('app-sidebar');
    }
    // Opened as a drawer and then widened (a rotated tablet), it must
    // not count as open, or Escape and "/" go to a docked sidebar.
    const drawerWidth = window.matchMedia('(max-width: 900px)');
    function isOpen() {
        const bar = sidebarEl();
        return !!bar && drawerWidth.matches && bar.classList.contains('is-open');
    }
    function setOpen(open) {
        const bar = sidebarEl();
        if (!bar) return;
        bar.classList.toggle('is-open', open);
        const scrim = document.querySelector('.sidebar-scrim');
        if (scrim) scrim.classList.toggle('is-open', open);
        const toggle = document.querySelector('[data-sidebar-toggle]');
        if (toggle) toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
        if (open) {
            const first = bar.querySelector('a.side-link');
            if (first) first.focus();
        } else if (toggle && bar.contains(document.activeElement)) {
            toggle.focus();
        }
    }

    drawerWidth.addEventListener('change', function (evt) {
        if (!evt.matches) setOpen(false);
    });

    document.addEventListener('click', function (evt) {
        const target = evt.target instanceof Element ? evt.target : null;
        if (!target) return;
        if (target.closest('[data-sidebar-toggle]')) {
            setOpen(!isOpen());
        } else if (target.closest('[data-sidebar-close]')) {
            setOpen(false);
        }
    });
    document.addEventListener('keydown', function (evt) {
        if (evt.key !== 'Escape' || evt.defaultPrevented) return;
        if (!isOpen()) return;
        setOpen(false);
        evt.preventDefault();
    });

    // A navigation brings a new sidebar, scrolled to its top. On a window
    // too short for its entries it stays where it was, with the open entry
    // in view. A `scroll` doesn't bubble, so it is caught on the way down.
    let place = 0;
    let placed = null;
    document.addEventListener('scroll', function (evt) {
        if (evt.target === sidebarEl()) place = evt.target.scrollTop;
    }, { capture: true, passive: true });
    function keepPlace() {
        const bar = sidebarEl();
        if (!bar || bar === placed) return;
        placed = bar;
        // Toasts take their room off the sidebar's height.
        if (window.__ryokanSizeToasts) window.__ryokanSizeToasts();
        bar.scrollTop = place;
        const open = bar.querySelector('.side-link.active');
        if (!open) return;
        const box = bar.getBoundingClientRect();
        const row = open.getBoundingClientRect();
        const room = row.height;
        if (row.bottom + room > box.bottom) bar.scrollTop += row.bottom + room - box.bottom;
        else if (row.top - room < box.top) bar.scrollTop -= box.top + room - row.top;
    }
    document.addEventListener('htmx:after:swap', keepPlace);
    if (document.readyState === 'loading') window.addEventListener('DOMContentLoaded', keepPlace);
    else keepPlace();

    // "/" focuses the top bar search (as on GitHub and the *arr apps),
    // except while typing in a field.
    document.addEventListener('keydown', function (evt) {
        if (evt.key !== '/' || evt.ctrlKey || evt.metaKey || evt.altKey) return;
        // Not under a dialog or the drawer, which cover the box.
        if (window.ryokanModal && window.ryokanModal.anyOpen()) return;
        if (isOpen()) return;
        const el = document.activeElement;
        if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' ||
                   el.tagName === 'SELECT' || el.isContentEditable)) return;
        const input = document.getElementById('topbar-search-input');
        if (!input) return;
        evt.preventDefault();
        input.focus();
        input.select();
    });

    // Button menus (`[data-menu]` with a `[data-menu-trigger]` and a
    // `.dropdown-menu`). The trigger toggles its menu and closes others;
    // an outside click or Escape closes all.
    function closeMenus(except) {
        document.querySelectorAll('[data-menu]').forEach(function (menu) {
            if (menu === except) return;
            const panel = menu.querySelector('.dropdown-menu');
            const trigger = menu.querySelector('[data-menu-trigger]');
            if (panel) panel.hidden = true;
            if (trigger) trigger.setAttribute('aria-expanded', 'false');
        });
    }
    document.addEventListener('click', function (evt) {
        const target = evt.target instanceof Element ? evt.target : null;
        const trigger = target ? target.closest('[data-menu-trigger]') : null;
        if (!trigger) {
            // Outside every menu, or a row that acts in place
            // (`data-menu-close`). Link rows navigate anyway.
            const inPanel = target ? target.closest('[data-menu] .dropdown-menu') : null;
            if (!inPanel || target.closest('[data-menu-close]')) {
                // Focus inside the panel returns to the menu's button.
                const back = inPanel && inPanel.contains(document.activeElement)
                    ? inPanel.closest('[data-menu]').querySelector('[data-menu-trigger]')
                    : null;
                closeMenus(null);
                if (back) back.focus();
            }
            return;
        }
        const menu = trigger.closest('[data-menu]');
        const panel = menu ? menu.querySelector('.dropdown-menu') : null;
        if (!panel) return;
        closeMenus(menu);
        panel.hidden = !panel.hidden;
        trigger.setAttribute('aria-expanded', panel.hidden ? 'false' : 'true');
    });
    document.addEventListener('keydown', function (evt) {
        if (evt.key !== 'Escape' || evt.defaultPrevented) return;
        const open = document.querySelector('[data-menu] .dropdown-menu:not([hidden])');
        if (!open) return;
        const trigger = open.closest('[data-menu]').querySelector('[data-menu-trigger]');
        closeMenus(null);
        if (trigger) trigger.focus();
        evt.preventDefault();
    });
    // A page's key (`ui::key_footer`), toggled by its "i" button. Open,
    // it is one line if its entries fit, else one entry a line
    // (`is-stacked`), measured on open and on resize.
    function fitKey(body) {
        const list = body.querySelector('.key-list');
        if (!list) return;
        list.classList.remove('is-stacked');
        const items = Array.from(list.children);
        const gap = parseFloat(getComputedStyle(list).columnGap) || 0;
        const need = items.reduce(function (w, li) { return w + li.getBoundingClientRect().width; }, 0)
            + gap * Math.max(items.length - 1, 0);
        list.classList.toggle('is-stacked', need > list.clientWidth + 0.5);
    }
    // Closing plays the opening in reverse (`is-closing`), hidden at the
    // end; pressed again meanwhile, it reopens from there.
    function closeKey(body) {
        body.classList.add('is-closing');
        const done = function (ev) {
            if (ev && ev.target !== body) return;
            body.removeEventListener('animationend', done);
            if (!body.classList.contains('is-closing')) return;
            body.classList.remove('is-closing');
            body.hidden = true;
        };
        if (getComputedStyle(body).animationName === 'none') {
            done();
            return;
        }
        body.addEventListener('animationend', done);
    }
    document.addEventListener('click', function (evt) {
        const button = evt.target instanceof Element ? evt.target.closest('[data-key-toggle]') : null;
        const body = button ? document.getElementById(button.getAttribute('aria-controls')) : null;
        if (!body) return;
        const opening = body.hidden || body.classList.contains('is-closing');
        button.setAttribute('aria-expanded', opening ? 'true' : 'false');
        if (!opening) {
            closeKey(body);
            return;
        }
        body.classList.remove('is-closing');
        body.hidden = false;
        fitKey(body);
    });
    window.addEventListener('resize', function () {
        document.querySelectorAll('.page-key-body:not([hidden])').forEach(fitKey);
    });
    // Menu keys, as in the select lists: Down/Up walk the rows (and open
    // a closed menu from its button), Home/End jump to the ends, and focus
    // leaving an open menu (Tab) closes it.
    function menuRows(panel) {
        return Array.from(panel.querySelectorAll('a[href], button:not([disabled])'))
            .filter(function (el) { return el.getClientRects().length > 0; });
    }
    document.addEventListener('keydown', function (evt) {
        if (evt.defaultPrevented || evt.altKey || evt.ctrlKey || evt.metaKey) return;
        if (['ArrowDown', 'ArrowUp', 'Home', 'End'].indexOf(evt.key) < 0) return;
        const target = evt.target instanceof Element ? evt.target : null;
        const menu = target ? target.closest('[data-menu]') : null;
        const panel = menu ? menu.querySelector('.dropdown-menu') : null;
        const trigger = menu ? menu.querySelector('[data-menu-trigger]') : null;
        if (!panel || !trigger) return;
        if (panel.hidden) {
            if (target.closest('[data-menu-trigger]') !== trigger) return;
            if (evt.key !== 'ArrowDown' && evt.key !== 'ArrowUp') return;
            closeMenus(menu);
            panel.hidden = false;
            trigger.setAttribute('aria-expanded', 'true');
        }
        const rows = menuRows(panel);
        if (!rows.length) return;
        const at = rows.indexOf(document.activeElement);
        let next;
        if (evt.key === 'Home') next = 0;
        else if (evt.key === 'End') next = rows.length - 1;
        else if (evt.key === 'ArrowDown') next = at < 0 ? 0 : Math.min(at + 1, rows.length - 1);
        else next = at < 0 ? rows.length - 1 : Math.max(at - 1, 0);
        rows[next].focus();
        evt.preventDefault();
    });
    document.addEventListener('focusout', function (evt) {
        const menu = evt.target instanceof Element ? evt.target.closest('[data-menu]') : null;
        const to = evt.relatedTarget;
        // No relatedTarget: a page click (the click handler's job) or the
        // window losing focus.
        if (!menu || !(to instanceof Node) || menu.contains(to)) return;
        const panel = menu.querySelector('.dropdown-menu');
        if (!panel || panel.hidden) return;
        panel.hidden = true;
        const trigger = menu.querySelector('[data-menu-trigger]');
        if (trigger) trigger.setAttribute('aria-expanded', 'false');
    });

    // The top bar search dropdown, `#topbar-search-results`, filled by
    // htmx as the user types. Emptying it closes it (hidden while
    // `:empty`). Closes on an outside click, Escape or focus leaving; the
    // arrow keys walk the box and its rows.
    function searchResults() {
        return document.getElementById('topbar-search-results');
    }
    function closeSearch() {
        const results = searchResults();
        if (results && results.childNodes.length) results.replaceChildren();
    }
    document.addEventListener('click', function (evt) {
        const target = evt.target instanceof Element ? evt.target : null;
        if (target && target.closest('.topbar-search')) return;
        closeSearch();
    });
    document.addEventListener('focusout', function (evt) {
        const from = evt.target instanceof Element ? evt.target.closest('.topbar-search') : null;
        if (!from) return;
        const to = evt.relatedTarget instanceof Element ? evt.relatedTarget : null;
        if (to && from.contains(to)) return;
        // A click inside the box's area briefly moves focus to nothing.
        if (!to && from.matches(':hover')) return;
        closeSearch();
    });
    // An answer arriving after the box was left, or after Escape, must
    // not reopen the dropdown. The next keystroke asks again.
    document.addEventListener('htmx:after:swap', function (evt) {
        if (window.ryokanSwapTargetId(evt) !== 'topbar-search-results') return;
        const box = document.querySelector('.topbar-search');
        if (window.__ryokanSearchDismissed || (box && !box.contains(document.activeElement))) closeSearch();
    });
    document.addEventListener('input', function (evt) {
        if (evt.target instanceof Element && evt.target.closest('.topbar-search')) window.__ryokanSearchDismissed = false;
    });
    document.addEventListener('keydown', function (evt) {
        // Keys during IME composition belong to the IME.
        if (evt.isComposing || evt.keyCode === 229) return;
        const target = evt.target instanceof Element ? evt.target : null;
        const box = target ? target.closest('.topbar-search') : null;
        if (!box) return;
        const results = searchResults();
        const rows = results ? Array.from(results.querySelectorAll('.tsr-item')) : [];
        if (evt.key === 'Escape') {
            // Already claimed (an open menu closed on this key).
            if (evt.defaultPrevented) return;
            window.__ryokanSearchDismissed = true;
            if (!rows.length) return;
            closeSearch();
            const input = box.querySelector('input');
            if (input) input.focus();
            evt.preventDefault();
            return;
        }
        if (evt.key !== 'ArrowDown' && evt.key !== 'ArrowUp') return;
        if (!rows.length) return;
        const at = rows.indexOf(document.activeElement);
        const next = evt.key === 'ArrowDown' ? at + 1 : at - 1;
        if (next < 0) {
            const input = box.querySelector('input');
            if (input) input.focus();
        } else if (next < rows.length) {
            rows[next].focus();
        }
        evt.preventDefault();
    });
})();

// ── Themed lists for <select> ─────────────────────────────────────
// The browser's opened list ignores the theme, so only the list is
// replaced; the select stays the form control, the value, and what
// `change` listeners and htmx triggers hear. A mouse press or a keyboard
// open (Space, Alt+Down, Alt+Up, F4) is stopped before the native list
// appears, and an app menu (`.dropdown-menu`, forms.css) is shown, one
// row per option. Choosing a row sets the select and fires `input` and
// `change` as a native pick would.
//
// Focus stays on the select: rows have listbox roles and a live region
// speaks the marked one. Arrows move the mark, Enter or Space picks,
// typing jumps by first letters, and Escape, Tab, an outside click or a
// resize closes. The menu is fixed and appended to <body> so no overflow
// clips it; it opens upward when there is more room above and follows
// its select on scroll.
//
// Left native on purpose: touch and pen (the platform picker is right
// there), `multiple` and `size` lists, arrow keys on a closed select
// (they change it directly, which screen readers follow), no script, and
// `data-native-list`. Bound once.
(function () {
    if (window.__ryokanSelectMenuBound) return;
    window.__ryokanSelectMenuBound = true;

    // The open list: { select, menu, rows: [{ el, option, off }], at }.
    var open = null;
    var lastPointer = 'mouse';
    var typed = '';
    var typedAt = 0;

    function ours(el) {
        return el instanceof HTMLSelectElement && !el.multiple && el.size <= 1
            && !el.disabled && !el.hasAttribute('data-native-list');
    }

    function closeList() {
        if (!open) return;
        var was = open;
        open = null;
        was.menu.remove();
        was.select.removeAttribute('data-list-open');
    }

    // Rows are never focused, so a screen reader hears the marked row
    // through a live region.
    function say(text) {
        var live = document.getElementById('select-menu-live');
        if (!live) {
            live = document.createElement('div');
            live.id = 'select-menu-live';
            live.className = 'visually-hidden';
            live.setAttribute('aria-live', 'polite');
            document.body.appendChild(live);
        }
        live.textContent = text;
    }

    // `speak`: keyboard paths only; a row under the pointer isn't read.
    function mark(index, speak) {
        if (!open) return;
        open.at = index;
        open.rows.forEach(function (row, n) {
            row.el.classList.toggle('is-current', n === index);
        });
        if (index < 0) return;
        var row = open.rows[index];
        row.el.scrollIntoView({ block: 'nearest' });
        if (speak) {
            say(row.el.textContent.trim() + ', ' + (index + 1) + ' of ' + open.rows.length
                + (row.off ? ', unavailable' : ''));
        }
    }

    // The next enabled row from `from` in steps of `by`, or -1.
    function step(from, by) {
        if (!open) return -1;
        for (var n = from + by; n >= 0 && n < open.rows.length; n += by) {
            if (!open.rows[n].off) return n;
        }
        return -1;
    }

    function choose(index) {
        if (!open || index < 0) return;
        var row = open.rows[index];
        if (row.off) return;
        var select = open.select;
        closeList();
        if (row.option.selected) return;
        row.option.selected = true;
        select.dispatchEvent(new Event('input', { bubbles: true }));
        select.dispatchEvent(new Event('change', { bubbles: true }));
    }

    function place() {
        var select = open.select;
        var menu = open.menu;
        var at = select.getBoundingClientRect();
        var gap = 4;
        var edge = 8;
        menu.style.minWidth = at.width + 'px';
        menu.style.maxHeight = 'none';
        var tall = menu.offsetHeight;
        var below = window.innerHeight - at.bottom - gap - edge;
        var above = at.top - gap - edge;
        var up = tall > below && above > below;
        var limit = Math.max(96, Math.min(up ? above : below, 420));
        menu.style.maxHeight = limit + 'px';
        var height = Math.min(tall, limit);
        var left = Math.min(at.left, window.innerWidth - menu.offsetWidth - edge);
        menu.style.left = Math.max(edge, left) + 'px';
        menu.style.top = (up ? at.top - gap - height : at.bottom + gap) + 'px';
    }

    function openList(select, byKey) {
        closeList();
        var menu = document.createElement('div');
        menu.className = 'dropdown-menu select-menu';
        menu.setAttribute('role', 'listbox');
        // Match the select's text size, and taller rows for a form field.
        var look = getComputedStyle(select);
        menu.style.fontSize = look.fontSize;
        if (select.getBoundingClientRect().height >= 38) menu.classList.add('select-menu-lg');
        var rows = [];
        function add(option, groupOff) {
            if (option.hidden || getComputedStyle(option).display === 'none') return;
            var el = document.createElement('div');
            el.className = 'dropdown-item' + (option.selected ? ' active' : '');
            el.textContent = option.label;
            el.setAttribute('role', 'option');
            el.setAttribute('aria-selected', option.selected ? 'true' : 'false');
            if (option.title) el.title = option.title;
            var off = option.disabled || groupOff;
            if (off) el.setAttribute('aria-disabled', 'true');
            rows.push({ el: el, option: option, off: off });
            menu.appendChild(el);
        }
        Array.prototype.forEach.call(select.children, function (child) {
            if (child.tagName === 'OPTGROUP') {
                var caption = document.createElement('div');
                caption.className = 'dropdown-caption';
                caption.textContent = child.label;
                menu.appendChild(caption);
                Array.prototype.forEach.call(child.children, function (option) {
                    if (option.tagName === 'OPTION') add(option, child.disabled);
                });
            } else if (child.tagName === 'OPTION') {
                add(child, false);
            }
        });
        if (!rows.length) return;
        document.body.appendChild(menu);
        select.setAttribute('data-list-open', '');
        open = { select: select, menu: menu, rows: rows, at: -1 };
        place();
        var chosen = -1;
        rows.forEach(function (row, n) { if (row.option.selected) chosen = n; });
        mark(chosen, !!byKey);
    }

    function rowIndex(target) {
        if (!open || !(target instanceof Element)) return -1;
        var el = target.closest('.select-menu .dropdown-item');
        if (!el) return -1;
        for (var n = 0; n < open.rows.length; n++) {
            if (open.rows[n].el === el) return n;
        }
        return -1;
    }

    document.addEventListener('pointerdown', function (ev) {
        lastPointer = ev.pointerType || 'mouse';
    }, true);

    document.addEventListener('mousedown', function (ev) {
        var target = ev.target instanceof Element ? ev.target : null;
        if (open && target && open.menu.contains(target)) {
            // Keep focus on the select; the row is taken on click.
            ev.preventDefault();
            return;
        }
        var select = target ? target.closest('select') : null;
        if (!select || !ours(select) || ev.button !== 0 || lastPointer !== 'mouse') {
            closeList();
            return;
        }
        // Stops the native list, and also the press's focus, so focus
        // here without scrolling (which would move the select from under
        // the list).
        ev.preventDefault();
        select.focus({ preventScroll: true });
        if (open && open.select === select) closeList(); else openList(select);
    }, true);

    document.addEventListener('click', function (ev) {
        var index = rowIndex(ev.target);
        if (index >= 0) choose(index);
    });

    document.addEventListener('mousemove', function (ev) {
        var index = rowIndex(ev.target);
        if (index >= 0 && index !== open.at && !open.rows[index].off) mark(index);
    });

    // Capture phase, so an Escape closing the list is claimed before the
    // menus, the drawer and the dialog controller see it.
    document.addEventListener('keydown', function (ev) {
        if (ev.isComposing || ev.keyCode === 229) return;
        var select = ev.target instanceof HTMLSelectElement ? ev.target : null;
        if (!open) {
            if (!select || !ours(select) || ev.ctrlKey || ev.metaKey) return;
            var opens = ev.key === ' ' || ev.key === 'F4'
                || (ev.altKey && (ev.key === 'ArrowDown' || ev.key === 'ArrowUp'));
            if (!opens) return;
            ev.preventDefault();
            openList(select, true);
            return;
        }
        if (select !== open.select) { closeList(); return; }
        var key = ev.key;
        if (key === 'Escape') {
            ev.preventDefault();
            closeList();
        } else if (key === 'Tab') {
            closeList();
        } else if (key === 'Enter' || key === ' ') {
            ev.preventDefault();
            // The marked row may be disabled (a placeholder that is the
            // current value): just close.
            if (open.at >= 0 && !open.rows[open.at].off) choose(open.at); else closeList();
        } else if (key === 'ArrowDown' || key === 'ArrowUp') {
            ev.preventDefault();
            if (ev.altKey) { closeList(); return; }
            var next = step(open.at, key === 'ArrowDown' ? 1 : -1);
            if (next >= 0) mark(next, true);
        } else if (key === 'Home' || key === 'PageUp') {
            ev.preventDefault();
            var first = step(-1, 1);
            if (first >= 0) mark(first, true);
        } else if (key === 'End' || key === 'PageDown') {
            ev.preventDefault();
            var last = step(open.rows.length, -1);
            if (last >= 0) mark(last, true);
        } else if (key.length === 1 && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
            // Type-ahead by first letters; one letter repeated cycles
            // through the rows starting with it.
            ev.preventDefault();
            var now = Date.now();
            typed = now - typedAt > 700 ? key : typed + key;
            typedAt = now;
            var want = typed.toLowerCase();
            var from = typed.length === 1 ? open.at + 1 : Math.max(open.at, 0);
            for (var n = 0; n < open.rows.length; n++) {
                var at = (from + n) % open.rows.length;
                var row = open.rows[at];
                if (!row.off && row.el.textContent.trim().toLowerCase().indexOf(want) === 0) {
                    mark(at, true);
                    break;
                }
            }
        }
    }, true);

    document.addEventListener('focusout', function (ev) {
        if (open && ev.target === open.select) closeList();
    });
    // On scroll the list follows its select, and closes once the select
    // leaves the window.
    window.addEventListener('scroll', function (ev) {
        if (!open || (ev.target instanceof Node && open.menu.contains(ev.target))) return;
        var at = open.select.getBoundingClientRect();
        if (at.bottom < 0 || at.top > window.innerHeight) closeList(); else place();
    }, true);
    window.addEventListener('resize', closeList);
    document.addEventListener('htmx:before:swap', closeList);
})();
