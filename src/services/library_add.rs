//! The steps that put a series into the library, shared by the Add New
//! page and the Future Seasons check. Two steps, so a caller can write
//! the monitor mode in between:
//!
//! 1. [`upsert_row`] writes the row and names its folder.
//! 2. [`start_hydration`] starts, without waiting, the metadata fetch
//!    (relations, episodes with air dates, the numbering offset), the
//!    calendar's air dates, and a classify scan of files already there.
//!
//! The metadata task reads the mode when it ends: it writes the new
//! episodes' monitor rows, settles the guessed ones, and for Future
//! Seasons runs the sequel check on the relations it cached. Until it is
//! done the row says so (`series.hydration_pending`), and the next start
//! picks up what a stop cut short ([`resume_hydration`]). A fetch no
//! provider answered is made again after a while ([`RETRY_WAITS`]).
//!
//! Until the metadata is in, the series takes no release ([`fetching`]).
//!
//! A series the Search page or a pack added is fetched the same way
//! ([`hydrate_beside_grab`]), but its download waits for nothing.

mod fetching;

use std::time::{Duration, Instant};

use tokio::sync::{Mutex, watch};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::monitoring::MonitorMode;
use crate::models::{mal_entry_titles, series};
use crate::services::{
    airing_refresh, anilist, anime_relations, future_seasons, library_link, logger, metadata_sync,
    monitoring, post_processing,
};

pub use fetching::Fetching;
#[cfg(feature = "test-support")]
pub use fetching::begin_fetch_for_tests;
use fetching::{FETCH_LIMIT, Known, what_is_known};
pub(crate) use fetching::{
    HeldGrab, awaiting_metadata, awaits_metadata, begin_fetch, read_episodes_when_known,
    takes_no_release_yet, wait_for_metadata,
};

/// How long after a failed metadata fetch of an add the next one is made. An
/// AniList throttle is over by the first, and the last ones are for an
/// outage. After them comes the 12-hour refresh.
const RETRY_WAITS: [Duration; 7] = [
    minutes(2),
    minutes(5),
    minutes(10),
    minutes(10),
    minutes(30),
    minutes(60),
    minutes(120),
];

const fn minutes(n: u64) -> Duration {
    Duration::from_secs(n * 60)
}

/// The row [`upsert_row`] wrote.
pub struct Added {
    pub id: i64,
    /// False when the entry was already in the library: the row was
    /// updated and keeps its monitor mode.
    pub created: bool,
}

/// [`series::upsert`] for an entry a provider named: every add goes through
/// here. A row held under MAL alone is promoted only when the AniList entry
/// is all of its MAL entry ([`mal_row_for_entry`]). Otherwise the entry gets
/// a row of its own, and the MAL series keeps its folder and files. It has
/// the new row's episodes under its own numbers, so that row starts on None:
/// any other mode would have a search download them again.
pub async fn upsert_series(
    db: &sqlx::SqlitePool,
    core: series::SeriesCore<'_>,
) -> Result<(i64, bool), sqlx::Error> {
    let entry_of = core.mal_id.filter(|_| core.anilist_id > 0);
    if let Some(mal) = entry_of
        && series::get_by_anilist_id(db, core.anilist_id)
            .await?
            .is_none()
    {
        mal_row_for_entry(db, core.anilist_id, mal).await?;
    }
    let (id, created) = series::upsert(db, core).await?;
    if created && let Some(mal) = entry_of {
        let on_the_entry = series::get_all_by_mal_id(db, mal).await?;
        if on_the_entry.iter().any(|row| row.anilist_id < 0) {
            series::update_monitor_mode(db, id, MonitorMode::None.as_str()).await?;
        }
    }
    Ok((id, created))
}

