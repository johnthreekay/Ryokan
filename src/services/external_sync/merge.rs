//! Merge: the library writes for each list entry, on the AniList-detail and
//! the Jikan-fallback paths, plus the per-account stamps (synced-from
//! account, user score, custom lists) every merge refreshes.

use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::models::external_accounts::{self, ImportPreferences};
use crate::models::monitoring::MonitorMode;
use crate::models::series;
use crate::models::{metadata_cache, series_custom_lists, series_genres};
use crate::services::{anilist, jikan, monitoring as monitoring_service};

use super::normalize::{import_status, monitor_mode_for};
use super::types::{MergeAction, MergeOutcome, NewArtworkSpec, SyncEntry};

/// Merges entries with a positive AniList id into the library.
/// `detail_map` must hold every id the merge would create; series already
/// in the library only take the monitor mode. Sentinel ids (`<= 0`) are
/// counted as `deferred_jikan` and left to [`merge_jikan_fallback_entries`].
///
/// Unlike an interactive add, no classify scan or per-series hydration task
/// is started; artwork is cached by the pass's one background task.
pub async fn merge_into_library(
    db: &SqlitePool,
    entries: &[SyncEntry],
    detail_map: &HashMap<i64, anilist::AnimeDetail>,
    prefs: &ImportPreferences,
    account_id: Option<i64>,
) -> MergeOutcome {
    let mut outcome = MergeOutcome::default();
    // Sonarr's "Rejected due to list exclusion".
    let exclusions = crate::models::sync_exclusions::load_set(db).await;

    for entry in entries {
        if entry.anilist_id <= 0 {
            outcome.deferred_jikan += 1;
            continue;
        }
        // An excluded series the user added back by hand keeps syncing. The
        // MAL id comes from the detail: a series excluded as a MAL-fallback
        // row was stored by its MAL id only.
        let mal_id = detail_map.get(&entry.anilist_id).and_then(|d| d.id_mal);
        if exclusions.contains(entry.anilist_id, mal_id)
            && !matches!(
                series::get_by_anilist_id(db, entry.anilist_id).await,
                Ok(Some(_))
            )
        {
            outcome.excluded += 1;
            continue;
        }
        let target_mode = monitor_mode_for(entry.status, prefs.skip_already_watched);
        match merge_one_anilist_entry(db, entry, target_mode, detail_map, prefs, account_id).await {
            Ok(MergeAction::Created(spec)) => {
                outcome.created += 1;
                outcome.new_artwork.push(spec);
            }
            Ok(MergeAction::MonitorUpdated) => outcome.monitor_mode_updated += 1,
            Ok(MergeAction::Unchanged) => outcome.unchanged += 1,
            Ok(MergeAction::SkippedByPreference) => outcome.skipped_by_preference += 1,
            Ok(MergeAction::Hidden) => outcome.hidden += 1,
            Ok(MergeAction::PinnedManually) => outcome.pinned_manually += 1,
            Err(msg) => outcome.failed.push((entry.anilist_id, msg)),
        }
    }
    outcome
}

/// Best effort: a missing marker only keeps the series out of removal
/// detection, the safe direction. `None` (tests) skips the stamp.
async fn stamp_synced_from_if_set(db: &SqlitePool, series_id: i64, account_id: Option<i64>) {
    if let Some(aid) = account_id
        && let Err(e) = series::stamp_synced_from(db, series_id, aid).await
    {
        tracing::warn!("series::stamp_synced_from failed for series_id={series_id}: {e}");
    }
}

/// Writes the user's score, best effort. A score of 0 means unrated and is
/// stored as `NULL`.
async fn stamp_user_score_if_set(
    db: &SqlitePool,
    series_id: i64,
    score: f64,
    account_id: Option<i64>,
) {
    if account_id.is_none() {
        return;
    }
    let normalized = if score > 0.0 { Some(score) } else { None };
    if let Err(e) = series::update_user_score(db, series_id, normalized).await {
        tracing::warn!("series::update_user_score failed for series_id={series_id}: {e}");
    }
}

/// Replaces the series' AniList custom-list memberships, best effort. Only
/// AniList has custom lists; for another provider this is a no-op, so it
/// never clears AniList's rows. Replaced whole because each entry carries
/// its full membership, and a list the user took it out of must go.
async fn stamp_custom_lists_if_set(
    db: &SqlitePool,
    series_id: i64,
    provider: &str,
    custom_lists: &[String],
    account_id: Option<i64>,
) {
    if account_id.is_none() {
        return;
    }
    if provider != external_accounts::PROVIDER_ANILIST {
        return;
    }
    if let Err(e) =
        series_custom_lists::replace_for_series(db, series_id, provider, custom_lists).await
    {
        tracing::warn!(
            "series_custom_lists::replace_for_series failed for series_id={series_id}: {e}"
        );
    }
}

