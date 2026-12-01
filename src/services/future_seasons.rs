//! Future Seasons (`MonitorMode::FutureSeasons`): none of the entry's
//! own episodes are monitored, and a sequel is added to the library
//! with Future Episodes once AniList lists one.
//!
//! On AniList a season is its own entry, tied to the one before it by
//! a SEQUEL relation, so "a new season" is "a new SEQUEL entry
//! somewhere down the chain". The check reads the relation caches the
//! metadata refresh keeps (`series_relations_cache` for a library
//! series, `provider_relations_cache` for the entries around it). It
//! makes no request of its own: the row is built from the relation
//! edge, and the hydration started for the new series fetches the
//! rest.
//!
//! What is added, and what is not:
//!
//! - An entry that is **not finished** (announced or airing). A season
//!   that already ended before anyone looked is not a future season:
//!   the owner left it out, or it predates the choice. The walk still
//!   goes through it, so the season after it is found.
//! - Any anime format. A film that continues the story is a SEQUEL
//!   entry like a TV season, and the next season hangs off the film,
//!   so skipping films would also cut the chain.
//! - Never an entry on the sync exclusion list (`sync_exclusions`,
//!   what the remove dialog's "add list exclusion" writes). That is
//!   how a sequel removed by hand stays removed.
//! - Only AniList entries (positive ids). A series from the MAL
//!   fallback has MAL-sourced relations and is left alone.
//!
//! The added sequel gets `future`, pinned (`monitor_mode_manual_override`),
//! so the watch-list sync does not change it. The chain keeps going
//! without the sequel being Future Seasons itself: the walk starts at
//! the series that is, and passes through every library entry after it.
//!
//! It runs after the series' metadata was refreshed (the add, Refresh
//! and scan, the 12-hour sweep and the manual rebuild) and when the
//! mode is chosen.

use std::collections::{HashSet, VecDeque};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::monitoring::MonitorMode;
use crate::models::sync_exclusions::{self, ExclusionSet};
use crate::models::{local_metadata, metadata_cache, series};
use crate::services::anilist::RelatedEntry;
use crate::services::{library_add, library_link, logger, monitoring};

/// One check at a time. Two at once (the sweep's and a mode change's)
/// would both find the same sequel; `series::upsert` would keep it to
/// one row, but the second would log an add that did not happen.
static CHECK_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

/// How many entries one walk reads. A franchise's SEQUEL chain is a
/// handful of entries; the bound is for a cache that loops.
const MAX_CHAIN_ENTRIES: usize = 48;

/// Announced or airing, in AniList's words and in the Jikan-shaped
/// ones a fallback refresh stores.
fn not_finished(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_uppercase().as_str(),
        "NOT_YET_RELEASED" | "RELEASING" | "NOT_YET_AIRED" | "CURRENTLY_AIRING"
    )
}

/// A relation edge that names the next part of the story as an anime.
fn is_sequel_anime(edge: &RelatedEntry) -> bool {
    let media = edge.media_type.trim();
    edge.id > 0
        && local_metadata::normalize_relation_type(edge.relation_type.trim()) == "SEQUEL"
        && (media.is_empty() || media.eq_ignore_ascii_case("ANIME"))
        && !edge.format.trim().eq_ignore_ascii_case("MUSIC")
}

enum Node {
    /// A library series, by its row id.
    Library(i64),
    /// An entry that is not in the library, by its AniList id.
    Provider(i64),
}

