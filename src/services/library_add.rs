//! The steps that put a series into the library, shared by the Add New
//! page (`handlers::library::crud::add_series`) and the Future Seasons
//! check (`services::future_seasons`), which adds a sequel on its own.
//!
//! Two steps, so a caller can write the monitor mode in between:
//!
//! 1. [`upsert_row`] writes the row and names its folder.
//! 2. [`start_hydration`] starts what follows a new row and is not
//!    waited for: the metadata fetch (relations, the episode map with
//!    air dates, the absolute-numbering offset), the air dates for the
//!    calendar, and a classify scan of files already in the folder.
//!
//! The mode goes in between because the metadata task reads it when it
//! is done: it gives the episodes the fetch brought their monitor rows,
//! decides the ones the request could only guess at, and for a Future
//! Seasons series it runs the sequel check, which needs the relations
//! the fetch cached.

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::monitoring::MonitorMode;
use crate::models::series;
use crate::services::{
    airing_refresh, anilist, future_seasons, library_link, logger, metadata_sync, monitoring,
    post_processing,
};

/// The row [`upsert_row`] wrote.
pub struct Added {
    pub id: i64,
    /// False when the entry was already in the library: the row was
    /// updated and keeps its monitor mode.
    pub created: bool,
}

/// Write the series row. A new row gets `series::default_monitor_mode`
/// until the caller says otherwise.
pub async fn upsert_row(state: &AppState, core: series::SeriesCore<'_>) -> Result<Added, String> {
    let title = core.title.to_string();
    let detail = format!(
        "anilist_id={}, mal_id={:?}, format={}, episodes={:?}",
        core.anilist_id, core.mal_id, core.format, core.episodes
    );
    let (id, created) = series::upsert(&state.db, core)
        .await
        .map_err(|e| e.to_string())?;
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "{} library entry: {}",
            if created { "Added" } else { "Updated" },
            title
        ),
        &format!("id={id}, {detail}"),
    )
    .await;
    Ok(Added { id, created })
}

/// The library row an id pair names, by the rule [`series::upsert`]
/// adds by: the AniList id decides, and beside it a MAL id finds only
/// the same series held under MAL alone (the row an add would promote).
/// A MAL id by itself is any row of that MAL entry, the oldest when
/// AniList split it (#292). So "is it in the library" and "would an add
/// make a new row" are one question.
pub async fn find_by_ids(
    db: &sqlx::SqlitePool,
    anilist_id: Option<i64>,
    mal_id: Option<i64>,
) -> Result<Option<series::Series>, sqlx::Error> {
    match (anilist_id, mal_id) {
        (Some(al), mal) => {
            if let Some(row) = series::get_by_anilist_id(db, al).await? {
                return Ok(Some(row));
            }
            match mal {
                Some(mal) => series::get_by_mal_id_for_entry(db, al, mal).await,
                None => Ok(None),
            }
        }
        (None, Some(mal)) => series::get_by_mal_id(db, mal).await,
        (None, None) => Ok(None),
    }
}

/// Why [`look_up`] has no entry to add. The handler turns each into a
/// status; the text is for whoever sent the request.
#[derive(Debug)]
pub enum LookupError {
    /// The request names no usable id.
    Invalid(String),
    /// The provider has no such entry.
    NotFound(String),
    /// A MAL id that is several AniList entries (#292). Never guessed.
    Ambiguous(String),
    /// AniList is throttling. Nothing stands in for it then, as in the
    /// metadata refresh: MAL would only move the load.
    RateLimited(String),
    /// No provider gave an answer to add from.
    Unavailable(String),
}

/// An entry [`look_up`] fetched, ready to be written.
#[derive(Debug)]
pub struct Entry {
    /// The id the row is stored under: the AniList id, or `-mal_id` for
    /// a series only MAL could be asked about.
    pub anilist_id: i64,
    pub mal_id: Option<i64>,
    /// The title in the language Settings chooses.
    pub title: String,
    pub detail: anilist::AnimeDetail,
}

impl Entry {
    pub fn core(&self) -> series::SeriesCore<'_> {
        series::SeriesCore {
            anilist_id: self.anilist_id,
            mal_id: self.mal_id,
            title: &self.title,
            title_romaji: &self.detail.title_romaji,
            title_english: &self.detail.title_english,
            title_native: &self.detail.title_native,
            cover_url: &self.detail.cover_url,
            format: &self.detail.format,
            status: &self.detail.status,
            episodes: self.detail.episodes,
            season_year: self.detail.season_year,
            end_year: self.detail.end_year,
        }
    }
}

/// What an add that names only an id comes to.
#[derive(Debug)]
pub enum LookedUp {
    /// Already in the library. Nothing was fetched: a script that adds
    /// its whole list on every run costs AniList nothing for the series
    /// it added before.
    Existing(Box<series::Series>),
    Entry(Box<Entry>),
}