/// Merges the sentinel-id entries `merge_into_library` deferred (MAL ids
/// anibridge couldn't map) from Jikan-shaped MAL data, under
/// `series.anilist_id = -mal_id`. One at a time, since the MAL provider is
/// rate-limited; a failed entry doesn't stop the rest.
pub async fn merge_jikan_fallback_entries(
    db: &SqlitePool,
    entries: &[SyncEntry],
    prefs: &ImportPreferences,
    account_id: Option<i64>,
) -> MergeOutcome {
    let mut outcome = MergeOutcome::default();
    let exclusions = crate::models::sync_exclusions::load_set(db).await;
    for entry in entries.iter().filter(|e| e.anilist_id < 0) {
        let mal_id = -entry.anilist_id;
        if exclusions.contains(entry.anilist_id, Some(mal_id))
            && !matches!(series::get_by_mal_id(db, mal_id).await, Ok(Some(_)))
        {
            outcome.excluded += 1;
            continue;
        }
        let target_mode = monitor_mode_for(entry.status, prefs.skip_already_watched);
        match merge_one_jikan_entry(db, entry, mal_id, target_mode, prefs, account_id).await {
            Ok(MergeAction::Created(spec)) => {
                outcome.created += 1;
                outcome.new_artwork.push(spec);
            }
            Ok(MergeAction::MonitorUpdated) => outcome.monitor_mode_updated += 1,
            Ok(MergeAction::Unchanged) => outcome.unchanged += 1,
            Ok(MergeAction::SkippedByPreference) => outcome.skipped_by_preference += 1,
            Ok(MergeAction::Hidden) => outcome.hidden += 1,
            Ok(MergeAction::PinnedManually) => outcome.pinned_manually += 1,
            Err(msg) => outcome.failed.push((entry.anilist_id, msg)),
        }
    }
    outcome
}

async fn merge_one_jikan_entry(
    db: &SqlitePool,
    entry: &SyncEntry,
    mal_id: i64,
    target_mode: MonitorMode,
    prefs: &ImportPreferences,
    account_id: Option<i64>,
) -> Result<MergeAction, String> {
    // The row may be under the sentinel or, once promoted to a real
    // AniList id, found by MAL id. A MAL entry AniList split in several is
    // several rows, and the status applies to each.
    let existing = existing_rows(db, entry.anilist_id, Some(mal_id)).await?;
    if !existing.is_empty() {
        return update_existing_rows(db, entry, &existing, target_mode, account_id).await;
    }

    // New series → only create if the user wants this status imported.
    if !import_status(entry.status, prefs) {
        return Ok(MergeAction::SkippedByPreference);
    }

    let detail = jikan::get_anime_detail_cached(mal_id)
        .await
        .map_err(|e| format!("Jikan detail fetch failed for mal_id {mal_id}: {e}"))?;

    let primary_title = if !detail.title_english.trim().is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    let (series_id, _created) = series::upsert(
        db,
        series::SeriesCore {
            // The sentinel keeps every AniList call site (`id > 0`) off it.
            anilist_id: entry.anilist_id,
            mal_id: detail.id_mal.or(Some(mal_id)),
            title: primary_title,
            title_romaji: &detail.title_romaji,
            title_english: &detail.title_english,
            title_native: &detail.title_native,
            cover_url: &detail.cover_url,
            format: &detail.format,
            status: &detail.status,
            episodes: detail.episodes,
            season_year: detail.season_year,
            end_year: detail.end_year,
        },
    )
    .await
    .map_err(|e| format!("series upsert failed: {e}"))?;

    if let Err(e) = metadata_cache::upsert(
        db,
        series_id,
        entry.anilist_id,
        detail.id_mal.or(Some(mal_id)),
        &detail,
    )
    .await
    {
        tracing::warn!(
            "metadata_cache::upsert failed for series_id={series_id} during Jikan sync: {e}"
        );
    }

    if let Err(e) = series_genres::replace_for_series(db, series_id, &detail.genres).await {
        tracing::warn!(
            "series_genres::replace_for_series failed for series_id={series_id} during Jikan sync: {e}"
        );
    }

    stamp_synced_from_if_set(db, series_id, account_id).await;
    stamp_user_score_if_set(db, series_id, entry.score, account_id).await;
    stamp_custom_lists_if_set(
        db,
        series_id,
        &entry.provider,
        &entry.custom_lists,
        account_id,
    )
    .await;
    monitoring_service::apply_monitor_mode(db, series_id, target_mode).await?;
    Ok(MergeAction::Created(NewArtworkSpec {
        series_id,
        cover_url: detail.cover_url.clone(),
        banner_url: detail.banner_url.clone(),
    }))
}

