//! An add that names only an id (`POST /api/library/add` with
//! `anilist_id`, `mal_id` or both, and none of the details the Add New
//! page sends), against mocked AniList and MAL.
//!
//! Most cases ask `services::library_add::look_up` directly, since it
//! decides which provider answers and what is refused. The rest go
//! through the handler for the status codes and the row written.
//!
//! The provider base variables are process-wide, so `ENV_LOCK` runs these
//! tests one at a time. They are left pointing at the last mock, never
//! removed: a handler test starts a background metadata fetch, and with
//! the variables gone a late fetch would reach the real providers. Every
//! mock matches only its own test's ids.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ryokan::AppState;
use ryokan::handlers::library::AddSeriesForm;
use ryokan::handlers::library::crud::add_series;
use ryokan::models::series;
use ryokan::services::library_add::{self, LookedUp, LookupError};
use ryokan::services::{anilist, jikan};
use ryokan::test_support::{build_test_app_state, count_series, in_memory_pool, seed_series};
use serde_json::json;
use sqlx::SqlitePool;
use std::sync::LazyLock;
use tokio::sync::{Mutex, MutexGuard};
use wiremock::matchers::{any, body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// The mock every provider is pointed at, a fresh library, and the
/// lock that keeps the next test from moving the providers.
struct Fixture {
    mock: MockServer,
    db: SqlitePool,
    state: AppState,
    _gate: MutexGuard<'static, ()>,
}

async fn fixture() -> Fixture {
    let gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    // SAFETY: serialized by ENV_LOCK within this binary; other test
    // binaries are other processes.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    Fixture {
        mock,
        db,
        state,
        _gate: gate,
    }
}

/// One AniList `Media` node. A film with one episode, so the metadata
/// fetch that follows a handler add asks MAL for no episode list.
fn media(id: i64, id_mal: Option<i64>, romaji: &str) -> serde_json::Value {
    json!({
        "id": id,
        "idMal": id_mal,
        "title": {
            "romaji": romaji,
            "english": format!("{romaji} EN"),
            "native": "テスト"
        },
        "synonyms": [],
        "coverImage": {
            "large": "https://example/cover.jpg",
            "extraLarge": "https://example/cover-xl.jpg"
        },
        "bannerImage": null,
        "format": "MOVIE",
        "status": "FINISHED",
        "episodes": 1,
        "duration": 100,
        "season": null,
        "seasonYear": 2021,
        "endDate": { "year": 2021 },
        "description": "",
        "genres": [],
        "averageScore": 70,
        "nextAiringEpisode": null,
        "streamingEpisodes": [],
        "relations": { "edges": [] }
    })
}

/// AniList answers `Media(id: <id>)` with `node`.
async fn anilist_has(mock: &MockServer, id: i64, node: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .and(body_string_contains(format!("\"id\":{id}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "Media": node } })),
        )
        .mount(mock)
        .await;
}

/// AniList answers "which entries are MAL id `mal`" with `nodes`.
async fn anilist_lists_for_mal(mock: &MockServer, mal: i64, nodes: Vec<serde_json::Value>) {
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("media(idMal"))
        .and(body_string_contains(format!("\"idMal\":{mal}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "Page": { "media": nodes } } })),
        )
        .mount(mock)
        .await;
}

/// Every AniList request fails with `status`.
async fn anilist_answers(mock: &MockServer, status: u16) {
    let message = match status {
        404 => "Not Found.",
        429 => "Too Many Requests.",
        _ => "Internal Server Error",
    };
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({
            "errors": [{ "message": message, "status": status }],
            "data": null
        })))
        .mount(mock)
        .await;
}

/// MAL answers the detail of `mal`. `calls` is how many requests the
/// test allows it (`None`: any number).
async fn mal_has(mock: &MockServer, mal: i64, title: &str, calls: Option<u64>) {
    let answer = Mock::given(method("GET"))
        .and(path(format!("/anime/{mal}/full")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "mal_id": mal,
                "title": title,
                "title_english": format!("{title} EN"),
                "title_japanese": "テスト",
                "type": "Movie",
                "status": "Finished Airing",
                "episodes": 1,
                "year": 2021
            }
        })));
    match calls {
        Some(n) => answer.expect(n).mount(mock).await,
        None => answer.mount(mock).await,
    }
}

async fn entry(fx: &Fixture, anilist_id: Option<i64>, mal_id: Option<i64>) -> library_add::Entry {
    match library_add::look_up(&fx.state, anilist_id, mal_id).await {
        Ok(LookedUp::Entry(entry)) => *entry,
        other => panic!("expected an entry to add, got {other:?}"),
    }
}

async fn refusal(fx: &Fixture, anilist_id: Option<i64>, mal_id: Option<i64>) -> LookupError {
    match library_add::look_up(&fx.state, anilist_id, mal_id).await {
        Err(e) => e,
        Ok(found) => panic!("expected a refusal, got {found:?}"),
    }
}

fn form(body: serde_json::Value) -> Json<AddSeriesForm> {
    Json(serde_json::from_value(body).expect("an add body"))
}

// ─── By AniList id ──────────────────────────────────────────────────

