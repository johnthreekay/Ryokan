//! Test-only scaffolding for integration-style tests.
//!
//! Shared between:
//!   * **Unit tests inside the library crate** (`#[cfg(test)] mod tests`
//!     in any `src/**/*.rs`) — picked up automatically via the
//!     `#[cfg(test)]` gate in `lib.rs`.
//!   * **Integration tests under `tests/`** — each file is its own
//!     binary crate that imports `ryokan` as a dep. They see this
//!     module through the `test-support` feature flag (also declared
//!     in `lib.rs`). Enable with `cargo test --features test-support`
//!     when running from the CLI; CI's `rust.yml` adds the flag on the
//!     test step.
//!
//! None of the helpers touch the network, spawn live daemons, or read
//! the real filesystem beyond what `tempfile` provides. Env-gated
//! `live_smoke` tests (see `services/download_client/*.rs`) are a
//! separate concern and don't go through this module.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::routing::get;
use sqlx::SqlitePool;
use tokio::sync::RwLock;

use crate::AppState;
use crate::handlers;
use crate::services::custom_formats::CompiledCfCache;
use crate::services::download_client::DownloadClient;
use crate::services::progress::ProgressRegistry;

/// Create a fresh in-memory SQLite pool with the full schema applied.
/// Each call gets its own isolated `:memory:` database so tests run
/// concurrently without cross-test contamination.
///
/// Applies the same `migrate()` call the production bootstrap runs —
/// tests exercise the real schema including every `ALTER TABLE ...
/// ADD COLUMN` the idempotent migration pattern lays down at startup.
pub async fn in_memory_pool() -> SqlitePool {
    let pool = SqlitePool::connect(":memory:")
        .await
        .expect("open :memory: SQLite");
    crate::models::migrations::migrate(&pool)
        .await
        .expect("run migrations");
    pool
}

/// Construct an `AppState` suitable for handler-level integration
/// testing. Accepts a pre-built pool (from [`in_memory_pool`]) and an
/// optional download-client slot — Wave 2 tests that verify
/// delete-on-removal etc. plug a real `Arc<dyn DownloadClient>` in;
/// tests that don't care pass `None`.
///
/// Defaults for the non-DB fields:
/// * `jellyfin` — `None` (Wave 2 doesn't exercise Jellyfin integration).
/// * `custom_formats` — empty Vec inside the usual `Arc<RwLock<_>>`.
///   Scoring paths that look up CFs will see the zero-CF fallback,
///   which is fine since Wave 2 focuses on library/download state
///   rather than scoring.
/// * `progress` — fresh `ProgressRegistry`. No jobs registered.
/// * `users_exist` — `true`. Bypasses the `/setup`-redirect path so
///   Wave 2 handler calls don't need to invent an authenticated
///   session for every fixture.
pub fn build_test_app_state(
    db: SqlitePool,
    download_client: Option<Arc<dyn DownloadClient>>,
) -> AppState {
    let cf_cache: CompiledCfCache = Arc::new(RwLock::new(Arc::new(Vec::new())));
    let indexers: crate::IndexerCache = Arc::new(RwLock::new(Arc::new(Vec::new())));
    // Multi-client routing — pre-populate the pool with id=1 marked
    // as default if a client was supplied. Tests that exercise the
    // pin-resolution chain via specific ids should construct their
    // own pool; the simple "did the grab dispatch?" tests use this
    // shape and don't care about ids.
    let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
        std::collections::HashMap::new();
    let mut default_torrent_id = None;
    if let Some(c) = download_client {
        clients.insert(1, c);
        // Test fixtures inject a torrent client by default — the
        // existing dyn DownloadClient mocks don't distinguish protocol
        // and every grab-flavored test case is torrent-shaped. A
        // future usenet-specific test fixture should pass its own
        // pre-built pool through `build_test_app_state_with_pool` (or
        // similar).
        default_torrent_id = Some(1);
    }
    let pool = crate::DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id: None,
    };
    let download_clients: crate::DownloadClientsCache = Arc::new(RwLock::new(Arc::new(pool)));
    AppState {
        db,
        download_clients,
        jellyfin: Arc::new(RwLock::new(None)),
        custom_formats: cf_cache,
        indexers,
        progress: ProgressRegistry::new(),
        users_exist: Arc::new(AtomicBool::new(true)),
        interactive_search_cache: crate::services::interactive_search_cache::new(),
        oauth_state: crate::services::oauth_state::new(),
        // A fixed start_time so snapshot tests of `system_status` get
        // a stable serialization. Real production paths use
        // `datetime::now()` at process boot.
        start_time: crate::services::datetime::from_unix(1_704_067_200).expect("epoch is valid"),
        tasks: crate::services::task_registry::TaskRegistry::new(),
        dc_status_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        notification_providers: crate::services::notifications::empty_cache(),
        import_sessions: crate::services::manual_import::session::new_store(),
    }
}

/// Seed one `series` row and return its auto-generated id. Fills in
/// the minimum required columns; callers pass `anilist_id` (the
/// unique external key) + `title`.
pub async fn seed_series(db: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(anilist_id)
    .bind(title)
    .bind(title)
    .bind(title)
    .execute(db)
    .await
    .expect("seed series");
    sqlx::query_scalar::<_, i64>("SELECT id FROM series WHERE anilist_id = ?")
        .bind(anilist_id)
        .fetch_one(db)
        .await
        .expect("fetch seeded series id")
}

/// Seed one `grabbed_torrents` row with the given episode-numbers
/// list. Passing an empty slice defaults to `[1]` so simple single-
/// episode tests can skip the argument. Writes `state = 'pending'`;
/// callers that need `imported` / `failed` / `replaced` should
/// `UPDATE` the row after seeding. Returns the auto-generated id.
pub async fn seed_grabbed_torrent(
    db: &SqlitePool,
    series_id: i64,
    hash: &str,
    torrent_name: &str,
    episode_numbers: &[i32],
) -> i64 {
    // `grabbed_torrents.episode_numbers` is a JSON-encoded array
    // (matches the production schema). Serialize with serde_json so
    // we don't hand-build the string and accidentally quote numbers.
    let eps_default: Vec<i32> = vec![1];
    let eps = if episode_numbers.is_empty() {
        &eps_default[..]
    } else {
        episode_numbers
    };
    let eps_json = serde_json::to_string(eps).expect("serialize episode_numbers");
    // The id comes off the insert's own connection: a separate
    // `SELECT last_insert_rowid()` can land on another pool connection
    // and answer 0, which silently turns every follow-up UPDATE by id
    // into a no-op (a flaky test that passes when the pool happens to
    // reuse the connection).
    sqlx::query(
        "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
         VALUES (?, ?, ?, ?, 'pending')",
    )
    .bind(series_id)
    .bind(hash)
    .bind(torrent_name)
    .bind(eps_json)
    .execute(db)
    .await
    .expect("seed grabbed_torrent")
    .last_insert_rowid()
}

