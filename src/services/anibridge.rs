use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};
use tokio::sync::{Mutex, RwLock};

use crate::process_wide::ProcessWide;
use crate::services::numbering::TagSeason;

mod season_request;
pub use season_request::{
    AskedEpisodes, EpisodePart, RequestedEntry, RequestedSeasons, SeasonNumbers,
    entries_of_seasons, season_numbers,
};

/// The zstd copy of the JSON (1.7 MB against 9.4 MB; it changes almost
/// daily). `v3` is the schema `parse_bytes` reads.
const MAPPINGS_URL_DEFAULT: &str = crate::services::provider_address(
    "https://github.com/anibridge/anibridge-mappings/releases/download/v3/mappings.json.zst",
);

/// The download URL, overridable by `RYOKAN_ANIBRIDGE_MAPPINGS_URL`.
/// Re-read on every call so tests can flip it per fixture.
fn mappings_url() -> String {
    std::env::var("RYOKAN_ANIBRIDGE_MAPPINGS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| MAPPINGS_URL_DEFAULT.to_string())
}

/// How long the disk copy counts as fresh, and the `anibridge_refresh`
/// task's interval. One constant, so the two can't disagree.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const CACHE_TTL: Duration = REFRESH_INTERVAL;

#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Absolute path of the disk copy: `<data dir>/cache/anibridge/mappings.json`,
/// or under `RYOKAN_ANIBRIDGE_CACHE_DIR`. Absolute so the working directory
/// can't change which file it is. An unwritable directory means every
/// restart downloads again.
fn cache_file_path() -> PathBuf {
    let base = crate::services::paths::override_or_data_path(
        "RYOKAN_ANIBRIDGE_CACHE_DIR",
        "cache/anibridge",
    )
    .join("mappings.json");
    std::path::absolute(&base).unwrap_or(base)
}

/// The disk copy, if younger than `CACHE_TTL`.
fn read_fresh_disk_cache() -> Option<Vec<u8>> {
    let path = cache_file_path();
    let meta = std::fs::metadata(&path).ok()?;
    let mtime = meta.modified().ok()?;
    let age = SystemTime::now().duration_since(mtime).ok()?;
    if age > CACHE_TTL {
        return None;
    }
    std::fs::read(&path).ok()
}

/// Write the disk copy through a `.tmp` sibling and a rename, so a crash
/// can't leave a truncated file.
fn write_disk_cache(bytes: &[u8]) -> Result<(), String> {
    let path = cache_file_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create anibridge cache dir failed: {}", e))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("write anibridge cache tmp failed: {}", e))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("rename anibridge cache tmp failed: {}", e))?;
    Ok(())
}

/// The upstream `ETag` / `Last-Modified` beside the disk copy, for a
/// conditional GET that skips the download when nothing changed.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
struct DiskCacheMeta {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
}

fn meta_file_path() -> PathBuf {
    cache_file_path().with_extension("meta.json")
}

fn read_disk_cache_meta() -> Option<DiskCacheMeta> {
    let bytes = std::fs::read(meta_file_path()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_disk_cache_meta(meta: &DiskCacheMeta) -> Result<(), String> {
    let path = meta_file_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create anibridge meta dir failed: {}", e))?;
    }
    let json =
        serde_json::to_vec(meta).map_err(|e| format!("serialize anibridge meta failed: {}", e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|e| format!("write anibridge meta tmp failed: {}", e))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename anibridge meta tmp failed: {}", e))?;
    Ok(())
}

/// Restart the disk copy's freshness window after a 304.
fn touch_disk_cache() -> Result<(), String> {
    let f = std::fs::File::open(cache_file_path())
        .map_err(|e| format!("open anibridge cache for touch failed: {}", e))?;
    f.set_modified(SystemTime::now())
        .map_err(|e| format!("set_modified anibridge cache failed: {}", e))?;
    Ok(())
}

/// The disk copy whatever its age.
fn read_disk_cache_unconditional() -> Option<Vec<u8>> {
    std::fs::read(cache_file_path()).ok()
}

/// The loaded mappings. Downloads are serialized by `DOWNLOAD_LOCK`.
static CACHE: ProcessWide<RwLock<Option<CacheState>>> = ProcessWide::new(|| RwLock::new(None));

/// Set by a process that loads the mappings ([`expect_mappings`]). There,
/// tables not in yet mean "unknown", not "unmapped"
/// ([`tvdb_placements_if_loaded`]). A process that never loads them (a
/// test, a one-shot command) has none to wait for.
static EXPECTED: ProcessWide<std::sync::atomic::AtomicBool> = ProcessWide::new(Default::default);

/// Say that this process loads the mappings. Called before the load and
/// the background tasks start.
pub fn expect_mappings() {
    EXPECTED.store(true, std::sync::atomic::Ordering::Relaxed);
}
static DOWNLOAD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// When the last download failed, cleared by the next success. With no
/// usable copy every shim request calls `ensure_loaded`; this keeps that to
/// one attempt a minute.
static LAST_FAILED_DOWNLOAD: ProcessWide<std::sync::Mutex<Option<std::time::Instant>>> =
    ProcessWide::new(Default::default);
const DOWNLOAD_RETRY_AFTER: Duration = Duration::from_secs(60);

fn download_failed_recently() -> bool {
    LAST_FAILED_DOWNLOAD
        .lock()
        .unwrap()
        .is_some_and(|at| at.elapsed() < DOWNLOAD_RETRY_AFTER)
}

fn note_download(succeeded: bool) {
    *LAST_FAILED_DOWNLOAD.lock().unwrap() = (!succeeded).then(std::time::Instant::now);
}

// Timeouts matter: the download runs under DOWNLOAD_LOCK, which every
// shim request and sync waits on while the cache is cold.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .build()
        .expect("anibridge HTTP client")
});

struct CacheState {
    data: MappingCache,
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub struct AnimeIds {
    pub anilist_id: Option<i64>,
    pub mal_id: Option<i64>,
}

#[derive(Debug, Default)]
#[cfg_attr(test, derive(PartialEq))]
struct MappingCache {
    /// (TMDB show ID, season) → entries. Season 0 is the show's Specials.
    tmdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>>,
    /// TMDB movie ID → the entries that are that film ([`settle_films`]),
    /// lowest AniList id first. TMDB numbers
    /// movies and shows separately (`tmdb_movie:128` is Princess Mononoke,
    /// `tmdb_show:128` some series), so this is its own table and the
    /// Radarr shim's only one.
    tmdb_movie_to_anime: HashMap<i64, Vec<AnimeIds>>,
    /// AniList ID → TMDB movie ID: one the entry's own record names, the
    /// lowest of several.
    anilist_to_tmdb_movie: HashMap<i64, i64>,
    /// MAL ID → TMDB movie ID, the same for MAL-only rows.
    mal_to_tmdb_movie: HashMap<i64, i64>,
    /// (TVDB show ID, season) → entries. Season 0 is Specials.
    tvdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>>,
    anilist_to_tmdb: HashMap<i64, i64>,
    mal_to_tmdb: HashMap<i64, i64>,
    /// MAL ID → AniList ID ([`IdPairs`]). Lets the watch-list sync file a
    /// MAL list entry under its AniList id rather than the negative MAL
    /// sentinel.
    mal_to_anilist: HashMap<i64, i64>,
    /// Episode-level TMDB season ↔ AniList spans, composed at load time
    /// from the entries' range maps.
    tmdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>>,
    /// The same for TVDB's seasons, which is how Sonarr numbers a library.
    /// The spans' `tmdb_*` fields hold TVDB's numbers.
    tvdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>>,
    /// AniList ID → (TVDB show ID, TVDB season): what the Sonarr shim
    /// reports as a series' `tvdbId`. Seerr resolves every series the
    /// shim lists by TVDB id, so a TMDB id there named another show.
    anilist_to_tvdb: HashMap<i64, (i64, i32)>,
    /// MAL ID → (TVDB show ID, TVDB season), the same for MAL-only rows.
    mal_to_tvdb: HashMap<i64, (i64, i32)>,
    /// AniList ID → every TVDB season the entry sits in, with where its
    /// episodes fall there when the mappings say (`services::identify`
    /// reads a release's `S06E04` through it).
    anilist_tvdb_placements: HashMap<i64, Vec<TvdbPlacement>>,
    /// AniDB anime ID → every AniList entry paired with it, ascending.
    /// AniDB and AniList split shows differently, so it is a set.
    anidb_to_anilist: HashMap<i64, Vec<i64>>,
    /// AniList ID → the episode count AniList gives an entry whose
    /// episode 0 it counts ([`CacheBuilder::leave_out_episode_zero`]).
    counted_with_zero: HashMap<i64, i32>,
    /// Which seasons of a show hold which episodes of an entry, on TMDB
    /// and TVDB: what a request for a season is answered from.
    seasons: season_request::SeasonIndex,
}

/// Where an AniList entry sits on TVDB: show, season, and the offset
/// from the entry's episode numbers to the season's (`episode_offset`
/// 1: AniList episode 1 is `s06e02`). `last` is the last of the season's
/// episodes it holds, `None` when the mappings don't know its end. Both are
/// `None` when they name the season without a usable episode range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TvdbPlacement {
    pub tvdb_id: i64,
    pub season: i32,
    pub episode_offset: Option<i32>,
    pub last: Option<i32>,
}

/// Record `tvdb` for `id`, keeping the first one seen unless that one
/// was season 0 and this one is a numbered season. Season 0 is the
/// show's Specials: an OVA or a minis entry listed only there stays
/// season 0, while a TV entry the mappings also list under Specials (an
/// episode 0, a recap) is the numbered season it airs in.
fn note_tvdb(map: &mut HashMap<i64, (i64, i32)>, id: i64, tvdb: (i64, i32)) {
    match map.get(&id) {
        Some(&(_, season)) if season != 0 || tvdb.1 == 0 => {}
        _ => {
            map.insert(id, tvdb);
        }
    }
}

/// One contiguous run of a TMDB season's episodes and where they live
/// on AniList: TMDB `s<season>` episodes `tmdb_start..=tmdb_end` are
/// AniList entry `anilist_id` episodes `anilist_start..` (same length).
/// A TMDB season that AniList lists as two entries (split cours) has
/// two spans; an AniList entry that TMDB splits across seasons appears
/// under each season with the matching `anilist_start` offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeSpan {
    pub tmdb_start: i32,
    pub tmdb_end: i32,
    pub anilist_id: i64,
    pub anilist_start: i32,
}

impl EpisodeSpan {
    /// Whether the mappings give the run no end (`"41-"`) and no other
    /// entry's follows it.
    pub fn is_open(&self) -> bool {
        self.tmdb_end - self.tmdb_start > 10_000
    }

    /// AniList episode for TMDB episode `ep`, when this span covers it.
    pub fn anilist_episode(&self, ep: i32) -> Option<i32> {
        (self.tmdb_start..=self.tmdb_end)
            .contains(&ep)
            .then(|| self.anilist_start + (ep - self.tmdb_start))
    }
}

/// [`ensure_loaded`] for a caller that must not go on without the
/// mappings: `Err` is a ready 503 for the shims. Without the tables every
/// external id reads as "unmapped", and an add would fall through to a
/// title search and add whatever AniList lists first.
pub async fn require_loaded() -> Result<(), (axum::http::StatusCode, String)> {
    if ensure_loaded().await {
        return Ok(());
    }
    Err((
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "The TVDB / TMDB id mappings could not be loaded, so this id cannot be resolved yet. Try again shortly."
            .to_string(),
    ))
}

/// Load the mappings if they aren't, and say whether they are. In order:
/// memory, the disk copy if within `CACHE_TTL`, a download (saved to
/// disk), the disk copy whatever its age. After a failed download,
/// answers `false` without trying again for `DOWNLOAD_RETRY_AFTER`.
pub async fn ensure_loaded() -> bool {
    {
        let cache = CACHE.read().await;
        if cache.is_some() {
            return true;
        }
    }

    let _guard = DOWNLOAD_LOCK.lock().await;

    // Another caller may have loaded it meanwhile.
    {
        let cache = CACHE.read().await;
        if cache.is_some() {
            return true;
        }
    }

    if download_failed_recently() {
        return false;
    }

    let disk_bytes = tokio::task::spawn_blocking(read_fresh_disk_cache)
        .await
        .ok()
        .flatten();
    let mut disk_copy_unusable = false;
    if let Some(bytes) = disk_bytes {
        match parse_off_runtime(bytes).await {
            Ok(data) => {
                tracing::info!("Loaded anibridge mappings from disk cache");
                let mut w = CACHE.write().await;
                *w = Some(CacheState { data });
                return true;
            }
            Err(e) => {
                tracing::warn!("Anibridge disk cache unusable, re-downloading: {}", e);
                disk_copy_unusable = true;
            }
        }
    }

    match download_parse_and_persist(false).await {
        Ok(Download::Fresh(data)) => {
            note_download(true);
            let mut w = CACHE.write().await;
            *w = Some(CacheState { data: *data });
            return true;
        }
        // Returned only when tables are loaded, which they aren't here.
        Ok(Download::Unchanged) => {}
        Err(e) => {
            tracing::error!("Failed to load anibridge mappings: {}", e);
            note_download(false);
        }
    }

    // A stale copy beats none. Its mtime stays old, so the next start
    // still tries the download first.
    if !disk_copy_unusable && let Some(data) = load_stale_disk_copy().await {
        let mut w = CACHE.write().await;
        *w = Some(CacheState { data });
        return true;
    }
    false
}

/// Wait for the mappings in a process that loads them ([`expect_mappings`]).
/// For work that starts with the process and stores what it reads through
/// them: tables not in yet correct nothing, and look the same as tables with
/// nothing to correct. A load that fails is not waited for again.
pub async fn wait_if_expected() {
    if EXPECTED.load(std::sync::atomic::Ordering::Relaxed) {
        ensure_loaded().await;
    }
}

/// Parse on a blocking thread: about 0.3 s of CPU on the real file.
async fn parse_off_runtime(bytes: Vec<u8>) -> Result<MappingCache, String> {
    tokio::task::spawn_blocking(move || parse_bytes(&bytes))
        .await
        .map_err(|e| format!("Mappings parse join failed: {e}"))?
}

/// The disk copy whatever its age, for when the download failed.
async fn load_stale_disk_copy() -> Option<MappingCache> {
    let (age, parsed) = tokio::task::spawn_blocking(|| {
        let age = std::fs::metadata(cache_file_path())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
            .unwrap_or_default();
        let bytes = read_disk_cache_unconditional()?;
        Some((age, parse_bytes(&bytes)))
    })
    .await
    .ok()
    .flatten()?;
    match parsed {
        Ok(data) => {
            let hours = age.as_secs() / 3600;
            let age = if hours >= 48 {
                format!("{} days", hours / 24)
            } else {
                format!("{hours} hours")
            };
            tracing::warn!(
                "Loaded anibridge mappings from a disk copy {age} old, since the download failed"
            );
            Some(data)
        }
        Err(e) => {
            tracing::warn!("Anibridge disk copy unusable: {}", e);
            None
        }
    }
}

/// Download the mappings again (conditionally), ignoring the disk TTL and
/// the failure backoff. A 304 keeps the tables already loaded.
pub async fn reload() -> bool {
    let _guard = DOWNLOAD_LOCK.lock().await;
    let tables_loaded = CACHE.read().await.is_some();
    match download_parse_and_persist(tables_loaded).await {
        Ok(Download::Fresh(data)) => {
            note_download(true);
            let mut w = CACHE.write().await;
            *w = Some(CacheState { data: *data });
            true
        }
        Ok(Download::Unchanged) => {
            note_download(true);
            true
        }
        Err(e) => {
            tracing::error!("Failed to reload anibridge mappings: {}", e);
            note_download(false);
            false
        }
    }
}

/// Entries by TMDB movie ID, lowest AniList id first: the Radarr
/// shim's lookup. Never looked up among the shows, whose ids are another
/// numbering.
pub async fn lookup_by_tmdb_movie(tmdb_id: i64) -> Vec<AnimeIds> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.tmdb_movie_to_anime.get(&tmdb_id).cloned())
        .unwrap_or_default()
}

/// Entries by TVDB show ID, for one season or (`None`) all of them.
pub async fn lookup_by_tvdb(tvdb_id: i64, season: Option<i32>) -> Vec<AnimeIds> {
    let cache = CACHE.read().await;
    let c = match cache.as_ref() {
        Some(c) => c,
        None => return Vec::new(),
    };
    lookup_show(&c.data.tvdb_to_anime, tvdb_id, season)
}

/// One season's entries, or every season's (deduplicated). A season the
/// mappings lack has none: never fall back to season 0, which is the
/// show's Specials.
fn lookup_show(
    map: &HashMap<(i64, i32), Vec<AnimeIds>>,
    show_id: i64,
    season: Option<i32>,
) -> Vec<AnimeIds> {
    if let Some(s) = season {
        return map.get(&(show_id, s)).cloned().unwrap_or_default();
    }
    let mut result = Vec::new();
    for ((id, _), entries) in map {
        if *id == show_id {
            for e in entries {
                if let Some(al) = e.anilist_id
                    && result.iter().any(|r: &AnimeIds| r.anilist_id == Some(al))
                {
                    continue;
                }
                result.push(e.clone());
            }
        }
    }
    result
}

/// Every `(season, entry)` of a TVDB show, by season.
pub async fn lookup_tvdb_seasons(tvdb_id: i64) -> Vec<(i32, AnimeIds)> {
    let cache = CACHE.read().await;
    let c = match cache.as_ref() {
        Some(c) => c,
        None => return Vec::new(),
    };
    lookup_show_seasons(&c.data.tvdb_to_anime, tvdb_id)
}

/// [`lookup_tvdb_seasons`] for a TMDB show.
pub async fn lookup_tmdb_seasons(tmdb_id: i64) -> Vec<(i32, AnimeIds)> {
    let cache = CACHE.read().await;
    let c = match cache.as_ref() {
        Some(c) => c,
        None => return Vec::new(),
    };
    lookup_show_seasons(&c.data.tmdb_to_anime, tmdb_id)
}

/// Episode spans for one TMDB season, ordered by `tmdb_start`. Empty
/// when the show or season isn't in the mappings.
pub async fn tmdb_episode_spans(tmdb_id: i64, season: i32) -> Vec<EpisodeSpan> {
    let cache = CACHE.read().await;
    let c = match cache.as_ref() {
        Some(c) => c,
        None => return Vec::new(),
    };
    c.data
        .tmdb_episode_spans
        .get(&(tmdb_id, season))
        .cloned()
        .unwrap_or_default()
}

