//! OAuth link, unlink and Sync now for AniList and MyAnimeList.
//!
//! - `GET /settings/oauth/{provider}/start` redirects to the provider's
//!   authorize URL, after stashing a CSRF state (and for MAL a PKCE
//!   verifier) in [`crate::services::oauth_state`].
//! - `POST /settings/oauth/{provider}/submit` takes the token (AL) or code
//!   (MAL) the user pasted from the broker page, validates it against the
//!   provider and stores the account.
//! - `POST /settings/oauth/unlink` drops the linked account; imported
//!   series stay.
//!
//! AL is an implicit grant: the token comes back in the URL fragment,
//! which never reaches a server, and is checked with AL's `Viewer` query.
//! MAL is an auth code with PKCE `plain` (MAL doesn't support S256): the
//! code is exchanged for access and refresh tokens, then `/v2/users/@me`
//! names the account.
//!
//! The client ids are public and hardcoded, as in Mihon and Taiga. There
//! is no secret: AL's implicit grant needs none, and PKCE stands in for
//! MAL's.

use std::sync::LazyLock;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::external_accounts::{self, LinkRequest, PROVIDER_ANILIST, PROVIDER_MAL};
use crate::models::log::LogCategory;
use crate::services::http_body::CappedBody;
use crate::services::{anilist, external_sync, logger, oauth_state, progress};

/// AniList public client ID. Its redirect URI,
/// `https://johnthreekay.github.io/Ryokan/auth/anilist/`, is set on the
/// AniList app page, not sent in the authorize URL.
const ANILIST_CLIENT_ID: &str = "39806";

/// MyAnimeList public client ID (App Type `other`, PKCE, no secret).
const MAL_CLIENT_ID: &str = "5205ccde38839a4afc6b03bbecfaa9c7";

/// MAL's redirect URI, sent in the authorize URL as MAL requires. The
/// broker pages (on the repo's `gh-pages` branch) show the token or code
/// for the user to paste back into Ryokan.
const MAL_REDIRECT_URI: &str = "https://johnthreekay.github.io/Ryokan/auth/mal/";

/// Verifier length in base64url characters: RFC 7636's minimum of 43
/// (32 random bytes), which keeps the URL short.
const PKCE_VERIFIER_LEN: usize = 43;

// ── AniList start ────────────────────────────────────────────────────

pub async fn anilist_start(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(refused) = crate::handlers::auth::refuse_cross_site_get(&headers) {
        return refused;
    }
    // A CSRF state nonce. AL has no PKCE step, so the verifier is empty.
    let csrf_state = generate_state_nonce();
    oauth_state::stash(
        &state.oauth_state,
        PROVIDER_ANILIST,
        String::new(),
        csrf_state.clone(),
    );

    // Implicit grant: the token and `state` come back in the fragment.
    //
    // No `redirect_uri`, deliberately: AL uses the app's configured one,
    // and sending it fails the grant with `unsupported_grant_type`.
    let url = format!(
        "https://anilist.co/api/v2/oauth/authorize?client_id={}&response_type=token&state={}",
        ANILIST_CLIENT_ID,
        urlencoding::encode(&csrf_state),
    );
    Redirect::temporary(&url).into_response()
}

// ── MAL start ────────────────────────────────────────────────────────

pub async fn mal_start(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if let Some(refused) = crate::handlers::auth::refuse_cross_site_get(&headers) {
        return refused;
    }
    // A new attempt replaces any pending one.
    let verifier = generate_pkce_verifier();
    let csrf_state = generate_state_nonce();
    oauth_state::stash(
        &state.oauth_state,
        PROVIDER_MAL,
        verifier.clone(),
        csrf_state.clone(),
    );

    // The challenge is the verifier itself: MAL rejects S256, so
    // `code_challenge_method=plain` is explicit.
    let url = format!(
        "https://myanimelist.net/v1/oauth2/authorize?response_type=code&client_id={}&code_challenge={}&code_challenge_method=plain&redirect_uri={}&state={}",
        MAL_CLIENT_ID,
        urlencoding::encode(&verifier),
        urlencoding::encode(MAL_REDIRECT_URI),
        urlencoding::encode(&csrf_state),
    );
    Redirect::temporary(&url).into_response()
}

