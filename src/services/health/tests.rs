use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::outcomes::{self, Service};
use super::*;
use crate::models::download_clients::{self, DownloadClientForm};
use crate::models::grabbed_torrents;
use crate::services::download_client::rebuild_clients_cache;
use crate::services::post_processing::library_refuses::test_seams::found_no_room;
use crate::services::source_ffprobe::{program_saying, with_test_program};
use crate::test_support::{
    build_test_app_state, in_memory_pool, record_notifications, seed_series,
};

/// Settings with nothing wrong, on a library that is there.
fn fine(root: &std::path::Path) -> Config {
    Config {
        post_processing_enabled: true,
        media_root: root.display().to_string(),
        nyaa_enabled: true,
        rss_enabled: true,
        rss_master_enabled: true,
        ..Default::default()
    }
}

async fn save_client(
    state: &AppState,
    name: &str,
    kind: &str,
    url: &str,
    enabled: bool,
    download_path: &str,
) -> i64 {
    let id = download_clients::insert(
        &state.db,
        DownloadClientForm {
            name,
            kind,
            url,
            username: "u",
            password: "p",
            label: "ryokan",
            download_path,
            enabled,
            is_default: true,
        },
    )
    .await
    .unwrap();
    rebuild_clients_cache(&state.download_clients, &state.db).await;
    id
}

/// A qBittorrent that answers, set to remove torrents or not.
async fn qbit(removes: bool) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/version"))
        .respond_with(ResponseTemplate::new(200).set_body_string("v5.1.4"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/preferences"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "max_ratio_enabled": removes, "max_ratio": 1, "max_ratio_act": 1
        })))
        .mount(&server)
        .await;
    server
}

/// What was found, each with a link to a place the page it opens has.
fn found(issues: &[Issue]) -> Vec<(&'static str, Level)> {
    macro_rules! page {
        ($address:literal, $($template:literal),+) => {
            ($address, concat!($(include_str!(concat!("../../../templates/partials/", $template))),+))
        };
    }
    let pages = [
        page!("/settings?tab=library", "settings/library.html"),
        page!(
            "/settings?tab=downloads",
            "settings/download_clients/list.html"
        ),
        page!(
            "/settings?tab=indexers",
            "settings/indexers.html",
            "settings/indexers/list.html"
        ),
        page!("/settings?tab=grabbing", "settings/grabbing.html"),
        page!("/settings?tab=integrations", "settings/integrations.html"),
        page!(
            "/settings?tab=notifications",
            "settings/notifications/list.html"
        ),
        page!("/system?tab=backup", "system/backup_settings.html"),
    ];
    for issue in issues {
        let href = &issue.link.as_ref().unwrap().href;
        let Some((address, id)) = href.split_once('#') else {
            continue;
        };
        let itself = format!("id=\"{id}\"");
        let of_a_row = id
            .rsplit_once('-')
            .map_or(itself.clone(), |(row, _)| format!("id=\"{row}-{{{{"));
        assert!(
            pages.iter().any(|(page, template)| *page == address
                && (template.contains(&itself) || template.contains(&of_a_row))),
            "{href}"
        );
    }
    issues.iter().map(|i| (i.check, i.level)).collect()
}

async fn disks(state: &AppState, cfg: &Config) -> Vec<Issue> {
    let issues = Default::default();
    checks::disks(&state.db, cfg, &issues).await;
    issues.into_inner().unwrap()
}

#[tokio::test]
async fn a_missing_ffprobe_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_test_app_state(in_memory_pool().await, None);
    let cfg = fine(dir.path());
    let missing = dir.path().join("no-ffprobe");
    let issues = with_test_program(&missing, disks(&state, &cfg)).await;
    let listed: Vec<_> = issues.iter().map(|i| (i.check, i.level)).collect();
    assert_eq!(listed, [("ffprobe-missing", Level::Warning)]);

    let there = program_saying(dir.path(), 1420);
    assert_eq!(
        with_test_program(&there, disks(&state, &cfg)).await,
        Vec::new()
    );
}

#[tokio::test]
async fn nothing_is_wrong_with_a_setup_that_works() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_test_app_state(in_memory_pool().await, None);
    let server = qbit(false).await;
    save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        &server.uri(),
        true,
        "",
    )
    .await;
    let issues = checks::all(&state, &fine(dir.path()), false).await;
    assert_eq!(issues, Vec::new());
}

