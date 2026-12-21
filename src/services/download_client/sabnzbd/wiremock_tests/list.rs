//! `list_scoped`: queue and history merged, the category filter, state
//! mapping.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{new_fixture, new_with_category};
use crate::services::download_client::{DownloadClient, DownloadItemState};

#[tokio::test]
async fn list_scoped_merges_queue_and_history_filtered_by_category() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_q1",
                        "filename": "show-01.nzb",
                        "cat": "ryokan-test",
                        "status": "Downloading",
                        "percentage": "47",
                        "kbpersec": "2048",
                        "timeleft": "0:01:30",
                        "url": "https://x/q1.nzb",
                    },
                    {
                        "nzo_id": "SABnzbd_nzo_other",
                        "filename": "other-01.nzb",
                        "cat": "different",
                        "status": "Downloading",
                        "percentage": "12",
                        "kbpersec": "0",
                        "timeleft": "0:00:00",
                        "url": "https://x/other.nzb",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_h1",
                        "name": "show-02",
                        "category": "ryokan-test",
                        "status": "Completed",
                        "storage": "/mnt/sab/complete/show-02",
                        "bytes": 524288,
                        "url": "https://x/h1.nzb",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(
        items.len(),
        2,
        "expect one queue slot + one history slot in-category"
    );
    let q = items.iter().find(|i| i.hash == "SABnzbd_nzo_q1").unwrap();
    assert_eq!(q.name, "show-01.nzb");
    assert_eq!(q.state_kind, DownloadItemState::Downloading);
    assert!(
        (q.progress - 0.47).abs() < 0.001,
        "queue progress maps `percentage`/100, got {}",
        q.progress
    );
    assert_eq!(
        q.dlspeed,
        2048 * 1024,
        "kbpersec → bytes/sec conversion: 2048 * 1024 = {}",
        2048 * 1024
    );
    assert_eq!(q.eta, 90, "timeleft 0:01:30 = 90s");
    assert_eq!(
        q.content_path, "",
        "queue slots have no content_path until SAB unpacks (history)"
    );

    let h = items.iter().find(|i| i.hash == "SABnzbd_nzo_h1").unwrap();
    assert_eq!(h.state_kind, DownloadItemState::PausedComplete);
    assert!(
        h.state_kind.is_complete(),
        "Completed must satisfy is_complete() so post-processing imports"
    );
    assert_eq!(h.size, 524288);
    assert_eq!(
        h.content_path, "/mnt/sab/complete/show-02",
        "history `storage` populates content_path"
    );

    assert!(
        items.iter().all(|i| i.hash != "SABnzbd_nzo_other"),
        "foreign-category slot must be filtered out by list_scoped"
    );
}

#[tokio::test]
async fn list_scoped_returns_empty_when_no_matching_category() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": { "slots": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": { "slots": [] }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    assert!(items.is_empty());
}

#[tokio::test]
async fn list_scoped_unknown_history_status_counts_as_complete() {
    // SAB's own failures say `Failed`, so an unknown history status is
    // most likely a completion spelled differently.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": { "slots": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_broken",
                        "name": "broken-show",
                        "category": "ryokan-test",
                        "status": "Repair Failed",
                        "storage": "",
                        "bytes": 0,
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    let broken = items
        .iter()
        .find(|i| i.hash == "SABnzbd_nzo_broken")
        .unwrap();
    // Not Errored (blocklists and deletes), not CheckingDownload (never
    // starts the stall clock).
    assert_eq!(broken.state_kind, DownloadItemState::PausedComplete);
    assert!(broken.state_kind.is_complete());
}

#[tokio::test]
async fn list_scoped_paused_queue_item_maps_to_paused_state() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_paused",
                        "filename": "paused-show.nzb",
                        "cat": "ryokan-test",
                        "status": "Paused",
                        "percentage": "0",
                        "kbpersec": "0",
                        "timeleft": "0:00:00",
                        "url": "https://x/p.nzb",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": { "slots": [] }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    let paused = items
        .iter()
        .find(|i| i.hash == "SABnzbd_nzo_paused")
        .expect("paused queue item should land in result");
    assert_eq!(paused.state_kind, DownloadItemState::Paused);
}

