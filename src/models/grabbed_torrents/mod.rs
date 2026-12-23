use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use crate::services::download_client::DownloadFile;
use crate::services::release_title;
use crate::services::source::{FellShort, Resolution};

mod usenet_post;

pub use usenet_post::{UsenetPost, usenet_post_of};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GrabbedTorrent {
    pub id: i64,
    pub hash: String,
    pub torrent_name: String,
    pub series_id: i64,
    pub episode_numbers: Vec<i32>,
    pub state: String,
    pub grabbed_at: String,
    /// The listing was a batch / season pack. Kept so a post-download
    /// reclassify feeds the classifier the same flag (its "finished a
    /// year ago + batch means BluRay" rule needs it).
    pub is_batch: bool,
    /// The `download_clients` row the grab was sent to. NULL on old rows;
    /// post-processing then asks the current default client.
    pub download_client_id: Option<i64>,
    /// NULL until the file list has been checked; then `verified`,
    /// `misgrab`, `whitelisted`, or `unverifiable`.
    pub verification: Option<String>,
    /// What the sweep did about a misgrab: `removed`,
    /// `removed_no_delete` (blocklisted, but still in the client), or
    /// `flagged`.
    pub misgrab_action: Option<String>,
    /// The magnet or .torrent URL the grab was added with, so Restore
    /// can re-add it. Empty for paths that never had one.
    pub source_url: String,
    pub indexer_id: Option<i64>,
    pub respect_seed_rules: bool,
}

/// Record a grab for post-processing.
///
/// Outcomes:
///
///  1. Fresh insert: `Ok(Some(new_id))`, a new `pending` row.
///  2. Reactivation: `Ok(Some(existing_id))`. An `imported` row with the
///     same non-empty hash goes back to `pending` with the new request's
///     series, episodes, title and batch flag, and is imported again.
///     This is a re-grab of a release whose library file was deleted.
///  3. Pending dedup: `Ok(None)`. A `pending` row has the hash: another
///     flow (often post-processing mid-import) owns it. Callers leave it
///     alone and skip their follow-up writes.
///  4. Empty hash (usenet): always a fresh insert, since the partial
///     UNIQUE index excludes empty hashes. `Ok(None)` here means OR
///     IGNORE swallowed some other violation. FK violations are `Err`.
pub async fn record_grab(
    db: &SqlitePool,
    hash: &str,
    torrent_name: &str,
    series_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
) -> Result<Option<i64>, sqlx::Error> {
    let eps_json = serde_json::to_string(episode_numbers).unwrap_or_else(|_| "[]".to_string());
    let is_batch_i = if is_batch { 1_i64 } else { 0_i64 };

    // The partial UNIQUE index on (hash) WHERE hash != '' AND state IN
    // ('pending', 'imported') makes OR IGNORE dedup atomically against a
    // live row.
    let inserted_id: Option<i64> = sqlx::query_scalar(
        "INSERT OR IGNORE INTO grabbed_torrents
             (hash, torrent_name, series_id, episode_numbers, state, is_batch)
         VALUES (?, ?, ?, ?, 'pending', ?)
         RETURNING id",
    )
    .bind(hash)
    .bind(torrent_name)
    .bind(series_id)
    .bind(&eps_json)
    .bind(is_batch_i)
    .fetch_optional(db)
    .await?;

    if let Some(id) = inserted_id {
        return Ok(Some(id));
    }

    if hash.is_empty() {
        return Ok(None);
    }

    // Reactivate only an `imported` row. A `pending` row is mid-import
    // (`stamp_client_content_path` runs before `import_torrent`), and
    // clearing its `client_content_path` would lose where the client
    // left the file.
    //
    // The new request's series and episodes win: the re-grab may be for
    // a different episode set. The misgrab verdict is reset too: it was
    // judged against the old series' names, and the import only judges
    // an unjudged grab, so a kept "verified" would import the files as
    // the new series'. A whitelist stays when the series is the same
    // (it is the user's word for that series). The old file routes and
    // the "routed files only" mark go as well; auto-expand rewrites
    // routes for a pack.
    let mut tx = db.begin().await?;
    let reactivated: Option<i64> = sqlx::query_scalar(
        "UPDATE grabbed_torrents
         SET state = 'pending',
             imported_at = NULL,
             client_content_path = '',
             completed_seen_at = NULL,
             whole_by = NULL,
             client_removed_at = NULL,
             automatic = 0,
             routed_files_only = 0,
             narrowing_owed = 0,
             files_picked = 0,
             picked_files = NULL,
             picked_sent_at = NULL,
             own_files = NULL,
             label_seen_at = NULL,
             failed_in_pass = NULL,
             filed_in_part = NULL,
             measured_resolution = NULL,
             grabbed_at = CURRENT_TIMESTAMP,
             verified_at = CASE WHEN verification = 'whitelisted' AND series_id = ?1
                                THEN verified_at END,
             verification_detail = CASE WHEN verification = 'whitelisted' AND series_id = ?1
                                        THEN verification_detail ELSE '' END,
             verification = CASE WHEN verification = 'whitelisted' AND series_id = ?1
                                 THEN verification END,
             misgrab_action = NULL,
             series_id = ?1,
             episode_numbers = ?2,
             torrent_name = ?3,
             is_batch = ?4
         WHERE hash = ?5 AND state = 'imported'
         RETURNING id",
    )
    .bind(series_id)
    .bind(&eps_json)
    .bind(torrent_name)
    .bind(is_batch_i)
    .bind(hash)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = reactivated {
        sqlx::query("DELETE FROM grabbed_torrent_series WHERE grab_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    Ok(reactivated)
}

/// Who chose a grab's release, for [`join_pending_grab`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChosenBy {
    /// Ryokan, on its own.
    Ryokan,
    /// Ryokan, for a person who asked it to look
    /// ([`AheadGrab::found_by_search`]).
    Search,
    /// Ryokan, for a person who asked for the missing episodes in one pack
    /// ([`AheadGrab::found_by_batch_search`]).
    BatchSearch,
    /// A person, from a list.
    Person,
}

impl ChosenBy {
    /// What `grabbed_torrents.automatic` holds for it.
    const fn stored(self) -> i64 {
        match self {
            Self::Person => 0,
            Self::Ryokan => 1,
            Self::Search => 2,
            Self::BatchSearch => 3,
        }
    }
}

/// The release is already a `pending` grab of this series (picked again
/// from another episode's list while it downloads): add `episodes` to its
/// row and return its id, so the caller's tag rows have a grab behind
/// them. `None` when no pending grab of this series has the hash. `Err` is no
/// such answer: the grab may be there and the database did not take the write.
/// A grab that has it all already is not written to, so a busy database
/// can't refuse it.
///
/// For the paths a person waits on, after `sent` / [`record_grab`]
/// answered `None` ([`record_grab`] itself leaves a pending row alone).
///
/// An automatic grab a person picks or searches for is no longer one
/// ([`is_automatic`]) and lands over a file whatever its quality, or for a
/// batch search over none it does not improve. What a person already asked
/// for stays as it was asked for.
pub async fn join_pending_grab(
    db: &SqlitePool,
    hash: &str,
    series_id: i64,
    episodes: &[i32],
    chosen: ChosenBy,
) -> Result<Option<i64>, sqlx::Error> {
    if hash.is_empty() {
        return Ok(None);
    }
    let held: Option<(i64, String, i64)> = sqlx::query_as(
        "SELECT id, episode_numbers, automatic FROM grabbed_torrents \
         WHERE hash = ? AND series_id = ? AND state = 'pending'",
    )
    .bind(hash)
    .bind(series_id)
    .fetch_optional(db)
    .await?;
    let Some((id, stored, chosen_by)) = held else {
        return Ok(None);
    };
    let over = match chosen {
        ChosenBy::Ryokan => None,
        ChosenBy::BatchSearch => (chosen_by == 1).then_some("automatic = 1"),
        ChosenBy::Search | ChosenBy::Person => {
            (chosen_by != 0 && chosen_by != chosen.stored()).then_some("automatic != 0")
        }
    };
    if let Some(over) = over {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE grabbed_torrents SET automatic = ? WHERE id = ? AND {over}"
        )))
        .bind(chosen.stored())
        .bind(id)
        .execute(db)
        .await?;
    }
    let mut claimed: Vec<i32> = serde_json::from_str(&stored).unwrap_or_default();
    // An empty list (a pack read by its files, a row written ahead)
    // already claims every file.
    if claimed.is_empty() || episodes.iter().all(|e| claimed.contains(e)) {
        return Ok(Some(id));
    }
    claimed.extend_from_slice(episodes);
    claimed.sort_unstable();
    claimed.dedup();
    let eps_json = serde_json::to_string(&claimed).unwrap_or(stored);
    let done = sqlx::query(
        "UPDATE grabbed_torrents SET episode_numbers = ? WHERE id = ? AND state = 'pending'",
    )
    .bind(&eps_json)
    .bind(id)
    .execute(db)
    .await?;
    Ok((done.rows_affected() == 1).then_some(id))
}

/// The series of the `pending` grab that holds `hash`, if any. Asked
/// before the client is.
///
/// A downloading release belongs to one series. A second grab for that
/// series joins the row ([`join_pending_grab`]); for any other series it
/// is refused, before the client hears of it, since a selective add or a
/// picker selection would change which files the first series' download
/// wants. A failed read is `None`: the grab goes on as a new release.
pub async fn pending_series_for_hash(db: &SqlitePool, hash: &str) -> Option<i64> {
    if hash.is_empty() {
        return None;
    }
    sqlx::query_scalar(
        "SELECT series_id FROM grabbed_torrents \
         WHERE hash = ? COLLATE NOCASE AND state = 'pending'",
    )
    .bind(hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
}

/// The `pending` grab that holds `hash`, if any ([`pending_series_for_hash`]
/// with the whole row).
pub async fn get_pending_by_hash(
    db: &SqlitePool,
    hash: &str,
) -> Result<Option<GrabbedTorrent>, sqlx::Error> {
    if hash.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE hash = ? COLLATE NOCASE AND state = 'pending'"
    )))
    .bind(hash)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_grab))
}

/// Every hash a live grab holds (lower case), and whether that grab is
/// `pending`. An imported grab counts until its item leaves the client;
/// after that, the hash in the client is a download added again.
pub async fn live_hashes(
    db: &SqlitePool,
) -> Result<std::collections::HashMap<String, bool>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT hash, state FROM grabbed_torrents \
         WHERE hash != '' \
           AND (state = 'pending' OR (state = 'imported' AND client_removed_at IS NULL))",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(hash, state)| (hash.to_lowercase(), state == "pending"))
        .collect())
}

/// Give a pending grab recorded with no hash the one its download was
/// found under. An imported grab of the same hash becomes `replaced`,
/// since only one live row can hold a hash. `false`, with nothing
/// changed, when the grab is no longer pending or another pending grab
/// has the hash.
pub async fn adopt_hash(db: &SqlitePool, id: i64, hash: &str) -> Result<bool, sqlx::Error> {
    let hash = hash.trim();
    if hash.is_empty() {
        return Ok(false);
    }
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'replaced', replaced_by_grab_id = ? \
         WHERE hash = ? COLLATE NOCASE AND state = 'imported'",
    )
    .bind(id)
    .bind(hash)
    .execute(&mut *tx)
    .await?;
    let adopted = sqlx::query(
        "UPDATE OR IGNORE grabbed_torrents SET hash = ? \
         WHERE id = ? AND state = 'pending' AND hash = ''",
    )
    .bind(hash)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if adopted {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(adopted)
}

/// What is known about a grab before the download client is asked.
/// The episode list is not part of it: most callers work it out after
/// the client has answered, and [`AheadGrab::sent`] writes it then.
pub struct GrabAhead<'a> {
    pub hash: &'a str,
    pub torrent_name: &'a str,
    pub series_id: i64,
    pub is_batch: bool,
    /// The client the release is about to be sent to. On the row from
    /// the start: post-processing looks for the download in the client
    /// the row names, and in the default one when unstamped.
    pub download_client_id: Option<i64>,
    /// The magnet or .torrent URL, which Restore re-adds from.
    pub source_url: &'a str,
    /// Ryokan chose the release itself (RSS, the upgrade search, an
    /// unattended search, autobrr): the import lets it replace a file
    /// only as an upgrade ([`is_automatic`]). Written with the row, so a
    /// row whose process died before the client answered doesn't come
    /// back as a person's pick and replace a pinned or better file.
    pub automatic: bool,
    /// The indexer the release came from (`None`: Nyaa or a plain feed).
    /// With the row from the start: a client can take its time over a
    /// slow link, and a row whose request ended meanwhile still has to
    /// owe the torrent that indexer's seed rules.
    pub indexer_id: Option<i64>,
    /// Which post of the release it is. `None` for a torrent.
    pub usenet_post: Option<&'a UsenetPost>,
}

/// A grab's row, written before its release is sent to the client.
///
/// Send-then-record loses a download when the process dies in between:
/// it sits in the client with no row, is never imported, and the episode
/// is grabbed again. Sonarr adopts whatever sits in its category by
/// title, but a title alone doesn't say which season or cour an anime
/// release is, so Ryokan writes down what it meant to grab first. A death
/// after the write leaves a row the reconcile in
/// `post_processing::run_once` handles: found in the client, it is
/// imported; not found, it is marked removed within a minute. Not while
/// the client is still being asked ([`end_if_gone`]).
///
/// Three outcomes, each one call:
///
/// * [`AheadGrab::sent`]: the client took it. Writes the final hash,
///   title and episodes onto the row and returns its id, as
///   `record_grab` would.
/// * [`AheadGrab::refused`]: the client answered with an error. The row
///   is deleted, so a failed grab leaves no trace.
/// * Neither (the caller's future was dropped, or it died): the row
///   stays and the reconcile decides. There is deliberately no `Drop`
///   that deletes: a request cancelled while the client was still
///   answering would lose a download the client went on to accept.
///
/// No row is written ahead, and `sent` falls back to `record_grab`, when
/// the hash is empty (usenet: the id is the client's to give) or a live
/// row already has it (`pending`: another flow owns it; `imported`: a
/// re-grab, which `record_grab` reactivates and which could not be undone
/// if the client then refused).
///
/// A series is not removed while one of its grabs is between `write` and
/// its outcome ([`close_series_gate`]): the removal waits, so the release
/// goes with the series' other downloads. A grab written after the
/// removal finds the series gone ([`AheadGrab::series_gone`]) and must
/// not be sent: the download would sit in the client with no row and no
/// series.
#[must_use = "call sent() once the client takes the release, or refused() when it errors"]
pub struct AheadGrab {
    db: SqlitePool,
    id: Option<i64>,
    series_gone: bool,
    /// [`GrabAhead::automatic`], for a grab `sent` records without a
    /// row written ahead.
    automatic: bool,
    /// The upgrade settings it was chosen under, for the same grab.
    /// `None` is those in force.
    chosen_under: Option<String>,
    /// The search button that found it, for the same grab.
    found_by: Option<ChosenBy>,
    /// [`GrabAhead::usenet_post`], for `sent` to write.
    usenet_post: Option<UsenetPost>,
    /// Held until the grab has its outcome, or is dropped.
    _open: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    /// The same.
    _being_sent: Option<BeingSent>,
}

