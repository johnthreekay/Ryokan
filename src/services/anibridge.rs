use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};
use tokio::sync::{Mutex, RwLock};

/// The zstd copy of the JSON: 1.7 MB against 9.4 MB, and it changes
/// almost daily. `v3` is the schema `parse_bytes` reads (and saves the
/// `latest` redirect).
const MAPPINGS_URL_DEFAULT: &str =
    "https://github.com/anibridge/anibridge-mappings/releases/download/v3/mappings.json.zst";

/// Anibridge mappings download URL, with a `RYOKAN_ANIBRIDGE_MAPPINGS_URL`
/// override the same shape as `RYOKAN_ANILIST_API_BASE` /
/// `RYOKAN_NYAA_API_BASE`. Re-read on every call rather than cached so
/// wiremock fixtures can flip it per-fixture without process restart.
fn mappings_url() -> String {
    std::env::var("RYOKAN_ANIBRIDGE_MAPPINGS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| MAPPINGS_URL_DEFAULT.to_string())
}

/// How long the on-disk mappings JSON is considered fresh. This is
/// also re-used by `main.rs` as the `anibridge_refresh` background-
/// task cadence (via `REFRESH_INTERVAL`), so startup cache-freshness
/// and bg refresh both agree on "fresh vs stale" by definition.
/// Previously the two sites both hardcoded `24 * 60 * 60` and were
/// joined only by a comment — if either drifted you'd get the
/// re-download-every-boot or stale-bytes-at-startup bug the comment
/// was warning about. Now they share one constant in the type system.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const CACHE_TTL: Duration = REFRESH_INTERVAL;

/// Returns the absolute path of the on-disk mappings cache. Lives
/// under `<data dir>/cache/anibridge/mappings.json` by default
/// (`services::paths`, #259), next to the artwork cache.
/// `std::path::absolute` normalizes relative paths so the runtime CWD
/// can't change which file the cache refers to between runs.
///
/// `RYOKAN_ANIBRIDGE_CACHE_DIR` overrides the parent directory. If the
/// directory is unwritable (the pre-#259 Docker image resolved the
/// CWD-relative default to a root-owned `/app/data/`), every restart
/// re-downloads the ~9MB mappings blob because the disk cache write
/// fails with `Permission denied (os error 13)` and falls through to a
/// fresh fetch.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

fn cache_file_path() -> PathBuf {
    let base = crate::services::paths::override_or_data_path(
        "RYOKAN_ANIBRIDGE_CACHE_DIR",
        "cache/anibridge",
    )
    .join("mappings.json");
    std::path::absolute(&base).unwrap_or(base)
}

/// Read the cached mappings bytes from disk if the file is younger
/// than `CACHE_TTL`. Returns `None` if the file is missing, unreadable,
/// or stale — the caller then falls back to re-downloading.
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

/// Persist the downloaded mappings JSON bytes to disk. Writes to a
/// sibling `.tmp` file first and renames into place so a crash mid-
/// write can't leave a truncated cache file behind (the next startup
/// would then parse garbage and fall through to a fresh download
/// anyway, but half-files are still worth avoiding).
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

/// Sidecar metadata for the on-disk mappings cache. Stores the upstream
/// `ETag` / `Last-Modified` so the next refresh can issue a conditional
/// GET (`If-None-Match` / `If-Modified-Since`) and skip the 8.5 MB
/// download entirely on the ~50% of days the upstream hasn't changed.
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

/// Reset the on-disk mappings file's mtime to "now" so subsequent
/// `read_fresh_disk_cache` calls treat it as fresh again. Called after
/// a 304 response — the upstream confirms our copy is current, so the
/// freshness window restarts even though we didn't rewrite the file.
fn touch_disk_cache() -> Result<(), String> {
    let f = std::fs::File::open(cache_file_path())
        .map_err(|e| format!("open anibridge cache for touch failed: {}", e))?;
    f.set_modified(SystemTime::now())
        .map_err(|e| format!("set_modified anibridge cache failed: {}", e))?;
    Ok(())
}

/// Read the on-disk mappings without freshness checking. Used on the
/// 304 path where the upstream has confirmed our cached copy is the
/// current version regardless of mtime.
fn read_disk_cache_unconditional() -> Option<Vec<u8>> {
    std::fs::read(cache_file_path()).ok()
}

/// Cached mapping data: TMDB show ID → list of (anilist_id, mal_id) pairs.
/// A single TMDB show may map to multiple AniList entries (e.g. multi-season).
///
/// Uses RwLock for concurrent reads + Mutex to serialize downloads (no TOCTOU race).
static CACHE: LazyLock<RwLock<Option<CacheState>>> = LazyLock::new(|| RwLock::new(None));

/// Set by a process that loads the mappings ([`expect_mappings`]). In
/// one, tables that are not in yet are on their way or could not be
/// fetched, and what they would say is not known
/// ([`tvdb_placements_if_loaded`]). A process that never loads them (a
/// test, a one-shot command) has none to wait for.
static EXPECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Say that this process loads the mappings. `main.rs` calls it before
/// it starts the load and the background tasks, which tick at once
/// beside it.
pub fn expect_mappings() {
    EXPECTED.store(true, std::sync::atomic::Ordering::Relaxed);
}
static DOWNLOAD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// When the last download failed. With no usable copy at all, every
/// shim request and external sync calls `ensure_loaded`, and each used
/// to make its own attempt (36 requests, 36 TLS clients, 36 failures);
/// now there is one a minute. One value, cleared by the next success.
static LAST_FAILED_DOWNLOAD: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);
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

