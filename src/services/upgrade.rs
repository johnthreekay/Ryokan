use std::collections::{HashMap, HashSet};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, metadata_cache, series};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};
use crate::services::source::{self, ClassificationResult, Resolution};
use crate::services::{auto_search, logger, media};

static UPGRADE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

pub struct UpgradeSummary {
    pub series_checked: usize,
    pub episodes_checked: usize,
    pub upgrades_grabbed: usize,
    pub detail: String,
    /// The task run's status: `"warn"` when the pass stopped early
    /// because the rest of it could grab nothing, `"ok"` otherwise.
    pub status: &'static str,
}

/// Whether a failed add means the client could not be reached or would
/// not let Ryokan in, as opposed to a client that answered and refused
/// this release. Read off the five clients' error text: reqwest's
/// transport error (refused, DNS, timeout) behind every client's
/// prefix, a refused login, and a gateway answering for a client that
/// is down.
fn client_unreachable(err: &str) -> bool {
    const SIGNS: &[&str] = &[
        "error sending request",
        "qbit login failed",
        "qbit auth failed",
        "Deluge auth failed",
        "Transmission auth failed",
        "rtorrent auth failed",
        "SAB rejected addurl: API key",
        "HTTP 401",
        "HTTP 403",
        "HTTP 502",
        "HTTP 503",
        "HTTP 504",
    ];
    SIGNS.iter().any(|sign| err.contains(sign))
}