/// The rows whose client has not answered yet, by [`gate_key`]. In memory,
/// so that none is left when the process dies while a client is asked.
static BEING_SENT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(usize, i64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether the grab's client is still being asked for the release. What it
/// holds under that hash by now can be another app's, and the add about to
/// be refused.
pub(crate) fn is_being_sent(db: &SqlitePool, grab_id: i64) -> bool {
    BEING_SENT.lock().unwrap().contains(&gate_key(db, grab_id))
}

/// A row's place in [`BEING_SENT`].
struct BeingSent((usize, i64));

impl BeingSent {
    fn new(db: &SqlitePool, grab_id: i64) -> Self {
        let key = gate_key(db, grab_id);
        BEING_SENT.lock().unwrap().insert(key);
        Self(key)
    }
}

impl Drop for BeingSent {
    fn drop(&mut self) {
        BEING_SENT.lock().unwrap().remove(&self.0);
    }
}

/// One gate per series, by [`gate_key`]: shared by any number of grabs,
/// closed by a removal. In memory, so it holds within one process (all
/// Ryokan runs as).
type SeriesGates = std::collections::HashMap<(usize, i64), std::sync::Arc<tokio::sync::RwLock<()>>>;
static SERIES_GATES: std::sync::LazyLock<std::sync::Mutex<SeriesGates>> =
    std::sync::LazyLock::new(Default::default);

fn series_gate(db: &SqlitePool, series_id: i64) -> std::sync::Arc<tokio::sync::RwLock<()>> {
    SERIES_GATES
        .lock()
        .unwrap()
        .entry(gate_key(db, series_id))
        .or_default()
        .clone()
}

/// Wait for every grab of the series that is between its row and its
/// client's answer, and let no other begin until the guard drops.
pub(crate) async fn close_series_gate(
    db: &SqlitePool,
    series_id: i64,
) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    series_gate(db, series_id).write_owned().await
}

/// Drop a removed series' gate. A grab still waiting holds its own
/// handle and finds the series gone once through.
pub(crate) fn forget_series_gate(db: &SqlitePool, series_id: i64) {
    SERIES_GATES
        .lock()
        .unwrap()
        .remove(&gate_key(db, series_id));
}

impl AheadGrab {
    pub async fn write(db: &SqlitePool, grab: GrabAhead<'_>) -> Self {
        Self::write_chosen_under(db, grab, None).await
    }

    /// [`AheadGrab::write`] for an automatic grab whose search read the
    /// upgrade settings a while ago: `chosen_under` is their fingerprint
    /// from then (`source::UpgradeSettings::for_series`). `None` takes the
    /// settings in force.
    pub async fn write_chosen_under(
        db: &SqlitePool,
        grab: GrabAhead<'_>,
        chosen_under: Option<String>,
    ) -> Self {
        let open = series_gate(db, grab.series_id).read_owned().await;
        // Asked outright, not read off the insert's error: OR IGNORE
        // drops a hash live for another series before the FK is checked,
        // and an empty hash inserts nothing. A failed read is not "gone".
        let series_gone = matches!(
            sqlx::query_scalar::<_, i64>("SELECT 1 FROM series WHERE id = ?")
                .bind(grab.series_id)
                .fetch_optional(db)
                .await,
            Ok(None)
        );
        if series_gone {
            return Self {
                db: db.clone(),
                id: None,
                series_gone: true,
                automatic: grab.automatic,
                chosen_under,
                found_by: None,
                usenet_post: None,
                _open: None,
                _being_sent: None,
            };
        }
        let id = if grab.hash.is_empty() {
            None
        } else {
            let has_seed_rules =
                crate::services::download_client::indexer_seed_rules(db, grab.indexer_id)
                    .await
                    .is_ok_and(|rules| rules.is_some());
            let upgrade_settings = if !grab.automatic {
                None
            } else if chosen_under.is_some() {
                chosen_under.clone()
            } else {
                crate::services::source::upgrade_settings_fingerprint(db, grab.series_id).await
            };
            sqlx::query_scalar(
                "INSERT OR IGNORE INTO grabbed_torrents
                     (hash, torrent_name, series_id, episode_numbers, state, is_batch,
                      download_client_id, source_url, automatic, indexer_id,
                      respect_seed_rules, seed_rules_owed, upgrade_settings)
                 VALUES (?1, ?2, ?3, '[]', 'pending', ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)
                 RETURNING id",
            )
            .bind(grab.hash)
            .bind(grab.torrent_name)
            .bind(grab.series_id)
            .bind(i64::from(grab.is_batch))
            .bind(grab.download_client_id)
            .bind(grab.source_url)
            .bind(i64::from(grab.automatic))
            .bind(grab.indexer_id)
            .bind(i64::from(has_seed_rules))
            .bind(upgrade_settings)
            .fetch_optional(db)
            .await
            // A failed write is not a failed grab: `sent` then records
            // the grab after sending.
            .unwrap_or(None)
        };
        Self {
            db: db.clone(),
            id,
            series_gone: false,
            automatic: grab.automatic,
            chosen_under,
            found_by: None,
            usenet_post: grab.usenet_post.cloned(),
            _open: Some(open),
            _being_sent: id.map(|id| BeingSent::new(db, id)),
        }
    }

    /// A grab with no row written ahead, for a caller that has no
    /// series to write one for. `sent` is then `record_grab`.
    pub fn none(db: &SqlitePool) -> Self {
        Self {
            db: db.clone(),
            id: None,
            series_gone: false,
            automatic: false,
            chosen_under: None,
            found_by: None,
            usenet_post: None,
            _open: None,
            _being_sent: None,
        }
    }

    /// A person asked for the grab and Ryokan's search chose the release:
    /// the auto search button of one episode. Said before the client is
    /// asked. The person wants another release, so it replaces a file as
    /// their own pick does ([`is_automatic`]), but nobody has looked at what
    /// it is ([`is_picked_by_person`]).
    pub async fn found_by_search(self) -> Self {
        self.found_by(ChosenBy::Search).await
    }

    /// The same for the button that looks for one pack with the missing
    /// episodes. The person asked for those, not for another file of the
    /// episodes the pack brings beside them, so its files replace one only
    /// as an upgrade ([`is_found_by_batch_search`]).
    pub async fn found_by_batch_search(self) -> Self {
        self.found_by(ChosenBy::BatchSearch).await
    }

    async fn found_by(mut self, button: ChosenBy) -> Self {
        self.found_by = Some(button);
        if let Some(id) = self.id {
            mark_found_by(&self.db, id, button).await;
        }
        self
    }

    /// The series left the library (removed while the search ran). The
    /// release must not be sent.
    pub fn series_gone(&self) -> bool {
        self.series_gone
    }

    /// The id of the row written ahead, when one was.
    pub fn id(&self) -> Option<i64> {
        self.id
    }

    /// The client took the release. Same arguments and return value as
    /// [`record_grab`]; `hash` is the id the client answered with. The
    /// row carries [`GrabAhead::automatic`] however it was written.
    pub async fn sent(
        mut self,
        hash: &str,
        torrent_name: &str,
        series_id: i64,
        episode_numbers: &[i32],
        is_batch: bool,
    ) -> Result<Option<i64>, sqlx::Error> {
        let recorded = self
            .record_sent(hash, torrent_name, series_id, episode_numbers, is_batch)
            .await?;
        if let (Some(id), Some(post)) = (recorded, &self.usenet_post) {
            // A failed stamp must not read as a failed grab.
            let _ = usenet_post::set(&self.db, id, post).await;
        }
        Ok(recorded)
    }

    async fn record_sent(
        &mut self,
        hash: &str,
        torrent_name: &str,
        series_id: i64,
        episode_numbers: &[i32],
        is_batch: bool,
    ) -> Result<Option<i64>, sqlx::Error> {
        let Some(id) = self.id.take() else {
            return self
                .record_afresh(hash, torrent_name, series_id, episode_numbers, is_batch)
                .await;
        };
        let eps_json = serde_json::to_string(episode_numbers).unwrap_or_else(|_| "[]".to_string());
        // The time is the answer's: a client asked for over a minute has only
        // just got the release, and lists taken before do not have it
        // ([`end_if_gone`]).
        let finished: Option<i64> = sqlx::query_scalar(
            "UPDATE OR IGNORE grabbed_torrents
             SET hash = ?, torrent_name = ?, series_id = ?, episode_numbers = ?, is_batch = ?,
                 grabbed_at = CURRENT_TIMESTAMP
             WHERE id = ? AND state = 'pending'
             RETURNING id",
        )
        .bind(hash)
        .bind(torrent_name)
        .bind(series_id)
        .bind(&eps_json)
        .bind(i64::from(is_batch))
        .bind(id)
        .fetch_optional(&self.db)
        .await?;
        match finished {
            Some(id) => Ok(Some(id)),
            // No longer pending (a person cancelled it meanwhile), but the
            // client has it: record it.
            None => {
                self.record_afresh(hash, torrent_name, series_id, episode_numbers, is_batch)
                    .await
            }
        }
    }

    /// [`record_grab`] for a grab with no row written ahead, marked with who
    /// chose it.
    async fn record_afresh(
        &self,
        hash: &str,
        torrent_name: &str,
        series_id: i64,
        episode_numbers: &[i32],
        is_batch: bool,
    ) -> Result<Option<i64>, sqlx::Error> {
        let recorded = record_grab(
            &self.db,
            hash,
            torrent_name,
            series_id,
            episode_numbers,
            is_batch,
        )
        .await?;
        if let Some(id) = recorded
            && self.automatic
        {
            // A failed stamp must not read as a failed grab.
            let _ = match &self.chosen_under {
                Some(settings) => stamp_automatic(&self.db, id, Some(settings)).await,
                None => mark_automatic(&self.db, id).await,
            };
        }
        if let (Some(id), Some(button)) = (recorded, self.found_by) {
            mark_found_by(&self.db, id, button).await;
        }
        Ok(recorded)
    }

    /// The client answered with an error: nothing was grabbed.
    pub async fn refused(mut self) {
        if let Some(id) = self.id.take() {
            let _ = sqlx::query("DELETE FROM grabbed_torrents WHERE id = ? AND state = 'pending'")
                .bind(id)
                .execute(&self.db)
                .await;
        }
    }
}

/// Which files of a multi-series pack go to which series. One row per
/// sibling series found in the pack, plus one for the grab's own series
/// covering unclaimed files.
///
/// `file_indices` index the client's file list in the order seen at grab
/// time. `episode_numbers` are parsed at grab time, so post-processing
/// needn't re-derive them from file names.
#[derive(Debug, Clone)]
pub struct GrabSeriesRoute {
    pub grab_id: i64,
    pub series_id: i64,
    pub file_indices: Vec<usize>,
    pub episode_numbers: Vec<i32>,
    pub matched_subtitle: String,
    /// Subtracted from each file's parsed episode number. Non-zero when a
    /// sibling's files continue the parent's numbering (E14 of a 20-ep
    /// Owarimonogatari batch is Owari S2 E01: offset 13).
    pub episode_offset: i32,
}

/// Write a grab's routes. A single-series grab needs none:
/// post-processing falls back to `grab.series_id`.
pub async fn record_grab_series_routes(
    db: &SqlitePool,
    routes: &[GrabSeriesRoute],
) -> Result<(), sqlx::Error> {
    for route in routes {
        let file_idx_i64: Vec<i64> = route.file_indices.iter().map(|i| *i as i64).collect();
        let file_indices_json =
            serde_json::to_string(&file_idx_i64).unwrap_or_else(|_| "[]".to_string());
        let eps_json =
            serde_json::to_string(&route.episode_numbers).unwrap_or_else(|_| "[]".to_string());
        sqlx::query(
            r#"INSERT OR REPLACE INTO grabbed_torrent_series
               (grab_id, series_id, file_indices, episode_numbers, matched_subtitle, episode_offset)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(route.grab_id)
        .bind(route.series_id)
        .bind(&file_indices_json)
        .bind(&eps_json)
        .bind(&route.matched_subtitle)
        .bind(route.episode_offset)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// A grab's routes; empty means every file goes to `grab.series_id`.
pub async fn get_series_routes(
    db: &SqlitePool,
    grab_id: i64,
) -> Result<Vec<GrabSeriesRoute>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT grab_id, series_id, file_indices, episode_numbers, matched_subtitle,
                  COALESCE(episode_offset, 0) AS episode_offset
           FROM grabbed_torrent_series
           WHERE grab_id = ?"#,
    )
    .bind(grab_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let file_idx_json: String = row.get("file_indices");
            let file_idx: Vec<i64> = serde_json::from_str(&file_idx_json).unwrap_or_default();
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            GrabSeriesRoute {
                grab_id: row.get("grab_id"),
                series_id: row.get("series_id"),
                file_indices: file_idx.into_iter().map(|i| i as usize).collect(),
                episode_numbers,
                matched_subtitle: row.get("matched_subtitle"),
                episode_offset: row.get("episode_offset"),
            }
        })
        .collect())
}