#[tokio::test]
async fn an_anilist_id_is_looked_up_on_anilist() {
    let fx = fixture().await;
    anilist_has(&fx.mock, 41001, media(41001, Some(51001), "Lookup One")).await;

    let found = entry(&fx, Some(41001), None).await;
    assert_eq!(found.anilist_id, 41001);
    assert_eq!(found.mal_id, Some(51001), "AniList's own MAL id for it");
    // The default title language is English.
    assert_eq!(found.title, "Lookup One EN");
    let core = found.core();
    assert_eq!(core.title_romaji, "Lookup One");
    assert_eq!(core.format, "MOVIE");
    assert_eq!(core.status, "FINISHED");
    assert_eq!(core.episodes, Some(1));
    assert_eq!(core.season_year, Some(2021));
}

#[tokio::test]
async fn an_anilist_id_anilist_does_not_have_is_not_found() {
    let fx = fixture().await;
    anilist_answers(&fx.mock, 404).await;
    // MAL is not asked what an AniList id means, even with a MAL id
    // beside it: AniList answered, and the answer was no.
    mal_has(&fx.mock, 51002, "Never Asked", Some(0)).await;

    assert!(matches!(
        refusal(&fx, Some(41002), Some(51002)).await,
        LookupError::NotFound(_)
    ));
}

/// The metadata refresh's rule: a throttled AniList is waited for, MAL
/// does not stand in for it.
#[tokio::test]
async fn a_rate_limited_anilist_is_not_replaced_by_mal() {
    let fx = fixture().await;
    anilist_answers(&fx.mock, 429).await;
    mal_has(&fx.mock, 51003, "Never Asked", Some(0)).await;

    assert!(matches!(
        refusal(&fx, Some(41003), Some(51003)).await,
        LookupError::RateLimited(_)
    ));
    anilist::reset_state_for_tests();
    assert!(matches!(
        refusal(&fx, None, Some(51003)).await,
        LookupError::RateLimited(_)
    ));
}

#[tokio::test]
async fn anilist_down_and_no_mal_id_leaves_nothing_to_ask() {
    let fx = fixture().await;
    anilist_answers(&fx.mock, 500).await;

    let LookupError::Unavailable(message) = refusal(&fx, Some(41004), None).await else {
        panic!("expected Unavailable");
    };
    assert!(
        message.contains("mal_id"),
        "says what would help: {message}"
    );
}

#[tokio::test]
async fn anilist_down_with_a_mal_id_adds_mals_data_under_the_anilist_id() {
    let fx = fixture().await;
    anilist_answers(&fx.mock, 500).await;
    mal_has(&fx.mock, 51005, "From MAL", None).await;

    let found = entry(&fx, Some(41005), Some(51005)).await;
    assert_eq!(found.anilist_id, 41005, "the id that was asked for");
    assert_eq!(found.mal_id, Some(51005));
    assert!(found.detail.id <= 0, "the data is MAL's");
    assert_eq!(found.title, "From MAL EN");
}

/// AniList split MAL 51006 in two and one part is in the library.
/// MAL's data describes both, so it cannot stand in for the other part.
#[tokio::test]
async fn anilist_down_and_the_other_part_of_the_mal_entry_in_the_library_is_refused() {
    let fx = fixture().await;
    let sibling = seed_series(&fx.db, 41996, "First Stage").await;
    sqlx::query("UPDATE series SET mal_id = 51006 WHERE id = ?")
        .bind(sibling)
        .execute(&fx.db)
        .await
        .unwrap();
    anilist_answers(&fx.mock, 500).await;
    mal_has(&fx.mock, 51006, "Never Asked", Some(0)).await;

    let LookupError::Unavailable(message) = refusal(&fx, Some(41006), Some(51006)).await else {
        panic!("expected Unavailable");
    };
    assert!(message.contains("First Stage"), "{message}");
}

// ─── By MAL id ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_mal_id_that_is_one_anilist_entry_is_added_as_that_entry() {
    let fx = fixture().await;
    anilist_lists_for_mal(&fx.mock, 51007, vec![media(41007, Some(51007), "By MAL")]).await;
    mal_has(&fx.mock, 51007, "Never Asked", Some(0)).await;

    let found = entry(&fx, None, Some(51007)).await;
    assert_eq!(found.anilist_id, 41007);
    assert_eq!(found.mal_id, Some(51007));
    assert_eq!(found.title, "By MAL EN");
}

/// Never a guessed part. The refusal names the entries, so the
/// caller can add the one it means by AniList id.
#[tokio::test]
async fn a_mal_id_that_is_two_anilist_entries_is_refused_by_name() {
    let fx = fixture().await;
    anilist_lists_for_mal(
        &fx.mock,
        51008,
        vec![
            media(41008, Some(51008), "First Stage"),
            media(41998, Some(51008), "Second Stage"),
        ],
    )
    .await;
    mal_has(&fx.mock, 51008, "Never Asked", Some(0)).await;

    let LookupError::Ambiguous(message) = refusal(&fx, None, Some(51008)).await else {
        panic!("expected Ambiguous");
    };
    for part in ["First Stage", "41008", "Second Stage", "41998"] {
        assert!(message.contains(part), "{part} in {message}");
    }
}

/// The row the Add New page makes from a MyAnimeList result: stored
/// under `-mal_id` until the fallback reconcile finds it on AniList.
#[tokio::test]
async fn a_mal_id_anilist_does_not_know_is_a_mal_series() {
    let fx = fixture().await;
    anilist_lists_for_mal(&fx.mock, 51009, vec![]).await;
    mal_has(&fx.mock, 51009, "MAL Only", None).await;

    let found = entry(&fx, None, Some(51009)).await;
    assert_eq!(found.anilist_id, -51009);
    assert_eq!(found.mal_id, Some(51009));
    assert_eq!(found.title, "MAL Only EN");
}