/// Count `grabbed_torrents` rows for a given series — quick helper
/// for post-op assertions like "D1: after series remove, zero grab
/// rows remain."
pub async fn count_grabs_for_series(db: &SqlitePool, series_id: i64) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM grabbed_torrents WHERE series_id = ?")
        .bind(series_id)
        .fetch_one(db)
        .await
        .expect("count grabs")
}

/// Count rows in the `series` table. Helper for "series was deleted"
/// assertions.
pub async fn count_series(db: &SqlitePool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM series")
        .fetch_one(db)
        .await
        .expect("count series")
}

// ─── test-coverage-expansion foundation ──────────

/// Create a user + session and return the pair of (state, cookie
/// header value) so a test can make authenticated requests via
/// `axum::Router::oneshot`. The returned cookie is ready to drop
/// into a `Cookie: ` header — includes the `session=<hex>` form
/// the production `require_auth` middleware expects.
///
/// The session is written directly via `models::session::create_session`
/// rather than going through `/login` so the helper doesn't depend
/// on the login-throttle state or CSRF-origin middleware being
/// configured — authenticated-endpoint tests that care about those
/// layers should drive `/login` themselves.
pub async fn logged_in_session(db: &SqlitePool) -> (AppState, String) {
    let user_id = crate::models::user::create_user(db, "test-user", "hunter2-test-password")
        .await
        .expect("create test user");
    let token = crate::models::session::create_session(db, user_id)
        .await
        .expect("create session");
    let state = build_test_app_state(db.clone(), None);
    (state, format!("session={}", token))
}

/// Build a minimal axum router that mounts the handlers the auth
/// tests want to exercise. Deliberately narrower than `main.rs`'s
/// full `app` router so tests don't pay for every middleware layer —
/// adds routes it needs and leaves the rest for later changes to
/// extend.
///
/// Currently includes:
/// * `GET /login` — public login page render
/// * `POST /login` — public login submit (wrapped in `csrf_public`)
/// * `GET /setup` — public setup page render
/// * `POST /setup` — public setup submit (wrapped in `csrf_public`)
/// * `GET /api/health` — protected health check (wrapped in `require_auth`)
/// * `POST /logout` — protected logout (wrapped in `require_auth`)
///
/// Later test waves extend this helper — add new routes to the
/// matching route group (public vs protected) and re-merge.
pub fn handler_router(state: AppState) -> Router {
    use axum::middleware;

    let public_routes = Router::new()
        .route(
            "/login",
            get(handlers::auth::login_page).post(handlers::auth::login_submit),
        )
        .route(
            "/setup",
            get(handlers::auth::setup_page).post(handlers::auth::setup_submit),
        )
        .layer(middleware::from_fn(handlers::auth::csrf_public));

    let protected_routes = Router::new()
        .route("/api/health", get(handlers::settings::api_health))
        .route(
            "/setup/library",
            get(handlers::settings::setup_library::setup_library_page)
                .post(handlers::settings::setup_library::setup_library_submit),
        )
        .route("/logout", axum::routing::post(handlers::auth::logout))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::auth::require_auth,
        ));

    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .with_state(state)
}

// ─── Browser test fixtures ──────────────────────────────────────────
//
// The fixture pages and the router the browser tests drive
// (`tests/browser/*.spec.js`, Playwright). The tests are JavaScript, so
// nothing here is called from a Rust test: the fixture host binary
// (`tests/browser/host.rs`) serves `e2e_browser_app` once per test.
// Gated on `cfg(feature = "browser-e2e")`, the feature that builds the
// host, so a plain `cargo test --features test-support` run does not
// compile fixtures nothing in it uses.

#[cfg(feature = "browser-e2e")]
mod e2e {
    use super::*;
    use askama::Template;
    use axum::extract::Query;
    use axum::middleware;
    use axum::response::Html;
    use axum::routing::post;
    use serde::Deserialize;

    /// Fixture-page query: which series + episode to render the
    /// monitor button for. Both required so the test harness has to
    /// be explicit about what state it seeded.
    #[derive(Deserialize)]
    pub(crate) struct FixtureQuery {
        pub series_id: i64,
        pub episode_number: i32,
    }

    /// Fixture template — full HTML page with the htmx script tag, a
    /// one-row episode table holding a monitor bookmark for the
    /// requested series/episode, and the scripts whose click listener
    /// posts it (series_helpers.js for `SD`, series_episode_actions.js).
    /// Reads the live `monitored` state from the DB so the test asserts
    /// on real state, not a hardcoded literal.
    #[derive(Template)]
    #[template(
        source = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Browser-e2e fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
</head>
<body>
<div id="series-data" hidden data-db-id="{{ series_id }}"></div>
<table class="episode-table"><tbody><tr>
<td class="ep-col-monitor"><button class="ep-mon-btn {% if monitored %}ep-mon-yes{% else %}ep-mon-no{% endif %}"
    aria-pressed="{% if monitored %}true{% else %}false{% endif %}"
    aria-label="Monitor episode {{ episode_number }}">bookmark</button></td>
<td class="ep-col-num">{{ episode_number }}</td>
</tr></tbody></table>
<script src="/static/js/series_helpers.js" defer></script>
<script src="/static/js/series_episode_actions.js" defer></script>
</body>
</html>
"#,
        ext = "html"
    )]
    struct FixturePage {
        series_id: i64,
        episode_number: i32,
        monitored: bool,
    }

    /// Fixture page for Phase 1.5 grab-bag connection-test buttons
    /// (issue #129). Hard-codes one form per endpoint with a sibling
    /// result span — the test drives the click and asserts on the
    /// post-swap span text + color. Mirrors the production button
    /// shape from `templates/partials/settings/{integrations,download_clients}.html`
    /// closely enough that a divergence in `hx-include` semantics
    /// would be caught here.
    // Note: r##"..."## (not r#"..."#) — `hx-target="#foo"` contains
    // `"#` which would close a single-`#` raw string early.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Connection-test fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
