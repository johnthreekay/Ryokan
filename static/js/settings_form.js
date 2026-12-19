// A section that is one form: Settings' General, Quality & Releases and
// Connections, and System → Debug. Each is one form
// (`#settings-<section>-form`) whose Save is in the page toolbar. Its
// own file so the System page can load it without the rest of
// settings.js; Debug had the toolbar Save and none of this, so nothing
// said a change was unsaved and leaving dropped it.
// Three things follow the form's state, all from one refresh:
//
//  1. Unsaved changes. The toolbar's Save is the filled button while
//     what the form would post differs from what it held when it arrived,
//     and leaving the page then asks first (a link in the app, Back or
//     Forward, a search from the top bar, or the browser's own prompt
//     for a reload or a closed tab). Nothing said
//     so before, and an edit was dropped without a word on the way to
//     another section. (The guard that stood here watched
//     `form[action="/settings"]`, the bulk form the three subforms
//     replaced, so it had matched nothing since.)
//  2. What a switch turns off. A setting that has no effect while
//     another is off is dimmed and says why on hover; it stays
//     editable, and is still posted, so it can be set up beforehand.
//  3. Refresh Library is off while the media server's fields differ
//     from the saved ones: it works on the saved connection, and Test
//     beside it on what is typed.
//  4. A setting named after a choice (the media server's files switch,
//     which is NFOs for one Type and Plex's own file for another) takes
//     the picked option's name for it. The names are the server's: the
//     row is drawn with the saved one, and each option carries its own
//     (`data-follower-name`).
//
// A save swaps the form for a new one, so "what it held when it
// arrived" is kept on the form element itself and read the first time
// a form is seen. This file runs again on every boosted visit: the
// document's listeners are made once and call the newest functions.

// [the control that switches, by name; what it needs to be to count as
// on; the names of the settings that need it]
var RYOKAN_SETTING_NEEDS = [
    { on: 'post_processing_enabled', needs: ['post_processing_mode', 'import_stall_hours', 'import_extra_files', 'extra_file_extensions'] },
    { on: 'import_extra_files', needs: ['extra_file_extensions'] },
    { on: 'rss_master_enabled', needs: ['rss_interval_minutes'] },
    { on: 'backup_schedule', not: 'disabled', needs: ['backup_retention_count', 'backup_include_artwork'] },
    { on: 'recycle_bin_path', filled: true, needs: ['recycle_bin_age_days'] },
    { on: 'sonarr_enabled', needs: ['sonarr_api_key'] },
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

// Whether the toolbar's Save says there is something to save: the
// flat button filled in (`btn-flat-primary`, a state of the flat
// button, so it turns where it stands), and the words for a screen
// reader in the status element beside it. Set only when it changes, so
// the button's one pulse (settings.css) plays once a change and not on
// every keystroke after it.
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
    // Where the form is, for Back to put the address back to.
    form.__ryokanUrl = location.pathname + location.search + location.hash;
    if (form.__ryokanSaved === undefined) {
        // A form the page, or a save's answer, has just brought. What
        // it holds is what is saved, unless the answer was a refusal:
        // then what is saved is still what the form before it started
        // from (kept when it was submitted), and the answer holds what
        // was typed, or the saved settings again when the server could
        // not hand that back.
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

// Ask before leaving with unsaved changes. On Leave the changes are let
// go (the form counts as saved) and `go` takes the way out again, which
// now goes through.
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

// A link in the app, pressed with unsaved changes: ask first. A
// boosted navigation unloads nothing, so the browser's own prompt
// never comes for these.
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

// A search from the top bar (a boosted GET form) leaves the page too.
// A form that answers in place (`hx-get`, `hx-post`) and one in a
// dialog do not.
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

// Back or Forward. The address has already moved when htmx is about to
// fetch the page it names, and htmx is told to wait; the address is put
// back to this page's (a new entry, where the one gone to was), and on
// Leave the browser goes back to it, and htmx shows it. This page's
// address is the one the form was last seen at (`__ryokanUrl`).
//
// A second Back while the question is open is held off and nothing
// more is done. Asked twice, the address went back twice, and Leave's
// step back landed on this page again (htmx used to fire the event
// once per instance, and ran again with every boosted page).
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
    // What the form started from, kept for the answer to its save,
    // and where the first setting in view stood: the answer is a new
    // form, often with a banner over it, and the page is moved so that
    // setting stays where it was. (The browser's own scroll anchoring
    // cannot do it: the element it would hold on to is the one being
    // replaced.)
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
        // A refused save: the reason is the banner over the form, which
        // the hold below kept out of sight under the bars. It comes into
        // view instead.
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
    // A button that fills a field by script (a key's Generate, a
    // naming template's Reset) sends no input event.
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
