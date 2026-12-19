use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::models::monitoring::MonitorMode;

#[derive(Debug, Clone, Serialize)]
pub struct Series {
    pub id: i64,
    pub anilist_id: i64,
    pub mal_id: Option<i64>,
    pub title: String,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover_url: String,
    pub format: String,
    pub status: String,
    pub episodes: Option<i32>,
    pub season_year: Option<i32>,
    /// Year the series *finished* airing, when AniList has an explicit
    /// end date. Used by Layer 4 (temporal inference) to distinguish
    /// "finished recently" from "started years ago and is still going."
    /// `None` for currently-airing shows and for metadata providers
    /// that don't supply an end date.
    pub end_year: Option<i32>,
    /// AniList `isAdult` (issue #219). Stamped by the metadata refresh
    /// (`set_is_adult`), so a freshly added row reads `false` until its
    /// first refresh lands. Nyaa lists adult releases on sukebei, which
    /// Ryokan does not search; the flag exists so the UI and the
    /// auto-search log can say why nothing turns up.
    pub is_adult: bool,
    pub folder_name: String,
    pub monitor_mode: String,
    /// Phase 4 per-series upgrade toggle. When false the upgrade scanner
    /// skips this series entirely, even if a higher-quality release is
    /// available. Defaults to true to preserve historical behavior.
    pub allow_upgrades: bool,
    /// Issue #28 — per-series PT upgrade opt-in. When false (the
    /// default), the upgrade sweep won't grab a private-tracker release
    /// for this series even if it's the top-scoring candidate. The
    /// initial-grab and manual-search paths aren't affected (those are
    /// user-driven). The flag exists so a user can have torznab PT
    /// indexers configured (for manual searches and initial grabs) but
    /// not have the background upgrade sweep silently re-grab existing
    /// episodes from a PT and rack up Hit-and-Runs / ratio liability
    /// without their knowledge.
    pub allow_pt_upgrades: bool,
    /// #23 — Per-series custom Nyaa query tokens appended after the
    /// title aliases. Overrides the global
    /// `config.default_custom_query_tokens` when non-empty.
    pub custom_query_tokens: String,
    /// #23 — Per-series Nyaa uploader restriction. When non-empty,
    /// Ryokan sets `?u=<name>` on every search for this series so only
    /// that account's uploads come back. Overrides the global
    /// `config.default_restrict_to_uploader`.
    pub restrict_to_uploader: String,
    /// Alternate titles the user added, one per line. Merged into the
    /// metadata synonyms wherever aliases are built (search gate, RSS,
    /// misgrab verdict), so a group's own name for the show counts as
    /// an exact match.
    pub alternate_titles: String,
    /// #330 — The series' own release group filter ("Only grab from
    /// groups", comma separated). Non-empty, it replaces the global
    /// strict Preferred Group list for this series, and the groups it
    /// names are grabbed even when globally blocked. Read through
    /// `services::group_filter::GroupFilter`.
    pub only_groups: String,
    /// #30 — Cumulative episode count across the shortest TV-format
    /// PREQUEL chain up to this series. Zero for first-season series
    /// and for cases where no prequel data is cached. Search accepts a
    /// Nyaa release if its parsed episode number matches either the
    /// relative target (AL's own numbering) OR `target + offset` (the
    /// absolute number a SubsPlease-style release would use).
    pub cumulative_prior_episodes: i32,
    /// #303 — Where `cumulative_prior_episodes` came from
    /// (`numbering::OffsetSource::as_str`: `rule`, `split`, `walk`, or
    /// empty for a row written before the source was recorded). Written
    /// with the offset by [`update_cumulative_prior_episodes`] only.
    pub cumulative_offset_source: String,
    /// #303 — The TVDB season a split offset was confirmed in
    /// (`numbering::Numbering::tag_season`): its tags (`S06E07`) count on
    /// from the earlier parts. `None` for every other source.
    pub cumulative_offset_season: Option<i32>,
    /// #303 — The user's episode numbering choice from the series page
    /// (`numbering::NumberingSetting::as_str`: empty for automatic,
    /// `anilist`, `absolute`). See [`Series::numbering`].
    pub episode_numbering: String,
    /// #62 — `1` when the user has manually pinned this series's
    /// `monitor_mode` through the per-series UI. The watch-list sync
    /// skips both the merge-step monitor_mode update and the removal-
    /// detection downgrade for these rows, so a pinned mode stays
    /// pinned across syncs. Cleared when the user picks "Sync from
    /// AL/MAL" from the dropdown.
    pub monitor_mode_manual_override: bool,
    /// #62 — user's personal score on their linked AL/MAL
    /// account. `None` for manually-added series (no linked account
    /// fed a score in) and for sync-imported series the user hasn't
    /// rated. The render helper in `services::user_score` formats
    /// this per the account's `score_format` and never shows
    /// `You: 0` for 0.0 (AL's "unrated" sentinel).
    pub user_score: Option<f64>,
    /// ISO-8601 string the SQLite `DEFAULT CURRENT_TIMESTAMP` writes
    /// at insert time (e.g. `"2026-04-25 12:34:56"`). Surfaced so the
    /// library page's "oldest first" sort can `sort_by_key` against
    /// this column directly rather than relying on a `library.reverse()`
    /// of the SQL default `ORDER BY added_at DESC` — that pattern broke
    /// silently any time a future caller's needs reshaped the query's
    /// default ordering. ISO-8601 sorts lexicographically, so a plain
    /// `String` comparison gives chronological order without a parse.
    pub added_at: String,
}

impl Series {
    pub fn monitor_mode_enum(&self) -> MonitorMode {
        MonitorMode::from_str(&self.monitor_mode)
    }

    /// #303 — How this series' release numbers map onto its episodes:
    /// the stored offset read the way its source and the user's choice
    /// say. Every reader of a release title or download file name goes
    /// through this, never through `cumulative_prior_episodes` alone.
    pub fn numbering(&self) -> crate::services::numbering::Numbering {
        use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource};
        Numbering::resolve(
            self.cumulative_prior_episodes,
            OffsetSource::from_str(&self.cumulative_offset_source),
            NumberingSetting::from_str(&self.episode_numbering),
        )
        .with_tag_season(self.cumulative_offset_season)
    }

    /// #62 — render the "You: X" badge for this series using
    /// the given `score_format` (typically the linked
    /// `external_accounts.score_format`). Returns `None` when no
    /// account is linked, the user hasn't rated this series, or the
    /// score is the unrated sentinel. The returned
    /// [`FormattedUserScore`] is either plain text (numbers, stars)
    /// or a smiley enum the template renders as inline SVG. Library
    /// cards call this from Askama directly so each row formats
    /// consistently with the detail-page badge.
    pub fn user_score_display(
        &self,
        score_format: &str,
    ) -> Option<crate::services::user_score::FormattedUserScore> {
        crate::services::user_score::format_user_score(self.user_score, score_format)
    }
}

