// A request a script makes after the session has ended is answered
// 401 with `X-Ryokan-Session: ended` (`handlers::auth::login_required`)
// rather than a redirect, which `fetch` would follow to the login page
// and report as a success. Wrapped once: whichever caller made the
// request, the page goes to the login form, the way a click on a link
// would have. The response is still handed back, so the caller's own
// error path runs first and nothing reads as done.
//
// The same wrapper keeps a request the browser cut off on the way out
// of the page from reading as one that failed. A reload or any other
// full load ends every open request: Firefox the moment the navigation
// starts, Chromium as the next page arrives, and both reject the
// `fetch` (or the read of an answer still arriving) like a dead
// connection. Each caller's `.catch`, and htmx's `htmx:error`, then
// said "failed" for something that had only been left, in a sticky
// toast the next page restored. So a request with no answer is not
// handed to its caller while the page may be going: it is kept, dropped
// with the page when the page does go, and handed over once the page is
// known to have stayed. A navigation can start and not happen (a link
// that turns out to be a download, the browser's Stop, "Stay" on its
// leave question), and in Firefox the open requests are gone all the
// same, which the page then has to hear of. No event says that a
// navigation was given up, so the page counts as staying when it is
// still here `STAYED_MS` after one began.
//
// Only what arrives right after the navigation starts is kept back
// (`SUSPECT_MS`; Firefox cuts within a few milliseconds), or after
// `pagehide`: a request that fails while the next page is slow to
// answer, or after "Stay", is reported at once. The caller's own abort
// (its `signal`) is never kept back.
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
        // A timer does not run while the browser's own question is up,
        // so this one marks the moment the navigation goes ahead or is
        // refused. Firefox cuts the open requests right after it.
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
            // Not a cut connection: the caller's own abort, or an
            // answer that is not the JSON it was read as.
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

// The prompt modal below needs one document keydown listener (the
// confirm and alert modals have none: see there). This file runs again on every boosted navigation
// (it sits in the swapped body), and a listener added per run stayed
// on `document` for good, holding the previous page's modal nodes with
// it. Each kind is bound once and dispatches to the handler the newest
// run registered.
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
    // In-app replacement for browser confirm(). Returns a promise that
    // resolves to {ok: boolean, extras: {id: value}}. Falls back to
    // ok=false if the user dismisses via the close button or backdrop.
    let current = null;
    const modal = document.getElementById('ryokan-confirm-modal');
    const titleEl = document.getElementById('ryokan-confirm-title');
    const bodyEl = document.getElementById('ryokan-confirm-body');
    const extrasEl = document.getElementById('ryokan-confirm-extras');
    const yesBtn = document.getElementById('ryokan-confirm-yes');
    const noBtn = document.getElementById('ryokan-confirm-no');
    // base.html always ships the modal; a page that doesn't (test
    // fixtures, an error page) must not take the rest of this file
    // down with it.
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

    // Showing and hiding is the dialog controller's (further down this
    // file). A button here records its answer and closes; the close
    // event resolves the promise, with a No when nothing was recorded,
    // which is the X, Escape or a click outside.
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
    // No key handler of its own. Enter presses the button that has the
    // focus, which is No when the dialog opens. There used to be a
    // document-level handler that answered Yes on any Enter: it ran
    // before the focused button's own click, so Enter confirmed a
    // delete with the focus sitting on No.

    window.ryokanConfirm = function (opts) {
        opts = opts || {};
        return new Promise(function (resolve) {
            // One question at a time. A second one asked while the
            // first is still open answers the first with No: it was
            // overwritten here and never answered at all, which left
            // its request waiting for good.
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
            // Destructive-action treatment: red Yes button when
            // `danger` is set, default accent otherwise. Class is
            // toggled (not replaced) so any other classes the
            // button picks up later won't be clobbered. Reset on
            // close() so the next confirm starts neutral.
            yesBtn.classList.toggle('btn-danger', !!opts.danger);
            yesBtn.classList.toggle('btn-primary', !opts.danger);
            // Build extras checkboxes. `checkbox-row` is the inline
            // tick box recipe (forms.css): the app's tick box is drawn
            // only inside the containers that rule lists, and this
            // label's class used to be `checkbox-label`, which no
            // stylesheet has, so the box was the browser's own.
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
            // Focus the No button by default so Enter doesn't surprise-confirm.
            setTimeout(function () { noBtn.focus(); }, 10);
        });
    };
})();

