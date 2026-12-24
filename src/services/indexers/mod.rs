//! Torznab/newznab indexer abstraction: the [`Indexer`] trait, the
//! [`Release`] / [`SearchQuery`] / [`IndexerCaps`] model, the auto-search
//! dedup pass and the concurrent fan-out. The impl is `torznab/`.
//!
//! The direct Nyaa scraper ([`crate::services::nyaa`]) deliberately does
//! not implement this trait: the search pipeline runs it beside the
//! indexer fan-out and merges. Source classification reads Nyaa's
//! description body directly, and fitting Nyaa to the trait would add
//! fields only one impl fills and hide that coupling.
//!
//! Protocol rules any impl must respect:
//!
//! - The base URL is opaque. Prowlarr's `http://host:9696/{N}/api` and
//!   Jackett's `.../api/v2.0/indexers/{slug}/results/torznab/api` are
//!   pasted verbatim; never parse or rebuild them.
//! - Errors arrive as HTTP 200 with an `<error code="N" description=".."/>`
//!   body, and also as non-200 statuses (Prowlarr's 401 on a bad key).
//!   Handle both.
//! - Anime is category `5070`. Some indexers mis-tag it (`5999`), so a
//!   release's categories are not trusted to say it is anime.
//! - Rate limits come from Prowlarr/Jackett as `429 Retry-After`, per
//!   indexer: see [`cooldown`]. Requests are paced per indexer so that one
//!   is rarely earned: see [`pacing`].
//! - Search with `t=tvsearch&cat=5070&q=<title>`. `season` / `ep` don't
//!   fit: anime trackers put absolute episode numbers in titles.

pub mod cooldown;
pub mod pacing;
pub mod torznab;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use crate::services::health;

/// Standard torznab category id for anime.
pub const TORZNAB_CAT_ANIME: i32 = 5070;

/// Parent category for movies. Some trackers file anime films here.
pub const TORZNAB_CAT_MOVIES: i32 = 2000;

/// Parent category for adult content. Prowlarr and Jackett file sukebei
/// here, so an adult title asking only for TV/Anime finds nothing.
pub const TORZNAB_CAT_XXX: i32 = 6000;

/// Every category id an indexer reports in its stored caps, parents and
/// children flattened. Empty when the caps have not been probed yet.
pub fn known_category_ids(caps_json: &str) -> Vec<i32> {
    serde_json::from_str::<IndexerCaps>(caps_json)
        .map(|caps| caps_category_ids(&caps))
        .unwrap_or_default()
}

/// [`known_category_ids`] of a caps answer.
pub fn caps_category_ids(caps: &IndexerCaps) -> Vec<i32> {
    fn walk(cats: &[CategoryCap], out: &mut Vec<i32>) {
        for c in cats {
            out.push(c.id);
            walk(&c.subcategories, out);
        }
    }
    let mut out = Vec::new();
    walk(&caps.categories, &mut out);
    out.sort_unstable();
    out.dedup();
    out
}

/// One category an indexer's caps report, for the categories field's
/// chip list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedCategory {
    pub id: i32,
    pub name: String,
}

/// The caps' categories flattened and sorted by id (custom ids, above
/// 100000, last).
pub fn reported_categories(caps_json: &str) -> Vec<ReportedCategory> {
    let Ok(caps) = serde_json::from_str::<IndexerCaps>(caps_json) else {
        return Vec::new();
    };
    let mut flat: Vec<(i32, String)> = Vec::new();
    fn walk(cats: &[CategoryCap], out: &mut Vec<(i32, String)>) {
        for c in cats {
            out.push((c.id, c.name.clone()));
            walk(&c.subcategories, out);
        }
    }
    walk(&caps.categories, &mut flat);
    flat.sort_by_key(|(id, _)| *id);
    flat.dedup_by_key(|(id, _)| *id);
    flat.into_iter()
        .map(|(id, name)| ReportedCategory { id, name })
        .collect()
}

/// The categories to send one indexer: the requested ones it reports, or
/// when it reports none of them, the ones it does have that can hold
/// video ([`video_categories`]). A tracker listing only XXX (sukebei) or
/// only Movies (YTS) would otherwise answer every anime request with
/// nothing. Empty for an indexer with nothing to ask for (music, books,
/// games). With no caps cached the request goes out as asked.
pub fn resolve_request_categories(requested: &[i32], known: &[i32]) -> Vec<i32> {
    if known.is_empty() {
        return requested.to_vec();
    }
    // Standard ids are grouped by thousands: 5070 sits under 5000, 2040
    // under 2000. A request for a child is satisfied by its parent (an
    // indexer that lists TV lists anime), and a request for a parent by
    // any of its children.
    let supports = |cat: i32| -> bool {
        let standard = cat < CUSTOM_CATEGORIES;
        let parent = cat - cat % 1000;
        known.iter().any(|k| {
            *k == cat
                || (standard && *k == parent)
                || (standard && cat == parent && (parent..parent + 1000).contains(k))
        })
    };
    let supported: Vec<i32> = requested.iter().copied().filter(|c| supports(*c)).collect();
    if !supported.is_empty() {
        return supported;
    }
    video_categories(known)
}

/// Ids from here on are an indexer's own, with no standard meaning.
const CUSTOM_CATEGORIES: i32 = 100_000;