/// [`series::get_by_mal_id_for_entry`] for a caller about to write to the
/// row or its folder. When only a MAL-only row matches an AniList entry,
/// AniList is asked whether it split that MAL entry (Steel Ball Run's two
/// stages are both MAL 61469). The files of such a row are numbered through
/// every part, so it is not the entry, and `None` is the answer.
///
/// The split is remembered (`mal_entry_titles::mark_split`), so AniList is
/// asked once. When AniList gives no answer and nothing cached shows a
/// split, the row counts as the entry: few MAL entries are split, and a
/// second row beside the first would be the wrong answer for all others.
pub async fn mal_row_for_entry(
    db: &sqlx::SqlitePool,
    anilist_id: i64,
    mal_id: i64,
) -> Result<Option<series::Series>, sqlx::Error> {
    let Some(row) = series::get_by_mal_id_for_entry(db, anilist_id, mal_id).await? else {
        return Ok(None);
    };
    if anilist_id <= 0 || !anilist_splits(db, anilist_id, mal_id).await {
        return Ok(Some(row));
    }
    mal_entry_titles::mark_split(db, &row).await?;
    logger::warn(
        db,
        LogCategory::Library,
        &format!(
            "{} stays a MyAnimeList series. AniList splits it into several entries.",
            row.title
        ),
        &format!(
            "series_id={}, mal_id={mal_id}, anilist_id={anilist_id}. The AniList entry is a series of its own. Remove the one you do not want.",
            row.id
        ),
    )
    .await;
    Ok(None)
}

/// Whether AniList has another entry than `anilist_id` on MAL id `mal_id`.
async fn anilist_splits(db: &sqlx::SqlitePool, anilist_id: i64, mal_id: i64) -> bool {
    let named_beside = anilist::cached_anime_detail(anilist_id)
        .await
        .is_some_and(|detail| {
            detail.relations.iter().any(|r| {
                r.id > 0
                    && r.id != anilist_id
                    && r.id_mal == Some(mal_id)
                    && r.media_type != "MANGA"
            })
        });
    if named_beside || mal_entry_titles::is_split_member(db, anilist_id, Some(mal_id)).await {
        return true;
    }
    match anilist::find_anime_details_by_mal_id(mal_id).await {
        Ok(found) => found.iter().any(|d| d.id > 0 && d.id != anilist_id),
        Err(e) => {
            tracing::warn!(
                anilist_id,
                mal_id,
                error = %e,
                "AniList did not say whether it splits the MAL entry"
            );
            false
        }
    }
}

