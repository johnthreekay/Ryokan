//! Layer 6: directory and file-structure analysis.
//!
//! Scans the series root for content only Blu-ray releases carry, for when
//! a file name is generic (`E01.mkv`) but the layout gives the source away.
//!
//! | Signal                                                  | Confidence |
//! |---------------------------------------------------------|------------|
//! | `BDMV/` dir, `.iso` file, or `Scans/` dir present       | 0.95       |
//! | NCOP / NCED creditless opening/ending file              | 0.90       |
//! | `Specials/`, `Extras/`, `Bonus/` subdirectory           | 0.80       |
//!
//! The disc-marker and creditless-file rules also look one folder down
//! (`Series/[Group] Series/BDMV/`, `Series/Vol 1/BDMV/`). The
//! `Specials/Extras/Bonus` rule is top-level only: it is weaker and too noisy
//! at depth.
//!
//! Evidence is folded into a verdict by [`crate::services::source::aggregate`].

use std::path::Path;

use crate::services::source::{Origin, Source, SourceEvidence, contains_word};

const ORIGIN: Origin = Origin::Dir;

/// A directory entry as seen by the Layer 6 scanner.
#[derive(Debug, Clone)]
pub struct DirItem {
    pub name: String,
    pub is_dir: bool,
    /// 0 for immediate children of the series root, 1 for grandchildren.
    pub depth: u8,
}

#[cfg(test)]
impl DirItem {
    pub fn file(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_dir: false,
            depth: 0,
        }
    }

    pub fn dir(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_dir: true,
            depth: 0,
        }
    }

    pub fn nested_file(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_dir: false,
            depth: 1,
        }
    }

    pub fn nested_dir(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_dir: true,
            depth: 1,
        }
    }
}

/// Walk `dir` and its immediate subdirectories and run the Layer 6 rules.
/// An unreadable directory yields no evidence.
pub fn classify_dir(dir: &Path) -> Vec<SourceEvidence> {
    let items = match read_dir_items(dir) {
        Ok(items) => items,
        Err(_) => return Vec::new(),
    };
    scan_entries(&items)
}

/// Entries read per subdirectory in the grandchild walk, to bound the cost
/// of huge folders.
const MAX_NESTED_ENTRIES: usize = 200;

/// Subdirectories never descended into: hidden and tool metadata folders,
/// and folders that fire their own rule at depth 0 (Scans, Specials, ...).
fn is_skipped_subdir(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "scans" | "specials" | "extras" | "bonus" | "@eadir" | "lost+found" | "__macosx"
    )
}

/// Read the children of `dir` (depth 0) and of each top-level subdirectory
/// (depth 1). Entries whose name isn't valid UTF-8 are dropped.
fn read_dir_items(dir: &Path) -> std::io::Result<Vec<DirItem>> {
    let mut out = Vec::new();
    let mut top_dirs = Vec::new();

    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            top_dirs.push((name.clone(), entry.path()));
        }
        out.push(DirItem {
            name,
            is_dir,
            depth: 0,
        });
    }

    // Second pass: one level into each top-level subdirectory. A child that
    // can't be read is skipped.
    for (parent_name, parent_path) in top_dirs {
        if is_skipped_subdir(&parent_name) {
            continue;
        }
        let Ok(nested) = std::fs::read_dir(&parent_path) else {
            continue;
        };
        for entry in nested.take(MAX_NESTED_ENTRIES) {
            let Ok(entry) = entry else { continue };
            let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            out.push(DirItem {
                name,
                is_dir,
                depth: 1,
            });
        }
    }

    Ok(out)
}

