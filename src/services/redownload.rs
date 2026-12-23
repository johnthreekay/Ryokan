//! Search again after a download failed: Sonarr's
//! `RedownloadFailedDownloadService`.
//!
//! Only the client's own failure report (or the user's mark-as-failed)
//! counts, as in Sonarr. An import failure is not a failed download. The
//! misgrab sweep has its own gate and shares only the search.
//!
//! The failed row is the blocklist entry, so the search can't pick the same
//! release again. A release the client never got from the indexer is
//! blocklisted for that search only. [`LOOP_BREAKER`] stops a series whose
//! every grab fails.

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{
    config, grabbed_torrents, grabbed_torrents::GrabbedTorrent, metadata_cache, series,
};
use crate::services::{auto_search, logger};

/// Failures per series within [`WINDOW_HOURS`] after which the automatic
/// re-search stops: [`grabbed_torrents::count_recent_failed`] counts
/// downloads that failed together as one. The misgrab sweep has its own
/// counter.
pub const LOOP_BREAKER: i64 = 3;
pub const WINDOW_HOURS: i64 = 24;

/// `grabbed_torrents.failure_reason` for a grab the download client
/// reported as failed (error state, missing files).
pub const CLIENT_ERROR_REASON: &str = "client_error";

/// Why the re-search did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Disabled,
    LoopBreaker(i64),
}

/// The setting, then the loop breaker.
pub fn decide(enabled: bool, recent_failures: i64) -> Result<(), Skip> {
    if !enabled {
        return Err(Skip::Disabled);
    }
    if recent_failures >= LOOP_BREAKER {
        return Err(Skip::LoopBreaker(recent_failures));
    }
    Ok(())
}

/// Whether [`decide`] allows a search for a replacement after `grab`
/// failed in the download client; the log says when not. `why` is the
/// cause for the log lines ("a failed download"). The caller has already
/// failed the grab.
pub async fn may_search_again(state: &AppState, grab: &GrabbedTorrent, why: &str) -> bool {
    // Both reads fail closed: a database hiccup must not turn into an
    // unbounded run of searches.
    let enabled = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.auto_redownload_failed)
        .unwrap_or(false);
    let recent = grabbed_torrents::count_recent_failed(&state.db, grab.series_id, WINDOW_HOURS)
        .await
        .unwrap_or(LOOP_BREAKER);
    match decide(enabled, recent) {
        Ok(()) => true,
        Err(Skip::Disabled) => {
            logger::debug(
                &state.db,
                LogCategory::AutoSearch,
                &format!(
                    "Not re-searching after {} for '{}': automatic re-search is off",
                    why, grab.torrent_name
                ),
                "",
            )
            .await;
            false
        }
        Err(Skip::LoopBreaker(n)) => {
            logger::warn(
                &state.db,
                LogCategory::AutoSearch,
                &format!(
                    "Not re-searching after {} for '{}': downloads failed {} times for this series in {}h",
                    why, grab.torrent_name, n, WINDOW_HOURS
                ),
                "the series needs a look; check the download client and the configured indexers",
            )
            .await;
            false
        }
    }
}

/// Take a failed download out of the client, as Sonarr's "Remove Failed"
/// does. Torrents under seed rules stay. Failures are only logged.
pub async fn remove_failed_from_client(state: &AppState, grab: &GrabbedTorrent) {
    // The per-client switch. A grab with no stamped client takes the
    // default, on.
    let switch_on = match grab.download_client_id {
        Some(id) => crate::models::download_clients::get_by_id(&state.db, id)
            .await
            .ok()
            .flatten()
            .is_none_or(|row| row.remove_failed),
        None => true,
    };
    if !switch_on {
        logger::info(
            &state.db,
            LogCategory::DownloadClient,
            &format!(
                "Keeping failed download '{}' in the client (remove failed downloads is off for it)",
                grab.torrent_name
            ),
            &grab.hash,
        )
        .await;
        return;
    }
    let client = match state.client_to_delete_from(grab).await {
        Ok((_, client)) => client,
        Err(left) => {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!(
                    "Leaving failed download '{}' where it is: {left}",
                    grab.torrent_name
                ),
                &grab.hash,
            )
            .await;
            return;
        }
    };
    if client.protocol() != "usenet"
        && grabbed_torrents::respects_seed_rules(&state.db, &grab.hash).await
    {
        logger::info(
            &state.db,
            LogCategory::DownloadClient,
            &format!(
                "Keeping failed download '{}' in the client (respect_seed_rules)",
                grab.torrent_name
            ),
            &grab.hash,
        )
        .await;
        return;
    }
    if let Err(e) = client.delete(&grab.hash, true).await {
        logger::warn(
            &state.db,
            LogCategory::DownloadClient,
            &format!(
                "Failed to remove failed download '{}' from the client",
                grab.torrent_name
            ),
            &e,
        )
        .await;
    }
}

