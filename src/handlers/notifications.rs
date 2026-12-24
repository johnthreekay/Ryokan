//! The notification Send test endpoint. It answers with the receiver's
//! status and truncated body, so a setup can be debugged from Settings.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;

use crate::AppState;
use crate::services::notifications::{
    NotificationEvent, TestSendResult, discord, kodi, script, store, webhook,
};

/// What the Send test button gets back: what a receiver answered, or
/// how a script's test run ended.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum TestOutcome {
    Receiver(TestSendResult),
    Script(ScriptTestResult),
}

/// A custom script's test run: its exit code and the end of what
/// it wrote (stderr when there was any, else stdout).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct ScriptTestResult {
    pub exit_code: i32,
    pub output: String,
}

/// How much of a script's output the page gets back.
const SCRIPT_TEST_OUTPUT_CHARS: usize = 500;

/// `POST /api/notifications/{id}/test`: send a synthetic `Health` test
/// event to this provider only, bypassing the per-event matrix (Health is
/// off by default). A custom script is run once with
/// `ryokan_eventtype=Test`, as Sonarr tests its own, and answers
/// `{"exit_code", "output"}`. A Kodi box is asked for its version.
///
/// - 200 + `{"status", "body"}` when the request reached the receiver,
///   whatever status it answered.
/// - 404 when the provider is not in the cache (disabled, or deleted
///   from another tab).
/// - 502 when the send fails; 500 for a stored config that does not
///   parse.
#[utoipa::path(
    post,
    path = "/api/notifications/{id}/test",
    tag = "System",
    summary = "Send a test notification",
    description = "Sends a synthetic health event to one notification provider, bypassing the per-event matrix. The status field reports what the receiver returned.",
    params(("id" = i64, Path, description = "Notification provider id")),
    responses(
        (status = 200, description = "Request reached the receiver, or the script ran", body = TestOutcome),
        (status = 403, description = "Custom scripts are turned off"),
        (status = 404, description = "Provider not found or disabled"),
        (status = 422, description = "The script path is refused"),
        (status = 502, description = "Receiver unreachable or timed out"),
        (status = 504, description = "The script ran past the test's time limit"),
    ),
)]
pub async fn test_provider(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<TestOutcome>, (StatusCode, Json<serde_json::Value>)> {
    // A script row is never in the cache while scripts are turned off,
    // and "disabled or recently deleted?" would be the wrong hint.
    if !script::enabled()
        && let Ok(Some(row)) = store::get_provider(&state.db, id).await
        && row.kind == "script"
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": script::disabled_message()})),
        ));
    }

    // The cache is what the dispatcher uses, so a provider missing from
    // it is a 404 (disabled, or just deleted).
    let providers = state.notification_providers.read().await.clone();
    let cached = providers
        .iter()
        .find(|p| p.id() == id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": format!("notification provider #{id} not found in cache (disabled or recently deleted?)"),
                })),
            )
        })?;

    // The trait's `send` throws away the receiver's status and body, so
    // the test re-loads the row and builds a one-shot typed provider.
    let row = match store::get_provider(&state.db, id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": format!("notification provider #{id} not found"),
                })),
            ));
        }
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB read failed: {e}")})),
            ));
        }
    };

    let event = NotificationEvent::Health {
        kind: "test".into(),
        message: "Test notification from Ryokan".into(),
    };

    match cached.kind() {
        "webhook" => {
            let p = webhook::WebhookProvider::from_row(row.id, row.name, &row.config_json)
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": format!("invalid webhook config: {e}"),
                        })),
                    )
                })?;
            webhook::send_test(&p, &event)
                .await
                .map(|r| Json(TestOutcome::Receiver(r)))
                .map_err(|e| {
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({"error": e})),
                    )
                })
        }
        "discord" => {
            let p = discord::DiscordProvider::from_row(
                row.id,
                row.name,
                &row.config_json,
                state.db.clone(),
            )
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("invalid discord config: {e}"),
                    })),
                )
            })?;
            discord::send_test(&p, &event)
                .await
                .map(|r| Json(TestOutcome::Receiver(r)))
                .map_err(|e| {
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({"error": e})),
                    )
                })
        }
        kodi::KIND => kodi::send_test(&row.config_json)
            .await
            .map(|r| Json(TestOutcome::Receiver(r)))
            .map_err(|e| {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"error": e})),
                )
            }),
        "script" => {
            let config: script::ScriptConfig =
                serde_json::from_str(&row.config_json).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": format!("invalid script config: {e}"),
                        })),
                    )
                })?;
            script_test_outcome(script::run_test(&state.db, &config).await).map(Json)
        }
        other => Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "error": format!("test endpoint not yet wired for provider kind {other:?}"),
            })),
        )),
    }
}

