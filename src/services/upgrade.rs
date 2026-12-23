use std::collections::{HashMap, HashSet, VecDeque};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, metadata_cache, series};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};
use crate::services::source::{self, ClassificationResult};
use crate::services::{auto_search, grab_narrowing, logger, media, own_season};

static UPGRADE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Whether an upgrade search is running right now. The Run now handler
/// asks before it marks a run started, so a refused run does not write
/// over the row of the one still going.
pub fn is_running() -> bool {
    UPGRADE_LOCK.try_lock().is_err()
}

pub struct UpgradeSummary {
    pub series_checked: usize,
    pub episodes_checked: usize,
    pub upgrades_grabbed: usize,
    pub detail: String,
    /// The task run's status: `"warn"` when the pass stopped early
    /// because the rest of it could grab nothing, `"ok"` otherwise.
    pub status: &'static str,
}

/// Whether a failed add (or `DownloadClient::test`) means the client could
/// not be reached or would not let Ryokan in, as opposed to refusing this
/// release. Read off the clients' error text: reqwest's transport error, a
/// refused login, a gateway answering for a client that is down, a label
/// Deluge can't hold.
pub(crate) fn client_unreachable(err: &str) -> bool {
    const SIGNS: &[&str] = &[
        "error sending request",
        "qbit login failed",
        "qbit auth failed",
        "Deluge auth failed",
        "Deluge label '",
        "Deluge daemon not connected",
        "Transmission auth failed",
        "rtorrent auth failed",
        "SAB rejected addurl: API key",
        "SAB API key missing or invalid",
        "HTTP 401",
        "HTTP 403",
        "HTTP 502",
        "HTTP 503",
        "HTTP 504",
    ];
    SIGNS.iter().any(|sign| err.contains(sign))
}

/// How many of one target's releases a client may refuse before a search
/// goes on to the next target. Past a few it is the client, not the
/// releases, and each add can take a while to be answered.
pub(crate) const MAX_REFUSALS_PER_TARGET: usize = 3;

/// How long the check before searching waits for one client.
const CLIENT_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The sweep's pause after each search and after each series, so it doesn't
/// hammer Nyaa. Next to nothing in the tests, whose Nyaa is a mock.
const SEARCH_PAUSE: std::time::Duration = sweep_pause(3000);
const SERIES_PAUSE: std::time::Duration = sweep_pause(2000);

const fn sweep_pause(millis: u64) -> std::time::Duration {
    std::time::Duration::from_millis(if cfg!(any(test, feature = "test-support")) {
        1
    } else {
        millis
    })
}

/// The clients an automatic grab can go to: the Nyaa card's when Nyaa is
/// searched, and each indexer's. `Err` when nothing a search finds could
/// be sent anywhere, with the reason. (Asking for a torrent default instead
/// would refuse every search of a SABnzbd-only setup.)
pub(crate) async fn grab_routes(
    state: &AppState,
    cfg: &config::Config,
) -> Result<HashSet<i64>, String> {
    let indexer_ids: Vec<i64> = state.indexers.read().await.iter().map(|i| i.id()).collect();
    let mut answers = Vec::new();
    if cfg.nyaa_enabled {
        answers.push(
            state
                .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
                .await,
        );
    }
    for indexer_id in indexer_ids {
        answers.push(state.client_for_indexer_with_id(Some(indexer_id)).await);
    }
    let mut routes: HashSet<i64> = HashSet::new();
    let mut why = crate::NO_DOWNLOAD_CLIENT.to_string();
    for answer in answers {
        match answer {
            Ok((_, id)) => {
                routes.insert(id);
            }
            // A source whose own client is off says more than one with no
            // client at all.
            Err(reason) if why == crate::NO_DOWNLOAD_CLIENT => why = reason,
            Err(_) => {}
        }
    }
    if routes.is_empty() {
        return Err(why);
    }
    Ok(routes)
}

/// Ask each client in `routes` once (`DownloadClient::test`), in parallel
/// and each for at most 15 s, before searching. Returns the ones that could
/// not be reached, with the answer. A slow client is not counted: its adds
/// decide. `test` is the Settings Test button's call, so it also creates
/// SABnzbd's missing category and makes one qBittorrent login attempt.
pub(crate) async fn unreachable_routes(
    state: &AppState,
    routes: &HashSet<i64>,
) -> HashMap<i64, String> {
    let pool = state.download_clients.read().await.clone();
    let checks = routes.iter().filter_map(|id| {
        let client = pool.clients.get(id)?.clone();
        let id = *id;
        Some(async move {
            match tokio::time::timeout(CLIENT_CHECK_TIMEOUT, client.test()).await {
                Ok(Err(err)) if client_unreachable(&err) => Some((id, err)),
                _ => None,
            }
        })
    });
    futures_util::future::join_all(checks)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Whether the clients `unreachable_routes` found cover every route,
/// so nothing a search finds could be grabbed.
pub(crate) fn no_route_reachable(
    routes: &HashSet<i64>,
    unreachable: &HashMap<i64, String>,
) -> bool {
    !routes.is_empty() && routes.iter().all(|id| unreachable.contains_key(id))
}

/// The releases grabbed for a series, by info hash and title. The one a
/// file came from is found under another title too: Nyaa's get edited, and
/// an indexer can word one its own way.
#[derive(Debug, Default)]
pub struct GrabbedReleases(HashSet<(String, String)>);

impl GrabbedReleases {
    /// Another series' pack that routed files to this one counts. A failed
    /// read leaves the titles alone to tell.
    pub(crate) async fn read(db: &sqlx::SqlitePool, series_id: i64) -> Self {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT LOWER(g.hash), g.torrent_name FROM grabbed_torrents g \
             WHERE g.hash != '' AND (g.series_id = ?1 OR EXISTS ( \
                 SELECT 1 FROM grabbed_torrent_series r \
                 WHERE r.grab_id = g.id AND r.series_id = ?1))",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .unwrap_or_default();
        Self(rows.into_iter().collect())
    }

    /// Whether the grab titled `title` was the torrent `info_hash`.
    fn is_torrent_of(&self, title: &str, info_hash: &str) -> bool {
        !info_hash.is_empty()
            && self
                .0
                .contains(&(info_hash.to_lowercase(), title.to_string()))
    }
}

/// The upgrade decision for one on-disk episode against a found release:
/// `source::judge_upgrade` over the tag row's release title, group and
/// Custom Format score, or the bare file when there is no row. Shared by
/// the sweep and the Wanted cutoff search so both judge a file alike.
#[allow(clippy::too_many_arguments)]
pub fn judge_release_for_episode(
    policy: &source::UpgradePolicy,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    existing_classification: &source::ClassificationResult,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
    disk_file: Option<&media::EpisodeFile>,
    incoming_classification: &source::ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
    releases: &GrabbedReleases,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    if tag.is_some_and(|t| releases.is_torrent_of(&t.release_title, &result.info_hash)) {
        return Err(source::UpgradeRejection::SameRelease);
    }
    let no_seadex_hashes: HashSet<String> = HashSet::new();
    // No tag row: no group, no revision, no score (the renamed library file
    // is not a release title). Nor a score for a file Ryokan never grabbed,
    // whose stored title is its file name. The group is re-read from the
    // stored title like the incoming one's, since an old row's stored group
    // may differ.
    let (existing_title, existing_group, scorable) = match tag {
        Some(t) if !t.release_title.is_empty() => (
            t.release_title.as_str(),
            crate::services::release_title::release_fields(&t.release_title).group,
            t.grabbed_release,
        ),
        _ => (
            disk_file.map(|f| f.filename.as_str()).unwrap_or_default(),
            String::new(),
            false,
        ),
    };
    let existing_group = existing_group.as_str();
    let existing_file = source::ExistingFile {
        classification: existing_classification,
        release_title: if scorable { existing_title } else { "" },
        revision: media::parse_release_revision(existing_title),
        release_group: existing_group,
        cf_score: scorable.then(|| {
            crate::services::custom_formats::total_cf_score_for_release(
                cfs,
                existing_classification,
                existing_title,
                existing_group,
                disk_file.map(|f| f.size_bytes as i64).unwrap_or(0),
                "",
                &no_seadex_hashes,
            )
        }),
        age_days: None,
        picked_by_ryokan: tag.is_some_and(|t| t.picked_by_ryokan),
        fell_short: tag.map_or(&[], |t| &t.fell_short),
    };
    let candidate = source::UpgradeCandidate {
        classification: incoming_classification,
        title: &result.title,
        revision: media::parse_release_revision(&result.title),
        release_group: &result.group,
        cf_score: crate::services::custom_formats::total_cf_score_for_release(
            cfs,
            incoming_classification,
            &result.title,
            &result.group,
            result.size_bytes,
            &result.info_hash,
            &no_seadex_hashes,
        ),
    };
    source::judge_upgrade(policy, &existing_file, &candidate, false)
}

/// An episode a release covers and may not replace, or may not download
/// a second time, with the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageRefusal {
    pub episode: i32,
    pub rejection: source::UpgradeRejection,
}

/// Goes on from "a release that".
impl std::fmt::Display for CoverageRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { episode, rejection } = self;
        match rejection {
            source::UpgradeRejection::Downloading => {
                write!(
                    f,
                    "also holds episode {episode}, which is already downloading"
                )
            }
            _ => write!(f, "would also replace episode {episode} ({rejection})"),
        }
    }
}

/// What an automatic grab needs to know about the files it would
/// replace: the series' folder scan, its tag rows, and the two series
/// switches that rule a replacement out before any quality is compared.
pub struct CoverageContext<'a> {
    pub policy: &'a source::UpgradePolicy,
    pub cfs: &'a [crate::services::custom_formats::CompiledCustomFormat],
    pub quality_tags: &'a HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
    pub disk_files: &'a [media::EpisodeFile],
    pub releases: &'a GrabbedReleases,
    /// The episodes only a file of an unclear season holds
    /// (`own_season::SeriesFiles::unclear_episodes`).
    pub unclear: &'a HashSet<i32>,
    /// The episodes on their way (`episode_tags::downloading_episodes`),
    /// what this search has sent included. Only an upgrade asks.
    pub downloading: &'a HashSet<i32>,
    /// The series' Upgrades switch.
    pub series_allows_upgrades: bool,
    /// The release is from a private tracker and the series takes no
    /// upgrades from those.
    pub private_tracker_blocked: bool,
}