/// Write the series row. A new row gets `series::default_monitor_mode`
/// until the caller says otherwise.
pub async fn upsert_row(state: &AppState, core: series::SeriesCore<'_>) -> Result<Added, String> {
    let title = core.title.to_string();
    let detail = format!(
        "anilist_id={}, mal_id={:?}, format={}, episodes={:?}",
        core.anilist_id, core.mal_id, core.format, core.episodes
    );
    let (id, created) = upsert_series(&state.db, core)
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

/// The library row an id pair names, by [`series::upsert`]'s rule, so
/// "is it in the library" and "would an add make a new row" agree. The
/// AniList id decides; beside it a MAL id finds only the same series held
/// under MAL alone (the row an add would promote). A MAL id alone is any
/// row of that MAL entry, the oldest when AniList split it.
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
    /// A MAL id that is several AniList entries. Never guessed.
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
            // AniList's one entry keeps its id. Anything else is the MAL
            // entry (from MAL, or Kitsu by MAL id), under the MAL sentinel
            // (`metadata_sync::fetch_detail_by_mal_id`), never Kitsu's own
            // id, which would be stored as an AniList one.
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
    // MAL's data describes the MAL entry. When AniList split it and
    // another part is in the library, it can't tell the parts apart.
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
/// wait for (the Add New handler). With no provider answering, it ends
/// after about [`FETCH_LIMIT`].
pub fn start_hydration_tracked(
    state: &AppState,
    tracked: &series::Series,
) -> tokio::task::JoinHandle<()> {
    let work = Work::of_an_add(state);
    Hydration::start(&work.db, [tracked]).of(&work, tracked)
}

/// The metadata and air dates of the series a grab or its pack added. The
/// grab was read without them, so neither it nor its import is held back.
/// [`RETRY_WAITS`] and [`resume_hydration`] apply as to any add.
pub(crate) fn hydrate_beside_grab(db: &sqlx::SqlitePool, added: &[series::Series]) {
    if added.is_empty() {
        return;
    }
    let work = Work::beside_a_grab(db);
    let hydration = Hydration::start(db, added);
    for tracked in added {
        drop(hydration.of(&work, tracked));
    }
}

/// Test-only: [`start_hydration_tracked`] with `waits` for [`RETRY_WAITS`].
#[cfg(feature = "test-support")]
pub fn start_hydration_with_waits_for_tests(
    state: &AppState,
    tracked: &series::Series,
    waits: &'static [Duration],
) -> tokio::task::JoinHandle<()> {
    let work = Work::of_an_add(state);
    let mut hydration = Hydration::start(&work.db, [tracked]);
    hydration.waits = waits;
    hydration.of(&work, tracked)
}

/// [`start_hydration_tracked`] for every series one request added (a
/// Seerr request for several seasons), as `(series id, metadata task)`.
/// One air-date question for all, and metadata fetched one series after
/// another so each relation walk reuses what the one before cached
/// (started at once, seven seasons fetched one franchise seven times).
pub fn start_hydration_group(
    state: &AppState,
    added: &[series::Series],
) -> Vec<(i64, tokio::task::JoinHandle<()>)> {
    if added.is_empty() {
        return Vec::new();
    }
    let work = Work::of_an_add(state);
    let hydration = Hydration::start(&work.db, added);
    added
        .iter()
        .map(|tracked| (tracked.id, hydration.of(&work, tracked)))
        .collect()
}

/// [`start_hydration_group`] for the ones of `added` whose metadata a
/// Library Import asked for itself and did not get.
pub async fn start_missing_hydration(
    state: &AppState,
    added: &[series::Series],
    force_fallback: bool,
) {
    let mut owed = Vec::new();
    for row in added {
        let known = what_is_known(&state.db, row.id).await;
        // The setting asks for MAL's data, so there is no more to come.
        if known == Known::Nothing || known == Known::Part && !force_fallback {
            owed.push(row.clone());
        }
    }
    drop(start_hydration_group(state, &owed));
}

/// Start again the background work of the adds a stop cut short, and of the
/// ones whose metadata could not be fetched. Called once, at startup.
///
/// Nothing else does that work soon. A page view shows the provider's copy
/// of the entry or fetches one for itself, so the guessed monitor rows and
/// the unknown numbering offset would stand until the 12-hour refresh.
pub async fn resume_hydration(state: &AppState) -> Vec<(i64, tokio::task::JoinHandle<()>)> {
    let cut_short = series::with_hydration_pending(&state.db)
        .await
        .unwrap_or_default();
    if cut_short.is_empty() {
        return Vec::new();
    }
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Fetching the metadata of {} series whose add was not finished",
            cut_short.len()
        ),
        &cut_short
            .iter()
            .map(|(s, _)| s.title.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    )
    .await;
    let hydration = Hydration::start(&state.db, cut_short.iter().map(|(s, _)| s));
    cut_short
        .iter()
        .map(|(tracked, was)| {
            let work = match was {
                series::Hydration::BesideGrab => Work::beside_a_grab(&state.db),
                _ => Work::of_an_add(state),
            };
            (tracked.id, hydration.of(&work, tracked))
        })
        .collect()
}

/// What an add's background work goes by.
#[derive(Clone)]
struct Work {
    db: sqlx::SqlitePool,
    /// `None` for a series a grab added: no release waits for its metadata,
    /// it has no folder of its own to scan, and no mode a person chose.
    state: Option<AppState>,
}

impl Work {
    fn of_an_add(state: &AppState) -> Self {
        Self {
            db: state.db.clone(),
            state: Some(state.clone()),
        }
    }

    fn beside_a_grab(db: &sqlx::SqlitePool) -> Self {
        Self {
            db: db.clone(),
            state: None,
        }
    }

    /// Hold the series' releases back until the fetch is done.
    fn hold(&self, id: i64) -> Option<Fetching> {
        self.state.as_ref().map(|_| begin_fetch(&self.db, id))
    }

    fn pending(&self) -> series::Hydration {
        match self.state {
            Some(_) => series::Hydration::Awaited,
            None => series::Hydration::BesideGrab,
        }
    }
}

/// What the series of one add share.
struct Hydration {
    /// True once their air dates are stamped, or could not be.
    airings: watch::Receiver<bool>,
    /// Held by the series whose metadata is being fetched.
    turn: std::sync::Arc<Mutex<()>>,
    waits: &'static [Duration],
}