fn map_series_row(row: sqlx::sqlite::SqliteRow) -> Series {
    Series {
        is_adult: row
            .try_get::<i64, _>("is_adult")
            .map(|v| v != 0)
            .unwrap_or(false),
        id: row.get("id"),
        anilist_id: row.get("anilist_id"),
        mal_id: row.try_get("mal_id").ok(),
        title: row.get("title"),
        title_romaji: row.get("title_romaji"),
        title_english: row.get("title_english"),
        title_native: row.get("title_native"),
        cover_url: row.get("cover_url"),
        format: row.get("format"),
        status: row.get("status"),
        episodes: row.get("episodes"),
        season_year: row.try_get("season_year").ok().flatten(),
        end_year: row.try_get("end_year").ok().flatten(),
        folder_name: row.get("folder_name"),
        monitor_mode: row
            .try_get("monitor_mode")
            .unwrap_or_else(|_| "future".to_string()),
        // Default to true so series from before the column existed (migration
        // backfills via ADD COLUMN DEFAULT 1) opt *in* to upgrades.
        allow_upgrades: row
            .try_get::<i64, _>("allow_upgrades")
            .map(|v| v != 0)
            .unwrap_or(true),
        // Default to false (opt-in). Pre-#28 grabs were all Nyaa-direct,
        // which is non-PT, so this flag changing default-off doesn't
        // affect any existing behavior — it only gates new PT-sourced
        // upgrades against existing libraries.
        allow_pt_upgrades: row
            .try_get::<i64, _>("allow_pt_upgrades")
            .map(|v| v != 0)
            .unwrap_or(false),
        custom_query_tokens: row.try_get("custom_query_tokens").unwrap_or_default(),
        restrict_to_uploader: row.try_get("restrict_to_uploader").unwrap_or_default(),
        alternate_titles: row.try_get("alternate_titles").unwrap_or_default(),
        only_groups: row.try_get("only_groups").unwrap_or_default(),
        cumulative_prior_episodes: row
            .try_get::<i32, _>("cumulative_prior_episodes")
            .unwrap_or(0),
        cumulative_offset_source: row.try_get("cumulative_offset_source").unwrap_or_default(),
        cumulative_offset_season: row
            .try_get::<Option<i32>, _>("cumulative_offset_season")
            .ok()
            .flatten(),
        episode_numbering: row.try_get("episode_numbering").unwrap_or_default(),
        monitor_mode_manual_override: row
            .try_get::<i64, _>("monitor_mode_manual_override")
            .map(|v| v != 0)
            .unwrap_or(false),
        user_score: row.try_get::<Option<f64>, _>("user_score").unwrap_or(None),
        added_at: row.try_get("added_at").unwrap_or_default(),
    }
}

/// Get all tracked series, ordered by most recently added.
pub async fn get_all(db: &SqlitePool) -> Result<Vec<Series>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series ORDER BY added_at DESC",
    )
    .fetch_all(db)
    .await?;

    Ok(rows.into_iter().map(map_series_row).collect())
}

/// Every series id in the order the upgrade search walks them, with
/// its `upgrade_checked_at`: never checked first, then the one checked
/// longest ago. A pass the time limit cuts short is followed by one
/// that starts where it stopped.
pub async fn upgrade_check_order(db: &SqlitePool) -> Result<Vec<(i64, Option<i64>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, upgrade_checked_at FROM series \
         ORDER BY upgrade_checked_at IS NOT NULL, upgrade_checked_at ASC, added_at DESC",
    )
    .fetch_all(db)
    .await
}

/// Mark a series as checked by the upgrade search now (unix seconds).
pub async fn stamp_upgrade_checked(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    restore_upgrade_checked(db, id, Some(crate::services::datetime::now_unix())).await
}

/// Put back the `upgrade_checked_at` `upgrade_check_order` read, for a
/// series whose check a stop interrupted: it keeps its turn.
pub async fn restore_upgrade_checked(
    db: &SqlitePool,
    id: i64,
    at: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET upgrade_checked_at = ? WHERE id = ?")
        .bind(at)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn get_by_id(db: &SqlitePool, id: i64) -> Result<Option<Series>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;

    Ok(row.map(map_series_row))
}

pub async fn get_by_anilist_id(
    db: &SqlitePool,
    anilist_id: i64,
) -> Result<Option<Series>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series WHERE anilist_id = ?",
    )
    .bind(anilist_id)
    .fetch_optional(db)
    .await?;

    Ok(row.map(map_series_row))
}

/// Batch lookup keyed by AniList id. Returns a map of `anilist_id ->
/// Series` for the rows that exist; ids with no row are absent. Used
/// by the Sonarr/Radarr search-result fan-outs so a 10-result AL page
/// turns into one DB round-trip instead of N. Empty input returns an
/// empty map without hitting the DB.
pub async fn get_by_anilist_ids(
    db: &SqlitePool,
    anilist_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Series>, sqlx::Error> {
    if anilist_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = vec!["?"; anilist_ids.len()].join(",");
    let sql = format!(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series WHERE anilist_id IN ({placeholders})"
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for id in anilist_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .map(map_series_row)
        .map(|s| (s.anilist_id, s))
        .collect())
}

/// A library row of the MAL entry `mal_id`, for a caller that has
/// nothing but the MAL id (a MAL-fallback entry, a Seerr request with
/// no AniList id). Several rows can share one: AniList splits some MAL
/// entries into separate series (#292, Steel Ball Run's 1st STAGE and
/// 2nd - 3rd STAGE are both MAL 61469). The oldest row answers.
pub async fn get_by_mal_id(db: &SqlitePool, mal_id: i64) -> Result<Option<Series>, sqlx::Error> {
    get_by_mal_id_for_entry(db, 0, mal_id).await
}

/// Every library row of the MAL entry `mal_id`, oldest first. More
/// than one when the user tracks several AniList entries AniList split
/// out of it (#292); a MAL list status is about all of them.
pub async fn get_all_by_mal_id(db: &SqlitePool, mal_id: i64) -> Result<Vec<Series>, sqlx::Error> {
    if mal_id <= 0 {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series WHERE mal_id = ? ORDER BY id",
    )
    .bind(mal_id)
    .fetch_all(db)
    .await?;

    Ok(rows.into_iter().map(map_series_row).collect())
}

/// A library row of MAL entry `mal_id` that is a different AniList
/// entry than `anilist_id` (#292: AniList split the MAL entry). A caller
/// that wanted `anilist_id` but could only fetch MAL data checks this
/// before `upsert`, which would otherwise hand it this sibling's row.
pub async fn other_anilist_entry_on_mal_id(
    db: &SqlitePool,
    anilist_id: i64,
    mal_id: i64,
) -> Result<Option<Series>, sqlx::Error> {
    Ok(get_all_by_mal_id(db, mal_id)
        .await?
        .into_iter()
        .find(|row| row.anilist_id > 0 && row.anilist_id != anilist_id))
}

/// The library row an entry `(anilist_id, mal_id)` names through its
/// MAL id. For an entry with a real AniList id only a MAL-fallback row
/// (negative sentinel AniList id) counts: another positive AniList id
/// under the same MAL id is a different series, since AniList splits
/// some MAL entries in two (#292). An entry that is itself a MAL
/// fallback (`anilist_id <= 0`) matches any row of its MAL entry.
pub async fn get_by_mal_id_for_entry(
    db: &SqlitePool,
    anilist_id: i64,
    mal_id: i64,
) -> Result<Option<Series>, sqlx::Error> {
    if mal_id <= 0 {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series WHERE mal_id = ? AND (? <= 0 OR anilist_id < 0) ORDER BY id LIMIT 1",
    )
    .bind(mal_id)
    .bind(anilist_id)
    .fetch_optional(db)
    .await?;

    Ok(row.map(map_series_row))
}

/// Core metadata bundle shared by `upsert` and `refresh_core_metadata`.
///
/// Collapsing the 11 scalar args into a named struct closes a real
/// correctness hole: four of the fields (`title`, `title_romaji`,
/// `title_english`, `title_native`) are all `&str` and sit next to
/// each other in the call order. Positional callers could swap any
/// two of them and neither the compiler nor the SQL would object —
/// the wrong string would just silently end up in the wrong column.
/// Named fields force callsites to be explicit.
pub struct SeriesCore<'a> {
    pub anilist_id: i64,
    pub mal_id: Option<i64>,
    pub title: &'a str,
    pub title_romaji: &'a str,
    pub title_english: &'a str,
    pub title_native: &'a str,
    pub cover_url: &'a str,
    pub format: &'a str,
    pub status: &'a str,
    pub episodes: Option<i32>,
    pub season_year: Option<i32>,
    /// Year the series finished airing, or `None` for currently-airing or
    /// unknown. Populated from AniList's `endDate.year` on the metadata
    /// fetch path; callers that build SeriesCore from providers without
    /// an end-date concept pass `None`. `upsert`/`refresh_core_metadata`
    /// use `COALESCE(?, end_year)` so a later fetch that *does* carry
    /// the year can fill in the gap without clobbering a previously-set
    /// value.
    pub end_year: Option<i32>,
}