/// The sequels down `root`'s chain that are not in the library, not
/// finished and not excluded, nearest first. Reads the caches only.
async fn find_new_sequels(
    db: &SqlitePool,
    root: &series::Series,
    excluded: &ExclusionSet,
) -> Vec<RelatedEntry> {
    let mut found = Vec::new();
    if root.anilist_id <= 0 {
        return found;
    }
    let mut seen: HashSet<i64> = HashSet::from([root.anilist_id]);
    let mut queue = VecDeque::from([Node::Library(root.id)]);

    while let Some(node) = queue.pop_front() {
        let edges = match node {
            Node::Library(series_id) => local_metadata::get_relations_for_series(db, series_id)
                .await
                .unwrap_or_default(),
            Node::Provider(id) => local_metadata::get_relations_for_provider(db, id)
                .await
                .unwrap_or_default(),
        };
        for mut edge in edges.into_iter().filter(is_sequel_anime) {
            if seen.len() >= MAX_CHAIN_ENTRIES {
                return found;
            }
            if !seen.insert(edge.id) {
                continue;
            }
            if let Ok(Some(row)) = series::get_by_anilist_id(db, edge.id).await {
                queue.push_back(Node::Library(row.id));
                continue;
            }
            queue.push_back(Node::Provider(edge.id));
            // The edge's status is from when its owner was last
            // fetched. The entry's own cached detail, when the
            // relation tree was hydrated that far, is at least as new.
            if let Ok(Some(cached)) = metadata_cache::get_by_provider_id(db, edge.id).await
                && !cached.detail.status.trim().is_empty()
            {
                edge.status = cached.detail.status;
                if edge.episodes.is_none() {
                    edge.episodes = cached.detail.episodes;
                }
            }
            if not_finished(&edge.status) && !excluded.contains(edge.id, edge.id_mal) {
                found.push(edge);
            }
        }
    }
    found
}

/// What runs for a sequel once its row is written. Production passes
/// `library_add::start_hydration`; the tests pass nothing, so no
/// metadata request leaves them.
type AfterAdd = fn(&AppState, &series::Series);

/// Add one sequel with Future Episodes. `Ok(false)` when it turned out
/// to be in the library already (a MAL-fallback row of the same entry,
/// which `series::upsert` takes over): its mode is the owner's.
async fn add_sequel(
    state: &AppState,
    root: &series::Series,
    edge: &RelatedEntry,
    after_add: AfterAdd,
) -> Result<bool, String> {
    let lang = library_link::title_language(&state.db).await;
    let title = library_link::pick_title(
        &lang,
        &edge.title_english,
        &edge.title_romaji,
        &edge.title_native,
    );
    if title.is_empty() {
        return Err(format!("AniList entry {} has no title cached", edge.id));
    }
    let added = library_add::upsert_row(
        state,
        series::SeriesCore {
            anilist_id: edge.id,
            mal_id: edge.id_mal.filter(|m| *m > 0),
            title,
            title_romaji: &edge.title_romaji,
            title_english: &edge.title_english,
            title_native: &edge.title_native,
            cover_url: &edge.cover_url,
            format: &edge.format,
            status: &edge.status,
            episodes: edge.episodes,
            season_year: edge.season_year,
            end_year: None,
        },
    )
    .await?;
    if !added.created {
        return Ok(false);
    }

    series::update_monitor_mode_with_override(
        &state.db,
        added.id,
        MonitorMode::Future.as_str(),
        true,
    )
    .await
    .map_err(|e| e.to_string())?;
    let _ = monitoring::recompute_series_monitoring(&state.db, added.id).await;
    if let Ok(Some(tracked)) = series::get_by_id(&state.db, added.id).await {
        after_add(state, &tracked);
    }
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Added {title} as a future season of {}", root.title),
        &format!(
            "anilist_id={}, status={}, monitoring Future Episodes (Future Seasons is set on series {})",
            edge.id, edge.status, root.id
        ),
    )
    .await;
    Ok(true)
}

async fn check_row(
    state: &AppState,
    root: &series::Series,
    excluded: &ExclusionSet,
    after_add: AfterAdd,
) -> usize {
    let mut added = 0;
    for edge in find_new_sequels(&state.db, root, excluded).await {
        match add_sequel(state, root, &edge, after_add).await {
            Ok(true) => added += 1,
            Ok(false) => {}
            Err(err) => {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    &format!("Could not add a future season of {}", root.title),
                    &format!("anilist_id={}: {err}", edge.id),
                )
                .await;
            }
        }
    }
    added
}

async fn check_series_with(state: &AppState, series_id: i64, after_add: AfterAdd) -> usize {
    let _guard = CHECK_LOCK.lock().await;
    let Ok(Some(root)) = series::get_by_id(&state.db, series_id).await else {
        return 0;
    };
    if root.monitor_mode_enum() != MonitorMode::FutureSeasons {
        return 0;
    }
    let excluded = sync_exclusions::load_set(&state.db).await;
    check_row(state, &root, &excluded, after_add).await
}