</head>
<body>
<form id="jellyfin-form">
    <input type="text" name="jellyfin_url" id="jellyfin_url" value="http://127.0.0.1:1">
    <input type="text" name="jellyfin_api_key" id="jellyfin_api_key" value="bogus">
    <button type="button" id="btn-jellyfin-test"
            hx-post="/api/jellyfin/test"
            hx-include="closest form"
            hx-target="#jellyfin-test-result"
            hx-swap="innerHTML"
            hx-disable="this">Test</button>
    <button type="button" id="btn-jellyfin-refresh"
            hx-post="/api/jellyfin/refresh"
            hx-target="#jellyfin-test-result"
            hx-swap="innerHTML"
            hx-disable="this">Refresh Library</button>
    <span id="jellyfin-test-result"></span>
</form>
<form id="dc-form">
    <input type="text" name="kind" value="qbittorrent">
    <input type="text" name="url" value="">
    <input type="text" name="username" value="">
    <input type="password" name="password" value="">
    <input type="text" name="label" value="">
    <button type="button" id="btn-dc-test"
            hx-post="/api/download-clients/test"
            hx-include="closest form"
            hx-target="next .dc-test-result"
            hx-swap="innerHTML"
            hx-disable="this">Test connection</button>
    <span class="dc-test-result"></span>
</form>
<!-- The handler answers with an empty body and an `HX-Trigger:
     {"ryokan-dc-test-result": {ok, message}}` header; settings.js turns
     that into a toast. The fixture writes the message into the slot
     instead so the test can assert on the event having been dispatched
     through htmx. -->
<script>
document.body.addEventListener('ryokan-dc-test-result', function (ev) {
    document.querySelector('.dc-test-result').textContent =
        (ev.detail && ev.detail.message) || '';
});
</script>
</body>
</html>
"##,
        ext = "html"
    )]
    struct ConnectionTestFixturePage;

    pub(crate) async fn connection_test_fixture()
    -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let html = ConnectionTestFixturePage
            .render()
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html))
    }

    /// Browser-e2e fixture for the SSE progress toast. The page loads
    /// `base.js` (which exposes `ryokanProgressToast`) and calls it
    /// against a known `progress_id` baked into the page from the
    /// query string. The SSE endpoint at
    /// `/api/progress/{job_id}/stream` is mounted on the e2e router
    /// so the toast actually opens an EventSource at the real handler.
    /// A separate `__test/progress-emit` endpoint pre-seeds the
    /// registry with a deterministic 3-event sequence so the test can
    /// assert the toast progresses through info → info → success
    /// (terminal) and finalizes.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Progress-toast fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
</head>
<body hx-boost:inherited="true">
<div id="fixture-page" data-fixture-progress="{{ progress_id }}"></div>
<a id="fixture-nav" href="/__test/progress-toast-fixture?progress_id={{ progress_id }}-hop">Boosted hop</a>
{# As in base.html: htmx carries the stack itself across the swap. #}
<div id="ryokan-toast-stack" hx-preserve="true"></div>
{# Same shape as base.html: the scripts sit at the end of the body,
   so a boosted swap re-executes them with the new body. #}
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
<script src="/static/js/page_lifecycle.js" defer></script>
<script src="/static/js/base.js" defer></script>
<script>
// DOMContentLoaded fires once per document, so a boosted swap that
// lands this body again does not open a second toast: the toast the
// first visit opened is what the swap must carry over.
window.addEventListener('DOMContentLoaded', function () {
    window.__ryokanTestToast = window.ryokanProgressToast({
        progressId: "{{ progress_id }}",
        title: 'Initializing',
        category: 'auto_search',
    });
});
</script>
</body>
</html>
"##,
        ext = "html"
    )]
    struct ProgressToastFixturePage {
        progress_id: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct ProgressFixtureQuery {
        pub progress_id: String,
    }

    pub(crate) async fn progress_toast_fixture(
        Query(q): Query<ProgressFixtureQuery>,
    ) -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let html = ProgressToastFixturePage {
            progress_id: q.progress_id,
        }
        .render()
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html))
    }

    /// Pre-seed a deterministic 3-event sequence into the progress
    /// registry. Test calls this BEFORE opening the fixture page so
    /// the events are buffered when the EventSource connects — the
    /// stream then drains the buffer and closes on the terminal
    /// event without needing the test to coordinate emit timing.
    pub(crate) async fn progress_seed_events(
        axum::extract::State(state): axum::extract::State<AppState>,
        Query(q): Query<ProgressFixtureQuery>,
    ) -> axum::http::StatusCode {
        let handle = state.progress.register(q.progress_id.clone()).await;
        crate::services::progress::scope(handle, async {
            crate::services::progress::emit("search", "info", "Searching", None, false).await;
            crate::services::progress::emit("score", "info", "Scoring", None, false).await;
            crate::services::progress::emit(
                "done",
                "success",
                "All done",
                Some("3 episodes grabbed".into()),
                true,
            )
            .await;
        })
        .await;
        axum::http::StatusCode::OK
    }

    /// Fixture for the `hx-on::` attributes (htmx 4 event names). One
    /// checkbox whose POST is always rejected, so the
    /// `hx-on::response:error` handler must revert it, and one button
    /// whose POST succeeds, so the `hx-on::after:request` handler
    /// must read the status off `event.detail.ctx.response`. Mirrors
    /// the series-page toggles in `templates/series.html`.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>hx-on fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
</head>
<body>
<label>
    <input type="checkbox" id="hx-on-toggle" checked
           hx-post="/__test/hx-on-reject"
           hx-trigger="change"
           hx-vals='js:{allow: this.checked}'
           hx-swap="none"
           hx-on::response:error="this.checked = !this.checked; window.__hxOnErrorStatus = event.detail.ctx.response.status">
    Toggle (server always rejects)
