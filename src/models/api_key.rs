//! Scoped API keys: narrow per-integration keys (an iCal subscriber, a
//! search tool) instead of one full key.
//!
//! `key` is stored in plaintext, like every other integration key in
//! `config`. Encrypting only this column would protect nothing while
//! those sit beside it.
//!
//! Scopes:
//! - `calendar`: the iCal feed, `/api/calendar.ics`.
//! - `search`: search Nyaa (`GET /api/search/page`). Nothing is downloaded.
//! - `library:read`: `GET /api/library` and `GET /api/library/contains`.
//! - `library:write`: `POST /api/library/add`.
//! - `admin`: every other scope. Not a session: it opens the routes some
//!   scope opens, and no others.
//!
//! Default deny: a route takes a scoped key only with a per-scope
//! middleware on it or a row in
//! [`KEYED_ROUTES`](crate::handlers::scoped_auth::KEYED_ROUTES). Every
//! other route is cookie-only.

use sqlx::{Row, SqlitePool};

/// Every valid scope string, for the create-key form and the grant check.
pub const ALL_SCOPES: &[&str] = &[
    "calendar",
    "search",
    "library:read",
    "library:write",
    "admin",
];

/// An `api_keys` row without the key itself, which only [`create`] and
/// [`get_plaintext`] return.
#[derive(Debug, Clone)]
pub struct ApiKey {
    pub id: i64,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub enabled: bool,
}

impl ApiKey {
    /// Whether an enabled key holds `required` or `admin`. Exact,
    /// case-sensitive match against [`ALL_SCOPES`] vocabulary.
    pub fn grants(&self, required: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.scopes.iter().any(|s| s == "admin" || s == required)
    }

    /// `created_at` for the Settings card, in UTC, rendered on the
    /// server so the page needs no script to fill it in.
    pub fn created_at_display(&self) -> String {
        format_unix_ts(self.created_at)
    }

    /// Like [`created_at_display`](Self::created_at_display), or
    /// `"Never"`. `Some(0)` (a restored or hand-edited row) also reads
    /// "Never" rather than a 1970 date.
    pub fn last_used_display(&self) -> String {
        match self.last_used_at {
            Some(ts) if ts > 0 => format_unix_ts(ts),
            _ => "Never".to_string(),
        }
    }
}

fn format_unix_ts(secs: i64) -> String {
    crate::services::datetime::short_stamp(secs).unwrap_or_default()
}

/// 32 random bytes as 64 hex characters, like a session token.
pub fn generate_key() -> String {
    let bytes: [u8; 32] = rand::random();
    hex::encode(bytes)
}

/// Insert a key and return `(row_id, plaintext_key)`. Names may repeat.
/// An unknown scope is an error rather than a key that grants nothing.
pub async fn create(
    db: &SqlitePool,
    name: &str,
    scopes: &[String],
) -> Result<(i64, String), String> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err("Key name cannot be empty".to_string());
    }
    for scope in scopes {
        if !ALL_SCOPES.contains(&scope.as_str()) {
            return Err(format!("Unknown scope: {scope}"));
        }
    }
    let plaintext = generate_key();
    let scopes_json =
        serde_json::to_string(scopes).map_err(|e| format!("Failed to serialize scopes: {e}"))?;
    let row: (i64,) =
        sqlx::query_as("INSERT INTO api_keys (name, key, scopes) VALUES (?, ?, ?) RETURNING id")
            .bind(trimmed_name)
            .bind(&plaintext)
            .bind(&scopes_json)
            .fetch_one(db)
            .await
            .map_err(|e| format!("Failed to create API key: {e}"))?;
    Ok((row.0, plaintext))
}

/// The plaintext key for the Settings card's Show button. `None` for a
/// missing row or an empty `key` (a row from the older hashed schema,
/// which has no plaintext and must be recreated).
pub async fn get_plaintext(db: &SqlitePool, id: i64) -> Result<Option<String>, String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT key FROM api_keys WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| format!("Lookup failed: {e}"))?;
    Ok(row.and_then(|(k,)| if k.is_empty() { None } else { Some(k) }))
}

/// Every key, newest first.
pub async fn list(db: &SqlitePool) -> Result<Vec<ApiKey>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, scopes, created_at, last_used_at, enabled \
         FROM api_keys \
         ORDER BY created_at DESC",
    )
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(parse_row).collect())
}