/// [`tmdb_episode_spans`] for one TVDB season.
pub async fn tvdb_episode_spans(tvdb_id: i64, season: i32) -> Vec<EpisodeSpan> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.tvdb_episode_spans.get(&(tvdb_id, season)).cloned())
        .unwrap_or_default()
}

/// Every TVDB season an AniList entry sits in, with its episode offset
/// there when known. Empty when the entry isn't in the mappings.
pub async fn tvdb_placements(anilist_id: i64) -> Vec<TvdbPlacement> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.anilist_tvdb_placements.get(&anilist_id).cloned())
        .unwrap_or_default()
}

/// [`tvdb_placements`] for a caller that must tell "not in the mappings"
/// from "not loaded yet": `None` in a process that loads them until they
/// are in. `services::own_season` reads a file's season by it, where an
/// empty list would misread a sequel's `S02E05`.
pub async fn tvdb_placements_if_loaded(anilist_id: i64) -> Option<Vec<TvdbPlacement>> {
    let cache = CACHE.read().await;
    placements_if_loaded(
        cache.as_ref().map(|c| &c.data),
        EXPECTED.load(std::sync::atomic::Ordering::Relaxed),
        anilist_id,
    )
}

fn placements_if_loaded(
    loaded: Option<&MappingCache>,
    expected: bool,
    anilist_id: i64,
) -> Option<Vec<TvdbPlacement>> {
    match loaded {
        Some(data) => Some(
            data.anilist_tvdb_placements
                .get(&anilist_id)
                .cloned()
                .unwrap_or_default(),
        ),
        None if expected => None,
        None => Some(Vec::new()),
    }
}

/// The TVDB season the mappings place `anilist_id` `offset` episodes into
/// (AniList episode 1 is that season's episode `offset + 1`). `Some(None)`
/// when there is none, `None` when the mappings aren't loaded. Season 0
/// never counts. The split-offset check in
/// `anime_relations::cumulative_prior_episodes` needs it to agree.
pub async fn season_at_offset(anilist_id: i64, offset: i32) -> Option<Option<i32>> {
    let cache = CACHE.read().await;
    let data = &cache.as_ref()?.data;
    Some(
        data.anilist_tvdb_placements
            .get(&anilist_id)
            .and_then(|list| {
                list.iter()
                    .find(|p| p.season > 0 && p.episode_offset == Some(offset))
            })
            .map(|p| p.season),
    )
}

/// The TVDB season `anilist_id` starts part-way into: the one the mappings
/// place it `offset` episodes into, else the only one they place it in.
/// `Some(None)` when that is the season's own start, or with several to
/// choose from. `None` when the mappings aren't loaded.
pub async fn tag_season(anilist_id: i64, offset: i32) -> Option<Option<TagSeason>> {
    let cache = CACHE.read().await;
    let data = &cache.as_ref()?.data;
    let placed: Vec<TvdbPlacement> = data
        .anilist_tvdb_placements
        .get(&anilist_id)
        .into_iter()
        .flatten()
        .filter(|p| p.season > 0)
        .copied()
        .collect();
    let at_the_offset = placed.iter().find(|p| p.episode_offset == Some(offset));
    let only = match placed.as_slice() {
        [only] => Some(only),
        _ => None,
    };
    Some(at_the_offset.or(only).and_then(|p| {
        Some(TagSeason {
            season: p.season,
            prior: p.episode_offset.filter(|prior| *prior > 0)?,
        })
    }))
}

/// The entries whose episode 0 AniList counts, each with that count: one
/// more than the numbers its releases, MAL and TVDB give it. Empty while
/// the mappings are not loaded.
pub async fn counted_with_zero() -> HashMap<i64, i32> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .map(|c| c.data.counted_with_zero.clone())
        .unwrap_or_default()
}

/// The AniList entries the mappings pair AniDB anime `aid` with,
/// ascending; empty when none or the mappings are not loaded.
pub async fn anilist_ids_for_anidb(aid: i64) -> Vec<i64> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.anidb_to_anilist.get(&aid).cloned())
        .unwrap_or_default()
}

/// `(anilist_id, anilist_episode)` for TMDB episode `ep` of a season,
/// given that season's spans. `None` when no span covers it.
pub fn map_tmdb_episode(spans: &[EpisodeSpan], ep: i32) -> Option<(i64, i32)> {
    spans
        .iter()
        .find_map(|s| s.anilist_episode(ep).map(|al_ep| (s.anilist_id, al_ep)))
}

/// Where TMDB files an AniList entry's episodes ([`tmdb_place`]). Ryokan
/// files each entry as a show of its own from `S01E01`; a media server
/// that asks TMDB goes by TMDB's numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmdbPlace {
    /// The TMDB show's id.
    pub show: i64,
    /// The entry's runs of episodes in that show, with their season.
    runs: Vec<(i32, EpisodeSpan)>,
}

impl TmdbPlace {
    /// The entry's episode `ep` as TMDB's `(season, episode)`, season 0
    /// being the specials. `None` when the mappings don't say, or name two
    /// numbers for it in one season.
    ///
    /// The mappings name two places for many sequels, one of them not
    /// TMDB's: a run among the specials beside the regular season's
    /// (Frieren Season 2), or a later season beside the earlier one TMDB
    /// counts on in (My Dress-Up Darling Season 2). Checked against Plex,
    /// which asks TMDB: a regular season beats the specials, and the
    /// earlier season a later one. Two numbers in one season stay
    /// unplaced (Monogatari Series: Second Season's recaps).
    pub fn episode(&self, ep: i32) -> Option<(i32, i32)> {
        let mut places: Vec<(i32, i32)> = self
            .runs
            .iter()
            .filter_map(|(season, run)| {
                let at = ep.checked_sub(run.anilist_start).filter(|at| *at >= 0)?;
                let there = run.tmdb_start.checked_add(at)?;
                (there <= run.tmdb_end).then_some((*season, there))
            })
            .collect();
        places.sort_unstable();
        places.dedup();
        if places.iter().any(|(season, _)| *season > 0) {
            places.retain(|(season, _)| *season > 0);
        }
        let first = *places.first()?;
        let in_its_season = places
            .iter()
            .filter(|(season, _)| *season == first.0)
            .count();
        (in_its_season == 1).then_some(first)
    }

    /// Whether each of the entry's episodes up to `last` has the same
    /// number in TMDB's season 1, so `S01E05` means one episode to both.
    pub fn numbers_agree(&self, last: i32) -> bool {
        last > 0 && (1..=last).all(|ep| self.episode(ep) == Some((1, ep)))
    }
}

/// Where TMDB files the episodes of an AniList entry, or of a MAL-only
/// one (`anilist_id` at or below 0). `Some(None)` when the mappings
/// place it in no TMDB show, a film's movie id included. `None` when
/// they are not loaded, so a caller can tell "no" from "can't say yet".
pub async fn tmdb_place(
    anilist_id: i64,
    mal_id: impl Into<Option<i64>>,
) -> Option<Option<TmdbPlace>> {
    let mal_id = mal_id.into().filter(|m| *m > 0);
    let show = resolve_tmdb_id(anilist_id, mal_id).await;
    let cache = CACHE.read().await;
    let data = &cache.as_ref()?.data;
    let entry = if anilist_id > 0 {
        anilist_id
    } else {
        match mal_id.and_then(|m| data.mal_to_anilist.get(&m)) {
            Some(id) => *id,
            None => return Some(None),
        }
    };
    let mut runs: Vec<(i32, EpisodeSpan)> = data
        .tmdb_episode_spans
        .iter()
        .filter(|((id, _), _)| *id == show)
        .flat_map(|((_, season), spans)| spans.iter().map(|span| (*season, span.clone())))
        .filter(|(_, span)| span.anilist_id == entry)
        .collect();
    runs.sort_by_key(|(season, span)| (*season, span.tmdb_start));
    Some((show > 0 && !runs.is_empty()).then_some(TmdbPlace { show, runs }))
}

fn lookup_show_seasons(
    map: &HashMap<(i64, i32), Vec<AnimeIds>>,
    show_id: i64,
) -> Vec<(i32, AnimeIds)> {
    let mut result = Vec::new();
    for (&(id, season), entries) in map {
        if id == show_id {
            for e in entries {
                result.push((season, e.clone()));
            }
        }
    }
    result.sort_by_key(|(s, _)| *s);
    result
}

pub async fn lookup_tmdb_by_anilist(anilist_id: i64) -> Option<i64> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.anilist_to_tmdb.get(&anilist_id))
        .copied()
}

/// The TVDB show and season an AniList or MAL entry belongs to, from
/// the mappings. `None` when neither id names a TVDB show.
pub async fn resolve_tvdb(anilist_id: i64, mal_id: impl Into<Option<i64>>) -> Option<(i64, i32)> {
    let cache = CACHE.read().await;
    let data = &cache.as_ref()?.data;
    (anilist_id > 0)
        .then(|| data.anilist_to_tvdb.get(&anilist_id))
        .flatten()
        .or_else(|| {
            mal_id
                .into()
                .filter(|m| *m > 0 && mal_speaks_for(data, anilist_id, *m))
                .and_then(|m| data.mal_to_tvdb.get(&m))
        })
        .copied()
}

/// Whether the mappings' MAL-keyed answer can stand in for `anilist_id`:
/// always for a MAL-only entry, and for an AniList entry unless the
/// mappings tie the MAL id to another AniList entry (a split MAL entry,
/// whose mapping is the sibling's).
fn mal_speaks_for(data: &MappingCache, anilist_id: i64, mal_id: i64) -> bool {
    anilist_id <= 0
        || data
            .mal_to_anilist
            .get(&mal_id)
            .is_none_or(|mapped| *mapped == anilist_id)
}

pub async fn lookup_anilist_by_mal(mal_id: i64) -> Option<i64> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.mal_to_anilist.get(&mal_id))
        .copied()
}

/// Test-only: replace the cache with MAL→AniList pairs and nothing else.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_mal_to_anilist_for_tests(pairs: &[(i64, i64)]) {
    let mut mal_to_anilist = HashMap::new();
    for &(mal, al) in pairs {
        mal_to_anilist.insert(mal, al);
    }
    let data = MappingCache {
        tmdb_to_anime: HashMap::new(),
        tvdb_to_anime: HashMap::new(),
        anilist_to_tmdb: HashMap::new(),
        mal_to_tmdb: HashMap::new(),
        mal_to_anilist,
        tmdb_episode_spans: HashMap::new(),
        anilist_to_tvdb: HashMap::new(),
        mal_to_tvdb: HashMap::new(),
        anilist_tvdb_placements: HashMap::new(),
        anidb_to_anilist: HashMap::new(),
        ..Default::default()
    };
    let mut w = CACHE.write().await;
    *w = Some(CacheState { data });
}

/// Test-only: replace the cache with what `json` builds, in the mappings
/// file's own shape.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_mappings_for_tests(json: &str) {
    let data = parse_bytes(json.as_bytes()).expect("mappings JSON");
    *CACHE.write().await = Some(CacheState { data });
}

/// Test-only: drop the cache, expect no load, and forget a failed download
/// so the next `ensure_loaded` tries again.
#[cfg(any(test, feature = "test-support"))]
pub async fn clear_cache_for_tests() {
    let mut w = CACHE.write().await;
    *w = None;
    EXPECTED.store(false, std::sync::atomic::Ordering::Relaxed);
    note_download(true);
}

/// Test-only: replace the cache with TVDB / TMDB show mappings, each
/// `(external_id, season, anilist_id, mal_id)` (season 0 is Specials). An
/// entry naming both ids also pairs them. Each seeder starts a fresh
/// cache, so they don't combine.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_external_mappings_for_tests(
    tvdb: &[(i64, i32, Option<i64>, Option<i64>)],
    tmdb: &[(i64, i32, Option<i64>, Option<i64>)],
) {
    let mut tvdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>> = HashMap::new();
    let mut tmdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>> = HashMap::new();
    let mut anilist_to_tmdb: HashMap<i64, i64> = HashMap::new();
    let mut mal_to_tmdb: HashMap<i64, i64> = HashMap::new();
    let mut anilist_to_tvdb: HashMap<i64, (i64, i32)> = HashMap::new();
    let mut mal_to_tvdb: HashMap<i64, (i64, i32)> = HashMap::new();
    let mut mal_to_anilist: HashMap<i64, i64> = HashMap::new();
    for &(_, _, al, mal) in tvdb.iter().chain(tmdb) {
        if let (Some(al_id), Some(mid)) = (al, mal) {
            mal_to_anilist.insert(mid, al_id);
        }
    }
    for &(tvdb_id, season, al, mal) in tvdb {
        if let Some(al_id) = al {
            note_tvdb(&mut anilist_to_tvdb, al_id, (tvdb_id, season));
        }
        if let Some(mid) = mal {
            note_tvdb(&mut mal_to_tvdb, mid, (tvdb_id, season));
        }
        tvdb_to_anime
            .entry((tvdb_id, season))
            .or_default()
            .push(AnimeIds {
                anilist_id: al,
                mal_id: mal,
            });
    }
    for &(tmdb_id, season, al, mal) in tmdb {
        tmdb_to_anime
            .entry((tmdb_id, season))
            .or_default()
            .push(AnimeIds {
                anilist_id: al,
                mal_id: mal,
            });
        if let Some(al_id) = al {
            anilist_to_tmdb.insert(al_id, tmdb_id);
        }
        if let Some(mid) = mal {
            mal_to_tmdb.insert(mid, tmdb_id);
        }
    }
    let data = MappingCache {
        tmdb_to_anime,
        tvdb_to_anime,
        anilist_to_tmdb,
        mal_to_tmdb,
        mal_to_anilist,
        tmdb_episode_spans: HashMap::new(),
        anilist_to_tvdb,
        mal_to_tvdb,
        anilist_tvdb_placements: HashMap::new(),
        anidb_to_anilist: HashMap::new(),
        ..Default::default()
    };
    let mut w = CACHE.write().await;
    *w = Some(CacheState { data });
}

/// Test-only: add TMDB movie mappings, `(tmdb_movie_id, anilist_id,
/// mal_id)`, to whatever is seeded. Unlike the others it doesn't start a
/// fresh cache, so call it after [`seed_external_mappings_for_tests`].
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_tmdb_movies_for_tests(movies: &[(i64, Option<i64>, Option<i64>)]) {
    let mut w = CACHE.write().await;
    let data = &mut w
        .get_or_insert_with(|| CacheState {
            data: MappingCache::default(),
        })
        .data;
    for &(movie, al, mal) in movies {
        data.tmdb_movie_to_anime
            .entry(movie)
            .or_default()
            .push(AnimeIds {
                anilist_id: al,
                mal_id: mal,
            });
        if let Some(al_id) = al {
            data.anilist_to_tmdb_movie.insert(al_id, movie);
        }
        if let Some(mid) = mal {
            data.mal_to_tmdb_movie.insert(mid, movie);
        }
        if let (Some(al_id), Some(mid)) = (al, mal) {
            data.mal_to_anilist.insert(mid, al_id);
        }
    }
}

/// Test-only: replace the cache with episode spans, each `(tmdb_id,
/// season, tmdb_start, tmdb_end, anilist_id, anilist_start)`, plus the TMDB
/// id tables that agree with them.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_tmdb_episode_spans_for_tests(spans: &[(i64, i32, i32, i32, i64, i32)]) {
    let mut tmdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>> = HashMap::new();
    let mut anilist_to_tmdb: HashMap<i64, i64> = HashMap::new();
    let mut tmdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>> = HashMap::new();
    for &(tmdb_id, season, tmdb_start, tmdb_end, anilist_id, anilist_start) in spans {
        let ids = tmdb_to_anime.entry((tmdb_id, season)).or_default();
        if !ids.iter().any(|e| e.anilist_id == Some(anilist_id)) {
            ids.push(AnimeIds {
                anilist_id: Some(anilist_id),
                mal_id: None,
            });
        }
        anilist_to_tmdb.insert(anilist_id, tmdb_id);
        tmdb_episode_spans
            .entry((tmdb_id, season))
            .or_default()
            .push(EpisodeSpan {
                tmdb_start,
                tmdb_end,
                anilist_id,
                anilist_start,
            });
    }
    for v in tmdb_episode_spans.values_mut() {
        v.sort_by_key(|s| s.tmdb_start);
    }
    let data = MappingCache {
        tmdb_to_anime,
        tvdb_to_anime: HashMap::new(),
        anilist_to_tmdb,
        mal_to_tmdb: HashMap::new(),
        mal_to_anilist: HashMap::new(),
        tmdb_episode_spans,
        anilist_to_tvdb: HashMap::new(),
        mal_to_tvdb: HashMap::new(),
        anilist_tvdb_placements: HashMap::new(),
        anidb_to_anilist: HashMap::new(),
        ..Default::default()
    };
    let mut w = CACHE.write().await;
    *w = Some(CacheState { data });
}

/// Test-only: add the MAL ids of seeded entries, each `(mal_id,
/// anilist_id)`, with the TMDB show the entry has. Like
/// [`seed_tmdb_movies_for_tests`] it adds to whatever is seeded.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_mal_ids_for_tests(pairs: &[(i64, i64)]) {
    let mut w = CACHE.write().await;
    let data = &mut w
        .get_or_insert_with(|| CacheState {
            data: MappingCache::default(),
        })
        .data;
    for &(mal, al) in pairs {
        data.mal_to_anilist.insert(mal, al);
        if let Some(&show) = data.anilist_to_tmdb.get(&al) {
            data.mal_to_tmdb.insert(mal, show);
        }
    }
}

/// Test-only: add TVDB episode spans, each `(tvdb_id, season, tvdb_start,
/// tvdb_end, anilist_id, anilist_start)`, to what is seeded already.
#[cfg(any(test, feature = "test-support"))]
pub async fn add_tvdb_episode_spans_for_tests(spans: &[(i64, i32, i32, i32, i64, i32)]) {
    let mut w = CACHE.write().await;
    let data = &mut w
        .get_or_insert_with(|| CacheState {
            data: MappingCache::default(),
        })
        .data;
    for &(tvdb_id, season, start, end, anilist_id, anilist_start) in spans {
        note_tvdb(&mut data.anilist_to_tvdb, anilist_id, (tvdb_id, season));
        let placements = data.anilist_tvdb_placements.entry(anilist_id).or_default();
        placements.push(TvdbPlacement {
            tvdb_id,
            season,
            episode_offset: Some(start - anilist_start),
            last: Some(end),
        });
        let of_season = data
            .tvdb_episode_spans
            .entry((tvdb_id, season))
            .or_default();
        of_season.push(EpisodeSpan {
            tmdb_start: start,
            tmdb_end: end,
            anilist_id,
            anilist_start,
        });
        of_season.sort_by_key(|s| s.tmdb_start);
    }
}

