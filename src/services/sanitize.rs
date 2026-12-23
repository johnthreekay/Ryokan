//! `--sanitize-db-for-debug`: a copy of the database with every secret
//! blanked, safe to attach to a bug report. The live database is never
//! touched; the caller deletes the copy when done.

use std::path::Path;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::services::crypto::SANITIZED_SENTINEL;

/// Copy `live_db` to `output` and scrub the copy. Returns the rows touched
/// per kind for the CLI's summary.
pub async fn run_sanitize(live_db: &Path, output: &Path) -> Result<SanitizeSummary, String> {
    if !live_db.exists() {
        return Err(format!(
            "DB not found at {} — nothing to sanitize",
            live_db.display()
        ));
    }

    // Refuse while a non-empty `<db>-wal` exists: a running server's
    // uncommitted writes are not in a plain file copy. A stopped server has
    // checkpointed the WAL. SQLite names the WAL by appending `-wal` to the
    // file name, so append to the `OsString` (`with_extension` gets an
    // extensionless name wrong).
    let mut wal_os = live_db.as_os_str().to_owned();
    wal_os.push("-wal");
    let wal_path = std::path::PathBuf::from(wal_os);
    if let Ok(meta) = std::fs::metadata(&wal_path)
        && meta.len() > 0
    {
        return Err(format!(
            "Active SQLite WAL detected at {} — stop the Ryokan server before running sanitize \
             so the WAL is checkpointed into the main DB file. A copy taken mid-run would miss \
             uncommitted writes.",
            wal_path.display()
        ));
    }

    // A stale copy from an aborted run is replaced, never updated in place.
    if output.exists() {
        std::fs::remove_file(output)
            .map_err(|e| format!("could not remove stale {}: {}", output.display(), e))?;
    }
    std::fs::copy(live_db, output).map_err(|e| {
        format!(
            "could not copy {} → {}: {}",
            live_db.display(),
            output.display(),
            e
        )
    })?;

    // `filename`, not a formatted URL: sqlx percent-decodes a URL's path. The
    // copy is thrown away on failure, so it needs no on-disk journal and no
    // fsync; with them a large RSS table took minutes to scrub.
    let options = SqliteConnectOptions::new()
        .filename(output)
        .journal_mode(SqliteJournalMode::Memory)
        .synchronous(SqliteSynchronous::Off);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|e| format!("open sanitized copy: {e}"))?;

    // Migrate the copy so an old database has every table the scrub names.
    crate::models::migrate(&pool)
        .await
        .map_err(|e| format!("migrate sanitized copy: {e}"))?;

    let sentinel: &[u8] = SANITIZED_SENTINEL;
    // `external_accounts` OAuth tokens.
    let ext_rows = sqlx::query(
        "UPDATE external_accounts
            SET access_token_encrypted = ?,
                refresh_token_encrypted = ?",
    )
    .bind(sentinel)
    .bind(sentinel)
    .execute(&pool)
    .await
    .map_err(|e| format!("scrub external_accounts: {e}"))?
    .rows_affected();

    // Config secrets. An empty column stays empty rather than reading
    // "[REDACTED]" where nothing was ever set.
    let cfg_rows = sqlx::query(
        "UPDATE config
            SET qbit_pass = CASE WHEN qbit_pass = '' THEN '' ELSE '[REDACTED]' END,
                deluge_password = CASE WHEN deluge_password = '' THEN '' ELSE '[REDACTED]' END,
                transmission_password = CASE WHEN transmission_password = '' THEN '' ELSE '[REDACTED]' END,
                rtorrent_password = CASE WHEN rtorrent_password = '' THEN '' ELSE '[REDACTED]' END,
                jellyfin_api_key = CASE WHEN jellyfin_api_key = '' THEN '' ELSE '[REDACTED]' END,
                sonarr_api_key = CASE WHEN sonarr_api_key = '' THEN '' ELSE '[REDACTED]' END,
                radarr_api_key = CASE WHEN radarr_api_key = '' THEN '' ELSE '[REDACTED]' END,
                autobrr_api_key = CASE WHEN autobrr_api_key = '' THEN '' ELSE '[REDACTED]' END,
                tmdb_api_key = CASE WHEN tmdb_api_key = '' THEN '' ELSE '[REDACTED]' END",
    )
    .execute(&pool)
    .await
    .map_err(|e| format!("scrub config secrets: {e}"))?
    .rows_affected();

    // Per-row secrets outside `config`. `api_keys.key` is UNIQUE, so the rowid
    // keeps the placeholders distinct.
    let indexer_rows = sqlx::query(
        "UPDATE indexers SET api_key = CASE WHEN api_key = '' THEN '' ELSE '[REDACTED]' END",
    )
    .execute(&pool)
    .await
    .map_err(|e| format!("scrub indexers: {e}"))?
    .rows_affected();
    let client_rows = sqlx::query(
        "UPDATE download_clients \
            SET password = CASE WHEN password = '' THEN '' ELSE '[REDACTED]' END",
    )
    .execute(&pool)
    .await
    .map_err(|e| format!("scrub download_clients: {e}"))?
    .rows_affected();
    let api_key_rows = sqlx::query("UPDATE api_keys SET key = '[REDACTED-key-' || rowid || ']'")
        .execute(&pool)
        .await
        .map_err(|e| format!("scrub api_keys: {e}"))?
        .rows_affected();

    // URLs that can carry credentials: a grab's download link (`?apikey=`), a
    // direct feed's address, and every link RSS has seen. A passkey can sit
    // in the path too, so only scheme and host survive (`redact_url`). A
    // feed's URL is UNIQUE and two feeds on one host redact alike, so those
    // keep their row id.
    let mut url_rows =
        redact_url_column(&pool, "grabbed_torrents", "source_url", false, redact_url).await?
            + redact_url_column(&pool, "direct_rss_feeds", "url", true, redact_url).await?
            + redact_url_column(&pool, "rss_seen", "link", false, redact_url).await?
            + redact_item_keys(&pool).await?;

    // SABnzbd can name a job after its link, key included. The post holds
    // the indexer's guid, often a link too.
    sqlx::query("UPDATE grabbed_torrents SET client_name = '', usenet_post = ''")
        .execute(&pool)
        .await
        .map_err(|e| format!("scrub grabbed_torrents: {e}"))?;

    // Addresses the admin typed can hold a credential too (an indexer URL
    // with `?apikey=` pasted in, `http://user:password@host`). An indexer URL
    // gets the scheme-and-host cut. A client or Jellyfin address keeps its
    // path (`/sabnzbd`, `/transmission/rpc`), which a bug report about a wrong
    // address needs, and loses only where a credential goes.
    url_rows += redact_url_column(&pool, "indexers", "url", false, redact_url).await?;
    for (table, column) in [
        ("download_clients", "url"),
        ("config", "jellyfin_url"),
        ("config", "qbit_url"),
        ("config", "deluge_url"),
        ("config", "transmission_url"),
        ("config", "rtorrent_url"),
    ] {
        url_rows += redact_url_column(&pool, table, column, false, strip_url_credentials).await?;
    }

    // Notification providers: a Discord URL carries its token, a webhook its
    // URL, HMAC secret and headers, a Kodi its sign-in. Restored, they simply can't send.
    let notification_rows = sqlx::query(
        "UPDATE notification_providers SET config_json = json_replace( \
             config_json, '$.url', '[REDACTED]', '$.webhook_url', '[REDACTED]', \
             '$.secret', '[REDACTED]', '$.headers', json('[]'), \
             '$.username', '[REDACTED]', '$.password', '[REDACTED]') \
          WHERE json_valid(config_json)",
    )
    .execute(&pool)
    .await
    .map_err(|e| format!("scrub notification_providers: {e}"))?
    .rows_affected();

    // The last poll errors quote the request that failed.
    for sql in [
        "UPDATE indexers SET rss_last_poll_error = ''",
        "UPDATE direct_rss_feeds SET last_poll_error = ''",
    ] {
        sqlx::query(sql)
            .execute(&pool)
            .await
            .map_err(|e| format!("clear poll errors: {e}"))?;
    }

    // Log text: any URL or `apikey=` value in a message or detail.
    let log_rows = scrub_logs(&pool).await?;

    // Session tokens are cookies. `token` is the PRIMARY KEY, so the rowid
    // keeps the placeholders distinct.
    let session_rows =
        sqlx::query("UPDATE sessions SET token = '[REDACTED-session-' || rowid || ']'")
            .execute(&pool)
            .await
            .map_err(|e| format!("scrub sessions: {e}"))?
            .rows_affected();

    // Bcrypt hashes still allow an offline dictionary attack.
    let user_rows = sqlx::query("UPDATE users SET password_hash = '[REDACTED]'")
        .execute(&pool)
        .await
        .map_err(|e| format!("scrub users: {e}"))?
        .rows_affected();

    // UPDATE leaves old values in free pages (the bundled SQLite has no
    // SECURE_DELETE). VACUUM rewrites the file without them.
    sqlx::query("VACUUM")
        .execute(&pool)
        .await
        .map_err(|e| format!("vacuum sanitized copy: {e}"))?;
    pool.close().await;

    Ok(SanitizeSummary {
        external_accounts_tokens: ext_rows as usize,
        config_passwords: cfg_rows as usize,
        session_tokens: session_rows as usize,
        user_password_hashes: user_rows as usize,
        indexer_keys: indexer_rows as usize,
        client_passwords: client_rows as usize,
        api_keys: api_key_rows as usize,
        credential_urls: url_rows as usize,
        notification_configs: notification_rows as usize,
        log_rows: log_rows as usize,
        output_path: output.to_path_buf(),
    })
}