/// Pure rule evaluator over a flat listing. Rules fire independently and can
/// overlap; the aggregator de-duplicates by source. Strong rules (BDMV,
/// .iso, Scans, NCOP/NCED) accept any depth, the Specials/Extras/Bonus rule
/// only `depth == 0`.
pub fn scan_entries(items: &[DirItem]) -> Vec<SourceEvidence> {
    let mut out = Vec::new();

    // Rule: disc artifacts, BluRay 0.95, any depth.
    for item in items {
        if item.is_dir && eq_ci(&item.name, "BDMV") {
            out.push(SourceEvidence::new(
                Source::BluRay,
                0.95,
                ORIGIN,
                "BDMV/ directory",
            ));
            break;
        }
    }
    for item in items {
        if !item.is_dir && has_extension_ci(&item.name, "iso") {
            out.push(SourceEvidence::new(
                Source::BluRay,
                0.95,
                ORIGIN,
                ".iso file",
            ));
            break;
        }
    }
    for item in items {
        if item.is_dir && eq_ci(&item.name, "Scans") {
            out.push(SourceEvidence::new(
                Source::BluRay,
                0.95,
                ORIGIN,
                "Scans/ directory",
            ));
            break;
        }
    }

    // Rule: NCOP / NCED files (creditless OP/ED ship only on BD), BluRay
    // 0.90. `contains_word` keeps `NCOP01` a hit and `Syncopation` not.
    for item in items {
        if item.is_dir {
            continue;
        }
        if contains_word(&item.name, "NCOP") || contains_word(&item.name, "NCED") {
            out.push(SourceEvidence::new(
                Source::BluRay,
                0.90,
                ORIGIN,
                "NCOP / NCED creditless file",
            ));
            break;
        }
    }

    // Rule: Specials / Extras / Bonus subdirectory, BluRay 0.80. Weaker
    // because libraries sometimes have one for streaming content too, and
    // top-level only: inside a group's folder it may just be how the group
    // organized its web rips.
    for item in items {
        if !item.is_dir || item.depth != 0 {
            continue;
        }
        if eq_ci(&item.name, "Specials")
            || eq_ci(&item.name, "Extras")
            || eq_ci(&item.name, "Bonus")
        {
            out.push(SourceEvidence::new(
                Source::BluRay,
                0.80,
                ORIGIN,
                format!("{} subdirectory", item.name),
            ));
            break;
        }
    }

    out
}