#[tokio::test]
async fn a_mal_id_while_anilist_is_down_is_a_mal_series() {
    let fx = fixture().await;
    anilist_answers(&fx.mock, 500).await;
    mal_has(&fx.mock, 51010, "Outage Add", None).await;

    let found = entry(&fx, None, Some(51010)).await;
    assert_eq!(found.anilist_id, -51010);
    assert_eq!(found.mal_id, Some(51010));
}

/// MAL itself is down, and Kitsu answers for the MAL id through its
/// mapping. A Kitsu detail carries Kitsu's own id (4243 here), which
/// must not be stored as the series' AniList id.
#[tokio::test]
async fn a_mal_id_only_kitsu_answers_for_is_still_a_mal_series() {
    let fx = fixture().await;
    anilist_lists_for_mal(&fx.mock, 51013, vec![]).await;
    Mock::given(method("GET"))
        .and(path("/anime/51013/full"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&fx.mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(query_param("filter[externalId]", "51013"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "4243",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Kitsu Answer",
                    "titles": { "en_jp": "Kitsu Answer" },
                    "subtype": "movie",
                    "status": "finished",
                    "episodeCount": 1,
                    "startDate": "2021-01-01"
                }
            }]
        })))
        .expect(1)
        .mount(&fx.mock)
        .await;

    let found = entry(&fx, None, Some(51013)).await;
    assert_eq!(
        found.anilist_id, -51013,
        "the row's id is MAL's, not Kitsu's"
    );
    assert_eq!(found.detail.id, -51013);
    assert_eq!(found.mal_id, Some(51013));
    assert_eq!(found.title, "Kitsu Answer");
}

#[tokio::test]
async fn a_mal_id_neither_provider_has_is_not_found() {
    let fx = fixture().await;
    anilist_lists_for_mal(&fx.mock, 51011, vec![]).await;
    Mock::given(method("GET"))
        .and(path("/anime/51011/full"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "status": 404,
            "type": "BadResponseException",
            "message": "Resource does not exist"
        })))
        .mount(&fx.mock)
        .await;

    assert!(matches!(
        refusal(&fx, None, Some(51011)).await,
        LookupError::NotFound(_)
    ));
}

/// System's "Force MAL fallback" switch means "as if AniList were
/// down", here as on the Add New page.
#[tokio::test]
async fn the_force_mal_switch_skips_anilist_for_a_mal_id() {
    let fx = fixture().await;
    // A fresh database has no settings row until Settings is saved.
    sqlx::query("INSERT INTO config (id, force_mal_fallback) VALUES (1, 1)")
        .execute(&fx.db)
        .await
        .unwrap();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&fx.mock)
        .await;
    mal_has(&fx.mock, 51012, "Forced", None).await;

    let found = entry(&fx, None, Some(51012)).await;
    assert_eq!(found.anilist_id, -51012);
}

// ─── Already in the library ─────────────────────────────────────────

/// A script that adds its whole list on every run asks the providers
/// about nothing it added before.
#[tokio::test]
async fn a_series_already_in_the_library_is_found_without_asking_anyone() {
    let fx = fixture().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&fx.mock)
        .await;
    let by_anilist = seed_series(&fx.db, 41013, "Already Here").await;
    let by_mal = seed_series(&fx.db, -51013, "MAL Already Here").await;
    sqlx::query("UPDATE series SET mal_id = 51013 WHERE id = ?")
        .bind(by_mal)
        .execute(&fx.db)
        .await
        .unwrap();

    for (anilist_id, mal_id, expected) in [
        (Some(41013), None, by_anilist),
        (Some(41013), Some(59999), by_anilist),
        (None, Some(51013), by_mal),
    ] {
        match library_add::look_up(&fx.state, anilist_id, mal_id).await {
            Ok(LookedUp::Existing(row)) => assert_eq!(row.id, expected),
            other => panic!("expected the library's row, got {other:?}"),
        }
    }

    // Through the handler: answered as not created, and no row made.
    let Json(answer) = add_series(State(fx.state.clone()), form(json!({ "mal_id": 51013 })))
        .await
        .expect("an add of a series that is there");
    assert_eq!(answer["created"], false);
    assert_eq!(answer["hydrating"], false);
    assert_eq!(answer["id"], by_mal);
    assert_eq!(answer["anilist_id"], serde_json::Value::Null);
    assert_eq!(answer["mal_id"], 51013);
    assert_eq!(count_series(&fx.db).await, 2);
}

/// An add is not a mode change. A script that posts its whole list with
/// a mode on every run must not reset each series to that mode, pin it,
/// or (with "auto-grab on add") search the whole series.
#[tokio::test]
async fn adding_a_series_that_is_there_leaves_its_monitoring_alone() {
    let fx = fixture().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&fx.mock)
        .await;
    let id = seed_series(&fx.db, 41020, "Chosen Before").await;
    sqlx::query("UPDATE series SET episodes = 3, monitor_mode = 'none' WHERE id = ?")
        .bind(id)
        .execute(&fx.db)
        .await
        .unwrap();
    ryokan::services::monitoring::recompute_series_monitoring(&fx.db, id)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&fx.db, id, 2, true)
        .await
        .unwrap();

    let Json(answer) = add_series(
        State(fx.state.clone()),
        form(json!({ "anilist_id": 41020, "monitor_mode": "all" })),
    )
    .await
    .expect("an add of a series that is there");
    assert_eq!(answer["created"], false);
    assert_eq!(answer["monitor_mode"], "none");
    assert_eq!(answer["monitored_count"], 1);

    let row = series::get_by_id(&fx.db, id).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, "none");
    assert!(!row.monitor_mode_manual_override, "nothing was pinned");
    assert_eq!(
        ryokan::models::monitoring::get_monitored_episode_numbers(&fx.db, id)
            .await
            .unwrap(),
        [2],
        "the episode set by hand is still the only one"
    );
}