impl Hydration {
    fn start<'a>(
        db: &sqlx::SqlitePool,
        added: impl IntoIterator<Item = &'a series::Series>,
    ) -> Self {
        // Now, so the calendar shows them before the next 12h
        // `airing_refresh` tick, which also covers a failure.
        let db = db.clone();
        let (ids, titles): (Vec<i64>, Vec<String>) =
            added.into_iter().map(|s| (s.id, s.title.clone())).unzip();
        let titles = titles.join(", ");
        let (done, airings) = watch::channel(false);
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
            turn: std::sync::Arc::new(Mutex::new(())),
            waits: &RETRY_WAITS,
        }
    }

    /// Start one series' part, and hand back its metadata task.
    fn of(&self, work: &Work, tracked: &series::Series) -> tokio::task::JoinHandle<()> {
        let (hydrated, metadata_in) = tokio::sync::oneshot::channel();
        if let Some(state) = &work.state {
            start_classify_scan(state, tracked, metadata_in);
        }
        let work = work.clone();
        let tracked = tracked.clone();
        let airings = self.airings.clone();
        let turn = self.turn.clone();
        let mut waits = self.waits;
        // Now, not in the task: the add's answer is a grab's cue.
        let fetching = work.hold(tracked.id);
        let held_until = Instant::now() + FETCH_LIMIT;
        tokio::spawn(async move {
            let id = tracked.id;
            let mut known =
                hydrate_metadata(&work, &tracked, airings.clone(), &turn, fetching).await;
            // What follows an add (its search) waits for as long as the
            // series is held back.
            while known == Known::Nothing
                && let [wait, later @ ..] = waits
                && Instant::now() + *wait < held_until
            {
                waits = later;
                known = try_again(&work, id, *wait, airings.clone()).await;
            }
            let _ = hydrated.send(());
            if known != Known::All {
                tokio::spawn(async move {
                    for wait in waits {
                        if try_again(&work, id, *wait, airings.clone()).await == Known::All {
                            break;
                        }
                    }
                });
            }
        })
    }
}

/// Fetch the metadata of an added series again, `wait` from now and not
/// before AniList's cooldown is over. Answers what is known after it. A
/// series that was removed meanwhile has nothing left to fetch.
async fn try_again(work: &Work, id: i64, wait: Duration, airings: watch::Receiver<bool>) -> Known {
    /// One at a time over all adds: when AniList still throttles, the first
    /// finds out and the others make no request.
    static TURN: Mutex<()> = Mutex::const_new(());

    tokio::time::sleep(wait).await;
    while let Some(left) = anilist::anilist_cooldown_left() {
        tokio::time::sleep(left).await;
    }
    // Before `Work::hold`: a series in line is not held back for it.
    let _turn = TURN.lock().await;
    let Ok(Some(row)) = series::get_by_id(&work.db, id).await else {
        return Known::All;
    };
    // A refresh got it meanwhile, from the series page or the sweep.
    if what_is_known(&work.db, id).await == Known::All {
        settle_from_metadata(work, id, airings).await;
        return Known::All;
    }
    let fetching = work.hold(id);
    hydrate_metadata(work, &row, airings, &Mutex::new(()), fetching).await
}

/// One series' metadata fetch and what follows it. Answers what is known of
/// the series then. `turn` is held for the fetch, so the series of one
/// request go one at a time, and `fetching` until what the fetch says is
/// stored. A series that was here before, with its metadata, is let go at
/// once.
async fn hydrate_metadata(
    work: &Work,
    tracked: &series::Series,
    airings: watch::Receiver<bool>,
    turn: &Mutex<()>,
    mut fetching: Option<Fetching>,
) -> Known {
    let db = &work.db;
    let id = tracked.id;
    if what_is_known(db, id).await == Known::All
        && let Some(fetching) = fetching.take()
    {
        fetching.done().await;
    }
    // Until all of this is done, a stop must not lose it.
    let _ = series::set_hydration(db, id, work.pending()).await;
    let force_fallback = crate::models::config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.force_mal_fallback)
        .unwrap_or(false);
    let fetched = {
        let _turn = turn.lock().await;
        metadata_sync::refresh_series_metadata(db, tracked, force_fallback).await
    };
    let known = match what_is_known(db, id).await {
        // The setting asks for MAL's data, so there is no more to come.
        Known::Part if force_fallback => Known::All,
        known => known,
    };
    if known == Known::Nothing {
        store_known_start(db, tracked.anilist_id, tracked.mal_id, id).await;
    }
    if let Some(fetching) = fetching {
        fetching.done().await;
    }
    let failure = match fetched {
        Ok(detail) if known != Known::Nothing => {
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
            settle_from_metadata(work, id, airings).await;
            return known;
        }
        Ok(_) => "No provider answered with the series' own entry".to_string(),
        Err(err) => err,
    };
    logger::warn(
        db,
        LogCategory::AniList,
        &format!("Failed to hydrate local metadata for {}", tracked.title),
        &failure,
    )
    .await;
    known
}

