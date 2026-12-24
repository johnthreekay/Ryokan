//! `list_scoped`: queue and history merged, the category filter, state
//! mapping.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{new_fixture, new_with_category};
use crate::services::download_client::{DownloadClient, DownloadItemState, Unlisted};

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
    let all = client.list_all().await.expect("list_all");
    let ids: Vec<&str> = all.iter().map(|item| item.hash.as_str()).collect();
    assert_eq!(
        ids,
        ["SABnzbd_nzo_q1", "SABnzbd_nzo_other", "SABnzbd_nzo_h1"]
    );
    let other = client.held("SABnzbd_nzo_other").await.expect("answers");
    assert!(other.is_some(), "in another category it is still there");
    let gone = client.held("SABnzbd_nzo_gone").await.expect("answers");
    assert!(gone.is_none());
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
    // `Failed` is the only failed status.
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
                        "fail_message": "Unpacking failed, CRC error",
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

/// `mode=history` paged the way SABnzbd 5.2 pages it
/// (`api.py::_api_history_default`): newest first, `start` and `limit`,
/// `cat` as an exact comma-separated list, and with no `limit` its own
/// `history_limit` setting, 10 unless the user changed it.
struct SabHistory {
    /// `(nzo_id, category)`, newest first.
    jobs: Vec<(String, String)>,
}

impl wiremock::Respond for SabHistory {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let param = |key: &str| {
            request
                .url
                .query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        };
        let start: usize = param("start").and_then(|v| v.parse().ok()).unwrap_or(0);
        let limit = param("limit")
            .and_then(|v| v.parse().ok())
            .filter(|n: &usize| *n > 0)
            .unwrap_or(10);
        let cats: Option<Vec<String>> =
            param("cat").map(|v| v.split(',').map(|c| c.trim().to_string()).collect());
        let matching: Vec<&(String, String)> = self
            .jobs
            .iter()
            .filter(|(_, cat)| cats.as_ref().is_none_or(|cats| cats.contains(cat)))
            .collect();
        let slots: Vec<serde_json::Value> = matching
            .iter()
            .skip(start)
            .take(limit)
            .map(|(id, cat)| {
                serde_json::json!({
                    "nzo_id": id,
                    "name": format!("[Group] Show - {id} (1080p)"),
                    "category": cat,
                    "status": "Completed",
                    "storage": format!("/sab/complete/{cat}/[Group] Show - {id} (1080p)"),
                    "bytes": 1024,
                    "url": "",
                })
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": { "noofslots": matching.len(), "slots": slots }
        }))
    }
}

async fn mount_empty_queue(server: &wiremock::MockServer) {
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"queue": {"slots": []}})),
        )
        .mount(server)
        .await;
}

fn history_ids(items: &[crate::services::download_client::DownloadItem]) -> Vec<String> {
    let mut ids: Vec<String> = items.iter().map(|i| i.hash.clone()).collect();
    ids.sort();
    ids
}

/// More finished jobs than SAB's default page: every one of Ryokan's is
/// listed, or post-processing reads the older ones as removed by the user.
#[tokio::test]
async fn list_scoped_sees_every_history_job_past_sabs_default_page() {
    let (server, client) = new_fixture().await;
    mount_empty_queue(&server).await;
    let jobs: Vec<(String, String)> = (1..=12)
        .rev()
        .map(|n| (format!("job-{n:02}"), "ryokan-test".to_string()))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(SabHistory { jobs })
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");

    let expected: Vec<String> = (1..=12).map(|n| format!("job-{n:02}")).collect();
    assert_eq!(history_ids(&items), expected);
}

/// A SAB shared with other apps, its history longer than a page in
/// Ryokan's category alone: every job of the category is read across
/// pages, the newest uncategorized one is kept, and other apps' jobs past
/// the first page are not. An uncategorized one past it is not listed, so
/// it is elsewhere: a grab told that it is listed would wait for good.
#[tokio::test]
async fn list_scoped_pages_the_category_and_keeps_fresh_uncategorized_jobs() {
    let (server, client) = new_with_category("Ryokan-Test").await;
    mount_empty_queue(&server).await;
    let mut jobs: Vec<(String, String)> = vec![("fresh-nocat".to_string(), String::new())];
    for n in (1..=450).rev() {
        jobs.push((format!("own-{n:03}"), "ryokan-test".to_string()));
        jobs.push((format!("tv-{n:03}"), "tv".to_string()));
    }
    jobs.push(("old-nocat".to_string(), String::new()));
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(SabHistory { jobs })
        .mount(&server)
        .await;

    let items = client.list_scoped().await.expect("list_scoped");

    let ids = history_ids(&items);
    let own = ids.iter().filter(|id| id.starts_with("own-")).count();
    assert_eq!(own, 450, "every job of Ryokan's category");
    assert!(ids.contains(&"fresh-nocat".to_string()));
    assert!(!ids.iter().any(|id| id.starts_with("tv-")));
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "no job listed twice");

    assert!(!ids.contains(&"old-nocat".to_string()));
    let old = client.why_unlisted("old-nocat", 3600).await;
    assert!(matches!(old, Ok(Unlisted::Elsewhere(_))), "{old:?}");
    let fresh = client.why_unlisted("fresh-nocat", 3600).await;
    assert!(matches!(fresh, Ok(Unlisted::Listed)), "{fresh:?}");
}