/// Serializes the integration tests that replace the process-wide cache under
/// plain `cargo test` (threads, not nextest's processes). Hold it from the
/// seed to the last read. A unit test has a cache of its own.
#[cfg(any(test, feature = "test-support"))]
pub static TEST_CACHE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Test-only: replace the cache with TVDB placements, each `(anilist_id,
/// tvdb_id, season, episode_offset)`, the TVDB id table that agrees with
/// them, and nothing else. Where they end is not known.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_tvdb_placements_for_tests(placements: &[(i64, i64, i32, Option<i32>)]) {
    seed_placements(placements.iter().map(|&(id, tvdb_id, season, offset)| {
        let placement = TvdbPlacement {
            tvdb_id,
            season,
            episode_offset: offset,
            last: None,
        };
        (id, placement)
    }))
    .await;
}

/// The same for entries that hold all of `first..=last` of the season,
/// each `(anilist_id, tvdb_id, season, first, last)`.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_tvdb_ranges_for_tests(ranges: &[(i64, i64, i32, i32, i32)]) {
    seed_placements(ranges.iter().map(|&(id, tvdb_id, season, first, last)| {
        let placement = TvdbPlacement {
            tvdb_id,
            season,
            episode_offset: Some(first - 1),
            last: Some(last),
        };
        (id, placement)
    }))
    .await;
}

#[cfg(any(test, feature = "test-support"))]
async fn seed_placements(placements: impl Iterator<Item = (i64, TvdbPlacement)>) {
    let mut anilist_tvdb_placements: HashMap<i64, Vec<TvdbPlacement>> = HashMap::new();
    let mut tvdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>> = HashMap::new();
    for (anilist_id, placement) in placements {
        let entries = tvdb_to_anime
            .entry((placement.tvdb_id, placement.season))
            .or_default();
        if !entries.iter().any(|e| e.anilist_id == Some(anilist_id)) {
            entries.push(AnimeIds {
                anilist_id: Some(anilist_id),
                mal_id: None,
            });
        }
        anilist_tvdb_placements
            .entry(anilist_id)
            .or_default()
            .push(placement);
    }
    let data = MappingCache {
        tmdb_to_anime: HashMap::new(),
        tvdb_to_anime,
        anilist_to_tmdb: HashMap::new(),
        mal_to_tmdb: HashMap::new(),
        mal_to_anilist: HashMap::new(),
        tmdb_episode_spans: HashMap::new(),
        anilist_to_tvdb: HashMap::new(),
        mal_to_tvdb: HashMap::new(),
        anilist_tvdb_placements,
        anidb_to_anilist: HashMap::new(),
        ..Default::default()
    };
    let mut w = CACHE.write().await;
    *w = Some(CacheState { data });
}

/// The TMDB show id for an AniList id, else for the MAL id (see
/// [`mal_speaks_for`]). 0 when unknown, which the shims report as
/// `tmdbId: 0`.
pub async fn resolve_tmdb_id(anilist_id: i64, mal_id: impl Into<Option<i64>>) -> i64 {
    let cache = CACHE.read().await;
    let Some(data) = cache.as_ref().map(|c| &c.data) else {
        return 0;
    };
    if let Some(tmdb) = data.anilist_to_tmdb.get(&anilist_id) {
        return *tmdb;
    }
    mal_id
        .into()
        .filter(|m| *m > 0 && mal_speaks_for(data, anilist_id, *m))
        .and_then(|m| data.mal_to_tmdb.get(&m))
        .copied()
        .unwrap_or(0)
}

/// The TMDB movie id the Radarr shim reports, 0 when unknown. Same
/// order and MAL rule as [`resolve_tmdb_id`], whose show id would name an
/// unrelated film.
pub async fn resolve_tmdb_movie_id(anilist_id: i64, mal_id: impl Into<Option<i64>>) -> i64 {
    let cache = CACHE.read().await;
    let Some(data) = cache.as_ref().map(|c| &c.data) else {
        return 0;
    };
    if let Some(tmdb) = data.anilist_to_tmdb_movie.get(&anilist_id) {
        return *tmdb;
    }
    mal_id
        .into()
        .filter(|m| *m > 0 && mal_speaks_for(data, anilist_id, *m))
        .and_then(|m| data.mal_to_tmdb_movie.get(&m))
        .copied()
        .unwrap_or(0)
}

/// Parse the mappings JSON into the lookup tables.
///
/// Valid JSON is not enough: a body that is not the mappings (an array,
/// `{}`, an error object) is an error, so the caller keeps what it had
/// instead of replacing it with empty tables.
///
/// Read entry by entry: as one `Value` the 9.4 MB file peaked at about
/// 210 MB, for tables of about 13 MB.
fn parse_bytes(bytes: &[u8]) -> Result<MappingCache, String> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let builder = serde::Deserializer::deserialize_map(&mut de, EntriesVisitor)
        .and_then(|builder| de.end().map(|()| builder))
        .map_err(|e| match e.classify() {
            // Valid JSON of another type at the root: the only data
            // error, since any key is a string and any value a `Value`.
            serde_json::error::Category::Data => {
                "Mappings JSON is not the mappings file: its root is not an object".to_string()
            }
            _ => format!("Failed to parse mappings JSON: {}", e),
        })?;
    let cache = builder.finish();
    if cache.tmdb_to_anime.is_empty()
        && cache.tvdb_to_anime.is_empty()
        && cache.tmdb_movie_to_anime.is_empty()
        && cache.mal_to_anilist.is_empty()
        && cache.anidb_to_anilist.is_empty()
    {
        return Err("Mappings JSON is not the mappings file: it holds no mappings".into());
    }
    tracing::info!(
        "Anibridge mappings loaded: {} TMDB entries, {} TVDB entries, {} AniList reverse entries, {} MAL→AL entries",
        cache.tmdb_to_anime.len(),
        cache.tvdb_to_anime.len(),
        cache.anilist_to_tmdb.len(),
        cache.mal_to_anilist.len(),
    );
    Ok(cache)
}

/// What a download brought.
#[derive(Debug)]
enum Download {
    /// HTTP 304 with tables already loaded: nothing was read or parsed,
    /// and the tables in memory stay.
    Unchanged,
    /// Tables parsed from a 200's body, or from the disk copy on a 304
    /// when none were loaded.
    Fresh(Box<MappingCache>),
}

const MAPPINGS_BODY_CAP: usize = 64 << 20;

/// A zstd frame's first four bytes (`0xFD2FB528`, little-endian).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// The JSON in a download: a zstd body decoded, anything else as it came
/// (a URL override may serve plain JSON). Errors once the JSON passes
/// `cap`. Frames are read one after another, as `zstd -d` does.
fn decode_mappings_body(body: Vec<u8>, cap: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    if !body.starts_with(&ZSTD_MAGIC) {
        return Ok(body);
    }
    let fail = |e: &dyn std::fmt::Display| format!("Failed to decode mappings (zstd): {e}");
    let mut input = body.as_slice();
    let mut json = Vec::new();
    while !input.is_empty() {
        let decoder = ruzstd::decoding::StreamingDecoder::new(&mut input).map_err(|e| fail(&e))?;
        // The frame's stated size, when it has one, saves the regrowth.
        json.reserve((decoder.decoder.content_size() as usize).min(cap - json.len()));
        decoder
            .take((cap + 1 - json.len()) as u64)
            .read_to_end(&mut json)
            .map_err(|e| fail(&e))?;
        if json.len() > cap {
            return Err(format!(
                "Failed to decode mappings (zstd): over the {} MB cap",
                cap >> 20
            ));
        }
    }
    Ok(json)
}

/// Download the mappings (conditionally when a disk copy exists) and save
/// them. `tables_loaded`: the caller has tables in memory, so a 304 needs
/// no parse of the disk copy.
async fn download_parse_and_persist(tables_loaded: bool) -> Result<Download, String> {
    tracing::info!("Refreshing anibridge mappings...");

    // Conditional only when the disk copy exists: a 304 needs it.
    let stored_meta = tokio::task::spawn_blocking(read_disk_cache_meta)
        .await
        .ok()
        .flatten();
    let cache_file_present = tokio::task::spawn_blocking(|| cache_file_path().exists())
        .await
        .unwrap_or(false);
    let conditional_meta = if cache_file_present {
        stored_meta
    } else {
        None
    };

    let mut req = HTTP_CLIENT
        .get(mappings_url())
        .header("User-Agent", "Ryokan/0.1");
    if let Some(meta) = &conditional_meta {
        if let Some(etag) = &meta.etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(lm) = &meta.last_modified {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
        }
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("Failed to download mappings: {}", e))?;

    let status = resp.status();

    if status == reqwest::StatusCode::NOT_MODIFIED {
        tracing::info!(
            "Anibridge mappings unchanged (HTTP 304); {}",
            if tables_loaded {
                "keeping the loaded tables"
            } else {
                "reusing disk cache"
            }
        );
        // A 304 may carry refreshed validators (RFC 7232 §4.1). Keep them,
        // or a stale `If-None-Match` eventually misses.
        let refreshed_meta = DiskCacheMeta {
            etag: resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            last_modified: resp
                .headers()
                .get(reqwest::header::LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        };
        let bytes = if tables_loaded {
            None
        } else {
            Some(
                tokio::task::spawn_blocking(read_disk_cache_unconditional)
                    .await
                    .ok()
                    .flatten()
                    .ok_or_else(|| {
                        "Anibridge upstream returned 304 but disk cache is missing".to_string()
                    })?,
            )
        };
        if let Err(e) = tokio::task::spawn_blocking(touch_disk_cache)
            .await
            .unwrap_or_else(|e| Err(format!("touch join failed: {}", e)))
        {
            tracing::warn!("Failed to bump anibridge cache mtime after 304: {}", e);
        }
        if (refreshed_meta.etag.is_some() || refreshed_meta.last_modified.is_some())
            && let Err(e) =
                tokio::task::spawn_blocking(move || write_disk_cache_meta(&refreshed_meta))
                    .await
                    .unwrap_or_else(|e| Err(format!("disk meta write join failed: {}", e)))
        {
            tracing::warn!("Failed to refresh anibridge cache meta after 304: {}", e);
        }
        return match bytes {
            None => Ok(Download::Unchanged),
            Some(bytes) => parse_off_runtime(bytes)
                .await
                .map(|data| Download::Fresh(Box::new(data))),
        };
    }

    if !status.is_success() {
        return Err(format!("Mappings download failed: HTTP {}", status));
    }

    let new_meta = DiskCacheMeta {
        etag: resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        last_modified: resp
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
    };

    // The cap holds for the download and for the JSON decoded from it.
    let bytes = crate::services::http_body::read_capped(resp, MAPPINGS_BODY_CAP)
        .await
        .map_err(|e| format!("Failed to read mappings response: {e}"))?;

    tracing::info!("Parsing anibridge mappings ({} bytes)...", bytes.len());

    let (bytes, parsed) = tokio::task::spawn_blocking(move || {
        let bytes = decode_mappings_body(bytes, MAPPINGS_BODY_CAP)?;
        let parsed = parse_bytes(&bytes);
        Ok::<_, String>((bytes, parsed))
    })
    .await
    .map_err(|e| format!("Mappings parse join failed: {e}"))??;
    let cache = parsed?;

    // A failed write only costs a download at the next start. The meta is
    // written only after the body: new validators over an old body would
    // get a 304 and keep the old body for good.
    let bytes_write_result = tokio::task::spawn_blocking(move || write_disk_cache(&bytes))
        .await
        .unwrap_or_else(|e| Err(format!("disk cache write join failed: {}", e)));
    match bytes_write_result {
        Ok(()) => {
            if (new_meta.etag.is_some() || new_meta.last_modified.is_some())
                && let Err(e) =
                    tokio::task::spawn_blocking(move || write_disk_cache_meta(&new_meta))
                        .await
                        .unwrap_or_else(|e| Err(format!("disk meta write join failed: {}", e)))
            {
                tracing::warn!("Failed to persist anibridge cache meta to disk: {}", e);
            }
        }
        Err(e) => {
            tracing::warn!("Failed to persist anibridge mappings to disk: {}", e);
        }
    }

    Ok(Download::Fresh(Box::new(cache)))
}

/// Builds the lookup tables from the v3 mappings, whose top-level keys
/// can be any source:
///   "tmdb_show:45790:s1" → { "anilist:14719": {...}, "tvdb_show:262954:s1": {...} }
///   "anilist:14719"       → { "tmdb_show:45790:s1": {...}, "tvdb_show:262954:s1": {...} }
///
/// Every record ties its show ids to the AniList / MAL ids it names,
/// whichever side is the key. Records are added in file order, which the
/// first-seen rules depend on.
///
/// An entry here is one number: its AniList id, or `-mal_id` for a MAL id.
/// Which MAL ids are an AniList entry's is only known once every record is
/// in, so `finish` pairs them.
#[derive(Default)]
struct CacheBuilder {
    tmdb_to_anime: HashMap<(i64, i32), Vec<i64>>,
    tvdb_to_anime: HashMap<(i64, i32), Vec<(i64, Standing)>>,
    anilist_to_tmdb: HashMap<i64, i64>,
    mal_to_tmdb: HashMap<i64, i64>,
    // (MAL, AniList), by the kind of record that says so: see `IdPairs`.
    own_pairs: HashSet<(i64, i64)>,
    season_pairs: HashSet<(i64, i64)>,
    lone_pairs: HashSet<(i64, i64)>,
    // (TVDB show, MAL id): see `mal_ids_on_own_episodes`.
    mal_specials: HashSet<(i64, i64)>,
    // (MAL, AniList) where the MAL entry is the AniList entry's episode 1
    // alone: for a season, an episode 0 that AniList counts.
    mal_first_episodes: HashSet<(i64, i64)>,
    tmdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>>,
    tvdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>>,
    anilist_to_tvdb: HashMap<i64, (i64, i32)>,
    mal_to_tvdb: HashMap<i64, (i64, i32)>,
    anilist_tvdb_placements: HashMap<i64, Vec<TvdbPlacement>>,
    // Seasons an entry is named in, for placements no span covers.
    anilist_tvdb_seasons: HashMap<i64, Vec<(i64, i32)>>,
    // Entries whose episode 2 is a TVDB season's first, each with the
    // show, the season and the season's number of its last episode.
    anilist_from_second: Vec<(i64, i64, i32, i32)>,
    anidb_to_anilist: HashMap<i64, Vec<i64>>,
    tmdb_movie_to_anime: HashMap<i64, Vec<i64>>,
    anilist_to_tmdb_movie: HashMap<i64, i64>,
    mal_to_tmdb_movie: HashMap<i64, i64>,
    // `(movie, entry)` for each movie an entry's own record names, the
    // entry as its AniList id or `-mal_id`.
    own_films: HashSet<(i64, i64)>,
    seasons: season_request::SeasonIndex,
}

/// What a record that names an entry and a TVDB season says about the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Standing {
    /// Nothing: a TMDB season that spans several TVDB seasons names every
    /// entry beside each of them.
    Beside,
    /// The entry's AniDB, MAL or film record puts it there. Counts for an
    /// entry the show's own records place nowhere.
    Related,
    /// The entry belongs there.
    Placed,
}

impl Standing {
    fn of(source_key: &str, entry: i64, season: i32) -> Self {
        // A request carries TMDB's season numbers or TVDB's, depending on
        // Seerr's settings, and doesn't say which. So a TMDB season's
        // entries stand under the TVDB season of the same number: season 1
        // is every cour TMDB merged into it, season 2 only its own.
        if let Some((_, tmdb_season)) = parse_show_id(source_key, "tmdb_show") {
            return if tmdb_season == season {
                Self::Placed
            } else {
                Self::Beside
            };
        }
        let own = parse_show_id(source_key, "tvdb_show").is_some()
            || parse_provider_id(source_key, "anilist") == Some(entry)
            || parse_provider_id(source_key, "mal") == Some(-entry);
        if own { Self::Placed } else { Self::Related }
    }
}

/// Which MAL and AniList ids are the same entry.
///
/// A show's record lists several of both in no matching order, so ids are
/// never paired by their position. An entry's own record (`anilist:<id>` or
/// `mal:<id>`) says which are one, except where a TVDB season's record puts
/// one of the two on the same episodes as another entry: the file has some
/// neighboring cours swapped, and a wrong pair adds the wrong series. Such
/// a MAL id is left unpaired, also from any other entry its records name,
/// and is filed as a MAL-only entry. Ids no own record pairs are one where
/// a record names just the two of them.
#[derive(Default)]
struct IdPairs {
    mal_to_anilist: HashMap<i64, i64>,
    anilist_to_mal: HashMap<i64, i64>,
    /// MAL ids that belong to an AniList entry, the unpaired ones included.
    not_mal_only: HashSet<i64>,
}

impl IdPairs {
    fn new(
        own: HashSet<(i64, i64)>,
        season: HashSet<(i64, i64)>,
        lone: HashSet<(i64, i64)>,
    ) -> Self {
        let (own_mal, own_anilist): (HashSet<i64>, HashSet<i64>) = own.iter().copied().unzip();
        let (odd_mal, odd_anilist): (HashSet<i64>, HashSet<i64>) =
            season.difference(&own).copied().unzip();
        // Dropping only the contradicted pair would leave a MAL id that
        // names two entries with the other one, as if it were sure.
        let unsure_mal: HashSet<i64> = own
            .iter()
            .filter(|(mal, al)| odd_mal.contains(mal) || odd_anilist.contains(al))
            .map(|(mal, _)| *mal)
            .collect();
        let lone: Vec<(i64, i64)> = lone
            .into_iter()
            .filter(|(mal, al)| !own_mal.contains(mal) && !own_anilist.contains(al))
            .collect();
        let mut pairs: Vec<(i64, i64)> = own
            .into_iter()
            .filter(|(mal, _)| !unsure_mal.contains(mal))
            .chain(lone.iter().copied().filter(|(mal, al)| {
                let naming_either = lone.iter().filter(|(m, a)| m == mal || a == al);
                naming_either.count() == 1
            }))
            .collect();
        // One entry on one side can be several on the other (a split MAL
        // entry, a special AniList keeps in its season): the lowest id, the
        // main entry, answers.
        pairs.sort_unstable();
        let mut ids = Self {
            not_mal_only: own_mal,
            ..Self::default()
        };
        for (mal, al) in pairs {
            ids.not_mal_only.insert(mal);
            ids.mal_to_anilist.entry(mal).or_insert(al);
            ids.anilist_to_mal.entry(al).or_insert(mal);
        }
        ids
    }