</label>
<button type="button" id="hx-on-accept"
        hx-post="/__test/hx-on-accept"
        hx-swap="none"
        hx-on::after:request="window.__hxOnAfterRequestOk = event.detail.ctx.response.status < 400">Accept</button>
</body>
</html>
"##,
        ext = "html"
    )]
    struct HxOnFixturePage;

    pub(crate) async fn hx_on_fixture() -> Html<String> {
        Html(HxOnFixturePage.render().unwrap_or_default())
    }

    pub(crate) async fn hx_on_reject() -> (axum::http::StatusCode, &'static str) {
        (axum::http::StatusCode::BAD_REQUEST, "rejected on purpose")
    }

    pub(crate) async fn hx_on_accept() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }

    /// Browser-e2e fixture for the per-episode delete HX-Trigger
    /// listener (Phase 2 migration in PR `ac19049`). The fixture
    /// renders a minimal `.episode-table` with a single on-disk row
    /// for episode 5, plus the empty `series-data` element series.js
    /// expects (Proxy-wrapped, so undefined values are tolerated).
    /// The test then dispatches a synthetic
    /// `ryokan-episode-deleted` CustomEvent on `document.body` and
    /// asserts the row's classList flips from `ep-row-have` to
    /// `ep-row-missing` — proves the singleton-guarded listener
    /// in series.js is wired and `updateEpisodeRow` is reachable.
    ///
    /// Why narrower than a full delete-flow test: a full flow needs
    /// a tempfile-backed media root, the series-page render, the
    /// htmx:confirm bridge round-trip, and the actual delete handler
    /// (which has its own handler-level coverage). The flow's most
    /// failure-prone link under hx-boost is the JS-side HX-Trigger
    /// wire — that's what this fixture isolates.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Episode-delete listener fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
