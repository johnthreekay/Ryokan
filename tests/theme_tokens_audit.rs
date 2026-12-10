//! A color is named in one place: a theme.
//!
//! The stylesheets draw everything in the tokens of the theme block at
//! the top of `static/css/base.css`, and a theme is a file that gives
//! those tokens other values (`services::theme`, `docs/themes.md`).
//! That only holds while no rule anywhere else writes a color of its
//! own: one literal `#fff` in a page file is a white patch in every
//! dark theme and nobody's fault in particular. This test reads the
//! stylesheets, the templates and the scripts and fails on:
//!
//! - a color written out anywhere but the theme block and the theme
//!   files (a hex, an `rgb()` / `hsl()` / `oklch()` and friends, or the
//!   words `white` and `black` as a value);
//! - the old pair convention (`--accent-rgb`, `rgba(var(--x-rgb), a)`),
//!   which is gone: a tint is `color-mix(in srgb, var(--x) 12%,
//!   transparent)`, mixed from the color's one value;
//! - a shipped theme that sets a name the theme block does not have (a
//!   typo sets nothing and says nothing), or that holds anything but
//!   its one `:root` rule.
//!
//! What a theme has to set, and that each one reads, is checked beside
//! the code that loads them (`services::theme::tests`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex_lite::Regex;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn files_under(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, ext, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    out.sort();
}