/// Whether a release may be grabbed automatically, given every episode it
/// covers (`covered`, the grab's own episode list). The import replaces
/// each one's file, so each on-disk episode must pass what a search for it
/// alone would ask: the Upgrades switch, the private-tracker rule, the pin,
/// the same-episodes rule, and `judge_release_for_episode`. Judging a pack
/// only against the searched episode let it replace a pinned file beside.
///
/// An upgrade takes no release holding an episode that is downloading
/// either: for one file, a pack would bring every single just sent again.
/// It can wait. A missing episode cannot, when its only release is a file
/// that holds its neighbor too.
///
/// `judged` is the episode the caller judges itself (its upgrade
/// target), left out here. `Err` names the lowest episode refused.
pub fn judge_release_coverage(
    ctx: &CoverageContext<'_>,
    covered: &[i32],
    judged: Option<i32>,
    incoming_classification: &source::ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Result<(), CoverageRefusal> {
    let mut episodes: Vec<i32> = covered.to_vec();
    episodes.sort_unstable();
    episodes.dedup();
    for &episode in &episodes {
        if judged == Some(episode) {
            continue;
        }
        let refuse = |rejection| Err(CoverageRefusal { episode, rejection });
        if judged.is_some() && ctx.downloading.contains(&episode) {
            return refuse(source::UpgradeRejection::Downloading);
        }
        if let Some(rejection) =
            file_refusal(ctx, &episodes, episode, incoming_classification, result)
        {
            return refuse(rejection);
        }
    }
    Ok(())
}

/// Why a release holding `covered` may not replace the file of `episode`,
/// one of them. `None` when it may, or when no file holds the episode.
fn file_refusal(
    ctx: &CoverageContext<'_>,
    covered: &[i32],
    episode: i32,
    incoming_classification: &source::ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Option<source::UpgradeRejection> {
    let file = ctx.disk_files.iter().find(|f| f.holds(episode))?;
    if ctx.unclear.contains(&episode) {
        return Some(crate::services::own_season::SeriesFiles::refusal(file));
    }
    if !ctx.series_allows_upgrades {
        return Some(source::UpgradeRejection::SeriesUpgradesOff);
    }
    if ctx.private_tracker_blocked {
        return Some(source::UpgradeRejection::PrivateTracker);
    }
    if file.is_multi_episode() && !file.episodes().all(|e| covered.contains(&e)) {
        return Some(source::UpgradeRejection::SpanNotCovered);
    }
    let tag = ctx.quality_tags.get(&episode);
    if tag.is_some_and(|t| t.manual_override) {
        return Some(source::UpgradeRejection::Pinned);
    }
    let existing = auto_search::resolve_existing_classification(file, tag);
    judge_release_for_episode(
        ctx.policy,
        ctx.cfs,
        &existing,
        tag,
        Some(file),
        incoming_classification,
        result,
        ctx.releases,
    )
    .err()
}

/// Whether nothing in a pack holding `covered` may land: a file on disk
/// has each of the episodes, and the pack may replace none of them. Names
/// the first. An empty list says nothing about what the pack holds, and a
/// file that may be another season's is left where it is, with the pack's
/// beside it.
pub fn brings_nothing(
    ctx: &CoverageContext<'_>,
    covered: &[i32],
    incoming_classification: &source::ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Option<CoverageRefusal> {
    let mut refusals = covered.iter().map(|&episode| {
        file_refusal(ctx, covered, episode, incoming_classification, result)
            .filter(|rejection| *rejection != source::UpgradeRejection::SeasonUnclear)
            .map(|rejection| CoverageRefusal { episode, rejection })
    });
    let first = refusals.next()??;
    refusals.all(|refusal| refusal.is_some()).then_some(first)
}

/// The grabs under way or imported when an automatic path read the library
/// it is about to search for, by id and state. The sweep, the series and
/// Wanted searches and RSS run side by side under their own locks, and
/// minutes can pass before a send, so each looks again right before it
/// sends ([`GrabsSeen::taken_since`]), or two of them grab the same episode.
pub(crate) struct GrabsSeen {
    grabs: Option<HashSet<(i64, String)>>,
    /// What another series' pack held for a series then (auto-expand's
    /// routes): the grab, the series it routes files to, and the grab's
    /// state. A pack's row names only the series it was grabbed for.
    routes: HashSet<(i64, i64, String)>,
}

impl GrabsSeen {
    /// Read before the tag rows and files the search goes by, so a grab
    /// made between the two reads counts as made since. One series'
    /// grabs, or with `None` everyone's.
    pub(crate) async fn read(db: &sqlx::SqlitePool, series_id: Option<i64>) -> Self {
        // A failed read is no reason to grab nothing.
        let grabs = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, state FROM grabbed_torrents \
             WHERE state IN ('pending', 'imported') AND (?1 IS NULL OR series_id = ?1)",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .ok()
        .map(|rows| rows.into_iter().collect());
        let routes = sqlx::query_as::<_, (i64, i64, String)>(
            "SELECT g.id, r.series_id, g.state FROM grabbed_torrent_series r \
             JOIN grabbed_torrents g ON g.id = r.grab_id \
             WHERE g.state IN ('pending', 'imported') AND r.series_id != g.series_id \
               AND (?1 IS NULL OR r.series_id = ?1)",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .map(|rows| rows.into_iter().collect())
        .unwrap_or_default();
        Self { grabs, routes }
    }

    /// This path's own grab is nobody else's.
    pub(crate) fn add_own(&mut self, grab_id: Option<i64>) {
        if let (Some(seen), Some(id)) = (&mut self.grabs, grab_id) {
            seen.insert((id, "pending".to_string()));
        }
    }

    /// The title of a grab another path made since, for one of the
    /// `covered` episodes (series-relative; none named is the whole
    /// series). A grab seen downloading and imported since counts too:
    /// the file the release was judged against is gone. One whose client
    /// has not answered yet has no episode list, and is read by its
    /// title; a title that names no episode may hold any. What another
    /// series' pack holds for this one (auto-expand's route, in this
    /// series' own numbers) counts as the pack's grab would.
    pub(crate) async fn taken_since(
        &self,
        db: &sqlx::SqlitePool,
        series_id: i64,
        covered: &[i32],
    ) -> Option<String> {
        let seen = self.grabs.as_ref()?;
        let rows: Vec<(i64, String, String, String, bool)> = sqlx::query_as(
            "SELECT id, state, torrent_name, episode_numbers, COALESCE(is_batch, 0) \
             FROM grabbed_torrents \
             WHERE series_id = ? AND state IN ('pending', 'imported') \
               AND COALESCE(verification, '') != 'misgrab'",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .ok()?;
        let mut grab_series: Option<GrabSeries> = None;
        for (id, state, title, episodes, is_batch) in rows {
            if seen.contains(&(id, state)) {
                continue;
            }
            let mut holds: Vec<i32> = serde_json::from_str(&episodes).unwrap_or_default();
            if holds.is_empty() {
                if grab_series.is_none() {
                    grab_series = Some(GrabSeries::load(db, series_id).await);
                }
                holds = grab_series
                    .as_ref()
                    .map(|series| grab_episode_list(&title, series, GrabFor::Whole, is_batch))
                    .unwrap_or_default();
            }
            if covered.is_empty() || holds.is_empty() || holds.iter().any(|e| covered.contains(e)) {
                return Some(title);
            }
        }
        let routed: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT g.id, g.state, g.torrent_name, r.episode_numbers \
             FROM grabbed_torrent_series r \
             JOIN grabbed_torrents g ON g.id = r.grab_id \
             WHERE r.series_id = ?1 AND g.series_id != ?1 \
               AND g.state IN ('pending', 'imported') \
               AND COALESCE(g.verification, '') != 'misgrab'",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .ok()?;
        for (id, state, title, episodes) in routed {
            if self.routes.contains(&(id, series_id, state)) {
                continue;
            }
            let holds: Vec<i32> = serde_json::from_str(&episodes).unwrap_or_default();
            if covered.is_empty() || holds.is_empty() || holds.iter().any(|e| covered.contains(e)) {
                return Some(title);
            }
        }
        None
    }
}

/// Whether a release is downloading for another library series. A
/// download has one grab row, so a pack covering two series is the one's
/// it was grabbed for: nothing would be recorded for the other, and its
/// episodes are not to be marked as downloading.
pub(crate) async fn downloading_for_another_series(
    db: &sqlx::SqlitePool,
    info_hash: &str,
    series_id: i64,
) -> bool {
    !info_hash.is_empty()
        && sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM grabbed_torrents \
             WHERE hash = ? AND series_id != ? AND state = 'pending'",
        )
        .bind(info_hash.to_lowercase())
        .bind(series_id)
        .fetch_optional(db)
        .await
        .is_ok_and(|row| row.is_some())
}

/// What [`run_once`] answers while another search holds the lock.
const ALREADY_RUNNING: &str = "Upgrade search is already running";

/// The daily search with its task row, as `main.rs`'s loop runs it.
///
/// Stands aside for a search already going (a Run now) and touches the row
/// only for a search of its own, so it never writes an error over the row
/// of the search in progress.
pub async fn run_scheduled(state: &AppState) {
    use crate::models::scheduled_tasks;
    if is_running() {
        return;
    }
    let _ = scheduled_tasks::mark_started(
        &state.db,
        "upgrade_search",
        "Searching for quality upgrades",
    )
    .await;
    let (status, detail, logged) = match tokio::time::timeout(
        std::time::Duration::from_secs(30 * 60),
        run_once(state),
    )
    .await
    {
        Ok(Ok(summary)) => (summary.status, summary.detail, None),
        // A Run now took the lock between the question above and the
        // search: the row is that run's to finish.
        Ok(Err(err)) if err == ALREADY_RUNNING => return,
        Ok(Err(err)) => ("error", err.clone(), Some(("Upgrade search failed", err))),
        Err(_) => (
            "error",
            "Timed out after 30 minutes".to_string(),
            Some((
                "Upgrade search timed out",
                "Exceeded 30-minute limit".to_string(),
            )),
        ),
    };
    let _ = scheduled_tasks::mark_finished(&state.db, "upgrade_search", status, &detail).await;
    if let Some((title, detail)) = logged {
        logger::error(&state.db, LogCategory::System, title, &detail).await;
    }
}

pub async fn run_once(state: &AppState) -> Result<UpgradeSummary, String> {
    let _guard = UPGRADE_LOCK
        .try_lock()
        .map_err(|_| ALREADY_RUNNING.to_string())?;

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    // Its quality cutoff picks the targets, and it judges each candidate.
    let policy = source::UpgradePolicy::from_config(&cfg);
    if !policy.has_quality_cutoff() {
        return Ok(UpgradeSummary {
            series_checked: 0,
            episodes_checked: 0,
            upgrades_grabbed: 0,
            detail: "No quality cutoff configured; skipping upgrade search".to_string(),
            status: "ok",
        });
    }

    let mut tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    // Least recently checked first, so a pass the 30-minute limit cuts
    // short is followed by one that starts where it stopped. Each series'
    // place and its stamp before this pass.
    let order: HashMap<i64, (usize, Option<i64>)> = series::upgrade_check_order(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .enumerate()
        .map(|(i, (id, at))| (id, (i, at)))
        .collect();
    tracked.sort_by_key(|r| order.get(&r.id).map_or(usize::MAX, |(i, _)| *i));

    // The client is resolved per result in the loop. Bail here only when
    // there is none at all.
    let routes = match grab_routes(state, &cfg).await {
        Ok(routes) => routes,
        Err(why) => {
            return Ok(UpgradeSummary {
                series_checked: 0,
                episodes_checked: 0,
                upgrades_grabbed: 0,
                detail: format!("Skipping upgrade search: {why}"),
                status: "ok",
            });
        }
    };

    let mut total_series_checked: usize = 0;
    let mut total_episodes_checked: usize = 0;
    let mut total_upgrades_grabbed: usize = 0;

    // One Custom Format snapshot for the whole pass; an edit mid-sweep
    // applies from the next one.
    let cfs = state.custom_formats.read().await.clone();
    // The settings each grab was chosen under are these, not those in
    // force once it is made.
    let settings = source::UpgradeSettings::read(&state.db, &policy).await;
    // The upgrade gate scores both sides without SeaDex: the file on disk
    // has no hash to look up, and giving the candidate the SeaDex Custom
    // Format alone would let a curated pick replace an identical file for
    // score. The search's own scoring still consults SeaDex.

    // An upgrade is not taken from a private tracker unless the series
    // allows it (`allow_pt_upgrades`).
    let pt_indexer_ids = crate::services::indexers::private_tracker_ids(&state.indexers).await;

    // A client whose add failed because it could not be reached is not
    // asked again this pass, and once that is all of `routes`, nothing
    // the rest of the pass finds can be grabbed.
    let indexer_ids: Vec<i64> = state.indexers.read().await.iter().map(|i| i.id()).collect();
    let mut unreachable_clients: HashSet<i64> = HashSet::new();
    // Why the pass ended early: its log category, message and detail.
    let mut stopped: Option<(LogCategory, &str, String)> = None;

    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        "Upgrade search started",
        &format!("{} tracked series", tracked.len()),
    )
    .await;

    // Ask each client before searching: with none reachable the pass would
    // spend its Nyaa and SeaDex requests on releases it cannot grab.
    let down = unreachable_routes(state, &routes).await;
    if no_route_reachable(&routes, &down) {
        let why = down.into_values().collect::<Vec<_>>().join("; ");
        stopped = Some((
            LogCategory::DownloadClient,
            "Upgrade search stopped: the download client could not be reached when checked before searching",
            why,
        ));
    } else {
        for (id, why) in down {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                "Upgrade search: a download client could not be reached. Its grabs are skipped this pass.",
                &why,
            )
            .await;
            unreachable_clients.insert(id);
        }
    }

    // SeaDex prewarm: most series have no entry, and batching the lookups
    // turns N sequential requests into ceil(N/50). Only when scoring
    // consults SeaDex at all.
    let seadex_will_be_consulted =
        cfg.seadex_enabled || crate::services::custom_formats::has_seadex_cf(&cfs);
    if seadex_will_be_consulted && stopped.is_none() {
        let anilist_ids: Vec<i64> = tracked
            .iter()
            .filter(|r| r.allow_upgrades && !r.folder_name.is_empty() && r.anilist_id > 0)
            .map(|r| r.anilist_id)
            .collect();
        if !anilist_ids.is_empty() {
            auto_search::prewarm_seadex_negative(&state.db, &anilist_ids).await;
        }
    }

    // Each series is stamped (`series::stamp_upgrade_checked`) as its
    // turn starts, a skip included, so one the time limit cuts goes to
    // the back of the next pass. A stop for a client or Nyaa puts the
    // stamp back: that series was not checked and keeps its turn.
    'series: for row in &tracked {
        if stopped.is_some() {
            break;
        }
        let checked_before = order.get(&row.id).and_then(|(_, at)| *at);
        let _ = series::stamp_upgrade_checked(&state.db, row.id).await;
        if row.folder_name.is_empty() {
            continue;
        }

        if !row.allow_upgrades {
            continue;
        }

        // `tracked` was read at the start; a series removed since must not
        // be searched or grabbed for.
        if !crate::handlers::library::search::series_still_in_library(&state.db, Some(row.id)).await
        {
            continue;
        }

        let mut grabs_seen = GrabsSeen::read(&state.db, Some(row.id)).await;
        let files = own_season::read_files(
            &state.db,
            row.id,
            i64::from(row.episodes.unwrap_or(0)),
            media::scan_series_folder(&cfg.media_root, &row.folder_name).await,
        )
        .await;
        // Only the series' own files are upgraded. One that may be another
        // season's stays where it is, so a release for it would be taken
        // again by the next pass.
        if files.own.is_empty() {
            continue;
        }
        let disk_files = files.present();
        let unclear = files.unclear_episodes();

        let quality_tags = episode_tags::get_for_series(&state.db, row.id)
            .await
            .unwrap_or_default();
        let releases = GrabbedReleases::read(&state.db, row.id).await;

        // Every on-disk episode, whatever its monitor state (monitoring
        // governs acquiring, not upgrading), less those a download is under
        // way for.
        let downloading = episode_tags::downloading_episodes(&state.db, row.id).await;
        let on_disk_eps: Vec<i32> = files
            .own
            .iter()
            .flat_map(|f| f.episodes())
            .filter(|ep| !downloading.contains(ep))
            .collect();

        let upgrade_targets =
            auto_search::build_upgrade_targets(&files.own, &on_disk_eps, &policy, &quality_tags);
        // Targets are quality-only, as in Sonarr: a file at the quality
        // cutoff but under the Custom Format cutoff is reached through RSS.
        // Sweeping it would burn a daily search that can never succeed.
        if upgrade_targets.is_empty() {
            continue;
        }

        // The cached detail, so a background task asks no provider. The
        // series' alternate titles ride along: the title gate is verbatim
        // only, so a show found only by an alternate title would otherwise
        // never upgrade.
        let detail = match metadata_cache::get_by_series_id(&state.db, row.id).await {
            Ok(Some(cached)) => {
                auto_search::with_alternate_titles(cached.detail, &row.alternate_titles)
            }
            _ => {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("Upgrade: skipping {} — no cached metadata", row.title),
                    "",
                )
                .await;
                continue;
            }
        };

        total_series_checked += 1;
        let title = if !detail.title_english.is_empty() {
            &detail.title_english
        } else {
            &detail.title_romaji
        };

        let mut upgrade_classifications: HashMap<i32, ClassificationResult> = HashMap::new();
        let mut targets: Vec<auto_search::SearchTarget> = Vec::with_capacity(upgrade_targets.len());
        for (t, c) in upgrade_targets {
            if let auto_search::SearchTarget::Episode(n) = &t {
                upgrade_classifications.insert(*n, c);
            }
            targets.push(t);
        }
        let target_count = targets.len();
        total_episodes_checked += target_count;

        logger::debug(
            &state.db,
            LogCategory::AutoSearch,
            &format!("Upgrade: checking {} ({} episodes)", title, target_count),
            "",
        )
        .await;

        // Episodes a release taken earlier in this series' loop covers: a
        // batch, or one file holding several. Without it a pack is re-found
        // and re-grabbed once per remaining target, and
        // `episode_tags::record_grab` inserts a history row each time.
        let mut covered_by_batch: HashSet<i32> = HashSet::new();
        // A release sent earlier in this pass is never sent again,
        // whatever numbering its list was recorded in (an unmarked
        // second-half pack reads as absolute and covers other targets).
        // One whose client could not be reached counts as sent.
        let mut tried_this_pass: HashSet<String> = HashSet::new();
        // The ones refused (`SearchResult::dedupe_key`), for a dead link
        // say. Every target finds them again and passes them over.
        let mut refused_this_pass: HashSet<String> = HashSet::new();
        // The answers this series' targets share, dropped when its loop
        // ends.
        let memo = (targets.len() > 1).then(auto_search::SearchMemo::default);
        let grab_series = GrabSeries::of(&state.db, row)
            .await
            .with_episode_count(detail.episodes);

        let mut later_part = auto_search::LaterPartPacks::default();

        // A target whose release was refused goes back to the front with
        // the rest of what its search found and the refusals so far.
        let mut queue: VecDeque<_> = targets
            .into_iter()
            .map(|target| (target, None::<(Vec<_>, usize)>))
            .collect();
        while let Some((target, left)) = queue.pop_front() {
            if let auto_search::SearchTarget::Episode(ep_num) = &target
                && covered_by_batch.contains(ep_num)
            {
                continue;
            }

            // A throttled Nyaa refuses every search until its cooldown
            // ends, and with no indexer to search instead the rest of
            // the pass would find nothing.
            if left.is_none()
                && cfg.nyaa_enabled
                && indexer_ids.is_empty()
                && let Some(why) = crate::services::nyaa::cooling_down()
            {
                stopped = Some((
                    LogCategory::Nyaa,
                    "Upgrade search stopped: Nyaa could not be searched",
                    why,
                ));
                let _ = series::restore_upgrade_checked(&state.db, row.id, checked_before).await;
                break 'series;
            }

            // The target names the episode whose file would be replaced,
            // but the search takes the shape the entry's releases have: a
            // film's or one-episode special's carry no number, and searched
            // as "episode 1" none would pass the gate.
            let search_target = match &target {
                auto_search::SearchTarget::Episode(n) => {
                    auto_search::SearchTarget::for_episode(&detail, *n)
                }
                auto_search::SearchTarget::Single => auto_search::SearchTarget::Single,
            };
            let label = auto_search::target_label(&search_target);
            let (ranked, refusals) = match left {
                Some(left) => left,
                None => {
                    // batch_episode_match=true so BD season packs can match episode targets.
                    let (ranked, _) = auto_search::find_ranked_for_target_with_diag(
                        &state.db,
                        &detail,
                        &cfg,
                        &search_target,
                        true,
                        true,
                        &cfs,
                        &state.indexers,
                        memo.as_ref(),
                        crate::services::nyaa::Asked::Automatically,
                    )
                    .await;
                    (ranked, 0)
                }
            };

            // Record for post-processing and quality tags, series-relative.
            let grab_for = match &search_target {
                auto_search::SearchTarget::Episode(n) => GrabFor::Episode(*n),
                auto_search::SearchTarget::Single => GrabFor::Single,
            };
            // Read for each target: the last one's grab is in it.
            let downloading = episode_tags::downloading_episodes(&state.db, row.id).await;
            let coverage = CoverageContext {
                policy: &policy,
                cfs: &cfs,
                quality_tags: &quality_tags,
                disk_files: &disk_files,
                releases: &releases,
                unclear: &unclear,
                downloading: &downloading,
                // A series with upgrades off is skipped above, and a
                // private tracker's release below.
                series_allows_upgrades: true,
                private_tracker_blocked: false,
            };
            // The best release that may be grabbed. A release above the
            // resolutions the settings name, one refused over a file above
            // them, one that covers an episode it may not replace or that is
            // downloading, or one that is no upgrade for a reason of its own
            // (`UpgradeRejection::tries_the_next`) gives way to the next, so
            // it does not hide the release ranked behind it. So does one
            // already refused. The other checks end the target.
            let mut picked = None;
            let mut ranked = ranked.into_iter();
            for result in ranked.by_ref() {
                if let auto_search::SearchTarget::Episode(n) = &target
                    && grab_series.names_other_episodes(&result.title, *n)
                {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "Upgrade: {title} {label} passed over a release numbered for other episodes"
                        ),
                        &result.title,
                    )
                    .await;
                    continue;
                }
                let release_key = if result.info_hash.is_empty() {
                    result.title.to_lowercase()
                } else {
                    result.info_hash.to_lowercase()
                };
                if refused_this_pass.contains(&result.dedupe_key()) {
                    continue;
                }
                if tried_this_pass.contains(&release_key) {
                    break;
                }

                // Private-tracker gate: the sweep must not silently re-grab
                // existing episodes from a PT and rack up hit-and-run
                // liability. Manual grabs aren't gated. This ends the
                // target, so a public release ranked behind the PT pick
                // waits for a later pass.
                if !row.allow_pt_upgrades
                    && let Some(idx_id) = result.indexer_id
                    && pt_indexer_ids.contains(&idx_id)
                {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "Upgrade: {} {} skipped — PT-sourced and series.allow_pt_upgrades = 0",
                            title, label,
                        ),
                        &format!("indexer_id={idx_id}"),
                    )
                    .await;
                    break;
                }

                // Classified once, for the upgrade check, the log and the tags.
                let incoming_classification = source::classify_release(
                    &state.db,
                    &result.title,
                    Some(&result.resolution),
                    Some(source::NyaaContext {
                        info_hash: &result.info_hash,
                        view_url: &result.link,
                        is_batch: result.is_batch,
                    }),
                    Some(source::SeriesContext {
                        status: &row.status,
                        season_year: row.season_year,
                        end_year: row.end_year,
                    }),
                )
                .await;
                let incoming_classification = source::ask_page_of_guessed_bluray(
                    &state.db,
                    incoming_classification,
                    &result.info_hash,
                    &result.link,
                )
                .await;

                // The shared upgrade gate, as RSS asks it.
                let mut upgrade = None;
                if let auto_search::SearchTarget::Episode(ep_num) = &target
                    && let Some(existing_classification) = upgrade_classifications.get(ep_num)
                {
                    match judge_release_for_episode(
                        &policy,
                        &cfs,
                        existing_classification,
                        quality_tags.get(ep_num),
                        disk_files.iter().find(|f| f.holds(*ep_num)),
                        &incoming_classification,
                        &result,
                        &releases,
                    ) {
                        Ok(kind) => upgrade = Some((kind, existing_classification.label())),
                        Err(rejection) => {
                            logger::debug(
                                &state.db,
                                LogCategory::AutoSearch,
                                &format!("Upgrade: {} {} skipped — {}", title, label, rejection),
                                &result.title,
                            )
                            .await;
                            // One refused for a reason of its own, or past the
                            // resolution ceiling, says nothing about the
                            // releases ranked behind it. Over a file past the
                            // ceiling, only a release known to reach the cutoff
                            // is taken, wherever that one ranks.
                            if rejection.tries_the_next()
                                || policy.past_ceiling(&incoming_classification)
                                || policy.past_ceiling(existing_classification)
                            {
                                continue;
                            }
                            break;
                        }
                    }
                }

                if result.magnet.is_empty() && result.torrent.is_empty() {
                    break;
                }

                // The client per result, so indexer pins and the Nyaa card's
                // client all hold in one sweep. A release with no client to
                // go to is passed over for the next.
                let route = state
                    .client_for_grab(
                        &result.info_hash,
                        result.indexer_id,
                        cfg.nyaa_download_client_id,
                    )
                    .await;
                let (client, dispatch_client_id) = match route {
                    Ok(route) => route,
                    Err(why) => {
                        logger::debug(
                            &state.db,
                            LogCategory::DownloadClient,
                            &format!("Upgrade: no download client for {}", result.title),
                            &why,
                        )
                        .await;
                        continue;
                    }
                };
                let ep_nums =
                    grab_episode_list(&result.title, &grab_series, grab_for, result.is_batch);
                // Its client could not be reached this pass: counted as
                // sent, so the series' other targets do not search for the
                // same release again.
                if unreachable_clients.contains(&dispatch_client_id) {
                    tried_this_pass.insert(release_key);
                    if result.is_batch {
                        covered_by_batch.extend(&ep_nums);
                    }
                    break;
                }
                let judged = match &target {
                    auto_search::SearchTarget::Episode(n) => Some(*n),
                    auto_search::SearchTarget::Single => None,
                };
                if let Err(refusal) = judge_release_coverage(
                    &coverage,
                    &ep_nums,
                    judged,
                    &incoming_classification,
                    &result,
                ) {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("Upgrade: {title} {label} passed over a release that {refusal}"),
                        &result.title,
                    )
                    .await;
                    continue;
                }
                if downloading_for_another_series(&state.db, &result.info_hash, row.id).await {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "Upgrade: {title} {label} passed over a release that is downloading for another series"
                        ),
                        &result.title,
                    )
                    .await;
                    continue;
                }
                // Last: it may have to read the release's link.
                if let Err(refusal) = later_part
                    .check(&state.db, &detail, &result, &state.indexers)
                    .await
                {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "Upgrade: {title} {label} passed over a pack that may be another part of the season"
                        ),
                        &format!(
                            "{} ({})",
                            result.title,
                            refusal.map_or("too many packs to read", |why| why.reason())
                        ),
                    )
                    .await;
                    continue;
                }
                // A pack that holds other series' films or seasons brings
                // only this one's. The `.torrent` link carries the file
                // list that takes; a magnet waits on peers for it.
                let narrow_by = grab_narrowing::detail_to_narrow_by(
                    &state.db,
                    &*client,
                    &result.info_hash,
                    row.id,
                    result.is_batch,
                )
                .await;
                let prefers_link = narrow_by.is_some() && !result.torrent.is_empty();
                let url = if prefers_link || result.magnet.is_empty() {
                    result.torrent.clone()
                } else {
                    result.magnet.clone()
                };
                picked = Some((
                    result,
                    incoming_classification,
                    upgrade,
                    narrow_by,
                    url,
                    ep_nums,
                    release_key,
                    client,
                    dispatch_client_id,
                ));
                break;
            }
            let Some((
                result,
                incoming_classification,
                upgrade,
                narrow_by,
                url,
                ep_nums,
                release_key,
                client,
                dispatch_client_id,
            )) = picked
            else {
                continue;
            };
            if let Some(other) = grabs_seen.taken_since(&state.db, row.id, &ep_nums).await {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!(
                        "Upgrade: {title} {label} skipped; another search or RSS grabbed it in the meantime"
                    ),
                    &other,
                )
                .await;
                continue;
            }
            if let Some((kind, existing_label)) = upgrade {
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!(
                        "Upgrade ({}): {} {} — {} -> {}",
                        kind.as_str(),
                        title,
                        label,
                        existing_label,
                        incoming_classification.label()
                    ),
                    &result.title,
                )
                .await;
            }

            // The row first, then the client (`AheadGrab`).
            let ahead = crate::models::grabbed_torrents::AheadGrab::write_chosen_under(
                &state.db,
                crate::models::grabbed_torrents::GrabAhead {
                    hash: &result.info_hash,
                    torrent_name: &result.title,
                    series_id: row.id,
                    is_batch: result.is_batch,
                    download_client_id: Some(dispatch_client_id),
                    source_url: &url,
                    // Ryokan's own pick: the import replaces a file
                    // with it only as an upgrade.
                    automatic: true,
                    indexer_id: result.indexer_id,
                    usenet_post: result.usenet.as_ref(),
                },
                settings.for_series(row.allow_upgrades, quality_tags.values()),
            )
            .await;
            // Removed while the sweep ran: nothing could record the grab.
            if ahead.series_gone() {
                continue 'series;
            }
            let narrow_by =
                if grab_narrowing::is_downloading(&state.db, &ahead, &result.info_hash).await {
                    None
                } else {
                    narrow_by
                };
            let added = grab_narrowing::add(
                &state.db,
                &*client,
                &ahead,
                &url,
                &result.info_hash,
                &result.title,
                narrow_by.as_ref(),
            )
            .await;
            // A refusal is this release's alone: the episodes of a refused
            // pack still have their own.
            let refused = added.as_ref().is_err_and(|err| !client_unreachable(err));
            if refused {
                refused_this_pass.insert(result.dedupe_key());
            } else {
                tried_this_pass.insert(release_key);
                if result.is_batch {
                    // Both sides are series-relative.
                    covered_by_batch.extend(&ep_nums);
                }
            }
            match added {
                Ok(added) => {
                    let canonical_id = added.hash.clone();
                    let grab_id = ahead
                        .sent(
                            &canonical_id,
                            &result.title,
                            row.id,
                            &ep_nums,
                            result.is_batch,
                        )
                        .await
                        .ok()
                        .flatten();
                    if let Some(detail) = &narrow_by {
                        added
                            .recorded(&state.db, &client, grab_id, &result.title, detail)
                            .await;
                    }
                    // Tag rows only with a grab behind them: this one's
                    // own row, or the pending grab of this series the
                    // release already is.
                    if grab_id.is_none()
                        && !crate::models::grabbed_torrents::join_pending_grab(
                            &state.db,
                            &canonical_id,
                            row.id,
                            &ep_nums,
                            crate::models::grabbed_torrents::ChosenBy::Ryokan,
                        )
                        .await
                        .is_ok_and(|joined| joined.is_some())
                    {
                        continue;
                    }
                    total_upgrades_grabbed += 1;
                    // Only once the client has it: after a refused file of
                    // two episodes, the second may still have its own release.
                    covered_by_batch.extend(&ep_nums);
                    logger::info(
                        &state.db,
                        LogCategory::Grab,
                        &format!("Upgrade grabbed: {}", result.title),
                        &format!(
                            "series={}, target={}, group={}, tier={}{}{}",
                            title,
                            label,
                            result.group,
                            incoming_classification.label(),
                            added.log_suffix(),
                            crate::services::auto_search::MatchProvenance::log_suffix(
                                result.match_provenance.as_ref()
                            )
                        ),
                    )
                    .await;

                    grabs_seen.add_own(grab_id);
                    // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                    if let Some(gid) = grab_id {
                        let _ =
                            crate::models::grabbed_torrents::set_source_url(&state.db, gid, &url)
                                .await;
                    }
                    if let Some(gid) = grab_id {
                        let _ = crate::models::grabbed_torrents::set_download_client(
                            &state.db,
                            gid,
                            Some(dispatch_client_id),
                        )
                        .await;
                        // The source indexer's seed rules, as on every
                        // grab path.
                        crate::services::download_client::stamp_seed_rules(
                            &state.db,
                            &*client,
                            gid,
                            &canonical_id,
                            result.indexer_id,
                        )
                        .await;
                        let indexer = crate::services::notifications::resolve_indexer_name(
                            state,
                            result.indexer_id,
                        )
                        .await;
                        crate::services::notifications::emit_grabbed(
                            state,
                            row.id,
                            ep_nums.first().copied().unwrap_or(0),
                            &result.title,
                            indexer,
                            Some(result.score),
                            Some(client.sonarr_impl_name().to_string()),
                        )
                        .await;
                    }
                    for ep_num in &ep_nums {
                        let _ = episode_tags::record_grab_with_match(
                            &state.db,
                            row.id,
                            *ep_num,
                            &incoming_classification,
                            &result.title,
                            &result.group,
                            result.size_bytes,
                            result.is_batch,
                            result.match_provenance.as_ref(),
                        )
                        .await;
                    }
                }
                Err(err) => {
                    ahead.refused().await;
                    logger::error(
                        &state.db,
                        LogCategory::DownloadClient,
                        &format!("Upgrade grab failed: {} {}", title, label),
                        &err,
                    )
                    .await;
                    if refused {
                        if refusals + 1 < MAX_REFUSALS_PER_TARGET {
                            queue.push_front((target, Some((ranked.collect(), refusals + 1))));
                        }
                    } else {
                        unreachable_clients.insert(dispatch_client_id);
                        if routes.is_subset(&unreachable_clients) {
                            stopped = Some((
                                LogCategory::DownloadClient,
                                "Upgrade search stopped: the download client could not be reached",
                                err,
                            ));
                            let _ =
                                series::restore_upgrade_checked(&state.db, row.id, checked_before)
                                    .await;
                            break 'series;
                        }
                    }
                }
            }

            tokio::time::sleep(SEARCH_PAUSE).await;
        }

        tokio::time::sleep(SERIES_PAUSE).await;
    }

    let mut detail = format!(
        "Checked {} series, {} episode{}, grabbed {} upgrade{}",
        total_series_checked,
        total_episodes_checked,
        if total_episodes_checked == 1 { "" } else { "s" },
        total_upgrades_grabbed,
        if total_upgrades_grabbed == 1 { "" } else { "s" },
    );
    let mut status = "ok";
    if let Some((category, message, why)) = &stopped {
        logger::warn(&state.db, *category, message, why).await;
        detail = format!("{message}. {detail}");
        status = "warn";
    }
    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        "Upgrade search finished",
        &detail,
    )
    .await;

    Ok(UpgradeSummary {
        series_checked: total_series_checked,
        episodes_checked: total_episodes_checked,
        upgrades_grabbed: total_upgrades_grabbed,
        detail,
        status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::download_clients::{DownloadClientForm, insert as insert_dc};
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::services::source::Resolution;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use async_trait::async_trait;
    use std::sync::Arc;

    /// Serializes these tests: `UPGRADE_LOCK` is process-wide and a test
    /// holding it makes another's `run_once` return early.
    static UPGRADE_TEST_SERIALIZER: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    /// A client that answers everything with success.
    struct StubClient;

    #[async_trait]
    impl DownloadClient for StubClient {
        async fn test(&self) -> Result<String, String> {
            Ok("stub".into())
        }
        async fn add_torrent(&self, _u: &str, _h: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _h: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    async fn install_default_client(state: &crate::AppState) {
        let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
            std::collections::HashMap::new();
        clients.insert(1, Arc::new(StubClient));
        let pool = crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        *state.download_clients.write().await = Arc::new(pool);
    }

    async fn seed_default_config(db: &sqlx::SqlitePool) {
        // A cutoff, so the no-cutoff early return does not fire.
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, '/tmp/upgrade-test', 'hardlink', 'bluray', '1080')",
        )
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_once_returns_already_running_when_lock_contended() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let state = build_test_app_state(in_memory_pool().await, None);
        // Hold the production lock for the duration of the call below.
        let _held = UPGRADE_LOCK.lock().await;
        let result = run_once(&state).await;
        match result {
            Err(msg) => assert!(msg.contains("already running"), "unexpected message: {msg}"),
            Ok(_) => panic!("expected Err on contended lock"),
        }
    }

    /// Run now during a search must not write `error` over the running
    /// search's row.
    #[tokio::test]
    async fn a_run_now_during_a_search_leaves_the_running_search_s_row_alone() {
        use crate::models::scheduled_tasks;
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        scheduled_tasks::touch_definition(&db, "upgrade_search", "Upgrade search", "Daily", true)
            .await
            .unwrap();
        scheduled_tasks::mark_started(&db, "upgrade_search", "Scheduled upgrade search")
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        // The search that is running.
        let _held = UPGRADE_LOCK.lock().await;
        assert!(is_running());

        let axum::Json(answer) =
            crate::handlers::system::api_force_upgrade_search(axum::extract::State(state))
                .await
                .expect("an answer, not a 502");
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["message"], "Upgrade search is already running");
        let row: (String, String) = sqlx::query_as(
            "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'upgrade_search'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                "running".to_string(),
                "Scheduled upgrade search".to_string()
            )
        );
    }

    /// The daily search coming due during a Run now leaves its row alone.
    #[tokio::test]
    async fn the_daily_search_leaves_a_running_search_s_row_alone() {
        use crate::models::scheduled_tasks;
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        scheduled_tasks::touch_definition(&db, "upgrade_search", "Upgrade search", "Daily", true)
            .await
            .unwrap();
        scheduled_tasks::mark_started(&db, "upgrade_search", "Manual upgrade search started")
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let row = || async {
            sqlx::query_as::<_, (String, String)>(
                "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'upgrade_search'",
            )
            .fetch_one(&db)
            .await
            .unwrap()
        };
        {
            // The search that is running.
            let _held = UPGRADE_LOCK.lock().await;
            run_scheduled(&state).await;
            assert_eq!(
                row().await,
                (
                    "running".to_string(),
                    "Manual upgrade search started".to_string()
                ),
                "the row still describes the search that is running"
            );
            let errors: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE lower(level) = 'error'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(errors, 0, "no failure is logged for a search that is fine");
        }

        // With nothing else running it finishes its own row.
        run_scheduled(&state).await;
        let (status, _) = row().await;
        assert_ne!(status, "running", "its own run is marked finished");
    }

    #[tokio::test]
    async fn run_once_skips_when_no_quality_cutoff_configured() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        // Both cutoff fields blank: the "no cutoff" early return.
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, '/tmp/upgrade-test', 'hardlink', '', '')",
        )
        .execute(&db)
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;
        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.episodes_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
        assert!(
            summary.detail.contains("No quality cutoff"),
            "unexpected detail: {}",
            summary.detail
        );
    }

    #[tokio::test]
    async fn run_once_skips_when_no_default_download_client() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        // No download client: the "not configured" early return.
        let state = build_test_app_state(db, None);
        let summary = run_once(&state).await.unwrap();
        assert!(
            summary.detail.contains("Download client not configured"),
            "unexpected detail: {}",
            summary.detail
        );
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_no_tracked_series_yields_zero_summary() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.episodes_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
        assert!(
            summary.detail.starts_with("Checked 0 series"),
            "unexpected detail: {}",
            summary.detail
        );
    }

    #[tokio::test]
    async fn run_once_skips_series_with_empty_folder_name() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        seed_series(&db, 100, "Show A").await;
        // An empty folder_name is skipped before it counts as checked.
        sqlx::query("UPDATE series SET folder_name = ''")
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.episodes_checked, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_with_allow_upgrades_off() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        seed_series(&db, 200, "Show B").await;
        // The series' upgrade opt-out.
        sqlx::query("UPDATE series SET allow_upgrades = 0")
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_with_no_disk_files() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        // An empty media root: no files on disk, nothing to upgrade.
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, ?, 'hardlink', 'bluray', '1080')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        seed_series(&db, 300, "Show C").await;

        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0); // never incremented
        assert_eq!(summary.episodes_checked, 0);
    }

    /// Stage `<tempdir>/<folder>/S01E01.mkv` and return the tempdir (keep it
    /// alive) and the media-root path. The series' `folder_name` must be
    /// `folder`.
    fn stage_disk_file(folder: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let series_dir = dir.path().join(folder);
        std::fs::create_dir_all(&series_dir).unwrap();
        std::fs::write(
            series_dir.join("Show - S01E01 [BluRay 1080p].mkv"),
            b"fake-mkv",
        )
        .unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        (dir, media_root)
    }

    #[tokio::test]
    async fn run_once_skips_when_existing_quality_already_at_cutoff() {
        // A file tagged at the cutoff (BluRay 1080p) is no upgrade target.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        let (_tempdir, media_root) = stage_disk_file("Show");
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, ?, 'hardlink', 'bluray', '1080')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        let series_id = seed_series(&db, 12001, "Show").await;
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, source, resolution, is_remux, is_bdmv) \
             VALUES (?, 1, 'BluRay-1080p', 'BluRay', '1080p', 0, 0)",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        // series_checked counts only after the metadata lookup, never reached.
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_without_cached_metadata() {
        // A target, but no cached metadata: the series is skipped.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        let (_tempdir, media_root) = stage_disk_file("Show");
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, ?, 'hardlink', 'bluray', '1080')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        let series_id = seed_series(&db, 12002, "Show").await;
        // WEB 720p, under the BluRay 1080p cutoff.
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, source, resolution, is_remux, is_bdmv) \
             VALUES (?, 1, 'WEB-720p', 'Web', '720p', 0, 0)",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        // Deliberately no metadata_cache row.
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(
            summary.series_checked, 0,
            "series_checked is incremented after the cache lookup; missing cache must keep it at 0"
        );
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_persists_pt_indexer_set_without_failure() {
        // Reading the private-tracker ids from one private and one public
        // indexer, with no series to apply them to.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        // Seed a download client so the no-default early-return doesn't fire.
        insert_dc(
            &db,
            DownloadClientForm {
                name: "qb",
                kind: "qbittorrent",
                url: "http://x",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        // No series: the "Checked 0 series" path.
        let summary = run_once(&state).await.unwrap();
        assert!(summary.detail.starts_with("Checked"));
    }
    // ─── a failed add, and a client that cannot be reached ─────────
    //
    // Nyaa is a wiremock (the `RYOKAN_NYAA_API_BASE` seam, set under
    // the serializer); the client is a stub whose every add fails.

    /// A client whose every add fails with `error`, counting the adds.
    /// Its test answers `error` too, unless `answers_test`.
    #[derive(Default)]
    struct FailingClient {
        error: &'static str,
        answers_test: bool,
        adds: std::sync::atomic::AtomicUsize,
        /// The releases (by hash) whose add fails with an error of their
        /// own. An empty one is taken.
        of_their_own: std::sync::Mutex<HashMap<String, &'static str>>,
        /// The hashes it was sent, in order.
        sent: std::sync::Mutex<Vec<String>>,
    }

    impl FailingClient {
        fn answers(&self, view_id: u64, error: &'static str) {
            let mut own = self.of_their_own.lock().unwrap();
            own.insert(format!("{view_id:040x}"), error);
        }

        /// The view ids of the releases it was sent, in order.
        fn sent(&self) -> Vec<u64> {
            let sent = self.sent.lock().unwrap();
            sent.iter()
                .map(|hash| u64::from_str_radix(hash, 16).unwrap())
                .collect()
        }
    }

    #[async_trait]
    impl DownloadClient for FailingClient {
        async fn test(&self) -> Result<String, String> {
            if self.answers_test {
                return Ok("v5.1.4".into());
            }
            Err(self.error.into())
        }
        async fn add_torrent(&self, _u: &str, hash: &str) -> Result<AddOutcome, String> {
            self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.sent.lock().unwrap().push(hash.to_string());
            match self.of_their_own.lock().unwrap().get(hash) {
                Some(&"") => return Ok(AddOutcome::Added),
                Some(&error) => return Err(error.into()),
                None => {}
            }
            if self.error.is_empty() {
                return Ok(AddOutcome::AlreadyPresent);
            }
            Err(self.error.into())
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(self.error.into())
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _h: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    /// One item of a Nyaa search's RSS form: a BD pack of episodes 1-3
    /// of `title`.
    fn pack_row(title: &str, view_id: u64) -> String {
        let hash = format!("{view_id:040x}");
        format!(
            r#"<item><title>[Group] {title} - 01-03 [BD 1080p]</title>
<link>https://nyaa.si/download/{view_id}.torrent</link>
<guid isPermaLink="true">https://nyaa.si/view/{view_id}</guid>
<pubDate>Mon, 01 Apr 2024 12:00:00 -0000</pubDate>
<nyaa:seeders>40</nyaa:seeders><nyaa:leechers>0</nyaa:leechers><nyaa:downloads>100</nyaa:downloads>
<nyaa:infoHash>{hash}</nyaa:infoHash><nyaa:size>6.0 GiB</nyaa:size>
<nyaa:trusted>No</nyaa:trusted><nyaa:remake>No</nyaa:remake></item>"#
        )
    }

    /// A library series of three episodes on disk as WEB 720p (under
    /// the BluRay 1080p cutoff, so each is an upgrade target), its
    /// metadata cached.
    async fn seed_web_series(
        db: &sqlx::SqlitePool,
        media_root: &std::path::Path,
        id: i64,
        title: &str,
    ) {
        let series_id = seed_series(db, id, title).await;
        let folder = media_root.join(title);
        std::fs::create_dir_all(&folder).unwrap();
        for ep in 1..=3 {
            std::fs::write(
                folder.join(format!("{title} - {ep:02} (720p) [WEB].mkv")),
                b"x",
            )
            .unwrap();
        }
        let detail = finished_detail(id, title, "TV", 3);
        crate::models::metadata_cache::upsert(db, series_id, id, None, &detail)
            .await
            .unwrap();
    }

    /// A finished entry's cached detail.
    fn finished_detail(
        id: i64,
        title: &str,
        format: &str,
        episodes: i32,
    ) -> crate::services::anilist::AnimeDetail {
        crate::services::anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: format.into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(episodes),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2024),
            end_year: Some(2024),
            description: String::new(),
            genres: vec![],
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations: vec![],
        }
    }

    /// A library of `titles` against a Nyaa listing each one's pack,
    /// with every add failing with `error`. `RYOKAN_NYAA_API_BASE` is
    /// set until `run`.
    struct Fixture {
        server: wiremock::MockServer,
        _media_root: tempfile::TempDir,
        db: sqlx::SqlitePool,
        state: crate::AppState,
        client: Arc<FailingClient>,
    }

    async fn failing_client_fixture(
        titles: &[&str],
        error: &'static str,
        answers_test: bool,
    ) -> Fixture {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let rows: String = titles
            .iter()
            .enumerate()
            .map(|(i, t)| pack_row(t, 7100 + i as u64))
            .collect();
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("page", "rss"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0"><channel><title>Nyaa</title>{rows}</channel></rss>"#
            )))
            .mount(&server)
            .await;
        unsafe {
            std::env::set_var("RYOKAN_NYAA_API_BASE", server.uri());
        }

        let media_root = tempfile::tempdir().unwrap();
        let db = in_memory_pool().await;
        config::save_config(
            &db,
            &config::Config {
                media_root: media_root.path().to_string_lossy().into_owned(),
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        for (i, title) in titles.iter().enumerate() {
            seed_web_series(&db, media_root.path(), 7200 + i as i64, title).await;
        }
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(FailingClient {
            error,
            answers_test,
            ..Default::default()
        });
        let mut clients: HashMap<i64, Arc<dyn DownloadClient>> = HashMap::new();
        clients.insert(1, client.clone());
        *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });
        Fixture {
            server,
            _media_root: media_root,
            db,
            state,
            client,
        }
    }

    impl Fixture {
        /// One pass: its summary and the queries Nyaa was sent, in order.
        async fn run(&self) -> (UpgradeSummary, Vec<String>) {
            let summary = run_once(&self.state).await.unwrap();
            unsafe {
                std::env::remove_var("RYOKAN_NYAA_API_BASE");
            }
            let queries: Vec<String> = self
                .server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .filter(|r| r.url.path() == "/")
                .filter_map(|r| {
                    r.url
                        .query_pairs()
                        .find(|(k, _)| k == "q")
                        .map(|(_, v)| v.into_owned())
                })
                .collect();
            (summary, queries)
        }
    }

    /// The pass over `titles` against a Nyaa listing each one's pack,
    /// with every add failing with `error`: the summary, the client,
    /// the queries Nyaa was sent, and the logs.
    async fn run_against_failing_client(
        titles: &[&str],
        error: &'static str,
        answers_test: bool,
    ) -> (
        UpgradeSummary,
        Arc<FailingClient>,
        Vec<String>,
        sqlx::SqlitePool,
    ) {
        let fixture = failing_client_fixture(titles, error, answers_test).await;
        let (summary, queries) = fixture.run().await;
        (summary, fixture.client, queries, fixture.db)
    }

    /// A pass can search for half an hour. Its grabs were chosen by the
    /// settings it read at its start, whatever they are by then.
    #[tokio::test]
    async fn a_grab_remembers_the_settings_from_before_a_change_made_during_the_pass() {
        use wiremock::matchers::{method, query_param};

        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(&["Probe Show"], "", true).await;
        let listing = format!(
            r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0"><channel><title>Nyaa</title>{}</channel></rss>"#,
            pack_row("Probe Show", 7100)
        );
        wiremock::Mock::given(method("GET"))
            .and(query_param("page", "rss"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(listing)
                    .set_delay(std::time::Duration::from_millis(500)),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&fixture.server)
            .await;
        let change = async {
            while fixture
                .server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            sqlx::query("UPDATE config SET cutoff_source = 'web', cutoff_resolution = '720'")
                .execute(&fixture.db)
                .await
                .unwrap();
        };
        let (_, (summary, _)) = tokio::join!(change, fixture.run());
        let adds = fixture
            .client
            .adds
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(adds, 1, "{}", summary.detail);
        let (id, stamped): (i64, bool) = sqlx::query_as(
            "SELECT id, upgrade_settings IS NOT NULL FROM grabbed_torrents WHERE automatic = 1",
        )
        .fetch_one(&fixture.db)
        .await
        .unwrap();
        assert!(stamped);
        assert!(crate::models::grabbed_torrents::upgrade_settings_changed(&fixture.db, id).await);
    }

    /// Whether a Nyaa query asks for episode 2 or 3 by number.
    fn names_a_later_episode(query: &str) -> bool {
        query
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w.trim_start_matches(['E', 'e']), "02" | "03" | "2" | "3"))
    }

    /// One item of a Nyaa search's RSS form, posted at `posted`.
    fn episode_row(title: &str, view_id: u64, posted: &str) -> String {
        pack_row("", view_id)
            .replace("[Group]  - 01-03 [BD 1080p]", title)
            .replace("Mon, 01 Apr 2024 12:00:00 -0000", posted)
    }

    /// `detail`'s series with `file` in its folder, and `rows` on Nyaa: how
    /// many releases the sweep tried.
    async fn adds_for_a_file_on_disk(
        detail: &crate::services::anilist::AnimeDetail,
        file: &str,
        rows: &str,
    ) -> (usize, sqlx::SqlitePool) {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};

        let fixture = failing_client_fixture(&[], "qBit returned 'Fails.'", true).await;
        fixture.server.reset().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("page", "rss"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0"><channel><title>Nyaa</title>{rows}</channel></rss>"#
            )))
            .mount(&fixture.server)
            .await;

        let series_id = seed_series(&fixture.db, detail.id, &detail.title_romaji).await;
        let folder = fixture._media_root.path().join(&detail.title_romaji);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(file), b"x").unwrap();
        crate::models::metadata_cache::upsert(&fixture.db, series_id, detail.id, None, detail)
            .await
            .unwrap();
        fixture.run().await;
        let adds = fixture
            .client
            .adds
            .load(std::sync::atomic::Ordering::SeqCst);
        (adds, fixture.db)
    }

    /// Episode 11 of the 2004 series on disk at 480p, its 2026 remake on
    /// the air, and `rows` on Nyaa: how many releases the sweep tried.
    async fn adds_for_the_original_of_a_remake(rows: &str) -> (usize, sqlx::SqlitePool) {
        let mut detail = finished_detail(516, "Keroro Gunsou", "TV", 358);
        detail.title_english = "Sgt. Frog".into();
        detail.season_year = Some(2004);
        detail.end_year = Some(2011);
        detail.relations = vec![crate::services::anilist::RelatedEntry {
            id: 216557,
            id_mal: None,
            title_romaji: "Keroro Gunsou☆".into(),
            title_english: "KERORO☆".into(),
            title_native: "ケロロ軍曹☆".into(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "RELEASING".into(),
            status_display: "Releasing".into(),
            episodes: None,
            relation_type: "ALTERNATIVE".into(),
            season_year: Some(2026),
            media_type: "ANIME".into(),
        }];
        let file = "[Erai-raws] Keroro Gunsou - 011 [480p][3C00E4C8].mkv";
        adds_for_a_file_on_disk(&detail, file, rows).await
    }

    #[tokio::test]
    async fn a_remakes_weekly_is_no_upgrade_for_the_original() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let weekly = "Sat, 12 Dec 2026 03:00:00 -0000";
        let remake = [
            "[SubsPlease] Keroro Gunsou (2026) - 11 (1080p) [C54BEC78].mkv",
            "[ToonsHub] Sgt Frog 2026 S01E11 1080p CR WEB-DL AAC2.0 H.264 (Keroro Gunsou☆, Multi-Subs)",
            "[Doomdos] - Keroro Gunsou - S01E11 [1080p IQ WEB-DL] [Keroro]",
        ]
        .iter()
        .zip(7300..)
        .map(|(title, id)| episode_row(title, id, weekly))
        .collect::<String>();
        let (adds, _db) = adds_for_the_original_of_a_remake(&remake).await;
        assert_eq!(adds, 0, "the user's 2004 episode stays");

        // A better release of the 2004 series, from before the remake.
        let own = episode_row(
            "[Group] Keroro Gunsou - S01E11 [1080p WEB-DL]",
            7310,
            "Wed, 03 Jul 2024 12:00:00 -0000",
        );
        let (adds, _db) = adds_for_the_original_of_a_remake(&(remake + &own)).await;
        assert_eq!(adds, 1, "its own upgrade is still taken");
    }

    #[tokio::test]
    async fn a_sequels_weekly_is_no_upgrade_for_the_series_that_ended_as_it_began() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let mut detail = finished_detail(2471, "Doraemon (1979)", "TV_SHORT", 1787);
        detail.title_english = "Doraemon".into();
        detail.season_year = Some(1979);
        detail.end_year = Some(2005);
        detail.relations = vec![crate::services::anilist::RelatedEntry {
            id: 8687,
            id_mal: None,
            title_romaji: "Doraemon (2005)".into(),
            title_english: String::new(),
            title_native: "ドラえもん (2005)".into(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "RELEASING".into(),
            status_display: "Releasing".into(),
            episodes: None,
            relation_type: "SEQUEL".into(),
            season_year: Some(2005),
            media_type: "ANIME".into(),
        }];
        let file = "[Group] Doraemon (1979) - 946 [480p].mkv";
        let posted = "Sat, 12 Dec 2026 03:00:00 -0000";
        let weekly = episode_row(
            "[Ommex] Doraemon (2005) Episode 946 [ENG SUB][1080p x265 AAC]",
            7320,
            posted,
        );
        let (adds, _db) = adds_for_a_file_on_disk(&detail, file, &weekly).await;
        assert_eq!(adds, 0, "the user's 1979 episode stays");

        let own = episode_row("[Group] Doraemon (1979) - 946 [1080p WEB-DL]", 7321, posted);
        let (adds, _db) = adds_for_a_file_on_disk(&detail, file, &(weekly + &own)).await;
        assert_eq!(adds, 1, "its own upgrade is still taken");
    }

    /// What an add says of a link whose host has no address.
    const DEAD_LINK: &str = "No torrent from the release's link: no connection to its server, and qBittorrent did \
         not get it from the link within 35 seconds";

    /// `rows` as all that Nyaa lists, ahead of what the fixture mounted.
    async fn list_on_nyaa(fixture: &Fixture, rows: &str) {
        use wiremock::matchers::{method, path, query_param};

        wiremock::Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("page", "rss"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(format!(
                r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0"><channel><title>Nyaa</title>{rows}</channel></rss>"#
            )))
            .with_priority(1)
            .mount(&fixture.server)
            .await;
    }

    /// A pass over episode 4 of Nia Liston, on disk at 480p, with `rows`
    /// (title and view id) on Nyaa and `answers` from the client. What it
    /// was sent, and the pass.
    async fn upgrade_nia_liston(
        rows: &[(&str, u64)],
        answers: &[(u64, &'static str)],
    ) -> (Vec<u64>, UpgradeSummary, Fixture) {
        let fixture = failing_client_fixture(&[], DEAD_LINK, true).await;
        let posted = "Sat, 24 Oct 2026 03:00:00 -0000";
        let rows: String = rows
            .iter()
            .map(|(title, id)| episode_row(title, *id, posted))
            .collect();
        list_on_nyaa(&fixture, &rows).await;
        for (id, answer) in answers {
            fixture.client.answers(*id, answer);
        }
        let title = "Kyouran Reijou Nia Liston";
        let series_id = seed_series(&fixture.db, 206949, title).await;
        let folder = fixture._media_root.path().join(title);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join(format!("{title} - S01E04 [WEB 480p].mkv")),
            b"x",
        )
        .unwrap();
        let mut detail = finished_detail(206949, title, "TV", 25);
        detail.season_year = Some(2026);
        detail.end_year = Some(2026);
        crate::models::metadata_cache::upsert(&fixture.db, series_id, 206949, None, &detail)
            .await
            .unwrap();
        let (summary, _) = fixture.run().await;
        (fixture.client.sent(), summary, fixture)
    }

    const ASW_1080: (&str, u64) = (
        "[ASW] Kyouran Reijou Nia Liston - 04 [1080p HEVC x265 10Bit][AAC]",
        7401,
    );
    const ERAI_1080: (&str, u64) = (
        "[Erai-raws] Kyouran Reijou Nia Liston - 04 [1080p HIDIVE WEB-DL AVC AAC][0B9DBAC2]",
        7402,
    );
    const ERAI_720: (&str, u64) = (
        "[Erai-raws] Kyouran Reijou Nia Liston - 04 [720p HIDIVE WEB-DL AVC AAC][9DA65A04]",
        7403,
    );
    const ERAI_480: (&str, u64) = (
        "[Erai-raws] Kyouran Reijou Nia Liston - 04 [480p HIDIVE WEB-DL AVC AAC][E7D0CB28]",
        7404,
    );

    #[tokio::test]
    async fn a_dead_link_gives_way_to_the_next_upgrade() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        // Which of two 1080p releases ranks first is the scoring's to say.
        let both = [ASW_1080, ERAI_1080, ERAI_480];
        let (first, _, _) = upgrade_nia_liston(&both, &[(7401, ""), (7402, "")]).await;
        let [first] = first[..] else {
            panic!("one release is sent when it is taken: {first:?}");
        };
        let next = 7401 + 7402 - first;

        let (sent, summary, fixture) = upgrade_nia_liston(&both, &[(next, "")]).await;
        assert_eq!(sent, [first, next], "{}", summary.detail);
        assert_eq!(summary.upgrades_grabbed, 1, "{}", summary.detail);
        assert_eq!(summary.episodes_checked, 1, "{}", summary.detail);
        assert_eq!(summary.status, "ok", "{}", summary.detail);
        // The one it took is the only grab on record.
        let grabs: Vec<(String, String, String)> =
            sqlx::query_as("SELECT hash, episode_numbers, state FROM grabbed_torrents")
                .fetch_all(&fixture.db)
                .await
                .unwrap();
        assert_eq!(
            grabs,
            [(format!("{next:040x}"), "[4]".into(), "pending".into())]
        );
    }

    #[tokio::test]
    async fn after_a_dead_link_only_an_upgrade_is_taken() {
        // Behind the one 1080p release are only those the file on disk
        // is as good as.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let (sent, summary, _fixture) =
            upgrade_nia_liston(&[ASW_1080, ERAI_480], &[(7404, "")]).await;
        assert_eq!(sent, [7401], "{}", summary.detail);
        assert_eq!(summary.upgrades_grabbed, 0, "{}", summary.detail);
    }

    #[tokio::test]
    async fn a_client_lost_after_a_dead_link_ends_the_pass() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let lost = "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)";
        let (sent, summary, _fixture) =
            upgrade_nia_liston(&[ASW_1080, ERAI_720, ERAI_480], &[(7403, lost), (7404, "")]).await;
        assert_eq!(sent, [7401, 7403], "{}", summary.detail);
        assert_eq!(summary.status, "warn", "{}", summary.detail);
        assert!(
            summary
                .detail
                .starts_with("Upgrade search stopped: the download client could not be reached."),
            "{}",
            summary.detail
        );
    }

    #[tokio::test]
    async fn one_target_asks_for_three_refused_releases_at_most() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let titles: Vec<String> = (1..=5)
            .map(|n| format!("[Group{n}] Kyouran Reijou Nia Liston - 04 [1080p WEB-DL]"))
            .collect();
        let rows: Vec<(&str, u64)> = titles.iter().map(String::as_str).zip(7411..).collect();
        let (mut sent, summary, _fixture) = upgrade_nia_liston(&rows, &[]).await;
        assert_eq!(sent.len(), MAX_REFUSALS_PER_TARGET, "{}", summary.detail);
        sent.sort_unstable();
        sent.dedup();
        assert_eq!(sent.len(), MAX_REFUSALS_PER_TARGET, "each only once");
        assert_eq!(summary.status, "ok", "{}", summary.detail);
    }

    #[tokio::test]
    async fn episodes_of_a_refused_pack_take_their_own_releases() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(&["Retry Show"], DEAD_LINK, true).await;
        let posted = "Mon, 01 Apr 2024 12:00:00 -0000";
        let singles: String = (1..=3)
            .map(|ep| {
                fixture.client.answers(7500 + ep, "");
                let title = format!("[Group] Retry Show - {ep:02} [WEB-DL 1080p]");
                episode_row(&title, 7500 + ep, posted)
            })
            .collect();
        list_on_nyaa(&fixture, &(pack_row("Retry Show", 7100) + &singles)).await;

        let (summary, _) = fixture.run().await;
        // The pack is sent once, by the first of its episodes.
        assert_eq!(
            fixture.client.sent(),
            [7100, 7501, 7502, 7503],
            "{}",
            summary.detail
        );
        assert_eq!(summary.upgrades_grabbed, 3, "{}", summary.detail);
    }

    #[tokio::test]
    async fn a_pack_whose_client_was_lost_still_covers_its_episodes() {
        // Another client answers, so the pass goes on. The pack waits for
        // its own, and episodes 2 and 3 don't search only to find it again.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Retry Show"],
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
            true,
        )
        .await;
        add_reachable_indexer_route(&fixture.state).await;
        let (summary, queries) = fixture.run().await;
        assert_eq!(fixture.client.sent(), [7100], "one add attempt");
        assert!(!queries.is_empty());
        assert!(
            !queries.iter().any(|q| names_a_later_episode(q)),
            "one target searched, not three: {queries:?}"
        );
        assert_eq!(summary.status, "ok", "{}", summary.detail);
        assert_eq!(summary.episodes_checked, 3);
    }

    /// Write episode 1's tag row for `title`: BluRay 1080p Remux, above
    /// the pack on offer, pinned or not.
    async fn tag_first_episode_as_remux(db: &sqlx::SqlitePool, title: &str, pinned: bool) {
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, source, resolution, is_remux, is_bdmv, \
              manual_override, state) \
             SELECT id, 1, 'BluRay-1080p Remux', 'BluRay', '1080p', 1, 0, ?, 'completed' \
             FROM series WHERE title = ?",
        )
        .bind(pinned)
        .bind(title)
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_pack_is_judged_against_every_episode_it_covers() {
        // Episode 1 is a pinned Remux in one series and an unpinned Remux
        // in another; episodes 2 and 3 are under the cutoff. The 01-03
        // pack must be judged against episode 1 too.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Pin Show", "Remux Show", "Plain Show"],
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
            true,
        )
        .await;
        tag_first_episode_as_remux(&fixture.db, "Pin Show", true).await;
        tag_first_episode_as_remux(&fixture.db, "Remux Show", false).await;

        let (summary, _) = fixture.run().await;
        let attempts: Vec<String> = sqlx::query_scalar(
            "SELECT message FROM logs WHERE message LIKE 'Upgrade grab failed:%' ORDER BY id",
        )
        .fetch_all(&fixture.db)
        .await
        .unwrap();
        // Only the series whose every episode the pack improves.
        assert_eq!(
            attempts,
            ["Upgrade grab failed: Plain Show Episode 1"],
            "{}",
            summary.detail
        );
        assert_eq!(fixture.client.sent(), [7102]);
    }

    #[tokio::test]
    async fn the_sweep_sends_a_nyaa_find_to_the_nyaa_cards_client() {
        // Client 1 (every add fails) is the torrent default; the Nyaa card
        // names client 2, which Nyaa's releases must go to.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Pin Show"],
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
            true,
        )
        .await;
        // The Nyaa card's own save is the one writer of this column.
        sqlx::query("UPDATE config SET nyaa_download_client_id = 2 WHERE id = 1")
            .execute(&fixture.db)
            .await
            .unwrap();
        let pool = fixture.state.download_clients.read().await.clone();
        let mut clients = pool.clients.clone();
        clients.insert(2, Arc::new(StubClient));
        *fixture.state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });

        let (summary, _) = fixture.run().await;
        assert_eq!(
            fixture
                .client
                .adds
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{}",
            summary.detail
        );
        assert_eq!(summary.upgrades_grabbed, 1, "{}", summary.detail);
        let stamped: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents")
                .fetch_one(&fixture.db)
                .await
                .unwrap();
        assert_eq!(stamped, Some(2));
    }

    /// A film in the library with its one file on disk as `quality`
    /// (the tail of the file's name), its metadata cached.
    async fn seed_film(
        db: &sqlx::SqlitePool,
        media_root: &std::path::Path,
        id: i64,
        title: &str,
        quality: &str,
    ) {
        let series_id = seed_series(db, id, title).await;
        sqlx::query(
            "UPDATE series SET format = 'MOVIE', episodes = 1, status = 'FINISHED' WHERE id = ?",
        )
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
        let folder = media_root.join(title);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{title} - S01E01 {quality}.mkv")), b"x").unwrap();
        let detail = finished_detail(id, title, "MOVIE", 1);
        crate::models::metadata_cache::upsert(db, series_id, id, None, &detail)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_film_under_the_cutoff_is_searched_as_one_release_and_still_judged() {
        // Film Show is on disk as WEB 720p and Nyaa has its BluRay: a film
        // is searched as one release, not "episode 1", which the gate
        // refuses. Low Film is WEB 1080p on disk with only a WEB 720p on
        // offer: still judged against the file.
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &[],
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
            true,
        )
        .await;
        let item = |title: &str, n: u64| {
            format!(
                r#"<item><title>{title}</title>
<link>https://nyaa.si/download/{n}.torrent</link>
<guid isPermaLink="true">https://nyaa.si/view/{n}</guid>
<pubDate>Mon, 01 Apr 2024 12:00:00 -0000</pubDate>
<nyaa:seeders>40</nyaa:seeders><nyaa:leechers>0</nyaa:leechers><nyaa:downloads>100</nyaa:downloads>
<nyaa:infoHash>{n:040x}</nyaa:infoHash><nyaa:size>6.0 GiB</nyaa:size>
<nyaa:trusted>No</nyaa:trusted><nyaa:remake>No</nyaa:remake></item>"#
            )
        };
        let rows = format!(
            "{}{}",
            item("[Group] Film Show (BD 1080p).mkv", 7301),
            item("[Group] Low Film (WEB 720p).mkv", 7302)
        );
        Mock::given(method("GET"))
            .and(path("/"))
            .and(query_param("page", "rss"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0"><channel><title>Nyaa</title>{rows}</channel></rss>"#
            )))
            .with_priority(1)
            .mount(&fixture.server)
            .await;
        let root = fixture._media_root.path();
        seed_film(&fixture.db, root, 7301, "Film Show", "(720p) [WEB]").await;
        seed_film(&fixture.db, root, 7302, "Low Film", "(1080p) [WEB]").await;

        let (summary, queries) = fixture.run().await;
        let attempts: Vec<String> = sqlx::query_scalar(
            "SELECT message FROM logs WHERE message LIKE 'Upgrade grab failed:%' ORDER BY id",
        )
        .fetch_all(&fixture.db)
        .await
        .unwrap();
        assert_eq!(
            attempts,
            ["Upgrade grab failed: Film Show Single"],
            "{} {queries:?}",
            summary.detail
        );
        assert_eq!(summary.episodes_checked, 2, "{}", summary.detail);
    }

    #[tokio::test]
    async fn an_unreachable_client_ends_the_pass_at_its_first_add() {
        // Nyaa's client answered the check before searching, then
        // could not be reached, and there is no indexer: no grab the
        // rest of the pass finds can go anywhere.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let titles = ["Reach Show", "Other Tale"];
        let (summary, client, queries, db) = run_against_failing_client(
            &titles,
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
            true,
        )
        .await;
        assert_eq!(client.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(summary.status, "warn");
        assert!(
            summary.detail.starts_with(
                "Upgrade search stopped: the download client could not be reached. Checked 1 series"
            ),
            "{}",
            summary.detail
        );
        // One target of one series was searched; the other series never.
        let searched: Vec<&str> = titles
            .iter()
            .copied()
            .filter(|t| queries.iter().any(|q| q.contains(t)))
            .collect();
        assert_eq!(searched.len(), 1, "{queries:?}");
        assert!(
            queries.iter().all(|q| !names_a_later_episode(q)),
            "{queries:?}"
        );
        let warns: Vec<(String, String)> = sqlx::query_as(
            "SELECT level, message FROM logs WHERE message LIKE 'Upgrade search stopped%'",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            warns,
            [(
                "warn".to_string(),
                "Upgrade search stopped: the download client could not be reached".to_string()
            )]
        );
        // The series the pass stopped in keeps its turn, and the other
        // was never reached: the next pass starts with them.
        let stamped: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE upgrade_checked_at IS NOT NULL")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(stamped, 0);
    }

    #[tokio::test]
    async fn a_client_unreachable_before_searching_ends_the_pass_with_no_search() {
        // The check asks the client before any search.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Reach Show", "Other Tale"],
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
            false,
        )
        .await;
        let (summary, _) = fixture.run().await;
        let requests = fixture.server.received_requests().await.unwrap_or_default();
        assert!(requests.is_empty(), "{requests:?}");
        assert_eq!(
            fixture
                .client
                .adds
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(summary.status, "warn");
        assert_eq!(
            summary.detail,
            "Upgrade search stopped: the download client could not be reached when checked \
             before searching. Checked 0 series, 0 episodes, grabbed 0 upgrades"
        );
        let warns: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT level, category, detail FROM logs WHERE message LIKE 'Upgrade search stopped%'",
        )
        .fetch_all(&fixture.db)
        .await
        .unwrap();
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert_eq!(warns[0].0, "warn");
        assert_eq!(warns[0].1, LogCategory::DownloadClient.as_str());
        assert!(warns[0].2.contains("error sending request"), "{warns:?}");
        // Nothing was checked, so nothing is stamped.
        let stamped: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE upgrade_checked_at IS NOT NULL")
                .fetch_one(&fixture.db)
                .await
                .unwrap();
        assert_eq!(stamped, 0);
    }

    #[tokio::test]
    async fn a_pass_starts_with_the_series_the_last_one_did_not_reach() {
        // The last pass checked Done Show and hit the time limit before
        // Left Show, so this pass starts with Left Show.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Done Show", "Left Show", "Skip Show"],
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
            true,
        )
        .await;
        for (title, added, checked) in [
            ("Done Show", "2026-01-03 00:00:00", Some(1_000)),
            ("Left Show", "2026-01-01 00:00:00", None),
            ("Skip Show", "2026-01-02 00:00:00", None),
        ] {
            sqlx::query("UPDATE series SET added_at = ?, upgrade_checked_at = ? WHERE title = ?")
                .bind(added)
                .bind(checked)
                .bind(title)
                .execute(&fixture.db)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE series SET allow_upgrades = 0 WHERE title = 'Skip Show'")
            .execute(&fixture.db)
            .await
            .unwrap();

        let (summary, queries) = fixture.run().await;
        assert_eq!(summary.series_checked, 2, "{}", summary.detail);
        let first = |t: &str| queries.iter().position(|q| q.contains(t));
        assert!(
            first("Left Show").unwrap() < first("Done Show").unwrap(),
            "{queries:?}"
        );
        // Every series' check ended, the skip's too.
        let stamped: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT title, upgrade_checked_at FROM series ORDER BY title")
                .fetch_all(&fixture.db)
                .await
                .unwrap();
        let now = crate::services::datetime::now_unix();
        assert!(
            stamped
                .iter()
                .all(|(_, at)| at.is_some_and(|t| (now - 600..=now).contains(&t))),
            "{stamped:?}"
        );
    }

    #[tokio::test]
    async fn a_series_the_time_limit_cuts_goes_to_the_back_of_the_next_pass() {
        // main.rs drops a pass at 30 minutes. A series is stamped as its
        // check starts, so one whose check alone outlasts the limit still
        // goes to the back.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Long Show", "Next Show"],
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
            true,
        )
        .await;
        let mut ids = [0i64; 2];
        for (slot, (title, added)) in ids.iter_mut().zip([
            ("Long Show", "2026-01-02 00:00:00"),
            ("Next Show", "2026-01-01 00:00:00"),
        ]) {
            sqlx::query("UPDATE series SET added_at = ? WHERE title = ?")
                .bind(added)
                .bind(title)
                .execute(&fixture.db)
                .await
                .unwrap();
            *slot = sqlx::query_scalar("SELECT id FROM series WHERE title = ?")
                .bind(title)
                .fetch_one(&fixture.db)
                .await
                .unwrap();
        }
        let [long, next] = ids;
        let order = async || -> Vec<i64> {
            let rows = series::upgrade_check_order(&fixture.db).await.unwrap();
            rows.into_iter().map(|(id, _)| id).collect()
        };
        assert_eq!(order().await, [long, next]);

        // The limit falls in the wait after Long Show's first add.
        let first_add = async {
            while fixture
                .client
                .adds
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            (summary, _) = fixture.run() => panic!("the pass was not cut: {}", summary.detail),
            () = first_add => {}
        }
        unsafe {
            std::env::remove_var("RYOKAN_NYAA_API_BASE");
        }
        assert_eq!(order().await, [next, long]);
    }

    /// An indexer whose grabs go to client `client`, finding nothing.
    struct PinnedIndexer {
        client: i64,
    }

    #[async_trait]
    impl crate::services::indexers::Indexer for PinnedIndexer {
        fn id(&self) -> i64 {
            9
        }
        fn name(&self) -> &str {
            "Pinned"
        }
        fn priority(&self) -> i32 {
            25
        }
        fn is_private_tracker(&self) -> bool {
            false
        }
        fn download_client_id(&self) -> Option<i64> {
            Some(self.client)
        }
        async fn caps(&self) -> Result<crate::services::indexers::IndexerCaps, String> {
            Ok(Default::default())
        }
        async fn search(
            &self,
            _q: &crate::services::indexers::SearchQuery,
        ) -> Result<Vec<crate::services::indexers::Release>, String> {
            Ok(vec![])
        }
    }

    /// Client 2 answering, with an indexer whose grabs go to it.
    async fn add_reachable_indexer_route(state: &crate::AppState) {
        let pool = state.download_clients.read().await.clone();
        let mut clients = pool.clients.clone();
        clients.insert(2, Arc::new(StubClient));
        *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: pool.default_torrent_id,
            default_usenet_id: pool.default_usenet_id,
        });
        *state.indexers.write().await =
            Arc::new(vec![Arc::new(PinnedIndexer { client: 2 })
                as Arc<dyn crate::services::indexers::Indexer>]);
    }

    /// Settings with the built-in Nyaa search on or off.
    fn nyaa(enabled: bool) -> config::Config {
        config::Config {
            nyaa_enabled: enabled,
            ..config::Config::default()
        }
    }

    #[tokio::test]
    async fn the_check_before_searching_stops_only_when_no_route_answers() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let mut clients: HashMap<i64, Arc<dyn DownloadClient>> = HashMap::new();
        clients.insert(
            1,
            Arc::new(FailingClient {
                error: "qbit login failed: error sending request for url (http://127.0.0.1:9/)",
                ..Default::default()
            }),
        );
        *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });
        // Nyaa's client alone: none answers.
        let routes = grab_routes(&state, &nyaa(true)).await.unwrap();
        assert_eq!(routes, HashSet::from([1]));
        assert!(no_route_reachable(
            &routes,
            &unreachable_routes(&state, &routes).await
        ));

        add_reachable_indexer_route(&state).await;
        let routes = grab_routes(&state, &nyaa(true)).await.unwrap();
        assert_eq!(routes, HashSet::from([1, 2]));
        let down = unreachable_routes(&state, &routes).await;
        assert_eq!(down.keys().copied().collect::<Vec<_>>(), [1]);
        assert!(!no_route_reachable(&routes, &down));
        // Nyaa off: the indexer's client is the only route.
        let routes = grab_routes(&state, &nyaa(false)).await.unwrap();
        assert_eq!(routes, HashSet::from([2]));
        assert!(!no_route_reachable(
            &routes,
            &unreachable_routes(&state, &routes).await
        ));
        // No route at all is not a client that could not be reached.
        assert!(!no_route_reachable(&HashSet::new(), &HashMap::new()));
    }

    #[tokio::test]
    async fn a_pass_with_one_reachable_route_still_searches() {
        // Nyaa's client did not answer the check; the indexer's did.
        // Nyaa is still searched (its finds are not sent to the client
        // that could not be reached), and the pass is not stopped.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let fixture = failing_client_fixture(
            &["Reach Show"],
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
            false,
        )
        .await;
        add_reachable_indexer_route(&fixture.state).await;
        let (summary, queries) = fixture.run().await;
        assert!(!queries.is_empty());
        assert_eq!(
            fixture
                .client
                .adds
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(summary.status, "ok", "{}", summary.detail);
        assert_eq!(summary.series_checked, 1);
        let warns: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE level = 'warn' \
             AND message LIKE 'Upgrade search: a download client could not be reached%'",
        )
        .fetch_one(&fixture.db)
        .await
        .unwrap();
        assert_eq!(warns, 1);
    }

    #[test]
    fn unreachable_means_no_answer_or_no_login_not_a_refused_torrent() {
        for err in [
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
            "qbit login failed: HTTP 403 Forbidden (qBittorrent blocks an address after repeated failed logins)",
            "qbit auth failed: invalid credentials",
            "Deluge request failed: error sending request for url (http://deluge:8112/json)",
            "Deluge auth failed: invalid password",
            "Deluge daemon not connected. The one at 127.0.0.1:58846 isn't running",
            "Deluge label 'my anime' is not valid. Deluge labels can only use letters, digits, dots, - and _.",
            "Transmission request failed: error sending request for url (http://t:9091/transmission/rpc)",
            "Transmission auth failed: check username/password",
            "rtorrent request failed: error sending request",
            "rtorrent auth failed: check username/password",
            "rtorrent HTTP 502 Bad Gateway: <html>",
            "SAB request failed: error sending request",
            "SAB add returned HTTP 403 Forbidden: API Key Incorrect",
            "SAB rejected addurl: API key missing or invalid. Use the full API Key",
            "SAB API key missing or invalid: API Key Incorrect. Set the API Key field on the SABnzbd download-client row.",
            "qBittorrent returned HTTP 502 Bad Gateway",
        ] {
            assert!(client_unreachable(err), "{err}");
        }
        for err in [
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
            "qbit add failed (HTTP 415 Unsupported Media Type): bad torrent",
            "Torrent already in session",
            "invalid or corrupt torrent file",
            "SAB rejected addurl: no error provided",
            "Deluge HTTP 500 Internal Server Error: boom",
            // An add reads the release's link itself.
            "No torrent from the release's link: no connection to its server",
            "No torrent from the release's link: it answered 502 Bad Gateway",
            "rTorrent did not add the release. rTorrent's own log may say why.",
        ] {
            assert!(!client_unreachable(err), "{err}");
        }
    }

    /// The library scan files a file Ryokan never grabbed (Library Import, a
    /// library from before Ryokan) under its own name, which says nothing a
    /// Custom Format reads.
    #[test]
    fn only_a_file_ryokan_grabbed_takes_a_score_upgrade() {
        const DEFAULTS: &str = include_str!("../../static/default_custom_formats.json");
        let value: serde_json::Value = serde_json::from_str(DEFAULTS).unwrap();
        let cfs: Vec<crate::services::custom_formats::CompiledCustomFormat> = value
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let score = entry.get("score").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                crate::services::custom_formats::compile_from_json(
                    &entry.to_string(),
                    score,
                    (i + 1) as i64,
                )
                .unwrap()
            })
            .collect();
        let bd = |res| source::ClassificationResult {
            source: source::Source::BluRay,
            resolution: res,
            is_remux: false,
            web_kind: source::WebKind::Unknown,
            is_bdmv: false,
            confidence: 1.0,
            needs_review: false,
            evidence: Vec::new(),
            decision_rule: source::DecisionRule::Empty,
        };
        let on_disk = bd(Resolution::R1080p);
        let name = "Mob Psycho 100 III - S01E05 - Hmm, I Think That's Wrong ~The Guy Who Saw Through Everything~.mkv";
        let mut tag = crate::models::episode_tags::EpisodeQualityTag {
            episode_number: 5,
            quality_tag: "BD-1080p".to_string(),
            release_title: name.to_string(),
            release_group: String::new(),
            state: "completed".to_string(),
            source: "BluRay".to_string(),
            resolution: "1080p".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: String::new(),
            classification_confidence: 0.95,
            needs_review: false,
            manual_override: false,
            classification_evidence: String::new(),
            classification_attempted_at: Some("2026-12-21 00:00:00".to_string()),
            picked_by_ryokan: false,
            fell_short: Vec::new(),
            grabbed_release: false,
        };
        let file = media::EpisodeFile {
            filename: format!("Season 01/{name}"),
            episode_number: 5,
            episode_last: 5,
            season_number: Some(1),
            quality: String::new(),
            size_bytes: 1_500_000_000,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        };
        let title =
            "[Serendipitously] Mob Psycho 100 Season 3 (BD 1080p HEVC Opus AAC) [Dual Audio]";
        let result = crate::services::nyaa::SearchResult {
            match_provenance: None,
            title: title.to_string(),
            group: "Serendipitously".to_string(),
            size_bytes: 25 * 1024 * 1024 * 1024,
            info_hash: "a".repeat(40),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            seeders: 8,
            leechers: 0,
            downloads: 0,
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: false,
            score: 0,
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
            usenet: None,
        };
        // "Upgrade until Custom Format score" raised above the default 0,
        // the setting that turns score upgrades on.
        let policy = source::UpgradePolicy {
            cutoff: source::cutoff_classification(
                source::Source::BluRay,
                Resolution::R1080p,
                false,
                false,
            ),
            propers: source::ProperPolicy::PreferAndUpgrade,
            format_cutoff_score: 10_000,
            format_increment: 1,
            resolution_ceiling: Resolution::Unknown,
        };
        let judge = |tag: &crate::models::episode_tags::EpisodeQualityTag| {
            judge_release_for_episode(
                &policy,
                &cfs,
                &on_disk,
                Some(tag),
                Some(&file),
                &bd(Resolution::R1080p),
                &result,
                &GrabbedReleases::default(),
            )
        };
        assert_eq!(
            judge(&tag),
            Err(source::UpgradeRejection::FormatScoreUnknown),
            "a file Ryokan never grabbed was scored by its library name"
        );
        tag.grabbed_release = true;
        assert_eq!(judge(&tag), Ok(source::UpgradeKind::FormatScore));
    }
}