<script src="/static/js/page_lifecycle.js" defer></script>
<script src="/static/js/base.js" defer></script>
</head>
<body>
<!-- series.js's `SD` Proxy reads `series-data`'s dataset on every
     property access; an empty element with no data-* keys returns
     undefined for every key, which the listener tolerates (it
     never calls `SD.id` synchronously — only inside the
     `refreshEpisodeRows` fetch path that we don't exercise). -->
<div id="series-data"></div>
<table class="episode-table">
    <tbody>
        <tr class="ep-row-have" data-test-id="row-5">
            <td class="ep-col-status ep-status-icon ep-have" title="On disk"></td>
            <td class="ep-col-num">5</td>
            <td class="ep-col-quality">
                <span class="tag tag-quality">WEB-1080p</span>
            </td>
        </tr>
    </tbody>
</table>
<div id="ryokan-toast-stack"></div>
<!-- Same module order as templates/series.html: the
     `ryokan-episode-deleted` listener lives in series_episode_modal.js
     and `updateEpisodeRow` in series.js. -->
<script src="/static/js/series_helpers.js" defer></script>
<script src="/static/js/series_config.js" defer></script>
<script src="/static/js/series_episode_actions.js" defer></script>
<script src="/static/js/series_episode_modal.js" defer></script>
<script src="/static/js/series_interactive_search.js" defer></script>
<script src="/static/js/series_lifecycle.js" defer></script>
<script src="/static/js/series.js" defer></script>
</body>
</html>
"##,
        ext = "html"
    )]
    struct EpisodeDeleteListenerFixturePage;

    pub(crate) async fn episode_delete_listener_fixture()
    -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let html = EpisodeDeleteListenerFixturePage
            .render()
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html))
    }

    pub(crate) async fn fixture_page(
        axum::extract::State(state): axum::extract::State<AppState>,
        Query(q): Query<FixtureQuery>,
    ) -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let monitored = crate::models::monitoring::get_series_states(&state.db, q.series_id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .into_iter()
            .find(|row| row.episode_number == q.episode_number)
            .map(|row| row.monitored)
            // Default to `true` so a missing row still renders a
            // pre-click "Yes" — the test seeds explicitly, so this
            // path is only hit on author error.
            .unwrap_or(true);
        let page = FixturePage {
            series_id: q.series_id,
            episode_number: q.episode_number,
            monitored,
        }
        .render()
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(page))
    }

    /// Build the e2e router. Mounts only what the browser tests
    /// drive: `/static/*` for vendored htmx, `/login` for cookie
    /// preload, the fixture page, and the real episode-monitoring
    /// API behind `require_auth` so the cookie actually carries
    /// weight. New e2e fixtures get added here as the migration
    /// expands — keep this narrow, not "the whole app router."
    pub fn build(state: AppState) -> Router {
        // Static dir is repo-relative; tests can run from anywhere
        // (cargo flips CWD around) so resolve via CARGO_MANIFEST_DIR.
        let static_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static");

        let public = Router::new()
            .route(
                "/login",
                get(crate::handlers::auth::login_page).post(crate::handlers::auth::login_submit),
            )
            // A theme of one's own, served with no session as `main.rs`
            // wires it (`themes.spec.js`).
            .route("/themes/{file}", get(crate::handlers::themes::custom_css));

        let protected = Router::new()
            .route("/__test/episode-monitor-fixture", get(fixture_page))
            .route(
                "/__test/connection-test-fixture",
                get(connection_test_fixture),
            )
            // SSE progress-toast fixture (issue #129 / v1.6.5
            // SSE migration). The fixture page opens
            // `ryokanProgressToast` against a known progress_id; the
            // emit endpoint pre-seeds events so the test doesn't need
            // to coordinate timing across the EventSource handshake.
            .route("/__test/progress-toast-fixture", get(progress_toast_fixture))
            .route("/__test/progress-emit", post(progress_seed_events))
            .route("/__test/hx-on-fixture", get(hx_on_fixture))
            .route("/__test/hx-on-reject", post(hx_on_reject))
            .route("/__test/hx-on-accept", post(hx_on_accept))
            // Per-episode delete HX-Trigger listener fixture (Phase 2
            // migration in PR `ac19049`). Minimal episode-table with
            // one row + series.js loaded; the test dispatches a
            // synthetic `ryokan-episode-deleted` event and asserts
            // the row flips state.
            .route(
                "/__test/episode-delete-listener-fixture",
                get(episode_delete_listener_fixture),
            )
            // Real production SSE handler so the fixture page's
            // EventSource connects to the same code path the
            // production frontend uses.
            .route(
                "/api/progress/{job_id}/stream",
                get(crate::handlers::progress::stream_progress),
            )
            .route(
                "/api/progress/{job_id}",
                get(crate::handlers::progress::poll_progress),
            )
            .route(
                "/api/library/episode-monitoring",
                post(crate::handlers::library::crud::set_episode_monitoring),
            )
            // The series page and the episode list its refresh reads
            // (`tests/browser/series-rows.spec.js`, over
            // `episode_series`).
            .route(
                "/series/{anilist_id}",
                get(crate::handlers::library::pages::series_detail),
            )
            .route(
                "/api/series/{anilist_id}/episodes",
                get(crate::handlers::library::episodes::series_episodes_json),
            )
            // ─── Phase 1.5 grab-bag (issue #129) ───────────────────
            .route(
                "/downloads",
                get(crate::handlers::downloads::downloads_page),
            )
            .route(
                "/api/downloads/blocklist/remove",
                post(crate::handlers::downloads::api_blocklist_remove),
            )
            // The library's bulk delete (the dialog's choices) and
            // Refresh selected.
            .route(
                "/api/library/bulk/delete",
                post(crate::handlers::library::bulk::bulk_delete),
            )
            .route(
                "/api/library/bulk/refresh",
                post(crate::handlers::library::bulk::bulk_refresh),
            )
            // The queue's poll and its Pause button.
            .route(
                "/downloads/queue",
                get(crate::handlers::downloads::downloads_queue),
            )
            .route("/api/torrents", get(crate::handlers::search::get_torrents))
            .route(
                "/api/downloads/pause",
                post(crate::handlers::downloads::api_pause_torrent),
            )
            .route(
                "/api/library/misgrabs/{id}/restore",
                post(crate::handlers::library::misgrabs::restore_misgrab),
            )
            .route(
                "/api/library/misgrabs/{id}/dismiss",
                post(crate::handlers::library::misgrabs::dismiss_misgrab),
            )
            .route(
                "/api/jellyfin/test",
                post(crate::handlers::settings::jellyfin_test),
            )
            .route(
                "/api/jellyfin/refresh",
                post(crate::handlers::settings::jellyfin_refresh),
            )
            .route(
                "/api/download-clients/test",
                post(crate::handlers::settings::download_clients::settings_download_clients_test),
            )
            // ─── Phase 1 settings-page surface ──────────────────────
            // Real production settings page + the four per-row delete
            // endpoints + the upsert/set-default routes the page form
            // posts to. Mounted here (rather than fixtures) so the
            // browser tests render the real templates and catch any
            // hx-attribute drift between the test scaffolding and
            // production.
            .route(
                "/settings",
                get(crate::handlers::settings::settings_page),
            )
            // hx-boost rollout — top-level pages mounted so boost
            // browser-e2e tests can navigate the full pentagon
            // (Library / Search / Downloads / Settings / System)
            // via the boosted nav and assert head-support picked
            // up each page's distinct `{% block page_css %}` link.
            // Phase D pentagon-nav test exercises every route here.
            .route("/", get(crate::handlers::library::pages::index))
            // First-run library step
            // (`tests/browser/setup-library.spec.js`).
            .route(
                "/setup/library",
                get(crate::handlers::settings::setup_library::setup_library_page)
                    .post(crate::handlers::settings::setup_library::setup_library_submit),
            )
            // The Add New page and its Monitor Episodes dialog
            // (`tests/browser/add-series-monitor.spec.js`, which
            // answers the add request itself: the real handler starts
            // a metadata fetch). The second route is the series
            // page's Episode monitoring menu's.
            .route(
                "/library/add",
                get(crate::handlers::library::shell::add_page),
            )
            // Library Import's start form and its folder picker
            // (`tests/browser/import-browse.spec.js`).
            .route(
                "/library/import",
                get(crate::handlers::system::manual_import::page),
            )
            .route(
                "/library/import/browse",
                post(crate::handlers::system::manual_import::browse),
            )
            // The review's rows and bar
            // (`tests/browser/import-review.spec.js`, over the preview
            // `import_review_session` builds).
            .route(
                "/library/import/{session_id}/bulk",
                post(crate::handlers::system::manual_import::bulk_action),
            )
            .route(
                "/library/import/{session_id}/group/{idx}",
                post(crate::handlers::system::manual_import::group_action),
            )
            .route(
                "/library/import/{session_id}/group/{idx}/candidates",
                get(crate::handlers::system::manual_import::picker_candidates),
            )
            .route(
                "/api/library/monitoring",
                post(crate::handlers::library::crud::set_monitoring),
            )
            // The top bar search box's dropdown
            // (`tests/browser/shell-search.spec.js`).
            .route(
                "/shell/search",
                get(crate::handlers::library::shell::search),
            )
            .route("/search", get(crate::handlers::search::search_page))
            // The Wanted page, for the file picker's menus there
            // (`wanted-picker.spec.js`): its own script closes menus
            // on the same clicks that `base.js` opens the picker's with.
            .route("/wanted", get(crate::handlers::wanted::page))
            // Its search dialog's menu (`request-queues.spec.js`).
            .route(
                "/wanted/search-menu",
                get(crate::handlers::wanted::search_menu),
            )
            .route("/calendar", get(crate::handlers::calendar::page))
            // System → Debug's Save posts here
            // (`system_debug_marks_unsaved_changes_and_asks_before_leaving`).
            .route(
                "/system",
                get(crate::handlers::system::system_page)
                    .post(crate::handlers::system::debug_settings_submit),
            )
            // Phase D's logout-flow test follows the POST /logout
            // → 303 /login chain, so the logout handler needs to be
            // reachable. /logout must be inside the protected layer
            // (the auth middleware reads the cookie before clearing
            // it); the production main.rs mounts it the same way.
            // The test exercises the REAL cookie-clear path —
            // `handlers::auth::logout` emits `Set-Cookie: Max-Age=0`
            // identically here as in production, so the assertion
            // that subsequent navs land on `/login` reflects the
            // genuine middleware redirect, not a mocked path.
            .route("/logout", post(crate::handlers::auth::logout))
            // Issue #129 completion — per-tab subform handlers
            // (`/settings/general`, `/settings/quality`,
            // `/settings/integrations`). Mounted here so the
            // browser tests in `tests/browser/settings-subforms.spec.js`
            // can POST through them; the production main.rs has the
            // same trio. Each handler reads `HxRequest` and returns
            // either the per-tab partial (HTMX) or the full
            // SettingsTemplate (no-JS).
            .route(
                "/settings/general",
                post(crate::handlers::settings::settings_general_submit),
            )
            .route(
                "/settings/quality",
                post(crate::handlers::settings::settings_quality_submit),
            )
            .route(
                "/settings/integrations",
                post(crate::handlers::settings::settings_integrations_submit),
            )
            .route(
                "/settings/indexers/delete",
                post(crate::handlers::settings::indexers::settings_indexers_delete),
            )
            .route(
                "/settings/indexers/upsert",
                post(crate::handlers::settings::indexers::settings_indexers_upsert),
            )
            .route(
                "/settings/indexers/section",
                axum::routing::get(crate::handlers::settings::indexers::settings_indexers_section),
            )
            .route(
                "/settings/indexers/add-form",
                axum::routing::get(crate::handlers::settings::indexers::settings_indexers_add_form),
            )
            .route(
                "/settings/indexers/{id}/edit-form",
                axum::routing::get(crate::handlers::settings::indexers::settings_indexers_edit_form),
            )
            // SAB cleanup PR — modal-form endpoints used by the
            // browser tests in
            // `tests/browser/settings-modals.spec.js`. The
            // production `/api/download-clients/add-form` and
            // `/api/indexers/test` are mounted in main.rs's
            // `protected_routes`; the test harness needs them too so
            // browser navigations / fetches against the test app
            // hit the real handlers rather than 404 with an empty
            // body (which Firefox renders as the empty-plaintext
            // sentinel that bit the test on first authoring).
            .route(
                "/api/download-clients/add-form",
                axum::routing::get(
                    crate::handlers::settings::download_clients::settings_download_clients_add_form,
                ),
            )
            .route(
                "/api/indexers/test",
                post(crate::handlers::settings::indexers::settings_indexers_test_stateless),
            )
            // Settings → API Keys: the tab's htmx actions and the
            // reveal endpoint its Show button reads, for
            // `tests/browser/api-keys.spec.js`.
            .route(
                "/settings/api-keys/create",
                post(crate::handlers::api_keys::ui_create),
            )
            .route(
                "/settings/api-keys/{id}/toggle",
                post(crate::handlers::api_keys::ui_toggle),
            )
            .route(
                "/settings/api-keys/{id}/delete",
                post(crate::handlers::api_keys::ui_delete),
            )
            .route(
                "/api/api-keys/{id}/reveal",
                axum::routing::get(crate::handlers::api_keys::reveal),
            )
            .route(
                "/settings/download-clients/delete",
                post(crate::handlers::settings::download_clients::settings_download_clients_delete),
            )
            .route(
                "/settings/download-clients/set-default",
                post(crate::handlers::settings::download_clients::settings_download_clients_set_default),
            )
            .route(
                "/settings/custom-formats/delete",
                post(crate::handlers::settings::custom_formats::settings_custom_formats_delete),
            )
            .route(
                "/settings/groups",
                post(crate::handlers::settings::settings_groups_upsert),
            )
            .route(
                "/settings/groups/delete",
                post(crate::handlers::settings::settings_groups_delete),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::handlers::auth::require_auth,
            ));

        // The iCal feed behind its scoped-key check, as `main.rs` wires
        // it: the Calendar's dialog writes its address, and
        // `calendar.spec.js` fetches what that address answers.
        let feed = Router::new()
            .route(
                "/api/calendar.ics",
                get(crate::handlers::calendar::ical_feed),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::handlers::scoped_auth::require_calendar_scope,
            ));

        Router::new()
            .merge(public)
            .merge(protected)
            .merge(feed)
            .nest_service(
                "/static",
                crate::handlers::response_layers::static_files(static_dir),
            )
            .with_state(state)
    }

    /// A library series of `episodes` episodes for
    /// `tests/browser/series-rows.spec.js`, with what its page reads
    /// cached so that it asks no provider: the AniList detail (still
    /// airing) and each episode's title and air date, in the past. The
    /// last episode has neither, so its row reads Unaired and its title
    /// button "Episode N".
    pub async fn episode_series(
        db: &SqlitePool,
        anilist_id: i64,
        title: &str,
        episodes: i32,
    ) -> i64 {
        use crate::models::local_metadata::{CachedEpisodeMetadata, replace_episode_metadata};
        let series_id = seed_series(db, anilist_id, title).await;
        let detail = crate::services::anilist::AnimeDetail {
            is_adult: false,
            id: anilist_id,
            id_mal: None,
            title_romaji: title.to_string(),
            title_english: title.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "RELEASING".to_string(),
            status_display: "Releasing".to_string(),
            episodes: Some(episodes),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2020),
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        };
        crate::models::metadata_cache::upsert(db, series_id, anilist_id, None, &detail)
            .await
            .expect("cache the series detail");
        let rows: Vec<CachedEpisodeMetadata> = (1..episodes)
            .map(|n| CachedEpisodeMetadata {
                episode_number: n,
                title: format!("Chapter {n}"),
                title_romaji: String::new(),
                title_english: format!("Chapter {n}"),
                title_native: String::new(),
                aired: "2020-01-01".to_string(),
                source: "jikan".to_string(),
            })
            .collect();
        replace_episode_metadata(db, series_id, &rows)
            .await
            .expect("cache the episode titles");
        series_id
    }

    /// A finished Library Import preview for
    /// `tests/browser/import-review.spec.js`, as a scan would leave
    /// it: three series read from a folder that is not there (the
    /// review reads nothing from the source). `Alpha` and `Beta` have
    /// a match and would be new series, `Alpha` with a second
    /// candidate to change to; `Gamma` has none. No cover, so the page
    /// asks for nothing outside the app.
    pub fn import_review_session() -> crate::services::manual_import::ImportSession {
        use crate::services::anilist::AnimeEntry;
        use crate::services::manual_import::parse::TitleSource;
        use crate::services::manual_import::{
            CandidateFile, DEFAULT_MONITOR, ImportMode, ImportSession, SeriesGroup, SessionStatus,
            session,
        };
        use std::path::PathBuf;

        fn entry(id: i64, title: &str) -> AnimeEntry {
            AnimeEntry {
                id,
                id_mal: None,
                title_romaji: title.to_string(),
                title_english: title.to_string(),
                title_native: String::new(),
                cover_url: String::new(),
                format: "TV".into(),
                status: "FINISHED".into(),
                status_display: String::new(),
                episodes: Some(12),
                season_year: Some(2020),
                source: "anilist".into(),
                average_score: None,
            }
        }
        fn file(show: &str, episode: i32) -> CandidateFile {
            let name = format!("{show} - {episode:02}.mkv");
            CandidateFile {
                path: PathBuf::from(format!("/src/{show}/{name}")),
                rel_path: format!("{show}/{name}"),
                file_name: name,
                size_bytes: 1024,
                parsed_title: Some(show.to_string()),
                title_source: TitleSource::Filename,
                season: None,
                episode: Some(episode),
                year: None,
                group: None,
                quality_label: "WEB-1080p".into(),
                selected: true,
                episode_count: 1,
                special: false,
                source_episode: None,
            }
        }
        fn group(show: &str, files: i32, candidates: Vec<AnimeEntry>) -> SeriesGroup {
            SeriesGroup {
                key: show.to_lowercase(),
                parsed_title: show.to_string(),
                season: None,
                tmdb_season: None,
                year: None,
                query: show.to_string(),
                files: (1..=files).map(|n| file(show, n)).collect(),
                pick: (!candidates.is_empty()).then_some(0),
                candidates,
                low_confidence: false,
                search_error: None,
                skipped: false,
                existing: None,
                resolved_by_id: false,
                mapping_note: None,
                search_results: Vec::new(),
                monitor: DEFAULT_MONITOR.to_string(),
            }
        }

        let mut s = ImportSession::new(
            session::mint_id(),
            PathBuf::from("/src"),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s.stats.files = 4;
        s.groups = vec![
            group(
                "Alpha",
                2,
                vec![entry(100, "Alpha"), entry(101, "Alpha Returns")],
            ),
            group("Beta", 1, vec![entry(200, "Beta")]),
            group("Gamma", 1, Vec::new()),
        ];
        s
    }
}

