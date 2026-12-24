//! Stamps AniList air dates into `episode_airings`: [`refresh_all`] for
//! the whole library (the 12h `airing_refresh` task), [`refresh_for_added`]
//! for series just added, so they are on the calendar at once.
//!
//! Stamp at refresh time and serve from the database, as Sonarr's
//! `Episode.AirDateUtc`: AniList allows this query about 30 a minute, which
//! per-request fetches for iCal subscribers would drain. `services::calendar`
//! is the read side.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::Row;
use sqlx::SqlitePool;
use tokio::sync::Mutex as TokioMutex;

use crate::models::episode_airings::{self, EpisodeAiring};
use crate::models::metadata_cache;
use crate::services::anilist::airing_schedules;

/// Days ahead the refresh stamps: the iCal feed's `?days` cap. Dates
/// further out are usually placeholders that move anyway.
const FORWARD_WINDOW_DAYS: i64 = 90;

/// Days back an ordinary sweep asks: enough to catch a time that moved
/// after it was stamped. Older airings are already stored and don't change.
const BACKWARD_WINDOW_DAYS: i64 = 1;

/// Days past airings are kept, and how far back the schedule is asked
/// for when there is a past to fill in. A year, since the calendar pages
/// back through months and a row is small.
const RETAIN_PAST_DAYS: i64 = 365;

/// Set once a whole-library sweep has asked for the kept year and got an
/// answer. Until then (the first sweep after a start) sweeps ask that far
/// back, filling whatever failed sweeps missed. In memory on purpose: a
/// start is rare and the wide question costs only a few more requests.
static LOOKED_BACK: AtomicBool = AtomicBool::new(false);

/// Shared by the scheduled task and the manual trigger (`try_lock`: a
/// manual run during a sweep answers "already running") so they never
/// spend the AniList budget twice.
pub static AIRING_REFRESH_LOCK: LazyLock<TokioMutex<()>> = LazyLock::new(|| TokioMutex::new(()));

/// A refresh's counts, shown on the System page's task history.
#[derive(Debug, Default, Clone)]
pub struct RefreshSummary {
    pub series_scanned: usize,
    pub airings_upserted: usize,
    pub airings_pruned: u64,
    pub al_failures: usize,
}

impl RefreshSummary {
    /// The run in words, for the Result column.
    pub fn detail(&self) -> String {
        format!(
            "{} series checked, {} air {} saved, {} removed, {} failed",
            self.series_scanned,
            self.airings_upserted,
            if self.airings_upserted == 1 {
                "date"
            } else {
                "dates"
            },
            self.airings_pruned,
            self.al_failures,
        )
    }
}

/// Refresh airings for every series with a positive AniList id. Partial
/// failures are counted, not returned. The caller holds
/// [`AIRING_REFRESH_LOCK`].
pub async fn refresh_all(db: &SqlitePool) -> Result<RefreshSummary, String> {
    let series = load_series_ids(db).await?;
    let wide = !LOOKED_BACK.load(Ordering::Relaxed);
    let summary = refresh_inner(db, &series, back_window(wide)).await?;
    if wide && summary.al_failures == 0 {
        LOOKED_BACK.store(true, Ordering::Relaxed);
    }
    Ok(summary)
}

/// The stretches one refresh asks AniList for, as exclusive bounds. The
/// first is the usual window; any further past comes in slices of the same
/// length, newest first, because `fetch_airing_schedules` gives up past 50
/// pages and a year of a large library in one question would exceed that.
/// A slice's upper bound is a second past the next one's lower bound, so a
/// boundary airing is in exactly one.
fn windows(now: i64, back_days: i64) -> Vec<(i64, i64)> {
    const DAY: i64 = 86_400;
    let slice = (BACKWARD_WINDOW_DAYS + FORWARD_WINDOW_DAYS) * DAY;
    let recent = now - BACKWARD_WINDOW_DAYS.min(back_days) * DAY;
    let oldest = now - back_days * DAY;
    let mut out = vec![(recent, now + FORWARD_WINDOW_DAYS * DAY)];
    let mut end = recent;
    while end > oldest {
        let start = (end - slice).max(oldest);
        out.push((start, end + 1));
        end = start;
    }
    out
}

/// Days before now a refresh asks AniList for.
fn back_window(whole_past: bool) -> i64 {
    if whole_past {
        RETAIN_PAST_DAYS
    } else {
        BACKWARD_WINDOW_DAYS
    }
}

