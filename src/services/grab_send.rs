//! One release on its way to a download client: the steps every grab path
//! shares, in the one order that loses nothing.
//!
//! 1. [`Grab::begin`] writes the grab's row, or says why the release can't
//!    be sent.
//! 2. [`Begun::send`] gives it to the client, narrowed to the series' own
//!    files where that is asked for.
//! 3. [`Sent::record`] finishes the row.
//! 4. [`Recorded::finish`] does what follows from a recorded grab: the
//!    indexer's seed rules, the notification, the episodes' tag rows, and a
//!    pack's files for the other series they belong to.
//!
//! What a path searches, takes, logs and answers stays with the path. Two
//! grabs don't come through here: the Search page's, whose series is only
//! known once the client has the release (`handlers::search`), and the
//! picker's, whose torrent is in the client before anything is grabbed
//! (`grab_commit`).

use std::sync::Arc;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::episode_tags;
use crate::models::grabbed_torrents::{self, AheadGrab, ChosenBy, GrabAhead, UsenetPost};
use crate::models::indexers;
use crate::models::log::LogCategory;
use crate::services::anilist::AnimeDetail;
use crate::services::auto_expand::{self, AutoExpandGrabContext};
use crate::services::auto_search::MatchProvenance;
use crate::services::download_client::{self, DownloadClient};
use crate::services::grab_narrowing::{self, Added, NarrowTo};
use crate::services::source::ClassificationResult;
use crate::services::{grab_end, logger, notifications};

/// A release chosen for a series, and the client it goes to.
#[derive(Clone)]
pub struct Grab<'a> {
    pub client: &'a Arc<dyn DownloadClient>,
    pub client_id: i64,
    /// `None` for a series outside the library: the release is downloaded
    /// and nothing is recorded.
    pub series_id: Option<i64>,
    pub title: &'a str,
    /// Empty for usenet, whose id is the client's to give.
    pub info_hash: &'a str,
    pub url: &'a str,
    pub is_batch: bool,
    /// `None` for Nyaa and a direct feed.
    pub indexer_id: Option<i64>,
    pub usenet_post: Option<&'a UsenetPost>,
    pub chosen_by: ChosenBy,
    /// The upgrade settings an automatic grab was chosen under
    /// ([`AheadGrab::write_chosen_under`]). `None` is those in force.
    pub chosen_under: Option<String>,
}

/// Why a release can't be sent. The client was asked for nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotBegun {
    /// The series left the library since the release was chosen: nothing
    /// could record the grab.
    SeriesGone,
    /// It is another series' download. A narrowed add would skip the files
    /// that series wants.
    AnotherSeriesDownload,
}

impl<'a> Grab<'a> {
    pub async fn begin(self, db: &SqlitePool) -> Result<Begun<'a>, NotBegun> {
        // Before the row: joined to a grab whose torrent is gone, the
        // release would be added plainly and all of a pack downloaded.
        grab_end::end_own_if_lost(
            db,
            &**self.client,
            self.client_id,
            self.series_id,
            self.info_hash,
        )
        .await;
        let ahead = match self.series_id {
            Some(series_id) => {
                AheadGrab::write_chosen_under(
                    db,
                    GrabAhead {
                        hash: self.info_hash,
                        torrent_name: self.title,
                        series_id,
                        is_batch: self.is_batch,
                        download_client_id: Some(self.client_id),
                        source_url: self.url,
                        chosen_by: self.chosen_by,
                        indexer_id: self.indexer_id,
                        usenet_post: self.usenet_post,
                    },
                    self.chosen_under.clone(),
                )
                .await
            }
            None => AheadGrab::none(db),
        };
        if ahead.series_gone() {
            return Err(NotBegun::SeriesGone);
        }
        // A row written ahead is this grab's own: no other holds the release.
        let holder = if ahead.id().is_none() {
            grabbed_torrents::pending_series_for_hash(db, self.info_hash).await
        } else {
            None
        };
        if holder.is_some() && holder != self.series_id {
            return Err(NotBegun::AnotherSeriesDownload);
        }
        Ok(Begun {
            grab: self,
            ahead,
            joins_own: holder.is_some(),
        })
    }
}

/// A grab whose row is written and whose client has not been asked.
#[must_use = "the row stays until the release is sent"]
pub struct Begun<'a> {
    grab: Grab<'a>,
    ahead: AheadGrab,
    /// The release is the series' own download already.
    joins_own: bool,
}

impl<'a> Begun<'a> {
    /// Whether the grab has its row by now, so that others find it. Not for
    /// usenet, nor for a release that is grabbed already.
    pub fn has_row(&self) -> bool {
        self.ahead.id().is_some()
    }

