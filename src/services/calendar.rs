//! Calendar reader (issues #115 / #116).
//!
//! Single source of truth for "what episodes are airing soon"
//! shared by the iCal feed (`/api/calendar.ics`) and the in-app
//! calendar page (`/calendar`). Both consumers call
//! [`fetch_upcoming`] with their preferred window.
//!
//! ## Architecture (post-refactor)
//!
//! Reads stamped airings from `episode_airings` joined against
//! `series` — no AL round-trip on the request path. The
//! `services::airing_refresh` 12h supervised task is what stamps
//! the table, and the library add path stamps a single series
//! inline so a freshly-added series shows up without waiting for
//! the next tick.
//!
//! Mirrors Sonarr's `Episode.AirDateUtc` shape: stamp once, serve
//! from the DB forever (until the next refresh tick). Saves the
//! per-request AL cost — load-bearing because AL's degraded
//! airingSchedules budget is 30/min.
//!
//! No more in-process cache: the SQL query is a single indexed
//! range scan against `idx_episode_airings_at`, cheap enough that
//! the previous 15-min memoization was strictly redundant.
//!
//! ## Negative-AL-id blind spot
//!
//! Series added via the Jikan/MAL fallback path with no AL mapping
//! get `series.anilist_id = -mal_id`. The refresh task's
//! `anilist_id > 0` filter means these series never get stamped
//! airings, so they're invisible to the calendar. This matches
//! every other AL-keyed surface (SeaDex, refresh, etc.) and is
//! documented in the Settings → Calendar panel.
//!
//! ## Auth
//!
//! This module is auth-agnostic — it just returns
//! `Vec<UpcomingEpisode>`. The iCal handler gates on the
//! `calendar` scoped key (`require_calendar_scope`); the in-app
//! page gates on the cookie `require_auth` middleware. Both call
//! this same function.

use std::collections::{HashMap, HashSet};

use sqlx::Row;
use sqlx::SqlitePool;

use crate::models::config::Config;
use crate::services::media;

/// What an episode on the calendar is: Sonarr's calendar key, in its
/// words and its order of precedence. A file settles it, then a
/// download in flight, then whether anyone asked for the episode; only
/// an episode that is wanted and not here is judged by the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EpisodeState {
    /// On disk, or downloaded and not imported yet.
    Downloaded,
    /// Grabbed and not finished.
    Downloading,
    /// Not here and not asked for.
    Unmonitored,
    /// Airing right now: past its start and not yet past its length.
    OnAir,
    /// Aired, monitored, and not here.
    Missing,
    /// Monitored and not aired yet.
    Unaired,
}

impl EpisodeState {
    /// Every state, in the order the calendar's key lists them.
    pub const ALL: [EpisodeState; 6] = [
        Self::Downloaded,
        Self::Downloading,
        Self::OnAir,
        Self::Missing,
        Self::Unaired,
        Self::Unmonitored,
    ];

    /// Sonarr's `getStatusStyle`, argument for argument.
    pub fn decide(
        has_file: bool,
        downloading: bool,
        monitored: bool,
        airing_at: i64,
        duration_minutes: i32,
        now: i64,
    ) -> Self {
        if has_file {
            return Self::Downloaded;
        }
        if downloading {
            return Self::Downloading;
        }
        if !monitored {
            return Self::Unmonitored;
        }
        let ends_at = airing_at + i64::from(duration_minutes.max(1)) * 60;
        if now < airing_at {
            Self::Unaired
        } else if now < ends_at {
            Self::OnAir
        } else {
            Self::Missing
        }
    }

    /// The state as a class name's last word (`is-on-air`).
    pub fn slug(self) -> &'static str {
        match self {
            Self::Downloaded => "downloaded",
            Self::Downloading => "downloading",
            Self::Unmonitored => "unmonitored",
            Self::OnAir => "on-air",
            Self::Missing => "missing",
            Self::Unaired => "unaired",
        }
    }

    /// The state in words, for a tooltip or a calendar event.
    pub fn label(self) -> &'static str {
        match self {
            Self::Downloaded => "Downloaded",
            Self::Downloading => "Downloading",
            Self::Unmonitored => "Not monitored",
            Self::OnAir => "On air",
            Self::Missing => "Missing",
            Self::Unaired => "Unaired",
        }
    }
}

