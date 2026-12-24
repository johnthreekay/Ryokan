use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::models::grabbed_torrents::{ChosenBy, GrabAhead};
use crate::services::download_client::AddOutcome;
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

const HASH: &str = "807a6cfa00112233445566778899aabbccddeeff";
const PACK: &str = "[smol] Monogatari (Season 9) (BD 1080p 1920x816 HEVC Opus)";

fn films() -> Vec<DownloadFile> {
    (1..=3)
        .map(|n| DownloadFile {
            name: format!(
                "[smol] Monogatari - S09E0{n} - Kizumonogatari (BD 1080p 1920x816 HEVC Opus).mkv"
            ),
            size: 13,
            progress: 0.0,
            wanted: true,
        })
        .collect()
}

/// What the narrowing add answers.
#[derive(Clone, Copy)]
enum Add {
    NoListYet,
    Fails,
    BadLink,
    NeverAnswers,
    /// Narrows at once, as with a list that is in.
    Narrows,
}

struct PackClient {
    add: Add,
    /// What a plain add answers when it is no success.
    refuses: Option<&'static str>,
    /// The hash a plain add finds in the release, when it is another.
    holds: Option<&'static str>,
    files: Mutex<Vec<DownloadFile>>,
    fails_to_narrow: Mutex<bool>,
    /// Every call that changes the client, in order.
    calls: Mutex<Vec<String>>,
}