#[tokio::test]
async fn list_scoped_completed_history_maps_to_paused_complete() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": { "slots": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_done",
                        "name": "completed-show",
                        "category": "ryokan-test",
                        "status": "Completed",
                        "storage": "/mnt/sab/complete/done",
                        "bytes": 1024,
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    let done = items.iter().find(|i| i.hash == "SABnzbd_nzo_done").unwrap();
    assert_eq!(done.state_kind, DownloadItemState::PausedComplete);
}

#[tokio::test]
async fn list_scoped_failed_history_maps_to_errored() {
    // `Failed` (SAB's unrar / par2 failures) is the only failed status.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": { "slots": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_failed",
                        "name": "failed-show",
                        "category": "ryokan-test",
                        "status": "Failed",
                        "storage": "",
                        "bytes": 0,
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    let failed = items
        .iter()
        .find(|i| i.hash == "SABnzbd_nzo_failed")
        .unwrap();
    assert_eq!(failed.state_kind, DownloadItemState::Errored);
}

/// SAB drops a `cat=` it has no category for and lists the slot with
/// `cat=""`. Filtering it out marked a downloading grab removed.
#[tokio::test]
async fn list_scoped_includes_slot_with_empty_cat_when_category_configured() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_uncategorized",
                        "filename": "show.nzb",
                        "cat": "",
                        "status": "Downloading",
                        "percentage": "10",
                        "kbpersec": "1024",
                        "timeleft": "0:05:00",
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"history": {"slots": []}})),
        )
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    assert!(
        items.iter().any(|i| i.hash == "SABnzbd_nzo_uncategorized"),
        "slot with empty cat must surface even when client has `ryokan-test` configured; \
         dropping it would let the reconcile loop mark the grab `removed` while SAB is \
         still downloading it"
    );
}

/// Neither Ryokan nor SAB normalizes the category's case.
#[tokio::test]
async fn list_scoped_matches_category_case_insensitively() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_caps",
                        "filename": "show.nzb",
                        "cat": "RYOKAN-TEST",
                        "status": "Downloading",
                        "percentage": "10",
                        "kbpersec": "0",
                        "timeleft": "0:00:00",
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"history": {"slots": []}})),
        )
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    assert!(
        items.iter().any(|i| i.hash == "SABnzbd_nzo_caps"),
        "case-insensitive category match expected; got {:?}",
        items.iter().map(|i| &i.hash).collect::<Vec<_>>()
    );
}

/// No category on the row lists every slot.
#[tokio::test]
async fn list_scoped_passes_through_all_when_category_empty() {
    let (server, client) = new_with_category("").await;

    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_a",
                        "filename": "a.nzb",
                        "cat": "anime",
                        "status": "Downloading",
                        "percentage": "0",
                        "kbpersec": "0",
                        "timeleft": "0:00:00",
                        "url": "",
                    },
                    {
                        "nzo_id": "SABnzbd_nzo_b",
                        "filename": "b.nzb",
                        "cat": "movies",
                        "status": "Downloading",
                        "percentage": "0",
                        "kbpersec": "0",
                        "timeleft": "0:00:00",
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"history": {"slots": []}})),
        )
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(
        items.len(),
        2,
        "empty configured category must pass through every SAB slot regardless of cat value; \
         got {:?}",
        items.iter().map(|i| &i.hash).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn list_scoped_returns_error_when_queue_endpoint_500s() {
    // An empty list here would read as every grab gone.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let result = client.list_scoped().await;
    assert!(
        result.is_err(),
        "queue 500 must surface as Err — silent empty-list would mask outages"
    );
}

#[tokio::test]
async fn list_scoped_never_reports_seeding_done_for_usenet() {
    // Usenet has nothing to seed; the job leaves SAB at import.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queue": { "slots": [] }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": {
                "slots": [
                    {
                        "nzo_id": "SABnzbd_nzo_done",
                        "name": "completed-show",
                        "category": "ryokan-test",
                        "status": "Completed",
                        "storage": "/mnt/sab/complete/done",
                        "bytes": 1024,
                        "url": "",
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");
    let done = items.iter().find(|i| i.hash == "SABnzbd_nzo_done").unwrap();
    assert_eq!(done.state_kind, DownloadItemState::PausedComplete);
    assert!(!done.seeding_done);
    assert_eq!(client.protocol(), "usenet");
}
