// This file re-runs on every boosted visit: document listeners are bound
// once behind a `window` flag, and module-scope names are `var` or
// functions (a redeclared `let` / `const` rejects the whole file).

// Filters the Custom Format cards on their `data-cf-*` attributes (the
// name arrives lowercased).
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
    // Hide the "+ Add" tile while filtering.
    const addCard = grid.querySelector('.cf-card-add');
    if (addCard) addCard.style.display = q ? 'none' : '';
}

// "+ Add Custom Format". The editor may have been rendered with an edit's
// values (`?edit_id=N`), so reset it to the Add shape in place.
function openCfEditorModal() {
    const modal = document.getElementById('cf-editor-modal');
    if (!modal) return;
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
    // Hide Delete: in Add mode its form still holds the previously
    // edited format's id.
    const deleteForm = document.getElementById('cf-delete-form');
    if (deleteForm) deleteForm.style.display = 'none';

    // Opened through the controller, so `adoptOpenCfEditor` must not
    // take it over (a later settle would re-open it under itself).
    modal.__ryokanCfAdopted = true;
    window.ryokanModal.open(modal);
    const jsonEl = document.getElementById('cf_json');
    if (jsonEl) jsonEl.focus();
}
// The server renders the editor open for `?edit_id=N`; a script can't
// read the URL under hx-boost, since htmx pushes it after the swapped
// body's scripts run.
//
// An editor that arrives open skipped the controller's `open()`, so focus
// stays behind it and has nowhere to return on close. Hand it to the
// controller: hide it first, because `open()` records the opener only for
// a closed dialog (nothing paints in between). Once per rendered editor,
// and not when focus is already inside (the Add tile opened it).
// `settled`: the page is as the server sent it, so a closed editor counts
// as handled.
function adoptOpenCfEditor(settled) {
    const modal = document.getElementById('cf-editor-modal');
    if (!modal || modal.__ryokanCfAdopted || !window.ryokanModal) return;
    const open = window.ryokanModal.isOpen(modal);
    if (open && !modal.contains(document.activeElement)) {
        const card = document.querySelector('.cf-card-selected .cf-card-body');
        modal.style.display = 'none';
        window.ryokanModal.open(modal, card);
    }
    if (open || settled) modal.__ryokanCfAdopted = true;
}
adoptOpenCfEditor(false);
// On a boosted navigation (a card click) this file runs before the swap
// settles: an element whose id the last page also had still carries the
// old attributes, so the editor reads as closed until settle.
if (!window.__ryokanCfEditorAdoptBound) {
    window.__ryokanCfEditorAdoptBound = true;
    document.addEventListener('htmx:after:settle', function () {
        adoptOpenCfEditor(true);
    });
}

// Tidy up on close, however it was closed. On `document`, since the
// editor element is new on every render.
if (!window.__ryokanCfEditorCloseBound) {
    window.__ryokanCfEditorCloseBound = true;
    document.addEventListener('ryokan:modal-close', function(ev) {
        if (!ev.target || ev.target.id !== 'cf-editor-modal') return;
        // Drop ?edit_id=N so a refresh doesn't re-open the editor.
        const params = new URLSearchParams(window.location.search);
        if (params.has('edit_id')) {
            params.delete('edit_id');
            const newUrl = window.location.pathname + (params.toString() ? '?' + params.toString() : '');
            history.replaceState(null, '', newUrl);
        }
        // The selected-card highlight was rendered from ?edit_id=N.
        document.querySelectorAll('.cf-card-selected').forEach(function(el) {
            el.classList.remove('cf-card-selected');
        });
    });
}

