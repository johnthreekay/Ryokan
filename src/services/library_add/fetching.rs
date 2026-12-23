//! What waits while the add of a series is still fetching its metadata.
//!
//! Before the fetch ends, nothing says how many episodes came before the
//! series, nor which other seasons it has. A release read then is filed by
//! its raw number (`S02E15`, episode 2 of a part, as its episode 15), and the
//! first cour's pack passes for the second's. So what takes a release asks
//! [`awaits_metadata`]: a person's pick waits a while
//! ([`wait_for_metadata`]), an automatic grab leaves the series for the next
//! sync, and the import for its next pass.
//!
//! A pick the wait was too short for is recorded with no episodes
//! ([`HeldGrab`]). They are read when the fetch ends and before the series is
//! let go, so the import and the search that follows an add find the grab as
//! one made later would stand.
//!
//! A fetch that failed ends the wait for a person's pick and for the import.
//! Automatic grabs stay off the series until a later try
//! ([`super::RETRY_WAITS`]) or half an hour has passed
//! ([`takes_no_release_yet`]).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::models::grabbed_torrents::{self, ChosenBy, gate_key};
use crate::models::log::LogCategory;
use crate::models::{metadata_cache, series};
use crate::services::auto_expand::AutoExpandGrabContext;
use crate::services::grab_commit::{self, PickedFiles};
use crate::services::{library_link, logger};

/// The metadata fetch of an add.
struct Fetch {
    /// Closed when the fetch ends, however it ends.
    ended: watch::Receiver<()>,
    /// When the series stops being held back for it.
    until: Instant,
    /// How long a person's pick waits for it.
    patience: Duration,
    /// The grabs whose episodes are read once it has ended.
    grabs: Vec<HeldGrab>,
}

impl Fetch {
    fn is_running(&self) -> bool {
        self.ended.has_changed().is_ok()
    }

    fn holds_back(&self) -> bool {
        self.is_running() && Instant::now() < self.until
    }
}

/// A grab of a series [`awaits_metadata`] was true of when its release was
/// read.
pub(crate) struct HeldGrab {
    pub(crate) grab_id: i64,
    /// The files kept in the picker. `None` for a whole release, which its
    /// title speaks for.
    pub(crate) picked: Option<PickedFiles>,
    /// The pick joined a grab that was there already.
    pub(crate) joined: bool,
    /// What the episodes' `grabbed` tag rows are written with.
    pub(crate) tags: AutoExpandGrabContext,
}

/// The fetches under way, by [`gate_key`]. In memory: a stop ends them, and
/// the next start begins them again ([`super::resume_hydration`]).
static FETCHES: LazyLock<Mutex<HashMap<(usize, i64), Fetch>>> = LazyLock::new(Default::default);

/// How long a series is held back for its fetch. One that takes longer is
/// taken for a fetch that never ends, or nothing would be grabbed or
/// imported for the series again.
pub(super) const FETCH_LIMIT: Duration = Duration::from_secs(30 * 60);

/// How long a person's pick waits for the metadata. A long franchise takes
/// about half a minute.
const PICK_WAIT: Duration = Duration::from_secs(30);

/// A fetch under way. Dropped without [`Self::done`] (a panic), it lets the
/// series go all the same.
pub struct Fetching {
    db: SqlitePool,
    series_id: i64,
    _ends: watch::Sender<()>,
}

/// Count the series as fetching its metadata until the answer is done with.
pub(crate) fn begin_fetch(db: &SqlitePool, series_id: i64) -> Fetching {
    begin(db, series_id, PICK_WAIT)
}

/// Test-only: a fetch that has outlasted every pick's wait.
#[cfg(feature = "test-support")]
pub fn begin_fetch_for_tests(db: &SqlitePool, series_id: i64) -> Fetching {
    begin(db, series_id, Duration::ZERO)
}

fn begin(db: &SqlitePool, series_id: i64, patience: Duration) -> Fetching {
    let (ends, ended) = watch::channel(());
    let key = gate_key(db, series_id);
    let mut fetches = FETCHES.lock().unwrap();
    // A second add of the series takes over what waits for the first's fetch.
    let grabs = fetches.remove(&key).map(|f| f.grabs).unwrap_or_default();
    fetches.retain(|_, fetch| fetch.is_running());
    fetches.insert(
        key,
        Fetch {
            ended,
            until: Instant::now() + FETCH_LIMIT,
            patience,
            grabs,
        },
    );
    Fetching {
        db: db.clone(),
        series_id,
        _ends: ends,
    }
}

