//! The linked AniList or MyAnimeList account: OAuth tokens and per-list
//! import preferences.
//!
//! Tokens are AEAD-encrypted at rest via [`crate::services::crypto`].
//! Callers pass and receive plaintext; encryption happens inside this
//! module so no call site can forget it.
//!
//! At most one account is linked at a time. `UNIQUE(provider)` only
//! covers one row per provider; the one-total rule lives in [`link`].
//! Switching accounts means [`unlink`] first.

use sqlx::SqlitePool;

use crate::services::crypto;

pub const PROVIDER_ANILIST: &str = "anilist";
pub const PROVIDER_MAL: &str = "mal";

/// A linked account with its tokens decrypted.
///
/// `Debug` is hand-written to redact the tokens, so a stray `{acct:?}`
/// can't leak one into the logs. A new token field must be redacted
/// there too.
#[derive(Clone)]
pub struct ExternalAccount {
    pub id: i64,
    pub provider: String,
    pub provider_user_id: String,
    pub username: String,
    pub access_token: String,
    /// Empty for AL (implicit grant has no refresh token).
    pub refresh_token: String,
    pub access_token_expires_at: Option<i64>,
    pub score_format: String,
    pub list_last_synced_at: Option<i64>,
    pub list_full_resync_at: Option<i64>,
    pub linked_at: i64,
    pub import_watching: bool,
    pub import_planning: bool,
    pub import_paused: bool,
    pub import_dropped: bool,
    pub import_completed: bool,
    pub skip_already_watched: bool,
    /// Entries from the last sync that couldn't be mapped MAL to AL
    /// (always 0 for AL). Shown as a banner in Settings.
    pub last_sync_deferred_count: i64,
    /// Set when the last sync failed on auth (AL 401/403, MAL refresh
    /// token dead), cleared by the next good one. Drives the "Re-link
    /// required" banner, the only sign the quiet sync has stopped.
    pub last_sync_auth_failed: bool,
    /// The list entries a later delta sync tries again, as
    /// `external_sync::cursor::FailedEntries` writes them.
    pub sync_failed_entries: String,
}

/// Input for [`link`], filled by the OAuth handler after the token
/// exchange. `Debug` redacts the tokens, as for [`ExternalAccount`].
#[derive(Clone)]
pub struct LinkRequest {
    pub provider: String,
    pub provider_user_id: String,
    pub username: String,
    pub access_token: String,
    pub refresh_token: String,
    pub access_token_expires_at: Option<i64>,
    pub score_format: String,
}

impl std::fmt::Debug for ExternalAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalAccount")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("provider_user_id", &self.provider_user_id)
            .field("username", &self.username)
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("access_token_expires_at", &self.access_token_expires_at)
            .field("score_format", &self.score_format)
            .field("list_last_synced_at", &self.list_last_synced_at)
            .field("list_full_resync_at", &self.list_full_resync_at)
            .field("linked_at", &self.linked_at)
            .field("import_watching", &self.import_watching)
            .field("import_planning", &self.import_planning)
            .field("import_paused", &self.import_paused)
            .field("import_dropped", &self.import_dropped)
            .field("import_completed", &self.import_completed)
            .field("skip_already_watched", &self.skip_already_watched)
            .field("last_sync_deferred_count", &self.last_sync_deferred_count)
            .field("last_sync_auth_failed", &self.last_sync_auth_failed)
            .field("sync_failed_entries", &self.sync_failed_entries)
            .finish()
    }
}

impl std::fmt::Debug for LinkRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkRequest")
            .field("provider", &self.provider)
            .field("provider_user_id", &self.provider_user_id)
            .field("username", &self.username)
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("access_token_expires_at", &self.access_token_expires_at)
            .field("score_format", &self.score_format)
            .finish()
    }
}