/// The state `list_scoped` gives each of these history slots, in order.
async fn history_states(mut slots: serde_json::Value) -> Vec<DownloadItemState> {
    for (n, slot) in slots.as_array_mut().unwrap().iter_mut().enumerate() {
        slot["nzo_id"] = format!("job-{n}").into();
    }
    let (server, client) = new_fixture().await;
    mount_empty_queue(&server).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"history": {"slots": slots}})),
        )
        .mount(&server)
        .await;
    client
        .list_scoped()
        .await
        .expect("list_scoped")
        .into_iter()
        .map(|item| item.state_kind)
        .collect()
}

/// A failed job as SABnzbd 5.2.0 lists it.
fn failed_slot(fail_message: &str, stage_log: serde_json::Value) -> serde_json::Value {
    let name = "[ASW] Tsuihou sareta Tensei Juukishi wa Game Chishiki de Musou suru - 18 [1080p HEVC x265 10Bit][AAC]";
    serde_json::json!({
        "name": name,
        "category": "ryokan-test",
        "status": "Failed",
        "report": "",
        "fail_message": fail_message,
        "stage_log": stage_log,
        "path": format!("/downloads/incomplete/{name}"),
        "storage": format!("/downloads/complete/ryokan-test/_FAILED_{name}"),
        "bytes": 918_552_576,
        "url": "http://prowlarr:9696/1/download?apikey=k&link=x",
    })
}

/// SABnzbd had no room to unpack, or could not get at the completed
/// folder. The download is whole in its incomplete folder and Retry
/// finishes it, so it must not read as a failed one: `Errored` blocklists
/// the release and deletes that data.
#[tokio::test]
async fn list_scoped_a_full_disk_is_a_warning_not_a_failed_download() {
    // SABnzbd's own wordings (`newsunpack.py`, `par2repair.py`,
    // `postproc.py`), and what the system says in the ones that quote it.
    let messages = [
        "Unpacking failed, write error or disk is full?",
        "Unpacking failed, write error or disk is full? in the file 18.mkv",
        "Unpacking failed, disk full",
        "Repairing failed, Disk full",
        "Unpacking failed, [Errno 28] No space left on device",
        "Unpacking failed, [WinError 112] There is not enough space on the disk",
        // The job's own folder could not be made in the completed one.
        "Post-processing was aborted",
        "Failed to move files",
        // SABnzbd set to German, Russian, Chinese, Hebrew and French, with
        // what unrar added after its own words.
        "Entpacken fehlgeschlagen. Fehler beim Schreiben oder volle Festplatte? in the file 18.mkv",
        "Fehler beim Entpacken: Festplatte voll",
        "Reparatur fehlgeschlagen. Festplatte voll",
        "Nachbearbeitung wurde abgebrochen",
        "Dateien verschieben fehlgeschlagen",
        "Не удалось распаковать: ошибка записи или на диске нет места?",
        "Не удалось исправить: Disk full",
        "解压失败，写入出错或磁盘已满?",
        "后处理已中止",
        "移动文件失败",
        "פריקה נכשלה, שגיאת כתיבה או דיסק מלא?",
        "Échec de l'extraction, erreur d'écriture ou espace disque insuffisant ?",
        // German Windows.
        "Entpacken fehlgeschlagen. [WinError 112] Es steht nicht genug Speicherplatz auf dem Datenträger zur Verfügung",
    ];
    let slots: Vec<serde_json::Value> = messages
        .iter()
        .map(|m| failed_slot(m, serde_json::json!([])))
        .collect();
    for (state, message) in history_states(slots.into()).await.iter().zip(messages) {
        assert_eq!(*state, DownloadItemState::Warning, "{message}");
    }
}

