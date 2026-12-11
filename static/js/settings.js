// HTMX migration (issue #129) — the confirm-modal wiring for forms
// with `data-ryokan-confirm-title` lives in `base.js` now (one
// DOMContentLoaded listener for native form-POST forms + an
// `htmx:confirm` body listener for HTMX forms, both routed through
// `ryokanConfirmFromAttrs`). The IIFE that previously lived here
// was a stale duplicate that read the renamed `data-ryokan-confirm-label`
// attribute (gone since PR 131); `base.js`'s shim is the single
// source of truth for both paths.

// #11.1 — Client-side filter for the CF card grid. Matches against
// `data-cf-*` attributes on each card (name is pre-lowercased
// server-side, score/trash_id/origin match case-insensitively). Empty
// query = show all. Updates the `#cf-visible-count` pill and toggles
// the "no matches" placeholder so the grid doesn't render as a blank
// void when every card is filtered out.
function filterCfList(query) {
    const q = (query || '').trim().toLowerCase();
    const grid = document.getElementById('cf-list-tbody');
    if (!grid) return;
    const cards = grid.querySelectorAll('.cf-card:not(.cf-card-add)');
    let visible = 0;
    cards.forEach(function(card) {
        if (!q) {
            card.style.display = '';
            visible++;
            return;
        }
        const name = card.dataset.cfName || '';
        const score = (card.dataset.cfScore || '').toLowerCase();
        const trashId = card.dataset.cfTrashId || '';
        const origin = (card.dataset.cfOrigin || '').toLowerCase();
        const hit = name.includes(q)
            || score.includes(q)
            || trashId.includes(q)
            || origin.includes(q);
        card.style.display = hit ? '' : 'none';
        if (hit) visible++;
    });
    const countEl = document.getElementById('cf-visible-count');
    if (countEl) countEl.textContent = visible;
    const emptyEl = document.getElementById('cf-list-empty-filter');
    if (emptyEl) emptyEl.style.display = (visible === 0 && cards.length > 0) ? '' : 'none';
    // Hide the trailing "+ Add" tile while the user is filtering —
    // mixing it into search results reads as noise.
    const addCard = grid.querySelector('.cf-card-add');
    if (addCard) addCard.style.display = q ? 'none' : '';
}

// #11.1 stage 2 — modal editor open/close. The modal element itself is
// server-rendered with the pre-filled form when ?edit_id=N is set, so
// auto-opening is just flipping display. "+ Add Custom Format" opens a
// fresh modal — but since the form markup is tied to server-side edit
// state, clicking + on a page that's rendering in edit mode would
// open the edit form, not a blank one. Fix by clearing edit_id via a
// GET navigation first whenever the user hits + from an edit-mode page.
function openCfEditorModal() {
    const modal = document.getElementById('cf-editor-modal');
    if (!modal) return;
    // Reset the form to "Add Custom Format" shape in-place. The form
    // was server-rendered with the previous edit's values if the page
    // load had ?edit_id=N, so just flipping display:flex would show
    // those stale fields. Navigate-to-reset (the previous fix) worked
    // but required two clicks to see the empty modal. Clearing in-place
    // keeps it a single click.
    const form = modal.querySelector('form');
    if (form) {
        const hiddenId = form.querySelector('input[type="hidden"][name="id"]');
        if (hiddenId) hiddenId.remove();
        const trashDesc = form.querySelector('.cf-trash-description');
        if (trashDesc) trashDesc.remove();
        const score = form.querySelector('#cf_score');
        if (score) score.value = '0';
        const json = form.querySelector('#cf_json');
        if (json) json.value = '';
    }
    const title = document.getElementById('cf-editor-modal-title');
    if (title) title.textContent = 'Add custom format';
    const submit = document.getElementById('cf-upsert-submit');
    if (submit) submit.textContent = 'Add';
    // Hide the Delete form — nothing to delete when we haven't saved
    // yet. Leaving it visible in Add mode would let the user click
    // Delete with the previously-edited CF's hidden id still in the
    // form (server-rendered). Hiding also collapses the footer to the
    // single-button layout on the right.
    const deleteForm = document.getElementById('cf-delete-form');
    if (deleteForm) deleteForm.style.display = 'none';

    window.ryokanModal.open(modal);
    const jsonEl = document.getElementById('cf_json');
    if (jsonEl) jsonEl.focus();
}
// Opening and closing are the dialog controller's (base.js). The
// editor's first state is the server's: the partial renders it open
// when the URL has `?edit_id=N`, because a script reading the URL
// under hx-boost saw the previous page's (htmx pushes the URL after
// the swapped body's scripts run).
//
// What is left here is the tidying when it closes, however it was
// closed. Bound once on `document`, since the editor's element is new
// on every render of the section.
if (!window.__ryokanCfEditorCloseBound) {
    window.__ryokanCfEditorCloseBound = true;
    document.addEventListener('ryokan:modal-close', function(ev) {
        if (!ev.target || ev.target.id !== 'cf-editor-modal') return;
        // Drop ?edit_id=N from the URL without reloading so Cancel doesn't
        // leave the user on a URL that'd re-open the modal on refresh.
        const params = new URLSearchParams(window.location.search);
        if (params.has('edit_id')) {
            params.delete('edit_id');
            const newUrl = window.location.pathname + (params.toString() ? '?' + params.toString() : '');
            history.replaceState(null, '', newUrl);
        }
        // Drop the selected-card highlight. The class was server-rendered
        // based on ?edit_id=N, so closing without a full reload leaves the
        // highlight stuck on the originally-edited card until next refresh.
        document.querySelectorAll('.cf-card-selected').forEach(function(el) {
            el.classList.remove('cf-card-selected');
        });
    });
}