/// The linked account, or `None`. Tokens that fail to decrypt (tampered
/// blob, changed key) are `Err`, not `None`, so the UI can tell
/// "re-link required" from "not linked".
pub async fn get_current(db: &SqlitePool) -> Result<Option<ExternalAccount>, String> {
    current_raw(db)
        .await?
        .map(ExternalAccountRaw::into_plaintext)
        .transpose()
}

/// The linked account's row with its tokens still encrypted. `Err` is
/// a query failure only, so a caller can tell it apart from tokens
/// that no longer decrypt.
async fn current_raw(db: &SqlitePool) -> Result<Option<ExternalAccountRaw>, String> {
    // At most one row exists. The ORDER BY is defensive: if a manual
    // edit ever left two, the newest is the one to show.
    sqlx::query_as::<_, ExternalAccountRaw>(
        "SELECT id, provider, provider_user_id, username,
                access_token_encrypted, refresh_token_encrypted,
                access_token_expires_at, score_format,
                list_last_synced_at, list_full_resync_at, linked_at,
                import_watching, import_planning, import_paused,
                import_dropped, import_completed, skip_already_watched,
                last_sync_deferred_count, last_sync_auth_failed,
                sync_failed_entries
           FROM external_accounts
          ORDER BY linked_at DESC
          LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .map_err(|e| format!("external_accounts query failed: {e}"))
}

/// The linked account's id, provider and username, without touching
/// its tokens: what unlinking needs when the tokens no longer decrypt.
pub async fn current_row(db: &SqlitePool) -> Result<Option<(i64, String, String)>, String> {
    sqlx::query_as(
        "SELECT id, provider, username FROM external_accounts ORDER BY linked_at DESC LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .map_err(|e| format!("external_accounts query failed: {e}"))
}

/// The linked account's provider, and whether its last sync failed on the
/// sign-in ([`ExternalAccount::last_sync_auth_failed`]).
pub async fn sign_in_failed(db: &SqlitePool) -> Result<Option<(String, bool)>, String> {
    sqlx::query_as(
        "SELECT provider, last_sync_auth_failed FROM external_accounts ORDER BY linked_at DESC LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .map_err(|e| format!("external_accounts query failed: {e}"))
}

/// Link an account. Refused while another account is linked; callers
/// `unlink` first to switch.
///
/// Re-linking the same provider user updates tokens, `score_format` and
/// username in place and returns the existing id, so `link` is
/// idempotent for one user.
pub async fn link(db: &SqlitePool, req: LinkRequest) -> Result<i64, String> {
    let now = current_unix_ts();

    let access_encrypted = crypto::encrypt(req.access_token.as_bytes())
        .map_err(|e| format!("encrypt access token: {e}"))?;
    let refresh_encrypted = crypto::encrypt(req.refresh_token.as_bytes())
        .map_err(|e| format!("encrypt refresh token: {e}"))?;

    // No explicit transaction: each statement is atomic under SQLite's
    // write lock, so the check and the write can't interleave with
    // another link. First an UPDATE for a re-link of the same user,
    // then an INSERT ... WHERE NOT EXISTS for a fresh link.
    let updated: Option<i64> = sqlx::query_scalar(
        "UPDATE external_accounts
            SET access_token_encrypted = ?,
                refresh_token_encrypted = ?,
                access_token_expires_at = ?,
                score_format = ?,
                username = ?
          WHERE provider = ? AND provider_user_id = ?
          RETURNING id",
    )
    .bind(&access_encrypted)
    .bind(&refresh_encrypted)
    .bind(req.access_token_expires_at)
    .bind(&req.score_format)
    .bind(&req.username)
    .bind(&req.provider)
    .bind(&req.provider_user_id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("external_accounts re-link UPDATE failed: {e}"))?;

    if let Some(id) = updated {
        return Ok(id);
    }

    // An account whose tokens no longer decrypt (the key changed: a
    // restored key-less or sanitized backup, `RYOKAN_ENCRYPTION_KEY` set
    // over a stale key file) can't be used, so it makes way for this
    // link rather than blocking it forever. Only a decrypt failure
    // counts: a query error propagates, so a DB hiccup never unlinks a
    // valid account.
    if let Some(raw) = current_raw(db).await? {
        let id = raw.id;
        if raw.into_plaintext().is_err() {
            unlink(db, id).await?;
        }
    }

    // NOT EXISTS refuses any existing row, so a different user of the
    // same provider gets the friendly error below instead of a raw
    // UNIQUE(provider) failure.
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO external_accounts
            (provider, provider_user_id, username,
             access_token_encrypted, refresh_token_encrypted,
             access_token_expires_at, score_format, linked_at)
         SELECT ?, ?, ?, ?, ?, ?, ?, ?
          WHERE NOT EXISTS (SELECT 1 FROM external_accounts)
         RETURNING id",
    )
    .bind(&req.provider)
    .bind(&req.provider_user_id)
    .bind(&req.username)
    .bind(&access_encrypted)
    .bind(&refresh_encrypted)
    .bind(req.access_token_expires_at)
    .bind(&req.score_format)
    .bind(now)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("external_accounts INSERT failed: {e}"))?;

    inserted.ok_or_else(|| {
        "Another external account is already linked; unlink it first before switching accounts."
            .into()
    })
}

/// Remove the linked account. Imported series stay, but the account's
/// state goes: `user_score` on its synced series, its custom-list
/// memberships, and (by the FK's ON DELETE SET NULL)
/// `series.synced_from_external_account_id`.
///
/// Scores are wiped because they are read against the account's
/// `score_format`: an AL POINT_100 score would show as `You: 85` under
/// a later MAL link.
pub async fn unlink(db: &SqlitePool, id: i64) -> Result<(), String> {
    // One transaction, so a crash can't leave half-cleaned state.
    // `BEGIN IMMEDIATE`: the read comes before the writes, and a deferred
    // transaction that has read is refused the write lock at once
    // ("database is locked") if another connection wrote meanwhile,
    // instead of waiting under the busy timeout.
    let mut tx = db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| format!("external_accounts unlink begin: {e}"))?;

    let provider: Option<String> =
        sqlx::query_scalar("SELECT provider FROM external_accounts WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| format!("external_accounts read for provider: {e}"))?;

    // Before the DELETE: the FK's SET NULL would lose the join key.
    sqlx::query("UPDATE series SET user_score = NULL WHERE synced_from_external_account_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("user_score wipe failed: {e}"))?;

    // Otherwise the library's list filter keeps the old account's lists
    // and a different account inherits stale memberships.
    if let Some(provider) = provider.as_deref() {
        crate::models::series_custom_lists::clear_for_provider(&mut tx, provider)
            .await
            .map_err(|e| format!("series_custom_lists wipe failed: {e}"))?;
    }

    sqlx::query("DELETE FROM external_accounts WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("external_accounts DELETE failed: {e}"))?;

    tx.commit()
        .await
        .map_err(|e| format!("external_accounts unlink commit: {e}"))?;
    Ok(())
}

/// Store refreshed tokens (plaintext in, encrypted at rest).
pub async fn update_tokens(
    db: &SqlitePool,
    id: i64,
    access_token: &str,
    refresh_token: &str,
    expires_at: Option<i64>,
) -> Result<(), String> {
    let access_encrypted =
        crypto::encrypt(access_token.as_bytes()).map_err(|e| format!("encrypt access: {e}"))?;
    let refresh_encrypted =
        crypto::encrypt(refresh_token.as_bytes()).map_err(|e| format!("encrypt refresh: {e}"))?;
    sqlx::query(
        "UPDATE external_accounts
            SET access_token_encrypted = ?,
                refresh_token_encrypted = ?,
                access_token_expires_at = ?
          WHERE id = ?",
    )
    .bind(access_encrypted)
    .bind(refresh_encrypted)
    .bind(expires_at)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| format!("update_tokens UPDATE failed: {e}"))?;
    Ok(())
}

/// Per-list import preferences, one per checkbox on the account card.
/// Saved together so a partial update can't mix old and new values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportPreferences {
    pub import_watching: bool,
    pub import_planning: bool,
    pub import_paused: bool,
    pub import_dropped: bool,
    pub import_completed: bool,
    pub skip_already_watched: bool,
}

/// Record the last sync's MAL-to-AL mapping failures (AL passes 0).
pub async fn update_last_sync_deferred_count(
    db: &SqlitePool,
    id: i64,
    count: i64,
) -> Result<(), String> {
    sqlx::query("UPDATE external_accounts SET last_sync_deferred_count = ? WHERE id = ?")
        .bind(count)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("update_last_sync_deferred_count: {e}"))?;
    Ok(())
}

