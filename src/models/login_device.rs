//! Browsers that have logged in before, for the login throttle (OWASP's
//! "device cookies"). Failed logins are throttled per username and per IP,
//! so anyone failing as `admin` could lock the real admin out (from every
//! IP at once behind an untrusted reverse proxy). A login carrying a known
//! device cookie is throttled on that device's own bucket instead.
//!
//! The cookie holds a random token and the table its SHA-256, so a database
//! dump can't be replayed as a device.

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

pub const COOKIE: &str = "ryokan_device";

/// How long a device stays known without logging in again: 400 days,
/// the longest browsers keep a cookie.
pub const MAX_AGE_DAYS: i64 = 400;

/// The stored form of `token`, also its throttle bucket key.
pub fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Mint a device token for `user_id`. Returns the token for the cookie.
pub async fn create(db: &SqlitePool, user_id: i64) -> Result<String, sqlx::Error> {
    let bytes: [u8; 32] = rand::random();
    let token = hex::encode(bytes);
    sqlx::query("INSERT INTO login_devices (token_hash, user_id) VALUES (?, ?)")
        .bind(hash(&token))
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(token)
}

/// True when `token` belongs to a device that logged in within
/// [`MAX_AGE_DAYS`]. Read-only because it runs on every login attempt
/// carrying the cookie; [`touch`] marks the device used after a success.
/// A lookup error reads as unknown (the ordinary buckets apply).
pub async fn is_known(db: &SqlitePool, token: &str) -> bool {
    if !well_formed(token) {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM login_devices \
          WHERE token_hash = ? AND last_used_at > strftime('%s', 'now') - ?",
    )
    .bind(hash(token))
    .bind(MAX_AGE_DAYS * 86_400)
    .fetch_optional(db)
    .await
    .is_ok_and(|row| row.is_some())
}

/// Mark the device used after a successful login, which restarts its
/// [`MAX_AGE_DAYS`]. Best effort: a failed write only shortens how long
/// the device stays known.
pub async fn touch(db: &SqlitePool, token: &str) {
    if !well_formed(token) {
        return;
    }
    if let Err(e) = sqlx::query(
        "UPDATE login_devices SET last_used_at = strftime('%s', 'now') WHERE token_hash = ?",
    )
    .bind(hash(token))
    .execute(db)
    .await
    {
        tracing::warn!("could not mark the login device used: {e}");
    }
}

/// The shape [`create`] mints: 64 hex characters.
fn well_formed(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Drop devices unused for [`MAX_AGE_DAYS`].
pub async fn cleanup(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    let res =
        sqlx::query("DELETE FROM login_devices WHERE last_used_at <= strftime('%s', 'now') - ?")
            .bind(MAX_AGE_DAYS * 86_400)
            .execute(db)
            .await?;
    Ok(res.rows_affected())
}