#[derive(Debug)]
pub struct SanitizeSummary {
    pub external_accounts_tokens: usize,
    pub config_passwords: usize,
    pub session_tokens: usize,
    pub user_password_hashes: usize,
    pub indexer_keys: usize,
    pub client_passwords: usize,
    pub api_keys: usize,
    pub credential_urls: usize,
    pub notification_configs: usize,
    pub log_rows: usize,
    pub output_path: std::path::PathBuf,
}

impl std::fmt::Display for SanitizeSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Sanitized DB written to: {}", self.output_path.display())?;
        writeln!(
            f,
            "  external_accounts rows blanked:  {}",
            self.external_accounts_tokens
        )?;
        writeln!(
            f,
            "  config rows with secrets scrubbed: {}",
            self.config_passwords
        )?;
        writeln!(
            f,
            "  session tokens redacted:         {}",
            self.session_tokens
        )?;
        writeln!(
            f,
            "  user password hashes redacted:   {}",
            self.user_password_hashes
        )?;
        writeln!(
            f,
            "  indexer API keys redacted:       {}",
            self.indexer_keys
        )?;
        writeln!(
            f,
            "  download client passwords:       {}",
            self.client_passwords
        )?;
        writeln!(f, "  API keys redacted:               {}", self.api_keys)?;
        writeln!(
            f,
            "  URLs with credentials scrubbed:  {}",
            self.credential_urls
        )?;
        writeln!(
            f,
            "  notification configs scrubbed:   {}",
            self.notification_configs
        )?;
        writeln!(f, "  log rows redacted:               {}", self.log_rows)?;
        write!(f, "Safe to share in bug reports.")
    }
}