impl PackClient {
    fn new(add: Add, files: Vec<DownloadFile>) -> Arc<Self> {
        Arc::new(Self {
            add,
            refuses: None,
            holds: None,
            files: Mutex::new(files),
            fails_to_narrow: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn called(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl crate::test_support::FakeClient for PackClient {
    async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
        self.called("add".into());
        match self.refuses {
            Some(e) => Err(e.into()),
            None => Ok(AddOutcome::Added),
        }
    }
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        let outcome = crate::test_support::FakeClient::add_torrent(self, url, hash).await?;
        Ok((outcome, self.holds.unwrap_or(hash).to_string()))
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        self.called("narrowing add".into());
        match self.add {
            Add::Narrows => {
                let mut files = self.files.lock().unwrap();
                let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
                let kept = pick(&names).expect("a file to keep");
                let first = files.iter().all(|f| f.wanted);
                for (i, file) in files.iter_mut().enumerate() {
                    file.wanted = kept.contains(&i) || !first && file.wanted;
                }
                Ok(SelectiveOutcome::Filtered(kept))
            }
            Add::NoListYet => Ok(SelectiveOutcome::AwaitingFiles),
            Add::Fails => Err("connection reset".into()),
            Add::BadLink => Err(download_client::link_error("it answered with status 404")),
            Add::NeverAnswers => std::future::pending().await,
        }
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(self.files.lock().unwrap().clone())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        self.called("start".into());
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        ids: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        if *self.fails_to_narrow.lock().unwrap() {
            return Err("HTTP 500".into());
        }
        self.called(format!("{} {ids:?}", if wanted { "take" } else { "skip" }));
        let mut files = self.files.lock().unwrap();
        for &i in ids {
            files[i].wanted = wanted;
        }
        Ok(())
    }
}

fn part_two() -> AnimeDetail {
    AnimeDetail {
        is_adult: false,
        id: 21399,
        id_mal: None,
        title_romaji: "Kizumonogatari II: Nekketsu-hen".to_string(),
        title_english: "Kizumonogatari Part 2: Nekketsu".to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "MOVIE".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(1),
        duration: Some(68),
        season: String::new(),
        season_year: Some(2016),
        end_year: Some(2016),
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
        relations: Vec::new(),
    }
}

fn to(detail: &AnimeDetail) -> Option<NarrowTo<'_>> {
    Some(NarrowTo {
        detail,
        comes_whole: false,
    })
}

/// Part 2 in the library, with or without its details cached.
async fn library(client: &Arc<PackClient>, cached: bool) -> (AppState, i64) {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 21399, "Kizumonogatari Part 2: Nekketsu").await;
    if cached {
        metadata_cache::upsert(&db, series_id, 21399, None, &part_two())
            .await
            .unwrap();
    }
    let state = build_test_app_state(db, Some(client.clone() as Arc<dyn DownloadClient>));
    (state, series_id)
}

async fn row_ahead(db: &SqlitePool, series_id: i64) -> AheadGrab {
    AheadGrab::write(
        db,
        GrabAhead {
            usenet_post: None,
            hash: HASH,
            torrent_name: PACK,
            series_id,
            is_batch: true,
            download_client_id: Some(1),
            source_url: "https://nyaa.example/download/1.torrent",
            chosen_by: ChosenBy::Person,
            indexer_id: None,
        },
    )
    .await
}

/// A grab that still owes its narrowing, as a restart leaves it.
async fn owed_grab(db: &SqlitePool, series_id: i64) -> i64 {
    let id = grabbed_torrents::record_grab(db, HASH, PACK, series_id, &[1], true)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_narrowing_owed(db, id, true)
        .await
        .unwrap();
    id
}

async fn add_pack(
    db: &SqlitePool,
    client: &PackClient,
    ahead: &AheadGrab,
) -> Result<Added, String> {
    let detail = part_two();
    add(
        db,
        client,
        ahead,
        "https://nyaa.example/download/1.torrent",
        HASH,
        PACK,
        to(&detail),
    )
    .await
}

#[tokio::test]
async fn an_owed_pack_is_narrowed_before_it_is_started() {
    let client = PackClient::new(Add::NoListYet, films());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;

    settle_owed(&state).await;
    settle_owed(&state).await;

    assert_eq!(client.calls(), ["skip [0, 2]", "start"]);
    assert!(!grabbed_torrents::is_narrowing_owed(&state.db, id).await);
}

#[tokio::test]
async fn a_pack_without_its_file_list_goes_on_owing() {
    let client = PackClient::new(Add::NoListYet, Vec::new());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;

    settle_owed(&state).await;

    assert_eq!(client.calls(), Vec::<String>::new());
    assert!(grabbed_torrents::is_narrowing_owed(&state.db, id).await);
}

/// A pack that could not be narrowed is not started whole either.
#[tokio::test]
async fn a_failed_narrowing_is_tried_again_and_starts_nothing() {
    let client = PackClient::new(Add::NoListYet, films());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;

    *client.fails_to_narrow.lock().unwrap() = true;
    settle_owed(&state).await;
    assert_eq!(client.calls(), Vec::<String>::new());
    assert!(grabbed_torrents::is_narrowing_owed(&state.db, id).await);

    *client.fails_to_narrow.lock().unwrap() = false;
    settle_owed(&state).await;
    assert_eq!(client.calls(), ["skip [0, 2]", "start"]);
    assert!(!grabbed_torrents::is_narrowing_owed(&state.db, id).await);
}

/// The grab's request ends (the browser left, the process stopped) while
/// the client is still answering.
#[tokio::test]
async fn a_grab_cut_off_during_the_add_is_narrowed_later() {
    let client = PackClient::new(Add::NeverAnswers, films());
    let (state, series_id) = library(&client, true).await;
    let ahead = row_ahead(&state.db, series_id).await;
    let id = ahead.id().unwrap();

    tokio::time::timeout(
        Duration::from_millis(200),
        add_pack(&state.db, &client, &ahead),
    )
    .await
    .expect_err("cut off");
    drop(ahead);
    assert!(grabbed_torrents::is_narrowing_owed(&state.db, id).await);

    settle_owed(&state).await;

    assert_eq!(client.calls(), ["narrowing add", "skip [0, 2]", "start"]);
}

/// The task the grab starts, without a post-processing pass.
#[tokio::test]
async fn a_grab_waiting_for_the_list_is_narrowed_by_its_own_task() {
    let client = PackClient::new(Add::NoListYet, Vec::new());
    let (state, series_id) = library(&client, true).await;
    let ahead = row_ahead(&state.db, series_id).await;
    let added = add_pack(&state.db, &client, &ahead).await.unwrap();
    assert_eq!(added.narrowing, Narrowing::Owed);
    assert!(!added.is_whole());
    let id = ahead
        .sent(&added.hash, PACK, series_id, &[1], true)
        .await
        .unwrap();
    let shared: Arc<dyn DownloadClient> = client.clone();

    added
        .recorded(&state.db, &shared, id, PACK, to(&part_two()))
        .await;
    assert!(grabbed_torrents::is_narrowing_owed(&state.db, id.unwrap()).await);
    *client.files.lock().unwrap() = films();

    for _ in 0..100 {
        if !grabbed_torrents::is_narrowing_owed(&state.db, id.unwrap()).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(client.calls(), ["narrowing add", "skip [0, 2]", "start"]);
}

/// From an indexer whose torrents come whole nothing is skipped, and the row
/// says which file the import reads. Once by the grab's own path, and once by
/// the pass after a restart.
#[tokio::test]
async fn a_torrent_that_comes_whole_is_never_narrowed() {
    for restarted in [false, true] {
        let client = PackClient::new(Add::Narrows, films());
        let (state, series_id) = library(&client, true).await;
        let indexer = crate::test_support::seed_indexer(&state.db, true).await;
        let shared: Arc<dyn DownloadClient> = client.clone();
        let detail = part_two();
        let grab = crate::services::grab_send::Grab {
            client: &shared,
            client_id: 1,
            series_id: Some(series_id),
            title: PACK,
            info_hash: HASH,
            url: "https://tracker.example/download/1.torrent",
            is_batch: true,
            indexer_id: Some(indexer),
            usenet_post: None,
            chosen_by: ChosenBy::BatchSearch,
            chosen_under: None,
        };
        let begun = grab.begin(&state.db).await.unwrap();
        let sent = begun.send(&state.db, Some(&detail)).await.unwrap();
        assert!(
            !sent.added.is_whole(),
            "which files are its own is not known"
        );
        let id = if restarted {
            drop(sent);
            sqlx::query_scalar("SELECT id FROM grabbed_torrents")
                .fetch_one(&state.db)
                .await
                .unwrap()
        } else {
            let recorded = sent.record(&state.db, &[1]).await;
            recorded.outcome.grab_id().unwrap()
        };
        if restarted {
            settle_owed(&state).await;
        }
        for _ in 0..100 {
            if !grabbed_torrents::is_narrowing_owed(&state.db, id).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(!grabbed_torrents::is_narrowing_owed(&state.db, id).await);
        assert_eq!(client.calls(), ["add", "start"], "{restarted}");
        assert_eq!(
            grabbed_torrents::own_files(&state.db, id).await,
            Some(vec![1])
        );
    }
}

/// The narrowing failed on the way: the release is added all the same,
/// and still owes it.
#[tokio::test]
async fn an_add_that_failed_to_narrow_is_not_taken_as_the_whole_pack() {
    let client = PackClient::new(Add::Fails, films());
    let (state, series_id) = library(&client, true).await;
    let ahead = row_ahead(&state.db, series_id).await;

    let added = add_pack(&state.db, &client, &ahead).await.unwrap();

    assert_eq!(added.narrowing, Narrowing::Owed);
    assert_eq!(client.calls(), ["narrowing add", "add"]);
}

/// A second try would wait as long for the same link again.
#[tokio::test]
async fn a_link_that_gave_no_torrent_is_asked_once() {
    let client = PackClient::new(Add::BadLink, films());
    let (state, series_id) = library(&client, true).await;
    let ahead = row_ahead(&state.db, series_id).await;

    let refused = add_pack(&state.db, &client, &ahead).await;

    assert!(refused.unwrap_err().contains("status 404"));
    assert_eq!(client.calls(), ["narrowing add"]);
}

/// The indexer named another hash than the release has. The grab goes by
/// the release's own, unless a grab downloads it already: that one chose
/// its files.
#[tokio::test]
async fn a_release_with_another_hash_than_its_indexer_gave_is_narrowed_under_its_own() {
    const REAL: &str = "4e3fb14ed7db863dfed06b609c1b0f18a8b3a91c";
    for held in [false, true] {
        let mut client = PackClient::new(Add::Fails, films());
        Arc::get_mut(&mut client).unwrap().holds = Some(REAL);
        let (state, series_id) = library(&client, true).await;
        if held {
            grabbed_torrents::record_grab(&state.db, REAL, PACK, series_id, &[1], true)
                .await
                .unwrap()
                .unwrap();
        }
        let ahead = row_ahead(&state.db, series_id).await;

        let added = add_pack(&state.db, &client, &ahead).await.unwrap();

        assert_eq!(added.hash, REAL);
        let expected = if held {
            Narrowing::NotAsked
        } else {
            Narrowing::Owed
        };
        assert_eq!(added.narrowing, expected, "held={held}");
    }
}

#[tokio::test]
async fn a_release_the_client_refuses_is_a_failed_grab() {
    let mut client = PackClient::new(Add::Fails, films());
    Arc::get_mut(&mut client).unwrap().refuses = Some("rejected");
    let (state, series_id) = library(&client, true).await;
    let ahead = row_ahead(&state.db, series_id).await;

    let refused = add_pack(&state.db, &client, &ahead).await;

    assert_eq!(refused.unwrap_err(), "rejected");
}

/// A client is sent nothing when the link never answers, so there is
/// nothing to look for with a second add: it would only wait on the same
/// link again, with the page.
#[tokio::test]
async fn a_link_that_never_answers_is_waited_for_once() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/download"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": "success",
            "arguments": {"version": "4.1.1", "rpc-version": 19, "torrents": []},
        })))
        .mount(&server)
        .await;
    let client = download_client::transmission::TransmissionClient::new(
        &server.uri(),
        "",
        "",
        "ryokan-test",
    )
    .with_link_timeout(Duration::from_millis(200));
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 21399, "Kizumonogatari Part 2: Nekketsu").await;
    let ahead = row_ahead(&db, series_id).await;

    let err = add(
        &db,
        &client,
        &ahead,
        &format!("{}/1/download", server.uri()),
        HASH,
        PACK,
        to(&part_two()),
    )
    .await
    .unwrap_err();

    assert!(err.contains("did not answer"), "{err}");
}

