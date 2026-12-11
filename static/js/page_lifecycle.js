// Page lifecycle helper for the hx-boost rollout (Phase B).
//
// Why this exists: per-page scripts that started a `setInterval` at
// module scope (downloads.js, system.js) work fine on a fresh
// document load but leak when the user navigates AWAY via boost
// (interval keeps firing in the background, polling for elements
// that no longer exist) and double-leak when they navigate BACK
// (a second interval starts on top of the first, never the same
// reference). One `setInterval` per nav, never cleared.
//
// Pattern this exposes:
//
//   ryokanRegisterPageInit('downloads-queue', {
//       check: () => !!document.getElementById('queue-container'),
//       mount: () => { window.__downloadsQueuePoller = setInterval(loadQueue, 5000); },
//       unmount: () => {
//           clearInterval(window.__downloadsQueuePoller);
//           window.__downloadsQueuePoller = null;
//       },
//   });
//
// Each registration runs `check()` on every htmx.onLoad firing
// (initial document load + every boosted swap):
//   - was-active && !is-active  → call unmount() (page left)
//   - !was-active && is-active  → call mount() (page entered)
//   - is-active && was-active   → unmount() then mount() when the page
//                                  content was replaced meanwhile (a
//                                  move between two pages that share
//                                  the registration), nothing otherwise
//
// The third case used to be "nothing", always. A boosted move from one
// series page to another, from Search to Wanted (both hold the file
// picker), or a second search on the Search page left every per-element
// binding on the elements that had just been thrown away: the new
// page's file picker had no Confirm handler, its Search table no sort.
// "Replaced" is told by `main.content`, which a boosted navigation
// swaps with the rest of the body and a partial swap leaves alone.
//
// The boot order is important: this script must load AFTER htmx
// (so `window.htmx.onLoad` exists) and BEFORE the per-page scripts
// that call `ryokanRegisterPageInit`. base.html loads it between
// htmx and `base.js`.
//
// This file sits in the swapped body, so it runs again on every
// boosted navigation, and so does every script that registers. The
// registry is therefore kept on `window`: as a closure variable it was
// a new, empty one per run, while each earlier one stayed hooked to
// htmx.onLoad for good, checking and mounting with the closures of a
// page long gone.

(function () {
    const registry = window.__ryokanPageRegistry || (window.__ryokanPageRegistry = []);

    // What a boosted navigation replaces and a partial swap does not.
    function pageRoot() {
        return document.querySelector('main.content') || document.body;
    }

    function report(what, reg, e) {
        if (window.console && console.error) {
            console.error('ryokanRegisterPageInit ' + what + ' failed for', reg.name, e);
        }
    }

    // A throwing mount or unmount must not stop its siblings, and the
    // bookkeeping is done either way so one bad run is not retried on
    // every pass.
    function mountReg(reg) {
        try { reg.mount(); } catch (e) { report('mount', reg, e); }
        reg.wasActive = true;
        reg.mountedRoot = pageRoot();
    }
    function unmountReg(reg) {
        try { reg.unmount(); } catch (e) { report('unmount', reg, e); }
        reg.wasActive = false;
        reg.mountedRoot = null;
    }
    function isActive(reg) {
        // A `check` that throws (a null dereference on a page it was
        // not written for) counts as "not this page".
        try { return !!reg.check(); } catch (e) { report('check', reg, e); return false; }
    }

    window.ryokanRegisterPageInit = function (name, options) {
        const reg = {
            name: name,
            wasActive: false,
            mountedRoot: null,
            check: options.check,
            mount: options.mount || function () {},
            unmount: options.unmount || function () {},
        };
        // One registration per name, the newest. A script that
        // registers runs again on every boosted navigation, and its new
        // copy has its own closures (`session` in grab_picker.js, a
        // timer handle): the handlers bound from here on must be the
        // new copy's, the ones `window.openGrabPicker` and friends now
        // belong to.
        //
        // The copy being replaced may still be mounted, for the page
        // that is on its way out. It tidies up with its own closures
        // first (its heartbeat, its interval): the new copy's
        // `unmount` knows nothing of them.
        const existing = registry.findIndex(r => r.name === name);
        if (existing >= 0) {
            if (registry[existing].wasActive) unmountReg(registry[existing]);
            registry[existing] = reg;
        } else {
            registry.push(reg);
        }
        // Mount now if this is the page: on a direct load htmx.onLoad
        // has already had its first pass by the time a per-page script
        // registers. On a boosted navigation this can run while the
        // old page is still in place; the pass after the swap then
        // sees `mountedRoot` is not the page any more and mounts again
        // for the new one.
        if (document.readyState !== 'loading' && isActive(reg)) mountReg(reg);
    };

    function applyLifecycle() {
        const root = pageRoot();
        for (const reg of registry) {
            const active = isActive(reg);
            if (active && !reg.wasActive) {
                mountReg(reg);
            } else if (active && reg.mountedRoot !== root) {
                // Still this registration's page, but not the same
                // page: its elements are new.
                unmountReg(reg);
                mountReg(reg);
            } else if (!active && reg.wasActive) {
                unmountReg(reg);
            }
        }
    }

    // htmx loads once a page load (base.html's `<head>`), while this
    // file runs again with every boosted page, so htmx is hooked once
    // and the hook calls the newest run's function. Every run used to
    // hook the htmx that came with it, back when each boosted page
    // brought a new one, and a burst of hooks in one tick is still one
    // pass.
    window.__ryokanApplyLifecycle = applyLifecycle;
    function schedule() {
        if (window.__ryokanLifecyclePending) return;
        window.__ryokanLifecyclePending = true;
        Promise.resolve().then(function () {
            window.__ryokanLifecyclePending = false;
            window.__ryokanApplyLifecycle();
        });
    }

    // Wire to htmx.onLoad when available; falls back to a single
    // DOMContentLoaded firing for the rare case htmx never loads
    // (vendored asset 404, etc.) so the initial page still gets
    // its mount() call.
    if (window.__ryokanLifecycleHooked) return;
    window.__ryokanLifecycleHooked = true;
    if (window.htmx && typeof window.htmx.onLoad === 'function') {
        window.htmx.onLoad(schedule);
    } else {
        document.addEventListener('DOMContentLoaded', schedule);
    }
})();
