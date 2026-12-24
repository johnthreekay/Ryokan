use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use crate::models::log::{self, LogCategory, LogLevel};
use crate::process_wide::ProcessWide;

/// Minimum `LogLevel::severity()` written to the `logs` table (default
/// Info, 2). The console is filtered by `RUST_LOG` alone.
static MIN_DB_LOG_LEVEL: AtomicU8 = AtomicU8::new(2);

/// Set the table's floor. `main.rs` calls it once at startup from
/// `RYOKAN_DB_LOG_LEVEL`.
pub fn set_min_db_log_level(level: LogLevel) {
    MIN_DB_LOG_LEVEL.store(level.severity(), Ordering::Relaxed);
}

/// Write to `tracing` and, at or above the floor, to the `logs` table.
pub async fn log(
    db: &SqlitePool,
    level: LogLevel,
    category: LogCategory,
    message: &str,
    detail: &str,
) {
    match level {
        LogLevel::Trace => {
            tracing::trace!(category = category.as_str(), detail = detail, "{}", message)
        }
        LogLevel::Debug => {
            tracing::debug!(category = category.as_str(), detail = detail, "{}", message)
        }
        LogLevel::Info => {
            tracing::info!(category = category.as_str(), detail = detail, "{}", message)
        }
        LogLevel::Warn => {
            tracing::warn!(category = category.as_str(), detail = detail, "{}", message)
        }
        LogLevel::Error => {
            tracing::error!(category = category.as_str(), detail = detail, "{}", message)
        }
    }

    // A failed table write is only traced: logging never fails the caller.
    if level.severity() < MIN_DB_LOG_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    if let Err(e) = log::insert(db, level, category, message, detail).await {
        tracing::error!("Failed to write log to database: {}", e);
    }
}

#[allow(dead_code)]
pub async fn trace(db: &SqlitePool, category: LogCategory, message: &str, detail: &str) {
    log(db, LogLevel::Trace, category, message, detail).await;
}

pub async fn debug(db: &SqlitePool, category: LogCategory, message: &str, detail: &str) {
    log(db, LogLevel::Debug, category, message, detail).await;
}

pub async fn info(db: &SqlitePool, category: LogCategory, message: &str, detail: &str) {
    log(db, LogLevel::Info, category, message, detail).await;
}

/// When each key of [`first_in_window`] was last let through.
static SEEN: ProcessWide<Mutex<HashMap<String, Instant>>> = ProcessWide::new(Default::default);

/// True the first time `key` is seen in each `window`. For log lines an
/// unauthenticated client can repeat in a loop (a wrong scoped API key, a
/// throttled login), each of which would otherwise be a database row.
/// Past 4096 keys the expired ones are dropped, then all of them.
pub fn first_in_window(key: &str, window: std::time::Duration) -> bool {
    let mut seen = SEEN.lock().unwrap();
    let now = Instant::now();
    if seen.len() > 4096 {
        seen.retain(|_, at| now.duration_since(*at) < window);
        if seen.len() > 4096 {
            seen.clear();
        }
    }
    match seen.get(key) {
        Some(at) if now.duration_since(*at) < window => false,
        _ => {
            seen.insert(key.to_string(), now);
            true
        }
    }
}

#[cfg(feature = "test-support")]
pub fn clear_windows_for_tests() {
    SEEN.lock().unwrap().clear();
}

pub async fn warn(db: &SqlitePool, category: LogCategory, message: &str, detail: &str) {
    log(db, LogLevel::Warn, category, message, detail).await;
}

pub async fn error(db: &SqlitePool, category: LogCategory, message: &str, detail: &str) {
    log(db, LogLevel::Error, category, message, detail).await;
}

#[cfg(test)]
mod first_in_window_tests {
    use super::*;

    #[test]
    fn first_in_window_admits_one_line_per_key_per_window() {
        let w = std::time::Duration::from_secs(60);
        assert!(first_in_window("test:window:a", w));
        assert!(!first_in_window("test:window:a", w));
        assert!(first_in_window("test:window:b", w), "keys are separate");
        assert!(first_in_window(
            "test:window:zero",
            std::time::Duration::ZERO
        ));
        assert!(
            first_in_window("test:window:zero", std::time::Duration::ZERO),
            "an elapsed window admits again"
        );
    }
}
