// Page lifecycle for per-page scripts under hx-boost.
//
// Under boost the document never unloads, so a page's timers and bindings
// must be torn down when the user navigates away and set up again on the
// way back; otherwise intervals leak and stack up. Usage:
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
// `check()` runs on every htmx.onLoad (the first load and every swap):
//   - was active, now not  -> unmount() (page left)
//   - not active, now is   -> mount() (page entered)
//   - active both times    -> unmount() then mount() if the page content
//                             was replaced (e.g. series page to series
//                             page, or Search to Wanted, which share the
//                             file picker), else nothing. Without this the
//                             new page's elements have no bindings.
// "Replaced" means a new `main.content`: a boosted navigation swaps it, a
// partial swap does not.
//
// Must load after htmx (for `htmx.onLoad`) and before any per-page script
// that calls `ryokanRegisterPageInit`.
//
// This file is in the swapped body and runs again on every boosted
// navigation, as does every registering script, so the registry lives on
// `window`. A closure registry would be a fresh empty one per run while
// the old ones stay hooked to htmx.onLoad with a dead page's closures.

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

    // A throwing mount or unmount must not stop its siblings. The
    // bookkeeping runs either way so a bad one isn't retried every pass.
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
        // A `check` that throws (e.g. a null deref on another page) counts
        // as "not this page".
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
        // One registration per name, the newest: a re-run script has new
        // closures (`session` in grab_picker.js, timer handles), and the
        // handlers bound from here on must be those, the ones the new
        // `window.*` globals belong to. A replaced copy that is still
        // mounted unmounts first with its own closures, which the new
        // copy's `unmount` knows nothing of.
        const existing = registry.findIndex(r => r.name === name);
        if (existing >= 0) {
            if (registry[existing].wasActive) unmountReg(registry[existing]);
            registry[existing] = reg;
        } else {
            registry.push(reg);
        }
        // Mount now if this is the page: on a direct load htmx.onLoad's
        // first pass has already run. On a boosted navigation this may run
        // while the old page is still in place; the pass after the swap
        // sees a different `mountedRoot` and remounts for the new page.
        if (document.readyState !== 'loading' && isActive(reg)) mountReg(reg);
    };

    function applyLifecycle() {
        const root = pageRoot();
        for (const reg of registry) {
            const active = isActive(reg);
            if (active && !reg.wasActive) {
                mountReg(reg);
            } else if (active && reg.mountedRoot !== root) {
                // Same kind of page, new elements.
                unmountReg(reg);
                mountReg(reg);
            } else if (!active && reg.wasActive) {
                unmountReg(reg);
            }
        }
    }

    // htmx loads once per document (in `<head>`) while this file re-runs
    // with every boosted page, so htmx is hooked once and the hook calls
    // the newest run's function. A burst of onLoads in one tick is one pass.
    window.__ryokanApplyLifecycle = applyLifecycle;
    function schedule() {
        if (window.__ryokanLifecyclePending) return;
        window.__ryokanLifecyclePending = true;
        Promise.resolve().then(function () {
            window.__ryokanLifecyclePending = false;
            window.__ryokanApplyLifecycle();
        });
    }

    // Without htmx (asset failed to load), one DOMContentLoaded pass so
    // the first page still mounts.
    if (window.__ryokanLifecycleHooked) return;
    window.__ryokanLifecycleHooked = true;
    if (window.htmx && typeof window.htmx.onLoad === 'function') {
        window.htmx.onLoad(schedule);
    } else {
        document.addEventListener('DOMContentLoaded', schedule);
    }
})();