(function () {
    // In-app replacement for browser alert(). Returns a promise that
    // resolves when the user dismisses the modal.
    let current = null;
    const modal = document.getElementById('ryokan-alert-modal');
    const titleEl = document.getElementById('ryokan-alert-title');
    const bodyEl = document.getElementById('ryokan-alert-body');
    const okBtn = document.getElementById('ryokan-alert-ok');
    if (!modal || !titleEl || !bodyEl || !okBtn) return;

    // The promise resolves when the dialog closes, whichever way.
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
    // No key handler: OK has the focus, so Enter presses it. A
    // document-level handler closed the dialog on the keydown, the
    // controller put the focus back on the button that had opened it,
    // and the browser then delivered the same key press to that
    // button, which opened the alert again, on every Enter.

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
    // In-app replacement for browser prompt(). Returns a promise that
    // resolves to the submitted string, or null if cancelled. Optional
    // validator: (value) => errorString | null.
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

    // As for confirm: OK records the value and closes, and the close
    // event resolves the promise, with null when nothing was recorded
    // (Cancel, the X, Escape, a click outside).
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
    // Transient toast notifications. window.ryokanToast({kind, title,
    // body, category, duration, sticky, busy, log, actions}) pushes a
    // new toast into the top-right stack. kind ∈ {info, success, warn,
    // error}. Auto-dismiss after duration ms (default 4000; an error
    // has none and stays until dismissed; 0 disables auto-dismiss for
    // any kind, as `sticky: true` does). Pause on hover. `busy: true` shows a spinner next
    // to the title until `update({busy: false})` or `finalize()`. Every
    // toast is also mirrored to POST /api/logs/client so it persists in
    // the System → Logs tab after the transient UI disappears. Pass
    // `category` to classify the log row; falls back to `system` on the
    // server. Pass `log: false` to opt out of persistence (e.g. purely
    // decorative toasts).
    //
    // Toasts that say the same kind of thing share a pile (further
    // down): one card showing the newest, the edges of the older ones
    // under it, and a count. The same toast again makes no new card at
    // all; the one on screen counts it.
    //
    // Toasts follow the user across pages. base.js re-executes on every
    // boosted swap and the stack element is part of the swapped body,
    // so the live toasts are kept on `window.__ryokanToastRuntime`
    // (which survives re-execution) and re-appended to the new stack
    // with their timers, action buttons, and progress followers intact.
    // A full page load (reload, `location.href`) starts from the
    // sessionStorage record the runtime keeps of its live toasts:
    // transient ones come back with their remaining time, progress
    // toasts re-attach to their job (see `ryokanProgressToast`). Action
    // buttons do not survive a full load; their closures are gone.
    const STORAGE_KEY = 'ryokanLiveToasts';
    const KINDS = ['info', 'success', 'warn', 'error'];
    const runtime = window.__ryokanToastRuntime || (window.__ryokanToastRuntime = {
        live: [],
        restored: false,
    });
    // Piles by key (see `pileKey`). On the runtime, like the live set:
    // a pile and its element outlive this copy of the script.
    runtime.piles = runtime.piles || {};

    // Looked up on every use: a module-scope snapshot goes stale after
    // a body swap (templates/AGENTS.md).
    function getStack() {
        return document.getElementById('ryokan-toast-stack');
    }

    function persistToast(kind, category, title, body) {
        // Fire-and-forget. A failing log write must never surface
        // another toast — that would be an infinite loop on an
        // outage. Silently console-log any failure.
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

    // Write the live set to sessionStorage (same-tab, cleared when the
    // tab closes: the lifetime of "show me what I kicked off"). Called
    // on every change so a reload at any moment restores the truth.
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
            // Storage unavailable (private mode, quota): toasts still
            // work for this page, they just do not survive a reload.
        }
    }

    function forget(entry) {
        const i = runtime.live.indexOf(entry);
        if (i >= 0) runtime.live.splice(i, 1);
        save();
    }

    // ── The stack's room ─────────────────────────────────────────
    // The stack never lies over anything it could hide. In the docked
    // sidebar its room is what is left under the last entry, and the
    // sidebar ends where the stack begins (`--toast-area`, topbar.css),
    // so an entry is never under a toast: it was, System first, as soon
    // as there were more toasts than the foot of the sidebar had room
    // for. Where the entries leave less than `TOAST_FLOOR` (two cards),
    // the stack takes that much all the same and the entries scroll
    // over it.
    // Floating, its room is the stylesheet's, and it hangs under the
    // page toolbar as the toolbar is drawn (`--toolbar-now`, read by
    // modals.css): on a phone the library's takes two lines.
    //
    // More toasts than its room holds, and the stack scrolls, the
    // newest in view. (For a day it tucked the oldest away behind a
    // "3 more" line instead; the owner wanted them all there to scroll
    // to.)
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
        // Where the entries end, measured from the sidebar's top
        // whatever it is scrolled to, and its own padding under them.
        let last = nav.lastElementChild;
        while (last && !last.offsetHeight) last = last.previousElementSibling;
        const top = nav.getBoundingClientRect().top;
        const end = last ? last.getBoundingClientRect().bottom - top + nav.scrollTop : 0;
        const under = parseFloat(getComputedStyle(nav).paddingBottom) || 0;
        const limit = Math.max(Math.floor(window.innerHeight - top - end - under), TOAST_FLOOR);
        stack.style.maxHeight = limit + 'px';
    }

    // Give the stack its room, and end the sidebar where it begins.
    function sizeStack() {
        const stack = getStack();
        if (!stack) return;
        // No toast: nothing to measure. The sidebar gets its whole
        // height back, and nothing is read off the layout, since this
        // runs on every swap and a page can be 60,000 elements.
        if (!stack.querySelector('.ryokan-toast')) {
            setToastArea(0);
            if (stack.classList.contains('is-cut')) stack.classList.remove('is-cut');
            return;
        }
        stackLimit(stack);
        // Room for its scrollbar is always kept, out of its own margin
        // (modals.css), so a bar coming or going leaves every card the
        // width it was: without it a pile that opened past the stack's
        // room made all the cards narrower in the middle of moving. How
        // much room that is, is read off the stack itself; a box made
        // to ask the browser answered 0 where the stack kept 10px.
        const box = getComputedStyle(stack);
        const kept = stack.offsetWidth - stack.clientWidth
            - (parseFloat(box.borderLeftWidth) || 0) - (parseFloat(box.borderRightWidth) || 0);
        stack.style.setProperty('--toast-bar', Math.max(0, kept) + 'px');
        const docked = isDocked();
        setToastArea(docked ? stack.offsetHeight : 0);
        // A rule over the stack while something is cut off at its top:
        // its own toasts, or the sidebar's entries. Held at the height
        // it had (`togglePile`), it keeps the rule it had: a closing
        // pile's cards are still being cut off there.
        if (stack.classList.contains('is-holding')) return;
        const nav = docked ? document.getElementById('app-sidebar') : null;
        stack.classList.toggle('is-cut', stack.scrollHeight > stack.clientHeight + 1
            || !!(nav && nav.scrollHeight > nav.clientHeight + 1));
    }
    // Where the sidebar ends (`--toast-area`, topbar.css). Set on the
    // sidebar, its one reader, and only when it changes: a custom
    // property written on `<html>` restyled the whole document, every
    // time, toast or not. The sidebar is swapped with the body, so the
    // value is compared with the one this sidebar carries.
    function setToastArea(px) {
        const nav = document.getElementById('app-sidebar');
        if (!nav) return;
        const had = nav.style.getPropertyValue('--toast-area');
        if (had === px + 'px' || (!px && !had)) return;
        nav.style.setProperty('--toast-area', px + 'px');
    }

    // For the per-swap hooks, which htmx runs once for each element it
    // processes (18 times for one navigation to a series page): one
    // sizing a frame, before it is painted.
    function sizeStackSoon() {
        if (runtime.sizeQueued) return;
        runtime.sizeQueued = true;
        requestAnimationFrame(function () {
            runtime.sizeQueued = false;
            window.__ryokanSizeToasts();
        });
    }

    // The newest copy of this script's, for what outlives a copy: the
    // watchers below.
    window.__ryokanSizeToasts = sizeStack;
    if (!runtime.watching) {
        runtime.watching = true;
        window.addEventListener('resize', function () { window.__ryokanSizeToasts(); });
        if (typeof ResizeObserver === 'function') {
            // A toast's text changes, a card leaves: the stack is a
            // different height, and the sidebar ends somewhere else.
            runtime.observer = new ResizeObserver(function () { window.__ryokanSizeToasts(); });
        }
    }

    // `instant` takes it away with no leaving animation: for a toast
    // that is being replaced by its own successor (a page re-attaching
    // to a job that already has one). Says whether one was on screen.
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
    // Toasts that say the same kind of thing are one pile: a card
    // showing the newest, the edges of up to two older ones under it
    // (drawn by the stylesheet from `data-count`), and a count. Five
    // grabs in a row were five cards down the sidebar. A press on the
    // card or on its count opens the pile into its cards, and another
    // closes it; the X on a closed pile dismisses all of it.
    //
    // What piles is a plain report: an `info` or `success` toast with
    // nothing to press and no job behind it, keyed by its category
    // (toasts with none share one pile). An error or a warning never
    // goes under another card, a running job is its own card, and a
    // toast with a button keeps its button in reach.
    function pileKey(entry) {
        if (entry.sticky || entry.busy || entry.progressId || entry.hasActions) return null;
        if (entry.kind !== 'info' && entry.kind !== 'success') return null;
        return entry.category || 'general';
    }

    // The count at the end of a card's title: on the card that stands
    // for a pile, how many toasts are in it, and that is the button
    // that opens it. On any other card, how many times it was shown.
    function paintCount(entry, n, opensPile, open) {
        const b = entry.countEl;
        // A toast made by the copy of this script before piles (a tab
        // left open over an upgrade) has no count to paint.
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

    // The title's row is there for a title, or for a count to stand in.
    function paintTitleRow(entry) {
        const shown = !!entry.titleEl.textContent || !!(entry.countEl && !entry.countEl.hidden);
        entry.titleRow.style.display = shown ? '' : 'none';
    }

    // Redraw a pile from its members: who is on top, the counts, the
    // edges. An empty one goes once its last card has left the page.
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

    // Put a toast where it belongs, as the newest: on its pile, which
    // moves to the newest place with it, or straight into the stack.
    function place(entry) {
        const stack = getStack();
        const key = pileKey(entry);
        const was = entry.pile;
        if (was && was.key !== key) {
            entry.pile = null;
            was.members = was.members.filter(function (e) { return e !== entry; });
        }
        // Stamped on whatever goes into the stack, so the order can be
        // put back when the stack is rebuilt (`carryOver`).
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
        // The newest is the lowest. A stack with more than its room
        // holds scrolls to it.
        if (stack) stack.scrollTop = stack.scrollHeight;
    }

    // A toast and the ones piled with it.
    function mates(entry) {
        return entry.pile ? entry.pile.members.slice() : [entry];
    }

    function togglePile(pile) {
        if (!pile || pile.members.length < 2) return;
        const stack = getStack();
        // Where every card is drawn now, before anything moves: in the
        // middle of the last opening or closing, if it is pressed again
        // in a hurry, so the cards turn round from where they are.
        const before = stack && motionAllowed() ? cardRects(stack) : null;
        if (stack) stopPileMotion(stack);
        // Held from the press before this one: it is let go of here,
        // and this press holds it again if it has to.
        if (stack && stack.classList.contains('is-holding')) {
            runtime.holding = (runtime.holding || 0) + 1;
            stack.style.minHeight = '';
            stack.classList.remove('is-holding');
        }
        // Where the pressed pile's card stands in the window. In a
        // stack that scrolls, it is kept there (below).
        const card = pile.members[pile.members.length - 1].el;
        const stood = card.getBoundingClientRect().top;
        // To the part of a pixel: held a rounded height, the stack's
        // edge moved by the rest.
        const tall = stack ? stack.getBoundingClientRect().height : 0;
        pile.el.classList.remove('is-closing');
        pile.open = !pile.open;
        // Opened to be read: none of them runs out in the next moment.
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
        // A stack the change made shorter is held at the height it had
        // until its cards have got to where they now belong: they are
        // still drawn where they stood, in the taller box, and the
        // stack goes on cutting them off at the edge it had (so one
        // scrolled out of sight over it comes back in under that edge,
        // not down across the sidebar).
        let held = 0;
        if (stack && before && stack.getBoundingClientRect().height < tall - 0.5) {
            runtime.holding = (runtime.holding || 0) + 1;
            held = runtime.holding;
            stack.style.minHeight = tall + 'px';
            stack.classList.add('is-holding');
        }
        sizeStack();
        // The card that was pressed stays where it is: a stack that
        // scrolls is moved by as much as the layout moved the card.
        if (stack) stack.scrollTop += card.getBoundingClientRect().top - stood;
        const played = before ? playPileMotion(stack, pile, before) : [];
        if (!held) return;
        Promise.all(played.map(function (a) { return a.finished.catch(function () {}); })).then(function () {
            // Pressed again meanwhile: that press holds it now, or not.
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
    // The page is laid out as it will be at once (`syncPile`), and the
    // cards are then moved from where they stood to where they now
    // are. Nothing moves for someone who has asked for less motion.
    //
    // The cards behind the pile's card are its edges. Closed, the edges
    // are two strips the stylesheet draws; in motion each card stands
    // in for its strip: opening, it starts as that strip (the strip's
    // width, showing as far past the pile's card) and grows into its
    // place, and closing it ends as the strip, at which moment the
    // drawn ones take over. So there is never a frame with nothing
    // behind the pile's card, and no card is ever see-through. It was
    // otherwise: the edges went on the first frame and the cards faded
    // in after them, and on closing the cards had faded out before the
    // edges faded back, a blink at each end.
    //
    // Everything keeps one time and one curve, the cards and whatever
    // stood beside the pile and has to make room or take it up, so
    // nothing overtakes anything. The curve starts gently: on one that
    // starts at full speed a card stood still and was 60px further on
    // the next frame.
    const PILE_MOTION = 'ryokan-pile';
    // The strips' measures (modals.css): each shows 5px past the one
    // before it and is 6px narrower at either side.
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

    // The transform that makes a card, laid out at `now`, stand as the
    // strip of the given depth (1 is the nearest) behind the pile's
    // card at `front`: the strip's width, its far edge that much past
    // the card's, and no taller than the card that hides the rest.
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
        // Which side of its card the pile's edges are on: under it
        // where the pile opens downward, over it in the sidebar.
        const below = getComputedStyle(pile.el).flexDirection === 'column-reverse';
        const shift = function (was, now) {
            return 'translate(' + (was.left - now.left) + 'px, ' + (was.top - now.top) + 'px) scale(1, 1)';
        };
        const still = 'translate(0px, 0px) scale(1, 1)';
        const clock = opening
            ? {duration: 320, easing: 'cubic-bezier(0.3, 0.2, 0.2, 1)', id: PILE_MOTION}
            : {duration: 260, easing: 'cubic-bezier(0.4, 0, 0.2, 1)', id: PILE_MOTION};
        // Closing, the cards going back are no longer part of the
        // layout, so the pile keeps them drawn on its card
        // (`is-closing`) until they stand as its edges; then the drawn
        // edges are shown and they go.
        if (!opening) pile.el.classList.add('is-closing');
        // Where everything is laid out now, read before anything is set
        // moving: a card that is already moving answers with where it
        // is drawn.
        const after = cardRects(stack);
        const played = [];
        // What was drawn before and still is, the pile's own card too,
        // glides to where the new layout put it.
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
        // The nearest to the pile's card first: it is the first strip.
        const nearest = under.slice().reverse();
        if (opening) {
            const front = home;
            nearest.forEach(function (e, i) {
                const now = after.get(e.el);
                if (!now) return;
                // Turned round in mid-flight, it goes on from where it is.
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
                // Pressed again meanwhile: that press took it from here.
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

    // The toast on screen that already says exactly this, if any. A
    // running job and a toast with a button are never "the same again".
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
        // Never let a hovered toast run out while paused: it would
        // stay forever, since a timer never re-arms at zero.
        entry.remaining = Math.max(entry.remaining - (Date.now() - entry.timerStart), 250);
        save();
    }

    function newId() {
        return 't_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 8);
    }

    window.ryokanToast = function (opts) {
        opts = opts || {};
        const kind = KINDS.indexOf(opts.kind) >= 0 ? opts.kind : 'info';
        // `sticky: true` disables auto-dismiss — use for long-running
        // jobs where the toast represents live state and should only
        // close on explicit user action (or when `handle.finalize()`
        // upgrades it to a normal auto-dismissing toast).
        // An error stays until it is dismissed, as one a job ends on
        // does (`finalize`): gone after 4 s, a "Grab failed" was easy
        // to miss. `duration: 0` (or less) means the same for any kind.
        const sticky = !!opts.sticky
            || (opts.duration != null ? !(Number(opts.duration) > 0) : kind === 'error');
        const duration = sticky ? 0 : (opts.duration != null ? Number(opts.duration) : 4000);

        if (opts.log !== false) {
            persistToast(kind, opts.category, opts.title, opts.body);
        }

        // Optional action buttons (`opts.action` or `opts.actions: [...]`),
        // e.g. "Undo" after a recycle-bin delete.
        const actionList = (Array.isArray(opts.actions) ? opts.actions : (opts.action ? [opts.action] : []))
            .filter(function (a) { return a && a.label; });

        // The same toast again: the one on screen counts it, starts its
        // time over and comes to the front. No second card. (Each
        // showing is still its own row in the log, above.)
        const again = findRepeat(kind, opts, actionList.length > 0);
        if (again) {
            again.times = (again.times || 1) + (Number(opts.times) > 0 ? Number(opts.times) : 1);
            if (again.timer) { clearTimeout(again.timer); again.timer = null; }
            again.sticky = again.sticky || sticky;
            again.remaining = duration;
            place(again);
            // The pulse that says so is a class the card loses once it
            // has played, like the one it came in with: an element put
            // back in a page plays an animation it still carries, and
            // the card pulsed again on every navigation.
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
        // It comes in once. The class goes when the animation is done,
        // so putting the element back in a page later (`carryOver`)
        // does not play it again; a toast rebuilt after a full page
        // load was already on screen and gets none (`opts.restored`).
        if (!opts.restored) {
            toast.classList.add('ryokan-toast-entering');
            setTimeout(function () { toast.classList.remove('ryokan-toast-entering'); }, 260);
        }
        toast.setAttribute('role', kind === 'error' || kind === 'warn' ? 'alert' : 'status');

        // The kind's icon (drawn by the stylesheet), and beside it the
        // ring that stands in its place while a job runs (`setBusy`).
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
        // How many this card stands for (`paintCount`): hidden at one.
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
            // How many times it was shown, whether it has a button, and
            // the pile it is on (`place`).
            times: Number(opts.times) > 0 ? Number(opts.times) : 1,
            hasActions: actionList.length > 0,
            pile: null,
        };
        setBusy(entry, opts.busy);

        // The click handler gets a small handle so it can repaint or
        // dismiss the toast; the button removes itself on first click so
        // it can't fire twice.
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

        // A press on a card that stands for a pile, or on its count,
        // opens the pile; on a card of an open pile, closes it. Not a
        // press on the X or on a button of the toast's own.
        toast.addEventListener('click', function (ev) {
            const pressed = ev.target.closest('button, a');
            if (pressed && pressed !== countEl) return;
            togglePile(entry.pile);
        });
        // Under the pointer nothing runs out: not the card, and not the
        // ones piled under it, which would change the card's count and
        // edges while it is being read.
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
            // Mutate the live toast in place. Used by ryokanProgressToast
            // to repaint title/body/kind as stage events arrive. Does not
            // re-arm the auto-dismiss timer — a sticky toast that's been
            // updating should stay sticky until `finalize()` ends it.
            update: function (patch) { applyPatch(entry, patch); },
            // Convert a sticky toast into a terminal one that auto-dismisses
            // after `duration` ms (default 4000 for success/info, 0 for
            // warn/error so the user has time to read). Also persists the
            // final state to /api/logs/client once, matching the log
            // persistence behavior of a one-shot ryokanToast call. The
            // spinner goes with the sticky state.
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
                // A job that has ended is a plain report now, and goes
                // on its category's pile as the newest.
                if (!entry.dismissed && pileKey(entry) !== (entry.pile ? entry.pile.key : null)) {
                    place(entry);
                }
                armTimer(entry);
                save();
            },
        };
    }

    // Boosted swap: the previous body took the old stack with it. Put
    // every live toast back, timers and followers untouched. Runs now
    // (base.js re-executes with the swapped body) and on every
    // `htmx.onLoad`, so the carry-over does not depend on where the
    // script tags sit.
    function carryOver() {
        const stack = getStack();
        if (!stack) return;
        // What sits in the stack is a toast or the pile it is on. They
        // go back in the order they stood in, which is not the order
        // the toasts were made in once a pile has come to the front.
        const nodes = [];
        runtime.live.forEach(function (e) {
            if (e.dismissed) return;
            const node = e.pile ? e.pile.el : e.el;
            if (node.parentNode === stack || nodes.indexOf(node) >= 0) return;
            // Already on screen a moment ago: it is put back as it was,
            // not brought in again.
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

    // Full page load: rebuild the live set from the stored record.
    // Runs once per document, after `ryokanProgressToast` is defined
    // (progress toasts re-attach through it), so the caller below in
    // this file invokes it.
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
                // A spinner for work this page was waiting on (Refresh
                // and scan). The request that would have ended it went
                // with the old page, so brought back it spun until
                // someone closed it. The server finishes the work
                // either way.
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
    // ryokanQueueToast({...}) — persist a toast across a navigation
    // or reload. Use this instead of ryokanToast right before
    // `location.reload()` / `location.href = …`, otherwise the
    // navigation tears down the DOM ~200ms later and the toast
    // stack disappears mid-display. The block below reads the
    // queued entry on the next page load and fires it through the
    // normal ryokanToast path so persistence to /api/logs/client
    // and auto-dismiss timing are unchanged from a fresh toast.
    //
    // sessionStorage (not localStorage) is the right scope: same-tab
    // only, cleared when the tab closes — matches the lifetime of
    // a "show me the result of the action I just kicked off" toast.
    const KEY = 'ryokanPendingToast';

    window.ryokanQueueToast = function (opts) {
        if (!opts || typeof opts !== 'object') return;
        try {
            sessionStorage.setItem(KEY, JSON.stringify(opts));
        } catch (_) {
            // sessionStorage is unavailable (private mode, quota
            // exhausted) — fall back to firing the toast inline so
            // the user at least sees it briefly before the reload.
            if (window.ryokanToast) window.ryokanToast(opts);
        }
    };

    // On every page load, drain the queued toast (if any).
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
        // Malformed JSON or storage unavailable — drop the entry
        // silently so we don't loop on the same broken value.
        try { sessionStorage.removeItem(KEY); } catch (_) {}
    }
})();

// Sticky progress toast backed by /api/progress/{id}. The caller is
// expected to mint a `progressId` string, pass it as `?progress_id=`
// on the trigger endpoint, and hand it here — this helper opens the
// sticky toast, polls for events, and rolls up to a terminal state.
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
//     // Toast handles the rest — updates on stage events, closes on terminal.
window.ryokanNewProgressId = function () {
    return 'p_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 10);
};

window.ryokanProgressToast = function (opts) {
    opts = opts || {};
    if (!opts.progressId) throw new Error('ryokanProgressToast requires opts.progressId');
    // One toast per job. A full page load re-attaches a stored progress
    // toast (`__ryokanRestoreToasts`) before the page's own script
    // asks to follow the same job, and each call used to add a toast
    // (#314: the import page showed its status two and three times).
    // The newer call wins, since it carries the page's `onTerminal`.
    const followers = window.__ryokanProgressFollowers = window.__ryokanProgressFollowers || {};
    const previous = followers[opts.progressId];
    // A page that comes back to a running job (Library Import's scan)
    // asks for its toast again. The one already on screen is swapped
    // for the new one in place of being sent off and brought in again.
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
        // The spinner says "still running" until the terminal event;
        // `finalize()` clears it with the sticky state.
        busy: true,
        // Recorded so a full page load can re-attach to the job: the
        // stream replays the buffer from the start (`poll` is
        // non-destructive), so a resumed toast repaints every event.
        progressId: opts.progressId,
        restored: !!opts.restored || replaced,
        // The terminal event will persist to logs via `finalize()`.
        // Skipping the initial log write avoids a "Working…" row in
        // System → Logs that gets immediately superseded.
        log: false,
    });
    let stopped = false;
    let lastTerminal = null;
    let handle = null;
    // Apply a single ProgressEvent to the toast; track terminal so
    // close() can fire onTerminal + finalize cleanly. Shared between
    // the SSE and the polling-fallback code paths.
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
        // Always finalize so a sticky toast can't get orphaned. Two
        // cases land here:
        //   1. Normal completion: `lastTerminal` carries the success/
        //      error event the server emitted; pass it verbatim.
        //   2. Stream ended without a terminal (e.g. job swept after
        //      we lost connection, server closed cleanly because
        //      poll() returned None). Pass an empty descriptor so the
        //      toast un-stickies and dismisses on its normal timeout.
        // Skipping finalize in case 2 was an earlier bug that left
        // the toast stuck across the entire user session.
        if (lastTerminal) {
            toast.finalize({kind: lastTerminal.kind, title: lastTerminal.title, body: lastTerminal.body || ''});
        } else {
            toast.finalize({});
        }
        if (typeof opts.onTerminal === 'function') {
            try { opts.onTerminal(lastTerminal || {}); }
            catch (e) { console.warn('[ryokanProgressToast] onTerminal threw:', e); }
        }
        // For a page that did not start the job, or was loaded again
        // while it ran (`onTerminal` does not survive a full load): the
        // series page draws its rows again when a search ends.
        document.dispatchEvent(new CustomEvent('ryokan:progress-ended', {
            detail: { progressId: opts.progressId, category: opts.category || '', event: lastTerminal },
        }));
    }

    // SSE-first path. EventSource is universal in modern browsers and
    // gives us push-driven updates without burning a request per
    // 500 ms tick. The server endpoint at
    // `/api/progress/{id}/stream` (`stream_progress` in
    // `src/handlers/progress.rs`) drains the same in-memory buffer
    // the polling endpoint uses, so the two sides are interchangeable
    // and any failure in the SSE path falls back to polling on the
    // legacy endpoint without state loss.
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
            // Server emits each event as `event: progress` with a JSON
            // payload. EventSource fires one MessageEvent per SSE event
            // when listening on the named event type.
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
            // EventSource auto-reconnects on transient errors. We get
            // notified via `onerror` for *any* error, including the
            // terminal close where the server cleanly ends the stream
            // — Firefox + Chrome both fire `onerror` then move
            // readyState to CLOSED. If we already saw the terminal
            // event, that's expected; otherwise fall back to polling
            // on the legacy endpoint so a 404 / proxy interruption /
            // 500 doesn't strand the toast.
            es.addEventListener('error', function () {
                if (stopped) return;
                // readyState 2 = CLOSED. Browsers set this for both
                // server-side EOF and unrecoverable errors.
                if (es && es.readyState === 2) {
                    es.close();
                    es = null;
                    if (lastTerminal) {
                        close();
                    } else {
                        // Stream closed without a terminal event —
                        // fall through to polling so we don't lose
                        // the job's final state.
                        startPolling();
                    }
                }
            });
        } catch (e) {
            console.warn('[ryokanProgressToast] EventSource construct failed:', e);
            startPolling();
        }
    } else {
        // Browser without EventSource (none in our supported set
        // today, but cheap defensive fallback).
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

// A request htmx sent that failed says so. A handler answers an error
// as plain text on a 4xx or 5xx, which is not swapped (`noSwap`,
// base.html), so unless the element had a handler of its own
// (templates/AGENTS.md) a refused action looked like a dead button: the
// override dialog's Re-classify and Apply, an episode's bookmark with
// the server down, the Edit dialog's Save on a 500. This is the report
// for every element that has none. It stands down for an element that
// carries `hx-on::response:error` / `hx-on::error`, for a failure a
// page's own listener claimed with `preventDefault()` (read a tick
// later, so the order the listeners were added in does not matter), and
// for an answer with an `HX-Trigger`, which is the handler's own report.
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
            // The handler's own sentence. A page of markup is not one.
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

// A full page load rebuilds the toasts the previous page still had
// (see the toast runtime above). This has to run after
// `ryokanProgressToast` exists; a boosted swap is a no-op here.
if (typeof window.__ryokanRestoreToasts === 'function') {
    window.__ryokanRestoreToasts();
}

// ─── Jump to what a link names ───────────────────────────────────
//
// A link can name one setting and not only its page:
// `/settings?tab=quality#cutoff_resolution`. The fragment is an id on
// the page (a control's, since `ui::field` and the setting rows give
// every control one). Arriving with a fragment puts that setting's row
// in the middle of the view and tints it for a moment, so a hint can
// say "Cutoff resolution" as a link and not spell out the way there.
//
// The browser's own fragment scroll is not enough: it puts the target
// at the very top, under the two pinned bars, and it does nothing for
// a boosted navigation, which changes the address without loading a
// page.
//
// It runs when the address changes to one with a fragment (a page
// load, a boosted navigation, a link within the page), and never for
// a swap that leaves the address alone: a save on a page whose address
// still carries a fragment must not scroll back to it.
(function () {
    window.__ryokanJumpToFragment = function () {
        let id = '';
        try { id = decodeURIComponent(location.hash.slice(1)); } catch (_) { return false; }
        if (!id) return false;
        const el = document.getElementById(id);
        if (!el) return false;
        const row = el.closest('.form-group, .setting-row') || el;
        // A whole card can be taller than the view: start it under the
        // bars (its `scroll-margin-top`, base.css) instead of centering.
        const tall = row.getBoundingClientRect().height > window.innerHeight * 0.6;
        row.scrollIntoView({ block: tall ? 'start' : 'center' });
        row.classList.remove('is-jump-target');
        void row.offsetWidth; // so the tint starts over
        row.classList.add('is-jump-target');
        // One timer per row: a second jump to the same row inside the
        // window used to be cut short by the first jump's timer.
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
    // The browser's own scroll to the fragment can come after that, at
    // the end of the load, and would put the row back under the bars.
    window.addEventListener('load', function () {
        if (location.hash && location.href === seen) window.__ryokanJumpToFragment();
    });
    document.addEventListener('htmx:after:swap', later);
    document.addEventListener('htmx:after:settle', later);
    // A link to the very address the page is on (the same setting
    // again, after scrolling away): the address does not change, so
    // `check` saw nothing new and left the row under the bars, where
    // htmx's own scroll to the fragment puts it. Forget the address
    // and the swap that follows jumps again.
    document.addEventListener('click', function (ev) {
        const link = ev.target instanceof Element ? ev.target.closest('a[href]') : null;
        if (link && link.hash && link.href === location.href) seen = null;
    });
    // Back and Forward put the page where it was: note the address,
    // do not jump.
    window.addEventListener('popstate', function () { seen = location.href; });
    // A link within the page. It is a `popstate` first, so it cannot
    // go through `check`, which would find the address already noted.
    window.addEventListener('hashchange', function () {
        seen = location.href;
        window.__ryokanJumpToFragment();
    });
})();

// Auto-promote any `[data-ryokan-toast]` element on the page into a
// ryokanToast on DOM ready. It is how a server-rendered answer says
// what happened: an error is a banner that stays in place and a toast,
// and a success on Settings is the toast alone (its element is
// `hidden`; the banner over the form said the same thing a second time
// and pushed the page down, the owner's call). A success can carry a
// second sentence worth reading (a media server that did not answer),
// so a longer message stays up longer.
//
// Pass `log: false` so we don't re-log these: the backend already
// wrote the log row that produced the flash banner in the first
// place, so re-ingesting via /api/logs/client would double the entry.
//
// A banner that arrives by a swap is promoted too, in-page or a
// boosted navigation. It used to be only the ones a full page load
// brought: a Settings section saves by swapping its own region, so its
// "Settings saved" was a banner at the top of the form and nothing
// else, out of sight for anyone who saved from further down. Each
// element is promoted once.
//
// An error stays until it is dismissed (`ryokanToast`), but one made
// from a banner says what that banner says, and goes when an answer
// swapped into the page takes the banner away: the next save went
// through, or was refused for something else, which has its own toast.
// It stayed beside the "Settings saved" of the save that fixed it, and
// a reload brought it back. A boosted navigation takes the banner away
// too, and leaves the toast: nothing was fixed by leaving.
//
// This file runs again with every boosted page (it sits in the swapped
// body), so the set of promoted elements, the banners' toasts and the
// two listeners live on `window` and are made once; the listeners call
// whichever copy of the function is newest.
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
            // About 60 ms a character, between the usual 4 s and 12 s.
            // An error is left without one, so it stays like any other.
            const duration = kind === 'error'
                ? undefined
                : Math.min(12000, Math.max(4000, body.length * 60));
            const toast = window.ryokanToast({kind: kind, title: title, body: body, log: false, duration: duration});
            if (kind === 'error' && toast) fromBanners.push({banner: el, toast: toast});
            shown = true;
        });
        // A message that came with the address (`?msg=` after a
        // redirect) is said once: take it out of the address, or Back
        // to this page fetches it again and says "Saved" for a save
        // made a while ago (twice, as it happened), and a reload shows
        // it beside the toast that was restored.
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