    /// `narrow_to`: the series whose files alone are downloaded. Never of
    /// the series' own download under way, where what the first grab chose
    /// stays wanted. `Err` is the client's refusal, and leaves no row.
    pub async fn send(
        self,
        db: &SqlitePool,
        narrow_to: Option<&'a AnimeDetail>,
    ) -> Result<Sent<'a>, String> {
        let takes_all = narrow_to.is_none();
        let narrow_to = match narrow_to.filter(|_| !self.joins_own) {
            Some(detail) => Some(NarrowTo {
                detail,
                comes_whole: indexers::sends_whole_torrents(db, self.grab.indexer_id).await,
            }),
            None => None,
        };
        // Whose files the import reads is on the grab's row.
        let narrow_to = narrow_to.filter(|to| !to.comes_whole || self.grab.series_id.is_some());
        let added = grab_narrowing::add(
            db,
            &**self.grab.client,
            &self.ahead,
            self.grab.url,
            self.grab.info_hash,
            self.grab.title,
            narrow_to,
        )
        .await;
        match added {
            Ok(added) => Ok(Sent {
                grab: self.grab,
                ahead: self.ahead,
                added,
                narrow_to,
                takes_all,
            }),
            Err(e) => {
                self.ahead.refused().await;
                Err(e)
            }
        }
    }
}

/// A release its client has taken.
#[must_use = "a download nobody recorded is never imported"]
pub struct Sent<'a> {
    grab: Grab<'a>,
    ahead: AheadGrab,
    pub added: Added,
    narrow_to: Option<NarrowTo<'a>>,
    /// The grab is for every file of the release, whatever a running grab of
    /// it chose.
    takes_all: bool,
}

impl<'a> Sent<'a> {
    /// `episodes`: what the grab is for, in the series' own numbering.
    pub async fn record(self, db: &SqlitePool, episodes: &[i32]) -> Recorded<'a> {
        let Self {
            grab,
            ahead,
            added,
            narrow_to,
            takes_all,
        } = self;
        let mut widened = None;
        let outcome = match grab.series_id {
            Some(series_id) => {
                let recorded = ahead
                    .sent(&added.hash, grab.title, series_id, episodes, grab.is_batch)
                    .await;
                match recorded {
                    Ok(Some(id)) => Outcome::Grabbed(id),
                    not_new => {
                        let (outcome, running) = join_running(
                            db,
                            &grab,
                            series_id,
                            &added.hash,
                            episodes,
                            not_new.err(),
                        )
                        .await;
                        // A person picked the pack Ryokan is taking a part of.
                        if let Some(id) = running
                            && takes_all
                            && grab.is_batch
                            && grab.chosen_by == ChosenBy::Person
                            && grabbed_torrents::own_files(db, id).await.is_some()
                            && grabbed_torrents::take_whole_pack(db, id).await.is_ok()
                        {
                            widened = Some(id);
                        }
                        outcome
                    }
                }
            }
            None => Outcome::NoSeries,
        };
        if let Outcome::NotSaved(e) = &outcome {
            logger::error(
                db,
                LogCategory::Grab,
                &format!(
                    "'{}' is downloading, but its grab was not saved",
                    grab.title
                ),
                &e.to_string(),
            )
            .await;
        }
        let grab_id = outcome.grab_id();
        added
            .recorded(db, grab.client, grab_id, grab.title, narrow_to)
            .await;
        if let Some(id) = grab_id {
            // A row not written ahead has neither. Restore needs the URL,
            // and the import and a delete go to the client that took it.
            let _ = grabbed_torrents::set_source_url(db, id, grab.url).await;
            let _ = grabbed_torrents::set_download_client(db, id, Some(grab.client_id)).await;
            let _ = grabbed_torrents::set_indexer(db, id, grab.indexer_id).await;
        }
        // Not for a pack narrowed now or later: the other series' files are
        // skipped, and would leave library rows with nothing to come.
        let to_split = widened.or(grab_id.filter(|_| {
            grab.is_batch
                && added.is_whole()
                && !added.hash.is_empty()
                && grab.client.protocol() == "torrent"
        }));
        if let Some(id) = to_split {
            let _ = grabbed_torrents::owe_split(db, id).await;
        }
        Recorded {
            grab,
            to_split,
            added,
            episodes: episodes.to_vec(),
            outcome,
        }
    }
}

/// The release got no row of its own: the series' running grab of it, whose
/// id this gives, takes the episodes on.
async fn join_running(
    db: &SqlitePool,
    grab: &Grab<'_>,
    series_id: i64,
    hash: &str,
    episodes: &[i32],
    not_saved: Option<sqlx::Error>,
) -> (Outcome, Option<i64>) {
    let joined =
        grabbed_torrents::join_pending_grab(db, hash, series_id, episodes, grab.chosen_by).await;
    match (joined, not_saved) {
        (Ok(Some(id)), _) => (Outcome::Joined, Some(id)),
        (Ok(None), None) => (Outcome::AnotherSeriesDownload, None),
        (Err(e), _) | (Ok(None), Some(e)) => (Outcome::NotSaved(e), None),
    }
}

/// What stands behind a release its client has taken.
#[derive(Debug)]
pub enum Outcome {
    /// A grab of its own, by its row's id.
    Grabbed(i64),
    /// The series' running grab of the release, which took the episodes on.
    Joined,
    /// Nothing: the series is not in the library.
    NoSeries,
    /// Nothing: the release is downloading for another series.
    AnotherSeriesDownload,
    /// Nothing: the database refused the grab.
    NotSaved(sqlx::Error),
}