// ── AniList submit ───────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TokenSubmitForm {
    /// The access token from the AL broker page, checked with AL's
    /// `Viewer` query before it is stored.
    pub access_token: String,
    /// The CSRF state from the broker page, checked against `/start`'s.
    pub state: String,
}

#[derive(Serialize)]
pub struct LinkResponse {
    pub provider: String,
    pub username: String,
}

pub async fn anilist_submit(
    State(state): State<AppState>,
    Json(form): Json<TokenSubmitForm>,
) -> Result<Json<LinkResponse>, (StatusCode, String)> {
    let token = form.access_token.trim().to_string();
    let pasted_state = form.state.trim().to_string();
    if token.is_empty() || pasted_state.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Paste both the token and the state from the AniList callback page.".into(),
        ));
    }

    // CSRF check. `take` is single-use and expires, so an attempt can't
    // be replayed; none means /start was skipped or expired.
    let attempt = oauth_state::take(&state.oauth_state, PROVIDER_ANILIST).ok_or((
        StatusCode::BAD_REQUEST,
        "No AniList link in progress. Press Link AniList again.".into(),
    ))?;
    if !constant_time_eq(pasted_state.as_bytes(), attempt.state.as_bytes()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "The state doesn't match this link. Press Link AniList again.".into(),
        ));
    }

    // Validates the token and reads the username and score format. AL's
    // 400 / 401 (a bad token) is passed on.
    let viewer = fetch_anilist_viewer(&token).await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("AniList rejected the token: {e}"),
        )
    })?;

    let id = external_accounts::link(
        &state.db,
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: viewer.id.to_string(),
            username: viewer.name.clone(),
            access_token: token,
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: viewer.score_format.clone(),
        },
    )
    .await
    .map_err(|e| (StatusCode::CONFLICT, e))?;

    logger::info(
        &state.db,
        LogCategory::ExternalSync,
        &format!("Linked AniList account '{}'", viewer.name),
        &format!("external_account_id={id}"),
    )
    .await;

    Ok(Json(LinkResponse {
        provider: PROVIDER_ANILIST.into(),
        username: viewer.name,
    }))
}

// ── MAL submit ───────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CodeSubmitForm {
    /// The authorization code from the MAL broker page.
    pub code: String,
    /// The CSRF state from the broker page, checked against `/start`'s.
    pub state: String,
}