// The theme. Every page arrives drawn in the saved one: the server
// writes its stylesheet link, its color scheme and its first paint
// into the `<head>` (`templates/partials/shell/theme_*.html`). But a
// `<head>` is never swapped, so when Settings saves another theme the
// answer names it in a hidden `[data-ryokan-theme]` element, and this
// puts it in force where it stands: the id on `<html>`, the browser's
// own look, and the theme's stylesheet in place of the last one. The
// old stylesheet goes only once the new one has loaded, so the page is
// never drawn in the default for the moment between.
//
// The same seam as the toasts over it: the function and the listeners
// live on `window`, made once, since this file runs again with every
// boosted page.
(function () {
    window.ryokanApplyTheme = function (theme) {
        const root = document.documentElement;
        const old = document.getElementById('theme-css');
        const href = theme.href || '';
        if (root.dataset.theme === theme.id && (old ? old.getAttribute('href') : '') === href) return;
        root.dataset.theme = theme.id;
        // The first paint's rule gave `<html>` the last theme's fill;
        // from here on it follows the tokens.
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

// Declarative confirm-on-submit. Any <form data-ryokan-confirm-title="...">
// has its submit intercepted; the in-app ryokanConfirm modal is shown
// with the configured copy, and the form only submits if the user
// confirms. Replaces the browser-native `onclick="return confirm(...)"`
// pattern so destructive actions get the same dark-themed dialog as
// the rest of the app instead of a system-styled popup that doesn't
// match.
//
// Supported attributes:
//   data-ryokan-confirm-title    (required — picking up the attr is
//                                 the opt-in signal)
//   data-ryokan-confirm-body     ("Are you sure?" if absent)
//   data-ryokan-confirm-yes      ("Yes")
//   data-ryokan-confirm-no       ("Cancel")
//   data-ryokan-confirm-danger   (any truthy value tints the Yes
//                                 button red — use for destructive
//                                 actions like delete / regenerate)
// Read the data-ryokan-confirm-* attributes off `elt` and call
// `window.ryokanConfirm`. Returns the resolved promise. Shared between
// the native-form submit listener (below) and the htmx:confirm bridge
// (further below) so the modal copy is configured the same way for
// both paths.
function ryokanConfirmFromAttrs(elt) {
    return window.ryokanConfirm({
        title: elt.getAttribute('data-ryokan-confirm-title') || 'Confirm',
        body: elt.getAttribute('data-ryokan-confirm-body') || 'Are you sure?',
        yesLabel: elt.getAttribute('data-ryokan-confirm-yes') || 'Yes',
        noLabel: elt.getAttribute('data-ryokan-confirm-no') || 'Cancel',
        danger: !!elt.getAttribute('data-ryokan-confirm-danger'),
    });
}

// Forms split into two paths:
//
//   1. Forms htmx drives — any hx-* verb, or boosted by the body-wide
//      `hx-boost:inherited` (every plain form except the
//      `hx-boost="false"` opt-outs) — are gated through the
//      `htmx:confirm` bridge below. Not via the submit listener:
//      htmx's own submit handler runs first, so the request would
//      already be in flight by the time we prevented anything.
//   2. Forms htmx leaves alone (`hx-boost="false"`) — the submit
//      listener intercepts, shows the modal, and calls
//      `form.submit()` on confirm.
//
// Which path applies is decided at submit time: htmx marks the
// elements it boosted on `elt._htmx.boosted`, which is not set yet
// when this DOMContentLoaded handler runs.
function ryokanFormIsHtmxDriven(form) {
    if (form._htmx && form._htmx.boosted) return true;
    return form.matches('[hx-get], [hx-post], [hx-put], [hx-patch], [hx-delete]');
}

// Bridge `data-ryokan-confirm-*` into htmx's request-confirmation hook.
//
// htmx 4 fires `htmx:confirm` only for a request whose context carries
// a confirm (`ctx.confirm`, normally from `hx-confirm`). Rather than
// sprinkle `hx-confirm` over every opt-in element, `htmx:config:request`
// (which fires before the confirm check) stamps a marker onto the
// context for any source element that opted in. The marker is never
// shown: the `htmx:confirm` listener always `preventDefault()`s for
// those elements, which tells htmx to wait for `issueRequest()` /
// `dropRequest()` instead of falling through to `window.confirm`.
// Elements without the opt-in never get a confirm and htmx never
// fires the event for them.
//
// Both listeners sit on <body> rather than per element because htmx
// processes swapped-in content automatically; per-element registration
// would miss anything added to the DOM after initial load.
//
// Registered once: this file runs again on every boosted navigation
// and `document.body` outlives them all, so a listener added per run
// asked the question once more for every page visited. The functions
// they call are this file's top-level ones, looked up by name when the
// event fires, so they are always the newest copy's.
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
    // A form htmx does not drive (inside `hx-ignore`, or
    // `hx-boost="false"`) submits natively, so its confirm is asked
    // here. By delegation, for whatever form is on the page when it is
    // submitted: this used to be bound to each form in a
    // DOMContentLoaded handler, which never runs again after a boosted
    // navigation, so a form reached that way (the custom format
    // editor's Delete, opened by clicking a card) submitted without
    // asking.
    document.addEventListener('submit', function (ev) {
        var form = ev.target;
        if (!form || !form.matches || !form.matches('form[data-ryokan-confirm-title]')) return;
        if (ryokanFormIsHtmxDriven(form)) return; // htmx:confirm bridge owns it
        ev.preventDefault();
        ryokanConfirmFromAttrs(form).then(function (result) {
            if (!result || !result.ok) return;
            // HTMLFormElement.submit() fires no submit event, so this
            // listener does not ask again.
            form.submit();
        });
    }, true);
}

// A swapped page's scripts run in the order they are written, as they do
// on a full load. htmx makes every `<script>` of an answer anew before it
// swaps it in, and a script a script made runs as soon as it arrives,
// whatever its `defer` says. In Firefox `series.js` now and then ran
// before `series_helpers.js`, stopped at the first name it lacked, and
// the page never asked how its downloads were doing.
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

// The element an `htmx:after:swap` event swapped. htmx 4 dispatches
// that event on the request's *source* element (re-pointed at the
// target when the source was detached by an outerHTML swap of its own
// section, and at `document` only if both are gone), so `ev.target`
// no longer identifies the swapped region. Section re-bind listeners
// compare this instead.
window.ryokanSwapTargetId = function (ev) {
    var ctx = ev && ev.detail && ev.detail.ctx;
    var target = ctx && ctx.target;
    return (target && target.id) || '';
};

// HTML-escape a string for safe concatenation into an `innerHTML`
// sink. Use this wherever a user-controlled value (release title, CF
// name, fetched error message, etc.) flows into a template literal
// that's assigned to `.innerHTML`. Prefer DOM APIs (textContent,
// createElement) for new code where feasible; this helper exists for
// the "I'm building an HTML string with 5 interpolations and only
// two of them are user-controlled" case.
window.ryokanEscapeHtml = function (value) {
    if (value == null) return '';
    return String(value)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
};

// Generic copy-to-clipboard helper. `text` is the string to copy;
// `btn` is the optional button to flash a confirmation on. Falls back
// to a toast when the clipboard API is unavailable (HTTP contexts
// without a secure origin don't expose navigator.clipboard).
window.ryokanCopy = function (text, btn) {
    if (text == null || text === '') return Promise.resolve();
    // No in-button flash — the toast carries the success/failure
    // feedback. The previous flash mutated `btn.innerHTML` to swap
    // the SVG for "Copied!" text and back; on icon-only buttons
    // (downloads queue actions, settings API-key copy) the
    // round-trip occasionally clobbered padding because any layout
    // change racing with the 1500ms restore left the button
    // visibly squashed. `btn` is now an unused parameter, kept on
    // the signature so existing call sites (`ryokanCopy(hash, this)`)
    // don't need to change.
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
    // Fallback for non-secure contexts: execCommand path.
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

// Relative timestamp rendering. Any element with a `data-ts` attribute
// gets its textContent replaced by a humanized delta ("3m ago",
// "2h ago", "in 58s") and its `title` set to an absolute UTC string.
// Ticks every 30s so stale values don't linger.
//
// Accepted formats on `data-ts`:
//   - SQLite CURRENT_TIMESTAMP ("YYYY-MM-DD HH:MM:SS", treated as UTC)
//   - ISO 8601 ("YYYY-MM-DDTHH:MM:SSZ" or with offset)
//   - Unix epoch seconds (10 digits) or ms (13 digits)
//
// Opt in by adding `data-ts="{{ grab.grabbed_at }}"` and leaving the
// element's textContent empty (or a placeholder that will be replaced).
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
            // For very old timestamps, show a short date instead of "... ago"
            const text = rel === null ? abs.slice(0, 10) : rel;
            // Only what changed is written: this runs every 30 s and
            // after every htmx load, and a text node replaced with the
            // same words still sends the browser back to layout.
            if (el.textContent !== text) el.textContent = text;
            if (el.getAttribute('title') !== abs) el.setAttribute('title', abs);
            // Stamp the "rendered" marker so the CSS rule
            // `[data-ts]:not([data-ts-rendered]) { visibility: hidden }`
            // in base.css flips the element visible. Without this
            // marker (and the matching CSS rule), the raw `data-ts`
            // textContent flashes briefly between body-swap and the
            // first refresh tick — visible on every boost-nav to
            // /search, /downloads, /series. The visibility-hidden
            // approach preserves layout (column widths don't reflow)
            // so the flip is just a content reveal, no jolt.
            if (!el.hasAttribute('data-ts-rendered')) el.setAttribute('data-ts-rendered', '1');
        });
    }

    // Expose for callers who inject new [data-ts] nodes after DOM ready.
    window.ryokanRefreshTimestamps = refresh;

    // Bound once per document. This file sits in the swapped body and
    // runs again on every boosted navigation; registered per run, the
    // 30 s interval and the onLoad hook piled up (15 navigations: 15
    // intervals and 15 refreshes per swap, never cleared) until a full
    // reload. The hooks call through `window.ryokanRefreshTimestamps`,
    // which each run reassigns, so they always reach the newest copy.
    if (!window.__ryokanTimestampRefreshBound) {
        window.__ryokanTimestampRefreshBound = true;
        const run = function () { window.ryokanRefreshTimestamps(); };
        // htmx runs its load hook once for each element it processes,
        // many times in one swap: one refresh a frame, before it is
        // painted.
        let queued = false;
        const runSoon = function () {
            if (queued) return;
            queued = true;
            requestAnimationFrame(function () { queued = false; run(); });
        };
        window.addEventListener('DOMContentLoaded', run);
        // Phase B of the hx-boost rollout — also refresh on every
        // boosted swap. Without this, navigating to a page with new
        // [data-ts] nodes via boost would leave them showing the raw
        // timestamp until the 30s `setInterval` tick caught up.
        if (window.htmx && typeof window.htmx.onLoad === 'function') {
            window.htmx.onLoad(runSoon);
        }
        setInterval(run, 30000);
    }
})();