/// The categories of an indexer that can hold video: Movies, TV and XXX,
/// top-level ones when it lists them.
///
/// Other counts only for an indexer that sorts nothing (TorrentKitty and
/// the DHT indexes file every upload there). One that lists Audio, Books
/// or PC beside it has said its uploads are not video. Custom ids count
/// only when there is no standard one to go by.
fn video_categories(known: &[i32]) -> Vec<i32> {
    let standard: Vec<i32> = known
        .iter()
        .copied()
        .filter(|k| *k < CUSTOM_CATEGORIES)
        .collect();
    if standard.is_empty() {
        return known.to_vec();
    }
    let mut kept: Vec<i32> = standard
        .iter()
        .copied()
        .filter(|k| matches!(k / 1000, 2 | 5 | 6))
        .collect();
    if kept.is_empty() && standard.iter().all(|k| matches!(k / 1000, 0 | 8)) {
        kept = standard;
    }
    let parents: Vec<i32> = kept.iter().copied().filter(|k| k % 1000 == 0).collect();
    if parents.is_empty() { kept } else { parents }
}

/// Whether an automatic grab may take a release `filed` under these
/// categories for a series searched for under `asked`
/// ([`search_categories`]). Titles alone can't tell: a manga volume, a
/// soundtrack and an adult parody are all named after the show.
///
/// Refused when nothing it is filed under is video (Console, Audio, PC,
/// Books), and when the only video is XXX and the series is not adult.
/// One category that fits is enough, and a release with no category, or
/// with custom ids alone, is not judged.
pub fn filed_for_series(filed: &[i32], asked: &[i32]) -> bool {
    let mut standard = filed.iter().filter(|c| **c < CUSTOM_CATEGORIES).peekable();
    standard.peek().is_none()
        || standard.any(|c| match c / 1000 {
            1 | 4 | 7 => false,
            // 3020 is music video, the one child of Audio that is video.
            3 => c / 10 == 302,
            6 => asked.contains(&TORZNAB_CAT_XXX),
            _ => true,
        })
}

/// The categories a search for a series asks an indexer for. A parent
/// category includes its children on the wire, so parents are enough.
/// Anime is always requested; movies also ask for Movies because
/// trackers disagree on where anime films go; adult titles also ask
/// for XXX, which is where Prowlarr and Jackett put sukebei.
pub fn search_categories(format: &str, is_adult: bool) -> Vec<i32> {
    let mut cats = vec![TORZNAB_CAT_ANIME];
    if format.eq_ignore_ascii_case("MOVIE") {
        cats.push(TORZNAB_CAT_MOVIES);
    }
    if is_adult {
        cats.push(TORZNAB_CAT_XXX);
    }
    cats
}

/// The categories an RSS poll asks an indexer for. A poll is not for
/// one series, so it asks for every category a search for some
/// tracked series would ([`search_categories`]): a library with a
/// film also hears about new Movies releases, one with an adult title
/// about XXX. Anime is always asked for, even with an empty library.
/// `series` is each tracked series' `(format, is_adult)`.
pub fn rss_categories<'a>(series: impl IntoIterator<Item = (&'a str, bool)>) -> Vec<i32> {
    let mut cats = vec![TORZNAB_CAT_ANIME];
    for (format, is_adult) in series {
        for cat in search_categories(format, is_adult) {
            if !cats.contains(&cat) {
                cats.push(cat);
            }
        }
    }
    cats.sort_unstable();
    cats
}

/// [`rss_categories`] for the library as it stands, for a caller that
/// has not loaded the series (the Settings test buttons, which fetch
/// what the next poll would). A failed read asks for anime only.
pub async fn rss_categories_for_library(db: &sqlx::SqlitePool) -> Vec<i32> {
    let series = crate::models::series::get_all(db).await.unwrap_or_default();
    rss_categories(series.iter().map(|s| (s.format.as_str(), s.is_adult)))
}

/// The ids of the indexers marked as private trackers, from the cache.
/// An automatic upgrade never comes from one of these unless the series
/// allows it (`series.allow_pt_upgrades`): replacing a file a tracker is
/// still counting ratio on is how a hit-and-run happens. First grabs and
/// hand-picked releases are not upgrades and don't ask.
pub async fn private_tracker_ids(cache: &crate::IndexerCache) -> std::collections::HashSet<i64> {
    let snapshot = cache.read().await.clone();
    snapshot
        .iter()
        .filter(|indexer| indexer.is_private_tracker())
        .map(|indexer| indexer.id())
        .collect()
}

/// Search timeout for a row with no `request_timeout_secs`. Tighter
/// than Sonarr's 100s because interactive search is waited on.
/// Overridable by `RYOKAN_INDEXER_DEFAULT_TIMEOUT_SECS`.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

/// Caps cache TTL, Sonarr's 7 days. Not enforced yet: `rebuild_cache`
/// probes caps only for rows whose `caps_json` is empty, so stored caps
/// never refresh.
pub const CAPS_TTL_SECONDS: i64 = 7 * 24 * 60 * 60;

/// What an [`Indexer::search`] caller asks for: torznab's `t=tvsearch`
/// parameters, without `season` / `ep` (anime trackers key on absolute
/// episode numbers in titles).
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub q: String,
    /// Torznab category ids, OR-ed on the wire. Empty means `[5070]`.
    pub categories: Vec<i32>,
    /// Page size. `None` lets the indexer pick. At most caps
    /// `max_limit`.
    pub limit: Option<u32>,
    /// 0-based offset for paging. None = 0.
    pub offset: Option<u32>,
}

