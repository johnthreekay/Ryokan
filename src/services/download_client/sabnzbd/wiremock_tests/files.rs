//! `get_files` with SABnzbd 5.2's answer for a queued job: every number is
//! text, and the par2 comes first.

use wiremock::matchers::query_param;
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::{DownloadClient, DownloadFile};

async fn get_files(answer: ResponseTemplate) -> Result<Vec<DownloadFile>, String> {
    let (server, client) = new_fixture().await;
    Mock::given(query_param("mode", "get_files"))
        .respond_with(answer)
        .mount(&server)
        .await;
    client.get_files("81444f9d").await
}

#[tokio::test]
async fn a_queued_jobs_files_are_read() {
    let files = get_files(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "files": [
            {
                "filename": "[Group] Show Title - 13 [1080p].par2", "mbleft": "0.00",
                "mb": "0.05", "bytes": "47389.00", "age": "1h",
                "nzf_id": "SABnzbd_nzf_dikxs4r1", "status": "finished",
            },
            {
                "filename": "[Group] Show Title - 13 [1080p].mkv", "mbleft": "350.00",
                "mb": "1400.00", "bytes": "1468006400.00", "age": "1h",
                "nzf_id": "SABnzbd_nzf_x1", "status": "active",
            },
            {"filename": "[Group] Show Title - 14 [1080p].mkv", "mbleft": 10, "mb": 10.0},
        ]
    })))
    .await
    .unwrap();

    let read: Vec<(&str, f64)> = files
        .iter()
        .map(|f| (f.name.as_str(), f.progress))
        .collect();
    assert_eq!(
        read,
        vec![
            ("[Group] Show Title - 13 [1080p].par2", 1.0),
            ("[Group] Show Title - 13 [1080p].mkv", 0.75),
            ("[Group] Show Title - 14 [1080p].mkv", 0.0),
        ]
    );
    assert_eq!(files[1].size, 1400 * 1024 * 1024);
}

/// An empty list says "not ready yet", so an answer that can't be read must
/// not look like one.
#[tokio::test]
async fn an_answer_that_cannot_be_read_is_an_error() {
    let empty = ResponseTemplate::new(200).set_body_json(serde_json::json!({"files": []}));
    assert!(get_files(empty).await.unwrap().is_empty());
    let odd = serde_json::json!({"files": [{"filename": "a.mkv", "mb": "lots"}]});
    for unreadable in [
        ResponseTemplate::new(200).set_body_json(odd),
        ResponseTemplate::new(200).set_body_string("<html>login</html>"),
    ] {
        let err = get_files(unreadable).await.unwrap_err();
        assert!(err.contains("get_files parse failed"), "{err}");
    }
}