/// Every series' folder name except row `except`'s, lowercased the way
/// SQLite's `lower()` does (ASCII only; compare with
/// `to_ascii_lowercase`): on a case-folding filesystem (macOS, an SMB
/// share) `Show` and `show` are one folder.
async fn taken_folders(
    db: &SqlitePool,
    except: Option<i64>,
) -> Result<std::collections::HashSet<String>, sqlx::Error> {
    let names: Vec<String> =
        sqlx::query_scalar("SELECT lower(folder_name) FROM series WHERE id IS NOT ?")
            .bind(except)
            .fetch_all(db)
            .await?;
    Ok(names.into_iter().collect())
}

/// `base` with `suffix`, the base cut at a character boundary so the
/// name stays within NAME_MAX (255 bytes).
fn with_suffix(base: &str, suffix: &str) -> String {
    let mut end = base.len().min(255usize.saturating_sub(suffix.len()));
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", base[..end].trim_end())
}

/// The series folder for a new row: `base`, or when another series has
/// it, `base (year)`, then `base (2)`, `base (3)`. Two series rendering
/// one name (a remake sharing its title, Hunter x Hunter 1999 and 2011,
/// under the default `{series.title}` template) used to share a folder:
/// each scan read the other's files as its own, and a delete or upgrade
/// of one could recycle the other's episodes. Only rows count, not the
/// disk, so a series added back finds its old folder. `except` is a row
/// whose own stored name is being replaced (empty or unusable) and so
/// doesn't count; `None` for a new row.
pub async fn unique_series_folder(
    db: &SqlitePool,
    base: String,
    year: Option<i32>,
    except: Option<i64>,
) -> Result<String, sqlx::Error> {
    let taken = taken_folders(db, except).await?;
    Ok(unique_folder_among(base, year, |name| {
        taken.contains(&name.to_ascii_lowercase())
    }))
}

/// The rule behind [`unique_series_folder`] over any notion of taken,
/// for a caller that already holds the library's folder names (the
/// manual-import preview shows the name a new row will get).
pub fn unique_folder_among(
    base: String,
    year: Option<i32>,
    taken: impl Fn(&str) -> bool,
) -> String {
    if !taken(&base) {
        return base;
    }
    if let Some(y) = year.filter(|y| *y > 0)
        && !base.ends_with(&format!("({y})"))
    {
        let candidate = with_suffix(&base, &format!(" ({y})"));
        if !taken(&candidate) {
            return candidate;
        }
    }
    for n in 2..1000 {
        let candidate = with_suffix(&base, &format!(" ({n})"));
        if !taken(&candidate) {
            return candidate;
        }
    }
    with_suffix(
        &base,
        &format!(" ({})", crate::services::datetime::now_unix()),
    )
}

