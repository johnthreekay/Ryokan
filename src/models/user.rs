use sqlx::SqlitePool;
use std::sync::LazyLock;

#[allow(dead_code)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
}

/// A bcrypt hash of a dummy password. [`verify_user`] verifies against it
/// when the username doesn't exist, so that failure takes as long as a
/// wrong password and timing can't enumerate usernames.
static DUMMY_BCRYPT_HASH: LazyLock<String> = LazyLock::new(|| {
    bcrypt::hash("ryokan-timing-equalizer-dummy-password", 10)
        .expect("bcrypt::hash of a fixed input should not fail")
});

/// Build [`DUMMY_BCRYPT_HASH`] at startup. Built lazily, the first unknown
/// username would pay hash plus verify (~100ms instead of ~50ms), a one-shot
/// timing oracle.
pub fn warm_timing_equalizer() {
    let _ = &*DUMMY_BCRYPT_HASH;
}

/// Whether any account exists (first-run setup detection).
pub async fn has_users(db: &SqlitePool) -> Result<bool, sqlx::Error> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(db)
        .await?;
    Ok(count.0 > 0)
}

/// bcrypt-hash `password` at cost 10.
async fn hash_password(password: &str) -> Result<String, String> {
    // ~50ms of CPU: off the runtime workers.
    let password_owned = password.to_string();
    tokio::task::spawn_blocking(move || bcrypt::hash(&password_owned, 10))
        .await
        .map_err(|e| format!("Hash spawn_blocking failed: {}", e))?
        .map_err(|e| format!("Hash error: {}", e))
}

pub async fn create_user(db: &SqlitePool, username: &str, password: &str) -> Result<i64, String> {
    let hash = hash_password(password).await?;

    let result = sqlx::query("INSERT INTO users (username, password_hash) VALUES (?, ?)")
        .bind(username)
        .bind(&hash)
        .execute(db)
        .await
        .map_err(|e| format!("DB error: {}", e))?;

    Ok(result.last_insert_rowid())
}

/// Create the first-run admin account, but only while the users table
/// is empty. Returns `Ok(None)` when an account already exists.
///
/// The emptiness check and the insert are one statement, so two concurrent
/// `/setup` submissions can't both create an account (a `has_users()`
/// check first would let both pass during the bcrypt hash).
pub async fn create_first_user(
    db: &SqlitePool,
    username: &str,
    password: &str,
) -> Result<Option<i64>, String> {
    let hash = hash_password(password).await?;

    let result = sqlx::query(
        "INSERT INTO users (username, password_hash) \
         SELECT ?, ? WHERE NOT EXISTS (SELECT 1 FROM users)",
    )
    .bind(username)
    .bind(&hash)
    .execute(db)
    .await
    .map_err(|e| format!("DB error: {}", e))?;

    if result.rows_affected() == 0 {
        return Ok(None);
    }
    Ok(Some(result.last_insert_rowid()))
}

/// Wipe all user and session rows, for the `RYOKAN_RESET_AUTH` recovery
/// boot, so `/setup` opens again. Deliberately leaves `config` alone: a
/// password reset is not a factory reset.
pub async fn reset_all(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM sessions").execute(db).await?;
    sqlx::query("DELETE FROM users").execute(db).await?;
    Ok(())
}

/// Verify credentials and return the user if valid. An unknown username
/// still runs one `bcrypt::verify` (see [`DUMMY_BCRYPT_HASH`]).
pub async fn verify_user(
    db: &SqlitePool,
    username: &str,
    password: &str,
) -> Result<Option<User>, String> {
    // Case-insensitive: a phone capitalizes the first letter of a text
    // field. Should two names ever differ only in case, the exact one wins.
    let row: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT id, username, password_hash FROM users
         WHERE username = ? COLLATE NOCASE
         ORDER BY username = ? DESC LIMIT 1",
    )
    .bind(username)
    .bind(username)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("DB error: {}", e))?;

    // bcrypt::verify is ~50ms of CPU, so it runs on a blocking thread. Both
    // branches make exactly one verify and one spawn_blocking trip, keeping
    // their timing equal.
    let password_owned = password.to_string();
    match row {
        Some((id, uname, hash)) => {
            let hash_for_verify = hash.clone();
            let valid = tokio::task::spawn_blocking(move || {
                bcrypt::verify(&password_owned, &hash_for_verify).unwrap_or(false)
            })
            .await
            .map_err(|e| format!("verify spawn_blocking failed: {}", e))?;
            if valid {
                Ok(Some(User {
                    id,
                    username: uname,
                    password_hash: hash,
                }))
            } else {
                Ok(None)
            }
        }
        None => {
            // Same work as the Some branch, result discarded. The JoinError
            // propagates the same way too, so the two branches can't be told
            // apart by result shape either.
            let _ = tokio::task::spawn_blocking(move || {
                bcrypt::verify(&password_owned, &DUMMY_BCRYPT_HASH).unwrap_or(false)
            })
            .await
            .map_err(|e| format!("verify spawn_blocking failed: {}", e))?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reset_all_wipes_users_and_sessions() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();

        create_user(&db, "admin", "hunter2")
            .await
            .expect("create admin");

        sqlx::query("INSERT INTO sessions (token, user_id) VALUES ('sid', 1)")
            .execute(&db)
            .await
            .expect("seed session");

        assert!(has_users(&db).await.unwrap(), "user exists before reset");
        let session_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(session_count.0, 1);

        reset_all(&db).await.expect("reset_all");

        assert!(!has_users(&db).await.unwrap(), "users wiped");
        let session_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(session_count.0, 0, "sessions wiped");
    }

    /// Refused once any account exists, whatever the username.
    #[tokio::test]
    async fn create_first_user_only_inserts_into_empty_table() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();

        let first = create_first_user(&db, "admin", "hunter2")
            .await
            .expect("first account");
        assert!(first.is_some(), "empty table accepts the first account");

        let second = create_first_user(&db, "someone-else", "hunter2")
            .await
            .expect("second attempt is not a DB error");
        assert_eq!(second, None, "an existing account blocks the second");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count.0, 1);
    }
}