/// One release from a torznab / newznab response. Impl-specific attrs go
/// in [`extra`](Release::extra).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    /// The `indexers` row that returned it.
    pub indexer_id: i64,
    /// The indexer's priority and name at search time, so a later edit
    /// doesn't change attribution of releases already held.
    pub indexer_priority: i32,
    #[serde(default)]
    pub indexer_name: String,
    pub title: String,
    /// The `<guid>`; the dedup key when `info_hash` is empty.
    pub guid: String,
    /// Download URL. From Prowlarr, a proxy URL carrying the API key
    /// that goes stale when Prowlarr restarts: don't cache it.
    pub link: String,
    /// Magnet URI when the indexer surfaces one, else empty. Always
    /// empty for a newznab row, as `info_hash` is.
    pub magnet: String,
    /// Whether it is an NZB (a newznab row's), not a torrent.
    #[serde(default)]
    pub usenet: bool,
    /// Unix timestamp of `<pubDate>`, or of a usenet item's `usenetdate`.
    /// 0 when missing/unparseable.
    pub publish_date: i64,
    pub size_bytes: u64,
    /// `None` when the indexer reports no count, which is not a count of 0:
    /// Prowlarr and Jackett leave the attribute out for a tracker whose
    /// listing has none.
    pub seeders: Option<i32>,
    pub leechers: i32,
    /// Lowercase hex. Empty when the indexer omits it (some private
    /// trackers) and for every newznab row, even when the item names the
    /// torrent it mirrors.
    pub info_hash: String,
    /// What it is filed under, custom ids included; the ones asked for
    /// when the indexer names none. See [`filed_for_series`].
    pub categories: Vec<i32>,
    /// `1.0` full count, `0.0` freeleech. Private trackers only.
    pub download_volume_factor: Option<f32>,
    pub upload_volume_factor: Option<f32>,
    /// Other torznab attrs, for inspection only: scoring must not read
    /// these.
    #[serde(default)]
    pub extra: HashMap<String, String>,
}

/// A `t=caps` response, cached as JSON in `indexers.caps_json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IndexerCaps {
    pub categories: Vec<CategoryCap>,
    pub search_modes: Vec<SearchModeCap>,
    /// The spec's default is 100.
    pub max_limit: Option<u32>,
    /// The spec's default is 50.
    pub default_limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryCap {
    pub id: i32,
    pub name: String,
    #[serde(default)]
    pub subcategories: Vec<CategoryCap>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchModeCap {
    /// `"search"` / `"tvsearch"` / `"movie"` / `"music"` / `"book"`.
    pub mode: String,
    pub available: bool,
    /// `q`, `cat`, `season`, `ep`, `tvdbid`, ...
    #[serde(default)]
    pub supported_params: Vec<String>,
}

/// One indexer (a row of `indexers`), held as `Arc<dyn Indexer>`.
/// `async_trait` for `Send` futures behind `dyn`, as on `DownloadClient`.
#[async_trait::async_trait]
pub trait Indexer: Send + Sync {
    fn id(&self) -> i64;
    fn name(&self) -> &str;
    /// Lower is preferred; decides [`dedup_for_auto_search`]'s
    /// attribution.
    fn priority(&self) -> i32;
    fn is_private_tracker(&self) -> bool;
    /// The `download_clients` row this indexer is pinned to; `None`
    /// uses the protocol's default.
    fn download_client_id(&self) -> Option<i64> {
        None
    }
    /// `torznab` or `newznab`: picks the download client's protocol at
    /// grab time.
    fn kind(&self) -> &str {
        "torznab"
    }

    /// False for an indexer that lists no category that can hold video
    /// and has no Categories of its own set: [`search`](Self::search)
    /// then answers with nothing and sends no request.
    fn is_searched(&self) -> bool {
        true
    }

    /// Fetch `t=caps`. The caller stores the result with
    /// [`crate::models::indexers::update_caps`].
    async fn caps(&self) -> Result<IndexerCaps, String>;

    /// Search for `query`. Impls must read `<error>` bodies on a 200,
    /// honor 429 `Retry-After`, wait for their [`pacing::turn`], drop
    /// releases below the row's `min_seeders`, and stamp each [`Release`]
    /// with the indexer's id, priority and name.
    async fn search(&self, query: &SearchQuery) -> Result<Vec<Release>, String>;

    /// [`search`](Self::search), with how many items the indexer answered
    /// with, the ones dropped here included.
    async fn search_counted(&self, query: &SearchQuery) -> Result<(Vec<Release>, usize), String> {
        let releases = self.search(query).await?;
        let answered = releases.len();
        Ok((releases, answered))
    }
}

/// One indexer's result from [`fan_out_search`], so one failure doesn't
/// sink the others' results.
#[derive(Debug, Clone)]
pub struct IndexerSearchOutcome {
    pub indexer_id: i64,
    pub indexer_name: String,
    pub result: Result<Vec<Release>, String>,
    /// See [`Indexer::search_counted`]. 0 for a failed search.
    pub answered: usize,
}

/// Collapses one release reported by several indexers into one, keyed
/// by `info_hash`, else `guid` (some private trackers omit the hash).
/// Attribution goes to the lowest priority number (then lowest id), and
/// seeders and leechers take the max across reports. Output is sorted by
/// priority then id.
///
/// For automatic searches only: an interactive list should keep one row
/// per indexer so the user can pick the tracker.
pub fn dedup_for_auto_search(releases: Vec<Release>) -> Vec<Release> {
    let mut by_key: HashMap<String, Release> = HashMap::new();
    for release in releases {
        let key = if !release.info_hash.is_empty() {
            release.info_hash.to_ascii_lowercase()
        } else if !release.guid.is_empty() {
            release.guid.clone()
        } else {
            // No hash, no guid: keep it, unmerged across indexers.
            format!("__{}_{}", release.indexer_id, release.title)
        };
        match by_key.get_mut(&key) {
            None => {
                by_key.insert(key, release);
            }
            Some(existing) => {
                let take_new = release.indexer_priority < existing.indexer_priority
                    || (release.indexer_priority == existing.indexer_priority
                        && release.indexer_id < existing.indexer_id);
                let merged_seeders = existing.seeders.max(release.seeders);
                let merged_leechers = existing.leechers.max(release.leechers);
                if take_new {
                    *existing = release;
                }
                existing.seeders = merged_seeders;
                existing.leechers = merged_leechers;
            }
        }
    }
    let mut out: Vec<Release> = by_key.into_values().collect();
    out.sort_by(|a, b| {
        a.indexer_priority
            .cmp(&b.indexer_priority)
            .then(a.indexer_id.cmp(&b.indexer_id))
    });
    out
}

/// A fresh [`crate::IndexerCache`] from the enabled rows. A row that
/// fails to build is logged and left out.
pub async fn rebuild_cache(db: &sqlx::SqlitePool) -> crate::IndexerCache {
    let rows = match crate::models::indexers::list_enabled(db).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("indexers: failed to load from DB: {e}");
            Vec::new()
        }
    };
    // Row and client pass through one filter_map: zipping two lists
    // after a skip misaligns them and writes one row's caps under
    // another's id.
    let pairs: Vec<(crate::models::indexers::Indexer, Arc<dyn Indexer>)> = rows
        .into_iter()
        .filter_map(|row| match torznab::TorznabIndexer::from_row_arc(&row) {
            Ok(idx) => Some((row, idx)),
            Err(e) => {
                tracing::warn!("indexers: skipping #{} ({}) — {}", row.id, row.name, e);
                None
            }
        })
        .collect();

    // Probe caps for rows with none, detached so a slow indexer can't
    // block startup or a settings save. The probing client is the one in
    // the list, so it asks for the categories it learns from its next
    // search on. A failure waits for the next rebuild.
    for (row, client) in &pairs {
        if !row.caps_json.is_empty() {
            continue;
        }
        let db_clone = db.clone();
        let client_clone = client.clone();
        let row_id = row.id;
        let row_name = row.name.clone();
        tokio::spawn(async move {
            match client_clone.caps().await {
                Ok(caps) => match serde_json::to_string(&caps) {
                    Ok(json) => {
                        if let Err(e) =
                            crate::models::indexers::update_caps(&db_clone, row_id, &json).await
                        {
                            tracing::warn!(
                                "indexers: caps probe persist failed for #{} ({}): {}",
                                row_id,
                                row_name,
                                e
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "indexers: caps serialize failed for #{} ({}): {}",
                            row_id,
                            row_name,
                            e
                        );
                    }
                },
                Err(e) => {
                    tracing::debug!(
                        "indexers: caps probe failed for #{} ({}): {}",
                        row_id,
                        row_name,
                        e
                    );
                }
            }
        });
    }

    let clients: Vec<Arc<dyn Indexer>> = pairs.into_iter().map(|(_, c)| c).collect();
    Arc::new(tokio::sync::RwLock::new(Arc::new(clients)))
}