impl Fetching {
    /// Let the series go, after the grabs that waited for the fetch have
    /// their episodes.
    pub async fn done(self) {
        let key = gate_key(&self.db, self.series_id);
        loop {
            let grabs = {
                let mut fetches = FETCHES.lock().unwrap();
                match fetches.get_mut(&key) {
                    Some(fetch) if !fetch.grabs.is_empty() => std::mem::take(&mut fetch.grabs),
                    _ => {
                        fetches.remove(&key);
                        return;
                    }
                }
            };
            for grab in grabs {
                read_episodes(&self.db, self.series_id, &grab).await;
            }
        }
    }
}

/// Whether the series was just added and its metadata is not in yet. False
/// once the fetch has failed.
pub(crate) fn awaits_metadata(db: &SqlitePool, series_id: i64) -> bool {
    let fetches = FETCHES.lock().unwrap();
    fetches
        .get(&gate_key(db, series_id))
        .is_some_and(Fetch::holds_back)
}

/// Every series [`awaits_metadata`] is true of.
pub(crate) fn awaiting_metadata(db: &SqlitePool) -> Vec<i64> {
    let fetches = FETCHES.lock().unwrap();
    fetches
        .iter()
        .filter(|(key, fetch)| **key == gate_key(db, key.1) && fetch.holds_back())
        .map(|((_, id), _)| *id)
        .collect()
}

/// Every series no automatic grab is made for yet: the ones
/// [`awaits_metadata`] is true of, and the ones added less than
/// [`FETCH_LIMIT`] ago whose fetch has failed so far. Not longer, or an
/// outage of the providers would cost a series its weekly episode.
pub(crate) async fn takes_no_release_yet(db: &SqlitePool) -> Vec<i64> {
    let mut series = awaiting_metadata(db);
    let failed = series::added_without_metadata(db, FETCH_LIMIT.as_secs()).await;
    series.extend(failed.unwrap_or_default());
    series
}

/// Wait until the metadata of `series` is in, for [`PICK_WAIT`] at most.
/// [`awaits_metadata`] says afterwards whether it is.
pub(crate) async fn wait_for_metadata(db: &SqlitePool, series: &[i64]) {
    let mut patience = Duration::ZERO;
    let mut running = Vec::new();
    {
        let fetches = FETCHES.lock().unwrap();
        for fetch in series
            .iter()
            .filter_map(|id| fetches.get(&gate_key(db, *id)))
            .filter(|fetch| fetch.holds_back())
        {
            patience = patience.max(fetch.patience);
            running.push(fetch.ended.clone());
        }
    }
    let all = async {
        for mut fetch in running {
            while fetch.changed().await.is_ok() {}
        }
    };
    let _ = tokio::time::timeout(patience, all).await;
}

/// How much of a series' metadata is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Known {
    /// None of it: no provider has answered for the series yet.
    Nothing,
    /// Not what came before it. MAL stood in for AniList, or another season
    /// could not be read.
    Part,
    /// Its relations and where its numbering starts.
    All,
}

pub(super) async fn what_is_known(db: &SqlitePool, series_id: i64) -> Known {
    let cached = metadata_cache::get_by_series_id(db, series_id).await;
    if !cached.is_ok_and(|cached| cached.is_some()) {
        return Known::Nothing;
    }
    match series::absolute_offset_if_known(db, series_id).await {
        Ok(Some(_)) => Known::All,
        _ => Known::Part,
    }
}

/// Give the grab its episodes once the series' metadata is in: when the fetch
/// ends, or now if it has ended since the release was read.
pub(crate) async fn read_episodes_when_known(db: &SqlitePool, series_id: i64, grab: HeldGrab) {
    let ended_since = {
        let mut fetches = FETCHES.lock().unwrap();
        match fetches.get_mut(&gate_key(db, series_id)) {
            Some(fetch) if fetch.is_running() => {
                fetch.grabs.push(grab);
                None
            }
            _ => Some(grab),
        }
    };
    if let Some(grab) = ended_since {
        read_episodes(db, series_id, &grab).await;
    }
}