impl Outcome {
    pub fn grab_id(&self) -> Option<i64> {
        match self {
            Self::Grabbed(id) => Some(*id),
            _ => None,
        }
    }

    /// Whether a grab of the series stands behind the release. Without one
    /// its episodes must not read as downloading: nothing would ever end
    /// that.
    pub fn stands(&self) -> bool {
        matches!(self, Self::Grabbed(_) | Self::Joined)
    }
}

/// What a path knows of the release beyond how to send it.
pub struct About<'a> {
    pub classification: &'a ClassificationResult,
    pub group: &'a str,
    pub size_bytes: i64,
    /// For the notification, where a search scored it.
    pub score: Option<i32>,
    pub match_provenance: Option<&'a MatchProvenance>,
    /// The source's name for the notification, when it is no indexer of
    /// Ryokan's. `None` looks the grab's indexer up.
    pub source_name: Option<String>,
    /// The series' metadata, `None` for the cached copy.
    pub detail: Option<&'a AnimeDetail>,
}

/// A grab after its row was written, or was not.
pub struct Recorded<'a> {
    grab: Grab<'a>,
    /// The grab whose pack is still to be split among its series.
    to_split: Option<i64>,
    pub added: Added,
    episodes: Vec<i32>,
    pub outcome: Outcome,
}

impl Recorded<'_> {
    pub async fn finish(&self, state: &AppState, about: About<'_>) {
        let db = &state.db;
        let Some(series_id) = self.grab.series_id.filter(|_| self.outcome.stands()) else {
            return;
        };
        if let Some(grab_id) = self.outcome.grab_id() {
            download_client::stamp_seed_rules(
                db,
                &**self.grab.client,
                grab_id,
                &self.added.hash,
                self.grab.indexer_id,
            )
            .await;
            let source = match about.source_name.clone() {
                Some(name) => Some(name),
                None => notifications::resolve_indexer_name(state, self.grab.indexer_id).await,
            };
            // The event carries one episode: the lowest.
            notifications::emit_grabbed(
                state,
                series_id,
                self.episodes.iter().copied().min().unwrap_or(0),
                self.grab.title,
                source,
                about.score,
                Some(self.grab.client.sonarr_impl_name().to_string()),
            )
            .await;
        }
        for &episode in &self.episodes {
            let _ = episode_tags::record_grab_with_match(
                db,
                series_id,
                episode,
                about.classification,
                self.grab.title,
                about.group,
                about.size_bytes,
                self.grab.is_batch,
                about.match_provenance,
            )
            .await;
        }
        if let Some(grab_id) = self.to_split {
            auto_expand::split_pack_when_listed(
                db,
                self.grab.client,
                &self.added.hash,
                about.detail,
                series_id,
                &self.episodes,
                grab_id,
                self.grab.title,
                AutoExpandGrabContext {
                    classification: about.classification.clone(),
                    release_group: about.group.to_string(),
                    size_bytes: about.size_bytes,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{IdleClient, in_memory_pool, seed_series};

    /// A row that does not say who chose the release is a person's pick, which
    /// replaces a file whatever its quality. The database can be busy right
    /// after it took the row.
    #[tokio::test]
    async fn a_grab_says_who_chose_it_though_the_row_can_not_be_written_to_again() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1, "Show").await;
        crate::models::config::save_config(&db, &crate::models::config::Config::default())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER busy BEFORE UPDATE OF automatic, upgrade_settings ON grabbed_torrents
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
        )
        .execute(&db)
        .await
        .unwrap();
        let client: Arc<dyn DownloadClient> = Arc::new(IdleClient);
        for (hash, chosen_by) in [
            ("abc", ChosenBy::BatchSearch),
            ("def", ChosenBy::Ryokan),
            // Its row is written once the client has answered.
            ("", ChosenBy::BatchSearch),
            ("", ChosenBy::Ryokan),
        ] {
            let grab = Grab {
                client: &client,
                client_id: 1,
                series_id: Some(series_id),
                title: "[G] Show - 01-03",
                info_hash: hash,
                url: "magnet:",
                is_batch: true,
                indexer_id: None,
                usenet_post: None,
                chosen_by,
                chosen_under: None,
            };
            let begun = grab.begin(&db).await.unwrap();
            assert_eq!(begun.has_row(), !hash.is_empty());
            let sent = begun.send(&db, None).await.unwrap();
            let id = sent.record(&db, &[1, 2, 3]).await.outcome.grab_id();
            let id = id.expect("a grab of its own");
            let of_a_search = grabbed_torrents::is_found_by_batch_search(&db, id).await;
            let of_ryokans = grabbed_torrents::is_automatic(&db, id).await;
            assert_eq!(
                (of_a_search, of_ryokans),
                (
                    chosen_by == ChosenBy::BatchSearch,
                    chosen_by == ChosenBy::Ryokan
                ),
                "{hash} {chosen_by:?}"
            );
            let settings: Option<String> =
                sqlx::query_scalar("SELECT upgrade_settings FROM grabbed_torrents WHERE id = ?")
                    .bind(id)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert!(settings.is_some(), "{hash} {chosen_by:?}");
        }
    }
}