// ── Download Clients add/edit modal ─────────────────────────────────
// One modal for both: `ryokanModal.load` fetches the form into
// `#dc-modal-body`, rendered by the server for the row's kind. A save
// targets `#dc-section`, whose new render replaces the modal closed with
// the Add form back in it.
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
if (!window.__ryokanSettingsTriggerListeners) {
    window.__ryokanSettingsTriggerListeners = true;
    // Test results arrive as HX-Trigger events with an empty body (so the
    // modal footer doesn't grow to fit the message) and show as a toast.
    // A warning or an error stays until closed, so each answer takes the
    // place of the last one about the same client or indexer. Kept by its id,
    // since the dialog brings a new form each time it opens.
    const testAnswers = new Map();
    const showTestAnswer = function (ev, toast) {
        const form = ev.target.closest('form');
        const id = form && form.querySelector('input[name="id"]');
        const about = ev.type + ' ' + (id ? id.value : 'new');
        const said = JSON.stringify(toast);
        const last = testAnswers.get(about);
        // The same answer again is counted on its own toast.
        if (last && last.said !== said) last.toast.dismiss();
        const shown = window.ryokanToast(toast);
        testAnswers.set(about, { said: said, toast: shown });
    };
    document.body.addEventListener('ryokan-dc-test-result', function (ev) {
        const detail = ev.detail || {};
        showTestAnswer(ev, {
            kind: !detail.ok ? 'error' : (detail.warned ? 'warn' : 'success'),
            // A warning is a setting to go and change: it stays to be read.
            sticky: !!detail.warned,
            title: detail.ok ? 'Connection OK' : 'Connection failed',
            body: detail.message || '',
        });
    });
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
        showTestAnswer(ev, {
            kind: detail.ok ? 'success' : 'error',
            category: 'indexer',
            title: detail.ok ? 'Indexer reachable' : 'Indexer test failed',
            body: detail.message || '',
        });
    });
}
// The indexer modal's Test button reads "Testing…" while its request is
// out (`hx-disable` handles the disabled state).
window.ryokanWaitForIndexerTest = function (btn) {
    if (!btn) return;
    const original = btn.textContent;
    btn.textContent = 'Testing…';
    const restore = function () { btn.textContent = original; };
    // Scoped to this button so concurrent Tests don't restore each other.
    const handler = function (ev) {
        if (ev.target === btn) {
            restore();
            btn.removeEventListener('htmx:after:request', handler);
        }
    };
    btn.addEventListener('htmx:after:request', handler);
    // Fallback if the event never fires (e.g. the request fails before
    // sending).
    setTimeout(function() {
        if (btn.textContent === 'Testing…') restore();
    }, 6000);
};
// ── DC modal: per-kind labels ───────────────────────────────────────
//
// Five client kinds share one row shape but use it differently (SAB's
// `password` is its API key and it has no username), so labels, hints,
// the URL placeholder and the secret field's type depend on the kind.
// Each kind's copy is on its `<option>` as `data-` attributes
// (`download_clients/kind_options.html`, from `copy_for_kind`); this
// rewrites the form from the picked option. Keep no copy table here.
function applyDcKindCopy(form, option) {
    if (!form || !option) return;
    const copy = option.dataset;
    const kind = option.value;

    // Default is pre-ticked for the protocol's first client
    // (`data-first-torrent` / `data-first-usenet`). Only re-evaluated on
    // a change of kind, so a user's untick sticks.
    const defaultBox = form.querySelector('[data-dc-default-checkbox]');
    if (defaultBox) {
        if (form.dataset.dcPrevKind !== kind) {
            const flag = copy.protocol === 'usenet' ? defaultBox.dataset.firstUsenet : defaultBox.dataset.firstTorrent;
            // A client that is already its protocol's default stays
            // ticked while the new kind has that protocol; otherwise any
            // kind change would untick it and saving would hand the
            // default elsewhere.
            const keepsOwnDefault = defaultBox.dataset.rowDefault === '1'
                && defaultBox.dataset.rowProtocol === copy.protocol;
            defaultBox.checked = keepsOwnDefault || flag === '1';
        }
        form.dataset.dcPrevKind = kind;
    }

    const usenetOnly = form.querySelector('[data-dc-usenet-only]');
    if (usenetOnly) usenetOnly.style.display = copy.protocol === 'usenet' ? '' : 'none';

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
    // An empty hint takes no room (CSS).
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
    // The form arrives rendered for its kind; nothing to do until it
    // changes.
    form.dataset.dcPrevKind = kindSelect.value;
    kindSelect.addEventListener('change', function() {
        applyDcKindCopy(form, kindSelect.selectedOptions[0]);
    });
}
if (!window.__ryokanSettingsDcModalListeners) {
    window.__ryokanSettingsDcModalListeners = true;
    document.body.addEventListener('htmx:after:settle', function(ev) {
        if (ev.target && ev.target.id === 'dc-modal-body') {
            const form = ev.target.querySelector('form');
            if (form) bindDcKindCopyToForm(form);
            // The dialog opened before its body arrived, so focus now.
            focusDcModalFirstInput();
        }
    });
    // A form pre-rendered into the page gets no settle event. Bind it
    // now too, since DOMContentLoaded has passed on a boosted visit.
    window.addEventListener('DOMContentLoaded', function() {
        document.querySelectorAll('#dc-modal-body form').forEach(bindDcKindCopyToForm);
    });
    document.querySelectorAll('#dc-modal-body form').forEach(bindDcKindCopyToForm);
}