/// What waited for the series' metadata, now that it is cached.
async fn settle_from_metadata(work: &Work, id: i64, mut airings: watch::Receiver<bool>) {
    let db = &work.db;
    // After the air dates, which say how far it has aired. Not
    // waited for long: throttled, that can take minutes, and the
    // cached detail's next episode is a bound of its own.
    let _ = tokio::time::timeout(Duration::from_secs(30), airings.wait_for(|done| *done)).await;
    // The request's rows were guessed from a search card with
    // no count or air dates. Settle them now (`monitoring::settle`),
    // not rebuild: a rebuild would undo an episode set by hand
    // meanwhile. After a failed fetch, the next pass that finds
    // the metadata cached does it.
    if let Ok(Some(row)) = series::get_by_id(db, id).await {
        let _ = monitoring::ensure_series_monitoring_rows(db, &row).await;
    }
    // The sequel check reads the relations just cached.
    let mode = series::get_by_id(db, id)
        .await
        .ok()
        .flatten()
        .map(|row| row.monitor_mode_enum());
    if mode == Some(MonitorMode::FutureSeasons)
        && let Some(state) = &work.state
    {
        future_seasons::check_series(state, id).await;
    }
    let _ = series::set_hydration(db, id, series::Hydration::Done).await;
}

/// Store what the rules and the TVDB mappings alone say of where a row just
/// added starts, for one whose metadata is not in: a grab's episode list is
/// written before that, and a download can be done first. `S04E37` is the
/// third part's episode 13, and no episode of it before this. The metadata
/// refresh stores the whole of it.
pub(crate) async fn store_known_start(
    db: &sqlx::SqlitePool,
    anilist_id: i64,
    mal_id: Option<i64>,
    series_id: i64,
) {
    let Ok(Some(row)) = series::get_by_id(db, series_id).await else {
        return;
    };
    // A row that was here before the add knows more.
    if row.cumulative_prior_episodes != 0 {
        return;
    }
    let Some((offset, source)) =
        anime_relations::cumulative_prior_episodes(db, anilist_id, mal_id).await
    else {
        return;
    };
    let tag_season = source.tag_season_to_store(&row, anilist_id, offset).await;
    if offset == 0 && tag_season.is_none() {
        return;
    }
    let decided = matches!(source, anime_relations::OffsetSource::Rule(_));
    if let Err(e) = series::update_cumulative_prior_episodes(
        db,
        series_id,
        offset,
        source.stored(),
        tag_season,
        decided,
    )
    .await
    {
        tracing::warn!(
            series_id,
            "failed to store where an added series starts: {e}"
        );
    }
}

/// `metadata_in` ends once the series' metadata task has: a file whose
/// season nothing says before that is looked at then.
fn start_classify_scan(
    state: &AppState,
    tracked: &series::Series,
    metadata_in: tokio::sync::oneshot::Receiver<()>,
) {
    let id = tracked.id;
    // Classify files already in the folder now, instead of leaving them
    // UNKNOWN until the 6-hour `library_classify` sweep.
    let scan_state = state.clone();
    let scan_title = tracked.title.clone();
    tokio::spawn(async move {
        let report = post_processing::scan_series_for_unclassified(&scan_state, id).await;
        // Most adds find no files: don't log zeros.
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
        if report.files_undecided > 0 && metadata_in.await.is_ok() {
            post_processing::scan_series_for_unclassified(&scan_state, id).await;
        }
    });
}
