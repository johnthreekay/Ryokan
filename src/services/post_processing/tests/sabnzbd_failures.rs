//! What a pass does with the jobs SABnzbd files as failed when nothing is
//! wrong with the release: no room to finish one, or no NZB from the
//! indexer. The real `SabClient` against a scripted SABnzbd.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::landed;
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, state_and_reason};
use crate::models::grabbed_torrents;
use crate::services::download_client::{DownloadClient, DownloadItem, sabnzbd::SabClient};
use crate::services::post_processing::{self, retried};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

pub(super) const RELEASE: &str = "[Group] Show Title - 05 (1080p)";
pub(super) const JOB: &str = "8961b021-0358-40cd-b4a7-3ba5fd41d23e";
const RETRIED_JOB: &str = "1f0b7c52-6c1e-4b8e-9d3a-0a5f8e2c4d10";
/// The same release as SABnzbd names it when the indexer serves the NZB
/// with a percent-escaped `filename=`.
const ESCAPED: &str = "%5BGroup%5D Show Title - 05 %281080p%29";

/// SABnzbd's queue and history, and the ids it was told to delete.
#[derive(Clone, Default)]
pub(super) struct Sab(Arc<Mutex<SabState>>);

#[derive(Default)]
struct SabState {
    queue: Vec<Value>,
    history: Vec<Value>,
    deleted: Vec<String>,
    /// `mode=get_config`, by section.
    config: Value,
    /// `mode=get_files`, whatever the job.
    files: Vec<Value>,
}

impl Sab {
    pub(super) fn set(&self, queue: Vec<Value>, history: Vec<Value>) {
        let mut sab = self.0.lock().unwrap();
        (sab.queue, sab.history) = (queue, history);
    }

    pub(super) fn configure(&self, config: Value) {
        self.0.lock().unwrap().config = config;
    }

    pub(super) fn list_files(&self, files: Vec<Value>) {
        self.0.lock().unwrap().files = files;
    }

    pub(super) fn deleted(&self) -> Vec<String> {
        self.0.lock().unwrap().deleted.clone()
    }
}

impl Respond for Sab {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let param = |key: &str| {
            let mut pairs = request.url.query_pairs();
            pairs.find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
        };
        let mut sab = self.0.lock().unwrap();
        let mode = param("mode").unwrap_or_default();
        let body = if param("name").as_deref() == Some("delete") {
            // The queue says no to an id it doesn't hold.
            if mode == "history" {
                sab.deleted.push(param("value").unwrap());
            }
            json!({"status": mode == "history"})
        } else {
            match mode.as_str() {
                "queue" => json!({"queue": {"slots": sab.queue}}),
                "history" => json!({"history": {"slots": sab.history}}),
                "version" => json!({"version": "5.2.0"}),
                "get_cats" => json!({"categories": ["*", "anime"]}),
                "get_config" => {
                    let section = param("section").unwrap_or_default();
                    let config = match sab.config.get(&section) {
                        Some(value) => json!({section: value}),
                        None => json!({}),
                    };
                    json!({"config": config})
                }
                _ => json!({"files": sab.files}),
            }
        };
        ResponseTemplate::new(200).set_body_json(body)
    }
}

/// A grab of episode 5 sent to `sab` an hour ago as [`JOB`].
pub(super) async fn grab_in(sab: &Sab) -> (ImportFixture, MockServer) {
    let fx = seed_import_fixture(JOB, RELEASE, &[5], false, &[]).await;
    fx.seed_grab_tags(RELEASE, &[5]).await;
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour')")
        .execute(&fx.db)
        .await
        .unwrap();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(sab.clone())
        .mount(&server)
        .await;
    let client = Arc::new(SabClient::new(&server.uri(), "", "key", "anime"));
    install_pool(
        &fx.state,
        vec![(1, client as Arc<dyn DownloadClient>, true)],
    )
    .await;
    (fx, server)
}

/// Whether the release is kept out when the indexer lists the post again.
async fn blocklisted(fx: &ImportFixture) -> bool {
    let post = grabbed_torrents::UsenetPost::default();
    grabbed_torrents::is_blocklisted_release(&fx.db, fx.series_id, "", RELEASE, Some(&post)).await
}