/// With no details cached there is nothing to narrow by. One video is
/// the series' own; which of several is, nobody can tell.
#[tokio::test]
async fn without_cached_details_only_a_single_video_is_started() {
    let mut single = films();
    single.truncate(1);
    single.push(DownloadFile {
        name: "Fonts/font.ttf".to_string(),
        ..films().remove(0)
    });
    for (files, calls, owed) in [(single, vec!["start"], false), (films(), vec![], true)] {
        let client = PackClient::new(Add::NoListYet, files);
        let (state, series_id) = library(&client, false).await;
        let id = owed_grab(&state.db, series_id).await;

        settle_owed(&state).await;

        assert_eq!(client.calls(), calls);
        assert_eq!(
            grabbed_torrents::is_narrowing_owed(&state.db, id).await,
            owed
        );
    }
}

/// Files an earlier grab or the person chose stay chosen.
#[tokio::test]
async fn a_download_narrowed_before_only_gains_files() {
    let mut files = films();
    files[1].wanted = false;
    files[2].wanted = false;
    let client = PackClient::new(Add::NoListYet, files);
    let (state, series_id) = library(&client, true).await;
    owed_grab(&state.db, series_id).await;

    settle_owed(&state).await;

    assert_eq!(client.calls(), ["take [1]", "start"]);
}

