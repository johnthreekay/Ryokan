//! A film trilogy pack grabbed for one of its films while qBittorrent is
//! slow to get its file list, from the Grab click to the library.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use ryokan::AppState;
use ryokan::handlers::library::search::grab_batch_result;
use ryokan::models::{grabbed_torrents, metadata_cache};
use ryokan::services::anilist::{AnimeDetail, RelatedEntry};
use ryokan::services::download_client::qbittorrent::QbitClient;
use ryokan::services::post_processing;
use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const HASH: &str = "807a6cfa00112233445566778899aabbccddeeff";
const TITLE: &str = "[smol] Monogatari (Season 9) (BD 1080p 1920x816 HEVC Opus) | Kizumonogatari";
const FILMS: [&str; 3] = [
    "[smol] Monogatari - S09E01 - Kizumonogatari (BD 1080p 1920x816 HEVC Opus).mkv",
    "[smol] Monogatari - S09E02 - Kizumonogatari (BD 1080p 1920x816 HEVC Opus).mkv",
    "[smol] Monogatari - S09E03 - Kizumonogatari (BD 1080p 1920x816 HEVC Opus).mkv",
];

/// qBittorrent 5.3 as far as one add goes: `torrents/add` answers before
/// the link or the metadata is fetched, no file is known until it is, and
/// `stopCondition=MetadataReceived` then stops it before any file
/// downloads. A file downloads at once when the torrent runs with it
/// ticked, and stays on disk when unticked later.
struct SlowQbit {
    link_takes: Duration,
    save_path: PathBuf,
    torrent: Mutex<Option<Torrent>>,
}

struct Torrent {
    added: Instant,
    category: String,
    held: bool,
    started: bool,
    priorities: [i64; 3],
}

impl SlowQbit {
    fn answer(&self, request: &Request) -> ResponseTemplate {
        let ok = ResponseTemplate::new(200).set_body_string("Ok.");
        let body = String::from_utf8_lossy(&request.body).replace('+', " ");
        let form: HashMap<String, String> = body
            .split('&')
            .filter_map(|field| field.split_once('='))
            .map(|(k, v)| (k.to_string(), urlencoding::decode(v).unwrap().into_owned()))
            .collect();
        let mut torrent = self.torrent.lock().unwrap();
        if request.url.path() == "/api/v2/torrents/add" {
            *torrent = Some(Torrent {
                added: Instant::now(),
                category: form["category"].clone(),
                held: form.get("stopCondition").map(String::as_str) == Some("MetadataReceived"),
                started: false,
                priorities: [1; 3],
            });
            return ok;
        }
        let listed = torrent
            .as_mut()
            .filter(|t| t.added.elapsed() >= self.link_takes);
        let answer = match (request.url.path(), listed) {
            ("/api/v2/torrents/info", None) => ResponseTemplate::new(200).set_body_json(json!([])),
            ("/api/v2/torrents/info", Some(t)) => {
                ResponseTemplate::new(200).set_body_json(json!([self.info(t)]))
            }
            ("/api/v2/torrents/files", None) => ResponseTemplate::new(404),
            ("/api/v2/torrents/files", Some(t)) => {
                ResponseTemplate::new(200).set_body_json(self.files(t))
            }
            ("/api/v2/torrents/filePrio", Some(t)) => {
                for id in form["id"].split('|') {
                    t.priorities[id.parse::<usize>().unwrap()] = form["priority"].parse().unwrap();
                }
                ok
            }
            ("/api/v2/torrents/start", Some(t)) => {
                t.started = true;
                ok
            }
            // A start before the link is in changes nothing.
            _ => ok,
        };
        if let Some(t) = torrent
            .as_ref()
            .filter(|t| t.added.elapsed() >= self.link_takes && (t.started || !t.held))
        {
            for (i, name) in FILMS.iter().enumerate() {
                let path = self.save_path.join(name);
                if t.priorities[i] != 0 && !path.exists() {
                    std::fs::write(path, name).unwrap();
                }
            }
        }
        answer
    }