/// [`get_series_routes`] for many grabs in one query, by grab id (the
/// progress poll runs every few seconds). A grab with no routes is absent.
pub async fn get_series_routes_for_grabs(
    db: &SqlitePool,
    grab_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<GrabSeriesRoute>>, sqlx::Error> {
    if grab_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    // sqlx doesn't bind a slice to `IN (?)`: one placeholder per id.
    let placeholders = vec!["?"; grab_ids.len()].join(", ");
    let sql = format!(
        r#"SELECT grab_id, series_id, file_indices, episode_numbers, matched_subtitle,
                  COALESCE(episode_offset, 0) AS episode_offset
           FROM grabbed_torrent_series
           WHERE grab_id IN ({})"#,
        placeholders
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for id in grab_ids {
        q = q.bind(*id);
    }
    let rows = q.fetch_all(db).await?;

    let mut grouped: std::collections::HashMap<i64, Vec<GrabSeriesRoute>> =
        std::collections::HashMap::new();
    for row in rows {
        let file_idx_json: String = row.get("file_indices");
        let file_idx: Vec<i64> = serde_json::from_str(&file_idx_json).unwrap_or_default();
        let eps_json: String = row.get("episode_numbers");
        let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
        let route = GrabSeriesRoute {
            grab_id: row.get("grab_id"),
            series_id: row.get("series_id"),
            file_indices: file_idx.into_iter().map(|i| i as usize).collect(),
            episode_numbers,
            matched_subtitle: row.get("matched_subtitle"),
            episode_offset: row.get("episode_offset"),
        };
        grouped.entry(route.grab_id).or_default().push(route);
    }
    Ok(grouped)
}

/// The stored `is_batch` of the newest grab with this name, for a
/// post-download reclassify. `None` for a file Ryokan never grabbed.
pub async fn get_is_batch_by_name(
    db: &SqlitePool,
    series_id: i64,
    torrent_name: &str,
) -> Option<bool> {
    sqlx::query_scalar::<_, i64>(
        "SELECT is_batch FROM grabbed_torrents WHERE series_id = ? AND torrent_name = ? ORDER BY grabbed_at DESC LIMIT 1",
    )
    .bind(series_id)
    .bind(torrent_name)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .map(|v| v != 0)
}

/// Get all grabs that have not yet been processed.
pub async fn get_all_pending(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, hash, torrent_name, series_id, episode_numbers, grabbed_at, \
                COALESCE(is_batch, 0) AS is_batch, download_client_id, verification, \
                misgrab_action, source_url, indexer_id, respect_seed_rules \
         FROM grabbed_torrents \
         WHERE state = 'pending' AND COALESCE(verification, '') != 'misgrab' \
         ORDER BY grabbed_at ASC",
    )
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            let is_batch_i: i64 = row.get("is_batch");
            GrabbedTorrent {
                verification: row
                    .try_get::<Option<String>, _>("verification")
                    .ok()
                    .flatten(),
                misgrab_action: row
                    .try_get::<Option<String>, _>("misgrab_action")
                    .ok()
                    .flatten(),
                source_url: row
                    .try_get::<Option<String>, _>("source_url")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
                respect_seed_rules: row
                    .try_get::<i64, _>("respect_seed_rules")
                    .map(|v| v != 0)
                    .unwrap_or(false),
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: "pending".to_string(),
                grabbed_at: row.get("grabbed_at"),
                is_batch: is_batch_i != 0,
                download_client_id: row
                    .try_get::<Option<i64>, _>("download_client_id")
                    .ok()
                    .flatten(),
            }
        })
        .collect())
}

/// The finished-seed sweep's work list: grabs fully imported
/// (`imported_at` set, `import_mode` not `partial`) whose item may still
/// be in a client. `mark_completed_no_import` rows and partial imports
/// never qualify: their download holds the only copy of something. Rows
/// leave through `stamp_client_removed`.
pub async fn list_imported_in_client(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let sql = format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE state = 'imported' AND imported_at IS NOT NULL \
           AND COALESCE(import_mode, '') != 'partial' \
           AND client_removed_at IS NULL AND hash != '' \
         ORDER BY grabbed_at ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// The item left its client (Ryokan removed it, or it was gone).
/// Idempotent; `record_grab`'s reactivation clears it.
pub async fn stamp_client_removed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET client_removed_at = CURRENT_TIMESTAMP \
         WHERE id = ? AND client_removed_at IS NULL",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// [`stamp_client_removed`] for many rows, in chunks of 500.
pub async fn stamp_client_removed_many(db: &SqlitePool, ids: &[i64]) -> Result<(), sqlx::Error> {
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "UPDATE grabbed_torrents SET client_removed_at = CURRENT_TIMESTAMP \
             WHERE client_removed_at IS NULL AND id IN ({placeholders})"
        );
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
        for id in chunk {
            q = q.bind(id);
        }
        q.execute(db).await?;
    }
    Ok(())
}

/// The mode the grab was imported under (`hardlink` / `copy` / `move`,
/// or `partial`); `None` for rows older than the column.
pub async fn import_mode(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT import_mode FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .flatten()
}

pub async fn stamp_import_mode(db: &SqlitePool, id: i64, mode: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET import_mode = ? WHERE id = ?")
        .bind(mode)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn client_removed_at(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT client_removed_at FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Only a `pending` grab becomes `imported`: a copy can run for minutes,
/// and a cancel meanwhile marks the grab `removed`, which must stick.
pub async fn mark_imported(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported', imported_at = CURRENT_TIMESTAMP \
          WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// [`mark_imported`] plus the import mode, in one statement; `true` when
/// the grab was still `pending`.
///
/// One statement on purpose: a partial import left `imported` with no
/// mode reads to the finished-seed sweep as a whole import, and it would
/// delete the download with the files never filed.
pub async fn mark_imported_as(db: &SqlitePool, id: i64, mode: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET state = 'imported', imported_at = CURRENT_TIMESTAMP, import_mode = ? \
         WHERE id = ? AND state = 'pending'",
    )
    .bind(mode)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Finish a grab with post-processing off: `imported`, so polling stops,
/// but `imported_at` stays NULL because Ryokan moved no file.
///
/// Only a `pending` grab, as in [`mark_imported`]; `true` when it was. A
/// download cancelled between the pass's read and this write must stay
/// cancelled.
pub async fn mark_completed_no_import(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported' WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Store the source paths Ryokan imported this grab from (a JSON array),
/// so deletes can find the download-side copy where inodes don't help
/// (copy and move modes). Per grab, not per episode.
pub async fn stamp_imported_source_paths(
    db: &SqlitePool,
    grab_id: i64,
    paths: &[String],
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(paths).unwrap_or_else(|_| "[]".into());
    sqlx::query("UPDATE grabbed_torrents SET imported_source_paths = ? WHERE id = ?")
        .bind(json)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// The paths [`stamp_imported_source_paths`] stored; empty when there are
/// none or they don't parse.
pub async fn get_imported_source_paths(db: &SqlitePool, grab_id: i64) -> Vec<String> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT imported_source_paths FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    match raw {
        Some(s) if !s.is_empty() => serde_json::from_str(&s).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// A download the library took only a part of before it would take no more
/// (a full disk). On the row, since the rest can be days away.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FiledInPart {
    /// The file list as the import read it, every wanted video whole. Asked
    /// again, a torrent client can call the download damaged once a move
    /// took files out of it, and a walk of a usenet job's folder doesn't
    /// find those files any more.
    pub files: Vec<DownloadFile>,
    /// What is in the library, by place in `files`.
    pub landed: BTreeMap<usize, LandedFile>,
}

/// Where one file of a download went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LandedFile {
    pub series_id: i64,
    /// None for a special, which is no episode.
    pub episodes: Vec<i32>,
    pub path: String,
}

pub async fn set_filed_in_part(
    db: &SqlitePool,
    grab_id: i64,
    part: &FiledInPart,
) -> Result<(), String> {
    let json = serde_json::to_string(part).map_err(|e| e.to_string())?;
    sqlx::query("UPDATE grabbed_torrents SET filed_in_part = ? WHERE id = ?")
        .bind(json)
        .bind(grab_id)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// What [`set_filed_in_part`] stored. `Err` is no answer: taken for nothing,
/// it would fail every file a move took out of the download.
pub async fn filed_in_part(
    db: &SqlitePool,
    grab_id: i64,
) -> Result<Option<FiledInPart>, sqlx::Error> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT filed_in_part FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await?
            .flatten();
    Ok(raw.and_then(|json| serde_json::from_str(&json).ok()))
}

/// `(grab_id, imported_source_paths_json)` for the series' imported
/// grabs. The delete fallback when no grab claims an episode whose file
/// exists: another grab may have imported it, and the caller matches by
/// inode against these paths.
pub async fn imported_source_paths_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, COALESCE(imported_source_paths, '') FROM grabbed_torrents \
         WHERE series_id = ? AND state = 'imported' \
         AND COALESCE(imported_source_paths, '') != ''",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|row| (row.get::<i64, _>(0), row.get::<String, _>(1)))
        .collect())
}

/// The library folders of the series a grab was for: its own, and each one
/// auto-expand gave a part of it to.
pub async fn series_folders(db: &SqlitePool, grab_id: i64) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT folder_name FROM series \
         WHERE id = (SELECT series_id FROM grabbed_torrents WHERE id = ?1) \
            OR id IN (SELECT series_id FROM grabbed_torrent_series WHERE grab_id = ?1)",
    )
    .bind(grab_id)
    .fetch_all(db)
    .await
}

/// [`series_folders`] of every grab with `hash`, in any state.
pub async fn series_folders_of_hash(
    db: &SqlitePool,
    hash: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT folder_name FROM series WHERE id IN ( \
             SELECT series_id FROM grabbed_torrents WHERE hash = ?1 COLLATE NOCASE \
             UNION \
             SELECT s.series_id FROM grabbed_torrent_series s \
             JOIN grabbed_torrents g ON g.id = s.grab_id WHERE g.hash = ?1 COLLATE NOCASE)",
    )
    .bind(hash)
    .fetch_all(db)
    .await
}

/// A grab's `client_content_path`, where a delete looks for the
/// download-side copy. Empty when unknown.
pub async fn get_client_content_path(db: &SqlitePool, grab_id: i64) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(client_content_path, '') FROM grabbed_torrents WHERE id = ?",
    )
    .bind(grab_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Where the downloads of every grab but `hash`'s were when they finished:
/// (release, `client_content_path`), whatever became of the grab.
pub async fn other_content_paths(
    db: &SqlitePool,
    hash: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT torrent_name, client_content_path FROM grabbed_torrents
         WHERE COALESCE(client_content_path, '') <> '' AND lower(hash) <> lower(?)",
    )
    .bind(hash)
    .fetch_all(db)
    .await
}