async fn check_all_with(state: &AppState, after_add: AfterAdd) -> usize {
    let _guard = CHECK_LOCK.lock().await;
    let rows = series::get_all(&state.db).await.unwrap_or_default();
    let roots: Vec<&series::Series> = rows
        .iter()
        .filter(|row| row.monitor_mode_enum() == MonitorMode::FutureSeasons)
        .collect();
    if roots.is_empty() {
        return 0;
    }
    let excluded = sync_exclusions::load_set(&state.db).await;
    let mut added = 0;
    for root in roots {
        added += check_row(state, root, &excluded, after_add).await;
    }
    added
}

/// Check one series, if its mode is Future Seasons. Returns how many
/// sequels were added.
pub async fn check_series(state: &AppState, series_id: i64) -> usize {
    check_series_with(state, series_id, library_add::start_hydration).await
}

/// Check every Future Seasons series. Called after a metadata sweep,
/// which is when the relation caches change.
pub async fn check_all(state: &AppState) -> usize {
    check_all_with(state, library_add::start_hydration).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One relation edge in either cache.
    struct Edge<'a> {
        to: i64,
        relation: &'a str,
        status: &'a str,
        format: &'a str,
        media: &'a str,
    }

    fn sequel(to: i64, status: &str) -> Edge<'_> {
        Edge {
            to,
            relation: "SEQUEL",
            status,
            format: "TV",
            media: "ANIME",
        }
    }

    async fn insert_edge(db: &SqlitePool, table: &str, key: &str, owner: i64, edge: &Edge<'_>) {
        let sql = format!(
            "INSERT INTO {table} ({key}, related_provider_id, related_mal_id, title_romaji, \
             title_english, format, status, episodes, relation_type, season_year, media_type) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 12, ?, 2027, ?)"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(owner)
            .bind(edge.to)
            .bind(edge.to + 100_000)
            .bind(format!("Entry {}", edge.to))
            .bind(format!("Entry {} EN", edge.to))
            .bind(edge.format)
            .bind(edge.status)
            .bind(edge.relation)
            .bind(edge.media)
            .execute(db)
            .await
            .unwrap();
    }

    async fn series_edge(db: &SqlitePool, series_id: i64, edge: Edge<'_>) {
        insert_edge(db, "series_relations_cache", "series_id", series_id, &edge).await;
    }

    async fn provider_edge(db: &SqlitePool, provider_id: i64, edge: Edge<'_>) {
        insert_edge(
            db,
            "provider_relations_cache",
            "provider_id",
            provider_id,
            &edge,
        )
        .await;
    }

    async fn set_mode(db: &SqlitePool, series_id: i64, mode: MonitorMode) {
        series::update_monitor_mode(db, series_id, mode.as_str())
            .await
            .unwrap();
    }

    async fn found_ids(db: &SqlitePool, series_id: i64) -> Vec<i64> {
        let root = series::get_by_id(db, series_id).await.unwrap().unwrap();
        let excluded = sync_exclusions::load_set(db).await;
        find_new_sequels(db, &root, &excluded)
            .await
            .iter()
            .map(|e| e.id)
            .collect()
    }

    /// In place of `library_add::start_hydration`, which would send a
    /// metadata request from a test.
    fn no_hydration(_: &AppState, _: &series::Series) {}

    #[test]
    fn only_an_announced_or_airing_entry_is_not_finished() {
        for status in [
            "NOT_YET_RELEASED",
            "RELEASING",
            "releasing",
            " NOT_YET_AIRED ",
            "CURRENTLY_AIRING",
        ] {
            assert!(not_finished(status), "{status}");
        }
        for status in ["FINISHED", "FINISHED_AIRING", "CANCELLED", "HIATUS", ""] {
            assert!(!not_finished(status), "{status:?}");
        }
    }

    #[tokio::test]
    async fn an_announced_sequel_is_found_and_other_relations_are_not() {
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        series_edge(&db, s1, sequel(200, "NOT_YET_RELEASED")).await;
        // Not the next part of the story, not anime, or not a positive
        // AniList id: none of these is a future season.
        for (to, relation, format, media) in [
            (300, "SIDE_STORY", "TV", "ANIME"),
            (301, "PREQUEL", "TV", "ANIME"),
            (302, "SEQUEL", "MANGA", "MANGA"),
            (303, "SEQUEL", "MUSIC", "ANIME"),
            (-304, "SEQUEL", "TV", "ANIME"),
        ] {
            series_edge(
                &db,
                s1,
                Edge {
                    to,
                    relation,
                    status: "NOT_YET_RELEASED",
                    format,
                    media,
                },
            )
            .await;
        }
        assert_eq!(found_ids(&db, s1).await, [200]);
    }

    #[tokio::test]
    async fn a_finished_sequel_is_passed_through_not_added() {
        // Season 2 ended and is not in the library: the owner left it
        // out. Season 3, announced, hangs off it and is found through
        // the provider cache.
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        series_edge(&db, s1, sequel(200, "FINISHED")).await;
        provider_edge(&db, 200, sequel(300, "RELEASING")).await;
        assert_eq!(found_ids(&db, s1).await, [300]);
    }

    #[tokio::test]
    async fn the_walk_goes_through_library_entries_and_films() {
        // Season 1 (Future Seasons) -> a film in the library -> season
        // 2 in the library -> season 3, announced.
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        let film = crate::test_support::seed_series(&db, 150, "The Film").await;
        let s2 = crate::test_support::seed_series(&db, 200, "Season 2").await;
        series_edge(
            &db,
            s1,
            Edge {
                format: "MOVIE",
                ..sequel(150, "FINISHED")
            },
        )
        .await;
        series_edge(&db, film, sequel(200, "FINISHED")).await;
        series_edge(&db, s2, sequel(300, "NOT_YET_RELEASED")).await;
        assert_eq!(found_ids(&db, s1).await, [300]);
    }

    #[tokio::test]
    async fn an_excluded_sequel_is_not_found_and_a_loop_ends() {
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        series_edge(&db, s1, sequel(200, "NOT_YET_RELEASED")).await;
        // A cache that points back at the start.
        provider_edge(&db, 200, sequel(100, "FINISHED")).await;
        provider_edge(&db, 200, sequel(300, "NOT_YET_RELEASED")).await;
        assert_eq!(found_ids(&db, s1).await, [200, 300]);

        sync_exclusions::add(&db, 200, None, "Entry 200")
            .await
            .unwrap();
        assert_eq!(found_ids(&db, s1).await, [300]);
    }

    #[tokio::test]
    async fn the_entrys_own_cached_status_wins_over_the_edges() {
        // The edge was copied when the sequel was still announced; the
        // sequel's own cached detail says it has ended since.
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        series_edge(&db, s1, sequel(200, "NOT_YET_RELEASED")).await;
        let detail = crate::services::anilist::AnimeDetail {
            is_adult: false,
            id: 200,
            id_mal: None,
            title_romaji: "Entry 200".to_string(),
            title_english: "Entry 200 EN".to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(12),
            duration: None,
            season: String::new(),
            season_year: None,
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        };
        metadata_cache::upsert_provider(&db, 200, None, &detail)
            .await
            .unwrap();
        assert!(found_ids(&db, s1).await.is_empty());
    }

    #[tokio::test]
    async fn the_check_adds_the_sequel_with_future_episodes_pinned() {
        let state = crate::test_support::build_test_app_state(
            crate::test_support::in_memory_pool().await,
            None,
        );
        let db = &state.db;
        let s1 = crate::test_support::seed_series(db, 100, "Season 1").await;
        series_edge(db, s1, sequel(200, "NOT_YET_RELEASED")).await;

        // Any other mode: nothing is added.
        set_mode(db, s1, MonitorMode::All).await;
        assert_eq!(check_series_with(&state, s1, no_hydration).await, 0);
        assert!(series::get_by_anilist_id(db, 200).await.unwrap().is_none());

        set_mode(db, s1, MonitorMode::FutureSeasons).await;
        assert_eq!(check_series_with(&state, s1, no_hydration).await, 1);
        let added = series::get_by_anilist_id(db, 200).await.unwrap().unwrap();
        assert_eq!(added.monitor_mode, "future");
        assert!(added.monitor_mode_manual_override);
        assert_eq!(added.title, "Entry 200 EN");
        assert_eq!(added.mal_id, Some(100_200));
        assert_eq!(added.status, "NOT_YET_RELEASED");
        // The series that asked keeps its mode.
        let root = series::get_by_id(db, s1).await.unwrap().unwrap();
        assert_eq!(root.monitor_mode, "future_seasons");

        // A second pass finds it in the library and adds nothing.
        assert_eq!(check_all_with(&state, no_hydration).await, 0);
    }
}
