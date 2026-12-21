// Sections, grouped onto cards as the app groups a page.
//
// Each third-level heading, with everything up to the next heading of its
// level or above, is wrapped in a `.doc-card` (drawn by ryokan.css).
// Second-level headings stay put; the stylesheet rules them off. Without
// this script the page is still sectioned, so nothing depends on it.
(function () {
    'use strict';

    var article = document.querySelector('article.md-content__inner');
    if (!article) return;

    // A card ends at a heading above H3, an <hr>, or an element the theme
    // added (an `md-` class other than the table wrapper `md-typeset__`).
    function ends(el) {
        var tag = el.tagName;
        if (tag === 'H1' || tag === 'H2' || tag === 'HR') return true;
        return typeof el.className === 'string' && /(^|\s)md-(?!typeset__)/.test(el.className);
    }

    function group(container) {
        var card = null;
        Array.prototype.slice.call(container.children).forEach(function (el) {
            if (ends(el)) { card = null; return; }
            if (el.tagName === 'H3') {
                card = document.createElement('section');
                card.className = 'doc-card';
                container.insertBefore(card, el);
            }
            if (card) card.appendChild(el);
        });
    }

    // The quick start keeps each variant of a step in a `data-when` block
    // with its own headings. A block that landed on a card is already
    // grouped.
    var variants = article.querySelectorAll(':scope > div[data-when]');
    group(article);
    Array.prototype.forEach.call(variants, function (block) {
        if (!block.closest('.doc-card')) group(block);
    });
})();