/// `raw` with whatever could carry a credential removed, for log lines,
/// error messages and notifications. An http(s) URL keeps its scheme
/// and host (the path can hold a passkey, AnimeBytes-style, and the
/// query an `apikey=`); a magnet keeps its info-hash (a `tr=` tracker URL
/// can hold a passkey); anything else becomes `[redacted]`.
pub fn redact_url(raw: &str) -> String {
    let raw = raw.trim();
    if let Ok(url) = reqwest::Url::parse(raw) {
        match url.scheme() {
            "http" | "https" => {
                let host = url.host_str().unwrap_or("");
                return match url.port() {
                    Some(port) => format!("{}://{host}:{port}/[redacted]", url.scheme()),
                    None => format!("{}://{host}/[redacted]", url.scheme()),
                };
            }
            "magnet" => {
                let hash = crate::services::nyaa::extract_hash(raw);
                if !hash.is_empty() {
                    return format!("magnet:?xt=urn:btih:{hash}");
                }
            }
            _ => {}
        }
    }
    "[redacted]".to_string()
}

/// A connection address the admin typed with the `user:password@` part,
/// the query and the fragment removed. Scheme, host, port and path stay.
/// An address without a scheme (`nas:8096/jellyfin`) comes back without
/// one. Anything that does not read as an address becomes `[redacted]`.
pub fn strip_url_credentials(raw: &str) -> String {
    /// `None` when `url` is not an http(s) address; `Some(None)` when
    /// it is one with nothing to take out.
    fn strip(mut url: reqwest::Url) -> Option<Option<String>> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        if url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
        {
            return Some(None);
        }
        // Both setters fail only for a URL with no host.
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
        url.set_query(None);
        url.set_fragment(None);
        Some(Some(url.to_string()))
    }
    let raw = raw.trim();
    if let Some(outcome) = reqwest::Url::parse(raw).ok().and_then(strip) {
        return outcome.unwrap_or_else(|| raw.to_string());
    }
    // `nas:8096` parses as scheme `nas`, and `192.168.1.5:8096` not at
    // all: read both the way the clients do, as a host.
    const ASSUMED: &str = "http://";
    match reqwest::Url::parse(&format!("{ASSUMED}{raw}"))
        .ok()
        .and_then(strip)
    {
        Some(None) => raw.to_string(),
        Some(Some(clean)) => clean
            .strip_prefix(ASSUMED)
            .map(str::to_string)
            .unwrap_or_else(|| "[redacted]".to_string()),
        None => "[redacted]".to_string(),
    }
}

/// Run `redact` over `table.column`, skipping blank rows. A missing table
/// or column (an old database) counts as nothing to do. A `unique` column
/// gets [`row_tagged`] values, since two URLs on one host redact alike.
async fn redact_url_column(
    pool: &SqlitePool,
    table: &str,
    column: &str,
    unique: bool,
    redact: fn(&str) -> String,
) -> Result<u64, String> {
    let (t, c) = (quote_ident(table), quote_ident(column));
    let rows: Vec<(i64, String)> = match sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT rowid, {c} FROM {t} WHERE {c} != ''"
    )))
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return Ok(0),
    };
    // One transaction: a commit per row dominates the run time.
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("redact {table}.{column}: {e}"))?;
    let mut changed = 0;
    for (rowid, url) in rows {
        let mut redacted = redact(&url);
        if unique && redacted != url {
            redacted = row_tagged(&redacted, rowid);
        }
        if redacted != url {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {t} SET {c} = ? WHERE rowid = ?"
            )))
            .bind(&redacted)
            .bind(rowid)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("redact {table}.{column}: {e}"))?;
            changed += 1;
        }
    }
    tx.commit()
        .await
        .map_err(|e| format!("redact {table}.{column}: {e}"))?;
    Ok(changed)
}

/// `redacted` with the row id appended, for a UNIQUE column: the
/// redacted forms of two different values can be equal.
fn row_tagged(redacted: &str, rowid: i64) -> String {
    format!("{redacted}#{rowid}")
}

