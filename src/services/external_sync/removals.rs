//! Removal detection: synced series no longer on the list stop being
//! monitored.

use sqlx::SqlitePool;

use crate::models::monitoring::MonitorMode;
use crate::models::series;
use crate::services::monitoring as monitoring_service;

use super::types::RemovalReport;

/// Sets `monitor_mode = none` on series synced from this account that the
/// fetch no longer has. Run after the merge, and only on a full resync: a
/// delta lacks every unchanged entry.
///
/// `fetch_ids` are the `series.anilist_id` values the merge wrote (sentinels
/// included). `fetch_mal_ids` are a MAL list's MAL ids (empty for AniList):
/// AniList can split one MAL entry into several rows while the entry
/// resolves to only one AniList id, and every one of those rows stays.
pub async fn detect_removals(
    db: &SqlitePool,
    account_id: i64,
    fetch_ids: &std::collections::HashSet<i64>,
    fetch_mal_ids: &std::collections::HashSet<i64>,
) -> Result<RemovalReport, String> {
    let synced = series::list_synced_from(db, account_id)
        .await
        .map_err(|e| format!("list_synced_from: {e}"))?;
    let mut report = RemovalReport::default();
    let already_none = MonitorMode::None.as_str();
    for s in synced {
        if fetch_ids.contains(&s.anilist_id) || s.mal_id.is_some_and(|m| fetch_mal_ids.contains(&m))
        {
            continue;
        }
        if s.monitor_mode == already_none {
            continue;
        }
        // A pinned mode survives removal too: the user may have taken it off
        // the list and still want it grabbed.
        if s.monitor_mode_manual_override {
            continue;
        }
        monitoring_service::apply_monitor_mode(db, s.id, MonitorMode::None).await?;
        report.removed.push(s.id);
    }
    Ok(report)
}