/// Whether `file` is all of some grab's download: a usenet job SAB gave
/// no folder of its own. A row stamped before that was told apart has a
/// path below the file.
pub async fn is_a_downloads_content_path(db: &SqlitePool, file: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents
         WHERE client_content_path = ?1
            OR substr(client_content_path, 1, length(?1) + 1) = ?1 || '/'
         LIMIT 1",
    )
    .bind(file)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Stamp the client-side path of the finished download (its
/// `content_path`, or `save_path` as fallback) the first time it is seen
/// complete. The library side is `episode_grab_history.file_name`.
/// Idempotent: a stamped row is left alone.
pub async fn stamp_client_content_path(
    db: &SqlitePool,
    id: i64,
    path: &str,
) -> Result<(), sqlx::Error> {
    if path.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE grabbed_torrents SET client_content_path = ?
         WHERE id = ? AND COALESCE(client_content_path, '') = ''",
    )
    .bind(path)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn mark_failed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET state = 'failed' WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// `mark_failed` plus a `failure_reason` the Downloads page and the
/// blocklist can tell apart from a client error or a misgrab.
pub async fn mark_failed_with_reason(
    db: &SqlitePool,
    id: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET state = 'failed', failure_reason = ? WHERE id = ?")
        .bind(reason)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Record when a tick first saw the client report the grab complete.
/// Idempotent, so the stall timer measures the whole "complete but not
/// imported" window. `record_grab`'s reactivation clears it.
pub async fn stamp_completed_seen(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = CURRENT_TIMESTAMP \
         WHERE id = ? AND completed_seen_at IS NULL",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Forget when a grab was first seen complete, so the next tick stamps
/// it anew: what kept its import waiting was not the download.
pub async fn restart_stall_clock(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = NULL WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// The `completed_seen_at` stamp (SQLite `CURRENT_TIMESTAMP` text), or
/// `None` when no tick has seen the grab complete yet.
pub async fn completed_seen_at(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT completed_seen_at FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Stamp the source indexer and its seed rules once the client has taken
/// the grab. `None` means Nyaa. `respect_seed_rules` is true
/// when the indexer has rules: deletes then leave the download to them.
/// `seed_rules_owed` says the client doesn't have them yet
/// ([`list_seed_rules_owed`]).
pub async fn set_indexer_attribution(
    db: &SqlitePool,
    grab_id: i64,
    indexer_id: Option<i64>,
    respect_seed_rules: bool,
    seed_rules_owed: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET indexer_id = ?, respect_seed_rules = ?, seed_rules_owed = ? \
         WHERE id = ?",
    )
    .bind(indexer_id)
    .bind(respect_seed_rules as i64)
    .bind(seed_rules_owed as i64)
    .bind(grab_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Grabs whose client still has to be given the indexer's seed rules and
/// whose download has a hash to set them by. In every state: a torrent
/// Ryokan replaced or blocklisted is left in the client for those rules.
pub async fn list_seed_rules_owed(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let sql = format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE seed_rules_owed = 1 AND client_removed_at IS NULL AND hash != '' \
         ORDER BY grabbed_at ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// The client has the seed rules, or there are none to give any more.
pub async fn clear_seed_rules_owed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET seed_rules_owed = 0 WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Overwrite a grab's `episode_numbers` (sorted, deduped) and `is_batch`
/// with what its files show. A title with no episode range (a BD batch
/// named by show only) is recorded as `[1]`, and the import would then
/// refuse every other episode's file.
pub async fn update_episode_coverage(
    db: &SqlitePool,
    grab_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
) -> Result<(), sqlx::Error> {
    let mut sorted: Vec<i32> = episode_numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let eps_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
    let is_batch_i = if is_batch { 1_i64 } else { 0_i64 };
    sqlx::query("UPDATE grabbed_torrents SET episode_numbers = ?, is_batch = ? WHERE id = ?")
        .bind(&eps_json)
        .bind(is_batch_i)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Record that Ryokan chose this release itself, for a grab found to be
/// its pick after the row was written (the replacement Mark failed
/// searched for); grab paths otherwise say so via
/// [`GrabAhead::automatic`]. Such a grab replaces a file only as an
/// upgrade (`source::judge_upgrade`); a person's pick is never marked
/// and lands whatever its quality. The upgrade settings in force go onto
/// the row with the mark ([`upgrade_settings_changed`]).
pub async fn mark_automatic(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    let upgrade_settings = upgrade_settings_in_force(db, grab_id).await?;
    stamp_automatic(db, grab_id, upgrade_settings.as_deref()).await
}

/// The upgrade settings the grab's series has now.
async fn upgrade_settings_in_force(
    db: &SqlitePool,
    grab_id: i64,
) -> Result<Option<String>, sqlx::Error> {
    let series_id: Option<i64> =
        sqlx::query_scalar("SELECT series_id FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await?;
    Ok(match series_id {
        Some(id) => crate::services::source::upgrade_settings_fingerprint(db, id).await,
        None => None,
    })
}

/// Record which search button found the grab. A batch search's files are
/// judged as upgrades, so the settings it was found under go with it, as in
/// [`mark_automatic`]. A failed write must not read as a failed grab.
async fn mark_found_by(db: &SqlitePool, grab_id: i64, button: ChosenBy) {
    let upgrade_settings = match button {
        ChosenBy::BatchSearch => upgrade_settings_in_force(db, grab_id).await.unwrap_or(None),
        _ => None,
    };
    let _ =
        sqlx::query("UPDATE grabbed_torrents SET automatic = ?, upgrade_settings = ? WHERE id = ?")
            .bind(button.stored())
            .bind(upgrade_settings)
            .bind(grab_id)
            .execute(db)
            .await;
}

async fn stamp_automatic(
    db: &SqlitePool,
    grab_id: i64,
    upgrade_settings: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET automatic = 1, upgrade_settings = ? WHERE id = ?")
        .bind(upgrade_settings)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether the user has changed what decides an upgrade of this series
/// (`source::upgrade_settings_fingerprint`) since Ryokan chose the grab.
/// False when either side is not known.
pub async fn upgrade_settings_changed(db: &SqlitePool, grab_id: i64) -> bool {
    let row: Option<(i64, Option<String>)> =
        sqlx::query_as("SELECT series_id, upgrade_settings FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    let Some((series_id, Some(chosen_under))) = row else {
        return false;
    };
    crate::services::source::upgrade_settings_fingerprint(db, series_id)
        .await
        .is_some_and(|now| now != chosen_under)
}

/// Whether the grab is automatic: nobody asked for it. False for old rows
/// and on a failed read: a grab of unknown origin counts as picked by hand.
pub async fn is_automatic(db: &SqlitePool, grab_id: i64) -> bool {
    stored_automatic(db, grab_id).await == ChosenBy::Ryokan.stored()
}

/// Whether a person picked the release, from a list. Not when they only
/// asked for one ([`AheadGrab::found_by_search`]).
pub async fn is_picked_by_person(db: &SqlitePool, grab_id: i64) -> bool {
    stored_automatic(db, grab_id).await == ChosenBy::Person.stored()
}

/// Whether the batch search found the pack
/// ([`AheadGrab::found_by_batch_search`]): a file of it replaces one only as
/// an upgrade, and one that is none is no fault of the pack.
pub async fn is_found_by_batch_search(db: &SqlitePool, grab_id: i64) -> bool {
    stored_automatic(db, grab_id).await == ChosenBy::BatchSearch.stored()
}

async fn stored_automatic(db: &SqlitePool, grab_id: i64) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(automatic, 0) FROM grabbed_torrents WHERE id = ?")
        .bind(grab_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(0)
}

/// Record whether the grab's download is still to be narrowed to its
/// series' files (`services::grab_narrowing`): `narrowing_owed` is 1 for
/// one that is, 2 for one that was ([`set_narrowed`]), else 0.
pub async fn set_narrowing_owed(
    db: &SqlitePool,
    grab_id: i64,
    owed: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET narrowing_owed = ? WHERE id = ?")
        .bind(i64::from(owed))
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Record that the grab's download was narrowed to its series' files, so
/// that [`owe_what_the_client_lost`] knows to do it again.
pub async fn set_narrowed(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET narrowing_owed = 2 WHERE id = ?")
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// The client lost what it was told about the grab's download: one that
/// was narrowed is to be narrowed again, and one under an indexer's seed
/// rules is owed them again.
pub async fn owe_what_the_client_lost(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET \
             narrowing_owed = CASE narrowing_owed WHEN 2 THEN 1 ELSE narrowing_owed END, \
             seed_rules_owed = CASE respect_seed_rules WHEN 1 THEN 1 ELSE seed_rules_owed END \
         WHERE id = ?",
    )
    .bind(grab_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Record that a person chose among the grab's files in the picker.
/// `joined`: the pick added files to a grab under way and skipped none, so
/// there is a choice to lose only when that grab's download was narrowed.
pub async fn mark_files_picked(
    db: &SqlitePool,
    grab_id: i64,
    joined: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET files_picked = 1 \
         WHERE id = ?1 AND (?2 = 0 OR narrowing_owed != 0)",
    )
    .bind(grab_id)
    .bind(i64::from(joined))
    .execute(db)
    .await?;
    Ok(())
}

/// Whether a person chose among the grab's files ([`mark_files_picked`]).
pub async fn files_were_picked(db: &SqlitePool, grab_id: i64) -> Result<bool, sqlx::Error> {
    let picked: Option<i64> =
        sqlx::query_scalar("SELECT files_picked FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await?;
    Ok(picked.is_some_and(|v| v != 0))
}

/// What a grab's row says of the files a person ticked in the picker.
#[derive(Debug)]
pub struct Pick {
    /// The client's indices, never an empty list: Transmission reads one as
    /// every file. `None` when the row only says that there was a choice.
    pub files: Option<Vec<usize>>,
    /// When the client was last told them.
    pub sent_at: String,
}

/// Record the files ticked in the picker, which the client was just told.
/// `joined`: they come on top of those of a grab under way. One that did
/// not come from the picker stays without a list, which would leave out
/// the files it had wanted all along, and so does one whose pick was
/// [dropped](drop_pick).
pub async fn set_picked_files(
    db: &SqlitePool,
    grab_id: i64,
    ticked: &[usize],
    joined: bool,
) -> Result<(), sqlx::Error> {
    let mut files = ticked.to_vec();
    if joined {
        let Some(earlier) = pick_of(db, grab_id).await?.and_then(|pick| pick.files) else {
            return Ok(());
        };
        files.extend(earlier);
    }
    files.sort_unstable();
    files.dedup();
    if files.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE grabbed_torrents SET picked_files = ?, picked_sent_at = CURRENT_TIMESTAMP \
         WHERE id = ?",
    )
    .bind(serde_json::json!(files).to_string())
    .bind(grab_id)
    .execute(db)
    .await?;
    Ok(())
}

/// A person has unticked every file in the client since the pick: what they
/// ticked in the picker no longer counts. That there was a choice still does
/// ([`files_were_picked`]).
pub async fn drop_pick(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET picked_files = ? WHERE id = ?")
        .bind(DROPPED_PICK)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// `picked_files` after [`drop_pick`].
const DROPPED_PICK: &str = "[]";

/// The grab's pick ([`set_picked_files`]), or `None` for a grab that did
/// not come from the picker or whose pick was [dropped](drop_pick).
pub async fn pick_of(db: &SqlitePool, grab_id: i64) -> Result<Option<Pick>, sqlx::Error> {
    let row: Option<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT files_picked, picked_files, COALESCE(picked_sent_at, grabbed_at) \
         FROM grabbed_torrents WHERE id = ?",
    )
    .bind(grab_id)
    .fetch_optional(db)
    .await?;
    Ok(row
        .filter(|(chosen, files, _)| match files.as_deref() {
            Some(files) => files != DROPPED_PICK,
            None => *chosen != 0,
        })
        .map(|(_, files, sent_at)| Pick {
            files: files
                .and_then(|json| serde_json::from_str::<Vec<usize>>(&json).ok())
                .filter(|files| !files.is_empty()),
            sent_at,
        }))
}

/// A pending grab still to be narrowed. A misgrab held for the person to
/// look at is not: narrowing ends with starting the download.
const OWES_NARROWING: &str = "narrowing_owed = 1 AND state = 'pending' \
     AND COALESCE(verification, '') != 'misgrab'";

/// Whether the grab's download is still to be narrowed. False on a
/// failed read.
pub async fn is_narrowing_owed(db: &SqlitePool, grab_id: i64) -> bool {
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
        "SELECT 1 FROM grabbed_torrents WHERE id = ? AND {OWES_NARROWING}"
    )))
    .bind(grab_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// The grabs still to be narrowed whose client can be asked for them.
pub async fn list_narrowing_owed(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE {OWES_NARROWING} AND hash != '' ORDER BY grabbed_at ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// The releases of `series_id` (of every series for `None`) whose imported
/// grabs were all Ryokan's own choice ([`is_automatic`]), as (series id,
/// release title). A title a person ever picked or searched for is not among
/// them.
pub async fn titles_picked_by_ryokan(
    db: &SqlitePool,
    series_id: Option<i64>,
) -> Result<HashSet<(i64, String)>, sqlx::Error> {
    let which = match series_id {
        Some(_) => "series_id = ?1",
        None => "?1 IS NULL AND series_id IS NOT NULL",
    };
    // `+state` keeps SQLite off the state index, which holds every import.
    let sql = format!(
        "SELECT series_id, torrent_name FROM grabbed_torrents \
         WHERE {which} AND +state = 'imported' \
         GROUP BY series_id, torrent_name \
         HAVING MIN(COALESCE(automatic, 0) = 1) = 1"
    );
    let rows: Vec<(i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(series_id)
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Record the best resolution the files of a refused upgrade measured.
pub async fn set_measured_resolution(
    db: &SqlitePool,
    grab_id: i64,
    measured: Resolution,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET measured_resolution = ? WHERE id = ?")
        .bind(measured.as_str())
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// The upgrades on the blocklist whose files had less resolution than the
/// title named, by (series id, episode), a pack's routes included. One series,
/// or every series with `None`. Taken off the blocklist, a release is no
/// longer among them.
pub async fn upgrades_that_fell_short(
    db: &SqlitePool,
    series_id: Option<i64>,
) -> Result<HashMap<(i64, i32), Vec<FellShort>>, sqlx::Error> {
    let rows: Vec<(i64, i32, String, String)> = sqlx::query_as(
        "SELECT g.series_id, e.value, g.torrent_name, g.measured_resolution
           FROM grabbed_torrents g,
                json_each(CASE WHEN json_valid(g.episode_numbers)
                               THEN g.episode_numbers ELSE '[]' END) e
          WHERE g.state = 'failed' AND g.measured_resolution IS NOT NULL
            AND (?1 IS NULL OR g.series_id = ?1) AND typeof(e.value) = 'integer'
         UNION ALL
         SELECT r.series_id, e.value, g.torrent_name, g.measured_resolution
           FROM grabbed_torrent_series r
           JOIN grabbed_torrents g ON g.id = r.grab_id,
                json_each(CASE WHEN json_valid(r.episode_numbers)
                               THEN r.episode_numbers ELSE '[]' END) e
          WHERE g.state = 'failed' AND g.measured_resolution IS NOT NULL
            AND (?1 IS NULL OR r.series_id = ?1) AND typeof(e.value) = 'integer'",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    let mut out: HashMap<(i64, i32), Vec<FellShort>> = HashMap::new();
    for (series, episode, title, measured) in rows {
        let named = Resolution::from_str(&release_title::release_fields(&title).resolution);
        let measured = Resolution::from_str(&measured);
        if measured.rank() < named.rank() {
            out.entry((series, episode))
                .or_default()
                .push(FellShort { named, measured });
        }
    }
    Ok(out)
}

/// From now on the grab imports only the files its routes name: its other
/// files are known to be no episode of the grab's own series.
pub async fn import_only_routed_files(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET routed_files_only = 1 WHERE id = ?")
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Record the only files of the download that are this grab's (the
/// client's indices), for a torrent an earlier grab took other files of.
/// `None`: every wanted file is.
pub async fn set_own_files(
    db: &SqlitePool,
    grab_id: i64,
    own_files: Option<&[usize]>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET own_files = ? WHERE id = ?")
        .bind(own_files.and_then(|ids| serde_json::to_string(ids).ok()))
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// The files [`set_own_files`] recorded. `None` on a failed read.
pub async fn own_files(db: &SqlitePool, grab_id: i64) -> Option<Vec<usize>> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT own_files FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
            .flatten();
    serde_json::from_str(&stored?).ok()
}

/// Add files a person picked to the ones [`set_own_files`] recorded, or the
/// import would leave them in a download it then calls finished. A grab
/// that recorded none takes every wanted file as it is.
pub async fn add_own_files(
    db: &SqlitePool,
    grab_id: i64,
    picked: &[usize],
) -> Result<(), sqlx::Error> {
    let Some(mut own) = own_files(db, grab_id).await else {
        return Ok(());
    };
    own.extend_from_slice(picked);
    own.sort_unstable();
    own.dedup();
    set_own_files(db, grab_id, Some(&own)).await
}

/// Whether the grab imports only the files its routes name
/// ([`hand_shared_grabs_to_siblings`] and [`import_only_routed_files`] set
/// it). False on a failed read.
pub async fn imports_routed_files_only(db: &SqlitePool, grab_id: i64) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(routed_files_only, 0) FROM grabbed_torrents WHERE id = ?",
    )
    .bind(grab_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some_and(|v| v != 0)
}

/// Stamp the `download_clients.id` that received the grab. NULL means
/// post-processing asks every client that could hold it.
pub async fn set_download_client(
    db: &SqlitePool,
    grab_id: i64,
    download_client_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET download_client_id = ? WHERE id = ?")
        .bind(download_client_id)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether the grab's client entry was deleted within the last hour. The
/// download may be in a client the user is about to add again, so that no
/// other one has it does not mean it is gone. True on a failed read.
pub async fn may_get_its_client_back(db: &SqlitePool, grab_id: i64) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents WHERE id = ? AND download_client_id IS NULL
         AND client_deleted_at > datetime('now', '-1 hour')",
    )
    .bind(grab_id)
    .fetch_optional(db)
    .await
    .map_or(true, |row| row.is_some())
}

/// The client listed the grab's download under Ryokan's category or label
/// `secs_ago`. Not written for less than [`LABEL_SEEN_EVERY_SECS`] of news,
/// so that the open series page doesn't write each time.
///
/// An import pass can come to a grab minutes after it took its list. Such a
/// list neither takes the time back nor undoes [`label_taken_off`].
pub async fn label_seen(db: &SqlitePool, grab_id: i64, secs_ago: i64) -> Result<(), sqlx::Error> {
    let known = match label_seen_at(db, grab_id).await?.as_deref() {
        Some("") => secs_ago > LABEL_SEEN_EVERY_SECS,
        Some(at) => crate::services::datetime::sqlite_age_secs(at)
            .is_some_and(|age| age < secs_ago + LABEL_SEEN_EVERY_SECS),
        None => false,
    };
    if known {
        return Ok(());
    }
    sqlx::query("UPDATE grabbed_torrents SET label_seen_at = datetime('now', ?) WHERE id = ?")
        .bind(format!("-{secs_ago} seconds"))
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Less than the minute between two passes, so that each of them writes.
/// With a time from before a restart, a label somebody takes off after it
/// reads as lost in it.
const LABEL_SEEN_EVERY_SECS: i64 = 30;

/// The download is without Ryokan's label though its client lost none:
/// somebody took it off or gave it another.
pub async fn label_taken_off(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    if label_seen_at(db, grab_id).await?.as_deref() == Some("") {
        return Ok(());
    }
    sqlx::query("UPDATE grabbed_torrents SET label_seen_at = '' WHERE id = ?")
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// How long ago the grab's download was last known to have Ryokan's label. A
/// client that started since can have lost it. 0 for one it was
/// [taken off](label_taken_off), also when that can't be read.
pub async fn label_age_secs(db: &SqlitePool, grab: &GrabbedTorrent) -> i64 {
    match label_seen_at(db, grab.id).await {
        Ok(Some(at)) => crate::services::datetime::sqlite_age_secs(&at),
        Ok(None) => crate::services::datetime::sqlite_age_secs(&grab.grabbed_at),
        Err(_) => None,
    }
    .unwrap_or(0)
}

async fn label_seen_at(db: &SqlitePool, grab_id: i64) -> Result<Option<String>, sqlx::Error> {
    let at: Option<Option<String>> =
        sqlx::query_scalar("SELECT label_seen_at FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await?;
    Ok(at.flatten())
}

/// Whether a `pending` or `imported` grab has `info_hash`.
pub async fn is_known_hash(db: &SqlitePool, info_hash: &str) -> bool {
    if info_hash.is_empty() {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents \
         WHERE hash = ? AND state IN ('pending', 'imported') \
         LIMIT 1",
    )
    .bind(info_hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Whether any grab has `hash`, ended ones included. A failed read says
/// yes: whoever asks is about to take the download for its own.
pub async fn was_ever_grabbed(db: &SqlitePool, hash: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS (SELECT 1 FROM grabbed_torrents WHERE hash = ? COLLATE NOCASE)",
    )
    .bind(hash)
    .fetch_one(db)
    .await
    .map_or(true, |found| found != 0)
}

/// Keep the name the client lists a grab's download under.
pub async fn set_client_name(db: &SqlitePool, id: i64, name: &str) -> Result<(), sqlx::Error> {
    // Read first: the series page asks every few seconds, and an UPDATE
    // takes the write lock even when it changes nothing.
    let kept: Option<String> =
        sqlx::query_scalar("SELECT client_name FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?;
    if kept.is_none_or(|kept| kept == name) {
        return Ok(());
    }
    sqlx::query("UPDATE grabbed_torrents SET client_name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The name [`set_client_name`] kept. `None` when there is none, or when a
/// grab of another release had the same: an indexer that gives every file
/// one name doesn't say which release it is.
pub async fn client_name(db: &SqlitePool, id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT client_name FROM grabbed_torrents AS g \
         WHERE id = ? AND client_name != '' \
           AND NOT EXISTS (SELECT 1 FROM grabbed_torrents AS other \
                           WHERE other.client_name = g.client_name \
                             AND other.torrent_name != g.torrent_name)",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Keep when a listed download will be whole, for [`may_have_been_whole`]:
/// `secs_left` from now, or never (`i64::MAX`) while nothing comes in
/// (`DownloadItem::secs_left`). NULL is left to mean that no list had it.
pub async fn set_whole_by(
    db: &SqlitePool,
    id: i64,
    secs_left: Option<i64>,
) -> Result<(), sqlx::Error> {
    // Read first, as in `set_client_name`.
    let Some(kept) =
        sqlx::query_scalar::<_, Option<i64>>("SELECT whole_by FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?
    else {
        return Ok(());
    };
    let now = crate::services::datetime::now_unix();
    let whole_by = secs_left.map_or(i64::MAX, |secs| now.saturating_add(secs));
    let same =
        kept.is_some_and(|kept| (kept <= now && whole_by <= now) || kept.abs_diff(whole_by) <= 5);
    if !same {
        sqlx::query("UPDATE grabbed_torrents SET whole_by = ? WHERE id = ?")
            .bind(whole_by)
            .bind(id)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Whether a grab's download, gone from a list its client gave at
/// `listed_at` (unix seconds), can have been finished by then: it was seen
/// whole, or had so little left that it was whole in between. So can one no
/// list ever had: a small download starts and finishes between two looks.
pub async fn may_have_been_whole(db: &SqlitePool, id: i64, listed_at: i64) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents WHERE id = ? AND (whole_by IS NULL OR whole_by <= ?)",
    )
    .bind(id)
    .bind(listed_at)
    .fetch_optional(db)
    .await
    .is_ok_and(|row| row.is_some())
}

/// Move a pending grab to the id its download runs under now
/// (`post_processing::retried`). `false`, with nothing changed, when the
/// grab ended or moved since it was read, or a grab has the new id.
pub async fn follow_to_new_id(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    new_id: &str,
) -> Result<bool, sqlx::Error> {
    let moved = sqlx::query(
        "UPDATE grabbed_torrents SET hash = ?1 \
         WHERE id = ?2 AND state = 'pending' AND hash = ?3 \
           AND NOT EXISTS (SELECT 1 FROM grabbed_torrents WHERE hash = ?1 COLLATE NOCASE)",
    )
    .bind(new_id)
    .bind(grab.id)
    .bind(&grab.hash)
    .execute(db)
    .await?;
    Ok(moved.rows_affected() > 0)
}

/// Whether a hash is a live grab's, seen from a moment in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashGrabbed {
    /// No `pending` or `imported` grab has it.
    Never,
    /// Only an `imported` grab recorded earlier than that.
    Before,
    /// A grab that is still `pending`, or one recorded since. Also the
    /// answer when the table cannot be read: whoever asks is about to
    /// delete a download.
    Since,
}

/// Whose download `info_hash` is for a preview opened at `since` (unix
/// seconds). `grabbed_at` is renewed when [`record_grab`] takes an
/// imported row over, so a re-grab counts from then.
pub async fn grabbed_since(db: &SqlitePool, info_hash: &str, since: i64) -> HashGrabbed {
    let rows: Result<Vec<bool>, sqlx::Error> = sqlx::query_scalar(
        "SELECT state = 'pending' \
             OR COALESCE(CAST(strftime('%s', grabbed_at) AS INTEGER) >= ?, 1) \
         FROM grabbed_torrents \
         WHERE hash = ? COLLATE NOCASE AND state IN ('pending', 'imported')",
    )
    .bind(since)
    .bind(info_hash)
    .fetch_all(db)
    .await;
    match rows {
        Ok(rows) if rows.is_empty() => HashGrabbed::Never,
        Ok(rows) if rows.iter().all(|since| !since) => HashGrabbed::Before,
        _ => HashGrabbed::Since,
    }
}

/// The state of the newest grab of each hash (`pending`, `imported` or
/// `failed`), keyed by lower-case hash, for marking search results. A
/// hash never grabbed is absent, and so is one whose newest grab is
/// `removed` or `replaced`, unless an older grab still blocklists it.
pub async fn states_for_hashes(
    db: &SqlitePool,
    hashes: &[String],
) -> std::collections::HashMap<String, String> {
    let wanted: Vec<String> = hashes
        .iter()
        .filter(|h| !h.is_empty())
        .map(|h| h.to_ascii_lowercase())
        .collect();
    if wanted.is_empty() {
        return std::collections::HashMap::new();
    }
    let placeholders = vec!["?"; wanted.len()].join(",");
    let sql = format!(
        "SELECT lower(hash), state FROM grabbed_torrents \
         WHERE lower(hash) IN ({placeholders}) ORDER BY id"
    );
    let mut query = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql));
    for hash in &wanted {
        query = query.bind(hash);
    }
    let mut states = std::collections::HashMap::new();
    // Oldest first, so the newest grab wins. A later `removed` or
    // `replaced` grab doesn't lift an older `failed` row's block, since
    // `is_blocklisted` (any `failed` row) still refuses the release.
    // Unblocking turns `failed` rows into `replaced`, which clears it.
    for (hash, state) in query.fetch_all(db).await.unwrap_or_default() {
        if matches!(state.as_str(), "pending" | "imported" | "failed") {
            states.insert(hash, state);
        } else if states.get(&hash).map(String::as_str) != Some("failed") {
            states.remove(&hash);
        }
    }
    states
}

/// The `download_client_id` of the newest grab with `hash`, for queue
/// actions that carry only the hash. `None` when unknown or unstamped;
/// callers then use the torrent default.
pub async fn client_id_for_hash(db: &SqlitePool, hash: &str) -> Option<i64> {
    if hash.is_empty() {
        return None;
    }
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT download_client_id FROM grabbed_torrents \
         WHERE hash = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Whether a grab with `info_hash` has `respect_seed_rules`: delete
/// paths then skip the client delete and let the indexer's seed rules
/// play out. False when absent (Nyaa grabs delete normally).
pub async fn respects_seed_rules(db: &SqlitePool, info_hash: &str) -> bool {
    if info_hash.is_empty() {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents \
         WHERE hash = ? AND respect_seed_rules = 1 \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(info_hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Fail every `pending` grab, which takes their hashes out of the partial
/// UNIQUE index so they can be grabbed again. Returns the count. No
/// `failure_reason` is written.
pub async fn mark_all_pending_failed(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result =
        sqlx::query("UPDATE grabbed_torrents SET state = 'failed' WHERE state = 'pending'")
            .execute(db)
            .await?;
    Ok(result.rows_affected())
}

pub async fn mark_removed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// [`mark_removed`] for a caller that judged the download gone from a
/// client listing and a row read a while ago: only a `pending` grab
/// changes; `true` when one did. An import (move mode, usenet) removes
/// the item from the client at once, and a stale reconcile must not
/// write `removed` over `imported`. On `false` the caller leaves the
/// tags alone too.
pub async fn mark_removed_if_pending(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// [`mark_removed_if_pending`] for a grab that is not in its client's list,
/// `grab` being the row as it was read before the list was taken.
///
/// Not while the client is still being asked for it: a link can take a
/// minute to answer, and a refusal then deletes the row, which a `removed`
/// one would outlive as a download that never was. Nor when the client took
/// it since: the list is older than the download, and nobody would record
/// it again.
pub async fn end_if_gone(db: &SqlitePool, grab: &GrabbedTorrent) -> Result<bool, sqlx::Error> {
    if is_being_sent(db, grab.id) {
        return Ok(false);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed' \
         WHERE id = ? AND state = 'pending' AND grabbed_at = ?",
    )
    .bind(grab.id)
    .bind(&grab.grabbed_at)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// [`mark_failed_with_reason`] for the import pass, whose pending list
/// is read when the pass begins: only a `pending` grab fails; `true`
/// when one did. A download cancelled during the pass must not land on
/// the blocklist. An empty `reason` is an import failure, as
/// [`mark_failed`] writes it.
pub async fn mark_failed_if_pending(
    db: &SqlitePool,
    id: i64,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = ? \
         WHERE id = ? AND state = 'pending'",
    )
    .bind(reason)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// One gate per grab between the import placing its files and a person
/// ending it (Cancel download, Mark failed). The import holds it from
/// just before its first file is placed until the outcome is on the row
/// ([`begin_filing`]); the ending only tries it, around its one state
/// write ([`end_unless_filing`]). So exactly one happens: the grab ends
/// and none of its files replaces anything, or the import goes through
/// and the person is told so. Without it, a cancel during the import's
/// file-list read was followed by the cancelled release replacing the
/// file on disk.
///
/// In memory: Ryokan is one process. Unheld entries are dropped on the
/// next use. The key includes the database ([`gate_key`]) so tests, each
/// with its own database and the same few ids, don't share gates.
type GrabGates = std::collections::HashMap<(usize, i64), std::sync::Arc<tokio::sync::Mutex<()>>>;
static GRAB_GATES: std::sync::LazyLock<std::sync::Mutex<GrabGates>> =
    std::sync::LazyLock::new(Default::default);

/// A row's id with the database it is in, for a table in memory. The pool's
/// connect options are one allocation shared by its clones for the pool's
/// life, so its address identifies the database.
pub(crate) fn gate_key(db: &SqlitePool, row_id: i64) -> (usize, i64) {
    let database = std::sync::Arc::as_ptr(&db.connect_options()) as usize;
    (database, row_id)
}

fn grab_gate(db: &SqlitePool, grab_id: i64) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let key = gate_key(db, grab_id);
    let mut gates = GRAB_GATES.lock().unwrap();
    // A gate with a handle outside the table is held or about to be.
    gates.retain(|held, gate| *held == key || std::sync::Arc::strong_count(gate) > 1);
    gates.entry(key).or_default().clone()
}

/// The import's hold on a grab while it files it ([`begin_filing`]).
pub(crate) struct Filing {
    _held: tokio::sync::OwnedMutexGuard<()>,
}

/// Take the grab's gate for the import. `None` when the grab is no
/// longer `pending` (ended while the import read its file list). Waits
/// at most for an ending's one statement.
pub(crate) async fn begin_filing(db: &SqlitePool, grab_id: i64) -> Option<Filing> {
    let held = grab_gate(db, grab_id).lock_owned().await;
    let pending = sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents WHERE id = ? AND state = 'pending'",
    )
    .bind(grab_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some();
    pending.then_some(Filing { _held: held })
}

/// How a person ends a grab that is under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Cancel download: `removed`.
    Removed,
    /// Mark failed: `failed`, which is the blocklist entry.
    Failed,
}

/// What [`end_unless_filing`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The grab was `pending` and is ended; the import will not file it.
    Yes,
    /// It was no longer `pending`: imported, or ended by someone else.
    NotPending,
    /// The import is putting its files in place right now. Nothing was
    /// changed.
    BeingImported,
}

/// End a `pending` grab for a person, unless the import has begun
/// filing it. Only the state write is done under the gate; the client
/// delete and row cleanup are the caller's, afterwards, so an import
/// never waits on a download client.
pub async fn end_unless_filing(
    db: &SqlitePool,
    grab_id: i64,
    ending: Ending,
) -> Result<Ended, sqlx::Error> {
    let gate = grab_gate(db, grab_id);
    let Ok(_held) = gate.try_lock() else {
        return Ok(Ended::BeingImported);
    };
    let landed = match ending {
        Ending::Removed => mark_removed_if_pending(db, grab_id).await?,
        Ending::Failed => mark_failed_if_pending(db, grab_id, "").await?,
    };
    Ok(if landed {
        Ended::Yes
    } else {
        Ended::NotPending
    })
}

/// Take a failed grab off the blocklist without making it importable:
/// `removed`. For a Mark failed with "add to the blocklist" unticked,
/// once the search for another release is over.
///
/// Unlike other `removed` grabs, its download is still in the client.
/// [`GIVEN_UP`] says so, and removing the series
/// ([`get_all_for_series`]) takes it.
pub async fn release_failed_to_removed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed', failure_reason = ? \
         WHERE id = ? AND state = 'failed'",
    )
    .bind(GIVEN_UP)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// End a pending grab the same way without it ever being on the
/// blocklist, for the import pass; `true` when it did.
pub async fn give_up_if_pending(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed', failure_reason = ? \
         WHERE id = ? AND state = 'pending'",
    )
    .bind(GIVEN_UP)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// `grabbed_torrents.failure_reason` of a `removed` grab whose download
/// was left in the client ([`release_failed_to_removed`],
/// [`give_up_if_pending`]).
const GIVEN_UP: &str = "given_up";

/// `grabbed_torrents.failure_reason` of a grab whose file the client
/// never got from the indexer (`DownloadItemState::NotFetched`). Nothing
/// was downloaded, so the row is `removed`: `failed` would keep a release
/// nobody has tried off every later search. It does count as a failure
/// for the re-search's loop breaker ([`count_recent_failed`]).
pub const NOT_FETCHED: &str = "not_fetched";

/// End a pending grab as [`NOT_FETCHED`]; `true` when it did.
pub async fn mark_not_fetched_if_pending(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed', failure_reason = ? \
         WHERE id = ? AND state = 'pending'",
    )
    .bind(NOT_FETCHED)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Blocklist the series' [`NOT_FETCHED`] releases while a replacement for
/// `grab_id` is searched for, or the search takes the best of them again
/// from the same indexer: that grab's, and those grabbed in the last
/// `hours`. A client can wait out a daily limit for longer than that
/// before it gives up. [`unblock_not_fetched`] ends it.
pub async fn block_not_fetched(
    db: &SqlitePool,
    series_id: i64,
    grab_id: i64,
    hours: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed' \
         WHERE series_id = ? AND state = 'removed' AND failure_reason = ? \
           AND (id = ? OR grabbed_at >= datetime('now', ? || ' hours'))",
    )
    .bind(series_id)
    .bind(NOT_FETCHED)
    .bind(grab_id)
    .bind(format!("-{hours}"))
    .execute(db)
    .await?;
    Ok(())
}

/// Take [`NOT_FETCHED`] releases off the blocklist: one series' after its
/// search, or all of them at start (a search cut by a restart).
pub async fn unblock_not_fetched(
    db: &SqlitePool,
    series_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed' \
         WHERE state = 'failed' AND failure_reason = ? AND series_id = COALESCE(?, series_id)",
    )
    .bind(NOT_FETCHED)
    .bind(series_id)
    .execute(db)
    .await?;
    Ok(())
}

/// What a grab's import read from its download folder, and whether it
/// can still be there ([`import_sources_for_series`]).
#[derive(Debug, Clone)]
pub struct ImportSources {
    pub grab_id: i64,
    pub hash: String,
    pub download_client_id: Option<i64>,
    pub state: String,
    /// `hardlink` / `copy` / `move`, `partial`, or empty for old rows.
    pub import_mode: String,
    /// The item left its client.
    pub client_removed: bool,
    /// When the import finished, in Unix seconds.
    pub imported_at: Option<i64>,
    /// `imported_source_paths`.
    pub paths: Vec<String>,
}

/// Every grab of a series with stamped source paths, in any state. Read
/// before unlinking anything under a download folder.
pub async fn import_sources_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<ImportSources>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, hash, download_client_id, state, COALESCE(import_mode, '') AS import_mode, \
                client_removed_at IS NOT NULL AS client_removed, imported_at, \
                imported_source_paths \
         FROM grabbed_torrents \
         WHERE series_id = ? AND COALESCE(imported_source_paths, '') != ''",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|row| ImportSources {
            grab_id: row.get("id"),
            hash: row.get("hash"),
            download_client_id: row.try_get("download_client_id").unwrap_or(None),
            state: row.get("state"),
            import_mode: row.get("import_mode"),
            client_removed: row.get("client_removed"),
            imported_at: row
                .try_get::<Option<String>, _>("imported_at")
                .ok()
                .flatten()
                .and_then(|at| crate::services::datetime::parse_sqlite(&at))
                .map(|at| at.unix_timestamp()),
            paths: serde_json::from_str(&row.get::<String, _>("imported_source_paths"))
                .unwrap_or_default(),
        })
        .collect())
}

/// Mark an imported grab `replaced` by the upgrade that landed over it
/// (a cancel is [`mark_removed`]). The history shows "replaced by" on
/// this row and a count on the replacing one.
pub async fn mark_replaced(
    db: &SqlitePool,
    id: i64,
    replaced_by_grab_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'replaced', replaced_by_grab_id = ? WHERE id = ?",
    )
    .bind(replaced_by_grab_id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// The `series_title` SELECT expression for a `title_language`, in the
/// fallback order of `services::nfo::title_for_preference` (keep them in
/// step). `NULLIF` because the title columns default to `''`, not NULL.
fn title_select_expr(preference: &str) -> &'static str {
    match preference {
        "romaji" => {
            "COALESCE(NULLIF(s.title_romaji, ''), NULLIF(s.title_english, ''), NULLIF(s.title_native, ''), s.title, '') AS series_title"
        }
        "native" => {
            "COALESCE(NULLIF(s.title_native, ''), NULLIF(s.title_english, ''), NULLIF(s.title_romaji, ''), s.title, '') AS series_title"
        }
        _ => {
            "COALESCE(NULLIF(s.title_english, ''), NULLIF(s.title_romaji, ''), NULLIF(s.title_native, ''), s.title, '') AS series_title"
        }
    }
}

/// Get all grabbed torrents with series title, ordered by most recent first.
pub async fn get_all_with_series(
    db: &SqlitePool,
    limit: i64,
    title_language: &str,
) -> Result<Vec<GrabbedTorrentWithSeries>, sqlx::Error> {
    let sql = format!(
        r#"SELECT g.id, g.hash, g.torrent_name, g.series_id, g.episode_numbers, g.state, g.grabbed_at, g.imported_at,
                  COALESCE(g.failure_reason, '') AS failure_reason,
                  {title_expr},
                  COALESCE(s.anilist_id, 0) AS anilist_id,
                  g.replaced_by_grab_id,
                  COALESCE(rby.torrent_name, '') AS replaced_by_torrent_name,
                  (SELECT COUNT(*) FROM grabbed_torrents rp WHERE rp.replaced_by_grab_id = g.id) AS replaces_count
           FROM grabbed_torrents g
           LEFT JOIN series s ON s.id = g.series_id
           LEFT JOIN grabbed_torrents rby ON rby.id = g.replaced_by_grab_id
           ORDER BY g.grabbed_at DESC
           LIMIT ?"#,
        title_expr = title_select_expr(title_language),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .fetch_all(db)
        .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            GrabbedTorrentWithSeries {
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: row.get("state"),
                grabbed_at: row.get("grabbed_at"),
                imported_at: row.get("imported_at"),
                series_title: row.get("series_title"),
                anilist_id: row.get("anilist_id"),
                replaced_by_grab_id: row.get("replaced_by_grab_id"),
                replaced_by_torrent_name: row.get("replaced_by_torrent_name"),
                replaces_count: row.get("replaces_count"),
                failure_reason: row.get("failure_reason"),
            }
        })
        .collect())
}

/// Every grab, newest first: of the series in `only`, or of all of them
/// when it is `None`.
pub async fn history(
    db: &SqlitePool,
    only: Option<&[i64]>,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    // JSON, since the list is as long as the caller's.
    let only = only.map(|ids| serde_json::to_string(ids).unwrap_or_default());
    let sql = format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE ?1 IS NULL OR series_id IN (SELECT value FROM json_each(?1)) \
         ORDER BY grabbed_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(only)
        .fetch_all(db)
        .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Get all failed/blocked torrents.
pub async fn get_blocked(
    db: &SqlitePool,
    title_language: &str,
) -> Result<Vec<GrabbedTorrentWithSeries>, sqlx::Error> {
    let sql = format!(
        r#"SELECT g.id, g.hash, g.torrent_name, g.series_id, g.episode_numbers, g.state, g.grabbed_at, g.imported_at,
                  COALESCE(g.failure_reason, '') AS failure_reason,
                  {title_expr},
                  COALESCE(s.anilist_id, 0) AS anilist_id,
                  g.replaced_by_grab_id,
                  '' AS replaced_by_torrent_name,
                  0 AS replaces_count
           FROM grabbed_torrents g
           LEFT JOIN series s ON s.id = g.series_id
           WHERE g.state = 'failed'
           ORDER BY g.grabbed_at DESC"#,
        title_expr = title_select_expr(title_language),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            GrabbedTorrentWithSeries {
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: row.get("state"),
                grabbed_at: row.get("grabbed_at"),
                imported_at: row.get("imported_at"),
                series_title: row.get("series_title"),
                anilist_id: row.get("anilist_id"),
                replaced_by_grab_id: row.get("replaced_by_grab_id"),
                replaced_by_torrent_name: row.get("replaced_by_torrent_name"),
                replaces_count: row.get("replaces_count"),
                failure_reason: row.get("failure_reason"),
            }
        })
        .collect())
}

/// Is this infohash blocklisted for every series? True when a
/// `grabbed_torrents` row for the hash is `failed` for a reason other
/// than a misgrab (see [`is_blocklisted_for`]).
pub async fn is_blocklisted(db: &SqlitePool, hash: &str) -> Result<bool, sqlx::Error> {
    is_blocklisted_for(db, hash, None).await
}

/// Is this infohash blocklisted for `series_id`? A misgrab means "not
/// this series", so it blocks the hash only for the series it was
/// grabbed for, not the one it really is. Any other failure blocks it
/// everywhere.
pub async fn is_blocklisted_for(
    db: &SqlitePool,
    hash: &str,
    series_id: Option<i64>,
) -> Result<bool, sqlx::Error> {
    if hash.is_empty() {
        return Ok(false);
    }
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM grabbed_torrents WHERE hash = ? AND state = 'failed' \
           AND (COALESCE(failure_reason, '') != 'misgrab' OR series_id = ?) LIMIT 1",
    )
    .bind(hash)
    .bind(series_id)
    .fetch_optional(db)
    .await?;
    Ok(existing.is_some())
}

/// Turn every `failed` row that blocks this hash for `series_id` (see
/// [`is_blocklisted_for`]) into `replaced`, pointing at the new grab.
/// Another series' misgrab row stays: it says the release is not that
/// series, which a grab for this one doesn't change.
///
/// `replaced`, not `removed`, so the trail to the new grab stays
/// walkable through `replaced_by_grab_id`.
pub async fn unblock_by_hash(
    db: &SqlitePool,
    hash: &str,
    replaced_by: i64,
    series_id: Option<i64>,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET state = 'replaced', replaced_by_grab_id = ? \
         WHERE hash = ? AND state = 'failed' \
           AND (COALESCE(failure_reason, '') != 'misgrab' OR series_id = ?)",
    )
    .bind(replaced_by)
    .bind(hash)
    .bind(series_id)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Mark a grabbed torrent as failed (blocklisted) by matching torrent name and series.
pub async fn mark_failed_by_name(
    db: &SqlitePool,
    series_id: i64,
    torrent_name: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed' WHERE series_id = ? AND torrent_name = ? AND state IN ('pending', 'imported')",
    )
    .bind(series_id)
    .bind(torrent_name)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Give a grab with no episode list the episodes its import landed: a
/// row written ahead ([`AheadGrab`]) whose process died before the
/// client answered has none. The import goes by file names, but
/// [`find_imported_for_episode`] finds a grab by its list. Never
/// replaces an existing list: false when there was one.
pub async fn fill_episode_numbers(
    db: &SqlitePool,
    id: i64,
    episode_numbers: &[i32],
) -> Result<bool, sqlx::Error> {
    let mut sorted: Vec<i32> = episode_numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return Ok(false);
    }
    let eps_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
    let filled = sqlx::query(
        "UPDATE grabbed_torrents SET episode_numbers = ? WHERE id = ? AND episode_numbers = '[]'",
    )
    .bind(&eps_json)
    .bind(id)
    .execute(db)
    .await?;
    Ok(filled.rows_affected() == 1)
}

/// Imported grabs of a series that cover an episode, e.g. an upgrade's
/// old torrent to clean up. Matches the grab's own `episode_numbers` and
/// also its routes, so a sibling series routed from a pack finds it too.
pub async fn find_imported_for_episode(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    // UNION dedups a grab that matches through both paths.
    let rows = sqlx::query(
        r#"SELECT id, hash, torrent_name, series_id, episode_numbers, grabbed_at, is_batch, download_client_id FROM (
             SELECT g.id AS id, g.hash AS hash, g.torrent_name AS torrent_name,
                    g.series_id AS series_id, g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at,
                    COALESCE(g.is_batch, 0) AS is_batch,
                    g.download_client_id AS download_client_id
             FROM grabbed_torrents g, json_each(g.episode_numbers) AS je
             WHERE g.series_id = ? AND je.value = ? AND g.state = 'imported'
             UNION
             SELECT g.id AS id, g.hash AS hash, g.torrent_name AS torrent_name,
                    g.series_id AS series_id, g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at,
                    COALESCE(g.is_batch, 0) AS is_batch,
                    g.download_client_id AS download_client_id
             FROM grabbed_torrents g
             JOIN grabbed_torrent_series r ON r.grab_id = g.id
             , json_each(r.episode_numbers) AS je
             WHERE r.series_id = ? AND je.value = ? AND g.state = 'imported'
           )
           ORDER BY grabbed_at DESC"#,
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(series_id)
    .bind(episode_number)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            let is_batch_i: i64 = row.get("is_batch");
            GrabbedTorrent {
                verification: row
                    .try_get::<Option<String>, _>("verification")
                    .ok()
                    .flatten(),
                misgrab_action: row
                    .try_get::<Option<String>, _>("misgrab_action")
                    .ok()
                    .flatten(),
                source_url: row
                    .try_get::<Option<String>, _>("source_url")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
                respect_seed_rules: row
                    .try_get::<i64, _>("respect_seed_rules")
                    .map(|v| v != 0)
                    .unwrap_or(false),
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: "imported".to_string(),
                grabbed_at: row.get("grabbed_at"),
                is_batch: is_batch_i != 0,
                download_client_id: row
                    .try_get::<Option<i64>, _>("download_client_id")
                    .ok()
                    .flatten(),
            }
        })
        .collect())
}

/// [`find_imported_for_episode`] for `pending` grabs (in the client, not
/// imported yet), for the cancel handler. A grab's `pending` is the
/// episode tag's `grabbed`: the two tables use different words.
pub async fn find_pending_for_episode(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, hash, torrent_name, series_id, episode_numbers, grabbed_at, is_batch, download_client_id FROM (
             SELECT g.id AS id, g.hash AS hash, g.torrent_name AS torrent_name,
                    g.series_id AS series_id, g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at,
                    COALESCE(g.is_batch, 0) AS is_batch,
                    g.download_client_id AS download_client_id
             FROM grabbed_torrents g, json_each(g.episode_numbers) AS je
             WHERE g.series_id = ? AND je.value = ? AND g.state = 'pending'
             UNION
             SELECT g.id AS id, g.hash AS hash, g.torrent_name AS torrent_name,
                    g.series_id AS series_id, g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at,
                    COALESCE(g.is_batch, 0) AS is_batch,
                    g.download_client_id AS download_client_id
             FROM grabbed_torrents g
             JOIN grabbed_torrent_series r ON r.grab_id = g.id
             , json_each(r.episode_numbers) AS je
             WHERE r.series_id = ? AND je.value = ? AND g.state = 'pending'
           )
           ORDER BY grabbed_at DESC"#,
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(series_id)
    .bind(episode_number)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            let is_batch_i: i64 = row.get("is_batch");
            GrabbedTorrent {
                verification: row
                    .try_get::<Option<String>, _>("verification")
                    .ok()
                    .flatten(),
                misgrab_action: row
                    .try_get::<Option<String>, _>("misgrab_action")
                    .ok()
                    .flatten(),
                source_url: row
                    .try_get::<Option<String>, _>("source_url")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
                respect_seed_rules: row
                    .try_get::<i64, _>("respect_seed_rules")
                    .map(|v| v != 0)
                    .unwrap_or(false),
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: "pending".to_string(),
                grabbed_at: row.get("grabbed_at"),
                is_batch: is_batch_i != 0,
                download_client_id: row
                    .try_get::<Option<i64>, _>("download_client_id")
                    .ok()
                    .flatten(),
            }
        })
        .collect())
}

/// `(torrent_name, episode_numbers)` of every imported grab covering the
/// series (routes included), newest first, in one query, so the library
/// scan can build a map instead of querying per file.
///
/// `UNION ALL`: the caller keeps the first entry per key, so SQLite's
/// dedup would be wasted.
pub async fn imported_grabs_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<(String, Vec<i32>)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT torrent_name, episode_numbers, grabbed_at FROM (
             SELECT g.torrent_name AS torrent_name,
                    g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at
             FROM grabbed_torrents g
             WHERE g.series_id = ? AND g.state = 'imported'
             UNION ALL
             SELECT g.torrent_name AS torrent_name,
                    r.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at
             FROM grabbed_torrents g
             JOIN grabbed_torrent_series r ON r.grab_id = g.id
             WHERE r.series_id = ? AND g.state = 'imported'
           )
           ORDER BY grabbed_at DESC"#,
    )
    .bind(series_id)
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let torrent_name: String = row.get("torrent_name");
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            (torrent_name, episode_numbers)
        })
        .collect())
}

/// The title of every grab of the series (routes included), whatever became
/// of it.
pub async fn titles_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<std::collections::HashSet<String>, sqlx::Error> {
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT torrent_name FROM grabbed_torrents WHERE series_id = ?1
         UNION
         SELECT g.torrent_name FROM grabbed_torrents g
         JOIN grabbed_torrent_series r ON r.grab_id = g.id
         WHERE r.series_id = ?1",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    Ok(titles.into_iter().collect())
}

/// Remove a grabbed torrent record entirely.
pub async fn remove(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether deleting `hash` (grab `grab_id` of `series_id`) from the
/// client would take another series' download with it: another series
/// has a live (`pending` / `imported`) grab of it, or the grab routes
/// files to another series. Ended grabs don't count, or an old misgrab
/// elsewhere would keep this series' download in the client forever. A
/// lookup error counts as in use: in doubt the data stays.
pub async fn hash_in_use_elsewhere(
    db: &SqlitePool,
    hash: &str,
    series_id: i64,
    grab_id: i64,
) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents \
                        WHERE hash = ? COLLATE NOCASE AND series_id != ? \
                          AND state IN ('pending', 'imported')) \
             OR EXISTS(SELECT 1 FROM grabbed_torrent_series \
                        WHERE grab_id = ? AND series_id != ?)",
    )
    .bind(hash)
    .bind(series_id)
    .bind(grab_id)
    .bind(series_id)
    .fetch_one(db)
    .await
    .map_or(true, |in_use| in_use != 0)
}

