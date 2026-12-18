// grab_picker.js — interactive file-picker modal (issue #83).
//
// Exposes `window.openGrabPicker(url, ctx)` for callers that want to
// open a pending-grab preview and let the user pick files before the
// torrent starts downloading. The modal lives in search.html; the JS
// polls the preview/poll/confirm endpoints (POST /api/grab/preview, GET
// /api/grab/preview/{id}, POST /api/grab/heartbeat/{id}, POST
// /api/grab/confirm) to drive the lifecycle.
//
// Scope notes:
//   * What a file is (an episode, or which kind of extra) is the
//     server's answer, `PreviewFile.extra`, read from the file's name
//     by the parser the import uses. The first selection leaves out
//     what is plainly not the show (an opening or ending, a preview,
//     a sample, a readme or NFO), never a file that is an extra only
//     by its folder.
//   * No "Wait another 30s" / "Grab with defaults" dialog on metadata
//     timeout — deferred (needs a retry endpoint + a
//     commit-with-empty-file-list path). Error state surfaces the
//     message and a Close button; the TTL sweep handles cleanup if
//     metadata never arrives.
//   * Only Confirm grabs. Closing the dialog any other way (the X,
//     Escape, a click outside), closing the tab or leaving the
//     page cancels the preview (POST /api/grab/cancel): the paused
//     torrent is removed when the preview added it and nothing is
//     grabbed. It used to be the other way round (plan decision #4):
//     a closed picker was grabbed about two minutes later, and the
//     docs carried a warning box to say so.
//   * The tick state is still posted as it changes (POST
//     /api/grab/selection/{id}), for the one case left where the
//     server hears nothing: a browser that died or lost the network
//     with the picker open. The sweep then commits that selection,
//     or every file when none was posted.
//   * Same-hash dedup's "show current priorities" path (decision #6)
//     is deferred — the dedup only covers the Tab 1 / Tab 2
//     concurrency case via the server-side pre-flight check.

