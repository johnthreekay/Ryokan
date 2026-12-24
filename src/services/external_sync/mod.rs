//! Watch-list sync: pulls the linked AniList or MyAnimeList list into the
//! library every `external_sync_interval_minutes` (15 minutes to 7 days).
//! One linked account at a time; nothing happens with none linked.
//!
//! - Each pass is a delta (entries updated since `list_last_synced_at`),
//!   except the first, a manual "Sync now", and a weekly full resync that
//!   catches provider-side drift. Removal detection runs on full passes only.
//! - An entry that failed is tried again by the next deltas
//!   ([`FailedEntries`]), though the cursor has moved past it.
//! - Monitor mode follows the list's status for series already in the
//!   library, whatever the import preferences say. Series added by hand
//!   (`synced_from_external_account_id IS NULL`) are never touched by
//!   removal detection.
//! - An AniList entry hidden from the status lists counts as on the list, but
//!   never adds a series.
//! - MAL entries resolve to AniList ids through anibridge; misses are added
//!   from Jikan-shaped MAL data under the `-mal_id` sentinel.
//! - New series get their artwork cached and one media server refresh, in a
//!   single background task per pass.

use std::collections::HashMap;
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::external_accounts::{self, ImportPreferences};
use crate::models::log::LogCategory;
use crate::services::{anibridge, anilist, artwork, logger, mal};

pub mod cursor;
pub mod merge;
pub mod normalize;
pub mod removals;
pub mod types;

#[cfg(test)]
mod tests;

pub use cursor::{
    FULL_RESYNC_INTERVAL_SECS, FailedEntries, drop_entries_before_cursor, should_full_resync,
};
pub use merge::{merge_into_library, merge_jikan_fallback_entries};
pub use normalize::{
    entries_from_anilist, entries_from_mal, import_status, monitor_mode_for,
    resolve_mal_anilist_ids,
};
pub use removals::detect_removals;
pub use types::{MergeOutcome, NewArtworkSpec, NormalizedStatus, RemovalReport, SyncEntry};

/// One sync pass at a time. The supervised tick awaits it (a manual sync in
/// flight must not push the loop into backoff); "Sync now" try-locks and
/// reports "already running".
pub(crate) static EXTERNAL_SYNC_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Lets the supervised loop skip a tick, and its `scheduled_task_runs` row,
/// when no account is linked.
pub async fn has_linked_account(db: &SqlitePool) -> bool {
    matches!(external_accounts::get_current(db).await, Ok(Some(_)))
}

/// The supervised tick. Waits for [`EXTERNAL_SYNC_LOCK`] and returns a
/// one-line summary for `scheduled_task_runs.detail`.
pub async fn tick_once(state: &AppState) -> Result<String, String> {
    let _guard = EXTERNAL_SYNC_LOCK.lock().await;
    tick_once_inner(state, false).await
}

/// "Sync now": errors instead of waiting when a pass is running. Always a
/// full resync, so a series just removed from the list stops being monitored
/// now rather than at the next weekly pass.
pub async fn tick_once_or_busy(state: &AppState) -> Result<String, String> {
    let _guard = EXTERNAL_SYNC_LOCK
        .try_lock()
        .map_err(|_| "Watch-list sync is already running.".to_string())?;
    tick_once_inner(state, true).await
}

/// How many passes asked for by a monitor picker have started. A
/// caller of `sync_after_choice` notes the count when it arrives and
/// reads it again once it holds the sync lock: a higher count means a
/// pass started after it arrived, and since the lock makes passes take
/// turns, that pass has finished and read this caller's series.
static CHOICE_PASSES_STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A monitor picker's "Sync from AL/MAL" was chosen: run a full pass now so
/// the list's status applies. A delta tick would drop the unchanged entry,
/// leaving the choice to the weekly full pass.
///
/// Waits for a pass in flight (it may already be past this series), then
/// runs its own, unless one started after this call arrived: that pass has
/// already read this series. Don't replace the counter with a "someone is
/// waiting" flag: a second caller that got the lock first would return with
/// no pass run. Returns once the list is applied, so the Add New flow can
/// search afterwards. A failure is logged, not returned: the choice is saved.
pub async fn sync_after_choice(state: &AppState) {
    use std::sync::atomic::Ordering;

    if !has_linked_account(&state.db).await {
        return;
    }
    let started_before = CHOICE_PASSES_STARTED.load(Ordering::SeqCst);
    let _guard = EXTERNAL_SYNC_LOCK.lock().await;
    if CHOICE_PASSES_STARTED.load(Ordering::SeqCst) > started_before {
        return;
    }
    CHOICE_PASSES_STARTED.fetch_add(1, Ordering::SeqCst);
    if let Err(err) = tick_once_inner(state, true).await {
        logger::warn(
            &state.db,
            LogCategory::ExternalSync,
            "Watch-list sync after a monitor choice failed",
            &err,
        )
        .await;
    }
}

