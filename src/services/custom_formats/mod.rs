//! Sonarr-v4-compatible Custom Formats: a bundle of specifications that
//! either matches a release (adding the format's score) or doesn't.
//! Sonarr's JSON shape and match semantics, plus one Ryokan-only spec
//! (`Ryokan.SeaDexBestSpecification`), namespaced so it can be told
//! apart on export.
//!
//! The match rule is not "all specs true": specs are grouped by type,
//! with a required-spec rule. See [`evaluate`].

// Some parsed fields are kept only so the data round-trips like Sonarr's.
#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::Arc;

use sqlx::SqlitePool;
use tokio::sync::RwLock;

use super::nyaa::SearchResult;
use super::source::{ClassificationResult, Resolution, Source, WebKind};

mod evaluator;
mod parser;

pub use evaluator::{evaluate, total_cf_score_for_release, total_cf_score_with_breakdown};
pub use parser::compile_from_json;

#[derive(Debug, Clone)]
pub struct CompiledCustomFormat {
    pub id: i64,
    pub name: String,
    pub score: i32,
    pub specs: Vec<CompiledSpec>,
}

/// `required` is read by [`evaluate`]'s group rule, not the per-spec
/// kernel.
#[derive(Debug, Clone)]
pub struct CompiledSpec {
    pub kind: SpecKind,
    pub negate: bool,
    pub required: bool,
}

#[derive(Debug, Clone)]
pub enum SpecKind {
    ReleaseTitle {
        regex: fancy_regex::Regex,
    },
    ReleaseGroup {
        regex: fancy_regex::Regex,
    },
    Size {
        min_bytes: i64,
        max_bytes: i64,
    },
    Resolution {
        value: Resolution,
    },
    /// Sonarr's raw `QualitySource` integer. `2` (TelevisionRaw) is
    /// refused at parse time.
    Source {
        sonarr_value: u8,
    },
    /// Ryokan-only: the candidate's info hash is a SeaDex "best" pick.
    SeaDexBest,
}

impl SpecKind {
    /// [`evaluate`]'s group key, Sonarr's `.GroupBy(t => t.GetType())`.
    pub fn type_tag(&self) -> u8 {
        match self {
            SpecKind::ReleaseTitle { .. } => 1,
            SpecKind::ReleaseGroup { .. } => 2,
            SpecKind::Size { .. } => 3,
            SpecKind::Resolution { .. } => 4,
            SpecKind::Source { .. } => 5,
            SpecKind::SeaDexBest => 6,
        }
    }
}

pub struct EvalContext<'a> {
    pub result: &'a SearchResult,
    pub classification: &'a ClassificationResult,
    /// Lowercased SeaDex "best" hashes for the series. Empty when SeaDex
    /// is off or has no entry.
    pub seadex_hashes: &'a HashSet<String>,
}

/// Readers clone the inner `Arc` and release the lock before scoring.
pub type CompiledCfCache = Arc<RwLock<Arc<Vec<CompiledCustomFormat>>>>;

/// Load and compile every Custom Format with its profile-1 score. One
/// that fails to parse is logged and skipped.
pub async fn load_compiled_cfs(db: &SqlitePool) -> Vec<CompiledCustomFormat> {
    let rows: Vec<(i64, String, String, i64)> = sqlx::query_as(
        r#"
        SELECT cf.id, cf.name, cf.json, COALESCE(cfs.score, 0) AS score
        FROM custom_formats cf
        LEFT JOIN custom_format_scores cfs
               ON cfs.custom_format_id = cf.id
              AND cfs.profile_id = 1
        ORDER BY cf.id
        "#,
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();

    rows.into_iter()
        .filter_map(|(id, name, raw_json, score)| {
            match compile_from_json(&raw_json, score as i32, id) {
                Ok(cf) => Some(cf),
                Err(e) => {
                    tracing::warn!("custom_formats: skipping {name} (id={id}): {e}");
                    None
                }
            }
        })
        .collect()
}

/// Reload and swap the compiled set into the cache. The write lock is
/// held only for the swap.
pub async fn rebuild_cf_cache(cache: &CompiledCfCache, db: &SqlitePool) {
    // One rebuild at a time, from the table read to the swap, so the
    // rebuild of an earlier save never swaps in after a later one's
    // (`download_client::rebuild_clients_cache` has the reason).
    static REBUILD_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _in_order = REBUILD_ORDER.lock().await;
    let fresh = Arc::new(load_compiled_cfs(db).await);
    *cache.write().await = fresh;
}

/// Whether any Custom Format has a `SeaDexBest` spec. One suppresses the
/// fixed `SEADEX_SCORE_BOOST`, so a pick is never counted twice.
pub fn has_seadex_cf(cfs: &[CompiledCustomFormat]) -> bool {
    cfs.iter().any(|cf| {
        cf.specs
            .iter()
            .any(|s| matches!(s.kind, SpecKind::SeaDexBest))
    })
}

// Fixtures shared by the parser and evaluator tests.

#[cfg(test)]
pub(super) mod test_helpers {
    use super::*;
    use crate::services::source::DecisionRule;

    pub fn candidate(title: &str, group: &str, size_bytes: i64, info_hash: &str) -> SearchResult {
        SearchResult {
            usenet: None,
            match_provenance: None,
            title: title.to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes,
            seeders: 0,
            leechers: 0,
            downloads: 0,
            group: group.to_string(),
            resolution: String::new(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: false,
            score: 0,
            info_hash: info_hash.to_string(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    pub fn classification(source: Source, resolution: Resolution) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution,
            is_remux: false,
            web_kind: WebKind::Unknown,
            is_bdmv: false,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        }
    }

    pub fn ctx<'a>(
        result: &'a SearchResult,
        classification: &'a ClassificationResult,
        seadex: &'a HashSet<String>,
    ) -> EvalContext<'a> {
        EvalContext {
            result,
            classification,
            seadex_hashes: seadex,
        }
    }

    pub fn compile(raw: &str) -> CompiledCustomFormat {
        compile_from_json(raw, 100, 1).expect("fixture CF should compile")
    }
}
