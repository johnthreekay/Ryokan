// A settings section that is one form (`#settings-<section>-form`) with
// its Save in the page toolbar: Settings' General, Quality & Releases and
// Connections, and System > Debug. A file of its own so the System page
// can load it without settings.js. One refresh keeps four things current.
//
// Unsaved changes. Save is the filled button while what the form would
// post differs from what it arrived with, and leaving asks first (an
// in-app link, Back or Forward, a top-bar search, or the browser's own
// prompt on reload or close).
//
// What a switch turns off. A setting with no effect while another is off
// is dimmed with the reason on hover. It stays editable and is still
// posted, so it can be set up beforehand.
//
// Refresh Library is disabled while the media server fields differ from
// the saved ones: it uses the saved connection (Test uses what is typed).
//
// A row named after a choice (the media server's files switch: NFOs for
// one Type, Plex's own file for another) takes the picked option's
// `data-follower-name`. The server renders the saved one.
//
// A save swaps in a new form, so the arrival snapshot is kept on the form
// element and taken the first time a form is seen. This file re-runs on
// every boosted visit: document listeners are bound once and call the
// newest functions through `window`.

// on: the switching control's name; not / filled: what counts as on
// (default: checked); needs: the settings that depend on it.
var RYOKAN_SETTING_NEEDS = [
    { on: 'post_processing_enabled', needs: ['post_processing_mode', 'import_stall_hours', 'import_extra_files', 'extra_file_extensions'] },
    { on: 'import_extra_files', needs: ['extra_file_extensions'] },
    { on: 'rss_master_enabled', needs: ['rss_interval_minutes'] },
    { on: 'backup_schedule', not: 'disabled', needs: ['backup_retention_count', 'backup_include_artwork'] },
    { on: 'recycle_bin_path', filled: true, needs: ['recycle_bin_age_days'] },
    { on: 'sonarr_enabled', needs: ['sonarr_api_key', 'sonarr_season_numbers'] },
    { on: 'radarr_enabled', needs: ['radarr_api_key'] },
];

var ryokanSettingsForm = function () {
    return document.querySelector('form.settings-form[id^="settings-"][id$="-form"]');
};

// What a save would post, as one string.
var ryokanSettingsSnapshot = function (form) {
    return new URLSearchParams(new FormData(form)).toString();
};

var ryokanSettingsIsDirty = function () {
    const form = ryokanSettingsForm();
    if (!form || form.__ryokanSaved === undefined) return false;
    return form.__ryokanSaved === null || ryokanSettingsSnapshot(form) !== form.__ryokanSaved;
};

var ryokanSettingRow = function (control) {
    return control ? control.closest('.form-group, .setting-row') : null;
};

var ryokanSettingName = function (control) {
    const row = ryokanSettingRow(control);
    const name = row ? row.querySelector('.setting-row-title, label') : null;
    return name ? name.textContent.trim() : '';
};

// Fills the toolbar's Save (`btn-flat-primary`) and sets the screen-reader
// status beside it. Touched only on a change, so the button's pulse
// (settings.css) plays once and not on every keystroke.
var ryokanSettingsMarkUnsaved = function (dirty) {
    const save = document.getElementById('settings-save');
    const mark = document.getElementById('settings-unsaved');
    if (save && save.classList.contains('btn-flat-primary') !== dirty) {
        save.classList.toggle('btn-flat-primary', dirty);
    }
    const words = dirty ? 'Unsaved changes' : '';
    if (mark && mark.textContent !== words) mark.textContent = words;
};