/// Set or clear [`ExternalAccount::last_sync_auth_failed`].
pub async fn update_last_sync_auth_failed(
    db: &SqlitePool,
    id: i64,
    flag: bool,
) -> Result<(), String> {
    sqlx::query("UPDATE external_accounts SET last_sync_auth_failed = ? WHERE id = ?")
        .bind(if flag { 1_i64 } else { 0_i64 })
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("update_last_sync_auth_failed: {e}"))?;
    Ok(())
}

/// Store the account's current score format, so a change made on AL
/// after linking reaches the "You: X" badge. Empty (AL omitted the
/// field) keeps the stored value.
pub async fn update_score_format(
    db: &SqlitePool,
    id: i64,
    score_format: &str,
) -> Result<(), String> {
    if score_format.is_empty() {
        return Ok(());
    }
    sqlx::query("UPDATE external_accounts SET score_format = ? WHERE id = ?")
        .bind(score_format)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("update_score_format failed: {e}"))?;
    Ok(())
}

/// Stamp the sync cursors after a successful tick: `list_last_synced_at`
/// always, `list_full_resync_at` too after a full (weekly backstop) sync.
pub async fn stamp_list_synced(
    db: &SqlitePool,
    id: i64,
    now_unix_ts: i64,
    was_full_sync: bool,
) -> Result<(), String> {
    if was_full_sync {
        sqlx::query(
            "UPDATE external_accounts
                SET list_last_synced_at = ?,
                    list_full_resync_at = ?
              WHERE id = ?",
        )
        .bind(now_unix_ts)
        .bind(now_unix_ts)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("stamp_list_synced (full) failed: {e}"))?;
    } else {
        sqlx::query(
            "UPDATE external_accounts
                SET list_last_synced_at = ?
              WHERE id = ?",
        )
        .bind(now_unix_ts)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("stamp_list_synced (delta) failed: {e}"))?;
    }
    Ok(())
}