// ── Settings → Download Clients shared add/edit modal ──────────────
// One modal serves both flows. Per-card click → openDcEditModal(id,
// name); "+ Add" tile → openDcAddModal(). Each clears the modal body
// (so the previous form's content doesn't briefly show through),
// opens the modal immediately for instant feedback, and fires
// htmx.ajax() to fetch the right form body into `#dc-modal-body`.
//
// The form is rendered server-side with the kind-aware shape
// (visibility, label names, input types) baked in for the row's
// kind, so when the swap lands it's already correct — no async JS
// relabel pass on first paint, no structural flash. `applyDcKindCopy`
// handles the live kind-flip case (user toggles the dropdown after
// the modal is open), from copy the server put on the dropdown's
// options.
//
// After a successful save the form's hx-target="#dc-section" causes
// the server's section-partial response to replace the entire
// section, including the modal, at display:none with the Add form
// back in body — closing + resetting in one shot. No manual
// `hx-on::after:request="closeModal()"` needed (and removed because
// `<button>` containing block content was getting auto-closed by
// the parser, breaking the inline JS hooks anyway — the click
// handlers live on `<div role="button">` now).
function focusDcModalFirstInput() {
    const modal = document.getElementById('dc-modal');
    if (!modal || modal.style.display === 'none') return;
    const firstInput = modal.querySelector('input[type="text"], input[type="url"]');
    if (firstInput) firstInput.focus();
}
function openDcEditModal(id, name) {
    window.ryokanModal.load(
        'dc-modal',
        '/settings/download-clients/' + encodeURIComponent(id) + '/edit-form',
        'Edit ' + (name || 'download client')
    );
}
function openDcAddModal() {
    window.ryokanModal.load(
        'dc-modal',
        '/api/download-clients/add-form',
        'Add download client'
    );
}
// One-shot guard wraps every `addEventListener` at module scope in this
// file. hx-boost re-runs the script on each nav-back, so an unguarded
// `addEventListener` accumulates a copy per visit (Nth visit fires N
// callbacks). Same pattern applied to the 2 `htmx:after:settle` and 1
// `DOMContentLoaded` listeners further down the file.
if (!window.__ryokanSettingsTriggerListeners) {
    window.__ryokanSettingsTriggerListeners = true;
    // Test-connection result — server fires `ryokan-dc-test-result` via
    // HX-Trigger header (empty response body, so the modal footer's
    // button row doesn't grow to fit the message). Convert to a toast
    // that surfaces at the top of the viewport regardless of message
    // length.
    document.body.addEventListener('ryokan-dc-test-result', function (ev) {
        const detail = ev.detail || {};
        window.ryokanToast({
            kind: detail.ok ? 'success' : 'error',
            title: detail.ok ? 'Connection OK' : 'Connection failed',
            body: detail.message || '',
        });
    });
    // Indexer Test result — same shape as the DC variant. Server fires
    // `ryokan-indexer-test-result` via HX-Trigger from /api/indexers/test.
    // Used by both the modal-footer Test button (Add and Edit) and the
    // per-card Test button on the configured-indexer cards.
    // Write-only secret fields (`handlers::secret_field`): blank keeps
    // the saved value, so Clear posts the sentinel the server reads as
    // "empty it" and shows that it will.
    document.body.addEventListener('click', function (ev) {
        const btn = ev.target.closest('[data-clear-secret]');
        if (!btn) return;
        const input = document.getElementById(btn.getAttribute('data-clear-secret'));
        if (!input) return;
        input.value = '__CLEAR__';
        input.type = 'text';
        input.placeholder = '[will be cleared on save]';
    });
    document.body.addEventListener('ryokan-indexer-test-result', function (ev) {
        const detail = ev.detail || {};
        window.ryokanToast({
            kind: detail.ok ? 'success' : 'error',
            category: 'indexer',
            title: detail.ok ? 'Indexer reachable' : 'Indexer test failed',
            body: detail.message || '',
        });
    });
}
// Companion to the modal-footer Test button. htmx's `hx-disable`
// re-enables the button on htmx:after:request automatically, but we
// also want the button text to flash "Testing…" while the request is
// in flight so the user has visual feedback. No-op when called
// outside an htmx context.
window.ryokanWaitForIndexerTest = function (btn) {
    if (!btn) return;
    const original = btn.textContent;
    btn.textContent = 'Testing…';
    const restore = function () { btn.textContent = original; };
    // htmx:after:request fires once per request. Use a one-shot
    // listener scoped to this btn so concurrent Test clicks elsewhere
    // don't restore each other prematurely.
    const handler = function (ev) {
        if (ev.target === btn) {
            restore();
            btn.removeEventListener('htmx:after:request', handler);
        }
    };
    btn.addEventListener('htmx:after:request', handler);
    // Safety net: if htmx swallows the event for some reason (e.g. the
    // request errors out before sending), the disabled-elt timer
    // restores the button after 6s.
    setTimeout(function() {
        if (btn.textContent === 'Testing…') restore();
    }, 6000);
};
// ── DC modal: kind-aware credential / hint relabel ────────────────
//
// The download_clients table has one schema (name, kind, url, username,
// password, label, download_path) but five client kinds map onto it
// differently, most notably SAB, where the `password` column carries
// the API key and `username` is unused. So the form's labels, hints,
// URL placeholder and the secret field's type depend on the kind.
//
// The server renders the form for the selected kind, and puts every
// kind's copy on its `<option>` of the Kind dropdown as `data-`
// attributes (`partials/settings/download_clients/kind_options.html`,
// from `copy_for_kind` in the handler). When the user picks another
// kind, this rewrites the form from the picked option. There is no
// table of copy in this file: it used to hold a second one, kept in
// step with the handler's by hand.
//
// Wired off `data-dc-*` markers so it works for both add_form_body
// and edit_form_body without per-form duplication.
function applyDcKindCopy(form, option) {
    if (!form || !option) return;
    const copy = option.dataset;
    const kind = option.value;

    // Per-protocol "first client" auto-check on the Default checkbox.
    // The handler stamps `data-first-torrent` / `data-first-usenet`
    // on the checkbox at render time so a kind flip can re-evaluate
    // without a server round-trip. Only on a KIND CHANGE, so the user
    // can untick the box and have that stick; `dc-prev-kind` holds
    // the kind that was selected before.
    const defaultBox = form.querySelector('[data-dc-default-checkbox]');
    if (defaultBox) {
        if (form.dataset.dcPrevKind !== kind) {
            const flag = copy.protocol === 'usenet' ? defaultBox.dataset.firstUsenet : defaultBox.dataset.firstTorrent;
            // The client being edited may itself be the default for
            // its protocol. "No default exists yet" is false then
            // (this one is it), which unticked the box on any change
            // of kind, and saving handed the default to another
            // client. It stays the default while the new kind is of
            // the protocol it was the default for.
            const keepsOwnDefault = defaultBox.dataset.rowDefault === '1'
                && defaultBox.dataset.rowProtocol === copy.protocol;
            defaultBox.checked = keepsOwnDefault || flag === '1';
        }
        form.dataset.dcPrevKind = kind;
    }

    const urlInput = form.querySelector('[data-dc-url-input]');
    if (urlInput) urlInput.placeholder = copy.urlPlaceholder;
    const urlHint = form.querySelector('[data-dc-url-hint]');
    if (urlHint) urlHint.textContent = copy.urlHint;

    const usernameGroup = form.querySelector('[data-dc-username-group]');
    if (usernameGroup) usernameGroup.style.display = copy.usernameVisible === '1' ? '' : 'none';
    const usernameHint = form.querySelector('[data-dc-username-hint]');
    if (usernameHint) usernameHint.textContent = copy.usernameHint;

    const passwordLabel = form.querySelector('[data-dc-password-label]');
    if (passwordLabel) passwordLabel.textContent = copy.passwordLabel;
    const passwordInput = form.querySelector('[data-dc-password-input]');
    if (passwordInput) passwordInput.type = copy.passwordType;
    // A hint with nothing to say is left empty; the stylesheet gives
    // an empty one no room.
    const passwordHint = form.querySelector('[data-dc-password-hint]');
    if (passwordHint) passwordHint.textContent = copy.passwordHint;

    const labelLabel = form.querySelector('[data-dc-label-label]');
    if (labelLabel) labelLabel.textContent = copy.labelLabel;
    const labelHint = form.querySelector('[data-dc-label-hint]');
    if (labelHint) labelHint.textContent = copy.labelHint;
}
function bindDcKindCopyToForm(form) {
    if (!form || form.dataset.dcKindBound === '1') return;
    form.dataset.dcKindBound = '1';
    const kindSelect = form.querySelector('[data-dc-kind-select]');
    if (!kindSelect) return;
    // The form arrives rendered for its kind, Default box included, so
    // there is nothing to rewrite until the kind changes. Remember the
    // kind it arrived with: the Default box follows a change of kind,
    // not the first look at the form.
    form.dataset.dcPrevKind = kindSelect.value;
    kindSelect.addEventListener('change', function() {
        applyDcKindCopy(form, kindSelect.selectedOptions[0]);
    });
}
// One-shot guard — see top of file for rationale.
if (!window.__ryokanSettingsDcModalListeners) {
    window.__ryokanSettingsDcModalListeners = true;
    // htmx swaps the modal-body when an Edit/Add modal opens. Bind the
    // kind dropdown of every fresh body.
    document.body.addEventListener('htmx:after:settle', function(ev) {
        if (ev.target && ev.target.id === 'dc-modal-body') {
            const form = ev.target.querySelector('form');
            if (form) bindDcKindCopyToForm(form);
            // Pick up the focus the body-clear-on-open dance left
            // pending — the dialog opened before the swap
            // landed so its querySelector found nothing, and the
            // user's first keystroke would otherwise go nowhere.
            focusDcModalFirstInput();
        }
    });
    // Initial load (the section partial pre-renders the Add form body
    // so the modal opens fast on first click — see
    // download_clients/list.html
    // `{%~ include "...add_form_body.html" %}`). Bind that pre-rendered
    // form too, in case the user changes kind before any modal swap
    // fires.
    //
    // DOMContentLoaded already fired by the time hx-boost re-runs this
    // file on a nav-back, so the listener attaches but never fires
    // again. Run the apply directly to cover the boost-nav case.
    window.addEventListener('DOMContentLoaded', function() {
        document.querySelectorAll('#dc-modal-body form').forEach(bindDcKindCopyToForm);
    });
    document.querySelectorAll('#dc-modal-body form').forEach(bindDcKindCopyToForm);
}

