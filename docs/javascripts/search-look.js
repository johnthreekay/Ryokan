// The search dialog in the app's look.
//
// The theme's search dialog keeps its styles in a shadow root, so the
// site stylesheet only reaches its four colors (set in ryokan.css). This
// adds rules inside it: the app's 4px corner and a solid panel instead of
// the blurred one. The rules match structure, not the component's
// classes (regenerated each theme release). If the structure changes
// they stop matching and the dialog falls back to the theme's shape.
(function () {
    'use strict';

    // `!important` throughout: the component's own rules are by class,
    // which outranks any rule that names only structure.
    var RULES = [
        'dialog *, dialog *::before { border-radius: 4px !important; }',
        // The scrim, then the panel.
        'dialog > div:first-child { -webkit-backdrop-filter: none !important; backdrop-filter: none !important; background-color: rgb(var(--color-backdrop) / 0.6) !important; }',
        'dialog > div + div { -webkit-backdrop-filter: none !important; backdrop-filter: none !important; background-color: rgb(var(--color-background)) !important; border-color: rgb(var(--color-foreground) / 0.14) !important; }',
    ].join('\n');

    // The component fills its root on first open and may redraw it, so
    // the rules are re-added whenever they go missing.
    function dress(host) {
        var root = host && host.shadowRoot;
        if (!root) return;
        if (!root.querySelector('style[data-ryokan]')) {
            var style = document.createElement('style');
            style.setAttribute('data-ryokan', '');
            style.textContent = RULES;
            root.appendChild(style);
        }
        if (!host.__ryokanWatched) {
            host.__ryokanWatched = true;
            new MutationObserver(function () { dress(host); }).observe(root, { childList: true });
        }
    }

    function sweep() {
        Array.prototype.forEach.call(document.body.children, dress);
    }

    function start() {
        sweep();
        // The theme adds the dialog's element when it sets the search up.
        new MutationObserver(sweep).observe(document.body, { childList: true });
    }

    if (document.body) start();
    else document.addEventListener('DOMContentLoaded', start);
})();