/// Whether an episode with no row in `episode_monitor_state` is one
/// the series' mode asks for. The rows cover the episodes Ryokan knows
/// of (`monitoring::known_episodes`) and are added as episodes come to
/// be known, so an episode the schedule has just listed may have none
/// yet, and under Missing Episodes an episode has none until it has
/// aired. All and Future take episodes as they come; Missing takes one
/// once it has aired; Existing only what has a file, which is a state
/// of its own. The same answers `monitoring::monitored_by_mode` writes
/// into the row when it is made.
fn monitored_without_row(monitor_mode: &str, aired: bool) -> bool {
    match monitor_mode {
        "all" | "future" => true,
        "missing" => aired,
        _ => false,
    }
}

/// Per-episode shape served to both consumers. Title is already
/// resolved via `Config.title_language` so neither the iCal text
/// emitter nor the page renderer needs to re-pick from
/// romaji/english/native.
#[derive(Debug, Clone)]
pub struct UpcomingEpisode {
    /// Ryokan-internal `series.id`. Used to back-link to
    /// `/series/{id}` in iCal events + the calendar page cards.
    pub series_id: i64,
    /// AL media id. Always positive — only positive-AL-id series
    /// get stamped airings.
    pub anilist_id: i32,
    /// Already resolved per `Config.title_language` with the usual
    /// romaji → english → native fallback so callers don't have to
    /// pick.
    pub series_title: String,
    pub episode: i32,
    /// The episode's own title in the same language, empty when no
    /// provider has given one (or only a placeholder, `Episode 5`).
    pub episode_title: String,
    /// Unix epoch seconds (UTC). Both consumers render this in the
    /// user's local timezone client-side.
    pub airing_at: i64,
    /// Per-episode runtime in minutes. Defaults to 24 — the value
    /// most TV anime series use.
    pub duration_minutes: i32,
    /// True when this series' own episodes are monitored: any mode but
    /// `none` and `future_seasons`, which monitors the sequels and
    /// none of the entry's episodes. This is what Monitored only keeps
    /// (on the page and in the feed), and it is the series', not the
    /// episode's: under the default mode an episode that has its file
    /// is no longer "monitored" by its own row, and a filter by that
    /// row would hide every downloaded episode.
    pub monitored: bool,
    /// What the episode is right now. See [`EpisodeState`].
    pub state: EpisodeState,
    /// `series.format` as AniList gives it (`TV`, `MOVIE`, `OVA`, ...).
    pub format: String,
    /// `series.cover_url` (AL CDN poster). Used by the in-app
    /// `/calendar` page to render a thumbnail next to each episode
    /// card; the iCal feed ignores it.
    pub cover_url: String,
    /// Lowercased concatenation of every title variant (romaji +
    /// english + native + db-stored). Used by the calendar page's
    /// client-side series-name filter so a user typing "attack on
    /// titan" can match the series even when their `title_language`
    /// is set to romaji or native and the visible `series_title`
    /// is the Japanese form.
    pub search_haystack: String,
}

/// Default forward window for the iCal feed. Until the
/// configurable `?days=N` query param wires through, callers pass
/// `DEFAULT_FORWARD_DAYS * 86400` directly.
pub const DEFAULT_FORWARD_DAYS: i64 = 30;

