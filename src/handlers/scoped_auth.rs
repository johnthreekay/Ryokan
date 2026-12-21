//! Scoped API key middleware. Default-deny: a scoped key is accepted in
//! two places and nowhere else.
//!
//! - Routes with a per-scope middleware (e.g. [`require_calendar_scope`]),
//!   which take a key and nothing else.
//! - Routes of the cookie group listed in [`KEYED_ROUTES`]. `require_auth`
//!   hands a request that shows a key there to [`check_scope`], with no
//!   fallback to the cookie.
//!
//! Every other route stays cookie-only, for an `admin` key too.
//!
//! The key comes as an `X-Api-Key` header or a percent-encoded `?apikey=`
//! query parameter, like the Sonarr/Radarr/autobrr keys. Calendar apps
//! support only the query form.
//!
//! An accepted key logs an `Auth` row with the key's name (never the key)
//! and the scope. A rejected one logs a warn, so probing shows in
//! System → Logs.

use axum::{
    extract::MatchedPath,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::AppState;
use crate::models::api_key;
use crate::models::log::LogCategory;
use crate::services::logger;

/// One route of the cookie group that a scoped key opens as well.
pub struct KeyedRoute {
    pub method: &'static str,
    /// The route as `main.rs` registers it, placeholders and all: the
    /// lookup goes by the matched route, not the request's path.
    pub path: &'static str,
    pub scope: &'static str,
}

/// The routes of the cookie group (`protected_routes` in `main.rs`) that
/// answer a scoped key too, and the scope each asks for. `admin` stands
/// for every scope, but only on these routes.
pub const KEYED_ROUTES: &[KeyedRoute] = &[
    KeyedRoute {
        method: "POST",
        path: "/api/library/add",
        scope: "library:write",
    },
    KeyedRoute {
        method: "GET",
        path: "/api/library/contains",
        scope: "library:read",
    },
    KeyedRoute {
        method: "GET",
        path: "/api/library",
        scope: "library:read",
    },
    // Nyaa only, like the Search page. An indexer's results carry
    // download links with the indexer's own key in them, which a key
    // that may only search has no business reading.
    KeyedRoute {
        method: "GET",
        path: "/api/search/page",
        scope: "search",
    },
];

/// Put on a request [`check_scope`] let through: a key asked, and no
/// person is known to be waiting on the answer.
#[derive(Debug, Clone, Copy)]
pub struct AskedByKey;

/// The scope `req` is answered by, when it shows a key on one of the
/// [`KEYED_ROUTES`]. `None` leaves it to the session cookie.
///
/// Showing a key is enough, right or wrong: `require_auth` then never
/// falls back to the cookie. The host check stands aside for such a
/// request on the strength of that (`host_check::apply`), so both must
/// read this one function.
pub(crate) fn keyed_request_scope(req: &Request<axum::body::Body>) -> Option<&'static str> {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or_else(|| req.uri().path());
    // A HEAD is answered by the GET route, so it is a GET's row too.
    let method = match req.method().as_str() {
        "HEAD" => "GET",
        other => other,
    };
    let keyed = KEYED_ROUTES
        .iter()
        .find(|k| k.path == route && k.method == method)?;
    extract_api_key(req).is_some().then_some(keyed.scope)
}