// ─── Through the handler ────────────────────────────────────────────

/// The add writes monitor rows from the search card, which knows neither
/// the episode count nor how far the series has aired. The metadata that
/// arrives later decides only the rows that were a guess, not an episode
/// set by hand in between.
#[tokio::test]
async fn a_new_series_metadata_decides_its_guessed_rows_and_no_hand_set_one() {
    use ryokan::models::monitoring::{self, MonitorMode};
    let fx = fixture().await;
    let mut node = media(41030, None, "Mid Season");
    node["format"] = json!("TV");
    node["status"] = json!("RELEASING");
    node["episodes"] = json!(12);
    node["endDate"] = json!({ "year": null });
    node["nextAiringEpisode"] = json!({
        "episode": 5,
        "airingAt": ryokan::services::datetime::now_unix() + 3600,
    });
    anilist_has(&fx.mock, 41030, node).await;
    let id = seed_series(&fx.db, 41030, "Mid Season").await;
    sqlx::query(
        "UPDATE series SET format = 'TV', status = 'RELEASING', episodes = 12 WHERE id = ?",
    )
    .bind(id)
    .execute(&fx.db)
    .await
    .unwrap();
    // The add's request, with nothing cached: every episode may be ahead.
    ryokan::services::monitoring::set_mode(&fx.db, id, MonitorMode::Future, Some(true))
        .await
        .unwrap();
    let monitored = || monitoring::get_monitored_episode_numbers(&fx.db, id);
    assert_eq!(monitored().await.unwrap(), (1..=12).collect::<Vec<_>>());
    // By hand, while the metadata is on its way.
    monitoring::set_episode_monitored(&fx.db, id, 3, true)
        .await
        .unwrap();
    monitoring::set_episode_monitored(&fx.db, id, 9, false)
        .await
        .unwrap();

    let row = series::get_by_id(&fx.db, id).await.unwrap().unwrap();
    library_add::start_hydration_tracked(&fx.state, &row)
        .await
        .expect("the metadata task");
    // Four have aired: the backlog goes, what is ahead stays, and the
    // two episodes set by hand are as they were set.
    assert_eq!(monitored().await.unwrap(), [3, 5, 6, 7, 8, 10, 11, 12]);
}

/// The first season added over a Sonarr folder that also holds the second.
/// While its metadata is on its way nothing says the `S02` files are not
/// its own. AniList never answers for the second season, so the relation
/// tree stays short.
#[tokio::test]
async fn a_first_season_added_over_a_show_folder_counts_only_its_own_files() {
    use ryokan::models::config::{Config, save_config};
    use ryokan::models::{episode_tags, monitoring};
    use std::time::Duration;

    for (mode, expected) in [
        ("missing", vec![1, 2, 3, 4, 6, 7, 8, 10, 11, 12]),
        ("existing", vec![5, 9]),
    ] {
        let fx = fixture().await;
        let _mappings = ryokan::services::anibridge::TEST_CACHE_LOCK.lock().await;
        ryokan::services::anibridge::seed_tvdb_placements_for_tests(&[
            (21507, 307375, 1, Some(0)),
            (101338, 307375, 2, Some(0)),
        ])
        .await;
        let root = tempfile::tempdir().unwrap();
        for file in [
            "Season 1/[Judas] Mob Psycho 100 - S01E05.mkv",
            "Season 1/[Judas] Mob Psycho 100 - S01E09.mkv",
            "Season 2/[Judas] Mob Psycho 100 - S02E03.mkv",
            "Season 2/[Judas] Mob Psycho 100 - S02E06.mkv",
            "Specials/[Judas] Mob Psycho 100 - OVA.mkv",
        ] {
            let path = root.path().join("Mob Psycho 100").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"video").unwrap();
        }
        let cfg = Config {
            media_root: root.path().display().to_string(),
            ..Default::default()
        };
        save_config(&fx.db, &cfg).await.unwrap();
        let mut node = media(21507, None, "Mob Psycho 100");
        node["title"]["english"] = json!("Mob Psycho 100");
        node["format"] = json!("TV");
        node["episodes"] = json!(12);
        node["seasonYear"] = json!(2016);
        node["relations"]["edges"] = json!([{
            "relationType": "SEQUEL",
            "node": {
                "id": 101338,
                "idMal": null,
                "title": { "romaji": "Mob Psycho 100 II", "english": null, "native": null },
                "format": "TV",
                "status": "FINISHED",
                "episodes": 13,
                "coverImage": { "large": null },
                "type": "ANIME",
                "seasonYear": 2019
            }
        }]);
        anilist_has(&fx.mock, 21507, node).await;

        let Json(answer) = add_series(
            State(fx.state.clone()),
            form(json!({ "anilist_id": 21507, "monitor_mode": mode })),
        )
        .await
        .expect("the add");
        let id = answer["id"].as_i64().unwrap();

        let monitored = || async {
            monitoring::get_monitored_episode_numbers(&fx.db, id)
                .await
                .unwrap()
        };
        let tagged = || async {
            let tags = episode_tags::get_for_series(&fx.db, id).await.unwrap();
            let mut episodes: Vec<i32> = tags.into_keys().collect();
            episodes.sort_unstable();
            episodes
        };
        for _ in 0..100 {
            if monitored().await == expected && tagged().await.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Anything still on its way would only add to them.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(monitored().await, expected, "{mode}");
        assert_eq!(tagged().await, [5, 9], "{mode}");
        ryokan::services::anibridge::clear_cache_for_tests().await;
    }
}

