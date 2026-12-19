use sqlx::{Row, SqlitePool};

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
    /// Whether the original Nyaa listing was marked as a batch/season
    /// pack. Persisted at grab time so the post-download classifier can
    /// re-run Layer 4 (temporal inference) with the same value the
    /// pre-download pass used — otherwise the "finished 1+ year ago +
    /// batch → BluRay" rule never fires on library-sweep reclassifies.
    pub is_batch: bool,
    /// Multi-client refactor — id of the `download_clients` row this
    /// grab was dispatched to. NULL on legacy rows (pre-multi-client
    /// upgrade) and on grabs whose pin resolution returned None.
    /// Post-processing routes `list_scoped` / `get_files` against the
    /// recorded client; falls back to the current default when NULL.
    pub download_client_id: Option<i64>,
    /// Misgrab guardrails: NULL until the file list has been checked;
    /// then `verified`, `misgrab`, `whitelisted`, or `unverifiable`.
    pub verification: Option<String>,
    /// What the sweep did about a misgrab: `removed`,
    /// `removed_no_delete` (seed rules kept the torrent), or `flagged`.
    pub misgrab_action: Option<String>,
    /// The magnet or .torrent URL the grab was added with, so Restore
    /// can re-add it. Empty for paths that never had one.
    pub source_url: String,
    pub indexer_id: Option<i64>,
    pub respect_seed_rules: bool,
}

