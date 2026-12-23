//! The label across Transmission versions, against a small stateful daemon:
//! a torrent Ryokan adds has to be in its own list afterwards, or its grab
//! is marked removed from the client and never imported.
//!
//! 3.00 (rpc-version 16) ignores `labels` on `torrent-add` and takes them on
//! `torrent-set`; 4.x takes both; 2.94 (rpc-version 15) has none.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::fixture::{TEST_SESSION_ID, install_session_handshake};
use crate::services::download_client::transmission::TransmissionClient;
use crate::services::download_client::{AddOutcome, DownloadClient, Unlisted};

const URL: &str = "magnet:?xt=urn:btih:4cb540c1e333616f203a899488b8ab6b3cc0d512";
const NAME: &str = "[SubsPlease] Sousou no Frieren S2 - 10 (480p) [E441F1A4].mkv";
const HASH: &str = "4cb540c1e333616f203a899488b8ab6b3cc0d512";

/// What the daemon holds and was asked, for one torrent.
#[derive(Default)]
struct Held {
    added: bool,
    labels: Vec<String>,
    calls: Vec<(String, Value)>,
    /// How long the daemon has been up.
    up_for_secs: i64,
}

impl Held {
    fn calls_to(&self, name: &str) -> Vec<Value> {
        self.calls
            .iter()
            .filter(|(method, _)| method == name)
            .map(|(_, args)| args.clone())
            .collect()
    }
}

struct Daemon {
    version: &'static str,
    rpc_version: i64,
    held: Arc<Mutex<Held>>,
}

fn label_list(args: &Value) -> Option<Vec<String>> {
    let labels = args["labels"].as_array()?;
    Some(
        labels
            .iter()
            .filter_map(|l| l.as_str().map(String::from))
            .collect(),
    )
}

impl Respond for Daemon {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let name = body["method"].as_str().unwrap().to_string();
        let args = body["arguments"].clone();
        let mut held = self.held.lock().unwrap();
        held.calls.push((name.clone(), args.clone()));
        let mut result = "success";
        let answer = match name.as_str() {
            "session-get" => json!({"version": self.version, "rpc-version": self.rpc_version}),
            "torrent-add" => {
                let key = if held.added {
                    "torrent-duplicate"
                } else {
                    held.added = true;
                    if self.rpc_version >= 17 {
                        held.labels = label_list(&args).unwrap_or_default();
                    }
                    "torrent-added"
                };
                json!({key: {"hashString": HASH, "id": 1, "name": NAME}})
            }
            "torrent-set" => {
                match label_list(&args) {
                    // The daemon's own answer to a comma in a label.
                    Some(labels) if labels.iter().any(|l| l.contains(',')) => {
                        result = "labels cannot contain comma (,) character";
                    }
                    Some(labels) if self.rpc_version >= 16 => held.labels = labels,
                    _ => {}
                }
                json!({})
            }
            "session-stats" => {
                json!({"current-stats": {"secondsActive": held.up_for_secs, "sessionCount": 1}})
            }
            "torrent-remove" => {
                held.added = false;
                json!({})
            }
            "torrent-get" => {
                let torrents = if held.added {
                    json!([{
                        "id": 1, "hashString": HASH, "name": NAME,
                        "totalSize": 387_239_526, "percentDone": 0.17, "status": 4,
                        "downloadDir": "/downloads", "labels": held.labels,
                        "files": [{"name": NAME, "length": 387_239_526, "bytesCompleted": 0}],
                        "fileStats": [{"wanted": true}],
                    }])
                } else {
                    json!([])
                };
                json!({"torrents": torrents})
            }
            _ => json!({}),
        };
        ResponseTemplate::new(200).set_body_json(json!({"result": result, "arguments": answer}))
    }
}

async fn daemon(
    version: &'static str,
    rpc_version: i64,
    label: &str,
) -> (MockServer, TransmissionClient, Arc<Mutex<Held>>) {
    let server = MockServer::start().await;
    install_session_handshake(&server).await;
    let held = Arc::new(Mutex::new(Held::default()));
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .respond_with(Daemon {
            version,
            rpc_version,
            held: held.clone(),
        })
        .mount(&server)
        .await;
    let client = TransmissionClient::new(&server.uri(), "", "", label);
    (server, client, held)
}

async fn listed(client: &TransmissionClient) -> Vec<String> {
    client
        .list_scoped()
        .await
        .expect("list")
        .into_iter()
        .map(|item| item.hash)
        .collect()
}