/// Ryokan stops while the metadata of a new series is still on its way.
/// The next start finishes the add: the guessed monitor rows are decided
/// and the numbering offset is known, with no Refresh and scan.
#[tokio::test]
async fn an_add_cut_short_by_a_stop_is_finished_at_the_next_start() {
    use ryokan::models::monitoring::{self, MonitorMode};
    let fx = fixture().await;
    let mut node = media(41031, None, "Cut Short");
    node["format"] = json!("TV");
    node["status"] = json!("RELEASING");
    node["episodes"] = json!(12);
    node["endDate"] = json!({ "year": null });
    node["nextAiringEpisode"] = json!({
        "episode": 5,
        "airingAt": ryokan::services::datetime::now_unix() + 3600,
    });
    // AniList takes its time, and Ryokan stops meanwhile.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"id\":41031"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "Media": node.clone() } }))
                .set_delay(std::time::Duration::from_secs(60)),
        )
        .mount(&fx.mock)
        .await;
    let id = seed_series(&fx.db, 41031, "Cut Short").await;
    sqlx::query(
        "UPDATE series SET format = 'TV', status = 'RELEASING', episodes = 12 WHERE id = ?",
    )
    .bind(id)
    .execute(&fx.db)
    .await
    .unwrap();
    ryokan::services::monitoring::set_mode(&fx.db, id, MonitorMode::Missing, Some(true))
        .await
        .unwrap();
    let monitored = || monitoring::get_monitored_episode_numbers(&fx.db, id);
    assert_eq!(monitored().await.unwrap(), (1..=12).collect::<Vec<_>>());
    // A series added long ago is not touched by any of this.
    let old = seed_series(&fx.db, 41032, "Settled Long Ago").await;

    let row = series::get_by_id(&fx.db, id).await.unwrap().unwrap();
    let task = library_add::start_hydration_tracked(&fx.state, &row);
    let waiting = async {
        while series::with_hydration_pending(&fx.db)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .expect("the add says it is under way");
    task.abort();
    let _ = task.await;
    assert_eq!(monitored().await.unwrap(), (1..=12).collect::<Vec<_>>());

    // The next start, with the same database.
    fx.mock.reset().await;
    anilist::reset_state_for_tests();
    anilist_has(&fx.mock, 41031, node).await;
    let state = build_test_app_state(fx.db.clone(), None);
    let resumed = library_add::resume_hydration(&state).await;
    assert_eq!(resumed.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [id]);
    for (_, task) in resumed {
        task.await.expect("the metadata task");
    }
    assert_eq!(
        monitored().await.unwrap(),
        [1, 2, 3, 4],
        "Missing Episodes: what has aired"
    );
    let known: i64 = sqlx::query_scalar("SELECT cumulative_offset_known FROM series WHERE id = ?")
        .bind(id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
    assert_eq!(known, 1);
    assert_ne!(old, id);

    // Done, so another start has nothing to do.
    assert!(library_add::resume_hydration(&state).await.is_empty());
}

/// Ryokan stops while a new series still waits for its metadata. The search
/// that was to follow is made after the next start, and only once.
#[tokio::test]
async fn the_search_after_an_add_survives_a_restart() {
    use ryokan::models::config::{Config, save_config};
    use ryokan::models::monitoring::MonitorMode;
    use ryokan::test_support::IdleClient;
    use series::OwedSearch;
    use std::time::Duration;

    // A series for each: the first one's later searches go to the second one's
    // server.
    for (owed, al_id, title) in [
        (OwedSearch::Chosen, 41050, "Chosen Late"),
        (OwedSearch::Requested, 41053, "Requested Late"),
    ] {
        let fx = fixture().await;
        unsafe {
            std::env::set_var("RYOKAN_NYAA_API_BASE", fx.mock.uri());
        }
        save_config(&fx.db, &Config::default()).await.unwrap();
        let mut node = media(al_id, None, title);
        node["format"] = json!("TV");
        node["episodes"] = json!(12);
        Mock::given(method("POST"))
            .and(body_string_contains(format!("\"id\":{al_id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "data": { "Media": node.clone() } }))
                    .set_delay(Duration::from_secs(60)),
            )
            .mount(&fx.mock)
            .await;
        let id = seed_series(&fx.db, al_id, title).await;
        ryokan::services::monitoring::set_mode(&fx.db, id, MonitorMode::Missing, Some(true))
            .await
            .unwrap();
        let row = series::get_by_id(&fx.db, id).await.unwrap().unwrap();
        // As an add leaves it, until the stop.
        let task = library_add::start_hydration_tracked(&fx.state, &row);
        series::set_owed_search(&fx.db, id, Some(owed))
            .await
            .unwrap();
        while !is_pending(&fx.db).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        let _ = task.await;

        fx.mock.reset().await;
        anilist::reset_state_for_tests();
        anilist_has(&fx.mock, al_id, node).await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html></html>"))
            .mount(&fx.mock)
            .await;
        let word = title.split(' ').next().unwrap();
        let searches = async || {
            let requests = fx.mock.received_requests().await.unwrap();
            requests
                .iter()
                .filter(|request| request.method == wiremock::http::Method::GET)
                .filter(|request| request.url.query().unwrap_or("").contains(word))
                .count()
        };
        let restarted =
            || build_test_app_state(fx.db.clone(), Some(std::sync::Arc::new(IdleClient)));
        ryokan::handlers::library::crud::resume_adds(&restarted()).await;
        let searched = async {
            while searches().await == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), searched)
            .await
            .unwrap_or_else(|_| panic!("{owed:?}: nothing was searched"));
        assert!(!is_pending(&fx.db).await, "{owed:?}: after its metadata");
        assert_eq!(series::owed_searches(&fx.db).await.unwrap(), []);
    }
}

/// The add itself puts its search on record, and one that chose none has
/// none to make up.
#[tokio::test]
async fn an_add_puts_its_search_on_record() {
    let fx = fixture().await;
    for (id, mode, owed) in [
        (41051, Some("missing"), Some(series::OwedSearch::Chosen)),
        (41052, None, None),
    ] {
        let node = media(id, None, &format!("On Record {id}"));
        let answer = json!({ "data": { "Media": node } });
        // The add's own look, then the metadata, which doesn't come.
        Mock::given(method("POST"))
            .and(body_string_contains(format!("\"id\":{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
            .up_to_n_times(1)
            .mount(&fx.mock)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains(format!("\"id\":{id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(answer)
                    .set_delay(std::time::Duration::from_secs(60)),
            )
            .mount(&fx.mock)
            .await;
        let mut body = json!({ "anilist_id": id });
        if let Some(mode) = mode {
            body["monitor_mode"] = json!(mode);
        }
        let Json(answer) = add_series(State(fx.state.clone()), form(body))
            .await
            .expect("the add");
        let row = answer["id"].as_i64().unwrap();
        let on_record = series::owed_searches(&fx.db).await.unwrap();
        let on_record = on_record.iter().find(|(id, _)| *id == row);
        assert_eq!(on_record.map(|(_, owed)| *owed), owed, "{mode:?}");
    }
}

const SOON: std::time::Duration = std::time::Duration::from_millis(1);

/// A TV series of 12 episodes, `id` on AniList, added with every episode
/// monitored as a guess.
async fn just_added(fx: &Fixture, id: i64, mal: Option<i64>, title: &str) -> series::Series {
    let row_id = seed_series(&fx.db, id, title).await;
    sqlx::query("UPDATE series SET format = 'TV', episodes = 12, mal_id = ? WHERE id = ?")
        .bind(mal)
        .bind(row_id)
        .execute(&fx.db)
        .await
        .unwrap();
    ryokan::services::monitoring::set_mode(
        &fx.db,
        row_id,
        ryokan::models::monitoring::MonitorMode::Missing,
        Some(true),
    )
    .await
    .unwrap();
    series::get_by_id(&fx.db, row_id).await.unwrap().unwrap()
}

/// AniList has `id` as a series that has aired four of 12 episodes.
async fn anilist_has_running(mock: &MockServer, id: i64, title: &str) {
    let mut node = media(id, None, title);
    node["format"] = json!("TV");
    node["status"] = json!("RELEASING");
    node["episodes"] = json!(12);
    node["endDate"] = json!({ "year": null });
    node["nextAiringEpisode"] = json!({
        "episode": 5,
        "airingAt": ryokan::services::datetime::now_unix() + 3600,
    });
    anilist_has(mock, id, node).await;
}

/// How often AniList was asked for the entry `id`.
async fn asked_for(mock: &MockServer, id: i64) -> usize {
    let requests = mock.received_requests().await.unwrap();
    let selector = format!("\"id\":{id}");
    requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body))
        .filter(|body| body.contains("Media(id") && body.contains(&selector))
        .count()
}

async fn is_pending(db: &SqlitePool) -> bool {
    !series::with_hydration_pending(db).await.unwrap().is_empty()
}

async fn start_is_known(db: &SqlitePool, id: i64) -> bool {
    series::absolute_offset_if_known(db, id)
        .await
        .unwrap()
        .is_some()
}

/// AniList throttles the first fetch of a new series. It is made again when
/// the cooldown is over, not before, and what follows an add waits for it.
#[tokio::test]
async fn a_throttled_first_fetch_is_made_again_after_the_cooldown() {
    let fx = fixture().await;
    Mock::given(method("POST"))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .mount(&fx.mock)
        .await;
    anilist_has_running(&fx.mock, 41040, "Throttled Add").await;
    let row = just_added(&fx, 41040, None, "Throttled Add").await;

    let started = std::time::Instant::now();
    library_add::start_hydration_with_waits_for_tests(&fx.state, &row, &[SOON, SOON])
        .await
        .expect("the metadata task");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(3),
        "asked again {:?} after a 429 that said to wait",
        started.elapsed()
    );
    assert_eq!(asked_for(&fx.mock, 41040).await, 2);
    assert!(start_is_known(&fx.db, row.id).await);
    assert!(!is_pending(&fx.db).await);
    assert_eq!(
        ryokan::models::monitoring::get_monitored_episode_numbers(&fx.db, row.id)
            .await
            .unwrap(),
        [1, 2, 3, 4],
        "what has aired"
    );
}

/// No provider ever answers: a few more tries, then none. The next start
/// begins again.
#[tokio::test]
async fn a_fetch_no_provider_answers_is_given_up() {
    let fx = fixture().await;
    let row = just_added(&fx, 41041, None, "Nobody Answers").await;
    library_add::start_hydration_with_waits_for_tests(&fx.state, &row, &[SOON, SOON])
        .await
        .expect("the metadata task");
    assert_eq!(asked_for(&fx.mock, 41041).await, 3);
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(asked_for(&fx.mock, 41041).await, 3);
    assert!(is_pending(&fx.db).await);
    assert!(!start_is_known(&fx.db, row.id).await);
}

/// AniList is down and MAL stands in. What follows the add goes by MAL's
/// data at once, and AniList is asked again for what MAL cannot say.
#[tokio::test]
async fn anilist_is_asked_again_after_mal_stood_in_for_it() {
    let fx = fixture().await;
    Mock::given(method("POST"))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .mount(&fx.mock)
        .await;
    anilist_has_running(&fx.mock, 41042, "Stand In").await;
    mal_has(&fx.mock, 51042, "Stand In", None).await;
    let row = just_added(&fx, 41042, Some(51042), "Stand In").await;

    library_add::start_hydration_with_waits_for_tests(&fx.state, &row, &[SOON])
        .await
        .expect("the metadata task");
    let cached = async || {
        ryokan::models::metadata_cache::get_by_series_id(&fx.db, row.id)
            .await
            .unwrap()
            .expect("a cached detail")
            .detail
            .id
    };
    assert_eq!(cached().await, -51042, "MAL's");
    assert!(!start_is_known(&fx.db, row.id).await);
    for _ in 0..100 {
        if start_is_known(&fx.db, row.id).await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(start_is_known(&fx.db, row.id).await);
    assert_eq!(cached().await, 41042, "AniList's");
}

/// The series is removed before the next try: nothing is fetched for it.
#[tokio::test]
async fn a_removed_series_is_not_fetched_again() {
    const WAITS: &[std::time::Duration] = &[std::time::Duration::from_secs(1), SOON];
    let fx = fixture().await;
    let row = just_added(&fx, 41043, None, "Removed Again").await;
    let task = library_add::start_hydration_with_waits_for_tests(&fx.state, &row, WAITS);
    while asked_for(&fx.mock, 41043).await == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    series::remove(&fx.db, row.id).await.unwrap();
    task.await.expect("the metadata task");
    assert_eq!(asked_for(&fx.mock, 41043).await, 1);
}

#[tokio::test]
async fn adding_by_anilist_id_writes_the_series_from_anilists_data() {
    let fx = fixture().await;
    anilist_has(&fx.mock, 41014, media(41014, Some(51014), "Handler Add")).await;

    let Json(answer) = add_series(
        State(fx.state.clone()),
        form(json!({ "anilist_id": 41014 })),
    )
    .await
    .expect("the add");
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["created"], true);
    assert_eq!(answer["anilist_id"], 41014);
    assert_eq!(answer["mal_id"], 51014);
    assert_eq!(answer["title"], "Handler Add EN");

    let row = series::get_by_anilist_id(&fx.db, 41014)
        .await
        .unwrap()
        .expect("the series row");
    assert_eq!(answer["id"], row.id);
    assert_eq!(row.title, "Handler Add EN");
    assert_eq!(row.title_romaji, "Handler Add");
    assert_eq!(row.mal_id, Some(51014));
    assert_eq!(row.format, "MOVIE");
    assert_eq!(row.status, "FINISHED");
    assert_eq!(row.episodes, Some(1));
    assert!(
        row.folder_name.contains("Handler Add"),
        "the folder is named from AniList's title, not from anything the caller sent: {}",
        row.folder_name
    );
}

#[tokio::test]
async fn adding_by_mal_id_writes_the_anilist_entry_and_a_second_add_finds_it() {
    let fx = fixture().await;
    anilist_lists_for_mal(
        &fx.mock,
        51015,
        vec![media(41015, Some(51015), "MAL Handler Add")],
    )
    .await;
    anilist_has(
        &fx.mock,
        41015,
        media(41015, Some(51015), "MAL Handler Add"),
    )
    .await;

    let Json(first) = add_series(State(fx.state.clone()), form(json!({ "mal_id": 51015 })))
        .await
        .expect("the add");
    assert_eq!(first["created"], true);
    assert_eq!(first["anilist_id"], 41015);
    assert_eq!(first["mal_id"], 51015);

    let Json(second) = add_series(State(fx.state.clone()), form(json!({ "mal_id": 51015 })))
        .await
        .expect("the same add again");
    assert_eq!(second["created"], false);
    assert_eq!(second["id"], first["id"]);
    assert_eq!(count_series(&fx.db).await, 1);
}

/// Steel Ball Run as it is added while AniList is down: one MAL-only
/// series for the whole MAL entry, with a folder of its own.
async fn seed_mal_only_steel_ball_run(db: &SqlitePool) -> i64 {
    let id = seed_series(db, -61469, "Steel Ball Run: JoJo no Kimyou na Bouken").await;
    sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = ?")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    id
}

/// AniList splits MAL 61469 in two. Adding one of the parts makes a series
/// of its own; the MAL-only series keeps its id, name, folder and files,
/// which are numbered through both parts.
#[tokio::test]
async fn adding_one_part_of_a_split_mal_entry_leaves_the_mal_series_alone() {
    let fx = fixture().await;
    let first = "STEEL BALL RUN: JoJo no Kimyou na Bouken - 1st STAGE";
    let second = "STEEL BALL RUN: JoJo no Kimyou na Bouken - 2nd & 3rd STAGE";
    let parts = || {
        vec![
            media(190327, Some(61469), first),
            media(210482, Some(61469), second),
        ]
    };
    anilist_has(&fx.mock, 190327, parts().remove(0)).await;
    anilist_has(&fx.mock, 210482, parts().remove(1)).await;
    anilist_lists_for_mal(&fx.mock, 61469, parts()).await;
    let mal_only = seed_mal_only_steel_ball_run(&fx.db).await;

    let mut added = Vec::new();
    for anilist_id in [210482, 190327] {
        let Json(answer) = add_series(
            State(fx.state.clone()),
            form(json!({ "anilist_id": anilist_id })),
        )
        .await
        .expect("an add of one part");
        assert_eq!(answer["created"], true, "{answer}");
        assert_eq!(answer["anilist_id"], anilist_id, "{answer}");
        let id = answer["id"].as_i64().unwrap();
        assert_ne!(id, mal_only);
        added.push(series::get_by_id(&fx.db, id).await.unwrap().unwrap());
    }
    assert_eq!(count_series(&fx.db).await, 3);

    let kept = series::get_by_id(&fx.db, mal_only).await.unwrap().unwrap();
    assert_eq!(kept.anilist_id, -61469);
    assert_eq!(kept.title, "Steel Ball Run: JoJo no Kimyou na Bouken");
    assert_eq!(kept.folder_name, "Steel Ball Run: JoJo no Kimyou na Bouken");
    assert!(added.iter().all(|row| row.folder_name != kept.folder_name));
    // Its episodes are the MAL series' too, under other numbers.
    assert!(added.iter().all(|row| row.monitor_mode == "none"));

    // Told once, not once for each part.
    let told: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' \
         AND message LIKE 'Steel Ball Run: JoJo no Kimyou na Bouken stays a MyAnimeList series%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(told, 1);
}

/// What the split check must not change: a MAL-only series that is one
/// AniList entry becomes that entry, folder and all. So does one AniList
/// gives no answer about.
#[tokio::test]
async fn adding_the_anilist_entry_of_a_mal_series_still_promotes_it() {
    let fx = fixture().await;
    let node = media(41041, Some(51041), "One Entry");
    anilist_has(&fx.mock, 41041, node.clone()).await;
    anilist_lists_for_mal(&fx.mock, 51041, vec![node]).await;
    anilist_has(&fx.mock, 41052, media(41052, Some(51052), "No Answer")).await;

    for (anilist_id, mal_id, folder) in [(41041, 51041, "One Folder"), (41052, 51052, "No Folder")]
    {
        let mal_only = seed_series(&fx.db, -mal_id, folder).await;
        sqlx::query("UPDATE series SET mal_id = ? WHERE id = ?")
            .bind(mal_id)
            .bind(mal_only)
            .execute(&fx.db)
            .await
            .unwrap();
        let Json(answer) = add_series(
            State(fx.state.clone()),
            form(json!({ "anilist_id": anilist_id })),
        )
        .await
        .expect("an add");
        assert_eq!(answer["created"], false, "{answer}");
        assert_eq!(answer["id"], mal_only, "{answer}");
        let row = series::get_by_id(&fx.db, mal_only).await.unwrap().unwrap();
        assert_eq!(row.anilist_id, anilist_id);
        assert_eq!(row.folder_name, folder);
    }
    assert_eq!(count_series(&fx.db).await, 2);
}

#[tokio::test]
async fn what_cannot_be_looked_up_is_refused_with_its_own_status_and_adds_nothing() {
    let fx = fixture().await;
    anilist_lists_for_mal(
        &fx.mock,
        51016,
        vec![
            media(41016, Some(51016), "Part One"),
            media(41997, Some(51016), "Part Two"),
        ],
    )
    .await;
    let Err((status, message)) =
        add_series(State(fx.state.clone()), form(json!({ "mal_id": 51016 }))).await
    else {
        panic!("a split MAL entry was added");
    };
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(message.contains("41997"), "{message}");

    // Everything else AniList is asked now fails.
    anilist_answers(&fx.mock, 500).await;
    let Err((status, _)) = add_series(
        State(fx.state.clone()),
        form(json!({ "anilist_id": 41017 })),
    )
    .await
    else {
        panic!("added with AniList down and no MAL id");
    };
    assert_eq!(status, StatusCode::BAD_GATEWAY);

    assert_eq!(count_series(&fx.db).await, 0);
}

#[tokio::test]
async fn a_missing_entry_is_a_404_and_a_throttled_anilist_a_503() {
    let fx = fixture().await;
    anilist_answers(&fx.mock, 404).await;
    let Err((status, _)) = add_series(
        State(fx.state.clone()),
        form(json!({ "anilist_id": 41018 })),
    )
    .await
    else {
        panic!("added an entry AniList does not have");
    };
    assert_eq!(status, StatusCode::NOT_FOUND);

    let fx = {
        drop(fx);
        fixture().await
    };
    anilist_answers(&fx.mock, 429).await;
    let Err((status, _)) = add_series(
        State(fx.state.clone()),
        form(json!({ "anilist_id": 41019 })),
    )
    .await
    else {
        panic!("added while AniList was throttling");
    };
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(count_series(&fx.db).await, 0);
    anilist::reset_state_for_tests();
}