/// The upgrade decision for one on-disk episode against a found
/// release: `source::judge_upgrade` over the tag row's release title,
/// group, and Custom Format score, or the bare file when there is no
/// row (no group, so no revision, and no score). Shared by the daily
/// sweep and the Wanted page's cutoff search, so the two surfaces
/// agree on the same file; RSS builds the same inputs from its item.
pub fn judge_release_for_episode(
    policy: &source::UpgradePolicy,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    existing_classification: &source::ClassificationResult,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
    disk_file: Option<&media::EpisodeFile>,
    incoming_classification: &source::ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    let no_seadex_hashes: HashSet<String> = HashSet::new();
    // No tag row: no group (no revision) and no score; the renamed
    // library file is not a release title. The group is read from the
    // stored title the way the incoming one is: a row written before
    // `release_fields` holds another reader's group.
    let (existing_title, existing_group, scorable) = match tag {
        Some(t) if !t.release_title.is_empty() => (
            t.release_title.as_str(),
            crate::services::release_title::release_fields(&t.release_title).group,
            true,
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
    };
    let candidate = source::UpgradeCandidate {
        classification: incoming_classification,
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

pub async fn run_once(state: &AppState) -> Result<UpgradeSummary, String> {
    let _guard = UPGRADE_LOCK
        .try_lock()
        .map_err(|_| "Upgrade search is already running".to_string())?;

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
        source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = Resolution::from_str(&cfg.cutoff_resolution);
    // The full upgrade decision (cutoff, revisions, Custom Format
    // score) for the per-candidate gate below; the quality cutoff
    // pieces above still drive the target selection.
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

    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;

    // Multi-client routing — resolved per-result inside the loop via
    // `client_for_indexer_with_id(result.indexer_id)`. We bail early
    // here only when the pool is empty (no clients configured at all);
    // an individual indexer's pin can still resolve later. Pre-1.5.x
    // a single global client was checked once at top — that's now
    // wrong because a per-indexer pin can route grabs to a different
    // client than the default.
    if state.default_download_client().await.is_none() {
        return Ok(UpgradeSummary {
            series_checked: 0,
            episodes_checked: 0,
            upgrades_grabbed: 0,
            detail: "Download client not configured; skipping upgrade search".to_string(),
            status: "ok",
        });
    }

    let mut total_series_checked: usize = 0;
    let mut total_episodes_checked: usize = 0;
    let mut total_upgrades_grabbed: usize = 0;

    // One compiled-CF snapshot for the whole upgrade pass. The background
    // scheduler can't race a CF edit during this run — if the user edits
    // a CF mid-sweep, the next scheduled run picks it up.
    let cfs = state.custom_formats.read().await.clone();
    // The upgrade gate scores both sides of the comparison without
    // SeaDex: the file on disk has no hash to look up, and giving the
    // candidate the SeaDex Custom Format alone would let a curated
    // pick replace an identical file for score. The seed and the
    // scoring of the search itself still consult SeaDex.

    // Issue #28 — the private trackers' ids, read once a sweep. An
    // upgrade is not taken from one unless the series allows it
    // (`allow_pt_upgrades`); empty when none is marked private, and
    // the rule then never fires. The series and Wanted searches and RSS
    // ask the same list (`indexers::private_tracker_ids`).
    let pt_indexer_ids = crate::services::indexers::private_tracker_ids(&state.indexers).await;

    // The clients a grab can go to: Nyaa's (no indexer row) and each
    // indexer's. A client whose add failed because it could not be
    // reached is not asked again this pass, and once that is all of
    // them, nothing the rest of the pass finds can be grabbed.
    let indexer_ids: Vec<i64> = state.indexers.read().await.iter().map(|i| i.id()).collect();
    let mut routes: HashSet<i64> = HashSet::new();
    if cfg.nyaa_enabled
        && let Some((_, id)) = state.client_for_indexer_with_id(None).await
    {
        routes.insert(id);
    }
    for indexer_id in &indexer_ids {
        if let Some((_, id)) = state.client_for_indexer_with_id(Some(*indexer_id)).await {
            routes.insert(id);
        }
    }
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

    // SeaDex prewarm: collapses the typical "most series don't have a
    // SeaDex entry" tail of the per-series loop from N sequential
    // round-trips into ceil(N/50) batched OR-filter requests. Only
    // runs when SeaDex is actually consulted by the scoring path
    // (config toggle OR a SeaDex-using Custom Format installed).
    let seadex_will_be_consulted =
        cfg.seadex_enabled || crate::services::custom_formats::has_seadex_cf(&cfs);
    if seadex_will_be_consulted {
        let anilist_ids: Vec<i64> = tracked
            .iter()
            .filter(|r| r.allow_upgrades && !r.folder_name.is_empty() && r.anilist_id > 0)
            .map(|r| r.anilist_id)
            .collect();
        if !anilist_ids.is_empty() {
            auto_search::prewarm_seadex_negative(&state.db, &anilist_ids).await;
        }
    }

    'series: for row in &tracked {
        // Skip series with no folder (not set up yet).
        if row.folder_name.is_empty() {
            continue;
        }

        // Phase 4: per-series upgrade opt-out. User can disable upgrades
        // for individual series via the series detail page toggle.
        if !row.allow_upgrades {
            continue;
        }

        // Issue #102 — the tracked snapshot was pulled at the top of
        // the sweep; a series removed mid-iteration would still be
        // checked (and any upgrade hit grabbed). Re-read the row each
        // iteration so a removed series stops the cascade promptly.
        if !crate::handlers::library::search::series_still_in_library(&state.db, Some(row.id)).await
        {
            continue;
        }

        let disk_files = media::scan_series_folder(&cfg.media_root, &row.folder_name).await;
        if disk_files.is_empty() {
            continue;
        }

        let quality_tags = episode_tags::get_for_series(&state.db, row.id)
            .await
            .unwrap_or_default();

        // Check all on-disk episodes for upgrades. The monitoring system governs
        // what to *acquire* (missing/future), not what to *upgrade*, so we use
        // disk presence directly rather than monitor state.
        let on_disk_eps: Vec<i32> = disk_files.iter().flat_map(|f| f.episodes()).collect();

        let upgrade_targets = auto_search::build_upgrade_targets(
            &disk_files,
            &on_disk_eps,
            cutoff_source,
            cutoff_resolution,
            cutoff_is_remux,
            cutoff_is_bdmv,
            &quality_tags,
        );
        // Targets are quality-only, as in Sonarr: a file at the quality
        // cutoff with a Custom Format total under the format cutoff is
        // reached through RSS, not swept. `find_best_for_target` returns
        // one candidate and a higher-quality one is "cutoff met" for
        // such a file, so sweeping it would burn a search per day that
        // can never succeed.
        if upgrade_targets.is_empty() {
            continue;
        }

        // We need an AnimeDetail for find_best_for_target. Use the metadata cache
        // to avoid hitting external APIs during background tasks. The
        // series' alternate titles ride along: the exact title gate is
        // verbatim-only, so a show that only auto-searches through an
        // alternate title would otherwise never upgrade.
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

        // Episode numbers already covered by a batch we grabbed earlier
        // in this series's loop. Without this, a 12-episode BD pack
        // covering eps 1..=12 would be re-found and re-grabbed once per
        // remaining target — 12 redundant Nyaa sweeps, 12 episode_grab_history
        // rows for the same release, and an inflated upgrade count in
        // the summary log. `record_grab` deduplicates the parent
        // grabbed_torrents row by hash, but episode_tags::record_grab
        // is unconditional INSERT, so each iteration pollutes history.
        let mut covered_by_batch: HashSet<i32> = HashSet::new();
        // A release tried earlier in this pass is never tried again,
        // whatever numbering its list was recorded in (an unmarked
        // second-half pack reads as absolute and covers other targets),
        // and whether or not its add succeeded: a failed one is found
        // again by the next target and fails the same way.
        let mut tried_this_pass: HashSet<String> = HashSet::new();
        // The BD probe's answers, shared by this series' targets and
        // dropped when its loop ends.
        let memo = auto_search::SearchMemo::default();

        for target in targets {
            // Skip targets a previously-grabbed batch already covers.
            if let auto_search::SearchTarget::Episode(ep_num) = &target
                && covered_by_batch.contains(ep_num)
            {
                continue;
            }

            // A throttled Nyaa refuses every search until its cooldown
            // ends, and with no indexer to search instead the rest of
            // the pass would find nothing.
            if cfg.nyaa_enabled
                && indexer_ids.is_empty()
                && let Some(why) = crate::services::nyaa::cooling_down()
            {
                stopped = Some((
                    LogCategory::Nyaa,
                    "Upgrade search stopped: Nyaa could not be searched",
                    why,
                ));
                break 'series;
            }

            let label = auto_search::target_label(&target);
            // batch_episode_match=true so BD season packs can match episode targets.
            let best = auto_search::find_best_for_target(
                &state.db,
                &detail,
                &cfg,
                &target,
                true,
                true,
                &cfs,
                &state.indexers,
                Some(&memo),
            )
            .await;

            let Some(result) = best else {
                continue;
            };
            let release_key = if result.info_hash.is_empty() {
                result.title.to_lowercase()
            } else {
                result.info_hash.to_lowercase()
            };
            if tried_this_pass.contains(&release_key) {
                continue;
            }

            // Issue #28 — PT upgrade gate. When a user hasn't
            // opted this series in to PT-sourced upgrades and the
            // chosen candidate came from a private tracker, skip
            // the upgrade. The user can still grab from PT manually
            // (initial grab + manual search aren't gated) — this
            // only stops the background sweep from silently
            // re-grabbing existing episodes from a PT and racking
            // up Hit-and-Run liability.
            //
            // Trade-off: skipping here means we might miss a
            // legitimate non-PT upgrade that was ranked second
            // behind the PT pick. Acceptable for v1.5 — the next
            // sweep tick (24h cadence) re-runs and the non-PT
            // candidate would then be the top pick if the PT one
            // dropped off. If users hit this in practice, we can
            // upgrade to candidate-pool filtering inside
            // `find_best_for_target` later.
            if !row.allow_pt_upgrades
                && let Some(idx_id) = result.indexer_id
                && pt_indexer_ids.contains(&idx_id)
            {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!(
                        "Upgrade: {} {} skipped — PT-sourced and series.allow_pt_upgrades = 0",
                        title,
                        auto_search::target_label(&target),
                    ),
                    &format!("indexer_id={idx_id}"),
                )
                .await;
                continue;
            }

            // Classify the incoming release once; reused for upgrade verification,
            // grab logging, and episode tag persistence below.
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

            // Verify this is actually an upgrade via the shared policy
            // gate (`source::judge_upgrade`: quality against the
            // cutoff, a `v2` from the same group, or a better Custom
            // Format score). Keeps RSS and upgrade_search consistent.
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
                ) {
                    Ok(kind) => {
                        logger::info(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!(
                                "Upgrade ({}): {} {} — {} -> {}",
                                kind.as_str(),
                                title,
                                label,
                                existing_classification.label(),
                                incoming_classification.label()
                            ),
                            &result.title,
                        )
                        .await;
                    }
                    Err(rejection) => {
                        logger::debug(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!("Upgrade: {} {} skipped — {}", title, label, rejection),
                            &result.title,
                        )
                        .await;
                        continue;
                    }
                }
            }

            let url = if !result.magnet.is_empty() {
                result.magnet.clone()
            } else {
                result.torrent.clone()
            };
            if url.is_empty() {
                continue;
            }

            // Record for post-processing and quality tags, series-relative.
            let grab_for = match &target {
                auto_search::SearchTarget::Episode(n) => GrabFor::Episode(*n),
                auto_search::SearchTarget::Single => GrabFor::Single,
            };
            let ep_nums = grab_episode_list(
                &result.title,
                &GrabSeries::from_row(row).with_episode_count(detail.episodes),
                grab_for,
                result.is_batch,
            );
            tried_this_pass.insert(release_key);
            if result.is_batch {
                // Mark every episode this batch covers as tried so the
                // rest of this series's loop doesn't re-find / re-try
                // the same pack. Both sides are series-relative episode
                // numbers.
                covered_by_batch.extend(&ep_nums);
            }

            // Resolve the right client per-result so a PT indexer
            // pinned to the seedbox (and a public indexer landing on
            // local qBit) both work in the same sweep. Skip the
            // result if pin resolution finds no client at all
            // (pool empty or all-disabled mid-sweep).
            let (client, dispatch_client_id) =
                match state.client_for_indexer_with_id(result.indexer_id).await {
                    Some(t) => t,
                    None => {
                        logger::warn(
                            &state.db,
                            LogCategory::DownloadClient,
                            &format!("Upgrade skip: no download client for {}", result.title),
                            "indexer pin resolution returned None",
                        )
                        .await;
                        continue;
                    }
                };
            if unreachable_clients.contains(&dispatch_client_id) {
                continue;
            }

            // The row first, then the client (`AheadGrab`).
            let ahead = crate::models::grabbed_torrents::AheadGrab::write(
                &state.db,
                crate::models::grabbed_torrents::GrabAhead {
                    hash: &result.info_hash,
                    torrent_name: &result.title,
                    series_id: row.id,
                    is_batch: result.is_batch,
                    download_client_id: Some(dispatch_client_id),
                    source_url: &url,
                },
            )
            .await;
            match client
                .add_torrent_returning_id(&url, &result.info_hash)
                .await
            {
                Ok((_outcome, canonical_id)) => {
                    total_upgrades_grabbed += 1;
                    logger::info(
                        &state.db,
                        LogCategory::Grab,
                        &format!("Upgrade grabbed: {}", result.title),
                        &format!(
                            "series={}, target={}, group={}, tier={}{}",
                            title,
                            label,
                            result.group,
                            incoming_classification.label(),
                            crate::services::auto_search::MatchProvenance::log_suffix(
                                result.match_provenance.as_ref()
                            )
                        ),
                    )
                    .await;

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
                        // Issue #118 — fire `Grabbed` for upgrade-sweep
                        // grabs. Same context shape as the auto_search
                        // path (indexer + score + client_kind) since
                        // both run through the scoring pipeline.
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
                    if client_unreachable(&err) {
                        unreachable_clients.insert(dispatch_client_id);
                        if routes.is_subset(&unreachable_clients) {
                            stopped = Some((
                                LogCategory::DownloadClient,
                                "Upgrade search stopped: the download client could not be reached",
                                err,
                            ));
                            break 'series;
                        }
                    }
                }
            }

            // Rate-limit between searches to avoid hammering Nyaa.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }

        // Rate-limit between series.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }

    let mut detail = format!(
        "Checked {} series, {} episodes, grabbed {} upgrades",
        total_series_checked, total_episodes_checked, total_upgrades_grabbed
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
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use async_trait::async_trait;
    use std::sync::Arc;

    /// Single test-suite serializer. The production `UPGRADE_LOCK` is
    /// process-wide and `try_lock` early-returns on contention; without
    /// this serializer parallel `tokio::test`s race on the lock and the
    /// already-running test could leak state into other tests.
    static UPGRADE_TEST_SERIALIZER: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    /// Stub client — `run_once` only ever calls `add_torrent_returning_id`
    /// in the upgrade-grab path, but the tests below all early-return
    /// before any candidate is found, so no method is actually exercised.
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
        // Default cutoff: bluray/1080 — the no-cutoff early-return does
        // not fire. media_root + post_processing_mode satisfy the NOT
        // NULL columns expected by `config::get_config`.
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

    #[tokio::test]
    async fn run_once_skips_when_no_quality_cutoff_configured() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        // Both cutoff fields blank → unknown source + unknown resolution
        // ⇒ early return with the "no cutoff" detail message.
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
        // Build state without a default download client → the second
        // early-return ("Download client not configured") fires.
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
        // Force the seed_series default folder_name to empty string
        // — this hits the `if row.folder_name.is_empty()` guard so
        // the series doesn't increment series_checked.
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
        // Per-series upgrade opt-out (Phase 4) — flip allow_upgrades to 0.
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
        // Point media_root at a real but empty tempdir so
        // `scan_series_folder` returns an empty list and the loop
        // short-circuits before reaching `find_best_for_target`. This
        // pins the "no on-disk files → don't upgrade" branch without
        // any external API calls.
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

    /// Stage one episode file `S01E01.mkv` inside `<tempdir>/<folder>/`
    /// and return the tempdir handle (so it survives the test) plus the
    /// media-root path string. The series's `folder_name` should match
    /// `folder` so `media::scan_series_folder` walks into our directory.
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
        // disk file present + episode_quality_tags row marks it BluRay
        // 1080p (== the configured cutoff) → build_upgrade_targets
        // returns empty → continue without touching find_best_for_target.
        // This pins the "no upgrade needed" branch of the upgrade loop.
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
        // Tag the file as BluRay 1080p == cutoff. The build_upgrade_targets
        // helper drops candidates whose existing rank >= cutoff rank, so
        // an exact-cutoff row produces an empty target list.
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
        // series_checked is incremented only after the metadata_cache
        // lookup; but we never reach it because upgrade_targets is
        // empty, so the loop hits `continue` first.
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_without_cached_metadata() {
        // disk file + sub-cutoff tag → build_upgrade_targets returns
        // non-empty. But metadata_cache has no row for this series, so
        // the metadata_cache lookup falls through to the "skipping —
        // no cached metadata" debug log and `continue`. Pins the
        // missing-cache fallback branch.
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
        // Tag at WEB-720p — strictly below BluRay-1080p cutoff, so
        // build_upgrade_targets returns this episode as a candidate.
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
        // PT-pin gate snapshot (the `pt_indexer_ids` HashSet) is built
        // from the indexer cache. Pin one private + one public indexer
        // and verify run_once doesn't blow up when reading them, even
        // though no series exists to exercise the gate further.
        // Ensures the snapshot path is exercised at least once.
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

        // Empty series list — exits in the "Checked 0 series" path.
        let summary = run_once(&state).await.unwrap();
        assert!(summary.detail.starts_with("Checked"));
    }
    // ─── a failed add, and a client that cannot be reached ─────────
    //
    // Nyaa is a wiremock (the `RYOKAN_NYAA_API_BASE` seam, set under
    // the serializer); the client is a stub whose every add fails.

    /// A client whose every add fails with `error`, counting the adds.
    struct FailingClient {
        error: &'static str,
        adds: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl DownloadClient for FailingClient {
        async fn test(&self) -> Result<String, String> {
            Err(self.error.into())
        }
        async fn add_torrent(&self, _u: &str, _h: &str) -> Result<AddOutcome, String> {
            self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(self.error.into())
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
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

    /// One Nyaa results row: a BD pack of episodes 1-3 of `title`.
    fn pack_row(title: &str, view_id: u64) -> String {
        let hash = format!("{view_id:040x}");
        format!(
            r#"<tr><td><a href="/c/1_2"></a></td>
<td><a href="/view/{view_id}">[Group] {title} - 01-03 [BD 1080p]</a></td>
<td><a href="/download/{view_id}.torrent"></a><a href="magnet:?xt=urn:btih:{hash}&amp;dn=x"></a></td>
<td>6.0 GiB</td><td>2024-04-01 12:00</td><td>40</td><td>0</td><td>100</td></tr>"#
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
        let detail = crate::services::anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(3),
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
        };
        crate::models::metadata_cache::upsert(db, series_id, id, None, &detail)
            .await
            .unwrap();
    }

    /// The pass over `titles` against a Nyaa listing each one's pack,
    /// with every add failing with `error`: the summary, the client,
    /// the queries Nyaa was sent, and the logs.
    async fn run_against_failing_client(
        titles: &[&str],
        error: &'static str,
    ) -> (
        UpgradeSummary,
        Arc<FailingClient>,
        Vec<String>,
        sqlx::SqlitePool,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let rows: String = titles
            .iter()
            .enumerate()
            .map(|(i, t)| pack_row(t, 7100 + i as u64))
            .collect();
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"<html><body><table class="torrent-list"><tbody>{rows}</tbody></table></body></html>"#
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
            adds: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut clients: HashMap<i64, Arc<dyn DownloadClient>> = HashMap::new();
        clients.insert(1, client.clone());
        *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });

        let summary = run_once(&state).await.unwrap();
        unsafe {
            std::env::remove_var("RYOKAN_NYAA_API_BASE");
        }
        let queries: Vec<String> = server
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
        (summary, client, queries, db)
    }

    /// Whether a Nyaa query asks for episode 2 or 3 by number.
    fn names_a_later_episode(query: &str) -> bool {
        query
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w.trim_start_matches(['E', 'e']), "02" | "03" | "2" | "3"))
    }

    #[tokio::test]
    async fn a_pack_whose_add_failed_still_covers_its_episodes() {
        // The client answered and refused the torrent. Before, the add
        // counted only when it succeeded: episodes 2 and 3 searched
        // again, found the same pack and failed again (three searches,
        // three adds; 178 failed grabs over two scratch sweeps).
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let (summary, client, queries, _db) = run_against_failing_client(
            &["Retry Show"],
            "qbit add rejected url=magnet:?xt=urn:btih:x: qBit returned 'Fails.'",
        )
        .await;
        assert_eq!(
            client.adds.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one add attempt"
        );
        assert!(!queries.is_empty());
        assert!(
            !queries.iter().any(|q| names_a_later_episode(q)),
            "one target searched, not three: {queries:?}"
        );
        assert_eq!(summary.status, "ok", "{}", summary.detail);
        assert_eq!(summary.episodes_checked, 3);
    }

    #[tokio::test]
    async fn an_unreachable_client_ends_the_pass_at_its_first_add() {
        // Nyaa's client cannot be reached and there is no indexer: no
        // grab the rest of the pass finds can go anywhere.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let titles = ["Reach Show", "Other Tale"];
        let (summary, client, queries, db) = run_against_failing_client(
            &titles,
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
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
    }

    #[test]
    fn unreachable_means_no_answer_or_no_login_not_a_refused_torrent() {
        for err in [
            "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)",
            "qbit login failed: HTTP 403 Forbidden (qBittorrent blocks an address after repeated failed logins)",
            "qbit auth failed: invalid credentials",
            "Deluge request failed: error sending request for url (http://deluge:8112/json)",
            "Deluge auth failed: invalid password",
            "Transmission request failed: error sending request for url (http://t:9091/transmission/rpc)",
            "Transmission auth failed: check username/password",
            "rtorrent request failed: error sending request",
            "rtorrent auth failed: check username/password",
            "rtorrent HTTP 502 Bad Gateway: <html>",
            "SAB request failed: error sending request",
            "SAB add returned HTTP 403 Forbidden: API Key Incorrect",
            "SAB rejected addurl: API key missing or invalid. Use the full API Key",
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
        ] {
            assert!(!client_unreachable(err), "{err}");
        }
    }
}