/// Before a series goes (or its grabs are cleared), hand each live pack
/// grabbed for it that also routes files to other series to one of
/// them. The row is the only thing tying the download to the siblings;
/// deleted with the series, it would leave the pack in the client with
/// nothing to import it for them.
///
/// The row takes the sibling's id and episodes (the lowest routed series
/// id, so the choice is stable), the departing series' route is dropped,
/// and `routed_files_only` is set so the departing series' files aren't
/// filed under the new owner. A `failed` grab is the departing series'
/// blocklist entry and goes with it. Returns how many were handed over.
///
/// `up_to`: the newest grab it takes ([`last_id`]), for a series that stays.
/// A pack grabbed for it since then is still its own.
pub async fn hand_shared_grabs_to_siblings(
    db: &SqlitePool,
    series_id: i64,
    up_to: Option<i64>,
) -> Result<u64, sqlx::Error> {
    let shared: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT g.id, r.series_id, r.episode_numbers \
         FROM grabbed_torrents g \
         JOIN grabbed_torrent_series r ON r.grab_id = g.id \
         WHERE g.series_id = ?1 AND g.state IN ('pending', 'imported') AND r.series_id != ?1 \
           AND (?2 IS NULL OR g.id <= ?2) \
         ORDER BY g.id, r.series_id",
    )
    .bind(series_id)
    .bind(up_to)
    .fetch_all(db)
    .await?;
    let mut handed = 0;
    let mut last_grab = None;
    for (grab_id, sibling_id, sibling_episodes) in shared {
        // One row per route; the first of each grab is its new owner.
        if last_grab == Some(grab_id) {
            continue;
        }
        last_grab = Some(grab_id);
        let mut tx = db.begin().await?;
        sqlx::query(
            "UPDATE grabbed_torrents \
             SET series_id = ?, episode_numbers = ?, routed_files_only = 1 WHERE id = ?",
        )
        .bind(sibling_id)
        .bind(&sibling_episodes)
        .bind(grab_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM grabbed_torrent_series WHERE grab_id = ? AND series_id = ?")
            .bind(grab_id)
            .bind(series_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        handed += 1;
    }
    Ok(handed)
}

/// Packs of other series that route files to `series_id`, which is
/// leaving: from now on they import only files their remaining routes
/// name (`routed_files_only`). Called in the transaction that deletes
/// the series, whose cascade drops its route.
///
/// Otherwise the departed series' files, named by no route, fall back
/// to the grab's own series: filed over its episodes, or two files for
/// one slot, which fails the whole pack and blocklists the release.
pub(crate) async fn route_only_packs_feeding(
    tx: &mut sqlx::SqliteConnection,
    series_id: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET routed_files_only = 1 \
         WHERE series_id != ?1 \
           AND id IN (SELECT grab_id FROM grabbed_torrent_series WHERE series_id = ?1)",
    )
    .bind(series_id)
    .execute(tx)
    .await?;
    Ok(result.rows_affected())
}