/// True when the error means the token is dead and only re-linking fixes it,
/// as opposed to a transient failure. Matches the sync's error prefixes: a new
/// wording goes in this list.
pub(crate) fn is_auth_rejection(err: &str) -> bool {
    const AUTH_PREFIXES: &[&str] = &[
        "AniList rejected the watch-list token",
        "MAL access token expired and no refresh token stored",
        "MAL refresh failed (re-link required)",
        "MAL rejected the token immediately after refresh",
        "re-link required",
    ];
    AUTH_PREFIXES.iter().any(|p| err.contains(p))
}

/// A pass that ran to its end: its summary line, and the entries later
/// deltas try again.
struct PassReport {
    summary: String,
    failed_entries: FailedEntries,
}

async fn tick_once_inner(state: &AppState, force_full_sync: bool) -> Result<String, String> {
    let account = external_accounts::get_current(&state.db)
        .await
        .map_err(|e| format!("read external_accounts: {e}"))?;

    let Some(account) = account else {
        return Ok("no external account linked".to_string());
    };

    // Taken before the fetch: a cursor stamped after it would skip entries
    // edited while the pass ran.
    let tick_started_at = current_unix_ts();
    let is_full_sync = force_full_sync
        || should_full_resync(
            account.list_last_synced_at,
            account.list_full_resync_at,
            tick_started_at,
        );
    let delta_cursor = if is_full_sync {
        None
    } else {
        account.list_last_synced_at
    };

    let raw = match account.provider.as_str() {
        external_accounts::PROVIDER_ANILIST => {
            sync_anilist(state, &account, delta_cursor, is_full_sync, tick_started_at).await
        }
        external_accounts::PROVIDER_MAL => {
            sync_mal(
                state,
                account.clone(),
                delta_cursor,
                is_full_sync,
                tick_started_at,
            )
            .await
        }
        other => {
            return Err(format!("unknown external_accounts.provider: {other}"));
        }
    };

    let PassReport {
        summary,
        failed_entries,
    } = match raw {
        Ok(report) => report,
        Err(e) => {
            // A dead token sets the sticky flag behind Settings' "Re-link
            // required" banner. Transient failures leave it alone.
            if is_auth_rejection(&e) {
                // Read before the write: the notification fires only on the
                // false-to-true transition, not on every failed tick.
                let was_already_failed = account.last_sync_auth_failed;
                let write_ok = match external_accounts::update_last_sync_auth_failed(
                    &state.db, account.id, true,
                )
                .await
                {
                    Ok(()) => true,
                    Err(write_err) => {
                        tracing::warn!(
                            "failed to set last_sync_auth_failed for account_id={}: {write_err}",
                            account.id
                        );
                        false
                    }
                };
                // Skipped when the write failed: the next tick would read the
                // flag as false again and ping again. A missed ping beats a
                // ping every tick.
                if !was_already_failed && write_ok {
                    crate::services::notifications::emit_external_sync_relink_required(
                        state,
                        &account.provider,
                    );
                }
            }
            return Err(e);
        }
    };

    // Before the cursor: once that has moved, nothing else would bring a
    // failed entry back before the weekly full pass.
    let failed_entries = failed_entries.to_json();
    if failed_entries != account.sync_failed_entries {
        external_accounts::update_sync_failed_entries(&state.db, account.id, &failed_entries)
            .await?;
    }
    // Only on success: a failed pass must not advance the cursor.
    external_accounts::stamp_list_synced(&state.db, account.id, tick_started_at, is_full_sync)
        .await?;
    if account.last_sync_auth_failed
        && let Err(e) =
            external_accounts::update_last_sync_auth_failed(&state.db, account.id, false).await
    {
        tracing::warn!(
            "failed to clear last_sync_auth_failed for account_id={}: {e}",
            account.id
        );
    }

    Ok(if is_full_sync {
        format!("{summary} [full-resync]")
    } else {
        format!("{summary} [delta]")
    })
}

