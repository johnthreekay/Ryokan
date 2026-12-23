//! Every grab path ends on `download_client::stamp_seed_rules`: once a
//! client has taken a release and its `grabbed_torrents` row is written,
//! the source indexer's seed rules go to the client and the row is
//! stamped with the indexer and the "client stops this one itself" flag.
//! A path that skips it ignores a private tracker's ratio.
//!
//! This reads the source and fails on:
//!
//! - a file that writes a grab's row (`AheadGrab::write`, or
//!   `grabbed_torrents::record_grab`) and never calls `stamp_seed_rules`;
//! - the two steps called on their own anywhere but where the one
//!   function is defined.
//!
//! Test code is left out: a file is read up to its first test module.

use std::path::{Path, PathBuf};

/// Files that write a grab's row and rightly do not stamp it, with why.
const NO_INDEXER: &[(&str, &str)] = &[(
    "src/handlers/search.rs",
    "the Search page lists Nyaa only, which is not an indexer row",
)];

/// Where the two steps may be written out: the function that joins
/// them, and the model function it calls.
const THE_STEP_ITSELF: &[&str] = &[
    "src/services/download_client/mod.rs",
    "src/models/grabbed_torrents/mod.rs",
];

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Each production source file up to its first test module, as
/// (repo-relative path, text).
fn production_sources() -> Vec<(String, String)> {
    let mut files = Vec::new();
    rust_files(&repo().join("src"), &mut files);
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(repo())
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let is_test_file = rel.contains("/tests/")
                || rel.contains("/wiremock_tests/")
                || rel.ends_with("/tests.rs")
                || rel.ends_with("test_support.rs");
            if is_test_file {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            // Not at any `pub(crate) mod`: a test helper can sit above
            // production code.
            let end = ["#[cfg(test)]\nmod ", "#[cfg(test)]\npub(crate) mod tests {"]
                .iter()
                .filter_map(|start| text.find(start))
                .min()
                .unwrap_or(text.len());
            Some((rel, text[..end].to_string()))
        })
        .collect()
}

/// How many grabs `text` writes a row for before it sends them.
fn rows_written_ahead(text: &str) -> usize {
    ["AheadGrab::write(", "AheadGrab::write_chosen_under("]
        .iter()
        .map(|call| text.matches(call).count())
        .sum()
}

#[test]
fn every_grab_path_stamps_seed_rules() {
    let sources = production_sources();
    assert!(sources.len() > 100, "the source tree was not found");

    let writers: Vec<&str> = sources
        .iter()
        .filter(|(_, text)| {
            rows_written_ahead(text) > 0 || text.contains("grabbed_torrents::record_grab(")
        })
        .map(|(rel, _)| rel.as_str())
        .collect();
    // Known writers must still be found, so a rename of either function
    // can't turn the check into a pass.
    for known in [
        "src/services/rss/mod.rs",
        "src/services/upgrade.rs",
        "src/services/grab_commit.rs",
        "src/handlers/webhook/autobrr.rs",
        "src/handlers/library/search/auto_search.rs",
        "src/handlers/library/search/interactive.rs",
        "src/handlers/library/search/grab.rs",
        "src/handlers/library/misgrabs.rs",
    ] {
        assert!(
            writers.contains(&known),
            "{known} no longer writes a grab's row?"
        );
    }

    let mut missing = Vec::new();
    for (rel, text) in &sources {
        if !writers.contains(&rel.as_str()) || NO_INDEXER.iter().any(|(path, _)| path == rel) {
            continue;
        }
        if !text.contains("stamp_seed_rules(") {
            missing.push(rel.as_str());
        }
    }
    assert!(
        missing.is_empty(),
        "these write a grab's row and never call `download_client::stamp_seed_rules`, so a \
         release grabbed there gets none of its indexer's seed rules: {missing:?}\n\
         (a path with no indexer to speak of goes in NO_INDEXER with the reason)"
    );

    // An exemption that no longer writes a row is a stale one.
    for (path, why) in NO_INDEXER {
        assert!(
            writers.contains(path),
            "{path} is exempt ({why}) but no longer writes a grab's row"
        );
    }
}

/// Every `AheadGrab::write` site asks `series_gone()` before it sends: a
/// search can outlive its series' removal, and a release sent then sits
/// in the client with no row and no series.
#[test]
fn every_grab_written_ahead_asks_whether_its_series_is_gone() {
    let mut missing = Vec::new();
    let mut sites = 0;
    for (rel, text) in production_sources() {
        if rel == "src/models/grabbed_torrents/mod.rs" {
            continue;
        }
        let writes = rows_written_ahead(&text);
        sites += writes;
        if text.matches(".series_gone()").count() < writes {
            missing.push(rel);
        }
    }
    assert!(sites >= 8, "the grab paths were not found");
    assert!(
        missing.is_empty(),
        "these write a grab's row ahead and send without asking `series_gone()`: {missing:?}"
    );
}

#[test]
fn the_two_steps_are_not_written_out_on_their_own() {
    let mut loose = Vec::new();
    for (rel, text) in production_sources() {
        if THE_STEP_ITSELF.contains(&rel.as_str()) {
            continue;
        }
        for call in ["apply_indexer_seed_rules(", "set_indexer_attribution("] {
            if text.contains(call) {
                loose.push(format!("{rel}: {call}"));
            }
        }
    }
    assert!(
        loose.is_empty(),
        "call `download_client::stamp_seed_rules`, which does both: {loose:?}"
    );
}