// ── Settings → Indexers shared add/edit modal ─────────────────────
// Mirrors the DC modal flow: clear the body on click, open the
// modal immediately for instant feedback, fire htmx.ajax to fill
// the body. Indexer kind-aware copy (URL placeholder + API-key
// hint) is server-rendered for `row.kind` (see commit 723fac4),
// so the swap is correct on first paint and we don't need to
// pre-pass the relabel before opening — same one-shape-for-both
// the review pass landed on.
//
// Catalog seed cards → `openIndexerAddModal(slug, name)` fetches
// the Add form pre-filled with that seed's defaults; existing-
// indexer cards → `openIndexerEditModal(id, name)` fetches the
// row's Edit form. Both land in `#indexer-modal-body`. After a
// successful save the form's hx-target="#indexer-section" causes
// the server's section-partial response to replace the entire
// section, including the modal, at display:none — closing +
// resetting in one shot.
function focusIndexerModalFirstInput() {
    const modal = document.getElementById('indexer-modal');
    if (!modal || modal.style.display === 'none') return;
    const firstInput = modal.querySelector('input[type="text"], input[type="url"]');
    if (firstInput) firstInput.focus();
}
function openIndexerEditModal(id, name) {
    window.ryokanModal.load(
        'indexer-modal',
        '/settings/indexers/' + encodeURIComponent(id) + '/edit-form',
        'Edit ' + (name || 'indexer')
    );
}
function openNyaaEditModal() {
    window.ryokanModal.load('indexer-modal', '/settings/indexers/nyaa/edit-form', 'Nyaa');
}
function openIndexerAddModal(slug, name) {
    const url = slug
        ? '/settings/indexers/add-form?template=' + encodeURIComponent(slug)
        : '/settings/indexers/add-form';
    window.ryokanModal.load('indexer-modal', url, 'Add ' + (name || 'indexer'));
}
// ── Indexer modal: kind-aware hint relabel ────────────────────────
//
// Same idea as the download client form's `applyDcKindCopy`: the hint
// under the API Key field names the wire format ("torznab spec" or
// "newznab spec") and the URL placeholder follows the kind. The server
// renders the form for its kind and puts each kind's copy on its
// `<option>` (`partials/settings/indexers/kind_options.html`); this
// rewrites the two when the user picks the other kind.
function applyIndexerKindCopy(form, option) {
    if (!form || !option) return;
    const urlInput = form.querySelector('[data-indexer-url-input]');
    if (urlInput) urlInput.placeholder = option.dataset.urlPlaceholder;
    const apiKeyHint = form.querySelector('[data-indexer-api-key-hint]');
    if (apiKeyHint) apiKeyHint.textContent = option.dataset.apiKeyHint;
    // What only means something for a torrent (seeders, how long to
    // seed) is not shown for a usenet indexer. The fields are still
    // posted; nothing reads them for a newznab row.
    const usenet = option.value === 'newznab';
    form.querySelectorAll('[data-indexer-torrent-only]').forEach(function (row) {
        row.hidden = usenet;
    });
}
// The Download Client dropdown only offers clients of the indexer's
// protocol: a torznab indexer cannot pin to SABnzbd, nor a newznab one
// to a torrent client. The upsert handler is the authority; this keeps
// the user from picking an option that would bounce off an error on
// save. Each option carries `data-protocol` ("torrent" or "usenet")
// from the template.
//
// This used to be wired once at page load to every indexer form on the
// page. The forms have been fetched into the dialog on demand since
// then, so there were none to wire and the filter never ran. It runs
// from the same place the form's other behavior is bound.
function applyIndexerProtocolFilter(form) {
    const kindSel = form.querySelector('select[name="kind"]');
    const dcSel = form.querySelector('select[name="download_client_id"]');
    if (!kindSel || !dcSel) return;
    const wantedProto = kindSel.value === 'newznab' ? 'usenet' : 'torrent';
    let activeStillValid = false;
    for (const opt of dcSel.options) {
        // The blank "(default)" option always stays.
        if (!opt.value) continue;
        // No data-protocol means a client kind the server did not
        // recognize. Leave it visible so the user can still clear it.
        const proto = opt.dataset.protocol;
        const ok = !proto || proto === wantedProto;
        opt.hidden = !ok;
        opt.disabled = !ok;
        if (ok && opt.selected) activeStillValid = true;
    }
    // A pin to a client of the other protocol falls back to the default.
    if (!activeStillValid && dcSel.value) dcSel.value = '';
}
function bindIndexerKindCopyToForm(form) {
    if (!form || form.dataset.indexerKindBound === '1') return;
    form.dataset.indexerKindBound = '1';
    const kindSelect = form.querySelector('[data-indexer-kind-select]');
    if (!kindSelect) return;
    // The copy arrives right for the form's kind, so there is nothing
    // to rewrite until the kind changes. The client list still has to
    // be filtered now.
    applyIndexerProtocolFilter(form);
    kindSelect.addEventListener('change', function() {
        applyIndexerKindCopy(form, kindSelect.selectedOptions[0]);
        applyIndexerProtocolFilter(form);
    });
}
// ── Indexer modal: category chips ─────────────────────────────────
//
// The Edit form folds what the indexer's caps report under the
// Categories field as chips. A chip toggles its id in the comma list
// and reads as on while the list holds it, so the field stays a plain
// text input (paste a list, type an id the indexer does not report)
// and the chips are a shortcut, not the source of truth.
function indexerCategoryIds(input) {
    return input.value.split(',').map(function(s) { return s.trim(); }).filter(Boolean);
}
function paintIndexerCategoryChips(form) {
    const input = form.querySelector('[data-indexer-categories-input]');
    if (!input) return;
    const ids = indexerCategoryIds(input);
    form.querySelectorAll('.cat-chip[data-cat-id]').forEach(function(chip) {
        chip.classList.toggle('is-on', ids.indexOf(chip.dataset.catId) !== -1);
    });
}
function bindIndexerCategoryChips(form) {
    if (!form || form.dataset.indexerChipsBound === '1') return;
    form.dataset.indexerChipsBound = '1';
    const input = form.querySelector('[data-indexer-categories-input]');
    if (!input) return;
    form.addEventListener('click', function(ev) {
        const chip = ev.target.closest('.cat-chip[data-cat-id]');
        if (!chip) return;
        ev.preventDefault();
        const id = chip.dataset.catId;
        let ids = indexerCategoryIds(input);
        if (ids.indexOf(id) === -1) {
            ids.push(id);
        } else {
            ids = ids.filter(function(x) { return x !== id; });
        }
        input.value = ids.join(', ');
        paintIndexerCategoryChips(form);
    });
    input.addEventListener('input', function() { paintIndexerCategoryChips(form); });
    paintIndexerCategoryChips(form);
}
// One-shot guard — see top of file for rationale.
if (!window.__ryokanSettingsIndexerModalListener) {
    window.__ryokanSettingsIndexerModalListener = true;
    document.body.addEventListener('htmx:after:settle', function(ev) {
        if (ev.target && ev.target.id === 'indexer-modal-body') {
            const form = ev.target.querySelector('form');
            if (form) {
                bindIndexerKindCopyToForm(form);
                bindIndexerCategoryChips(form);
            }
            // Pick up focus the body-clear-on-open dance left
            // pending — the dialog opened before the swap
            // landed, so its querySelector found nothing.
            focusIndexerModalFirstInput();
        }
    });
}

// #11.4 — CF export selector. Radios pick the mode, checkboxes pick the
// ids, then two actions: download the file (via the existing GET endpoint)
// or copy the pretty-printed JSON to the clipboard (same endpoint, fetch
// then navigator.clipboard.writeText).