/// Answer `req` by its API key: 401 without a known, enabled key, 403
/// when the key lacks `required_scope`, the route otherwise. Behind
/// each per-scope middleware (e.g. [`require_calendar_scope`]) and
/// `require_auth`'s keyed branch.
pub(crate) async fn check_scope(
    state: AppState,
    mut req: Request<axum::body::Body>,
    next: Next,
    required_scope: &'static str,
) -> Response {
    let plaintext = match extract_api_key(&req) {
        Some(k) => k,
        None => {
            // No log row: a browser opening the URL is common and noisy.
            return (StatusCode::UNAUTHORIZED, "Missing API key").into_response();
        }
    };

    let key = match api_key::lookup_by_plaintext(&state.db, &plaintext).await {
        Ok(Some(k)) => k,
        Ok(None) => {
            // Wrong, disabled or unknown key. Logged once a minute per
            // client: each line is a database row, and a probe loop
            // would write thousands a second.
            let peer = req
                .extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0.ip().to_string())
                .unwrap_or_default();
            if logger::first_in_window(
                &format!("scoped-reject:{peer}"),
                std::time::Duration::from_secs(60),
            ) {
                logger::warn(
                    &state.db,
                    LogCategory::Auth,
                    "Scoped API request rejected",
                    &format!("scope={} reason=unknown_key", required_scope),
                )
                .await;
            }
            return (StatusCode::UNAUTHORIZED, "Invalid API key").into_response();
        }
        Err(e) => {
            // 503 so the client backs off briefly instead of treating it
            // as a hard auth failure.
            logger::error(
                &state.db,
                LogCategory::Auth,
                "Scoped API key lookup failed",
                &e.to_string(),
            )
            .await;
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(axum::http::header::RETRY_AFTER, "5")],
                "Auth backend unavailable",
            )
                .into_response();
        }
    };

    if !key.grants(required_scope) {
        logger::warn(
            &state.db,
            LogCategory::Auth,
            "Scoped API request rejected",
            &format!(
                "scope={} reason=missing_scope key_name={}",
                required_scope,
                crate::handlers::auth::sanitize_for_log(&key.name),
            ),
        )
        .await;
        return (
            StatusCode::FORBIDDEN,
            format!("Key does not grant scope: {required_scope}"),
        )
            .into_response();
    }

    // Best effort: a missed stamp is not worth failing the request.
    let _ = api_key::touch_last_used(&state.db, key.id).await;

    logger::info(
        &state.db,
        LogCategory::Auth,
        "Scoped API request accepted",
        &format!(
            "scope={} key_name={}",
            required_scope,
            crate::handlers::auth::sanitize_for_log(&key.name)
        ),
    )
    .await;

    req.extensions_mut().insert(AskedByKey);
    next.run(req).await
}

/// The key from the `X-Api-Key` header, else the percent-decoded
/// `?apikey=` query parameter (the shims' and autobrr's precedence).
///
/// Both reject an empty value: the `WHERE key = ?` lookup would match a
/// row whose `key` is empty, which an older schema's `ALTER ... DEFAULT ''`
/// can leave behind (SQLite can't add UNIQUE through ALTER).
fn extract_api_key(req: &Request<axum::body::Body>) -> Option<String> {
    if let Some(header_val) = req.headers().get("x-api-key")
        && let Ok(s) = header_val.to_str()
        && !s.is_empty()
    {
        return Some(s.to_string());
    }
    let query_str = req.uri().query()?;
    for pair in query_str.split('&') {
        let Some((key, val)) = pair.split_once('=') else {
            continue;
        };
        if key == "apikey" {
            let decoded = urlencoding::decode(val).ok()?.into_owned();
            return if decoded.is_empty() {
                None
            } else {
                Some(decoded)
            };
        }
    }
    None
}