/// A live grab that went with its series (`series::remove_listing_live_grabs`).
#[derive(Debug, Clone)]
pub struct DepartedGrab {
    pub id: i64,
    pub hash: String,
    pub download_client_id: Option<i64>,
    pub respect_seed_rules: bool,
}

/// Delete the series' live grabs (`pending` / `imported`) and return
/// them. For `series::remove`'s transaction, so the caller learns what
/// the cascade would have dropped silently.
pub(crate) async fn take_live_for_series(
    tx: &mut sqlx::SqliteConnection,
    series_id: i64,
) -> Result<Vec<DepartedGrab>, sqlx::Error> {
    let rows = sqlx::query(
        "DELETE FROM grabbed_torrents \
         WHERE series_id = ? AND state IN ('pending', 'imported') \
         RETURNING id, hash, download_client_id, COALESCE(respect_seed_rules, 0) AS seed_rules",
    )
    .bind(series_id)
    .fetch_all(tx)
    .await?;
    Ok(rows
        .iter()
        .map(|row| DepartedGrab {
            id: row.get("id"),
            hash: row.get("hash"),
            download_client_id: row.try_get("download_client_id").unwrap_or(None),
            respect_seed_rules: row.get::<i64, _>("seed_rules") != 0,
        })
        .collect())
}