/// Write the grab's episode list and tag rows as they would have been with
/// the metadata in. A grab that has ended meanwhile is left alone.
async fn read_episodes(db: &SqlitePool, series_id: i64, held: &HeldGrab) {
    let grab = match grabbed_torrents::get_by_id(db, held.grab_id).await {
        Ok(Some(grab)) if grab.state == "pending" && grab.series_id == series_id => grab,
        _ => return,
    };
    let Ok(Some(row)) = series::get_by_id(db, series_id).await else {
        return;
    };
    let title = &grab.torrent_name;
    let episodes = match &held.picked {
        Some(files) => {
            grab_commit::read_pick(db, Some(&row), title, files, grab.is_batch)
                .await
                .0
        }
        None => {
            let posted = grabbed_torrents::posted(db, grab.id).await;
            library_link::episodes_of_linked(db, &row, title, grab.is_batch, posted).await
        }
    };
    if episodes.is_empty() {
        return;
    }
    let claimed = if held.joined {
        grabbed_torrents::join_pending_grab(db, &grab.hash, series_id, &episodes, ChosenBy::Person)
            .await
            .is_ok_and(|joined| joined.is_some())
    } else {
        grabbed_torrents::fill_episode_numbers(db, grab.id, &episodes)
            .await
            .unwrap_or(false)
    };
    if !claimed {
        return;
    }
    grab_commit::tag_as_downloading(
        db,
        series_id,
        title,
        grab.is_batch,
        &episodes,
        &held.tags,
        held.joined,
    )
    .await;
    logger::info(
        db,
        LogCategory::Grab,
        &format!("The series' metadata is in: read the episodes of '{title}'"),
        &format!(
            "series_id={series_id} grab_id={} episodes={episodes:?}",
            grab.id
        ),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    /// A series is held back while its fetch runs, and no longer: not once
    /// it ended, and not for one that never ends.
    #[tokio::test]
    async fn a_series_is_held_back_only_while_its_fetch_is_under_way() {
        let (db, other) = (in_memory_pool().await, in_memory_pool().await);
        let first = begin_fetch(&db, 1);
        let _second = begin_fetch(&db, 2);
        let mut waiting = awaiting_metadata(&db);
        waiting.sort_unstable();
        assert_eq!(waiting, [1, 2]);
        assert!(awaits_metadata(&db, 1));
        assert!(!awaits_metadata(&other, 1), "another library's series");
        assert!(awaiting_metadata(&other).is_empty());

        let pick = tokio::spawn({
            let db = db.clone();
            async move { wait_for_metadata(&db, &[1, 3]).await }
        });
        tokio::task::yield_now().await;
        assert!(!pick.is_finished());
        first.done().await;
        tokio::time::timeout(Duration::from_secs(5), pick)
            .await
            .expect("the wait ends with the fetch")
            .unwrap();
        assert!(!awaits_metadata(&db, 1));

        FETCHES
            .lock()
            .unwrap()
            .get_mut(&gate_key(&db, 2))
            .unwrap()
            .until = Instant::now();
        assert!(!awaits_metadata(&db, 2));
        assert!(awaiting_metadata(&db).is_empty());

        drop(begin_fetch(&db, 4));
        assert!(!awaits_metadata(&db, 4), "a fetch that broke off");
    }

    /// The series a grab added: its fetch is on record for the next start, and
    /// the grab and its import go on as if there were none.
    #[tokio::test]
    async fn a_series_added_by_a_grab_is_not_held_back() {
        let db = in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 306, "Grabbed Series").await;
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        super::super::hydrate_beside_grab(&db, &[row]);
        assert!(!awaits_metadata(&db, id));
        let on_record = async {
            while series::with_hydration_pending(&db)
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), on_record)
            .await
            .expect("the fetch is on record");
        assert!(!awaits_metadata(&db, id));
        let pending = series::with_hydration_pending(&db).await.unwrap();
        assert_eq!(pending[0].0.id, id);
        assert_eq!(pending[0].1, series::Hydration::BesideGrab);
    }

    /// After a failed fetch only automatic grabs stay off the series, until
    /// something is known of it or half an hour has passed.
    #[tokio::test]
    async fn a_failed_fetch_keeps_automatic_grabs_off_for_a_while() {
        let db = in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        assert!(takes_no_release_yet(&db).await.is_empty(), "never fetched");

        series::set_hydration(&db, id, series::Hydration::Awaited)
            .await
            .unwrap();
        drop(begin_fetch(&db, id));
        assert_eq!(takes_no_release_yet(&db).await, [id]);
        assert!(!awaits_metadata(&db, id));

        let added = async |ago: &str| {
            sqlx::query("UPDATE series SET added_at = datetime('now', ?)")
                .bind(ago)
                .execute(&db)
                .await
                .unwrap();
        };
        added("-29 minutes").await;
        assert_eq!(takes_no_release_yet(&db).await, [id]);
        added("-31 minutes").await;
        assert!(takes_no_release_yet(&db).await.is_empty());

        added("-1 minutes").await;
        let detail = crate::test_support::finished_detail(305, "Pack Series", "", 12);
        metadata_cache::upsert(&db, id, 305, None, &detail)
            .await
            .unwrap();
        assert!(takes_no_release_yet(&db).await.is_empty());
    }

    const PACK: &str = "[Group] Pack Series 01-12 [1080p]";

    /// Grabs `PACK` in the picker with the files at `kept` ticked.
    async fn pick(state: &crate::AppState, series_id: i64, kept: &[usize]) {
        let names: Vec<String> = (1..=12)
            .map(|n| format!("[Group] Pack Series - {n:02} [1080p].mkv"))
            .collect();
        let list: Vec<_> = names
            .iter()
            .map(|name| serde_json::json!({ "name": name, "size": 1 }))
            .collect();
        let row = crate::models::pending_grabs::PendingGrab {
            preview_id: "pid".into(),
            info_hash: "632e108df43256cb1a0f8ee3286d768fb53e0a11".into(),
            client_kind: "qbittorrent".into(),
            download_client_id: None,
            series_id: Some(series_id),
            release_metadata_json: "{}".into(),
            file_list_json: serde_json::Value::from(list).to_string(),
            created_at: 0,
            heartbeat_at: 0,
            we_added_torrent: true,
            wanted_indices_json: String::new(),
            error_message: String::new(),
            indexer_id: None,
        };
        let kept = grab_commit::selected_file_names(names.iter().map(String::as_str), kept);
        let _ = grab_commit::commit_grab_and_expand(state, &row, kept, PACK, true).await;
    }

    async fn claimed(db: &SqlitePool) -> (String, Vec<i32>) {
        let list = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
            .fetch_one(db)
            .await
            .unwrap();
        let coming = crate::models::episode_tags::downloading_by_series(db, None)
            .await
            .unwrap();
        let mut coming: Vec<i32> = coming.into_values().flatten().collect();
        coming.sort_unstable();
        (list, coming)
    }

    /// Two picks out of one pack, the series added twice meanwhile (a double
    /// click on Add): the first fetch to end reads both.
    #[tokio::test]
    async fn every_pick_made_during_the_fetch_is_read_at_its_end() {
        let db = in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let first = begin_fetch(&db, id);
        pick(&state, id, &[1, 2]).await;
        let second = begin_fetch(&db, id);
        pick(&state, id, &[4]).await;
        assert_eq!(claimed(&db).await, ("[]".into(), vec![]));

        first.done().await;
        assert_eq!(claimed(&db).await, ("[2,3,5]".into(), vec![2, 3, 5]));
        assert!(!awaits_metadata(&db, id));
        second.done().await;
        assert_eq!(claimed(&db).await, ("[2,3,5]".into(), vec![2, 3, 5]));
    }

    /// A grab that ended before the fetch did is no download any more.
    #[tokio::test]
    async fn a_grab_removed_during_the_fetch_gets_no_episodes() {
        let db = in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let fetching = begin_fetch(&db, id);
        pick(&state, id, &[1, 2]).await;
        sqlx::query("UPDATE grabbed_torrents SET state = 'removed'")
            .execute(&db)
            .await
            .unwrap();
        fetching.done().await;
        assert_eq!(claimed(&db).await, ("[]".into(), vec![]));
        let tags = crate::models::episode_tags::get_for_series(&db, id).await;
        assert!(tags.unwrap().is_empty());
    }
}