/// AniList entries already carry the AniList id, so no anibridge step.
async fn sync_anilist(
    state: &AppState,
    account: &external_accounts::ExternalAccount,
    delta_cursor: Option<i64>,
    is_full_sync: bool,
    now: i64,
) -> Result<PassReport, String> {
    let user_id: i64 = account.provider_user_id.parse().map_err(|e| {
        format!(
            "AL provider_user_id is not a valid integer: {} ({e})",
            account.provider_user_id
        )
    })?;

    let fetch = anilist::fetch_media_list_collection(&account.access_token, user_id).await?;
    let raw = fetch.entries;
    let raw_total = raw.len();

    // Picks up a score format the user changed on AniList after linking,
    // for the "You: X" badge.
    if let Err(e) =
        external_accounts::update_score_format(&state.db, account.id, &fetch.score_format).await
    {
        tracing::warn!(
            "update_score_format failed for account_id={}: {e}",
            account.id
        );
    }

    let prefs = ImportPreferences {
        import_watching: account.import_watching,
        import_planning: account.import_planning,
        import_paused: account.import_paused,
        import_dropped: account.import_dropped,
        import_completed: account.import_completed,
        skip_already_watched: account.skip_already_watched,
    };
    // Not filtered by import preferences: those gate only new series.
    let entries = entries_from_anilist(raw);
    let after_convert = entries.len();

    let mut failed_entries = FailedEntries::from_json(&account.sync_failed_entries);
    let listed = entries.iter().map(|e| e.provider_media_id).collect();
    let entries = drop_entries_before_cursor(entries, delta_cursor, &failed_entries, now);
    let kept = entries.len();
    let stale_dropped = after_convert - kept;

    let new_ids = ids_needing_detail_fetch(&state.db, &entries, &prefs).await;
    let detail_map = if new_ids.is_empty() {
        HashMap::new()
    } else {
        anilist::get_anime_details_batch(&new_ids)
            .await
            .map_err(|e| format!("AniList detail batch fetch failed: {e}"))?
    };

    let outcome =
        merge_into_library(&state.db, &entries, &detail_map, &prefs, Some(account.id)).await;
    failed_entries.record_pass(&listed, &entries, &outcome, now);

    // Full passes only: a delta lacks every unchanged entry, which would all
    // read as removed.
    let removal_report = if is_full_sync {
        let fetch_ids: std::collections::HashSet<i64> =
            entries.iter().map(|e| e.anilist_id).collect();
        detect_removals(
            &state.db,
            account.id,
            &fetch_ids,
            &std::collections::HashSet::new(),
        )
        .await?
    } else {
        RemovalReport::default()
    };
    let removed_count = removal_report.removed.len();

    logger::info(
        &state.db,
        LogCategory::ExternalSync,
        &format!(
            "AniList watch-list synced: {kept} kept ({stale_dropped} pre-cursor), {} created, {} monitor-mode updated, {} unchanged, {} skipped (import prefs off), {} hidden from the status lists (not added), {} excluded, {} pinned-manually, {} removed-from-list, {} failed",
            outcome.created,
            outcome.monitor_mode_updated,
            outcome.unchanged,
            outcome.skipped_by_preference,
            outcome.hidden,
            outcome.excluded,
            outcome.pinned_manually,
            removed_count,
            outcome.failed.len(),
        ),
        &format!("username={} fetched_total={raw_total}", account.username),
    )
    .await;
    log_failed_entries(&state.db, &outcome).await;
    // AniList never defers; 0 clears a count left by a MAL link.
    if let Err(e) =
        external_accounts::update_last_sync_deferred_count(&state.db, account.id, 0).await
    {
        tracing::warn!(
            "update_last_sync_deferred_count failed for account_id={}: {e}",
            account.id
        );
    }
    spawn_post_merge_bulk_pass(state, outcome.new_artwork.clone()).await;

    let summary = format!(
        "AniList: fetched {raw_total}, kept {kept}, created {}, updated {}, unchanged {}, skipped {}, hidden {}, excluded {}, pinned-manually {}, removed-from-list {}, failed {}",
        outcome.created,
        outcome.monitor_mode_updated,
        outcome.unchanged,
        outcome.skipped_by_preference,
        outcome.hidden,
        outcome.excluded,
        outcome.pinned_manually,
        removed_count,
        outcome.failed.len(),
    );
    Ok(PassReport {
        summary,
        failed_entries,
    })
}

/// The AniList ids the merge would create, which need a detail fetch first:
/// not in the library, allowed by the import preferences and not hidden.
async fn ids_needing_detail_fetch(
    db: &SqlitePool,
    entries: &[SyncEntry],
    prefs: &ImportPreferences,
) -> Vec<i64> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.anilist_id <= 0 || entry.hidden {
            continue;
        }
        if !import_status(entry.status, prefs) {
            continue;
        }
        if matches!(
            crate::models::series::get_by_anilist_id(db, entry.anilist_id).await,
            Ok(None)
        ) {
            out.push(entry.anilist_id);
        }
    }
    out
}

