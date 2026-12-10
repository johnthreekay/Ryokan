use ammonia::Builder;
use std::collections::HashSet;

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// `url` for an `href`, or `""` when it isn't http(s) or magnet.
/// Release links come from indexers and feeds, and a `javascript:` (or
/// `data:`) link rendered into an `href` runs in Ryokan's origin when
/// clicked. Every release link is rendered by a template through this
/// (the Search page's later pages were once built in script, with a
/// copy of this rule there).
pub fn safe_href(url: &str) -> &str {
    let trimmed = url.trim();
    let lower = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("magnet:")
    {
        trimmed
    } else {
        ""
    }
}

pub fn sanitize_rich_description(raw: &str, treat_as_html: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let normalized = trimmed.replace("\r\n", "\n").replace('\r', "\n");
    let fragment = if treat_as_html {
        normalized
    } else {
        escape_html(&normalized).replace("\n", "<br>\n")
    };

    let tags: HashSet<&str> = [
        "br",
        "p",
        "b",
        "strong",
        "i",
        "em",
        "u",
        "ul",
        "ol",
        "li",
        "blockquote",
    ]
    .into_iter()
    .collect();

    collapse_breaks(&Builder::default().tags(tags).clean(&fragment).to_string())
}

/// `html` with every run of two or more `<br>` (nothing but whitespace
/// between them) cut to one blank line, and none left at either end.
/// AniList parts a synopsis from its source credit with four, which is
/// three empty lines on the series page, and a stylesheet cannot size a
/// `<br>`: Chromium ignores everything on one but `display: none`.
/// Takes the sanitizer's output, where a break is spelled `<br>` and
/// nothing else. The series page calls it again when it renders, for
/// descriptions cached before the sanitizer did.
pub fn collapse_breaks(html: &str) -> String {
    const BR: &str = "<br>";
    let mut out = String::with_capacity(html.len());
    let mut rest = html.trim();
    while let Some(at) = rest.find(BR) {
        let before = &rest[..at];
        let mut run = 0;
        let mut tail = &rest[at..];
        while let Some(after) = tail.trim_start().strip_prefix(BR) {
            run += 1;
            tail = after;
        }
        out.push_str(before);
        // A run at the very start or end of the text parts nothing.
        // One just inside a paragraph's tags does not count as either:
        // it stays, as one break or one blank line.
        let at_start = out.trim().is_empty();
        let at_end = tail.trim().is_empty();
        if !at_start && !at_end {
            out.push_str(if run >= 2 { "<br><br>" } else { BR });
        }
        rest = tail;
    }
    out.push_str(rest);
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_breaks_leaves_one_blank_line_between_paragraphs() {
        // AniList's shape: the synopsis, four breaks over two lines,
        // the source credit.
        assert_eq!(
            collapse_breaks("One.<br><br>\n<br><br>\n(Source: X)"),
            "One.<br><br>\n(Source: X)"
        );
        assert_eq!(collapse_breaks("One.<br> <br><br>Two."), "One.<br><br>Two.");
        // Two is already one blank line, and a single break is a line
        // break: both stay as they are.
        assert_eq!(collapse_breaks("One.<br><br>Two."), "One.<br><br>Two.");
        assert_eq!(
            collapse_breaks("One.<br>\nTwo.<br>\nThree."),
            "One.<br>\nTwo.<br>\nThree."
        );
        // Text between two breaks keeps them apart.
        assert_eq!(
            collapse_breaks("A<br><br>B<br><br><br>C"),
            "A<br><br>B<br><br>C"
        );
        // None at either end.
        assert_eq!(collapse_breaks("<br><br>One.<br><br>\n"), "One.");
        assert_eq!(collapse_breaks("  \n<br>One."), "One.");
        // Nothing to do.
        assert_eq!(collapse_breaks("One <i>two</i>."), "One <i>two</i>.");
        assert_eq!(collapse_breaks(""), "");
        assert_eq!(collapse_breaks("<br> <br>"), "");
    }

    #[test]
    fn sanitize_collapses_breaks_and_running_it_twice_changes_nothing() {
        let once = sanitize_rich_description("One.<br><br>\n<br><br>\n(Source: X)", true);
        assert_eq!(once, "One.<br><br>\n(Source: X)");
        assert_eq!(collapse_breaks(&once), once);
        // Plain text (Jikan, Kitsu): each newline becomes a break, and
        // an empty line between paragraphs is two of them.
        assert_eq!(
            sanitize_rich_description("One.\n\n\nTwo.", false),
            "One.<br><br>\nTwo."
        );
    }

    #[test]
    fn safe_href_keeps_web_and_magnet_links_only() {
        for ok in [
            "https://nyaa.si/view/1",
            "HTTP://indexer.local/download?id=1",
            "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd",
        ] {
            assert_eq!(safe_href(ok), ok);
        }
        assert_eq!(safe_href("  https://x.example/ "), "https://x.example/");
        for bad in [
            "javascript:alert(document.cookie)",
            "JavaScript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "//evil.example/x",
            "",
            "é",
        ] {
            assert_eq!(safe_href(bad), "", "{bad}");
        }
    }
}
