//! Redirect audit: under body-wide hx-boost a bare `Redirect::to` gets
//! nested-rendered into the source page, so every handler redirect goes
//! through `handlers::responses::htmx_aware_redirect` (or its
//! `*_from_req` variant for middleware). Exceptions, one per entry in
//! `EXPECTED_REDIRECTS`:
//!
//! - the helper itself, `src/handlers/responses.rs`;
//! - `auth/mod.rs`'s `login_page`, `setup_page` and `setup_submit`:
//!   unauthenticated pages with no boost active;
//! - redirects inside an `if !is_htmx` arm, where the HTMX branch
//!   already answers differently.
//!
//! Test code inside `#[cfg(test)]` modules is not counted.

use std::path::PathBuf;

/// Count of `Redirect::to` and `Redirect::permanent` call sites per file
/// in `src/`. A new redirect fails the count: use `htmx_aware_redirect`,
/// or add it here with a one-line reason it's exempt.
const EXPECTED_REDIRECTS: &[(&str, usize)] = &[
    // The helper itself: its non-HTMX branch.
    ("src/handlers/responses.rs", 1),
    // `login_page`, `setup_page`, `setup_submit` (success and lost race):
    // unauthenticated pages, never reached via boost.
    ("src/handlers/auth/mod.rs", 4),
    // `needs_review_page`: 308 for the moved /library/review URL, non-HTMX arm.
    ("src/handlers/library/pages/mod.rs", 1),
    // Blocklist row removal, `!is_htmx` arm.
    ("src/handlers/downloads.rs", 1),
    // CF deletes, `!is_htmx` arms.
    ("src/handlers/settings/custom_formats.rs", 2),
    // Download client save, delete, set-default and delete error, `!is_htmx` arms.
    ("src/handlers/settings/download_clients.rs", 4),
    // Indexers, `!is_htmx` arms.
    ("src/handlers/settings/indexers.rs", 3),
    // Group delete, `!is_htmx` arms.
    ("src/handlers/settings/mod.rs", 3),
];

#[test]
fn no_unaudited_redirect_callsites() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = manifest_dir.join("src");
    let mut total_per_file: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();

    walk(&src, &mut total_per_file);

    let expected: std::collections::BTreeMap<String, usize> = EXPECTED_REDIRECTS
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();

    let mut diffs: Vec<String> = Vec::new();
    for (path, count) in &total_per_file {
        match expected.get(path) {
            Some(expected_count) if expected_count == count => {}
            Some(expected_count) => {
                diffs.push(format!(
                    "{path}: expected {expected_count} Redirect::to/permanent callsite(s), got {count}"
                ));
            }
            None => {
                diffs.push(format!(
                    "{path}: NEW file with {count} Redirect::to/permanent callsite(s) — \
                     either migrate to htmx_aware_redirect or add an exception entry to \
                     tests/htmx_redirect_audit.rs::EXPECTED_REDIRECTS with a one-line comment"
                ));
            }
        }
    }
    for path in expected.keys() {
        if !total_per_file.contains_key(path) {
            diffs.push(format!(
                "{path}: file no longer present (or all redirects removed); drop the entry from \
                 tests/htmx_redirect_audit.rs::EXPECTED_REDIRECTS"
            ));
        }
    }

    assert!(
        diffs.is_empty(),
        "Phase C redirect audit failed — {} change(s):\n  {}\n\nBackground: \
         the hx-boost rollout plan's Phase C requires every Redirect::to in \
         handlers/ to either go through htmx_aware_redirect (boost-safe) or be \
         in the documented exceptions list.",
        diffs.len(),
        diffs.join("\n  ")
    );
}

