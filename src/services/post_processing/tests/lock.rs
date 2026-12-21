//! `POST_PROC_LOCK`: a second overlapping `run_once` returns early
//! instead of queuing, so two runs can't double-import files.
//!
//! One test walks acquire, contend, drop, re-acquire in order. Split into
//! several, the harness would run them in parallel and `try_lock` races.

use crate::services::post_processing::POST_PROC_LOCK;

use super::POST_PROC_TEST_SERIALIZER;

#[tokio::test]
async fn post_proc_lock_serializes_via_try_lock_contention() {
    // Taken first, dropped last (reverse declaration order).
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let first = POST_PROC_LOCK
        .try_lock()
        .expect("lock must be free at test start");

    assert!(
        POST_PROC_LOCK.try_lock().is_err(),
        "second try_lock must fail while first guard is alive"
    );

    drop(first);

    // A leaked guard would leave the lock held for good.
    let _regained = POST_PROC_LOCK
        .try_lock()
        .expect("lock must be re-acquirable after prior holder drops");
}
