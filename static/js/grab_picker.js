// grab_picker.js: the interactive file-picker dialog.
//
// `window.openGrabPicker(url, ctx)` adds the release paused as a pending
// preview, lists its files, and lets the user pick before it downloads.
// The dialog is templates/partials/grab_picker_modal.html; the endpoints
// are /api/grab/{preview, preview/{id}, heartbeat/{id}, selection/{id},
// confirm, cancel}.
//
// What a file is (episode or kind of extra) is the server's answer,
// `PreviewFile.extra`. The first selection leaves out what is plainly not
// the show, never a file that is an extra only by its folder.
//
// Only Confirm grabs. Any other close, closing the tab or leaving the
// page cancels the preview: the paused torrent is removed if the preview
// added it.
//
// The tick state is still posted as it changes, for a browser that died
// or lost the network with the picker open: the walkaway sweep then
// commits that selection (every file when none was posted).
//
// On a metadata error the dialog shows it with Close, and the TTL sweep
// cleans up.

(function () {
    'use strict';

    const POLL_INTERVAL_MS = 750;
    const HEARTBEAT_INTERVAL_MS = 30_000;

    // One dialog at a time: a call during an open session is a no-op,
    // so a double-click on Grab doesn't make two previews.
    let session = null;
    // The attempt whose preview request hasn't answered yet, else null.
    let opening = null;

    function $(id) { return document.getElementById(id); }

    const escHtml = window.ryokanEscapeHtml;

    // Binary units, named GiB as Nyaa's own size is.
    function formatBytes(bytes) {
        const n = Number(bytes) || 0;
        if (n <= 0) return '0 B';
        const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
        let i = 0;
        let v = n;
        while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
        const decimals = v < 10 && i > 0 ? 2 : v < 100 && i > 0 ? 1 : 0;
        return v.toFixed(decimals) + ' ' + units[i];
    }

    // The 40-char v1 infohash from a magnet (as the server's
    // `services::nyaa::extract_hash`). Empty for a `.torrent` URL: the
    // caller passes `ctx.infoHash` then.
    function extractInfoHash(url) {
        if (!url) return '';
        const m = /xt=urn:btih:([a-fA-F0-9]{40})/.exec(url);
        return m ? m[1].toLowerCase() : '';
    }

    // What a file is comes from the server (`PreviewFile.extra`,
    // `handlers::grab::file_extra_tags`): no tags for the show's own
    // files, else one or more of these kinds, in menu order with labels.
    const EXTRA_KINDS = [
        ['credits', 'Openings and endings'],
        ['promo', 'Previews, trailers and menus'],
        ['sample', 'Samples'],
        ['folder', 'Extras folder'],
        ['file', 'Text and pictures'],
    ];

    function extraTags(file) {
        return file && Array.isArray(file.extra) ? file.extra : [];
    }

    function isExtra(file) {
        return extraTags(file).length > 0;
    }

    // Left out of the first selection: what is plainly not the show. A
    // file that is an extra only by its folder stays ticked.
    function looksUnwanted(file) {
        return extraTags(file).some(tag => tag !== 'folder');
    }

    function computeDefaultUnwanted(files) {
        const out = new Set();
        for (let i = 0; i < files.length; i++) {
            if (looksUnwanted(files[i])) out.add(i);
        }
        return out;
    }

    // `E02` / `E05-E06` for a file's parsed episodes.
    function episodeLabel(eps) {
        const pad = n => 'E' + String(n).padStart(2, '0');
        if (!eps || !eps.length) return '';
        if (eps.length === 1) return pad(eps[0]);
        return pad(eps[0]) + '-' + pad(eps[eps.length - 1]);
    }

    // Wanted-page batch grabs: tick only the files whose parsed episodes
    // include a wanted one, so a twelve-episode pack for two missing
    // episodes downloads two files. With no match (names without numbers)
    // the default selection stands and the note says so.
    function applyWantedEpisodes() {
        if (!session || !session.wantedEpisodes.length) return;
        const want = new Set(session.wantedEpisodes);
        const matching = [];
        session.files.forEach((f, idx) => {
            const eps = Array.isArray(f.episodes) ? f.episodes : [];
            if (eps.some(e => want.has(e))) matching.push(idx);
        });
        const label = session.wantedEpisodes.map(e => episodeLabel([e])).join(', ');
        if (matching.length === 0) {
            session.preselectNote = 'No file in this release matched ' + label
                + '. Every file is selected; untick what you do not want.';
            return;
        }
        session.wanted = new Set(matching.filter(i => !looksUnwanted(session.files[i])));
        if (session.wanted.size === 0) {
            // Every match looks like an extra: nothing is ticked and
            // the user picks by hand.
            session.preselectNote = 'The files for ' + label
                + ' look like extras, so none is selected. Tick what you want.';
            return;
        }
        session.preselectNote = 'Selected ' + session.wanted.size + ' of ' + session.files.length
            + ' files for ' + label + '. Tick more to take the rest of the release.';
    }

    // ─── Session lifecycle ─────────────────────────────────────────

    function resetSession() {
        if (!session) return;
        if (session.pollTimer) clearTimeout(session.pollTimer);
        if (session.heartbeatTimer) clearInterval(session.heartbeatTimer);
        if (session.selectionTimer) clearTimeout(session.selectionTimer);
        session = null;
    }

    // Cancel a preview: the server removes the paused torrent (if the
    // preview added it) and drops the row. A beacon when the page is
    // going away, since a fetch would be cancelled with it.
    function cancelPreview(previewId, useBeacon) {
        if (!previewId) return;
        postCancel(JSON.stringify({ preview_id: previewId }), useBeacon);
    }

    // Cancel a preview whose request hasn't answered (no id yet): the
    // server finds it by info hash. Only needed when the page goes away.
    // A dialog closed during the wait, or a boosted navigation, leaves
    // this script alive to cancel by id when the answer comes; a closed
    // or reloaded tab never hears it, and the walkaway sweep would grab
    // the preview whole.
    function cancelPreviewByHash(infoHash, useBeacon) {
        if (!infoHash) return;
        postCancel(JSON.stringify({ info_hash: infoHash }), useBeacon);
    }

    function postCancel(body, useBeacon) {
        if (useBeacon && navigator.sendBeacon) {
            try {
                if (navigator.sendBeacon('/api/grab/cancel', new Blob([body], { type: 'application/json' }))) return;
            } catch (_) { /* fall through to fetch */ }
        }
        fetch('/api/grab/cancel', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body,
            keepalive: true,
        }).catch(() => {/* the sweep clears a row the server still holds */});
    }

    // End without Confirm: cancel, unless Confirm was pressed (its
    // answer settles the preview).
    function abandonSession(useBeacon) {
        if (session && !session.confirming && !session.confirmed) {
            cancelPreview(session.previewId, useBeacon);
        }
    }

    // A boosted navigation away: the dialog's markup is gone, so the
    // session ends as a close does.
    function unmountGrabPicker() {
        opening = null;
        abandonSession(false);
        resetSession();
    }

    // However the dialog closed (X, Escape, click outside, `closeModal`).
    function onPickerClosed() {
        // A preview still on its way is cancelled by its answer.
        opening = null;
        abandonSession(false);
        resetSession();
    }

    // If the dialog wasn't open there is no close event, so tidy up here.
    function closeModal() {
        if (!window.ryokanModal.close($('grab-picker-modal'))) onPickerClosed();
    }

    function openModal() {
        const modal = $('grab-picker-modal');
        if (!modal) {
            console.error('[grab-picker] modal element missing — wire templates/search.html');
            return false;
        }
        window.ryokanModal.open(modal);
        // A previous session's `confirmGrab` left the button "Sending…"
        // and disabled.
        const confirmBtn = $('grab-picker-confirm');
        if (confirmBtn) {
            confirmBtn.disabled = false;
            confirmBtn.textContent = 'Confirm';
        }
        // Likewise the list a confirm in flight had frozen.
        setListInert(false);
        return true;
    }

    // ─── UI rendering ──────────────────────────────────────────────

    function renderHeader(ctx) {
        const titleEl = $('grab-picker-title');
        const subtitleEl = $('grab-picker-subtitle');
        if (titleEl) titleEl.textContent = ctx.title || 'Release';
        if (subtitleEl) {
            const parts = [];
            if (ctx.size) parts.push(ctx.size);
            if (ctx.seeders != null) parts.push(`${ctx.seeders} seeders`);
            if (ctx.group) parts.push(ctx.group);
            subtitleEl.textContent = parts.join(', ');
        }
    }

    function renderStatus(text, opts) {
        opts = opts || {};
        const body = $('grab-picker-body');
        if (!body) return;
        const errCls = opts.error ? ' grab-picker-status-error' : '';
        const spinner = opts.spinner ? '<div class="grab-picker-spinner" aria-hidden="true"></div>' : '';
        body.innerHTML = `
            <div class="grab-picker-status${errCls}">
                ${spinner}
                <div>${escHtml(text)}</div>
                ${opts.hint ? `<div class="form-hint" style="max-width:420px">${escHtml(opts.hint)}</div>` : ''}
            </div>
        `;
        const footer = $('grab-picker-footer');
        if (footer) footer.style.display = opts.showFooter ? 'flex' : 'none';
        const toolbar = $('grab-picker-toolbar');
        if (toolbar) toolbar.style.display = opts.showToolbar ? 'flex' : 'none';
    }

    function renderFileList() {
        const body = $('grab-picker-body');
        if (!body || !session) return;
        const toolbar = $('grab-picker-toolbar');
        const footer = $('grab-picker-footer');
        if (toolbar) toolbar.style.display = 'flex';
        if (footer) footer.style.display = 'flex';

        const banner = (session.blocklisted && !session.unblockAcked)
            ? renderBlocklistBanner()
            : '';
        const note = session.preselectNote
            ? `<div class="grab-picker-preselect form-hint">${escHtml(session.preselectNote)}</div>`
            : '';
        const list = (session.view === 'tree') ? renderTreeView() : renderFlatView();
        body.innerHTML = banner + note + list;
        attachRowHandlers();
        attachBlocklistHandlers();
        updateSelectionTotal();
        updateViewToggle();
    }

    function renderBlocklistBanner() {
        return `
            <div class="grab-picker-blocklist-banner" role="alert">
                <div class="grab-picker-blocklist-text">
                    <strong>Previously blocklisted.</strong>
                    This release is in the blocked list from an earlier grab.
                    Clicking <em>Unblock and continue</em> will clear the old
                    blocklist entry and start a fresh grab with your
                    selections. Closing this modal leaves the blocklist alone.
                </div>
                <button type="button" class="btn btn-primary" data-grab-picker-action="unblock">
                    Unblock and continue
                </button>
            </div>
        `;
    }

    function attachBlocklistHandlers() {
        const btn = document.querySelector('[data-grab-picker-action="unblock"]');
        if (btn) {
            btn.addEventListener('click', () => {
                if (!session) return;
                session.unblockAcked = true;
                renderFileList();
            });
        }
    }

    // The default view: one line per file, by base name. Folders are the
    // Tree view's.
    function renderFlatView() {
        const rows = session.files.map((f, idx) => {
            const checked = session.wanted.has(idx) ? 'checked' : '';
            const rowCls = session.wanted.has(idx) ? '' : ' grab-picker-row-unwanted';
            const base = f.name.split('/').pop() || f.name;
            const ep = episodeLabel(f.episodes);
            const epTag = ep ? `<span class="tag grab-picker-file-ep">${escHtml(ep)}</span>` : '';
            return `
                <tr data-idx="${idx}" class="${rowCls}">
                    <td class="col-check"><input type="checkbox" data-role="file-check" data-idx="${idx}" ${checked}></td>
                    <td>
                        <div class="grab-picker-file-name">${escHtml(base)}${epTag}</div>
                    </td>
                    <td class="col-size">${escHtml(formatBytes(f.size))}</td>
                </tr>
            `;
        }).join('');
        return `
            <div class="grab-picker-file-list">
                <table>
                    <tbody>${rows}</tbody>
                </table>
            </div>
        `;
    }

    // The Tree view: the release's folders as they are, a folder's own
    // files before its subfolders, so what follows a folder's row is what
    // is in it. A folder's box stands for every file under it. <details>
    // does the folding; `session.collapsed` remembers shut folders across
    // redraws.
    function renderTreeView() {
        const root = { subdirs: new Map(), files: [] };
        session.files.forEach((f, idx) => {
            const segs = f.name.split('/');
            const leaf = segs.pop();
            let node = root;
            for (const s of segs) {
                if (!node.subdirs.has(s)) node.subdirs.set(s, { subdirs: new Map(), files: [] });
                node = node.subdirs.get(s);
            }
            node.files.push({ idx, name: leaf });
        });

        function sumNode(node) {
            let total = 0;
            for (const f of node.files) total += session.files[f.idx].size || 0;
            for (const [, sub] of node.subdirs) total += sumNode(sub);
            return total;
        }

        const chevron = '<svg class="grab-picker-tree-arrow" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m9 6 6 6-6 6"/></svg>';

        function renderNode(node, path) {
            let html = '';
            for (const f of node.files) {
                const idx = f.idx;
                const checked = session.wanted.has(idx) ? 'checked' : '';
                const rowCls = session.wanted.has(idx) ? '' : ' grab-picker-row-unwanted';
                const size = session.files[idx].size;
                const ep = episodeLabel(session.files[idx].episodes);
                const epTag = ep ? `<span class="tag grab-picker-file-ep">${escHtml(ep)}</span>` : '';
                html += `<div class="grab-picker-tree-row grab-picker-tree-file${rowCls}" data-idx="${idx}">
                    <span class="grab-picker-tree-arrow"></span>
                    <input type="checkbox" data-role="file-check" data-idx="${idx}" ${checked}>
                    <span class="grab-picker-file-name">${escHtml(f.name)}${epTag}</span>
                    <span class="col-size">${escHtml(formatBytes(size))}</span>
                </div>`;
            }
            const dirNames = Array.from(node.subdirs.keys()).sort();
            for (const name of dirNames) {
                const sub = node.subdirs.get(name);
                const dir = path + name + '/';
                const open = session.collapsed.has(dir) ? '' : ' open';
                html += `<details class="grab-picker-tree-dir" data-dir="${escHtml(dir)}"${open}>
                    <summary class="grab-picker-tree-row">
                        ${chevron}
                        <input type="checkbox" data-role="dir-check" aria-label="Everything in ${escHtml(name)}">
                        <span class="grab-picker-file-name">${escHtml(name)}</span>
                        <span class="col-size">${escHtml(formatBytes(sumNode(sub)))}</span>
                    </summary>
                    <div class="grab-picker-tree-children">${renderNode(sub, dir)}</div>
                </details>`;
            }
            return html;
        }

        return `<div class="grab-picker-file-list"><div class="grab-picker-tree">${renderNode(root, '')}</div></div>`;
    }

    // A folder's box: ticked with all its files, part-ticked (forms.css
    // `[data-partial]`) with some.
    function syncFolderBoxes() {
        const body = $('grab-picker-body');
        if (!body) return;
        body.querySelectorAll('input[data-role="dir-check"]').forEach(box => {
            const files = box.closest('details').querySelectorAll('input[data-role="file-check"]');
            let ticked = 0;
            files.forEach(f => { if (f.checked) ticked++; });
            const some = ticked > 0 && ticked < files.length;
            box.checked = files.length > 0 && ticked === files.length;
            box.indeterminate = some;
            box.toggleAttribute('data-partial', some);
        });
    }

    // A hand edit makes the preselect note and its count stale.
    function selectionChangedByHand() {
        const body = $('grab-picker-body');
        if (session.preselectNote) {
            session.preselectNote = '';
            const note = body && body.querySelector('.grab-picker-preselect');
            if (note) note.remove();
        }
        syncFolderBoxes();
        updateSelectionTotal();
        queueSelectionSync();
    }

    function attachRowHandlers() {
        const body = $('grab-picker-body');
        if (!body) return;
        // The strike-through follows in place, with no redraw, so the
        // list keeps its scroll.
        const setFile = (cb, on) => {
            const idx = Number(cb.dataset.idx);
            cb.checked = on;
            if (on) session.wanted.add(idx);
            else session.wanted.delete(idx);
            const row = cb.closest('tr, .grab-picker-tree-file');
            if (row) row.classList.toggle('grab-picker-row-unwanted', !on);
        };
        body.querySelectorAll('input[data-role="file-check"]').forEach(cb => {
            cb.addEventListener('change', () => {
                setFile(cb, cb.checked);
                selectionChangedByHand();
            });
            // The whole row is the target, not the 16px box alone.
            const row = cb.closest('tr, .grab-picker-tree-file');
            if (row) {
                row.addEventListener('click', evt => {
                    if (evt.target instanceof Element && evt.target.closest('input, a, button')) return;
                    cb.click();
                });
            }
        });
        // A folder's box: every file under it, subfolders included.
        body.querySelectorAll('input[data-role="dir-check"]').forEach(box => {
            box.addEventListener('change', () => {
                const on = box.checked;
                box.closest('details')
                    .querySelectorAll('input[data-role="file-check"]')
                    .forEach(cb => setFile(cb, on));
                selectionChangedByHand();
            });
        });
        body.querySelectorAll('details.grab-picker-tree-dir').forEach(dir => {
            dir.addEventListener('toggle', () => {
                if (!session) return;
                if (dir.open) session.collapsed.delete(dir.dataset.dir);
                else session.collapsed.add(dir.dataset.dir);
            });
        });
        syncFolderBoxes();
    }

    function updateSelectionTotal() {
        const totalEl = $('grab-picker-total');
        if (!totalEl || !session) return;
        let selected = 0;
        let total = 0;
        for (let i = 0; i < session.files.length; i++) {
            total += session.files[i].size || 0;
            if (session.wanted.has(i)) selected += session.files[i].size || 0;
        }
        totalEl.innerHTML = `Selected <strong>${escHtml(formatBytes(selected))}</strong>
            of ${escHtml(formatBytes(total))}
            (${session.wanted.size} of ${session.files.length} files)`;
        // Nothing ticked: Confirm would add a torrent with every file
        // skipped, and the walkaway sweep reads an empty selection as a
        // cancel. Left alone while Confirm's answer is on its way.
        const confirmBtn = $('grab-picker-confirm');
        if (confirmBtn && !session.confirming) {
            const none = session.wanted.size === 0;
            confirmBtn.disabled = none;
            confirmBtn.title = none ? 'Tick at least one file' : '';
        }
        updateToolbar();
    }

    // `episodes` is the show's own files (no tag), `extras` any tagged
    // file, anything else one tag. A file with two tags is of both kinds.
    function isOfKind(file, kind) {
        const tags = extraTags(file);
        if (kind === 'episodes') return tags.length === 0;
        if (kind === 'extras') return tags.length > 0;
        return tags.includes(kind);
    }

    // Select and Deselect appear only for a release with extras. A row is
    // off when it would change nothing, a button once all its rows are.
    function updateToolbar() {
        if (!session) return;
        const all = $('grab-picker-all');
        if (all) {
            const n = session.wanted.size;
            const some = n > 0 && n < session.files.length;
            all.checked = n > 0 && !some;
            all.indeterminate = some;
            all.toggleAttribute('data-partial', some);
        }
        const kinds = EXTRA_KINDS.filter(([tag]) => session.files.some(f => isOfKind(f, tag)));
        // Episodes, then all extras (only when there are several kinds),
        // then each kind.
        const rows = [['episodes', 'Episodes']];
        if (kinds.length > 1) rows.push(['extras', 'All extras']);
        const counts = new Map();
        rows.concat(kinds).forEach(([kind]) => {
            let total = 0;
            let ticked = 0;
            session.files.forEach((f, i) => {
                if (!isOfKind(f, kind)) return;
                total++;
                if (session.wanted.has(i)) ticked++;
            });
            counts.set(kind, { total, ticked });
        });
        const signature = kinds.map(([tag]) => tag).join(' ');
        document.querySelectorAll('[data-grab-picker-kinds]').forEach(menu => {
            const panel = menu.querySelector('.dropdown-menu');
            const trigger = menu.querySelector('[data-menu-trigger]');
            if (!panel || !trigger) return;
            menu.hidden = kinds.length === 0;
            // Rows are written once per file list and only toggled after,
            // so a clicked row is still in the page when base.js closes
            // the menu and hands focus back.
            if (panel.dataset.kinds !== signature) {
                panel.dataset.kinds = signature;
                const row = ([kind, label]) => `<button type="button" class="dropdown-item" data-grab-picker-kind="${kind}" data-menu-close>${escHtml(label)}</button>`;
                panel.innerHTML = rows.map(row).join('')
                    + '<div class="dropdown-sep" role="separator"></div>'
                    + kinds.map(row).join('');
            }
            const selecting = menu.dataset.grabPickerKinds === 'select';
            let any = false;
            panel.querySelectorAll('[data-grab-picker-kind]').forEach(btn => {
                const c = counts.get(btn.dataset.grabPickerKind) || { total: 0, ticked: 0 };
                btn.disabled = selecting ? c.ticked === c.total : c.ticked === 0;
                if (!btn.disabled) any = true;
            });
            trigger.disabled = !any;
        });
    }

    function updateViewToggle() {
        if (!session) return;
        document.querySelectorAll('[data-grab-picker-view]').forEach(row => {
            const on = row.dataset.grabPickerView === session.view;
            row.classList.toggle('active', on);
            row.setAttribute('aria-pressed', on ? 'true' : 'false');
        });
    }

    // ─── Toolbar actions ───────────────────────────────────────────

    // "Select all": every file, or none.
    function applyFilter(action) {
        if (!session) return;
        session.preselectNote = '';
        if (action === 'check-all') {
            session.wanted = new Set(session.files.map((_, i) => i));
        } else if (action === 'uncheck-all') {
            session.wanted = new Set();
        } else {
            return;
        }
        renderFileList();
        queueSelectionSync();
    }

    // Tick or untick every file of a kind, leaving the rest.
    function pickKind(kind, select) {
        if (!session) return;
        session.preselectNote = '';
        session.files.forEach((f, i) => {
            if (!isOfKind(f, kind)) return;
            if (select) session.wanted.add(i);
            else session.wanted.delete(i);
        });
        renderFileList();
        queueSelectionSync();
    }

    // ─── Server communication ──────────────────────────────────────

    function pollPreview() {
        if (!session) return;
        const forId = session.previewId;
        fetch(`/api/grab/preview/${encodeURIComponent(forId)}`)
            .then(r => {
                if (r.status === 404) {
                    // The sweep committed it or a cancel fired.
                    previewGone(forId);
                    return null;
                }
                if (!r.ok) throw new Error(`preview fetch failed (${r.status})`);
                return r.json();
            })
            .then(data => {
                if (!data || !session) return;
                if (data.status === 'error') {
                    // Terminal: the user closes and the sweep cleans up.
                    renderStatus(data.error || 'Metadata fetch failed', {
                        error: true,
                        hint: 'The tracker may be slow or the release may have no seeders yet. Close this modal to let the background sweep handle it, or open the Downloads page to manage the paused torrent directly.',
                    });
                    if (session.heartbeatTimer) clearInterval(session.heartbeatTimer);
                    return;
                }
                if (data.status === 'ready') {
                    session.files = data.file_list || [];
                    session.blocklisted = !!data.blocklisted;
                    session.unblockAcked = session.unblockAcked || false;
                    session.wanted = new Set();
                    for (let i = 0; i < session.files.length; i++) session.wanted.add(i);
                    const unwanted = computeDefaultUnwanted(session.files);
                    unwanted.forEach(i => session.wanted.delete(i));
                    applyWantedEpisodes();
                    renderFileList();
                    // The walkaway sweep must know the preselection
                    // from the first moment the list is shown.
                    flushSelectionSync();
                    return;
                }
                // Still fetching_metadata.
                session.pollTimer = setTimeout(pollPreview, POLL_INTERVAL_MS);
            })
            .catch(err => {
                console.error('[grab-picker] poll failed:', err);
                if (!session) return;
                // Network blip: retry, slower.
                session.pollTimer = setTimeout(pollPreview, POLL_INTERVAL_MS * 2);
            });
    }

    // The server no longer holds this preview: the walkaway sweep took it
    // (a background tab's timers can be slowed past the heartbeat window),
    // or another tab confirmed or cancelled it. Say so and take Confirm
    // away. Polling has ended once the list is shown, so this is the only
    // place that finds out.
    function previewGone(forId) {
        if (!session || session.previewId !== forId) return;
        if (session.pollTimer) { clearTimeout(session.pollTimer); session.pollTimer = null; }
        if (session.heartbeatTimer) { clearInterval(session.heartbeatTimer); session.heartbeatTimer = null; }
        if (session.selectionTimer) { clearTimeout(session.selectionTimer); session.selectionTimer = null; }
        session.gone = true;
        renderStatus('This preview is no longer open.', {
            hint: 'It was left too long, or it was confirmed or closed in another tab. If the release is in Activity → Queue, it was grabbed with the files that were ticked. If it is not there, close this and grab it again.',
        });
        const toolbar = $('grab-picker-toolbar');
        if (toolbar) toolbar.style.display = 'none';
        const footer = $('grab-picker-footer');
        if (footer) footer.style.display = 'none';
        const confirmBtn = $('grab-picker-confirm');
        if (confirmBtn) confirmBtn.disabled = true;
    }

    function sendHeartbeat() {
        if (!session) return;
        const forId = session.previewId;
        fetch(`/api/grab/heartbeat/${encodeURIComponent(forId)}`, { method: 'POST' })
            .then(r => {
                if (r.status === 404) previewGone(forId);
            })
            .catch(() => {/* transient network errors; next tick retries */});
    }

    // ─── Selection sync (the walkaway auto-commit's input) ─────────
    //
    // Posted debounced after a change, and at once when the list arrives,
    // so a dead browser's picker commits what was ticked rather than the
    // whole release.
    const SELECTION_DEBOUNCE_MS = 400;

    function selectionPayload() {
        return JSON.stringify({ wanted_indices: Array.from(session.wanted).sort((a, b) => a - b) });
    }

    function sendSelection(useBeacon) {
        if (!session || !session.previewId || !session.files.length) return;
        const url = `/api/grab/selection/${encodeURIComponent(session.previewId)}`;
        const body = selectionPayload();
        if (useBeacon && navigator.sendBeacon) {
            try {
                navigator.sendBeacon(url, new Blob([body], { type: 'application/json' }));
                return;
            } catch (_) { /* fall through to fetch */ }
        }
        fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body,
            keepalive: true,
        }).catch(() => {/* transient; the next change resends */});
    }

    function queueSelectionSync() {
        if (!session) return;
        if (session.selectionTimer) clearTimeout(session.selectionTimer);
        session.selectionTimer = setTimeout(() => {
            if (session) session.selectionTimer = null;
            sendSelection(false);
        }, SELECTION_DEBOUNCE_MS);
    }

    function flushSelectionSync(useBeacon) {
        if (!session) return;
        if (session.selectionTimer) {
            clearTimeout(session.selectionTimer);
            session.selectionTimer = null;
        }
        sendSelection(!!useBeacon);
    }

    // Reassigned on every run of this script (each boosted visit), so the
    // once-bound pagehide listener reaches the instance that owns
    // `session`, not the first visit's stale closure.
    window.__ryokanGrabPickerFlush = function () {
        if (!session) {
            // Still waiting for the preview: no id yet, and this page
            // won't be here for the answer.
            if (opening) {
                cancelPreviewByHash(opening.infoHash, true);
                opening = null;
            }
            return;
        }
        abandonSession(true);
        resetSession();
        // A page restored from the back-forward cache must not show the
        // picker of a preview that is gone.
        const modal = $('grab-picker-modal');
        if (modal) window.ryokanModal.close(modal);
    };
    if (!window.__ryokanGrabPickerPageHideBound) {
        window.__ryokanGrabPickerPageHideBound = true;
        window.addEventListener('pagehide', () => {
            const flush = window.__ryokanGrabPickerFlush;
            if (typeof flush === 'function') flush();
        });
    }

    // While Confirm's answer is on its way the list is frozen: what was
    // ticked at the press is what was sent.
    function setListInert(on) {
        ['grab-picker-body', 'grab-picker-toolbar'].forEach(id => {
            const el = $(id);
            if (el) el.inert = !!on;
        });
    }

    function confirmGrab() {
        if (!session || session.confirming || session.gone) return;
        const confirmBtn = $('grab-picker-confirm');
        if (confirmBtn) { confirmBtn.disabled = true; confirmBtn.textContent = 'Sending…'; }
        setListInert(true);
        const wantedIndices = Array.from(session.wanted).sort((a, b) => a - b);
        // Read now: the dialog can be closed while this is out, which
        // drops the session.
        const fileCount = session.files.length;
        const onConfirm = session.onConfirm;
        const previewId = session.previewId;
        // From here a close is not a cancel: the grab was asked for.
        session.confirming = true;
        fetch('/api/grab/confirm', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({
                preview_id: session.previewId,
                wanted_indices: wantedIndices,
                // The user acknowledged the blocklist warning: the server
                // flips the old failed rows to `replaced`.
                unblock: !!session.unblockAcked,
            }),
        })
        .then(async r => {
            // A refusal is plain text. Nothing was grabbed and the
            // preview is still there, so the picker stays open.
            const text = await r.text().catch(() => '');
            if (!r.ok) {
                throw new Error(text || `confirm failed (${r.status})`);
            }
            try { return JSON.parse(text); } catch (_) { return {}; }
        })
        .then(data => {
            const errs = (data && data.file_priority_errors) || [];
            if (errs.length) {
                window.ryokanToast && window.ryokanToast({
                    kind: 'warn',
                    title: 'Grab sent with partial errors',
                    body: errs.join('\n'),
                });
            } else {
                window.ryokanToast && window.ryokanToast({
                    kind: 'success',
                    title: 'Grab sent',
                    body: `${wantedIndices.length} of ${fileCount} files queued`,
                });
            }
            // Close only this session's dialog: another release's picker
            // may have been opened since, and closing it would cancel its
            // preview.
            if (session && session.previewId === previewId) {
                session.confirmed = true;
                setListInert(false);
                closeModal();
            }
            if (typeof onConfirm === 'function') {
                try { onConfirm(data); } catch (e) { console.error('[grab-picker] onConfirm threw:', e); }
            }
        })
        .catch(err => {
            if (session && session.previewId === previewId) {
                // Still open: Confirm can be pressed again and a close is
                // a cancel again. After a close the button may be another
                // picker's, so it is only restored here.
                session.confirming = false;
                setListInert(false);
                if (confirmBtn) {
                    confirmBtn.textContent = 'Confirm';
                    confirmBtn.disabled = session.wanted.size === 0;
                }
            } else {
                // Closed while sending, and the toast says it failed, so
                // the sweep must not commit the preview.
                cancelPreview(previewId, false);
            }
            window.ryokanToast && window.ryokanToast({
                kind: 'error',
                title: 'Grab confirm failed',
                body: (err && err.message) || 'Unknown error',
            });
        });
    }

    // ─── Public entry point ────────────────────────────────────────

    // Open the picker for a release. `ctx` (optional): `title`, `size`
    // (human string), `seeders`, `group`, `infoHash`, `indexerId`,
    // `seriesId`, `isBatch`, `wantedEpisodes`, `onConfirm`. Without
    // `infoHash` it is read from the magnet; a `.torrent` URL then fails.
    window.openGrabPicker = function openGrabPicker(url, ctx) {
        ctx = ctx || {};
        if (session || opening) return; // one modal at a time

        const infoHash = (ctx.infoHash || extractInfoHash(url) || '').toLowerCase();
        if (!infoHash) {
            window.ryokanToast && window.ryokanToast({
                kind: 'error',
                title: 'Grab failed',
                body: 'Could not determine info hash for this release. Falling back to direct grab is not implemented yet.',
            });
            return;
        }

        if (!openModal()) return;
        // This attempt, until its preview answers. A close clears it
        // (`onPickerClosed`), so a late answer knows it is no longer
        // wanted. Otherwise the answer made a session with no dialog,
        // whose heartbeat kept the pending grab alive and blocked every
        // later Grab at "one modal at a time".
        const attempt = { infoHash };
        opening = attempt;
        renderHeader(ctx);
        renderStatus('Adding torrent and waiting for metadata…', { spinner: true });

        const body = {
            url,
            info_hash: infoHash,
            release_metadata: {
                title: ctx.title || '',
                size: ctx.size || '',
                seeders: ctx.seeders != null ? Number(ctx.seeders) : null,
                group: ctx.group || '',
                // The search hit's batch flag, taken verbatim instead of
                // inferred from the file count.
                is_batch: !!ctx.isBatch,
            },
        };
        if (ctx.seriesId) body.series_id = Number(ctx.seriesId);
        // The source indexer, so the preview goes to that indexer's
        // download client and the grab gets its seed rules.
        if (ctx.indexerId != null && ctx.indexerId !== '') body.indexer_id = Number(ctx.indexerId);

        fetch('/api/grab/preview', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify(body),
        })
        .then(async r => {
            // A refusal is plain text (another series' download, no
            // client set up). A page of markup (a proxy's error page) is
            // not a sentence.
            const text = await r.text().catch(() => '');
            let data = {};
            try { data = JSON.parse(text); } catch (_) {}
            if (!r.ok) {
                const plain = text.trim();
                const said = plain && plain.charAt(0) !== '<' ? plain.slice(0, 400) : '';
                const msg = (data && data.message) || (typeof data === 'string' ? data : '') || said || `preview failed (${r.status})`;
                const err = new Error(msg);
                err.status = r.status;
                throw err;
            }
            return data;
        })
        .then(data => {
            // Closed meanwhile: cancel the new preview, unless the same
            // release has been opened again. The server hands a repeat
            // request the first one's preview, so this late answer can
            // name the live picker's own id.
            if (opening !== attempt) {
                const id = data && data.preview_id;
                const live = (session && (session.previewId === id || session.infoHash === attempt.infoHash))
                    || (opening && opening.infoHash === attempt.infoHash);
                if (!live) cancelPreview(id, false);
                return;
            }
            opening = null;
            session = {
                previewId: data.preview_id,
                infoHash: attempt.infoHash,
                files: [],
                wanted: new Set(),
                view: 'flat',
                // Folders shut in the Tree view, by path.
                collapsed: new Set(),
                pollTimer: null,
                heartbeatTimer: null,
                selectionTimer: null,
                onConfirm: typeof ctx.onConfirm === 'function' ? ctx.onConfirm : null,
                // The caller's wanted episodes (applyWantedEpisodes).
                wantedEpisodes: Array.isArray(ctx.wantedEpisodes)
                    ? ctx.wantedEpisodes.map(Number).filter(n => n > 0)
                    : [],
                preselectNote: '',
            };
            // At once, so slow metadata doesn't trip the TTL sweep
            // before the first interval.
            sendHeartbeat();
            session.heartbeatTimer = setInterval(sendHeartbeat, HEARTBEAT_INTERVAL_MS);
            pollPreview();
        })
        .catch(err => {
            if (opening !== attempt) return;
            opening = null;
            // A 409 (someone's download already) is not the client's
            // fault, so no hint.
            renderStatus((err && err.message) || 'Failed to open grab preview', {
                error: true,
                hint: err && err.status === 409 ? '' : 'Check that the download client is configured and reachable in Settings.',
            });
        });
    };

    // ─── Global handlers ───────────────────────────────────────────
    //
    // `gpBound` guards keep repeated mounts from stacking listeners.
    // Closing itself (X, Escape, click outside) is base.js's.
    function bindGrabPickerHandlers() {
        const backdrop = $('grab-picker-modal');
        const confirm = $('grab-picker-confirm');
        const selectAll = $('grab-picker-all');

        function bindOnce(el, ev, handler) {
            if (!el || el.dataset.gpBound === '1') return;
            el.dataset.gpBound = '1';
            el.addEventListener(ev, handler);
        }
        // The dialog element is new on every page and this script runs
        // again with it, so the handlers bound here belong to the instance
        // that owns `session`.
        bindOnce(backdrop, 'ryokan:modal-close', onPickerClosed);
        bindOnce(confirm, 'click', confirmGrab);
        // A part-ticked box turns ticked when clicked: some files become
        // every file, and a second click none.
        bindOnce(selectAll, 'change', () => {
            applyFilter(selectAll.checked ? 'check-all' : 'uncheck-all');
        });
        // Select and Deselect rows come and go with the file list, so each
        // panel delegates.
        document.querySelectorAll('[data-grab-picker-kinds]').forEach(menu => {
            const select = menu.dataset.grabPickerKinds === 'select';
            bindOnce(menu.querySelector('.dropdown-menu'), 'click', evt => {
                const row = evt.target instanceof Element
                    ? evt.target.closest('[data-grab-picker-kind]')
                    : null;
                if (row && !row.disabled) pickKind(row.dataset.grabPickerKind, select);
            });
        });
        // The View menu's rows; base.js closes the menu
        // (`data-menu-close`).
        document.querySelectorAll('[data-grab-picker-view]').forEach(row => {
            bindOnce(row, 'click', () => {
                if (!session) return;
                session.view = row.dataset.grabPickerView === 'tree' ? 'tree' : 'flat';
                renderFileList();
            });
        });
    }
    // Bound through the page lifecycle (`htmx.onLoad`, after the swap
    // completes): binding at script execution raced the boosted swap and
    // the dialog's element was not always there yet. DOMContentLoaded
    // fires only on the first full load, hence the readyState fallback.
    if (typeof window.ryokanRegisterPageInit === 'function') {
        window.ryokanRegisterPageInit('grab-picker', {
            check: function () { return !!document.getElementById('grab-picker-modal'); },
            mount: bindGrabPickerHandlers,
            unmount: unmountGrabPicker,
        });
    } else if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', bindGrabPickerHandlers);
    } else {
        bindGrabPickerHandlers();
    }
})();