/// `base.html`'s htmx-config sets `prefix` to empty, which turns off the
/// `data-hx-` spelling. An attribute written that way would be silently
/// ignored, so none may appear.
#[test]
fn no_data_prefixed_htmx_attributes() {
    fn scan(dir: &std::path::Path, needle: &str, hits: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan(&path, needle, hits);
                continue;
            }
            // Markup and script only: the notes beside them may name it.
            if !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("html" | "js")
            ) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                for (n, line) in text.lines().enumerate() {
                    if line.contains(needle) {
                        hits.push(format!("{}:{}", path.display(), n + 1));
                    }
                }
            }
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let needle = "data-hx-";
    let mut hits = Vec::new();
    for dir in ["templates", "static/js"] {
        let dir = root.join(dir);
        assert!(dir.is_dir(), "{} is missing", dir.display());
        scan(&dir, needle, &mut hits);
    }
    assert!(
        hits.is_empty(),
        "htmx's `{needle}` attribute spelling is off (base.html's htmx-config `prefix`); \
         write these as hx-*:\n  {}",
        hits.join("\n  ")
    );
}

/// Counts redirect call sites per `.rs` file under `dir`, test modules
/// excluded.
fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeMap<String, usize>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        let count = count_redirects_excluding_test_modules(&contents);
        if count == 0 {
            continue;
        }
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let rel = path
            .strip_prefix(&manifest_dir)
            .ok()
            .map(|p| p.display().to_string().replace('\\', "/"))
            .unwrap_or_else(|| path.display().to_string());
        out.insert(rel, count);
    }
}

/// Counts `Redirect::to` / `Redirect::permanent` outside `#[cfg(test)]`
/// blocks (found by brace depth) and outside line comments.
fn count_redirects_excluding_test_modules(contents: &str) -> usize {
    let mut count = 0usize;
    let bytes = contents.as_bytes();

    // Byte ranges from each `#[cfg(test)]` to the close of the block it
    // opens.
    let mut test_ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(rest) = contents.get(i..).and_then(|s| s.find("#[cfg(test)]")) {
            let attr_start = i + rest;
            if let Some(brace_offset) = contents[attr_start..].find('{') {
                let body_start = attr_start + brace_offset + 1;
                let mut d = 1i32;
                let mut j = body_start;
                while j < bytes.len() && d > 0 {
                    match bytes[j] {
                        b'{' => d += 1,
                        b'}' => d -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                test_ranges.push((attr_start, j));
                i = j;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    // Only whole-line comments (`//`, `///`, `//!`) are skipped: a trailing
    // comment that names `Redirect::to` on a code line still counts.
    let line_starts_with_comment = |abs: usize| -> bool {
        let mut start = abs;
        while start > 0 && bytes[start - 1] != b'\n' {
            start -= 1;
        }
        let line_prefix = &contents[start..abs.min(contents.len())];
        let trimmed = line_prefix.trim_start();
        trimmed.starts_with("//")
    };

    for needle in &["Redirect::to", "Redirect::permanent"] {
        let mut search_start = 0;
        while let Some(rel) = contents[search_start..].find(needle) {
            let abs = search_start + rel;
            let inside_test = test_ranges.iter().any(|(s, e)| abs >= *s && abs < *e);
            if !inside_test && !line_starts_with_comment(abs) {
                count += 1;
            }
            search_start = abs + needle.len();
        }
    }

    count
}

#[cfg(test)]
mod self_tests {
    use super::*;

    #[test]
    fn ignores_redirects_in_cfg_test_modules() {
        let src = r#"
            use axum::response::Redirect;
            pub fn prod() -> Redirect { Redirect::to("/prod") }

            #[cfg(test)]
            mod tests {
                use super::*;
                #[test]
                fn t() {
                    let r = Redirect::to("/test1");
                    let r2 = Redirect::permanent("/test2");
                    let _ = (r, r2);
                }
            }
        "#;
        assert_eq!(count_redirects_excluding_test_modules(src), 1);
    }

    #[test]
    fn returns_zero_for_clean_file() {
        let src = r#"
            pub fn nothing_here() -> i32 { 42 }
        "#;
        assert_eq!(count_redirects_excluding_test_modules(src), 0);
    }
}