#[cfg(feature = "browser-e2e")]
pub use e2e::build as e2e_browser_app;
#[cfg(feature = "browser-e2e")]
pub use e2e::episode_series as e2e_episode_series;
#[cfg(feature = "browser-e2e")]
pub use e2e::import_review_session as e2e_import_review_session;

/// Persist a `Config` row with the Sonarr shim enabled and a known
/// API key, so arr-compat tests can exercise authenticated paths
/// without round-tripping through `handlers::settings::save_settings`.
/// Writes `sonarr_enabled = 1` and `sonarr_api_key = <provided>` on
/// top of an otherwise-default row so the shim's
/// `require_api_key` middleware passes through.
pub async fn seed_sonarr_enabled(db: &SqlitePool, api_key: &str) {
    let cfg = crate::models::config::Config {
        sonarr_enabled: true,
        sonarr_api_key: api_key.to_string(),
        ..crate::models::config::Config::default()
    };
    crate::models::config::save_config(db, &cfg)
        .await
        .expect("persist Sonarr-enabled config");
}

/// Parallel to [`seed_sonarr_enabled`] for the Radarr shim — writes
/// `radarr_enabled = 1` and `radarr_api_key = <provided>` on top of
/// an otherwise-default row.
pub async fn seed_radarr_enabled(db: &SqlitePool, api_key: &str) {
    let cfg = crate::models::config::Config {
        radarr_enabled: true,
        radarr_api_key: api_key.to_string(),
        ..crate::models::config::Config::default()
    };
    crate::models::config::save_config(db, &cfg)
        .await
        .expect("persist Radarr-enabled config");
}