// ── Click outside a dialog dismisses it ───────────────────────────
// Every dialog is a `.modal-backdrop` with the box inside it, so a
// click whose target is the backdrop itself landed outside the box.
// One built with the `ui::modal` macros closes through the controller
// below, which also tells the page (`ryokan:modal-close`) and puts the
// focus back. Every dialog in the app is one of those now; the rest of
// this is kept for a backdrop written without the macro (a fixture, a
// page from before it): press its X if it has one, so its own teardown
// runs, and hide it only when it has none.
// The mousedown check keeps a text selection that starts inside the
// box and ends on the backdrop from counting as a dismiss.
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
// A dialog built with the `modal` macro (templates/ui.html) is a
// `.modal-backdrop[data-modal]` and needs no script of its own to
// open or close:
//
//   - `data-modal-open="<id>"` on a button opens it;
//   - `data-modal-close` on anything inside closes it (the header's X
//     has it; add it to a Cancel or Close button);
//   - Escape closes the one on top, and so does a click on the
//     backdrop (the handler above);
//   - a script calls `ryokanModal.open(id)` / `ryokanModal.close(id)`,
//     or `ryokanModal.load(id, url, title)` to fetch its content first;
//     `isOpen(id)` and `anyOpen()` say what is showing;
//   - `ryokanModal.opening(id)` is the opening on screen: a value that
//     is new each time the dialog opens and null while it is closed. A
//     request sent from a dialog keeps it, and its answer closes the
//     dialog or writes into it only when `opening(id)` is still that
//     value. By then the dialog may have been closed and opened for
//     something else, on this page or the next one.
//
// A page that has something to do when its dialog opens or closes
// listens on the backdrop for `ryokan:modal-open` / `ryokan:modal-close`
// (both bubble). Calling `preventDefault()` on the close event keeps
// the dialog open, for one that must not be dismissed mid-save.
//
// Whether a dialog is open is read from its `style.display`, as it
// always was, so older code that sets that directly keeps working
// (a form's `hx-on` that hides its dialog after a save, say). Every
// dialog is a `ui::modal` now; a backdrop without `data-modal` is not
// the controller's, and is left to whatever script it has.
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
        // Where focus goes back to. Kept on the element so it survives
        // this file running again on a boosted navigation. A dialog
        // that is already open keeps the one it has: by now the focus
        // is inside it, and that is not where it should return to.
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
        // The opener may have been swapped out while the dialog was
        // open (creating an API key re-renders the list its "Create"
        // tile is in). Its replacement has the same id.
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
    // Whether any dialog is showing: for a page-wide shortcut that has
    // no business under one.
    function anyOpen() {
        var all = document.querySelectorAll('.modal-backdrop');
        for (var i = 0; i < all.length; i++) if (isOpen(all[i])) return true;
        return false;
    }
    // A dialog whose content is fetched each time it opens (the Settings
    // and System editors: one dialog, an Add form or a row's Edit form).
    // By convention the heading is `#<id>-title` and the content goes
    // into `#<id>-body`. The body is emptied first so the last form does
    // not show while the new one is on its way, and the dialog opens at
    // once so the click is answered before the fetch is.
    function load(target, url, title) {
        var m = resolve(target);
        if (!m) return null;
        var heading = document.getElementById(m.id + '-title');
        if (heading && typeof title === 'string' && title.length > 0) heading.textContent = title;
        var body = document.getElementById(m.id + '-body');
        if (body) body.innerHTML = '';
        open(m);
        if (body && window.htmx) {
            // The dialog's own body is the request's source, and a new
            // load replaces one still out. With no source htmx queues
            // every such request on `document.body`, one running and
            // one waiting, and drops the rest: three rows opened in
            // quick succession left the third dialog empty, or showed
            // the second row's form under the third row's heading.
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
    // On `window`, which hears a key after every `document` listener
    // has: a popover or menu inside the dialog that closes on Escape
    // claims the key first (`preventDefault`), whatever order the
    // scripts loaded in, and the dialog stays. The dialog on top is the
    // last open backdrop in the document, since they share a z-index;
    // if that one is not ours, its own script has the key.
    function topOpen() {
        var all = document.querySelectorAll('.modal-backdrop');
        for (var i = all.length - 1; i >= 0; i--) {
            if (window.ryokanModal.isOpen(all[i])) return all[i];
        }
        return null;
    }
    window.addEventListener('keydown', function (ev) {
        // A key pressed while an input method is composing is its own
        // (Escape there cancels a conversion, not the dialog).
        if (ev.isComposing || ev.keyCode === 229) return;
        if (ev.key === 'Tab') {
            // Tab stays inside the dialog on top. Without this it
            // walked on into the page behind the backdrop, where Enter
            // on a link navigated away with the dialog still waiting.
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
                // On the box itself (where opening puts it), or outside.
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
// <details class="score-details"> renders on the search page, in the
// series page's interactive-search modal, and in the Wanted page's.
// Close any open one when the user clicks outside it or presses
// Escape, and lift the panel to `position: fixed` on open when the
// expander sits inside an overflow-clipping ancestor (a modal body),
// where the absolutely positioned panel would otherwise open out of
// sight. Scroll-only edge handling: the panel always opens below the
// badge, with a viewport-aware max-height and internal scroll, and a
// left edge clamped into the viewport. Document-level listeners,
// registered once (this file loads from <head>, once per full load).
(function () {
    if (window.__ryokanScoreBreakdownInit) return;
    window.__ryokanScoreBreakdownInit = true;
    function closeAllOpenBreakdowns(except) {
        document.querySelectorAll('details.score-details[open]').forEach(function (d) {
            if (d !== except) d.removeAttribute('open');
            // Clear any inline fixed-position styles we applied on open.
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
        // Only lift to fixed-positioning when the details is inside an
        // overflow-clipping ancestor. Outside a modal the regular CSS
        // `position:absolute` works fine.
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
        // Scrolling-only strategy — no flip-above fallback. The panel
        // always opens below the badge; vertical fit is handled by
        // `max-height` + internal scroll, horizontal fit by clamping
        // `left` and capping width to the viewport. Works the same on
        // desktop and mobile: narrow viewports just get a narrower
        // panel with more internal scroll.
        const GAP = 6;
        const MARGIN = 8;
        const rect = details.getBoundingClientRect();
        const vw = window.innerWidth;
        const vh = window.innerHeight;

        const top = rect.bottom + GAP;
        const maxHeight = Math.max(120, vh - top - MARGIN);
        const maxWidth = Math.max(240, vw - 2 * MARGIN);
        // Clamp left edge to stay within the viewport; on phones the
        // panel's full width often exceeds badge.left + panel.width,
        // so also cap the width when it would otherwise overflow.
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
    // Escape closes an open breakdown and claims the key, so a page's
    // own Escape handler (the Wanted page's search modal) does not
    // close its modal in the same keypress and lose the result list.
    document.addEventListener('keydown', function (evt) {
        if (evt.key !== 'Escape' || evt.defaultPrevented) return;
        if (!document.querySelector('details.score-details[open]')) return;
        closeAllOpenBreakdowns(null);
        evt.preventDefault();
    });
    // `toggle` doesn't bubble, so we capture it at the document level.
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

// App sidebar as a drawer (at and below 900px; see topbar.css). The top
// bar's menu button opens it; the scrim, the drawer's close button and
// Escape close it. A navigation needs no handling: a boosted link swaps
// the body, and the new body's sidebar is closed.
//
// The listeners sit on `document`, which outlives every swap, so they
// are registered once (this file re-executes with each swapped body)
// and look the elements up on every event instead of holding them.
(function () {
    if (window.__ryokanSidebarBound) return;
    window.__ryokanSidebarBound = true;

    function sidebarEl() {
        return document.getElementById('app-sidebar');
    }
    // The sidebar is a drawer at 900px and under (topbar.css). Opened
    // there and then widened past it (a tablet turned on its side),
    // the class stayed on a sidebar that was docked again: the first
    // Escape in a dialog went to "closing" it, and "/" stood down.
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
            // Into the drawer, so the next Tab lands on its links.
            const first = bar.querySelector('a.side-link');
            if (first) first.focus();
        } else if (toggle && bar.contains(document.activeElement)) {
            // Back to the button that opened it, not to the page top.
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

    // "/" puts the cursor in the top bar search box from anywhere, the
    // same muscle memory as Nyaa, GitHub and the *arr stack. Skipped
    // while typing in a field, so a literal slash still works there.
    document.addEventListener('keydown', function (evt) {
        if (evt.key !== '/' || evt.ctrlKey || evt.metaKey || evt.altKey) return;
        // Not under a dialog or the phone drawer: the box is behind
        // the backdrop or the scrim there.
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

    // Button menus (`[data-menu]` holding a `[data-menu-trigger]` and a
    // `.dropdown-menu`): the library toolbar's Sort and Filter, the
    // series toolbar's Episode monitoring. The
    // trigger opens or closes its own menu and closes any other; a
    // click elsewhere or Escape closes them all. Rows are links, so
    // choosing one needs nothing from here.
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
            // Outside every menu, or on a row that acts in place
            // (`data-menu-close`: the series page's monitoring modes).
            // Rows that are links navigate, which closes it anyway.
            const inPanel = target ? target.closest('[data-menu] .dropdown-menu') : null;
            if (!inPanel || target.closest('[data-menu-close]')) {
                // A row that acts in place hides the panel it is in:
                // the focus goes back to the menu's button, not to
                // nowhere.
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
    // A page's key (`ui::key_footer`): its "i" button opens and closes
    // the key beside it. An open key is one line when its entries fit
    // on one, and one entry a line when they do not (`is-stacked`):
    // measured in a line, before the frame is drawn, as it opens and
    // as the window changes.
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
    // Closing plays the opening back (`is-closing`), and the key is
    // hidden at its end; pressed again meanwhile, it opens from there.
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
    // The keys a menu answers to, as the app's select lists do: Down and
    // Up walk its rows (on the closed button they open it, at the first
    // row or the last), Home and End go to either end, and focus that
    // leaves an open menu (Tab) closes it. They had the mouse and Escape
    // only, and a menu Tabbed out of stayed open over the page.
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
        // No element taking the focus is a click on the page (the
        // click handler's) or the window losing it: left alone.
        if (!menu || !(to instanceof Node) || menu.contains(to)) return;
        const panel = menu.querySelector('.dropdown-menu');
        if (!panel || panel.hidden) return;
        panel.hidden = true;
        const trigger = menu.querySelector('[data-menu-trigger]');
        if (trigger) trigger.setAttribute('aria-expanded', 'false');
    });

    // The top bar search box's dropdown. htmx fills
    // `#topbar-search-results` as the user types; this closes it (a
    // click anywhere else, or Escape) and lets the arrow keys walk from
    // the box through its rows and back. Emptying the element is what
    // closes it: the stylesheet hides it while `:empty`.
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
    // The keyboard's way out: when the focus leaves the box and its
    // rows (Tab past the last row), the dropdown closes with it.
    document.addEventListener('focusout', function (evt) {
        const from = evt.target instanceof Element ? evt.target.closest('.topbar-search') : null;
        if (!from) return;
        const to = evt.relatedTarget instanceof Element ? evt.relatedTarget : null;
        if (to && from.contains(to)) return;
        // Not for a click inside the box's own area, which moves the
        // focus through nothing for an instant.
        if (!to && from.matches(':hover')) return;
        closeSearch();
    });
    // An answer that arrives after the box was left (a click elsewhere
    // within the typing delay, or while the request was out) must not
    // open the dropdown again over whatever the user moved on to.
    // Nor one that arrives after Escape: the key emptied the dropdown
    // and the answer to the last keystroke filled it again a moment
    // later, with the focus still in the box. The next keystroke asks
    // again.
    document.addEventListener('htmx:after:swap', function (evt) {
        if (window.ryokanSwapTargetId(evt) !== 'topbar-search-results') return;
        const box = document.querySelector('.topbar-search');
        if (window.__ryokanSearchDismissed || (box && !box.contains(document.activeElement))) closeSearch();
    });
    document.addEventListener('input', function (evt) {
        if (evt.target instanceof Element && evt.target.closest('.topbar-search')) window.__ryokanSearchDismissed = false;
    });
    document.addEventListener('keydown', function (evt) {
        // Keys pressed while an input method is composing (choosing
        // kana or kanji candidates) belong to it.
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
// A <select>'s opened list is drawn by the browser and takes none of
// the theme. The select itself stays what it is: the form's control,
// the value scripts read and set, the element a `change` listener or
// an htmx trigger hears, and its closed look is already the field
// recipe. Only its list is replaced. Pressing one with a mouse, or
// opening one from the keyboard (Space, Alt+Down, Alt+Up, F4), is
// stopped before the browser's list appears, and the app's menu
// (`.dropdown-menu` rows, forms.css) is shown at it instead, one row
// per option. Choosing a row sets the select and sends the `input` and
// `change` a pick from the browser's list would, so no template or
// page script knows the difference.
//
// The focus never leaves the select: the rows are not buttons (they
// carry listbox roles, and a live region speaks the one the keys land
// on), the arrow keys move a mark over them, Enter or Space takes the marked
// row, typing jumps to a row by its first letters, and Escape, Tab, a
// click elsewhere or a resize closes the list. The menu is fixed to
// the window and appended to <body>, so a dialog's or a table's
// overflow cannot clip it; it opens upward where there is more room
// above, and follows its select when something scrolls.
//
// Left to the browser on purpose: a touch or pen press (the platform's
// picker is the right control there), `multiple` and `size` lists, the
// arrow keys on a closed select (they change it with no list, which is
// also what a screen reader follows), a page with no script, and a
// select marked `data-native-list`.
//
// Bound once: this file runs again on every boosted navigation.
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

    // What a screen reader hears. The rows are never focused (the
    // focus stays on the select), so a row the keys land on is spoken
    // through a live region; without it the list opened and moved in
    // silence, and Enter took a row nobody had heard.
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

    // `speak` is set by the keyboard paths: a row under the pointer is
    // not read out.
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

    // The next row that can be chosen, from `from` in steps of `step`.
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
        // The select's own text size and, beside a form field, its
        // taller rows.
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
            // A press in the list must not take the focus off the
            // select; the row is taken on the click.
            ev.preventDefault();
            return;
        }
        var select = target ? target.closest('select') : null;
        if (!select || !ours(select) || ev.button !== 0 || lastPointer !== 'mouse') {
            closeList();
            return;
        }
        // This is what keeps the browser's list from opening. It also
        // stops the press from focusing the select, so that is done
        // here, without the scroll a focus brings (the press is on the
        // select already, and a scroll would move it from under the
        // list).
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

    // In the capture phase, so an Escape that closes the list is
    // claimed before the menus, the drawer and (on `window`) the dialog
    // controller see it.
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
            // The marked row can be one that is off (a placeholder
            // that is the select's current value): Enter then did
            // nothing and the list stayed open.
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
            // Typing goes to a row by its first letters; one letter
            // typed again walks the rows that start with it.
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
    // The page, a dialog or a table scrolled under the list: it stays
    // at its select, and goes once the select has left the window.
    window.addEventListener('scroll', function (ev) {
        if (!open || (ev.target instanceof Node && open.menu.contains(ev.target))) return;
        var at = open.select.getBoundingClientRect();
        if (at.bottom < 0 || at.top > window.innerHeight) closeList(); else place();
    }, true);
    window.addEventListener('resize', closeList);
    // A swap can take the select away, or the whole body with the list
    // in it.
    document.addEventListener('htmx:before:swap', closeList);
})();
