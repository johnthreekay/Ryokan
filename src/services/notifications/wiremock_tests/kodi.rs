//! The Kodi provider against a stand-in that answers as Kodi 21 did.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::SqlitePool;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::fixture::sample_event;
use crate::services::health::outcomes::{self, Service};
use crate::services::notifications::kodi::{self, KodiConfig, KodiProvider};
use crate::services::notifications::{
    ALL_EVENT_KINDS, LibraryChange, NotificationEvent, NotificationProvider, dispatch, empty_cache,
    rebuild_notification_providers_cache,
};
use crate::services::post_processing::POST_PROC_LOCK;
use crate::test_support::in_memory_pool;

const SCAN: &str = "VideoLibrary.Scan";
const CLEAN: &str = "VideoLibrary.Clean";
const POPUP: &str = "GUI.ShowNotification";

struct Answers {
    calls: Vec<(String, Value)>,
    shows: Value,
    /// The `type` of what plays, if anything does.
    plays: Option<&'static str>,
    /// How many more times it says that it is scanning.
    scanning: u32,
    status: u16,
}

#[derive(Clone)]
struct FakeKodi(Arc<Mutex<Answers>>);

impl Respond for FakeKodi {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut kodi = self.0.lock().unwrap();
        let body: Value = request.body_json().unwrap();
        let method = body["method"].as_str().unwrap().to_string();
        let result = match method.as_str() {
            "JSONRPC.Version" => json!({"version": {"major": 13, "minor": 5, "patch": 0}}),
            "VideoLibrary.GetTVShows" => kodi.shows.clone(),
            "Player.GetActivePlayers" => match kodi.plays {
                Some(kind) => json!([{"playerid": 1, "playertype": "internal", "type": kind}]),
                None => json!([]),
            },
            "XBMC.GetInfoBooleans" => {
                let scanning = kodi.scanning > 0;
                kodi.scanning = kodi.scanning.saturating_sub(1);
                json!({"Library.IsScanningVideo": scanning})
            }
            _ => json!("OK"),
        };
        kodi.calls.push((method, body["params"].clone()));
        ResponseTemplate::new(kodi.status)
            .set_body_json(json!({"id": 1, "jsonrpc": "2.0", "result": result}))
    }
}

impl FakeKodi {
    async fn start() -> (MockServer, Self) {
        let fake = Self(Arc::new(Mutex::new(Answers {
            calls: Vec::new(),
            shows: json!({"tvshows": [
                {"tvshowid": 1, "label": "Sousou no Frieren", "file": "nfs://nas/anime/Frieren/",
                 "uniqueid": {"anilist": "154587", "myanimelist": "52991"}},
                {"tvshowid": 2, "label": "Barakamon", "file": "nfs://nas/anime/Barakamon/",
                 "uniqueid": {"tmdb": "61375"}},
                {"tvshowid": 3, "label": "Kanon", "file": "nfs://nas/anime/Kanon (2002)/",
                 "uniqueid": {"anilist": "144"}},
            ]}),
            plays: None,
            scanning: 0,
            status: 200,
        })));
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/jsonrpc"))
            .respond_with(fake.clone())
            .mount(&server)
            .await;
        (server, fake)
    }

    fn set(&self, change: impl FnOnce(&mut Answers)) {
        change(&mut self.0.lock().unwrap());
    }