/// Record a torrent grab for post-processing.
///
/// Outcomes:
///
///  1. **Fresh insert** → `Ok(Some(new_id))`. No prior active row for
///     this hash — a new grab row is inserted at state `pending`.
///  2. **Reactivation** → `Ok(Some(existing_id))`. A prior row with the
///     same non-empty hash exists in state `imported`. That row is
///     flipped back to `pending`, `imported_at` and `client_content_path`
///     are cleared, and `series_id` / `episode_numbers` / `torrent_name`
///     / `is_batch` are refreshed to the new request. Post-processing
///     will re-import the torrent as if it were fresh. This handles
///     the "I deleted the library file, re-grabbed the same release,
///     nothing happened" drift case — without it, the `INSERT OR
///     IGNORE` silently swallowed the second grab and the episode tag
///     would get stuck at `grabbed` forever.
///  3. **Pending-row dedup** → `Ok(None)`. A prior row exists in state
///     `pending`. Another flow (typically post-processing mid-import)
///     is actively working on this hash and we must not clobber its
///     columns. Callers treat `None` as "in-flight, leave it alone"
///     and skip any follow-up route/tag writes.
///  4. **Empty-hash pass-through** → `Ok(Some(new_id))`. Hash is empty
///     (legacy grab paths). Partial UNIQUE index excludes empty-hash
///     rows, so a fresh insert can't trip that constraint. If the
///     INSERT OR IGNORE still returns no row id (an unexpected
///     NOT NULL / CHECK / UNIQUE violation that OR IGNORE swallowed),
///     we surface `Ok(None)` so the anomaly is visible rather than
///     papered over. FK violations aren't in that set —
///     `PRAGMA foreign_keys = ON` bubbles them up as `Err` via the
///     `?` before reaching this branch.
///
/// `is_batch` is the caller's view (from the Nyaa listing or search
/// hit) of whether the release is a batch/season pack. Persisted so
/// the post-download classifier can feed the same flag back into
/// Layer 4.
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

    // Step 1 — attempt a fresh insert. Partial UNIQUE index on (hash)
    // WHERE hash != '' AND state IN ('pending', 'imported') makes
    // INSERT OR IGNORE atomically dedup against an active row for the
    // same hash. Empty-hash rows bypass the index (see the outcome #3
    // comment on the fn) and always land.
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

    // Empty-hash insert can't conflict (excluded by partial index), so
    // reaching here with an empty hash means something else went wrong
    // (e.g. a FK violation on series_id). Report None to surface the
    // anomaly instead of silently papering over it.
    if hash.is_empty() {
        return Ok(None);
    }

    // Step 2 — dedup hit. Reactivate the existing row ONLY when it's
    // already imported. `RETURNING id` gives us the existing grab's
    // primary key so callers get a consistent `Some(id)` on the drift
    // path.
    //
    // Why gate on `state='imported'` instead of `IN ('pending',
    // 'imported')`:
    //   A `pending` row means another concurrent flow — most likely
    //   post-processing mid-import — is actively working on the
    //   torrent. `stamp_client_content_path` runs BEFORE `import_torrent`,
    //   so at that moment the row is `pending` with a non-empty
    //   `client_content_path`. If we null-clobbered those columns here,
    //   the in-flight import would finish on a row that no longer
    //   knows where the download client left the file. Leaving pending rows alone
    //   (and returning Ok(None) when the insert is deduped against a
    //   pending row) matches the pre-reactivation "silent dedup"
    //   semantics for the narrow "already in progress" case and only
    //   diverges for the drift case (imported row the user wants to
    //   re-import).
    //
    // Refresh series_id / episode_numbers / torrent_name / is_batch
    // from the new request: a user who re-grabs typed a release
    // against a different episode set than the original (e.g. was a
    // batch, now a single episode) should see post-processing import
    // the new intent, not the stale one.
    //
    // The verdict on its files goes too. It was reached for the grab
    // that is over, against that series' names, and a re-grab for
    // another series kept "verified, file names <the first series>":
    // the import judges only a grab nobody has judged, so the first
    // series' files were imported as the second's. A whitelist is the
    // user's own word that the release is this series', and stays for
    // the series it was given for. The old grab's file routes go the
    // same way (auto-expand writes them again for a pack), and so does
    // the "routed files only" mark of a hand-over.
    let mut tx = db.begin().await?;
    let reactivated: Option<i64> = sqlx::query_scalar(
        "UPDATE grabbed_torrents
         SET state = 'pending',
             imported_at = NULL,
             client_content_path = '',
             completed_seen_at = NULL,
             client_removed_at = NULL,
             automatic = 0,
             routed_files_only = 0,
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

/// The release is already a `pending` grab of this same series (picked
/// again from another episode's list while it downloads): its row
/// takes `episodes` on as well, and its id is the answer, so the
/// caller's tag rows have a grab behind them and the import claims the
/// files for them. `None` when no pending grab of this series has the
/// hash: the download is another series', and nothing was recorded for
/// this one.
///
/// For the paths a person waits on, after `sent` / [`record_grab`]
/// answered `None`. [`record_grab`] itself leaves a pending row alone,
/// whoever asks.
///
/// `by_hand` says a person picked the release. A grab Ryokan had begun
/// by itself is theirs from then on ([`is_automatic`]): it lands over a
/// file on disk whatever its quality.
pub async fn join_pending_grab(
    db: &SqlitePool,
    hash: &str,
    series_id: i64,
    episodes: &[i32],
    by_hand: bool,
) -> Option<i64> {
    if hash.is_empty() {
        return None;
    }
    let (id, stored): (i64, String) = sqlx::query_as(
        "SELECT id, episode_numbers FROM grabbed_torrents \
         WHERE hash = ? AND series_id = ? AND state = 'pending'",
    )
    .bind(hash)
    .bind(series_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()?;
    if by_hand {
        let _ = sqlx::query("UPDATE grabbed_torrents SET automatic = 0 WHERE id = ?")
            .bind(id)
            .execute(db)
            .await;
    }
    let mut claimed: Vec<i32> = serde_json::from_str(&stored).unwrap_or_default();
    // An empty list is a row with no episodes named (a pack read by
    // its files, a row written ahead): it claims every file already.
    if claimed.is_empty() {
        return Some(id);
    }
    claimed.extend_from_slice(episodes);
    claimed.sort_unstable();
    claimed.dedup();
    let eps_json = serde_json::to_string(&claimed).ok()?;
    sqlx::query(
        "UPDATE grabbed_torrents SET episode_numbers = ? WHERE id = ? AND state = 'pending'",
    )
    .bind(&eps_json)
    .bind(id)
    .execute(db)
    .await
    .ok()
    .filter(|done| done.rows_affected() == 1)
    .map(|_| id)
}

/// Whose download a release already is: the series of the `pending`
/// grab that holds `hash`, when there is one. Asked before a client is.
///
/// A download has one grab row, so a release that is downloading is one
/// series'. A second grab of it for that series joins the row
/// ([`join_pending_grab`]). For any other series it is refused, and it
/// has to be refused before the client hears of it: a selective add or a
/// file picker's selection changes which files of the download are
/// wanted, and that download is the first series'. A read that fails
/// says nothing, and the grab goes on as one of a release not seen
/// before.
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

/// The hash of every download a live grab holds (lower case), and
/// whether that grab is still `pending`. An imported grab counts while
/// its item has not left the client: a hash seen there after that is a
/// download added again.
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
/// found under. An imported grab of the same torrent is over with that,
/// as [`record_grab`] takes such a row over for a re-grab: only one live
/// row can have a hash. Answers `false`, with nothing changed, when the
/// grab is no longer pending or another pending grab has the hash.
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
    /// the row names, and an unstamped row is looked for in the default
    /// one.
    pub download_client_id: Option<i64>,
    /// The magnet or .torrent URL, which Restore re-adds from.
    pub source_url: &'a str,
    /// Ryokan chose the release itself (RSS, the upgrade search, an
    /// automatic search nobody waits on, autobrr): the import lets it
    /// replace a file only as an upgrade ([`is_automatic`]). Written
    /// with the row. It used to be stamped once the client had
    /// answered, so a row whose process died in between came back from
    /// the reconcile as a release a person picked, and replaced a
    /// pinned or better file.
    pub automatic: bool,
}

/// A grab's row, written before its release is sent to the client.
///
/// The order used to be the other way round everywhere: send, then
/// [`record_grab`]. A process that died in between (a power cut, a kill
/// at the end of a stop's grace period) left a download in the client
/// that Ryokan had no row for, so it was never imported, and the
/// episode it was for stayed wanted and was grabbed again. Sonarr has
/// the same order and survives it by adopting whatever sits in its
/// category by title; a title alone does not say which season or cour
/// an anime release belongs to, so Ryokan writes down what it meant to
/// grab first.
///
/// With the row first, the same death leaves one of two things, and the
/// reconcile in `post_processing::run_once` already handles both: a row
/// whose download is in the client, which is tracked and imported like
/// any other, or a row whose download never arrived, which is marked
/// removed within a minute like a download the user deleted.
///
/// Three outcomes, each one call:
///
/// * [`AheadGrab::sent`]: the client took it. Writes the final hash,
///   title and episodes onto the row and returns its id, in the place
///   and with the meaning `record_grab` had.
/// * [`AheadGrab::refused`]: the client answered with an error. The row
///   is deleted, so a failed grab leaves no trace, as before.
/// * Neither is called (the caller's future was dropped, or it died):
///   the row stays. Nobody knows whether the client has the release, so
///   the reconcile decides. There is deliberately no `Drop` that
///   deletes: a request cancelled while the client was still answering
///   would then lose a download the client went on to accept.
///
/// No row is written ahead, and `sent` falls back to `record_grab`,
/// when the hash is empty (a usenet release: the id is the client's to
/// give, so there is nothing to find the download by yet) or when a
/// live row already has it (`pending`: another flow owns it;
/// `imported`: a re-grab, which `record_grab` reactivates and which
/// could not be undone if the client then refused).
///
/// A series is not removed while a grab for it is between `write` and
/// its outcome ([`close_series_gate`]): the removal waits, so the
/// release it then finds a row for is in the client and goes with the
/// series' other downloads. A grab written after the removal finds the
/// series gone ([`AheadGrab::series_gone`]) and must not be sent:
/// nothing could record it, and the download would sit in the client
/// with no row and no series.
#[must_use = "call sent() once the client takes the release, or refused() when it errors"]
pub struct AheadGrab {
    db: SqlitePool,
    id: Option<i64>,
    series_gone: bool,
    /// [`GrabAhead::automatic`], for a grab `sent` records without a
    /// row written ahead.
    automatic: bool,
    /// Held until the grab has its outcome, or is dropped.
    _open: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

/// One gate per series, by library id: open to any number of grabs at
/// once, closed by the one removal. In memory, so it holds within one
/// process, which is all Ryokan runs as.
static SERIES_GATES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<i64, std::sync::Arc<tokio::sync::RwLock<()>>>>,
> = std::sync::LazyLock::new(Default::default);

fn series_gate(series_id: i64) -> std::sync::Arc<tokio::sync::RwLock<()>> {
    SERIES_GATES
        .lock()
        .unwrap()
        .entry(series_id)
        .or_default()
        .clone()
}

/// Wait for every grab of the series that is between its row and its
/// client's answer, and let no other begin until the guard drops.
/// `series::remove` holds it around the delete.
pub(crate) async fn close_series_gate(series_id: i64) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    series_gate(series_id).write_owned().await
}

/// Drop a removed series' gate, so the table holds only series that
/// are there. A grab still waiting on it holds its own handle, and
/// finds the series gone once it gets through.
pub(crate) fn forget_series_gate(series_id: i64) {
    SERIES_GATES.lock().unwrap().remove(&series_id);
}

impl AheadGrab {
    pub async fn write(db: &SqlitePool, grab: GrabAhead<'_>) -> Self {
        let open = series_gate(grab.series_id).read_owned().await;
        // Asked outright, not read off the insert's error: a hash that
        // is live for another series is ignored by the insert before
        // its foreign key is looked at, and an empty hash inserts
        // nothing. A failed read is not "gone".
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
                _open: None,
            };
        }
        let id = if grab.hash.is_empty() {
            None
        } else {
            sqlx::query_scalar(
                "INSERT OR IGNORE INTO grabbed_torrents
                     (hash, torrent_name, series_id, episode_numbers, state, is_batch,
                      download_client_id, source_url, automatic)
                 VALUES (?, ?, ?, '[]', 'pending', ?, ?, ?, ?)
                 RETURNING id",
            )
            .bind(grab.hash)
            .bind(grab.torrent_name)
            .bind(grab.series_id)
            .bind(i64::from(grab.is_batch))
            .bind(grab.download_client_id)
            .bind(grab.source_url)
            .bind(i64::from(grab.automatic))
            .fetch_optional(db)
            .await
            // A failed write is not a failed grab: the caller goes on
            // and records the grab after sending, as it always did.
            .unwrap_or(None)
        };
        Self {
            db: db.clone(),
            id,
            series_gone: false,
            automatic: grab.automatic,
            _open: Some(open),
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
            _open: None,
        }
    }

    /// The series the grab is for is no longer in the library (removed
    /// while the search that found the release was still running). The
    /// release must not be sent to the client.
    pub fn series_gone(&self) -> bool {
        self.series_gone
    }

    /// The id of the row written ahead, when one was.
    pub fn id(&self) -> Option<i64> {
        self.id
    }

    /// The client took the release. Same arguments and return value as
    /// [`record_grab`]; `hash` is the id the client answered with.
    ///
    /// The row this answers with carries [`GrabAhead::automatic`]
    /// whichever way it was written: on the row written ahead from the
    /// start, and stamped here on one recorded only now (no hash to
    /// write ahead by, or a re-grab of an imported release).
    pub async fn sent(
        mut self,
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
        let finished: Option<i64> = sqlx::query_scalar(
            "UPDATE OR IGNORE grabbed_torrents
             SET hash = ?, torrent_name = ?, series_id = ?, episode_numbers = ?, is_batch = ?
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
            // The row is no longer pending (the client was so slow that
            // the reconcile gave up on it, or someone removed it). The
            // release is in the client all the same, so record it.
            None => {
                self.record_afresh(hash, torrent_name, series_id, episode_numbers, is_batch)
                    .await
            }
        }
    }

    /// [`record_grab`] for a grab with no row written ahead, marked
    /// automatic when it is.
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
            // The grab is recorded either way; a failed stamp must not
            // read as a grab that was not.
            let _ = mark_automatic(&self.db, id).await;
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

