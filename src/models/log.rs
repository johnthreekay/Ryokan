use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

/// Log levels, ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Trace => "trace",
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "trace" => LogLevel::Trace,
            "debug" => LogLevel::Debug,
            "warn" => LogLevel::Warn,
            "error" => LogLevel::Error,
            _ => LogLevel::Info,
        }
    }

    /// Severity 0 (trace) to 4 (error), for the `logs` table's write floor.
    pub fn severity(&self) -> u8 {
        match self {
            LogLevel::Trace => 0,
            LogLevel::Debug => 1,
            LogLevel::Info => 2,
            LogLevel::Warn => 3,
            LogLevel::Error => 4,
        }
    }
}

/// Categories for log entries, matching the major subsystems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogCategory {
    Search,
    Grab,
    AutoSearch,
    Nyaa,
    AniList,
    Jikan,
    /// Kitsu, the last metadata fallback.
    Kitsu,
    /// Every download client. Stored as `download_client`; the legacy
    /// `qbit` string still parses to it.
    DownloadClient,
    Jellyfin,
    Media,
    Library,
    Auth,
    System,
    PostProcess,
    /// Source and quality classification.
    Quality,
    /// Per-candidate release scoring breakdowns.
    Scoring,
    /// AniList / MAL account linking, token refresh and watch-list sync.
    ExternalSync,
    /// RSS sync across Nyaa, indexer feeds and direct feeds.
    Rss,
    /// Outbound notification sends.
    Notifications,
}

impl LogCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            LogCategory::Search => "search",
            LogCategory::Grab => "grab",
            LogCategory::AutoSearch => "auto_search",
            LogCategory::Nyaa => "nyaa",
            LogCategory::AniList => "anilist",
            LogCategory::Jikan => "jikan",
            LogCategory::Kitsu => "kitsu",
            LogCategory::DownloadClient => "download_client",
            LogCategory::Jellyfin => "jellyfin",
            LogCategory::Media => "media",
            LogCategory::Library => "library",
            LogCategory::Auth => "auth",
            LogCategory::System => "system",
            LogCategory::PostProcess => "post_process",
            LogCategory::Quality => "quality",
            LogCategory::Scoring => "scoring",
            LogCategory::ExternalSync => "external_sync",
            LogCategory::Rss => "rss",
            LogCategory::Notifications => "notifications",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "search" => Some(LogCategory::Search),
            "grab" => Some(LogCategory::Grab),
            "auto_search" => Some(LogCategory::AutoSearch),
            "nyaa" => Some(LogCategory::Nyaa),
            "anilist" => Some(LogCategory::AniList),
            "jikan" => Some(LogCategory::Jikan),
            "kitsu" => Some(LogCategory::Kitsu),
            // Legacy name, kept so old bookmarked filter URLs resolve.
            "qbit" | "download_client" => Some(LogCategory::DownloadClient),
            "jellyfin" => Some(LogCategory::Jellyfin),
            "media" => Some(LogCategory::Media),
            "library" => Some(LogCategory::Library),
            "auth" => Some(LogCategory::Auth),
            "system" => Some(LogCategory::System),
            "post_process" => Some(LogCategory::PostProcess),
            "quality" => Some(LogCategory::Quality),
            "scoring" => Some(LogCategory::Scoring),
            "external_sync" => Some(LogCategory::ExternalSync),
            "rss" => Some(LogCategory::Rss),
            "notifications" => Some(LogCategory::Notifications),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            LogCategory::Search => "Search",
            LogCategory::Grab => "Grab",
            LogCategory::AutoSearch => "Auto Search",
            LogCategory::Nyaa => "Nyaa",
            LogCategory::AniList => "AniList",
            LogCategory::Jikan => "Jikan",
            LogCategory::Kitsu => "Kitsu",
            LogCategory::DownloadClient => "Download Client",
            LogCategory::Jellyfin => "Media Server",
            LogCategory::Media => "Media",
            LogCategory::Library => "Library",
            LogCategory::Auth => "Auth",
            LogCategory::System => "System",
            LogCategory::PostProcess => "Post-Process",
            LogCategory::Quality => "Quality",
            LogCategory::Scoring => "Scoring",
            LogCategory::ExternalSync => "External Sync",
            LogCategory::Rss => "RSS",
            LogCategory::Notifications => "Notifications",
        }
    }
}