// ── Indexers add/edit modal ─────────────────────────────────────────
// Same flow as the DC modal. A catalog card opens the Add form pre-filled
// from its template (`slug`). A save targets `#indexer-section`, whose
// new render replaces the modal closed.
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
// Like `applyDcKindCopy`: the URL placeholder and API key hint come from
// the picked `<option>` (`indexers/kind_options.html`).
function applyIndexerKindCopy(form, option) {
    if (!form || !option) return;
    const urlInput = form.querySelector('[data-indexer-url-input]');
    if (urlInput) urlInput.placeholder = option.dataset.urlPlaceholder;
    const apiKeyHint = form.querySelector('[data-indexer-api-key-hint]');
    if (apiKeyHint) apiKeyHint.textContent = option.dataset.apiKeyHint;
    // Torrent-only fields (seeders, seed time) are hidden for newznab.
    // They are still posted; nothing reads them for a newznab row.
    const usenet = option.value === 'newznab';
    form.querySelectorAll('[data-indexer-torrent-only]').forEach(function (row) {
        row.hidden = usenet;
    });
}
// The Download Client dropdown offers only clients of the indexer's
// protocol (`data-protocol` on each option). The upsert handler enforces
// it; this avoids picking an option that fails on save.
function applyIndexerProtocolFilter(form) {
    const kindSel = form.querySelector('select[name="kind"]');
    const dcSel = form.querySelector('select[name="download_client_id"]');
    if (!kindSel || !dcSel) return;
    const wantedProto = kindSel.value === 'newznab' ? 'usenet' : 'torrent';
    let activeStillValid = false;
    for (const opt of dcSel.options) {
        // The blank "(default)" option always stays.
        if (!opt.value) continue;
        // No data-protocol: an unrecognized kind. Keep it visible.
        const proto = opt.dataset.protocol;
        const ok = !proto || proto === wantedProto;
        opt.hidden = !ok;
        opt.disabled = !ok;
        if (ok && opt.selected) activeStillValid = true;
    }
    // A pin to the other protocol's client falls back to the default
    // and is restored when the kind is switched back.
    if (!activeStillValid && dcSel.value) {
        dcSel.dataset.pinBefore = dcSel.value;
        dcSel.value = '';
    } else if (!dcSel.value && dcSel.dataset.pinBefore) {
        const back = Array.from(dcSel.options).find(function (o) {
            return o.value === dcSel.dataset.pinBefore && !o.disabled;
        });
        if (back) {
            dcSel.value = back.value;
            delete dcSel.dataset.pinBefore;
        }
    }
}
function bindIndexerKindCopyToForm(form) {
    if (!form || form.dataset.indexerKindBound === '1') return;
    form.dataset.indexerKindBound = '1';
    const kindSelect = form.querySelector('[data-indexer-kind-select]');
    if (!kindSelect) return;
    // The copy arrives right for the kind; the client list still needs
    // filtering now.
    applyIndexerProtocolFilter(form);
    kindSelect.addEventListener('change', function() {
        applyIndexerKindCopy(form, kindSelect.selectedOptions[0]);
        applyIndexerProtocolFilter(form);
    });
}
// ── Indexer modal: category chips ─────────────────────────────────
//
// Chips for the categories the indexer's caps report. A chip toggles its
// id in the comma list and is on while the list holds it: the text input
// stays the source of truth (it may hold ids the caps don't report).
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
if (!window.__ryokanSettingsIndexerModalListener) {
    window.__ryokanSettingsIndexerModalListener = true;
    document.body.addEventListener('htmx:after:settle', function(ev) {
        if (ev.target && ev.target.id === 'indexer-modal-body') {
            const form = ev.target.querySelector('form');
            if (form) {
                bindIndexerKindCopyToForm(form);
                bindIndexerCategoryChips(form);
            }
            // The dialog opened before its body arrived, so focus now.
            focusIndexerModalFirstInput();
        }
    });
}

