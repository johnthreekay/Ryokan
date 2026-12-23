//! A grab from the file picker whose client was killed before it had saved
//! the pick (`post_processing::lost_pick`). Transmission has saved the
//! picker's first step by then, so the torrent comes back labeled and with
//! no file wanted.

use std::sync::Arc;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::grab_state;
use super::run_once::{ImportFixture, install_pool};
use super::seed_rules::tracker;
use super::unlabeled::{Restarted, library, picked_grab};
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::download_client::{DownloadItemState, Unlisted};
use crate::services::post_processing;

/// The picker's grab after the kill. `change` is what sets this case apart.
async fn killed(
    ticked: &[usize],
    change: impl FnOnce(&mut Restarted),
) -> (ImportFixture, Arc<Restarted>) {
    let (fx, mut client) = picked_grab(ticked).await;
    *client.labeled.lock().unwrap() = true;
    client.set_wanted(&[0, 1, 2], false);
    for file in client.files.lock().unwrap().iter_mut() {
        file.progress = 0.0;
    }
    change(&mut client);
    let client = Arc::new(client);
    install_pool(&fx.state, vec![(1, client.clone(), true)]).await;
    (fx, client)
}

fn wanted(client: &Restarted) -> Vec<usize> {
    let files = client.files.lock().unwrap();
    (0..files.len()).filter(|&id| files[id].wanted).collect()
}

/// The warnings that say the pick was lost.
async fn said_lost(fx: &ImportFixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT message FROM logs WHERE level = 'warn' AND message LIKE '%lost the choice%'",
    )
    .fetch_all(&fx.db)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_picked_files_and_no_others_download_after_all() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (ticked, came_back) in [
        (vec![2], DownloadItemState::Seeding),
        (vec![2], DownloadItemState::Paused),
        (vec![0, 1, 2], DownloadItemState::Seeding),
    ] {
        let (fx, client) = killed(&ticked, |client| {
            client.item.lock().unwrap().state_kind = came_back;
            // What a magnet's peers sent before the picker stopped it.
            client.files.lock().unwrap()[0].progress = 0.02;
        })
        .await;
        let indexer = tracker(&fx).await;
        grabbed_torrents::set_indexer_attribution(&fx.db, fx.grab_id, Some(indexer), true, false)
            .await
            .unwrap();

        post_processing::run_once(&fx.state).await;

        assert_eq!(wanted(&client), ticked, "{came_back:?}");
        assert_ne!(
            client.item.lock().unwrap().state_kind,
            DownloadItemState::Paused
        );
        assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
        assert_eq!(said_lost(&fx).await.len(), 1);
        // The seed limits were told after the pick and lost with it.
        assert_eq!(*client.ratio.lock().unwrap(), Some(2.0));

        client.item.lock().unwrap().state_kind = DownloadItemState::Seeding;
        for file in client.files.lock().unwrap().iter_mut().filter(|f| f.wanted) {
            file.progress = 1.0;
        }
        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
        let held = library(&fx);
        let from_the_pack = held.iter().filter(|held| *held == "from the pack");
        assert_eq!(
            (from_the_pack.count(), held.len()),
            (ticked.len(), 3),
            "{held:?}"
        );
    }
}

/// With post-processing off a complete download is marked completed, and
/// this one reads as complete.
#[tokio::test]
async fn it_is_not_called_completed_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = killed(&[2], |_| {}).await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0")
        .execute(&fx.db)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(wanted(&client), [2]);
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
}

/// Files unticked in the client by hand stay so, and a grab that did not
/// come from the picker has no pick to send.
#[tokio::test]
async fn files_a_person_unticked_in_the_client_are_left_so() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for case in ["not restarted", "one is whole", "sent already", "no picker"] {
        let (fx, client) = killed(&[1, 2], |client| match case {
            "not restarted" => client.up_for_secs = Some(600).into(),
            "one is whole" => client.files.lock().unwrap()[1].progress = 1.0,
            _ => {}
        })
        .await;
        match case {
            "sent already" => {
                post_processing::run_once(&fx.state).await;
                assert_eq!(wanted(&client), [1, 2]);
                client.set_wanted(&[1, 2], false);
            }
            "no picker" => {
                sqlx::query("UPDATE grabbed_torrents SET files_picked = 0, picked_files = NULL")
                    .execute(&fx.db)
                    .await
                    .unwrap();
            }
            _ => {}
        }

        post_processing::run_once(&fx.state).await;

        assert!(wanted(&client).is_empty(), "{case}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "{case}");
        let said = usize::from(case == "sent already");
        assert_eq!(said_lost(&fx).await.len(), said, "{case}");
    }
}