/// A single log entry as stored in the database.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LogEntry {
    pub id: i64,
    pub timestamp: String,
    pub level: String,
    pub category: String,
    /// The category's display name (`Download Client` for
    /// `download_client`); the slug itself for anything unknown.
    pub category_label: String,
    pub message: String,
    pub detail: String,
}

/// Display name for a stored category slug, falling back to the slug.
pub fn category_display_label(slug: &str) -> String {
    LogCategory::from_str(slug)
        .map(|c| c.label().to_string())
        .unwrap_or_else(|| slug.to_string())
}

/// Query parameters for fetching logs.
pub struct LogQuery {
    pub level: Option<String>,
    pub category: Option<String>,
    pub search: Option<String>,
    /// The time range, both ends included, as [`time_bound`] wrote
    /// them: the stored timestamp's own form, so SQLite compares text.
    pub from: Option<String>,
    pub to: Option<String>,
    pub limit: i64,
    /// Rows to skip before `limit`: `(page - 1) * page_size`.
    pub offset: i64,
    pub before_id: Option<i64>,
}

/// One end of the Logs page's time range, in the stored timestamp form
/// (`YYYY-MM-DD HH:MM:SS`, UTC).
///
/// Takes a date, or a date and a time to the minute or second with a space
/// or a `T` between (a `datetime-local` field posts `2026-12-09T19:30`).
/// What is left out is rounded outward: to the start of the day or minute,
/// or its end when `end` is set. Anything else is `None` (no bound).
pub fn time_bound(text: &str, end: bool) -> Option<String> {
    let text = text.trim().replace('T', " ");
    let full = match text.len() {
        10 => format!("{text} {}", if end { "23:59:59" } else { "00:00:00" }),
        16 => format!("{text}:{}", if end { "59" } else { "00" }),
        19 => text,
        _ => return None,
    };
    crate::services::datetime::parse_sqlite(&full).map(crate::services::datetime::format_sqlite)
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            level: None,
            category: None,
            search: None,
            from: None,
            to: None,
            limit: 200,
            offset: 0,
            before_id: None,
        }
    }
}

/// Insert a log entry.
pub async fn insert(
    db: &SqlitePool,
    level: LogLevel,
    category: LogCategory,
    message: &str,
    detail: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO logs (level, category, message, detail) VALUES (?, ?, ?, ?)")
        .bind(level.as_str())
        .bind(category.as_str())
        .bind(message)
        .bind(detail)
        .execute(db)
        .await?;
    Ok(())
}

/// A dynamically bound parameter. Integers stay `i64`: an integer column
/// compared against a text bind goes through affinity coercion and can
/// lose its index.
enum BindValue {
    Int(i64),
    Text(String),
}

/// The `WHERE` tail shared by [`query`] and [`count_filtered`], so a page
/// and its count never disagree about a filter.
fn filter_clause(params: &LogQuery) -> (String, Vec<BindValue>) {
    let mut sql = String::new();
    let mut binds: Vec<BindValue> = Vec::new();

    if let Some(ref level) = params.level {
        let levels = levels_at_or_above(level);
        if !levels.is_empty() {
            let placeholders: Vec<&str> = levels.iter().map(|_| "?").collect();
            sql.push_str(&format!(" AND level IN ({})", placeholders.join(",")));
            for l in levels {
                binds.push(BindValue::Text(l));
            }
        }
    }

    if let Some(ref cat) = params.category {
        sql.push_str(" AND category = ?");
        binds.push(BindValue::Text(cat.clone()));
    }

    if let Some(ref search) = params.search {
        sql.push_str(" AND (message LIKE ? OR detail LIKE ?)");
        let pattern = format!("%{}%", search);
        binds.push(BindValue::Text(pattern.clone()));
        binds.push(BindValue::Text(pattern));
    }

    if let Some(ref from) = params.from {
        sql.push_str(" AND timestamp >= ?");
        binds.push(BindValue::Text(from.clone()));
    }

    if let Some(ref to) = params.to {
        sql.push_str(" AND timestamp <= ?");
        binds.push(BindValue::Text(to.clone()));
    }

    if let Some(before) = params.before_id {
        sql.push_str(" AND id < ?");
        binds.push(BindValue::Int(before));
    }

    (sql, binds)
}