// CF import: a picked JSON file is read into the paste textarea.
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
    // No `ids` means all to the server.
    if (ids.length > 0) params.set('ids', ids.join(','));
    const qs = params.toString();
    return '/settings/custom-formats/export' + (qs ? '?' + qs : '');
}

function cfExportDownload() {
    // The server answers with Content-Disposition: attachment.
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

// CF test box: scores a pasted release title. Only title-based specs can
// match here; Size and SeaDex specs always miss.
async function runCfTest() {
    const input = document.getElementById('cf-test-input');
    const out = document.getElementById('cf-test-results');
    if (!input || !out) return;
    const title = (input.value || '').trim();
    if (!title) {
        out.style.display = 'none';
        input.focus();
        return;
    }
    // Escape every string put into the HTML below (CF names, parsed
    // fields, server errors): a stored CF name is attacker-controllable.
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

// A new key for the Sonarr or Radarr shim; saved with the form.
function generateApiKey(inputId) {
    const chars = 'abcdefghijklmnopqrstuvwxyz0123456789';
    const buf = new Uint8Array(32);
    crypto.getRandomValues(buf);
    let key = '';
    for (let i = 0; i < 32; i++) key += chars[buf[i] % chars.length];
    const input = document.getElementById(inputId);
    input.value = key;
    // Script-set values send no input event; the dirty guard needs one.
    input.dispatchEvent(new Event('input', { bubbles: true }));
}

// Shim API key fields are masked; Show and Copy work around that.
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
    // The clipboard API needs a secure context, and Ryokan often runs
    // over plain HTTP on a LAN. Fall back to showing the value selected.
    try {
        await navigator.clipboard.writeText(input.value);
        flash('Copied!', 1500);
    } catch (_e) {
        input.type = 'text';
        input.focus();
        input.select();
        flash('Select & copy', 2500);
    }
    // An unsaved key pasted into Seerr would be refused.
    if (input.value !== input.defaultValue && window.ryokanToast) {
        window.ryokanToast({
            kind: 'warn',
            title: 'This key is not saved yet',
            body: 'Press Save before using it. Until then Ryokan still expects the old key.',
            log: false,
        });
    }
}

// Packs the per-collision choices into the two newline-separated hidden
// inputs the import-resolve handler reads: "<index>:<action>" and
// "<index>:<new name>".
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

// Connection health badges from /api/health, filled on mount (after the
// swap, so the badges exist). The download client's badge is keyed by its
// `type`; the others read "Not active". Only `#jellyfin-health` is in the
// page today; the client badge ids are looked up but not rendered.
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
    // Once per rendered badge set.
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
// Filled on open from the opening row's `data-group-*`, or emptied for
// Add Group. Saving an existing name updates its row, so an edit locks
// the name (the row's key).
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
    const first = row ? form.elements.source : name;
    setTimeout(function () { try { first.focus({ preventScroll: true }); } catch (_) {} }, 0);
};
if (!window.__ryokanGroupDialogBound) {
    window.__ryokanGroupDialogBound = true;
    document.addEventListener('ryokan:modal-open', function (ev) {
        if (ev.target && ev.target.id === 'group-edit-modal') window.__ryokanGroupDialogFill(ev.target);
    });
}