/// Find the entry an add names by id alone (`POST /api/library/add`
/// without the titles the Add New page sends).
///
/// With an AniList id, AniList answers. Only when it cannot be reached
/// and the request also names the MAL id does MAL's data stand in,
/// stored under the AniList id that was asked for.
///
/// With a MAL id alone, AniList is asked which entry that is: one is
/// added as that AniList entry, several are refused by name, and none
/// (or no answer from AniList) makes a MAL series, the row the Add New
/// page makes from a MyAnimeList result, which the fallback reconcile
/// promotes once AniList knows it.
pub async fn look_up(
    state: &AppState,
    anilist_id: Option<i64>,
    mal_id: Option<i64>,
) -> Result<LookedUp, LookupError> {
    let db = &state.db;
    let db_error = |e: sqlx::Error| LookupError::Unavailable(e.to_string());
    if anilist_id.is_some_and(|id| id <= 0) {
        return Err(LookupError::Invalid(
            "anilist_id has to be an AniList id, a number above 0. To add by a MyAnimeList id, send mal_id."
                .to_string(),
        ));
    }
    if mal_id.is_some_and(|id| id <= 0) {
        return Err(LookupError::Invalid(
            "mal_id has to be a MyAnimeList id, a number above 0.".to_string(),
        ));
    }
    let force_mal = crate::models::config::get_config(db)
        .await
        .ok()
        .flatten()
        .is_some_and(|c| c.force_mal_fallback);

    let (stored_id, detail) = match (anilist_id, mal_id) {
        (Some(al), mal) => {
            if let Some(row) = series::get_by_anilist_id(db, al).await.map_err(db_error)? {
                return Ok(LookedUp::Existing(Box::new(row)));
            }
            (al, detail_for_anilist_id(db, al, mal, force_mal).await?)
        }
        (None, Some(mal)) => {
            if let Some(row) = series::get_by_mal_id(db, mal).await.map_err(db_error)? {
                return Ok(LookedUp::Existing(Box::new(row)));
            }
            let detail = detail_for_mal_id(mal, force_mal).await?;
            // AniList's one entry keeps its id. Anything else is the
            // MAL entry itself, from MAL or from Kitsu by its MAL id,
            // and both come back under the MAL sentinel
            // (`metadata_sync::fetch_detail_by_mal_id`); a Kitsu detail
            // used to arrive under Kitsu's own positive id and was
            // stored as an AniList one.
            (if detail.id > 0 { detail.id } else { -mal }, detail)
        }
        (None, None) => {
            return Err(LookupError::Invalid(
                "Send anilist_id or mal_id.".to_string(),
            ));
        }
    };

    let language = library_link::title_language(db).await;
    let title = library_link::pick_title(
        &language,
        &detail.title_english,
        &detail.title_romaji,
        &detail.title_native,
    )
    .to_string();
    if title.trim().is_empty() {
        return Err(LookupError::Unavailable(
            "The entry came back without a title, so it was not added.".to_string(),
        ));
    }
    Ok(LookedUp::Entry(Box::new(Entry {
        anilist_id: stored_id,
        mal_id: detail.id_mal.filter(|id| *id > 0).or(mal_id),
        title,
        detail,
    })))
}

/// AniList's own entry `al`, or, when AniList cannot be reached and the
/// request named the MAL id too, MAL's data for it.
async fn detail_for_anilist_id(
    db: &sqlx::SqlitePool,
    al: i64,
    mal: Option<i64>,
    force_mal: bool,
) -> Result<anilist::AnimeDetail, LookupError> {
    // The debug switch means "as if AniList were down", which needs a
    // MAL id to go by. Without one AniList is the only source there is.
    if !(force_mal && mal.is_some()) {
        match anilist::get_anime_detail(al).await {
            Ok(detail) => return Ok(detail),
            Err(e) if anilist::is_rate_limit_error(&e) => {
                return Err(LookupError::RateLimited(format!(
                    "AniList is rate-limiting Ryokan right now. Try again in a minute. ({e})"
                )));
            }
            Err(e) if e.starts_with("AniList not found") || e == "Anime not found" => {
                return Err(LookupError::NotFound(format!(
                    "AniList has no anime with the id {al}."
                )));
            }
            Err(e) if mal.is_none() => {
                return Err(LookupError::Unavailable(format!(
                    "AniList could not be reached, so the series was not added. Try again later, or send its MyAnimeList id as mal_id. ({e})"
                )));
            }
            Err(e) => {
                tracing::warn!(
                    anilist_id = al,
                    mal_id = ?mal,
                    error = %e,
                    "Add by id: AniList gave no answer; asking MAL"
                );
            }
        }
    }
    let Some(mal) = mal else {
        unreachable!("every arm without a MAL id returned above");
    };
    // MAL's data describes the MAL entry. When AniList split that entry
    // and another part is in the library (#292), it cannot tell the
    // part asked for from the one already there.
    if let Some(sibling) = series::other_anilist_entry_on_mal_id(db, al, mal)
        .await
        .map_err(|e| LookupError::Unavailable(e.to_string()))?
    {
        return Err(LookupError::Unavailable(format!(
            "AniList could not be reached, and MyAnimeList {mal} is also {} in the library, so MyAnimeList's data cannot tell the two apart. Add it again once AniList answers.",
            sibling.title
        )));
    }
    metadata_sync::fetch_detail_by_mal_id(mal)
        .await
        .map_err(|e| mal_lookup_error(mal, e))
}