/// `text` with every `/* ... */` blanked, line breaks kept, so a line
/// number found afterwards is the file's.
fn without_css_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find("*/")
            .map_or(rest.len(), |e| start + e + 2);
        out.extend(
            rest[start..end]
                .chars()
                .map(|c| if c == '\n' { '\n' } else { ' ' }),
        );
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// `text` with the inside of every `url(...)` blanked: an icon's data
/// address has its own `stroke='black'` and `%23` colors, which are a
/// mask's ink and a picture's, not the page's.
fn without_urls(text: &str) -> String {
    let url = Regex::new(r#"url\((?:"[^"]*"|'[^']*'|[^)]*)\)"#).unwrap();
    url.replace_all(text, |m: &regex_lite::Captures| " ".repeat(m[0].len()))
        .into_owned()
}

/// The colors written out in `css`, as `line: text`.
fn literals(css: &str) -> Vec<String> {
    let hex = Regex::new(r"#(?:[0-9a-fA-F]{8}|[0-9a-fA-F]{6}|[0-9a-fA-F]{3,4})\b").unwrap();
    let func = Regex::new(r"\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color)\(").unwrap();
    let word = Regex::new(r"[:\s,(](?:white|black)\s*[;,)!}]").unwrap();
    let mut found = Vec::new();
    for (i, line) in css.lines().enumerate() {
        // A selector can hold a `#id`; a declaration's value cannot.
        let value = match line.split_once(':') {
            Some((_, value)) if !line.trim_end().ends_with('{') => value,
            _ => continue,
        };
        let padded = format!(":{value}");
        if hex.is_match(value) || func.is_match(value) || word.is_match(&padded) {
            found.push(format!("{}: {}", i + 1, line.trim()));
        }
    }
    found
}

/// base.css with its theme block blanked: the one place in it that
/// writes colors, between the two headings that bound it.
fn base_without_theme_block(css: &str) -> String {
    let start = css
        .find("The theme ──")
        .expect("base.css has its theme block");
    let end = css[start..]
        .find("Derived ──")
        .map(|e| start + e)
        .expect("the theme block ends where the derived tokens begin");
    let mut out = String::with_capacity(css.len());
    out.push_str(&css[..start]);
    out.extend(
        css[start..end]
            .chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' }),
    );
    out.push_str(&css[end..]);
    out
}

/// The custom properties a stylesheet declares.
fn declared_names(css: &str) -> BTreeSet<String> {
    let decl = Regex::new(r"(?m)^\s*(--[a-z0-9-]+)\s*:").unwrap();
    decl.captures_iter(&without_css_comments(css))
        .map(|c| c[1].to_string())
        .collect()
}

#[test]
fn no_stylesheet_writes_a_color_of_its_own() {
    let css_dir = repo().join("static/css");
    let mut sheets = Vec::new();
    files_under(&css_dir, "css", &mut sheets);
    assert!(sheets.len() > 10, "the stylesheets were found");
    let mut problems = Vec::new();
    for path in sheets {
        let rel = path.strip_prefix(repo()).unwrap().display().to_string();
        if rel.starts_with("static/css/themes/") {
            continue;
        }
        let mut css = std::fs::read_to_string(&path).unwrap();
        if rel == "static/css/base.css" {
            css = base_without_theme_block(&css);
        }
        let css = without_urls(&without_css_comments(&css));
        for hit in literals(&css) {
            problems.push(format!("{rel}:{hit}"));
        }
        for (i, line) in css.lines().enumerate() {
            if line.contains("-rgb)") || line.contains("-rgb:") {
                problems.push(format!(
                    "{rel}:{}: {} (the old channel triples)",
                    i + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "a color is written outside the theme; use a token, or `color-mix(in srgb, var(--x) N%, transparent)` for a tint:\n{}",
        problems.join("\n")
    );
}

#[test]
fn no_template_or_script_writes_a_color() {
    let hex = Regex::new(r"#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{3})\b").unwrap();
    let func = Regex::new(r"\b(?:rgba?|hsla?)\(").unwrap();
    let style = Regex::new(r#"style="([^"]*)""#).unwrap();
    let mut problems = Vec::new();

    // A template: an inline `style=` or a `<style>` block with a color.
    let mut templates = Vec::new();
    files_under(&repo().join("templates"), "html", &mut templates);
    for path in templates {
        let rel = path.strip_prefix(repo()).unwrap().display().to_string();
        let text = std::fs::read_to_string(&path).unwrap();
        for (i, line) in text.lines().enumerate() {
            for cap in style.captures_iter(line) {
                if hex.is_match(&cap[1]) || func.is_match(&cap[1]) {
                    problems.push(format!("{rel}:{}: {}", i + 1, line.trim()));
                }
            }
        }
    }

    // A script: a color in a string it writes into a style.
    let assigned = Regex::new(
        r#"(?:style\.[a-zA-Z]+\s*=|setProperty\(|cssText\s*=|(?:color|background|border[a-zA-Z-]*)\s*:)\s*[^;\n]*?(?:#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{3})\b|\brgba?\()"#,
    )
    .unwrap();
    let mut scripts = Vec::new();
    files_under(&repo().join("static/js"), "js", &mut scripts);
    for path in scripts {
        let rel = path.strip_prefix(repo()).unwrap().display().to_string();
        let text = std::fs::read_to_string(&path).unwrap();
        for (i, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if assigned.is_match(code) {
                problems.push(format!("{rel}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "a color is written outside the stylesheets' theme; name a token instead:\n{}",
        problems.join("\n")
    );
}

#[test]
fn a_shipped_theme_is_one_rule_of_names_the_theme_block_has() {
    let base = std::fs::read_to_string(repo().join("static/css/base.css")).unwrap();
    let start = base.find("The theme ──").unwrap();
    let end = start + base[start..].find("Derived ──").unwrap();
    let theme_block = declared_names(&base[start..end]);
    assert!(theme_block.contains("--bg") && theme_block.contains("--signal-ink"));
    // Shape and type are a theme's to set too.
    let also: BTreeSet<&str> = [
        "--font-body",
        "--font-display",
        "--font-mono",
        "--radius-sm",
        "--radius",
        "--radius-lg",
    ]
    .into_iter()
    .collect();

    let mut themes = Vec::new();
    files_under(&repo().join("static/css/themes"), "css", &mut themes);
    assert_eq!(themes.len(), 3, "light, kuroblack and kokuyo");
    for path in themes {
        let rel = path.strip_prefix(repo()).unwrap().display().to_string();
        let css = without_css_comments(&std::fs::read_to_string(&path).unwrap());
        // One rule, on the root, and nothing after it.
        let rule = css.trim();
        assert!(rule.starts_with(":root {"), "{rel} opens with its one rule");
        assert_eq!(rule.matches('{').count(), 1, "{rel} holds one rule");
        assert!(rule.ends_with('}'), "{rel} ends with that rule");
        for name in declared_names(&css) {
            assert!(
                theme_block.contains(&name) || also.contains(name.as_str()),
                "{rel} sets {name}, which base.css's theme block does not have"
            );
        }
    }
}
