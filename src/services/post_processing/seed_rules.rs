//! Seed rules that did not reach the client at the grab.
//!
//! An indexer's seed ratio and time are per-torrent limits, set by hash
//! on a download the client has. A release listed without an info-hash
//! has none until post-processing finds its download ([`super::hashless`]),
//! and a client still fetching a slow link has no torrent to set them on.
//! `grabbed_torrents.seed_rules_owed` marks such a grab (every grab, until
//! its client has the rules), and every pass gives the client the rules
//! of those it lists.
//!
//! Until then the torrent runs on the client's own limits, so one it
//! already stopped is started again (unless its files are gone), and the
//! finished-seed sweep leaves an owed grab's torrent alone
//! ([`super::client_cleanup`]).

use std::collections::HashMap;
use std::time::Duration;

use crate::AppState;
use crate::models::grabbed_torrents;
use crate::models::log::LogCategory;
use crate::services::download_client::{
    DownloadClient, DownloadItem, SeedRules, indexer_seed_rules,
};
use crate::services::logger;

/// Give every client the seed rules it is still owed.
pub(super) async fn deliver_owed(state: &AppState) {
    let owed = match grabbed_torrents::list_seed_rules_owed(&state.db).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "could not read which seed rules are owed");
            return;
        }
    };
    // Each client is listed once; `None` is one that did not answer.
    let mut listings: HashMap<i64, Option<HashMap<String, DownloadItem>>> = HashMap::new();
    for grab in &owed {
        let (name, rules) = match indexer_seed_rules(&state.db, grab.indexer_id).await {
            Ok(Some(found)) => found,
            // The indexer or its rules are gone since the grab.
            Ok(None) => {
                settle(state, grab.id).await;
                continue;
            }
            Err(_) => continue,
        };
        let Some((client_id, client)) = state
            .resolve_grab_client_with_id(grab.download_client_id, &grab.hash)
            .await
        else {
            continue;
        };
        // Written ahead of a send that never got to ask the client.
        if !client.takes_seed_rules() {
            settle(state, grab.id).await;
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = listings.entry(client_id) {
            slot.insert(client.list_scoped().await.ok().map(|items| {
                items
                    .into_iter()
                    .map(|item| (item.hash.to_lowercase(), item))
                    .collect()
            }));
        }
        let Some(listed) = &listings[&client_id] else {
            continue;
        };
        let Some(item) = listed.get(&grab.hash.to_lowercase()) else {
            // A pending one may still be on its way into the client.
            if grab.state != "pending" {
                settle(state, grab.id).await;
            }
            continue;
        };
        let start = item.seeding_done && !files_taken(state, grab.id).await;
        match give(&*client, item, rules, start).await {
            Ok(()) => {
                settle(state, grab.id).await;
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!("Set {name}'s seed rules on '{}'", grab.torrent_name),
                    &format!(
                        "hash={} ratio={:?} minutes={:?}{}",
                        grab.hash,
                        rules.ratio,
                        rules.time_minutes,
                        match (item.seeding_done, start) {
                            (true, true) =>
                                "; the client had stopped it at its own limit, so it was started again",
                            (true, false) =>
                                "; the client had stopped it at its own limit, and it stays stopped because its files were moved out",
                            _ => "",
                        }
                    ),
                )
                .await;
            }
            Err(e) => {
                if logger::first_in_window(
                    &format!("seed-rules-owed:{}:{}", grab.id, grab.grabbed_at),
                    Duration::from_secs(6 * 3600),
                ) {
                    logger::warn(
                        &state.db,
                        LogCategory::Grab,
                        &format!("Could not set {name}'s seed rules on '{}'", grab.torrent_name),
                        &format!(
                            "Tried again every minute. Until then the client's own limits apply. hash={}: {e}",
                            grab.hash
                        ),
                    )
                    .await;
                }
            }
        }
    }
}

/// The rules, and with `start` a torrent the client stopped at its own
/// limit goes on. One a person paused short of every limit is not started
/// (`seeding_done` is false for it).
async fn give(
    client: &dyn DownloadClient,
    item: &DownloadItem,
    rules: SeedRules,
    start: bool,
) -> Result<(), String> {
    client.set_seed_rules(&item.hash, rules).await?;
    if start {
        client.resume(&item.hash).await?;
        // Transmission drops the ratio limit of a torrent that is started
        // past it, and it would seed for good.
        client.set_seed_rules(&item.hash, rules).await?;
    }
    Ok(())
}

/// Whether a file the import took is no longer in the download folder, as
/// after a move-mode import, a partial one included. Started again, the
/// torrent would offer its tracker files it doesn't have.
async fn files_taken(state: &AppState, grab_id: i64) -> bool {
    let sources = grabbed_torrents::get_imported_source_paths(&state.db, grab_id).await;
    tokio::task::spawn_blocking(move || sources.iter().any(|p| !std::path::Path::new(p).exists()))
        .await
        .unwrap_or(true)
}

async fn settle(state: &AppState, grab_id: i64) {
    if let Err(e) = grabbed_torrents::clear_seed_rules_owed(&state.db, grab_id).await {
        tracing::warn!(grab_id, error = %e, "could not record that seed rules were set");
    }
}
