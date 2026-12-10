//! Links that name one setting: `/settings?tab=<section>#<id>`.
//!
//! A page can point at a single setting and not only at its section:
//! the fragment is the id of the setting's control, and `base.js`
//! ("Jump to what a link names") scrolls that setting's row into view
//! and tints it on arrival. So a hint says "Set the media root path" as
//! a link, and does not spell out the way there.
//!
//! Nothing checks such a link when it is written: a renamed field or a
//! setting moved to another section leaves it pointing at an id that is
//! no longer on that page, and the link then opens the section's top
//! with no word that anything is wrong. This test reads every link of
//! that shape in the templates and the scripts and fails when its
//! section does not exist or holds no element with that id.

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn files_under(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files_under(&path, extension, out);
        } else if path.extension().is_some_and(|e| e == extension) {
            out.push(path);
        }
    }
}

/// The templates that make up each Settings section: the partial named
/// for it, and whatever sits in the folder of the same name.
fn section_templates(tab: &str) -> Option<&'static [&'static str]> {
    Some(match tab {
        "general" => &["general.html", "general_form.html"],
        "integrations" => &[
            "integrations.html",
            "integrations_form.html",
            // The "Sync exclusions" field, a partial of its own that
            // "Allow again" answers with.
            "sync_exclusions.html",
        ],
        "quality" => &["quality.html", "quality_form.html"],
        "downloads" => &["download_clients.html", "download_clients/"],
        "indexers" => &["indexers.html", "indexers/"],
        "custom_formats" => &["custom_formats.html"],
        "groups" => &["groups.html"],
        "api_keys" => &["api_keys.html", "api_keys_cards.html"],
        _ => return None,
    })
}

/// Every `(tab, id)` named by a `/settings?tab=<tab>#<id>` in the text.
fn setting_links(text: &str) -> Vec<(String, String)> {
    const HEAD: &str = "/settings?tab=";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(HEAD) {
        rest = &rest[at + HEAD.len()..];
        let tab: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '_')
            .collect();
        let after = &rest[tab.len()..];
        if let Some(fragment) = after.strip_prefix('#') {
            let id: String = fragment
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !id.is_empty() {
                out.push((tab, id));
            }
        }
    }
    out
}

fn section_has_id(tab: &str, id: &str) -> Result<bool, String> {
    let names = section_templates(tab).ok_or_else(|| format!("no Settings section `{tab}`"))?;
    let dir = repo().join("templates/partials/settings");
    let needle = format!("id=\"{id}\"");
    for name in names {
        let path = dir.join(name);
        let mut files = Vec::new();
        if path.is_dir() {
            files_under(&path, "html", &mut files);
        } else {
            files.push(path);
        }
        for file in files {
            let text = std::fs::read_to_string(&file)
                .map_err(|e| format!("read {}: {e}", file.display()))?;
            if text.contains(&needle) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[test]
fn every_link_to_one_setting_names_an_id_its_section_has() {
    let mut files = Vec::new();
    files_under(&repo().join("templates"), "html", &mut files);
    files_under(&repo().join("static/js"), "js", &mut files);

    let mut seen = 0;
    let mut broken = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read file");
        for (tab, id) in setting_links(&text) {
            seen += 1;
            let shown = file
                .strip_prefix(repo())
                .unwrap_or(file)
                .display()
                .to_string();
            match section_has_id(&tab, &id) {
                Ok(true) => {}
                Ok(false) => broken.push(format!(
                    "{shown}: /settings?tab={tab}#{id}: no id=\"{id}\" in that section's templates"
                )),
                Err(why) => broken.push(format!("{shown}: /settings?tab={tab}#{id}: {why}")),
            }
        }
    }

    assert!(
        broken.is_empty(),
        "links to a setting that is not where they say:\n  {}",
        broken.join("\n  ")
    );
    // The check is worth nothing if the scan stops finding the links.
    assert!(
        seen >= 5,
        "found only {seen} links of the shape /settings?tab=<section>#<id>; has the shape changed?"
    );
}

#[test]
fn the_scan_reads_the_link_shape() {
    let text = r##"<a href="/settings?tab=general#media_root">x</a> <a href="/settings?tab=indexers">y</a>
        '<a href=\"/settings?tab=integrations#sync-exclusions\">z</a>'"##;
    assert_eq!(
        setting_links(text),
        vec![
            ("general".to_string(), "media_root".to_string()),
            ("integrations".to_string(), "sync-exclusions".to_string()),
        ]
    );
    assert_eq!(section_has_id("general", "media_root"), Ok(true));
    assert_eq!(section_has_id("general", "no_such_setting"), Ok(false));
    assert!(section_has_id("nowhere", "media_root").is_err());
}