/// How many entries match the query's filters, ignoring limit and offset.
pub async fn count_filtered(db: &SqlitePool, params: &LogQuery) -> Result<i64, sqlx::Error> {
    let (clause, binds) = filter_clause(params);
    let sql = format!("SELECT COUNT(*) FROM logs WHERE 1=1{clause}");
    let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
    for b in &binds {
        q = match b {
            BindValue::Int(i) => q.bind(*i),
            BindValue::Text(t) => q.bind(t.clone()),
        };
    }
    q.fetch_one(db).await
}

/// Query log entries with optional filters. Returns newest first.
pub async fn query(db: &SqlitePool, params: &LogQuery) -> Result<Vec<LogEntry>, sqlx::Error> {
    let (clause, mut binds) = filter_clause(params);
    let mut sql = format!(
        "SELECT id, timestamp, level, category, message, detail FROM logs WHERE 1=1{clause}"
    );

    sql.push_str(" ORDER BY id DESC LIMIT ? OFFSET ?");
    binds.push(BindValue::Int(params.limit));
    binds.push(BindValue::Int(params.offset.max(0)));

    let rows: Vec<(i64, String, String, String, String, String)> =
        build_dynamic_query(&sql, &binds, db).await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, timestamp, level, category, message, detail)| LogEntry {
                id,
                timestamp,
                level,
                category_label: category_display_label(&category),
                category,
                message,
                detail,
            },
        )
        .collect())
}

/// Delete logs older than `days` days. Returns the rows deleted.
pub async fn cleanup(db: &SqlitePool, days: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM logs WHERE timestamp < datetime('now', ?)")
        .bind(format!("-{} days", days))
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Total log count.
pub async fn count(db: &SqlitePool) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM logs")
        .fetch_one(db)
        .await?;
    Ok(row.0)
}

/// Most recent log id, 0 when empty. Only tests use it.
#[allow(dead_code)]
pub async fn latest_id(db: &SqlitePool) -> Result<i64, sqlx::Error> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT MAX(id) FROM logs")
        .fetch_optional(db)
        .await?;
    Ok(row.map(|r| r.0).unwrap_or(0))
}

/// Entries newer than `after_id`, for the live poll, filtered as the
/// page is so it only receives rows it would show. `level` means "at or
/// above"; an empty `category` or `search` is no filter.
pub async fn entries_after(
    db: &SqlitePool,
    after_id: i64,
    limit: i64,
    level: Option<&str>,
    category: Option<&str>,
    search: Option<&str>,
    range: (Option<&str>, Option<&str>),
) -> Result<Vec<LogEntry>, sqlx::Error> {
    let mut sql = String::from(
        "SELECT id, timestamp, level, category, message, detail FROM logs WHERE id > ?",
    );
    let mut binds: Vec<BindValue> = vec![BindValue::Int(after_id)];

    if let Some(l) = level {
        let levels = levels_at_or_above(l);
        if !levels.is_empty() {
            let placeholders: Vec<&str> = levels.iter().map(|_| "?").collect();
            sql.push_str(&format!(" AND level IN ({})", placeholders.join(",")));
            for lv in levels {
                binds.push(BindValue::Text(lv));
            }
        }
    }

    if let Some(cat) = category.filter(|c| !c.is_empty()) {
        sql.push_str(" AND category = ?");
        binds.push(BindValue::Text(cat.to_string()));
    }

    if let Some(needle) = search.filter(|s| !s.is_empty()) {
        sql.push_str(" AND (message LIKE ? OR detail LIKE ?)");
        let pattern = format!("%{needle}%");
        binds.push(BindValue::Text(pattern.clone()));
        binds.push(BindValue::Text(pattern));
    }

    // With the range's end in the past the poll finds nothing, which is
    // right: a new entry is outside what the page shows.
    if let Some(from) = range.0 {
        sql.push_str(" AND timestamp >= ?");
        binds.push(BindValue::Text(from.to_string()));
    }
    if let Some(to) = range.1 {
        sql.push_str(" AND timestamp <= ?");
        binds.push(BindValue::Text(to.to_string()));
    }

    sql.push_str(" ORDER BY id DESC LIMIT ?");
    binds.push(BindValue::Int(limit));

    let rows = build_dynamic_query(&sql, &binds, db).await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, timestamp, level, category, message, detail)| LogEntry {
                id,
                timestamp,
                level,
                category_label: category_display_label(&category),
                category,
                message,
                detail,
            },
        )
        .collect())
}

