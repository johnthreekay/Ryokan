//! Refresh stamp upcoming episode air dates into the local
//! `episode_airings` table.
//!
//! Two entry points:
//! - [`refresh_all`] walks every positive-AL-id series in the
//!   library, batches the AL `Page.airingSchedules` query, and
//!   upserts the result. Called every 12h by the
//!   `airing_refresh` supervised task in `main.rs`.
//! - [`refresh_for_series`] does the same for a single series.
//!   Called inline from the library add path so a freshly-added
//!   series shows up in the calendar without waiting for the
//!   next 12h tick.
//!
//! ## Why we don't fetch on demand anymore
//!
//! The previous calendar implementation hit
//! `airing_schedules::fetch_airing_schedules` per-request and held
//! a 15-min in-process cache. AL's degraded budget on this query
//! is 30/min, so a fleet of iCal subscribers polling every 15 min
//! could drain the budget regardless of cache. Sonarr's
//! `Episode.AirDateUtc` shape — stamp at refresh time, serve from
//! DB on the hot path — is strictly better at zero per-request AL
//! cost. This module is the stamping side; `services::calendar` is
//! the read side.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::Row;
use sqlx::SqlitePool;
use tokio::sync::Mutex as TokioMutex;

use crate::models::episode_airings::{self, EpisodeAiring};
use crate::services::anilist::airing_schedules;

/// Default forward window the refresh stamps. 90 days matches the
/// iCal feed's `?days` cap. Anything past 90 days is best handled
/// by the next 12h refresh tick anyway — AL's air dates that far
/// out are typically TBA / placeholder and shift before they fire.
const FORWARD_WINDOW_DAYS: i64 = 90;

/// How far back an ordinary sweep asks AniList. A day is enough to
/// catch an episode whose time moved after it was stamped; what aired
/// before that is in the table already and does not change.
const BACKWARD_WINDOW_DAYS: i64 = 1;

/// How long past airings are kept, and how far back the schedule is
/// asked for when there is a past to fill in ([`LOOKED_BACK`]). The
/// calendar pages back through weeks and months, so a year: the table
/// holds four numbers a row, and a row goes with its series.
const RETAIN_PAST_DAYS: i64 = 365;

/// Set once a sweep of the whole library has asked for the kept year
/// and got an answer. Until then (the first sweep after a start) the
/// sweep asks that far back, which fills in the months before an
/// upgrade, when two weeks were kept, and whatever a stretch of failed
/// sweeps missed. In memory on purpose: a start is rare, and the wide
/// question costs a few more pages of one query.
static LOOKED_BACK: AtomicBool = AtomicBool::new(false);

/// Process-wide lock so the supervised loop and a manual refresh
/// trigger don't run side-by-side and double-stamp / 429 the AL
/// budget. `try_lock` shape matches `RSS_SYNC_LOCK` /
/// `EXTERNAL_SYNC_LOCK` — a manual run while the scheduled run is
/// in flight returns "already running" rather than queuing.
pub static AIRING_REFRESH_LOCK: LazyLock<TokioMutex<()>> = LazyLock::new(|| TokioMutex::new(()));

/// Aggregate result of a refresh sweep — surfaced in the System →
/// Tasks page via `scheduled_tasks::mark_finished` detail string.
#[derive(Debug, Default, Clone)]
pub struct RefreshSummary {
    pub series_scanned: usize,
    pub airings_upserted: usize,
    pub airings_pruned: u64,
    pub al_failures: usize,
}

impl RefreshSummary {
    /// The run in words, for the Result column: it read
    /// `series=49, upserted=167, pruned=1, failures=0`.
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

/// Refresh airings for every positive-AL-id series in the library.
/// Returns a summary regardless of partial AL failures — the lock
/// is held by the caller (the supervised task or the manual
/// trigger handler), so internally we don't try_lock again.
pub async fn refresh_all(db: &SqlitePool) -> Result<RefreshSummary, String> {
    let series = load_series_ids(db).await?;
    let wide = !LOOKED_BACK.load(Ordering::Relaxed);
    let summary = refresh_inner(db, &series, back_window(wide)).await?;
    if wide && summary.al_failures == 0 {
        LOOKED_BACK.store(true, Ordering::Relaxed);
    }
    Ok(summary)
}

/// The stretches of time one refresh asks AniList for, as the query's
/// two bounds (both exclusive). The first is the usual one, a day back
/// to [`FORWARD_WINDOW_DAYS`] ahead. A refresh that looks further back
/// asks for the rest in slices of the same length, newest first, so no
/// question is bigger than the usual one: `fetch_airing_schedules`
/// gives up past 50 pages, and a year of a large library in one
/// question would be over that on every sweep. A slice's upper bound
/// is a second past the next one's lower bound, so an airing on the
/// boundary is in exactly one of them.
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

/// Refresh airings for a single series. Used by the library add
/// path so freshly-added series show up in the calendar without
/// waiting for the next 12h tick. Asks for the whole kept past, so a
/// series added mid-season is on the weeks it already aired in. Quiet
/// on AL failures — the background task will pick the series up on
/// its next sweep.
pub async fn refresh_for_series(db: &SqlitePool, series_id: i64) -> Result<RefreshSummary, String> {
    let row: Option<i64> =
        sqlx::query_scalar("SELECT anilist_id FROM series WHERE id = ? AND anilist_id > 0")
            .bind(series_id)
            .fetch_optional(db)
            .await
            .map_err(|e| format!("series lookup: {e}"))?;
    let Some(anilist_id) = row else {
        // Series doesn't exist or is a Jikan-fallback (negative AL
        // id sentinel). Either way there's nothing to fetch — AL
        // can't serve airings for these, and the caller treats this
        // as a soft no-op.
        return Ok(RefreshSummary::default());
    };
    refresh_inner(
        db,
        &[SeriesRef {
            id: series_id,
            anilist_id: anilist_id as i32,
        }],
        back_window(true),
    )
    .await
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
        // Still prune so a fully-emptied library doesn't keep stale rows.
        summary.airings_pruned = prune(db).await.unwrap_or(0);
        return Ok(summary);
    }

