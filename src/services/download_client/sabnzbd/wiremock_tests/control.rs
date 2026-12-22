//! `pause` / `resume` / `delete`. Delete asks the queue first: in SAB 5.0.1
//! `_api_queue_delete` answers `false` for an unknown id, while
//! `_api_history_delete` answers `true` for any id, so history first would
//! "succeed" on an in-flight job and leave it downloading.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::DownloadClient;

#[tokio::test]
async fn pause_sends_queue_pause_with_nzo_id() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "pause"))
        .and(query_param("value", "SABnzbd_nzo_xyz"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;

    client.pause("SABnzbd_nzo_xyz").await.expect("pause");
}

#[tokio::test]
async fn resume_sends_queue_resume_with_nzo_id() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "resume"))
        .and(query_param("value", "SABnzbd_nzo_xyz"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;

    client.resume("SABnzbd_nzo_xyz").await.expect("resume");
}

#[tokio::test]
async fn delete_tries_queue_first_for_in_flight_cancel() {
    // History must not be asked: its `true` means nothing. Ok alone
    // proves nothing; the `.expect(0)` on history is the check.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "delete"))
        .and(query_param("del_files", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;
    let history_mock = Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .expect(0);
    server.register(history_mock).await;

    client
        .delete("SABnzbd_nzo_pending", true)
        .await
        .expect("delete must succeed via queue when the nzo_id is in flight");
    server.verify().await;
}

#[tokio::test]
async fn delete_falls_through_to_history_when_queue_does_not_have_the_nzo_id() {
    // Finished: only history holds it.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": false,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .and(query_param("name", "delete"))
        .and(query_param("del_files", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;

    client
        .delete("SABnzbd_nzo_done", true)
        .await
        .expect("delete must succeed via history when queue reports the nzo_id absent");
}

#[tokio::test]
async fn delete_does_not_short_circuit_on_history_phantom_success() {
    // Both answer `status:true`, as live SAB does; only the queue may be
    // asked.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;
    let history_mock = Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .expect(0);
    server.register(history_mock).await;

    client
        .delete("SABnzbd_nzo_done", true)
        .await
        .expect("delete must succeed via queue without touching history's phantom-success");
    server.verify().await;
}

#[tokio::test]
async fn delete_surfaces_error_when_both_queue_and_history_fail() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": false,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": false,
            "error": "no such nzo_id",
        })))
        .mount(&server)
        .await;

    let result = client.delete("SABnzbd_nzo_missing", false).await;
    assert!(
        result.is_err(),
        "both-fail delete must surface as Err so callers don't think they succeeded"
    );
}

#[tokio::test]
async fn delete_with_delete_files_true_passes_del_files_one_to_sab() {
    // `del_files=1` removes a failed job's incomplete folder. A finished
    // job's output stays either way (`client_cleanup::delete_with_files`).
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .and(query_param("name", "delete"))
        .and(query_param("del_files", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "delete"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": false,
        })))
        .mount(&server)
        .await;

    client
        .delete("SABnzbd_nzo_done", true)
        .await
        .expect("history-fallback delete with del_files=1 must succeed");
}

#[tokio::test]
async fn pause_surfaces_error_when_sab_returns_status_false() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "pause"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": false,
            "error": "nzo_id not in queue",
        })))
        .mount(&server)
        .await;

    let result = client.pause("SABnzbd_nzo_phantom").await;
    assert!(
        result.is_err(),
        "status:false on pause must surface as Err so the caller knows the op didn't take"
    );
}

#[tokio::test]
async fn resume_surfaces_error_when_sab_returns_status_false() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "resume"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": false,
        })))
        .mount(&server)
        .await;

    let result = client.resume("SABnzbd_nzo_phantom").await;
    assert!(result.is_err());
}

#[tokio::test]
async fn pause_propagates_http_error_when_server_500s() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("name", "pause"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let result = client.pause("SABnzbd_nzo_anything").await;
    assert!(result.is_err());
}