/// A sample qBittorrent skips by itself ("Excluded file names") is no
/// choice an earlier grab made.
#[tokio::test]
async fn a_sample_the_client_skipped_does_not_stop_the_narrowing() {
    let mut files = films();
    files.push(DownloadFile {
        name: "Sample/sample.mkv".to_string(),
        wanted: false,
        ..films().remove(0)
    });
    let client = PackClient::new(Add::NoListYet, files);
    let (state, series_id) = library(&client, true).await;
    owed_grab(&state.db, series_id).await;

    settle_owed(&state).await;

    assert_eq!(client.calls(), ["skip [0, 2, 3]", "start"]);
}

/// A client that stopped uncleanly comes back with every file wanted.
#[tokio::test]
async fn a_narrowed_pack_the_client_forgot_is_narrowed_again() {
    let client = PackClient::new(Add::NoListYet, films());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;
    settle_owed(&state).await;
    *client.files.lock().unwrap() = films();

    grabbed_torrents::owe_what_the_client_lost(&state.db, id)
        .await
        .unwrap();
    settle_owed(&state).await;

    assert_eq!(
        client.calls(),
        ["skip [0, 2]", "start", "skip [0, 2]", "start"]
    );
}

/// One that was taken whole is not narrowed now either.
#[tokio::test]
async fn a_pack_taken_whole_stays_whole_after_the_client_forgot_it() {
    let client = PackClient::new(Add::NoListYet, films());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;
    grabbed_torrents::set_narrowing_owed(&state.db, id, false)
        .await
        .unwrap();

    grabbed_torrents::owe_what_the_client_lost(&state.db, id)
        .await
        .unwrap();
    settle_owed(&state).await;

    assert_eq!(client.calls(), Vec::<String>::new());
}

