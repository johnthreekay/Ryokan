//! #330 — The release group filter inside the RSS sync loop
//! (`services::rss::sync_once`), driven through a real direct feed as
//! `rss_sync_blocklist_e2e.rs` drives the blocklist. Four items for four
//! episodes of one series, one per group (`Group`, `Other`, `EMBER`, and
//! one that names no group), so every outcome of
//! `group_filter::GroupFilter::check` shows in the decisions.

use async_trait::async_trait;
use ryokan::models::config::Config;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::rss;
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use ryokan::services::rss::sync_once;
use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `sync_once` takes the process-wide `RSS_SYNC_LOCK` with `try_lock`;
/// tests sharing a process (plain `cargo test`) hold this while they sync.
static SYNC_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const FROM_GROUP: &str = "[Group] Group Filter Feed Show - 01 (1080p) [WEB].mkv";
const FROM_OTHER: &str = "[Other] Group Filter Feed Show - 02 (1080p) [WEB].mkv";
const FROM_EMBER: &str = "[EMBER] Group Filter Feed Show - 03 (1080p) [WEB].mkv";
const NO_GROUP: &str = "Group Filter Feed Show - 04 (1080p) [WEB].mkv";

fn feed_body() -> String {
    let item = |n: u32, title: &str| {
        let hash = format!("{n}").repeat(40);
        format!(
            "<item><title>{title}</title><link>https://feed.example/view/{n}</link>\
             <guid>guid-gf-{n}</guid><nyaa:magneturi>magnet:?xt=urn:btih:{hash}</nyaa:magneturi>\
             <nyaa:infohash>{hash}</nyaa:infohash></item>"
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>{}{}{}{}</channel></rss>"#,
        item(1, FROM_GROUP),
        item(2, FROM_OTHER),
        item(3, FROM_EMBER),
        item(4, NO_GROUP),
    )
}

struct RecordingClient {
    added: Mutex<Vec<String>>,
}

#[async_trait]
impl DownloadClient for RecordingClient {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, _url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        self.added.lock().unwrap().push(info_hash.to_string());
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}

/// One sync over the four-item feed with `cfg` (the Nyaa feed off) and
/// the series' own `only_groups`. Returns the grabbed titles and the
/// rejection reason per rejected title, both sorted.
async fn sync_with(cfg: Config, only_groups: &str) -> (Vec<String>, Vec<(String, String)>) {
    let _serial = SYNC_SERIAL.lock().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(feed_body())
                .insert_header("content-type", "application/rss+xml"),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    ryokan::models::config::save_config(
        &db,
        &Config {
            rss_enabled: false,
            ..cfg
        },
    )
    .await
    .expect("seed config");
    let id = seed_series(&db, 9330, "Group Filter Feed Show").await;
    sqlx::query(
        "UPDATE series SET episodes = 12, monitor_mode = 'all', only_groups = ? WHERE id = ?",
    )
    .bind(only_groups)
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    direct_rss_feeds::insert(
        &db,
        DirectRssFeedForm {
            name: "TestFeed",
            url: &format!("{}/feed", mock.uri()),
            enabled: true,
            download_client_id: None,
            request_timeout_secs: None,
        },
    )
    .await
    .unwrap();
    let client = Arc::new(RecordingClient {
        added: Mutex::new(Vec::new()),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone() as Arc<dyn DownloadClient>));

    let summary = sync_once(&state, "manual").await.expect("sync runs");
    assert_eq!(summary.items_seen, 4, "{summary:?}");
    let decisions = rss::recent_decisions(&db, 10).await.unwrap();
    let mut grabbed: Vec<String> = decisions
        .iter()
        .filter(|d| d.decision == "grabbed")
        .map(|d| d.title.clone())
        .collect();
    grabbed.sort();
    let mut rejected: Vec<(String, String)> = decisions
        .iter()
        .filter(|d| d.decision == "rejected")
        .map(|d| {
            let reason = d.reason.split(" | ").next().unwrap_or("").to_string();
            (d.title.clone(), reason)
        })
        .collect();
    rejected.sort();
    assert_eq!(
        client.added.lock().unwrap().len(),
        grabbed.len(),
        "every grab decision reached the client: {decisions:#?}"
    );
    (grabbed, rejected)
}

fn sorted(titles: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = titles.iter().map(|t| t.to_string()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn strict_preferred_list_grabs_only_its_groups() {
    let (grabbed, rejected) = sync_with(
        Config {
            preferred_groups: "Group".into(),
            strict_preferred_groups: true,
            blocked_groups: "EMBER".into(),
            ..Default::default()
        },
        "",
    )
    .await;
    assert_eq!(grabbed, sorted(&[FROM_GROUP]));
    let mut want = vec![
        (
            FROM_OTHER.to_string(),
            "Group not in the group filter: Other".to_string(),
        ),
        (FROM_EMBER.to_string(), "Blocked group: EMBER".to_string()),
        (
            NO_GROUP.to_string(),
            "Release names no group, and the group filter is on".to_string(),
        ),
    ];
    want.sort();
    assert_eq!(rejected, want);
}

#[tokio::test]
async fn preferred_list_without_the_switch_only_scores() {
    // Before #330 a non-empty list was strict in RSS. With the switch off
    // it is a preference: every group but the blocked one is grabbed.
    let (grabbed, rejected) = sync_with(
        Config {
            preferred_groups: "Group".into(),
            strict_preferred_groups: false,
            blocked_groups: "EMBER".into(),
            ..Default::default()
        },
        "",
    )
    .await;
    assert_eq!(grabbed, sorted(&[FROM_GROUP, FROM_OTHER, NO_GROUP]));
    assert_eq!(
        rejected,
        vec![(FROM_EMBER.to_string(), "Blocked group: EMBER".to_string())]
    );
}

#[tokio::test]
async fn series_list_replaces_the_global_list_and_lifts_its_block() {
    let (grabbed, rejected) = sync_with(
        Config {
            preferred_groups: "Group".into(),
            strict_preferred_groups: true,
            blocked_groups: "EMBER".into(),
            ..Default::default()
        },
        "Other, EMBER",
    )
    .await;
    assert_eq!(grabbed, sorted(&[FROM_OTHER, FROM_EMBER]));
    let mut want = vec![
        (
            FROM_GROUP.to_string(),
            "Group not in the group filter: Group".to_string(),
        ),
        (
            NO_GROUP.to_string(),
            "Release names no group, and the group filter is on".to_string(),
        ),
    ];
    want.sort();
    assert_eq!(rejected, want);
}