/// [`refresh_for_added`] for one series.
pub async fn refresh_for_series(db: &SqlitePool, series_id: i64) -> Result<RefreshSummary, String> {
    refresh_for_added(db, &[series_id]).await
}

/// Refresh airings for the series one request added, in one question for
/// all of them (a seven-season Seerr request asked separately is 35
/// requests on an endpoint allowing 30 a minute). The past is asked for
/// only when a series can have a slot in it ([`past_to_ask`]), so a series
/// added mid-season shows the weeks it already aired. A failure is left to
/// the next sweep.
pub async fn refresh_for_added(
    db: &SqlitePool,
    series_ids: &[i64],
) -> Result<RefreshSummary, String> {
    let mut series = Vec::new();
    let mut back_days = BACKWARD_WINDOW_DAYS;
    let now = crate::services::datetime::now_unix();
    for series_id in series_ids {
        // A missing or MAL-fallback series is skipped: AniList has no
        // airings for it.
        let row: Option<(i64, String, Option<i32>)> = sqlx::query_as(
            "SELECT anilist_id, status, end_year FROM series WHERE id = ? AND anilist_id > 0",
        )
        .bind(series_id)
        .fetch_optional(db)
        .await
        .map_err(|e| format!("series lookup: {e}"))?;
        let Some((anilist_id, status, end_year)) = row else {
            continue;
        };
        series.push(SeriesRef {
            id: *series_id,
            anilist_id: anilist_id as i32,
        });
        back_days = back_days.max(past_to_ask(&status, end_year, now));
    }
    if series.is_empty() {
        return Ok(RefreshSummary::default());
    }
    refresh_inner(db, &series, back_days).await
}

/// Days back a newly added series' schedule is asked for: the kept year,
/// unless the series can have no slot in it (not started, or ended before
/// the kept year began). Each slice of the past is one more request.
fn past_to_ask(status: &str, end_year: Option<i32>, now: i64) -> i64 {
    let kept_from =
        crate::services::datetime::from_unix(now - RETAIN_PAST_DAYS * 86_400).map(|at| at.year());
    let ended = matches!(
        status.trim().to_ascii_uppercase().as_str(),
        "FINISHED" | "FINISHED_AIRING" | "CANCELLED"
    );
    let ended_before =
        ended && matches!((end_year, kept_from), (Some(ended), Some(kept)) if ended < kept);
    back_window(!(crate::models::local_metadata::not_started(status) || ended_before))
}

#[derive(Debug, Clone, Copy)]
struct SeriesRef {
    id: i64,
    anilist_id: i32,
}

async fn load_series_ids(db: &SqlitePool) -> Result<Vec<SeriesRef>, String> {
    let rows = sqlx::query("SELECT id, anilist_id FROM series WHERE anilist_id > 0")
        .fetch_all(db)
        .await
        .map_err(|e| format!("series id query: {e}"))?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id: i64 = r.try_get("id").unwrap_or(0);
        let anilist_id: i64 = r.try_get("anilist_id").unwrap_or(0);
        if id > 0 && anilist_id > 0 {
            out.push(SeriesRef {
                id,
                anilist_id: anilist_id as i32,
            });
        }
    }
    Ok(out)
}

async fn refresh_inner(
    db: &SqlitePool,
    series: &[SeriesRef],
    back_days: i64,
) -> Result<RefreshSummary, String> {
    let mut summary = RefreshSummary {
        series_scanned: series.len(),
        ..Default::default()
    };
    if series.is_empty() {
        // Still prune, so an emptied library doesn't keep stale rows.
        summary.airings_pruned = prune(db).await.unwrap_or(0);
        return Ok(summary);
    }

    // A slice that fails ends the asking. What came back before it is
    // still written: each row stands on its own.
    let ids: Vec<i32> = series.iter().map(|s| s.anilist_id).collect();
    let mut answered = Vec::new();
    for (from, to) in windows(crate::services::datetime::now_unix(), back_days) {
        match airing_schedules::fetch_airing_schedules(&ids, from, to).await {
            Ok(schedules) => answered.push(Answered {
                from,
                to,
                schedules,
            }),
            Err(e) => {
                summary.al_failures = 1;
                tracing::warn!(target: "ryokan::airing_refresh", "airingSchedules fetch failed: {e}");
                break;
            }
        }
    }
    store(db, series, &answered, &mut summary).await;

    summary.airings_pruned += prune(db).await.unwrap_or(0);
    Ok(summary)
}