fn levels_at_or_above(level: &str) -> Vec<String> {
    let all = ["trace", "debug", "info", "warn", "error"];
    let idx = all
        .iter()
        .position(|l| l.eq_ignore_ascii_case(level))
        .unwrap_or(0);
    all[idx..].iter().map(|s| s.to_string()).collect()
}

/// Run a query with [`BindValue`] binds, each in its native type.
async fn build_dynamic_query(
    sql: &str,
    binds: &[BindValue],
    db: &SqlitePool,
) -> Result<Vec<(i64, String, String, String, String, String)>, sqlx::Error> {
    let mut q = sqlx::query_as::<_, (i64, String, String, String, String, String)>(
        sqlx::AssertSqlSafe(sql),
    );
    for b in binds {
        q = match b {
            BindValue::Int(i) => q.bind(*i),
            BindValue::Text(s) => q.bind(s.clone()),
        };
    }
    q.fetch_all(db).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    // ── LogLevel taxonomy ────────────────────────────────────────────

    #[test]
    fn log_level_round_trips_through_as_str_and_from_str() {
        // A variant renamed on one side only would read back as Info.
        for lvl in [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ] {
            assert_eq!(LogLevel::from_str(lvl.as_str()), lvl);
        }
    }

    #[test]
    fn log_level_from_str_is_case_insensitive() {
        assert_eq!(LogLevel::from_str("WARN"), LogLevel::Warn);
        assert_eq!(LogLevel::from_str("Error"), LogLevel::Error);
        assert_eq!(LogLevel::from_str("DeBuG"), LogLevel::Debug);
    }

    #[test]
    fn log_level_from_str_unknown_value_coerces_to_info() {
        assert_eq!(LogLevel::from_str(""), LogLevel::Info);
        assert_eq!(LogLevel::from_str("verbose"), LogLevel::Info);
        assert_eq!(LogLevel::from_str("info"), LogLevel::Info);
    }

    #[test]
    fn log_level_severity_is_strictly_increasing() {
        let chain = [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ];
        for w in chain.windows(2) {
            assert!(
                w[0].severity() < w[1].severity(),
                "{:?} severity must precede {:?}",
                w[0],
                w[1]
            );
        }
    }

    // ── LogCategory taxonomy ─────────────────────────────────────────

    fn all_categories() -> Vec<LogCategory> {
        vec![
            LogCategory::Search,
            LogCategory::Grab,
            LogCategory::AutoSearch,
            LogCategory::Nyaa,
            LogCategory::AniList,
            LogCategory::Jikan,
            LogCategory::Kitsu,
            LogCategory::DownloadClient,
            LogCategory::Jellyfin,
            LogCategory::Media,
            LogCategory::Library,
            LogCategory::Auth,
            LogCategory::System,
            LogCategory::PostProcess,
            LogCategory::Quality,
            LogCategory::Scoring,
            LogCategory::ExternalSync,
            LogCategory::Rss,
            LogCategory::Notifications,
        ]
    }

    #[test]
    fn log_category_round_trips_through_as_str_and_from_str() {
        for cat in all_categories() {
            assert_eq!(LogCategory::from_str(cat.as_str()), Some(cat));
        }
    }

    #[test]
    fn log_category_from_str_unknown_returns_none() {
        // Unlike LogLevel, an unknown category is rejected, not coerced.
        assert!(LogCategory::from_str("not_a_category").is_none());
        assert!(LogCategory::from_str("").is_none());
    }

    #[test]
    fn log_category_from_str_is_case_insensitive() {
        assert_eq!(LogCategory::from_str("ANILIST"), Some(LogCategory::AniList));
        assert_eq!(
            LogCategory::from_str("Auto_Search"),
            Some(LogCategory::AutoSearch)
        );
    }

    #[test]
    fn log_category_download_client_renames_from_qbit() {
        assert_eq!(LogCategory::DownloadClient.label(), "Download Client");
        assert_eq!(LogCategory::DownloadClient.as_str(), "download_client");
        assert_eq!(
            LogCategory::from_str("qbit"),
            Some(LogCategory::DownloadClient),
            "legacy 'qbit' wire string must still parse to DownloadClient"
        );
    }

    #[test]
    fn log_category_labels_are_human_readable_for_each_variant() {
        for cat in all_categories() {
            let label = cat.label();
            assert!(!label.is_empty(), "{:?} label must be non-empty", cat);
        }
    }

    // ── insert / count / latest_id ───────────────────────────────────

    #[tokio::test]
    async fn insert_then_count_round_trips_through_logs_table() {
        let db = in_memory_pool().await;
        assert_eq!(count(&db).await.unwrap(), 0);

        insert(&db, LogLevel::Info, LogCategory::System, "boot", "ok")
            .await
            .unwrap();
        insert(
            &db,
            LogLevel::Warn,
            LogCategory::AutoSearch,
            "throttled",
            "AL 429",
        )
        .await
        .unwrap();

        assert_eq!(count(&db).await.unwrap(), 2);
        assert!(latest_id(&db).await.unwrap() > 0);
    }

    #[tokio::test]
    async fn latest_id_returns_zero_on_empty_table() {
        let db = in_memory_pool().await;
        assert_eq!(latest_id(&db).await.unwrap(), 0);
    }

    // ── query / entries_after with filters ───────────────────────────

    async fn seed_three_levels(db: &SqlitePool) {
        insert(db, LogLevel::Debug, LogCategory::Search, "d", "")
            .await
            .unwrap();
        insert(db, LogLevel::Info, LogCategory::Grab, "i", "")
            .await
            .unwrap();
        insert(db, LogLevel::Error, LogCategory::Nyaa, "e", "")
            .await
            .unwrap();
    }

    // ── the time range ───────────────────────────────────────────────

    #[test]
    fn a_time_bound_is_rounded_outward_to_what_was_left_out() {
        // A date alone is the whole day.
        assert_eq!(
            time_bound("2026-12-09", false).as_deref(),
            Some("2026-12-09 00:00:00")
        );
        assert_eq!(
            time_bound("2026-12-09", true).as_deref(),
            Some("2026-12-09 23:59:59")
        );
        // A `datetime-local` field's value: to the minute, with a `T`.
        assert_eq!(
            time_bound("2026-12-09T19:30", false).as_deref(),
            Some("2026-12-09 19:30:00")
        );
        assert_eq!(
            time_bound("2026-12-09T19:30", true).as_deref(),
            Some("2026-12-09 19:30:59")
        );
        // To the second, as a row shows it, is taken as it stands.
        assert_eq!(
            time_bound(" 2026-12-09 19:30:07 ", true).as_deref(),
            Some("2026-12-09 19:30:07")
        );
        // Not a time: no bound, never a guess.
        for odd in [
            "",
            "yesterday",
            "2026-13-40",
            "2026-12-09T25:00",
            "2026-12-09 19",
        ] {
            assert_eq!(time_bound(odd, false), None, "{odd:?}");
        }
    }

    /// Three entries an hour apart, stamped by hand.
    async fn seed_three_hours(db: &SqlitePool) {
        for (at, message) in [
            ("2026-12-09 18:00:00", "six"),
            ("2026-12-09 19:00:00", "seven"),
            ("2026-12-09 20:00:00", "eight"),
        ] {
            sqlx::query(
                "INSERT INTO logs (timestamp, level, category, message, detail) VALUES (?, 'info', 'system', ?, '')",
            )
            .bind(at)
            .bind(message)
            .execute(db)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn the_time_range_takes_both_ends_and_either_one_alone() {
        let db = in_memory_pool().await;
        seed_three_hours(&db).await;
        let messages = |from: Option<&str>, to: Option<&str>| {
            let q = LogQuery {
                from: from.map(str::to_string),
                to: to.map(str::to_string),
                ..Default::default()
            };
            let db = db.clone();
            async move {
                let rows = query(&db, &q).await.unwrap();
                assert_eq!(count_filtered(&db, &q).await.unwrap(), rows.len() as i64);
                rows.into_iter().map(|r| r.message).collect::<Vec<_>>()
            }
        };
        // Both ends are included.
        assert_eq!(
            messages(Some("2026-12-09 19:00:00"), Some("2026-12-09 20:00:00")).await,
            ["eight", "seven"]
        );
        assert_eq!(messages(Some("2026-12-09 19:00:01"), None).await, ["eight"]);
        assert_eq!(messages(None, Some("2026-12-09 18:59:59")).await, ["six"]);
        assert!(messages(Some("2026-12-10 00:00:00"), None).await.is_empty());
    }

    #[tokio::test]
    async fn the_poll_keeps_to_the_time_range() {
        let db = in_memory_pool().await;
        seed_three_hours(&db).await;
        let inside = entries_after(
            &db,
            0,
            100,
            None,
            None,
            None,
            (None, Some("2026-12-09 19:30:00")),
        )
        .await
        .unwrap();
        assert_eq!(
            inside
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            ["seven", "six"]
        );
        let from_only = entries_after(
            &db,
            0,
            100,
            None,
            None,
            None,
            (Some("2026-12-09 19:30:00"), None),
        )
        .await
        .unwrap();
        assert_eq!(from_only.len(), 1);
        assert_eq!(from_only[0].message, "eight");
    }

    #[tokio::test]
    async fn query_returns_newest_first_with_no_filters() {
        let db = in_memory_pool().await;
        seed_three_levels(&db).await;
        let rows = query(&db, &LogQuery::default()).await.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].level, "error");
        assert_eq!(rows[2].level, "debug");
    }

    #[tokio::test]
    async fn query_level_filter_uses_at_or_above_semantics() {
        let db = in_memory_pool().await;
        seed_three_levels(&db).await;
        let q = LogQuery {
            level: Some("warn".into()),
            ..Default::default()
        };
        let rows = query(&db, &q).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].level, "error");
    }

    #[tokio::test]
    async fn query_category_filter_is_exact_match() {
        let db = in_memory_pool().await;
        seed_three_levels(&db).await;
        let q = LogQuery {
            category: Some("grab".into()),
            ..Default::default()
        };
        let rows = query(&db, &q).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].category, "grab");
    }

    #[tokio::test]
    async fn query_search_filter_matches_message_or_detail() {
        let db = in_memory_pool().await;
        insert(&db, LogLevel::Info, LogCategory::Grab, "fizz", "qux")
            .await
            .unwrap();
        insert(&db, LogLevel::Info, LogCategory::Grab, "wibble", "fizz-bar")
            .await
            .unwrap();
        insert(&db, LogLevel::Info, LogCategory::Grab, "no", "match")
            .await
            .unwrap();

        let q = LogQuery {
            search: Some("fizz".into()),
            ..Default::default()
        };
        let rows = query(&db, &q).await.unwrap();
        assert_eq!(rows.len(), 2, "both rows containing 'fizz' must match");
    }

    #[tokio::test]
    async fn query_before_id_paginates_descending() {
        let db = in_memory_pool().await;
        for i in 0..5 {
            insert(
                &db,
                LogLevel::Info,
                LogCategory::Search,
                &format!("m{i}"),
                "",
            )
            .await
            .unwrap();
        }
        let head = query(
            &db,
            &LogQuery {
                limit: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(head.len(), 2);
        let cursor = head.last().unwrap().id;
        let next = query(
            &db,
            &LogQuery {
                limit: 2,
                offset: 0,
                before_id: Some(cursor),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(next.iter().all(|r| r.id < cursor));
    }

    #[tokio::test]
    async fn entries_after_id_returns_only_newer_rows() {
        let db = in_memory_pool().await;
        insert(&db, LogLevel::Info, LogCategory::Search, "first", "")
            .await
            .unwrap();
        let after = latest_id(&db).await.unwrap();
        insert(&db, LogLevel::Info, LogCategory::Search, "second", "")
            .await
            .unwrap();
        insert(&db, LogLevel::Info, LogCategory::Search, "third", "")
            .await
            .unwrap();

        let rows = entries_after(&db, after, 100, None, None, None, (None, None))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.id > after));
    }

    #[tokio::test]
    async fn entries_after_respects_level_and_category_filters() {
        let db = in_memory_pool().await;
        insert(&db, LogLevel::Info, LogCategory::Grab, "i-grab", "")
            .await
            .unwrap();
        insert(&db, LogLevel::Warn, LogCategory::Grab, "w-grab", "")
            .await
            .unwrap();
        insert(&db, LogLevel::Warn, LogCategory::Search, "w-search", "")
            .await
            .unwrap();

        let rows = entries_after(&db, 0, 100, Some("warn"), Some("grab"), None, (None, None))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message, "w-grab");
    }

    #[tokio::test]
    async fn entries_after_treats_empty_category_as_unfiltered() {
        let db = in_memory_pool().await;
        insert(&db, LogLevel::Info, LogCategory::Search, "s", "")
            .await
            .unwrap();
        insert(&db, LogLevel::Info, LogCategory::Grab, "g", "")
            .await
            .unwrap();
        let rows = entries_after(&db, 0, 100, None, Some(""), None, (None, None))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    // ── cleanup ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn cleanup_removes_only_aged_rows() {
        let db = in_memory_pool().await;
        insert(&db, LogLevel::Info, LogCategory::Search, "fresh", "")
            .await
            .unwrap();
        insert(&db, LogLevel::Info, LogCategory::Search, "old", "")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE logs SET timestamp = datetime('now', '-60 days') WHERE message = 'old'",
        )
        .execute(&db)
        .await
        .unwrap();

        let removed = cleanup(&db, 30).await.unwrap();
        assert_eq!(removed, 1);

        let remaining = query(&db, &LogQuery::default()).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].message, "fresh");
    }

    // ── levels_at_or_above ──────────────────────────────────────────

    #[test]
    fn levels_at_or_above_includes_self_and_higher() {
        assert_eq!(levels_at_or_above("warn"), vec!["warn", "error"]);
        assert_eq!(levels_at_or_above("ERROR"), vec!["error"]);
        assert_eq!(
            levels_at_or_above("trace"),
            vec!["trace", "debug", "info", "warn", "error"]
        );
    }

    #[test]
    fn levels_at_or_above_unknown_falls_back_to_all_levels() {
        // Dropping everything on an unknown level would hide every row.
        assert_eq!(
            levels_at_or_above("garbage"),
            vec!["trace", "debug", "info", "warn", "error"]
        );
    }

    #[tokio::test]
    async fn count_filtered_and_offset_page_the_same_filter() {
        let db = crate::test_support::in_memory_pool().await;
        for i in 0..7 {
            insert(
                &db,
                LogLevel::Info,
                LogCategory::Grab,
                &format!("swap {i}"),
                "",
            )
            .await
            .unwrap();
            insert(
                &db,
                LogLevel::Info,
                LogCategory::Grab,
                &format!("other {i}"),
                "",
            )
            .await
            .unwrap();
        }
        let q = LogQuery {
            level: Some("info".to_string()),
            category: None,
            search: Some("swap".to_string()),
            from: None,
            to: None,
            limit: 3,
            offset: 0,
            before_id: None,
        };
        assert_eq!(count_filtered(&db, &q).await.unwrap(), 7);
        let first = query(&db, &q).await.unwrap();
        assert_eq!(first.len(), 3);
        assert!(first.iter().all(|e| e.message.starts_with("swap")));
        let third = query(&db, &LogQuery { offset: 6, ..q }).await.unwrap();
        assert_eq!(
            third.len(),
            1,
            "seven matches at three per page leave one on page three"
        );
        assert_eq!(third[0].message, "swap 0");

        let newest_other = entries_after(&db, 0, 100, None, None, Some("other"), (None, None))
            .await
            .unwrap();
        assert_eq!(newest_other.len(), 7);
        assert!(newest_other.iter().all(|e| e.message.starts_with("other")));
    }
}