/// Serializes [`upsert`]: its check-then-insert is only correct when no
/// other upsert runs between the check and the insert. In-process, like
/// `handlers::settings::CONFIG_WRITE_LOCK`; Ryokan is one process per
/// database.
static UPSERT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Insert or update a series based on AniList/MAL provider identity.
///
/// The AniList id decides first. The MAL id only finds the row of the
/// same series under the other provider (`get_by_mal_id_for_entry`): a
/// MAL-fallback row is promoted to the real AniList id, and a MAL
/// fallback for a series already tracked under its AniList id returns
/// that row untouched, since MAL-sourced metadata would overwrite the
/// AniList entry's own. Two AniList entries that share a MAL id stay
/// two series (#292).
///
/// One call at a time ([`UPSERT_LOCK`]). The function looks a row up,
/// picks a folder no other row has, then inserts, and two calls that
/// interleaved both ran the lookups before either insert: the same
/// AniList id added twice at once (a double click, two tabs) failed
/// the second insert on `UNIQUE(anilist_id)` and surfaced the raw SQL
/// error as a 500, and different series with one title all took the
/// same "unique" folder and then read each other's files.
pub async fn upsert(db: &SqlitePool, core: SeriesCore<'_>) -> Result<(i64, bool), sqlx::Error> {
    let _one_at_a_time = UPSERT_LOCK.lock().await;
    if let Some(existing) = get_by_anilist_id(db, core.anilist_id).await? {
        sqlx::query(
            r#"
            UPDATE series
            SET mal_id = COALESCE(?, mal_id),
                title = ?,
                title_romaji = ?,
                title_english = ?,
                title_native = ?,
                cover_url = ?,
                format = ?,
                status = ?,
                episodes = ?,
                season_year = COALESCE(?, season_year),
                end_year = COALESCE(?, end_year),
                monitor_mode = COALESCE(NULLIF(monitor_mode, ''), ?)
            WHERE id = ?
            "#,
        )
        .bind(core.mal_id)
        .bind(core.title)
        .bind(core.title_romaji)
        .bind(core.title_english)
        .bind(core.title_native)
        .bind(core.cover_url)
        .bind(core.format)
        .bind(core.status)
        .bind(core.episodes)
        .bind(core.season_year)
        .bind(core.end_year)
        .bind(default_monitor_mode(core.status).as_str())
        .bind(existing.id)
        .execute(db)
        .await?;
        return Ok((existing.id, false));
    }

    if let Some(mid) = core.mal_id
        && let Some(existing) = get_by_mal_id_for_entry(db, core.anilist_id, mid).await?
    {
        if core.anilist_id <= 0 {
            return Ok((existing.id, false));
        }
        sqlx::query(
            r#"
                UPDATE series
                SET anilist_id = ?,
                    mal_id = ?,
                    title = ?,
                    title_romaji = ?,
                    title_english = ?,
                    title_native = ?,
                    cover_url = ?,
                    format = ?,
                    status = ?,
                    episodes = ?,
                    season_year = COALESCE(?, season_year),
                    end_year = COALESCE(?, end_year),
                    monitor_mode = COALESCE(NULLIF(monitor_mode, ''), ?)
                WHERE id = ?
                "#,
        )
        .bind(core.anilist_id)
        .bind(mid)
        .bind(core.title)
        .bind(core.title_romaji)
        .bind(core.title_english)
        .bind(core.title_native)
        .bind(core.cover_url)
        .bind(core.format)
        .bind(core.status)
        .bind(core.episodes)
        .bind(core.season_year)
        .bind(core.end_year)
        .bind(default_monitor_mode(core.status).as_str())
        .bind(existing.id)
        .execute(db)
        .await?;
        return Ok((existing.id, false));
    }

    // Folder name from the series-folder template (#124), rendered in
    // the preferred title language. Applied once here and persisted;
    // later template or language changes never rename existing folders.
    let folder = {
        let prefs = crate::models::config::get_naming_prefs(db).await;
        let names = crate::services::naming::SeriesNames {
            title: core.title,
            romaji: core.title_romaji,
            english: core.title_english,
            native: core.title_native,
            year: core.season_year,
        };
        crate::services::naming::series_folder(
            &prefs.series_folder_format,
            &prefs.title_language,
            &names,
        )
    };
    let folder = unique_series_folder(db, folder, core.season_year, None).await?;

    let result = sqlx::query(
        r#"
        INSERT INTO series (anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(core.anilist_id)
    .bind(core.mal_id)
    .bind(core.title)
    .bind(core.title_romaji)
    .bind(core.title_english)
    .bind(core.title_native)
    .bind(core.cover_url)
    .bind(core.format)
    .bind(core.status)
    .bind(core.episodes)
    .bind(core.season_year)
    .bind(core.end_year)
    .bind(&folder)
    .bind(default_monitor_mode(core.status).as_str())
    .execute(db)
    .await?;

    Ok((result.last_insert_rowid(), true))
}

/// The TVDB show and season stored for a series (`set_tvdb_ids`), when
/// it has one.
pub async fn tvdb_ids(db: &SqlitePool, id: i64) -> Result<Option<(i64, i32)>, sqlx::Error> {
    let row: Option<(Option<i64>, Option<i32>)> =
        sqlx::query_as("SELECT tvdb_id, tvdb_season FROM series WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(tvdb, season)| tvdb.filter(|t| *t > 0).map(|t| (t, season.unwrap_or(1)))))
}

/// [`tvdb_ids`] for every series that has them, keyed by series id.
pub async fn all_tvdb_ids(
    db: &SqlitePool,
) -> Result<std::collections::HashMap<i64, (i64, i32)>, sqlx::Error> {
    let rows: Vec<(i64, i64, Option<i32>)> = sqlx::query_as(
        "SELECT id, tvdb_id, tvdb_season FROM series WHERE tvdb_id IS NOT NULL AND tvdb_id > 0",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, tvdb, season)| (id, (tvdb, season.unwrap_or(1))))
        .collect())
}

/// Record the TVDB show and season a series was added under through the
/// Sonarr shim, so the shim reports the id Seerr knows it by. Only the
/// first pair sticks: a later request is never allowed to move a series
/// to another show or season, which would hide it from the request that
/// added it.
pub async fn set_tvdb_ids_if_unset(
    db: &SqlitePool,
    id: i64,
    tvdb_id: i64,
    season: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE series SET tvdb_id = ?, tvdb_season = ? \
         WHERE id = ? AND COALESCE(tvdb_id, 0) <= 0",
    )
    .bind(tvdb_id)
    .bind(season)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Remove a series by its database ID.
pub async fn remove(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    remove_listing_live_grabs(db, id).await.map(|_| ())
}

/// [`remove`], answering with the live grabs (`pending` / `imported`)
/// that went with the row, so a removal that also deletes downloads
/// can take out of the client the ones recorded after it listed them.
///
/// Two things happen first. No grab for the series is left between its
/// row and its client's answer (`grabbed_torrents::close_series_gate`;
/// a grab that starts later finds the series gone and is not sent). And
/// a pack that also feeds a sibling series is handed to the sibling
/// (`grabbed_torrents::hand_shared_grabs_to_siblings`), since the
/// cascade below would take the sibling's routes with the grab's row.
/// The other way round, a sibling's pack that feeds this series is told
/// to import only what its remaining routes name
/// (`grabbed_torrents::route_only_packs_feeding`), since the cascade
/// takes this series' route out of it.
pub async fn remove_listing_live_grabs(
    db: &SqlitePool,
    id: i64,
) -> Result<Vec<crate::models::grabbed_torrents::DepartedGrab>, sqlx::Error> {
    let _closed = crate::models::grabbed_torrents::close_series_gate(id).await;
    crate::models::grabbed_torrents::hand_shared_grabs_to_siblings(db, id).await?;

    sqlx::query("DELETE FROM series_metadata_cache WHERE series_id = ?")
        .bind(id)
        .execute(db)
        .await
        .ok();

    sqlx::query("DELETE FROM series_relations_cache WHERE series_id = ?")
        .bind(id)
        .execute(db)
        .await
        .ok();
    sqlx::query("DELETE FROM series_episode_metadata WHERE series_id = ?")
        .bind(id)
        .execute(db)
        .await
        .ok();

    // Detach the rss_seen audit trail from this series before the
    // DELETE below, or the final series delete will fail with
    // "FOREIGN KEY constraint failed". Every other child table that
    // references series(id) has `ON DELETE CASCADE`, but rss_seen is
    // declared `NO ACTION` on purpose — the historical log of which
    // RSS items matched which series is useful to keep after a
    // removal, and `series_title` is stored alongside `series_id` on
    // each rss_seen row precisely so the audit trail survives the
    // FK being broken. sqlx enables `PRAGMA foreign_keys = ON` by
    // default, so even though nothing in this codebase asks for it,
    // the enforcement is live and a series with any RSS matches
    // cannot be deleted without first NULL-ing this reference.
    //
    // `.ok()` because this is a best-effort audit-trail cleanup and
    // a failure here shouldn't block the removal — if it really did
    // fail, the series DELETE below would surface the same error
    // via the FK violation and the caller would see it anyway.
    sqlx::query("UPDATE rss_seen SET series_id = NULL WHERE series_id = ?")
        .bind(id)
        .execute(db)
        .await
        .ok();

    // The live grabs and the row in one transaction, so every grab the
    // cascade takes is one the caller hears about.
    let mut tx = db.begin().await?;
    // A pack of another series that files some of its episodes under
    // this one keeps to the files its other routes name.
    crate::models::grabbed_torrents::route_only_packs_feeding(&mut tx, id).await?;
    let departed = crate::models::grabbed_torrents::take_live_for_series(&mut tx, id).await?;
    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::models::grabbed_torrents::forget_series_gate(id);
    Ok(departed)
}

/// The title of another series stored with the same folder name as row
/// `id` (case-insensitively, as [`unique_series_folder`] compares), if
/// any. New rows get their own folder, but rows written before that
/// rule can share one.
pub async fn other_series_in_folder(
    db: &SqlitePool,
    id: i64,
    folder_name: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT title FROM series WHERE lower(folder_name) = lower(?) AND id != ? \
         ORDER BY id LIMIT 1",
    )
    .bind(folder_name)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Update the folder name mapping for a series.
pub async fn update_folder(db: &SqlitePool, id: i64, folder_name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET folder_name = ? WHERE id = ?")
        .bind(folder_name)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Write a metadata refresh's detail onto the row `id`.
///
/// `core.anilist_id` is not written: the id a row is held under changes
/// only in [`upsert`], which promotes a MAL-sourced row under
/// [`UPSERT_LOCK`]. The refresh used to write it back, and what it
/// wrote was the fetched detail's id: Kitsu's own for a MAL-sourced
/// row refreshed while MAL was down, read from then on as an AniList
/// id; and the row's old sentinel when a promotion landed between the
/// refresh's read and this write, which undid the promotion.
pub async fn refresh_core_metadata(
    db: &SqlitePool,
    id: i64,
    core: SeriesCore<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE series
        SET mal_id = COALESCE(?, mal_id),
            title = ?,
            title_romaji = ?,
            title_english = ?,
            title_native = ?,
            cover_url = ?,
            format = ?,
            status = ?,
            episodes = ?,
            season_year = COALESCE(?, season_year),
            end_year = COALESCE(?, end_year)
        WHERE id = ?
        "#,
    )
    .bind(core.mal_id)
    .bind(core.title)
    .bind(core.title_romaji)
    .bind(core.title_english)
    .bind(core.title_native)
    .bind(core.cover_url)
    .bind(core.format)
    .bind(core.status)
    .bind(core.episodes)
    .bind(core.season_year)
    .bind(core.end_year)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn get_unreconciled_fallbacks(db: &SqlitePool) -> Result<Vec<Series>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, anilist_id, mal_id, title, title_romaji, title_english, title_native, cover_url, format, status, episodes, season_year, end_year, folder_name, monitor_mode, allow_upgrades, allow_pt_upgrades, custom_query_tokens, restrict_to_uploader, alternate_titles, only_groups, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season, episode_numbering, monitor_mode_manual_override, user_score, is_adult, added_at FROM series WHERE mal_id IS NOT NULL AND anilist_id < 0 ORDER BY added_at DESC",
    )
    .fetch_all(db)
    .await?;

    Ok(rows.into_iter().map(map_series_row).collect())
}