    /// Whether an entry is a series of its own, not the MAL id of an
    /// AniList entry.
    fn stands_alone(&self, entry: i64) -> bool {
        entry > 0 || !self.not_mal_only.contains(&-entry)
    }

    /// The entries of a film or a TMDB season, a MAL id as the AniList
    /// entry it belongs to.
    fn entries(&self, listed: Vec<i64>) -> Vec<AnimeIds> {
        let mut entries: Vec<i64> = Vec::new();
        for entry in listed {
            let entry = match self.mal_to_anilist.get(&-entry) {
                Some(al) => *al,
                None if self.stands_alone(entry) => entry,
                None => continue,
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        entries.into_iter().map(|e| self.ids(e)).collect()
    }

    fn ids(&self, entry: i64) -> AnimeIds {
        if entry > 0 {
            AnimeIds {
                anilist_id: Some(entry),
                mal_id: self.anilist_to_mal.get(&entry).copied(),
            }
        } else {
            AnimeIds {
                anilist_id: None,
                mal_id: Some(-entry),
            }
        }
    }

    /// The entries of each TVDB season, out of every entry a record names
    /// beside it. A season none is placed in keeps them all, so that a
    /// request for it doesn't fall back to a title search.
    fn tvdb_seasons(
        &self,
        listed: HashMap<(i64, i32), Vec<(i64, Standing)>>,
        mal_specials: &HashSet<(i64, i64)>,
    ) -> HashMap<(i64, i32), Vec<AnimeIds>> {
        let in_show: HashSet<(i64, i64)> = listed
            .iter()
            .flat_map(|((show, _), entries)| entries.iter().map(move |e| (*show, e)))
            .filter(|(_, (_, standing))| *standing == Standing::Placed)
            .map(|(show, (entry, _))| (show, *entry))
            .collect();
        let mut seasons = HashMap::new();
        for ((show, season), mut entries) in listed {
            entries.retain(|(entry, _)| self.stands_alone(*entry));
            let belongs = |(entry, standing): &(i64, Standing)| match standing {
                Standing::Placed => true,
                Standing::Related => !in_show.contains(&(show, *entry)),
                Standing::Beside => false,
            };
            if entries.iter().any(belongs) {
                entries.retain(belongs);
            }
            // Beside an AniList entry, a MAL id nothing pairs is most likely
            // that same show, and would be added a second time. Not among
            // the Specials when it has episodes to itself: MAL lists many
            // shorts and bonus episodes that AniList doesn't.
            if entries.iter().any(|(entry, _)| *entry > 0) {
                entries.retain(|(entry, _)| {
                    *entry > 0 || (season == 0 && mal_specials.contains(&(show, -entry)))
                });
            }
            if !entries.is_empty() {
                let ids = entries.iter().map(|(entry, _)| self.ids(*entry)).collect();
                seasons.insert((show, season), ids);
            }
        }
        seasons
    }
}

/// The (MAL, AniList) pairs a TVDB season's record puts on the same
/// episodes, each the only one of its kind there.
fn pairs_on_same_episodes(targets: &serde_json::Map<String, serde_json::Value>) -> Vec<(i64, i64)> {
    let on = |provider: &str, episodes: &serde_json::Value| -> Option<i64> {
        let mut ids = targets
            .iter()
            .filter(|(_, other)| *other == episodes)
            .filter_map(|(key, _)| parse_provider_id(key, provider));
        ids.next().filter(|_| ids.next().is_none())
    };
    targets
        .iter()
        .filter(|(key, _)| parse_provider_id(key, "mal").is_some())
        .filter_map(|(_, episodes)| Some((on("mal", episodes)?, on("anilist", episodes)?)))
        .collect()
}

/// The MAL ids a TVDB season's record puts on episodes it puts no AniList
/// entry on. One without an episode there is not among them: it could be
/// any of the entries.
fn mal_ids_on_own_episodes(targets: &serde_json::Map<String, serde_json::Value>) -> Vec<i64> {
    let ranges = |provider: &str| -> Vec<(i64, Vec<(i32, i32)>)> {
        targets
            .iter()
            .filter_map(|(key, episodes)| {
                let id = parse_provider_id(key, provider)?;
                let on = episodes.as_object()?.keys();
                Some((id, on.filter_map(|r| parse_episode_range(r)).collect()))
            })
            .collect()
    };
    let taken: Vec<(i32, i32)> = ranges("anilist").into_iter().flat_map(|(_, r)| r).collect();
    let free = |(first, last): &(i32, i32)| !taken.iter().any(|(a, b)| a <= last && first <= b);
    ranges("mal")
        .into_iter()
        .filter(|(_, on)| !on.is_empty() && on.iter().all(free))
        .map(|(mal, _)| mal)
        .collect()
}

impl CacheBuilder {
    /// One top-level entry: its key and its targets object.
    fn add_entry(
        &mut self,
        source_key: &str,
        target_obj: &serde_json::Map<String, serde_json::Value>,
    ) {
        let CacheBuilder {
            tmdb_to_anime,
            tvdb_to_anime,
            anilist_to_tmdb,
            mal_to_tmdb,
            own_pairs,
            season_pairs,
            lone_pairs,
            mal_specials,
            mal_first_episodes,
            tmdb_episode_spans,
            tvdb_episode_spans,
            anilist_to_tvdb,
            mal_to_tvdb,
            anilist_tvdb_placements,
            anilist_tvdb_seasons,
            anilist_from_second,
            anidb_to_anilist,
            tmdb_movie_to_anime,
            anilist_to_tmdb_movie,
            mal_to_tmdb_movie,
            own_films,
            seasons,
        } = self;

        seasons.add(source_key, target_obj);
        for (season, (tmdb, span)) in compose_episode_spans(source_key, target_obj, "tmdb_show") {
            tmdb_episode_spans
                .entry((tmdb, season))
                .or_default()
                .push(span);
        }
        for (season, (tvdb_id, span)) in compose_episode_spans(source_key, target_obj, "tvdb_show")
        {
            let placement = TvdbPlacement {
                tvdb_id,
                season,
                episode_offset: Some(span.tmdb_start - span.anilist_start),
                last: (!span.is_open()).then_some(span.tmdb_end),
            };
            let list = anilist_tvdb_placements.entry(span.anilist_id).or_default();
            // One placement an offset: the sources can differ in how far
            // they say it goes.
            match list.iter_mut().find(|p| {
                (p.tvdb_id, p.season, p.episode_offset)
                    == (tvdb_id, season, placement.episode_offset)
            }) {
                Some(known) => known.last = known.last.zip(placement.last).map(|(a, b)| a.max(b)),
                None => list.push(placement),
            }
            if season > 0 && span.tmdb_start == 1 && span.anilist_start == 2 {
                anilist_from_second.push((span.anilist_id, tvdb_id, season, span.tmdb_end));
            }
            tvdb_episode_spans
                .entry((tvdb_id, season))
                .or_default()
                .push(span);
        }

        let all_keys: Vec<&str> = std::iter::once(source_key)
            .chain(target_obj.keys().map(|k| k.as_str()))
            .collect();

        let mut anilist_ids: Vec<i64> = Vec::new();
        let mut mal_ids: Vec<i64> = Vec::new();
        let mut anidb_ids: Vec<i64> = Vec::new();
        let mut tmdb_ids: Vec<(i64, i32)> = Vec::new();
        let mut tvdb_ids: Vec<(i64, i32)> = Vec::new();
        let mut tmdb_movie_ids: Vec<i64> = Vec::new();

        for key in &all_keys {
            if let Some(id) = parse_provider_id(key, "anidb") {
                if !anidb_ids.contains(&id) {
                    anidb_ids.push(id);
                }
            } else if let Some(id) = parse_provider_id(key, "anilist") {
                if !anilist_ids.contains(&id) {
                    anilist_ids.push(id);
                }
            } else if let Some(id) = parse_provider_id(key, "mal") {
                if !mal_ids.contains(&id) {
                    mal_ids.push(id);
                }
            } else if let Some(id_season) = parse_show_id(key, "tmdb_show") {
                if !tmdb_ids.contains(&id_season) {
                    tmdb_ids.push(id_season);
                }
            } else if let Some(id) = parse_provider_id(key, "tmdb_movie") {
                if !tmdb_movie_ids.contains(&id) {
                    tmdb_movie_ids.push(id);
                }
            } else if let Some(id_season) = parse_show_id(key, "tvdb_show")
                && !tvdb_ids.contains(&id_season)
            {
                tvdb_ids.push(id_season);
            }
        }

        for &aid in &anidb_ids {
            let list = anidb_to_anilist.entry(aid).or_default();
            for &al in &anilist_ids {
                if !list.contains(&al) {
                    list.push(al);
                }
            }
        }

        if anilist_ids.is_empty() && mal_ids.is_empty() {
            return;
        }
        // An entry's own record (`anilist:<id>`) places it in each TVDB
        // season it names; a show's record lists every entry of the show
        // beside every season, so it places nothing by itself.
        if let Some(al) = parse_provider_id(source_key, "anilist") {
            let seasons = anilist_tvdb_seasons.entry(al).or_default();
            for &pair in &tvdb_ids {
                if !seasons.contains(&pair) {
                    seasons.push(pair);
                }
            }
            let is_first_episode = |episodes: &serde_json::Value| {
                let ranges = episodes.as_object();
                ranges.is_some_and(|r| r.keys().map(String::as_str).eq(["1"]))
            };
            let firsts = target_obj.iter().filter(|(_, e)| is_first_episode(e));
            mal_first_episodes.extend(
                firsts
                    .filter_map(|(key, _)| parse_provider_id(key, "mal"))
                    .map(|mal| (mal, al)),
            );
        }

        let own_record = ["anilist", "mal"]
            .iter()
            .any(|provider| parse_provider_id(source_key, provider).is_some());
        if own_record {
            for &mal in &mal_ids {
                own_pairs.extend(anilist_ids.iter().map(|al| (mal, *al)));
            }
        } else if let ([al], [mal]) = (anilist_ids.as_slice(), mal_ids.as_slice()) {
            lone_pairs.insert((*mal, *al));
        }
        if let Some((show, season)) = parse_show_id(source_key, "tvdb_show") {
            season_pairs.extend(pairs_on_same_episodes(target_obj));
            if season == 0 {
                let alone = mal_ids_on_own_episodes(target_obj);
                mal_specials.extend(alone.into_iter().map(|mal| (show, mal)));
            }
        }

        let entries: Vec<i64> = anilist_ids
            .iter()
            .copied()
            .chain(mal_ids.iter().map(|mal| -mal))
            .collect();

        // Index by each TMDB movie, from the movie's own record or an
        // entry's own only. A show season's record (`tvdb_show:N:s0`)
        // lists every special of the show beside every movie of the
        // franchise, and pairing those would hand one film's id to all.
        let own = parse_provider_id(source_key, "anilist")
            .or_else(|| parse_provider_id(source_key, "mal").map(|mal| -mal));
        if let Some(own) = own {
            own_films.extend(tmdb_movie_ids.iter().map(|movie| (*movie, own)));
        }
        if own_record || parse_provider_id(source_key, "tmdb_movie").is_some() {
            for &movie in &tmdb_movie_ids {
                let listed = tmdb_movie_to_anime.entry(movie).or_default();
                for &entry in &entries {
                    let (map, id) = if entry > 0 {
                        (&mut *anilist_to_tmdb_movie, entry)
                    } else {
                        (&mut *mal_to_tmdb_movie, -entry)
                    };
                    let known = map.entry(id).or_insert(movie);
                    *known = (*known).min(movie);
                    if !listed.contains(&entry) {
                        listed.push(entry);
                    }
                }
            }
        }

        for &(tmdb_id, season) in &tmdb_ids {
            let listed = tmdb_to_anime.entry((tmdb_id, season)).or_default();
            for &entry in &entries {
                if listed.contains(&entry) {
                    continue;
                }
                listed.push(entry);
                if entry > 0 {
                    anilist_to_tmdb.insert(entry, tmdb_id);
                } else {
                    mal_to_tmdb.insert(-entry, tmdb_id);
                }
            }
        }

        for &(tvdb_id, season) in &tvdb_ids {
            let listed = tvdb_to_anime.entry((tvdb_id, season)).or_default();
            for &entry in &entries {
                if entry > 0 {
                    note_tvdb(anilist_to_tvdb, entry, (tvdb_id, season));
                } else {
                    note_tvdb(mal_to_tvdb, -entry, (tvdb_id, season));
                }
                let standing = Standing::of(source_key, entry, season);
                match listed.iter_mut().find(|(known, _)| *known == entry) {
                    Some((_, known)) => *known = standing.max(*known),
                    None => listed.push((entry, standing)),
                }
            }
        }
    }

    /// Number an entry from its episode 1 when AniList counts an episode 0
    /// before it (Mushoku Tensei II: 13 episodes, released as `S2 - 00` to
    /// `S2 - 12`), and name the count that includes it.
    ///
    /// Only where another entry follows right behind in the same TVDB
    /// season: there AniList's last number is the next entry's first
    /// release (`S2 - 13`). MAL, TVDB and every release leave the episode
    /// 0 out, so all of Ryokan does.
    ///
    /// The episode 0 is then no part of the entry: MAL's entry for it is a
    /// series of its own, and under the show's Specials it takes the
    /// season's place.
    fn leave_out_episode_zero(&mut self) -> HashMap<i64, i32> {
        let mut counted = HashMap::new();
        let placed = |al: i64| self.anilist_tvdb_placements.get(&al).into_iter().flatten();
        for &(al, tvdb_id, season, last) in &self.anilist_from_second {
            let in_one_season = placed(al).filter(|p| p.season > 0).count() == 1;
            let next = (tvdb_id, season, Some(last));
            let followed = self
                .tvdb_to_anime
                .get(&(tvdb_id, season))
                .into_iter()
                .flatten()
                .map(|(entry, _)| *entry)
                .any(|other| {
                    other != al
                        && placed(other).any(|p| (p.tvdb_id, p.season, p.episode_offset) == next)
                });
            if in_one_season && followed {
                counted.insert(al, last + 1);
            }
        }
        for al in counted.keys() {
            for placement in self.anilist_tvdb_placements.entry(*al).or_default() {
                placement.episode_offset = placement.episode_offset.map(|o| o + 1);
            }
        }
        for pair in &self.mal_first_episodes {
            let (mal, al) = *pair;
            if !counted.contains_key(&al) {
                continue;
            }
            self.own_pairs.remove(pair);
            self.season_pairs.remove(pair);
            self.lone_pairs.remove(pair);
            let placed = self.anilist_tvdb_placements.get(&al).into_iter().flatten();
            let shows = placed.filter(|p| p.season == 0).map(|p| p.tvdb_id);
            self.mal_specials.extend(shows.map(|show| (show, mal)));
        }
        for spans in self
            .tmdb_episode_spans
            .values_mut()
            .chain(self.tvdb_episode_spans.values_mut())
        {
            for span in spans
                .iter_mut()
                .filter(|s| counted.contains_key(&s.anilist_id))
            {
                if span.anilist_start == 1 {
                    span.tmdb_start += 1;
                } else {
                    span.anilist_start -= 1;
                }
            }
            spans.retain(|s| s.tmdb_start <= s.tmdb_end);
        }
        self.seasons.leave_out_episode_zero(counted.keys().copied());
        for ((_, season), listed) in &mut self.tvdb_to_anime {
            if *season == 0 {
                listed.retain(|(entry, _)| {
                    !counted.contains_key(entry) || self.seasons.has_specials(*entry)
                });
            }
        }
        counted
    }

    /// The renumbering, sorting and dedup that need every entry.
    fn finish(mut self) -> MappingCache {
        let counted_with_zero = self.leave_out_episode_zero();
        let CacheBuilder {
            tmdb_to_anime,
            tvdb_to_anime,
            anilist_to_tmdb,
            mal_to_tmdb,
            own_pairs,
            season_pairs,
            lone_pairs,
            mal_specials,
            mal_first_episodes: _,
            mut tmdb_episode_spans,
            mut tvdb_episode_spans,
            anilist_to_tvdb,
            mal_to_tvdb,
            mut anilist_tvdb_placements,
            anilist_tvdb_seasons,
            anilist_from_second: _,
            mut anidb_to_anilist,
            tmdb_movie_to_anime,
            mut anilist_to_tmdb_movie,
            mut mal_to_tmdb_movie,
            own_films,
            seasons,
        } = self;

        let pairs = IdPairs::new(own_pairs, season_pairs, lone_pairs);
        let tvdb_to_anime = pairs.tvdb_seasons(tvdb_to_anime, &mal_specials);
        let tmdb_to_anime = tmdb_to_anime
            .into_iter()
            .map(|(season, listed)| (season, pairs.entries(listed)))
            .collect();
        let mut tmdb_movie_to_anime: HashMap<i64, Vec<AnimeIds>> = tmdb_movie_to_anime
            .into_iter()
            .map(|(movie, listed)| (movie, pairs.entries(listed)))
            .collect();

        for v in tmdb_episode_spans
            .values_mut()
            .chain(tvdb_episode_spans.values_mut())
        {
            v.sort_by_key(|s| (s.tmdb_start, s.anilist_id));
            v.dedup();
            end_open_spans(v);
        }
        // A season named without a usable range (`"7,12-13"`) is a placement
        // at an unknown episode.
        for (al, seasons) in anilist_tvdb_seasons {
            let list = anilist_tvdb_placements.entry(al).or_default();
            for (tvdb_id, season) in seasons {
                if !list
                    .iter()
                    .any(|p| p.tvdb_id == tvdb_id && p.season == season)
                {
                    list.push(TvdbPlacement {
                        tvdb_id,
                        season,
                        episode_offset: None,
                        last: None,
                    });
                }
            }
        }
        for v in anilist_tvdb_placements.values_mut() {
            v.sort_by_key(|p| (p.tvdb_id, p.season, p.episode_offset));
        }
        anidb_to_anilist.retain(|_, v| !v.is_empty());
        for v in anidb_to_anilist.values_mut() {
            v.sort_unstable();
        }
        settle_films(
            &mut tmdb_movie_to_anime,
            &mut anilist_to_tmdb_movie,
            &mut mal_to_tmdb_movie,
            &own_films,
        );
        // The Radarr shim adds the first entry of a movie.
        for v in tmdb_movie_to_anime.values_mut() {
            v.sort_by_key(|ids| (ids.anilist_id.unwrap_or(i64::MAX), ids.mal_id));
        }

        MappingCache {
            tmdb_to_anime,
            tmdb_movie_to_anime,
            anilist_to_tmdb_movie,
            mal_to_tmdb_movie,
            tvdb_to_anime,
            anilist_to_tmdb,
            mal_to_tmdb,
            mal_to_anilist: pairs.mal_to_anilist,
            tmdb_episode_spans,
            tvdb_episode_spans,
            anilist_to_tvdb,
            mal_to_tvdb,
            anilist_tvdb_placements,
            anidb_to_anilist,
            counted_with_zero,
            seasons: seasons.finish(),
        }
    }
}

/// Takes out of each movie the AniList entries that only contain it.
///
/// A movie's record lists every entry with the film in it, a two-in-one
/// release included: The End of Evangelion's (18491) lists Death & Rebirth
/// (AniList 31) beside the film's own entry (32). The entry's own record
/// says which film it is, so once one AniList entry names the movie there,
/// the ones that don't are dropped. A movie no entry's record names keeps
/// its whole list.
///
/// The same for an entry's movie: one its own record names, else one that
/// still lists it, the lowest id of several.
fn settle_films(
    movie_to_anime: &mut HashMap<i64, Vec<AnimeIds>>,
    anilist_to_movie: &mut HashMap<i64, i64>,
    mal_to_movie: &mut HashMap<i64, i64>,
    own_films: &HashSet<(i64, i64)>,
) {
    fn note(table: &mut HashMap<i64, i64>, id: i64, movie: i64) {
        let known = table.entry(id).or_insert(movie);
        *known = (*known).min(movie);
    }
    anilist_to_movie.clear();
    for (movie, entries) in movie_to_anime.iter_mut() {
        let is_own = |al: i64| own_films.contains(&(*movie, al));
        if entries.iter().filter_map(|ids| ids.anilist_id).any(is_own) {
            entries.retain(|ids| ids.anilist_id.is_none_or(is_own));
        }
        for al in entries.iter().filter_map(|ids| ids.anilist_id) {
            note(anilist_to_movie, al, *movie);
        }
    }
    let mut own: HashMap<i64, i64> = HashMap::new();
    for (movie, entry) in own_films {
        note(&mut own, *entry, *movie);
    }
    for (entry, movie) in own {
        if entry > 0 {
            anilist_to_movie.insert(entry, movie);
        } else {
            mal_to_movie.insert(-entry, movie);
        }
    }
}

/// Settles the open spans (`"41-"`) of one season, `spans` being sorted by
/// start. The mappings leave the newest cour open and often give its range
/// in a second record too: the closed copy says nothing more and goes. An
/// open span ends where another entry's begins.
fn end_open_spans(spans: &mut Vec<EpisodeSpan>) {
    let all = spans.clone();
    spans.retain(|s| {
        s.is_open()
            || !all.iter().any(|o| {
                o.is_open()
                    && (o.anilist_id, o.tmdb_start, o.anilist_start)
                        == (s.anilist_id, s.tmdb_start, s.anilist_start)
            })
    });
    for s in spans.iter_mut().filter(|s| s.is_open()) {
        let next = all
            .iter()
            .filter(|o| o.anilist_id != s.anilist_id && o.tmdb_start > s.tmdb_start)
            .map(|o| o.tmdb_start)
            .min();
        if let Some(next) = next {
            s.tmdb_end = next - 1;
        }
    }
}

/// The whole file as one `Value`, entry by entry through the builder.
#[cfg(test)]
fn build_cache(data: &serde_json::Value) -> MappingCache {
    let mut builder = CacheBuilder::default();
    if let Some(obj) = data.as_object() {
        for (source_key, targets) in obj {
            if let Some(target_obj) = targets.as_object() {
                builder.add_entry(source_key, target_obj);
            }
        }
    }
    builder.finish()
}

/// Feeds the top-level entries to a `CacheBuilder` as they are read, so
/// only one entry's small `Value` is alive at a time.
struct EntriesVisitor;

impl<'de> serde::de::Visitor<'de> for EntriesVisitor {
    type Value = CacheBuilder;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the mappings object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<CacheBuilder, A::Error> {
        let mut builder = CacheBuilder::default();
        while let Some(source_key) = map.next_key::<String>()? {
            if let serde_json::Value::Object(targets) = map.next_value::<serde_json::Value>()? {
                builder.add_entry(&source_key, &targets);
            }
        }
        Ok(builder)
    }
}

/// The end of a range with none: an identity pivot's, or that of an entry
/// whose last episode the mappings don't know (`"41-"`).
const OPEN_END: i32 = i32::MAX / 2;

/// `"62-77"` → `(62, 77)`; `"5"` → `(5, 5)`; `"41-"` → `(41, OPEN_END)`.
/// `None` for anything else.
fn parse_episode_range(s: &str) -> Option<(i32, i32)> {
    let s = s.trim();
    let (a, b) = match s.split_once('-') {
        Some((a, b)) if b.trim().is_empty() => (a.trim().parse::<i32>().ok()?, OPEN_END),
        Some((a, b)) => (a.trim().parse::<i32>().ok()?, b.trim().parse::<i32>().ok()?),
        None => {
            let n = s.parse::<i32>().ok()?;
            (n, n)
        }
    };
    (a >= 1 && b >= a).then_some((a, b))
}

/// Range pairs `(pivot_start, pivot_end, target_start)` for one target
/// key's `{ "<pivot range>": "<target range>" }` object, in the source
/// key's numbering. Mismatched lengths clamp to the shorter side.
fn range_pairs(value: &serde_json::Value) -> Vec<(i32, i32, i32)> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (pivot, target) in obj {
        let Some((p1, p2)) = parse_episode_range(pivot) else {
            continue;
        };
        let Some((t1, t2)) = target.as_str().and_then(parse_episode_range) else {
            continue;
        };
        let len = (p2 - p1).min(t2 - t1);
        out.push((p1, p1 + len, t1));
    }
    out
}

/// Episode spans one mappings entry contributes, as
/// `(show_season, (show_id, span))` for `show_prefix` (`tmdb_show` or
/// `tvdb_show`; the span's `tmdb_*` fields hold that show's numbers). The
/// source key's numbering is the pivot: an `anidb:` or `mal:` entry maps
/// pivot→anilist and pivot→show separately and the two compose over their
/// overlap. An `anilist:` entry's pivot is AniList's numbering, a show
/// entry's that season's. A pair of open ranges (`{"1-": "41-"}`, an entry
/// whose end isn't known yet) says where the entry starts and gives an open
/// span ([`EpisodeSpan::is_open`]).
fn compose_episode_spans(
    source_key: &str,
    targets: &serde_json::Map<String, serde_json::Value>,
    show_prefix: &str,
) -> Vec<(i32, (i64, EpisodeSpan))> {
    // Identity pivots are unbounded on their own side; the other
    // side's declared ranges bound the overlap.
    // pivot → anilist: (pivot_start, pivot_end, anilist_id, anilist_start)
    let mut to_anilist: Vec<(i32, i32, i64, i32)> = Vec::new();
    // pivot → tmdb: (pivot_start, pivot_end, tmdb_id, season, tmdb_start)
    let mut to_tmdb: Vec<(i32, i32, i64, i32, i32)> = Vec::new();

    if let Some(al) = parse_provider_id(source_key, "anilist") {
        to_anilist.push((1, OPEN_END, al, 1));
    }
    if let Some((tmdb, season)) = parse_show_id(source_key, show_prefix) {
        to_tmdb.push((1, OPEN_END, tmdb, season, 1));
    }
    for (key, value) in targets {
        if let Some(al) = parse_provider_id(key, "anilist") {
            for (p1, p2, t1) in range_pairs(value) {
                to_anilist.push((p1, p2, al, t1));
            }
        } else if let Some((tmdb, season)) = parse_show_id(key, show_prefix) {
            for (p1, p2, t1) in range_pairs(value) {
                to_tmdb.push((p1, p2, tmdb, season, t1));
            }
        }
    }

    let mut out = Vec::new();
    for &(a1, a2, al, al_start) in &to_anilist {
        for &(b1, b2, tmdb, season, tmdb_start) in &to_tmdb {
            let lo = a1.max(b1);
            let hi = a2.min(b2);
            if lo > hi {
                continue;
            }
            out.push((
                season,
                (
                    tmdb,
                    EpisodeSpan {
                        tmdb_start: tmdb_start + (lo - b1),
                        tmdb_end: tmdb_start + (hi - b1),
                        anilist_id: al,
                        anilist_start: al_start + (lo - a1),
                    },
                ),
            ));
        }
    }
    out
}

/// `"tmdb_show:12345:s1"` → `(12345, 1)` for the matching prefix. Season 0
/// when there is no `:sN`.
fn parse_show_id(key: &str, prefix: &str) -> Option<(i64, i32)> {
    let rest = key.strip_prefix(prefix)?.strip_prefix(':')?;
    let mut parts = rest.split(':');
    let id: i64 = parts.next()?.parse().ok()?;
    let season: i32 = parts
        .next()
        .and_then(|s| s.strip_prefix('s'))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    Some((id, season))
}

/// `"anilist:12345"` → `12345` for the matching provider.
fn parse_provider_id(key: &str, provider: &str) -> Option<i64> {
    let rest = key.strip_prefix(provider)?.strip_prefix(':')?;
    let id_str = rest.split(':').next()?;
    id_str.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placements_tell_not_loaded_from_not_listed() {
        let mut loaded = MappingCache::default();
        loaded.anilist_tvdb_placements.insert(
            7,
            vec![TvdbPlacement {
                tvdb_id: 70,
                season: 2,
                episode_offset: Some(0),
                last: Some(12),
            }],
        );
        for expected in [false, true] {
            let listed = placements_if_loaded(Some(&loaded), expected, 7).unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(
                placements_if_loaded(Some(&loaded), expected, 8),
                Some(Vec::new())
            );
        }
        assert_eq!(placements_if_loaded(None, true, 7), None);
        assert_eq!(placements_if_loaded(None, false, 7), Some(Vec::new()));
    }
    use serde_json::json;

    #[test]
    fn parse_provider_id_extracts_matching_prefix_id() {
        assert_eq!(parse_provider_id("anilist:12345", "anilist"), Some(12345));
        assert_eq!(parse_provider_id("mal:67890", "mal"), Some(67890));
    }

    #[test]
    fn parse_provider_id_rejects_wrong_prefix() {
        assert_eq!(parse_provider_id("mal:12345", "anilist"), None);
        assert_eq!(parse_provider_id("anilist:12345", "mal"), None);
    }

    #[test]
    fn parse_provider_id_ignores_trailing_fields_after_id() {
        assert_eq!(
            parse_provider_id("anilist:12345:extra", "anilist"),
            Some(12345)
        );
    }

    #[test]
    fn parse_provider_id_returns_none_on_non_numeric_id() {
        assert_eq!(parse_provider_id("anilist:notanumber", "anilist"), None);
    }

    #[test]
    fn parse_show_id_extracts_show_id_without_season() {
        assert_eq!(parse_show_id("tmdb_show:42", "tmdb_show"), Some((42, 0)));
    }

    #[test]
    fn parse_show_id_extracts_show_id_with_season() {
        assert_eq!(parse_show_id("tmdb_show:42:s3", "tmdb_show"), Some((42, 3)));
        assert_eq!(
            parse_show_id("tvdb_show:100:s1", "tvdb_show"),
            Some((100, 1))
        );
    }

    #[test]
    fn parse_show_id_rejects_wrong_prefix() {
        assert_eq!(parse_show_id("tvdb_show:42", "tmdb_show"), None);
    }

    #[test]
    fn parse_show_id_falls_back_to_zero_season_on_malformed_suffix() {
        assert_eq!(parse_show_id("tmdb_show:42:sX", "tmdb_show"), Some((42, 0)));
    }

    fn seed_map() -> HashMap<(i64, i32), Vec<AnimeIds>> {
        let mut map: HashMap<(i64, i32), Vec<AnimeIds>> = HashMap::new();
        map.insert(
            (100, 1),
            vec![AnimeIds {
                anilist_id: Some(11),
                mal_id: Some(111),
            }],
        );
        map.insert(
            (100, 2),
            vec![AnimeIds {
                anilist_id: Some(22),
                mal_id: Some(222),
            }],
        );
        map.insert(
            (100, 0),
            vec![AnimeIds {
                anilist_id: Some(99),
                mal_id: None,
            }],
        );
        map
    }

    #[test]
    fn lookup_show_returns_exact_season_match() {
        let map = seed_map();
        let results = lookup_show(&map, 100, Some(1));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anilist_id, Some(11));
    }

