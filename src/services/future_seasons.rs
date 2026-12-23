//! Future Seasons (`MonitorMode::FutureSeasons`): none of the entry's own
//! episodes are monitored, and a sequel is added with Future Episodes once
//! AniList lists one.
//!
//! An AniList season is its own entry, tied to the one before by a SEQUEL
//! relation, so the check walks the chain through the relation caches
//! (`series_relations_cache` for library series, `provider_relations_cache`
//! for the rest). The new row is built from the relation edge; its hydration
//! fetches the rest.
//!
//! The only AniList requests (`refresh_chain`) are for entries on the chain
//! that are outside the library and not about to be added (a finished season
//! left out, or an excluded one): nothing else refreshes them, so a season
//! announced after one would never be seen. Each is fetched when its cached
//! copy is missing or a day old.
//!
//! What is added:
//!
//! - Only entries not finished (announced or airing) by either cached copy of
//!   the status: the relation edge's or the entry's own. A season that ended
//!   before anyone looked was left out on purpose, or predates the choice; the
//!   walk still passes through it.
//! - Any anime format: a film can be a SEQUEL with the next season hanging off
//!   it, so skipping films would cut the chain.
//! - Never an entry on the sync exclusion list, which is how a sequel removed
//!   by hand stays removed.
//! - Only AniList entries (positive ids); MAL-fallback relations are left alone.
//!
//! The added sequel gets `future`, pinned (`monitor_mode_manual_override`) so
//! the watch-list sync leaves it. The sequel isn't Future Seasons itself: the
//! walk starts at the series that is and passes through every library entry.
//!
//! Runs after a series' metadata refresh (add, Refresh and scan, the 12-hour
//! sweep, the manual rebuild) and when the mode is chosen.

use std::collections::{HashSet, VecDeque};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::monitoring::MonitorMode;
use crate::models::sync_exclusions::{self, ExclusionSet};
use crate::models::{local_metadata, metadata_cache, series};
use crate::services::anilist::RelatedEntry;
use crate::services::{anilist, datetime, library_add, library_link, logger, monitoring};

/// One check at a time. Two at once would find the same sequel; `upsert`
/// keeps one row, but the second would log an add that never happened.
static CHECK_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

/// A SEQUEL chain is a handful of entries; the bound is for a cache that
/// loops.
const MAX_CHAIN_ENTRIES: usize = 48;