// #11.3 — When a JSON file is picked, read it and drop into the paste
// textarea so the user doesn't need a two-step ceremony. The server-side
// flow stays the same (POST payload → preview → resolve).
function cfImportFilePicked(input) {
    const file = input.files && input.files[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = function(ev) {
        const target = document.getElementById('cf_import_payload');
        if (target && ev.target && typeof ev.target.result === 'string') {
            target.value = ev.target.result;
            target.focus();
        }
    };
    reader.onerror = function() {
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'error', title: 'Import', body: 'Could not read the file.' });
        }
    };
    reader.readAsText(file);
}

function cfExportSelectAll(state) {
    document.querySelectorAll('input[name="cf_export_ids"]').forEach(function(cb) {
        cb.checked = state;
    });
}

function cfExportBuildUrl() {
    const mode = document.querySelector('input[name="cf_export_mode"]:checked');
    const ids = Array.from(
        document.querySelectorAll('input[name="cf_export_ids"]:checked')
    ).map(function(cb) { return cb.value; });
    const params = new URLSearchParams();
    if (mode && mode.value) params.set('mode', mode.value);
    // Only attach `ids` when the user has deselected at least one; an
    // empty `ids` param would be interpreted by the server as "all" (by
    // design — keeps curl workflows unchanged), but sending the full list
    // as the default is also harmless.
    if (ids.length > 0) params.set('ids', ids.join(','));
    const qs = params.toString();
    return '/settings/custom-formats/export' + (qs ? '?' + qs : '');
}

function cfExportDownload() {
    // Simplest possible "download file" trigger: navigate to the URL —
    // the server sets Content-Disposition: attachment and the browser
    // handles the rest. Guards against "select none, click export" by
    // bailing with a toast.
    const ids = document.querySelectorAll('input[name="cf_export_ids"]:checked');
    if (ids.length === 0) {
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'warn', title: 'Export', body: 'Select at least one Custom Format to export.' });
        }
        return;
    }
    window.location.href = cfExportBuildUrl();
}

async function cfExportClipboard(btn) {
    const ids = document.querySelectorAll('input[name="cf_export_ids"]:checked');
    if (ids.length === 0) {
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'warn', title: 'Export', body: 'Select at least one Custom Format to copy.' });
        }
        return;
    }
    const originalText = btn.textContent;
    btn.disabled = true;
    btn.textContent = 'Copying…';
    try {
        const resp = await fetch(cfExportBuildUrl(), { credentials: 'same-origin' });
        if (!resp.ok) throw new Error('HTTP ' + resp.status);
        const text = await resp.text();
        await navigator.clipboard.writeText(text);
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'success', title: 'Copied', body: ids.length + ' Custom Format(s) copied to clipboard.' });
        }
    } catch (e) {
        if (window.ryokanToast) {
            window.ryokanToast({ kind: 'error', title: 'Copy failed', body: String(e && e.message ? e.message : e) });
        }
    } finally {
        btn.disabled = false;
        btn.textContent = originalText;
    }
}

// CF test box (#18). Posts the pasted release title to
// /api/custom-formats/test and renders matched/not-matched CFs with
// the summed score. Title-based specs only — Size and SeaDex specs
// always miss here, and the section copy on the page says so.
async function runCfTest() {
    const input = document.getElementById('cf-test-input');
    const out = document.getElementById('cf-test-results');
    if (!input || !out) return;
    const title = (input.value || '').trim();
    if (!title) {
        out.style.display = 'none';
        return;
    }
    // All user-controlled strings flowing into the rendered HTML below
    // (CF names, parsed fields derived from the title the user pasted,
    // error bodies from the server) must be HTML-escaped — CF names
    // persist across requests, so a malicious CF name would otherwise
    // self-execute for any admin who ran a test.
    const esc = window.ryokanEscapeHtml;
    out.style.display = 'block';
    out.innerHTML = '<p class="form-hint">Testing…</p>';
    try {
        const r = await fetch('/api/custom-formats/test', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({release_title: title}),
        });
        const data = await r.json();
        if (!r.ok || !data.ok) {
            out.innerHTML = '<p class="form-hint">Test failed: ' + esc(data.error || r.status) + '</p>';
            return;
        }
        const parsed = data.parsed || {};
        const rows = [];
        rows.push('<p class="form-hint" style="margin-bottom:8px">Parsed: source=<code>' + esc(parsed.source || 'Unknown') + '</code>, resolution=<code>' + esc(parsed.resolution || 'Unknown') + '</code>, group=<code>' + esc(parsed.group || '(none)') + '</code>' + (parsed.is_remux ? ', <code>remux</code>' : '') + (parsed.is_bdmv ? ', <code>BDMV</code>' : '') + '</p>');
        rows.push('<p><strong>Total score: ' + Number(data.total_score) + '</strong> <span class="form-hint">' + Number(data.matched.length) + ' matched, ' + Number(data.not_matched.length) + ' not matched</span></p>');
        if (data.matched.length > 0) {
            rows.push('<div class="settings-subheading">Matched</div>');
            rows.push('<ul style="list-style:none;padding:0;margin:0 0 12px 0">');
            data.matched.forEach(cf => {
                const score = Number(cf.score);
                const sign = score > 0 ? '+' : '';
                const cls = score > 0 ? 'cf-score-positive' : (score < 0 ? 'cf-score-negative' : 'cf-score-zero');
                rows.push('<li style="padding:4px 0;display:flex;gap:10px;align-items:baseline"><span class="cf-score ' + cls + '" style="min-width:48px;text-align:right">' + sign + score + '</span><span>' + esc(cf.name) + '</span></li>');
            });
            rows.push('</ul>');
        }
        if (data.not_matched.length > 0) {
            rows.push('<details><summary class="form-hint">' + Number(data.not_matched.length) + ' CFs did not match</summary>');
            rows.push('<ul style="list-style:none;padding:0;margin:4px 0 0 0">');
            data.not_matched.forEach(cf => {
                rows.push('<li style="padding:2px 0;color:var(--text-dim);font-size:13px">' + esc(cf.name) + ' <span class="form-hint">(score ' + Number(cf.score) + ')</span></li>');
            });
            rows.push('</ul></details>');
        }
        out.innerHTML = rows.join('');
    } catch (e) {
        out.innerHTML = '<p class="form-hint">Test failed: ' + esc(e && e.message ? e.message : e) + '</p>';
    }
}

function clearCfTest() {
    const input = document.getElementById('cf-test-input');
    const out = document.getElementById('cf-test-results');
    if (input) input.value = '';
    if (out) { out.innerHTML = ''; out.style.display = 'none'; }
}

// A fresh key for the Sonarr or Radarr shim, written into its field
// (`inputId`); it is saved with the form.
function generateApiKey(inputId) {
    const chars = 'abcdefghijklmnopqrstuvwxyz0123456789';
    const buf = new Uint8Array(32);
    crypto.getRandomValues(buf);
    let key = '';
    for (let i = 0; i < 32; i++) key += chars[buf[i] % chars.length];
    const input = document.getElementById(inputId);
    input.value = key;
    // The key is in the field and nowhere else until Save.
    input.dispatchEvent(new Event('input', { bubbles: true }));
}

// API-key inputs render as type="password" so the secret isn't visible
// to anyone glancing at the admin's screen. These two helpers restore
// the workflow that masking otherwise broke: Show toggles visibility
// for verification, Copy puts the value on the clipboard so the user
// can paste straight into Seerr without ever needing to read it.
function toggleApiKeyVisibility(inputId, btn) {
    const input = document.getElementById(inputId);
    if (!input) return;
    if (input.type === 'password') {
        input.type = 'text';
        btn.textContent = 'Hide';
    } else {
        input.type = 'password';
        btn.textContent = 'Show';
    }
}