/// The enabled key with this plaintext. A disabled key is treated as
/// deleted. The SQL index lookup is not constant-time, which is fine: a
/// timing oracle leaks at most whether the key exists, the same thing
/// the response says.
///
/// A sanitized backup's placeholder (`[REDACTED-key-1]`) is never a key,
/// even where a database still holds one: anyone can guess it.
pub async fn lookup_by_plaintext(
    db: &SqlitePool,
    plaintext: &str,
) -> Result<Option<ApiKey>, sqlx::Error> {
    if crate::services::sanitize::is_placeholder(plaintext) {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT id, name, scopes, created_at, last_used_at, enabled \
         FROM api_keys \
         WHERE key = ? AND enabled = 1",
    )
    .bind(plaintext)
    .fetch_optional(db)
    .await?;
    Ok(row.map(parse_row))
}

/// Stamp `last_used_at`. Callers ignore a failure rather than fail the
/// request.
pub async fn touch_last_used(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE api_keys SET last_used_at = strftime('%s', 'now') WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Delete a key by id. A missing id is not an error.
pub async fn delete(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM api_keys WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Revoke or restore a key without losing its name, scopes or history.
pub async fn set_enabled(db: &SqlitePool, id: i64, enabled: bool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE api_keys SET enabled = ? WHERE id = ?")
        .bind(if enabled { 1_i64 } else { 0_i64 })
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Malformed `scopes` JSON reads as no scopes, so the key still shows in
/// Settings and can be deleted.
fn parse_row(row: sqlx::sqlite::SqliteRow) -> ApiKey {
    let scopes_json: String = row.try_get("scopes").unwrap_or_default();
    let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
    let enabled: i64 = row.try_get("enabled").unwrap_or(0);
    ApiKey {
        id: row.try_get("id").unwrap_or(0),
        name: row.try_get("name").unwrap_or_default(),
        scopes,
        created_at: row.try_get("created_at").unwrap_or(0),
        last_used_at: row.try_get("last_used_at").ok(),
        enabled: enabled != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    #[tokio::test]
    async fn create_returns_plaintext_and_persists_it() {
        let pool = in_memory_pool().await;
        let (id, plaintext) = create(&pool, "Test", &["calendar".to_string()])
            .await
            .unwrap();
        assert!(id > 0);
        assert_eq!(plaintext.len(), 64, "32-byte hex = 64 chars");
        let stored: String = sqlx::query_scalar("SELECT key FROM api_keys WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, plaintext);
    }

    #[tokio::test]
    async fn get_plaintext_returns_the_stored_key() {
        let pool = in_memory_pool().await;
        let (id, plaintext) = create(&pool, "Test", &["calendar".to_string()])
            .await
            .unwrap();
        let revealed = get_plaintext(&pool, id).await.unwrap();
        assert_eq!(revealed, Some(plaintext));
    }

    #[tokio::test]
    async fn get_plaintext_returns_none_for_unknown_id() {
        let pool = in_memory_pool().await;
        let revealed = get_plaintext(&pool, 99_999).await.unwrap();
        assert!(revealed.is_none());
    }

    #[tokio::test]
    async fn get_plaintext_returns_none_for_upgrader_row_with_empty_key() {
        // A row from the older hashed schema has an empty `key`.
        let pool = in_memory_pool().await;
        let (id, _) = create(&pool, "Test", &["calendar".to_string()])
            .await
            .unwrap();
        sqlx::query("UPDATE api_keys SET key = '' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let revealed = get_plaintext(&pool, id).await.unwrap();
        assert!(revealed.is_none());
    }

    #[tokio::test]
    async fn create_rejects_unknown_scope() {
        let pool = in_memory_pool().await;
        let err = create(&pool, "Test", &["nonexistent".to_string()])
            .await
            .unwrap_err();
        assert!(err.contains("Unknown scope"));
    }

    #[tokio::test]
    async fn create_rejects_empty_name() {
        let pool = in_memory_pool().await;
        let err = create(&pool, "   ", &["calendar".to_string()])
            .await
            .unwrap_err();
        assert!(err.contains("cannot be empty"));
    }

    #[tokio::test]
    async fn lookup_by_plaintext_finds_enabled_key() {
        let pool = in_memory_pool().await;
        let (_, plaintext) = create(&pool, "Cal", &["calendar".to_string()])
            .await
            .unwrap();
        let found = lookup_by_plaintext(&pool, &plaintext).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "Cal");
    }

    #[tokio::test]
    async fn lookup_skips_disabled_key() {
        // Disabling must be a full revoke.
        let pool = in_memory_pool().await;
        let (id, plaintext) = create(&pool, "Cal", &["calendar".to_string()])
            .await
            .unwrap();
        set_enabled(&pool, id, false).await.unwrap();
        let found = lookup_by_plaintext(&pool, &plaintext).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn lookup_returns_none_for_unknown_plaintext() {
        let pool = in_memory_pool().await;
        let _ = create(&pool, "Cal", &["calendar".to_string()])
            .await
            .unwrap();
        let found = lookup_by_plaintext(&pool, "not-a-real-key").await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn lookup_never_matches_a_sanitized_placeholder() {
        // A sanitized database's keys read `[REDACTED-key-<rowid>]`, so
        // anyone could guess one where the placeholders were not cleared.
        let pool = in_memory_pool().await;
        let (id, _) = create(&pool, "Cal", &["calendar".to_string()])
            .await
            .unwrap();
        sqlx::query("UPDATE api_keys SET key = '[REDACTED-key-' || rowid || ']' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let placeholder = format!("[REDACTED-key-{id}]");
        let found = lookup_by_plaintext(&pool, &placeholder).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn grants_admin_satisfies_any_scope() {
        let key = ApiKey {
            id: 1,
            name: "A".into(),
            scopes: vec!["admin".to_string()],
            created_at: 0,
            last_used_at: None,
            enabled: true,
        };
        assert!(key.grants("calendar"));
        assert!(key.grants("library:write"));
        assert!(key.grants("admin"));
    }

    #[tokio::test]
    async fn grants_exact_match_required_for_non_admin() {
        let key = ApiKey {
            id: 1,
            name: "A".into(),
            scopes: vec!["calendar".to_string()],
            created_at: 0,
            last_used_at: None,
            enabled: true,
        };
        assert!(key.grants("calendar"));
        assert!(!key.grants("search"));
        assert!(!key.grants("library:read"));
    }

    #[tokio::test]
    async fn grants_returns_false_when_disabled() {
        // `lookup_by_plaintext` filters disabled rows too; this holds for
        // a key obtained any other way.
        let key = ApiKey {
            id: 1,
            name: "A".into(),
            scopes: vec!["admin".to_string()],
            created_at: 0,
            last_used_at: None,
            enabled: false,
        };
        assert!(!key.grants("calendar"));
    }

    #[tokio::test]
    async fn touch_last_used_stamps_recent_timestamp() {
        let pool = in_memory_pool().await;
        let (id, _) = create(&pool, "Cal", &["calendar".to_string()])
            .await
            .unwrap();
        let initial: Option<i64> =
            sqlx::query_scalar("SELECT last_used_at FROM api_keys WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(initial.is_none());
        touch_last_used(&pool, id).await.unwrap();
        let after: Option<i64> =
            sqlx::query_scalar("SELECT last_used_at FROM api_keys WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(after.is_some());
        let now = crate::services::datetime::now_unix();
        assert!(
            (now - after.unwrap()).abs() < 5,
            "stamp should be within ~5s of now"
        );
    }

    #[tokio::test]
    async fn delete_removes_row() {
        let pool = in_memory_pool().await;
        let (id, _) = create(&pool, "Cal", &["calendar".to_string()])
            .await
            .unwrap();
        delete(&pool, id).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn list_returns_newest_first() {
        let pool = in_memory_pool().await;
        let (a, _) = create(&pool, "first", &["calendar".to_string()])
            .await
            .unwrap();
        // `created_at` has one-second resolution; same-second rows have
        // no defined order.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let (b, _) = create(&pool, "second", &["library:read".to_string()])
            .await
            .unwrap();
        let keys = list(&pool).await.unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].id, b);
        assert_eq!(keys[1].id, a);
    }

    #[test]
    fn generate_key_produces_distinct_values() {
        let a = generate_key();
        let b = generate_key();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
    }
}