/// The RSS dedup keys. Without an info-hash an item is keyed by guid, else
/// link (`rss::feed::build_item_key`), and private trackers put the passkey
/// in both. The key is UNIQUE, so a changed one is [`row_tagged`].
async fn redact_item_keys(pool: &SqlitePool) -> Result<u64, String> {
    let rows: Vec<(i64, String)> = match sqlx::query_as(
        "SELECT rowid, item_key FROM rss_seen \
          WHERE item_key LIKE 'guid:%' OR item_key LIKE 'link:%'",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return Ok(0),
    };
    // One transaction: a commit per row dominates the run time.
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("redact rss_seen.item_key: {e}"))?;
    let mut changed = 0;
    for (rowid, key) in rows {
        let (prefix, value) = key.split_at(5);
        // A link is a URL. A guid is often an opaque id: only a URL or
        // `passkey=`-style text inside it is taken out.
        let redacted = if prefix == "link:" {
            redact_url(value)
        } else {
            redact_text(value)
        };
        if redacted == value {
            continue;
        }
        sqlx::query("UPDATE rss_seen SET item_key = ? WHERE rowid = ?")
            .bind(format!("{prefix}{}", row_tagged(&redacted, rowid)))
            .bind(rowid)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("redact rss_seen.item_key: {e}"))?;
        changed += 1;
    }
    tx.commit()
        .await
        .map_err(|e| format!("redact rss_seen.item_key: {e}"))?;
    Ok(changed)
}

/// URLs and `apikey=` values in free text.
static RE_SECRETISH: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
    regex_lite::Regex::new(
        r#"(?i)\b(?:https?|magnet):[^\s"'<>()\[\]]+|\b(?:api_?key|passkey|token)=[^&\s"']+"#,
    )
    .expect("secretish regex compiles")
});

/// `text` with every URL passed through [`redact_url`] and every bare
/// `apikey=` / `passkey=` / `token=` value dropped.
pub fn redact_text(text: &str) -> String {
    RE_SECRETISH
        .replace_all(text, |caps: &regex_lite::Captures<'_>| {
            let hit = &caps[0];
            if hit.contains("://") || hit.to_ascii_lowercase().starts_with("magnet:") {
                redact_url(hit)
            } else {
                let key = hit.split('=').next().unwrap_or("key");
                format!("{key}=[redacted]")
            }
        })
        .into_owned()
}

/// Redact URLs and keys in every log row's message and detail.
async fn scrub_logs(pool: &SqlitePool) -> Result<u64, String> {
    let rows: Vec<(i64, String, String)> =
        match sqlx::query_as("SELECT id, message, detail FROM logs")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(_) => return Ok(0),
        };
    // One transaction: a commit per row dominates the run time.
    let mut tx = pool.begin().await.map_err(|e| format!("scrub logs: {e}"))?;
    let mut changed = 0;
    for (id, message, detail) in rows {
        let (m, d) = (redact_text(&message), redact_text(&detail));
        if m != message || d != detail {
            sqlx::query("UPDATE logs SET message = ?, detail = ? WHERE id = ?")
                .bind(&m)
                .bind(&d)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("scrub logs: {e}"))?;
            changed += 1;
        }
    }
    tx.commit().await.map_err(|e| format!("scrub logs: {e}"))?;
    Ok(changed)
}

/// True for a placeholder [`run_sanitize`] wrote (`[REDACTED]`,
/// `[REDACTED-key-N]`, ...). Key checks treat it as "no key", so a restored
/// sanitized backup can't use `[REDACTED]` as a Sonarr / Radarr / autobrr key.
pub fn is_placeholder(value: &str) -> bool {
    value.trim_start().starts_with("[REDACTED")
}

/// Take a sanitized backup's placeholders out of a database being
/// restored, so none can act as a credential:
/// - scoped API keys are deleted (new keys are needed anyway);
/// - users are deleted (their hash is gone), so the first load is `/setup`;
/// - linked accounts holding the sanitize sentinel are deleted, since they
///   can't be decrypted, shown or unlinked;
/// - sessions are deleted;
/// - every other text column still holding a placeholder becomes `""`.
///
/// Table and column names come from the archive, so they are quoted.
pub(crate) async fn clear_placeholders(pool: &SqlitePool) -> Result<(), String> {
    // Sessions first: `sessions.user_id` references `users` with no ON DELETE
    // action, so a leftover `[REDACTED-session-N]` row blocks the users
    // delete and leaves a login no password opens. A missing table is fine;
    // any other failure stops the restore.
    delete_unless_table_missing(pool, "DELETE FROM sessions").await?;
    delete_unless_table_missing(pool, "DELETE FROM api_keys WHERE key LIKE '[REDACTED%'").await?;
    delete_unless_table_missing(
        pool,
        "DELETE FROM users WHERE password_hash LIKE '[REDACTED%'",
    )
    .await?;
    if let Err(e) = sqlx::query("DELETE FROM external_accounts WHERE access_token_encrypted = ?")
        .bind(SANITIZED_SENTINEL)
        .execute(pool)
        .await
        && !is_missing_table(&e)
    {
        return Err(format!("delete sanitized linked accounts: {e}"));
    }

    // `lower(type)`: SQLite reads the stored type case-insensitively.
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE lower(type) = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("list tables: {e}"))?;
    for table in tables {
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(&table)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("list columns of {table}: {e}"))?;
        for column in columns {
            let (t, c) = (quote_ident(&table), quote_ident(&column));
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {t} SET {c} = '' WHERE typeof({c}) = 'text' AND {c} LIKE '[REDACTED%'"
            )))
            .execute(pool)
            .await
            .map_err(|e| format!("clear placeholders in {table}.{column}: {e}"))?;
        }
    }
    Ok(())
}