    fn info(&self, t: &Torrent) -> Value {
        let done = (0..3).all(|i| t.priorities[i] == 0 || self.save_path.join(FILMS[i]).exists());
        json!({
            "hash": HASH,
            "name": "[smol] Kizumonogatari (BD 1080p HEVC Opus)",
            "size": 3,
            "progress": if done { 1.0 } else { 0.0 },
            "dlspeed": 0,
            "state": if done { "stalledUP" } else { "stoppedDL" },
            "category": t.category,
            "eta": 0,
            "save_path": self.save_path,
            "content_path": self.save_path,
        })
    }

    fn files(&self, t: &Torrent) -> Value {
        (0..3)
            .map(|i| {
                json!({
                    "name": FILMS[i],
                    "size": FILMS[i].len(),
                    "progress": if self.save_path.join(FILMS[i]).exists() { 1.0 } else { 0.0 },
                    "priority": t.priorities[i],
                })
            })
            .collect()
    }
}

struct Shared(Arc<SlowQbit>);

impl Respond for Shared {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.answer(request)
    }
}

/// One film of the trilogy as AniList has it.
struct Film {
    id: i64,
    romaji: &'static str,
    english: &'static str,
    year: i32,
}

const PARTS: [Film; 3] = [
    Film {
        id: 9260,
        romaji: "Kizumonogatari I: Tekketsu-hen",
        english: "Kizumonogatari Part 1: Tekketsu",
        year: 2016,
    },
    Film {
        id: 21399,
        romaji: "Kizumonogatari II: Nekketsu-hen",
        english: "Kizumonogatari Part 2: Nekketsu",
        year: 2016,
    },
    Film {
        id: 21400,
        romaji: "Kizumonogatari III: Reiketsu-hen",
        english: "Kizumonogatari Part 3: Reiketsu",
        year: 2017,
    },
];

fn detail(part: usize) -> AnimeDetail {
    let relation = |other: usize, relation_type: &str| RelatedEntry {
        id: PARTS[other].id,
        id_mal: None,
        title_romaji: PARTS[other].romaji.to_string(),
        title_english: PARTS[other].english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "MOVIE".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(1),
        relation_type: relation_type.to_string(),
        season_year: Some(PARTS[other].year),
        media_type: "ANIME".to_string(),
    };
    let mut relations = Vec::new();
    if part > 0 {
        relations.push(relation(part - 1, "PREQUEL"));
    }
    if part < 2 {
        relations.push(relation(part + 1, "SEQUEL"));
    }
    AnimeDetail {
        is_adult: false,
        id: PARTS[part].id,
        id_mal: None,
        title_romaji: PARTS[part].romaji.to_string(),
        title_english: PARTS[part].english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "MOVIE".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(1),
        duration: Some(68),
        season: String::new(),
        season_year: Some(PARTS[part].year),
        end_year: Some(PARTS[part].year),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations,
    }
}

/// What each video below `dir` holds. The fake writes a file's own name.
fn videos(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(videos(&path));
        } else if path.extension().is_some_and(|ext| ext == "mkv") {
            found.push(std::fs::read_to_string(&path).unwrap());
        }
    }
    found.sort();
    found
}

/// `run_once` does nothing while another one runs in the process.
static IMPORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A link only qBittorrent can fetch: the add waits for the torrent.
#[tokio::test]
async fn a_pack_whose_link_is_slow_still_brings_only_its_own_film() {
    brings_only_its_own_film(Some("http://127.0.0.1:9/download/1.torrent")).await;
}

/// A magnet: the grab doesn't wait, and is narrowed when the list comes.
#[tokio::test]
async fn a_pack_whose_metadata_is_slow_still_brings_only_its_own_film() {
    brings_only_its_own_film(None).await;
}

/// Parts 2 and 3 in the library, and a qBittorrent.
struct Setup {
    state: AppState,
    qbit: Arc<SlowQbit>,
    media_root: tempfile::TempDir,
    downloads: tempfile::TempDir,
    _server: MockServer,
}