var ryokanSettingsRefresh = function () {
    const form = ryokanSettingsForm();
    if (!form) {
        ryokanSettingsMarkUnsaved(false);
        return;
    }
    // This page's address, for the Back guard to restore.
    form.__ryokanUrl = location.pathname + location.search + location.hash;
    if (form.__ryokanSaved === undefined) {
        // A newly arrived form holds the saved settings, unless it is a
        // refused save's answer: that holds what was typed, so the saved
        // snapshot is the previous form's (kept on submit). With none to
        // match, `null` means always dirty.
        const refused = !!(form.parentElement && form.parentElement.querySelector('.alert-error'));
        const before = window.__ryokanSettingsBefore;
        if (!refused) {
            form.__ryokanSaved = ryokanSettingsSnapshot(form);
        } else if (before && before.id === form.id) {
            form.__ryokanSaved = before.saved;
        } else {
            form.__ryokanSaved = null;
        }
    }
    ryokanSettingsMarkUnsaved(ryokanSettingsIsDirty());

    // What a switch turns off.
    const off = new Map();
    RYOKAN_SETTING_NEEDS.forEach(function (rule) {
        const master = form.elements[rule.on];
        if (!master) return;
        let on;
        if (rule.filled) on = master.value.trim() !== '';
        else if (rule.not !== undefined) on = master.value !== rule.not;
        else on = !!master.checked;
        if (on) return;
        rule.needs.forEach(function (name) {
            if (!off.has(name)) off.set(name, ryokanSettingName(master));
        });
    });
    RYOKAN_SETTING_NEEDS.forEach(function (rule) {
        rule.needs.forEach(function (name) {
            const row = ryokanSettingRow(form.elements[name]);
            if (!row) return;
            const why = off.get(name);
            row.classList.toggle('is-off', why !== undefined);
            if (why !== undefined) {
                row.title = 'Has no effect while "' + why + '" is off.';
            } else if (row.title.indexOf('Has no effect while') === 0) {
                row.removeAttribute('title');
            }
        });
    });

    // A row named after a choice.
    form.querySelectorAll('[data-name-follows]').forEach(function (control) {
        const choice = form.elements[control.dataset.nameFollows];
        const picked = choice && choice.selectedOptions ? choice.selectedOptions[0] : null;
        const row = ryokanSettingRow(control);
        const name = row ? row.querySelector('.setting-row-title') : null;
        const wanted = picked ? picked.dataset.followerName : '';
        if (name && wanted && name.textContent !== wanted) name.textContent = wanted;
    });

    // Refresh Library works on the saved connection.
    const refresh = form.querySelector('[hx-post="/api/jellyfin/refresh"]');
    if (refresh) {
        const changed = ['media_server_kind', 'jellyfin_url', 'jellyfin_api_key'].some(function (name) {
            const el = form.elements[name];
            if (!el) return false;
            if (el.tagName === 'SELECT') {
                const saved = Array.from(el.options).find(function (o) { return o.defaultSelected; });
                return el.value !== (saved ? saved.value : el.options[0].value);
            }
            return el.value !== el.defaultValue;
        });
        if (changed) {
            refresh.disabled = true;
            refresh.dataset.needsSave = '1';
            refresh.title = 'Save the connection first. Refresh Library uses the saved one.';
        } else if (refresh.dataset.needsSave === '1') {
            delete refresh.dataset.needsSave;
            refresh.disabled = false;
            refresh.removeAttribute('title');
        }
    }
};

// On Leave the form counts as saved, so `go` repeating the exit goes
// through.
var ryokanSettingsAskToLeave = function (go) {
    return window.ryokanConfirm({
        title: 'Leave without saving?',
        body: 'The changes on this page have not been saved.',
        yesLabel: 'Leave',
        noLabel: 'Stay',
        danger: true,
    }).then(function (answer) {
        if (!answer || !answer.ok) return;
        const form = ryokanSettingsForm();
        if (form) form.__ryokanSaved = ryokanSettingsSnapshot(form);
        go();
    });
};

// In-app links: a boosted navigation unloads nothing, so beforeunload
// never fires for them.
var ryokanSettingsGuardLeave = function (evt) {
    if (evt.defaultPrevented || evt.button !== 0) return;
    if (evt.metaKey || evt.ctrlKey || evt.shiftKey || evt.altKey) return;
    const link = evt.target instanceof Element ? evt.target.closest('a[href]') : null;
    if (!link || link.target === '_blank' || link.hasAttribute('download')) return;
    const href = link.getAttribute('href') || '';
    if (!href || href.charAt(0) === '#') return;
    // A link that acts in place is not a way out of the page.
    if (link.hasAttribute('hx-get') || link.hasAttribute('hx-post')) return;
    if (!ryokanSettingsIsDirty()) return;
    evt.preventDefault();
    evt.stopImmediatePropagation();
    ryokanSettingsAskToLeave(function () { link.click(); });
};

// A boosted GET form (the top-bar search) leaves the page too. In-place
// htmx forms and forms in a dialog do not.
var ryokanSettingsGuardSubmit = function (evt) {
    const form = evt.target;
    if (!(form instanceof HTMLFormElement) || evt.defaultPrevented) return;
    if ((form.getAttribute('method') || 'get').toLowerCase() !== 'get') return;
    if (form.hasAttribute('hx-get') || form.hasAttribute('hx-post')) return;
    if (form.closest('.modal-backdrop')) return;
    if (!ryokanSettingsIsDirty()) return;
    evt.preventDefault();
    evt.stopImmediatePropagation();
    ryokanSettingsAskToLeave(function () { form.requestSubmit(); });
};