(function () {
    'use strict';

    const POLL_INTERVAL_MS = 750;
    const HEARTBEAT_INTERVAL_MS = 30_000;

    // Active session state — one modal at a time. Nested calls during
    // an open session are a no-op so a double-click on Grab doesn't
    // spawn two preview rows.
    let session = null;
    // The attempt whose preview has been asked for and not answered
    // yet (see `openGrabPicker`); null otherwise.
    let opening = null;

    function $(id) { return document.getElementById(id); }

    // The one HTML escaper is base.js's (quotes included, for attribute
    // values). This is its name in this file.
    const escHtml = window.ryokanEscapeHtml;

    // Counted in 1024s, so named that way (GiB, as Nyaa's own size in
    // the header is), not GB.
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

    // Extract the 40-char v1 infohash from a magnet URI. Mirrors the
    // server's `services::nyaa::extract_hash` but client-side so we
    // can pass it verbatim to /api/grab/preview (required field). For
    // `.torrent` HTTP URLs we return empty — the server re-derives on
    // its end, and the browser side doesn't need to hash .torrent files in-browser.
    function extractInfoHash(url) {
        if (!url) return '';
        const m = /xt=urn:btih:([a-fA-F0-9]{40})/.exec(url);
        return m ? m[1].toLowerCase() : '';
    }

    // What a file is comes from the server (`PreviewFile.extra`,
    // `handlers::grab::file_extra_tags`): no tags for the show's own
    // files, else one or more of the kinds below. This file used to
    // decide with patterns of its own, and `\bNC(OP|ED)\b` never
    // matched `NCOP1`: a numbered creditless file was ticked at first
    // and "Uncheck NCOPs/NCEDs" left it ticked.
    //
    // The kinds of extra, in the order the Select and Deselect menus
    // list them, each with its row's label.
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

    // Left out of the first selection: what is plainly not the show.
    // A file that is an extra only by its folder stays ticked, as
    // before; Deselect takes those out too.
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

    // Wanted-page batch grabs: keep only the files whose parsed
    // episodes (`PreviewFile.episodes`, parsed server-side) include one
    // the caller wants, so a twelve-episode pack for two missing
    // episodes downloads two files, and the commit records those two.
    // When no file matches (a pack whose names carry no numbers), the
    // default selection stands and the note says so; the user can still
    // pick by hand.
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
            // Every match looks like an extra (a sample, an NCOP).
            // Nothing is ticked, Confirm is off, and a walkaway
            // cancels; the user picks by hand.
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

    // Tell the server a preview is off: it removes the paused torrent
    // (when the preview added it) and drops the row, so nothing is
    // grabbed. A beacon when the page itself is going away, since a
    // fetch would be cancelled with it.
    function cancelPreview(previewId, useBeacon) {
        if (!previewId) return;
        postCancel(JSON.stringify({ preview_id: previewId }), useBeacon);
    }

    // The same for a preview whose request has not answered yet, so
    // there is no id to name it by: the server finds it by the
    // release's info hash. Only the page going away needs it. A
    // dialog closed during the wait, or a boosted navigation, leaves
    // this script running, and the answer cancels by id when it comes
    // (`openGrabPicker`); a closed or reloaded tab hears no answer, and
    // the preview it left was grabbed whole by the walkaway sweep.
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

    // The session ends without a Confirm: cancel it, unless Confirm was
    // pressed and its answer is still on the way (`confirmGrab` then
    // settles it) or has already come.
    function abandonSession(useBeacon) {
        if (session && !session.confirming && !session.confirmed) {
            cancelPreview(session.previewId, useBeacon);
        }
    }

    // A boosted navigation away from a page that holds the picker: the
    // modal's markup is gone, so the session ends the way a close does.
    function unmountGrabPicker() {
        opening = null;
        abandonSession(false);
        resetSession();
    }

    // What closing means for the session, however the dialog was
    // closed (the X, Escape, a click outside, or `closeModal`
    // below): bound to the dialog's close event in
    // `bindGrabPickerHandlers`.
    function onPickerClosed() {
        // A preview still on its way has nothing to open into; its
        // answer cancels it (`openGrabPicker`).
        opening = null;
        abandonSession(false);
        resetSession();
    }

    // Showing and hiding is the dialog controller's (base.js). If the
    // dialog was not open there is no close event, so tidy up here.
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
        // Reset the confirm button shape explicitly on open. A prior
        // session's `confirmGrab` sets the button to "Sending…" +
        // disabled, and closeModal doesn't undo it; without this,
        // the next modal open inherits the stale "Sending…" state
        // and the user can't click through.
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

    // The default view: every file under its own name, one line each.
    // Where a file sits is the Tree view's to show. A line with the
    // file's folder used to stand under each name here, and for most
    // releases it was the release's own folder on every row.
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

    // The Tree view: the release's folders as they are. Every row has
    // the same three columns (an arrow for a folder, a box, the name),
    // a folder's contents sit one column further in with a line down
    // their left edge, and a folder's own files come before its
    // subfolders, so what follows a folder's row is what is in it.
    // A folder's box stands for every file under it. <details> does
    // the folding; `session.collapsed` remembers which folders are
    // shut, since the menus and the box above redraw the list.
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

    // A folder's box from its files' boxes: ticked with all of them,
    // part-ticked (the dash, forms.css `[data-partial]`) with some.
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

    // The selection changed by hand: the preselect note describes one
    // the user has now left, and its count would be stale.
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
        // A file's box. The row's strike-through follows in place, with
        // no redraw, so the list stays scrolled where it is.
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
        // Nothing ticked is nothing to grab: Confirm would add a
        // torrent with every file skipped, and the walkaway sweep
        // reads a posted empty selection as a cancel.
        // Not while Confirm's answer is on its way: the button is
        // "Sending…" and off until that settles.
        const confirmBtn = $('grab-picker-confirm');
        if (confirmBtn && !session.confirming) {
            const none = session.wanted.size === 0;
            confirmBtn.disabled = none;
            confirmBtn.title = none ? 'Tick at least one file' : '';
        }
        updateToolbar();
    }

    // Whether a file is of a menu row's kind: `episodes` is the show's
    // own files (no tag), `extras` every file with one, anything else
    // a tag. A file with two tags (a creditless opening in an extras
    // folder) is of both kinds.
    function isOfKind(file, kind) {
        const tags = extraTags(file);
        if (kind === 'episodes') return tags.length === 0;
        if (kind === 'extras') return tags.length > 0;
        return tags.includes(kind);
    }

    // The bar follows the selection. The box is ticked with every file
    // and part-ticked (a dash, forms.css `[data-partial]`) with some.
    // Select and Deselect are there only for a release that has
    // extras: with none, every row would be "every file", which the
    // box already is. A row is off when it would change nothing
    // (Select: all of its files are ticked; Deselect: none is), and a
    // button once all of its rows are.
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
        // Episodes first, then every extra at once (the same as the
        // one kind when there is only one), then each kind.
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
            // The rows are written once per file list and only switched
            // on and off after that, so a click's own row is still in
            // the page when base.js closes the menu and hands the focus
            // back.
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

    // A row of Select or Deselect: tick or untick every file of that
    // kind, and leave the rest of the selection as it is.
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
                    // The sweep committed or a cancel fired. The text
                    // used to say the release was downloading, which a
                    // cancel made untrue.
                    previewGone(forId);
                    return null;
                }
                if (!r.ok) throw new Error(`preview fetch failed (${r.status})`);
                return r.json();
            })
            .then(data => {
                if (!data || !session) return;
                if (data.status === 'error') {
                    // Terminal for now — the two-button retry dialog
                    // needs backend endpoints that aren't implemented yet.
                    // User's action is Close; sweep handles cleanup.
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
                    // The walkaway sweep must know the pre-selection
                    // from the first moment the list is on screen.
                    flushSelectionSync();
                    return;
                }
                // Still fetching_metadata — keep polling.
                session.pollTimer = setTimeout(pollPreview, POLL_INTERVAL_MS);
            })
            .catch(err => {
                console.error('[grab-picker] poll failed:', err);
                if (!session) return;
                // Network blip — don't give up. Retry at the normal cadence.
                session.pollTimer = setTimeout(pollPreview, POLL_INTERVAL_MS * 2);
            });
    }

    // The server no longer holds this preview: the walkaway sweep took
    // it (a tab left in the background long enough has its timers
    // slowed past the heartbeat window), or another tab on the same
    // release confirmed or cancelled it. Say so and take Confirm away.
    // The heartbeat used to only stop itself here, on the word of a
    // comment that the next poll would show the message, but polling
    // ends once the list is on screen: the picker stayed up with a
    // live Confirm over a grab that had already gone through.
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
    // The sweep that commits an abandoned picker used to mark every
    // file wanted; from the Wanted page that meant a whole season pack
    // for one ticked episode. The modal now posts its tick state so
    // the sweep commits that instead: debounced after a change, at
    // once when the list arrives, on close, and from pagehide through
    // sendBeacon (a fetch would be cancelled with the page).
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

    // The window hook below is reassigned on every execution of this
    // script (each boosted visit), so the once-bound window listener
    // always reaches the instance that owns `session`
    // (`window.openGrabPicker` is reassigned the same way) rather
    // than the first visit's stale closure.
    window.__ryokanGrabPickerFlush = function () {
        if (!session) {
            // Still waiting for the preview to answer: there is no id
            // yet, and this page will not be here for the answer.
            if (opening) {
                cancelPreviewByHash(opening.infoHash, true);
                opening = null;
            }
            return;
        }
        abandonSession(true);
        resetSession();
        // A page the browser brings back from its cache must not show
        // the picker of a preview that is gone.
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

    // While Confirm's answer is on its way the list is not to be
    // changed: what was ticked at the press is what was sent.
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
        // Read now: the dialog can be closed while this is being sent,
        // which drops the session, and the answer still has to be
        // reported and handed to the page that asked.
        const fileCount = session.files.length;
        const onConfirm = session.onConfirm;
        const previewId = session.previewId;
        // Closing the dialog from here on is not a cancel: the grab
        // was asked for.
        session.confirming = true;
        fetch('/api/grab/confirm', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({
                preview_id: session.previewId,
                wanted_indices: wantedIndices,
                // Carry the user's acknowledgement of the inline
                // blocklist warning through to the backend so it can
                // flip the old failed rows to `replaced` alongside
                // the fresh grab write.
                unblock: !!session.unblockAcked,
            }),
        })
        .then(async r => {
            // A refusal is plain text (nothing selected, or the client
            // rejected the selection: nothing was grabbed and the
            // preview is still there, so the picker stays open for
            // another try). Read as JSON it came out as "confirm
            // failed (502)" with the reason dropped.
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
            // Only this session's dialog is closed. The dialog can be
            // shut while this was being sent and another release's
            // picker opened since: closing "the" dialog then shut that
            // one and cancelled its preview.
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
                // Still open: Confirm can be pressed again, and a
                // close is a cancel again. The button is this
                // session's to give back; after a close it may be
                // another picker's.
                session.confirming = false;
                setListInert(false);
                if (confirmBtn) {
                    confirmBtn.textContent = 'Confirm';
                    confirmBtn.disabled = session.wanted.size === 0;
                }
            } else {
                // The dialog was closed while this was being sent.
                // The message below says the grab failed, so the
                // preview must not be left for the sweep to commit.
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

    // Open the picker for a given release. `ctx` is optional metadata
    // that feeds the header — `title`, `size` (human string),
    // `seeders`, `group`, `infoHash`, and `indexerId` for a result that
    // came from an indexer. When `infoHash` is omitted we
    // derive it from the magnet URL; a `.torrent` HTTP URL without a
    // hash in the ctx is rejected — the caller must pre-compute it
    // (search results carry `info_hash` in their row data).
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
        // This attempt, until its preview answers. Closing the dialog
        // first clears it (`onPickerClosed`), and the answer then finds
        // it is no longer the one being waited for. Without this a
        // dialog closed during the wait still got a session when the
        // answer came: a heartbeat with no dialog, which kept the
        // pending grab alive and made every later Grab on the page
        // return at "one modal at a time".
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
                // Forward the search-hit's batch flag so the backend's
                // grab-row write picks it up verbatim instead of
                // inferring from file count.
                is_batch: !!ctx.isBatch,
            },
        };
        if (ctx.seriesId) body.series_id = Number(ctx.seriesId);
        // The indexer the result came from, so the preview goes to that
        // indexer's download client and the grab gets its seed rules.
        // Left out, every picker grab was routed and recorded as a
        // Nyaa one.
        if (ctx.indexerId != null && ctx.indexerId !== '') body.indexer_id = Number(ctx.indexerId);

        fetch('/api/grab/preview', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify(body),
        })
        .then(async r => {
            // A refusal is plain text (the release is another series'
            // download, no client is set up). Read as JSON it came out
            // as "preview failed (409)" with the reason dropped. A page
            // of markup (a proxy's error page) is not a sentence.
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
            // Closed meanwhile: the preview that has just been made
            // is cancelled like one closed a moment later. Unless the
            // same release has been opened again since: the server
            // hands a second request for a release the first one's
            // preview, so this late answer names the live picker's
            // own id, and cancelling it took the torrent from under
            // the list on screen.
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
                // Episodes the caller is after (the Wanted page's batch
                // grab): once the file list arrives, only their files
                // start checked. See applyWantedEpisodes.
                wantedEpisodes: Array.isArray(ctx.wantedEpisodes)
                    ? ctx.wantedEpisodes.map(Number).filter(n => n > 0)
                    : [],
                preselectNote: '',
            };
            // Heartbeat immediately so a slow-metadata case doesn't
            // trip the TTL sweep before the first 30s interval fires.
            sendHeartbeat();
            session.heartbeatTimer = setInterval(sendHeartbeat, HEARTBEAT_INTERVAL_MS);
            pollPreview();
        })
        .catch(err => {
            if (opening !== attempt) return;
            opening = null;
            // A release that is somebody's download already is no
            // fault of the client's.
            renderStatus((err && err.message) || 'Failed to open grab preview', {
                error: true,
                hint: err && err.status === 409 ? '' : 'Check that the download client is configured and reachable in Settings.',
            });
        });
    };

    // ─── Global handlers ───────────────────────────────────────────
    //
    // hx-boost re-runs this script on every nav-back, but
    // DOMContentLoaded only fires on the very first full page load —
    // after that, a listener attached to it never executes. Without
    // the readyState check the grab-picker modal's confirm / view /
    // filter handlers and its close teardown would fail to bind on
    // every revisit and the modal would be unresponsive.
    //
    // Per-element `dataset.bound` guards prevent the per-button
    // listeners from accumulating. Closing itself (the X, Escape, a
    // click outside) is the dialog controller's (base.js).
    function bindGrabPickerHandlers() {
        const backdrop = $('grab-picker-modal');
        const confirm = $('grab-picker-confirm');
        const selectAll = $('grab-picker-all');

        function bindOnce(el, ev, handler) {
            if (!el || el.dataset.gpBound === '1') return;
            el.dataset.gpBound = '1';
            el.addEventListener(ev, handler);
        }
        // The dialog's element is new on every page and this script
        // runs again with it. The page lifecycle calls this for each
        // new page with the newest copy's functions, so the handlers
        // bound here belong to the instance that owns `session`.
        bindOnce(backdrop, 'ryokan:modal-close', onPickerClosed);
        bindOnce(confirm, 'click', confirmGrab);
        // A part-ticked box turns ticked when clicked, so some files
        // becomes every file, and a second click none.
        bindOnce(selectAll, 'change', () => {
            applyFilter(selectAll.checked ? 'check-all' : 'uncheck-all');
        });
        // The rows of Select and Deselect come and go with the file
        // list, so each panel listens for its own.
        document.querySelectorAll('[data-grab-picker-kinds]').forEach(menu => {
            const select = menu.dataset.grabPickerKinds === 'select';
            bindOnce(menu.querySelector('.dropdown-menu'), 'click', evt => {
                const row = evt.target instanceof Element
                    ? evt.target.closest('[data-grab-picker-kind]')
                    : null;
                if (row && !row.disabled) pickKind(row.dataset.grabPickerKind, select);
            });
        });
        // The View menu's rows. base.js closes the menu
        // (`data-menu-close`); the per-element guard keeps a second
        // mount from binding a row twice.
        document.querySelectorAll('[data-grab-picker-view]').forEach(row => {
            bindOnce(row, 'click', () => {
                if (!session) return;
                session.view = row.dataset.grabPickerView === 'tree' ? 'tree' : 'flat';
                renderFileList();
            });
        });
    }
    // Wire through the page-lifecycle helper so the bind fires
    // AFTER htmx settles each body swap. Direct script-execution-time
    // binding was racy under boost — the modal element wasn't always
    // queryable yet when the script reached the binding code, so on
    // a boost-nav from another page the close / confirm / view /
    // Escape / filter handlers never attached and the picker was
    // unresponsive. Lifecycle helper wires through `htmx.onLoad`,
    // which fires after the swap completes.
    //
    // The per-element `dataset.gpBound` guards in
    // `bindGrabPickerHandlers` make the mount idempotent, so
    // re-firing on every htmx.onLoad (including in-place refreshes
    // of just the modal markup) doesn't accumulate listeners.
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