/// Rebuild into the existing cache, so every holder of the
/// `state.indexers` clone sees the new list.
pub async fn refresh_cache_in_place(cache: &crate::IndexerCache, db: &sqlx::SqlitePool) {
    // One rebuild at a time, from the table read to the swap, so the
    // rebuild of an earlier save never swaps in after a later one's
    // (`download_client::rebuild_clients_cache` has the reason).
    static REBUILD_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _in_order = REBUILD_ORDER.lock().await;
    let rebuilt = rebuild_cache(db).await;
    let new_inner = rebuilt.read().await.clone();
    let mut guard = cache.write().await;
    *guard = new_inner;
}

/// Each indexer's latest failed search, with when, by id: the
/// counterpart of `nyaa::LAST_SEARCH_FAILURE`. The collectors keep only
/// hits, so a caller left with nothing asks [`search_failures_since`]
/// whether that was "no release" or "an indexer did not answer". Never
/// cleared: a reader compares the time.
static LAST_SEARCH_FAILURES: LazyLock<Mutex<HashMap<i64, (Instant, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// An indexer whose search failed, for [`search_failures_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedSearch {
    pub indexer_name: String,
    pub error: String,
}

/// Those of `indexers` whose search failed at or after `since`, in the
/// list's order, each with its latest error. Process-wide, so another
/// request's failure in the same moments counts too: it is read only to
/// explain an empty result, where that is still the truer account.
pub fn search_failures_since(since: Instant, indexers: &[Arc<dyn Indexer>]) -> Vec<FailedSearch> {
    let failures = LAST_SEARCH_FAILURES.lock().unwrap();
    indexers
        .iter()
        .filter_map(|idx| {
            let (at, error) = failures.get(&idx.id())?;
            (*at >= since).then(|| FailedSearch {
                indexer_name: idx.name().to_string(),
                error: error.clone(),
            })
        })
        .collect()
}