// Timeouts and a body cap: the download runs under DOWNLOAD_LOCK, and
// every Sonarr / Radarr shim request and external sync on a cold
// cache waits on that lock. With no timeout, one stalled connection
// hung all of them indefinitely.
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
    /// (TMDB show ID, season) → Vec of anime IDs. Every show key in the
    /// mappings names a season, and season 0 is the show's Specials.
    tmdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>>,
    /// TMDB movie ID → the entries that movie is, lowest AniList id
    /// first. TMDB numbers movies and shows separately (`tmdb_movie:128`
    /// is Princess Mononoke, `tmdb_show:128` some series), so this is
    /// its own table and the Radarr shim's only one.
    tmdb_movie_to_anime: HashMap<i64, Vec<AnimeIds>>,
    /// AniList ID → TMDB movie ID, the lowest when the mappings pair
    /// the entry with several.
    anilist_to_tmdb_movie: HashMap<i64, i64>,
    /// MAL ID → TMDB movie ID, the same for MAL-only rows.
    mal_to_tmdb_movie: HashMap<i64, i64>,
    /// (TVDB show ID, season) → Vec of anime IDs. Season 0 is Specials,
    /// as on TMDB.
    tvdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>>,
    /// AniList ID → TMDB show ID (reverse lookup).
    anilist_to_tmdb: HashMap<i64, i64>,
    /// MAL ID → TMDB show ID (reverse lookup for MAL fallback).
    mal_to_tmdb: HashMap<i64, i64>,
    /// MAL ID → AniList ID. Populated whenever a mappings entry pairs
    /// both providers at the same index. Used by the watch-list sync
    /// path (#62) to translate MAL list entries into AniList IDs
    /// before writing to `series` — without this, every MAL-sourced
    /// entry would land under the negated-MAL-id sentinel and become
    /// invisible to SeaDex / AL-keyed scoring.
    mal_to_anilist: HashMap<i64, i64>,
    /// Episode-level TMDB season ↔ AniList spans (#122 manual import).
    /// Composed at load time from the per-entry range maps the ID
    /// tables above ignore.
    tmdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>>,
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
    /// AniDB anime ID → every AniList entry the mappings pair it with,
    /// ascending. AniDB and AniList split shows differently (One Piece is
    /// one AniDB anime; a two-cour AniList show can be two AniDB ones),
    /// so it is a set. Read by the release-identity corpus tests, whose
    /// titles AnimeTosho labels by AniDB id.
    anidb_to_anilist: HashMap<i64, Vec<i64>>,
}

/// Where an AniList entry sits on TVDB: show, season, and the offset
/// from the entry's episode numbers to the season's (`episode_offset`
/// 1: AniList episode 1 is `s06e02`). The offset is `None` when the
/// mappings name the season without a usable episode range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TvdbPlacement {
    pub tvdb_id: i64,
    pub season: i32,
    pub episode_offset: Option<i32>,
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
    /// AniList episode for TMDB episode `ep`, when this span covers it.
    pub fn anilist_episode(&self, ep: i32) -> Option<i32> {
        (self.tmdb_start..=self.tmdb_end)
            .contains(&ep)
            .then(|| self.anilist_start + (ep - self.tmdb_start))
    }
}

/// [`ensure_loaded`] for a caller that must not go on without the
/// mappings: `Err` is a ready 503 for the Sonarr / Radarr shims. With
/// the tables missing every external id reads as "unmapped", and an
/// add then fell through to a title search and added whatever AniList
/// listed first, on what was only a failed download.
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

/// Ensure the mappings are loaded, downloading if necessary.
/// Returns true if cache is available. The download mutex prevents
/// concurrent callers from racing to download at the same time.
///
/// Precedence on a cold start:
///   1. In-memory cache (another task already populated it)
///   2. On-disk cache at `data/cache/anibridge/mappings.json`, if
///      its mtime is within `CACHE_TTL`
///   3. Fresh download from GitHub, which is then persisted to disk
///      for the next startup
///   4. The on-disk cache whatever its age, when the download failed
///
/// With nothing loaded after a failed download, callers get `false`
/// without a new attempt for `DOWNLOAD_RETRY_AFTER`.
///
/// The disk path is what makes `cargo run` fast on subsequent
/// launches — the GitHub download is ~8.5 MB and can take several
/// seconds, and it's wasteful to pay that on every restart when the
/// data almost never changes day-to-day. The conditional-GET path
/// (ETag / Last-Modified) inside `download_parse_and_persist` further
/// short-circuits to a 304 response on the days the upstream really
/// is unchanged.
pub async fn ensure_loaded() -> bool {
    // Fast path: cache exists and is fresh.
    {
        let cache = CACHE.read().await;
        if cache.is_some() {
            return true;
        }
    }

    // Slow path: serialize downloads so only one caller fetches.
    let _guard = DOWNLOAD_LOCK.lock().await;

    // Re-check after acquiring the lock (another caller may have populated it).
    {
        let cache = CACHE.read().await;
        if cache.is_some() {
            return true;
        }
    }

    // Nothing loaded and the last download failed under a minute ago:
    // nothing on disk has changed since, so answer without the network.
    if download_failed_recently() {
        return false;
    }

    // Try the on-disk cache before hitting the network. `spawn_blocking`
    // is overkill for a single sync read, but we're in an async context
    // and the file can be 20MB+ — doing it inline would briefly hold up
    // other tasks sharing this runtime worker.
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
                // Corrupt cache file — fall through to a fresh download
                // and overwrite it below rather than staying broken.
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
        // Only answered when tables are loaded; the disk copy below is
        // what a 304 means here.
        Ok(Download::Unchanged) => {}
        Err(e) => {
            tracing::error!("Failed to load anibridge mappings: {}", e);
            note_download(false);
        }
    }

    // The download failed: yesterday's copy beats none. Without it the
    // shims answer 503 and split offsets and TVDB placements are missing
    // until GitHub answers. Its mtime stays old, so the next start still
    // tries the download first.
    if !disk_copy_unusable && let Some(data) = load_stale_disk_copy().await {
        let mut w = CACHE.write().await;
        *w = Some(CacheState { data });
        return true;
    }
    false
}

/// Parse the mappings on a blocking thread: about 0.3 s of CPU on the
/// real file, which would otherwise hold up a runtime worker.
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

/// Force-reload the mappings cache, e.g. from an admin endpoint or
/// from the `anibridge_refresh` background task. Always hits the
/// network — the caller is explicitly asking for a fresh fetch, so
/// disk TTL and the failure backoff are ignored. The fresh bytes do
/// get written back to disk so subsequent restarts can pick them up
/// from there. A 304 keeps the tables already loaded.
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

