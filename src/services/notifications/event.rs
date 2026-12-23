//! `NotificationEvent`: the closed set of things that fire outbound
//! notifications. The webhook provider serializes it verbatim, so its
//! shape is a wire contract.
//!
//! `#[serde(tag = "kind", content = "data")]` produces
//! `{"kind": "Grabbed", "data": {...}}`, and `ToSchema` puts the shape in
//! the OpenAPI spec for people writing webhook receivers.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What a media player needs to find the changed series in a library of
/// its own. Not part of any receiver's contract, so never serialized.
#[derive(Debug, Clone, Default)]
pub struct LibraryChange {
    /// `series.anilist_id`: a MyAnimeList-only series' is `-mal_id`.
    pub anilist_id: i64,
    /// Every title the series has. The one in its `tvshow.nfo` is among
    /// them.
    pub titles: Vec<String>,
    /// A file left the library: deleted, or replaced by an upgrade.
    pub file_gone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", content = "data")]
pub enum NotificationEvent {
    /// A grab was recorded. `indexer` is None for Nyaa; `score` is None
    /// for RSS and autobrr (no scoring pass runs there) and inherited from
    /// the parent grab for sibling-series rows.
    Grabbed {
        series_id: i64,
        series_title: String,
        episode_number: i32,
        release_title: String,
        indexer: Option<String>,
        score: Option<i32>,
        client_kind: Option<String>,
    },
    /// Per imported file. `quality_tag` is read from
    /// `episode_quality_tags` for the resolved episode.
    ///
    /// `special` is an OVA or special filed in the Specials folder.
    /// `episode_number` is then the special's own (`S00E01` is 1) and says
    /// nothing about the series' episode of that number, and `quality_tag`
    /// is empty, since none is recorded.
    Imported {
        series_id: i64,
        series_title: String,
        episode_number: i32,
        special: bool,
        source_path: String,
        dest_path: String,
        quality_tag: String,
        #[serde(skip)]
        change: LibraryChange,
    },
    /// Per file that failed to import or was skipped by a precondition
    /// check. `episode_number` is None when the file name didn't parse,
    /// and for a special, whose number is not an episode's.
    ImportFailed {
        series_id: i64,
        series_title: String,
        episode_number: Option<i32>,
        source_path: String,
        reason: String,
    },
    /// Misgrab guardrails: the files inside a grab named a different
    /// series. `action` is what the sweep did: `removed`,
    /// `removed_no_delete` (blocklisted, but still in the client), or
    /// `flagged` (auto-remove is off).
    Misgrabbed {
        series_id: i64,
        series_title: String,
        release_title: String,
        hash: String,
        files: Vec<String>,
        action: String,
    },
    /// Files were deleted from the library: one episode's, or a whole
    /// series'. `episode_number` is the first episode the file held, and
    /// None for a series. `path` is the file, or the series folder.
    /// Not raised for the file an upgrade replaces (that is `Imported`).
    Deleted {
        series_id: i64,
        series_title: String,
        episode_number: Option<i32>,
        path: String,
        #[serde(skip)]
        change: LibraryChange,
    },
    /// A classification was written with `needs_review = true`.
    /// `confidence` is a percent.
    ClassifierNeedsReview {
        series_id: i64,
        series_title: String,
        episode_number: i32,
        confidence: i32,
        verdict_summary: String,
    },
    /// An indexer search failed. Deduplicated per indexer for an hour
    /// (`emit_indexer_down`); rate-limit cooldown errors are suppressed.
    IndexerDown {
        indexer_name: String,
        reason: String,
    },
    /// A download client's status probe failed. Deduplicated per client
    /// for an hour (`emit_download_client_unreachable`).
    DownloadClientUnreachable { client_kind: String, reason: String },
    /// Watch-list sync lost its authorization (with the sticky
    /// `last_sync_auth_failed` flag). `provider` is `"anilist"` or `"mal"`.
    ExternalSyncReLinkRequired { provider: String },
    /// System, Health lists a new problem. `check` names the check that
    /// found it, `level` is `warning` or `error`. A problem with an event
    /// of its own (`IndexerDown`, `DownloadClientUnreachable`,
    /// `ExternalSyncReLinkRequired`) is not sent as this one too.
    HealthIssue {
        check: String,
        level: String,
        message: String,
    },
    /// The problem is gone, one with an event of its own included.
    /// `message` is what the problem said.
    HealthRestored { check: String, message: String },
    /// Used by Send test. Not fired by any production path.
    Health { kind: String, message: String },
}

impl NotificationEvent {
    /// The `notification_settings.event_kind` string. Stored as text, so
    /// renaming a variant must not change it, or every existing matrix
    /// row silently becomes "no opinion".
    pub fn kind(&self) -> &'static str {
        match self {
            NotificationEvent::Grabbed { .. } => "Grabbed",
            NotificationEvent::Imported { .. } => "Imported",
            NotificationEvent::ImportFailed { .. } => "ImportFailed",
            NotificationEvent::Misgrabbed { .. } => "Misgrabbed",
            NotificationEvent::Deleted { .. } => "Deleted",
            NotificationEvent::ClassifierNeedsReview { .. } => "ClassifierNeedsReview",
            NotificationEvent::IndexerDown { .. } => "IndexerDown",
            NotificationEvent::DownloadClientUnreachable { .. } => "DownloadClientUnreachable",
            NotificationEvent::ExternalSyncReLinkRequired { .. } => "ExternalSyncReLinkRequired",
            NotificationEvent::HealthIssue { .. } => "HealthIssue",
            NotificationEvent::HealthRestored { .. } => "HealthRestored",
            NotificationEvent::Health { .. } => "Health",
        }
    }