#[tokio::test]
async fn a_client_that_is_down_is_told_once_and_again_when_it_is_back() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    config::save_config(&state.db, &fine(dir.path()))
        .await
        .unwrap();
    let events = record_notifications(&state).await;
    let id = save_client(
        &state,
        "Seedbox",
        "qbittorrent",
        "http://127.0.0.1:1",
        true,
        "",
    )
    .await;
    notifications::reset_dc_unreachable_dedup_for_tests(id);

    let mut watch = Watch::default();
    for _ in 0..2 {
        let issues = watch.look(&state, false).await.unwrap();
        let down = issues
            .iter()
            .find(|i| i.check == "download-client-down")
            .unwrap();
        assert_eq!(down.level, Level::Error);
        assert_eq!(
            down.message,
            "No connection to Seedbox at http://127.0.0.1:1."
        );
    }
    assert!(
        state.dc_status_cache.lock().unwrap()[&id]
            .1
            .version
            .is_none()
    );

    let server = qbit(false).await;
    sqlx::query("UPDATE download_clients SET url = ? WHERE id = ?")
        .bind(server.uri())
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    rebuild_clients_cache(&state.download_clients, &state.db).await;
    let issues = watch.look(&state, false).await.unwrap();
    assert!(!issues.iter().any(|i| i.check == "download-client-down"));

    let kinds: Vec<_> = events.wait_for(2).await.iter().map(|e| e.kind()).collect();
    assert_eq!(kinds, ["DownloadClientUnreachable", "HealthRestored"]);
}

#[tokio::test]
async fn a_client_that_starts_with_ryokan_is_let_off() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    save_client(
        &state,
        "Seedbox",
        "qbittorrent",
        "http://127.0.0.1:1",
        true,
        "",
    )
    .await;
    let issues = checks::all(&state, &fine(dir.path()), true).await;
    assert_eq!(issues, Vec::new());
}

#[tokio::test]
async fn a_client_that_removes_torrents_early_is_a_warning() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let server = qbit(true).await;
    save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        &server.uri(),
        true,
        "",
    )
    .await;
    let issues = checks::all(&state, &fine(dir.path()), false).await;
    assert_eq!(
        found(&issues),
        [("download-client-settings", Level::Warning)]
    );
}

#[tokio::test]
async fn sources_without_a_client_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = fine(dir.path());
    let state = build_test_app_state(in_memory_pool().await, None);
    let of = |issues: Vec<Issue>| -> Vec<String> {
        issues.into_iter().map(|issue| issue.message).collect()
    };
    assert_eq!(
        of(checks::all(&state, &cfg, true).await),
        ["No download client is set up."]
    );

    let qbit = save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        "http://127.0.0.1:1",
        false,
        "",
    )
    .await;
    assert_eq!(
        of(checks::all(&state, &cfg, true).await),
        ["No download client is turned on."]
    );

    save_client(&state, "SABnzbd", "sabnzbd", "http://127.0.0.1:1", true, "").await;
    assert_eq!(
        of(checks::all(&state, &cfg, true).await),
        ["No torrent client is turned on for Nyaa."]
    );

    let pinned = Config {
        nyaa_download_client_id: Some(qbit),
        ..cfg
    };
    assert_eq!(
        of(checks::all(&state, &pinned, true).await),
        ["Nyaa uses qBittorrent, which is turned off."]
    );
}

#[tokio::test]
async fn what_a_person_turned_off_is_listed_and_not_counted() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let cfg = Config {
        post_processing_enabled: false,
        rss_master_enabled: false,
        nyaa_enabled: true,
        ..Default::default()
    };
    save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        "http://127.0.0.1:1",
        true,
        "",
    )
    .await;
    let issues = checks::all(&state, &cfg, true).await;
    assert_eq!(
        found(&issues),
        [("importing-off", Level::Notice), ("rss-off", Level::Notice)]
    );
    let (new, over) = changes(&mut HashMap::new(), &issues);
    assert!(new.is_empty() && over.is_empty());
}

#[tokio::test]
async fn a_missing_media_root_and_download_folder_are_errors() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone");
    save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        "http://127.0.0.1:1",
        true,
        &gone.display().to_string(),
    )
    .await;
    let issues = disks(&state, &fine(&gone)).await;
    assert_eq!(
        found(&issues),
        [
            ("media-root", Level::Error),
            ("download-path", Level::Error)
        ]
    );
}

/// The library takes nothing more, and the imports say so by themselves.
#[tokio::test]
async fn imports_that_wait_for_the_library_are_an_error() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let season = dir.path().join("Show").join("Season 01");
    let waiting = async |cfg: Config| {
        let mut issues = checks::all(&state, &cfg, true).await;
        issues.retain(|i| i.check == "imports-waiting");
        issues
    };
    let series = seed_series(&state.db, 1, "Show").await;
    let mut said = Vec::new();
    for hash in ["one", "two"] {
        let grab = grabbed_torrents::record_grab(&state.db, hash, hash, series, &[1], false);
        found_no_room(grab.await.unwrap().unwrap(), &season).await;
        let issues = waiting(fine(dir.path())).await;
        assert_eq!(found(&issues), [("imports-waiting", Level::Error)]);
        assert_eq!(issues[0].told_by, ToldBy::OwnEvent);
        said.push(issues[0].message.clone());
    }
    let full = format!("the disk with {} is full.", season.display());
    assert_eq!(
        said,
        [
            format!("An import is waiting: {full}"),
            format!("2 imports are waiting, the first because {full}")
        ]
    );
    let off = Config {
        post_processing_enabled: false,
        ..fine(dir.path())
    };
    assert!(waiting(off).await.is_empty(), "nothing is imported");
}