/// Logs the first 10 per-entry failures; the summary line has the total.
async fn log_failed_entries(db: &SqlitePool, outcome: &MergeOutcome) {
    for (id, msg) in outcome.failed.iter().take(10) {
        logger::warn(
            db,
            LogCategory::ExternalSync,
            &format!("Watch-list merge failed for AL id {id}"),
            msg,
        )
        .await;
    }
}

/// Fetches the MAL list, resolves MAL ids to AniList through anibridge, and
/// merges; anibridge misses go through the Jikan-shaped fallback under the
/// `-mal_id` sentinel.
///
/// On a 401 the token is refreshed, saved, and the fetch retried once. A
/// second 401 means the user must re-link.
async fn sync_mal(
    state: &AppState,
    account: external_accounts::ExternalAccount,
    delta_cursor: Option<i64>,
    is_full_sync: bool,
    now: i64,
) -> Result<PassReport, String> {
    let mut access_token = account.access_token.clone();

    let entries = match mal::fetch_animelist(&access_token).await {
        Ok(entries) => entries,
        Err(mal::MalFetchError::Unauthorized) => {
            if account.refresh_token.is_empty() {
                return Err(
                    "MAL access token expired and no refresh token stored — re-link required"
                        .into(),
                );
            }
            let new_tokens = mal::refresh_access_token(&account.refresh_token)
                .await
                .map_err(|e| format!("MAL refresh failed (re-link required): {e}"))?;

            let expires_at = current_unix_ts() + new_tokens.expires_in;
            external_accounts::update_tokens(
                &state.db,
                account.id,
                &new_tokens.access_token,
                &new_tokens.refresh_token,
                Some(expires_at),
            )
            .await
            .map_err(|e| format!("persist refreshed MAL tokens: {e}"))?;

            logger::info(
                &state.db,
                LogCategory::ExternalSync,
                "MAL access token refreshed",
                &format!("account_id={} expires_at={}", account.id, expires_at),
            )
            .await;
            access_token = new_tokens.access_token;

            // A 401 right after a refresh: the app or the grant was revoked.
            mal::fetch_animelist(&access_token)
                .await
                .map_err(|e| match e {
                    mal::MalFetchError::Unauthorized => {
                        "MAL rejected the token immediately after refresh — re-link required".into()
                    }
                    mal::MalFetchError::Other(msg) => format!("MAL fetch failed: {msg}"),
                })?
        }
        Err(mal::MalFetchError::Other(msg)) => return Err(format!("MAL fetch failed: {msg}")),
    };
    merge_mal_list(state, account, entries, delta_cursor, is_full_sync, now).await
}