// Back or Forward: the address has already moved when htmx is about to
// restore. Cancel the restore, push this page's address (`__ryokanUrl`)
// back as a new entry, and on Leave go back to the entry the user picked.
//
// A second Back while the question is open is only cancelled: asking
// twice pushes twice, and Leave's single step back lands here again.
var ryokanSettingsGuardHistory = function (evt) {
    if (!ryokanSettingsIsDirty()) return;
    if (window.__ryokanLeaveAsked) {
        evt.preventDefault();
        return;
    }
    const form = ryokanSettingsForm();
    const here = form && form.__ryokanUrl;
    if (!here) return;
    evt.preventDefault();
    window.__ryokanLeaveAsked = true;
    history.pushState({htmx: true}, '', here);
    ryokanSettingsAskToLeave(function () {
        window.__ryokanLeaveAsked = false;
        history.back();
    }).then(function () { window.__ryokanLeaveAsked = false; });
};

window.__ryokanSettingsRefresh = ryokanSettingsRefresh;
window.__ryokanSettingsIsDirty = ryokanSettingsIsDirty;
window.__ryokanSettingsGuardLeave = ryokanSettingsGuardLeave;
window.__ryokanSettingsGuardSubmit = ryokanSettingsGuardSubmit;
window.__ryokanSettingsGuardHistory = ryokanSettingsGuardHistory;
if (!window.__ryokanSettingsFormBound) {
    window.__ryokanSettingsFormBound = true;
    const refresh = function () { window.__ryokanSettingsRefresh(); };
    const later = function () { setTimeout(refresh, 0); };
    document.addEventListener('input', refresh);
    document.addEventListener('change', refresh);
    // On submit, keep the saved snapshot for the answer, and the first
    // setting in view with its position so the page can be scrolled to
    // keep it in place after the swap (often with a banner added above).
    // Browser scroll anchoring can't: its anchor is the replaced element.
    document.addEventListener('submit', function (evt) {
        const form = evt.target;
        if (!form || !form.matches || !form.matches('form.settings-form[id^="settings-"][id$="-form"]')) return;
        const before = { id: form.id, saved: form.__ryokanSaved, anchor: null, top: 0 };
        const bar = document.querySelector('.settings-toolbar') || document.querySelector('.topbar');
        const edge = bar ? bar.getBoundingClientRect().bottom : 0;
        for (const el of form.elements) {
            if (!el.name || el.type === 'hidden') continue;
            const top = el.getBoundingClientRect().top;
            if (top >= edge && top < window.innerHeight) {
                before.anchor = el.name;
                before.top = top;
                break;
            }
        }
        window.__ryokanSettingsBefore = before;
    }, true);
    document.addEventListener('htmx:after:swap', function () {
        const before = window.__ryokanSettingsBefore;
        if (!before || !before.anchor) return;
        const form = document.getElementById(before.id);
        // Only for the form that answers the save, and once.
        if (!form || form.__ryokanSaved !== undefined) return;
        const name = before.anchor;
        before.anchor = null;
        // A refused save: show the error banner instead, which holding
        // the position would leave hidden under the bars.
        const refusal = form.parentElement && form.parentElement.querySelector('.alert-error');
        if (refusal) {
            refusal.scrollIntoView({block: 'nearest'});
            return;
        }
        let el = form.elements[name];
        if (el && el.length !== undefined && !el.tagName) el = el[0];
        if (!el || !el.getBoundingClientRect) return;
        const moved = el.getBoundingClientRect().top - before.top;
        if (Math.abs(moved) >= 1) window.scrollBy(0, moved);
    });
    // A button that fills a field by script (Generate, Reset) sends no
    // input event.
    document.addEventListener('click', later);
    document.addEventListener('htmx:after:swap', later);
    // A save that never got an answer has saved nothing.
    ['htmx:response:error', 'htmx:error'].forEach(function (name) {
        document.addEventListener(name, later);
    });
    document.addEventListener('click', function (evt) { window.__ryokanSettingsGuardLeave(evt); }, true);
    document.addEventListener('submit', function (evt) { window.__ryokanSettingsGuardSubmit(evt); }, true);
    document.addEventListener('htmx:before:history:restore', function (evt) { window.__ryokanSettingsGuardHistory(evt); });
    window.addEventListener('beforeunload', function (ev) {
        if (!window.__ryokanSettingsIsDirty()) return;
        ev.preventDefault();
        ev.returnValue = '';
    });
}

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('settings-section-form', {
        check: function () { return !!ryokanSettingsForm(); },
        mount: ryokanSettingsRefresh,
    });
} else {
    ryokanSettingsRefresh();
}