/// Store [`ExternalAccount::sync_failed_entries`].
pub async fn update_sync_failed_entries(
    db: &SqlitePool,
    id: i64,
    failed_entries: &str,
) -> Result<(), String> {
    sqlx::query("UPDATE external_accounts SET sync_failed_entries = ? WHERE id = ?")
        .bind(failed_entries)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("update_sync_failed_entries failed: {e}"))?;
    Ok(())
}

pub async fn update_preferences(
    db: &SqlitePool,
    id: i64,
    prefs: ImportPreferences,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE external_accounts
            SET import_watching = ?,
                import_planning = ?,
                import_paused = ?,
                import_dropped = ?,
                import_completed = ?,
                skip_already_watched = ?
          WHERE id = ?",
    )
    .bind(prefs.import_watching)
    .bind(prefs.import_planning)
    .bind(prefs.import_paused)
    .bind(prefs.import_dropped)
    .bind(prefs.import_completed)
    .bind(prefs.skip_already_watched)
    .bind(id)
    .execute(db)
    .await
    .map_err(|e| format!("update_preferences UPDATE failed: {e}"))?;
    Ok(())
}

fn current_unix_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(sqlx::FromRow)]
struct ExternalAccountRaw {
    id: i64,
    provider: String,
    provider_user_id: String,
    username: String,
    access_token_encrypted: Vec<u8>,
    refresh_token_encrypted: Vec<u8>,
    access_token_expires_at: Option<i64>,
    score_format: String,
    list_last_synced_at: Option<i64>,
    list_full_resync_at: Option<i64>,
    linked_at: i64,
    import_watching: bool,
    import_planning: bool,
    import_paused: bool,
    import_dropped: bool,
    import_completed: bool,
    skip_already_watched: bool,
    last_sync_deferred_count: i64,
    last_sync_auth_failed: bool,
    sync_failed_entries: String,
}