pub async fn mal_submit(
    State(state): State<AppState>,
    Json(form): Json<CodeSubmitForm>,
) -> Result<Json<LinkResponse>, (StatusCode, String)> {
    let code = form.code.trim().to_string();
    let pasted_state = form.state.trim().to_string();
    if code.is_empty() || pasted_state.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Paste both the code and the state from the MyAnimeList callback page.".into(),
        ));
    }

    let attempt = oauth_state::take(&state.oauth_state, PROVIDER_MAL).ok_or((
        StatusCode::BAD_REQUEST,
        "No MyAnimeList link in progress. Press Link MyAnimeList again.".into(),
    ))?;
    if !constant_time_eq(pasted_state.as_bytes(), attempt.state.as_bytes()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "The state doesn't match this link. Press Link MyAnimeList again.".into(),
        ));
    }
    let verifier = attempt.verifier;

    let tokens = exchange_mal_code(&code, &verifier).await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("MyAnimeList rejected the code: {e}"),
        )
    })?;

    let me = fetch_mal_me(&tokens.access_token).await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("MAL /v2/users/@me failed: {e}"),
        )
    })?;

    // `expires_in` is seconds from now (30 days for MAL).
    let expires_at = current_unix_ts() + tokens.expires_in;

    let id = external_accounts::link(
        &state.db,
        LinkRequest {
            provider: PROVIDER_MAL.to_string(),
            // The numeric id, which survives a rename.
            provider_user_id: me.id.to_string(),
            username: me.name.clone(),
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            access_token_expires_at: Some(expires_at),
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .map_err(|e| (StatusCode::CONFLICT, e))?;

    logger::info(
        &state.db,
        LogCategory::ExternalSync,
        &format!("Linked MyAnimeList account '{}'", me.name),
        &format!("external_account_id={id}"),
    )
    .await;

    Ok(Json(LinkResponse {
        provider: PROVIDER_MAL.into(),
        username: me.name,
    }))
}

// ── Shared unlink ────────────────────────────────────────────────────

pub async fn unlink(State(state): State<AppState>) -> impl IntoResponse {
    let current = external_accounts::get_current(&state.db).await;
    match current {
        Ok(Some(account)) => {
            if let Err(e) = external_accounts::unlink(&state.db, account.id).await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"ok": false, "error": e})),
                );
            }
            logger::info(
                &state.db,
                LogCategory::ExternalSync,
                &format!(
                    "Unlinked {} account '{}'",
                    account.provider, account.username
                ),
                &format!("external_account_id={}", account.id),
            )
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({"ok": true, "provider": account.provider})),
            )
        }
        Ok(None) => (
            StatusCode::OK,
            Json(serde_json::json!({"ok": true, "already": "unlinked"})),
        ),
        // The tokens don't decrypt (the encryption key changed): unlink
        // by id instead.
        Err(e) => {
            match external_accounts::current_row(&state.db).await {
                Ok(Some((id, provider, username))) => {
                    if let Err(e) = external_accounts::unlink(&state.db, id).await {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"ok": false, "error": e})),
                        );
                    }
                    logger::info(
                    &state.db,
                    LogCategory::ExternalSync,
                    &format!("Unlinked {provider} account '{username}' (its tokens no longer decrypted)"),
                    &format!("external_account_id={id}"),
                )
                .await;
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({"ok": true, "provider": provider})),
                    )
                }
                _ => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"ok": false, "error": e})),
                ),
            }
        }
    }
}

// ── Manual "Sync now" trigger ────────────────────────────────────────

#[derive(Deserialize, Default)]
pub struct SyncNowForm {
    /// The page's progress id for `/api/progress/<id>`. Missing or
    /// invalid, the sync runs with no progress events.
    #[serde(default)]
    pub progress_id: Option<String>,
}

/// Start a watch-list sync of the linked account now: 202 once spawned,
/// progress on the page's toast; 400 when no account is linked.
///
/// Errors are JSON `{ ok, error?, progress_id? }` too: the toast ends on
/// `ok: false`, and a plain-text body would leave it spinning.
pub async fn sync_now(
    State(state): State<AppState>,
    Json(form): Json<SyncNowForm>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let account = external_accounts::get_current(&state.db)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": e})),
            )
        })?
        .ok_or((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "No external account is linked.",
            })),
        ))?;

    let progress_id = progress::sanitize_progress_id(form.progress_id.as_deref());
    let handle = if let Some(id) = progress_id.clone() {
        Some(state.progress.register(id).await)
    } else {
        None
    };

    if let Some(h) = &handle {
        h.emit(
            "start",
            "info",
            format!("Starting watch-list sync for {}", account.username),
            None,
            false,
        )
        .await;
    }

    // Spawned: a large list takes minutes.
    let spawn_state = state.clone();
    let spawn_handle = handle.clone();
    tokio::spawn(async move {
        // try-lock: a click during the scheduled tick answers "already
        // running" at once rather than waiting minutes.
        let outcome = external_sync::tick_once_or_busy(&spawn_state).await;
        if let Some(h) = spawn_handle {
            match outcome {
                Ok(summary) => {
                    h.emit("done", "success", "Sync complete", Some(summary), true)
                        .await;
                }
                Err(err) => {
                    h.emit("done", "error", "Sync failed", Some(err), true)
                        .await;
                }
            }
        }
    });

    Ok(Json(serde_json::json!({
        "ok": true,
        "progress_id": progress_id,
    })))
}

// ── Provider call helpers ────────────────────────────────────────────