/// Search every indexer concurrently, each under its own timeout and
/// [`pacing`].
/// Failures come back per indexer and are recorded for
/// [`search_failures_since`].
pub async fn fan_out_search(
    indexers: &[Arc<dyn Indexer>],
    query: &SearchQuery,
) -> Vec<IndexerSearchOutcome> {
    use futures_util::future::join_all;
    let futures = indexers.iter().map(|idx| async move {
        let (result, answered) = match idx.search_counted(query).await {
            Ok((releases, answered)) => (Ok(releases), answered),
            Err(e) => (Err(e), 0),
        };
        IndexerSearchOutcome {
            indexer_id: idx.id(),
            indexer_name: idx.name().to_string(),
            result,
            answered,
        }
    });
    let outcomes = join_all(futures).await;
    for outcome in &outcomes {
        tell_health(
            health::outcomes::Service::Indexer(outcome.indexer_id),
            outcome.result.as_ref().err(),
        );
    }
    let failed: Vec<(i64, &String)> = outcomes
        .iter()
        .filter_map(|o| o.result.as_ref().err().map(|e| (o.indexer_id, e)))
        .collect();
    if !failed.is_empty() {
        let now = Instant::now();
        let mut failures = LAST_SEARCH_FAILURES.lock().unwrap();
        for (id, error) in failed {
            failures.insert(id, (now, error.clone()));
        }
    }
    outcomes
}

/// Whether a source answered, for System, Health. A cooldown Ryokan keeps
/// says nothing about it.
pub fn tell_health(source: health::outcomes::Service, error: Option<&String>) {
    match error {
        None => health::outcomes::worked(source),
        Some(error) if error.starts_with("Indexer rate-limited") => {}
        Some(error) => health::outcomes::failed(source, error),
    }
}

impl Release {
    fn usenet_post(&self) -> Option<crate::models::grabbed_torrents::UsenetPost> {
        self.usenet
            .then(|| crate::models::grabbed_torrents::UsenetPost {
                indexer_id: Some(self.indexer_id),
                guid: self.guid.clone(),
                posted_at: self.publish_date,
                size_bytes: i64::try_from(self.size_bytes).unwrap_or(0),
            })
    }

    /// This release as an RSS item. `RssSource::Indexer` carries the id
    /// and `kind` (the row's `torznab` / `newznab`) so the grab routes
    /// through the indexer's client pin and the protocol check.
    pub fn to_rss_item(
        &self,
        indexer_name: &str,
        indexer_kind: &str,
    ) -> crate::services::rss::RssItem {
        let crate::services::release_title::ReleaseFields {
            group,
            resolution,
            is_batch,
        } = crate::services::release_title::release_fields(&self.title);
        crate::services::rss::RssItem {
            title: self.title.clone(),
            link: self.link.clone(),
            guid: self.guid.clone(),
            // On torznab `link` is the .torrent (enclosure) URL.
            torrent: self.link.clone(),
            magnet: self.magnet.clone(),
            // Empty for newznab; RSS dedup then keys on the GUID.
            info_hash: self.info_hash.clone(),
            group,
            resolution,
            is_batch,
            categories: self.categories.clone(),
            posted: Some(self.publish_date)
                .filter(|at| *at > 0)
                .and_then(crate::services::datetime::from_unix)
                .map(|at| at.date()),
            size_bytes: i64::try_from(self.size_bytes).unwrap_or(0),
            source: crate::services::rss::RssSource::Indexer {
                id: self.indexer_id,
                name: indexer_name.to_string(),
                kind: indexer_kind.to_string(),
            },
            usenet: self.usenet_post(),
        }
    }

    /// This release as a search result, scored beside Nyaa's. The
    /// classification fields are left empty for `classify_release` to
    /// fill (without Nyaa's description layer).
    pub fn into_search_result(self) -> crate::services::nyaa::SearchResult {
        let crate::services::release_title::ReleaseFields {
            group,
            resolution,
            is_batch,
        } = crate::services::release_title::release_fields(&self.title);
        let usenet = self.usenet_post();
        let indexer_id = self.indexer_id;
        let indexer_name = self.indexer_name;
        crate::services::nyaa::SearchResult {
            match_provenance: None,
            title: self.title,
            link: self.link.clone(),
            magnet: self.magnet,
            torrent: self.link,
            size: format_bytes_human(self.size_bytes),
            size_bytes: self.size_bytes as i64,
            seeders: self.seeders.unwrap_or(0),
            leechers: self.leechers,
            downloads: 0,
            group,
            resolution,
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch,
            // Nyaa's trusted-uploader flag has no indexer equivalent.
            is_trusted: false,
            score: 0,
            info_hash: self.info_hash,
            score_breakdown: Vec::new(),
            upload_date: format_publish_date(self.publish_date),
            // Becomes `grabbed_torrents.indexer_id` at grab time.
            indexer_id: Some(indexer_id),
            indexer_name,
            usenet,
        }
    }
}