/// Issue #28 — write `autobrr_api_key = <provided>` so the
/// webhook handler's auth check passes. Empty key means the
/// webhook is disabled (returns 503), so the test seed always
/// uses a non-empty value.
pub async fn seed_autobrr_enabled(db: &SqlitePool, api_key: &str) {
    let cfg = crate::models::config::Config {
        autobrr_api_key: api_key.to_string(),
        ..crate::models::config::Config::default()
    };
    crate::models::config::save_config(db, &cfg)
        .await
        .expect("persist autobrr-enabled config");
}

/// Issue #28 — minimal router that mounts only the autobrr
/// webhook route, for tests that exercise the handler in
/// isolation without dragging in the rest of the protected
/// surface.
pub fn autobrr_webhook_router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/webhook/autobrr",
            axum::routing::post(crate::handlers::webhook::autobrr::webhook_autobrr),
        )
        .with_state(state)
}

/// Build a minimal Sonarr shim router: mounts the handful of system-
/// tier endpoints under `/api/v3/*` behind the real `require_api_key`
/// middleware. Deliberately narrower than `main.rs`'s full
/// `sonarr_routes` so tests that just want to exercise auth +
/// response shape don't have to carry the full series surface.
pub fn sonarr_router(state: AppState) -> Router {
    use axum::middleware;

    let routes = Router::new()
        .route(
            "/api/v3/system/status",
            get(handlers::sonarr_compat::system_status),
        )
        .route(
            "/api/v3/qualityprofile",
            get(handlers::sonarr_compat::quality_profiles),
        )
        .route(
            "/api/v3/qualityProfile",
            get(handlers::sonarr_compat::quality_profiles),
        )
        .route(
            "/api/v3/rootfolder",
            get(handlers::sonarr_compat::root_folders),
        )
        .route(
            "/api/v3/languageprofile",
            get(handlers::sonarr_compat::language_profiles),
        )
        .route("/api/v3/tag", get(handlers::sonarr_compat::list_tags))
        .route(
            "/api/v3/downloadclient",
            get(handlers::sonarr_compat::list_download_clients),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::sonarr_compat::require_api_key,
        ));

    with_test_peer(Router::new().merge(routes).with_state(state))
}