/// Episodes airing in `from..to` (Unix seconds), in airing order, each
/// with its state as of `now`. `monitored_only` keeps the series whose
/// own episodes are monitored.
///
/// One query reads the airings with what the database knows of each
/// episode (its tag row, its monitor row, its title), and one folder
/// scan, for the series in the window only, says which have a file:
/// the library card's rule, files on disk joined with completed tags,
/// so a file put there by hand counts and so does a download that
/// finished with importing switched off.
pub async fn fetch_upcoming(
    db: &SqlitePool,
    config: &Config,
    from: i64,
    to: i64,
    monitored_only: bool,
    now: i64,
) -> Result<Vec<UpcomingEpisode>, String> {
    let sql = if monitored_only {
        BASE_QUERY_MONITORED
    } else {
        BASE_QUERY_ALL
    };
    let rows = sqlx::query(sql)
        .bind(from)
        .bind(to)
        .fetch_all(db)
        .await
        .map_err(|e| format!("calendar query: {e}"))?;

    // The folders to look in, and each series' known episode count for
    // the have-set rule.
    let mut folders: Vec<(i64, String)> = Vec::new();
    let mut totals: HashMap<i64, i64> = HashMap::new();
    for r in &rows {
        let series_id: i64 = r.try_get("series_id").unwrap_or(0);
        if series_id <= 0 || totals.contains_key(&series_id) {
            continue;
        }
        let total: Option<i64> = r.try_get("episode_count").unwrap_or(None);
        totals.insert(series_id, total.unwrap_or(0));
        folders.push((series_id, r.try_get("folder_name").unwrap_or_default()));
    }
    let on_disk: HashMap<i64, HashSet<i32>> =
        media::scan_series_folders_batch(&config.media_root, folders)
            .await
            .into_iter()
            .map(|(id, files)| {
                let total = totals.get(&id).copied().unwrap_or(0);
                (id, media::main_list_episodes(&files, total))
            })
            .collect();

    let mut out: Vec<UpcomingEpisode> = Vec::with_capacity(rows.len());
    for r in rows {
        let series_id: i64 = r.try_get("series_id").unwrap_or(0);
        let anilist_id: i64 = r.try_get("anilist_id").unwrap_or(0);
        if series_id <= 0 || anilist_id <= 0 {
            continue;
        }
        let title_db: String = r.try_get("title").unwrap_or_default();
        let title_romaji: String = r.try_get("title_romaji").unwrap_or_default();
        let title_english: String = r.try_get("title_english").unwrap_or_default();
        let title_native: String = r.try_get("title_native").unwrap_or_default();
        let cover_url: String = r.try_get("cover_url").unwrap_or_default();
        let monitor_mode: String = r.try_get("monitor_mode").unwrap_or_default();
        let episode: i32 = r.try_get::<i64, _>("episode").unwrap_or(0) as i32;
        let airing_at: i64 = r.try_get("airing_at").unwrap_or(0);
        let duration_minutes: i32 = r.try_get::<i64, _>("duration_minutes").unwrap_or(24) as i32;
        let tag_state: Option<String> = r.try_get("tag_state").unwrap_or(None);
        let episode_monitored: Option<i64> = r.try_get("episode_monitored").unwrap_or(None);

        let series_title = pick_title(
            &config.title_language,
            &title_romaji,
            &title_english,
            &title_native,
            &title_db,
        );
        let episode_title = pick_title(
            &config.title_language,
            &r.try_get::<String, _>("ep_title_romaji")
                .unwrap_or_default(),
            &r.try_get::<String, _>("ep_title_english")
                .unwrap_or_default(),
            &r.try_get::<String, _>("ep_title_native")
                .unwrap_or_default(),
            &r.try_get::<String, _>("ep_title").unwrap_or_default(),
        );
        let search_haystack = [
            title_romaji.as_str(),
            title_english.as_str(),
            title_native.as_str(),
            title_db.as_str(),
        ]
        .iter()
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");

        let series_monitored = !matches!(monitor_mode.as_str(), "none" | "future_seasons");
        let wanted = series_monitored
            && match episode_monitored {
                Some(flag) => flag != 0,
                None => monitored_without_row(&monitor_mode, airing_at <= now),
            };
        let has_file = tag_state.as_deref() == Some("completed")
            || on_disk
                .get(&series_id)
                .is_some_and(|eps| eps.contains(&episode));
        let state = EpisodeState::decide(
            has_file,
            tag_state.as_deref() == Some("grabbed"),
            wanted,
            airing_at,
            duration_minutes,
            now,
        );

        out.push(UpcomingEpisode {
            series_id,
            anilist_id: anilist_id as i32,
            series_title,
            episode,
            episode_title: if is_placeholder_title(&episode_title, episode) {
                String::new()
            } else {
                episode_title
            },
            airing_at,
            duration_minutes,
            monitored: series_monitored,
            state,
            format: r.try_get("format").unwrap_or_default(),
            cover_url,
            search_haystack,
        });
    }
    // SQL `ORDER BY airing_at ASC` already sorts; redundant Rust
    // sort kept off the hot path.
    Ok(out)
}