fn format_bytes_human(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gib >= 1.0 {
        format!("{:.1} GiB", gib)
    } else {
        format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn format_publish_date(unix_ts: i64) -> String {
    if unix_ts <= 0 {
        return String::new();
    }
    // Nyaa's "YYYY-MM-DD HH:MM" UTC shape.
    let days = unix_ts.div_euclid(86400);
    let secs_of_day = unix_ts.rem_euclid(86400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;

    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, hour, minute)
}

/// The indexer's recent items for the RSS sync: an empty-`q` search,
/// which Prowlarr, Jackett and native indexers answer with their latest
/// releases. `categories` is [`rss_categories`]; the client narrows it
/// as for a search (the row's own Categories win when set).
pub async fn fetch_indexer_rss(
    indexer: &dyn Indexer,
    categories: &[i32],
) -> Result<Vec<crate::services::rss::RssItem>, String> {
    let releases = indexer
        .search(&SearchQuery {
            q: String::new(),
            categories: categories.to_vec(),
            limit: None,
            offset: None,
        })
        .await?;
    let name = indexer.name().to_string();
    let kind = indexer.kind().to_string();
    Ok(releases
        .iter()
        .map(|r| r.to_rss_item(&name, &kind))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(
        indexer_id: i64,
        priority: i32,
        info_hash: &str,
        guid: &str,
        title: &str,
        seeders: i32,
    ) -> Release {
        Release {
            indexer_id,
            indexer_priority: priority,
            indexer_name: format!("Indexer{indexer_id}"),
            title: title.to_string(),
            guid: guid.to_string(),
            link: String::new(),
            magnet: String::new(),
            usenet: false,
            publish_date: 0,
            size_bytes: 1_000_000_000,
            seeders: Some(seeders),
            leechers: 0,
            info_hash: info_hash.to_string(),
            categories: vec![TORZNAB_CAT_ANIME],
            download_volume_factor: None,
            upload_volume_factor: None,
            extra: HashMap::new(),
        }
    }

    // ── search_failures_since ────────────────────────────────────────

    /// An indexer that answers every search with `result`.
    struct StubIndexer {
        id: i64,
        name: &'static str,
        result: Result<Vec<Release>, String>,
    }

    #[async_trait::async_trait]
    impl Indexer for StubIndexer {
        fn id(&self) -> i64 {
            self.id
        }
        fn name(&self) -> &str {
            self.name
        }
        fn priority(&self) -> i32 {
            25
        }
        fn is_private_tracker(&self) -> bool {
            false
        }
        async fn caps(&self) -> Result<IndexerCaps, String> {
            Ok(IndexerCaps::default())
        }
        async fn search(&self, _query: &SearchQuery) -> Result<Vec<Release>, String> {
            self.result.clone()
        }
    }

    /// The collectors drop a failed outcome and keep the hits, so the
    /// fan-out itself is what puts the failure on record: for the
    /// indexer that failed, from the moment it failed. The ids are
    /// this test's own because the record is process-wide.
    #[tokio::test]
    async fn a_failed_fan_out_is_on_record_for_the_indexer_that_failed() {
        let down: Arc<dyn Indexer> = Arc::new(StubIndexer {
            id: 88_001,
            name: "Down",
            result: Err("indexer request failed: error sending request".to_string()),
        });
        let up: Arc<dyn Indexer> = Arc::new(StubIndexer {
            id: 88_002,
            name: "Up",
            result: Ok(vec![release(88_002, 25, "abc", "g1", "[Up] Show - 01", 3)]),
        });
        let indexers = vec![down, up.clone()];

        let before = Instant::now();
        assert!(
            search_failures_since(before, &indexers).is_empty(),
            "nothing has been searched yet"
        );

        let outcomes = fan_out_search(&indexers, &SearchQuery::default()).await;
        assert_eq!(outcomes.len(), 2, "a failure is still an outcome");
        assert_eq!(
            search_failures_since(before, &indexers),
            vec![FailedSearch {
                indexer_name: "Down".to_string(),
                error: "indexer request failed: error sending request".to_string(),
            }]
        );
        // Only the indexers the caller asked about.
        assert!(search_failures_since(before, &[up]).is_empty());
        // Only failures at or after `since`: a search that starts later
        // and gets an answer is not failed by this one.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert!(search_failures_since(Instant::now(), &indexers).is_empty());
    }

    // ── into_search_result ───────────────────────────────────────────

    /// The interactive list's Indexer column reads `indexer_name`; empty,
    /// it shows "Nyaa".
    #[test]
    fn into_search_result_propagates_indexer_name() {
        let r = release(7, 25, "abc", "g1", "[nekoBT] Show - 01", 10);
        let sr = r.into_search_result();
        assert_eq!(
            sr.indexer_name, "Indexer7",
            "indexer_name must round-trip through into_search_result()"
        );
        assert_eq!(sr.indexer_id, Some(7));
    }

    #[test]
    fn into_search_result_handles_empty_indexer_name() {
        let mut r = release(7, 25, "abc", "g1", "Show - 01", 10);
        r.indexer_name = String::new();
        let sr = r.into_search_result();
        assert!(sr.indexer_name.is_empty());
    }

    // ── dedup_for_auto_search ────────────────────────────────────────

    #[test]
    fn dedup_keeps_single_release_unchanged() {
        let input = vec![release(1, 25, "abc123", "g1", "Show", 10)];
        let out = dedup_for_auto_search(input);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].info_hash, "abc123");
        assert_eq!(out[0].seeders, Some(10));
    }

    #[test]
    fn dedup_attributes_to_lower_priority_indexer() {
        let input = vec![
            release(2, 50, "abc123", "g1", "Show (mirror)", 5),
            release(1, 5, "abc123", "g2", "Show (preferred)", 8),
        ];
        let out = dedup_for_auto_search(input);
        assert_eq!(out.len(), 1, "same infohash must collapse to one row");
        assert_eq!(out[0].indexer_id, 1);
        assert_eq!(out[0].title, "Show (preferred)");
    }

    #[test]
    fn dedup_aggregates_seeders_via_max_across_reporters() {
        let input = vec![
            release(1, 5, "abc123", "g1", "Show", 8),
            release(2, 50, "abc123", "g2", "Show (mirror)", 42),
        ];
        let out = dedup_for_auto_search(input);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].seeders, Some(42), "max seeders across reporters");
    }

    #[test]
    fn dedup_falls_back_to_guid_when_infohash_empty() {
        let input = vec![
            release(1, 5, "", "private-guid-1", "Show", 5),
            release(1, 5, "", "private-guid-1", "Show", 5),
        ];
        let out = dedup_for_auto_search(input);
        assert_eq!(
            out.len(),
            1,
            "same guid must collapse even without infohash"
        );
    }

    #[test]
    fn dedup_keeps_no_key_releases_separate_per_indexer() {
        // No hash, no guid: can't tell they're one release, so keep both.
        let input = vec![
            release(1, 5, "", "", "Show A", 5),
            release(2, 50, "", "", "Show A", 5),
        ];
        let out = dedup_for_auto_search(input);
        assert_eq!(
            out.len(),
            2,
            "no-key releases from different indexers stay distinct"
        );
    }

    #[test]
    fn dedup_output_is_sorted_by_priority_ascending() {
        let input = vec![
            release(2, 50, "h2", "g2", "Low priority", 5),
            release(1, 5, "h1", "g1", "High priority", 5),
            release(3, 25, "h3", "g3", "Mid priority", 5),
        ];
        let out = dedup_for_auto_search(input);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].indexer_priority, 5);
        assert_eq!(out[1].indexer_priority, 25);
        assert_eq!(out[2].indexer_priority, 50);
    }

    // ── formatting helpers ──────────────────────────────────────────

    #[test]
    fn format_bytes_human_zero_renders_empty() {
        assert_eq!(super::format_bytes_human(0), "");
    }

    #[test]
    fn format_bytes_human_under_gib_uses_mib() {
        assert_eq!(super::format_bytes_human(500 * 1024 * 1024), "500 MiB");
    }

    #[test]
    fn format_bytes_human_at_or_above_gib_uses_gib() {
        assert_eq!(super::format_bytes_human(1024 * 1024 * 1024), "1.0 GiB");
        assert_eq!(super::format_bytes_human(2 * 1024u64.pow(3)), "2.0 GiB");
    }

    #[test]
    fn format_publish_date_zero_or_negative_renders_empty() {
        assert_eq!(super::format_publish_date(0), "");
        assert_eq!(super::format_publish_date(-1), "");
    }

    #[test]
    fn format_publish_date_round_trips_known_dates() {
        assert_eq!(super::format_publish_date(1), "1970-01-01 00:00");
        assert_eq!(super::format_publish_date(86_400), "1970-01-02 00:00");
        // A century boundary.
        assert_eq!(super::format_publish_date(946_684_800), "2000-01-01 00:00");
    }

    // ── rebuild_cache row/client pairing ─────────────────────────────

    #[tokio::test]
    async fn rebuild_cache_drops_bad_rows_without_misaligning_clients() {
        // A failed row mid-list (B, empty URL) must not shift the
        // clients against the rows: the caps probe writes by row id.
        use crate::models::indexers::{IndexerForm, KIND_TORZNAB, insert};

        let db = crate::test_support::in_memory_pool().await;

        let mk = |name: &str, url: &str, priority: i32| IndexerForm {
            name: Box::leak(name.to_string().into_boxed_str()),
            kind: KIND_TORZNAB,
            url: Box::leak(url.to_string().into_boxed_str()),
            api_key: "k",
            priority,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        };
        let a_id = insert(&db, mk("A", "https://a.example/api", 5))
            .await
            .unwrap();
        let _b_id = insert(&db, mk("B_bad", "", 25)).await.unwrap();
        let c_id = insert(&db, mk("C", "https://c.example/api", 50))
            .await
            .unwrap();

        let cache = rebuild_cache(&db).await;
        let snapshot = cache.read().await.clone();

        assert_eq!(snapshot.len(), 2, "B (bad URL) must be dropped");
        assert_eq!(snapshot[0].id(), a_id, "first surviving entry must be A");
        assert_eq!(snapshot[1].id(), c_id, "second surviving entry must be C");
        assert!(
            !snapshot.iter().any(|c| c.id() == _b_id),
            "B's id must not survive — its client was never instantiated"
        );
    }
}