/// Run a `DELETE`, treating a missing table as nothing to delete. Any other
/// error is returned: a purge that silently did nothing keeps a login it
/// shouldn't.
pub(crate) async fn delete_unless_table_missing(
    pool: &SqlitePool,
    sql: &'static str,
) -> Result<(), String> {
    match sqlx::query(sql).execute(pool).await {
        Err(e) if !is_missing_table(&e) => Err(format!("{sql}: {e}")),
        _ => Ok(()),
    }
}

pub(crate) fn is_missing_table(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.message().starts_with("no such table"))
}

/// `name` as a quoted SQL identifier.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn redact_url_keeps_only_what_carries_no_credential() {
        assert_eq!(
            redact_url("http://prowlarr:9696/1/download?apikey=secret&link=x"),
            "http://prowlarr:9696/[redacted]"
        );
        assert_eq!(
            redact_url("https://animebytes.tv/feed/rss_torrents_anime/0123passkey"),
            "https://animebytes.tv/[redacted]"
        );
        assert_eq!(
            redact_url(
                "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd&tr=https://t.example/0123passkey/announce"
            ),
            "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd"
        );
        assert_eq!(redact_url("/local/path.torrent"), "[redacted]");
    }

    #[test]
    fn strip_url_credentials_keeps_the_address_and_drops_what_authenticates() {
        // Shapes that once survived a sanitize.
        for (raw, clean) in [
            ("http://admin:hunter2@qbit:8080/", "http://qbit:8080/"),
            (
                "https://seedbox.example/sabnzbd?apikey=sekrit#x",
                "https://seedbox.example/sabnzbd",
            ),
            (
                "http://jellyfin:8096/jf?api_key=sekrit",
                "http://jellyfin:8096/jf",
            ),
            // Nothing to take out: unchanged, so the row is not rewritten.
            (
                "http://transmission:9091/transmission/rpc",
                "http://transmission:9091/transmission/rpc",
            ),
            ("http://qbit:8080", "http://qbit:8080"),
            // No scheme, as the Jellyfin field accepts.
            ("nas:8096/jellyfin?api_key=sekrit", "nas:8096/jellyfin"),
            ("user:pw@192.168.1.5:8096", "192.168.1.5:8096/"),
            ("nas:8096", "nas:8096"),
            ("not an address", "[redacted]"),
        ] {
            assert_eq!(strip_url_credentials(raw), clean, "{raw}");
        }
    }

    #[tokio::test]
    async fn sanitize_scrubs_credentials_typed_into_connection_urls() {
        // The secrets pasted into the address fields must go too, not only the
        // password and key columns beside them.
        let dir = tmpdir();
        let live = dir.join("live.db");
        seed_live_db(&live).await;
        {
            let url = format!("sqlite://{}?mode=rwc", live.display());
            let pool = SqlitePool::connect(&url).await.unwrap();
            sqlx::query(
                "UPDATE download_clients SET url = 'http://seeduser:client-url-sekrit@qbit:8080/qb'",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "UPDATE indexers SET url = 'http://prowlarr:9696/1/api?apikey=indexer-url-sekrit'",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "UPDATE config SET jellyfin_url = 'http://jf:8096/jf?api_key=jellyfin-url-sekrit', \
                 qbit_url = 'http://old:legacy-url-sekrit@oldqbit:8080', \
                 transmission_url = 'http://tr:9091/transmission/rpc'",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        }
        let out = dir.join("sanitized.db");
        run_sanitize(&live, &out).await.unwrap();

        let bytes = fs::read(&out).unwrap();
        let haystack = String::from_utf8_lossy(&bytes);
        for secret in [
            "client-url-sekrit",
            "indexer-url-sekrit",
            "jellyfin-url-sekrit",
            "legacy-url-sekrit",
        ] {
            assert!(!haystack.contains(secret), "{secret} survived in the file");
        }

        // What a bug report needs is still there: which host, which
        // port, and for a client the path.
        let url = format!("sqlite://{}", out.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        let client: String = sqlx::query_scalar("SELECT url FROM download_clients")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(client, "http://qbit:8080/qb");
        let indexer: String = sqlx::query_scalar("SELECT url FROM indexers")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(indexer, "http://prowlarr:9696/[redacted]");
        let (jellyfin, qbit, transmission): (String, String, String) =
            sqlx::query_as("SELECT jellyfin_url, qbit_url, transmission_url FROM config")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(jellyfin, "http://jf:8096/jf");
        assert_eq!(qbit, "http://oldqbit:8080/");
        assert_eq!(transmission, "http://tr:9091/transmission/rpc");
        pool.close().await;
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clear_placeholders_leaves_nothing_usable_as_a_credential() {
        let pool = crate::test_support::in_memory_pool().await;
        crate::test_support::seed_sonarr_enabled(&pool, "[REDACTED]").await;
        sqlx::query("UPDATE config SET autobrr_api_key = '[REDACTED]', jellyfin_api_key = 'kept-real-value'")
            .execute(&pool)
            .await
            .unwrap();
        for (i, key) in ["[REDACTED-key-1]", "[REDACTED-key-2]"].iter().enumerate() {
            sqlx::query("INSERT INTO api_keys (name, key, scopes) VALUES (?, ?, 'calendar')")
                .bind(format!("k{i}"))
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO users (username, password_hash) VALUES ('admin', '[REDACTED]')")
            .execute(&pool)
            .await
            .unwrap();

        clear_placeholders(&pool).await.expect("clear");

        let (sonarr, autobrr, jellyfin): (String, String, String) = sqlx::query_as(
            "SELECT sonarr_api_key, autobrr_api_key, jellyfin_api_key FROM config WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((sonarr.as_str(), autobrr.as_str()), ("", ""));
        assert_eq!(jellyfin, "kept-real-value", "real values are left alone");
        let count = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sql)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(count("SELECT COUNT(*) FROM api_keys").await, 0);
        assert_eq!(
            count("SELECT COUNT(*) FROM users").await,
            0,
            "first load is /setup"
        );
        assert!(is_placeholder("[REDACTED-key-3]") && !is_placeholder("real-key"));
    }

    #[tokio::test]
    async fn clear_placeholders_removes_users_that_still_have_redacted_sessions() {
        // An old sanitized backup's `[REDACTED-session-N]` row must not block
        // the users delete through its foreign key.
        let pool = crate::test_support::in_memory_pool().await;
        sqlx::query("INSERT INTO users (username, password_hash) VALUES ('admin', '[REDACTED]')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions (token, user_id) VALUES ('[REDACTED-session-1]', 1), \
             ('[REDACTED-session-2]', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        clear_placeholders(&pool).await.expect("clear");

        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap();
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((users, sessions), (0, 0), "first load is /setup");
    }

    #[tokio::test]
    async fn clear_placeholders_reports_a_delete_that_fails() {
        // A table with a foreign key into `sessions` blocks the purge, and the
        // restore must fail rather than keep the session.
        let pool = crate::test_support::in_memory_pool().await;
        sqlx::query("INSERT INTO users (username, password_hash) VALUES ('admin', 'h')")
            .execute(&pool)
            .await
            .unwrap();
        for sql in [
            "INSERT INTO sessions (token, user_id) VALUES ('planted', 1)",
            "CREATE TABLE anchor (token TEXT REFERENCES sessions(token))",
            "INSERT INTO anchor VALUES ('planted')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let err = clear_placeholders(&pool).await.unwrap_err();
        assert!(err.contains("FOREIGN KEY"), "{err}");
    }

    #[tokio::test]
    async fn sanitize_keeps_unique_columns_unique_and_scrubs_rss_keys() {
        // Two feeds on one host redact alike and must not fail the UNIQUE `url`.
        // Private trackers also put the passkey in the RSS dedup key.
        let dir = tmpdir();
        let live = dir.join("live.db");
        seed_live_db(&live).await;
        {
            let url = format!("sqlite://{}?mode=rwc", live.display());
            let pool = SqlitePool::connect(&url).await.unwrap();
            for (name, url) in [
                ("Erai-raws", "https://nyaa.si/?page=rss&u=Erai-raws"),
                ("SubsPlease", "https://nyaa.si/?page=rss&u=subsplease"),
            ] {
                sqlx::query("INSERT INTO direct_rss_feeds (name, url, enabled) VALUES (?, ?, 1)")
                    .bind(name)
                    .bind(url)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            for key in [
                "link:https://tracker.example/rss/download/123/link-passkey-sekrit/x.torrent",
                "link:https://tracker.example/rss/download/124/link-passkey-sekrit/y.torrent",
                "guid:https://tracker.example/details.php?id=1&torrent_pass=guid-pass-sekrit",
                "guid:nyaa-1234567",
                "hash:aabbccddeeff00112233445566778899aabbccdd",
            ] {
                sqlx::query("INSERT INTO rss_seen (item_key) VALUES (?)")
                    .bind(key)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            pool.close().await;
        }
        let out = dir.join("sanitized.db");
        run_sanitize(&live, &out).await.expect("sanitize");

        let url = format!("sqlite://{}?mode=ro", out.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        let feeds: Vec<String> =
            sqlx::query_scalar("SELECT url FROM direct_rss_feeds WHERE url LIKE '%nyaa.si%'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(feeds.len(), 2);
        assert_ne!(feeds[0], feeds[1]);
        assert!(
            feeds
                .iter()
                .all(|u| u.starts_with("https://nyaa.si/[redacted]")),
            "{feeds:?}"
        );
        let keys: Vec<String> = sqlx::query_scalar("SELECT item_key FROM rss_seen")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(keys.contains(&"guid:nyaa-1234567".to_string()), "{keys:?}");
        assert!(
            keys.contains(&"hash:aabbccddeeff00112233445566778899aabbccdd".to_string()),
            "{keys:?}"
        );
        pool.close().await;
        let haystack = String::from_utf8_lossy(&fs::read(&out).unwrap()).into_owned();
        for secret in ["link-passkey-sekrit", "guid-pass-sekrit"] {
            assert!(!haystack.contains(secret), "{secret} survived in the file");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn tmpdir() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ryokan-sanitize-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    async fn seed_live_db(path: &Path) {
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        crate::test_support::load_schema(&pool).await;

        sqlx::query(
            "INSERT INTO config (id, qbit_pass, jellyfin_api_key)
             VALUES (1, 'topsecret-qbit', 'jf-key-abc') ON CONFLICT(id) DO NOTHING",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO users (username, password_hash) VALUES (?, ?)")
            .bind("admin")
            .bind("$2b$10$abcdefghijklmnopqrstuv")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions (token, user_id) VALUES (?, 1)")
            .bind("cookie-token-xyz")
            .execute(&pool)
            .await
            .unwrap();

        // Secrets outside `config`: an indexer key, a client password,
        // a scoped API key, and two URLs with credentials in the query.
        sqlx::query(
            "INSERT INTO indexers (name, kind, url, api_key) \
             VALUES ('Prowlarr', 'torznab', 'http://prowlarr:9696/1/api', 'indexer-key-123')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO download_clients (name, kind, url, username, password) \
             VALUES ('qbit', 'qbittorrent', 'http://qbit:8080', 'admin', 'client-pass-456')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO api_keys (name, key) VALUES ('calendar', 'scoped-key-789')")
            .execute(&pool)
            .await
            .unwrap();
        let sid = crate::test_support::seed_series(&pool, 4242, "Sanitize Show").await;
        let gid = crate::test_support::seed_grabbed_torrent(
            &pool,
            sid,
            "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            "[Group] Sanitize Show - 01",
            &[1],
        )
        .await;
        sqlx::query(
            "UPDATE grabbed_torrents SET source_url = ?, client_name = ?, usenet_post = ? \
             WHERE id = ?",
        )
        .bind("http://prowlarr:9696/1/download?apikey=indexer-key-123&link=abc&file=x.torrent")
        .bind("download?apikey=indexer-key-123&link=abc")
        .bind(r#"{"guid":"http://indexer.example/details/1?apikey=indexer-key-123"}"#)
        .bind(gid)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO direct_rss_feeds (name, url, enabled) \
             VALUES ('Private', 'https://tracker.example/rss?passkey=feed-pass-000&cat=1', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Seed through the real model helper so the blobs have the live shape.
        crate::models::external_accounts::link(
            &pool,
            crate::models::external_accounts::LinkRequest {
                provider: crate::models::external_accounts::PROVIDER_MAL.to_string(),
                provider_user_id: "mal_user".to_string(),
                username: "mal_user".to_string(),
                access_token: "plaintext-access".to_string(),
                refresh_token: "plaintext-refresh".to_string(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .unwrap();

        pool.close().await;
    }

    #[tokio::test]
    async fn sanitize_leaves_live_db_untouched() {
        // The live DB must not be mutated.
        let dir = tmpdir();
        let live = dir.join("live.db");
        seed_live_db(&live).await;
        let pre_len = fs::metadata(&live).unwrap().len();

        let out = dir.join("sanitized.db");
        run_sanitize(&live, &out).await.unwrap();

        let post_len = fs::metadata(&live).unwrap().len();
        assert_eq!(pre_len, post_len, "live DB must not be mutated");

        let url = format!("sqlite://{}?mode=ro", live.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        let qbit_pass: String = sqlx::query_scalar("SELECT qbit_pass FROM config WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(qbit_pass, "topsecret-qbit");
        pool.close().await;

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sanitize_scrubs_notifications_feed_history_logs_and_free_pages() {
        let dir = tmpdir();
        let live = dir.join("live.db");
        seed_live_db(&live).await;
        {
            let url = format!("sqlite://{}?mode=rwc", live.display());
            let pool = SqlitePool::connect(&url).await.unwrap();
            for (kind, cfg) in [
                (
                    "discord",
                    r#"{"webhook_url":"https://discord.com/api/webhooks/1/discord-token-sekrit"}"#,
                ),
                (
                    "webhook",
                    r#"{"url":"https://hooks.example/in?token=hook-sekrit","secret":"hmac-sekrit","headers":[["Authorization","Bearer header-sekrit"]]}"#,
                ),
                (
                    "kodi",
                    r#"{"host":"kodi.lan","username":"kodi-name-sekrit","password":"kodi-pass-sekrit"}"#,
                ),
            ] {
                sqlx::query(
                    "INSERT INTO notification_providers (name, kind, config_json) VALUES (?, ?, ?)",
                )
                .bind(kind)
                .bind(kind)
                .bind(cfg)
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query("INSERT INTO rss_seen (item_key, link) VALUES ('k1', 'https://tracker.example/torrent/1/download/path-passkey-sekrit')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO logs (message, detail) VALUES ('Failed to query download client id=2', 'SAB request failed: error sending request for url (http://sab:8080/api?apikey=sab-sekrit&mode=queue)')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE indexers SET rss_last_poll_error = 'indexer request failed: for url (http://p/api?apikey=poll-sekrit)'")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let out = dir.join("sanitized.db");
        let summary = run_sanitize(&live, &out).await.unwrap();
        assert_eq!(summary.notification_configs, 3);
        assert!(summary.log_rows >= 1);

        // Nothing secret is left anywhere in the file, free pages
        // included: the bytes are read raw, not through SQLite.
        let bytes = fs::read(&out).unwrap();
        let haystack = String::from_utf8_lossy(&bytes);
        for secret in [
            "discord-token-sekrit",
            "hook-sekrit",
            "hmac-sekrit",
            "header-sekrit",
            "kodi-name-sekrit",
            "kodi-pass-sekrit",
            "path-passkey-sekrit",
            "sab-sekrit",
            "poll-sekrit",
            "topsecret-qbit",
            "cookie-token-xyz",
        ] {
            assert!(!haystack.contains(secret), "{secret} survived in the file");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redact_text_takes_urls_and_keys_out_of_free_text() {
        assert_eq!(
            redact_text("SAB request failed: for url (http://sab:8080/api?apikey=x&mode=queue)"),
            "SAB request failed: for url (http://sab:8080/[redacted])"
        );
        assert_eq!(
            redact_text("rejected apikey=abc123 token=zz"),
            "rejected apikey=[redacted] token=[redacted]"
        );
        assert_eq!(redact_text("no secrets here"), "no secrets here");
    }

    #[tokio::test]
    async fn sanitize_blanks_all_known_secret_columns() {
        let dir = tmpdir();
        let live = dir.join("live.db");
        seed_live_db(&live).await;
        let out = dir.join("sanitized.db");
        let summary = run_sanitize(&live, &out).await.unwrap();

        assert!(summary.external_accounts_tokens > 0);
        assert!(summary.config_passwords > 0);
        assert!(summary.session_tokens > 0);
        assert!(summary.user_password_hashes > 0);
        assert_eq!(summary.indexer_keys, 1);
        assert_eq!(summary.client_passwords, 1);
        assert_eq!(summary.api_keys, 1);
        // The grab's download link, the feed's address, and the
        // indexer's (the client's has nothing to take out).
        assert_eq!(summary.credential_urls, 3);

        let url = format!("sqlite://{}?mode=ro", out.display());
        let pool = SqlitePool::connect(&url).await.unwrap();

        let qbit_pass: String = sqlx::query_scalar("SELECT qbit_pass FROM config WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(qbit_pass, "[REDACTED]");

        let indexer_key: String = sqlx::query_scalar("SELECT api_key FROM indexers")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(indexer_key, "[REDACTED]");
        let client_pass: String = sqlx::query_scalar("SELECT password FROM download_clients")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(client_pass, "[REDACTED]");
        let scoped: String = sqlx::query_scalar("SELECT key FROM api_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(scoped.starts_with("[REDACTED-key-"), "{scoped}");
        let source_url: String = sqlx::query_scalar("SELECT source_url FROM grabbed_torrents")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(source_url, "http://prowlarr:9696/[redacted]");
        let named: (String, String) =
            sqlx::query_as("SELECT client_name, usenet_post FROM grabbed_torrents")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(named, (String::new(), String::new()));
        let feed_url: String = sqlx::query_scalar("SELECT url FROM direct_rss_feeds")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(feed_url, "https://tracker.example/[redacted]#1");

        let jf_key: String = sqlx::query_scalar("SELECT jellyfin_api_key FROM config WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(jf_key, "[REDACTED]");

        let cookie: String = sqlx::query_scalar("SELECT token FROM sessions LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            cookie.starts_with("[REDACTED-session-") && cookie.ends_with(']'),
            "session token must be redacted: {cookie}"
        );

        let hash: String = sqlx::query_scalar("SELECT password_hash FROM users LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(hash, "[REDACTED]");

        let access_blob: Vec<u8> =
            sqlx::query_scalar("SELECT access_token_encrypted FROM external_accounts LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(access_blob.as_slice(), SANITIZED_SENTINEL);
        let refresh_blob: Vec<u8> =
            sqlx::query_scalar("SELECT refresh_token_encrypted FROM external_accounts LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(refresh_blob.as_slice(), SANITIZED_SENTINEL);

        pool.close().await;
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sanitize_skips_empty_fields_instead_of_marking_redacted() {
        // A never-configured field stays empty rather than reading "[REDACTED]".
        let dir = tmpdir();
        let live = dir.join("live.db");
        let url = format!("sqlite://{}?mode=rwc", live.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        crate::test_support::load_schema(&pool).await;
        sqlx::query("INSERT INTO config (id) VALUES (1) ON CONFLICT(id) DO NOTHING")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let out = dir.join("sanitized.db");
        run_sanitize(&live, &out).await.unwrap();

        let url = format!("sqlite://{}?mode=ro", out.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        let qbit_pass: String = sqlx::query_scalar("SELECT qbit_pass FROM config WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            qbit_pass, "",
            "empty field must stay empty, not become [REDACTED]"
        );
        pool.close().await;
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sanitize_handles_missing_live_db_cleanly() {
        let dir = tmpdir();
        let live = dir.join("does-not-exist.db");
        let out = dir.join("sanitized.db");
        let err = run_sanitize(&live, &out).await.unwrap_err();
        assert!(err.to_lowercase().contains("not found"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sanitize_overwrites_stale_output_on_rerun() {
        // A second run over a stale output file must succeed.
        let dir = tmpdir();
        let live = dir.join("live.db");
        seed_live_db(&live).await;
        let out = dir.join("sanitized.db");
        run_sanitize(&live, &out).await.unwrap();
        run_sanitize(&live, &out).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