/// Under another label it may be somebody else's by now.
#[tokio::test]
async fn a_torrent_filed_elsewhere_is_told_nothing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for enabled in [1, 0] {
        let (fx, client) = killed(&[2], |client| {
            let item = client.item.lock().unwrap().clone();
            client.answer = Ok(Unlisted::Elsewhere(Box::new(item)));
            *client.labeled.lock().unwrap() = false;
        })
        .await;
        sqlx::query("UPDATE config SET post_processing_enabled = ?")
            .bind(enabled)
            .execute(&fx.db)
            .await
            .unwrap();

        post_processing::run_once(&fx.state).await;

        assert!(wanted(&client).is_empty(), "{enabled}");
        assert!(!*client.labeled.lock().unwrap(), "{enabled}");
        assert!(said_lost(&fx).await.is_empty(), "{enabled}");
    }
}

/// A row from before the ticked files were kept on it.
#[tokio::test]
async fn a_grab_that_does_not_know_its_pick_ends() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = killed(&[2], |_| {}).await;
    sqlx::query("UPDATE grabbed_torrents SET picked_files = NULL")
        .execute(&fx.db)
        .await
        .unwrap();
    let downloading = || async {
        let tags = episode_tags::get_for_series(&fx.db, fx.series_id).await;
        tags.unwrap().contains_key(&3)
    };
    assert!(downloading().await);

    post_processing::run_once(&fx.state).await;

    assert!(wanted(&client).is_empty());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
    assert!(!downloading().await);
    assert_eq!(said_lost(&fx).await.len(), 1);
}

/// Unticked by hand, the torrent comes back from a clean restart just as
/// one that lost its pick does.
#[tokio::test]
async fn files_unticked_by_hand_stay_so_after_a_clean_restart() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for left in [DownloadItemState::Seeding, DownloadItemState::Paused] {
        // Episode 1, of which the library has a better copy.
        let (fx, client) = killed(&[0], |client| {
            client.item.lock().unwrap().state_kind = left;
            client.up_for_secs = Some(86_400).into();
            // Half of it was down when they unticked it.
            client.files.lock().unwrap()[0].progress = 0.5;
        })
        .await;
        for up_for_secs in [86_400, 86_460, 20, 80] {
            *client.up_for_secs.lock().unwrap() = Some(up_for_secs);
            post_processing::run_once(&fx.state).await;

            assert!(wanted(&client).is_empty(), "{left:?} {up_for_secs}");
            assert_eq!(client.item.lock().unwrap().state_kind, left);
            assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
        }
        assert!(said_lost(&fx).await.is_empty());
        assert_eq!(library(&fx), ["my own bluray"; 2]);
        // A download that also loses its label is not taken back whole.
        let chosen = grabbed_torrents::files_were_picked(&fx.db, fx.grab_id).await;
        assert!(chosen.unwrap());
    }
}

/// The same on a row that does not know its files.
#[tokio::test]
async fn a_clean_restart_after_a_hand_untick_ends_no_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = killed(&[0], |client| client.up_for_secs = Some(86_400).into()).await;
    sqlx::query("UPDATE grabbed_torrents SET picked_files = NULL")
        .execute(&fx.db)
        .await
        .unwrap();
    for up_for_secs in [86_400, 20] {
        *client.up_for_secs.lock().unwrap() = Some(up_for_secs);
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    }
    assert!(said_lost(&fx).await.is_empty());
}

/// Files picked for the same grab later do not bring back the ones a person
/// has unticked.
#[tokio::test]
async fn a_later_pick_leaves_out_what_was_unticked_by_hand() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = killed(&[0], |client| client.up_for_secs = Some(86_400).into()).await;
    post_processing::run_once(&fx.state).await;

    grabbed_torrents::set_picked_files(&fx.db, fx.grab_id, &[2], true)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET picked_sent_at = datetime('now', '-5 minutes')")
        .execute(&fx.db)
        .await
        .unwrap();
    // Killed right after: the later pick is lost, the untick was saved.
    *client.up_for_secs.lock().unwrap() = Some(20);
    post_processing::run_once(&fx.state).await;

    assert!(!wanted(&client).contains(&0));
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
}

/// No answer is not the answer that it has been up all along.
#[tokio::test]
async fn a_client_that_does_not_say_when_it_started_is_asked_again() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = killed(&[2], |client| client.up_for_secs = None.into()).await;

    post_processing::run_once(&fx.state).await;
    assert!(wanted(&client).is_empty());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    *client.up_for_secs.lock().unwrap() = Some(60);
    post_processing::run_once(&fx.state).await;
    assert_eq!(wanted(&client), [2]);
}
