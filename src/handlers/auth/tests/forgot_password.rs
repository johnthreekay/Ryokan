//! `/forgot-password`: public (a locked-out user can't pass
//! `require_auth`) and naming both recovery triggers.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use tower::ServiceExt;

use crate::handlers;
use crate::test_support::{build_test_app_state, in_memory_pool};

/// The public group with `/forgot-password`, which the shared
/// `handler_router` doesn't mount.
fn router_with_forgot_password(state: crate::AppState) -> axum::Router {
    use axum::Router;
    use axum::middleware;
    let public = Router::new()
        .route(
            "/forgot-password",
            get(handlers::auth::forgot_password_page),
        )
        .layer(middleware::from_fn(handlers::auth::csrf_public));
    Router::new().merge(public).with_state(state)
}

#[tokio::test]
async fn forgot_password_page_renders_without_auth() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let app = router_with_forgot_password(state);

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/forgot-password")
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
        "forgot-password page should render HTML, got: {content_type}"
    );
}

#[tokio::test]
async fn forgot_password_page_mentions_recovery_recipe_markers() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let app = router_with_forgot_password(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/forgot-password")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body_bytes);
    // The sentinel file and the env var: the two halves of a reset.
    assert!(
        body.contains(".reset-auth") || body.contains("reset-auth"),
        "forgot-password page should mention the reset-auth sentinel"
    );
    assert!(
        body.contains("RYOKAN_RESET_AUTH"),
        "forgot-password page should mention the RYOKAN_RESET_AUTH env var"
    );
}