async function copyApiKey(inputId, btn) {
    const input = document.getElementById(inputId);
    if (!input || !input.value) return;
    const original = btn.textContent;
    const flash = (label, ms) => {
        btn.textContent = label;
        setTimeout(() => { btn.textContent = original; }, ms);
    };
    // navigator.clipboard.writeText needs a secure context (HTTPS or
    // localhost). Self-hosted Ryokan often runs over plain HTTP on a
    // LAN address, so fall back to surfacing the value in a text input
    // and selecting it — the user can then Ctrl+C themselves.
    try {
        await navigator.clipboard.writeText(input.value);
        flash('Copied!', 1500);
    } catch (_e) {
        input.type = 'text';
        input.focus();
        input.select();
        flash('Select & copy', 2500);
    }
    // A key that was just generated or typed is in the field and not
    // yet in Ryokan: pasted into Seerr now, it would be refused.
    if (input.value !== input.defaultValue && window.ryokanToast) {
        window.ryokanToast({
            kind: 'warn',
            title: 'This key is not saved yet',
            body: 'Press Save before using it. Until then Ryokan still expects the old key.',
            log: false,
        });
    }
}

function syncTitleLanguagePreview(lang) {
    localStorage.setItem('titleLanguage', lang);
}

// Gather the per-collision radio selections and rename text fields
// into the two newline-delimited hidden inputs that the import-resolve
// handler expects. See plan §6.2 — each line is "<index>:<action>".
function buildCfImportResolvePayload(form) {
    const rows = form.querySelectorAll('tr[data-cf-collision-idx]');
    const decisions = [];
    const renames = [];
    for (const row of rows) {
        const idx = row.getAttribute('data-cf-collision-idx');
        const chosen = row.querySelector('input[name="cf_action_' + idx + '"]:checked');
        const action = chosen ? chosen.value : 'skip';
        decisions.push(idx + ':' + action);
        if (action === 'rename') {
            const input = row.querySelector('input[name="cf_rename_' + idx + '"]');
            const newName = input ? input.value.trim() : '';
            if (!newName) {
                window.ryokanAlert({
                    title: 'Rename required',
                    body: 'Collision ' + idx + ': pick a new name or choose a different action.',
                });
                return false;
            }
            renames.push(idx + ':' + newName);
        }
    }
    form.querySelector('#cf_import_resolve_decisions').value = decisions.join('\n');
    form.querySelector('#cf_import_resolve_renames').value = renames.join('\n');
    return true;
}

// HTMX migration (issue #129, Phase 1.5 grab-bag) — testDownloadClient,
// testJellyfin, refreshJellyfin all removed. The buttons now use
// `hx-post` + `hx-include="closest form"` + `hx-target="next .dc-test-result"`
// (or `#jellyfin-test-result` for the singletons). The server returns
// the rendered partial at `templates/partials/settings/connection_test_result.html`,
// always 200 so HTMX swaps in both success and failure (the `noSwap`
// default error policy skips the swap on 4xx/5xx). Loading state via
// `hx-disable="this"` (htmx adds `disabled` for the duration of
// the request and removes it on response).

// Auto-check connection health on integrations tab load.
// The download-client status dispatches by `type` (sonarr_impl_name:
// "QBittorrent" | "Deluge" | "Transmission") so the badge lights up
// next to the correct fieldset legend regardless of which client is
// active. Only the active client's badge is populated — the others
// stay blank (no stale "Disconnected" on a client the user isn't
// even trying to use).
// Settings → Connections health-badge poller. Mounted via
// `ryokanRegisterPageInit` so the getElementById lookups happen
// AFTER htmx commits the body swap. Pre-fix this was a bare IIFE
// that ran at script-load time; under boost the script could
// finish loading before the swap settled, no badges in DOM, the
// `if (!anyClientBadge && !jellyfinHealth) return` early-exit
// fired, and the user saw blank health badges until F5.
var bindConnectionHealthBadges = function () {
    const badges = {
        QBittorrent: document.getElementById('qbit-health'),
        Deluge: document.getElementById('deluge-health'),
        Transmission: document.getElementById('transmission-health'),
        RTorrent: document.getElementById('rtorrent-health'),
    };
    const jellyfinHealth = document.getElementById('jellyfin-health');
    const anyClientBadge = Object.values(badges).some(b => b);
    if (!anyClientBadge && !jellyfinHealth) return;
    // Idempotency guard: re-mounting on the same DOM (no body
    // swap in between) would fire a duplicate /api/health request
    // and re-populate the same badges. Cheap, but a stacked fetch
    // could race itself if the user toggles tabs fast.
    const guardEl = jellyfinHealth || Object.values(badges).find(b => b);
    if (!guardEl || guardEl.dataset.ryokanHealthBound === '1') return;
    guardEl.dataset.ryokanHealthBound = '1';

    fetch('/api/health')
        .then(r => r.json())
        .then(data => {
            let activeType = null;
            if (data.download_client) {
                const dc = data.download_client;
                activeType = dc.type;
                const target = badges[dc.type];
                if (target) {
                    if (dc.ok) {
                        target.innerHTML = '<span class="log-badge log-badge-info">' + window.ryokanEscapeHtml(dc.message) + '</span>';
                    } else if (dc.message === 'Not configured') {
                        target.innerHTML = '<span class="log-badge log-badge-warn">Not configured</span>';
                    } else {
                        target.innerHTML = '<span class="log-badge log-badge-error">Disconnected</span>';
                    }
                }
            }
            // Fill non-active client badges with a neutral "Not active"
            // so the badge slot reads consistently across all four
            // fieldsets when a user toggles the dropdown to view
            // credentials for a client they haven't activated.
            Object.keys(badges).forEach(function (key) {
                const el = badges[key];
                if (!el) return;
                if (key === activeType) return;
                if (el.innerHTML.trim() !== '') return;
                el.innerHTML = '<span class="log-badge">Not active</span>';
            });
            if (jellyfinHealth && data.jellyfin) {
                if (data.jellyfin.ok) {
                    jellyfinHealth.innerHTML = '<span class="log-badge log-badge-info">' + window.ryokanEscapeHtml(data.jellyfin.message) + '</span>';
                } else if (data.jellyfin.message !== 'Not configured') {
                    jellyfinHealth.innerHTML = '<span class="log-badge log-badge-error">Disconnected</span>';
                }
            }
        })
        .catch(() => {});
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('settings-connection-health', {
        check: function () {
            return !!(document.getElementById('qbit-health')
                || document.getElementById('deluge-health')
                || document.getElementById('transmission-health')
                || document.getElementById('rtorrent-health')
                || document.getElementById('jellyfin-health'));
        },
        mount: bindConnectionHealthBadges,
    });
} else {
    bindConnectionHealthBadges();
}

// ─── Release Groups: one dialog to add a group or edit a row ────────────
//
// The dialog is in the page (`partials/settings/groups.html`). It is
// filled when it opens: from the row's pencil that opened it
// (`data-group-*`), or emptied for the toolbar's Add Group. The save is
// the same post either way, since saving an existing name updates its
// row; an edit therefore locks the name, which is the row's key.
window.__ryokanGroupDialogFill = function (modal) {
    const form = modal.querySelector('#group-edit-form');
    if (!form) return;
    const from = modal.__ryokanOpener;
    const row = from && from.dataset && from.dataset.groupName !== undefined ? from.dataset : null;
    const title = modal.querySelector('.modal-header h3');
    if (title) title.textContent = row ? 'Edit group' : 'Add group';
    const name = form.elements.group_name;
    name.value = row ? row.groupName : '';
    name.readOnly = !!row;
    form.elements.source.value = row ? row.groupSource : 'web';
    form.elements.confidence.value = row ? row.groupConfidence : '0.95';
    form.elements.notes.value = row ? row.groupNotes : '';
    // The name is the first thing to type for a new group; an edit
    // starts on what can be changed.
    const first = row ? form.elements.source : name;
    setTimeout(function () { try { first.focus({ preventScroll: true }); } catch (_) {} }, 0);
};
if (!window.__ryokanGroupDialogBound) {
    window.__ryokanGroupDialogBound = true;
    document.addEventListener('ryokan:modal-open', function (ev) {
        if (ev.target && ev.target.id === 'group-edit-modal') window.__ryokanGroupDialogFill(ev.target);
    });
}