#[cfg(test)]
mod caps_probe_tests {
    use super::*;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const NO_RELEASES: &str = r#"<rss version="2.0"><channel/></rss>"#;

    /// An indexer saved with no caps is asked for what its caps say from
    /// the moment they are read, with no restart and no second save:
    /// sukebei behind Prowlarr answers `cat=5070` with nothing.
    #[tokio::test]
    async fn a_new_indexers_categories_are_used_once_its_caps_are_read() {
        use crate::models::indexers as model;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("t", "caps"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<caps><categories><category id="6000" name="XXX"/><category id="125996" name="Adult Anime"/></categories></caps>"#,
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("t", "tvsearch"))
            .respond_with(ResponseTemplate::new(200).set_body_string(NO_RELEASES))
            .mount(&server)
            .await;
        let db = crate::test_support::in_memory_pool().await;
        let cache: crate::IndexerCache = Default::default();
        let id = model::insert(
            &db,
            model::IndexerForm {
                name: "Sukebei",
                kind: model::KIND_TORZNAB,
                url: &format!("{}/api", server.uri()),
                api_key: "k",
                priority: 25,
                enabled: true,
                is_private_tracker: false,
                whole_torrents: false,
                seed_ratio: None,
                seed_time_minutes: None,
                min_seeders: 1,
                request_timeout_secs: None,
                download_client_id: None,
                rss_enabled: false,
                categories: "",
            },
        )
        .await
        .unwrap();
        refresh_cache_in_place(&cache, &db).await;

        let stored = async {
            loop {
                let row = model::get_by_id(&db, id).await.unwrap().unwrap();
                if !row.caps_json.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), stored)
            .await
            .expect("the probe stores the caps");

        let indexers = cache.read().await.clone();
        fan_out_search(
            &indexers,
            &SearchQuery {
                q: "Show".to_string(),
                categories: vec![TORZNAB_CAT_ANIME],
                ..Default::default()
            },
        )
        .await;
        let asked: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter_map(|r| {
                let mut pairs = r.url.query_pairs();
                pairs
                    .find(|(name, _)| name == "cat")
                    .map(|(_, cats)| cats.into_owned())
            })
            .collect();
        assert_eq!(asked, ["6000"]);
    }
}