/// Gives a test router its own client address, as the TCP peer the
/// real server attaches. The wrong-API-key throttle
/// (`handlers::auth::api_key_throttled`) counts failures per client in
/// a process-wide map, and requests with no peer all read as one
/// client: under plain `cargo test`, which runs every test in one
/// process, the 401 tests filled that one bucket and every later shim
/// test answered 429. nextest hid it by giving each test a process.
/// Clones of one router share the address, so a test that wants the
/// throttle still gets it.
fn with_test_peer(router: Router) -> Router {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    // 10.0.0.0/8 by test number; the port is not part of the bucket.
    let ip = Ipv4Addr::from(0x0A00_0000 | (n & 0x00FF_FFFF));
    router.layer(axum::Extension(axum::extract::ConnectInfo(
        SocketAddr::from((ip, 40000)),
    )))
}

/// Sonarr shim router that includes the resource-tier series + command
/// routes (`/series`, `/series/{id}`, `/series/lookup`, `/command`) on
/// top of [`sonarr_router`]'s system-tier surface. Kept as a separate
/// builder so tests that only exercise auth + system-tier shapes don't
/// have to load anibridge state, and so the series-tier tests
/// declare their dependency on those routes explicitly.
pub fn sonarr_router_with_series(state: AppState) -> Router {
    use axum::middleware;
    use axum::routing::{post, put};

    let routes = Router::new()
        .route(
            "/api/v3/system/status",
            get(handlers::sonarr_compat::system_status),
        )
        .route(
            "/api/v3/qualityprofile",
            get(handlers::sonarr_compat::quality_profiles),
        )
        .route(
            "/api/v3/qualityProfile",
            get(handlers::sonarr_compat::quality_profiles),
        )
        .route(
            "/api/v3/rootfolder",
            get(handlers::sonarr_compat::root_folders),
        )
        .route(
            "/api/v3/languageprofile",
            get(handlers::sonarr_compat::language_profiles),
        )
        .route("/api/v3/tag", get(handlers::sonarr_compat::list_tags))
        .route(
            "/api/v3/downloadclient",
            get(handlers::sonarr_compat::list_download_clients),
        )
        .route(
            "/api/v3/series",
            get(handlers::sonarr_compat::list_series).post(handlers::sonarr_compat::add_series),
        )
        .route(
            "/api/v3/series/lookup",
            get(handlers::sonarr_compat::series_lookup),
        )
        .route(
            "/api/v3/series/{id}",
            get(handlers::sonarr_compat::get_series),
        )
        .route(
            "/api/v3/series",
            put(handlers::sonarr_compat::update_series),
        )
        .route(
            "/api/v3/command",
            post(handlers::sonarr_compat::execute_command),
        )
        .route("/api/v3/queue", get(handlers::sonarr_compat::queue))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::sonarr_compat::require_api_key,
        ));

    with_test_peer(Router::new().merge(routes).with_state(state))
}

/// Build a minimal Radarr shim router (parallel to [`sonarr_router`]).
/// Routes are mounted under `/radarr/api/v3/*` to match the
/// production prefix that lets both shims coexist behind Seerr's
/// two-slot-per-kind layout.
pub fn radarr_router(state: AppState) -> Router {
    use axum::middleware;

    let routes = Router::new()
        .route(
            "/radarr/api/v3/system/status",
            get(handlers::radarr_compat::system_status),
        )
        .route(
            "/radarr/api/v3/qualityprofile",
            get(handlers::radarr_compat::quality_profiles),
        )
        .route(
            "/radarr/api/v3/qualityProfile",
            get(handlers::radarr_compat::quality_profiles),
        )
        .route(
            "/radarr/api/v3/rootfolder",
            get(handlers::radarr_compat::root_folders),
        )
        .route(
            "/radarr/api/v3/tag",
            get(handlers::radarr_compat::list_tags),
        )
        .route(
            "/radarr/api/v3/downloadclient",
            get(handlers::radarr_compat::list_download_clients),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::radarr_compat::require_api_key,
        ));

    with_test_peer(Router::new().merge(routes).with_state(state))
}

/// Radarr shim router that includes the resource-tier movie + command
/// routes (`/movie`, `/movie/{id}`, `/movie/lookup`, `/command`) on
/// top of [`radarr_router`]'s system-tier surface. Same separation
/// rationale as [`sonarr_router_with_series`].
pub fn radarr_router_with_movie(state: AppState) -> Router {
    use axum::middleware;
    use axum::routing::{post, put};

    let routes = Router::new()
        .route(
            "/radarr/api/v3/system/status",
            get(handlers::radarr_compat::system_status),
        )
        .route(
            "/radarr/api/v3/qualityprofile",
            get(handlers::radarr_compat::quality_profiles),
        )
        .route(
            "/radarr/api/v3/qualityProfile",
            get(handlers::radarr_compat::quality_profiles),
        )
        .route(
            "/radarr/api/v3/rootfolder",
            get(handlers::radarr_compat::root_folders),
        )
        .route(
            "/radarr/api/v3/tag",
            get(handlers::radarr_compat::list_tags),
        )
        .route(
            "/radarr/api/v3/downloadclient",
            get(handlers::radarr_compat::list_download_clients),
        )
        .route(
            "/radarr/api/v3/movie",
            get(handlers::radarr_compat::list_movies).post(handlers::radarr_compat::add_movie),
        )
        .route(
            "/radarr/api/v3/movie/lookup",
            get(handlers::radarr_compat::movie_lookup),
        )
        .route(
            "/radarr/api/v3/movie/{id}",
            get(handlers::radarr_compat::get_movie),
        )
        .route(
            "/radarr/api/v3/movie",
            put(handlers::radarr_compat::update_movie),
        )
        .route(
            "/radarr/api/v3/command",
            post(handlers::radarr_compat::execute_command),
        )
        .route("/radarr/api/v3/queue", get(handlers::radarr_compat::queue))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::radarr_compat::require_api_key,
        ));

    with_test_peer(Router::new().merge(routes).with_state(state))
}
