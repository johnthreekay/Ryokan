//! One usenet post of a release, and which offers a failed grab keeps out.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::NOT_FETCHED;
use crate::services::download_client::is_usenet_job_id;
use crate::services::post_processing::IMPORT_STALLED_REASON;
use crate::services::redownload::CLIENT_ERROR_REASON;

/// Two listings of one post: Sonarr's `SameNzb` allowances.
const SAME_POST_SECS: u64 = 2 * 60;
const SAME_POST_BYTES: u64 = 2 * 1024 * 1024;

/// A release is on usenet more than once under one title: a post that was
/// taken down or is incomplete is answered by a repost. This is what tells
/// the posts apart, as the indexer lists them. It goes with a result to
/// the page and back, and onto the row of its grab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct UsenetPost {
    pub indexer_id: Option<i64>,
    /// The indexer's `<guid>`. Not the download link: Prowlarr's differs
    /// in every answer.
    pub guid: String,
    /// When it was posted (unix), 0 when unknown.
    pub posted_at: i64,
    /// 0 when unknown.
    pub size_bytes: i64,
}

impl UsenetPost {
    /// Whether the two are listings of one post. `true` when that cannot
    /// be told: a post that failed must not be sent again and again.
    fn is_same_post(&self, other: &Self) -> bool {
        let one_indexer = self.indexer_id.is_some() && self.indexer_id == other.indexer_id;
        let guids_known = !self.guid.is_empty() && !other.guid.is_empty();
        if one_indexer && guids_known && self.guid == other.guid {
            return true;
        }
        if self.posted_at > 0 && other.posted_at > 0 {
            let near = |a: i64, b: i64, by: u64| a.abs_diff(b) <= by;
            let size_unknown = self.size_bytes <= 0 || other.size_bytes <= 0;
            return near(self.posted_at, other.posted_at, SAME_POST_SECS)
                && (size_unknown || near(self.size_bytes, other.size_bytes, SAME_POST_BYTES));
        }
        !(one_indexer && guids_known)
    }

    fn may_share_indexer(&self, other: &Self) -> bool {
        self.indexer_id.is_none()
            || other.indexer_id.is_none()
            || self.indexer_id == other.indexer_id
    }
}

/// A failed grab of a title, and what it says about another download
/// offered under that title.
#[derive(Debug, Clone)]
pub(super) struct FailedGrab {
    usenet: bool,
    reason: String,
    post: Option<UsenetPost>,
}

impl FailedGrab {
    /// From a `failed` row's `hash`, `failure_reason` and `usenet_post`.
    pub(super) fn new(hash: &str, reason: String, post: &str) -> Self {
        Self {
            usenet: is_usenet_job_id(hash),
            reason,
            post: serde_json::from_str(post).ok(),
        }
    }

    /// Whether it keeps out a download of the same title. `offered` is the
    /// usenet post, `None` for a torrent.
    ///
    /// A download that broke says nothing about the release: the torrent
    /// of a taken-down post is a different download in a different client.
    /// Every other reason is about the release (its files are another
    /// show's, or no upgrade, or a person refused it) and holds for each
    /// download of it.
    pub(super) fn keeps_out(&self, offered: Option<&UsenetPost>) -> bool {
        let the_download = [CLIENT_ERROR_REASON, IMPORT_STALLED_REASON, NOT_FETCHED];
        if !the_download.contains(&self.reason.as_str()) {
            return true;
        }
        let (true, Some(offered)) = (self.usenet, offered) else {
            return self.usenet == offered.is_some();
        };
        let Some(post) = &self.post else {
            return true;
        };
        match self.reason.as_str() {
            CLIENT_ERROR_REASON => post.is_same_post(offered),
            // That indexer would not hand it over. Another one may.
            NOT_FETCHED => post.may_share_indexer(offered),
            // It downloaded in full and could not be imported. A repost
            // holds the same files.
            _ => true,
        }
    }
}

pub(super) async fn set(db: &SqlitePool, id: i64, post: &UsenetPost) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET usenet_post = ? WHERE id = ?")
        .bind(serde_json::to_string(post).unwrap_or_default())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The post a usenet grab took. `None` for a torrent, and for a grab
/// nothing was recorded of.
pub async fn usenet_post_of(db: &SqlitePool, id: i64) -> Option<UsenetPost> {
    let stored: String =
        sqlx::query_scalar("SELECT usenet_post FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()?;
    serde_json::from_str(&stored).ok()
}