/// A post that is a plain `.mkv` has nothing to unpack. When SABnzbd can't
/// move it to the completed folder it fails the job with no message; only
/// the stage log says why, in SABnzbd's own language.
#[tokio::test]
async fn list_scoped_a_failed_move_to_the_completed_folder_is_a_warning() {
    let slot = |action: &str| {
        let from = "/downloads/incomplete/[ASW] Tsuihou sareta Tensei Juukishi wa Game Chishiki de Musou suru - 18 [1080p HEVC x265 10Bit][AAC]/18.mkv";
        let to = "/downloads/complete/ryokan-test/_UNPACK_18/18.mkv";
        failed_slot(
            "",
            serde_json::json!([
                {"name": "Download", "actions": ["Downloaded in 8 seconds at an average of 105 MB/s"]},
                {"name": "Unpack", "actions": [action.replace("{from}", from).replace("{to}", to)]},
            ]),
        )
    };
    let states = history_states(serde_json::json!([
        slot("Failed moving {from} to {to}"),
        slot("Verschieben von {from} nach {to} fehlgeschlagen"),
    ]))
    .await;
    assert_eq!(states, [DownloadItemState::Warning; 2]);
}

/// SABnzbd fetches the NZB itself, and gives up on an indexer at its daily
/// grab limit. Nothing was downloaded, so nothing says the release is bad.
#[tokio::test]
async fn list_scoped_a_job_that_never_got_its_nzb_is_not_a_failed_download() {
    let slot = |report: &str, message: &str| {
        let link = "http://prowlarr:9696/3/download?apikey=k&link=x";
        serde_json::json!({
            "name": link,
            "category": "ryokan-test",
            "status": "Failed",
            "report": report,
            "fail_message": message,
            "stage_log": [],
            "path": "",
            "storage": "",
            "bytes": 0,
            "url": link,
        })
    };
    let states = history_states(serde_json::json!([
        slot("future", "URL Fetching failed; Maximum retries"),
        slot("future", "URL Fetching failed; Empty NZB file 18.nzb"),
        // Another interface language.
        slot(
            "future",
            "Abrufen der URL fehlgeschlagen; Maximale Wiederholungen"
        ),
        slot("future", "URL 装取失败; 最多重试次数"),
        // SABnzbd has yet to file the job, which takes it a moment.
        slot("", "URL Fetching failed; Maximum retries"),
    ]))
    .await;
    assert_eq!(states[..4], [DownloadItemState::NotFetched; 4]);
    assert_eq!(states[4], DownloadItemState::Warning);
}

/// What SABnzbd says against the release itself still fails the download, in
/// whatever language it says it.
#[tokio::test]
async fn list_scoped_a_bad_release_is_still_errored() {
    let messages = [
        "Download failed - Not on your server(s) - https://sabnzbd.org/not-complete",
        "Aborted, cannot be completed - https://sabnzbd.org/not-complete",
        "Repair failed, not enough repair blocks (12 short)",
        "Unpacking failed, archive requires a password",
        "Unpacking failed, unable to find 18.part07.rar",
        "Unpacking failed, CRC error",
        "Download fehlgeschlagen - Nicht auf deinem/n Server/n vorhanden - https://sabnzbd.org/not-complete",
        "Reparatur fehlgeschlagen. Nicht genug Reparatur-Blöcke vorhanden (12 zu wenig)",
        "Entpacken fehlgeschlagen. Archiv benötigt ein Passwort.",
        "Entpacken fehlgeschlagen. Konnte 18.part07.rar nicht finden.",
        "Не удалось распаковать: ошибка CRC",
        "下载失败 - 不在该服务器上 - https://sabnzbd.org/not-complete",
        "修复失败，修复块不足 (缺 12 块)",
        "解压失败，压缩文件需要密码",
        "תיקון נכשל, אין מספיק גושי תיקון (12 קצר)",
    ];
    let slots: Vec<serde_json::Value> = messages
        .iter()
        .map(|m| failed_slot(m, serde_json::json!([])))
        .collect();
    for (state, message) in history_states(slots.into()).await.iter().zip(messages) {
        assert_eq!(*state, DownloadItemState::Errored, "{message}");
    }
}

/// A failure that doesn't say whose fault it is deletes nothing. A full disk
/// reads like the first three with an older 7-Zip or par2, or without a
/// message at all.
#[tokio::test]
async fn list_scoped_a_failure_nobody_is_blamed_for_waits() {
    let states = history_states(serde_json::json!([
        failed_slot("Unpacking failed, see logfile", serde_json::json!([])),
        failed_slot("Entpacken fehlgeschlagen. Beachten Sie die Protokolldatei", serde_json::json!([])),
        failed_slot("Repairing failed, Repair Failed.", serde_json::json!([])),
        failed_slot("", serde_json::json!([{"name": "Unpack", "actions": ["[18] Unpacked 1 files/folders in 2 seconds"]}])),
        failed_slot("", serde_json::Value::Null),
        // A language or a wording this Ryokan has never seen.
        failed_slot("Purkaminen epäonnistui, levy on täynnä", serde_json::json!([])),
    ]))
    .await;
    assert_eq!(states, [DownloadItemState::Warning; 6]);
}