impl ExternalAccountRaw {
    fn into_plaintext(self) -> Result<ExternalAccount, String> {
        let access_bytes = crypto::decrypt(&self.access_token_encrypted)
            .map_err(|e| format!("decrypt access token: {e}"))?;
        // AL's empty refresh token is stored as an encrypted empty
        // string (a tagged blob that decrypts to nothing). An empty
        // column is also read as no token.
        let refresh_bytes = if self.refresh_token_encrypted.is_empty() {
            Vec::new()
        } else {
            crypto::decrypt(&self.refresh_token_encrypted)
                .map_err(|e| format!("decrypt refresh token: {e}"))?
        };
        let access_token = String::from_utf8(access_bytes)
            .map_err(|e| format!("access token is not UTF-8: {e}"))?;
        let refresh_token = String::from_utf8(refresh_bytes)
            .map_err(|e| format!("refresh token is not UTF-8: {e}"))?;
        Ok(ExternalAccount {
            id: self.id,
            provider: self.provider,
            provider_user_id: self.provider_user_id,
            username: self.username,
            access_token,
            refresh_token,
            access_token_expires_at: self.access_token_expires_at,
            score_format: self.score_format,
            list_last_synced_at: self.list_last_synced_at,
            list_full_resync_at: self.list_full_resync_at,
            linked_at: self.linked_at,
            import_watching: self.import_watching,
            import_planning: self.import_planning,
            import_paused: self.import_paused,
            import_dropped: self.import_dropped,
            import_completed: self.import_completed,
            skip_already_watched: self.skip_already_watched,
            last_sync_deferred_count: self.last_sync_deferred_count,
            last_sync_auth_failed: self.last_sync_auth_failed,
            sync_failed_entries: self.sync_failed_entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    async fn in_memory_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&pool).await.unwrap();
        pool
    }

    fn sample_anilist_request() -> LinkRequest {
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: "12345".to_string(),
            username: "user123".to_string(),
            access_token: "al-access-token-abc".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        }
    }

    fn sample_mal_request() -> LinkRequest {
        LinkRequest {
            provider: PROVIDER_MAL.to_string(),
            provider_user_id: "mal_user".to_string(),
            username: "mal_user".to_string(),
            access_token: "mal-access-token-xyz".to_string(),
            refresh_token: "mal-refresh-token-uvw".to_string(),
            access_token_expires_at: Some(1_800_000_000),
            score_format: "POINT_10".to_string(),
        }
    }