/// A file where the bin's folder should be, which no user can write into.
#[tokio::test]
async fn a_recycle_bin_that_takes_nothing_is_an_error() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::write(&bin, "").unwrap();
    let cfg = Config {
        recycle_bin_path: bin.display().to_string(),
        ..fine(dir.path())
    };
    let issues = disks(&state, &cfg).await;
    assert_eq!(found(&issues), [("recycle-bin", Level::Error)]);
}

#[tokio::test]
async fn downloads_into_the_library_are_a_warning() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("downloads").display().to_string();
    save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        "http://127.0.0.1:1",
        true,
        &inside,
    )
    .await;
    let issues = checks::all(&state, &fine(dir.path()), true).await;
    assert_eq!(
        found(&issues),
        [("downloads-in-media-root", Level::Warning)]
    );
}

#[tokio::test]
async fn a_failed_backup_and_a_task_that_keeps_stopping_are_listed() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let server = qbit(false).await;
    save_client(
        &state,
        "qBittorrent",
        "qbittorrent",
        &server.uri(),
        true,
        "",
    )
    .await;
    crate::models::scheduled_tasks::touch_definition(&state.db, "backup", "Backup", "Daily", true)
        .await
        .unwrap();
    crate::models::scheduled_tasks::mark_finished(&state.db, "backup", "error", "no space left")
        .await
        .unwrap();
    let task = state.tasks.register("rss_sync").await;
    // The first stop, which is over in seconds.
    task.ended(Duration::from_secs(10));
    let cfg = Config {
        backup_schedule: "daily".to_string(),
        ..fine(dir.path())
    };
    let issues = checks::all(&state, &cfg, false).await;
    assert_eq!(found(&issues), [("backup-failed", Level::Warning)]);
    assert_eq!(issues[0].message, "The last backup failed: no space left.");
    task.ended(Duration::from_secs(40));
    let issues = checks::all(&state, &cfg, false).await;
    assert!(issues.iter().any(|i| i.check == "background-task"));
}

/// One bad moment is not an outage, and neither are fifty in one search.
#[test]
fn a_service_keeps_failing_only_after_a_while() {
    let service = Service::Indexer(9001);
    let start = Instant::now();
    let after = |minutes: u64| start + Duration::from_secs(minutes * 60);
    outcomes::failed_at(service, "HTTP 502", start);
    outcomes::failed_at(service, "HTTP 502", start);
    assert!(!outcomes::failing(service).unwrap().keeps_failing());
    outcomes::failed_at(service, "HTTP 503", after(15));
    let failing = outcomes::failing(service).unwrap();
    assert!(failing.keeps_failing() && !failing.for_hours());
    assert_eq!(failing.error, "HTTP 503");
    outcomes::failed_at(service, "HTTP 503", after(6 * 60));
    assert!(outcomes::failing(service).unwrap().for_hours());
    outcomes::worked(service);
    assert!(outcomes::failing(service).is_none());
}

#[test]
fn only_what_is_new_and_what_is_over_is_told() {
    let issue = |about: &str, message: &str| {
        Issue::new("download-client-down", Level::Error, message).about(about)
    };
    let mut told = HashMap::new();
    let (new, over) = changes(&mut told, &[issue("1", "a"), issue("2", "b")]);
    assert_eq!((new.len(), over.len()), (2, 0));
    // The same trouble in other words.
    let (new, over) = changes(&mut told, &[issue("1", "a, still")]);
    assert_eq!(new, []);
    assert_eq!(over, [issue("2", "b")]);
}

#[tokio::test]
async fn a_look_publishes_the_worst_first() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        rss_master_enabled: false,
        ..fine(&dir.path().join("gone"))
    };
    config::save_config(&state.db, &cfg).await.unwrap();
    look(&state, true).await;
    let levels: Vec<Level> = current().iter().map(|i| i.level).collect();
    assert!(levels.is_sorted_by(|a, b| a >= b), "{levels:?}");
    assert_eq!(levels.first(), Some(&Level::Error));
    let (counted, badly) = count();
    assert_eq!(
        counted,
        levels.iter().filter(|l| **l > Level::Notice).count()
    );
    assert!(badly);

    let page = crate::handlers::system::health_page_for_test(&state).await;
    let link = "<a href=\"/settings?tab=library#media_root\"";
    assert!(page.contains(link), "{page}");
    assert!(
        page.contains("side-count-error"),
        "the count in the sidebar"
    );
    // Shared with every other test under plain `cargo test`.
    *CURRENT.write().unwrap() = Arc::new(Vec::new());
}