/// The library rows a list entry updates: the row of its AniList id
/// (the negated sentinel for a MAL-only entry), plus, for an entry from
/// a MAL list, every row of its MAL entry.
async fn existing_rows(
    db: &SqlitePool,
    anilist_id: i64,
    mal_id: Option<i64>,
) -> Result<Vec<series::Series>, String> {
    let mut rows: Vec<series::Series> = series::get_by_anilist_id(db, anilist_id)
        .await
        .map_err(|e| format!("series lookup failed: {e}"))?
        .into_iter()
        .collect();
    if let Some(mal_id) = mal_id {
        for row in series::get_all_by_mal_id(db, mal_id)
            .await
            .map_err(|e| format!("series mal lookup failed: {e}"))?
        {
            if !rows.iter().any(|r| r.id == row.id) {
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

/// Applies a list entry to rows already in the library. The monitor mode
/// follows the list whatever the import preferences say, so a show the user
/// dropped stops grabbing even with Dropped imports off. A row pinned in the
/// UI keeps its mode until "Sync from AL/MAL" clears the pin. Reported as
/// one action: updated if any row changed, else pinned if any is pinned.
async fn update_existing_rows(
    db: &SqlitePool,
    entry: &SyncEntry,
    rows: &[series::Series],
    target_mode: MonitorMode,
    account_id: Option<i64>,
) -> Result<MergeAction, String> {
    let mut action = MergeAction::Unchanged;
    for row in rows {
        stamp_synced_from_if_set(db, row.id, account_id).await;
        stamp_user_score_if_set(db, row.id, entry.score, account_id).await;
        stamp_custom_lists_if_set(db, row.id, &entry.provider, &entry.custom_lists, account_id)
            .await;
        if row.monitor_mode_manual_override {
            if matches!(action, MergeAction::Unchanged) {
                action = MergeAction::PinnedManually;
            }
            continue;
        }
        if row.monitor_mode != target_mode.as_str() {
            monitoring_service::apply_monitor_mode(db, row.id, target_mode).await?;
            action = MergeAction::MonitorUpdated;
        }
    }
    Ok(action)
}

async fn merge_one_anilist_entry(
    db: &SqlitePool,
    entry: &SyncEntry,
    target_mode: MonitorMode,
    detail_map: &HashMap<i64, anilist::AnimeDetail>,
    prefs: &ImportPreferences,
    account_id: Option<i64>,
) -> Result<MergeAction, String> {
    // AniList splits some MAL entries in two and anibridge maps the MAL id
    // to one of them: every row of the MAL entry takes the status, and none
    // is created beside them.
    let mal_entry =
        (entry.provider == external_accounts::PROVIDER_MAL).then_some(entry.provider_media_id);
    let existing = existing_rows(db, entry.anilist_id, mal_entry).await?;
    if !existing.is_empty() {
        return update_existing_rows(db, entry, &existing, target_mode, account_id).await;
    }
    // Hidden from the status lists: enough to say it isn't removed, not to
    // add it.
    if entry.hidden {
        return Ok(MergeAction::Hidden);
    }

    // New series → only create if the user wants this status imported.
    if !import_status(entry.status, prefs) {
        return Ok(MergeAction::SkippedByPreference);
    }

    let detail = detail_map.get(&entry.anilist_id).ok_or_else(|| {
        // Usually an entry AniList deleted or merged that the list still holds.
        "no AniList detail returned for this id (deleted upstream?)".to_string()
    })?;

    let primary_title = if !detail.title_english.trim().is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    let (series_id, _created) = crate::services::library_add::upsert_series(
        db,
        series::SeriesCore {
            anilist_id: entry.anilist_id,
            mal_id: detail.id_mal,
            title: primary_title,
            title_romaji: &detail.title_romaji,
            title_english: &detail.title_english,
            title_native: &detail.title_native,
            cover_url: &detail.cover_url,
            format: &detail.format,
            status: &detail.status,
            episodes: detail.episodes,
            season_year: detail.season_year,
            end_year: detail.end_year,
        },
    )
    .await
    .map_err(|e| format!("series upsert failed: {e}"))?;

    // Cached now so the series page has full metadata before the next
    // metadata sweep.
    if let Err(e) =
        metadata_cache::upsert(db, series_id, entry.anilist_id, detail.id_mal, detail).await
    {
        tracing::warn!("metadata_cache::upsert failed for series_id={series_id} during sync: {e}");
    }

    if let Err(e) = series_genres::replace_for_series(db, series_id, &detail.genres).await {
        tracing::warn!(
            "series_genres::replace_for_series failed for series_id={series_id} during AL sync: {e}"
        );
    }

    stamp_synced_from_if_set(db, series_id, account_id).await;
    stamp_user_score_if_set(db, series_id, entry.score, account_id).await;
    stamp_custom_lists_if_set(
        db,
        series_id,
        &entry.provider,
        &entry.custom_lists,
        account_id,
    )
    .await;
    monitoring_service::apply_monitor_mode(db, series_id, target_mode).await?;
    Ok(MergeAction::Created(NewArtworkSpec {
        series_id,
        cover_url: detail.cover_url.clone(),
        banner_url: detail.banner_url.clone(),
    }))
}