/// Per-file routing row for a grabbed torrent. Used to drive
/// post-processing for multi-series batch releases: when a Phase 2
/// grab detects sibling series in a megapack, one of these gets
/// written per sibling (plus one for the parent, covering unclaimed
/// files). Post-processing iterates the torrent's video files and
/// consults the routes to decide which series' media folder each file
/// belongs to.
///
/// `file_indices` are zero-based indices into the torrent's canonical
/// file list as returned by qBit's `torrents/files` endpoint — the
/// same ordering the detection function saw at grab time.
///
/// `episode_numbers` is pre-parsed at grab time so post-processing
/// doesn't have to re-derive episode numbers from filenames (and so
/// we can record them on the parent `grabbed_torrents` row for the
/// existing `find_imported_for_episode` lookup to keep working).
#[derive(Debug, Clone)]
pub struct GrabSeriesRoute {
    pub grab_id: i64,
    pub series_id: i64,
    pub file_indices: Vec<usize>,
    pub episode_numbers: Vec<i32>,
    pub matched_subtitle: String,
    /// Amount to subtract from each file's parsed episode number at
    /// rename/tag time. Non-zero for siblings whose files use
    /// numbering that's continuous across the parent (e.g. an E14
    /// file in a 20-ep Owarimonogatari batch is actually Owari S2's
    /// E01 and needs `episode_offset = 13`). Zero for siblings with
    /// arc-local numbering.
    pub episode_offset: i32,
}

/// Write one or more `grabbed_torrent_series` rows for a freshly
/// recorded grab. Used by the Phase 2 auto-expand path in
/// `handlers::library` to persist per-sibling file routing. Single-
/// series grabs don't need to call this — post-processing falls
/// through to `grab.series_id` when no route rows exist.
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