/// One stretch AniList was asked about (exclusive bounds) and answered
/// whole, every page of it.
struct Answered {
    from: i64,
    to: i64,
    schedules: Vec<airing_schedules::AiringSchedule>,
}

/// Write what AniList answered for `series` into `episode_airings`, and
/// take out the slots it no longer lists (postponed with no new date,
/// dropped, moved past the window). Left in, such a slot shows on a day
/// nothing aired and counts as aired once its time passes.
///
/// A slot goes only when its stretch was answered whole without it. A
/// failed stretch is not in `answered`, so nothing in it is touched. An
/// answer with no slot for any series may be a short one, so it removes
/// only what the series' own entry bears out ([`remove_unlisted_by_entry`]).
async fn store(
    db: &SqlitePool,
    series: &[SeriesRef],
    answered: &[Answered],
    summary: &mut RefreshSummary,
) {
    // One upsert transaction per series.
    use std::collections::HashMap;
    let mut by_anilist_id: HashMap<i32, Vec<EpisodeAiring>> = HashMap::new();
    for s in answered.iter().flat_map(|a| &a.schedules) {
        // Drop schedules for ids not asked about (defensive).
        let Some(series_ref) = series.iter().find(|sr| sr.anilist_id == s.media_id) else {
            continue;
        };
        by_anilist_id
            .entry(s.media_id)
            .or_default()
            .push(EpisodeAiring {
                series_id: series_ref.id,
                episode: s.episode,
                airing_at: s.airing_at,
                duration_minutes: s.duration_minutes.unwrap_or(24),
            });
    }

    for (al_id, rows) in &by_anilist_id {
        let series_id = rows[0].series_id;
        match episode_airings::upsert_for_series(db, series_id, rows).await {
            Ok(()) => summary.airings_upserted += rows.len(),
            Err(e) => {
                summary.al_failures += 1;
                tracing::warn!(
                    target: "ryokan::airing_refresh",
                    "upsert failed for series_id={series_id} al_id={al_id}: {e}"
                );
            }
        }
    }

    // After the upserts, so a moved slot is judged where it now sits. An
    // episode listed in any stretch of this refresh is kept in all of them.
    for window in answered {
        for s in series {
            if window.schedules.is_empty() {
                summary.airings_pruned += remove_unlisted_by_entry(db, s, window).await;
                continue;
            }
            let listed: Vec<i32> = by_anilist_id
                .get(&s.anilist_id)
                .map(|rows| rows.iter().map(|r| r.episode).collect())
                .unwrap_or_default();
            match episode_airings::delete_unlisted(db, s.id, window.from, window.to, &listed).await
            {
                Ok(removed) => summary.airings_pruned += removed,
                Err(e) => tracing::warn!(
                    target: "ryokan::airing_refresh",
                    "removing unlisted slots failed for series_id={}: {e}",
                    s.id
                ),
            }
        }
    }
}

/// Remove a series' slots in a stretch AniList answered with nothing at
/// all, when its entry agrees: AniList's own copy, read since the slots
/// were stamped, names no next airing episode, so a slot still ahead then
/// is gone. For an entry not yet released, past slots go too. An entry
/// that names a next episode contradicts the empty answer: every slot
/// stays.
async fn remove_unlisted_by_entry(db: &SqlitePool, series: &SeriesRef, window: &Answered) -> u64 {
    if !matches!(
        episode_airings::has_slot_within(db, series.id, window.from, window.to).await,
        Ok(true)
    ) {
        return 0;
    }
    let Ok(Some(cached)) = metadata_cache::get_by_series_id(db, series.id).await else {
        return 0;
    };
    // Another provider's entry never names a next episode.
    if cached.detail.id != i64::from(series.anilist_id)
        || cached.detail.next_airing_episode.is_some()
    {
        return 0;
    }
    let Some(read_at) = crate::services::datetime::parse_sqlite(&cached.cached_at) else {
        return 0;
    };
    let nothing_aired = crate::models::local_metadata::not_started(&cached.detail.status);
    match episode_airings::delete_ahead_of(
        db,
        series.id,
        window.from,
        window.to,
        read_at.unix_timestamp(),
        nothing_aired,
    )
    .await
    {
        Ok(removed) => removed,
        Err(e) => {
            tracing::warn!(
                target: "ryokan::airing_refresh",
                "removing unlisted slots failed for series_id={}: {e}",
                series.id
            );
            0
        }
    }
}