/// Look up anime IDs by TMDB **movie** ID, lowest AniList id first.
/// The Radarr shim's lookup: Seerr sends a movie's TMDB id, which is
/// never looked up among the shows (`tmdb_to_anime`). It used to be,
/// and a movie request either found nothing or added the series whose
/// show id happened to equal it.
pub async fn lookup_by_tmdb_movie(tmdb_id: i64) -> Vec<AnimeIds> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.tmdb_movie_to_anime.get(&tmdb_id).cloned())
        .unwrap_or_default()
}

/// Look up anime IDs by TVDB show ID and optional season.
/// If a season is given, returns only entries for that season.
/// Otherwise returns all entries across all seasons.
pub async fn lookup_by_tvdb(tvdb_id: i64, season: Option<i32>) -> Vec<AnimeIds> {
    let cache = CACHE.read().await;
    let c = match cache.as_ref() {
        Some(c) => c,
        None => return Vec::new(),
    };
    lookup_show(&c.data.tvdb_to_anime, tvdb_id, season)
}

/// Search a season-keyed show map. If a specific season is requested, return
/// only that season's entries. Otherwise collect all seasons for the show.
///
/// A season the mappings lack has no entries. It used to fall back to
/// season 0 as an "unscoped" catch-all, but season 0 is the show's
/// Specials, so a request for an unmapped season added its OVAs.
fn lookup_show(
    map: &HashMap<(i64, i32), Vec<AnimeIds>>,
    show_id: i64,
    season: Option<i32>,
) -> Vec<AnimeIds> {
    if let Some(s) = season {
        return map.get(&(show_id, s)).cloned().unwrap_or_default();
    }
    // No season requested — collect all entries for this show across all seasons.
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

/// Look up all season→anime mappings for a TVDB show. Returns a sorted
/// vec of (season_number, AnimeIds) pairs. Used by series_lookup to build
/// a multi-season Sonarr response.
pub async fn lookup_tvdb_seasons(tvdb_id: i64) -> Vec<(i32, AnimeIds)> {
    let cache = CACHE.read().await;
    let c = match cache.as_ref() {
        Some(c) => c,
        None => return Vec::new(),
    };
    lookup_show_seasons(&c.data.tvdb_to_anime, tvdb_id)
}

/// Same as lookup_tvdb_seasons but for TMDB.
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
/// from "the mappings are not loaded": `None` in a process that loads
/// them, from its start until they are in, and for as long as the
/// download fails with no copy on disk. `services::own_season` reads a
/// file's season by it, and an empty list for both made a sequel's
/// `S02E05` the series' own, or another season's, for those seconds.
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

/// The TVDB season the mappings place `anilist_id` `offset` episodes
/// into (AniList episode 1 is that season's episode `offset + 1`):
/// `Some(Some(season))` when there is one, `Some(None)` when not, `None`
/// when the mappings are not loaded, so a caller can tell "no" from
/// "can't say yet". Season 0 (Specials) never counts. The split-offset
/// check in `anime_relations::cumulative_prior_episodes` uses it as the
/// second source that has to agree (#303), and the season it names is
/// the one whose tags count on from the earlier parts.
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
    /// being the show's specials. `None` when the mappings don't say, or
    /// name two numbers for it in one season.
    ///
    /// The mappings name two places for many sequels, and one of them
    /// is not TMDB's: a run among the specials beside the regular
    /// season's (Frieren Season 2 is season 1 episodes 29 to 38, and
    /// also "specials 1 to 10", which on TMDB are another entry's), or a
    /// later season beside the earlier one TMDB counts on in (My
    /// Dress-Up Darling Season 2 is season 1 episodes 13 to 24, and also
    /// a season 2 TMDB does not have). Plex, which asks TMDB, had the
    /// regular season in three shows of three and the earlier of two
    /// regular seasons in three of three. So a regular season beats the
    /// specials, and the earlier season a later one. Two numbers in one
    /// season stay unplaced (Monogatari Series: Second Season, whose
    /// recaps the mappings count both as episodes and as specials).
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

/// Look up TMDB show ID by AniList ID.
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
/// mappings tie the MAL id to another AniList entry. AniList splits
/// some MAL entries in several (#292: Steel Ball Run's 1st STAGE and
/// 2nd - 3rd STAGE are both MAL 61469), and then the MAL id's TVDB or
/// TMDB mapping is the sibling's, not this entry's.
fn mal_speaks_for(data: &MappingCache, anilist_id: i64, mal_id: i64) -> bool {
    anilist_id <= 0
        || data
            .mal_to_anilist
            .get(&mal_id)
            .is_none_or(|mapped| *mapped == anilist_id)
}

/// Look up AniList ID by MAL ID. The watch-list sync (#62) calls
/// this to resolve MAL-list entries into AL IDs before merging into
/// `series`; on miss the caller falls back to the negated-MAL-id
/// sentinel (`series.anilist_id = -mal_id`) so the entry still lands
/// in the library but is flagged as needing reconciliation later.
pub async fn lookup_anilist_by_mal(mal_id: i64) -> Option<i64> {
    let cache = CACHE.read().await;
    cache
        .as_ref()
        .and_then(|c| c.data.mal_to_anilist.get(&mal_id))
        .copied()
}

/// Test-only: seed the in-memory cache with a controlled set of MAL→AL
/// pairs. Called by external_sync's resolve_mal_anilist_ids tests so
/// they exercise the cache-hit path without depending on the real
/// 8.5 MB mappings blob (which may or may not be present on a given
/// dev machine). All non-MAL→AL maps are left empty — the unit under
/// test only reads `mal_to_anilist`.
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

/// Test-only: drop the in-memory cache so a subsequent
/// `lookup_anilist_by_mal` call exercises the cache-miss path. Pairs
/// with `seed_mal_to_anilist_for_tests` so a test can simulate both
/// branches without process-restart isolation. Forgets a failed
/// download too, so the next `ensure_loaded` tries again.
#[cfg(any(test, feature = "test-support"))]
pub async fn clear_cache_for_tests() {
    let mut w = CACHE.write().await;
    *w = None;
    note_download(true);
}

/// Test-only: seed the in-memory cache with arbitrary TVDB/TMDB →
/// AniList/MAL mappings. Lets handler tests for `add_series` /
/// `add_movie` exercise the resolved-mapping branch (the one that
/// fetches AL detail and upserts the series row) without ever
/// reaching the network or disk-cache path.
///
/// `tvdb` / `tmdb` entries are tuples of `(external_id, season,
/// anilist_id, mal_id)`. Season `0` is the show's Specials, as in the
/// real data. Pass `None` for `mal_id` when you only want the AL side
/// mapped.
///
/// Distinct entry from `seed_mal_to_anilist_for_tests` because the
/// `add_series` path doesn't go through the MAL→AL bridge — it asks
/// the TVDB or TMDB index directly. Calling both helpers in the
/// same test would clobber each other (each seeds a fresh
/// `MappingCache`); pick whichever the code path under test actually
/// reads.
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
    // Like `build_cache`: an entry naming both ids pairs them.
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

/// Test-only: add TMDB **movie** mappings, `(tmdb_movie_id, anilist_id,
/// mal_id)`, to whatever is seeded (an empty cache when nothing is), so
/// a Radarr-shim test can sit a movie beside a show of the same number
/// from [`seed_external_mappings_for_tests`]. Call it after that one,
/// which starts a fresh cache.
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

/// Test seeding for the episode-span table (#122). Each tuple is
/// `(tmdb_id, season, tmdb_start, tmdb_end, anilist_id, anilist_start)`;
/// the ID tables are filled in alongside so `lookup_tmdb_by_anilist`
/// and `lookup_tmdb_seasons` agree with the spans.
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

/// Serializes tests that replace the process-wide mappings cache. Under
/// nextest each test has its own process; plain `cargo test` runs a
/// binary's tests on threads, where two seeders would read each other's
/// mappings. Hold it from the seed to the last read.
#[cfg(any(test, feature = "test-support"))]
pub static TEST_CACHE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Test seeding for TVDB placements: `(anilist_id, tvdb_id, season,
/// episode_offset)`. Every other table is left empty, so a test that
/// reads anything else seeds that separately.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_tvdb_placements_for_tests(placements: &[(i64, i64, i32, Option<i32>)]) {
    let mut anilist_tvdb_placements: HashMap<i64, Vec<TvdbPlacement>> = HashMap::new();
    for &(anilist_id, tvdb_id, season, episode_offset) in placements {
        anilist_tvdb_placements
            .entry(anilist_id)
            .or_default()
            .push(TvdbPlacement {
                tvdb_id,
                season,
                episode_offset,
            });
    }
    let data = MappingCache {
        tmdb_to_anime: HashMap::new(),
        tvdb_to_anime: HashMap::new(),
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

/// Resolve a TMDB ID from either an AniList ID or a MAL ID. Tries
/// AniList first, falls back to MAL when given. Returns 0 when neither
/// path produces a hit — callers (the Sonarr/Radarr compat handlers)
/// emit `tmdbId: 0` in that case so Seerr can still receive a
/// well-formed payload.
///
/// Centralised here because the same shape lived duplicated in both
/// sonarr_compat and radarr_compat — keeping the lookup chain in one
/// place means future changes (extra fallback IDs, retry semantics,
/// negative-cache) only need editing once.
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

/// The TMDB **movie** id the Radarr shim reports for a series, 0 when
/// the mappings know none (a TV series, an unmapped film). Same lookup
/// order and MAL rule as [`resolve_tmdb_id`], which answers with a show
/// id: reported as a movie's, that named an unrelated film to Seerr.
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

/// Parse raw mappings JSON bytes into the in-memory lookup tables.
/// Shared between the disk-cache path (`ensure_loaded`) and the
/// network path (`download_parse_and_persist`) so there's only one
/// place to fix if the JSON shape changes.
///
/// Valid JSON is not enough. A body that is not the mappings (an
/// array, `{}`, an error object from whatever answered in the file's
/// place) builds tables with nothing in them, and that used to count
/// as a good load: the empty tables replaced the cache in memory, the
/// body was written over the cache on disk, the reload reported
/// success, and every Sonarr / Radarr lookup read as "unmapped" until
/// the next daily refresh. A file with no mapping in it is an error
/// here, so the caller keeps what it had.
///
/// The file is read entry by entry. As one `Value` (an `IndexMap` per
/// object, with `preserve_order`) the 9.4 MB file took about 210 MB at
/// its peak, for tables of about 13 MB, and the allocator kept most of it.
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

/// The JSON in a download: a zstd body decoded (`mappings.json.zst`),
/// anything else as it came, so a URL override serving the plain JSON
/// keeps working. Decoding stops with an error once the JSON passes
/// `cap`; frames are read one after another, as `zstd -d` does.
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

/// `tables_loaded`: the caller has tables in memory, so a 304 needs no
/// parse of the disk copy (the boot refresh used to parse the same file
/// a second time, doubling the startup peak).
async fn download_parse_and_persist(tables_loaded: bool) -> Result<Download, String> {
    tracing::info!("Refreshing anibridge mappings...");

    // Only attach conditional headers when both the meta and the cached
    // bytes are present on disk — sending If-None-Match without having
    // the bytes to fall back to means a 304 is unrecoverable.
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

    // 304 Not Modified — upstream confirms our cached bytes are current.
    // Read them off disk, bump the freshness mtime, and skip the 8.5 MB
    // body. The Azure blob fronting this asset emits ETag + Last-Modified
    // reliably; on the ~50% of days the upstream is unchanged this saves
    // the entire transfer.
    if status == reqwest::StatusCode::NOT_MODIFIED {
        tracing::info!(
            "Anibridge mappings unchanged (HTTP 304); {}",
            if tables_loaded {
                "keeping the loaded tables"
            } else {
                "reusing disk cache"
            }
        );
        // RFC 7232 §4.1 permits a 304 to carry refreshed validators (e.g.
        // Azure may rotate an ETag without changing bytes). Capture them
        // and persist alongside the existing body so the next conditional
        // GET sends the current ETag — otherwise our stale `If-None-Match`
        // eventually misses, and we pay a full 8.5 MB body transfer until
        // the next 200 re-syncs the meta.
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
        // Tables in memory came from this copy (or the download that
        // wrote it): nothing to read.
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

    // Capture caching headers before consuming the body so we can
    // persist them alongside the bytes for the next conditional GET.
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

    // The mappings file is ~9 MB, ~1.7 MB as zstd. The cap holds for
    // the download and for the JSON decoded out of it.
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

    // Persist to disk so the next startup can skip the download.
    // A write failure is logged but not fatal — we still have the
    // parsed mappings in memory and can serve this session from
    // them. The user will see a re-download on next restart but
    // nothing else breaks.
    //
    // The meta sidecar MUST only be persisted after the bytes write
    // succeeds. If we wrote fresh meta over a stale body, the next
    // refresh would attach the new ETag, get a 304 from upstream,
    // and serve the stale body indefinitely (until upstream rotated
    // the validator). Coupling the writes here keeps the disk pair
    // mutually consistent.
    let bytes_write_result = tokio::task::spawn_blocking(move || write_disk_cache(&bytes))
        .await
        .unwrap_or_else(|e| Err(format!("disk cache write join failed: {}", e)));
    match bytes_write_result {
        Ok(()) => {
            // Persist sidecar meta only when we got at least one validator
            // from upstream — without one, the next conditional GET would
            // just be a regular GET anyway.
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
            // Don't write meta on a failed body write — that would
            // leave {old bytes, new validators} on disk, which the
            // next conditional GET would resolve to 304 and serve
            // the stale bytes as if fresh.
        }
    }

    Ok(Download::Fresh(Box::new(cache)))
}

/// Parse the anibridge v3 mappings JSON into our lookup tables.
///
/// The v3 format uses any source as a top-level key:
///   "tmdb_show:45790:s1" → { "anilist:14719": {...}, "tvdb_show:262954:s1": {...} }
///   "anilist:14719"       → { "tmdb_show:45790:s1": {...}, "tvdb_show:262954:s1": {...} }
///
/// We scan every entry and extract TMDB/TVDB show IDs paired with their
/// corresponding AniList/MAL IDs, regardless of which side is the source key.
///
/// Entries are added one at a time as they are read (`EntriesVisitor`),
/// in file order, so the first-seen rules below see what they always did.
#[derive(Default)]
struct CacheBuilder {
    tmdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>>,
    tvdb_to_anime: HashMap<(i64, i32), Vec<AnimeIds>>,
    anilist_to_tmdb: HashMap<i64, i64>,
    mal_to_tmdb: HashMap<i64, i64>,
    mal_to_anilist: HashMap<i64, i64>,
    tmdb_episode_spans: HashMap<(i64, i32), Vec<EpisodeSpan>>,
    anilist_to_tvdb: HashMap<i64, (i64, i32)>,
    mal_to_tvdb: HashMap<i64, (i64, i32)>,
    anilist_tvdb_placements: HashMap<i64, Vec<TvdbPlacement>>,
    // Seasons an entry is named in, for placements no span covers.
    anilist_tvdb_seasons: HashMap<i64, Vec<(i64, i32)>>,
    anidb_to_anilist: HashMap<i64, Vec<i64>>,
    tmdb_movie_to_anime: HashMap<i64, Vec<AnimeIds>>,
    anilist_to_tmdb_movie: HashMap<i64, i64>,
    mal_to_tmdb_movie: HashMap<i64, i64>,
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
            mal_to_anilist,
            tmdb_episode_spans,
            anilist_to_tvdb,
            mal_to_tvdb,
            anilist_tvdb_placements,
            anilist_tvdb_seasons,
            anidb_to_anilist,
            tmdb_movie_to_anime,
            anilist_to_tmdb_movie,
            mal_to_tmdb_movie,
        } = self;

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
            };
            let list = anilist_tvdb_placements.entry(span.anilist_id).or_default();
            if !list.contains(&placement) {
                list.push(placement);
            }
        }

        // Collect all IDs mentioned across source key + target keys.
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
        }

        // Build AnimeIds entries — pair up AniList and MAL IDs where possible.
        let max_len = anilist_ids.len().max(mal_ids.len());
        let anime_entries: Vec<AnimeIds> = (0..max_len)
            .map(|i| AnimeIds {
                anilist_id: anilist_ids.get(i).copied(),
                mal_id: mal_ids.get(i).copied(),
            })
            .collect();

        // MAL → AL reverse map. Populated alongside the TMDB/TVDB
        // entries (rather than only inside the indexing loops below)
        // because some mappings entries pair AL+MAL without naming a
        // TMDB or TVDB show — those entries still need to feed the
        // watch-list-sync resolver.
        for ids in &anime_entries {
            if let (Some(al), Some(m)) = (ids.anilist_id, ids.mal_id) {
                mal_to_anilist.insert(m, al);
            }
        }

        // Index by each TMDB movie, from the movie's own record or an
        // entry's own only. A show season's record (`tvdb_show:N:s0`)
        // lists every special of the show beside every movie of the
        // franchise, and pairing those would hand one film's id to all.
        let pairs_movies = ["tmdb_movie", "anilist", "mal"]
            .iter()
            .any(|provider| parse_provider_id(source_key, provider).is_some());
        if pairs_movies {
            for &movie in &tmdb_movie_ids {
                let entry = tmdb_movie_to_anime.entry(movie).or_default();
                for ids in &anime_entries {
                    if let Some(al) = ids.anilist_id {
                        let known = anilist_to_tmdb_movie.entry(al).or_insert(movie);
                        *known = (*known).min(movie);
                    }
                    if let Some(m) = ids.mal_id {
                        let known = mal_to_tmdb_movie.entry(m).or_insert(movie);
                        *known = (*known).min(movie);
                    }
                    let listed = match (ids.anilist_id, ids.mal_id) {
                        (Some(al), _) => entry.iter().any(|e| e.anilist_id == Some(al)),
                        (None, mal) => entry.iter().any(|e| e.mal_id == mal),
                    };
                    if !listed {
                        entry.push(ids.clone());
                    }
                }
            }
        }

        // Index by each TMDB (show_id, season) found in this entry.
        for &(tmdb_id, season) in &tmdb_ids {
            let entry = tmdb_to_anime.entry((tmdb_id, season)).or_default();
            for ids in &anime_entries {
                if let Some(al) = ids.anilist_id {
                    if entry.iter().any(|e| e.anilist_id == Some(al)) {
                        continue;
                    }
                    anilist_to_tmdb.insert(al, tmdb_id);
                }
                if let Some(m) = ids.mal_id {
                    mal_to_tmdb.insert(m, tmdb_id);
                }
                entry.push(ids.clone());
            }
        }

        // Index by each TVDB (show_id, season) found in this entry.
        for &(tvdb_id, season) in &tvdb_ids {
            let entry = tvdb_to_anime.entry((tvdb_id, season)).or_default();
            for ids in &anime_entries {
                if let Some(al) = ids.anilist_id {
                    note_tvdb(anilist_to_tvdb, al, (tvdb_id, season));
                }
                if let Some(m) = ids.mal_id {
                    note_tvdb(mal_to_tvdb, m, (tvdb_id, season));
                }
                if let Some(al) = ids.anilist_id {
                    if entry.iter().any(|e| e.anilist_id == Some(al)) {
                        continue;
                    }
                } else if let Some(m) = ids.mal_id
                    && entry.iter().any(|e| e.mal_id == Some(m))
                {
                    continue;
                }
                entry.push(ids.clone());
            }
        }
    }

    /// The sorting and dedup that need every entry.
    fn finish(self) -> MappingCache {
        let CacheBuilder {
            tmdb_to_anime,
            tvdb_to_anime,
            anilist_to_tmdb,
            mal_to_tmdb,
            mal_to_anilist,
            mut tmdb_episode_spans,
            anilist_to_tvdb,
            mal_to_tvdb,
            mut anilist_tvdb_placements,
            anilist_tvdb_seasons,
            mut anidb_to_anilist,
            mut tmdb_movie_to_anime,
            anilist_to_tmdb_movie,
            mal_to_tmdb_movie,
        } = self;

        for v in tmdb_episode_spans.values_mut() {
            v.sort_by_key(|s| (s.tmdb_start, s.anilist_id));
            v.dedup();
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
            mal_to_anilist,
            tmdb_episode_spans,
            anilist_to_tvdb,
            mal_to_tvdb,
            anilist_tvdb_placements,
            anidb_to_anilist,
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

/// `"62-77"` → `(62, 77)`; `"5"` → `(5, 5)`. `None` for anything else
/// (the mappings use plain ranges only).
fn parse_episode_range(s: &str) -> Option<(i32, i32)> {
    let s = s.trim();
    let (a, b) = match s.split_once('-') {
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
/// `(show_season, (show_id, span))` for the `show_prefix` (`tmdb_show`
/// or `tvdb_show`; the span's `tmdb_*` fields then hold that show's
/// numbers). The source key's numbering is the pivot: an `anidb:` (or
/// `mal:`) entry maps pivot→anilist and pivot→show separately and the
/// two compose over their overlap; an `anilist:` entry's pivot IS the
/// AniList numbering; a show entry's pivot is that season's numbering.
fn compose_episode_spans(
    source_key: &str,
    targets: &serde_json::Map<String, serde_json::Value>,
    show_prefix: &str,
) -> Vec<(i32, (i64, EpisodeSpan))> {
    // Identity pivots are unbounded on their own side; the other
    // side's declared ranges bound the overlap.
    const OPEN: i32 = i32::MAX / 2;
    // pivot → anilist: (pivot_start, pivot_end, anilist_id, anilist_start)
    let mut to_anilist: Vec<(i32, i32, i64, i32)> = Vec::new();
    // pivot → tmdb: (pivot_start, pivot_end, tmdb_id, season, tmdb_start)
    let mut to_tmdb: Vec<(i32, i32, i64, i32, i32)> = Vec::new();

    if let Some(al) = parse_provider_id(source_key, "anilist") {
        to_anilist.push((1, OPEN, al, 1));
    }
    if let Some((tmdb, season)) = parse_show_id(source_key, show_prefix) {
        to_tmdb.push((1, OPEN, tmdb, season, 1));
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
            if lo > hi || hi - lo > 10_000 {
                // Two open pivots (no ranges on either side) carry no
                // episode information; skip rather than invent one.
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

/// Parse "tmdb_show:12345:s1" or "tvdb_show:262954:s6" → Some((12345, 1)) / Some((262954, 6))
/// given the matching prefix ("tmdb_show" or "tvdb_show").
/// Returns (show_id, season) where season is 0 if no `:sN` scope is present.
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

/// Parse "anilist:12345" or "mal:12345" → Some(12345) if prefix matches.
fn parse_provider_id(key: &str, provider: &str) -> Option<i64> {
    let rest = key.strip_prefix(provider)?.strip_prefix(':')?;
    let id_str = rest.split(':').next()?;
    id_str.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Not in the mappings" and "the mappings are not loaded" are two
    /// answers for a process that loads them. One that never does has
    /// none to wait for.
    #[test]
    fn placements_tell_not_loaded_from_not_listed() {
        let mut loaded = MappingCache::default();
        loaded.anilist_tvdb_placements.insert(
            7,
            vec![TvdbPlacement {
                tvdb_id: 70,
                season: 2,
                episode_offset: Some(0),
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

    // ─── parse_provider_id ────────────────────────────────────────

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
        // The mappings sometimes have suffixes like "anilist:12345:s1".
        // The id-parser should take only the first numeric part.
        assert_eq!(
            parse_provider_id("anilist:12345:extra", "anilist"),
            Some(12345)
        );
    }

    #[test]
    fn parse_provider_id_returns_none_on_non_numeric_id() {
        assert_eq!(parse_provider_id("anilist:notanumber", "anilist"), None);
    }

    // ─── parse_show_id ────────────────────────────────────────────

    #[test]
    fn parse_show_id_extracts_show_id_without_season() {
        // No `s<N>` segment → default season 0 ("unscoped").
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
        // "s-not-a-number" can't parse as i32 — falls back to 0
        // rather than dropping the entry entirely (the show id is
        // still useful as an unscoped lookup).
        assert_eq!(parse_show_id("tmdb_show:42:sX", "tmdb_show"), Some((42, 0)));
    }

    // ─── lookup_show ──────────────────────────────────────────────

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
        // Season 0 is the show's Specials, not an unscoped catch-all:
        // a request for a season the mappings lack used to fall back to
        // it and add the show's OVAs as that season.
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
        // If two seasons map to the same AniList id (e.g. a
        // split-cour handled as two TMDB seasons but one AL entry),
        // collect-all-seasons should produce one entry, not two.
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

    // ─── lookup_show_seasons ─────────────────────────────────────

    #[test]
    fn lookup_show_seasons_returns_sorted_pairs() {
        let map = seed_map();
        let pairs = lookup_show_seasons(&map, 100);
        let seasons: Vec<i32> = pairs.iter().map(|(s, _)| *s).collect();
        assert_eq!(seasons, vec![0, 1, 2], "seasons must be sorted ascending");
    }

    // ─── parse_bytes / build_cache round-trip ────────────────────

    #[test]
    fn parse_bytes_on_minimal_anibridge_entry_builds_lookup_tables() {
        // Shape matches the real anime-lists JSON: outer object
        // keyed by source provider+id, targets object keyed by
        // other-provider+id. This fixture is a synthetic minimal
        // entry that exercises build_cache's scan without relying
        // on the 8.5 MB real mappings blob.
        let raw = json!({
            "anilist:12345": {
                "mal:67890": {},
                "tmdb_show:200:s1": {},
                "tvdb_show:300:s1": {}
            }
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let cache = parse_bytes(&bytes).expect("parse_bytes should succeed");
        // AniList 12345 → TMDB 200 reverse lookup.
        assert_eq!(cache.anilist_to_tmdb.get(&12345), Some(&200));
        // MAL 67890 → TMDB 200 reverse lookup.
        assert_eq!(cache.mal_to_tmdb.get(&67890), Some(&200));
        // (TMDB 200, season 1) → AnimeIds with both ids.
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
        // A8-2. The real records for Princess Mononoke (movie 128), plus
        // an unrelated series whose TMDB *show* id is also 128. The
        // Radarr shim looked the movie id up among the shows.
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
        // A show's Specials record lists every special beside every
        // movie of the franchise (the real `tvdb_show:70865:s0` does).
        // Only a movie's own record, or an entry's own, says which film
        // an entry is.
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
        // `tmdb_movie:54270` (Revival of Evangelion) is AniList 31 and
        // 32; AniList 32 also has its own film, 18491. The shim adds
        // the first entry and reports an entry's lowest movie id, so
        // both are fixed whatever order the records are read in.
        let raw = json!({
            "tmdb_movie:54270": {"anilist:32": {}, "anilist:31": {}},
            "anilist:32": {"tmdb_movie:54270": {}, "tmdb_movie:18491": {}}
        });
        let cache = parse_bytes(&serde_json::to_vec(&raw).unwrap()).unwrap();
        let ids: Vec<Option<i64>> = cache.tmdb_movie_to_anime[&54270]
            .iter()
            .map(|e| e.anilist_id)
            .collect();
        assert_eq!(ids, vec![Some(31), Some(32)]);
        assert_eq!(cache.anilist_to_tmdb_movie.get(&32), Some(&18491));
    }

    #[test]
    fn parse_bytes_refuses_json_that_is_not_the_mappings() {
        // A8-6. These all parse as JSON and used to load as an empty
        // cache, which then replaced a good one in memory and on disk.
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
        // The MAL→AL reverse map is what watch-list sync (#62)
        // uses to resolve MAL list entries before merging into series.
        // An entry that names both anilist:N and mal:M must populate
        // mal_to_anilist[M] = N regardless of whether it also names a
        // TMDB or TVDB show.
        let raw = json!({
            "anilist:12345": {
                "mal:67890": {}
            }
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let cache = parse_bytes(&bytes).expect("parse_bytes should succeed");
        assert_eq!(cache.mal_to_anilist.get(&67890), Some(&12345));
    }

    #[test]
    fn parse_bytes_skips_mal_to_anilist_when_pair_incomplete() {
        // An AL-only or MAL-only entry must NOT seed mal_to_anilist
        // (we'd be writing 0 or stale ids). The watch-list sync caller
        // falls back to the negated-MAL-id sentinel on miss; missing
        // entries are the right surface for that.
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
        // A TMDB-only entry with no anilist/mal companion must not
        // land in the cache — otherwise the reverse lookups would
        // inherit an empty anilist_id and confuse downstream code.
        // (Beside a real entry: a file holding nothing else is not a
        // mappings file at all.)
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

    // ─── Tier 2 deferred — disk-cache helpers ───────────────────────
    //
    // The audit flagged 51 missed mutants in this file. Most are in
    // `download_parse_and_persist`, `build_cache`, `resolve_tmdb_id`,
    // and the `lookup_*` cache-state readers — all of which require
    // either a wiremock fixture for the GitHub mappings download or a
    // populated CACHE state global. Those need fixture infrastructure
    // that doesn't exist yet (deferred).
    //
    // The disk-cache layer (cache_file_path, read_fresh_disk_cache,
    // write_disk_cache, meta helpers, touch_disk_cache,
    // read_disk_cache_unconditional) is testable today via tempdir +
    // RYOKAN_ANIBRIDGE_CACHE_DIR. ~15 mutants worth of low-effort wins.
    //
    // nextest runs each #[test] in its own process by default, so env
    // var sets here don't leak to other tests. `std::env::set_var` is
    // marked unsafe (Rust 1.74+) because of cross-thread races; in
    // single-threaded test bodies the call is still sound.

    use std::time::SystemTime;

    /// Set `RYOKAN_ANIBRIDGE_CACHE_DIR` to a fresh tempdir for the
    /// remainder of the test. Returns the tempdir handle so the
    /// caller keeps it alive (drops at end-of-fn → cleanup).
    fn anibridge_cache_tmpdir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        unsafe {
            std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", tmp.path());
        }
        tmp
    }

    #[test]
    fn refresh_interval_constant_is_exactly_24_hours() {
        // Pin line 18's `24 * 60 * 60` constant. Mutating either `*`
        // to `/` collapses it to 0 or 24 (instead of 86400), which
        // would reduce the disk-cache TTL to either zero (re-download
        // every refresh) or 24s (re-download per minute).
        assert_eq!(REFRESH_INTERVAL, std::time::Duration::from_secs(86400));
    }

    #[test]
    fn cache_file_path_uses_env_var_override_when_set() {
        let tmp = anibridge_cache_tmpdir();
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
        // No file written — fresh-read must return None.
        assert!(read_fresh_disk_cache().is_none());
    }

    #[test]
    fn write_disk_cache_round_trips_through_read_fresh() {
        let _tmp = anibridge_cache_tmpdir();
        let payload = b"{\"key\": \"value\"}";
        write_disk_cache(payload).expect("write succeeds");
        let read = read_fresh_disk_cache().expect("fresh read returns Some");
        assert_eq!(read.as_slice(), payload, "round-trip exact bytes");
        // The temp file from the atomic write should NOT be left behind.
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
        // Push the cache file's mtime two days into the past (beyond
        // the 24h CACHE_TTL).
        let path = cache_file_path();
        let two_days_ago = SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        let f = std::fs::File::open(&path).expect("open");
        f.set_modified(two_days_ago).expect("set_modified");
        drop(f);
        assert!(
            read_fresh_disk_cache().is_none(),
            "stale cache must read as None"
        );
        // But unconditional read still returns the bytes.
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
        // Push mtime backward, then touch.
        let path = cache_file_path();
        let old = SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // Sanity: it's stale now.
        assert!(read_fresh_disk_cache().is_none());

        touch_disk_cache().expect("touch succeeds");

        // After touching, the cache reads as fresh again.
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
        // Push mtime far into the past — read_fresh would return None,
        // but unconditional must still return the bytes.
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

    // ─── Wiremock tests for download_parse_and_persist ──────────────
    //
    // The previous "deferred" comment block above is now closed: the
    // RYOKAN_ANIBRIDGE_MAPPINGS_URL seam (added in the same wave as the
    // RYOKAN_NYAA_API_BASE / RYOKAN_KITSU_API_BASE seams) lets us point
    // the downloader at a wiremock'd GitHub mappings URL.

    /// Set both env vars (mappings URL → wiremock, cache dir → tempdir),
    /// holding the process-wide `ENV_LOCK` so peer tests in the same
    /// binary (anibridge's own siblings + handlers/system's
    /// `api_anibridge_reload_returns_502_…` test) can't race on the
    /// same env vars under `cargo test`'s parallel scheduler.
    /// Returns `(guard, tempdir)` — the guard releases on drop.
    /// nextest gives each test its own process so the lock would be
    /// no-op there, but `cargo llvm-cov`'s underlying `cargo test`
    /// does interleave; the lock is the difference between green
    /// and a flaky 2/41-failed coverage run.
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
        // A8-6: `{}` (or any other JSON in the file's place) was parsed
        // as an empty cache and written over the good one.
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
        // Cache content is parsed correctly.
        assert!(
            cache.tmdb_to_anime.contains_key(&(42, 1)),
            "TMDB show 42 season 1 must be indexed"
        );
        // 200 path must persist bytes to disk.
        let on_disk = read_disk_cache_unconditional().expect("disk cache present");
        assert_eq!(on_disk, body_bytes);
        // 200 path must persist meta (ETag + Last-Modified).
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
        // Wiremock returns 304 ONLY when the client sends matching
        // If-None-Match. Stage that header expectation.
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

        // Pre-seed the disk cache and meta so the 304 path has bytes
        // to fall back on. Push the cache mtime backward so we can
        // observe the post-304 touch.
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
        // The 304 path must parse the disk-cached bytes (not the body
        // of the 304 response, which has none).
        assert!(
            cache.tmdb_to_anime.contains_key(&(99, 1)),
            "304 path must parse disk-cached mappings"
        );
        // mtime must have been touched forward (post-304 freshness).
        let new_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            new_mtime > two_hours_ago,
            "304 path must update mtime after success"
        );
        // Refreshed meta is persisted from the 304 response headers.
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
        // Even without an If-None-Match header, return 304 to hit
        // the missing-disk-cache branch. The function itself doesn't
        // send conditional headers when there's no cached file —
        // wiremock here returns 304 unconditionally to drive the
        // error branch in production code.
        Mock::given(method("GET"))
            .and(path("/mappings.min.json"))
            .respond_with(ResponseTemplate::new(304))
            .mount(&server)
            .await;
        let (_guard, _tmp) = anibridge_e2e_env(&server.uri()).await;

        // No write_disk_cache call → no disk bytes available for the
        // 304 path's fallback read.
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
        // Pin the line 677 `||` operator. Test sends ONLY ETag (no
        // Last-Modified). With original `||`, meta gets persisted
        // (one validator present is enough). With mutated `&&`, meta
        // would NOT be persisted (both required).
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
        // Pin the line 617 `||` operator. 304 response carries ONLY
        // Last-Modified (no ETag). Original `||` persists the
        // refreshed Last-Modified; mutated `&&` would skip the write,
        // leaving the disk meta at its pre-304 value.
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

        // Pre-seed cache + a meta with the OLD Last-Modified.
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
        // Meta must reflect the REFRESHED Last-Modified from the 304
        // response, not the pre-seeded one. ETag is unchanged from
        // the response (None) — the function rewrites the entire
        // meta blob with whatever the response provided.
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
        // No copy on disk: every shim request used to make its own attempt.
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

    // ─── mappings.json.zst ──────────────────────────────────────────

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
        // The real shape of anidb:69 (a 91-episode AniList entry that
        // TMDB splits into seasons): tmdb s2 e1-16 are AniList e62-77.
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
                episode_offset: Some(1)
            }]
        );
        assert_eq!(
            placements(69),
            [TvdbPlacement {
                tvdb_id: 81797,
                season: 2,
                episode_offset: Some(-61)
            }]
        );
        assert_eq!(
            placements(18397),
            [TvdbPlacement {
                tvdb_id: 267440,
                season: 0,
                episode_offset: None
            }]
        );
        let placed = |season| TvdbPlacement {
            tvdb_id: 377543,
            season,
            episode_offset: Some(0),
        };
        assert_eq!(placements(113415), [placed(1)]);
        assert_eq!(placements(145064), [placed(2)]);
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
