// The search dialog in the app's look.
//
// The dialog is a component of the docs theme's that keeps its styles
// to itself (a shadow root), so the site's stylesheet cannot reach it:
// from outside it takes only its four colors (ryokan.css sets them).
// Its shape is given here, by adding a few rules inside it: the one
// corner every rectangle in the app has, and a solid panel like the
// app's dialogs in place of the see-through, blurred one. The rules
// name no class of the component's, which are regenerated with each
// release of the theme, only its structure; if that changes they stop
// matching and the dialog falls back to the theme's own shape.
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

    // The component fills its root in when the search is first opened
    // and may draw it again, so the rules are put back whenever they
    // are found missing.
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