    #[test]
    fn lookup_show_does_not_answer_a_missing_season_with_specials() {
        let map = seed_map();
        assert!(lookup_show(&map, 100, Some(99)).is_empty());
        let specials = lookup_show(&map, 100, Some(0));
        assert_eq!(specials.len(), 1);
        assert_eq!(specials[0].anilist_id, Some(99));
    }

    #[test]
    fn a_specials_only_entry_keeps_season_zero_and_a_tv_entry_its_season() {
        let mut map = HashMap::new();
        // An OVA listed under Specials only.
        note_tvdb(&mut map, 1, (500, 0));
        // A TV entry listed under Specials (its episode 0) and season 2,
        // in either order.
        note_tvdb(&mut map, 2, (500, 0));
        note_tvdb(&mut map, 2, (500, 2));
        note_tvdb(&mut map, 3, (500, 2));
        note_tvdb(&mut map, 3, (500, 0));
        assert_eq!(map[&1], (500, 0));
        assert_eq!(map[&2], (500, 2));
        assert_eq!(map[&3], (500, 2));
    }

    #[test]
    fn lookup_show_without_season_returns_all_seasons() {
        let map = seed_map();
        let mut results = lookup_show(&map, 100, None);
        results.sort_by_key(|ids| ids.anilist_id.unwrap_or(0));
        assert_eq!(results.len(), 3, "should include all seasons for this show");
    }

    #[test]
    fn lookup_show_without_season_dedupes_same_anilist_id_across_seasons() {
        // One AniList entry split over two TMDB seasons.
        let mut map: HashMap<(i64, i32), Vec<AnimeIds>> = HashMap::new();
        map.insert(
            (200, 1),
            vec![AnimeIds {
                anilist_id: Some(42),
                mal_id: None,
            }],
        );
        map.insert(
            (200, 2),
            vec![AnimeIds {
                anilist_id: Some(42),
                mal_id: None,
            }],
        );
        let results = lookup_show(&map, 200, None);
        assert_eq!(results.len(), 1, "duplicates by AniList id should collapse");
    }

    #[test]
    fn lookup_show_returns_empty_for_unknown_show_id() {
        let map = seed_map();
        assert!(lookup_show(&map, 9999, Some(1)).is_empty());
        assert!(lookup_show(&map, 9999, None).is_empty());
    }

    #[test]
    fn lookup_show_seasons_returns_sorted_pairs() {
        let map = seed_map();
        let pairs = lookup_show_seasons(&map, 100);
        let seasons: Vec<i32> = pairs.iter().map(|(s, _)| *s).collect();
        assert_eq!(seasons, vec![0, 1, 2], "seasons must be sorted ascending");
    }