    /// The calls that make Kodi do something, once there are `count` and
    /// time for one too many has passed.
    async fn asked(&self, count: usize) -> Vec<(String, Value)> {
        let asked = || -> Vec<(String, Value)> {
            let kodi = self.0.lock().unwrap();
            let acts = |(method, _): &&(String, Value)| [SCAN, CLEAN, POPUP].contains(&&**method);
            kodi.calls.iter().filter(acts).cloned().collect()
        };
        for _ in 0..500 {
            if asked().len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        asked()
    }
}

fn config(server: &MockServer) -> KodiConfig {
    KodiConfig {
        host: server.address().ip().to_string(),
        port: server.address().port(),
        ..Default::default()
    }
}

/// Saved as provider 1, as the page saves it.
async fn provider(config: &KodiConfig) -> (KodiProvider, SqlitePool) {
    let db = in_memory_pool().await;
    let json = serde_json::to_string(config).unwrap();
    sqlx::query(
        "INSERT INTO notification_providers (id, name, kind, enabled, config_json) \
         VALUES (1, 'tv', 'kodi', 1, ?)",
    )
    .bind(&json)
    .execute(&db)
    .await
    .unwrap();
    let provider = KodiProvider::from_row(1, "tv".into(), &json, db.clone()).unwrap();
    (provider, db)
}

fn change(anilist_id: i64, title: &str) -> LibraryChange {
    LibraryChange {
        anilist_id,
        titles: vec!["Another title".into(), title.into()],
        file_gone: false,
    }
}

fn frieren() -> LibraryChange {
    change(154_587, "Frieren: Beyond Journey's End")
}

fn imported(change: LibraryChange) -> NotificationEvent {
    NotificationEvent::Imported {
        series_id: 1,
        series_title: "Sousou no Frieren".into(),
        episode_number: 7,
        special: false,
        source_path: String::new(),
        dest_path: String::new(),
        quality_tag: String::new(),
        change,
    }
}

fn deleted(change: LibraryChange) -> NotificationEvent {
    NotificationEvent::Deleted {
        series_id: 1,
        series_title: "Sousou no Frieren".into(),
        episode_number: None,
        path: String::new(),
        change: LibraryChange {
            file_gone: true,
            ..change
        },
    }
}

fn scan(folder: &str) -> (String, Value) {
    (SCAN.into(), json!({"directory": folder}))
}

fn scan_all() -> (String, Value) {
    (SCAN.into(), json!({}))
}

fn clean() -> (String, Value) {
    (CLEAN.into(), json!({"showdialogs": false}))
}

async fn log_rows(db: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT message, detail FROM logs WHERE category = 'notifications' ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_test_asks_for_the_version_with_the_sign_in() {
    let (server, fake) = FakeKodi::start().await;
    let config = KodiConfig {
        username: "kodi".into(),
        password: "pass".into(),
        ..config(&server)
    };
    let json = serde_json::to_string(&config).unwrap();
    let answer = kodi::send_test(&json).await.unwrap();
    assert_eq!((answer.status, &*answer.body), (200, "JSON-RPC 13.5.0"));
    let request = &server.received_requests().await.unwrap()[0];
    // kodi:pass
    assert_eq!(
        request.headers.get("authorization").unwrap(),
        "Basic a29kaTpwYXNz"
    );
    assert_eq!(fake.0.lock().unwrap().calls.len(), 1);

    fake.set(|kodi| kodi.status = 401);
    let refused = kodi::send_test(&json).await.unwrap_err();
    assert_eq!(refused, "Kodi didn't accept the username and password");
}

#[tokio::test]
async fn a_test_says_what_is_wrong_with_the_address() {
    let (server, _fake) = FakeKodi::start().await;
    let elsewhere = KodiConfig {
        url_base: "/other".into(),
        ..config(&server)
    };
    let error = kodi::send_test(&serde_json::to_string(&elsewhere).unwrap())
        .await
        .unwrap_err();
    assert!(error.contains("HTTP 404"), "{error}");
    assert!(error.contains("URL base"), "{error}");
}

#[tokio::test]
async fn a_popup_names_the_episode_for_as_long_as_set() {
    let (server, fake) = FakeKodi::start().await;
    let (tv, _db) = provider(&KodiConfig {
        notify: true,
        display_secs: 8,
        update_library: false,
        ..config(&server)
    })
    .await;
    tv.send(&sample_event()).await.unwrap();
    tv.send(&imported(frieren())).await.unwrap();
    let popup = |title: &str, message: &str| {
        let params = json!({"title": title, "message": message, "displaytime": 8000});
        (POPUP.to_string(), params)
    };
    assert_eq!(
        fake.asked(2).await,
        [
            popup("Ryokan: Grabbed", "Test Show E07"),
            popup("Ryokan: Imported", "Sousou no Frieren E07"),
        ]
    );
}

/// A tick on an event the box does nothing with sends nothing and logs
/// nothing.
#[tokio::test]
async fn only_events_the_switches_use_are_handled() {
    let (server, _fake) = FakeKodi::start().await;
    let events = [
        sample_event(),
        imported(frieren()),
        deleted(frieren()),
        NotificationEvent::Health {
            kind: "test".into(),
            message: String::new(),
        },
    ];
    let kinds: Vec<&str> = kodi::EVENTS.split(' ').collect();
    assert!(kinds.iter().all(|kind| ALL_EVENT_KINDS.contains(kind)));
    let handled = async |notify: bool, update_library: bool, clean_library: bool| {
        let config = KodiConfig {
            notify,
            update_library,
            clean_library,
            ..config(&server)
        };
        let tv = provider(&config).await.0;
        let handled = events.iter().filter(|event| tv.handles(event));
        handled.map(|event| event.kind()).collect::<Vec<_>>()
    };
    assert_eq!(handled(true, true, true).await, kinds);
    assert_eq!(handled(true, false, false).await, ["Grabbed", "Imported"]);
    assert_eq!(handled(false, true, false).await, ["Imported", "Deleted"]);
    assert_eq!(handled(false, false, true).await, ["Deleted"]);
    assert!(handled(false, false, false).await.is_empty());
}

#[tokio::test]
async fn a_show_is_scanned_in_kodis_own_folder() {
    for (change, expected) in [
        (frieren(), scan("nfs://nas/anime/Frieren/")),
        // A series without an AniList id has its MAL id negated.
        (change(-52_991, "x"), scan("nfs://nas/anime/Frieren/")),
        // Scraped from TMDB: no AniList id, so its title finds it.
        (
            change(20_722, "Barakamon"),
            scan("nfs://nas/anime/Barakamon/"),
        ),
        (change(20_722, "Not in Kodi"), scan_all()),
        // Kodi's Kanon is the series of 2002, by its id.
        (change(1530, "Kanon"), scan_all()),
    ] {
        let (server, fake) = FakeKodi::start().await;
        let (tv, _db) = provider(&config(&server)).await;
        tv.send(&imported(change.clone())).await.unwrap();
        assert_eq!(fake.asked(1).await, [expected], "{change:?}");
    }
}

#[tokio::test]
async fn an_empty_kodi_is_scanned_whole() {
    let (server, fake) = FakeKodi::start().await;
    fake.set(|kodi| kodi.shows = json!({"limits": {"end": 0, "start": 0, "total": 0}}));
    let (tv, _db) = provider(&config(&server)).await;
    tv.send(&imported(frieren())).await.unwrap();
    assert_eq!(fake.asked(1).await, [scan_all()]);
}

#[tokio::test]
async fn a_pack_is_one_scan_after_the_import_pass() {
    let (server, fake) = FakeKodi::start().await;
    let (tv, db) = provider(&config(&server)).await;
    let pass = POST_PROC_LOCK.lock().await;
    for _ in 0..24 {
        tv.send(&imported(frieren())).await.unwrap();
    }
    assert_eq!(fake.asked(0).await, [], "the pass still writes files");
    drop(pass);
    assert_eq!(fake.asked(1).await, [scan("nfs://nas/anime/Frieren/")]);

    // The next change after an update starts another.
    tv.send(&imported(change(20_722, "Barakamon")))
        .await
        .unwrap();
    assert_eq!(
        fake.asked(2).await[1..],
        [scan("nfs://nas/anime/Barakamon/")]
    );
    let rows = log_rows(&db).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, "library update started");
}

/// What comes in while an update is under way is not in it, so it gets one
/// of its own.
#[tokio::test]
async fn a_file_that_lands_during_an_update_is_scanned_too() {
    let (server, fake) = FakeKodi::start().await;
    fake.set(|kodi| kodi.scanning = 10);
    let (tv, _db) = provider(&config(&server)).await;
    tv.send(&imported(frieren())).await.unwrap();
    // The first update has the change and waits for Kodi's own scan.
    for _ in 0..1000 {
        if fake.0.lock().unwrap().scanning < 10 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tv.send(&imported(frieren())).await.unwrap();
    let folder = "nfs://nas/anime/Frieren/";
    assert_eq!(fake.asked(2).await, [scan(folder), scan(folder)]);
}

#[tokio::test]
async fn a_file_that_is_gone_is_cleaned_after_the_scan() {
    let gone = LibraryChange {
        file_gone: true,
        ..frieren()
    };
    let scanned = || scan("nfs://nas/anime/Frieren/");
    for (event, update_library, expected) in [
        (imported(frieren()), true, vec![scanned()]),
        (imported(gone), true, vec![scanned(), clean()]),
        (deleted(frieren()), true, vec![scanned(), clean()]),
        (deleted(frieren()), false, vec![clean()]),
    ] {
        let (server, fake) = FakeKodi::start().await;
        // One scan at a time: the clean waits for it.
        fake.set(|kodi| kodi.scanning = 3);
        let (tv, _db) = provider(&KodiConfig {
            update_library,
            clean_library: true,
            ..config(&server)
        })
        .await;
        tv.send(&event).await.unwrap();
        assert_eq!(fake.asked(expected.len()).await, expected, "{event:?}");
        assert_eq!(fake.0.lock().unwrap().scanning, 0);
    }
}

#[tokio::test]
async fn nothing_is_cleaned_while_that_is_off() {
    let (server, fake) = FakeKodi::start().await;
    let (tv, _db) = provider(&config(&server)).await;
    tv.send(&deleted(frieren())).await.unwrap();
    assert_eq!(fake.asked(1).await, [scan("nfs://nas/anime/Frieren/")]);
}

#[tokio::test]
async fn a_playing_video_skips_the_update_unless_told_otherwise() {
    for (plays, always_update, updates) in [
        ("video", false, false),
        ("video", true, true),
        ("audio", false, true),
    ] {
        let (server, fake) = FakeKodi::start().await;
        fake.set(|kodi| kodi.plays = Some(plays));
        let (tv, db) = provider(&KodiConfig {
            clean_library: true,
            always_update,
            ..config(&server)
        })
        .await;
        tv.send(&deleted(frieren())).await.unwrap();
        let expected = if updates {
            vec![scan("nfs://nas/anime/Frieren/"), clean()]
        } else {
            vec![]
        };
        assert_eq!(fake.asked(expected.len()).await, expected, "{plays}");
        let rows = log_rows(&db).await;
        let message = if updates {
            "library update started"
        } else {
            "library update skipped"
        };
        assert_eq!(rows[0].0, message);
    }
}

#[tokio::test]
async fn a_provider_turned_off_or_deleted_drops_what_waits() {
    for sql in [
        "UPDATE notification_providers SET enabled = 0",
        "DELETE FROM notification_providers",
    ] {
        let (server, fake) = FakeKodi::start().await;
        let (tv, db) = provider(&config(&server)).await;
        tv.send(&imported(frieren())).await.unwrap();
        sqlx::query(sql).execute(&db).await.unwrap();
        assert_eq!(fake.asked(0).await, [], "{sql}");
    }
}

/// Two rows for one box, as after a settings save with an update waiting.
#[tokio::test]
async fn updates_of_one_box_take_turns() {
    let (server, fake) = FakeKodi::start().await;
    fake.set(|kodi| kodi.scanning = 6);
    let (one, _db) = provider(&config(&server)).await;
    let (two, _other_db) = provider(&config(&server)).await;
    one.send(&imported(frieren())).await.unwrap();
    two.send(&imported(frieren())).await.unwrap();
    assert_eq!(fake.asked(2).await.len(), 2);
    let calls = fake.0.lock().unwrap().calls.clone();
    let lists = |calls: &[(String, Value)]| {
        let list = |(method, _): &&(String, Value)| method == "VideoLibrary.GetTVShows";
        calls.iter().filter(list).count()
    };
    let first_scan = calls.iter().position(|(m, _)| m == SCAN).unwrap();
    assert_eq!(lists(&calls[..first_scan]), 1, "{calls:?}");
}

/// A TV box is off half the day: that is logged, and is no health problem.
/// A refused sign-in is one.
#[tokio::test]
async fn a_box_that_is_off_is_no_health_problem() {
    let service = Service::Provider(1);
    let (server, fake) = FakeKodi::start().await;
    fake.set(|kodi| kodi.status = 401);
    let (tv, db) = provider(&config(&server)).await;
    tv.send(&imported(frieren())).await.unwrap();
    wait_for_rows(&db, 1).await;
    let failing = outcomes::failing(service).expect("a refused sign-in");
    assert!(failing.error.contains("username and password"));
    outcomes::worked(service);

    let off = KodiConfig {
        notify: true,
        // Reserved: nothing listens there.
        port: 1,
        ..config(&server)
    };
    let (tv, db) = provider(&off).await;
    let error = tv.send(&imported(frieren())).await.unwrap_err();
    assert!(error.to_string().contains("can't be reached"), "{error}");
    let rows = wait_for_rows(&db, 1).await;
    assert_eq!(rows[0].0, "library update failed");
    assert!(outcomes::failing(service).is_none());
}

async fn wait_for_rows(db: &SqlitePool, count: usize) -> Vec<(String, String)> {
    for _ in 0..500 {
        if log_rows(db).await.len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    log_rows(db).await
}

/// Through the dispatcher: the row builds, its ticks count, and an event a
/// box does nothing with leaves no "sent" in the log.
#[tokio::test]
async fn a_saved_row_gets_its_ticked_events() {
    let (server, fake) = FakeKodi::start().await;
    let (_, db) = provider(&config(&server)).await;
    for kind in ["Grabbed", "Imported"] {
        sqlx::query(
            "INSERT INTO notification_settings (provider_id, event_kind, enabled) VALUES (1, ?, 1)",
        )
        .bind(kind)
        .execute(&db)
        .await
        .unwrap();
    }
    let cache = empty_cache();
    rebuild_notification_providers_cache(&cache, &db).await;
    for event in [sample_event(), imported(frieren()), deleted(frieren())] {
        dispatch(&cache, db.clone(), event);
    }
    assert_eq!(fake.asked(1).await, [scan("nfs://nas/anime/Frieren/")]);
    let mut rows = log_rows(&db).await;
    rows.sort();
    assert_eq!(
        rows,
        [
            (
                "library update started".into(),
                "provider=tv kind=kodi".into()
            ),
            (
                "queued".to_string(),
                "provider=tv kind=kodi event=Imported".to_string()
            ),
        ]
    );
}