/// `(id, hash, client)` of every grab of `series_id` whose download can
/// still be in its client, for removing the series' downloads with it.
///
/// Not `removed` (cancelled or gone), `replaced` (taken out by its
/// upgrade, or kept for seed rules the caller honors anyway), or rows
/// stamped `client_removed_at`. Asking for those fails on clients that
/// fault on an unknown hash, and could delete a torrent the user since
/// re-added by hand under that hash. `failed` is listed (an import
/// failure leaves its download), and so is a [`GIVEN_UP`] `removed` row
/// until a later grab of the same hash speaks for the download.
pub async fn get_all_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<(i64, String, Option<i64>)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, hash, download_client_id FROM grabbed_torrents AS g \
         WHERE series_id = ? AND client_removed_at IS NULL \
           AND (state IN ('pending', 'imported', 'failed') \
                OR (state = 'removed' AND failure_reason = ? \
                    AND NOT EXISTS (SELECT 1 FROM grabbed_torrents AS later \
                                     WHERE later.hash = g.hash AND later.id > g.id)))",
    )
    .bind(series_id)
    .bind(GIVEN_UP)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let id: i64 = row.get("id");
            let hash: String = row.get("hash");
            let dc_id: Option<i64> = row.try_get("download_client_id").unwrap_or(None);
            (id, hash, dc_id)
        })
        .collect())
}

/// The newest grab's id, 0 with no grab. Ids are never used again, so every
/// grab recorded later has a higher one.
pub async fn last_id(db: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM grabbed_torrents")
        .fetch_one(db)
        .await
}

/// Delete the series' ended grabs up to `up_to` ([`last_id`]), when it goes
/// itself. A live one is newer than its cleanup, or could not be handed to
/// the sibling it feeds: `series::remove_listing_live_grabs` answers with it.
pub async fn delete_ended_for_series(
    db: &SqlitePool,
    series_id: i64,
    up_to: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "DELETE FROM grabbed_torrents \
         WHERE series_id = ? AND id <= ? AND state NOT IN ('pending', 'imported')",
    )
    .bind(series_id)
    .bind(up_to)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// The series' downloads are gone: mark its live grabs up to `up_to`
/// ([`last_id`]) `removed`. The rows stay, so the history keeps its trail,
/// `failed` rows keep blocking, and the grabs' titles still say which files
/// the library scan only filed under them. A pack that also feeds another
/// series is left for [`hand_shared_grabs_to_siblings`].
pub async fn mark_live_removed_for_series(
    db: &SqlitePool,
    series_id: i64,
    up_to: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed'
         WHERE series_id = ?1 AND id <= ?2 AND state IN ('pending', 'imported')
           AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_series r
                            WHERE r.grab_id = grabbed_torrents.id AND r.series_id != ?1)",
    )
    .bind(series_id)
    .bind(up_to)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GrabbedTorrentWithSeries {
    pub id: i64,
    pub hash: String,
    pub torrent_name: String,
    pub series_id: i64,
    pub episode_numbers: Vec<i32>,
    pub state: String,
    pub grabbed_at: String,
    pub imported_at: Option<String>,
    pub series_title: String,
    pub anilist_id: i64,
    /// For a `replaced` row, the grab that superseded it (an upgrade, or
    /// an unblock).
    pub replaced_by_grab_id: Option<i64>,
    /// That grab's title; empty when the pointer is NULL or dangles.
    pub replaced_by_torrent_name: String,
    /// How many grabs this one superseded.
    pub replaces_count: i64,
    /// Why a `failed` row is on the blocklist: `misgrab`,
    /// `import_stalled`, `client_error`, `not_an_upgrade`,
    /// `unusable_file`, or empty for an import failure.
    pub failure_reason: String,
}

impl GrabbedTorrentWithSeries {
    /// Short relative `grabbed_at` ("5h ago"), rendered server-side the
    /// same way `static/js/base.js` does so the page doesn't flash the
    /// raw timestamp. See `services::relative_time`.
    pub fn grabbed_at_relative(&self) -> String {
        crate::services::relative_time::humanize_sqlite_short_now(&self.grabbed_at)
    }

    /// The grab's episodes as the labels of the History and Blocklist
    /// tabs' Episodes column. See [`episode_run_labels`].
    pub fn episode_labels(&self) -> Vec<String> {
        episode_run_labels(&self.episode_numbers)
    }

    /// Label for the Blocklist tab's reason tag; empty when the row
    /// carries no reason. Unknown reasons show as stored.
    pub fn failure_reason_label(&self) -> &str {
        match self.failure_reason.as_str() {
            "misgrab" => "Misgrab",
            crate::services::post_processing::IMPORT_STALLED_REASON => "Import stalled",
            crate::services::redownload::CLIENT_ERROR_REASON => "Download failed",
            crate::services::post_processing::NOT_AN_UPGRADE_REASON => "Not an upgrade",
            crate::services::post_processing::UNUSABLE_FILE_REASON => "Unusable file",
            NOT_FETCHED => "Not fetched",
            other => other,
        }
    }
}

/// Labels [`episode_run_labels`] writes before counting the rest (two
/// lines of the Episodes column).
const EPISODE_LABELS_SHOWN: usize = 6;

/// Episode labels in the Wanted page's style, one per run: `E01-E12` for
/// a pack, `E03`, `E07` for scattered ones. Sorted and deduped. Past
/// [`EPISODE_LABELS_SHOWN`] the last label counts the rest (`+14 more`).
pub fn episode_run_labels(episodes: &[i32]) -> Vec<String> {
    let mut sorted = episodes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut runs: Vec<(i32, i32)> = Vec::new();
    for ep in sorted {
        match runs.last_mut() {
            Some((_, end)) if *end + 1 == ep => *end = ep,
            _ => runs.push((ep, ep)),
        }
    }
    let mut labels: Vec<String> = Vec::new();
    let mut left_out = 0_i64;
    for (i, (start, end)) in runs.into_iter().enumerate() {
        if i >= EPISODE_LABELS_SHOWN {
            left_out += i64::from(end) - i64::from(start) + 1;
        } else if start == end {
            labels.push(format!("E{start:02}"));
        } else {
            labels.push(format!("E{start:02}-E{end:02}"));
        }
    }
    if left_out > 0 {
        labels.push(format!("+{left_out} more"));
    }
    labels
}

#[cfg(test)]
mod tests;

// ── Misgrab guardrails ───────────────────────────────────────────────

