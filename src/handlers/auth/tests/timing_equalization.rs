//! A username miss must cost a full bcrypt verify like a wrong password,
//! or response time enumerates usernames. The tolerance is deliberately
//! wide (CI jitter): it checks that both paths ran bcrypt, not that the
//! times match closely.

use std::time::Duration;

use crate::models::user;
use crate::test_support::in_memory_pool;

/// Samples per case; the median rules out a single scheduler blip, and
/// each costs a ~50 ms bcrypt.
const SAMPLE_COUNT: usize = 5;

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

async fn measure_verify(db: &sqlx::SqlitePool, username: &str, password: &str) -> Duration {
    let start = std::time::Instant::now();
    let _ = user::verify_user(db, username, password).await;
    start.elapsed()
}

/// A wrong password and an unknown username take comparable time.
#[tokio::test]
async fn miss_and_wrong_password_take_comparable_wall_time() {
    let db = in_memory_pool().await;
    user::create_user(&db, "realuser", "correct-horse-battery-staple")
        .await
        .expect("create user");

    let mut miss_samples = Vec::with_capacity(SAMPLE_COUNT);
    let mut wrong_samples = Vec::with_capacity(SAMPLE_COUNT);
    for _ in 0..SAMPLE_COUNT {
        miss_samples.push(measure_verify(&db, "nouser-does-not-exist", "any-password").await);
        wrong_samples.push(measure_verify(&db, "realuser", "wrong-password-goes-here").await);
    }
    let miss_median = median(miss_samples);
    let wrong_median = median(wrong_samples);

    // The floor is the real check: bcrypt at cost 10 takes 40 to 80 ms,
    // so a path under 10 ms skipped it.
    let floor = Duration::from_millis(10);
    assert!(
        miss_median >= floor,
        "username-miss took {miss_median:?} — too fast, likely skipped bcrypt verify"
    );
    assert!(
        wrong_median >= floor,
        "wrong-password took {wrong_median:?} — too fast, likely skipped bcrypt verify"
    );

    // Same order of magnitude; jitter can inflate one median 3x.
    let ratio = if miss_median > wrong_median {
        miss_median.as_nanos() as f64 / wrong_median.as_nanos() as f64
    } else {
        wrong_median.as_nanos() as f64 / miss_median.as_nanos() as f64
    };
    assert!(
        ratio < 10.0,
        "miss_median={miss_median:?} wrong_median={wrong_median:?} ratio={ratio:.2}×; \
         bcrypt verify likely skipped on one path"
    );
}