// ── File naming live preview ─────────────────────────────────────
//
// Typing in a template input (debounced) posts all three templates to
// /api/settings/naming-preview, which renders as the import will, so
// there is no JS resolver to drift. Reset fires `input` so the dirty
// guard and the preview both notice.
var bindNamingPreview = function () {
    const box = document.getElementById('naming-settings');
    if (!box || box.dataset.ryokanNamingBound === '1') return;
    box.dataset.ryokanNamingBound = '1';
    const inputs = Array.from(box.querySelectorAll('input[data-naming-default]'));
    let timer = null;
    // Only the newest request paints; responses can arrive out of order.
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

// A General save swaps #settings-general-region, replacing the naming box
// and its listeners, and the lifecycle does not remount on a partial swap.
// Rebind after each swap; the bound flag makes a repeat a no-op.
if (!window.__ryokanNamingPreviewSwapListener) {
    window.__ryokanNamingPreviewSwapListener = true;
    document.body.addEventListener('htmx:after:swap', function () {
        bindNamingPreview();
    });
}

// ── External Accounts (AniList / MAL) ────────────────────────────
//
// `startExternalAccountLink` opens the provider's OAuth page in a new tab
// (through Ryokan's /start) and the paste dialog, which the broker page
// can fill by postMessage. `syncWatchListNow` starts a sync and follows
// it in a progress toast. Unlink and the import options need no script.

// The broker page AniList / MAL redirect to. Messages are accepted only
// from this origin.
var EXT_BROKER_ORIGIN = 'https://johnthreekay.github.io';

// One link attempt at a time (`window.__ryokanExtLinkAttempt`: handler,
// timer, hello, popup, provider). A second Link click clears the first,
// so an AniList reply can't fill and submit the MAL dialog. On `window`
// so a re-run of this file can still clear an earlier run's attempt.
function clearExtLinkAttempt() {
    const attempt = window.__ryokanExtLinkAttempt;
    if (!attempt) return;
    window.removeEventListener('message', attempt.handler);
    if (attempt.timer) clearTimeout(attempt.timer);
    if (attempt.hello) clearInterval(attempt.hello);
    window.__ryokanExtLinkAttempt = null;
}

// Leaving the page abandons the attempt, as closing the dialog does.
if (typeof window.ryokanRegisterPageInit === 'function') {
    window.ryokanRegisterPageInit('settings-ext-link', {
        check: function () { return !!document.querySelector('[data-ext-paste-value]'); },
        unmount: clearExtLinkAttempt,
    });
}

function startExternalAccountLink(provider) {
    clearExtLinkAttempt();

    // Listen before opening the popup: an already-approved flow can
    // deliver at once.
    const expectedType = `ryokan-oauth-${provider}`;
    const attempt = { provider, popup: null };
    attempt.handler = (event) => {
        if (event.origin !== EXT_BROKER_ORIGIN) return;
        // Only from this attempt's popup: the broker's origin also hosts
        // the docs site, and any page there can post here.
        if (!attempt.popup || event.source !== attempt.popup) return;
        const data = event.data || {};
        if (data.type !== expectedType) return;
        // Ignore a message for an attempt already cleared.
        if (window.__ryokanExtLinkAttempt !== attempt) return;
        // The receipt makes the broker say Sent and close, so send it
        // only once a dialog has taken the values.
        if (!autoSubmitExternalAccount(provider, data)) return;
        clearExtLinkAttempt();
        // The receipt means "received", not "linked". A closed broker
        // window must not stop the submit.
        try {
            event.source.postMessage({ type: 'ryokan-oauth-received', provider }, event.origin);
        } catch (_) { /* nobody left to tell */ }
    };
    // Give up after the server's OAuth-state TTL (10 min).
    attempt.timer = setTimeout(clearExtLinkAttempt, 10 * 60 * 1000);
    window.__ryokanExtLinkAttempt = attempt;
    window.addEventListener('message', attempt.handler);

    // No 'noopener', deliberately: the broker needs `window.opener` to
    // post back. The popup only visits /start, the provider and the
    // broker, so tabnabbing protection isn't needed.
    const popup = window.open(`/settings/oauth/${provider}/start`, '_blank');
    attempt.popup = popup;

    // The broker hands the token only to an origin that introduced
    // itself and that the user confirms there (any page can open the
    // authorize URL, so `window.opener` proves nothing). Say hello until
    // the hand-off or the end; while the popup is on another origin the
    // browser drops it. `receipt: true` promises the receipt above; the
    // broker waits for one only when promised (older builds send none).
    if (popup) {
        attempt.hello = setInterval(() => {
            if (popup.closed) {
                clearInterval(attempt.hello);
                return;
            }
            popup.postMessage({ type: 'ryokan-oauth-hello', provider, receipt: true }, EXT_BROKER_ORIGIN);
        }, 500);
    }
    openExternalAccountPasteModal(provider);
}

// Fills the open paste dialog from the broker's message and submits it.
// Returns whether it took the values (both present, dialog open);
// otherwise manual paste remains.
function autoSubmitExternalAccount(provider, data) {
    const value = provider === 'anilist' ? data.access_token : data.code;
    const stateValue = data.state || '';
    if (!value || !stateValue) {
        console.warn('[ext-accounts] postMessage missing fields, falling back to manual paste');
        return false;
    }
    const dialog = extPasteDialog(provider);
    if (!dialog || !window.ryokanModal.isOpen(dialog)) return false;
    dialog.querySelector('[data-ext-paste-value]').value = value;
    dialog.querySelector('[data-ext-paste-state]').value = stateValue;
    // A short delay so the fill is visible. Closing the dialog meanwhile
    // cancels it (close listener below).
    window.__ryokanExtAutoSubmit = setTimeout(() => {
        window.__ryokanExtAutoSubmit = null;
        submitExternalAccountPaste(provider);
    }, 200);
    return true;
}

// One paste dialog per provider, in the template.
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

// Closing the dialog abandons the attempt, so a late reply can't fill it
// and link the account behind the user's back.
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
    // By the answer, the dialog may have closed, reopened for a new
    // attempt, or left with its page. Write a failure into it only if it
    // is still this opening, and reload on success only if this page has
    // no newer attempt open; otherwise toast.
    const opening = window.ryokanModal.opening(dialog);
    const shown = () => !!opening && window.ryokanModal.opening(dialog) === opening;
    const account = provider === 'anilist' ? 'AniList' : 'MyAnimeList';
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
            // Errors come back as plain text.
            const trimmed = text && text.trim();
            throw new Error(trimmed && trimmed.length > 0 ? trimmed : `Link failed (${r.status})`);
        }
    })
    .then(() => {
        if (!dialog.isConnected || (window.ryokanModal.isOpen(dialog) && !shown())) {
            window.ryokanToast({ kind: 'success', category: 'external_sync', title: account + ' account linked' });
            return;
        }
        // Reload so the server-rendered card reflects the new link.
        window.ryokanModal.close(dialog);
        window.location.reload();
    })
    .catch((e) => {
        const why = e && e.message ? e.message : 'Link failed';
        if (!shown()) {
            window.ryokanToast({ kind: 'error', category: 'external_sync', title: account + ' account not linked', body: why });
            return;
        }
        fail(why);
        btn.disabled = false;
        btn.textContent = 'Link';
    });
}