// ─── A section that is one form: General, Quality & Releases, Connections ──
//
// Each is one form (`#settings-<tab>-form`) whose Save is in the page
// toolbar. Three things follow the form's state, all from one refresh:
//
//  1. Unsaved changes. The toolbar's Save is the filled button while
//     what the form would post differs from what it held when it arrived,
//     and leaving the page then asks first (a link in the app, or the
//     browser's own prompt for a reload or a closed tab). Nothing said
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
    window.ryokanConfirm({
        title: 'Leave without saving?',
        body: 'The changes on this page have not been saved.',
        yesLabel: 'Leave',
        noLabel: 'Stay',
        danger: true,
    }).then(function (answer) {
        if (!answer || !answer.ok) return;
        // The changes are let go: the form counts as saved, so the
        // click goes through this time.
        const form = ryokanSettingsForm();
        if (form) form.__ryokanSaved = ryokanSettingsSnapshot(form);
        link.click();
    });
};

window.__ryokanSettingsRefresh = ryokanSettingsRefresh;
window.__ryokanSettingsIsDirty = ryokanSettingsIsDirty;
window.__ryokanSettingsGuardLeave = ryokanSettingsGuardLeave;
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

// ── File naming live preview (issue #124) ────────────────────────
//
// Every keystroke in one of the three template inputs (debounced)
// posts all three to /api/settings/naming-preview and paints the
// server's verdict under each field plus the combined sample path.
// The server renders the same way it will at import time, so there
// is no JS resolver to drift. Reset puts the default template back
// and fires `input` so the dirty guard and the preview both notice.
var bindNamingPreview = function () {
    const box = document.getElementById('naming-settings');
    if (!box || box.dataset.ryokanNamingBound === '1') return;
    box.dataset.ryokanNamingBound = '1';
    const inputs = Array.from(box.querySelectorAll('input[data-naming-default]'));
    let timer = null;
    // Responses can arrive out of order under the debounce; only the
    // newest request is allowed to paint.
    let seq = 0;
    const payload = () => {
        const p = {};
        inputs.forEach((i) => { p[i.name] = i.value; });
        return p;
    };
    const paint = (data) => {
        inputs.forEach((input) => {
            const out = box.querySelector('[data-naming-preview="' + input.name + '"]');
            const f = data.fields && data.fields[input.name];
            if (!out || !f) return;
            out.textContent = f.ok ? f.preview : (f.error || '');
            out.classList.toggle('naming-preview-error', !f.ok);
        });
        const path = box.querySelector('[data-naming-path]');
        if (path) path.textContent = data.path || '';
        const warn = box.querySelector('[data-naming-warning]');
        if (warn) {
            warn.textContent = data.warning || '';
            warn.hidden = !data.warning;
        }
    };
    const refresh = async () => {
        const mine = ++seq;
        try {
            const r = await fetch('/api/settings/naming-preview', {
                method: 'POST',
                headers: {'Content-Type': 'application/json'},
                credentials: 'same-origin',
                body: JSON.stringify(payload()),
            });
            if (!r.ok) return;
            const data = await r.json();
            if (mine !== seq) return;
            paint(data);
        } catch (e) {
            // Leave the last server-rendered preview in place.
        }
    };
    const schedule = () => {
        clearTimeout(timer);
        timer = setTimeout(refresh, 250);
    };
    inputs.forEach((i) => i.addEventListener('input', schedule));
    box.querySelectorAll('[data-naming-reset]').forEach((btn) => {
        btn.addEventListener('click', () => {
            const input = box.querySelector('input[name="' + btn.getAttribute('data-naming-reset') + '"]');
            if (!input) return;
            input.value = input.dataset.namingDefault || '';
            input.dispatchEvent(new Event('input', { bubbles: true }));
        });
    });
};

if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('settings-naming-preview', {
        check: function () { return !!document.getElementById('naming-settings'); },
        mount: bindNamingPreview,
        unmount: function () {},
    });
} else {
    bindNamingPreview();
}

// The General form saves through an outerHTML swap of
// #settings-general-region, which replaces the fieldset and every
// listener bound to it, and the page lifecycle deliberately no-ops a
// re-render of the same page. Rebind from the swap event instead; the
// fresh fieldset has no bound flag, so this is a first bind, not a
// double one. Registered once per process, like the other body-level
// afterSwap handlers in this file.
if (!window.__ryokanNamingPreviewSwapListener) {
    window.__ryokanNamingPreviewSwapListener = true;
    document.body.addEventListener('htmx:after:swap', function () {
        bindNamingPreview();
    });
}

// ── External Accounts (AL / MAL, issue #62) ──────────────────────
//
// Three interactions on the Settings → Integrations → External
// Accounts card:
//
//   1. `startExternalAccountLink(provider)` — opens the provider's
//      OAuth authorize page in a new tab via Ryokan's /start endpoint
//      (which redirects), then shows a paste-modal for the user to
//      return to once they have a token/code from the broker page.
//   2. `syncWatchListNow()`: starts a sync and follows it in a
//      progress toast.
//
// The account's import options are fields of the Connections form and
// are saved with it. They used to post themselves as they were ticked.
//
// Unlink needs no script (a button in the template posts it, behind
// the shared confirm dialog), and the paste dialog is in the template
// too (`partials/settings/integrations_form.html`).

// Origin of the gh-pages-hosted broker page that AL/MAL redirect to
// after user approval. The postMessage receiver below validates
// `event.origin` against this value before reading any data.
var EXT_BROKER_ORIGIN = 'https://johnthreekay.github.io';

// Single in-flight link attempt at module scope. Holds the
// {handler, timer, provider} for the active OAuth flow so a second
// click on Link AL / Link MAL aborts the prior listener and the
// prior 10-minute cleanup timer. Without this, a user clicking
// Link AL then Link MAL before the AL flow completes would leave
// both listeners alive — and since both modals share fixed input
// IDs, the AL postMessage would auto-fill the MAL modal and
// trigger an AL submit while the user was looking at MAL.
var _extLinkAttempt = null;

function clearExtLinkAttempt() {
    if (!_extLinkAttempt) return;
    window.removeEventListener('message', _extLinkAttempt.handler);
    if (_extLinkAttempt.timer) clearTimeout(_extLinkAttempt.timer);
    if (_extLinkAttempt.hello) clearInterval(_extLinkAttempt.hello);
    _extLinkAttempt = null;
}

function startExternalAccountLink(provider) {
    // Abort any prior in-flight attempt — the user clicked Link
    // again, so the previous flow's broker postback should not be
    // accepted into the now-different modal.
    clearExtLinkAttempt();

    // Set up a one-shot postMessage listener BEFORE opening the
    // popup so a fast-completing flow (already-authenticated user,
    // already-approved app) can't deliver before we're listening.
    // Receiver validates origin + message shape; the broker page
    // parses token/state from the URL fragment/query and posts back
    // here as soon as it loads, skipping the copy-paste step.
    const expectedType = `ryokan-oauth-${provider}`;
    const handler = (event) => {
        if (event.origin !== EXT_BROKER_ORIGIN) return;
        const data = event.data || {};
        if (data.type !== expectedType) return;
        // Belt-and-suspenders: the attempt may already have been
        // cleared (timeout fired, second click came in) by the time
        // a duplicate emit lands. Only act on the still-active one.
        if (!_extLinkAttempt || _extLinkAttempt.handler !== handler) return;
        clearExtLinkAttempt();
        autoSubmitExternalAccount(provider, data);
    };
    // Auto-clean after the OAuth-state TTL (10 min) so a forgotten
    // flow doesn't leave a stale listener / timer attached for the
    // rest of the session.
    const timer = setTimeout(clearExtLinkAttempt, 10 * 60 * 1000);
    _extLinkAttempt = { handler, timer, provider };
    window.addEventListener('message', handler);

    // Open the OAuth authorize flow in a new tab so the Settings
    // page stays loaded behind it. NOT passing 'noopener' is
    // deliberate — the broker page needs `window.opener` to be set
    // so it can post values back to this tab via postMessage. The
    // popup navigates only to URLs we control (`/start` → AL/MAL
    // authorize → our gh-pages broker), so the standard tabnabbing
    // protections noopener provides aren't load-bearing here.
    const popup = window.open(`/settings/oauth/${provider}/start`, '_blank');

    // The broker hands the token only to an origin that introduced
    // itself and that the user then confirms on the broker page (any
    // page can open the authorize URL in a popup, so `window.opener`
    // alone proves nothing). Say hello until the hand-off lands or the
    // attempt ends; addressed to the broker's origin, the message is
    // dropped while the popup is still on Ryokan's /start or the
    // provider's consent screen.
    if (popup) {
        _extLinkAttempt.hello = setInterval(() => {
            if (popup.closed) {
                clearInterval(_extLinkAttempt && _extLinkAttempt.hello);
                return;
            }
            popup.postMessage({ type: 'ryokan-oauth-hello', provider }, EXT_BROKER_ORIGIN);
        }, 500);
    }
    openExternalAccountPasteModal(provider);
}