/// The entry MAL id `mal` names: AniList's when it knows exactly one,
/// MAL's own otherwise.
async fn detail_for_mal_id(mal: i64, force_mal: bool) -> Result<anilist::AnimeDetail, LookupError> {
    if !force_mal {
        match anilist::find_anime_details_by_mal_id(mal).await {
            Ok(found) => {
                let mut entries: Vec<_> = found.into_iter().filter(|d| d.id > 0).collect();
                match entries.len() {
                    0 => {}
                    1 => return Ok(entries.remove(0)),
                    _ => {
                        let names: Vec<String> = entries
                            .iter()
                            .map(|d| {
                                let title = library_link::pick_title(
                                    "romaji",
                                    &d.title_english,
                                    &d.title_romaji,
                                    &d.title_native,
                                );
                                format!("{title} (anilist_id {})", d.id)
                            })
                            .collect();
                        return Err(LookupError::Ambiguous(format!(
                            "MyAnimeList {mal} is {} entries on AniList: {}. Add the one you want by its anilist_id.",
                            entries.len(),
                            names.join(", ")
                        )));
                    }
                }
            }
            Err(e) if anilist::is_rate_limit_error(&e) => {
                return Err(LookupError::RateLimited(format!(
                    "AniList is rate-limiting Ryokan right now. Try again in a minute. ({e})"
                )));
            }
            Err(e) => {
                tracing::warn!(
                    mal_id = mal,
                    error = %e,
                    "Add by id: AniList gave no answer for the MAL id; asking MAL"
                );
            }
        }
    }
    metadata_sync::fetch_detail_by_mal_id(mal)
        .await
        .map_err(|e| mal_lookup_error(mal, e))
}

fn mal_lookup_error(mal: i64, e: String) -> LookupError {
    if e.contains("HTTP 404") {
        LookupError::NotFound(format!("MyAnimeList has no anime with the id {mal}."))
    } else {
        LookupError::Unavailable(format!(
            "MyAnimeList {mal} could not be looked up, so the series was not added. Try again later. ({e})"
        ))
    }
}

/// Start the background work a series needs after it is added. Returns
/// at once; each part logs its own failure and none is load-bearing
/// (the periodic sweeps do the same work later).
pub fn start_hydration(state: &AppState, tracked: &series::Series) {
    drop(start_hydration_tracked(state, tracked));
}

/// The same, handing back the metadata task: it ends once the series'
/// metadata is cached and its monitor rows written from it, which is
/// what a caller that wants to search the monitored episodes has to
/// wait for (the Add New handler).
pub fn start_hydration_tracked(
    state: &AppState,
    tracked: &series::Series,
) -> tokio::task::JoinHandle<()> {
    Hydration::start(state, std::slice::from_ref(tracked)).of(state, tracked)
}

/// [`start_hydration_tracked`] for every series one request added (a
/// Seerr request for a show of several seasons), as `(series id,
/// metadata task)`. Their air dates are one question to AniList for all
/// of them, and their metadata is fetched one series after another, so
/// each one's relation walk reuses the entries the one before it cached.
/// Started all at once, seven seasons asked for the same franchise seven
/// times over.
pub fn start_hydration_group(
    state: &AppState,
    added: &[series::Series],
) -> Vec<(i64, tokio::task::JoinHandle<()>)> {
    if added.is_empty() {
        return Vec::new();
    }
    let hydration = Hydration::start(state, added);
    added
        .iter()
        .map(|tracked| (tracked.id, hydration.of(state, tracked)))
        .collect()
}