/// The search itself, for the failed `grabs` of one series: an episode
/// search for each grab of one episode, and for any other the series'
/// auto-search over every missing monitored episode. Shared with the
/// misgrab sweep.
///
/// Grabs that failed together go in one call. The releases a client never
/// got are blocklisted while the series is searched, and the end of one
/// search would lift that for another.
pub async fn search_replacements(state: &AppState, grabs: &[GrabbedTorrent], why: &str) {
    let Some(first) = grabs.first() else {
        return;
    };
    let Some(series_row) = series::get_by_id(&state.db, first.series_id)
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    // The library id, never the AniList id: both search entry points read
    // an id as internal first, so an AniList id would search another series.
    let series_id = series_row.id;
    let mut episodes: Vec<i32> = Vec::new();
    let mut whole_series = false;
    for grab in grabs {
        match grab.episode_numbers[..] {
            [episode] if !grab.is_batch => episodes.push(episode),
            _ => whole_series = true,
        }
    }
    episodes.sort_unstable();
    episodes.dedup();
    let grab_ids: Vec<i64> = grabs.iter().map(|grab| grab.id).collect();
    let titles: Vec<&str> = grabs.iter().map(|g| g.torrent_name.as_str()).collect();
    let what = match titles[..] {
        [title] => format!("'{title}'"),
        _ => format!("{} releases of '{}'", titles.len(), series_row.title),
    };
    let titles = titles.join("; ");
    let why = why.to_string();
    let state = state.clone();
    tokio::spawn(async move {
        for grab_id in grab_ids {
            let _ =
                grabbed_torrents::block_not_fetched(&state.db, series_id, grab_id, WINDOW_HOURS)
                    .await;
        }
        let outcome = search_again(&state, &series_row, whole_series, &episodes).await;
        let _ = grabbed_torrents::unblock_not_fetched(&state.db, Some(series_id)).await;
        match outcome {
            Ok((grabbed, skipped)) => {
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("Re-search after {why} for {what} grabbed {grabbed} release(s)"),
                    &format!("series_id={series_id} failed=[{titles}] skipped={skipped:?}"),
                )
                .await
            }
            Err(e) => {
                logger::warn(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("Re-search after {why} for {what} failed"),
                    &e,
                )
                .await
            }
        }
    });
}

/// How many releases the searches took, and why each other target got
/// none. An episode the series' search took a release for is not searched
/// again; one it leaves out (not monitored) still is.
async fn search_again(
    state: &AppState,
    series_row: &series::Series,
    whole_series: bool,
    episodes: &[i32],
) -> Result<(usize, Vec<String>), String> {
    use crate::handlers::library::search::{
        AutoSearchQuery, auto_search_series, run_replacement_search,
    };
    let mut grabbed = 0;
    let mut skipped = Vec::new();
    if whole_series {
        let report = auto_search_series(
            axum::extract::State(state.clone()),
            axum::extract::Path(series_row.id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .map_err(|(_, e)| e)?
        .0;
        grabbed += report.grabbed.len();
        skipped.extend(report.skipped);
    }
    if !episodes.is_empty() {
        let cached = metadata_cache::get_by_series_id(&state.db, series_row.id)
            .await
            .ok()
            .flatten();
        let targets = episodes
            .iter()
            .map(|&episode| match &cached {
                Some(cached) => auto_search::SearchTarget::for_episode(&cached.detail, episode),
                None => auto_search::SearchTarget::Episode(episode),
            })
            .collect();
        let report = run_replacement_search(
            state,
            series_row,
            targets,
            crate::services::nyaa::Asked::Automatically,
        )
        .await
        .map_err(|(_, e)| e)?;
        grabbed += report.grabbed.len();
        skipped.extend(report.skipped);
    }
    Ok((grabbed, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_honors_the_setting_then_the_loop_breaker() {
        assert_eq!(decide(false, 0), Err(Skip::Disabled));
        assert_eq!(decide(true, 0), Ok(()));
        assert_eq!(decide(true, LOOP_BREAKER - 1), Ok(()));
        assert_eq!(
            decide(true, LOOP_BREAKER),
            Err(Skip::LoopBreaker(LOOP_BREAKER))
        );
        assert_eq!(decide(false, LOOP_BREAKER), Err(Skip::Disabled));
    }
}