/// `sync_mal` from the fetched list on.
async fn merge_mal_list(
    state: &AppState,
    account: external_accounts::ExternalAccount,
    entries: Vec<mal::MalAnimeListEntry>,
    delta_cursor: Option<i64>,
    is_full_sync: bool,
    now: i64,
) -> Result<PassReport, String> {
    let raw_total = entries.len();
    let prefs = ImportPreferences {
        import_watching: account.import_watching,
        import_planning: account.import_planning,
        import_paused: account.import_paused,
        import_dropped: account.import_dropped,
        import_completed: account.import_completed,
        skip_already_watched: account.skip_already_watched,
    };
    // Not filtered by import preferences: those gate only new series.
    let normalized = entries_from_mal(entries);
    let after_convert = normalized.len();

    // Before resolution and detail fetches, so an unchanged list costs no
    // further requests.
    let mut failed_entries = FailedEntries::from_json(&account.sync_failed_entries);
    let listed = normalized.iter().map(|e| e.provider_media_id).collect();
    let normalized = drop_entries_before_cursor(normalized, delta_cursor, &failed_entries, now);
    let kept = normalized.len();
    let stale_dropped = after_convert - kept;

    // Misses keep the `-mal_id` sentinel for the Jikan pass below.
    let _ = anibridge::ensure_loaded().await;
    let resolved = resolve_mal_anilist_ids(normalized).await;

    let new_ids = ids_needing_detail_fetch(&state.db, &resolved, &prefs).await;
    let detail_map = if new_ids.is_empty() {
        HashMap::new()
    } else {
        anilist::get_anime_details_batch(&new_ids)
            .await
            .map_err(|e| format!("AniList detail batch fetch failed: {e}"))?
    };

    let al_outcome =
        merge_into_library(&state.db, &resolved, &detail_map, &prefs, Some(account.id)).await;

    // Whatever is still `deferred_jikan` after this pass is unmapped.
    let jikan_outcome =
        merge_jikan_fallback_entries(&state.db, &resolved, &prefs, Some(account.id)).await;
    let outcome = al_outcome.merge_pass(jikan_outcome);
    failed_entries.record_pass(&listed, &resolved, &outcome, now);

    // Full passes only, as for AniList. `fetch_ids` holds resolved and
    // sentinel ids alike, since both land in `series.anilist_id`.
    let removal_report = if is_full_sync {
        let fetch_ids: std::collections::HashSet<i64> =
            resolved.iter().map(|e| e.anilist_id).collect();
        let fetch_mal_ids: std::collections::HashSet<i64> =
            resolved.iter().map(|e| e.provider_media_id).collect();
        detect_removals(&state.db, account.id, &fetch_ids, &fetch_mal_ids).await?
    } else {
        RemovalReport::default()
    };
    let removed_count = removal_report.removed.len();

    logger::info(
        &state.db,
        LogCategory::ExternalSync,
        &format!(
            "MyAnimeList watch-list synced: {kept} kept ({stale_dropped} pre-cursor), {} created, {} monitor-mode updated, {} unchanged, {} skipped (import prefs off), {} excluded, {} pinned-manually, {} deferred, {} removed-from-list, {} failed",
            outcome.created,
            outcome.monitor_mode_updated,
            outcome.unchanged,
            outcome.skipped_by_preference,
            outcome.excluded,
            outcome.pinned_manually,
            outcome.deferred_jikan,
            removed_count,
            outcome.failed.len(),
        ),
        &format!("username={} fetched_total={raw_total}", account.username),
    )
    .await;
    log_failed_entries(&state.db, &outcome).await;
    // For Settings' "N series couldn't be mapped" banner.
    if let Err(e) = external_accounts::update_last_sync_deferred_count(
        &state.db,
        account.id,
        outcome.deferred_jikan as i64,
    )
    .await
    {
        tracing::warn!(
            "update_last_sync_deferred_count failed for account_id={}: {e}",
            account.id
        );
    }
    spawn_post_merge_bulk_pass(state, outcome.new_artwork.clone()).await;

    let summary = format!(
        "MyAnimeList: fetched {raw_total}, kept {kept}, created {}, updated {}, unchanged {}, skipped {}, excluded {}, pinned-manually {}, deferred {}, removed-from-list {}, failed {}",
        outcome.created,
        outcome.monitor_mode_updated,
        outcome.unchanged,
        outcome.skipped_by_preference,
        outcome.excluded,
        outcome.pinned_manually,
        outcome.deferred_jikan,
        removed_count,
        outcome.failed.len(),
    );
    Ok(PassReport {
        summary,
        failed_entries,
    })
}

/// One background task per pass for the new series (not one per series, as
/// an interactive add does): cache cover and banner art, then one media
/// server refresh. Failures are logged only, so they never hold back the
/// cursor.
async fn spawn_post_merge_bulk_pass(state: &AppState, specs: Vec<NewArtworkSpec>) {
    if specs.is_empty() {
        return;
    }
    let db = state.db.clone();
    let jellyfin = state.jellyfin.read().await.clone();
    tokio::spawn(async move {
        // Serial, so a large first import doesn't get the IP rate-limited by
        // the artwork host. Pages show the upstream URL until a copy lands.
        for spec in &specs {
            if !spec.cover_url.is_empty() {
                let _ = artwork::cache_image(
                    &db,
                    &format!("series-{}-cover", spec.series_id),
                    "series",
                    Some(spec.series_id),
                    "cover",
                    &spec.cover_url,
                )
                .await;
            }
            if !spec.banner_url.is_empty() {
                let _ = artwork::cache_image(
                    &db,
                    &format!("series-{}-banner", spec.series_id),
                    "series",
                    Some(spec.series_id),
                    "banner",
                    &spec.banner_url,
                )
                .await;
            }
        }
        if let Some(client) = jellyfin
            && let Err(e) = client.refresh_library().await
        {
            logger::warn(
                &db,
                LogCategory::Jellyfin,
                &format!("Sync-driven {} refresh failed", client.label()),
                &e,
            )
            .await;
        }
        logger::info(
            &db,
            LogCategory::ExternalSync,
            &format!(
                "Bulk-mode post-merge artwork cache complete ({} series)",
                specs.len()
            ),
            "",
        )
        .await;
    });
}

pub(crate) fn current_unix_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Seeds the supervised loop's counter, so a restart doesn't sync again
/// before the cadence is due.
pub async fn minutes_since_last_run(db: &SqlitePool) -> i64 {
    crate::models::scheduled_tasks::minutes_since_last_finished(db, "external_sync")
        .await
        .unwrap_or(10_000)
}