    // The usual window first, then the past a slice at a time. A
    // slice that fails ends the asking, and what came back before it
    // is still written: rows are upserted one by one, so a part of
    // the answer is safe to keep.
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

/// One stretch of time AniList was asked about (both bounds exclusive,
/// as in the query) and answered whole, every page of it.
struct Answered {
    from: i64,
    to: i64,
    schedules: Vec<airing_schedules::AiringSchedule>,
}

/// Write what AniList answered for `series` into `episode_airings`,
/// and take out the slots it no longer lists.
///
/// A slot goes only when the stretch it sits in was answered whole
/// without it: a show postponed with no new date, a planned thirteenth
/// episode dropped, a slot moved past the window. Left in, it showed on
/// the calendar on a day nothing aired and counted as aired once its
/// old time had passed. A stretch whose fetch failed is not in
/// `answered`, so nothing in it is touched, and an answer with no slot
/// for any series is taken for a short one, since every airing show of
/// a library losing its schedule at once is less likely than a bad
/// answer. (So the refresh of one series never removes its last slots;
/// the sweep of the whole library does.)
async fn store(
    db: &SqlitePool,
    series: &[SeriesRef],
    answered: &[Answered],
    summary: &mut RefreshSummary,
) {
    // Group the flat schedule list by AL id so we can run one
    // upsert transaction per series.
    use std::collections::HashMap;
    let mut by_anilist_id: HashMap<i32, Vec<EpisodeAiring>> = HashMap::new();
    for s in answered.iter().flat_map(|a| &a.schedules) {
        // Map AL id back to Ryokan series_id. Drop schedules for
        // ids we didn't ask about (defensive — `mediaId_in` should
        // restrict, but AL has surprised us before).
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
        // The first row carries the series_id; all rows for one al
        // id share it.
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

    // After the upserts, so a slot that moved has its new time and is
    // judged where it now sits. An episode listed in any stretch of
    // this refresh is kept in all of them.
    for window in answered.iter().filter(|w| !w.schedules.is_empty()) {
        for s in series {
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

async fn prune(db: &SqlitePool) -> Result<u64, String> {
    let cutoff = crate::services::datetime::now_unix() - RETAIN_PAST_DAYS * 86_400;
    episode_airings::prune_older_than(db, cutoff)
        .await
        .map_err(|e| format!("airings prune: {e}"))
}

/// Span of one refresh tick — used to seed the supervised task's
/// startup sleep so a process restart mid-window doesn't re-fire
/// the sweep. Mirrors `metadata_refresh`'s 12h cadence.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::test_support::in_memory_pool().await
    }

    #[tokio::test]
    async fn refresh_with_empty_library_runs_prune_and_returns_empty_summary() {
        let pool = pool().await;
        let summary = refresh_all(&pool).await.unwrap();
        assert_eq!(summary.series_scanned, 0);
        assert_eq!(summary.airings_upserted, 0);
        assert_eq!(summary.al_failures, 0);
    }

    #[tokio::test]
    async fn refresh_for_negative_id_series_is_noop() {
        let pool = pool().await;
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
        // No AL fetch, no upsert, no failure.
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

    /// A slot AniList no longer lists (the episode was postponed with
    /// no new date, or a planned thirteenth was dropped) goes when the
    /// window it sat in is answered without it. A slot outside the
    /// window asked about stays.
    #[tokio::test]
    async fn a_slot_anilist_dropped_is_removed() {
        let pool = pool().await;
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

    /// Nothing is removed on the strength of an answer that is missing
    /// or empty: a window whose fetch failed is not in the list at all,
    /// and an answer with no slot for anyone is taken for a short one.
    #[tokio::test]
    async fn a_failed_or_empty_answer_removes_nothing() {
        let pool = pool().await;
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

    #[test]
    fn a_refresh_looks_back_a_day_or_the_kept_year() {
        assert_eq!(back_window(false), 1);
        assert_eq!(back_window(true), RETAIN_PAST_DAYS);
        // What is asked for is never older than what is kept, or the
        // prune would take it out again in the same sweep.
        assert!(back_window(true) <= RETAIN_PAST_DAYS);
    }

    #[test]
    fn the_past_is_asked_for_in_slices() {
        const DAY: i64 = 86_400;
        let now = 1_800_000_000;
        // An ordinary sweep is one question.
        assert_eq!(windows(now, 1), vec![(now - DAY, now + 90 * DAY)]);
        // The kept year is that question and four more, newest first,
        // each as long as the first, reaching back to the year's edge.
        let wide = windows(now, RETAIN_PAST_DAYS);
        assert_eq!(wide.len(), 5);
        assert_eq!(wide[0], (now - DAY, now + 90 * DAY));
        assert_eq!(wide[1], (now - 92 * DAY, now - DAY + 1));
        assert_eq!(wide[4].0, now - RETAIN_PAST_DAYS * DAY);
        for pair in wide.windows(2) {
            // Bounds are exclusive: the later slice starts after the
            // second the earlier one ends before.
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