#[tokio::test]
async fn a_torrent_added_on_3_00_is_in_ryokans_list() {
    let (_server, client, _) = daemon("3.00 (bb6b5a062e)", 16, "ryokan-anime").await;
    let outcome = client.add_torrent(URL, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
    assert_eq!(listed(&client).await, [HASH]);
}

/// The file picker's add and the narrowed one go through the same labeling.
#[tokio::test]
async fn the_other_adds_are_in_the_list_on_3_00_too() {
    let (_server, client, _) = daemon("3.00 (bb6b5a062e)", 16, "ryokan-anime").await;
    client.add_torrent_paused(URL, HASH).await.expect("paused");
    assert_eq!(listed(&client).await, [HASH]);

    let (_server, client, _) = daemon("3.00 (bb6b5a062e)", 16, "ryokan-anime").await;
    client
        .add_torrent_with_file_filter(URL, HASH, &mut |_| None)
        .await
        .expect("narrowed");
    assert_eq!(listed(&client).await, [HASH]);
}

/// A release whose hash no source gave is labeled by the hash in the answer.
#[tokio::test]
async fn an_add_with_no_known_hash_is_labeled_on_3_00() {
    let (_server, client, _) = daemon("3.00 (bb6b5a062e)", 16, "ryokan-anime").await;
    client.add_torrent(URL, "").await.expect("add");
    assert_eq!(listed(&client).await, [HASH]);
}

/// 4.x has the label from the add. Writing it again would drop any label the
/// user's own torrent-added script put beside it.
#[tokio::test]
async fn a_torrent_added_on_4_x_is_not_labeled_twice() {
    let (_server, client, held) = daemon("4.0.5 (a6fe2a64aa)", 17, "ryokan-anime").await;
    client.add_torrent(URL, HASH).await.expect("add");
    assert_eq!(listed(&client).await, [HASH]);
    assert!(held.lock().unwrap().calls_to("torrent-set").is_empty());
}

/// Left in Transmission, it would download with no grab behind it, once for
/// every release a search tries next.
#[tokio::test]
async fn a_new_torrent_3_00_will_not_label_is_taken_back_out_and_the_add_fails() {
    let (_server, client, held) = daemon("3.00 (bb6b5a062e)", 16, "anime,ryokan").await;
    let err = client.add_torrent(URL, HASH).await.unwrap_err();
    assert!(err.contains("labels cannot contain comma"), "{err}");
    assert_eq!(
        held.lock().unwrap().calls_to("torrent-remove"),
        [json!({"ids": [HASH], "delete-local-data": false})]
    );
}

/// One already in Transmission is somebody's: never taken out. The grab
/// fails all the same, since Ryokan would never list it.
#[tokio::test]
async fn a_torrent_already_there_is_never_taken_out_over_its_label() {
    let (_server, client, held) = daemon("3.00 (bb6b5a062e)", 16, "anime,ryokan").await;
    held.lock().unwrap().added = true;
    let err = client.add_torrent(URL, HASH).await.unwrap_err();
    assert!(err.contains("labels cannot contain comma"), "{err}");
    assert!(held.lock().unwrap().calls_to("torrent-remove").is_empty());
}

/// Sonarr's download of the same release. Ryokan's label in place of its own
/// would hide it from Sonarr, and Ryokan removes what carries its label,
/// files and all, once it has seeded. Every way to add leaves it as it is.
#[tokio::test]
async fn a_torrent_under_another_apps_label_is_refused_and_left_alone() {
    for add in ["grab", "picker", "narrowed"] {
        for labels in [vec!["tv-sonarr"], vec!["", "tv-sonarr"]] {
            let (_server, client, held) = daemon("4.1.5", 19, "ryokan-anime").await;
            let labels: Vec<String> = labels.into_iter().map(String::from).collect();
            {
                let mut held = held.lock().unwrap();
                held.added = true;
                held.labels = labels.clone();
            }

            let err = match add {
                "grab" => client.add_torrent(URL, HASH).await.unwrap_err(),
                "picker" => client.add_torrent_paused(URL, HASH).await.unwrap_err(),
                _ => client
                    .add_torrent_with_file_filter(URL, HASH, &mut |_| Some(vec![0]))
                    .await
                    .unwrap_err(),
            };

            assert!(
                err.contains("tv-sonarr\"") && err.contains("\"ryokan-anime\""),
                "{add}: {err}"
            );
            assert!(!crate::services::upgrade::client_unreachable(&err));
            let held = held.lock().unwrap();
            assert_eq!(held.labels, labels, "{add}");
            for touched in [
                "torrent-set",
                "torrent-start",
                "torrent-stop",
                "torrent-remove",
            ] {
                assert!(held.calls_to(touched).is_empty(), "{add}: {touched}");
            }
        }
    }
}

/// One added by hand, with no label, is Ryokan's to follow. One that has
/// Ryokan's label keeps the others beside it.
#[tokio::test]
async fn a_torrent_with_no_label_is_adopted_and_our_own_is_not_labeled_again() {
    for (labels, set) in [
        (vec![], 1),
        (vec!["ryokan-anime"], 0),
        (vec!["keep", "ryokan-anime"], 0),
    ] {
        let (_server, client, held) = daemon("4.1.5", 19, "ryokan-anime").await;
        {
            let mut held = held.lock().unwrap();
            held.added = true;
            held.labels = labels.iter().map(|l| l.to_string()).collect();
        }
        let outcome = client.add_torrent(URL, HASH).await.expect("add");
        assert_eq!(outcome, AddOutcome::AlreadyPresent);
        assert_eq!(listed(&client).await, [HASH]);
        let held = held.lock().unwrap();
        assert_eq!(held.calls_to("torrent-set").len(), set, "{labels:?}");
        if set == 0 {
            assert_eq!(held.labels, labels);
        }
    }
}

#[tokio::test]
async fn a_version_with_no_labels_is_refused_by_test_and_before_any_add() {
    let (_server, client, held) = daemon("2.94 (d8e60ee44f)", 15, "ryokan-anime").await;
    let refusal = client.test().await.unwrap_err();
    assert!(
        refusal.contains("2.94") && refusal.contains("3.00 or later"),
        "{refusal}"
    );
    assert_eq!(client.add_torrent(URL, HASH).await.unwrap_err(), refusal);
    assert_eq!(
        client.add_torrent_paused(URL, HASH).await.unwrap_err(),
        refusal
    );
    assert_eq!(
        client
            .add_torrent_with_file_filter(URL, HASH, &mut |_| None)
            .await
            .unwrap_err(),
        refusal
    );
    assert!(held.lock().unwrap().calls_to("torrent-add").is_empty());
}

#[tokio::test]
async fn test_answers_the_version_on_3_00() {
    let (_server, client, _) = daemon("3.00 (bb6b5a062e)", 16, "ryokan-anime").await;
    assert_eq!(client.test().await.as_deref(), Ok("3.00 (bb6b5a062e)"));
}

/// Killed before it saved the label, the daemon comes back with the bare
/// torrent.
#[tokio::test]
async fn a_label_lost_when_the_daemon_was_killed_is_put_back() {
    let (_server, client, held) = daemon("4.1.5", 19, "ryokan-anime").await;
    client.add_torrent(URL, HASH).await.expect("add");
    {
        let mut held = held.lock().unwrap();
        held.labels.clear();
        held.up_for_secs = 20;
    }
    assert_eq!(listed(&client).await, Vec::<String>::new());

    let answer = client.why_unlisted(HASH, 75).await;
    assert!(matches!(answer, Ok(Unlisted::LostLabel)), "{answer:?}");
    client.label_again(HASH).await.expect("label");
    assert_eq!(listed(&client).await, [HASH]);
    // For the other of the two that ask, whose list is older.
    let answer = client.why_unlisted(HASH, 76).await;
    assert!(matches!(answer, Ok(Unlisted::Listed)), "{answer:?}");
}

/// Under another label it is still there. Only a daemon without it says
/// that it is gone.
#[tokio::test]
async fn it_tells_a_restart_since_a_given_moment() {
    let (_server, client, held) = daemon("4.1.5", 19, "ryokan-anime").await;
    held.lock().unwrap().up_for_secs = 20;
    assert_eq!(client.started_within(75).await, Ok(true));
    assert_eq!(client.started_within(20).await, Ok(false));
}

#[tokio::test]
async fn a_torrent_someone_else_has_claimed_is_elsewhere() {
    for (added, labels, up_for_secs, category) in [
        // Another app's label, or the person's.
        (true, vec!["movies".to_string()], 20, Some("movies")),
        // Cleared by hand: the daemon has been up since before the grab.
        (true, vec![], 86_400, Some("")),
        // Removed in the client.
        (false, vec![], 20, None),
    ] {
        let (_server, client, held) = daemon("4.1.5", 19, "ryokan-anime").await;
        {
            let mut held = held.lock().unwrap();
            held.added = added;
            held.labels = labels.clone();
            held.up_for_secs = up_for_secs;
        }

        let found = client.held(HASH).await.expect("answers");
        assert_eq!(found.map(|item| item.category).as_deref(), category);
        let answer = client.why_unlisted(HASH, 75).await;
        match (&answer, category) {
            (Ok(Unlisted::Gone), None) => {}
            (Ok(Unlisted::Elsewhere(item)), Some(label)) => {
                assert_eq!((item.hash.as_str(), item.category.as_str()), (HASH, label));
            }
            _ => panic!("{added} {labels:?} {up_for_secs}: {answer:?}"),
        }
    }
}