    #[tokio::test]
    async fn get_current_returns_none_when_no_account_linked() {
        let db = in_memory_pool().await;
        assert!(get_current(&db).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn link_then_get_roundtrips_plaintext_tokens() {
        let db = in_memory_pool().await;
        let id = link(&db, sample_mal_request()).await.unwrap();
        let got = get_current(&db).await.unwrap().expect("linked");
        assert_eq!(got.id, id);
        assert_eq!(got.access_token, "mal-access-token-xyz");
        assert_eq!(got.refresh_token, "mal-refresh-token-uvw");
        assert_eq!(got.provider, PROVIDER_MAL);
        assert_eq!(got.access_token_expires_at, Some(1_800_000_000));
    }

    #[tokio::test]
    async fn link_second_provider_is_rejected_while_first_exists() {
        let db = in_memory_pool().await;
        link(&db, sample_anilist_request()).await.unwrap();
        let err = link(&db, sample_mal_request()).await.unwrap_err();
        assert!(
            err.to_lowercase().contains("already linked"),
            "error must call out the one-at-a-time rule: {err}"
        );
    }

    #[tokio::test]
    async fn link_same_provider_and_user_is_idempotent_and_updates_tokens() {
        let db = in_memory_pool().await;
        let first_id = link(&db, sample_mal_request()).await.unwrap();

        let mut updated = sample_mal_request();
        updated.access_token = "mal-rotated-access".to_string();
        updated.refresh_token = "mal-rotated-refresh".to_string();
        updated.access_token_expires_at = Some(1_900_000_000);
        let second_id = link(&db, updated).await.unwrap();
        assert_eq!(first_id, second_id, "same row re-used on re-link");

        let got = get_current(&db).await.unwrap().expect("still linked");
        assert_eq!(got.access_token, "mal-rotated-access");
        assert_eq!(got.refresh_token, "mal-rotated-refresh");
        assert_eq!(got.access_token_expires_at, Some(1_900_000_000));
    }

    #[tokio::test]
    async fn an_account_whose_tokens_no_longer_decrypt_makes_way_for_a_new_link() {
        // After a key change the old row can't be read, so it must not
        // block a new link.
        let db = in_memory_pool().await;
        link(&db, sample_mal_request()).await.unwrap();
        sqlx::query("UPDATE external_accounts SET access_token_encrypted = x'00', refresh_token_encrypted = x'00'")
            .execute(&db)
            .await
            .unwrap();
        assert!(
            get_current(&db).await.is_err(),
            "unreadable, as after a key change"
        );

        let mut other_user = sample_mal_request();
        other_user.provider_user_id = "different_mal_user".to_string();
        link(&db, other_user)
            .await
            .expect("the stale row makes way");
        let current = get_current(&db).await.unwrap().unwrap();
        assert_eq!(current.provider_user_id, "different_mal_user");
    }

    #[tokio::test]
    async fn a_failed_read_during_a_link_leaves_the_linked_account_alone() {
        // A query error is not a decrypt failure: it must not read as
        // "stale" and unlink a valid account.
        let db = in_memory_pool().await;
        link(&db, sample_mal_request()).await.unwrap();
        // A read failure the narrow `current_row` query doesn't hit.
        sqlx::query("UPDATE external_accounts SET last_sync_deferred_count = 'unreadable'")
            .execute(&db)
            .await
            .unwrap();
        let mut other_user = sample_mal_request();
        other_user.provider_user_id = "different_mal_user".to_string();
        assert!(link(&db, other_user).await.is_err());
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT provider_user_id FROM external_accounts")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(rows, vec![sample_mal_request().provider_user_id]);
    }

    #[tokio::test]
    async fn link_same_provider_different_user_id_is_rejected() {
        // Must reach the friendly "unlink first" error, not the raw
        // UNIQUE(provider) constraint failure.
        let db = in_memory_pool().await;
        link(&db, sample_mal_request()).await.unwrap();
        let mut other_user = sample_mal_request();
        other_user.provider_user_id = "different_mal_user".to_string();
        let err = link(&db, other_user).await.unwrap_err();
        assert!(
            err.contains("Another external account is already linked"),
            "expected friendly unlink-first message, got: {err}"
        );
        assert!(
            !err.to_lowercase().contains("unique"),
            "raw SQL constraint error must not leak through to the user: {err}"
        );
    }

    #[tokio::test]
    async fn unlink_removes_row_and_leaves_slot_open() {
        let db = in_memory_pool().await;
        let id = link(&db, sample_anilist_request()).await.unwrap();
        unlink(&db, id).await.unwrap();
        assert!(get_current(&db).await.unwrap().is_none());

        link(&db, sample_mal_request()).await.unwrap();
        assert_eq!(
            get_current(&db).await.unwrap().unwrap().provider,
            PROVIDER_MAL
        );
    }

    #[tokio::test]
    async fn update_tokens_encrypts_new_plaintext_and_roundtrips() {
        let db = in_memory_pool().await;
        let id = link(&db, sample_mal_request()).await.unwrap();
        update_tokens(&db, id, "new-access", "new-refresh", Some(2_000_000_000))
            .await
            .unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert_eq!(got.access_token, "new-access");
        assert_eq!(got.refresh_token, "new-refresh");
        assert_eq!(got.access_token_expires_at, Some(2_000_000_000));
    }

    #[tokio::test]
    async fn update_preferences_persists_all_six_flags() {
        let db = in_memory_pool().await;
        let id = link(&db, sample_anilist_request()).await.unwrap();
        let prefs = ImportPreferences {
            import_watching: true,
            import_planning: false,
            import_paused: true,
            import_dropped: true,
            import_completed: true,
            skip_already_watched: true,
        };
        update_preferences(&db, id, prefs).await.unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert!(got.import_watching);
        assert!(!got.import_planning);
        assert!(got.import_paused);
        assert!(got.import_dropped);
        assert!(got.import_completed);
        assert!(got.skip_already_watched);
    }

    #[tokio::test]
    async fn default_preferences_match_the_plan_doc() {
        // Pins the schema defaults a first link starts with.
        let db = in_memory_pool().await;
        link(&db, sample_anilist_request()).await.unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert!(got.import_watching, "Watching default on");
        assert!(got.import_planning, "PTW default on");
        assert!(!got.import_paused, "Paused default off");
        assert!(!got.import_dropped, "Dropped default off");
        assert!(!got.import_completed, "Completed default off");
        assert!(!got.skip_already_watched, "Skip-watched default off");
    }

    #[tokio::test]
    async fn stamp_list_synced_delta_only_writes_last_synced_at() {
        let db = in_memory_pool().await;
        let id = link(&db, sample_anilist_request()).await.unwrap();
        stamp_list_synced(&db, id, 1_700_000_000, false)
            .await
            .unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert_eq!(got.list_last_synced_at, Some(1_700_000_000));
        assert!(
            got.list_full_resync_at.is_none(),
            "delta tick must not advance the full-resync cursor"
        );
    }

    #[tokio::test]
    async fn stamp_list_synced_full_writes_both_cursors() {
        let db = in_memory_pool().await;
        let id = link(&db, sample_anilist_request()).await.unwrap();
        stamp_list_synced(&db, id, 1_700_000_000, true)
            .await
            .unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert_eq!(got.list_last_synced_at, Some(1_700_000_000));
        assert_eq!(got.list_full_resync_at, Some(1_700_000_000));
    }

    #[tokio::test]
    async fn stamp_list_synced_delta_after_full_keeps_full_cursor() {
        // The weekly backstop is measured from the last full sync.
        let db = in_memory_pool().await;
        let id = link(&db, sample_anilist_request()).await.unwrap();
        stamp_list_synced(&db, id, 100, true).await.unwrap();
        stamp_list_synced(&db, id, 500, false).await.unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert_eq!(got.list_last_synced_at, Some(500));
        assert_eq!(got.list_full_resync_at, Some(100));
    }

    #[tokio::test]
    async fn empty_refresh_token_roundtrips_as_empty_string() {
        // AL has no refresh token (implicit grant).
        let db = in_memory_pool().await;
        link(&db, sample_anilist_request()).await.unwrap();
        let got = get_current(&db).await.unwrap().unwrap();
        assert!(
            got.refresh_token.is_empty(),
            "AL refresh token must roundtrip as empty"
        );
    }
}