#[cfg(test)]
mod search_categories_tests {
    use super::*;

    #[test]
    fn request_categories_fall_back_to_what_the_indexer_reports() {
        // No caps yet: ask as requested.
        assert_eq!(resolve_request_categories(&[5070], &[]), vec![5070]);
        // A multi-category tracker: keep the supported subset.
        let nyaa = [5000, 2000, 140679, 127720];
        assert_eq!(
            resolve_request_categories(&[5070, 2000], &nyaa),
            vec![5070, 2000]
        );
        assert_eq!(resolve_request_categories(&[5070], &nyaa), vec![5070]);
        // sukebei through Prowlarr reports XXX and custom adult cats only:
        // an anime-only request becomes XXX.
        let sukebei = [6000, 125996, 140679];
        assert_eq!(resolve_request_categories(&[5070], &sukebei), vec![6000]);
        assert_eq!(
            resolve_request_categories(&[5070, 6000], &sukebei),
            vec![6000]
        );
        // YTS reports Movies only: a series request becomes Movies.
        let yts = [2000, 100044, 100045];
        assert_eq!(resolve_request_categories(&[5070], &yts), vec![2000]);
        assert_eq!(resolve_request_categories(&[5070, 2000], &yts), vec![2000]);
        // Only custom categories: send those.
        assert_eq!(
            resolve_request_categories(&[5070], &[100001, 100002]),
            vec![100001, 100002]
        );
    }

    #[test]
    fn the_fallback_asks_only_for_what_can_be_video() {
        // Nipponsei: music.
        assert!(resolve_request_categories(&[5070], &[3000, 3040, 100001]).is_empty());
        // EBookBay: books.
        assert!(resolve_request_categories(&[5070, 2000], &[7000, 7030]).is_empty());
        assert!(resolve_request_categories(&[5070], &[1000, 4000, 4050]).is_empty());
        assert_eq!(
            resolve_request_categories(&[5070], &[2000, 2040, 3000, 7000]),
            vec![2000]
        );
        // Children alone.
        assert_eq!(
            resolve_request_categories(&[5070], &[2040, 2045, 3040]),
            vec![2040, 2045]
        );
        // Everything under Other: an indexer that sorts nothing. Beside
        // another category, Other is what is left over.
        assert_eq!(resolve_request_categories(&[5070], &[8000]), vec![8000]);
        assert!(resolve_request_categories(&[5070], &[7000, 8000]).is_empty());
    }

    #[test]
    fn filed_for_series_refuses_what_is_no_video_and_adult_uploads_for_the_rest() {
        let tv = search_categories("TV", false);
        let adult = search_categories("OVA", true);
        for filed in [&[5070][..], &[5000], &[2040], &[8010], &[3020]] {
            assert!(filed_for_series(filed, &tv), "{filed:?}");
        }
        for filed in [&[3000][..], &[3040], &[7000, 7030], &[4000], &[1000]] {
            assert!(!filed_for_series(filed, &tv), "{filed:?}");
            assert!(!filed_for_series(filed, &adult), "{filed:?}");
        }
        assert!(!filed_for_series(&[6000, 125996], &tv));
        assert!(filed_for_series(&[6000, 125996], &adult));
        // One that fits is enough.
        assert!(filed_for_series(&[5070, 6000], &tv));
        assert!(filed_for_series(&[3040, 5070], &tv));
        // Nothing to go by.
        assert!(filed_for_series(&[], &tv));
        assert!(filed_for_series(&[140679], &tv));
    }

    #[test]
    fn known_category_ids_flattens_children_and_tolerates_missing_caps() {
        assert!(known_category_ids("").is_empty());
        let json = r#"{"categories":[{"id":2000,"name":"Movies","subcategories":[{"id":2040,"name":"HD","subcategories":[]}]},{"id":6000,"name":"XXX","subcategories":[]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
        assert_eq!(known_category_ids(json), vec![2000, 2040, 6000]);
    }

    #[test]
    fn rss_asks_for_every_category_the_library_needs() {
        assert_eq!(rss_categories([]), vec![5070]);
        assert_eq!(rss_categories([("TV", false), ("OVA", false)]), vec![5070]);
        assert_eq!(
            rss_categories([("TV", false), ("MOVIE", false)]),
            vec![2000, 5070]
        );
        assert_eq!(rss_categories([("TV", true)]), vec![5070, 6000]);
        // One entry per category however many series need it, in one
        // order whatever order the library lists them in.
        assert_eq!(
            rss_categories([("TV", true), ("MOVIE", false), ("MOVIE", true)]),
            vec![2000, 5070, 6000]
        );
    }

    #[test]
    fn categories_follow_format_and_adult_flag() {
        assert_eq!(search_categories("TV", false), vec![5070]);
        assert_eq!(search_categories("OVA", false), vec![5070]);
        assert_eq!(search_categories("MOVIE", false), vec![5070, 2000]);
        assert_eq!(search_categories("TV", true), vec![5070, 6000]);
        assert_eq!(search_categories("MOVIE", true), vec![5070, 2000, 6000]);
        assert_eq!(search_categories("", true), vec![5070, 6000]);
    }
}
