//! Layer 3: release group identity lookup in
//! [`crate::models::group_source_map`].
//!
//! Classifies groups whose file names carry no source token (SubsPlease,
//! VCB-Studio). An unknown group contributes nothing rather than a guess.

use sqlx::SqlitePool;

use crate::models::group_source_map;
use crate::services::source::{Origin, SourceEvidence, WebKind};

const ORIGIN: Origin = Origin::Group;

/// Group-table evidence plus a Web sub-tier hint, used when the file name
/// doesn't say WEB-DL or WEBRip. `web_kind` is `Unknown` for most groups.
#[derive(Debug, Clone)]
pub struct GroupClassification {
    pub evidence: SourceEvidence,
    pub web_kind: WebKind,
}

/// Look up a release group. `None` for an empty name, an unknown group, or
/// a failed lookup (logged).
pub async fn classify_group(db: &SqlitePool, group_name: &str) -> Option<GroupClassification> {
    let trimmed = group_name.trim();
    if trimmed.is_empty() {
        return None;
    }

    match group_source_map::get(db, trimmed).await {
        Ok(Some(entry)) => Some(GroupClassification {
            evidence: SourceEvidence::new(
                entry.source,
                entry.confidence,
                ORIGIN,
                format!("group table: {}", entry.group_name),
            ),
            web_kind: entry.web_kind,
        }),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(
                target: "ryokan::classify",
                error = %err,
                group = %trimmed,
                "group_source_map lookup failed"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::source::Source;

    /// An in-memory pool with the group table migrated and seeded.
    async fn test_pool() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        group_source_map::migrate(&db)
            .await
            .expect("migrate group_source_map");
        db
    }

    #[tokio::test]
    async fn known_seeded_group_emits_evidence() {
        let db = test_pool().await;
        let cls = classify_group(&db, "VCB-Studio")
            .await
            .expect("VCB-Studio should be seeded");
        assert_eq!(cls.evidence.source, Source::BluRay);
        assert!((cls.evidence.confidence - 0.95).abs() < f32::EPSILON);
        assert_eq!(cls.evidence.origin, Origin::Group);
        assert!(cls.evidence.detail.contains("VCB-Studio"));
        assert_eq!(cls.web_kind, WebKind::Unknown);
    }

    #[tokio::test]
    async fn subsplease_has_no_web_kind_hint() {
        // Web, but no WebDl hint: a group hint made some of one group's
        // releases "WEBDL" and others plain "WEB".
        let db = test_pool().await;
        let cls = classify_group(&db, "SubsPlease")
            .await
            .expect("SubsPlease should be seeded as Source::Web");
        assert_eq!(cls.evidence.source, Source::Web);
        assert_eq!(cls.web_kind, WebKind::Unknown);
    }

    #[tokio::test]
    async fn unknown_group_returns_none() {
        let db = test_pool().await;
        assert!(
            classify_group(&db, "definitely-not-a-real-group-12345")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn empty_group_name_returns_none() {
        let db = test_pool().await;
        assert!(classify_group(&db, "").await.is_none());
    }

    #[tokio::test]
    async fn whitespace_only_group_name_returns_none() {
        let db = test_pool().await;
        assert!(classify_group(&db, "   ").await.is_none());
        assert!(classify_group(&db, "\t\n").await.is_none());
    }

    #[tokio::test]
    async fn group_name_is_trimmed_before_lookup() {
        let db = test_pool().await;
        let cls = classify_group(&db, "  VCB-Studio  ")
            .await
            .expect("trimmed lookup should hit");
        assert_eq!(cls.evidence.source, Source::BluRay);
    }

    #[tokio::test]
    async fn lookup_is_case_insensitive() {
        let db = test_pool().await;
        for variant in ["vcb-studio", "VCB-STUDIO", "Vcb-Studio"] {
            let cls = classify_group(&db, variant)
                .await
                .unwrap_or_else(|| panic!("case-insensitive lookup failed for {variant}"));
            assert_eq!(cls.evidence.source, Source::BluRay);
        }
    }

    #[tokio::test]
    async fn user_edit_overrides_seeded_value() {
        let db = test_pool().await;
        // The lookup reads the table, not the seed constants.
        group_source_map::upsert_user_edit(
            &db,
            "VCB-Studio",
            Source::Web,
            0.80,
            "unit test override",
        )
        .await
        .expect("upsert user edit");

        let cls = classify_group(&db, "VCB-Studio")
            .await
            .expect("user edit should be visible");
        assert_eq!(cls.evidence.source, Source::Web);
        assert!((cls.evidence.confidence - 0.80).abs() < f32::EPSILON);
    }
}