pub async fn update_monitor_mode(
    db: &SqlitePool,
    id: i64,
    monitor_mode: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET monitor_mode = ? WHERE id = ?")
        .bind(monitor_mode)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Set or clear the manual-override flag for a series's monitor_mode.
/// Called by `set_monitoring` (sets to 1 when the user picks an
/// explicit mode; clears to 0 when the user picks "Sync from AL/MAL").
/// The watch-list sync's merge step + removal-detection pass both
/// skip series where this is 1.
pub async fn update_monitor_mode_manual_override(
    db: &SqlitePool,
    id: i64,
    flag: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET monitor_mode_manual_override = ? WHERE id = ?")
        .bind(if flag { 1_i64 } else { 0_i64 })
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// #62 — write the user's personal score from the linked
/// AL/MAL account. AL's POINT_10_DECIMAL format stores fractional
/// values, so the column is REAL. Stored as `0.0` for unrated
/// (matching AL's "0 means no score" convention); the render helper
/// in `services::user_score` treats 0.0 the same as NULL and never
/// shows `You: 0`.
pub async fn update_user_score(
    db: &SqlitePool,
    id: i64,
    score: Option<f64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET user_score = ? WHERE id = ?")
        .bind(score)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Atomic write of `monitor_mode` + `monitor_mode_manual_override` in
/// a single SQLite UPDATE so a partial write can't leave the row in
/// the surprise state "new mode without the pin flag" — which would
/// silently let the next sync tick overwrite the user's choice.
/// Used by the explicit-mode branch of `set_monitoring`.
pub async fn update_monitor_mode_with_override(
    db: &SqlitePool,
    id: i64,
    monitor_mode: &str,
    flag: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE series SET monitor_mode = ?, monitor_mode_manual_override = ? WHERE id = ?",
    )
    .bind(monitor_mode)
    .bind(if flag { 1_i64 } else { 0_i64 })
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// #62 — stamp the external account that most-recently synced
/// this series. Called on every successful merge action (Created,
/// MonitorUpdated, Unchanged) so the marker stays current even if
/// the user manually adds a series that later appears on their AL
/// list. The marker is what enables removal detection on full-resync:
/// a sync-marked series whose AL id is NOT in the current fetch gets
/// downgraded to monitor_mode=None.
pub async fn stamp_synced_from(
    db: &SqlitePool,
    id: i64,
    account_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET synced_from_external_account_id = ? WHERE id = ?")
        .bind(account_id)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Lightweight projection used by the watch-list-sync removal pass.
/// Returns one row per `series` that was last synced from
/// `account_id`; the consumer compares each row's `anilist_id`
/// against the IDs in the current fetch to find missing entries.
#[derive(Debug, Clone)]
pub struct SyncedSeriesRow {
    pub id: i64,
    pub anilist_id: i64,
    pub mal_id: Option<i64>,
    pub monitor_mode: String,
    pub monitor_mode_manual_override: bool,
}

pub async fn list_synced_from(
    db: &SqlitePool,
    account_id: i64,
) -> Result<Vec<SyncedSeriesRow>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, anilist_id, mal_id, monitor_mode, monitor_mode_manual_override FROM series \
         WHERE synced_from_external_account_id = ?",
    )
    .bind(account_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| SyncedSeriesRow {
            id: r.get("id"),
            anilist_id: r.get("anilist_id"),
            mal_id: r.try_get("mal_id").ok().flatten(),
            monitor_mode: r
                .try_get("monitor_mode")
                .unwrap_or_else(|_| "future".to_string()),
            monitor_mode_manual_override: r
                .try_get::<i64, _>("monitor_mode_manual_override")
                .map(|v| v != 0)
                .unwrap_or(false),
        })
        .collect())
}

/// Toggle the per-series upgrade opt-in. When false the upgrade scanner
/// in `services::upgrade` skips this series entirely.
pub async fn update_allow_upgrades(
    db: &SqlitePool,
    id: i64,
    allow: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET allow_upgrades = ? WHERE id = ?")
        .bind(if allow { 1_i64 } else { 0_i64 })
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Issue #28 — toggle the per-series PT upgrade opt-in. When
/// false (the default), the upgrade sweep won't accept a private-
/// tracker release as the chosen upgrade for this series. Initial
/// grabs and manual-search grabs aren't gated.
/// Stamp AniList's `isAdult` on the row. Called from the metadata
/// refresh, which is the only path that holds a full `AnimeDetail`.
pub async fn set_is_adult(db: &SqlitePool, id: i64, is_adult: bool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET is_adult = ? WHERE id = ?")
        .bind(is_adult as i64)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn update_allow_pt_upgrades(
    db: &SqlitePool,
    id: i64,
    allow: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET allow_pt_upgrades = ? WHERE id = ?")
        .bind(if allow { 1_i64 } else { 0_i64 })
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// #30 — Store the cumulative-prior-episodes offset and where it came
/// from (#303), as `anime_relations::cumulative_prior_episodes` decided
/// them. Called by `metadata_sync::refresh_series_metadata` after
/// relations are cached, by the grab-time hydration in
/// `handlers::library::reconcile`, and by the boot pass
/// `metadata_sync::apply_split_offsets`.
///
/// `known` says the value came from a curated rule or an authoritative
/// AniList detail (not a MAL / Kitsu fallback whose relations the walk
/// never saw); it flips `cumulative_offset_known` on and never off, so
/// `{episode.absolute}` renders only once the season chain is real.
/// `tag_season` is the TVDB season a split was confirmed in (`None` for
/// every other source), stored as `cumulative_offset_season`.
pub async fn update_cumulative_prior_episodes(
    db: &SqlitePool,
    id: i64,
    offset: i32,
    source: crate::services::numbering::OffsetSource,
    tag_season: Option<i32>,
    known: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = ?, cumulative_offset_source = ?, \
         cumulative_offset_season = ?, \
         cumulative_offset_known = CASE WHEN ? THEN 1 ELSE cumulative_offset_known END \
         WHERE id = ?",
    )
    .bind(offset)
    .bind(source.as_str())
    .bind(tag_season)
    .bind(known)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// #23 / #303 / #330 — [`update_search_overrides`] and, when the form
/// carried them, the series' own release group filter (`only_groups`,
/// stored as `group_filter::normalize_group_list` writes it) and the
/// episode numbering choice, in one transaction: a failed second write
/// must not leave the first saved behind a "Failed to save" pill.
pub async fn update_search_overrides_and_numbering(
    db: &SqlitePool,
    id: i64,
    custom_query_tokens: &str,
    restrict_to_uploader: &str,
    alternate_titles: &str,
    only_groups: Option<&str>,
    numbering: Option<crate::services::numbering::NumberingSetting>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE series SET custom_query_tokens = ?, restrict_to_uploader = ?, alternate_titles = ? WHERE id = ?",
    )
    .bind(custom_query_tokens.trim())
    .bind(restrict_to_uploader.trim())
    .bind(normalize_alternate_titles(alternate_titles))
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if let Some(groups) = only_groups {
        sqlx::query("UPDATE series SET only_groups = ? WHERE id = ?")
            .bind(crate::services::group_filter::normalize_group_list(groups))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(setting) = numbering {
        sqlx::query("UPDATE series SET episode_numbering = ? WHERE id = ?")
            .bind(setting.as_str())
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// #303 — Store the user's episode numbering choice from the series
/// page. Unknown values store as automatic (empty), the way
/// `NumberingSetting::from_str` reads them.
pub async fn update_episode_numbering(
    db: &SqlitePool,
    id: i64,
    setting: crate::services::numbering::NumberingSetting,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET episode_numbering = ? WHERE id = ?")
        .bind(setting.as_str())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The series' absolute-numbering offset (`cumulative_prior_episodes`)
/// once a refresh or first grab has written it, else `None`. The
/// `{episode.absolute}` naming token renders nothing for `None`: the
/// column defaults to 0 for a sequel whose PREQUEL chain is not
/// hydrated yet, and a wrong absolute number in a file name is worse
/// than no number.
pub async fn absolute_offset_if_known(
    db: &SqlitePool,
    id: i64,
) -> Result<Option<i32>, sqlx::Error> {
    let row: Option<(i32, i64)> = sqlx::query_as(
        "SELECT cumulative_prior_episodes, COALESCE(cumulative_offset_known, 0) FROM series WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(|(offset, known)| (known != 0).then_some(offset)))
}

/// #23 — Update the per-series search overrides. Empty strings clear
/// the override and make the series fall back to the global defaults
/// in `config.default_custom_query_tokens` / `default_restrict_to_uploader`.
pub async fn update_search_overrides(
    db: &SqlitePool,
    id: i64,
    custom_query_tokens: &str,
    restrict_to_uploader: &str,
    alternate_titles: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE series SET custom_query_tokens = ?, restrict_to_uploader = ?, alternate_titles = ? WHERE id = ?",
    )
        .bind(custom_query_tokens.trim())
        .bind(restrict_to_uploader.trim())
        .bind(normalize_alternate_titles(alternate_titles))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub fn default_monitor_mode(status: &str) -> MonitorMode {
    let upper = status.trim().to_ascii_uppercase();
    match upper.as_str() {
        "FINISHED" | "FINISHED_AIRING" | "CANCELLED" => MonitorMode::Missing,
        _ => MonitorMode::Future,
    }
}

/// One title per line, trimmed, blank lines dropped, duplicates
/// removed, in the order written.
pub fn parse_alternate_titles(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            continue;
        }
        out.push(t.to_string());
    }
    out
}

/// The stored form of the alternate-titles field: the parsed list
/// joined with newlines.
pub fn normalize_alternate_titles(raw: &str) -> String {
    parse_alternate_titles(raw).join("\n")
}

impl Series {
    pub fn alternate_title_list(&self) -> Vec<String> {
        parse_alternate_titles(&self.alternate_titles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The upgrade search walks the never-checked series first (newest
    /// added first, as before), then the one checked longest ago.
    #[tokio::test]
    async fn the_upgrade_search_starts_with_the_least_recently_checked_series() {
        let db = crate::test_support::in_memory_pool().await;
        let a = crate::test_support::seed_series(&db, 1, "A").await;
        let b = crate::test_support::seed_series(&db, 2, "B").await;
        for (id, added) in [(a, "2026-01-02 00:00:00"), (b, "2026-01-01 00:00:00")] {
            sqlx::query("UPDATE series SET added_at = ? WHERE id = ?")
                .bind(added)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        let order = async || -> Vec<i64> {
            let rows = upgrade_check_order(&db).await.unwrap();
            rows.into_iter().map(|(id, _)| id).collect()
        };
        assert_eq!(order().await, [a, b]);

        stamp_upgrade_checked(&db, a).await.unwrap();
        assert_eq!(order().await, [b, a]);

        // B checked a day after A: A, checked longest ago, comes first.
        stamp_upgrade_checked(&db, b).await.unwrap();
        sqlx::query(
            "UPDATE series SET upgrade_checked_at = upgrade_checked_at + 86400 WHERE id = ?",
        )
        .bind(b)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(order().await, [a, b]);

        // A series never checked comes before both.
        let c = crate::test_support::seed_series(&db, 3, "C").await;
        assert_eq!(order().await, [c, a, b]);
        let rows = upgrade_check_order(&db).await.unwrap();
        let stamped = rows[1].1;
        let now = crate::services::datetime::now_unix();
        assert!(
            stamped.is_some_and(|t| (now - 60..=now).contains(&t)),
            "{stamped:?}"
        );

        // A stamp put back: B's turn as it was before it was stamped.
        restore_upgrade_checked(&db, b, None).await.unwrap();
        assert_eq!(order().await, [c, b, a]);
        restore_upgrade_checked(&db, b, rows[2].1).await.unwrap();
        assert_eq!(upgrade_check_order(&db).await.unwrap(), rows);
    }

    #[tokio::test]
    async fn a_series_sharing_another_ones_title_gets_its_own_folder() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let core = |anilist_id, year| SeriesCore {
            anilist_id,
            mal_id: None,
            title: "Hunter x Hunter",
            title_romaji: "Hunter x Hunter",
            title_english: "Hunter x Hunter",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(62),
            season_year: Some(year),
            end_year: None,
        };
        let folder = |id: i64| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT folder_name FROM series WHERE id = ?")
                    .bind(id)
                    .fetch_one(&db)
                    .await
                    .unwrap()
            }
        };
        let (old, _) = upsert(&db, core(136, 1999)).await.unwrap();
        let (new, _) = upsert(&db, core(11061, 2011)).await.unwrap();
        let (third, _) = upsert(&db, core(99999, 2011)).await.unwrap();
        assert_eq!(folder(old).await, "Hunter x Hunter");
        assert_eq!(folder(new).await, "Hunter x Hunter (2011)");
        assert_eq!(folder(third).await, "Hunter x Hunter (2)");
        // Re-upserting an existing series keeps its folder.
        upsert(&db, core(11061, 2011)).await.unwrap();
        assert_eq!(folder(new).await, "Hunter x Hunter (2011)");
    }

    /// A file-backed pool: the races below need more than one
    /// connection, and `sqlite::memory:` gives each its own database.
    async fn file_pool() -> (SqlitePool, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("series.db"))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(10));
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .unwrap();
        crate::models::migrate(&db).await.unwrap();
        (db, dir)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_same_series_added_at_once_is_one_row_and_no_error() {
        // Dogfood a9 #2: 4 concurrent identical adds answered one 200
        // and three 500s with `UNIQUE constraint failed:
        // series.anilist_id`.
        let (db, _dir) = file_pool().await;
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { upsert(&db, core_ids(4242, None, "Twice")).await })
            })
            .collect();
        let mut created = 0;
        let mut ids = std::collections::HashSet::new();
        for task in tasks {
            let (id, was_created) = task.await.unwrap().expect("no upsert fails");
            ids.insert(id);
            created += usize::from(was_created);
        }
        assert_eq!(created, 1, "one call inserts, the rest update");
        assert_eq!(ids.len(), 1);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn series_sharing_a_title_added_at_once_each_get_their_own_folder() {
        // Dogfood a2 #3: 16 different entries all titled "Race", added
        // together, all took the folder `Race`.
        let (db, _dir) = file_pool().await;
        let tasks: Vec<_> = (0..16)
            .map(|i| {
                let db = db.clone();
                tokio::spawn(async move { upsert(&db, core_ids(5000 + i, None, "Race")).await })
            })
            .collect();
        for task in tasks {
            task.await.unwrap().expect("no upsert fails");
        }
        let folders: Vec<String> = sqlx::query_scalar("SELECT folder_name FROM series")
            .fetch_all(&db)
            .await
            .unwrap();
        let distinct: std::collections::HashSet<String> =
            folders.iter().map(|f| f.to_lowercase()).collect();
        assert_eq!(folders.len(), 16);
        assert_eq!(distinct.len(), 16, "{folders:?}");
    }

    fn core_ids<'a>(anilist_id: i64, mal_id: Option<i64>, title: &'a str) -> SeriesCore<'a> {
        SeriesCore {
            anilist_id,
            mal_id,
            title,
            title_romaji: title,
            title_english: title,
            title_native: "",
            cover_url: "",
            format: "ONA",
            status: "FINISHED",
            episodes: Some(1),
            season_year: Some(2026),
            end_year: None,
        }
    }

    #[tokio::test]
    async fn anilist_entries_sharing_a_mal_id_stay_two_series() {
        // #292: Steel Ball Run's stages are two AniList entries on MAL
        // 61469. The second used to take over the first's row.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let (first, created) = upsert(&db, core_ids(190327, Some(61469), "1st STAGE"))
            .await
            .unwrap();
        assert!(created);
        let (second, created) = upsert(&db, core_ids(210482, Some(61469), "2nd - 3rd STAGE"))
            .await
            .unwrap();
        assert!(created);
        assert_ne!(first, second);
        let row = get_by_id(&db, first).await.unwrap().unwrap();
        assert_eq!((row.anilist_id, row.title.as_str()), (190327, "1st STAGE"));
        // The AniList id finds each one; a MAL-only lookup gets the
        // oldest; an AniList entry never finds its sibling by MAL id.
        assert_eq!(get_by_mal_id(&db, 61469).await.unwrap().unwrap().id, first);
        assert!(
            get_by_mal_id_for_entry(&db, 210482, 61469)
                .await
                .unwrap()
                .is_none()
        );
        // A MAL-fallback add of the shared entry lands on a tracked row
        // and leaves its AniList metadata alone.
        let (fallback, created) = upsert(&db, core_ids(-61469, Some(61469), "STEEL BALL RUN"))
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(fallback, first);
        let row = get_by_id(&db, first).await.unwrap().unwrap();
        assert_eq!((row.anilist_id, row.title.as_str()), (190327, "1st STAGE"));
    }

    /// The metadata refresh reads a row, asks a provider, and writes
    /// the answer back. What it holds by then can be the row as it was
    /// before a promotion, or a detail under another provider's id
    /// (Kitsu's, for a MAL-sourced row while MAL is down). Neither is
    /// written to the id column.
    #[tokio::test]
    async fn a_refresh_writes_the_detail_and_never_the_id() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let (id, _) = upsert(&db, core_ids(-61469, Some(61469), "STEEL BALL RUN"))
            .await
            .unwrap();

        refresh_core_metadata(&db, id, core_ids(4242, Some(61469), "From Kitsu"))
            .await
            .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!((row.anilist_id, row.title.as_str()), (-61469, "From Kitsu"));

        // Promoted while a refresh that read the MAL row was in flight.
        upsert(&db, core_ids(190327, Some(61469), "1st STAGE"))
            .await
            .unwrap();
        refresh_core_metadata(&db, id, core_ids(-61469, Some(61469), "Stale Read"))
            .await
            .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!((row.anilist_id, row.title.as_str()), (190327, "Stale Read"));
    }

    #[tokio::test]
    async fn a_mal_fallback_row_is_promoted_to_its_anilist_id() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let (fallback, _) = upsert(&db, core_ids(-61469, Some(61469), "STEEL BALL RUN"))
            .await
            .unwrap();
        let (promoted, created) = upsert(&db, core_ids(190327, Some(61469), "1st STAGE"))
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(promoted, fallback);
        let row = get_by_id(&db, fallback).await.unwrap().unwrap();
        assert_eq!((row.anilist_id, row.title.as_str()), (190327, "1st STAGE"));
        // The sibling is a new series, not the promoted row again.
        let (sibling, created) = upsert(&db, core_ids(210482, Some(61469), "2nd - 3rd STAGE"))
            .await
            .unwrap();
        assert!(created);
        assert_ne!(sibling, fallback);
    }

    #[tokio::test]
    async fn a_regenerated_folder_skips_other_rows_but_not_its_own() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let other = crate::test_support::seed_series(&db, 1, "Unknown Series").await;
        let own = crate::test_support::seed_series(&db, 2, "Own").await;
        update_folder(&db, own, "..").await.unwrap();
        // Another row has the name, compared case-insensitively.
        let name = unique_series_folder(&db, "unknown series".into(), None, Some(own))
            .await
            .unwrap();
        assert_eq!(name, "unknown series (2)");
        // The row being renamed doesn't block its own name.
        let name = unique_series_folder(&db, "Unknown Series".into(), None, Some(other))
            .await
            .unwrap();
        assert_eq!(name, "Unknown Series");
    }

    #[test]
    fn a_suffixed_folder_stays_within_name_max() {
        let long = "あ".repeat(85); // 255 bytes
        let name = with_suffix(&long, " (2011)");
        assert!(name.len() <= 255, "{}", name.len());
        assert!(name.ends_with(" (2011)"));
    }

    /// Regression test for the "Remove from Library → generic error, no
    /// log" bug. `rss_seen` is the only table referencing `series(id)`
    /// without `ON DELETE CASCADE`; once RSS sync has matched any item
    /// to a series, the parent DELETE fails the FK constraint (sqlx
    /// enables `PRAGMA foreign_keys = ON` by default) and the remove
    /// handler returns 500 with "FOREIGN KEY constraint failed" — a
    /// message the frontend swallows, showing a generic "Error" on the
    /// button.
    ///
    /// The fix NULL-es out `rss_seen.series_id` inside `series::remove`
    /// before the parent DELETE, detaching the audit trail so the
    /// constraint is satisfied while preserving the rss_seen rows
    /// themselves (they keep `series_title` so the historical log
    /// remains useful).
    #[tokio::test]
    async fn remove_succeeds_when_rss_seen_rows_reference_series() {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("full migrate");

        // Seed a minimal series row. Only `anilist_id` and `title` are
        // NOT NULL; everything else takes its column default.
        let series_id: i64 =
            sqlx::query_scalar("INSERT INTO series (anilist_id, title) VALUES (?, ?) RETURNING id")
                .bind(188388_i64)
                .bind("DIGIMON BEATBREAK")
                .fetch_one(&db)
                .await
                .expect("insert series");

        // Seed a couple of rss_seen rows that reference it — one
        // "grabbed", one "skipped" — so the audit trail has meaningful
        // content to survive the removal. The `item_key` UNIQUE index
        // forces the keys to differ.
        for (i, decision) in ["grabbed", "skipped"].iter().enumerate() {
            sqlx::query(
                "INSERT INTO rss_seen (item_key, title, link, series_id, series_title, group_name, is_batch, decision, reason)
                 VALUES (?, ?, ?, ?, ?, ?, 0, ?, '')",
            )
            .bind(format!("beatbreak-item-{}", i))
            .bind("[Judas] Digimon Beatbreak - S01E26")
            .bind("https://nyaa.si/view/stub")
            .bind(series_id)
            .bind("DIGIMON BEATBREAK")
            .bind("Judas")
            .bind(*decision)
            .execute(&db)
            .await
            .expect("insert rss_seen");
        }

        // Before the fix: this fails with "FOREIGN KEY constraint failed"
        // because the rss_seen rows still point at series_id with no
        // CASCADE to clear them. After the fix: the UPDATE inside
        // series::remove NULL-es those rows first, then the parent
        // DELETE succeeds cleanly.
        remove(&db, series_id)
            .await
            .expect("series::remove should succeed");

        // The series row is gone.
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .expect("count series");
        assert_eq!(remaining, 0, "series row should be deleted");

        // The rss_seen rows SURVIVE — the audit trail is preserved on
        // purpose — but their series_id is now NULL, and series_title
        // still carries the human-readable label for after-the-fact
        // inspection.
        let rss_rows: Vec<(Option<i64>, String, String)> =
            sqlx::query_as("SELECT series_id, series_title, decision FROM rss_seen ORDER BY id")
                .fetch_all(&db)
                .await
                .expect("fetch rss_seen");
        assert_eq!(rss_rows.len(), 2, "rss_seen rows should survive removal");
        for (id, title, _decision) in &rss_rows {
            assert!(id.is_none(), "series_id should be NULL after removal");
            assert_eq!(title, "DIGIMON BEATBREAK", "series_title preserved");
        }
    }

    #[tokio::test]
    async fn set_is_adult_round_trips_through_the_row() {
        // Issue #219 — the column defaults to 0 for existing rows and
        // is stamped only by the metadata refresh.
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("full migrate");
        let id: i64 =
            sqlx::query_scalar("INSERT INTO series (anilist_id, title) VALUES (?, ?) RETURNING id")
                .bind(21521_i64)
                .bind("Kowaremono: Risa THE ANIMATION")
                .fetch_one(&db)
                .await
                .expect("insert series");

        let row = get_by_id(&db, id).await.expect("query").expect("row");
        assert!(!row.is_adult, "fresh rows read as not adult");

        set_is_adult(&db, id, true).await.expect("stamp");
        let row = get_by_id(&db, id).await.expect("query").expect("row");
        assert!(row.is_adult);

        set_is_adult(&db, id, false).await.expect("clear");
        let row = get_by_id(&db, id).await.expect("query").expect("row");
        assert!(!row.is_adult);
    }

    #[test]
    fn alternate_titles_parse_one_per_line_trimmed_and_deduped() {
        let raw = "  Deluxe Show \n\nDELUXE SHOW\nOther Name\n";
        assert_eq!(
            parse_alternate_titles(raw),
            vec!["Deluxe Show".to_string(), "Other Name".to_string()]
        );
        assert_eq!(normalize_alternate_titles(raw), "Deluxe Show\nOther Name");
        assert!(parse_alternate_titles("   \n").is_empty());
    }
}