    #[test]
    fn parse_bytes_on_minimal_anibridge_entry_builds_lookup_tables() {
        let raw = json!({
            "anilist:12345": {
                "mal:67890": {},
                "tmdb_show:200:s1": {},
                "tvdb_show:300:s1": {}
            }
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let cache = parse_bytes(&bytes).expect("parse_bytes should succeed");
        assert_eq!(cache.anilist_to_tmdb.get(&12345), Some(&200));
        assert_eq!(cache.mal_to_tmdb.get(&67890), Some(&200));
        let entry = cache
            .tmdb_to_anime
            .get(&(200, 1))
            .expect("tmdb entry must be present");
        assert_eq!(entry.len(), 1);
        assert_eq!(entry[0].anilist_id, Some(12345));
        assert_eq!(entry[0].mal_id, Some(67890));
    }

    #[test]
    fn a_tmdb_movie_is_indexed_apart_from_the_show_of_the_same_number() {
        // The real records for Princess Mononoke (movie 128), plus an
        // unrelated series whose TMDB show id is also 128.
        let raw = json!({
            "tmdb_movie:128": {
                "anidb:7:R": {"1": "1"},
                "anilist:164": {"1": "1"},
                "mal:164": {"1": "1"},
                "tvdb_movie:791": {"1": "1"}
            },
            "anilist:164": {
                "mal:164": {"1": "1"},
                "tmdb_movie:128": {"1": "1"}
            },
            "tmdb_show:128:s1": {
                "anilist:9001": {"1-12": "1-12"},
                "mal:9001": {"1-12": "1-12"}
            }
        });
        let cache = parse_bytes(&serde_json::to_vec(&raw).unwrap()).unwrap();

        let movie = cache.tmdb_movie_to_anime.get(&128).expect("movie 128");
        assert_eq!(movie.len(), 1, "{movie:?}");
        assert_eq!(movie[0].anilist_id, Some(164));
        assert_eq!(movie[0].mal_id, Some(164));
        assert_eq!(cache.anilist_to_tmdb_movie.get(&164), Some(&128));
        assert_eq!(cache.mal_to_tmdb_movie.get(&164), Some(&128));

        // The show keeps its own table, and neither leaks into the other.
        let show = cache.tmdb_to_anime.get(&(128, 1)).expect("show 128");
        assert_eq!(show[0].anilist_id, Some(9001));
        assert_eq!(cache.anilist_to_tmdb.get(&164), None);
        assert_eq!(cache.anilist_to_tmdb_movie.get(&9001), None);
    }

    #[test]
    fn a_show_seasons_record_pairs_no_movie_with_its_other_entries() {
        // A show's Specials record lists every special beside every movie
        // of the franchise (as the real `tvdb_show:70865:s0` does).
        let raw = json!({
            "tvdb_show:70865:s0": {
                "anilist:155": {"1": "1"},
                "anilist:156": {"2": "1"},
                "tmdb_movie:44587": {"1": "1"},
                "tmdb_movie:44588": {"2": "1"}
            },
            "anilist:155": {"tmdb_movie:44587": {"1": "1"}},
            "anilist:156": {"tmdb_movie:44588": {"1": "1"}}
        });
        let cache = parse_bytes(&serde_json::to_vec(&raw).unwrap()).unwrap();
        let ids = |movie: i64| -> Vec<Option<i64>> {
            cache.tmdb_movie_to_anime[&movie]
                .iter()
                .map(|e| e.anilist_id)
                .collect()
        };
        assert_eq!(ids(44587), vec![Some(155)]);
        assert_eq!(ids(44588), vec![Some(156)]);
        assert_eq!(cache.anilist_to_tmdb_movie.get(&155), Some(&44587));
        assert_eq!(cache.anilist_to_tmdb_movie.get(&156), Some(&44588));
    }

    #[test]
    fn a_movie_with_two_entries_lists_the_lowest_anilist_id_first() {
        // `tmdb_movie:54270` (Revival of Evangelion) is AniList 31 and 32,
        // and 32 also has its own film, 18491. Both answers must not
        // depend on record order.
        let raw = json!({
            "tmdb_movie:54270": {"anilist:32": {}, "anilist:31": {}},
            "anilist:32": {"tmdb_movie:54270": {}, "tmdb_movie:18491": {}},
            "anilist:31": {"tmdb_movie:54270": {}}
        });
        let cache = parse_bytes(&serde_json::to_vec(&raw).unwrap()).unwrap();
        let ids: Vec<Option<i64>> = cache.tmdb_movie_to_anime[&54270]
            .iter()
            .map(|e| e.anilist_id)
            .collect();
        assert_eq!(ids, vec![Some(31), Some(32)]);
        assert_eq!(cache.anilist_to_tmdb_movie.get(&32), Some(&18491));
    }

    /// Records of the real mappings (2026-12-20), cut to the ids the movie
    /// tables read.
    #[test]
    fn a_movie_is_the_entry_whose_own_record_names_it() {
        // 18491 is The End of Evangelion, AniList 32. AniList 31 (Death &
        // Rebirth) has part of the film in it. 1201387 is AniList 171099;
        // 165253 shares its MAL entry.
        let raw = json!({
            "anilist:31": {
                "mal:31": {"1": "1"},
                "tmdb_movie:21832": {"1": "1"},
                "tmdb_movie:54270": {"1": "1"},
                "tmdb_movie:857862": {"1": "1"}
            },
            "anilist:32": {
                "mal:32": {"1": "1"},
                "tmdb_movie:18491": {"1": "1"},
                "tmdb_movie:54270": {"1": "1"}
            },
            "anilist:165253": {"mal:55357": {"1": "1"}, "tmdb_movie:1129610": {"1": "1"}},
            "anilist:171099": {"tmdb_movie:1201387": {"1": "1"}},
            "mal:31": {
                "anilist:31": {"1": "1"},
                "tmdb_movie:21832": {"1": "1"},
                "tmdb_movie:54270": {"1": "1"},
                "tmdb_movie:857862": {"1": "1"}
            },
            "mal:55357": {
                "anilist:165253": {"1": "1"},
                "tmdb_movie:1129610": {"1": "1"},
                "tmdb_movie:1201387": {"2": "1"}
            },
            "tmdb_movie:18491": {
                "anidb:202:R": {"1": "1"},
                "anilist:31": {"1": "1|0"},
                "anilist:32": {"1": "1"},
                "imdb_movie:tt0169858": {"1": "1"},
                "mal:31": {"1": "1|0"},
                "mal:32": {"1": "1"},
                "tmdb_show:890:s0": {"1": "1"},
                "tvdb_movie:2036": {"1": "1"},
                "tvdb_show:70350:s0": {"1": "1"}
            },
            "tmdb_movie:1201387": {"anilist:171099": {"1": "1"}, "mal:55357": {"1": "2"}},
            // Named by no entry's own record: every entry listed stays.
            "anilist:1047": {"mal:1047": {"1": "1"}, "tmdb_movie:1658826": {"1": "1"}},
            "tmdb_movie:10840": {"anilist:1047": {"1": "1"}}
        });
        let cache = parse_bytes(&serde_json::to_vec(&raw).unwrap()).unwrap();
        let ids = |movie: i64| -> Vec<i64> {
            cache.tmdb_movie_to_anime[&movie]
                .iter()
                .filter_map(|e| e.anilist_id)
                .collect()
        };
        assert_eq!(ids(18491), [32]);
        assert_eq!(ids(21832), [31]);
        assert_eq!(ids(54270), [31, 32], "both records name the double bill");
        assert_eq!(ids(1201387), [171099]);
        assert_eq!(ids(1129610), [165253]);
        assert_eq!(ids(10840), [1047]);
        // And back: the film an entry is reported as.
        let film = |al: i64| cache.anilist_to_tmdb_movie.get(&al).copied();
        assert_eq!(film(31), Some(21832));
        assert_eq!(film(32), Some(18491));
        assert_eq!(film(171099), Some(1201387));
        assert_eq!(film(165253), Some(1129610));
        assert_eq!(film(1047), Some(1658826));
        assert_eq!(cache.mal_to_tmdb_movie.get(&31), Some(&21832));
    }

    #[test]
    fn parse_bytes_refuses_json_that_is_not_the_mappings() {
        for body in [
            "[]",
            "[1,2,3]",
            "{}",
            r#"{"message":"API rate limit exceeded"}"#,
            r#"{"$meta":{"schema_version":"3.0.3"}}"#,
        ] {
            let err = parse_bytes(body.as_bytes()).expect_err(body);
            assert!(err.contains("not the mappings file"), "{body}: {err}");
        }
    }

    #[test]
    fn parse_bytes_on_malformed_json_returns_error() {
        let bytes = b"this is not json".to_vec();
        assert!(parse_bytes(&bytes).is_err());
    }

    #[test]
    fn the_entry_by_entry_parse_builds_what_the_whole_file_value_did() {
        // File order matters: `anilist:500` names TVDB 900 s2 before the
        // show's record pairs it with TVDB 901 s1 (first seen wins), and
        // the show season lists 500 before 501. `$meta` is an object but
        // no mapping; `$note` is not an object at all.
        let bytes = br#"{
            "$meta": {"schema_version": "3.0.3", "generated_on": "2026-12-11T17:27:57Z"},
            "$note": "not an object",
            "anidb:1:R": {
                "anilist:290": {"1-13": "1-13"},
                "mal:290": {"1-13": "1-13"},
                "tmdb_show:26209:s1": {"1-13": "1-13"},
                "tvdb_show:72025:s1": {"1-13": "1-13"}
            },
            "anilist:500": {"mal:500": {}, "tvdb_show:900:s2": {"1-12": "1-12"}},
            "anilist:501": {"mal:501": {}, "tvdb_show:900:s2": {"1-12": "13-24"}},
            "tvdb_show:901:s1": {"anilist:500": {"1-12": "1-12"}, "tmdb_movie:77": {}},
            "tmdb_movie:77": {"anilist:500": {}}
        }"#;
        let whole: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let streamed = parse_bytes(bytes).unwrap();
        assert_eq!(streamed, build_cache(&whole));
        assert_eq!(streamed.anilist_to_tvdb.get(&500), Some(&(900, 2)));
        let ids: Vec<Option<i64>> = streamed.tvdb_to_anime[&(900, 2)]
            .iter()
            .map(|e| e.anilist_id)
            .collect();
        assert_eq!(ids, vec![Some(500), Some(501)]);
        assert_eq!(streamed.tmdb_movie_to_anime[&77].len(), 1);
    }

    #[test]
    fn a_root_that_is_not_an_object_is_refused_as_before() {
        for body in ["[]", "[1,2,3]", "123", r#""mappings""#, "null", "true"] {
            let err = parse_bytes(body.as_bytes()).expect_err(body);
            assert_eq!(
                err, "Mappings JSON is not the mappings file: its root is not an object",
                "{body}"
            );
        }
        // Broken JSON is still a parse error, wherever it breaks.
        for body in [
            "this is not json",
            r#"{"anilist:1": {"mal:1""#,
            r#"{"a": {}} x"#,
        ] {
            let err = parse_bytes(body.as_bytes()).expect_err(body);
            assert!(
                err.starts_with("Failed to parse mappings JSON"),
                "{body}: {err}"
            );
        }
    }

    #[test]
    fn parse_bytes_populates_mal_to_anilist_for_paired_entries() {
        // Even with no show named.
        let raw = json!({
            "anilist:12345": {
                "mal:67890": {}
            }
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let cache = parse_bytes(&bytes).expect("parse_bytes should succeed");
        assert_eq!(cache.mal_to_anilist.get(&67890), Some(&12345));
    }

    /// Records copied from the mappings file (2026-12-20), in its order.
    const REAL_RECORDS: &str = include_str!("../../tests/fixtures/anibridge_records.json");

    /// The AniList ids of a TVDB season, and `-mal_id` for a MAL-only entry.
    fn season(cache: &MappingCache, tvdb_id: i64, season: i32) -> Vec<i64> {
        lookup_show(&cache.tvdb_to_anime, tvdb_id, Some(season))
            .iter()
            .map(|e| e.anilist_id.or(e.mal_id.map(|m| -m)).unwrap())
            .collect()
    }

    #[test]
    fn a_mal_id_is_the_entry_its_own_record_names() {
        let cache = parse_bytes(REAL_RECORDS.as_bytes()).unwrap();
        // Saint Seiya's TMDB record names its MAL id beside the Hades OVA's
        // AniList id (1253), and Monogatari's Specials list ten entries.
        for (mal, anilist) in [(1254, 1254), (1253, 1253), (15689, 15689), (17074, 17074)] {
            assert_eq!(cache.mal_to_anilist.get(&mal), Some(&anilist), "MAL {mal}");
        }
        // The End of Evangelion: its own records don't pair the ids, its
        // AniDB record names just these two.
        assert_eq!(cache.mal_to_anilist.get(&32), Some(&32));
    }

    #[test]
    fn a_mal_id_two_records_put_in_different_places_is_left_unpaired() {
        let cache = parse_bytes(REAL_RECORDS.as_bytes()).unwrap();
        // Golden Kamuy's first season (MAL 36028): its own record says the
        // second season's AniList entry, TVDB's first season the first's.
        assert_eq!(cache.mal_to_anilist.get(&36028), None);
        assert_eq!(cache.mal_to_anilist.get(&37989), Some(&102977));
        // Kono Oto Tomare's two cours (AniList 103302 is MAL 38080, 108891
        // is 38889) are swapped in their own records.
        assert_eq!(cache.mal_to_anilist.get(&38080), None);
        assert_eq!(cache.mal_to_anilist.get(&38889), None);
    }

    #[test]
    fn a_mal_id_with_one_contradicted_entry_does_not_answer_with_the_other() {
        let cache = parse_bytes(REAL_RECORDS.as_bytes()).unwrap();
        // Space Dandy (MAL 20057 is AniList 20057): its own record names the
        // second season (20666) too, and TVDB's record contradicts only the
        // right one.
        assert_eq!(cache.mal_to_anilist.get(&20057), None);
        assert_eq!(cache.mal_to_anilist.get(&23327), None);
        // Neither season carries the other's MAL id, and no MAL-only copy
        // stands beside them.
        assert_eq!(season(&cache, 272849, 1), [20057, 20666]);
        let ids = lookup_show(&cache.tvdb_to_anime, 272849, Some(1));
        assert!(ids.iter().all(|e| e.mal_id.is_none()), "{ids:?}");
    }

    #[test]
    fn a_mal_entry_anilist_splits_answers_with_the_first_part() {
        let raw = json!({
            "anilist:901": {"mal:70": {"1-12": "1-12"}},
            "anilist:902": {"mal:70": {"1-12": "13-24"}},
            "mal:70": {"anilist:901": {"1-12": "1-12"}, "anilist:902": {"13-24": "1-12"}}
        });
        let cache = build_cache(&raw);
        assert_eq!(cache.mal_to_anilist.get(&70), Some(&901));
    }

    #[test]
    fn a_tvdb_season_holds_its_own_entries_only() {
        let cache = parse_bytes(REAL_RECORDS.as_bytes()).unwrap();
        // TMDB keeps all of Jujutsu Kaisen as season 1, whose record names
        // the three entries beside TVDB's three seasons.
        assert_eq!(season(&cache, 377543, 2), [145064]);
        assert_eq!(season(&cache, 377543, 3), [172463]);
        // Season 1 may be TMDB's, which is all of them.
        assert_eq!(season(&cache, 377543, 1), [113415, 145064, 172463]);
        // Golden Kamuy: neither the other season nor a MAL id of these two.
        assert_eq!(season(&cache, 338455, 1), [99699]);
        assert_eq!(season(&cache, 338455, 2), [102977]);
        // An entry carries its own MAL id, or none.
        let ids = |tvdb_id, season| lookup_show(&cache.tvdb_to_anime, tvdb_id, Some(season));
        assert_eq!(ids(377543, 2)[0].mal_id, Some(51009));
        assert_eq!(ids(338455, 2)[0].mal_id, Some(37989));
        assert_eq!(ids(338455, 1)[0].mal_id, None);
    }

    #[test]
    fn a_tvdb_season_keeps_what_only_other_records_place_there() {
        let cache = parse_bytes(REAL_RECORDS.as_bytes()).unwrap();
        // Kono Oto Tomare's second cour (AniList 108891): only its AniDB
        // record names the season.
        assert_eq!(season(&cache, 358181, 1), [103302, 108891]);

        let raw = json!({
            // The show's own records place AniList 1 in season 1, so what
            // AniDB says of season 2 doesn't count.
            "anidb:9:R": {"anilist:1": {}, "tvdb_show:80:s1": {}, "tvdb_show:80:s2": {}},
            "anilist:1": {"tvdb_show:80:s1": {}},
            "anilist:2": {"tvdb_show:80:s2": {}},
            // Only a TMDB season of another number names TVDB's season 3.
            "tmdb_show:70:s1": {"anilist:3": {}, "tvdb_show:80:s3": {}}
        });
        let cache = build_cache(&raw);
        assert_eq!(season(&cache, 80, 1), [1]);
        assert_eq!(season(&cache, 80, 2), [2]);
        assert_eq!(season(&cache, 80, 3), [3], "no title search for it");
    }

    #[test]
    fn a_mal_only_entry_is_not_listed_beside_an_anilist_entry() {
        let raw = json!({
            "mal:71": {"tvdb_show:81:s1": {}, "tvdb_show:81:s2": {}},
            "anilist:5": {"tvdb_show:81:s2": {}}
        });
        let cache = build_cache(&raw);
        assert_eq!(season(&cache, 81, 1), [-71]);
        assert_eq!(season(&cache, 81, 2), [5]);
    }

    #[test]
    fn the_specials_keep_what_only_mal_lists() {
        let cache = parse_bytes(REAL_RECORDS.as_bytes()).unwrap();
        let specials = |tvdb_id| {
            let mut entries = season(&cache, tvdb_id, 0);
            entries.sort_unstable();
            entries
        };
        // Tensei Shitara Slime Datta Ken: AniList has no entry for the five
        // MAL ids, each on a special of its own.
        assert_eq!(
            specials(352408),
            [
                -59493, -58592, -49318, -45753, -39607, 106509, 108511, 139498, 161802
            ]
        );
        // Re:Zero: two of those, but not MAL 42364, which is AniList 120700,
        // nor 38414, on the same special as 100049.
        assert_eq!(
            specials(305089),
            [-41590, -39921, 21780, 21891, 100049, 120700, 128306, 182417]
        );
    }

    #[test]
    fn a_mal_only_special_needs_an_episode_to_itself() {
        let raw = json!({
            "mal:74": {"tvdb_show:82:s0": {}},
            "tvdb_show:82:s0": {
                "anilist:6": {"1-4": "1-4"},
                "mal:72": {"2": "1"},
                "mal:73": {"5": "1"},
                "mal:75": {"4-5": "1-2"}
            },
            // A regular season's is the show itself, numbered differently.
            "tvdb_show:82:s1": {
                "anilist:7": {"1-12": "1-12"},
                "mal:73": {"13": "1"},
                "mal:76": {"14": "1"}
            }
        });
        let cache = build_cache(&raw);
        assert_eq!(season(&cache, 82, 0), [6, -73]);
        assert_eq!(season(&cache, 82, 1), [7]);
    }

    #[test]
    fn parse_bytes_skips_mal_to_anilist_when_pair_incomplete() {
        let mal_only = json!({
            "mal:67890": {
                "tmdb_show:200:s1": {}
            }
        });
        let bytes = serde_json::to_vec(&mal_only).unwrap();
        let cache = parse_bytes(&bytes).expect("parse_bytes should succeed");
        assert!(cache.mal_to_anilist.is_empty());
    }

    #[test]
    fn parse_bytes_skips_entries_without_anime_ids() {
        // Beside a real entry: a file holding nothing else is refused.
        let raw = json!({
            "tmdb_show:500:s1": {
                "tvdb_show:600:s1": {}
            },
            "anilist:1": {"tmdb_show:700:s1": {}}
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let cache = parse_bytes(&bytes).unwrap();
        assert!(
            !cache.tmdb_to_anime.contains_key(&(500, 1)),
            "anime-less entries should not be indexed"
        );
        assert!(cache.tmdb_to_anime.contains_key(&(700, 1)));
    }

    use std::time::SystemTime;

    /// Point `RYOKAN_ANIBRIDGE_CACHE_DIR` at a fresh tempdir while both are
    /// held.
    fn anibridge_cache_tmpdir() -> (tempfile::TempDir, tokio::sync::MutexGuard<'static, ()>) {
        let guard = super::ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        unsafe {
            std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", tmp.path());
        }
        (tmp, guard)
    }

    #[test]
    fn refresh_interval_constant_is_exactly_24_hours() {
        assert_eq!(REFRESH_INTERVAL, std::time::Duration::from_secs(86400));
    }

    #[test]
    fn cache_file_path_uses_env_var_override_when_set() {
        let (tmp, _guard) = anibridge_cache_tmpdir();
        let path = cache_file_path();
        assert_eq!(path, tmp.path().join("mappings.json"));
    }

    #[test]
    fn meta_file_path_is_sibling_of_cache_file_with_meta_extension() {
        let _tmp = anibridge_cache_tmpdir();
        let cache = cache_file_path();
        let meta = meta_file_path();
        assert_eq!(cache.parent(), meta.parent(), "both files share a parent");
        assert!(
            meta.to_string_lossy().ends_with(".meta.json"),
            "meta path must end in .meta.json (got {meta:?})"
        );
    }

    #[test]
    fn read_fresh_disk_cache_returns_none_when_file_missing() {
        let _tmp = anibridge_cache_tmpdir();
        assert!(read_fresh_disk_cache().is_none());
    }

    #[test]
    fn write_disk_cache_round_trips_through_read_fresh() {
        let _tmp = anibridge_cache_tmpdir();
        let payload = b"{\"key\": \"value\"}";
        write_disk_cache(payload).expect("write succeeds");
        let read = read_fresh_disk_cache().expect("fresh read returns Some");
        assert_eq!(read.as_slice(), payload, "round-trip exact bytes");
        let parent = cache_file_path().parent().unwrap().to_path_buf();
        let stragglers: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("tmp"))
            .collect();
        assert!(stragglers.is_empty(), "no .tmp file left behind");
    }

    #[test]
    fn read_fresh_disk_cache_returns_none_when_stale() {
        let _tmp = anibridge_cache_tmpdir();
        let payload = b"stale";
        write_disk_cache(payload).expect("write");
        let path = cache_file_path();
        let two_days_ago = SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        let f = std::fs::File::open(&path).expect("open");
        f.set_modified(two_days_ago).expect("set_modified");
        drop(f);
        assert!(
            read_fresh_disk_cache().is_none(),
            "stale cache must read as None"
        );
        let bytes = read_disk_cache_unconditional().expect("unconditional");
        assert_eq!(bytes.as_slice(), payload);
    }

    #[test]
    fn read_disk_cache_meta_returns_none_when_missing() {
        let _tmp = anibridge_cache_tmpdir();
        assert!(read_disk_cache_meta().is_none());
    }

    #[test]
    fn write_then_read_disk_cache_meta_round_trips_etag_and_last_modified() {
        let _tmp = anibridge_cache_tmpdir();
        let meta = DiskCacheMeta {
            etag: Some("\"abc123\"".into()),
            last_modified: Some("Mon, 01 Apr 2025 00:00:00 GMT".into()),
        };
        write_disk_cache_meta(&meta).expect("write meta");
        let read = read_disk_cache_meta().expect("read meta");
        assert_eq!(read.etag.as_deref(), Some("\"abc123\""));
        assert_eq!(
            read.last_modified.as_deref(),
            Some("Mon, 01 Apr 2025 00:00:00 GMT")
        );
    }

    #[test]
    fn touch_disk_cache_updates_mtime_to_recent() {
        let _tmp = anibridge_cache_tmpdir();
        write_disk_cache(b"x").expect("write");
        let path = cache_file_path();
        let old = SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(read_fresh_disk_cache().is_none());

        touch_disk_cache().expect("touch succeeds");

        assert!(
            read_fresh_disk_cache().is_some(),
            "post-touch cache must be fresh"
        );
    }

    #[test]
    fn read_disk_cache_unconditional_ignores_mtime_freshness() {
        let _tmp = anibridge_cache_tmpdir();
        let payload = b"contents";
        write_disk_cache(payload).expect("write");
        let path = cache_file_path();
        let way_old = SystemTime::now() - std::time::Duration::from_secs(7 * 86400);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(way_old)
            .unwrap();
        assert!(read_fresh_disk_cache().is_none(), "fresh must reject stale");
        let read = read_disk_cache_unconditional().expect("unconditional returns Some");
        assert_eq!(read.as_slice(), payload);
    }

    /// Point the mappings URL at `server_url` and the cache dir at a
    /// tempdir, holding `ENV_LOCK` (plain `cargo test`, as under
    /// `cargo llvm-cov`, runs tests on threads that share the env).
    async fn anibridge_e2e_env(
        server_url: &str,
    ) -> (tokio::sync::MutexGuard<'static, ()>, tempfile::TempDir) {
        let guard = super::ENV_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        unsafe {
            std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", tmp.path());
            std::env::set_var(
                "RYOKAN_ANIBRIDGE_MAPPINGS_URL",
                format!("{server_url}/mappings.min.json"),
            );
        }
        (guard, tmp)
    }

    #[tokio::test]
    async fn a_download_that_is_not_the_mappings_keeps_the_cache_on_disk() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;
        let good = br#"{"tmdb_show:42:s1":{"anilist:1234":{}}}"#;
        write_disk_cache(good).expect("seed a good disk cache");
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;

        let err = download_parse_and_persist(false)
            .await
            .expect_err("an empty object is not the mappings");
        assert!(err.contains("not the mappings file"), "{err}");
        assert_eq!(
            read_disk_cache_unconditional().as_deref(),
            Some(&good[..]),
            "the cache on disk is untouched"
        );
    }

    #[tokio::test]
    async fn download_parse_and_persist_200_path_returns_parsed_cache_and_writes_disk() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let mappings = serde_json::json!({
            "tmdb_show:42:s1": {
                "anilist:1234": {},
                "mal:5678": {},
            }
        });
        let body_bytes = serde_json::to_vec(&mappings).unwrap();
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"v1\"")
                    .insert_header("Last-Modified", "Mon, 01 Apr 2025 00:00:00 GMT")
                    .set_body_bytes(body_bytes.clone()),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        let Download::Fresh(cache) = download_parse_and_persist(false)
            .await
            .expect("download succeeds")
        else {
            panic!("a 200 is fresh tables");
        };
        assert!(
            cache.tmdb_to_anime.contains_key(&(42, 1)),
            "TMDB show 42 season 1 must be indexed"
        );
        let on_disk = read_disk_cache_unconditional().expect("disk cache present");
        assert_eq!(on_disk, body_bytes);
        let meta = read_disk_cache_meta().expect("disk meta present");
        assert_eq!(meta.etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            meta.last_modified.as_deref(),
            Some("Mon, 01 Apr 2025 00:00:00 GMT")
        );
    }

    #[tokio::test]
    async fn download_parse_and_persist_304_path_reads_disk_and_touches_mtime() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // 304 only for the matching If-None-Match.
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .and(header("If-None-Match", "\"v1\""))
            .respond_with(
                ResponseTemplate::new(304)
                    .insert_header("ETag", "\"v1\"")
                    .insert_header("Last-Modified", "Tue, 02 Apr 2025 00:00:00 GMT"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        // An older mtime, so the touch shows.
        let cached_bytes = serde_json::to_vec(&serde_json::json!({
            "tmdb_show:99:s1": {"anilist:111": {}}
        }))
        .unwrap();
        write_disk_cache(&cached_bytes).expect("seed cache");
        write_disk_cache_meta(&DiskCacheMeta {
            etag: Some("\"v1\"".into()),
            last_modified: Some("Mon, 01 Apr 2025 00:00:00 GMT".into()),
        })
        .expect("seed meta");
        let path = cache_file_path();
        let two_hours_ago = SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();

        let Download::Fresh(cache) = download_parse_and_persist(false)
            .await
            .expect("304 path returns parsed cache")
        else {
            panic!("a 304 with nothing loaded parses the disk copy");
        };
        assert!(
            cache.tmdb_to_anime.contains_key(&(99, 1)),
            "304 path must parse disk-cached mappings"
        );
        let new_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            new_mtime > two_hours_ago,
            "304 path must update mtime after success"
        );
        let meta = read_disk_cache_meta().expect("meta present");
        assert_eq!(
            meta.last_modified.as_deref(),
            Some("Tue, 02 Apr 2025 00:00:00 GMT"),
            "304 path must persist refreshed Last-Modified"
        );
    }

    #[tokio::test]
    async fn download_parse_and_persist_304_with_no_cached_bytes_errors_clearly() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // An unconditional 304, to reach the missing-copy branch.
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(304))
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        let err = download_parse_and_persist(false)
            .await
            .expect_err("must error without cached bytes");
        assert!(
            err.contains("304") || err.contains("disk cache is missing"),
            "error must surface the 304-without-cache shape: got {err:?}"
        );
    }

    #[tokio::test]
    async fn download_parse_and_persist_200_with_only_etag_persists_meta() {
        // One validator is enough.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body_bytes = serde_json::to_vec(&serde_json::json!({
            "tmdb_show:1:s1": {"anilist:1": {}}
        }))
        .unwrap();
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"only-etag\"")
                    .set_body_bytes(body_bytes),
            )
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        download_parse_and_persist(false).await.expect("succeeds");
        let meta = read_disk_cache_meta()
            .expect("meta must be persisted when at least one validator is present");
        assert_eq!(meta.etag.as_deref(), Some("\"only-etag\""));
        assert!(meta.last_modified.is_none());
    }

    #[tokio::test]
    async fn download_parse_and_persist_304_with_only_last_modified_refreshes_meta() {
        // One validator is enough on a 304 too.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(
                ResponseTemplate::new(304)
                    .insert_header("Last-Modified", "Wed, 03 Apr 2025 00:00:00 GMT"),
            )
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        let cached_bytes = serde_json::to_vec(&serde_json::json!({
            "tmdb_show:99:s1": {"anilist:111": {}}
        }))
        .unwrap();
        write_disk_cache(&cached_bytes).expect("seed cache");
        write_disk_cache_meta(&DiskCacheMeta {
            etag: Some("\"v1\"".into()),
            last_modified: Some("Mon, 01 Apr 2025 00:00:00 GMT".into()),
        })
        .expect("seed meta");

        download_parse_and_persist(false)
            .await
            .expect("304 succeeds");
        let meta = read_disk_cache_meta().expect("meta still present after 304");
        assert_eq!(
            meta.last_modified.as_deref(),
            Some("Wed, 03 Apr 2025 00:00:00 GMT"),
            "304 path must persist refreshed Last-Modified even without ETag"
        );
    }

    #[tokio::test]
    async fn download_parse_and_persist_5xx_path_returns_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        let err = download_parse_and_persist(false)
            .await
            .expect_err("5xx must produce an error");
        assert!(
            err.contains("503") || err.contains("HTTP"),
            "error must surface the HTTP status: got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_download_falls_back_to_the_stale_disk_copy() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;
        let _cache = TEST_CACHE_LOCK.lock().await;
        clear_cache_for_tests().await;
        write_disk_cache(br#"{"anilist:1234":{"mal:5678":{},"tvdb_show:42:s1":{}}}"#).unwrap();
        let two_days_ago = SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        std::fs::File::open(cache_file_path())
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();

        assert!(ensure_loaded().await, "yesterday's copy beats none");
        assert_eq!(lookup_anilist_by_mal(5678).await, Some(1234));
        assert_eq!(lookup_by_tvdb(42, Some(1)).await.len(), 1);
        let mtime = std::fs::metadata(cache_file_path())
            .unwrap()
            .modified()
            .unwrap();
        let age = SystemTime::now().duration_since(mtime).unwrap();
        assert!(
            age > std::time::Duration::from_secs(86400),
            "the copy stays stale, so the next start still tries GitHub first"
        );
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_failed_download_is_not_tried_again_for_a_minute() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;
        let _cache = TEST_CACHE_LOCK.lock().await;
        clear_cache_for_tests().await;
        assert!(!ensure_loaded().await);
        assert!(!ensure_loaded().await);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // A minute later the next caller tries again.
        *LAST_FAILED_DOWNLOAD.lock().unwrap() =
            std::time::Instant::now().checked_sub(DOWNLOAD_RETRY_AFTER + Duration::from_secs(1));
        assert!(!ensure_loaded().await);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // An explicit reload never waits.
        assert!(!reload().await);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_304_keeps_the_loaded_tables_without_reading_the_disk_copy() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .and(header("If-None-Match", "\"v1\""))
            .respond_with(ResponseTemplate::new(304).insert_header("ETag", "\"v2\""))
            .expect(1)
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;
        let _cache = TEST_CACHE_LOCK.lock().await;
        seed_mal_to_anilist_for_tests(&[(5678, 1234)]).await;
        // Garbage on disk: a re-parse would fail the reload.
        let garbage = b"not the mappings";
        assert!(parse_bytes(garbage).is_err());
        write_disk_cache(garbage).unwrap();
        write_disk_cache_meta(&DiskCacheMeta {
            etag: Some("\"v1\"".into()),
            last_modified: None,
        })
        .unwrap();
        let two_hours_ago = SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        std::fs::File::open(cache_file_path())
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();

        assert!(reload().await, "a 304 with tables loaded is a success");
        assert_eq!(lookup_anilist_by_mal(5678).await, Some(1234), "tables kept");
        let mtime = std::fs::metadata(cache_file_path())
            .unwrap()
            .modified()
            .unwrap();
        assert!(mtime > two_hours_ago, "the copy is fresh again");
        assert_eq!(
            read_disk_cache_meta().unwrap().etag.as_deref(),
            Some("\"v2\""),
            "the 304's validator is kept"
        );
        clear_cache_for_tests().await;
    }

    fn zstd(json: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(json, ruzstd::encoding::CompressionLevel::Fastest)
    }

    /// A zstd frame of `blocks` RLE blocks, each 128 KiB of spaces in
    /// four bytes, so a test can decode past the cap without sending it.
    fn rle_zstd_frame(blocks: usize) -> Vec<u8> {
        let mut frame = ZSTD_MAGIC.to_vec();
        // No content size, checksum or dictionary; a 128 KiB window.
        frame.extend_from_slice(&[0x00, 7 << 3]);
        for i in 0..blocks {
            // Last-block flag, type 1 (RLE), 128 KiB.
            let header = u32::from(i + 1 == blocks) | (1 << 1) | ((128 << 10) << 3);
            frame.extend_from_slice(&header.to_le_bytes()[..3]);
            frame.push(b' ');
        }
        frame
    }

    #[tokio::test]
    async fn a_zstd_download_is_decoded_and_its_json_kept_on_disk() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let json = serde_json::to_vec(&serde_json::json!({
            "anilist:1234": {"mal:5678": {}, "tvdb_show:42:s1": {}, "tmdb_show:77:s1": {}},
            "anilist:1235": {"mal:5679": {}, "tvdb_show:42:s2": {}, "tmdb_show:77:s2": {}},
            "anilist:1236": {"mal:5680": {}, "tvdb_show:42:s3": {}, "tmdb_show:77:s3": {}},
        }))
        .unwrap();
        let body = zstd(&json);
        assert!(body.starts_with(&ZSTD_MAGIC) && body.len() < json.len());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"zst\"")
                    .insert_header("Content-Type", "application/octet-stream")
                    .set_body_bytes(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;
        let _cache = TEST_CACHE_LOCK.lock().await;
        clear_cache_for_tests().await;

        assert!(reload().await, "a zstd body loads");
        assert_eq!(lookup_anilist_by_mal(5679).await, Some(1235));
        assert_eq!(lookup_by_tvdb(42, Some(3)).await.len(), 1);
        assert_eq!(lookup_tmdb_seasons(77).await.len(), 3);
        assert_eq!(
            read_disk_cache_unconditional().as_deref(),
            Some(&json[..]),
            "the disk copy is the JSON, as before"
        );
        assert_eq!(
            read_disk_cache_meta().unwrap().etag.as_deref(),
            Some("\"zst\"")
        );
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_zstd_body_past_the_cap_is_refused_and_the_tables_stay() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 513 blocks of 128 KiB: 2 KB sent, 128 KiB past the cap decoded.
        let body = rle_zstd_frame(MAPPINGS_BODY_CAP / (128 << 10) + 1);
        assert!(body.len() < 4096);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;
        let _cache = TEST_CACHE_LOCK.lock().await;
        seed_mal_to_anilist_for_tests(&[(5678, 1234)]).await;
        let good = br#"{"anilist:1234":{"mal:5678":{}}}"#;
        write_disk_cache(good).unwrap();

        let err = download_parse_and_persist(true)
            .await
            .expect_err("past the cap");
        assert!(err.contains("cap"), "{err}");
        assert!(!reload().await, "the reload fails");
        assert_eq!(lookup_anilist_by_mal(5678).await, Some(1234), "tables kept");
        assert_eq!(
            read_disk_cache_unconditional().as_deref(),
            Some(&good[..]),
            "the disk copy is untouched"
        );
        clear_cache_for_tests().await;
    }

    #[test]
    fn zstd_decoding_stops_just_past_the_cap_and_reads_every_frame() {
        let json = br#"{"anilist:1234":{"mal:5678":{}},"anilist:1235":{"mal:5679":{}}}"#;
        let one = zstd(json);
        assert_eq!(decode_mappings_body(one.clone(), json.len()).unwrap(), json);
        let err = decode_mappings_body(one.clone(), json.len() - 1).unwrap_err();
        assert!(err.contains("cap"), "{err}");

        let two = [one.clone(), one].concat();
        assert_eq!(
            decode_mappings_body(two.clone(), 2 * json.len()).unwrap(),
            [&json[..], &json[..]].concat()
        );
        assert!(decode_mappings_body(two, 2 * json.len() - 1).is_err());

        // Not zstd: passed through as it came.
        assert_eq!(decode_mappings_body(json.to_vec(), 1).unwrap(), json);
        // A truncated frame is an error, not a short file.
        let cut = zstd(json);
        assert!(decode_mappings_body(cut[..cut.len() - 3].to_vec(), 1 << 20).is_err());
    }
}