/// A download the person ended is not started again, and grabbing the
/// release afresh starts with nothing owed.
#[tokio::test]
async fn an_ended_grab_owes_nothing() {
    let client = PackClient::new(Add::NoListYet, films());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();

    settle_owed(&state).await;
    assert_eq!(client.calls(), Vec::<String>::new());

    let again = grabbed_torrents::record_grab(&state.db, HASH, PACK, series_id, &[1], true)
        .await
        .unwrap()
        .unwrap();
    assert!(!grabbed_torrents::is_narrowing_owed(&state.db, again).await);
}

/// Narrowing ends with a start, which a download stopped as a misgrab
/// must not get. Once the person keeps it, it is narrowed.
#[tokio::test]
async fn a_download_held_as_a_misgrab_is_not_started() {
    let client = PackClient::new(Add::NoListYet, films());
    let (state, series_id) = library(&client, true).await;
    let id = owed_grab(&state.db, series_id).await;
    let verify = async |verdict: &str| {
        sqlx::query("UPDATE grabbed_torrents SET verification = ? WHERE id = ?")
            .bind(verdict)
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
    };

    verify("misgrab").await;
    settle_owed(&state).await;
    let listed = Listed {
        grab_id: Some(id),
        hash: HASH,
        title: PACK,
        files: &films(),
        detail: Some(&part_two()),
        comes_whole: false,
    };
    finish(&state.db, &*client, listed).await;
    assert_eq!(client.calls(), Vec::<String>::new());

    verify("whitelisted").await;
    settle_owed(&state).await;
    assert_eq!(client.calls(), ["skip [0, 2]", "start"]);
}

fn part_three() -> AnimeDetail {
    AnimeDetail {
        id: 21400,
        title_romaji: "Kizumonogatari III: Reiketsu-hen".to_string(),
        title_english: "Kizumonogatari Part 3: Reiketsu".to_string(),
        ..part_two()
    }
}