/// Fetch every route row for a grab. Returns an empty vec for legacy
/// single-series grabs that predate Phase 2 — post-processing treats
/// an empty result as "route all files to grab.series_id" in that
/// case.
pub async fn get_series_routes(
    db: &SqlitePool,
    grab_id: i64,
) -> Result<Vec<GrabSeriesRoute>, sqlx::Error> {
    // COALESCE on episode_offset keeps legacy rows (written before
    // the ALTER TABLE migration) readable as offset=0.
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

/// Bulk variant of [`get_series_routes`] — fetches routes for many
/// grabs in one round-trip and groups by `grab_id`. The download-
/// progress poller calls this once per poll instead of fanning out
/// N queries for N pending grabs; the poller runs every few seconds
/// on every open series page, so the difference matters.
///
/// Grabs with no routes are simply absent from the result map; callers
/// should treat a missing entry as an empty route list.
pub async fn get_series_routes_for_grabs(
    db: &SqlitePool,
    grab_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<GrabSeriesRoute>>, sqlx::Error> {
    if grab_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    // sqlx doesn't bind `IN (?)` against a slice directly, so build
    // the placeholder list at runtime. `grab_ids` comes from a
    // `SELECT id FROM grabbed_torrents` loop so every value is a
    // trusted i64 — no injection surface.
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

/// Look up the stored `is_batch` flag for a grab by its torrent name.
/// Returns `None` when the row doesn't exist — that's the case for
/// externally-imported library files that Ryokan never grabbed, which
/// have no batch signal one way or the other.
///
/// Used by post-download reclassification: the classifier has the
/// torrent name (via `grab.torrent_name`) but needs to know if the
/// original grab was a batch to feed Layer 4 correctly.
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

/// Issue #228: grabs post-processing fully imported (`imported_at`
/// set and `import_mode` not `partial`; `mark_completed_no_import`
/// rows and partial imports never qualify, their download folder still
/// holds the only copy of something) whose item may still sit in a
/// download client (never removed by Ryokan, never seen gone). The
/// finished-seed sweep's work list; rows leave it through
/// `stamp_client_removed`.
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

/// Issue #228: the item left its download client (Ryokan removed it,
/// or it was already gone). Idempotent; `record_grab`'s reactivation
/// clears it again.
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

/// Batch form of [`stamp_client_removed`] for the sweep's "already gone"
/// rows. Chunked so a first pass over a long history is a handful of
/// statements, not one per row.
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

/// Issue #228: the file-operation mode this grab was imported under
/// (`hardlink` / `copy` / `move`), or `partial` for a partial import;
/// `None` for rows imported before the column existed.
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

/// Only a `pending` grab becomes `imported`. A copy-mode import can run
/// for minutes, and a user who cancels meanwhile marks the grab `removed`
/// (and deletes its torrent); the unconditional UPDATE then flipped it
/// back to `imported` when the copy finished.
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

/// [`mark_imported`] with what kind of import it was (`hardlink` /
/// `copy` / `move`, or `partial`), in one statement, answering whether
/// the grab was still `pending` and is `imported` now.
///
/// The import pass used to write the state and the mode one after the
/// other. A process that stopped between the two left a partial
/// import's row `imported` with no mode, which the finished-seed sweep
/// reads as a whole import: once the client reported the seeding done
/// it deleted the download, with the files that were never filed in it.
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

/// Mark a grab as finalized without recording an actual import. Used by
/// `advance_state_without_import` when post-processing is disabled: the
/// torrent is complete on qBit's side and we want to stop polling it
/// (hence the `state = 'imported'` flip, which matches the unique-index
/// and pending-filter semantics elsewhere), but Ryokan never moved a
/// file, so `imported_at` stays NULL. Any future report or filter keyed
/// on `imported_at IS NOT NULL` will correctly see this grab as "not
/// imported by us."
///
/// Only a grab that is still `pending`, like [`mark_imported`], and the
/// answer says whether it was: the pass reads its grabs before it lists
/// the clients, and a download cancelled in between was written back
/// to `imported` and its episode shown as downloaded.
pub async fn mark_completed_no_import(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported' WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Stamp the qBit-reported content_path (or save_path fallback) on the
/// grabbed_torrents row the first time we observe the torrent as
/// complete. Sonarr-parity dual-path tracking: the qBit-side path is
/// recorded here; the library-side path lives on
/// `episode_grab_history.file_name` after post-processing.
///
/// Persist the source-side paths Ryokan imported from for this grab.
/// Stored as JSON array of strings in `grabbed_torrents.imported_source_paths`.
/// Per-grab (not per-episode) — fine because SAB grabs are 1:1 with jobs
/// and the per-episode delete path skips batch grabs at the client-delete
/// stage anyway. Used by `delete_episode_file` (in addition to the
/// inode-based fallback that covers hardlink mode) and by the series
/// remove path for copy-mode and move-mode imports where shared inodes
/// don't help.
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

/// Read back the JSON-array source paths persisted by
/// [`stamp_imported_source_paths`]. Empty Vec when the column is NULL,
/// the grab id doesn't exist, or the JSON parses badly — all benign
/// for the cleanup-pass caller (nothing to remove).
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

/// All `(grab_id, imported_source_paths_json)` tuples for grabs in
/// state='imported' for a given series. Used by the delete-from-disk
/// fallback when `find_imported_for_episode` returns empty for an
/// episode whose media file exists on disk — the file may have been
/// imported by a sibling grab whose `episode_numbers` doesn't claim
/// it (a side-effect of the pre-fix wide-walk SAB bug, where one
/// grab's import swept in files belonging to other SAB jobs in the
/// same complete dir). The caller then matches by inode against the
/// JSON paths to recover the real source file.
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

/// Read back `client_content_path` for a grab id. Used by the
/// delete-from-disk path to know where to look for the source file
/// to clean up alongside the media-library hardlink. Empty string
/// when the column is NULL or the grab id doesn't exist; both cases
/// are treated as "no source path known" by the caller.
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

/// Idempotent: `WHERE COALESCE(client_content_path, '') = ''` so a
/// later completion tick on an already-stamped row is a no-op.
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

/// Import robustness (#205): record the first post-processing tick that
/// saw the download client report this grab complete. Idempotent
/// (`WHERE completed_seen_at IS NULL`) so the stall timer measures the
/// whole "complete but not imported" window, not the latest tick.
/// Reactivating an imported row (`record_grab`) clears it again.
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

/// Issue #28 — stamp the indexer attribution + the
/// respect_seed_rules flag on a grab row after the grab has been
/// added to the download client and any per-indexer
/// `set_seed_rules` call has been made.
///
/// Called separately from `record_grab` (rather than added as
/// extra params) so existing call sites don't break, and so the
/// stamp can also fire from non-record_grab paths (e.g.,
/// commit_grab_and_expand) without restructuring those flows.
///
/// `indexer_id` of `None` means the grab came from Nyaa (the v1.4
/// default); the column stays NULL. `respect_seed_rules` flips
/// to true only when the indexer had real seed rules and the
/// client honored them — the delete-path skip and the
/// upgrade sweep's per-indexer rules in later PRs both key off
/// this flag.
pub async fn set_indexer_attribution(
    db: &SqlitePool,
    grab_id: i64,
    indexer_id: Option<i64>,
    respect_seed_rules: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET indexer_id = ?, respect_seed_rules = ? WHERE id = ?")
        .bind(indexer_id)
        .bind(respect_seed_rules as i64)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Update an existing grab row's batch metadata after auto-expand
/// inspected the actual file list and found more episodes than the
/// title-based `record_grab` registered. The motivating case: a BD
/// batch like "[Arid] Land of the Lustrous [Dual-Audio][BDRip 1080p
/// Hi10 FLAC] | Houseki no Kuni" has no episode-range token in the
/// title, so the title readers of the time (`parse_release_numbers`,
/// `batch_episode_numbers`, `detect_batch_from_title`, since replaced by
/// `release_title`) found no range, fell back to `[1]` and missed it (no `[bd]` / `(bd)` / `season pack` / `batch` /
/// `complete` keyword). The grab row lands as
/// `episode_numbers=[1], is_batch=0`, and post-processing's
/// `grab_claims_episode` guard rejects every file beyond ep 1 — the
/// remaining 11 episodes' history rows stay stuck at `grabbed`
/// forever even though the files imported to disk fine via
/// auto-expand's overflow path.
///
/// auto-expand has the actual file list at grab time. Once it walks
/// the parent files and discovers the real episode coverage, call
/// this helper to overwrite the grab row's `episode_numbers` (sorted,
/// deduped) and `is_batch` flag so post-processing's guard sees the
/// full picture when the torrent finally lands.
///
/// No-op (or a tightening) if `episode_numbers` is empty / single —
/// don't unset is_batch on a row that auto-expand legitimately
/// observed as single-file (would clobber the search-time classification
/// for an already-correct row).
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

/// Record that Ryokan chose this release itself. The grab paths say so
/// when they write the row ([`GrabAhead::automatic`]: RSS, the upgrade
/// search, an automatic search nobody waits on, autobrr); this is for a
/// grab that is found to be Ryokan's pick afterwards (the replacement
/// Mark failed searched for). The import reads it back through
/// [`is_automatic`] and lets such a grab replace a file on disk only
/// when it is an upgrade over it (`source::judge_upgrade`); a release
/// a person picked from a list is never marked, and lands whatever its
/// quality.
pub async fn mark_automatic(db: &SqlitePool, grab_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET automatic = 1 WHERE id = ?")
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether [`mark_automatic`] was called for the grab. False for every
/// row written before the column existed, and when the read fails: a
/// grab of unknown origin counts as picked by hand.
pub async fn is_automatic(db: &SqlitePool, grab_id: i64) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT COALESCE(automatic, 0) FROM grabbed_torrents WHERE id = ?")
        .bind(grab_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v != 0)
}

/// Whether the grab imports only the files its routes name
/// ([`hand_shared_grabs_to_siblings`] sets it). False when the read
/// fails, which is every grab's reading before the column existed.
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

/// Multi-client refactor — stamp the `download_clients.id` that
/// received the grab. NULL means "no pool entry at grab time" and
/// post-processing falls back to the current default. Called from
/// every dispatch site (autobrr, RSS, manual, auto-search) right
/// after `record_grab`.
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

/// Issue #28 — true when `info_hash` is already in
/// `grabbed_torrents` in any active state (`pending` or
/// `imported`). Used by the autobrr webhook to dedup against
/// already-handled releases — autobrr can race against torznab
/// polling and the user's manual UI grab.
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

/// The state of the newest grab of each of `hashes`: `pending`,
/// `imported` or `failed` (the blocklist), keyed by the hash in lower
/// case. A hash the table has never held is left out, and so is one
/// whose newest grab is `removed` or `replaced` (unless an older grab
/// of it is still on the blocklist): the Search page marks its results
/// from this, and those two leave nothing to say.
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
    // Oldest first, so the newest grab of a hash is the one kept. A
    // `removed` or `replaced` grab has nothing to say itself, but it
    // does not lift a block an older row still holds: the release was
    // shown with no tag while `is_blocklisted` (any `failed` row) went
    // on refusing it on every automatic path. Unblocking turns the
    // `failed` rows into `replaced`, so a release the user let back in
    // loses the tag as before.
    for (hash, state) in query.fetch_all(db).await.unwrap_or_default() {
        if matches!(state.as_str(), "pending" | "imported" | "failed") {
            states.insert(hash, state);
        } else if states.get(&hash).map(String::as_str) != Some("failed") {
            states.remove(&hash);
        }
    }
    states
}

/// Resolve a grab's `download_client_id` by hash. Used by the
/// queue-action endpoints (pause/resume/delete) so a SAB job's
/// nzo_id routes to the SAB client and a qBit hash routes to qBit
/// — the actions only carry the hash on the wire, not the client
/// id. Returns `None` for unknown hashes or for legacy rows that
/// pre-date the multi-client refactor (column NULL); callers fall
/// back to the torrent default in both cases.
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

/// Issue #28 — read back the `respect_seed_rules` flag for
/// a grab row by hash. Used by delete paths (manual delete,
/// upgrade-replace) to decide whether to skip the underlying
/// `client.delete()` call so the per-tracker seed-rule policy
/// can play out. Returns false (don't skip) when the row is
/// absent or has the flag clear; that matches the Nyaa-default
/// behavior — pre-#28 grabs and Nyaa grabs delete normally.
pub async fn respects_seed_rules(db: &SqlitePool, info_hash: &str) -> bool {
    if info_hash.is_empty() {
        return false;
    }
    // `WHERE respect_seed_rules = 1` makes the row's mere existence
    // the answer — no need to read the column value back.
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

/// Mark every `pending` grab row as `failed`. Used by the #63
/// client-switch handler: when the user changes `active_client` in
/// Settings, any grab that was in-flight against the old client is
/// now orphaned (the new client has never seen that hash). Dropping
/// them from `pending` means they fall out of the partial UNIQUE
/// index on `(hash) WHERE state IN ('pending', 'imported')` and the
/// user can cleanly re-grab in the new client without a dedupe
/// collision. Returns the number of rows updated so the caller can
/// surface "N pending grabs cancelled" in the UI notice.
///
/// No reason string is stored — `grabbed_torrents` has no free-text
/// failure_reason column today. Callers log the reason separately
/// at `info` level if they want it on the trail.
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

/// [`mark_removed`] for a caller that decided "this download is gone
/// from its client" from a client listing and a row it read a while
/// ago: only a grab that is still `pending` changes, and the answer
/// says whether one did. Post-processing imports a grab and, in move
/// mode or for a usenet job, deletes its item from the client at once;
/// a reconcile that had read the row as pending then found the item
/// missing and wrote `removed` over `imported`. When this answers
/// `false` the caller leaves the grab's tags alone too.
pub async fn mark_removed_if_pending(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// [`mark_failed_with_reason`] for the import pass, which judges each
/// grab against a list of pending grabs it read when the pass began:
/// only a grab that is still `pending` fails, and the answer says
/// whether one did. A download the user cancelled while an earlier
/// import of the same pass ran is `removed` by the time its turn
/// comes, and failing it then put a release they had only cancelled on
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

/// One gate per grab, by id, between the import putting the grab's
/// files in place and a person ending it (Cancel download, Mark
/// failed). The import holds it from just before its first file is
/// placed until the outcome is on the row ([`begin_filing`]); the
/// ending only ever tries it, around its one state write
/// ([`end_unless_filing`]). So exactly one of the two happens: the
/// grab is ended and none of its files replaces anything, or the
/// import goes through and the person is told so.
///
/// Without it a cancel that landed while the import was still asking
/// the client for the grab's file list marked the row removed, and the
/// import, which had read it as pending a moment earlier, went on and
/// replaced the file on disk with the release that had been cancelled.
///
/// In memory: one process is all Ryokan runs as. An entry nobody holds
/// is dropped the next time the table is used. The key names the
/// database as well as the grab ([`gate_key`]), so that tests, which
/// each have a database of their own with the same few ids in it and
/// share one process under plain `cargo test`, do not hold each
/// other's gates.
type GrabGates = std::collections::HashMap<(usize, i64), std::sync::Arc<tokio::sync::Mutex<()>>>;
static GRAB_GATES: std::sync::LazyLock<std::sync::Mutex<GrabGates>> =
    std::sync::LazyLock::new(Default::default);

/// The pool's own connect options are one allocation for as long as the
/// pool lives, shared by its clones: its address tells one database
/// from another.
fn gate_key(db: &SqlitePool, grab_id: i64) -> (usize, i64) {
    let database = std::sync::Arc::as_ptr(&db.connect_options()) as usize;
    (database, grab_id)
}

fn grab_gate(db: &SqlitePool, grab_id: i64) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let key = gate_key(db, grab_id);
    let mut gates = GRAB_GATES.lock().unwrap();
    // A handle outside the table is a gate somebody holds or is about
    // to take; the rest are of grabs that are done with.
    gates.retain(|held, gate| *held == key || std::sync::Arc::strong_count(gate) > 1);
    gates.entry(key).or_default().clone()
}

/// The import's hold on a grab while it files it ([`begin_filing`]).
pub(crate) struct Filing {
    _held: tokio::sync::OwnedMutexGuard<()>,
}

/// Take the grab's gate for the import, and say whether the grab is
/// still the import's to file: `None` when it is no longer `pending`
/// (ended while the import was reading its file list). The wait is for
/// an ending's one statement at most, since nothing else holds the gate.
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
/// filing it. The state write is the only thing done under the gate:
/// what follows it (asking the client to delete the download, clearing
/// the grab's rows) is the caller's to do afterwards, so an import
/// never waits on a download client for it.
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

/// Take a grab [`mark_failed_if_pending`] failed off the blocklist again
/// without making it importable: `removed`. For a Mark failed whose
/// "add to the blocklist" box was left unticked, once the search for
/// another release is over.
///
/// Its download is still in the client, unlike any other `removed`
/// grab's: Mark failed takes none out. [`GIVEN_UP`] on the row says so,
/// and the removal of the series ([`get_all_for_series`]) takes it.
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

/// `grabbed_torrents.failure_reason` of a `removed` grab whose download
/// was left in the client ([`release_failed_to_removed`]).
const GIVEN_UP: &str = "given_up";

/// What a grab's import left behind in its download folder, and what
/// says whether it is still there: see [`import_sources_for_series`].
#[derive(Debug, Clone)]
pub struct ImportSources {
    pub grab_id: i64,
    pub hash: String,
    pub download_client_id: Option<i64>,
    pub state: String,
    /// `hardlink` / `copy` / `move`, `partial`, or empty for a row
    /// imported before the column existed.
    pub import_mode: String,
    /// Set once the item left its client (Ryokan removed it, or it was
    /// seen gone).
    pub client_removed: bool,
    /// When the import finished, as Unix seconds.
    pub imported_at: Option<i64>,
    /// The paths the import read from (`imported_source_paths`).
    pub paths: Vec<String>,
}

/// Every grab of a series that stamped source paths at import, in any
/// state, with the columns that say whether those paths can still be
/// the files it imported. The episode delete and the series removal
/// read it before unlinking anything under a download folder.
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

/// Flip a previously-imported grab to the `replaced` state and stamp
/// `replaced_by_grab_id` with the id of the new grab that took its
/// place. Called by post-processing when a higher-scoring upgrade
/// lands on the same episode(s) as an existing import — distinct from
/// `mark_removed`, which is the user-cancel / cleanup path.
///
/// The history UI reads both columns: `replaced` rows show a "replaced
/// by <new release>" tooltip + link so users can see why an earlier
/// download disappeared, and the replacing grab's row surfaces a
/// "superseded N grabs" note derived from the reverse lookup.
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

/// Build the `series_title` SELECT expression honoring the user's
/// `title_language` preference. Mirrors the fallback order in
/// `services::nfo::title_for_preference` — `NULLIF(col, '')` is needed
/// because `series` columns are `NOT NULL DEFAULT ''` rather than
/// nullable, so a plain COALESCE would return the first empty string
/// instead of skipping to the next field.
///
/// Fallback order (must match nfo::title_for_preference):
/// - `romaji`  → english → native → title
/// - `native`  → english → romaji → title
/// - english / anything else → romaji → native → title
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

/// Is this infohash blocklisted for `series_id`? A misgrab verdict
/// means "not this series", so its failed row blocks the hash for the
/// series it was grabbed for only; it used to block the release for
/// the series it really is. Every other failure blocks it everywhere.
/// Checked by the interactive file-picker preview endpoint so the
/// modal can render the inline-unblock warning (plan decision #12),
/// and by autobrr.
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

/// Flip every `state='failed'` row that blocks this hash for
/// `series_id` (see [`is_blocklisted_for`]) to `state='replaced'` with
/// a back-pointer to the new grab id. Called by the inline-unblock path
/// in `handlers::grab::grab_confirm` and by the Misgrabs tab's Restore,
/// after `record_grab` writes the fresh pending row. Another series'
/// misgrab row stays: it says the release is not *that* series, which
/// a grab for this one doesn't change, and clearing it let that
/// series' automatic searches grab the release again.
///
/// Using `replaced` (rather than `removed`) preserves the hash→id
/// audit trail: the Downloads page's blocklist view filters on
/// `state='failed'`, and the new pending row's provenance is still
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

/// Give a grab that has no episode list the episodes its import
/// landed. A row written ahead of a send its process did not survive
/// ([`AheadGrab`]) is in that state: the list is written once the
/// client has answered, and nobody was there to hear the answer. The
/// import goes by the files' own names and does not need the list, but
/// the lookups below ([`find_imported_for_episode`]: an upgrade's old
/// torrent, an episode delete) find a grab by it. Never replaces a list
/// that is there.
pub async fn fill_episode_numbers(
    db: &SqlitePool,
    id: i64,
    episode_numbers: &[i32],
) -> Result<(), sqlx::Error> {
    let mut sorted: Vec<i32> = episode_numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return Ok(());
    }
    let eps_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
    sqlx::query(
        "UPDATE grabbed_torrents SET episode_numbers = ? WHERE id = ? AND episode_numbers = '[]'",
    )
    .bind(&eps_json)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Find previously imported grabs for a series that cover a given episode.
/// Used by post-processing to identify old torrents to clean up during upgrades.
///
/// Unions two paths so Phase 2 sibling-routed imports get found
/// correctly: (1) legacy path — grab rows where `series_id` is the
/// primary and the episode appears in `grabbed_torrents.episode_numbers`;
/// (2) routes path — grab rows where the series appears in
/// `grabbed_torrent_series` (as a sibling of a batch torrent) and the
/// episode appears in the route row's `episode_numbers`. Without the
/// second path, upgrades for a sibling series would never find the
/// batch import to clean up.
pub async fn find_imported_for_episode(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    // episode_numbers is stored as a JSON array, so we search with
    // json_each on both the legacy column and the routes column.
    // UNION dedups grabs where the same series matches through both
    // paths (parent of a single-series grab).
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

/// Same shape as [`find_imported_for_episode`] but for pending rows —
/// the torrent is in qBit but post-processing hasn't imported it yet.
/// Used by the cancel-pending handler to find what to pull out of qBit
/// before marking the row 'removed'.
///
/// `grabbed_torrents.state = 'pending'` is the on-the-wire label for
/// this stage (distinct from `episode_tags.state = 'grabbed'`, which
/// describes the episode's UI state and uses a different vocabulary
/// — yes, it's confusing). Returns both direct single-series grabs
/// and routed multi-series grabs (parent batch whose route targets
/// this series+episode), same UNION shape as the imported variant.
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

/// Bulk variant for post-processing's library scan: fetch every
/// imported grab covering this series in one round-trip, including
/// grabs that reach the series via the sibling-routes path. Returns
/// `(torrent_name, episode_numbers)` for each, sorted most-recent
/// first by `grabbed_at`.
///
/// scan_library_for_unclassified used to do *two* per-file queries
/// (`find_imported_for_episode` + a fallback `most_recent_…`) per
/// disk file inside a held POST_PROC_LOCK. For a 100-series, 24-ep
/// library that's ~4800 sequential round-trips per pass. With this
/// helper the caller pre-builds an in-memory map per series and the
/// per-file path is lock-free dictionary lookups.
///
/// `UNION ALL` (not `UNION`) because dedup falls naturally out of the
/// caller's `entry().or_insert_with()` first-write-wins semantics; we
/// don't pay for SQLite's UNION-side sort/hash.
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

/// Remove a grabbed torrent record entirely.
pub async fn remove(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether deleting `hash` (series `series_id`'s grab `grab_id`) from
/// the client would take another series' download with it: another
/// series has a live grab with that hash (this series' grab was
/// cancelled and the release re-grabbed there), or the grab is a batch
/// that also routes files to another series. A lookup error counts as
/// "in use", so in doubt the data stays.
///
/// Live is `pending` / `imported`, the states the partial unique index
/// on `hash` covers. A failed, removed or replaced row is a grab that
/// is over (an old misgrab of this release for another series, say),
/// and counting it left this series' own download in the client.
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

/// A pack grabbed for `series_id` that also routes files to other
/// series (auto-expand's `grabbed_torrent_series` rows) is handed to
/// one of them before the series goes, or before its grabs are cleared:
/// the row is the one thing that ties the download to the siblings,
/// and it belongs to the series it was grabbed for, so it used to go
/// with it. The pack stayed in the client, because a sibling uses it,
/// with nothing left to import it for that sibling or to find it by.
///
/// The row takes the sibling's id and episode list (the lowest series
/// id among its routes, so the choice is the same every time), the
/// departing series' own route is dropped, and `routed_files_only` is
/// set: the files no remaining route names were the departing series',
/// and the import must not file them under the new owner. Only a live
/// grab (`pending` / `imported`) is handed over; a failed one is the
/// departing series' blocklist entry and goes with it. Returns how
/// many were handed over.
pub async fn hand_shared_grabs_to_siblings(
    db: &SqlitePool,
    series_id: i64,
) -> Result<u64, sqlx::Error> {
    let shared: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT g.id, r.series_id, r.episode_numbers \
         FROM grabbed_torrents g \
         JOIN grabbed_torrent_series r ON r.grab_id = g.id \
         WHERE g.series_id = ? AND g.state IN ('pending', 'imported') AND r.series_id != ? \
         ORDER BY g.id, r.series_id",
    )
    .bind(series_id)
    .bind(series_id)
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

/// A pack grabbed for another series that routes files to `series_id`,
/// which is leaving the library: from here on it imports only the
/// files its remaining routes name (`routed_files_only`), as a pack
/// handed over by [`hand_shared_grabs_to_siblings`] does. Called in the
/// transaction that deletes the series, whose cascade takes the
/// departing series' route with it.
///
/// That route used to go without a word. The pack's own route was still
/// there, so siblings were not looked for again at import, and the
/// departed series' files, which no route named any more, fell back to
/// "the grab's series": filed as its episodes over the ones it had, or
/// two files for one slot, which failed the whole pack and blocklisted
/// the release.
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

/// Delete the series' live grabs (`pending` / `imported`) and say which
/// they were. For `series::remove`, inside the transaction that deletes
/// the series: the cascade would take them anyway, without a word.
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

/// The (id, hash, client) of every grab of `series_id` whose download
/// can still be in its client. Used by the "remove series" handler so
/// we can stop seeding and tell the client to drop the data when the
/// user removes a series from the library; without this, the client
/// keeps holding torrent state for a series Ryokan has already
/// forgotten about.
///
/// Not every row the series ever had. A `removed` grab was cancelled or
/// vanished from the client, a `replaced` one was taken out by the
/// upgrade that replaced it (or is kept for its seed rules, which the
/// caller honors anyway), and a row stamped `client_removed_at` was
/// taken out by the client cleanup. Asking for those again failed the
/// cleanup on a client that faults on an unknown hash, and deleted,
/// with its data, whatever sat in the client under an old cancelled
/// hash by then (a torrent the user had re-added by hand). A `failed`
/// grab is listed: an import failure leaves its download in the client.
/// So is a `removed` one that Mark failed gave up on ([`GIVEN_UP`]),
/// until a later grab of the same release has spoken for the download.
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

/// Delete every grabbed_torrents row for a series in one query. Called
/// after the per-torrent qBit delete pass during series removal so the
/// table doesn't accumulate stale rows pointing at hashes qBit no longer
/// knows about.
pub async fn delete_all_for_series(db: &SqlitePool, series_id: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM grabbed_torrents WHERE series_id = ?")
        .bind(series_id)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// A series' downloads are gone but the series stays (its files were
/// deleted from the library page): the grabs that were live are marked
/// `removed`, like a download the user deleted in the client. Unlike
/// [`delete_all_for_series`] the rows stay, so the history keeps its
/// trail and the `failed` rows, which are the series' blocklist, keep
/// blocking.
pub async fn mark_live_removed_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed'
         WHERE series_id = ? AND state IN ('pending', 'imported')",
    )
    .bind(series_id)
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
    /// When `state = 'replaced'`, the id of the grab that superseded
    /// this one (upgrade-driven replacement from post-processing).
    /// `None` for any other state and for replaced rows written before
    /// the column was introduced.
    pub replaced_by_grab_id: Option<i64>,
    /// Title of the grab referenced by `replaced_by_grab_id`, resolved
    /// via a LEFT JOIN at query time so the UI can render a "replaced
    /// by <release>" tooltip without a second round-trip. Empty when
    /// the pointer is NULL or dangles.
    pub replaced_by_torrent_name: String,
    /// Count of rows that carry `replaced_by_grab_id = this.id` — i.e.
    /// how many prior grabs this one superseded. Drives the
    /// "superseded N grabs" note on the replacing row. Zero for the
    /// common case.
    pub replaces_count: i64,
    /// Why a `failed` row is on the blocklist: `misgrab`,
    /// `import_stalled`, `client_error` (the download client reported
    /// the item failed), or empty for an import failure that recorded
    /// no reason.
    pub failure_reason: String,
}

impl GrabbedTorrentWithSeries {
    /// Server-rendered short-form humanized `grabbed_at` for the
    /// Downloads → History + Blocklist timestamp columns. Mirrors the
    /// JS renderer in `static/js/base.js` exactly so the 30s tick
    /// produces the same string (idempotent textContent assignment,
    /// no paint). Pre-rendering eliminates the boost-nav flash where
    /// the raw "2026-05-04 12:34:56" briefly showed before JS replaced
    /// it with "5h ago" — and the column-width snap that followed
    /// (table-layout: auto sized to the longer hidden text). See
    /// `services::relative_time` for the full rationale.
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
            other => other,
        }
    }
}

/// How many labels [`episode_run_labels`] writes before it counts the
/// rest: two lines of the Episodes column.
const EPISODE_LABELS_SHOWN: usize = 6;

/// Episode numbers as the labels the Wanted page and the Calendar use
/// (`E05`), one label a run of episodes: `E01-E12` for a pack, so a
/// season is one label and not a line of numbers, and `E03`, `E07` for
/// two picked apart. Sorted, each number once. Past
/// [`EPISODE_LABELS_SHOWN`] labels the last one counts the episodes
/// left out (`+14 more`), as the Wanted page does past its own limit.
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
    /// How many media files the list held in total, so the tab can say
    /// "24 files, first 5 shown" instead of counting the sample.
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

/// Take back an `unverifiable` verdict so the grab is judged again.
/// Only for one given without a file list to read
/// (`misgrab::reopen_verdict_given_without_files`); a verdict reached
/// from the files is never reopened. Returns whether it was taken back.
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

/// True when a row of this series for the hash was whitelisted by
/// Restore, so a re-added torrent (a new row) is never flagged again.
/// For the series only: the user said the release is that series', and
/// a later grab of it for another series is judged like any other.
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

/// Whitelist every row of `series_id` for the hash: the user said the
/// release is that series'. Another series' rows are left as they are,
/// its misgrab verdict (see [`unblock_by_hash`], so it stays on the
/// Misgrabs tab) and any other: [`is_whitelisted_hash`] is read per
/// series, and a row of another series marked here made a later grab
/// of the release for that series skip its verdict.
pub async fn whitelist_by_hash(
    db: &SqlitePool,
    hash: &str,
    series_id: Option<i64>,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    // The series' own rows, its misgrab row included. With no series
    // to go by, every row for the hash that is not a misgrab verdict,
    // as before.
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

/// Blocklist check by hash (any series, except a misgrab's, which is
/// this series only: see [`is_blocklisted_for`]) or by exact release
/// title for this series. The failed row written by a misgrab, an
/// import failure, or the user's "mark failed" is the blocklist entry.
pub async fn is_blocklisted_release(
    db: &SqlitePool,
    series_id: i64,
    hash: &str,
    title: &str,
) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents \
         WHERE state = 'failed' \
           AND ((? != '' AND hash = ? \
                 AND (COALESCE(failure_reason, '') != 'misgrab' OR series_id = ?)) \
                OR (series_id = ? AND torrent_name = ?))",
    )
    .bind(hash)
    .bind(hash)
    .bind(series_id)
    .bind(series_id)
    .bind(title)
    .fetch_one(db)
    .await
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// One read of the blocklist for a whole search: every failed hash, plus
/// the failed release titles of the series being searched.
#[derive(Debug, Default, Clone)]
pub struct BlocklistSnapshot {
    pub hashes: std::collections::HashSet<String>,
    pub titles: std::collections::HashSet<String>,
}

impl BlocklistSnapshot {
    pub fn rejects(&self, hash: &str, title: &str) -> bool {
        (!hash.is_empty() && self.hashes.contains(&hash.to_ascii_lowercase()))
            || self.titles.contains(&title.to_lowercase())
    }

    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty() && self.titles.is_empty()
    }
}

pub async fn blocklist_snapshot(db: &SqlitePool, anilist_id: i64) -> BlocklistSnapshot {
    let mut snapshot = BlocklistSnapshot::default();
    // Two indexed reads instead of one joined scan: failed hashes come
    // off `idx_grabbed_torrents_state`, and the titles only for the
    // series being searched through the partial
    // `(series_id, torrent_name) WHERE state = 'failed'` index.
    // A misgrab's hash counts only for the series it was misgrabbed for.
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
    if let Ok(titles) = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT g.torrent_name FROM series s \
         JOIN grabbed_torrents g ON g.series_id = s.id AND g.state = 'failed' \
         WHERE s.anilist_id = ? AND g.torrent_name != ''",
    )
    .bind(anilist_id)
    .fetch_all(db)
    .await
    {
        snapshot
            .titles
            .extend(titles.into_iter().map(|t| t.to_lowercase()));
    }
    snapshot
}

/// Failed grabs of a series *grabbed* within the last `hours`: the
/// loop breaker for the automatic re-search after a failed download.
/// Windowed on the grab time on purpose: the loop it breaks is a run
/// of quick re-grabs that keep failing, and each re-grab is a fresh
/// row; one old download that fails after days is a single failure.
pub async fn count_recent_failed(
    db: &SqlitePool,
    series_id: i64,
    hours: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents \
         WHERE series_id = ? AND state = 'failed' \
           AND grabbed_at >= datetime('now', ? || ' hours')",
    )
    .bind(series_id)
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
    /// Total media files in the release (0 for rows stamped before the
    /// count was recorded; the template then falls back to the sample).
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
            "removed_no_delete" => "Removed, kept seeding",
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