/// The completed folder's disk is full: SABnzbd fails the job with its
/// download whole in the incomplete folder, and Retry finishes it under a
/// new id and the name it had. The pass leaves job and release alone,
/// keeps up with the retry, and imports what it finishes.
#[tokio::test]
async fn a_job_sabnzbd_had_no_room_to_finish_is_imported_once_retried() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for name in [RELEASE, ESCAPED, "show.title.e05.repost"] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let incomplete = format!("/incomplete/{name}");
        sab.set(
            vec![],
            vec![json!({
                "nzo_id": JOB, "name": name, "category": "anime", "status": "Failed",
                "report": "", "fail_message": "", "path": incomplete, "storage": "/complete/anime",
                "bytes": 13, "url": "http://indexer/5",
                "stage_log": [{"name": "Unpack", "actions": [
                    format!("Failed moving {incomplete}/5.mkv to /complete/anime/{name}/5.mkv")
                ]}],
            })],
        );

        post_processing::run_once(&fx.state).await;

        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "pending",
            "{name}"
        );
        assert_eq!(sab.deleted(), Vec::<String>::new());
        let blocked = blocklisted(&fx).await;
        assert!(!blocked);

        // Retried, and still downloading its last bit.
        sab.set(
            vec![json!({
                "nzo_id": RETRIED_JOB, "filename": name, "cat": "anime",
                "status": "Downloading", "percentage": "99", "timeleft": "0:00:01",
            })],
            vec![],
        );
        for _ in 0..2 {
            post_processing::run_once(&fx.state).await;
            assert_eq!(
                state_and_reason(&fx.db, fx.grab_id).await.0,
                "pending",
                "{name}"
            );
        }

        let done = fx.source_dir.join(name);
        std::fs::create_dir_all(&done).unwrap();
        std::fs::write(done.join(format!("{RELEASE}.mkv")), b"video content").unwrap();
        sab.set(
            vec![],
            vec![json!({
                "nzo_id": RETRIED_JOB, "name": name, "category": "anime", "status": "Completed",
                "storage": done.to_string_lossy(), "bytes": 13, "url": "http://indexer/5",
            })],
        );
        post_processing::run_once(&fx.state).await;

        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{name}"
        );
        assert_eq!(landed(&fx).len(), 1);
        assert_eq!(fx.tag_states().await, vec![(5, "completed".to_string())]);
    }
}

/// The grab, the blocklist and SABnzbd after a pass over a job that failed
/// with `message`: (the grab's state, blocklisted, the jobs deleted).
async fn after_a_failure(message: &str) -> (String, bool, Vec<String>) {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let incomplete = format!("/incomplete/{RELEASE}");
    sab.set(
        vec![],
        vec![json!({
            "nzo_id": JOB, "name": RELEASE, "category": "anime", "status": "Failed",
            "report": "", "fail_message": message, "path": incomplete,
            "storage": incomplete, "bytes": 13, "url": "http://indexer/5",
            "stage_log": [{"name": "Download", "actions": ["Downloaded in 8 seconds"]}],
        })],
    );

    post_processing::run_once(&fx.state).await;

    let state = state_and_reason(&fx.db, fx.grab_id).await.0;
    let blocked = blocklisted(&fx).await;
    (state, blocked, sab.deleted())
}

/// No room to unpack, no room for the job's own folder, or no right to make
/// it: the download is whole in the incomplete folder. SABnzbd says so in
/// its own language, here English, German and Chinese.
#[tokio::test]
async fn a_job_sabnzbd_could_not_finish_is_not_a_failed_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for message in [
        "Post-processing was aborted",
        "Entpacken fehlgeschlagen. Fehler beim Schreiben oder volle Festplatte?",
        "Nachbearbeitung wurde abgebrochen",
        "解压失败，写入出错或磁盘已满?",
        "移动文件失败",
    ] {
        assert_eq!(
            after_a_failure(message).await,
            ("pending".to_string(), false, vec![]),
            "{message}"
        );
    }
}

/// A release that is missing parts or locked is replaced in every language.
#[tokio::test]
async fn a_bad_release_is_blocklisted_whatever_language_sabnzbd_speaks() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for message in [
        "Download fehlgeschlagen - Nicht auf deinem/n Server/n vorhanden - https://sabnzbd.org/not-complete",
        "Reparatur fehlgeschlagen. Nicht genug Reparatur-Blöcke vorhanden (12 zu wenig)",
        "解压失败，压缩文件需要密码",
    ] {
        assert_eq!(
            after_a_failure(message).await,
            ("failed".to_string(), true, vec![JOB.to_string()]),
            "{message}"
        );
    }
}

/// The indexer's daily grab limit is reached, so SABnzbd never gets the
/// NZB and files the job under its link. The grab ends and the episode is
/// wanted again, but nobody has tried the release: it is not blocklisted.
#[tokio::test]
async fn a_job_that_never_got_its_nzb_blocklists_nothing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let link = "http://prowlarr:9696/3/download?apikey=k&link=x";
    sab.set(
        vec![],
        vec![json!({
            "nzo_id": JOB, "name": link, "category": "anime", "status": "Failed",
            "report": "future", "fail_message": "URL Fetching failed; Maximum retries",
            "path": "", "storage": "", "bytes": 0, "url": link, "stage_log": [],
        })],
    );

    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("removed", grabbed_torrents::NOT_FETCHED)
    );
    let blocked = blocklisted(&fx).await;
    assert!(!blocked);
    assert_eq!(fx.tag_states().await, vec![(5, "failed".to_string())]);
    assert_eq!(sab.deleted(), [JOB], "the job is of no more use");
    // An indexer that refuses everything must not be asked without end.
    let failures = grabbed_torrents::count_recent_failed(&fx.db, fx.series_id, 24).await;
    assert_eq!(failures.unwrap(), 1);
}

