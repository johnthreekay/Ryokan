//! The first-run gate through `handler_router`: until an account exists,
//! protected paths and `/login` redirect to `/setup`; after, `/setup`
//! redirects to `/login`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;

use crate::test_support::{
    build_test_app_state, handler_router, in_memory_pool, logged_in_session,
};

/// A fresh install: `build_test_app_state` starts `users_exist` true.
fn fresh_install_state(db: sqlx::SqlitePool) -> crate::AppState {
    let mut state = build_test_app_state(db, None);
    state.users_exist = Arc::new(AtomicBool::new(false));
    state
}

// ─── /setup GET ────────────────────────────────────────────────────

#[tokio::test]
async fn setup_page_renders_before_any_user_exists() {
    let db = in_memory_pool().await;
    let state = fresh_install_state(db);
    let app = handler_router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/setup")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("text/html"),
        "setup page should render HTML"
    );
}

#[tokio::test]
async fn setup_page_redirects_to_login_when_users_exist() {
    let db = in_memory_pool().await;
    // Seed a user so `has_users` returns true.
    let (state, _cookie) = logged_in_session(&db).await;
    let app = handler_router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/setup")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::SEE_OTHER | StatusCode::FOUND
    ));
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(location, "/login");
}

// ─── /login GET's pre-user redirect ───────────────────────────────

#[tokio::test]
async fn login_page_redirects_to_setup_before_any_user_exists() {
    let db = in_memory_pool().await;
    let state = fresh_install_state(db);
    let app = handler_router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::SEE_OTHER | StatusCode::FOUND
    ));
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(location, "/setup");
}

#[tokio::test]
async fn login_page_renders_when_users_exist() {
    let db = in_memory_pool().await;
    let (state, _cookie) = logged_in_session(&db).await;
    let app = handler_router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

// ─── users_exist atomic cache ─────────────────────────────────────

#[tokio::test]
async fn users_exist_atomic_promotes_on_first_protected_request() {
    // A stale `users_exist = false` with a user in the table: the
    // middleware promotes the cache.
    let db = in_memory_pool().await;
    let state = fresh_install_state(db.clone());
    // Not `logged_in_session`: no cookie wanted.
    crate::models::user::create_user(&db, "cache-test", "hunter2-cache-test")
        .await
        .unwrap();
    assert!(
        !state.users_exist.load(Ordering::Relaxed),
        "cache should start false"
    );

    // Promoted, then the session check sends it to /login, not /setup.
    let app = handler_router(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(location, "/login", "should redirect to /login, not /setup");
    assert!(
        state.users_exist.load(Ordering::Relaxed),
        "cache should be promoted to true after successful has_users read"
    );
}

/// `/setup` seeds a default `config` row: the per-tab Settings saves
/// refuse to run without one.
#[tokio::test]
async fn setup_submit_seeds_default_config_row() {
    let db = in_memory_pool().await;
    let state = fresh_install_state(db.clone());

    // No row before setup.
    let pre = crate::models::config::get_config(&db).await.unwrap();
    assert!(
        pre.is_none(),
        "no config row should exist on a fresh install before /setup runs"
    );

    let app = handler_router(state);
    let body = "username=admin&password=hunter2-test-password&confirm=hunter2-test-password";
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/setup")
                .header(header::HOST, "ryokan.local")
                .header(header::ORIGIN, "http://ryokan.local")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "setup POST should redirect after success"
    );
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/setup/library"),
        "a new account goes on to the library step"
    );

    // That a row exists, not its values.
    let post = crate::models::config::get_config(&db).await.unwrap();
    assert!(
        post.is_some(),
        "config row should be seeded by setup_submit so subform saves don't bail"
    );
}

/// After `RYOKAN_RESET_AUTH` wipes the account, `/setup` runs again with
/// the settings in place, and must not reset them to defaults.
#[tokio::test]
async fn setup_after_an_auth_reset_keeps_the_settings() {
    let db = in_memory_pool().await;
    let saved = crate::models::config::Config {
        media_root: "/media/anime".into(),
        sonarr_api_key: "kept-sonarr-key-0123456789".into(),
        ..crate::models::config::Config::default()
    };
    crate::models::config::save_config(&db, &saved)
        .await
        .unwrap();
    let state = fresh_install_state(db.clone());
    let body = "username=admin&password=hunter2-test-password&confirm=hunter2-test-password";
    let response = handler_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/setup")
                .header(header::HOST, "ryokan.local")
                .header(header::ORIGIN, "http://ryokan.local")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cfg = crate::models::config::get_config(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cfg.media_root, "/media/anime");
    assert_eq!(cfg.sonarr_api_key, "kept-sonarr-key-0123456789");
}

// ─── concurrent /setup submissions ───────────────────────────────

/// Two `/setup` POSTs in flight both pass the `has_users` gate during the
/// bcrypt hash. Exactly one account results, whichever way they
/// interleave; the other is sent to `/login`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_setup_posts_create_exactly_one_account() {
    let db = in_memory_pool().await;
    let state = fresh_install_state(db.clone());
    let submit = |username: &'static str| {
        let app = handler_router(state.clone());
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/setup")
                        .header(header::HOST, "ryokan.local")
                        .header(header::ORIGIN, "http://ryokan.local")
                        .header("Content-Type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "username={username}&password=race-pw-1&confirm=race-pw-1"
                        )))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        }
    };

    let (a, b) = tokio::join!(submit("admin"), submit("intruder"));

    let users: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        users.0, 1,
        "only one setup submission may create an account"
    );
    let mut locations = [a, b];
    locations.sort();
    assert_eq!(
        locations,
        ["/login".to_string(), "/setup/library".to_string()],
        "the winner goes on to the library step, the loser to the login page"
    );
}

#[tokio::test]
async fn setup_refuses_a_username_that_is_huge_or_holds_control_characters() {
    // A huge or control-laden name would be stored, logged and shown on
    // every System page.
    let long = "A".repeat(101);
    for username in [long.as_str(), "admin%1B%5B31m", "ad%07min"] {
        let db = in_memory_pool().await;
        let app = handler_router(fresh_install_state(db.clone()));
        let body = format!("username={username}&password=correct-horse&confirm=correct-horse");
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/setup")
                    .header(header::HOST, "ryokan.local")
                    .header(header::ORIGIN, "http://ryokan.local")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "the form comes back");
        let html = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&html).contains("Use a username of at most 100 characters"),
            "{username}"
        );
        let users: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(users.0, 0, "{username}");
    }
}

#[tokio::test]
async fn setup_refuses_passwords_bcrypt_would_mangle_or_that_are_trivial() {
    for (password, needle) in [("x", "at least"), (&*"p".repeat(73), "at most")] {
        let db = in_memory_pool().await;
        let app = handler_router(fresh_install_state(db.clone()));
        let body = format!("username=admin&password={password}&confirm={password}");
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/setup")
                    .header(header::HOST, "ryokan.local")
                    .header(header::ORIGIN, "http://ryokan.local")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "the form comes back");
        let html = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&html).contains(needle), "{needle}");
        let users: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(users.0, 0);
    }
}