/// What the series of one add share.
struct Hydration {
    /// True once their air dates are stamped, or could not be.
    airings: tokio::sync::watch::Receiver<bool>,
    /// Held by the series whose metadata is being fetched.
    turn: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Hydration {
    fn start(state: &AppState, added: &[series::Series]) -> Self {
        // Stamp upcoming episode air dates inline so the calendar's
        // local-DB read returns these series on the very next request
        // rather than waiting for the next 12h `airing_refresh` tick.
        // One question for all of them, and for the kept past only
        // where a series can have a slot in it
        // (`airing_refresh::refresh_for_added`). Quiet on failure; the
        // supervised task will pick it up later.
        let db = state.db.clone();
        let ids: Vec<i64> = added.iter().map(|s| s.id).collect();
        let titles = added
            .iter()
            .map(|s| s.title.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let (done, airings) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            if let Err(err) = airing_refresh::refresh_for_added(&db, &ids).await {
                logger::warn(
                    &db,
                    LogCategory::AniList,
                    &format!("Failed to stamp airings for {titles}"),
                    &err,
                )
                .await;
            }
            let _ = done.send(true);
        });
        Self {
            airings,
            turn: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Start one series' part, and hand back its metadata task.
    fn of(&self, state: &AppState, tracked: &series::Series) -> tokio::task::JoinHandle<()> {
        start_classify_scan(state, tracked);
        tokio::spawn(hydrate_metadata(
            state.clone(),
            tracked.clone(),
            self.airings.clone(),
            self.turn.clone(),
        ))
    }
}

/// One series' metadata fetch and what follows it. `turn` is held for
/// the fetch, so the series of one request go one at a time.
async fn hydrate_metadata(
    state: AppState,
    tracked: series::Series,
    mut airings: tokio::sync::watch::Receiver<bool>,
    turn: std::sync::Arc<tokio::sync::Mutex<()>>,
) {
    let db = &state.db;
    let id = tracked.id;
    let force_fallback = crate::models::config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.force_mal_fallback)
        .unwrap_or(false);
    let fetched = {
        let _turn = turn.lock().await;
        metadata_sync::refresh_series_metadata(db, &tracked, force_fallback).await
    };
    match fetched {
        Ok(detail) => {
            logger::info(
                db,
                LogCategory::AniList,
                &format!("Hydrated local metadata for {}", tracked.title),
                &format!(
                    "provider_id={}, mal_id={:?}, episodes={:?}",
                    detail.id, detail.id_mal, detail.episodes
                ),
            )
            .await;
            // After the air dates are stamped, which say exactly how
            // far the series has aired. Not waited for long: with
            // AniList throttled the stamp can take minutes, and the
            // cached detail's next episode is a bound of its own.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                airings.wait_for(|done| *done),
            )
            .await;
            // The rows the request wrote were decided from the search
            // result's card, which knows neither the count nor the air
            // dates. Now that both are cached, the episodes that came
            // with them get their rows, and the rows that were a guess
            // are decided (`monitoring::settle`). Not a rebuild, which
            // turned back an episode set by hand while this ran. A
            // fetch that failed changes nothing here, and the next pass
            // that finds the metadata cached does the same (an RSS
            // sync, the series' page, a search).
            if let Ok(Some(row)) = series::get_by_id(db, id).await {
                let _ = monitoring::ensure_series_monitoring_rows(db, &row).await;
            }
            // The relations are cached now, which is what the
            // sequel check reads.
            let mode = series::get_by_id(db, id)
                .await
                .ok()
                .flatten()
                .map(|row| row.monitor_mode_enum());
            if mode == Some(MonitorMode::FutureSeasons) {
                future_seasons::check_series(&state, id).await;
            }
        }
        Err(err) => {
            logger::warn(
                db,
                LogCategory::AniList,
                &format!("Failed to hydrate local metadata for {}", tracked.title),
                &err,
            )
            .await;
        }
    }
}

fn start_classify_scan(state: &AppState, tracked: &series::Series) {
    let id = tracked.id;
    // Issue #53: kick off a one-shot classification scan for just this
    // series. If the user's media root already has files for this show
    // (pre-existing rip, manual drop, migration from another PVR), they
    // otherwise sit as UNKNOWN until the next 6-hour `library_classify`
    // sweep. The per-series scan reuses the same enumeration + classify
    // pipeline as the periodic task, just scoped to the new id, and
    // `stamp_classification_attempted` ensures a row that classifies as
    // UNKNOWN doesn't get re-attempted on every future sweep.
    let scan_state = state.clone();
    let scan_title = tracked.title.clone();
    tokio::spawn(async move {
        let report = post_processing::scan_series_for_unclassified(&scan_state, id).await;
        // Only log when the scan actually did work: a typical add (no
        // pre-existing files) returns zeros and would just spam the
        // log with "Scanned 0 files for X" on every add.
        if report.files_scanned > 0 {
            logger::info(
                &scan_state.db,
                LogCategory::Library,
                &format!("Initial classify scan for {}", scan_title),
                &format!(
                    "files_scanned={}, classified={}, needs_review={}",
                    report.files_scanned, report.files_classified, report.files_needing_review,
                ),
            )
            .await;
        }
    });
}
