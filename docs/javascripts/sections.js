// Sections, grouped as the app groups them.
//
// Markdown gives a page as one flat run of headings, paragraphs and
// lists, and a long page of it reads as one block. The app puts what
// belongs together on a card with its title at the top (the Settings
// pages are nothing else). This does the same for a page here: each
// third-level heading, with everything up to the next heading of its
// level or above, is wrapped in a card the stylesheet draws
// (`.doc-card` in ryokan.css). Second-level headings are left where
// they are; the stylesheet rules them off from each other.
//
// Without this script a page is the flat run it always was, ruled off
// at each second-level heading, so nothing depends on it.
(function () {
    'use strict';

    var article = document.querySelector('article.md-content__inner');
    if (!article) return;

    // What ends a card: a heading above its own, a rule across the page,
    // or something the theme itself put on the page (a class of the
    // theme's, other than the wrapper it gives a table).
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

    // The quick start keeps each variant of a step in a block of its own
    // (`data-when`), with headings of its own inside. A block that went
    // onto a card with the heading above it is already grouped.
    var variants = article.querySelectorAll(':scope > div[data-when]');
    group(article);
    Array.prototype.forEach.call(variants, function (block) {
        if (!block.closest('.doc-card')) group(block);
    });
})();