// Auto-fill the paste modal from a postMessage payload, then
// submit. Falls through to the manual paste UI if something looks
// off — value or state empty, network error on submit, etc.
function autoSubmitExternalAccount(provider, data) {
    const value = provider === 'anilist' ? data.access_token : data.code;
    const stateValue = data.state || '';
    if (!value || !stateValue) {
        console.warn('[ext-accounts] postMessage missing fields, falling back to manual paste');
        return;
    }
    const dialog = extPasteDialog(provider);
    if (!dialog) return;
    dialog.querySelector('[data-ext-paste-value]').value = value;
    dialog.querySelector('[data-ext-paste-state]').value = stateValue;
    // Tiny delay so the user catches the auto-fill visually before
    // the modal closes on success — better feedback than an instant
    // disappear.
    // Kept so that closing the dialog in that moment calls it off (the
    // close listener below): the link attempt itself is already over
    // by now, so there is nothing else left to cancel.
    window.__ryokanExtAutoSubmit = setTimeout(() => {
        window.__ryokanExtAutoSubmit = null;
        submitExternalAccountPaste(provider);
    }, 200);
}

// The dialog a Link button opens is in the template, one per provider
// (`partials/settings/integrations_form.html`, built with `ui::modal`),
// so its wording lives with the rest of the page's and closing it is
// the dialog controller's. It used to be assembled here as a string.
function extPasteDialog(provider) {
    return document.getElementById('ext-accounts-paste-' + provider);
}

function openExternalAccountPasteModal(provider) {
    const dialog = extPasteDialog(provider);
    if (!dialog) return;
    // A fresh attempt: nothing left over from the last one.
    const valueInput = dialog.querySelector('[data-ext-paste-value]');
    dialog.querySelector('[data-ext-paste-state]').value = '';
    valueInput.value = '';
    dialog.querySelector('[data-ext-paste-error]').hidden = true;
    const btn = dialog.querySelector('[data-ext-paste-submit]');
    btn.disabled = false;
    btn.textContent = 'Link';
    window.ryokanModal.open(dialog);
    valueInput.focus();
}

// Closing the dialog (Cancel, the X, Escape, a click outside) gives up
// the attempt. The dialog stays in the page now, so without this a
// reply arriving after a cancel would fill it in and link the account
// behind the user's back.
if (!window.__ryokanExtPasteCloseBound) {
    window.__ryokanExtPasteCloseBound = true;
    document.addEventListener('ryokan:modal-close', function (ev) {
        if (ev.target && ev.target.id && ev.target.id.indexOf('ext-accounts-paste-') === 0) {
            clearExtLinkAttempt();
            if (window.__ryokanExtAutoSubmit) {
                clearTimeout(window.__ryokanExtAutoSubmit);
                window.__ryokanExtAutoSubmit = null;
            }
        }
    });
}

function submitExternalAccountPaste(provider) {
    const dialog = extPasteDialog(provider);
    if (!dialog) return;
    const err = dialog.querySelector('[data-ext-paste-error]');
    const btn = dialog.querySelector('[data-ext-paste-submit]');
    const value = dialog.querySelector('[data-ext-paste-value]').value.trim();
    const stateValue = dialog.querySelector('[data-ext-paste-state]').value.trim();
    const fail = (message) => {
        err.textContent = message;
        err.hidden = false;
    };
    if (!value || !stateValue) {
        fail('Paste both the value and the state from the callback page.');
        return;
    }
    err.hidden = true;
    btn.disabled = true;
    btn.textContent = 'Linking…';
    const body = provider === 'anilist'
        ? { access_token: value, state: stateValue }
        : { code: value, state: stateValue };
    fetch(`/settings/oauth/${provider}/submit`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
    })
    .then(async (r) => {
        const text = await r.text();
        if (!r.ok) {
            // Server returns plain-text error bodies via `(StatusCode, String)`.
            const trimmed = text && text.trim();
            throw new Error(trimmed && trimmed.length > 0 ? trimmed : `Link failed (${r.status})`);
        }
    })
    .then(() => {
        // Reload so the server-rendered card reflects the new link.
        window.ryokanModal.close(dialog);
        window.location.reload();
    })
    .catch((e) => {
        fail(e && e.message ? e.message : 'Link failed');
        btn.disabled = false;
        btn.textContent = 'Link';
    });
}

// Unlink is a button in the template now: it posts through htmx, asks
// first through the shared confirm dialog (`data-ryokan-confirm-*`),
// and reloads when the server says it is done.

function syncWatchListNow() {
    if (typeof window.ryokanNewProgressId !== 'function' || typeof window.ryokanProgressToast !== 'function') {
        // Sticky-toast helpers come from base.js; if they're missing
        // it's a load-order bug, not a user-facing failure mode.
        console.error('[ext-accounts] progress toast helpers not loaded');
        return;
    }
    const progressId = window.ryokanNewProgressId();
    const toast = window.ryokanProgressToast({
        progressId,
        title: 'Watch-list sync starting…',
        category: 'external_sync',
        onTerminal: (ev) => {
            // On a successful manual sync, move the last-sync hint to
            // now right away so the user gets immediate feedback. The
            // label is a `data-ts` element like every other "time ago"
            // in the app, so base.js draws it and keeps it ticking. A
            // failed/warned sync leaves the previous timestamp
            // untouched.
            if (ev && ev.kind === 'success') {
                const nowSec = Math.floor(Date.now() / 1000);
                document.querySelectorAll('[data-ext-last-sync]').forEach((el) => {
                    el.setAttribute('data-ts', String(nowSec));
                });
                if (typeof window.ryokanRefreshTimestamps === 'function') window.ryokanRefreshTimestamps();
                // A successful sync also clears `last_sync_auth_failed`
                // server-side. The banner + legend badge are still
                // server-rendered to whatever the page-load state was,
                // so flip them in-place — without this, the user has
                // to reload Settings to see "Re-link required" go
                // away after a successful sync.
                document
                    .querySelectorAll('[data-ext-auth-banner]')
                    .forEach((el) => el.setAttribute('hidden', ''));
                document
                    .querySelectorAll('[data-ext-auth-badge="error"]')
                    .forEach((el) => el.setAttribute('hidden', ''));
                document
                    .querySelectorAll('[data-ext-auth-badge="ok"]')
                    .forEach((el) => el.removeAttribute('hidden'));
            }
        },
    });
    fetch('/settings/oauth/sync-now', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ progress_id: progressId }),
    })
        .then((r) =>
            // Defense in depth: finalize the toast if the response is
            // a non-2xx OR if the body fails to parse. The handler
            // always emits JSON now, but a future regression that
            // serves a plain-text body must not leave the toast
            // spinning indefinitely (worst possible failure mode —
            // looks like work is happening when nothing is).
            r
                .json()
                .catch(() => ({ ok: false, error: 'Server returned an unparseable response.' }))
                .then((data) => ({ ok: r.ok, data }))
        )
        .then(({ ok, data }) => {
            // The sync runs in the background; the toast finalizes off
            // the progress feed when the request succeeded. A bad-
            // state response (account unlinked between page load and
            // click, or a transport-level error) finalizes here.
            if (!ok || (data && data.ok === false)) {
                toast.finalize({
                    kind: 'error',
                    title: 'Sync could not start',
                    body: (data && data.error) || 'Try reloading the Settings page.',
                });
            }
        })
        .catch((err) => {
            toast.finalize({ kind: 'error', title: 'Sync request failed', body: String(err) });
        });
}