async fn prune(db: &SqlitePool) -> Result<u64, String> {
    let cutoff = crate::services::datetime::now_unix() - RETAIN_PAST_DAYS * 86_400;
    episode_airings::prune_older_than(db, cutoff)
        .await
        .map_err(|e| format!("airings prune: {e}"))
}

/// The scheduled task's interval.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    #[tokio::test]
    async fn refresh_with_empty_library_runs_prune_and_returns_empty_summary() {
        let pool = in_memory_pool().await;
        let summary = refresh_all(&pool).await.unwrap();
        assert_eq!(summary.series_scanned, 0);
        assert_eq!(summary.airings_upserted, 0);
        assert_eq!(summary.al_failures, 0);
    }

    /// Not for a series that hasn't started (in any provider's words) or
    /// ended before the kept year.
    #[test]
    fn the_past_is_asked_for_only_where_a_slot_can_be() {
        let now = crate::services::datetime::now_unix();
        let kept_from = crate::services::datetime::from_unix(now - RETAIN_PAST_DAYS * 86_400)
            .unwrap()
            .year();
        for status in ["NOT_YET_RELEASED", "NOT_YET_AIRED", "UPCOMING"] {
            assert_eq!(
                past_to_ask(status, None, now),
                BACKWARD_WINDOW_DAYS,
                "{status}"
            );
        }
        assert_eq!(
            past_to_ask("FINISHED", Some(kept_from - 1), now),
            BACKWARD_WINDOW_DAYS
        );
        // Ended in the kept year, or unknown: it may have aired in it.
        assert_eq!(
            past_to_ask("FINISHED", Some(kept_from), now),
            RETAIN_PAST_DAYS
        );
        assert_eq!(past_to_ask("FINISHED", None, now), RETAIN_PAST_DAYS);
        // A long-runner's end year is not its last episode's.
        assert_eq!(
            past_to_ask("RELEASING", Some(kept_from - 5), now),
            RETAIN_PAST_DAYS
        );
        assert_eq!(past_to_ask("HIATUS", None, now), RETAIN_PAST_DAYS);
    }

    #[tokio::test]
    async fn refresh_for_negative_id_series_is_noop() {
        let pool = in_memory_pool().await;
        sqlx::query("INSERT INTO series (anilist_id, title, monitor_mode) VALUES (?, ?, 'all')")
            .bind(-12345_i64)
            .bind("MAL-only")
            .execute(&pool)
            .await
            .unwrap();
        let id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = -12345")
            .fetch_one(&pool)
            .await
            .unwrap();
        let summary = refresh_for_series(&pool, id).await.unwrap();
        assert_eq!(summary.airings_upserted, 0);
        assert_eq!(summary.al_failures, 0);
    }

    fn slot(media_id: i32, episode: i32, airing_at: i64) -> airing_schedules::AiringSchedule {
        airing_schedules::AiringSchedule {
            episode,
            airing_at,
            media_id,
            duration_minutes: Some(24),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
        }
    }

    async fn stamped(pool: &SqlitePool, series_id: i64) -> Vec<(i32, i64)> {
        sqlx::query_as(
            "SELECT episode, airing_at FROM episode_airings WHERE series_id = ? ORDER BY episode",
        )
        .bind(series_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn two_series(pool: &SqlitePool) -> Vec<SeriesRef> {
        let mut out = Vec::new();
        for anilist_id in [501_i32, 502] {
            let id = crate::test_support::seed_series(pool, anilist_id.into(), "Show").await;
            out.push(SeriesRef { id, anilist_id });
        }
        out
    }

    const DAY: i64 = 86_400;

    /// A slot outside the window asked about stays.
    #[tokio::test]
    async fn a_slot_anilist_dropped_is_removed() {
        let pool = in_memory_pool().await;
        let series = two_series(&pool).await;
        let (a, b) = (series[0], series[1]);
        let now = 1_800_000_000;
        let rows = |id: i64, eps: std::ops::RangeInclusive<i32>| -> Vec<EpisodeAiring> {
            eps.map(|episode| EpisodeAiring {
                series_id: id,
                episode,
                airing_at: now + i64::from(episode - 4) * 7 * DAY,
                duration_minutes: 24,
            })
            .collect()
        };
        episode_airings::upsert_for_series(&pool, a.id, &rows(a.id, 3..=8))
            .await
            .unwrap();
        episode_airings::upsert_for_series(&pool, b.id, &rows(b.id, 5..=6))
            .await
            .unwrap();

        // AniList pulled A's episodes 7 and 8 and moved 6 by a day.
        let answered = [Answered {
            from: now - DAY,
            to: now + 90 * DAY,
            schedules: vec![
                slot(a.anilist_id, 4, now),
                slot(a.anilist_id, 5, now + 7 * DAY),
                slot(a.anilist_id, 6, now + 15 * DAY),
                slot(b.anilist_id, 5, now + 7 * DAY),
                slot(b.anilist_id, 6, now + 14 * DAY),
            ],
        }];
        let mut summary = RefreshSummary::default();
        store(&pool, &series, &answered, &mut summary).await;

        // Episode 3 aired a week before the window and is kept.
        assert_eq!(
            stamped(&pool, a.id).await,
            [
                (3, now - 7 * DAY),
                (4, now),
                (5, now + 7 * DAY),
                (6, now + 15 * DAY)
            ]
        );
        assert_eq!(stamped(&pool, b.id).await.len(), 2);
        assert_eq!(summary.airings_pruned, 2);
    }

    #[tokio::test]
    async fn a_failed_or_empty_answer_removes_nothing() {
        let pool = in_memory_pool().await;
        let series = two_series(&pool).await;
        let now = 1_800_000_000;
        for s in &series {
            episode_airings::upsert_for_series(
                &pool,
                s.id,
                &[EpisodeAiring {
                    series_id: s.id,
                    episode: 9,
                    airing_at: now + DAY,
                    duration_minutes: 24,
                }],
            )
            .await
            .unwrap();
        }
        let mut summary = RefreshSummary::default();
        store(&pool, &series, &[], &mut summary).await;
        let empty = [Answered {
            from: now - DAY,
            to: now + 90 * DAY,
            schedules: Vec::new(),
        }];
        store(&pool, &series, &empty, &mut summary).await;
        for s in &series {
            assert_eq!(stamped(&pool, s.id).await, [(9, now + DAY)]);
        }
        assert_eq!(summary.airings_pruned, 0);
    }

    /// AniList's cached entry for a series, read `age` seconds ago.
    async fn cache_entry(
        pool: &SqlitePool,
        series: SeriesRef,
        detail: serde_json::Value,
        age: i64,
    ) {
        let mut blob = serde_json::json!({
            "id": series.anilist_id, "id_mal": null, "title_romaji": "Show",
            "title_english": "", "title_native": "", "cover_url": "", "banner_url": "",
            "format": "TV", "status": "RELEASING", "status_display": "", "episodes": 12,
            "duration": null, "season": "", "season_year": null, "description": "",
            "genres": [], "average_score": null, "average_score_display": null,
            "score_is_ten_point": false, "score_class": "", "next_airing_episode": null,
            "next_airing_at": null, "synonyms": [], "streaming_episodes": [], "relations": [],
        });
        for (key, value) in detail.as_object().unwrap() {
            blob[key] = value.clone();
        }
        sqlx::query(
            "INSERT OR REPLACE INTO series_metadata_cache \
             (series_id, provider_id, detail_json, cached_at) \
             VALUES (?, ?, ?, datetime('now', '-' || ? || ' seconds'))",
        )
        .bind(series.id)
        .bind(i64::from(series.anilist_id))
        .bind(blob.to_string())
        .bind(age)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The usual window's answer with nothing in it, around now.
    fn nothing_listed(now: i64) -> Answered {
        Answered {
            from: now - DAY,
            to: now + 90 * DAY,
            schedules: Vec::new(),
        }
    }

    /// Slots of `series` at `offsets` days from now, stamped an hour ago.
    async fn stamp(pool: &SqlitePool, series: SeriesRef, now: i64, offsets: &[(i32, i64)]) {
        let rows: Vec<EpisodeAiring> = offsets
            .iter()
            .map(|(episode, days)| EpisodeAiring {
                series_id: series.id,
                episode: *episode,
                airing_at: now + days * DAY,
                duration_minutes: 24,
            })
            .collect();
        episode_airings::upsert_for_series(pool, series.id, &rows)
            .await
            .unwrap();
        sqlx::query("UPDATE episode_airings SET refreshed_at = ? WHERE series_id = ?")
            .bind(now - 3_600)
            .bind(series.id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The rest of a season pulled with no new dates: the answer is empty
    /// and the entry agrees, so future slots go. Aired ones stay.
    #[tokio::test]
    async fn the_last_slots_of_a_series_go_when_its_entry_names_no_next_episode() {
        let pool = in_memory_pool().await;
        let show = two_series(&pool).await[0];
        let now = crate::services::datetime::now_unix();
        stamp(&pool, show, now, &[(5, -7), (6, 3), (7, 10)]).await;
        cache_entry(&pool, show, serde_json::json!({}), 60).await;
        let mut summary = RefreshSummary::default();
        store(&pool, &[show], &[nothing_listed(now)], &mut summary).await;
        assert_eq!(stamped(&pool, show.id).await, [(5, now - 7 * DAY)]);
        assert_eq!(summary.airings_pruned, 2);
    }

    #[tokio::test]
    async fn a_first_episode_that_never_aired_loses_its_slot() {
        let pool = in_memory_pool().await;
        let show = two_series(&pool).await[0];
        let now = crate::services::datetime::now_unix();
        stamp(&pool, show, now, &[(1, 0)]).await;
        sqlx::query("UPDATE episode_airings SET airing_at = ?")
            .bind(now - 7_200)
            .execute(&pool)
            .await
            .unwrap();
        cache_entry(
            &pool,
            show,
            serde_json::json!({ "status": "NOT_YET_RELEASED" }),
            60,
        )
        .await;
        let mut summary = RefreshSummary::default();
        store(&pool, &[show], &[nothing_listed(now)], &mut summary).await;
        assert!(stamped(&pool, show.id).await.is_empty());
    }

    /// The entry names a next episode, was read before the stamp, is
    /// another provider's, or is not cached.
    #[tokio::test]
    async fn an_empty_answer_the_entry_does_not_bear_out_removes_nothing() {
        let pool = in_memory_pool().await;
        let show = two_series(&pool).await[0];
        let now = crate::services::datetime::now_unix();
        let slots = [(6, now + 3 * DAY), (7, now + 10 * DAY)];
        let mut summary = RefreshSummary::default();
        let entries = [
            None,
            Some((serde_json::json!({ "next_airing_episode": 6 }), 60)),
            Some((serde_json::json!({}), 7_200)),
            Some((serde_json::json!({ "id": -99 }), 60)),
        ];
        for entry in entries {
            stamp(&pool, show, now, &[(6, 3), (7, 10)]).await;
            if let Some((detail, age)) = entry.clone() {
                cache_entry(&pool, show, detail, age).await;
            }
            store(&pool, &[show], &[nothing_listed(now)], &mut summary).await;
            assert_eq!(stamped(&pool, show.id).await, slots, "{entry:?}");
        }
        // A window whose fetch failed is not in the answer.
        cache_entry(&pool, show, serde_json::json!({}), 60).await;
        store(&pool, &[show], &[], &mut summary).await;
        assert_eq!(stamped(&pool, show.id).await, slots);
        assert_eq!(summary.airings_pruned, 0);
    }

    #[test]
    fn a_refresh_looks_back_a_day_or_the_kept_year() {
        assert_eq!(back_window(false), 1);
        assert_eq!(back_window(true), RETAIN_PAST_DAYS);
        // Never ask older than what is kept, or the prune undoes it.
        assert!(back_window(true) <= RETAIN_PAST_DAYS);
    }

    #[test]
    fn the_past_is_asked_for_in_slices() {
        const DAY: i64 = 86_400;
        let now = 1_800_000_000;
        assert_eq!(windows(now, 1), vec![(now - DAY, now + 90 * DAY)]);
        let wide = windows(now, RETAIN_PAST_DAYS);
        assert_eq!(wide.len(), 5);
        assert_eq!(wide[0], (now - DAY, now + 90 * DAY));
        assert_eq!(wide[1], (now - 92 * DAY, now - DAY + 1));
        assert_eq!(wide[4].0, now - RETAIN_PAST_DAYS * DAY);
        for pair in wide.windows(2) {
            assert_eq!(pair[0].0 + 1, pair[1].1);
            assert!(pair[1].1 - pair[1].0 <= 91 * DAY + 1);
        }
    }

    #[test]
    fn summary_detail_string_is_human_readable() {
        let s = RefreshSummary {
            series_scanned: 17,
            airings_upserted: 42,
            airings_pruned: 3,
            al_failures: 1,
        };
        assert_eq!(
            s.detail(),
            "17 series checked, 42 air dates saved, 3 removed, 1 failed"
        );
        let one = RefreshSummary {
            airings_upserted: 1,
            ..s
        };
        assert!(
            one.detail().contains("1 air date saved"),
            "{}",
            one.detail()
        );
    }
}