/// A provider's stand-in for a title it does not have: `Episode 5`,
/// which says nothing the number beside it does not.
fn is_placeholder_title(title: &str, episode: i32) -> bool {
    let title = title.trim();
    title.is_empty() || title.eq_ignore_ascii_case(&format!("Episode {episode}"))
}

/// The airings in a window with what the database knows of each
/// episode. The three joined tables are keyed by series and episode,
/// so an airing is one row whatever they hold. `$series` narrows the
/// series (Monitored only).
macro_rules! calendar_query {
    ($series:literal) => {
        concat!(
            "SELECT s.id AS series_id, s.anilist_id, s.title, s.title_romaji, s.title_english, \
                    s.title_native, s.cover_url, s.monitor_mode, s.folder_name, s.format, \
                    s.episodes AS episode_count, \
                    ea.episode, ea.airing_at, ea.duration_minutes, \
                    t.state AS tag_state, m.monitored AS episode_monitored, \
                    em.title AS ep_title, em.title_romaji AS ep_title_romaji, \
                    em.title_english AS ep_title_english, em.title_native AS ep_title_native \
             FROM episode_airings ea \
             JOIN series s ON s.id = ea.series_id \
             LEFT JOIN episode_quality_tags t \
                    ON t.series_id = ea.series_id AND t.episode_number = ea.episode \
             LEFT JOIN episode_monitor_state m \
                    ON m.series_id = ea.series_id AND m.episode_number = ea.episode \
             LEFT JOIN series_episode_metadata em \
                    ON em.series_id = ea.series_id AND em.episode_number = ea.episode \
             WHERE s.anilist_id > 0 ",
            $series,
            " AND ea.airing_at >= ? AND ea.airing_at < ? \
             ORDER BY ea.airing_at ASC"
        )
    };
}

const BASE_QUERY_ALL: &str = calendar_query!("");

const BASE_QUERY_MONITORED: &str =
    calendar_query!("AND s.monitor_mode NOT IN ('none', 'future_seasons')");