    /// What it changed in the library's files, if it did.
    pub fn library_change(&self) -> Option<&LibraryChange> {
        match self {
            NotificationEvent::Imported { change, .. }
            | NotificationEvent::Deleted { change, .. } => Some(change),
            _ => None,
        }
    }
}

/// Every `event_kind` string the dispatcher recognizes, in the order the
/// settings table lists them (most interesting first).
pub const ALL_EVENT_KINDS: &[&str] = &[
    "Grabbed",
    "Imported",
    "ImportFailed",
    "Misgrabbed",
    "Deleted",
    "ClassifierNeedsReview",
    "IndexerDown",
    "DownloadClientUnreachable",
    "ExternalSyncReLinkRequired",
    "HealthIssue",
    "HealthRestored",
    "Health",
];

/// Default-on event kinds for a new provider. Conservative, so a new
/// provider isn't flooded with `ClassifierNeedsReview` during a first
/// reclassify pass. Anything else is off.
pub const DEFAULT_ON_EVENT_KINDS: &[&str] = &[
    "Grabbed",
    "Imported",
    "ImportFailed",
    "Misgrabbed",
    "ExternalSyncReLinkRequired",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant's `kind()` must be in `ALL_EVENT_KINDS`, or its matrix
    /// row silently becomes "no opinion".
    #[test]
    fn event_kind_strings_match_all_event_kinds_set() {
        let kinds = [
            NotificationEvent::Grabbed {
                series_id: 0,
                series_title: String::new(),
                episode_number: 0,
                release_title: String::new(),
                indexer: None,
                score: None,
                client_kind: None,
            }
            .kind(),
            NotificationEvent::Imported {
                series_id: 0,
                series_title: String::new(),
                episode_number: 0,
                special: false,
                source_path: String::new(),
                dest_path: String::new(),
                quality_tag: String::new(),
                change: Default::default(),
            }
            .kind(),
            NotificationEvent::Misgrabbed {
                series_id: 1,
                series_title: "s".into(),
                release_title: "r".into(),
                hash: "h".into(),
                files: vec![],
                action: "removed".into(),
            }
            .kind(),
            NotificationEvent::Deleted {
                series_id: 0,
                series_title: String::new(),
                episode_number: None,
                path: String::new(),
                change: Default::default(),
            }
            .kind(),
            NotificationEvent::ImportFailed {
                series_id: 0,
                series_title: String::new(),
                episode_number: None,
                source_path: String::new(),
                reason: String::new(),
            }
            .kind(),
            NotificationEvent::ClassifierNeedsReview {
                series_id: 0,
                series_title: String::new(),
                episode_number: 0,
                confidence: 0,
                verdict_summary: String::new(),
            }
            .kind(),
            NotificationEvent::IndexerDown {
                indexer_name: String::new(),
                reason: String::new(),
            }
            .kind(),
            NotificationEvent::DownloadClientUnreachable {
                client_kind: String::new(),
                reason: String::new(),
            }
            .kind(),
            NotificationEvent::ExternalSyncReLinkRequired {
                provider: String::new(),
            }
            .kind(),
            NotificationEvent::HealthIssue {
                check: String::new(),
                level: String::new(),
                message: String::new(),
            }
            .kind(),
            NotificationEvent::HealthRestored {
                check: String::new(),
                message: String::new(),
            }
            .kind(),
            NotificationEvent::Health {
                kind: String::new(),
                message: String::new(),
            }
            .kind(),
        ];
        for k in kinds {
            assert!(
                ALL_EVENT_KINDS.contains(&k),
                "{k:?} missing from ALL_EVENT_KINDS"
            );
        }
        assert_eq!(
            kinds.len(),
            ALL_EVENT_KINDS.len(),
            "ALL_EVENT_KINDS has stale entries"
        );
    }

    #[test]
    fn default_on_event_kinds_is_a_subset_of_all_event_kinds() {
        for k in DEFAULT_ON_EVENT_KINDS {
            assert!(
                ALL_EVENT_KINDS.contains(k),
                "{k:?} default-on but not in ALL_EVENT_KINDS"
            );
        }
    }

    /// The players' part stays out of the JSON a webhook posts.
    #[test]
    fn a_library_change_is_not_serialized() {
        let fields = |event: NotificationEvent| {
            let json = serde_json::to_value(&event).unwrap();
            let data = json["data"].as_object().unwrap();
            data.keys().cloned().collect::<Vec<_>>().join(" ")
        };
        let change = LibraryChange {
            anilist_id: 1,
            titles: vec!["Kanon".into()],
            file_gone: true,
        };
        let imported = NotificationEvent::Imported {
            series_id: 1,
            series_title: "Kanon".into(),
            episode_number: 1,
            special: false,
            source_path: String::new(),
            dest_path: String::new(),
            quality_tag: String::new(),
            change: change.clone(),
        };
        assert_eq!(
            fields(imported),
            "series_id series_title episode_number special source_path dest_path quality_tag"
        );
        let deleted = NotificationEvent::Deleted {
            series_id: 1,
            series_title: "Kanon".into(),
            episode_number: None,
            path: String::new(),
            change,
        };
        assert_eq!(
            fields(deleted),
            "series_id series_title episode_number path"
        );
    }

    #[test]
    fn serialization_uses_externally_tagged_shape() {
        // Receivers depend on the {"kind": "...", "data": {...}} envelope.
        let ev = NotificationEvent::Health {
            kind: "test".into(),
            message: "hello".into(),
        };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["kind"], "Health");
        assert_eq!(json["data"]["kind"], "test");
        assert_eq!(json["data"]["message"], "hello");
    }
}