#[cfg(test)]
mod episode_span_tests {
    use super::*;
    use serde_json::json;

    fn spans(cache: &MappingCache, tmdb: i64, season: i32) -> Vec<EpisodeSpan> {
        cache
            .tmdb_episode_spans
            .get(&(tmdb, season))
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn anidb_keyed_entry_composes_offset_seasons() {
        // The real shape of anidb:69, a 91-episode AniList entry TMDB
        // splits into seasons.
        let data = json!({
            "anidb:69:R": {
                "anilist:69": {"1-91": "1-91"},
                "tmdb_show:37854:s1": {"1-61": "1-61"},
                "tmdb_show:37854:s2": {"62-77": "1-16"},
                "tmdb_show:37854:s3": {"78-91": "1-14"}
            }
        });
        let cache = build_cache(&data);
        let s2 = spans(&cache, 37854, 2);
        assert_eq!(
            s2,
            vec![EpisodeSpan {
                tmdb_start: 1,
                tmdb_end: 16,
                anilist_id: 69,
                anilist_start: 62
            }]
        );
        assert_eq!(map_tmdb_episode(&s2, 5), Some((69, 66)));
        assert_eq!(map_tmdb_episode(&s2, 17), None, "past the season's end");
        let s3 = spans(&cache, 37854, 3);
        assert_eq!(map_tmdb_episode(&s3, 1), Some((69, 78)));
        assert_eq!(
            map_tmdb_episode(&spans(&cache, 37854, 1), 61),
            Some((69, 61))
        );
    }

    #[test]
    fn anidb_ids_index_every_anilist_entry_either_side_names() {
        let data = json!({
            // One AniDB anime, two AniList cours, plus its specials key.
            "anidb:100:R": {"anilist:202": {"13-24": "1-12"}, "anilist:201": {"1-12": "1-12"}},
            "anidb:100:S": {"anilist:203": {"1": "1"}},
            // An AniList record naming its AniDB anime.
            "anilist:300": {"anidb:101:R": {"1-12": "1-12"}, "mal:300": {"1-12": "1-12"}},
            // No AniList entry: not indexed.
            "anidb:102:R": {"mal:9": {"1": "1"}}
        });
        let cache = build_cache(&data);
        assert_eq!(cache.anidb_to_anilist.get(&100), Some(&vec![201, 202, 203]));
        assert_eq!(cache.anidb_to_anilist.get(&101), Some(&vec![300]));
        assert_eq!(cache.anidb_to_anilist.get(&102), None);
    }

    /// Two sources that place an entry at the same episode are one
    /// placement, to the last episode either gives it.
    #[test]
    fn a_placement_two_sources_give_is_one() {
        let cache = build_cache(&json!({
            "anilist:7": {"tvdb_show:70:s2": {"1-10": "13-22"}},
            "mal:8": {"anilist:7": {"1-12": "1-12"}, "tvdb_show:70:s2": {"1-12": "13-24"}}
        }));
        assert_eq!(
            cache.anilist_tvdb_placements[&7],
            [TvdbPlacement {
                tvdb_id: 70,
                season: 2,
                episode_offset: Some(12),
                last: Some(24),
            }]
        );
    }

    #[test]
    fn tvdb_placements_carry_each_entrys_episode_offset() {
        // The real shapes: Steel Ball Run's second entry is s06e02-e12, an
        // anidb-keyed entry composes through its pivot, and a list range
        // (`"7,12-13"`) names the season without an offset.
        let data = json!({
            "anilist:210482": {
                "tvdb_show:262954:s6": {"1-11": "2-12"}
            },
            "anidb:69:R": {
                "anilist:69": {"1-91": "1-91"},
                "tvdb_show:81797:s2": {"62-77": "1-16"}
            },
            "anilist:18397": {
                "tvdb_show:267440:s0": {"1-3": "7,12-13"}
            },
            // A show's record lists every entry beside every season: only
            // the composed ranges place them.
            "tmdb_show:95479:s1": {
                "anilist:113415": {"1-24": "1-24"},
                "anilist:145064": {"25-47": "1-23"},
                "tvdb_show:377543:s1": {"1-24": "1-24"},
                "tvdb_show:377543:s2": {"25-47": "1-23"}
            }
        });
        let cache = build_cache(&data);
        let placements = |id| {
            cache
                .anilist_tvdb_placements
                .get(&id)
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(
            placements(210482),
            [TvdbPlacement {
                tvdb_id: 262954,
                season: 6,
                episode_offset: Some(1),
                last: Some(12)
            }]
        );
        assert_eq!(
            placements(69),
            [TvdbPlacement {
                tvdb_id: 81797,
                season: 2,
                episode_offset: Some(-61),
                last: Some(16)
            }]
        );
        assert_eq!(
            placements(18397),
            [TvdbPlacement {
                tvdb_id: 267440,
                season: 0,
                episode_offset: None,
                last: None
            }]
        );
        let placed = |season, last| TvdbPlacement {
            tvdb_id: 377543,
            season,
            episode_offset: Some(0),
            last: Some(last),
        };
        assert_eq!(placements(113415), [placed(1, 24)]);
        assert_eq!(placements(145064), [placed(2, 23)]);

        // The ranges themselves, by TVDB season.
        let on_tvdb =
            |show, season, ep| map_tmdb_episode(cache.tvdb_episode_spans.get(&(show, season))?, ep);
        assert_eq!(on_tvdb(262954, 6, 2), Some((210482, 1)));
        assert_eq!(on_tvdb(81797, 2, 1), Some((69, 62)));
        assert_eq!(on_tvdb(377543, 2, 23), Some((145064, 23)));
        assert_eq!(on_tvdb(377543, 2, 24), None);
        assert_eq!(on_tvdb(267440, 0, 7), None);
    }

    /// An entry whose last episode the mappings don't know yet has open
    /// ranges on both sides. TVDB places it at its offset.
    #[test]
    fn an_open_range_places_an_entry_on_tvdb() {
        let data = json!({
            "anilist:185874": {
                "tmdb_show:30984:s2": {"1-": "41-"},
                "tvdb_show:74796:s17": {"1-": "41-"}
            },
            "tvdb_show:355774:s4": {
                "anilist:199221": {"25-": "1-"}
            }
        });
        let cache = build_cache(&data);
        let placed = |tvdb_id, season, offset| TvdbPlacement {
            tvdb_id,
            season,
            episode_offset: Some(offset),
            last: None,
        };
        assert_eq!(
            cache.anilist_tvdb_placements.get(&185874),
            Some(&vec![placed(74796, 17, 40)])
        );
        assert_eq!(
            cache.anilist_tvdb_placements.get(&199221),
            Some(&vec![placed(355774, 4, 24)])
        );
    }

    #[test]
    fn split_cour_season_yields_two_spans_in_order() {
        // One TMDB season, two AniList entries (Part 1 / Part 2).
        let data = json!({
            "anidb:100:R": {
                "anilist:1001": {"1-12": "1-12"},
                "tmdb_show:500:s3": {"1-12": "1-12"}
            },
            "anidb:101:R": {
                "anilist:1002": {"1-12": "1-12"},
                "tmdb_show:500:s3": {"1-12": "13-24"}
            }
        });
        let cache = build_cache(&data);
        let s3 = spans(&cache, 500, 3);
        assert_eq!(s3.len(), 2);
        assert_eq!(
            (s3[0].tmdb_start, s3[0].tmdb_end, s3[0].anilist_id),
            (1, 12, 1001)
        );
        assert_eq!(
            (s3[1].tmdb_start, s3[1].tmdb_end, s3[1].anilist_id),
            (13, 24, 1002)
        );
        assert_eq!(map_tmdb_episode(&s3, 18), Some((1002, 6)));
        assert_eq!(map_tmdb_episode(&s3, 12), Some((1001, 12)));
    }

    /// The mappings' records for Mushoku Tensei II, which AniList counts
    /// with its episode 0, and Part 2, which follows it in TVDB's season 2.
    fn counted_with_an_episode_zero() -> serde_json::Value {
        json!({
            "anilist:146065": {
                "mal:51179": {"2-13": "1-12"},
                "mal:55818": {"1": "1"},
                "tmdb_show:94664:s0": {"1": "2"},
                "tmdb_show:94664:s2": {"2-13": "1-12"},
                "tvdb_show:371310:s0": {"1": "2"},
                "tvdb_show:371310:s2": {"2-13": "1-12"}
            },
            "anilist:166873": {
                "mal:55888": {"1-12": "1-12"},
                "tmdb_show:94664:s2": {"1-12": "13-24"},
                "tvdb_show:371310:s2": {"1-12": "13-24"}
            },
            "tvdb_show:371310:s2": {
                "anilist:146065": {"1-12": "2-13"},
                "anilist:166873": {"13-24": "1-12"}
            }
        })
    }

    #[test]
    fn an_entry_counted_with_its_episode_zero_is_numbered_from_one() {
        let cache = build_cache(&counted_with_an_episode_zero());
        assert_eq!(cache.counted_with_zero, HashMap::from([(146065, 13)]));
        let offset = |al: i64, season| {
            cache.anilist_tvdb_placements[&al]
                .iter()
                .find(|p| p.season == season)
                .and_then(|p| p.episode_offset)
        };
        assert_eq!(offset(146065, 2), Some(0));
        assert_eq!(offset(166873, 2), Some(12));
        // TMDB's season 2 reads the same way, its last episode included.
        let s2 = spans(&cache, 94664, 2);
        assert_eq!(map_tmdb_episode(&s2, 1), Some((146065, 1)));
        assert_eq!(map_tmdb_episode(&s2, 12), Some((146065, 12)));
        assert_eq!(map_tmdb_episode(&s2, 13), Some((166873, 1)));
        // The episode 0 is a special with no number of the entry's.
        assert_eq!(map_tmdb_episode(&spans(&cache, 94664, 0), 2), None);
        // Nor TVDB's.
        let s2 = &cache.tvdb_episode_spans[&(371310, 2)];
        assert_eq!(map_tmdb_episode(s2, 1), Some((146065, 1)));
        assert_eq!(map_tmdb_episode(s2, 12), Some((146065, 12)));
        let specials = &cache.tvdb_episode_spans[&(371310, 0)];
        assert_eq!(map_tmdb_episode(specials, 2), None);
    }

    #[test]
    fn an_episode_zero_left_out_of_its_entry_is_mals_alone() {
        // Every record of the shows below, as the mappings have them.
        let records = include_bytes!("../../tests/fixtures/anibridge_episode_zero.json");
        let cache = parse_bytes(records).unwrap();
        let anilist = |mal: i64| cache.mal_to_anilist.get(&mal).copied();
        for (episode_zero, season, entry) in [
            (55818, 51179, 146065),
            (27821, 22297, 19603),
            (33558, 30911, 21221),
            (36524, 32271, 21555),
        ] {
            assert_eq!(anilist(episode_zero), None, "MAL {episode_zero}");
            assert_eq!(anilist(season), Some(entry), "MAL {season}");
        }
        // Counted where no entry follows, it is the entry's episode 1.
        for (episode_zero, entry) in [
            (22031, 1167),
            (10152, 9656),
            (37719, 97767),
            (50094, 134623),
            (53934, 157693),
            (59162, 162796),
            (58920, 177697),
            (62359, 195153),
        ] {
            assert_eq!(anilist(episode_zero), Some(entry), "MAL {episode_zero}");
        }
    }

    #[test]
    fn an_episode_zero_is_left_in_when_no_entry_follows_it() {
        // Nothing takes the last number, so nothing says it is not the
        // entry's.
        let mut data = counted_with_an_episode_zero();
        let data = data.as_object_mut().unwrap();
        data.remove("anilist:166873");
        data.remove("tvdb_show:371310:s2");
        let cache = build_cache(&json!(data));
        assert!(cache.counted_with_zero.is_empty());
        let s2 = spans(&cache, 94664, 2);
        assert_eq!(map_tmdb_episode(&s2, 12), Some((146065, 13)));
    }

    #[test]
    fn anilist_and_tmdb_keyed_entries_use_their_own_numbering_as_pivot() {
        let data = json!({
            "anilist:14719": {
                "tmdb_show:45790:s1": {"1-13": "1-13"},
                "tmdb_show:45790:s2": {"14-26": "1-13"}
            },
            "tmdb_show:777:s4": {
                "anilist:4242": {"1-10": "3-12"}
            }
        });
        let cache = build_cache(&data);
        assert_eq!(
            map_tmdb_episode(&spans(&cache, 45790, 2), 3),
            Some((14719, 16))
        );
        assert_eq!(map_tmdb_episode(&spans(&cache, 777, 4), 1), Some((4242, 3)));
        assert_eq!(
            map_tmdb_episode(&spans(&cache, 777, 4), 10),
            Some((4242, 12))
        );
        assert!(spans(&cache, 777, 5).is_empty());
    }

    #[test]
    fn single_episode_and_malformed_ranges() {
        assert_eq!(parse_episode_range("5"), Some((5, 5)));
        assert_eq!(parse_episode_range("62-77"), Some((62, 77)));
        assert_eq!(parse_episode_range("41-"), Some((41, OPEN_END)));
        assert_eq!(parse_episode_range("-41"), None);
        assert_eq!(parse_episode_range("0-"), None);
        assert_eq!(parse_episode_range("-"), None);
        assert_eq!(parse_episode_range("1|0"), None);
        assert_eq!(parse_episode_range("0"), None);
        assert_eq!(parse_episode_range("7-3"), None);
        assert_eq!(parse_episode_range("x"), None);
        let data = json!({
            "anidb:11:R": {
                "anilist:821": {"1": "1"},
                "tmdb_show:40424:s0": {"1": "3"},
                "tmdb_show:40424:s9": "not an object"
            }
        });
        let cache = build_cache(&data);
        assert_eq!(
            map_tmdb_episode(&spans(&cache, 40424, 0), 3),
            Some((821, 1))
        );
        assert!(spans(&cache, 40424, 9).is_empty());
    }

    /// The mappings leave a show's newest cour open (`"41-"`). Records of
    /// the real file (2026-12-20): TMDB season 2 of Bleach is the four cours
    /// of Thousand-Year Blood War, One Piece's season 23 is still running.
    #[test]
    fn an_open_ended_range_maps_the_newest_cour() {
        let raw = r#"{
            "anilist:21": {"tmdb_show:37854:s23": {"1156-": "1156-"}},
            "anilist:185874": {"mal:60636": {"1-": "1-"}, "tmdb_show:30984:s2": {"1-": "41-"}, "tvdb_show:74796:s17": {"1-": "41-"}},
            "tmdb_show:30984:s2": {"anidb:15449:R": {"1-13": "1-13"}, "anidb:17765:R": {"14-26": "1-13"}, "anidb:18220:R": {"27-40": "1-14"}, "anidb:19079:R": {"41-50": "1-10"}, "anilist:116674": {"1-13": "1-13"}, "anilist:159322": {"14-26": "1-13"}, "anilist:169755": {"27-40": "1-14"}, "anilist:185874": {"41-": "1-"}, "mal:41467": {"1-13": "1-13"}, "mal:53998": {"14-26": "1-13"}, "mal:56784": {"27-40": "1-14"}, "mal:60636": {"41-50": "1-10"}, "tvdb_show:74796:s17": {"1-50": "1-50"}}
        }"#;
        let cache = parse_bytes(raw.as_bytes()).unwrap();
        let s2 = spans(&cache, 30984, 2);
        for (ep, at) in [
            (1, (116674, 1)),
            (14, (159322, 1)),
            (27, (169755, 1)),
            (40, (169755, 14)),
            (41, (185874, 1)),
            (50, (185874, 10)),
        ] {
            assert_eq!(map_tmdb_episode(&s2, ep), Some(at), "S02E{ep}");
        }
        assert_eq!(s2.iter().filter(|s| s.is_open()).count(), 1);
        assert_eq!(
            map_tmdb_episode(&spans(&cache, 37854, 23), 1181),
            Some((21, 1181))
        );
        assert_eq!(
            cache.anilist_tvdb_placements[&185874],
            [TvdbPlacement {
                tvdb_id: 74796,
                season: 17,
                episode_offset: Some(40),
                last: None,
            }]
        );
    }

    /// `tmdb_show:60761:s4`: the airing cour is open, and the next one is
    /// already listed after it. A closed copy of the open range adds nothing.
    #[test]
    fn an_open_span_ends_where_the_next_entry_begins() {
        let span = |start: i32, end: i32, id: i64| EpisodeSpan {
            tmdb_start: start,
            tmdb_end: end,
            anilist_id: id,
            anilist_start: 1,
        };
        let mut spans = vec![
            span(1, OPEN_END, 177634),
            span(1, 13, 177634),
            span(14, 25, 213658),
        ];
        end_open_spans(&mut spans);
        assert_eq!(spans, [span(1, 13, 177634), span(14, 25, 213658)]);
        // Nothing follows: it stays open.
        let mut spans = vec![span(1, 12, 5), span(13, OPEN_END, 6)];
        end_open_spans(&mut spans);
        assert_eq!(spans, [span(1, 12, 5), span(13, OPEN_END, 6)]);
    }

    /// Ryokan numbers an entry from 1; TMDB may have it in a later
    /// season, further on in one, or split over two.
    #[tokio::test]
    async fn an_entry_episode_is_placed_where_tmdb_files_it() {
        let _cache = TEST_CACHE_LOCK.lock().await;
        seed_tmdb_episode_spans_for_tests(&[
            // First season: the same numbers.
            (500, 1, 1, 12, 11, 1),
            // A sequel TMDB counts on in season 1.
            (500, 1, 13, 24, 12, 1),
            // An entry TMDB splits over seasons 2 and 3.
            (500, 2, 1, 10, 13, 1),
            (500, 3, 1, 5, 13, 11),
            // Two seasons for the same episodes.
            (500, 4, 1, 3, 14, 1),
            (500, 5, 1, 3, 14, 1),
            // The specials beside a regular season.
            (500, 0, 1, 3, 15, 1),
            (500, 6, 7, 9, 15, 1),
            // Two numbers in one season, and in the specials alone.
            (500, 7, 1, 5, 16, 1),
            (500, 7, 1, 4, 16, 2),
            (500, 0, 1, 2, 17, 1),
            (500, 0, 5, 6, 17, 1),
        ])
        .await;
        let place = |id: i64| async move { tmdb_place(id, None).await.unwrap().unwrap() };

        let first = place(11).await;
        assert_eq!((first.show, first.episode(12)), (500, Some((1, 12))));
        assert!(first.numbers_agree(12));
        assert!(!first.numbers_agree(13), "an episode TMDB has elsewhere");
        assert!(!first.numbers_agree(0), "nothing to go by");

        let sequel = place(12).await;
        assert_eq!(sequel.episode(1), Some((1, 13)));
        assert!(!sequel.numbers_agree(12));

        let split = place(13).await;
        assert_eq!(split.episode(10), Some((2, 10)));
        assert_eq!(split.episode(11), Some((3, 1)));
        assert_eq!(split.episode(16), None);

        assert_eq!(
            place(14).await.episode(2),
            Some((4, 2)),
            "the earlier of two seasons"
        );
        assert_eq!(
            place(15).await.episode(1),
            Some((6, 7)),
            "a regular season, not the specials"
        );
        assert_eq!(place(16).await.episode(1), Some((7, 1)));
        assert_eq!(
            place(16).await.episode(2),
            None,
            "two numbers in a season is no place"
        );
        assert_eq!(place(17).await.episode(1), None, "nor two specials");
        assert_eq!(tmdb_place(99, None).await, Some(None));
        assert_eq!(
            tmdb_place(-7, 7).await,
            Some(None),
            "a MAL id nothing names"
        );

        clear_cache_for_tests().await;
        assert_eq!(tmdb_place(11, None).await, None, "not loaded");
    }

    #[tokio::test]
    async fn seeded_spans_are_served_by_the_async_lookup() {
        let _cache = TEST_CACHE_LOCK.lock().await;
        seed_tmdb_episode_spans_for_tests(&[(9, 2, 1, 12, 55, 13), (9, 2, 13, 24, 56, 1)]).await;
        let s = tmdb_episode_spans(9, 2).await;
        assert_eq!(s.len(), 2);
        assert_eq!(map_tmdb_episode(&s, 5), Some((55, 17)));
        assert_eq!(map_tmdb_episode(&s, 20), Some((56, 8)));
        assert_eq!(lookup_tmdb_by_anilist(56).await, Some(9));
        assert!(tmdb_episode_spans(9, 3).await.is_empty());
        clear_cache_for_tests().await;
    }
}