/// What became of Part 2's grab since it took its film of the pack.
#[derive(Clone, Copy, Debug)]
enum FirstGrab {
    Is(&'static str),
    WentWithItsSeries,
}

/// Part 3 in the library beside Part 2, or after it.
async fn with_part_three(state: &AppState, part_two: i64, first: FirstGrab) -> i64 {
    let id = grabbed_torrents::record_grab(&state.db, HASH, PACK, part_two, &[1], true)
        .await
        .unwrap()
        .unwrap();
    match first {
        FirstGrab::Is(now) => {
            sqlx::query("UPDATE grabbed_torrents SET state = ? WHERE id = ?")
                .bind(now)
                .bind(id)
                .execute(&state.db)
                .await
                .unwrap();
        }
        FirstGrab::WentWithItsSeries => {
            series::remove(&state.db, part_two).await.unwrap();
        }
    }
    let series = seed_series(&state.db, 21400, "Kizumonogatari Part 3: Reiketsu").await;
    metadata_cache::upsert(&state.db, series, 21400, None, &part_three())
        .await
        .unwrap();
    series
}

/// The client has the second film wanted for the grab before, whose row
/// can be over while the torrent stays. The third's grab says which file
/// is its own, with the file list there and not.
#[tokio::test]
async fn the_next_film_of_a_pack_knows_its_own_file() {
    let firsts = [
        FirstGrab::Is("imported"),
        FirstGrab::Is("replaced"),
        FirstGrab::WentWithItsSeries,
    ];
    for first in firsts {
        for answers in [Add::Narrows, Add::NoListYet] {
            the_third_film_knows_its_file(first, answers).await;
        }
    }
}

async fn the_third_film_knows_its_file(first: FirstGrab, answers: Add) {
    let at_once = matches!(answers, Add::Narrows);
    let case = format!("first grab: {first:?}, list at once: {at_once}");
    let mut files = films();
    files[0].wanted = false;
    files[2].wanted = false;
    let client = PackClient::new(answers, files);
    let (state, part_two) = library(&client, true).await;
    let part_three_id = with_part_three(&state, part_two, first).await;
    let ahead = row_ahead(&state.db, part_three_id).await;
    let detail = part_three();
    let shared: Arc<dyn DownloadClient> = client.clone();

    let added = add(
        &state.db,
        &*client,
        &ahead,
        "https://nyaa.example/download/1.torrent",
        HASH,
        PACK,
        to(&detail),
    )
    .await
    .unwrap();
    let grab = ahead
        .sent(&added.hash, PACK, part_three_id, &[1], true)
        .await
        .unwrap();
    added
        .recorded(&state.db, &shared, grab, PACK, to(&detail))
        .await;
    settle_owed(&state).await;

    let grab = grab.expect("a grab row");
    assert_eq!(
        grabbed_torrents::own_files(&state.db, grab).await,
        Some(vec![2]),
        "{case}"
    );
    let wanted: Vec<bool> = client
        .files
        .lock()
        .unwrap()
        .iter()
        .map(|f| f.wanted)
        .collect();
    assert_eq!(
        wanted,
        [false, true, true],
        "the second film stays chosen ({case})"
    );

    // The release grabbed afresh starts with every file.
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE id = ?")
        .bind(grab)
        .execute(&state.db)
        .await
        .unwrap();
    let again = grabbed_torrents::record_grab(&state.db, HASH, PACK, part_three_id, &[1], true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grabbed_torrents::own_files(&state.db, again).await, None);
}

/// The only grab of a download records nothing: a file the person adds to
/// it in the client is imported as before.
#[tokio::test]
async fn the_first_film_of_a_pack_records_no_file() {
    let client = PackClient::new(Add::Narrows, films());
    let (state, series_id) = library(&client, true).await;
    let ahead = row_ahead(&state.db, series_id).await;
    let added = add_pack(&state.db, &client, &ahead).await.unwrap();
    assert_eq!(added.kept(), Some(&[1][..]));
    let grab = ahead
        .sent(&added.hash, PACK, series_id, &[1], true)
        .await
        .unwrap();
    let shared: Arc<dyn DownloadClient> = client.clone();
    added
        .recorded(&state.db, &shared, grab, PACK, to(&part_two()))
        .await;
    assert_eq!(
        grabbed_torrents::own_files(&state.db, grab.unwrap()).await,
        None
    );
}

/// What RSS, autobrr and the upgrade search narrow: a pack, and any release
/// for one film of several. Not a single episode of a series, not a
/// Usenet download, and nothing without a hash to find it by.
#[tokio::test]
async fn automatic_grabs_narrow_packs_and_films_of_a_set() {
    let client = PackClient::new(Add::Narrows, films());
    let (state, film) = library(&client, true).await;
    let arc = seed_series(&state.db, 20829, "Owarimonogatari: Ougi Formula").await;
    let detail = AnimeDetail {
        id: 20829,
        title_romaji: "Owarimonogatari: Ougi Formula".to_string(),
        title_english: "Owarimonogatari: Ougi Formula".to_string(),
        format: "TV".to_string(),
        episodes: Some(12),
        ..part_two()
    };
    metadata_cache::upsert(&state.db, arc, 20829, None, &detail)
        .await
        .unwrap();
    let narrows = async |hash: &str, series: i64, is_batch: bool| {
        detail_to_narrow_by(&state.db, &*client, hash, series, is_batch)
            .await
            .map(|detail| detail.id)
    };
    assert_eq!(narrows(HASH, film, true).await, Some(21399));
    assert_eq!(narrows(HASH, film, false).await, Some(21399));
    assert_eq!(narrows("", film, true).await, None);
    assert_eq!(narrows(HASH, arc, true).await, Some(20829));
    assert_eq!(narrows(HASH, arc, false).await, None);
}