/// Announced, airing or on hiatus, in AniList's words and the Jikan-shaped
/// ones a fallback stores. Cancelled is finished.
fn not_finished(status: &str) -> bool {
    crate::models::local_metadata::not_started(status)
        || matches!(
            status.trim().to_ascii_uppercase().as_str(),
            "RELEASING" | "HIATUS" | "CURRENTLY_AIRING"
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

/// What one walk of a chain saw.
#[derive(Default)]
struct ChainWalk {
    /// Sequels to add: not in the library, not finished and not
    /// excluded, nearest first.
    new_sequels: Vec<RelatedEntry>,
    /// Entries outside the library the walk passed through without adding
    /// (finished or excluded); only their cached relations show what follows.
    passed_through: Vec<i64>,
}

/// Age at which a passed-through entry is fetched again. New seasons are
/// announced rarely, and a check follows every 12-hour sweep.
const CHAIN_REFRESH_SECS: i64 = 24 * 60 * 60;

/// One chain refresh at a time, so two checks don't fetch one entry twice.
static CHAIN_REFRESH_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// The sequels down `root`'s chain that are not in the library, not
/// finished and not excluded, nearest first. Reads the caches only.
async fn find_new_sequels(
    db: &SqlitePool,
    root: &series::Series,
    excluded: &ExclusionSet,
) -> Vec<RelatedEntry> {
    walk_chain(db, root, excluded).await.new_sequels
}

/// The passed-through entries of `root`'s chain whose cached copy is
/// missing or older than `CHAIN_REFRESH_SECS`. Reads the caches only.
async fn stale_chain_entries(
    db: &SqlitePool,
    root: &series::Series,
    excluded: &ExclusionSet,
) -> Vec<i64> {
    let mut stale = Vec::new();
    for id in walk_chain(db, root, excluded).await.passed_through {
        let fresh = match metadata_cache::get_by_provider_id(db, id).await {
            Ok(Some(cached)) => datetime::sqlite_age_secs(&cached.cached_at)
                .is_some_and(|age| age < CHAIN_REFRESH_SECS),
            _ => false,
        };
        if !fresh {
            stale.push(id);
        }
    }
    stale
}

/// Fetches each chain's stale passed-through entries and caches them, so
/// the walk sees a season announced after an entry nobody added. A fetch can
/// reveal the next entry, so each chain is walked again until nothing new
/// turns up. A failed fetch is left for the next check.
async fn refresh_chain(state: &AppState, roots: &[series::Series]) {
    let _guard = CHAIN_REFRESH_LOCK.lock().await;
    let db = &state.db;
    let excluded = sync_exclusions::load_set(db).await;
    let mut asked: HashSet<i64> = HashSet::new();
    for root in roots {
        loop {
            let todo: Vec<i64> = stale_chain_entries(db, root, &excluded)
                .await
                .into_iter()
                .filter(|id| !asked.contains(id))
                .collect();
            if todo.is_empty() || asked.len() >= MAX_CHAIN_ENTRIES {
                break;
            }
            for id in todo {
                asked.insert(id);
                let detail = match anilist::get_anime_detail(id).await {
                    // A fallback provider's answer is another id with its own relations.
                    Ok(detail) if detail.id == id => detail,
                    Ok(_) => continue,
                    Err(err) => {
                        logger::debug(
                            db,
                            LogCategory::AniList,
                            &format!("Future Seasons: could not refresh AniList entry {id}"),
                            &err,
                        )
                        .await;
                        continue;
                    }
                };
                let stored = metadata_cache::upsert_provider(db, id, detail.id_mal, &detail).await;
                let related = local_metadata::replace_relations_for_provider(db, id, &detail).await;
                if let Some(err) = stored.err().or(related.err()) {
                    logger::debug(
                        db,
                        LogCategory::Library,
                        &format!("Future Seasons: could not cache AniList entry {id}"),
                        &err.to_string(),
                    )
                    .await;
                }
            }
        }
    }
}

async fn walk_chain(db: &SqlitePool, root: &series::Series, excluded: &ExclusionSet) -> ChainWalk {
    let mut walk = ChainWalk::default();
    if root.anilist_id <= 0 {
        return walk;
    }
    let mut seen: HashSet<i64> = HashSet::from([root.anilist_id]);
    let mut queue = VecDeque::from([Node::Library(root.id)]);

    while let Some(node) = queue.pop_front() {
        let edges = match node {
            Node::Library(series_id) => local_metadata::get_relations_for_series(db, series_id)
                .await
                .unwrap_or_default(),
            Node::Provider(id) => {
                let edges = local_metadata::get_relations_for_provider(db, id)
                    .await
                    .unwrap_or_default();
                // Nothing is fetched here, so an entry with no cached relations ends the
                // walk. Logged at debug: the last entry of every chain is one.
                if edges.is_empty()
                    && !matches!(
                        metadata_cache::get_by_provider_id(db, id).await,
                        Ok(Some(_))
                    )
                {
                    logger::debug(
                        db,
                        LogCategory::Library,
                        &format!(
                            "Future Seasons: the chain of {} was not followed past AniList entry {id}",
                            root.title
                        ),
                        "its relations are not cached",
                    )
                    .await;
                }
                edges
            }
        };
        for mut edge in edges.into_iter().filter(is_sequel_anime) {
            if seen.len() >= MAX_CHAIN_ENTRIES {
                return walk;
            }
            if !seen.insert(edge.id) {
                continue;
            }
            if let Ok(Some(row)) = series::get_by_anilist_id(db, edge.id).await {
                queue.push_back(Node::Library(row.id));
                continue;
            }
            queue.push_back(Node::Provider(edge.id));
            // The edge's status is as of its owner's last fetch, the entry's own
            // cached detail as of its own, and either can be the older one. A
            // status only moves toward finished, so "finished" wins from either.
            if let Ok(Some(cached)) = metadata_cache::get_by_provider_id(db, edge.id).await
                && !cached.detail.status.trim().is_empty()
            {
                if edge.status.trim().is_empty() || not_finished(&edge.status) {
                    edge.status = cached.detail.status;
                }
                if edge.episodes.is_none() {
                    edge.episodes = cached.detail.episodes;
                }
            }
            if not_finished(&edge.status) && !excluded.contains(edge.id, edge.id_mal) {
                walk.new_sequels.push(edge);
            } else {
                walk.passed_through.push(edge.id);
            }
        }
    }
    walk
}

/// Run for a sequel once its row is written: `library_add::start_hydration`
/// in production, nothing in tests (no metadata request).
type AfterAdd = fn(&AppState, &series::Series);

/// `Ok(false)` when the entry was already in the library (a MAL-fallback
/// row `series::upsert` takes over): its mode is the owner's.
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
    if let Ok(Some(root)) = series::get_by_id(&state.db, series_id).await
        && root.monitor_mode_enum() == MonitorMode::FutureSeasons
    {
        refresh_chain(state, std::slice::from_ref(&root)).await;
    }
    check_series_with(state, series_id, library_add::start_hydration).await
}

/// Runs after a metadata sweep, when the relation caches change.
pub async fn check_all(state: &AppState) -> usize {
    let roots: Vec<series::Series> = series::get_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.monitor_mode_enum() == MonitorMode::FutureSeasons)
        .collect();
    if !roots.is_empty() {
        refresh_chain(state, &roots).await;
    }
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

    /// An entry's own cached detail, as a fetch would store it.
    fn cached_detail(id: i64, status: &str) -> crate::services::anilist::AnimeDetail {
        crate::services::anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: "Entry 200".to_string(),
            title_english: "Entry 200 EN".to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: status.to_string(),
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
        }
    }

    /// Stands in for `library_add::start_hydration`, which would make a request.
    fn no_hydration(_: &AppState, _: &series::Series) {}

    #[test]
    fn only_an_announced_or_airing_entry_is_not_finished() {
        for status in [
            "NOT_YET_RELEASED",
            "RELEASING",
            "releasing",
            " NOT_YET_AIRED ",
            "CURRENTLY_AIRING",
            "HIATUS",
        ] {
            assert!(not_finished(status), "{status}");
        }
        for status in ["FINISHED", "FINISHED_AIRING", "CANCELLED", ""] {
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
        let detail = cached_detail(200, "FINISHED");
        metadata_cache::upsert_provider(&db, 200, None, &detail)
            .await
            .unwrap();
        assert!(found_ids(&db, s1).await.is_empty());
    }

    /// Season 2 (finished, not in the library) was fetched just now and says
    /// season 3 has ended. Season 3's own copy is four days old, from when
    /// it was still airing.
    #[tokio::test]
    async fn a_finished_edge_wins_over_the_entrys_older_copy() {
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        series_edge(&db, s1, sequel(200, "FINISHED")).await;
        provider_edge(&db, 200, sequel(300, "FINISHED")).await;
        // A season after it is still found.
        provider_edge(&db, 300, sequel(400, "NOT_YET_RELEASED")).await;
        metadata_cache::upsert_provider(&db, 300, None, &cached_detail(300, "RELEASING"))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE provider_metadata_cache SET cached_at = datetime('now', '-4 days') \
             WHERE provider_id = 300",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(found_ids(&db, s1).await, [400]);
    }

    /// A sequel added while both copies still said it was airing, and that
    /// its own metadata then shows to have ended: Future Episodes has
    /// nothing ahead to monitor.
    #[tokio::test]
    async fn an_added_sequel_that_turns_out_finished_monitors_nothing() {
        let state = crate::test_support::build_test_app_state(
            crate::test_support::in_memory_pool().await,
            None,
        );
        let db = &state.db;
        let s1 = crate::test_support::seed_series(db, 100, "Season 1").await;
        series_edge(db, s1, sequel(300, "RELEASING")).await;
        set_mode(db, s1, MonitorMode::FutureSeasons).await;
        assert_eq!(check_series_with(&state, s1, no_hydration).await, 1);
        let added = series::get_by_anilist_id(db, 300).await.unwrap().unwrap();
        let rows = crate::models::monitoring::state_counts(db, added.id)
            .await
            .unwrap();
        assert_eq!(rows, (12, 12), "guessed until the metadata is in");

        // What the hydration writes, and the pass it ends with.
        sqlx::query("UPDATE series SET status = 'FINISHED' WHERE id = ?")
            .bind(added.id)
            .execute(db)
            .await
            .unwrap();
        let added = series::get_by_id(db, added.id).await.unwrap().unwrap();
        monitoring::ensure_series_monitoring_rows(db, &added)
            .await
            .unwrap();
        let rows = crate::models::monitoring::state_counts(db, added.id)
            .await
            .unwrap();
        assert_eq!(rows, (12, 0));
    }

    #[tokio::test]
    async fn a_passed_through_entry_is_asked_about_when_its_copy_is_missing_or_a_day_old() {
        // Season 1 (Future Seasons) -> season 2, finished and not in the
        // library -> season 3, announced. Only season 2 is asked about: season 3
        // is about to be added, and library entries never are.
        let db = crate::test_support::in_memory_pool().await;
        let s1 = crate::test_support::seed_series(&db, 100, "Season 1").await;
        series_edge(&db, s1, sequel(200, "FINISHED")).await;
        provider_edge(&db, 200, sequel(300, "NOT_YET_RELEASED")).await;
        let root = series::get_by_id(&db, s1).await.unwrap().unwrap();
        let excluded = sync_exclusions::load_set(&db).await;
        assert_eq!(stale_chain_entries(&db, &root, &excluded).await, [200]);

        // Cached just now: nothing to ask.
        metadata_cache::upsert_provider(&db, 200, None, &cached_detail(200, "FINISHED"))
            .await
            .unwrap();
        assert!(stale_chain_entries(&db, &root, &excluded).await.is_empty());

        // Two days on, it is asked about again.
        let aged = sqlx::query(
            "UPDATE provider_metadata_cache SET cached_at = datetime('now', '-2 days') \
             WHERE provider_id = 200",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(aged.rows_affected(), 1);
        assert_eq!(stale_chain_entries(&db, &root, &excluded).await, [200]);

        // An excluded sequel is passed through too, and so asked about.
        sync_exclusions::add(&db, 300, None, "Entry 300")
            .await
            .unwrap();
        let excluded = sync_exclusions::load_set(&db).await;
        assert_eq!(stale_chain_entries(&db, &root, &excluded).await, [200, 300]);
    }

    /// Added while AniList was down, the sequel is a MAL row. The check gives
    /// it its AniList id and leaves the mode its owner chose.
    #[tokio::test]
    async fn a_sequel_in_the_library_as_a_mal_row_keeps_its_mode() {
        let state = crate::test_support::build_test_app_state(
            crate::test_support::in_memory_pool().await,
            None,
        );
        let db = &state.db;
        let s1 = crate::test_support::seed_series(db, 100, "Season 1").await;
        series_edge(db, s1, sequel(200, "NOT_YET_RELEASED")).await;
        let mal_row = crate::test_support::seed_series(db, -100_200, "Season 2").await;
        sqlx::query("UPDATE series SET mal_id = 100200 WHERE id = ?")
            .bind(mal_row)
            .execute(db)
            .await
            .unwrap();
        set_mode(db, mal_row, MonitorMode::All).await;
        set_mode(db, s1, MonitorMode::FutureSeasons).await;

        assert_eq!(check_series_with(&state, s1, no_hydration).await, 0);

        let row = series::get_by_id(db, mal_row).await.unwrap().unwrap();
        assert_eq!((row.anilist_id, row.monitor_mode.as_str()), (200, "all"));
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