/// Pick a title respecting `Config.title_language`, falling back
/// through the other language fields and finally the
/// database-stored title. Mirrors the per-series-page title
/// resolution shape so what the user sees in their library matches
/// what they see in their calendar.
fn pick_title(lang: &str, romaji: &str, english: &str, native: &str, db_title: &str) -> String {
    let preferred = match lang {
        "english" => english,
        "native" => native,
        _ => romaji,
    };
    if !preferred.is_empty() {
        return preferred.to_string();
    }
    for candidate in [romaji, english, native, db_title] {
        if !candidate.is_empty() {
            return candidate.to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::episode_airings::{self, EpisodeAiring};

    async fn pool() -> SqlitePool {
        crate::test_support::in_memory_pool().await
    }

    async fn add_series(
        pool: &SqlitePool,
        anilist_id: i64,
        title: &str,
        monitor_mode: &str,
    ) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO series (anilist_id, title, title_romaji, title_english, title_native, cover_url, monitor_mode) \
             VALUES (?, ?, ?, ?, ?, '', ?) RETURNING id",
        )
        .bind(anilist_id)
        .bind(title)
        .bind(title) // romaji
        .bind("")
        .bind("")
        .bind(monitor_mode)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[test]
    fn pick_title_prefers_user_language() {
        assert_eq!(
            pick_title("english", "Romaji", "English", "Native", "DB"),
            "English"
        );
        assert_eq!(
            pick_title("native", "Romaji", "English", "Native", "DB"),
            "Native"
        );
        assert_eq!(
            pick_title("romaji", "Romaji", "English", "Native", "DB"),
            "Romaji"
        );
    }

    #[test]
    fn pick_title_falls_back_through_languages() {
        assert_eq!(
            pick_title("english", "Romaji", "", "Native", "DB"),
            "Romaji"
        );
        assert_eq!(pick_title("english", "", "", "Native", "DB"), "Native");
        assert_eq!(pick_title("english", "", "", "", "DB"), "DB");
        assert_eq!(pick_title("english", "", "", "", ""), "");
    }

    #[tokio::test]
    async fn empty_db_returns_empty_without_error() {
        let pool = pool().await;
        let cfg = Config::default();
        let out = fetch_upcoming(&pool, &cfg, 0, 1_000_000, true, 0)
            .await
            .unwrap();
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn read_returns_only_in_window_airings_sorted() {
        let pool = pool().await;
        let series_id = add_series(&pool, 1, "Series A", "all").await;
        episode_airings::upsert_for_series(
            &pool,
            series_id,
            &[
                EpisodeAiring {
                    series_id,
                    episode: 5,
                    airing_at: 2_000,
                    duration_minutes: 24,
                },
                EpisodeAiring {
                    series_id,
                    episode: 3,
                    airing_at: 1_000,
                    duration_minutes: 24,
                },
                // Out of window — should be excluded.
                EpisodeAiring {
                    series_id,
                    episode: 1,
                    airing_at: 500,
                    duration_minutes: 24,
                },
            ],
        )
        .await
        .unwrap();

        let cfg = Config::default();
        let out = fetch_upcoming(&pool, &cfg, 1_000, 3_000, false, 0)
            .await
            .unwrap();
        assert_eq!(out.len(), 2);
        // Sorted ascending by airing_at.
        assert_eq!(out[0].episode, 3);
        assert_eq!(out[1].episode, 5);
    }

    #[tokio::test]
    async fn monitored_only_excludes_none_mode_series() {
        let pool = pool().await;
        let unmonitored = add_series(&pool, 1, "Off", "none").await;
        let monitored = add_series(&pool, 2, "On", "all").await;
        // Future Seasons monitors the sequels, not this entry's own
        // episodes, so its airings are not monitored ones either.
        let sequels_only = add_series(&pool, 3, "Later", "future_seasons").await;
        for sid in [unmonitored, monitored, sequels_only] {
            episode_airings::upsert_for_series(
                &pool,
                sid,
                &[EpisodeAiring {
                    series_id: sid,
                    episode: 1,
                    airing_at: 1_500,
                    duration_minutes: 24,
                }],
            )
            .await
            .unwrap();
        }

        let cfg = Config::default();
        let with_filter = fetch_upcoming(&pool, &cfg, 0, 5_000, true, 0)
            .await
            .unwrap();
        assert_eq!(with_filter.len(), 1);
        assert_eq!(with_filter[0].series_id, monitored);

        let without_filter = fetch_upcoming(&pool, &cfg, 0, 5_000, false, 0)
            .await
            .unwrap();
        assert_eq!(without_filter.len(), 3);
        for row in &without_filter {
            assert_eq!(row.monitored, row.series_id == monitored);
        }
    }

    #[tokio::test]
    async fn negative_anilist_id_series_are_invisible() {
        let pool = pool().await;
        // Insert a Jikan-fallback series with a negative AL id and
        // smuggle a stamped airing in (the refresh task wouldn't
        // normally do this, but the read-side filter should still
        // reject the row).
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
        episode_airings::upsert_for_series(
            &pool,
            id,
            &[EpisodeAiring {
                series_id: id,
                episode: 1,
                airing_at: 1_500,
                duration_minutes: 24,
            }],
        )
        .await
        .unwrap();

        let cfg = Config::default();
        let out = fetch_upcoming(&pool, &cfg, 0, 5_000, false, 0)
            .await
            .unwrap();
        assert!(
            out.is_empty(),
            "negative-AL-id series must not appear in the calendar"
        );
    }

    #[test]
    fn the_state_follows_sonarrs_order() {
        use EpisodeState::*;
        let start = 10_000;
        // (has file, downloading, monitored, now) for an episode that
        // starts at 10,000 and runs 24 minutes.
        let state = |file, downloading, monitored, now| {
            EpisodeState::decide(file, downloading, monitored, start, 24, now)
        };
        // A file settles it, whatever else is true.
        assert_eq!(state(true, true, false, 0), Downloaded);
        assert_eq!(state(true, false, true, 99_999), Downloaded);
        // Then a download in flight, monitored or not.
        assert_eq!(state(false, true, false, 99_999), Downloading);
        // Then nobody having asked for it, aired or not.
        assert_eq!(state(false, false, false, 0), Unmonitored);
        assert_eq!(state(false, false, false, 99_999), Unmonitored);
        // What is left goes by the clock: before its start, during its
        // 24 minutes, after them.
        assert_eq!(state(false, false, true, start - 1), Unaired);
        assert_eq!(state(false, false, true, start), OnAir);
        assert_eq!(state(false, false, true, start + 24 * 60 - 1), OnAir);
        assert_eq!(state(false, false, true, start + 24 * 60), Missing);

        for s in [
            Downloaded,
            Downloading,
            Unmonitored,
            OnAir,
            Missing,
            Unaired,
        ] {
            assert!(!s.slug().is_empty() && !s.slug().contains(' '));
            assert!(!s.label().is_empty());
        }
        assert_eq!(OnAir.slug(), "on-air");
    }

    #[test]
    fn an_episode_with_no_monitor_row_goes_by_the_mode() {
        // All and Future take episodes as they come.
        assert!(monitored_without_row("all", false));
        assert!(monitored_without_row("future", false));
        assert!(monitored_without_row("future", true));
        // Missing takes one once it has aired.
        assert!(!monitored_without_row("missing", false));
        assert!(monitored_without_row("missing", true));
        // Existing is only what has a file; the rest monitor nothing.
        for mode in ["existing", "none", "future_seasons", ""] {
            assert!(!monitored_without_row(mode, true), "{mode}");
        }
    }

    #[test]
    fn a_placeholder_is_not_an_episode_title() {
        assert!(is_placeholder_title("", 5));
        assert!(is_placeholder_title("Episode 5", 5));
        assert!(is_placeholder_title(" episode 5 ", 5));
        assert!(!is_placeholder_title("Episode 5", 6));
        assert!(!is_placeholder_title("The Fifth Episode", 5));
    }

    async fn airings(pool: &SqlitePool, series_id: i64, at: &[(i32, i64)]) {
        let rows: Vec<EpisodeAiring> = at
            .iter()
            .map(|(episode, airing_at)| EpisodeAiring {
                series_id,
                episode: *episode,
                airing_at: *airing_at,
                duration_minutes: 24,
            })
            .collect();
        episode_airings::upsert_for_series(pool, series_id, &rows)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn each_episode_comes_with_its_state_and_title() {
        let pool = pool().await;
        let id = add_series(&pool, 1, "Series A", "all").await;
        let now = 100_000;
        airings(
            &pool,
            id,
            &[
                (1, 10_000),
                (2, 20_000),
                (3, 30_000),
                (4, 40_000),
                (5, now - 60),
                (6, now + 5_000),
            ],
        )
        .await;
        for (episode, state) in [(1, "completed"), (2, "grabbed"), (4, "failed")] {
            sqlx::query(
                "INSERT INTO episode_quality_tags (series_id, episode_number, state) VALUES (?, ?, ?)",
            )
            .bind(id)
            .bind(episode)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Episode 3 was unticked by hand; the rest have no row.
        sqlx::query(
            "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, 3, 0)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        for (episode, romaji) in [(1, "Hajimari"), (6, "Episode 6")] {
            sqlx::query(
                "INSERT INTO series_episode_metadata (series_id, episode_number, title, title_romaji) VALUES (?, ?, ?, ?)",
            )
            .bind(id)
            .bind(episode)
            .bind(romaji)
            .bind(romaji)
            .execute(&pool)
            .await
            .unwrap();
        }

        let cfg = Config::default();
        let out = fetch_upcoming(&pool, &cfg, 0, 1_000_000, false, now)
            .await
            .unwrap();
        let states: Vec<(i32, EpisodeState)> = out.iter().map(|e| (e.episode, e.state)).collect();
        assert_eq!(
            states,
            vec![
                (1, EpisodeState::Downloaded),
                (2, EpisodeState::Downloading),
                (3, EpisodeState::Unmonitored),
                // A failed grab leaves the episode missing.
                (4, EpisodeState::Missing),
                (5, EpisodeState::OnAir),
                (6, EpisodeState::Unaired),
            ]
        );
        // One row an airing, whatever the joined tables hold.
        assert_eq!(out.len(), 6);
        assert_eq!(out[0].episode_title, "Hajimari");
        // A provider's stand-in is no title.
        assert_eq!(out[5].episode_title, "");
        assert!(out.iter().all(|e| e.monitored));
    }

    #[tokio::test]
    async fn a_series_that_monitors_nothing_has_no_missing_episode() {
        let pool = pool().await;
        let id = add_series(&pool, 2, "Series B", "none").await;
        airings(&pool, id, &[(1, 1_000), (2, 9_000)]).await;
        // A row left from when the series was monitored does not count.
        sqlx::query(
            "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, 1, 1)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let cfg = Config::default();
        let out = fetch_upcoming(&pool, &cfg, 0, 10_000, false, 5_000)
            .await
            .unwrap();
        assert_eq!(
            out.iter().map(|e| e.state).collect::<Vec<_>>(),
            vec![EpisodeState::Unmonitored, EpisodeState::Unmonitored]
        );
        assert!(out.iter().all(|e| !e.monitored));
    }

    #[tokio::test]
    async fn a_file_in_the_series_folder_is_downloaded_without_a_tag() {
        let pool = pool().await;
        let id = add_series(&pool, 3, "Series C", "all").await;
        sqlx::query("UPDATE series SET folder_name = 'Series C', episodes = 12 WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        airings(&pool, id, &[(1, 1_000), (2, 2_000), (3, 3_000)]).await;

        let root = tempfile::tempdir().unwrap();
        let season = root.path().join("Series C").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        // One ordinary file, and one that holds two episodes.
        std::fs::write(season.join("Series C - S01E01.mkv"), b"x").unwrap();
        std::fs::write(season.join("Series C - S01E02-E03.mkv"), b"x").unwrap();

        let cfg = Config {
            media_root: root.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let out = fetch_upcoming(&pool, &cfg, 0, 10_000, false, 5_000)
            .await
            .unwrap();
        assert_eq!(
            out.iter().map(|e| e.state).collect::<Vec<_>>(),
            vec![EpisodeState::Downloaded; 3]
        );

        // With no media root there is nothing to look in: the same
        // episodes are aired and missing.
        let out = fetch_upcoming(&pool, &Config::default(), 0, 10_000, false, 5_000)
            .await
            .unwrap();
        assert_eq!(
            out.iter().map(|e| e.state).collect::<Vec<_>>(),
            vec![EpisodeState::Missing; 3]
        );
    }
}