/// Middleware requiring a `calendar`-scoped key, for `/api/calendar.ics`.
/// A route the web UI calls too takes its key through [`KEYED_ROUTES`]
/// instead.
pub async fn require_calendar_scope(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    check_scope(state, req, next, "calendar").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::{get, post};
    use axum::{Router, middleware};
    use tower::ServiceExt;

    async fn ok_handler() -> &'static str {
        "ok"
    }

    fn router_with_calendar_guard(state: AppState) -> Router {
        Router::new()
            .route("/protected", get(ok_handler))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                require_calendar_scope,
            ))
    }

    #[tokio::test]
    async fn missing_key_returns_401() {
        let pool = crate::test_support::in_memory_pool().await;
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/protected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// An empty `?apikey=` must not match a row whose `key` is empty
    /// (see `extract_api_key`).
    #[tokio::test]
    async fn empty_apikey_query_returns_401() {
        let pool = crate::test_support::in_memory_pool().await;
        sqlx::query("INSERT INTO api_keys (name, key, scopes, enabled) VALUES (?, ?, ?, ?)")
            .bind("legacy-upgrader")
            .bind("")
            .bind("[\"calendar\"]")
            .bind(1_i64)
            .execute(&pool)
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/protected?apikey=")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_key_returns_401() {
        let pool = crate::test_support::in_memory_pool().await;
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/protected?apikey=not-a-real-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn key_missing_scope_returns_403() {
        // Only the exact scope (or `admin`) grants access.
        let pool = crate::test_support::in_memory_pool().await;
        let (_, plaintext) = api_key::create(&pool, "read-only", &["library:read".to_string()])
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/protected?apikey={plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn calendar_scoped_key_grants_access() {
        let pool = crate::test_support::in_memory_pool().await;
        let (_, plaintext) = api_key::create(&pool, "cal", &["calendar".to_string()])
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/protected?apikey={plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_scope_grants_calendar_access() {
        let pool = crate::test_support::in_memory_pool().await;
        let (_, plaintext) = api_key::create(&pool, "root", &["admin".to_string()])
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/protected?apikey={plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn x_api_key_header_path_works() {
        let pool = crate::test_support::in_memory_pool().await;
        let (_, plaintext) = api_key::create(&pool, "cal", &["calendar".to_string()])
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/protected")
                    .header("X-Api-Key", &plaintext)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    // ─── Keys on the cookie routes ──────────────────────────────────

    /// The cookie group as `main.rs` builds it, in miniature: every
    /// route of [`KEYED_ROUTES`] and a neighbor that takes no key, all
    /// behind `require_auth`.
    fn router_with_session_guard(state: AppState) -> Router {
        let mut router = Router::new().route("/api/library/remove", post(ok_handler));
        for keyed in KEYED_ROUTES {
            router = router.route(
                keyed.path,
                match keyed.method {
                    "GET" => get(ok_handler),
                    "POST" => post(ok_handler),
                    other => panic!("no test route for {other}"),
                },
            );
        }
        router.layer(middleware::from_fn_with_state(
            state.clone(),
            crate::handlers::auth::require_auth,
        ))
    }

    /// A script's request: the given headers and nothing a browser
    /// would add (no Origin, no Referer, no cookie unless listed).
    async fn send(state: AppState, method: &str, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut req = HttpRequest::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        router_with_session_guard(state)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn post_to(state: AppState, uri: &str, headers: &[(&str, &str)]) -> Response {
        send(state, "POST", uri, headers).await
    }

    async fn state_with_key(scopes: &[&str]) -> (AppState, String) {
        let pool = crate::test_support::in_memory_pool().await;
        let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
        let (_, plaintext) = api_key::create(&pool, "script", &scopes).await.unwrap();
        (
            crate::test_support::build_test_app_state(pool, None),
            plaintext,
        )
    }

    fn location(res: &Response) -> &str {
        res.headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    #[tokio::test]
    async fn library_add_takes_an_admin_key_and_a_read_write_key() {
        for scopes in [
            &["admin"][..],
            &["library:read", "library:write"],
            &["library:write"],
        ] {
            let (state, key) = state_with_key(scopes).await;
            let res = post_to(state, "/api/library/add", &[("X-Api-Key", &key)]).await;
            assert_eq!(res.status(), StatusCode::OK, "{scopes:?}");
        }
    }

    /// What a tool that fills the library does with one key: ask
    /// whether the series is there, then add it.
    #[tokio::test]
    async fn a_read_write_key_checks_the_library_and_adds_to_it() {
        let (state, key) = state_with_key(&["library:read", "library:write"]).await;
        let key = [("X-Api-Key", key.as_str())];
        let res = send(
            state.clone(),
            "GET",
            "/api/library/contains?anilist_id=1",
            &key,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let res = send(state, "POST", "/api/library/add", &key).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    /// axum answers a HEAD with the GET route, so the keyed lookup must
    /// treat HEAD as GET (uptime checks send HEAD).
    #[tokio::test]
    async fn a_head_request_on_a_keyed_get_route_is_answered_by_its_key() {
        let (state, key) = state_with_key(&["library:read"]).await;
        let res = send(
            state.clone(),
            "HEAD",
            "/api/library/contains?anilist_id=1",
            &[("X-Api-Key", key.as_str())],
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK, "{}", location(&res));
        // A wrong key is told so on a HEAD too.
        let res = send(
            state,
            "HEAD",
            "/api/library/contains?anilist_id=1",
            &[("X-Api-Key", "not-a-key")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// Each row of the table, by its own scope and by `admin`, and
    /// refused for every other scope: `library:write` doesn't read,
    /// `library:read` doesn't write.
    #[tokio::test]
    async fn every_keyed_route_takes_its_own_scope_and_admin_and_no_other() {
        for keyed in KEYED_ROUTES {
            for scope in api_key::ALL_SCOPES {
                let (state, key) = state_with_key(&[*scope]).await;
                let res = send(state, keyed.method, keyed.path, &[("X-Api-Key", &key)]).await;
                let expected = if *scope == keyed.scope || *scope == "admin" {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                };
                assert_eq!(
                    res.status(),
                    expected,
                    "{} {} with a {scope} key",
                    keyed.method,
                    keyed.path
                );
            }
        }
    }

    /// A row names a method, and the key goes no further than it.
    #[tokio::test]
    async fn a_keyed_route_takes_the_key_on_its_own_method_only() {
        let pool = crate::test_support::in_memory_pool().await;
        let (state, _cookie) = crate::test_support::logged_in_session(&pool).await;
        let (_, key) = api_key::create(&pool, "root", &["admin".to_string()])
            .await
            .unwrap();
        let app = Router::new()
            .route("/api/library/add", get(ok_handler).post(ok_handler))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::handlers::auth::require_auth,
            ));
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/library/add")
                    .header("X-Api-Key", &key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&res), "/login");
    }

    #[tokio::test]
    async fn library_add_takes_the_key_in_the_query_too() {
        let (state, key) = state_with_key(&["library:write"]).await;
        let res = post_to(state, &format!("/api/library/add?apikey={key}"), &[]).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn library_add_refuses_a_key_without_library_write() {
        for scopes in [&["library:read"][..], &["calendar"]] {
            let (state, key) = state_with_key(scopes).await;
            let res = post_to(state, "/api/library/add", &[("X-Api-Key", &key)]).await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{scopes:?}");
        }
    }

    /// A wrong key gets a 401, not the `/login` redirect a script can't
    /// read.
    #[tokio::test]
    async fn library_add_answers_a_wrong_or_disabled_key_with_401() {
        let (state, key) = state_with_key(&["admin"]).await;
        let res = post_to(
            state.clone(),
            "/api/library/add",
            &[("X-Api-Key", "not-a-real-key")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let id = api_key::list(&state.db).await.unwrap()[0].id;
        api_key::set_enabled(&state.db, id, false).await.unwrap();
        let res = post_to(state, "/api/library/add", &[("X-Api-Key", &key)]).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// A request that shows a key is the key's to answer: a valid
    /// session beside a wrong key doesn't rescue it. The host check
    /// stands aside for keyed requests on the strength of this.
    #[tokio::test]
    async fn a_wrong_key_is_not_rescued_by_a_session_cookie() {
        let pool = crate::test_support::in_memory_pool().await;
        let (state, cookie) = crate::test_support::logged_in_session(&pool).await;
        let res = post_to(
            state,
            "/api/library/add",
            &[
                ("X-Api-Key", "not-a-real-key"),
                ("Cookie", &cookie),
                ("Host", "ryokan.local"),
                ("Origin", "http://ryokan.local"),
            ],
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// Without a key: the cookie and its same-origin check.
    #[tokio::test]
    async fn library_add_without_a_key_is_still_the_session_cookies() {
        let pool = crate::test_support::in_memory_pool().await;
        let (state, cookie) = crate::test_support::logged_in_session(&pool).await;

        let res = post_to(state.clone(), "/api/library/add", &[]).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&res), "/login");

        let same_origin = [
            ("Cookie", cookie.as_str()),
            ("Host", "ryokan.local"),
            ("Origin", "http://ryokan.local"),
        ];
        let res = post_to(state.clone(), "/api/library/add", &same_origin).await;
        assert_eq!(res.status(), StatusCode::OK);

        let cross_origin = [
            ("Cookie", cookie.as_str()),
            ("Host", "ryokan.local"),
            ("Origin", "https://evil.example"),
        ];
        let res = post_to(state, "/api/library/add", &cross_origin).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    /// Default-deny holds: a key, `admin` included, opens the listed
    /// routes and no other.
    #[tokio::test]
    async fn a_key_opens_only_the_routes_listed_for_it() {
        let pool = crate::test_support::in_memory_pool().await;
        let (state, _cookie) = crate::test_support::logged_in_session(&pool).await;
        let (_, key) = api_key::create(&pool, "root", &["admin".to_string()])
            .await
            .unwrap();
        let res = post_to(state, "/api/library/remove", &[("X-Api-Key", &key)]).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&res), "/login");
    }

    /// A `KEYED_ROUTES` path that isn't a registered route never takes a
    /// key, and one outside the cookie group would skip the host check
    /// with nothing checking the key.
    #[test]
    fn keyed_routes_are_routes_of_the_cookie_group() {
        let main_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"))
            .expect("read src/main.rs");
        let start = main_rs
            .find("let protected_routes = Router::new()")
            .expect("protected_routes in main.rs");
        let group = &main_rs[start..];
        let end = group
            .find("handlers::auth::require_auth")
            .expect("protected_routes ends in the require_auth layer");
        let group = &group[..end];
        for route in KEYED_ROUTES {
            assert!(
                group.contains(&format!("\"{}\"", route.path)),
                "{} is not a route of protected_routes",
                route.path
            );
            assert!(
                api_key::ALL_SCOPES.contains(&route.scope),
                "{} asks for an unknown scope {}",
                route.path,
                route.scope
            );
        }
    }

    /// Every scope a key can be made with opens something: the calendar
    /// feed's middleware or a row of `KEYED_ROUTES`.
    #[test]
    fn every_scope_a_key_can_be_made_with_opens_a_route() {
        for scope in api_key::ALL_SCOPES {
            let opens = *scope == "admin"
                || *scope == "calendar"
                || KEYED_ROUTES.iter().any(|route| route.scope == *scope);
            assert!(opens, "the scope {scope} is offered and opens nothing");
        }
    }

    /// The create form's tiles are the scopes a key can be made with,
    /// no more and no fewer.
    #[test]
    fn the_create_form_offers_exactly_the_scopes_that_exist() {
        let form = include_str!("../../templates/partials/settings/api_keys.html");
        let mut offered: Vec<&str> = form
            .split("name=\"scope\" value=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        offered.sort_unstable();
        let mut scopes = api_key::ALL_SCOPES.to_vec();
        scopes.sort_unstable();
        assert_eq!(offered, scopes);
    }

    #[tokio::test]
    async fn disabled_key_returns_401() {
        // A disabled key is a deleted key: 401, not 403.
        let pool = crate::test_support::in_memory_pool().await;
        let (id, plaintext) = api_key::create(&pool, "cal", &["calendar".to_string()])
            .await
            .unwrap();
        api_key::set_enabled(&pool, id, false).await.unwrap();
        let state = crate::test_support::build_test_app_state(pool, None);
        let app = router_with_calendar_guard(state);
        let res = app
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/protected?apikey={plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
}