/// A listed job is the grab's own run again only when nothing else can be
/// meant.
#[tokio::test]
async fn only_an_unmistakable_job_is_followed() {
    let hash = "a".repeat(40);
    let dotted = "Group.Show.Title.05.1080p";
    let other_episode = "[Group] Show Title - 06 (1080p)";
    // What SABnzbd called the grab's job when it was listed, and a name an
    // indexer gives every NZB.
    let (own, shared) = ("a1b2c3.repost", "download");
    type Jobs<'a> = &'a [(&'a str, &'a str)];
    // (the grab's id, its age in seconds, its job's name, the jobs listed,
    // followed)
    let cases: [(&str, i64, &str, Jobs, bool); 13] = [
        (JOB, 3600, own, &[(RETRIED_JOB, own)], true),
        (JOB, 3600, own, &[(RETRIED_JOB, "A1B2C3.repost")], false),
        (JOB, 3600, own, &[("one", own), ("two", own)], false),
        (JOB, 3600, own, &[("ended", own)], false),
        (JOB, 3600, shared, &[(RETRIED_JOB, shared)], false),
        // Never listed before its Retry.
        (JOB, 3600, "", &[(RETRIED_JOB, RELEASE)], true),
        (JOB, 3600, "", &[(RETRIED_JOB, dotted)], true),
        (JOB, 3600, "", &[(RETRIED_JOB, ESCAPED)], true),
        (JOB, 3600, "", &[(RETRIED_JOB, other_episode)], false),
        (JOB, 3600, "", &[("one", RELEASE), ("two", RELEASE)], false),
        // The job of an earlier grab of the release, kept in the history.
        (JOB, 3600, "", &[("ended", RELEASE)], false),
        // Just sent, and not listed yet.
        (JOB, 5, "", &[(RETRIED_JOB, RELEASE)], false),
        // A torrent never changes its hash.
        (&hash, 3600, "", &[(RETRIED_JOB, RELEASE)], false),
    ];
    for (id, age, job_name, jobs, followed) in cases {
        let fx = seed_import_fixture(id, RELEASE, &[5], false, &[]).await;
        let ended =
            grabbed_torrents::record_grab(&fx.db, "ended", RELEASE, fx.series_id, &[5], false)
                .await
                .unwrap()
                .unwrap();
        grabbed_torrents::end_pending(&fx.db, ended, grabbed_torrents::End::Removed)
            .await
            .unwrap();
        let other = grabbed_torrents::record_grab(
            &fx.db,
            "other",
            other_episode,
            fx.series_id,
            &[6],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        for (grab_id, name) in [(fx.grab_id, job_name), (ended, own), (other, shared)] {
            grabbed_torrents::set_client_name(&fx.db, grab_id, name)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', ?)")
            .bind(format!("-{age} seconds"))
            .execute(&fx.db)
            .await
            .unwrap();
        let grab = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
            .await
            .unwrap()
            .unwrap();
        let listed: Vec<DownloadItem> = jobs
            .iter()
            .map(|(id, name)| DownloadItem {
                name: name.to_string(),
                ..super::import_guards::seeding(id, &fx.source_dir)
            })
            .collect();

        assert_eq!(
            retried::follow(&fx.db, &grab, &listed).await,
            followed,
            "{id} {age} {job_name:?} {jobs:?}"
        );

        let now = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(now.hash, if followed { RETRIED_JOB } else { id });
    }
}

/// Until its NZB is in, SABnzbd lists a job by the indexer's link.
#[tokio::test]
async fn the_link_of_a_job_is_not_kept_as_its_name() {
    let fx = seed_import_fixture(JOB, RELEASE, &[5], false, &[]).await;
    let grab = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
        .await
        .unwrap()
        .unwrap();
    let kept_after = async |name: &str| {
        let item = DownloadItem {
            name: name.to_string(),
            ..super::import_guards::seeding(JOB, &fx.source_dir)
        };
        retried::remember(&fx.db, &grab, &item).await;
        grabbed_torrents::client_name(&fx.db, fx.grab_id)
            .await
            .unwrap()
    };

    let fetching = "Trying to fetch NZB from http://prowlarr:9696/3/download?apikey=k&link=x";
    assert_eq!(kept_after(fetching).await, None);
    assert_eq!(kept_after(ESCAPED).await.as_deref(), Some(ESCAPED));
}