function syncWatchListNow() {
    if (typeof window.ryokanNewProgressId !== 'function' || typeof window.ryokanProgressToast !== 'function') {
        // A load-order bug: the helpers come from base.js.
        console.error('[ext-accounts] progress toast helpers not loaded');
        return;
    }
    const progressId = window.ryokanNewProgressId();
    const toast = window.ryokanProgressToast({
        progressId,
        title: 'Watch-list sync starting…',
        category: 'external_sync',
        onTerminal: (ev) => {
            // On success, set the last-sync time (a `data-ts` label
            // base.js keeps ticking) to now.
            if (ev && ev.kind === 'success') {
                const nowSec = Math.floor(Date.now() / 1000);
                document.querySelectorAll('[data-ext-last-sync]').forEach((el) => {
                    el.setAttribute('data-ts', String(nowSec));
                });
                if (typeof window.ryokanRefreshTimestamps === 'function') window.ryokanRefreshTimestamps();
                // A successful sync clears `last_sync_auth_failed` on
                // the server; hide the "Re-link required" banner and
                // badge to match.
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
            // An unparseable body still finalizes the toast, so it
            // never spins forever.
            r
                .json()
                .catch(() => ({ ok: false, error: 'Server returned an unparseable response.' }))
                .then((data) => ({ ok: r.ok, data }))
        )
        .then(({ ok, data }) => {
            // On success the progress feed finalizes the toast. A
            // refusal (e.g. account unlinked since page load) does here.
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

// ─── Scoped API keys ─────────────────────────────────────────────
//
// Create, toggle and delete are htmx posts to `/settings/api-keys/*` that
// answer with the cards (`api_keys_cards.html`). The script handles Show
// and Copy (the key is fetched, never in the markup), the admin scope
// shadowing the others, the create dialog's reset and `scopes` field, and
// failure reports. Listeners are on `document`, since the cards are
// swapped.

// The scope boxes as the one comma-separated `scopes` field. A global:
// the form's `hx-vals` calls it.
window.apiKeyCreateVals = function () {
    var ticked = document.querySelectorAll('#api-keys-create-form input[name="scope"]:checked');
    return {
        scopes: Array.from(ticked).map(function (el) { return el.value; }).join(','),
    };
};

// A create that got no answer. A refusal comes back as the form's error
// line (`ui_create`).
window.apiKeyCreateFailed = function () {
    var error = document.getElementById('api-keys-create-error');
    if (!error) return;
    var text = error.querySelector('.api-keys-form-error-text');
    if (text) text.textContent = 'The server could not be reached, so no key was created. Try again.';
    error.hidden = false;
};

window.apiKeyDeleteFailed = function () {
    window.ryokanToast({ kind: 'error', title: 'API key not deleted', body: 'The key could not be deleted.' });
};

// A failed toggle goes back to its rendered state (`defaultChecked`).
window.apiKeyToggleFailed = function (box) {
    box.checked = box.defaultChecked;
    window.ryokanToast({ kind: 'error', title: 'API key not changed', body: 'The key could not be updated.' });
};

(function () {
    var MASK = '••••••••••••••••••••••••••••••••';

    // `admin` grants every scope: ticking it unticks and dims the others,
    // so the saved key says what it means.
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

    // Clears the last create's key too.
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
            // No clipboard (insecure origin, denied permission): show it
            // selected to copy by hand.
            var input = revealInput(id);
            if (input) {
                showInRow(input, plaintext);
                input.setSelectionRange(0, 99999);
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

// ── Notifications tab ───────────────────────────────────────────────
function openNotificationEditModal(id, name) {
    window.ryokanModal.load(
        'notif-modal',
        '/settings/notifications/' + encodeURIComponent(id) + '/edit-form',
        'Editing ' + (name || 'notification provider')
    );
}
function openNotificationAddModal() {
    window.ryokanModal.load(
        'notif-modal',
        '/settings/notifications/add-form',
        'Add notification provider'
    );
}
// Kind switch, clear-secret and Send test, bound on each form loaded
// into `#notif-modal-body`.
function bindNotifModalForm(form) {
    if (!form || form.dataset.ryokanNotifFormBound === '1') return;
    form.dataset.ryokanNotifFormBound = '1';

    var kindSelect = form.querySelector('[data-notif-kind-select]');
    if (kindSelect) {
        // The rows of events the picked kind does nothing with are hidden.
        var offerEvents = function () {
            var only = kindSelect.selectedOptions[0].dataset.events;
            form.querySelectorAll('input[type="checkbox"][name^="event_"]').forEach(function (cb) {
                var offered = !only || only.split(' ').indexOf(cb.name.slice('event_'.length)) !== -1;
                cb.closest('.setting-row').style.display = offered ? '' : 'none';
            });
            return !!only;
        };
        // The browser checks a hidden field too, and then refuses the save
        // without a word: it has nowhere to say why. A disabled one it skips.
        var showFields = function () {
            form.querySelectorAll('[data-notif-field-group]').forEach(function (g) {
                var picked = g.dataset.notifFieldGroup === kindSelect.value;
                g.style.display = picked ? '' : 'none';
                g.querySelectorAll('input, textarea, select').forEach(function (field) { field.disabled = !picked; });
            });
        };
        showFields();
        offerEvents();
        kindSelect.addEventListener('change', function () {
            var k = kindSelect.value;
            showFields();
            var fewEvents = offerEvents();
            // Add form only (no hidden id): a new custom script starts
            // with only Imported checked, since a script that processes
            // a file has nothing to do on a grab or failure. A kind with
            // few events (Kodi) starts with all of them, and its own
            // switches decide. Other kinds get the form's defaults back.
            if (!form.querySelector('input[name="id"]')) {
                form.querySelectorAll('input[type="checkbox"][name^="event_"]').forEach(function (cb) {
                    if (k === 'script') cb.checked = cb.name === 'event_Imported';
                    else if (fewEvents) cb.checked = cb.closest('.setting-row').style.display !== 'none';
                    else cb.checked = cb.defaultChecked;
                });
            }
        });
    }

    form.querySelectorAll('[data-notif-clear-secret]').forEach(function (btn) {
        btn.addEventListener('click', function () {
            var id = btn.getAttribute('data-notif-clear-secret');
            var input = document.getElementById(id);
            if (!input) return;
            input.value = '__CLEAR__';
            input.placeholder = '[will be cleared on save]';
            input.type = 'text';   // unmask so the user sees the sentinel
        });
    });

    form.querySelectorAll('[data-test-provider]').forEach(function (btn) {
        btn.addEventListener('click', notifTestClickHandler);
    });
}
// The modal's Send test. Not an arrow function: it reads the button
// from `this`.
async function notifTestClickHandler() {
    var btn = this;
    var id = btn.getAttribute('data-test-provider');
    var out = document.getElementById('notif-modal-test-result-' + id);
    if (out) {
        out.textContent = 'Sending...';
        out.className = 'notif-modal-test-result';
    }
    try {
        var r = await fetch('/api/notifications/' + id + '/test', { method: 'POST' });
        var data = await r.json();
        if (out) {
            // A 200 only means the receiver was reached; its own answer
            // is `status`, and a dead webhook URL gives 401 / 404 / 500.
            var receiver = Number(data.status || 200);
            if (r.ok && typeof data.exit_code === 'number') {
                // A custom script reports its exit code and output. Show
                // the output's end: that's where a failing script says why.
                var wrote = data.output ? ': ' + String(data.output).slice(-200) : '';
                if (data.exit_code === 0) {
                    out.textContent = 'OK (exit 0)' + wrote;
                    out.className += ' ok';
                } else {
                    out.textContent = 'The script exited with code ' + data.exit_code + wrote;
                    out.className += ' err';
                }
            } else if (r.ok && receiver >= 200 && receiver < 300) {
                out.textContent = 'OK (' + receiver + ')';
                out.className += ' ok';
            } else if (r.ok) {
                var said = data.body ? ': ' + String(data.body).slice(0, 200) : '';
                out.textContent = 'The receiver answered ' + receiver + said;
                out.className += ' err';
            } else {
                out.textContent = 'Error: ' + (data.error || data.body || r.statusText);
                out.className += ' err';
            }
        }
    } catch (e) {
        if (out) {
            out.textContent = 'Network error: ' + e.message;
            out.className += ' err';
        }
    }
}
// Bound once across re-runs.
if (!window.__ryokanSettingsNotifModule) {
    window.__ryokanSettingsNotifModule = true;
    document.body.addEventListener('htmx:after:settle', function(ev) {
        if (ev.target && ev.target.id === 'notif-modal-body') {
            var form = ev.target.querySelector('form');
            if (form) bindNotifModalForm(form);
            var firstInput = ev.target.querySelector('input[type="text"], input[type="url"]');
            if (firstInput) firstInput.focus();
        }
    });
}
// A form already in the page (first paint, boosted re-entry) gets no
// settle event, so bind it here.
function applyNotifInitialBindings() {
    document.querySelectorAll('#notif-modal-body form').forEach(bindNotifModalForm);
}
window.addEventListener('DOMContentLoaded', applyNotifInitialBindings);
applyNotifInitialBindings();