/// A test run's result as the endpoint's answer. A run that could not
/// start is the path being refused (or gone), which is the user's to
/// fix: 422. One stopped at the limit is 504.
fn script_test_outcome(
    run: Result<script::ScriptOutput, String>,
) -> Result<TestOutcome, (StatusCode, Json<serde_json::Value>)> {
    let output = run.map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error": e})),
        )
    })?;
    let said = script::tail(output.said(), SCRIPT_TEST_OUTPUT_CHARS);
    if output.timed_out {
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({
                "error": format!(
                    "The script was still running after {} seconds and was stopped. A test run gets no file to work on, so it should finish quickly.",
                    script::TEST_TIMEOUT.as_secs()
                ),
            })),
        ));
    }
    match output.exit_code {
        Some(exit_code) => Ok(TestOutcome::Script(ScriptTestResult {
            exit_code,
            output: said,
        })),
        None => Err((
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": "The script was ended by a signal before it finished.",
            })),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn output(exit_code: Option<i32>, timed_out: bool, stderr: &str) -> script::ScriptOutput {
        script::ScriptOutput {
            exit_code,
            timed_out,
            interrupted: false,
            elapsed: Duration::from_millis(5),
            stdout: "from stdout".into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn a_script_test_reports_the_exit_code_and_what_it_wrote() {
        let ok = script_test_outcome(Ok(output(Some(0), false, ""))).unwrap();
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            serde_json::json!({"exit_code": 0, "output": "from stdout"})
        );
        // A non-zero exit is still an answer; the page says it failed.
        let failed = script_test_outcome(Ok(output(Some(2), false, "no such codec"))).unwrap();
        assert_eq!(
            serde_json::to_value(&failed).unwrap(),
            serde_json::json!({"exit_code": 2, "output": "no such codec"})
        );
    }

    #[tokio::test]
    async fn a_kodi_answers_its_test_with_its_version() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        let version = serde_json::json!({
            "id": 1, "jsonrpc": "2.0",
            "result": {"version": {"major": 13, "minor": 5, "patch": 0}},
        });
        Mock::given(matchers::path("/jsonrpc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(version))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let db = crate::test_support::in_memory_pool().await;
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) \
             VALUES (1, 'tv', 'kodi', 1, ?)",
        )
        .bind(format!(
            r#"{{"host":"127.0.0.1","port":{}}}"#,
            server.address().port()
        ))
        .execute(&db)
        .await
        .unwrap();
        let state = crate::test_support::build_test_app_state(db, None);
        crate::services::notifications::rebuild_notification_providers_cache(
            &state.notification_providers,
            &state.db,
        )
        .await;
        let answer = test_provider(State(state.clone()), Path(1)).await.unwrap();
        assert_eq!(
            serde_json::to_value(&answer.0).unwrap(),
            serde_json::json!({"status": 200, "body": "JSON-RPC 13.5.0"})
        );
        let (status, error) = test_provider(State(state), Path(1)).await.unwrap_err();
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(error.0["error"].as_str().unwrap().contains("URL base"));
    }

    #[test]
    fn a_receivers_answer_keeps_its_shape() {
        let outcome = TestOutcome::Receiver(TestSendResult {
            status: 204,
            body: String::new(),
        });
        assert_eq!(
            serde_json::to_value(&outcome).unwrap(),
            serde_json::json!({"status": 204, "body": ""})
        );
    }

    #[test]
    fn a_script_that_never_started_or_never_finished_is_an_error() {
        let (status, body) = script_test_outcome(Err("/x.sh is not a file".into())).unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body.0["error"], "/x.sh is not a file");

        let (status, body) = script_test_outcome(Ok(output(None, true, ""))).unwrap_err();
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(body.0["error"].as_str().unwrap().contains("30 seconds"));

        let (status, _) = script_test_outcome(Ok(output(None, false, ""))).unwrap_err();
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }
}