/// Case-insensitive string equality without allocating.
fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Case-insensitive extension check: `"foo.ISO"` matches `"iso"`.
fn has_extension_ci(name: &str, ext: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case(ext))
        .unwrap_or(false)
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_dir_has_no_evidence() {
        assert!(scan_entries(&[]).is_empty());
    }

    #[test]
    fn plain_episode_files_have_no_evidence() {
        let items = vec![
            DirItem::file("Series - S01E01.mkv"),
            DirItem::file("Series - S01E02.mkv"),
            DirItem::file("tvshow.nfo"),
            DirItem::file("poster.jpg"),
        ];
        assert!(scan_entries(&items).is_empty());
    }

    #[test]
    fn bdmv_dir_fires_disc_rule() {
        let items = vec![DirItem::dir("BDMV")];
        let evs = scan_entries(&items);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].source, Source::BluRay);
        assert!((evs[0].confidence - 0.95).abs() < 1e-4);
    }

    #[test]
    fn bdmv_case_insensitive() {
        let items = vec![DirItem::dir("bdmv")];
        assert!(!scan_entries(&items).is_empty());
    }

    #[test]
    fn iso_file_fires_disc_rule() {
        let items = vec![DirItem::file("Series Vol 1.iso")];
        let evs = scan_entries(&items);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].source, Source::BluRay);
    }

    #[test]
    fn iso_extension_case_insensitive() {
        let items = vec![DirItem::file("disc.ISO")];
        assert!(!scan_entries(&items).is_empty());
    }

    #[test]
    fn scans_dir_fires_disc_rule() {
        let items = vec![DirItem::dir("Scans")];
        let evs = scan_entries(&items);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].source, Source::BluRay);
    }

    #[test]
    fn ncop_file_fires_creditless_rule() {
        let items = vec![DirItem::file("[Group] Series - NCOP01 [1080p].mkv")];
        let evs = scan_entries(&items);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].source, Source::BluRay);
        assert!((evs[0].confidence - 0.90).abs() < 1e-4);
    }

    #[test]
    fn nced_file_fires_creditless_rule() {
        let items = vec![DirItem::file("Series NCED1.mkv")];
        assert!(!scan_entries(&items).is_empty());
    }

    #[test]
    fn ncop_token_requires_boundary() {
        // "SYNCOPATION" contains "NCOP" as a substring but not as a token.
        let items = vec![DirItem::file("SyncopationVol01.mkv")];
        assert!(scan_entries(&items).is_empty());
    }

    #[test]
    fn specials_subdir_fires_specials_rule() {
        let items = vec![DirItem::dir("Specials")];
        let evs = scan_entries(&items);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].source, Source::BluRay);
        assert!((evs[0].confidence - 0.80).abs() < 1e-4);
    }

    #[test]
    fn extras_subdir_also_fires() {
        let items = vec![DirItem::dir("Extras")];
        assert!(!scan_entries(&items).is_empty());
    }

    #[test]
    fn bonus_subdir_also_fires() {
        let items = vec![DirItem::dir("Bonus")];
        assert!(!scan_entries(&items).is_empty());
    }

    #[test]
    fn rules_stack_when_multiple_signals_present() {
        // A full BD dump: all three rules fire.
        let items = vec![
            DirItem::file("Series - S01E01.mkv"),
            DirItem::file("Series - NCOP01.mkv"),
            DirItem::dir("Specials"),
            DirItem::dir("Scans"),
        ];
        let evs = scan_entries(&items);
        assert_eq!(evs.len(), 3);
        assert!(evs.iter().all(|e| e.source == Source::BluRay));
    }

    #[test]
    fn specials_as_filename_does_not_fire() {
        // The subdirectory rules match directories only.
        let items = vec![DirItem::file("Specials.mkv")];
        assert!(scan_entries(&items).is_empty());
    }

    #[test]
    fn bdmv_as_filename_does_not_fire() {
        let items = vec![DirItem::file("BDMV.bak")];
        assert!(scan_entries(&items).is_empty());
    }

    #[test]
    fn integration_classify_dir_reads_real_tempdir() {
        // A uniquely named temp subdirectory so parallel tests don't clash.
        let nonce = format!(
            "ryokan_source_dir_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        let root = std::env::temp_dir().join(nonce);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(root.join("BDMV")).unwrap();
        std::fs::File::create(root.join("Series - S01E01.mkv")).unwrap();
        let evs = classify_dir(&root);
        assert!(evs.iter().any(|e| e.detail.contains("BDMV")));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_bdmv_fires_disc_rule() {
        // `Series Name/[Group] Series Name (BD 1080p)/BDMV/`: the disc
        // markers sit one level below the series root.
        let items = vec![
            DirItem::dir("[Group] Series Name (BD 1080p)"),
            DirItem::nested_dir("BDMV"),
            DirItem::nested_dir("CERTIFICATE"),
        ];
        let evs = scan_entries(&items);
        assert!(
            evs.iter()
                .any(|e| e.source == Source::BluRay && e.detail.contains("BDMV"))
        );
    }

    #[test]
    fn nested_iso_fires_disc_rule() {
        // `Series/Vol 1/disc.iso` layout.
        let items = vec![DirItem::dir("Vol 1"), DirItem::nested_file("disc.iso")];
        let evs = scan_entries(&items);
        assert!(
            evs.iter()
                .any(|e| e.source == Source::BluRay && e.detail.contains("iso"))
        );
    }

    #[test]
    fn nested_ncop_fires_creditless_rule() {
        let items = vec![
            DirItem::dir("[Group] Series Name (BD 1080p)"),
            DirItem::nested_file("Series - NCOP01.mkv"),
            DirItem::nested_file("Series - S01E01.mkv"),
        ];
        let evs = scan_entries(&items);
        assert!(evs.iter().any(|e| e.detail.contains("NCOP")));
    }

    #[test]
    fn nested_specials_dir_does_not_fire_top_level_rule() {
        // `Series/[Group]/Specials/` is too deep for the Specials rule.
        let items = vec![
            DirItem::dir("[Group] Series Name"),
            DirItem::nested_dir("Specials"),
        ];
        assert!(scan_entries(&items).is_empty());
    }

    #[test]
    fn top_level_specials_still_fires() {
        // A top-level Specials directory still fires.
        let items = vec![
            DirItem::file("Series - S01E01.mkv"),
            DirItem::dir("Specials"),
        ];
        let evs = scan_entries(&items);
        assert!(evs.iter().any(|e| e.detail.contains("Specials")));
    }

    #[test]
    fn integration_nested_bdmv_walked() {
        // The walker surfaces a BDMV dir one level inside a group folder.
        let nonce = format!(
            "ryokan_source_dir_nested_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        let root = std::env::temp_dir().join(nonce);
        let group_dir = root.join("[Group] Series Name (BD 1080p)");
        std::fs::create_dir_all(group_dir.join("BDMV")).unwrap();
        std::fs::File::create(group_dir.join("Series - S01E01.mkv")).unwrap();
        let evs = classify_dir(&root);
        assert!(evs.iter().any(|e| e.detail.contains("BDMV")));
        std::fs::remove_dir_all(&root).ok();
    }
}