#[derive(Deserialize)]
struct AniListViewer {
    id: i64,
    name: String,
    #[serde(default)]
    score_format: String,
}

async fn fetch_anilist_viewer(token: &str) -> Result<AniListViewer, String> {
    let query = r#"{"query":"query { Viewer { id name mediaListOptions { scoreFormat } } }"}"#;
    let client = http_client();
    let resp = anilist::anilist_post(client)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(query.to_string())
        .send()
        .await
        .map_err(|e| format!("AniList HTTP error: {e}"))?;

    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .text_capped()
        .await
        .map_err(|e| format!("AniList response read failed: {e}"))?;
    // A 429 / 5xx here sets the process-wide AniList cooldown like any
    // other AL call.
    anilist::note_external_anilist_response(status, &headers);
    if !status.is_success() {
        return Err(format!("AniList returned {status}: {}", excerpt(&body)));
    }

    // `{"data": {"Viewer": { id, name, mediaListOptions: { scoreFormat } }}}`.
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("AniList Viewer parse failed: {e}"))?;
    let viewer_node = v
        .get("data")
        .and_then(|d| d.get("Viewer"))
        .ok_or_else(|| format!("AniList Viewer missing in response: {body}"))?;
    let id = viewer_node
        .get("id")
        .and_then(|x| x.as_i64())
        .ok_or_else(|| format!("AniList Viewer.id missing: {body}"))?;
    let name = viewer_node
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| format!("AniList Viewer.name missing: {body}"))?
        .to_string();
    let score_format = viewer_node
        .get("mediaListOptions")
        .and_then(|m| m.get("scoreFormat"))
        .and_then(|s| s.as_str())
        .unwrap_or("POINT_10")
        .to_string();
    Ok(AniListViewer {
        id,
        name,
        score_format,
    })
}

#[derive(Deserialize)]
struct MalTokenResponse {
    access_token: String,
    refresh_token: String,
    /// Seconds until expiry; MAL issues 2592000 (30 days).
    expires_in: i64,
}

async fn exchange_mal_code(code: &str, verifier: &str) -> Result<MalTokenResponse, String> {
    let client = http_client();
    let resp = client
        .post("https://myanimelist.net/v1/oauth2/token")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::USER_AGENT, "Ryokan/0.1")
        .form(&[
            ("client_id", MAL_CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", MAL_REDIRECT_URI),
        ])
        .send()
        .await
        .map_err(|e| format!("MAL token HTTP error: {e}"))?;

    let status = resp.status();
    let body = resp
        .text_capped()
        .await
        .map_err(|e| format!("MAL token response read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "MAL token endpoint returned {status}: {}",
            excerpt(&body)
        ));
    }

    serde_json::from_str::<MalTokenResponse>(&body).map_err(|e| {
        format!(
            "MAL token response parse failed: {e} (body: {})",
            excerpt(&body)
        )
    })
}

#[derive(Deserialize)]
struct MalUserInfo {
    /// MAL's numeric account id (`?fields=id`), stored rather than the
    /// username so re-link detection survives a rename.
    id: i64,
    name: String,
}

async fn fetch_mal_me(token: &str) -> Result<MalUserInfo, String> {
    let client = http_client();
    let resp = client
        .get("https://api.myanimelist.net/v2/users/@me?fields=id,name")
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header(reqwest::header::USER_AGENT, "Ryokan/0.1")
        .send()
        .await
        .map_err(|e| format!("MAL @me HTTP error: {e}"))?;

    let status = resp.status();
    let body = resp
        .text_capped()
        .await
        .map_err(|e| format!("MAL @me response read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("MAL @me returned {status}: {}", excerpt(&body)));
    }

    serde_json::from_str::<MalUserInfo>(&body)
        .map_err(|e| format!("MAL @me parse failed: {e} (body: {})", excerpt(&body)))
}

// ── Small helpers ────────────────────────────────────────────────────

/// A 43-char base64url PKCE verifier from 32 random bytes. It is sent as
/// the plain challenge, so it has to be URL-safe.
fn generate_pkce_verifier() -> String {
    use base64::Engine;
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    // 32 bytes encode to 43 chars; the truncate is defensive.
    encoded.chars().take(PKCE_VERIFIER_LEN).collect()
}

/// Random URL-safe nonce for the OAuth `state` parameter (32 bytes).
/// Kept apart from the verifier so a change to one can't touch the other.
fn generate_state_nonce() -> String {
    use base64::Engine;
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Constant-time byte comparison (`subtle`), as the shims' key check.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

/// Shared reqwest client for OAuth provider calls.
static OAUTH_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .expect("reqwest client build")
});