#[cfg(test)]
mod absolute_offset_tests {
    use super::*;
    use crate::services::numbering::{NumberingSetting, OffsetSource, Reading};
    use crate::test_support::{in_memory_pool, seed_series};

    #[tokio::test]
    async fn offset_is_unknown_until_written_then_known() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Show").await;
        assert_eq!(absolute_offset_if_known(&db, id).await.unwrap(), None);
        // A degraded write (MAL fallback, no relations seen) stores the
        // number but does not make it known.
        update_cumulative_prior_episodes(&db, id, 0, OffsetSource::Walk, None, false)
            .await
            .unwrap();
        assert_eq!(absolute_offset_if_known(&db, id).await.unwrap(), None);
        update_cumulative_prior_episodes(&db, id, 0, OffsetSource::Walk, None, true)
            .await
            .unwrap();
        assert_eq!(absolute_offset_if_known(&db, id).await.unwrap(), Some(0));
        update_cumulative_prior_episodes(&db, id, 12, OffsetSource::Walk, None, true)
            .await
            .unwrap();
        assert_eq!(absolute_offset_if_known(&db, id).await.unwrap(), Some(12));
        // Known never flips back off.
        update_cumulative_prior_episodes(&db, id, 12, OffsetSource::Walk, None, false)
            .await
            .unwrap();
        assert_eq!(absolute_offset_if_known(&db, id).await.unwrap(), Some(12));
        assert_eq!(absolute_offset_if_known(&db, id + 1).await.unwrap(), None);
    }

    /// #303: the offset's source and the user's choice round-trip
    /// through the row and resolve into one reading.
    #[tokio::test]
    async fn numbering_round_trips_through_the_row() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 210482, "STEEL BALL RUN 2nd - 3rd STAGE").await;
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.numbering().reading, Reading::Relative);

        update_cumulative_prior_episodes(&db, id, 1, OffsetSource::Split, Some(6), true)
            .await
            .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.cumulative_offset_source, "split");
        assert_eq!(row.cumulative_offset_season, Some(6));
        assert_eq!(row.numbering().tag_season, Some(6));
        assert_eq!(row.numbering().offset, 1);
        assert_eq!(row.numbering().reading, Reading::Absolute);

        update_episode_numbering(&db, id, NumberingSetting::AniList)
            .await
            .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.episode_numbering, "anilist");
        assert_eq!(row.numbering().reading, Reading::Relative);

        // Every read carries the new columns too.
        let all = get_all(&db).await.unwrap();
        assert_eq!(all[0].episode_numbering, "anilist");
        assert_eq!(all[0].cumulative_offset_source, "split");
        assert_eq!(all[0].cumulative_offset_season, Some(6));
        for row in [
            get_by_anilist_id(&db, 210482).await.unwrap().unwrap(),
            get_by_anilist_ids(&db, &[210482])
                .await
                .unwrap()
                .remove(&210482)
                .unwrap(),
        ] {
            assert_eq!(
                row.numbering(),
                get_by_id(&db, id).await.unwrap().unwrap().numbering()
            );
        }
    }
}
