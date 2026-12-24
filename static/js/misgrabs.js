// Activity > Misgrabs. Restore and Dismiss are plain hx-post rows: success
// is an empty 200 that swaps the row away, with the outcome in an
// HX-Trigger event that one listener toasts (and shows the empty state
// once the table drains). A failure comes back with HX-Reswap: none, so
// the row stays and only the toast fires.
(function () {
    if (window.__ryokanMisgrabDocListeners) return;
    window.__ryokanMisgrabDocListeners = true;

    document.addEventListener('ryokan-misgrab-action', function (ev) {
        var d = (ev && ev.detail) || {};
        if (typeof window.ryokanToast === 'function') {
            window.ryokanToast({
                kind: d.ok ? 'success' : 'error',
                title: d.ok
                    ? (d.action === 'restore' ? 'Misgrab restored' : 'Misgrab dismissed')
                    : (d.action === 'restore' ? 'Restore failed' : 'Dismiss failed'),
                body: d.message || '',
                category: 'grab',
            });
        }
        if (!d.ok) return;
        // The row swap happens after this event; check on the next tick.
        setTimeout(function () {
            var table = document.getElementById('misgrab-table');
            var empty = document.getElementById('misgrab-empty-state');
            var tbody = table ? table.querySelector('tbody') : null;
            if (tbody && tbody.querySelectorAll('tr').length === 0) {
                table.hidden = true;
                if (empty) empty.hidden = false;
            }
        }, 50);
    });
})();