async fn trilogy_in_the_library(link_takes: Duration) -> Setup {
    // Nothing here is to reach a provider.
    for base in [
        "RYOKAN_ANILIST_API_BASE",
        "JIKAN_API_BASE",
        "RYOKAN_KITSU_API_BASE",
        "RYOKAN_NYAA_API_BASE",
    ] {
        unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
    }
    let media_root = tempfile::tempdir().unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode, \
         auto_redownload_failed) VALUES (1, 1, ?, 'hardlink', 0)",
    )
    .bind(media_root.path().to_string_lossy().to_string())
    .execute(&db)
    .await
    .unwrap();
    // Part 3 is in the library too, so a film can land in the wrong one.
    for part in [1, 2] {
        let id = seed_series(&db, PARTS[part].id, PARTS[part].english).await;
        sqlx::query(
            "UPDATE series SET title_romaji = ?, title_english = ?, format = 'MOVIE', \
             episodes = 1, folder_name = ? WHERE id = ?",
        )
        .bind(PARTS[part].romaji)
        .bind(PARTS[part].english)
        .bind(format!("Part {}", part + 1))
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        metadata_cache::upsert(&db, id, PARTS[part].id, None, &detail(part))
            .await
            .unwrap();
    }

    let qbit = Arc::new(SlowQbit {
        link_takes,
        save_path: downloads.path().to_path_buf(),
        torrent: Mutex::new(None),
    });
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(Shared(qbit.clone()))
        .mount(&server)
        .await;
    let client = QbitClient::new(&server.uri(), "admin", "pass", "ryokan");
    let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
    Setup {
        state,
        qbit,
        media_root,
        downloads,
        _server: server,
    }
}

/// The pack picked from Part 2's batch list.
async fn grab_for_part_2(state: &AppState, link: Option<&str>) -> Value {
    let answer = grab_batch_result(
        State(state.clone()),
        UrlPath(PARTS[1].id),
        Json(json!({
            "url": format!("magnet:?xt=urn:btih:{HASH}"),
            "torrent": link,
            "title": TITLE,
            "group": "smol",
            "resolution": "1080p",
            "info_hash": HASH,
            "size_bytes": 23_800_000_000_i64,
        })),
    )
    .await
    .expect("the grab is taken");
    assert_eq!(answer.0["ok"], json!(true));
    answer.0
}

async fn brings_only_its_own_film(link: Option<&str>) {
    let Setup {
        state,
        media_root,
        downloads,
        _server,
        ..
    } = trilogy_in_the_library(Duration::from_secs(13)).await;
    let db = state.db.clone();
    grab_for_part_2(&state, link).await;

    // The link comes in, the client downloads, and the import runs.
    let deadline = Instant::now() + Duration::from_secs(20);
    while videos(downloads.path()).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    {
        let _alone = IMPORT.lock().await;
        post_processing::run_once(&state).await;
    }

    assert_eq!(videos(downloads.path()), [FILMS[1]], "downloaded");
    assert_eq!(
        videos(&media_root.path().join("Part 2")),
        [FILMS[1]],
        "Part 2's folder holds Part 2's film"
    );
    assert_eq!(
        videos(&media_root.path().join("Part 3")),
        Vec::<String>::new(),
        "Part 3 was not grabbed"
    );
    let left = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert!(left.is_empty(), "the grab is imported");
}

/// The pack deleted in qBittorrent, files and all, and grabbed again two
/// seconds later, when its first grab still reads as downloading.
#[tokio::test]
async fn a_pack_deleted_in_qbittorrent_and_grabbed_again_brings_only_its_own_film() {
    for link in [None, Some("http://127.0.0.1:9/download/1.torrent")] {
        let setup = trilogy_in_the_library(Duration::ZERO).await;
        let db = &setup.state.db;
        let first = grab_for_part_2(&setup.state, link).await;
        assert_eq!(first["selective_files"], json!([1]));
        assert_eq!(videos(setup.downloads.path()), [FILMS[1]]);
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-20 seconds')")
            .execute(db)
            .await
            .unwrap();

        // An open page has just listed the downloads.
        let client = setup.state.default_download_client().await.unwrap();
        assert_eq!(client.list_scoped().await.unwrap().len(), 1);
        *setup.qbit.torrent.lock().unwrap() = None;
        std::fs::remove_file(setup.downloads.path().join(FILMS[1])).unwrap();
        let again = grab_for_part_2(&setup.state, link).await;

        assert_eq!(again["selective_files"], json!([1]), "link: {link:?}");
        assert_eq!(again["already_in"], Value::Null, "link: {link:?}");
        assert_eq!(videos(setup.downloads.path()), [FILMS[1]], "link: {link:?}");
        let states: Vec<String> =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents ORDER BY id")
                .fetch_all(db)
                .await
                .unwrap();
        assert_eq!(states, ["removed", "pending"], "link: {link:?}");
    }
}
