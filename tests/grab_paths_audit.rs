//! Every grab goes through `services::grab_send` and ends through
//! `services::grab_end`.
//!
//! The first writes its row before the client is asked, asks whether the
//! series is still there, and hands over the source indexer's seed rules. A
//! path of its own forgets one of them: a tracker's ratio is ignored, or a
//! download has no row. The second ends the grab's episode rows with it.
//!
//! This reads the source and fails where one of the steps is called from
//! anywhere else. Test code is left out: a file is read up to its first test
//! module.

use std::path::{Path, PathBuf};

/// The steps, and the only files that may call each, with why.
const STEPS: &[(&str, &[(&str, &str)])] = &[
    ("AheadGrab::write(", &[]),
    (
        "AheadGrab::write_chosen_under(",
        &[("src/services/grab_send.rs", "the one way")],
    ),
    (
        "grabbed_torrents::record_grab(",
        &[
            (
                "src/services/grab_commit.rs",
                "the picker: the torrent is in the client before anything is grabbed",
            ),
            (
                "src/handlers/search.rs",
                "the Search page: its series is only known once the client has the release",
            ),
        ],
    ),
    (
        "stamp_seed_rules(",
        &[
            ("src/services/download_client/mod.rs", "where it is defined"),
            ("src/services/grab_send.rs", "the one way"),
            ("src/services/grab_commit.rs", "the picker"),
        ],
    ),
    (
        "apply_indexer_seed_rules(",
        &[(
            "src/services/download_client/mod.rs",
            "`stamp_seed_rules` joins the two steps",
        )],
    ),
    (
        "set_indexer_attribution(",
        &[
            (
                "src/services/download_client/mod.rs",
                "`stamp_seed_rules` joins the two steps",
            ),
            ("src/models/grabbed_torrents/mod.rs", "where it is defined"),
        ],
    ),
    // Ended without its episode rows, a grab leaves them reading as
    // downloading for good.
    (
        "end_pending(",
        &[
            ("src/services/grab_end.rs", "the one way"),
            ("src/models/grabbed_torrents/mod.rs", "where it is defined"),
        ],
    ),
    (
        "end_rows_of_grab(",
        &[
            ("src/services/grab_end.rs", "the one way"),
            ("src/models/episode_tags.rs", "where it is defined"),
        ],
    ),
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

#[test]
fn every_grab_is_sent_and_ended_in_one_place() {
    let sources = production_sources();
    assert!(sources.len() > 100, "the source tree was not found");
    let calls = |step: &str| -> Vec<&str> {
        sources
            .iter()
            .filter(|(_, text)| text.contains(step))
            .map(|(rel, _)| rel.as_str())
            .collect()
    };
    let mut wrong = Vec::new();
    for (step, allowed) in STEPS {
        let callers = calls(step);
        for caller in &callers {
            if !allowed.iter().any(|(path, _)| path == caller) {
                wrong.push(format!(
                    "{caller} calls {step}: use `services::grab_send` or `services::grab_end`"
                ));
            }
        }
        // A step that was renamed, or a path that is gone, would leave this
        // with nothing to check.
        for (path, why) in *allowed {
            if !callers.contains(path) {
                wrong.push(format!("{path} ({why}) no longer calls {step}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