fn http_client() -> &'static reqwest::Client {
    &OAUTH_HTTP_CLIENT
}

fn current_unix_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A provider's response body cut to 240 chars for an error string
/// (Cloudflare and error pages can be large). Cut by chars: a byte slice
/// would panic on a multi-byte boundary.
fn excerpt(s: &str) -> String {
    const MAX_CHARS: usize = 240;
    let mut iter = s.chars();
    let prefix: String = iter.by_ref().take(MAX_CHARS).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_verifier_is_43_chars_url_safe() {
        let v = generate_pkce_verifier();
        assert_eq!(v.len(), PKCE_VERIFIER_LEN, "verifier must be 43 chars");
        // URL-safe alphabet: A-Z, a-z, 0-9, `-`, `_`. No `+` / `/` / `=`.
        assert!(
            v.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "verifier must be URL-safe: {v}"
        );
    }

    #[test]
    fn successive_verifiers_are_distinct() {
        // A smoke check that the RNG is wired up.
        let a = generate_pkce_verifier();
        let b = generate_pkce_verifier();
        assert_ne!(a, b);
    }

    // ── generate_state_nonce ─────────────────────────────────────────

    #[test]
    fn state_nonce_is_url_safe_and_distinct_per_call() {
        // A predictable nonce would break the CSRF guard.
        let a = generate_state_nonce();
        let b = generate_state_nonce();
        assert_ne!(a, b);
        for nonce in [&a, &b] {
            assert!(
                nonce
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                "state nonce must be URL-safe: {nonce}"
            );
            assert!(!nonce.is_empty());
        }
    }

    // ── constant_time_eq ─────────────────────────────────────────────

    #[test]
    fn constant_time_eq_matches_equal_inputs() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"\x00\x01\xff", b"\x00\x01\xff"));
    }

    #[test]
    fn constant_time_eq_rejects_different_inputs() {
        assert!(!constant_time_eq(b"abc", b"abd"));
        // Correctness only; timing can't be tested here.
        assert!(!constant_time_eq(b"X", b"Y"));
    }

    #[test]
    fn constant_time_eq_rejects_length_mismatch() {
        // Different lengths return false without a panic (length is not
        // secret).
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abc", b""));
    }

    // ── excerpt ──────────────────────────────────────────────────────

    #[test]
    fn excerpt_passes_through_short_strings_unchanged() {
        assert_eq!(excerpt(""), "");
        assert_eq!(excerpt("hello"), "hello");
    }

    #[test]
    fn excerpt_caps_long_strings_with_ellipsis() {
        let long: String = "X".repeat(500);
        let got = excerpt(&long);
        assert!(got.starts_with(&"X".repeat(240)), "wrong prefix: {got}");
        assert!(got.ends_with('…'));
        assert_eq!(got.chars().count(), 241);
    }

    #[test]
    fn excerpt_is_char_aware_does_not_panic_on_utf8_boundary() {
        // A 4-byte emoji across the boundary must not panic.
        let mut s = String::new();
        s.push_str(&"a".repeat(239));
        s.push('🎌'); // 4-byte UTF-8 char at exact char boundary 240.
        s.push_str("trailing");
        let got = excerpt(&s);
        assert!(got.ends_with('…'));
        assert_eq!(got.chars().count(), 241);
    }

    #[test]
    fn excerpt_at_exact_cap_does_not_append_ellipsis() {
        // Exactly 240 chars: no '…'.
        let exact: String = "Y".repeat(240);
        let got = excerpt(&exact);
        assert_eq!(got, exact);
        assert!(!got.ends_with('…'));
    }

    #[tokio::test]
    async fn anilist_start_redirects_to_authorize_url() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        let redirect = anilist_start(State(app_state.clone()), axum::http::HeaderMap::new()).await;
        let resp = redirect.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::TEMPORARY_REDIRECT);
        let location = resp
            .headers()
            .get("location")
            .expect("Location header")
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            location.starts_with("https://anilist.co/api/v2/oauth/authorize"),
            "wrong host: {location}"
        );
        assert!(
            location.contains(&format!("client_id={}", ANILIST_CLIENT_ID)),
            "client_id missing: {location}"
        );
        assert!(
            location.contains("response_type=token"),
            "implicit grant response_type missing: {location}"
        );
        assert!(
            location.contains("&state="),
            "state nonce must be included in authorize URL: {location}"
        );
        // No `redirect_uri`: AL fails the grant with it.
        assert!(
            !location.contains("redirect_uri"),
            "redirect_uri must be omitted — AL's docs don't include it and including it broke the flow: {location}"
        );

        let stashed = oauth_state::take(&app_state.oauth_state, PROVIDER_ANILIST);
        assert!(stashed.is_some(), "anilist /start must stash a state nonce");
    }

    #[tokio::test]
    async fn mal_start_redirects_with_plain_pkce_challenge() {
        // MAL rejects S256: the method must be `plain`.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let state = crate::test_support::build_test_app_state(db, None);

        let redirect = mal_start(State(state.clone()), axum::http::HeaderMap::new()).await;
        let resp = redirect.into_response();
        let location = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            location.starts_with("https://myanimelist.net/v1/oauth2/authorize"),
            "wrong host: {location}"
        );
        assert!(location.contains(&format!("client_id={MAL_CLIENT_ID}")));
        assert!(location.contains("response_type=code"));
        assert!(location.contains("code_challenge_method=plain"));
        assert!(location.contains("code_challenge="));
        assert!(
            location.contains("&state="),
            "state nonce must be included in authorize URL: {location}"
        );

        let attempt = oauth_state::take(&state.oauth_state, PROVIDER_MAL);
        let attempt = attempt.expect("start must stash verifier+state for the subsequent submit");
        assert!(!attempt.verifier.is_empty(), "verifier must be populated");
        assert!(!attempt.state.is_empty(), "state must be populated");
    }

    #[tokio::test]
    async fn anilist_submit_rejects_state_mismatch() {
        // A mismatched state is a 400 before any call to AniList.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        oauth_state::stash(
            &app_state.oauth_state,
            PROVIDER_ANILIST,
            String::new(),
            "stashed-state-aaa".into(),
        );

        let result = anilist_submit(
            State(app_state.clone()),
            Json(TokenSubmitForm {
                access_token: "any-token".into(),
                state: "wrong-state-bbb".into(),
            }),
        )
        .await;

        let (status, msg) = match result {
            Err(e) => e,
            Ok(_) => panic!("submit must reject mismatched state nonce"),
        };
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            msg.contains("state doesn't match"),
            "error must call out the CSRF check, got: {msg}"
        );

        // A mismatch still consumes the attempt.
        let result_2 = anilist_submit(
            State(app_state.clone()),
            Json(TokenSubmitForm {
                access_token: "any-token".into(),
                state: "stashed-state-aaa".into(),
            }),
        )
        .await;
        let (status_2, msg_2) = match result_2 {
            Err(e) => e,
            Ok(_) => panic!("second submit must surface 'no pending'"),
        };
        assert_eq!(status_2, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            msg_2.contains("link in progress"),
            "second attempt must say no link is in progress, got: {msg_2}"
        );
    }

    // ── current_unix_ts ──────────────────────────────────────────────

    #[test]
    fn current_unix_ts_returns_a_recent_timestamp() {
        let t = current_unix_ts();
        // Before 2024 means a broken clock.
        assert!(t > 1_700_000_000, "ts looks broken: {t}");
    }

    // ── anilist_submit / mal_submit reject paths ─────────────────────

    #[tokio::test]
    async fn anilist_submit_rejects_empty_token_or_state() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        for (token, state) in [("", "abc"), ("abc", ""), ("   ", "abc"), ("abc", "   ")] {
            let result = anilist_submit(
                State(app_state.clone()),
                Json(TokenSubmitForm {
                    access_token: token.into(),
                    state: state.into(),
                }),
            )
            .await;
            match result {
                Err((status, _)) => assert_eq!(status, axum::http::StatusCode::BAD_REQUEST),
                Ok(_) => panic!("must reject empty token={token:?} state={state:?}"),
            }
        }
    }

    #[tokio::test]
    async fn anilist_submit_rejects_when_no_pending_authorization() {
        // No /start: 400 "no pending".
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        let result = anilist_submit(
            State(app_state),
            Json(TokenSubmitForm {
                access_token: "tok".into(),
                state: "any".into(),
            }),
        )
        .await;
        let (status, msg) = match result {
            Err(e) => e,
            Ok(_) => panic!("must reject"),
        };
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert!(msg.contains("link in progress"));
    }

    #[tokio::test]
    async fn mal_submit_rejects_empty_inputs() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        let result = mal_submit(
            State(app_state),
            Json(CodeSubmitForm {
                code: "".into(),
                state: "abc".into(),
            }),
        )
        .await;
        match result {
            Err((status, _)) => assert_eq!(status, axum::http::StatusCode::BAD_REQUEST),
            Ok(_) => panic!("must reject empty code"),
        }
    }

    #[tokio::test]
    async fn mal_submit_rejects_state_mismatch_before_token_exchange() {
        // A mismatched state is a 400 before MAL's token endpoint is
        // called, or a CSRF could exchange a victim's code.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        oauth_state::stash(
            &app_state.oauth_state,
            PROVIDER_MAL,
            "verifier-x".into(),
            "stashed-mal".into(),
        );

        let result = mal_submit(
            State(app_state),
            Json(CodeSubmitForm {
                code: "any-code".into(),
                state: "tampered".into(),
            }),
        )
        .await;
        let (status, msg) = match result {
            Err(e) => e,
            Ok(_) => panic!("must reject mismatched state"),
        };
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert!(msg.contains("state doesn't match"));
    }

    // ── unlink ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn unlink_drops_linked_row_and_emits_provider_in_response() {
        // Unlink answers the provider name for the toast.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db.clone(), None);

        external_accounts::link(
            &db,
            LinkRequest {
                provider: PROVIDER_ANILIST.to_string(),
                provider_user_id: "1".to_string(),
                username: "u".to_string(),
                access_token: "tok".to_string(),
                refresh_token: String::new(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .expect("link should succeed");

        let resp = unlink(State(app_state.clone())).await.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["provider"], "anilist");

        let after = external_accounts::get_current(&db).await.unwrap();
        assert!(after.is_none());
    }

    #[tokio::test]
    async fn unlink_returns_already_unlinked_when_no_account() {
        // Nothing linked is still a success, not a 500.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);
        let resp = unlink(State(app_state)).await.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["already"], "unlinked");
    }

    #[tokio::test]
    async fn sync_now_returns_json_body_when_no_account_linked() {
        // The error is JSON: the toast parses it, and a plain-text body
        // left it spinning.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let app_state = crate::test_support::build_test_app_state(db, None);

        let result = sync_now(
            State(app_state),
            Json(SyncNowForm {
                progress_id: Some("p_test_1".into()),
            }),
        )
        .await;
        let (status, body) = match result {
            Err(e) => e,
            Ok(_) => panic!("sync_now must reject when no account is linked"),
        };
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);

        let body_value = body.0.clone();
        assert_eq!(
            body_value.get("ok").and_then(|v| v.as_bool()),
            Some(false),
            "JSON body MUST carry ok:false so the toast finalizes; \
             previous plain-text body left the spinner stuck"
        );
        let err_text = body_value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_lowercase();
        assert!(
            err_text.contains("no external account"),
            "error string should call out the no-link state, got: {err_text}"
        );
    }
}