/// What the file-list check saw, stored as JSON in
/// `grabbed_torrents.verification_detail` and shown on the Misgrabs tab.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VerificationDetail {
    /// A sample of the media file names (at most a handful).
    #[serde(default)]
    pub files: Vec<String>,
    /// Media files in the whole list ("24 files, first 5 shown").
    #[serde(default)]
    pub file_count: usize,
    /// The file that matched an alias, when one did.
    #[serde(default)]
    pub matched: Option<String>,
    /// One-line reason for the verdict.
    #[serde(default)]
    pub reason: String,
    /// Advisory notes (for example a season mismatch that did not
    /// change the verdict).
    #[serde(default)]
    pub notes: Vec<String>,
}

const GRAB_COLS: &str = "id, hash, torrent_name, series_id, episode_numbers, state, grabbed_at, \
     COALESCE(is_batch, 0) AS is_batch, download_client_id, verification, misgrab_action, \
     COALESCE(source_url, '') AS source_url, indexer_id, COALESCE(respect_seed_rules, 0) AS respect_seed_rules";

fn row_to_grab(row: &sqlx::sqlite::SqliteRow) -> GrabbedTorrent {
    let eps_json: String = row.get("episode_numbers");
    let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
    let is_batch_i: i64 = row.get("is_batch");
    GrabbedTorrent {
        id: row.get("id"),
        hash: row.get("hash"),
        torrent_name: row.get("torrent_name"),
        series_id: row.get("series_id"),
        episode_numbers,
        state: row.get("state"),
        grabbed_at: row.get("grabbed_at"),
        is_batch: is_batch_i != 0,
        download_client_id: row
            .try_get::<Option<i64>, _>("download_client_id")
            .ok()
            .flatten(),
        verification: row
            .try_get::<Option<String>, _>("verification")
            .ok()
            .flatten(),
        misgrab_action: row
            .try_get::<Option<String>, _>("misgrab_action")
            .ok()
            .flatten(),
        source_url: row.try_get::<String, _>("source_url").unwrap_or_default(),
        indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
        respect_seed_rules: row
            .try_get::<i64, _>("respect_seed_rules")
            .map(|v| v != 0)
            .unwrap_or(false),
    }
}

pub async fn get_by_id(db: &SqlitePool, id: i64) -> Result<Option<GrabbedTorrent>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_grab))
}

/// Record the file-list verdict once. Returns false when the row was
/// already stamped (a grab-time spawn and the sweep can race; the first
/// writer wins and the verdict never flips on its own).
pub async fn stamp_verification(
    db: &SqlitePool,
    id: i64,
    verdict: &str,
    detail_json: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET verification = ?, verified_at = CURRENT_TIMESTAMP, verification_detail = ? \
         WHERE id = ? AND verification IS NULL",
    )
    .bind(verdict)
    .bind(detail_json)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Take back an `unverifiable` verdict so the grab is judged again. Only
/// for one given without a file list
/// (`misgrab::reopen_verdict_given_without_files`); a verdict reached
/// from the files is never reopened.
pub async fn reopen_unverifiable(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET verification = NULL, verified_at = NULL, verification_detail = '' \
         WHERE id = ? AND verification = 'unverifiable'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn get_verification_detail(db: &SqlitePool, id: i64) -> VerificationDetail {
    sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(verification_detail, '') FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .and_then(|json| serde_json::from_str(&json).ok())
    .unwrap_or_default()
}

pub async fn get_verification(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT verification FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Whether Restore whitelisted the hash for this series, so a re-added
/// torrent (a new row) is never flagged again. Per series: a grab of it
/// for another series is judged as usual.
pub async fn is_whitelisted_hash(db: &SqlitePool, hash: &str, series_id: i64) -> bool {
    if hash.is_empty() {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents \
         WHERE hash = ? AND series_id = ? AND verification = 'whitelisted'",
    )
    .bind(hash)
    .bind(series_id)
    .fetch_one(db)
    .await
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// Whitelist every row of `series_id` for the hash (misgrab row
/// included). Other series' rows are left alone, since
/// [`is_whitelisted_hash`] is per series. With no series, every row for
/// the hash that is not a misgrab.
pub async fn whitelist_by_hash(
    db: &SqlitePool,
    hash: &str,
    series_id: Option<i64>,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET verification = 'whitelisted', reviewed_at = CURRENT_TIMESTAMP \
         WHERE hash = ?1 \
           AND CASE WHEN ?2 IS NULL THEN COALESCE(verification, '') != 'misgrab' \
                    ELSE series_id = ?2 END",
    )
    .bind(hash)
    .bind(series_id)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Pending grabs whose file list has not been checked yet, old enough
/// that the grab-time spawn has had its chance.
pub async fn list_unverified_pending(
    db: &SqlitePool,
    min_age_secs: i64,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE state = 'pending' AND verification IS NULL AND hash != '' \
           AND grabbed_at <= datetime('now', ? || ' seconds') \
         ORDER BY grabbed_at ASC"
    )))
    .bind(format!("-{min_age_secs}"))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Misgrabs the sweep has not acted on yet.
pub async fn list_unhandled_misgrabs(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE verification = 'misgrab' AND misgrab_action IS NULL \
         ORDER BY verified_at ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Misgrabs flagged and held in their client (auto-remove off) that
/// nobody has decided about.
pub async fn list_held_misgrabs(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE state = 'pending' AND verification = 'misgrab' \
           AND misgrab_action = 'flagged' AND hash != '' \
         ORDER BY grabbed_at ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Blocklist every active row for the hash (the grab and any sibling
/// rows auto-expand wrote) with a reason the Downloads page can show.
pub async fn mark_failed_by_hash_with_reason(
    db: &SqlitePool,
    hash: &str,
    reason: &str,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = ? \
         WHERE hash = ? AND state IN ('pending', 'imported')",
    )
    .bind(reason)
    .bind(hash)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

pub async fn set_misgrab_action(db: &SqlitePool, id: i64, action: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET misgrab_action = ? WHERE id = ?")
        .bind(action)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn mark_misgrab_reviewed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET reviewed_at = CURRENT_TIMESTAMP WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_source_url(db: &SqlitePool, id: i64, url: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET source_url = ? WHERE id = ?")
        .bind(url)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Keep the day the release was posted, for a grab whose episode only that
/// day can tell once the series' air dates are in.
pub async fn set_posted(db: &SqlitePool, id: i64, day: time::Date) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET posted = ? WHERE id = ?")
        .bind(crate::services::datetime::format_date(day))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The day the grab's release was posted, `None` where nothing kept it.
pub async fn posted(db: &SqlitePool, id: i64) -> Option<time::Date> {
    let day: Option<String> =
        sqlx::query_scalar("SELECT posted FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await
            .ok()?
            .flatten();
    crate::services::datetime::parse_date(&day?)
}

/// Blocklisted by hash (as in [`is_blocklisted_for`]) or by exact
/// release title for this series. Every `failed` row is a blocklist
/// entry; one that says only that its own download broke lets the other
/// downloads of the title through (`usenet_post::FailedGrab::keeps_out`).
/// `usenet` is the post on offer, `None` for a torrent.
pub async fn is_blocklisted_release(
    db: &SqlitePool,
    series_id: i64,
    hash: &str,
    title: &str,
    usenet: Option<&UsenetPost>,
) -> bool {
    let by_hash = !hash.is_empty()
        && sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM grabbed_torrents \
             WHERE state = 'failed' AND hash = ? \
               AND (COALESCE(failure_reason, '') != 'misgrab' OR series_id = ?)",
        )
        .bind(hash)
        .bind(series_id)
        .fetch_one(db)
        .await
        .is_ok_and(|n| n > 0);
    by_hash
        || sqlx::query_as::<_, (String, String, String)>(
            "SELECT hash, COALESCE(failure_reason, ''), usenet_post FROM grabbed_torrents \
             WHERE state = 'failed' AND series_id = ? AND torrent_name = ?",
        )
        .bind(series_id)
        .bind(title)
        .fetch_all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .any(|(hash, reason, post)| {
            usenet_post::FailedGrab::new(&hash, reason, &post).keeps_out(usenet)
        })
}

/// One read of the blocklist for a whole search: every failed hash, plus
/// the failed grabs of the series being searched, by lowercase title.
#[derive(Debug, Default, Clone)]
pub struct BlocklistSnapshot {
    hashes: std::collections::HashSet<String>,
    titles: std::collections::HashMap<String, Vec<usenet_post::FailedGrab>>,
}

impl BlocklistSnapshot {
    /// As [`is_blocklisted_release`].
    pub fn rejects(&self, hash: &str, title: &str, usenet: Option<&UsenetPost>) -> bool {
        (!hash.is_empty() && self.hashes.contains(&hash.to_ascii_lowercase()))
            || self
                .titles
                .get(&title.to_lowercase())
                .is_some_and(|failed| failed.iter().any(|grab| grab.keeps_out(usenet)))
    }

    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty() && self.titles.is_empty()
    }
}

pub async fn blocklist_snapshot(db: &SqlitePool, anilist_id: i64) -> BlocklistSnapshot {
    let mut snapshot = BlocklistSnapshot::default();
    // Two indexed reads instead of one joined scan: hashes off
    // `idx_grabbed_torrents_state`, titles off the partial
    // `(series_id, torrent_name) WHERE state = 'failed'` index. A
    // misgrab's hash counts only for its own series.
    if let Ok(hashes) = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT hash FROM grabbed_torrents WHERE state = 'failed' AND hash != '' \
           AND (COALESCE(failure_reason, '') != 'misgrab' \
                OR series_id IN (SELECT id FROM series WHERE anilist_id = ?))",
    )
    .bind(anilist_id)
    .fetch_all(db)
    .await
    {
        snapshot
            .hashes
            .extend(hashes.into_iter().map(|h| h.to_ascii_lowercase()));
    }
    if let Ok(failed) = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT g.torrent_name, g.hash, COALESCE(g.failure_reason, ''), g.usenet_post \
         FROM series s \
         JOIN grabbed_torrents g ON g.series_id = s.id AND g.state = 'failed' \
         WHERE s.anilist_id = ? AND g.torrent_name != ''",
    )
    .bind(anilist_id)
    .fetch_all(db)
    .await
    {
        for (title, hash, reason, post) in failed {
            snapshot
                .titles
                .entry(title.to_lowercase())
                .or_default()
                .push(usenet_post::FailedGrab::new(&hash, reason, &post));
        }
    }
    snapshot
}

/// Record that the import pass which began at `pass` found this grab's
/// download failed in its client. The failures of one pass hold the same
/// text, and [`count_recent_failed`] counts them once.
pub async fn stamp_failed_in(db: &SqlitePool, id: i64, pass: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET failed_in_pass = ? WHERE id = ?")
        .bind(pass)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// How often a series' grabs of the last `hours` failed ([`NOT_FETCHED`]
/// ones too), the loop breaker for the re-search after a failed download.
/// Downloads that one pass found failed ([`stamp_failed_in`]) are one
/// failure: a server that went down takes a whole season's with it.
/// Windowed on grab time on purpose: the loop is quick re-grabs that keep
/// failing, while one old download failing after days is a single failure.
pub async fn count_recent_failed(
    db: &SqlitePool,
    series_id: i64,
    hours: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(DISTINCT COALESCE(failed_in_pass, 'grab ' || id)) FROM grabbed_torrents \
         WHERE series_id = ? \
           AND (state = 'failed' OR (state = 'removed' AND failure_reason = ?)) \
           AND grabbed_at >= datetime('now', ? || ' hours')",
    )
    .bind(series_id)
    .bind(NOT_FETCHED)
    .bind(format!("-{hours}"))
    .fetch_one(db)
    .await
}

/// Misgrabs detected for the series within the window; the re-search
/// loop breaker.
pub async fn count_recent_misgrabs(db: &SqlitePool, series_id: i64, hours: i64) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents \
         WHERE series_id = ? AND verification = 'misgrab' \
           AND verified_at >= datetime('now', ? || ' hours')",
    )
    .bind(series_id)
    .bind(format!("-{hours}"))
    .fetch_one(db)
    .await
    .unwrap_or(0)
}

/// A row on the System > Misgrabs tab.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MisgrabEntry {
    pub id: i64,
    pub hash: String,
    pub torrent_name: String,
    pub series_id: i64,
    pub anilist_id: i64,
    pub series_title: String,
    pub cover_url: String,
    pub episode_numbers: Vec<i32>,
    pub state: String,
    pub misgrab_action: String,
    pub verified_at: String,
    pub files_sample: Vec<String>,
    /// Total media files; 0 for old rows (see `total_files`).
    pub file_count: usize,
    pub notes: Vec<String>,
}

impl MisgrabEntry {
    /// Total media files, falling back to the sample size for rows
    /// written before the count existed.
    pub fn total_files(&self) -> usize {
        self.file_count.max(self.files_sample.len())
    }

    /// True when the sample does not show every file.
    pub fn files_truncated(&self) -> bool {
        self.total_files() > self.files_sample.len()
    }

    /// Human wording for the Status column.
    pub fn status_label(&self) -> &'static str {
        match self.misgrab_action.as_str() {
            "removed" => "Removed and blocklisted",
            "removed_no_delete" => "Blocklisted, kept in the client",
            "flagged" => "Held in client, not imported",
            _ => "Detected, action pending",
        }
    }
}

/// Detected misgrabs the user has not restored or dismissed.
pub async fn list_misgrabs(
    db: &SqlitePool,
    title_language: &str,
) -> Result<Vec<MisgrabEntry>, sqlx::Error> {
    let sql = format!(
        r#"SELECT g.id, g.hash, g.torrent_name, g.series_id, g.episode_numbers, g.state,
                  COALESCE(g.misgrab_action, '') AS misgrab_action,
                  COALESCE(g.verified_at, '') AS verified_at,
                  COALESCE(g.verification_detail, '') AS verification_detail,
                  {title_expr},
                  COALESCE(s.anilist_id, 0) AS anilist_id,
                  COALESCE(s.cover_url, '') AS cover_url
           FROM grabbed_torrents g
           LEFT JOIN series s ON s.id = g.series_id
           WHERE g.verification = 'misgrab' AND g.reviewed_at IS NULL
           ORDER BY g.verified_at DESC"#,
        title_expr = title_select_expr(title_language),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let detail_json: String = row.get("verification_detail");
            let detail: VerificationDetail = serde_json::from_str(&detail_json).unwrap_or_default();
            MisgrabEntry {
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                anilist_id: row.get("anilist_id"),
                series_title: row.get("series_title"),
                cover_url: row.get("cover_url"),
                episode_numbers: serde_json::from_str(&eps_json).unwrap_or_default(),
                state: row.get("state"),
                misgrab_action: row.get("misgrab_action"),
                verified_at: row.get("verified_at"),
                files_sample: detail.files,
                file_count: detail.file_count,
                notes: detail.notes,
            }
        })
        .collect())
}