// ─── Issue #114 — scoped API keys ────────────────────────────────
//
// The Settings → API Keys tab. The list and everything that changes it
// is the server's: creating a key, switching one on or off and deleting
// one are htmx posts to `/settings/api-keys/*` that answer with the
// cards again (`templates/partials/settings/api_keys_cards.html`).
// This file used to rebuild each card from JSON, a second copy of that
// template that had to be kept in step by hand.
//
// What is left needs a script:
//   - Show and Copy, which fetch the key and put it in the row or on
//     the clipboard. The key is never in the page's markup.
//   - The admin scope, which stands for all the others: ticking it
//     unticks and dims them.
//   - Putting the create dialog back to an empty form when it opens.
//   - The comma-separated `scopes` field the create form sends.
//   - Putting a switch back when its post fails, and saying so when a
//     create or a delete could not be sent.
//
// Every listener is on `document`, bound once: the cards are swapped
// in and out, and nothing here holds on to an element.

// The create form's scope boxes as the one `scopes` field the handler
// takes. Read by the form's `hx-vals`, so it has to be a global.
window.apiKeyCreateVals = function () {
    var ticked = document.querySelectorAll('#api-keys-create-form input[name="scope"]:checked');
    return {
        scopes: Array.from(ticked).map(function (el) { return el.value; }).join(','),
    };
};

// A create whose request got no usable answer: the server could not be
// reached. (An answer the server did give, a refusal included, comes
// back as the form's error line: see `ui_create`.) Without this the
// dialog just sat there.
window.apiKeyCreateFailed = function () {
    var error = document.getElementById('api-keys-create-error');
    if (!error) return;
    var text = error.querySelector('.api-keys-form-error-text');
    if (text) text.textContent = 'The server could not be reached, so no key was created. Try again.';
    error.hidden = false;
};

// A delete that failed leaves the card where it is, and says so.
window.apiKeyDeleteFailed = function () {
    window.ryokanToast({ kind: 'error', title: 'API key not deleted', body: 'The key could not be deleted.' });
};

// A switch whose post failed goes back to the state the server
// rendered it in (`defaultChecked`), and says so. Called from the
// switch's two `hx-on` attributes in api_keys_cards.html.
window.apiKeyToggleFailed = function (box) {
    box.checked = box.defaultChecked;
    window.ryokanToast({ kind: 'error', title: 'API key not changed', body: 'The key could not be updated.' });
};

(function () {
    var MASK = '••••••••••••••••••••••••••••••••';

    // `admin` implicitly grants every other scope. When it is ticked
    // the other tiles are dimmed and unticked, so the key that gets
    // saved says what it means.
    function syncScopeShadowing() {
        var adminEl = document.querySelector('#api-keys-create-form input[name="scope"][value="admin"]');
        var adminOn = adminEl ? adminEl.checked : false;
        document.querySelectorAll('#api-keys-create-form .api-keys-scope-tile').forEach(function (tile) {
            var input = tile.querySelector('input[name="scope"]');
            if (!input || input.value === 'admin') return;
            tile.classList.toggle('api-keys-scope-tile-shadowed', adminOn);
            if (adminOn && input.checked) input.checked = false;
        });
    }

    // An empty form every time the dialog opens: no name, no scopes, no
    // error, and no key left over from the last create.
    function resetCreateDialog() {
        var form = document.getElementById('api-keys-create-form');
        if (form) form.reset();
        var result = document.getElementById('api-keys-create-result-step');
        if (result) result.replaceChildren();
        var error = document.getElementById('api-keys-create-error');
        if (error) error.hidden = true;
        syncScopeShadowing();
        var name = document.getElementById('api-keys-create-name');
        if (name) name.focus();
    }

    async function fetchPlaintext(id) {
        try {
            var res = await fetch('/api/api-keys/' + id + '/reveal', { credentials: 'same-origin' });
            if (!res.ok) {
                var msg = await res.text();
                window.ryokanToast({ kind: 'error', title: 'API key', body: msg || 'The key could not be shown.' });
                return null;
            }
            var data = await res.json();
            return data.plaintext || null;
        } catch (_) {
            window.ryokanToast({ kind: 'error', title: 'API key', body: 'The server could not be reached.' });
            return null;
        }
    }

    function revealInput(id) {
        return document.querySelector('.api-key-reveal-row[data-api-key-id="' + id + '"] [data-api-key-reveal-input]');
    }

    function showInRow(input, plaintext) {
        input.value = plaintext;
        input.classList.add('api-key-reveal-input-revealed');
        input.dataset.revealed = '1';
        input.select();
    }

    // Show is a toggle: a second click masks the key again.
    async function showKey(id, btn) {
        var input = revealInput(id);
        if (!input) return;
        if (input.dataset.revealed === '1') {
            input.value = MASK;
            input.classList.remove('api-key-reveal-input-revealed');
            input.dataset.revealed = '0';
            btn.textContent = 'Show';
            return;
        }
        btn.disabled = true;
        btn.textContent = '…';
        var plaintext = await fetchPlaintext(id);
        btn.disabled = false;
        if (!plaintext) {
            btn.textContent = 'Show';
            return;
        }
        showInRow(input, plaintext);
        btn.textContent = 'Hide';
    }

    async function copyKey(id, btn) {
        btn.disabled = true;
        btn.textContent = '…';
        var plaintext = await fetchPlaintext(id);
        btn.disabled = false;
        if (!plaintext) {
            btn.textContent = 'Copy';
            return;
        }
        try {
            await navigator.clipboard.writeText(plaintext);
            btn.textContent = 'Copied';
            setTimeout(function () { btn.textContent = 'Copy'; }, 1500);
        } catch (_) {
            // No clipboard access (an insecure origin, a denied
            // permission): show the key selected, to copy by hand.
            var input = revealInput(id);
            if (input) {
                showInRow(input, plaintext);
                input.setSelectionRange(0, 99999);
                // The key is showing now, so the row's other button
                // has to offer to hide it.
                var show = document.querySelector('.api-key-show-btn[data-api-key-id="' + id + '"]');
                if (show) show.textContent = 'Hide';
            }
            btn.textContent = 'Copy';
        }
    }

    // The key in the create dialog, right after it was made.
    async function copyCreatedKey() {
        var plaintextEl = document.getElementById('api-keys-plaintext');
        var confirmEl = document.getElementById('api-keys-copy-confirm');
        if (!plaintextEl) return;
        try {
            await navigator.clipboard.writeText(plaintextEl.value);
            if (confirmEl) {
                confirmEl.hidden = false;
                setTimeout(function () { confirmEl.hidden = true; }, 2000);
            }
        } catch (_) {
            plaintextEl.select();
            plaintextEl.setSelectionRange(0, 99999);
        }
    }

    if (window.__ryokanApiKeysBound) return;
    window.__ryokanApiKeysBound = true;

    document.addEventListener('click', function (ev) {
        if (!ev.target || !ev.target.closest) return;
        var show = ev.target.closest('.api-key-show-btn');
        if (show) {
            showKey(parseInt(show.dataset.apiKeyId, 10), show);
            return;
        }
        var copy = ev.target.closest('.api-key-copy-btn');
        if (copy) {
            copyKey(parseInt(copy.dataset.apiKeyId, 10), copy);
            return;
        }
        if (ev.target.closest('#api-keys-copy-btn')) copyCreatedKey();
    });
    document.addEventListener('change', function (ev) {
        if (ev.target && ev.target.name === 'scope' && ev.target.closest('#api-keys-create-form')) {
            syncScopeShadowing();
        }
    });
    document.addEventListener('ryokan:modal-open', function (ev) {
        if (ev.target && ev.target.id === 'api-keys-create-modal') resetCreateDialog();
    });
})();
