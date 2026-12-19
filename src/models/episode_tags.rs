use sqlx::{Row, SqlitePool};

use crate::services::auto_search::{MatchProvenance, history_summary};
use crate::services::source::ClassificationResult;

/// One entry in the cross-series "needs review" list. Carries just enough
/// to render a row: series identity for the link, episode number, and the
/// current (uncertain) classification for context. Produced by
/// [`get_needs_review`].
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct NeedsReviewEntry {
    pub series_id: i64,
    pub series_anilist_id: i64,
    /// Default-language title (English with romaji fallback). Kept for
    /// callers that don't honor the user's title-language preference.
    /// The Needs Review UI uses the three variants below to drive the
    /// `.title-switcher` CSS pattern; this field stays as a no-JS
    /// fallback.
    pub series_title: String,
    /// Title variants for the language-preference switcher. Empty
    /// strings when the source row didn't carry that variant; the
    /// template's `{% if !empty %}…{% else %}fallback{% endif %}`
    /// chain mirrors what library-card titles do.
    pub series_title_english: String,
    pub series_title_romaji: String,
    pub series_title_native: String,
    pub cover_url: String,
    pub episode_number: i32,
    pub quality_tag: String,
    pub release_title: String,
    pub release_group: String,
    pub source: String,
    pub resolution: String,
    /// Sonarr-parity BD variant flags. Surfaced on Needs Review so the
    /// inline-override dropdown can pre-fill `bluray_remux` / `bluray_bdmv`
    /// when the original verdict was the more specific variant — without
    /// these the pre-fill collapsed to plain `bluray` and the user lost
    /// the variant on every re-pick.
    pub is_remux: bool,
    pub is_bdmv: bool,
    /// Web sub-tier (`WEBDL` / `WEBRip`, or empty for Unknown). Same role
    /// as `is_remux` / `is_bdmv`: lets the inline pre-fill resolve
    /// `webrip` instead of plain `web` when that's what the classifier
    /// actually produced.
    pub web_kind: String,
    pub classification_confidence: f32,
    /// Serialized `Vec<SourceEvidence>` captured at classification time.
    /// Rendered inline by the Needs-Review UI so the user can see *why*
    /// the row was flagged without running a fresh classify. Empty string
    /// for legacy rows grabbed before the column existed.
    pub classification_evidence: String,
}

/// Return every episode currently flagged `needs_review = true` across the
/// entire library, joined with its series info. Used by the Phase 4
/// "Needs review" list view. Excludes rows the user has already manually
/// overridden (manual_override = 1 clears `needs_review` too, but we
/// filter defensively in case an older row has both set).
pub async fn get_needs_review(db: &SqlitePool) -> Result<Vec<NeedsReviewEntry>, sqlx::Error> {
    sqlx::query_as::<_, NeedsReviewEntry>(
        "SELECT t.series_id, t.episode_number, t.quality_tag, t.release_title, t.release_group,
                t.source, t.resolution,
                t.is_remux,
                COALESCE(t.is_bdmv, 0) AS is_bdmv,
                COALESCE(t.web_kind, '') AS web_kind,
                t.classification_confidence,
                COALESCE(t.classification_evidence, '') AS classification_evidence,
                s.anilist_id AS series_anilist_id,
                COALESCE(NULLIF(s.title_english, ''), NULLIF(s.title_romaji, ''), s.title) AS series_title,
                COALESCE(s.title_english, '') AS series_title_english,
                COALESCE(s.title_romaji, '') AS series_title_romaji,
                COALESCE(s.title_native, '') AS series_title_native,
                s.cover_url
         FROM episode_quality_tags t
         JOIN series s ON s.id = t.series_id
         WHERE t.needs_review = 1
           AND COALESCE(t.manual_override, 0) = 0
         ORDER BY s.title_english, t.episode_number",
    )
    .fetch_all(db)
    .await
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema, sqlx::FromRow)]
pub struct GrabHistoryEntry {
    pub id: i64,
    pub quality_tag: String,
    pub release_title: String,
    pub release_group: String,
    /// Post-processed on-disk file name for this episode. Seeded with
    /// the Nyaa release title at grab time, then overwritten with the
    /// Sonarr-style renamed file once post-processing imports the
    /// episode (e.g. `Jujutsu Kaisen - S01E06 - Hidden Inventory.mkv`).
    /// This is distinct from `release_title`, which carries the batch
    /// torrent's title unchanged even for per-episode rows of a pack.
    pub file_name: String,
    /// Size reported at grab time. For batch grabs this is the **whole
    /// torrent** total (same value replicated across every episode row
    /// of the batch — the episode detail modal reads it as "this came
    /// from an X GiB batch"). For single-episode grabs it is refined to
    /// the imported file's true size at post-process time. Zero only
    /// for pre-migration rows or cases where the size was never known.
    pub size_bytes: i64,
    /// True when the originating grab was a batch/pack. Used by the UI
    /// to decide whether `size_bytes` represents a whole-torrent total
    /// or a single-file size.
    pub is_batch: bool,
    pub grabbed_at: String,
    pub state: String,
    /// Info hash (or usenet job id) of this row's torrent, found the
    /// same way as `client_content_path`: the newest `grabbed_torrents`
    /// row for the same series and release title. Empty when unknown.
    /// The episode modal matches it against the download-progress
    /// poll so the State column can say what the client is doing with
    /// the torrent (seeding, paused).
    pub grab_hash: String,
    /// Client-side path of the completed torrent
    /// (`grabbed_torrents.client_content_path`). Empty until the
    /// post-processing sweep observes the torrent as complete. Sourced
    /// via a correlated subquery on this row's `release_title` +
    /// `series_id` so each grab history row shows the client path of
    /// *its* torrent, not the most recent one. Sonarr-parity dual-path
    /// tracking: this is the "DownloadClientItem.OutputPath" side;
    /// the `file_name` column above is the library path.
    ///
    /// Wire-level field name matches the DB column post-#63. The series
    /// modal reads `current.client_content_path` to populate the
    /// "output path" row when post-processing has stamped a result.
    #[serde(default)]
    #[sqlx(default)]
    pub client_content_path: String,
    /// Misgrab guardrails: how the release title matched the series at
    /// grab time. Empty strings and 0 for rows written before the
    /// columns existed and for paths that carry no provenance (RSS,
    /// autobrr, the picker).
    #[serde(default)]
    #[sqlx(default)]
    pub match_kind: String,
    #[serde(default)]
    #[sqlx(default)]
    pub match_phase: String,
    #[serde(default)]
    #[sqlx(default)]
    pub matched_alias: String,
    #[serde(default)]
    #[sqlx(default)]
    pub match_ratio: f64,
    /// Readable sentence built from the four columns; empty for legacy
    /// rows. The episode modal shows it under the release title.
    #[serde(default)]
    #[sqlx(default)]
    pub grab_match_summary: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
pub struct EpisodeQualityTag {
    /// Convenience for callers that hold a `Vec<EpisodeQualityTag>` and
    /// want to know which episode a row belongs to without rebuilding
    /// a HashMap. `get_for_series` still returns a HashMap keyed by
    /// this value for the in-memory lookup hot path.
    pub episode_number: i32,
    pub quality_tag: String,
    pub release_title: String,
    pub release_group: String,
    pub state: String,
    /// Structured source label ("BluRay", "Web", "DVD", "HDTV", "TV",
    /// "Unknown", or empty for rows grabbed before Phase 1b).
    pub source: String,
    /// Structured resolution label ("1080p", "720p", …, or empty).
    pub resolution: String,
    pub is_remux: bool,
    /// Sonarr-parity: true when the release is a raw BDMV / BD-Raw
    /// disc-structure release (distinct from `is_remux`). Mutually
    /// exclusive with `is_remux` at the label level.
    pub is_bdmv: bool,
    /// Sonarr-parity: WEB-DL vs WEBRip sub-classification when the
    /// filename was specific enough to tell. Empty string for legacy
    /// bare-WEB rows or non-Web sources.
    pub web_kind: String,
    pub classification_confidence: f32,
    pub needs_review: bool,
    /// True when the user has pinned this classification via the manual
    /// override picker. Prevents `update_classification` from overwriting
    /// on subsequent post-download re-classifies.
    pub manual_override: bool,
    /// Serialized `Vec<SourceEvidence>` captured at classification time.
    /// Empty string for legacy rows and for manually-overridden rows.
    /// Consumers (the Needs-Review UI) `serde_json::from_str` to rehydrate.
    pub classification_evidence: String,
    /// ISO 8601 timestamp of the most recent post-download (full-pipeline)
    /// classification attempt. Set by `update_classification` and by the
    /// post-classify `record_grab` paths (post-processing import + the
    /// library scan), left NULL by grab-time `record_grab` writes.
    /// Issue #53: the library sweep uses `is_some()` here on
    /// empty/"unknown" source rows as the "already tried, leave alone"
    /// guard, so a file the classifier can't decide on doesn't get
    /// re-ffprobed every six hours forever.
    pub classification_attempted_at: Option<String>,
}

/// Record a new grab for an episode — inserts into history and upserts the
/// current tag.
///
/// The legacy `quality_tag` column is populated from `classification.label()`
/// so existing read paths continue to work; the new structured columns
/// (source, resolution, is_remux, classification_confidence, needs_review)
/// are written alongside it on `episode_quality_tags`. `manual_override` is
/// intentionally preserved across re-grabs — a user-set override should
/// stick even when a newer grab comes in.
#[allow(clippy::too_many_arguments)]
pub async fn record_grab(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
    release_title: &str,
    release_group: &str,
    size_bytes: i64,
    is_batch: bool,
) -> Result<i64, sqlx::Error> {
    record_grab_with_match(
        db,
        series_id,
        episode_number,
        classification,
        release_title,
        release_group,
        size_bytes,
        is_batch,
        None,
    )
    .await
}

/// `record_grab` plus the match provenance the search pipeline stamped
/// on the winning candidate (misgrab guardrails). The auto-search,
/// upgrade, and interactive grab paths use this; everything else goes
/// through `record_grab` and leaves the provenance columns empty.
#[allow(clippy::too_many_arguments)]
pub async fn record_grab_with_match(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
    release_title: &str,
    release_group: &str,
    size_bytes: i64,
    is_batch: bool,
    provenance: Option<&MatchProvenance>,
) -> Result<i64, sqlx::Error> {
    let (match_kind, match_phase, matched_alias, match_ratio) = match provenance {
        Some(p) => (
            p.kind.as_str(),
            p.phase.as_str(),
            p.alias.as_str(),
            f64::from(p.ratio),
        ),
        None => ("", "", "", 0.0),
    };
    let quality_tag = classification.label();
    let source_str = classification.source.as_str();
    let resolution_str = classification.resolution.as_str();
    let is_remux = if classification.is_remux {
        1_i64
    } else {
        0_i64
    };
    let is_bdmv = if classification.is_bdmv { 1_i64 } else { 0_i64 };
    let web_kind_str = classification.web_kind.as_str();
    let confidence = classification.confidence as f64;
    let needs_review = if classification.needs_review {
        1_i64
    } else {
        0_i64
    };
    // Serialize the full evidence trail so the Needs-Review UI can audit
    // *why* the row was flagged without re-running classification. Empty
    // string on serialize failure — the row is still valid, we just lose
    // the trail on that particular write.
    let evidence_json = serde_json::to_string(&classification.evidence).unwrap_or_default();

    // Seed `file_name` with the Nyaa release title. For non-batch grabs
    // post-processing later overwrites it with the Sonarr-style renamed
    // on-disk file. For batch grabs each per-episode row gets its own
    // on-disk file name too, populated from the landed filename rather
    // than the batch torrent's title. `size_bytes` is whatever Nyaa
    // reported for the whole torrent — for a batch it stays as the
    // pack total (every episode row of the batch has the same value);
    // for a single-episode it gets refined to the per-file size at
    // import time.
    let is_batch_i: i64 = if is_batch { 1 } else { 0 };

    // Wrap both writes in a single transaction so we never end up with a
    // history row but no quality_tags row. Pre-transaction, an error
    // between the two INSERTs would commit the history side and leave
    // the tag side empty — the OP ep 1157 case in production. The
    // tag-overflow rendering path (build_episodes' Pass 2) iterates
    // `quality_tags`, so a missing tag silently de-renders the row's
    // grabbed state and the user can't open grab history for the
    // episode. Rolling back both on failure keeps the two tables in
    // lockstep.
    let mut tx = db.begin().await?;

    let history_id: i64 = sqlx::query_scalar(
        "INSERT INTO episode_grab_history (series_id, episode_number, quality_tag, release_title, release_group, file_name, size_bytes, is_batch, state, match_kind, match_phase, matched_alias, match_ratio)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'grabbed', ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(&quality_tag)
    .bind(release_title)
    .bind(release_group)
    .bind(release_title)
    .bind(size_bytes)
    .bind(is_batch_i)
    .bind(match_kind)
    .bind(match_phase)
    .bind(matched_alias)
    .bind(match_ratio)
    .fetch_one(&mut *tx)
    .await?;

    // The `WHERE COALESCE(manual_override, 0) = 0` guard mirrors
    // `update_classification`: if the user has pinned a classification on
    // this episode, re-grabs must not silently overwrite it. Without the
    // guard the row would end up internally inconsistent — manual_override
    // still flipped on, but the columns it's supposed to protect replaced
    // by the automatic classifier's verdict. An upgrade re-grab on a
    // pinned row is a no-op on the tag row; the grab history row still
    // records the event unconditionally above.
    //
    // There is one tag row an episode, and it has to say both what the
    // file on disk is and what is downloading. So a grab that replaces
    // a `completed` row keeps that row's columns in `displaced_tag`,
    // and a grab that ends without importing puts them back
    // (`restore_displaced_tags`). A second grab over a `grabbed` row
    // leaves the kept columns as they are: they still describe the file.
    sqlx::query(
        "INSERT INTO episode_quality_tags (
             series_id, episode_number, quality_tag, release_title, release_group, state,
             source, resolution, is_remux, is_bdmv, web_kind,
             classification_confidence, needs_review, classification_evidence
         )
         VALUES (?, ?, ?, ?, ?, 'grabbed', ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(series_id, episode_number) DO UPDATE SET
             quality_tag = excluded.quality_tag,
             release_title = excluded.release_title,
             release_group = excluded.release_group,
             state = 'grabbed',
             source = excluded.source,
             resolution = excluded.resolution,
             is_remux = excluded.is_remux,
             is_bdmv = excluded.is_bdmv,
             web_kind = excluded.web_kind,
             classification_confidence = excluded.classification_confidence,
             needs_review = excluded.needs_review,
             classification_evidence = excluded.classification_evidence,
             displaced_tag = CASE WHEN episode_quality_tags.state = 'completed'
                 THEN json_object(
                     'quality_tag', episode_quality_tags.quality_tag,
                     'release_title', episode_quality_tags.release_title,
                     'release_group', episode_quality_tags.release_group,
                     'source', episode_quality_tags.source,
                     'resolution', episode_quality_tags.resolution,
                     'is_remux', episode_quality_tags.is_remux,
                     'is_bdmv', COALESCE(episode_quality_tags.is_bdmv, 0),
                     'web_kind', COALESCE(episode_quality_tags.web_kind, ''),
                     'classification_confidence', episode_quality_tags.classification_confidence,
                     'needs_review', episode_quality_tags.needs_review,
                     'classification_evidence', COALESCE(episode_quality_tags.classification_evidence, ''),
                     'classification_attempted_at', episode_quality_tags.classification_attempted_at)
                 ELSE episode_quality_tags.displaced_tag END,
             updated_at = CURRENT_TIMESTAMP
         WHERE COALESCE(episode_quality_tags.manual_override, 0) = 0",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(&quality_tag)
    .bind(release_title)
    .bind(release_group)
    .bind(source_str)
    .bind(resolution_str)
    .bind(is_remux)
    .bind(is_bdmv)
    .bind(web_kind_str)
    .bind(confidence)
    .bind(needs_review)
    .bind(&evidence_json)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(history_id)
}

/// Get the current quality tag map for a series.
pub async fn get_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<std::collections::HashMap<i32, EpisodeQualityTag>, sqlx::Error> {
    let rows: Vec<EpisodeQualityTag> = sqlx::query_as(
        "SELECT episode_number, quality_tag, release_title, release_group, state,
                source, resolution, is_remux,
                COALESCE(is_bdmv, 0) AS is_bdmv,
                COALESCE(web_kind, '') AS web_kind,
                classification_confidence, needs_review,
                COALESCE(manual_override, 0) AS manual_override,
                COALESCE(classification_evidence, '') AS classification_evidence,
                classification_attempted_at
         FROM episode_quality_tags WHERE series_id = ?",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows.into_iter().map(|t| (t.episode_number, t)).collect())
}

/// Every series' quality tags in one query, keyed by series id then
/// episode, for the Wanted page's cutoff tab (one query for the
/// library instead of one per series).
pub async fn get_for_all_series(
    db: &SqlitePool,
) -> Result<
    std::collections::HashMap<i64, std::collections::HashMap<i32, EpisodeQualityTag>>,
    sqlx::Error,
> {
    let rows = sqlx::query(
        "SELECT series_id, episode_number, quality_tag, release_title, release_group, state,
                source, resolution, is_remux,
                COALESCE(is_bdmv, 0) AS is_bdmv,
                COALESCE(web_kind, '') AS web_kind,
                classification_confidence, needs_review,
                COALESCE(manual_override, 0) AS manual_override,
                COALESCE(classification_evidence, '') AS classification_evidence,
                classification_attempted_at
         FROM episode_quality_tags",
    )
    .fetch_all(db)
    .await?;
    let mut out: std::collections::HashMap<i64, std::collections::HashMap<i32, EpisodeQualityTag>> =
        std::collections::HashMap::new();
    for row in rows {
        let series_id: i64 = row.try_get("series_id")?;
        let tag = <EpisodeQualityTag as sqlx::FromRow<_>>::from_row(&row)?;
        out.entry(series_id)
            .or_default()
            .insert(tag.episode_number, tag);
    }
    Ok(out)
}

/// The episodes of each series that are on their way, whatever the one
/// tag row says: an episode is downloading when its tag row is
/// `grabbed`, or when a grab under way holds it (the grab's own
/// episodes, and those a pack's route names for a sibling series). One
/// series, or with `None` every series.
///
/// What Ryokan searches for by itself goes by this, never by the tag row
/// alone. An episode has one tag row and can have two downloads (RSS
/// takes a `v2` beside its `v1`), and when the one the row named ended,
/// the row no longer said the other was coming: the next search took a
/// third release.
pub async fn downloading_by_series(
    db: &SqlitePool,
    series_id: Option<i64>,
) -> Result<std::collections::HashMap<i64, std::collections::HashSet<i32>>, sqlx::Error> {
    let rows: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT series_id, episode_number FROM episode_quality_tags
          WHERE state = 'grabbed' AND (?1 IS NULL OR series_id = ?1)
         UNION
         SELECT g.series_id, e.value
           FROM grabbed_torrents g,
                json_each(CASE WHEN json_valid(g.episode_numbers)
                               THEN g.episode_numbers ELSE '[]' END) e
          WHERE g.state = 'pending' AND (?1 IS NULL OR g.series_id = ?1)
            AND typeof(e.value) = 'integer'
         UNION
         SELECT r.series_id, e.value
           FROM grabbed_torrent_series r
           JOIN grabbed_torrents g ON g.id = r.grab_id,
                json_each(CASE WHEN json_valid(r.episode_numbers)
                               THEN r.episode_numbers ELSE '[]' END) e
          WHERE g.state = 'pending' AND (?1 IS NULL OR r.series_id = ?1)
            AND typeof(e.value) = 'integer'",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    let mut out: std::collections::HashMap<i64, std::collections::HashSet<i32>> =
        std::collections::HashMap::new();
    for (series, episode) in rows {
        out.entry(series).or_default().insert(episode);
    }
    Ok(out)
}

/// [`downloading_by_series`] for one series. A failed read is an empty
/// set: the tag rows the caller holds still say what they said.
pub async fn downloading_episodes(
    db: &SqlitePool,
    series_id: i64,
) -> std::collections::HashSet<i32> {
    downloading_by_series(db, Some(series_id))
        .await
        .ok()
        .and_then(|mut by_series| by_series.remove(&series_id))
        .unwrap_or_default()
}

/// Library-wide slice of active tag states for the index page's
/// per-card completeness bars: every (series_id, episode_number,
/// state) row whose state is 'completed' (counts toward downloaded,
/// unioned with on-disk files) or 'grabbed' (flips the card into the
/// downloading state). Failed tags are irrelevant to the bar — a
/// failed grab leaves the episode missing — so they're filtered
/// server-side to keep the row count proportional to the library.
pub async fn active_states_all_series(
    db: &SqlitePool,
) -> Result<Vec<(i64, i32, String)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, i32, String)>(
        "SELECT series_id, episode_number, state FROM episode_quality_tags
         WHERE state IN ('completed', 'grabbed')",
    )
    .fetch_all(db)
    .await
}

/// Get grab history for a specific episode, newest first. No LIMIT — the
/// modal UI scrolls past the first 10 entries, and there are no known
/// series with enough grabs for an unbounded SELECT to be a problem.
pub async fn get_grab_history(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<Vec<GrabHistoryEntry>, sqlx::Error> {
    let mut rows = sqlx::query_as::<_, GrabHistoryEntry>(
        "SELECT egh.id,
                egh.quality_tag,
                egh.release_title,
                egh.release_group,
                COALESCE(egh.file_name, '') AS file_name,
                COALESCE(egh.size_bytes, 0) AS size_bytes,
                COALESCE(egh.is_batch, 0) AS is_batch,
                egh.grabbed_at,
                egh.state,
                COALESCE(egh.match_kind, '') AS match_kind,
                COALESCE(egh.match_phase, '') AS match_phase,
                COALESCE(egh.matched_alias, '') AS matched_alias,
                COALESCE(egh.match_ratio, 0) AS match_ratio,
                COALESCE((
                    SELECT gt.hash
                      FROM grabbed_torrents gt
                     WHERE gt.series_id = egh.series_id
                       AND gt.torrent_name = egh.release_title
                       AND COALESCE(gt.hash, '') <> ''
                     ORDER BY gt.grabbed_at DESC
                     LIMIT 1
                ), '') AS grab_hash,
                COALESCE((
                    SELECT gt.client_content_path
                      FROM grabbed_torrents gt
                     WHERE gt.series_id = egh.series_id
                       AND gt.torrent_name = egh.release_title
                       AND COALESCE(gt.client_content_path, '') <> ''
                     ORDER BY gt.grabbed_at DESC
                     LIMIT 1
                ), '') AS client_content_path
         FROM episode_grab_history egh
         WHERE egh.series_id = ? AND egh.episode_number = ?
         ORDER BY egh.grabbed_at DESC",
    )
    .bind(series_id)
    .bind(episode_number)
    .fetch_all(db)
    .await?;
    for row in &mut rows {
        row.grab_match_summary = history_summary(
            &row.match_kind,
            &row.match_phase,
            &row.matched_alias,
            row.match_ratio,
        );
    }
    Ok(rows)
}

/// Overwrite the structured classification columns on an existing tag row.
/// Called after post-download classification (Layer 5 + Layer 6) produces a
/// verdict that may differ from the pre-download one. Preserves
/// `release_title`, `release_group`, `state`, and — crucially — any
/// `manual_override` the user has set. Rows with `manual_override = 1` are
/// left entirely alone: the user's explicit tag wins over the classifier.
///
/// Also refreshes the legacy `quality_tag` string from the new classification
/// so any UI that still reads that column picks up the post-download update.
pub async fn update_classification(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
) -> Result<(), sqlx::Error> {
    let quality_tag = classification.label();
    let source_str = classification.source.as_str();
    let resolution_str = classification.resolution.as_str();
    let is_remux = if classification.is_remux {
        1_i64
    } else {
        0_i64
    };
    let is_bdmv = if classification.is_bdmv { 1_i64 } else { 0_i64 };
    let web_kind_str = classification.web_kind.as_str();
    let confidence = classification.confidence as f64;
    let needs_review = if classification.needs_review {
        1_i64
    } else {
        0_i64
    };
    let evidence_json = serde_json::to_string(&classification.evidence).unwrap_or_default();

    sqlx::query(
        "UPDATE episode_quality_tags SET
             quality_tag = ?,
             source = ?,
             resolution = ?,
             is_remux = ?,
             is_bdmv = ?,
             web_kind = ?,
             classification_confidence = ?,
             needs_review = ?,
             classification_evidence = ?,
             classification_attempted_at = CURRENT_TIMESTAMP,
             updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ?
           AND episode_number = ?
           AND COALESCE(manual_override, 0) = 0",
    )
    .bind(&quality_tag)
    .bind(source_str)
    .bind(resolution_str)
    .bind(is_remux)
    .bind(is_bdmv)
    .bind(web_kind_str)
    .bind(confidence)
    .bind(needs_review)
    .bind(&evidence_json)
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;

    Ok(())
}

/// Stamp `classification_attempted_at = CURRENT_TIMESTAMP` on a row.
/// Issue #53: called from the post-classify `record_grab` paths in
/// `services/post_processing.rs` so the library scan can tell "the
/// full-pipeline classifier saw this file" apart from "we've never
/// tried with the file in hand."
///
/// Skipped on `manual_override = 1` rows for symmetry with the rest of
/// the classification helpers — a user-pinned row's "attempt" timestamp
/// would just be misleading.
pub async fn stamp_classification_attempted(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_quality_tags SET classification_attempted_at = CURRENT_TIMESTAMP
         WHERE series_id = ?
           AND episode_number = ?
           AND COALESCE(manual_override, 0) = 0",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// Apply a user's manual classification override for an episode. The row is
/// upserted (inserted if it doesn't exist yet, e.g. for externally-imported
/// files the classifier hasn't seen) with `manual_override = 1`, which
/// prevents `update_classification` from overwriting it on re-classify.
/// `needs_review` is cleared because the user has explicitly resolved it.
///
/// If `source` is empty, the override is removed: the row is updated with
/// `manual_override = 0` and kept otherwise intact, so the next
/// post-download classify pass is free to overwrite it.
#[allow(clippy::too_many_arguments)]
pub async fn set_manual_override(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    source: &str,
    resolution: &str,
    is_remux: bool,
    is_bdmv: bool,
    web_kind: &str,
) -> Result<(), sqlx::Error> {
    if source.is_empty() {
        // Clear override. Semantics chosen 2026-04-15: read as
        // unclassified/missing unless a pre-existing grab already
        // classified this episode. If a live grab exists (grabbed or
        // completed state), fall back to its classification; otherwise
        // the row is deleted so the UI shows the episode as missing.
        //
        // Re-derivation uses `classify_release_sync` over the stored
        // release title — the grab_history row doesn't carry the
        // structured `(source, resolution, is_remux, …)` columns, so
        // we re-parse from the release title. This is weaker than a
        // full post-download classify (no group/ffprobe/dir layers)
        // but the result is persisted once and does NOT self-heal:
        // `scan_library_for_unclassified` skips rows with non-empty
        // `source` (see `services/post_processing.rs` around the
        // "Skip when ... a tag exists with a non-empty source" guard),
        // so the 6h sweep leaves these rows alone. A stronger
        // reclassification requires a new grab (which goes through
        // `record_grab`'s full pipeline) or a manual re-override.
        let existing = sqlx::query(
            "SELECT release_title FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ?
               AND state IN ('grabbed', 'completed')
             ORDER BY grabbed_at DESC LIMIT 1",
        )
        .bind(series_id)
        .bind(episode_number)
        .fetch_optional(db)
        .await?;

        match existing {
            None => {
                // No live grab — delete the tag row entirely so the
                // episode reads as missing/unclassified.
                sqlx::query(
                    "DELETE FROM episode_quality_tags
                     WHERE series_id = ? AND episode_number = ?",
                )
                .bind(series_id)
                .bind(episode_number)
                .execute(db)
                .await?;
            }
            Some(row) => {
                let release_title: String = row.get("release_title");
                let fallback = crate::services::source::classify_release_sync(&release_title, None);
                let derived_tag = fallback.label();
                let src_str = fallback.source.as_str();
                let res_str = fallback.resolution.as_str();
                let remux_i = if fallback.is_remux { 1_i64 } else { 0_i64 };
                let bdmv_i = if fallback.is_bdmv { 1_i64 } else { 0_i64 };
                let wk_str = fallback.web_kind.as_str();
                let conf = fallback.confidence as f64;
                let nr_i = if fallback.needs_review { 1_i64 } else { 0_i64 };
                sqlx::query(
                    "UPDATE episode_quality_tags SET
                         manual_override = 0,
                         quality_tag = ?,
                         source = ?,
                         resolution = ?,
                         is_remux = ?,
                         is_bdmv = ?,
                         web_kind = ?,
                         classification_confidence = ?,
                         needs_review = ?,
                         classification_evidence = '',
                         updated_at = CURRENT_TIMESTAMP
                     WHERE series_id = ? AND episode_number = ?",
                )
                .bind(&derived_tag)
                .bind(src_str)
                .bind(res_str)
                .bind(remux_i)
                .bind(bdmv_i)
                .bind(wk_str)
                .bind(conf)
                .bind(nr_i)
                .bind(series_id)
                .bind(episode_number)
                .execute(db)
                .await?;
            }
        }
        return Ok(());
    }

    // Build a `ClassificationResult` from the manual fields and reuse its
    // `label()` — keeps the rendering rules in exactly one place so the
    // BDMV/Remux/WebKind precedence can't drift between automatic and
    // manual paths.
    let parsed_source = crate::services::source::Source::from_str(source);
    let parsed_resolution = crate::services::source::Resolution::from_str(resolution);
    let parsed_web_kind = crate::services::source::WebKind::from_str(web_kind);
    let synthetic = crate::services::source::ClassificationResult {
        source: parsed_source,
        resolution: parsed_resolution,
        is_remux,
        is_bdmv,
        web_kind: parsed_web_kind,
        confidence: 1.0,
        needs_review: false,
        evidence: Vec::new(),
        decision_rule: crate::services::source::DecisionRule::Empty,
    };
    let label = synthetic.label();
    let is_remux_i = if is_remux { 1_i64 } else { 0_i64 };
    let is_bdmv_i = if is_bdmv { 1_i64 } else { 0_i64 };
    let web_kind_str = parsed_web_kind.as_str();

    // Upsert: if the row doesn't exist yet (user tagging a file that the
    // classifier never saw), insert a fresh row with empty release metadata.
    // If it exists, flip to manual_override and overwrite the classification
    // columns with the user's choice. We explicitly blank the stored
    // evidence trail — the user's pin isn't backed by layer evidence, so
    // keeping a stale trail from a previous automatic classify would be
    // misleading.
    sqlx::query(
        "INSERT INTO episode_quality_tags (
             series_id, episode_number, quality_tag, release_title, release_group, state,
             source, resolution, is_remux, is_bdmv, web_kind,
             classification_confidence, needs_review, manual_override, classification_evidence
         )
         VALUES (?, ?, ?, '', '', 'completed', ?, ?, ?, ?, ?, 1.0, 0, 1, '')
         ON CONFLICT(series_id, episode_number) DO UPDATE SET
             quality_tag = excluded.quality_tag,
             source = excluded.source,
             resolution = excluded.resolution,
             is_remux = excluded.is_remux,
             is_bdmv = excluded.is_bdmv,
             web_kind = excluded.web_kind,
             classification_confidence = 1.0,
             needs_review = 0,
             manual_override = 1,
             classification_evidence = '',
             updated_at = CURRENT_TIMESTAMP",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(&label)
    // Bind the *parsed* enum's canonical .as_str() instead of the raw
    // input — defense in depth alongside the handler validation, so a
    // future caller that bypasses the handler can't write a non-
    // canonical string to the DB and confuse downstream column-vs-enum
    // comparisons.
    .bind(parsed_source.as_str())
    .bind(parsed_resolution.as_str())
    .bind(is_remux_i)
    .bind(is_bdmv_i)
    .bind(web_kind_str)
    .execute(db)
    .await?;
    Ok(())
}

/// An `episode_quality_tags` row whose release is a `pending` grab of
/// its series (its own, or through a pack's route).
const STILL_DOWNLOADING: &str = "EXISTS (SELECT 1 FROM grabbed_torrents g
      WHERE g.torrent_name = episode_quality_tags.release_title AND g.state = 'pending'
        AND (g.series_id = episode_quality_tags.series_id
             OR EXISTS (SELECT 1 FROM grabbed_torrent_series r
                         WHERE r.grab_id = g.id
                           AND r.series_id = episode_quality_tags.series_id)))";

/// Write down the file an import landed for an episode: which release
/// it came from, and how it was classified.
///
/// The episode has one tag row, and it can be another release's when
/// the file lands:
///
/// * a grab that is still downloading (a `v2` beside its `v1`, which
///   RSS takes on purpose). The row stays that grab's, and the landed
///   file goes under it as what it displaced, to come back if the grab
///   ends without importing and to be replaced if it lands;
/// * the file this one replaced, for a release picked in the file
///   picker, which leaves that row alone when it grabs. It becomes the
///   landed file's, its release and group included.
///
/// The import used to classify whatever row was there and keep its
/// release title, so a file could be down as the release it had
/// replaced, or as one that had not arrived.
///
/// A pinned row keeps its classification and only leaves `grabbed`.
pub async fn record_landed(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
    release_title: &str,
    release_group: &str,
) -> Result<(), sqlx::Error> {
    let quality_tag = classification.label();
    let evidence = serde_json::to_string(&classification.evidence).unwrap_or_default();
    let mut tx = db.begin().await?;
    let under_a_download = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE episode_quality_tags SET
             displaced_tag = json_object(
                 'quality_tag', ?3, 'release_title', ?4, 'release_group', ?5,
                 'source', ?6, 'resolution', ?7, 'is_remux', ?8, 'is_bdmv', ?9,
                 'web_kind', ?10, 'classification_confidence', ?11, 'needs_review', ?12,
                 'classification_evidence', ?13,
                 'classification_attempted_at', CURRENT_TIMESTAMP),
             updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ?1 AND episode_number = ?2 AND state = 'grabbed'
           AND release_title != ?4 AND COALESCE(manual_override, 0) = 0
           AND {STILL_DOWNLOADING}"
    )));
    let own = sqlx::query(
        "INSERT INTO episode_quality_tags (
             series_id, episode_number, quality_tag, release_title, release_group, state,
             source, resolution, is_remux, is_bdmv, web_kind,
             classification_confidence, needs_review, classification_evidence,
             classification_attempted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'completed', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                 CURRENT_TIMESTAMP)
         ON CONFLICT(series_id, episode_number) DO UPDATE SET
             quality_tag = excluded.quality_tag,
             release_title = excluded.release_title,
             release_group = excluded.release_group,
             state = 'completed',
             source = excluded.source,
             resolution = excluded.resolution,
             is_remux = excluded.is_remux,
             is_bdmv = excluded.is_bdmv,
             web_kind = excluded.web_kind,
             classification_confidence = excluded.classification_confidence,
             needs_review = excluded.needs_review,
             classification_evidence = excluded.classification_evidence,
             classification_attempted_at = CURRENT_TIMESTAMP,
             displaced_tag = NULL,
             updated_at = CURRENT_TIMESTAMP
         WHERE COALESCE(episode_quality_tags.manual_override, 0) = 0",
    );
    let mut written = false;
    for statement in [under_a_download, own] {
        if written {
            break;
        }
        written = statement
            .bind(series_id)
            .bind(episode_number)
            .bind(&quality_tag)
            .bind(release_title)
            .bind(release_group)
            .bind(classification.source.as_str())
            .bind(classification.resolution.as_str())
            .bind(i64::from(classification.is_remux))
            .bind(i64::from(classification.is_bdmv))
            .bind(classification.web_kind.as_str())
            .bind(f64::from(classification.confidence))
            .bind(i64::from(classification.needs_review))
            .bind(&evidence)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
    }
    if !written {
        sqlx::query(
            "UPDATE episode_quality_tags
             SET state = 'completed', displaced_tag = NULL, updated_at = CURRENT_TIMESTAMP
             WHERE series_id = ? AND episode_number = ? AND state = 'grabbed'",
        )
        .bind(series_id)
        .bind(episode_number)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// What an import landed for one episode, for [`complete_grab_history`].
pub struct LandedFile<'a> {
    pub release_title: &'a str,
    pub release_group: &'a str,
    pub quality_tag: &'a str,
    /// The library file's name.
    pub file_name: &'a str,
    pub size_bytes: i64,
    pub is_batch: bool,
}

/// The history side of [`record_landed`]: the row this release's grab
/// wrote for the episode becomes `completed` and names the library file.
/// [`mark_grab_history_completed`] takes the episode's newest grab,
/// whoever's it is, and with two of them downloading the one that had
/// not landed was called imported.
///
/// A grab that wrote no row for the episode (the file picker writes none
/// for one with a file on disk) gets one here, or nothing would say
/// which release the file came from. A row that is `completed` already
/// is not written twice.
pub async fn complete_grab_history(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    landed: &LandedFile<'_>,
) -> Result<(), sqlx::Error> {
    let completed = sqlx::query(
        "UPDATE episode_grab_history
         SET state = 'completed',
             file_name = ?,
             size_bytes = CASE WHEN COALESCE(is_batch, 0) = 1 THEN size_bytes ELSE ? END
         WHERE id = (
             SELECT id FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ? AND state = 'grabbed'
               AND release_title = ?
             ORDER BY grabbed_at DESC, id DESC
             LIMIT 1
         )",
    )
    .bind(landed.file_name)
    .bind(landed.size_bytes)
    .bind(series_id)
    .bind(episode_number)
    .bind(landed.release_title)
    .execute(db)
    .await?
    .rows_affected();
    if completed > 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO episode_grab_history
             (series_id, episode_number, quality_tag, release_title, release_group,
              file_name, size_bytes, is_batch, state)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'completed'
          WHERE NOT EXISTS (SELECT 1 FROM episode_grab_history
                             WHERE series_id = ?1 AND episode_number = ?2
                               AND release_title = ?4 AND file_name = ?6
                               AND state = 'completed')",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(landed.quality_tag)
    .bind(landed.release_title)
    .bind(landed.release_group)
    .bind(landed.file_name)
    .bind(landed.size_bytes)
    .bind(i64::from(landed.is_batch))
    .execute(db)
    .await?;
    Ok(())
}

/// Mark episode quality tags as "completed" for the given episodes of a series.
/// Called by post-processing after a torrent is successfully imported.
///
/// Single UPDATE with `episode_number IN (?, ?, ...)` instead of one
/// query per episode — a batch import of a 24-episode BD pack used to
/// fire 24 round-trips here, all of which serialise behind SQLite's
/// single-writer lock.
///
/// The row the grab displaced (`displaced_tag`) is dropped: the file it
/// described is the one this import replaced.
///
/// A row of another release that is still downloading is left alone: it
/// is that grab's until it ends ([`record_landed`]).
pub async fn mark_completed(
    db: &SqlitePool,
    series_id: i64,
    episode_numbers: &[i32],
) -> Result<(), sqlx::Error> {
    if episode_numbers.is_empty() {
        return Ok(());
    }
    // Build the IN-list placeholders at runtime; episode numbers are
    // i32s from trusted upstream parsing, no injection surface. sqlx
    // doesn't expand slice bindings on SQLite, so we splice the
    // placeholder count into the SQL and bind each value.
    let placeholders = std::iter::repeat_n("?", episode_numbers.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "UPDATE episode_quality_tags
         SET state = 'completed', displaced_tag = NULL, updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ?
           AND state = 'grabbed'
           AND episode_number IN ({})
           AND NOT {STILL_DOWNLOADING}",
        placeholders
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(series_id);
    for &ep in episode_numbers {
        q = q.bind(ep);
    }
    q.execute(db).await?;
    Ok(())
}

/// Flip the newest 'grabbed' `episode_grab_history` row for an episode to
/// 'completed', stamping in the Sonarr-style post-processed on-disk file
/// name and (for non-batch rows only) refining `size_bytes` to the
/// imported file's true size. For a caller that has just written that
/// row itself (the classify scan, Reclassify, Library Import); an import
/// goes by its release ([`complete_grab_history`]).
///
/// Only the latest grabbed row for that episode is touched — older rows
/// from previous grabs stay as-is (they'll be 'grabbed' forever or were
/// already marked 'failed'/'removed' by the upgrade/removal path).
///
/// `file_name` is the on-disk basename after post-processing's rename
/// step (e.g. `Jujutsu Kaisen - S01E06 - Hidden Inventory.mkv`).
/// `file_size_bytes` is the single imported file's size.
///
/// The `size_bytes` CASE guard enforces the invariant that batch rows
/// continue to hold the whole-torrent total (not the per-episode file
/// size), so the episode detail modal can surface "this episode came
/// from an X GiB batch" without losing the pack total on import.
pub async fn mark_grab_history_completed(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    file_name: &str,
    file_size_bytes: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_grab_history
         SET state = 'completed',
             file_name = ?,
             size_bytes = CASE WHEN COALESCE(is_batch, 0) = 1 THEN size_bytes ELSE ? END
         WHERE id = (
             SELECT id FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ? AND state = 'grabbed'
             ORDER BY grabbed_at DESC
             LIMIT 1
         )",
    )
    .bind(file_name)
    .bind(file_size_bytes)
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// Clear the current quality tag for an episode (e.g. after file deletion).
///
/// Split behavior by `manual_override`:
/// - Non-pinned rows: DELETE the row entirely. No pin to preserve.
/// - Pinned rows: UPDATE `state = ''` but keep the classification
///   columns (source, resolution, is_remux, is_bdmv, web_kind,
///   manual_override). The pin protects the user's *classification*
///   assertion; the file being gone is a separate fact that must
///   reflect in `state` so the series page's `downloaded` flag
///   (on_disk OR state == 'completed') stops rendering a checkmark
///   for a file that no longer exists.
pub async fn clear_episode_tag(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM episode_quality_tags
         WHERE series_id = ? AND episode_number = ?
           AND COALESCE(manual_override, 0) = 0",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    sqlx::query(
        "UPDATE episode_quality_tags SET state = '', updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ? AND episode_number = ?
           AND COALESCE(manual_override, 0) = 1",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// Flip the latest `completed` grab_history row for (series_id, ep) to
/// `replaced` — the per-episode counterpart of
/// `grabbed_torrents::mark_replaced`. Called by post-processing when an
/// upgrade lands on an episode that already had an import, so the
/// episode detail modal can distinguish "the old grab was superseded"
/// from "the old grab was user-cancelled" (which stays `removed`).
///
/// Only touches the most recent `completed` row — older entries from
/// prior grab cycles stay as-is (they've already gone through their
/// own lifecycle). If no `completed` row exists (orphan upgrade case
/// covered by post_processing's disk-as-truth path), this is a no-op.
pub async fn mark_grab_history_replaced(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_grab_history
         SET state = 'replaced'
         WHERE id = (
             SELECT id FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ? AND state = 'completed'
             ORDER BY grabbed_at DESC
             LIMIT 1
         )",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// Flip the latest `completed` (or in-flight `grabbed`) grab_history
/// row for (series_id, ep) to `removed` — the per-episode counterpart
/// of `grabbed_torrents::mark_removed`. Called by `delete_episode_file`
/// (user removed the file from disk via the modal) and by the bulk
/// removal sweep further down. Mirrors `mark_grab_history_replaced`'s
/// shape; the `state IN (...)` filter is the difference: replaced
/// only fires from a successful upgrade-import (so the prior row is
/// always `completed`), while removal can land on either an in-flight
/// `grabbed` row OR an already-`completed` row depending on whether
/// post-processing has moved the file yet.
///
/// Older entries from prior grab cycles stay as-is — they've already
/// gone through their own lifecycle (`replaced`, `failed`, etc.).
pub async fn mark_grab_history_removed(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_grab_history
         SET state = 'removed'
         WHERE id = (
             SELECT id FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ?
               AND state IN ('grabbed', 'completed')
             ORDER BY grabbed_at DESC
             LIMIT 1
         )",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// Clear episode quality tags and mark grab history as "removed" for
/// these episodes of a series, whichever release wrote the rows: for a
/// series whose files are all being deleted. A single grab going away
/// is [`clear_grab_rows_for_removal`], which touches its own rows only.
///
/// Rows with `manual_override = 1` are kept — blocklisting a release must
/// not silently destroy a pinned tag. Unlike [`clear_episode_tag`] this
/// does NOT clear `state` on pinned rows: the torrent going away doesn't
/// imply the file left disk (post-processing may have already moved it).
/// The grab_history state flip to 'removed' still runs unconditionally;
/// that history is about the release, not the episode's ground truth.
pub async fn clear_tags_for_removal(
    db: &SqlitePool,
    series_id: i64,
    episode_numbers: &[i32],
) -> Result<(), sqlx::Error> {
    for &ep in episode_numbers {
        // Delete the current quality tag so the episode no longer shows as grabbed.
        sqlx::query(
            "DELETE FROM episode_quality_tags
             WHERE series_id = ? AND episode_number = ?
               AND COALESCE(manual_override, 0) = 0",
        )
        .bind(series_id)
        .bind(ep)
        .execute(db)
        .await?;

        // Mark any in-flight `grabbed` OR already-imported `completed`
        // history entries for this episode as `removed`. Earlier this
        // filter only matched `state = 'grabbed'`, so a user delete
        // landing AFTER post-processing had advanced the row to
        // `completed` left the history showing a stale "completed"
        // forever — visible in the episode-detail Grab History modal
        // even though the file was gone from disk.
        sqlx::query(
            "UPDATE episode_grab_history SET state = 'removed'
             WHERE series_id = ? AND episode_number = ?
               AND state IN ('grabbed', 'completed')",
        )
        .bind(series_id)
        .bind(ep)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Put back the tag rows this release's grab displaced: for each of
/// its `grabbed` rows that replaced a `completed` one, the columns kept
/// in `displaced_tag` at grab time. Every way a grab ends without
/// importing calls this first (failed, cancelled, removed in the
/// client), so the episode's quality describes the file on disk again;
/// a row with nothing kept is left for the caller to fail or delete.
/// `episodes` narrows it to those episodes.
///
/// A row pinned since the grab keeps the pinned classification and
/// only gets its `completed` state back.
async fn restore_displaced_tags(
    db: &mut sqlx::SqliteConnection,
    series_id: i64,
    release_title: &str,
    episodes: Option<&[i32]>,
) -> Result<(), sqlx::Error> {
    let only = episode_filter(episodes);
    let restore = format!(
        "UPDATE episode_quality_tags SET
             quality_tag = json_extract(displaced_tag, '$.quality_tag'),
             release_title = json_extract(displaced_tag, '$.release_title'),
             release_group = json_extract(displaced_tag, '$.release_group'),
             source = json_extract(displaced_tag, '$.source'),
             resolution = json_extract(displaced_tag, '$.resolution'),
             is_remux = json_extract(displaced_tag, '$.is_remux'),
             is_bdmv = json_extract(displaced_tag, '$.is_bdmv'),
             web_kind = json_extract(displaced_tag, '$.web_kind'),
             classification_confidence = json_extract(displaced_tag, '$.classification_confidence'),
             needs_review = json_extract(displaced_tag, '$.needs_review'),
             classification_evidence = json_extract(displaced_tag, '$.classification_evidence'),
             classification_attempted_at = json_extract(displaced_tag, '$.classification_attempted_at'),
             state = 'completed',
             displaced_tag = NULL,
             updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed'
           AND displaced_tag IS NOT NULL
           AND COALESCE(manual_override, 0) = 0{only}"
    );
    let pinned = format!(
        "UPDATE episode_quality_tags
         SET state = 'completed', displaced_tag = NULL, updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed'
           AND displaced_tag IS NOT NULL{only}"
    );
    for sql in [restore, pinned] {
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(series_id)
            .bind(release_title);
        for ep in episodes.unwrap_or_default() {
            q = q.bind(ep);
        }
        q.execute(&mut *db).await?;
    }
    Ok(())
}

/// ` AND episode_number IN (?, ...)` for a statement that takes an
/// optional list of episodes; empty for none.
fn episode_filter(episodes: Option<&[i32]>) -> String {
    match episodes {
        Some(eps) => format!(
            " AND episode_number IN ({})",
            std::iter::repeat_n("?", eps.len())
                .collect::<Vec<_>>()
                .join(",")
        ),
        None => String::new(),
    }
}

/// A grab went away without importing (cancelled, or removed in the
/// download client): undo what it wrote for the series, and nothing
/// else. Its `grabbed` tag rows go back to the file they displaced or,
/// with no file under them, are deleted; its `grabbed` history rows
/// become `removed`. `episodes` narrows it to those episodes.
///
/// Rows are the grab's own when they carry its release title, the rule
/// [`mark_grab_failed_for_release`] uses. [`clear_tags_for_removal`]
/// went by episode number alone, so removing a pack also cleared the
/// tag of an episode's earlier import, marked that file's history
/// `removed`, and did the same to another download of the episode
/// still under way.
///
/// A pinned row keeps its classification and loses only the `grabbed`
/// state, which nothing would ever move on again.
///
/// One transaction, as each of the failing writes below is: a tag row
/// gone with its history row still `grabbed` is found by nothing
/// afterwards, since everything that looks for a grab's leftovers
/// starts from the tag.
pub async fn clear_grab_rows_for_removal(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
    episodes: Option<&[i32]>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    restore_displaced_tags(&mut tx, series_id, release_title, episodes).await?;
    let only = episode_filter(episodes);
    for sql in [
        format!(
            "DELETE FROM episode_quality_tags
             WHERE series_id = ? AND release_title = ? AND state = 'grabbed'
               AND COALESCE(manual_override, 0) = 0{only}"
        ),
        format!(
            "UPDATE episode_quality_tags SET state = '', updated_at = CURRENT_TIMESTAMP
             WHERE series_id = ? AND release_title = ? AND state = 'grabbed'{only}"
        ),
        format!(
            "UPDATE episode_grab_history SET state = 'removed'
             WHERE series_id = ? AND release_title = ? AND state = 'grabbed'{only}"
        ),
    ] {
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(series_id)
            .bind(release_title);
        for ep in episodes.unwrap_or_default() {
            q = q.bind(ep);
        }
        q.execute(&mut *tx).await?;
    }
    tx.commit().await
}

/// How a grab ended, for [`end_rows_of_grab`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrabEnd {
    /// It will never import what its rows still promise: failed in the
    /// client, at import (in whole or in part), stalled, or a misgrab.
    /// Its rows fail ([`mark_grab_failed_for_release`]).
    Failed,
    /// It left without importing: cancelled, or removed in the client.
    /// Its rows are undone ([`clear_grab_rows_for_removal`]).
    Removed,
}

/// The rows a grab wrote and never filled, once it is over, for every
/// series it fed: its own, and each sibling series a pack routes files
/// to (`grabbed_torrent_series`), whose pages showed those episodes as
/// downloading too. Each `grabbed` row goes back to the file it
/// displaced; what is left fails or is undone, as the grab ended.
///
/// Every way a grab ends without importing all it claimed comes here.
/// The failing paths used to end the rows of the series the grab was
/// recorded for and no other, so a pack that failed left its sibling
/// series' episodes `grabbed` with nothing behind them, and every
/// search skips an episode that reads as downloading.
pub async fn end_rows_of_grab(
    db: &SqlitePool,
    grab_id: i64,
    series_id: i64,
    release_title: &str,
    end: GrabEnd,
) -> Result<(), sqlx::Error> {
    let mut fed: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT series_id FROM grabbed_torrent_series WHERE grab_id = ?",
    )
    .bind(grab_id)
    .fetch_all(db)
    .await?;
    if !fed.contains(&series_id) {
        fed.push(series_id);
    }
    for series in fed {
        match end {
            GrabEnd::Failed => {
                mark_grab_failed_for_release(db, series, release_title).await?;
            }
            GrabEnd::Removed => {
                clear_grab_rows_for_removal(db, series, release_title, None).await?;
            }
        }
    }
    Ok(())
}

/// The file on disk for an episode is gone while a grab for it is
/// still under way: the grab's `grabbed` row stays, and the row it
/// displaced is forgotten, so a failure of the grab does not bring a
/// deleted file's tag back.
pub async fn forget_displaced_tag(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_quality_tags SET displaced_tag = NULL
         WHERE series_id = ? AND episode_number = ?",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// [`mark_grab_history_removed`] for a file deleted while another grab
/// of its episode is still under way: only the newest `completed` row,
/// which is the file's. The `grabbed` row is the download's and stays.
pub async fn mark_file_history_removed(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_grab_history
         SET state = 'removed'
         WHERE id = (
             SELECT id FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ? AND state = 'completed'
             ORDER BY grabbed_at DESC, id DESC
             LIMIT 1
         )",
    )
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(())
}

/// One history row as the library scan reads it: which release a file
/// of the episode came from, and what the file was called once
/// imported. `file_name` holds the release title until the import
/// writes the library file's name over it, so only a row that reached
/// `completed` names a file that was on disk.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FileRecord {
    pub episode_number: i32,
    pub release_title: String,
    pub file_name: String,
    /// The imported file's own size for a single-file grab; the whole
    /// download's for a batch.
    pub size_bytes: i64,
    pub is_batch: bool,
    pub state: String,
}

/// Every history row of a series by episode, newest first.
pub async fn file_records_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<std::collections::HashMap<i32, Vec<FileRecord>>, sqlx::Error> {
    let rows: Vec<FileRecord> = sqlx::query_as(
        "SELECT episode_number, release_title, file_name, size_bytes, \
                COALESCE(is_batch, 0) AS is_batch, state \
         FROM episode_grab_history WHERE series_id = ? \
         ORDER BY grabbed_at DESC, id DESC",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    let mut by_episode: std::collections::HashMap<i32, Vec<FileRecord>> = Default::default();
    for row in rows {
        by_episode.entry(row.episode_number).or_default().push(row);
    }
    Ok(by_episode)
}

/// Whether an episode's tag row describes a file that landed
/// (`completed`), rather than a grab under way or one that failed.
pub async fn is_completed(db: &SqlitePool, series_id: i64, episode_number: i32) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM episode_quality_tags \
         WHERE series_id = ? AND episode_number = ? AND state = 'completed'",
    )
    .bind(series_id)
    .bind(episode_number)
    .fetch_one(db)
    .await
    .is_ok_and(|n| n > 0)
}

/// One history row as (series, episode, release title, state).
pub async fn history_row(
    db: &SqlitePool,
    history_id: i64,
) -> Result<Option<(i64, i32, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT series_id, episode_number, release_title, state \
         FROM episode_grab_history WHERE id = ?",
    )
    .bind(history_id)
    .fetch_optional(db)
    .await
}

/// Mark a grab history entry as failed, and with it the episode's tag
/// when that grab wrote it: the file's own tag comes back when the grab
/// had displaced one, and a tag a later grab wrote is left alone.
pub async fn mark_grab_failed(
    db: &SqlitePool,
    history_id: i64,
) -> Result<(i64, i32, String), sqlx::Error> {
    // Fetch series_id, episode_number, release_title before marking failed.
    let row = sqlx::query(
        "SELECT series_id, episode_number, release_title FROM episode_grab_history WHERE id = ?",
    )
    .bind(history_id)
    .fetch_one(db)
    .await?;
    let series_id: i64 = row.get("series_id");
    let episode_number: i32 = row.get("episode_number");
    let release_title: String = row.get("release_title");

    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE episode_grab_history SET state = 'failed' WHERE id = ?")
        .bind(history_id)
        .execute(&mut *tx)
        .await?;

    // Only the tag this grab wrote. It used to be the episode's tag
    // whatever it described, which failed the tag of a later grab and
    // of a file already in the library.
    restore_displaced_tags(&mut tx, series_id, &release_title, Some(&[episode_number])).await?;
    sqlx::query(
        "UPDATE episode_quality_tags SET state = 'failed', updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ? AND episode_number = ? AND release_title = ? AND state = 'grabbed'",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(&release_title)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok((series_id, episode_number, release_title))
}

/// The per-episode form of [`mark_grab_failed_for_release`] (issue
/// #246): fail only the `grabbed` history and tag rows this release
/// wrote for `episodes`. The import's same-episodes refusal uses it,
/// because a batch can refuse one file while its other files land in
/// the same pass, and the release-wide form would fail rows that
/// `mark_completed` (which only promotes `grabbed`) is about to need.
pub async fn mark_grab_failed_for_episodes(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
    episodes: &[i32],
) -> Result<u64, sqlx::Error> {
    if episodes.is_empty() {
        return Ok(0);
    }
    let placeholders = std::iter::repeat_n("?", episodes.len())
        .collect::<Vec<_>>()
        .join(",");
    let history_sql = format!(
        "UPDATE episode_grab_history SET state = 'failed' \
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed' \
           AND episode_number IN ({placeholders})"
    );
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let mut q = sqlx::query(sqlx::AssertSqlSafe(history_sql))
        .bind(series_id)
        .bind(release_title);
    for ep in episodes {
        q = q.bind(ep);
    }
    let result = q.execute(&mut *tx).await?;
    restore_displaced_tags(&mut tx, series_id, release_title, Some(episodes)).await?;
    let tags_sql = format!(
        "UPDATE episode_quality_tags SET state = 'failed', updated_at = CURRENT_TIMESTAMP \
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed' \
           AND episode_number IN ({placeholders})"
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(tags_sql))
        .bind(series_id)
        .bind(release_title);
    for ep in episodes {
        q = q.bind(ep);
    }
    q.execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

/// The episodes whose tag or history row this release wrote for the
/// series is still `grabbed`, ascending: what
/// [`mark_grab_failed_for_episodes`] may fail once an import is done.
pub async fn grabbed_episodes_for_release(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags \
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed' \
         UNION \
         SELECT episode_number FROM episode_grab_history \
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed' \
         ORDER BY episode_number",
    )
    .bind(series_id)
    .bind(release_title)
    .bind(series_id)
    .bind(release_title)
    .fetch_all(db)
    .await
}

/// Misgrab guardrails: fail every `grabbed` history row this release
/// wrote for the series (the grab's own episodes plus any auto-expand
/// backfill) and the matching quality tags, keyed by release title
/// rather than history id because the sweep holds the grab row, not
/// the history ids.
pub async fn mark_grab_failed_for_release(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
) -> Result<u64, sqlx::Error> {
    // `BEGIN IMMEDIATE`: the read below comes before the writes, and a
    // deferred transaction that has read is refused the write lock at
    // once when another connection wrote meanwhile. The callers ignore
    // the error, so the rows would stay `grabbed`.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let episodes: Vec<i32> = sqlx::query_scalar(
        "SELECT episode_number FROM episode_grab_history \
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed'",
    )
    .bind(series_id)
    .bind(release_title)
    .fetch_all(&mut *tx)
    .await?;
    let result = sqlx::query(
        "UPDATE episode_grab_history SET state = 'failed' \
         WHERE series_id = ? AND release_title = ? AND state = 'grabbed'",
    )
    .bind(series_id)
    .bind(release_title)
    .execute(&mut *tx)
    .await?;
    // Only the tag rows this release wrote: a later grab that took the
    // episode over owns its row now, and failing it left that grab's
    // imported file tagged `failed` (`mark_completed` promotes
    // `grabbed` rows only). A row that had displaced a file's tag gets
    // that tag back instead of `failed`.
    restore_displaced_tags(&mut tx, series_id, release_title, None).await?;
    for ep in episodes {
        sqlx::query(
            "UPDATE episode_quality_tags SET state = 'failed', updated_at = CURRENT_TIMESTAMP \
             WHERE series_id = ? AND episode_number = ? AND release_title = ? AND state = 'grabbed'",
        )
        .bind(series_id)
        .bind(ep)
        .bind(release_title)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(result.rows_affected())
}

/// A `grabbed` tag row with no download behind it, for the library scan
/// that settles such rows ([`grabbed_rows_with_no_download`]).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GrabbedRowWithNoDownload {
    pub series_id: i64,
    pub episode_number: i32,
    pub release_title: String,
    pub pinned: bool,
    /// A grab of the row's release was imported for the series. The row
    /// is then dead only when the import left no file for the episode,
    /// which the caller has to look at the folder for.
    pub behind_imported: bool,
    /// A grab of the row's release failed for the series.
    pub behind_failed: bool,
}

/// How long a `grabbed` row is left alone by
/// [`grabbed_rows_with_no_download`] after it was last written. The
/// classify scan, Reclassify and Library Import write a row as
/// `grabbed` and complete it a statement later, and a grab's tag rows
/// can be a moment ahead of its routes.
pub const GRABBED_ROW_SETTLE_SECS: i64 = 600;

/// Every `grabbed` tag row that no download stands behind: nothing is
/// `pending` that could still fill it. One series, or with `None` the
/// whole library, in one query.
///
/// A row is left alone, and not listed, while any grab under way
///
/// * carries its release title, for whichever series (a pack's routes
///   are written after its rows);
/// * is for its series and names its episode, or names none (a grab
///   joined under another title, a row written ahead of the client's
///   answer, a pack read by its files);
/// * routes files to its series.
///
/// So a row whose import is under way is never listed: that import's
/// grab is `pending` until it has written its rows. What is listed is
/// what the one-time repairs below looked for, plus a row behind an
/// imported grab, which they had to leave: only the folder says whether
/// the import left a file for the episode.
pub async fn grabbed_rows_with_no_download(
    db: &SqlitePool,
    series_id: Option<i64>,
) -> Result<Vec<GrabbedRowWithNoDownload>, sqlx::Error> {
    // A grab of the row's release for the row's series (its own, or
    // through a pack's route) in `state`.
    let grab_in = |state: &str| {
        format!(
            "EXISTS (SELECT 1 FROM grabbed_torrents g
                      WHERE g.torrent_name = t.release_title AND g.state = '{state}'
                        AND (g.series_id = t.series_id
                             OR EXISTS (SELECT 1 FROM grabbed_torrent_series r
                                         WHERE r.grab_id = g.id AND r.series_id = t.series_id)))"
        )
    };
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT t.series_id, t.episode_number, t.release_title,
                COALESCE(t.manual_override, 0) AS pinned,
                {imported} AS behind_imported,
                {failed} AS behind_failed
         FROM episode_quality_tags t
         WHERE t.state = 'grabbed'
           AND (?1 IS NULL OR t.series_id = ?1)
           AND (t.updated_at IS NULL OR t.updated_at <= datetime('now', ?2))
           AND NOT EXISTS (
             SELECT 1 FROM grabbed_torrents g
             WHERE g.state = 'pending'
               AND (g.torrent_name = t.release_title
                    OR (g.series_id = t.series_id
                        AND CASE WHEN json_valid(g.episode_numbers)
                                 THEN json_array_length(g.episode_numbers) = 0
                                      OR EXISTS (SELECT 1 FROM json_each(g.episode_numbers) e
                                                  WHERE e.value = t.episode_number)
                                 ELSE 1 END)
                    OR EXISTS (SELECT 1 FROM grabbed_torrent_series r
                                WHERE r.grab_id = g.id AND r.series_id = t.series_id)))
         ORDER BY t.series_id, t.episode_number",
        imported = grab_in("imported"),
        failed = grab_in("failed"),
    )))
    .bind(series_id)
    .bind(format!("-{GRABBED_ROW_SETTLE_SECS} seconds"))
    .fetch_all(db)
    .await
}

/// One-time repair of rows left wrong by grabs that ended before a
/// grab's end put its episode's tag right (`schema_migrations` id
/// `tags_of_ended_grabs_v1`, run from `migrations`). Three shapes:
///
/// * A `grabbed` history row whose grab is over (no `pending` or
///   `imported` grab of that release for the series, and one that
///   failed or was removed or replaced): cancelling or blocklisting a
///   pack from one episode left its other episodes this way for good.
///   It becomes `failed` or `removed`, as the grab did.
/// * A `grabbed` tag row in the same position. With nothing behind it
///   the Wanted page and every search skipped the episode as
///   "downloading". It becomes `failed`, or is deleted when the grab
///   was removed and no file is known for the episode.
/// * A `failed` tag row on an episode that has a `completed` history
///   row: a failed upgrade's quality on the file that is still on
///   disk, which read as at the cutoff and was never upgraded again.
///   The row is rebuilt from that history row, classified by the
///   release title it holds, as the grab was. (With source and
///   resolution left empty for the classify sweep, the label was
///   written over as Unknown on the next start, for good where
///   post-processing is off and there is no file to classify.) A
///   pinned row keeps its classification and gets only its `completed`
///   state back.
pub async fn repair_tags_of_ended_grabs(db: &SqlitePool) -> Result<(), sqlx::Error> {
    use crate::models::group_source_map::{
        ensure_schema_migrations_table, mark_migration_applied, migration_already_applied,
    };
    const ID: &str = "tags_of_ended_grabs_v1";
    /// Between the statement that rebuilds a row and the step that
    /// classifies it, inside the one transaction.
    const REBUILT: &str = "rebuilt";
    ensure_schema_migrations_table(db).await?;
    if migration_already_applied(db, ID).await? {
        return Ok(());
    }
    // A grab of this row's release for this row's series (its own, or
    // through a pack's route) in one of `states`.
    let grab_in = |table: &str, states: &str| {
        format!(
            "EXISTS (SELECT 1 FROM grabbed_torrents g
                      WHERE g.torrent_name = {table}.release_title AND g.state IN ({states})
                        AND (g.series_id = {table}.series_id
                             OR EXISTS (SELECT 1 FROM grabbed_torrent_series r
                                         WHERE r.grab_id = g.id AND r.series_id = {table}.series_id)))"
        )
    };
    let over = |table: &str| {
        format!(
            "{table}.state = 'grabbed' AND NOT {live} AND {ended}",
            live = grab_in(table, "'pending', 'imported'"),
            ended = grab_in(table, "'failed', 'removed', 'replaced'"),
        )
    };
    let on_disk = "EXISTS (SELECT 1 FROM episode_grab_history h
                            WHERE h.series_id = episode_quality_tags.series_id
                              AND h.episode_number = episode_quality_tags.episode_number
                              AND h.state = 'completed')";
    let from_history = |column: &str| {
        format!(
            "(SELECT h.{column} FROM episode_grab_history h
               WHERE h.series_id = episode_quality_tags.series_id
                 AND h.episode_number = episode_quality_tags.episode_number
                 AND h.state = 'completed'
               ORDER BY h.grabbed_at DESC, h.id DESC LIMIT 1)"
        )
    };
    let statements = [
        // Tags first: they are judged by the history as it stood.
        format!(
            "UPDATE episode_quality_tags SET state = 'failed', updated_at = CURRENT_TIMESTAMP
             WHERE {over} AND ({failed} OR {on_disk})",
            over = over("episode_quality_tags"),
            failed = grab_in("episode_quality_tags", "'failed'"),
        ),
        format!(
            "DELETE FROM episode_quality_tags
             WHERE {over} AND COALESCE(manual_override, 0) = 0",
            over = over("episode_quality_tags"),
        ),
        format!(
            "UPDATE episode_quality_tags SET state = '', updated_at = CURRENT_TIMESTAMP
             WHERE {over}",
            over = over("episode_quality_tags"),
        ),
        format!(
            "UPDATE episode_grab_history
             SET state = CASE WHEN {failed} THEN 'failed' ELSE 'removed' END
             WHERE {over}",
            failed = grab_in("episode_grab_history", "'failed'"),
            over = over("episode_grab_history"),
        ),
        format!(
            "UPDATE episode_quality_tags SET
                 quality_tag = {quality_tag},
                 release_title = {release_title},
                 release_group = {release_group},
                 state = '{REBUILT}',
                 source = '', resolution = '', is_remux = 0, is_bdmv = 0, web_kind = '',
                 classification_confidence = 0, needs_review = 0,
                 classification_evidence = '', classification_attempted_at = NULL,
                 displaced_tag = NULL,
                 updated_at = CURRENT_TIMESTAMP
             WHERE state = 'failed' AND COALESCE(manual_override, 0) = 0 AND {on_disk}",
            quality_tag = from_history("quality_tag"),
            release_title = from_history("release_title"),
            release_group = from_history("release_group"),
        ),
        format!(
            "UPDATE episode_quality_tags SET state = 'completed', updated_at = CURRENT_TIMESTAMP
             WHERE state = 'failed' AND {on_disk}"
        ),
    ];
    let mut tx = db.begin().await?;
    for sql in statements {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
    }
    let rebuilt: Vec<(i64, i32, String)> = sqlx::query_as(
        "SELECT series_id, episode_number, release_title FROM episode_quality_tags
         WHERE state = ?",
    )
    .bind(REBUILT)
    .fetch_all(&mut *tx)
    .await?;
    for (series_id, episode, release_title) in rebuilt {
        let class = crate::services::source::classify_release_sync(&release_title, None);
        // A title that says nothing leaves the history's label and the
        // empty columns the classify sweep looks for.
        let known = class.source != crate::services::source::Source::Unknown
            || class.resolution != crate::services::source::Resolution::Unknown;
        sqlx::query(
            "UPDATE episode_quality_tags SET
                 state = 'completed',
                 quality_tag = CASE WHEN ?1 THEN ?2 ELSE quality_tag END,
                 source = CASE WHEN ?1 THEN ?3 ELSE source END,
                 resolution = CASE WHEN ?1 THEN ?4 ELSE resolution END,
                 is_remux = ?5, is_bdmv = ?6, web_kind = ?7,
                 classification_confidence = ?8
             WHERE series_id = ?9 AND episode_number = ?10",
        )
        .bind(known)
        .bind(class.label())
        .bind(class.source.as_str())
        .bind(class.resolution.as_str())
        .bind(i64::from(class.is_remux))
        .bind(i64::from(class.is_bdmv))
        .bind(class.web_kind.as_str())
        .bind(f64::from(class.confidence))
        .bind(series_id)
        .bind(episode)
        .execute(&mut *tx)
        .await?;
    }
    mark_migration_applied(&mut tx, ID).await?;
    tx.commit().await
}

/// One-time repair (`schema_migrations` id `grabbed_tags_with_no_grab_v1`,
/// run from `migrations`) of `grabbed` tag rows with no grab behind them.
/// The daily upgrade search and RSS wrote them for a pack that was
/// already downloading for another series: nothing was recorded for this
/// one, nothing cleared the rows, and every search skips a `grabbed`
/// episode. They are cleared as a cancelled grab's are.
///
/// A row is left alone while something may stand behind it: a grab of its
/// release, under way or imported, for the series or routed to it; or any
/// grab under way for the series that names the episode, or names none.
pub async fn repair_tags_with_no_grab(db: &SqlitePool) -> Result<(), sqlx::Error> {
    use crate::models::group_source_map::{
        ensure_schema_migrations_table, mark_migration_applied, migration_already_applied,
    };
    const ID: &str = "grabbed_tags_with_no_grab_v1";
    ensure_schema_migrations_table(db).await?;
    if migration_already_applied(db, ID).await? {
        return Ok(());
    }
    let stuck: Vec<(i64, String, i32)> = sqlx::query_as(
        "SELECT t.series_id, t.release_title, t.episode_number
         FROM episode_quality_tags t
         WHERE t.state = 'grabbed'
           AND NOT EXISTS (
             SELECT 1 FROM grabbed_torrents g
             WHERE g.state IN ('pending', 'imported')
               AND (g.series_id = t.series_id
                    OR EXISTS (SELECT 1 FROM grabbed_torrent_series r
                                WHERE r.grab_id = g.id AND r.series_id = t.series_id))
               AND (g.torrent_name = t.release_title
                    OR (g.state = 'pending'
                        AND CASE WHEN json_valid(g.episode_numbers)
                                 THEN json_array_length(g.episode_numbers) = 0
                                      OR EXISTS (SELECT 1 FROM json_each(g.episode_numbers) e
                                                  WHERE e.value = t.episode_number)
                                 ELSE 1 END)))",
    )
    .fetch_all(db)
    .await?;
    for (series_id, release_title, episode) in stuck {
        clear_grab_rows_for_removal(db, series_id, &release_title, Some(&[episode])).await?;
    }
    let mut tx = db.begin().await?;
    mark_migration_applied(&mut tx, ID).await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::series;
    use crate::services::source::{Resolution, Source};

    async fn seed_series(db: &SqlitePool) -> i64 {
        let (id, _) = series::upsert(
            db,
            series::SeriesCore {
                anilist_id: 1,
                mal_id: None,
                title: "Test Series",
                title_romaji: "Test Series",
                title_english: "Test Series",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2020),
                end_year: Some(2020),
            },
        )
        .await
        .expect("series upsert");
        id
    }

    fn synthetic_classification(source: Source, resolution: Resolution) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution,
            is_remux: false,
            is_bdmv: false,
            web_kind: crate::services::source::WebKind::Unknown,
            confidence: 1.0,
            needs_review: false,
            evidence: Vec::new(),
            decision_rule: crate::services::source::DecisionRule::Empty,
        }
    }

    /// Regression: `mark_grab_history_removed` must flip the latest
    /// `completed` row to `removed`. Earlier the deletion path only
    /// ran an UPDATE filtered by `state = 'grabbed'`, which left the
    /// post-processed `completed` row stuck in `completed` state in
    /// the Grab History modal forever after the user removed the file.
    /// Reproduced against `data/ryokan.db`'s ep 12 of Mob Psycho III.
    #[tokio::test]
    async fn mark_grab_history_removed_flips_latest_completed_row() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        // Seed two history rows for episode 5: an older `completed`
        // (from a re-grab cycle) plus the latest `completed`. The
        // helper should only flip the latest, leaving the older
        // historical entry untouched.
        sqlx::query(
            "INSERT INTO episode_grab_history
                (series_id, episode_number, quality_tag, release_title, state, grabbed_at)
             VALUES (?, ?, ?, ?, 'completed', '2026-01-01 00:00:00')",
        )
        .bind(sid)
        .bind(5)
        .bind("WEB-1080p")
        .bind("[Group] Old Release")
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO episode_grab_history
                (series_id, episode_number, quality_tag, release_title, state, grabbed_at)
             VALUES (?, ?, ?, ?, 'completed', '2026-05-01 00:00:00')",
        )
        .bind(sid)
        .bind(5)
        .bind("BD-1080p")
        .bind("[Group] Latest Release")
        .execute(&db)
        .await
        .unwrap();

        mark_grab_history_removed(&db, sid, 5).await.unwrap();

        let states: Vec<(String, String)> = sqlx::query_as(
            "SELECT release_title, state FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ?
             ORDER BY grabbed_at ASC",
        )
        .bind(sid)
        .bind(5)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].1, "completed", "older row stays completed");
        assert_eq!(states[1].1, "removed", "latest row flips to removed");
    }

    /// Regression: an in-flight grab must surface a non-empty `state`
    /// through `get_for_series`. `record_grab` upserts the current tag as
    /// `state = 'grabbed'`; the series-page handler clones that into the
    /// episode's `quality_state` (the grab-tag branch in
    /// `handlers/library/pages`), and `series.js`'s poll loop clears the
    /// progress bar whenever `quality_state` comes back empty. If the
    /// loader's SELECT ever dropped the `state` column or mis-keyed the
    /// row by episode, an actively-downloading episode would flash to
    /// "Missing" mid-download. See the PR #170 review + fix 863a0b8.
    #[tokio::test]
    async fn grabbed_episode_has_nonempty_state_via_loader() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        let cls = synthetic_classification(Source::Web, Resolution::R1080p);
        record_grab(
            &db,
            sid,
            3,
            &cls,
            "synthetic-release-token",
            "synthetic-group",
            1_000_000,
            false,
        )
        .await
        .expect("record_grab");

        let tags = get_for_series(&db, sid).await.expect("get_for_series");
        let tag = tags.get(&3).expect("episode 3 tag present after grab");
        assert_eq!(
            tag.state, "grabbed",
            "in-flight grab must round-trip with a non-empty state; an empty \
             quality_state flashes the series-page progress bar to Missing"
        );
    }

    /// Companion to `mark_grab_history_removed_flips_latest_completed_row`
    /// — pins the same `state IN ('grabbed', 'completed')` filter
    /// broadening on the bulk-removal path. Earlier the WHERE clause
    /// was `state = 'grabbed'` only, so a `clear_tags_for_removal`
    /// call landing AFTER post-processing had advanced a history row
    /// to `completed` left the row stuck at `completed` in the
    /// Grab History modal.
    #[tokio::test]
    async fn clear_tags_for_removal_flips_completed_history_to_removed() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        // Pre-seed an `episode_grab_history` row in `state = 'completed'`
        // — the pre-fix WHERE clause would skip this; the broadened
        // clause must flip it.
        sqlx::query(
            "INSERT INTO episode_grab_history
                (series_id, episode_number, quality_tag, release_title, state, grabbed_at)
             VALUES (?, ?, ?, ?, 'completed', '2026-04-25 00:00:00')",
        )
        .bind(sid)
        .bind(7)
        .bind("BD-1080p")
        .bind("[Group] Pre-completed Release")
        .execute(&db)
        .await
        .unwrap();

        clear_tags_for_removal(&db, sid, &[7])
            .await
            .expect("clear tags for removal");

        let states: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM episode_grab_history
             WHERE series_id = ? AND episode_number = ?",
        )
        .bind(sid)
        .bind(7)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            states,
            vec!["removed".to_string()],
            "completed history row must flip to 'removed' under the broadened filter"
        );
    }

    /// Bug A: clear_tags_for_removal previously deleted every row
    /// regardless of manual_override. Blocklisting a release would
    /// silently destroy a user's pinned classification.
    #[tokio::test]
    async fn clear_tags_for_removal_preserves_manual_override() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

        clear_tags_for_removal(&db, sid, &[1])
            .await
            .expect("clear tags for removal");

        let tags = get_for_series(&db, sid).await.expect("get for series");
        let tag = tags.get(&1).expect("tag row must survive");
        assert!(tag.manual_override, "manual_override row was wiped");
        assert_eq!(tag.source, "BluRay");
        assert_eq!(tag.resolution, "1080p");
    }

    /// Bug A: clear_episode_tag previously deleted every row
    /// regardless of manual_override. Deleting a file on disk would
    /// silently destroy a pinned classification.
    #[tokio::test]
    async fn clear_episode_tag_preserves_manual_override() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

        clear_episode_tag(&db, sid, 1).await.expect("clear tag");

        let tags = get_for_series(&db, sid).await.expect("get for series");
        assert!(tags.contains_key(&1), "manual_override row was wiped");
    }

    /// PR #35 review: pin an episode's classification, then delete the
    /// file on disk. The pin must survive (classification columns
    /// intact, manual_override stays 1) but `state` must clear so the
    /// series-page `downloaded` flag (on_disk OR state == 'completed')
    /// stops rendering a checkmark for a file that no longer exists.
    #[tokio::test]
    async fn clear_episode_tag_resets_state_on_pinned_row() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        // Grab + complete, then pin. record_grab writes state='grabbed'
        // and the full classification; mark_completed flips to completed.
        let cls = synthetic_classification(Source::Web, Resolution::R1080p);
        record_grab(
            &db,
            sid,
            1,
            &cls,
            "[SubsPlease] Test - 01 (1080p).mkv",
            "SubsPlease",
            1_000_000,
            false,
        )
        .await
        .expect("record grab");
        mark_completed(&db, sid, &[1])
            .await
            .expect("mark completed");
        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("pin override");

        // Sanity: state should be 'completed' (set_manual_override
        // upserts the row with state='completed' via its INSERT branch).
        let before = get_for_series(&db, sid).await.expect("get");
        assert!(before[&1].manual_override);
        assert_eq!(before[&1].state, "completed");

        // User deletes the file on disk — the handler calls clear_episode_tag.
        clear_episode_tag(&db, sid, 1).await.expect("clear tag");

        let after = get_for_series(&db, sid).await.expect("get");
        let row = after.get(&1).expect("pinned row must survive");
        assert!(row.manual_override, "pin must survive");
        assert_eq!(row.source, "BluRay", "classification must survive");
        assert_eq!(row.resolution, "1080p", "classification must survive");
        assert_eq!(
            row.state, "",
            "state must clear so downloaded-flag stops rendering checkmark"
        );
    }

    /// Bug B: clearing an override on an episode with no live grab
    /// deletes the row entirely so the episode reads as missing.
    #[tokio::test]
    async fn clear_manual_override_without_grab_deletes_row() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

        // No grab history — clearing must delete the row.
        set_manual_override(&db, sid, 1, "", "", false, false, "")
            .await
            .expect("clear manual override");

        let tags = get_for_series(&db, sid).await.expect("get for series");
        assert!(
            !tags.contains_key(&1),
            "row should have been deleted when no live grab exists"
        );
    }

    /// Bug B: clearing an override on an episode *with* a prior grab
    /// reverts to the automatic classification rather than leaving
    /// the pinned values in place with `manual_override = 0`.
    #[tokio::test]
    async fn clear_manual_override_with_grab_reverts_to_classification() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        // Record a WEB grab first so episode_grab_history has a live row.
        let web_cls = synthetic_classification(Source::Web, Resolution::R1080p);
        record_grab(
            &db,
            sid,
            1,
            &web_cls,
            "[SubsPlease] Test - 01 (1080p) [abcd].mkv",
            "SubsPlease",
            1_000_000,
            false,
        )
        .await
        .expect("record grab");

        // User pins it as BluRay.
        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

        // User clears the pin. Should fall back to a WEB-style
        // classification derived from the release title, not stay as BluRay.
        set_manual_override(&db, sid, 1, "", "", false, false, "")
            .await
            .expect("clear manual override");

        let tags = get_for_series(&db, sid).await.expect("get for series");
        let tag = tags.get(&1).expect("row must survive with live grab");
        assert!(!tag.manual_override, "override flag must clear");
        assert_ne!(
            tag.source, "BluRay",
            "cleared override must not retain the pinned BluRay source"
        );
    }

    /// After bug B fix: a fresh record_grab after a set_manual_override
    /// still respects the pin (the existing `WHERE manual_override = 0`
    /// guard in record_grab). Defensive — the fix to Bug B's clearing
    /// branch must not affect the pinned-vs-re-grab interaction.
    #[tokio::test]
    async fn manual_override_still_wins_over_later_grab() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

        let web_cls = synthetic_classification(Source::Web, Resolution::R720p);
        record_grab(
            &db,
            sid,
            1,
            &web_cls,
            "[SubsPlease] Test - 01 (720p).mkv",
            "SubsPlease",
            500_000,
            false,
        )
        .await
        .expect("record grab");

        let tags = get_for_series(&db, sid).await.expect("get for series");
        let tag = tags.get(&1).expect("tag row");
        assert!(tag.manual_override, "override must survive re-grab");
        assert_eq!(
            tag.source, "BluRay",
            "pinned source must not be overwritten"
        );
        assert_eq!(
            tag.resolution, "1080p",
            "pinned resolution must not be overwritten"
        );
    }

    /// Regression for the post-#63 field rename: the JSON field name
    /// returned by `get_grab_history` must be `client_content_path`,
    /// not the legacy `qbit_content_path`. The series modal's
    /// `renderGrabHistory` reads `current.client_content_path` to
    /// populate the "Output path" row, and a silent rename here
    /// would hide the whole row with no UI signal.
    #[test]
    fn grab_history_entry_serializes_client_content_path() {
        let entry = GrabHistoryEntry {
            id: 1,
            quality_tag: "WEB 1080p".to_string(),
            release_title: "[Group] Show - 01 [WEB][1080p].mkv".to_string(),
            release_group: "Group".to_string(),
            file_name: "Show - S01E01.mkv".to_string(),
            size_bytes: 1_234_567,
            is_batch: false,
            grabbed_at: "2026-04-24T00:00:00Z".to_string(),
            state: "grabbed".to_string(),
            grab_hash: String::new(),
            client_content_path: "/downloads/Show - 01.mkv".to_string(),
            match_kind: String::new(),
            match_phase: String::new(),
            matched_alias: String::new(),
            match_ratio: 0.0,
            grab_match_summary: String::new(),
        };
        let v = serde_json::to_value(&entry).unwrap();
        assert_eq!(v["client_content_path"], "/downloads/Show - 01.mkv");
        // The legacy field name must not re-appear as a shadow alias —
        // there is only one wire key.
        assert!(v.get("qbit_content_path").is_none());
    }
}

#[cfg(test)]
mod grab_history_state_tests {
    use super::*;
    use crate::services::source;
    use crate::test_support::{in_memory_pool, seed_series};

    async fn states(db: &SqlitePool, series_id: i64) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT state FROM episode_grab_history WHERE series_id = ? AND episode_number = 1 ORDER BY id",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .unwrap()
    }

    /// Regression: `episode_grab_history` has no `updated_at` column,
    /// and the UPDATE used to set it, so the flip failed with "no such
    /// column" and every caller's `let _ =` swallowed it. The upgrade
    /// path's "replaced" chain never showed in the episode modal.
    #[tokio::test]
    async fn mark_grab_history_replaced_flips_the_completed_row() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let c = source::classify_release_sync("Show - 01 [WEB 720p].mkv", None);
        record_grab(&db, sid, 1, &c, "Show - 01 [WEB 720p].mkv", "", 1, false)
            .await
            .unwrap();
        mark_grab_history_completed(&db, sid, 1, "Show - 01 [WEB 720p].mkv", 1)
            .await
            .unwrap();
        assert_eq!(states(&db, sid).await, vec!["completed"]);

        mark_grab_history_replaced(&db, sid, 1)
            .await
            .expect("the UPDATE must not error");
        assert_eq!(states(&db, sid).await, vec!["replaced"]);

        // A second grab lands, completes, and leaves the old row alone.
        record_grab(&db, sid, 1, &c, "Show - 01 [BD 1080p].mkv", "", 1, false)
            .await
            .unwrap();
        mark_grab_history_completed(&db, sid, 1, "Show - 01 [BD 1080p].mkv", 1)
            .await
            .unwrap();
        assert_eq!(states(&db, sid).await, vec!["replaced", "completed"]);
    }

    #[tokio::test]
    async fn record_grab_with_match_round_trips_provenance_into_history() {
        use crate::services::auto_search::{MatchKind, MatchPhase};
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid: i64 = sqlx::query_scalar(
            "INSERT INTO series (anilist_id, title) VALUES (21521, 'Kowaremono') RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let provenance = MatchProvenance {
            phase: MatchPhase::Extended,
            kind: MatchKind::Fuzzy,
            alias: "Risa THE ANIMATION".to_string(),
            ratio: 0.67,
            identity: None,
        };
        record_grab_with_match(
            &db,
            sid,
            1,
            &ClassificationResult::unknown(),
            "[Xonline] Grisaia",
            "Xonline",
            0,
            false,
            Some(&provenance),
        )
        .await
        .unwrap();
        let rows = get_grab_history(&db, sid, 1).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.match_kind, "fuzzy");
        assert_eq!(row.match_phase, "extended");
        assert_eq!(row.matched_alias, "Risa THE ANIMATION");
        assert!((row.match_ratio - 0.67).abs() < 1e-6, "{}", row.match_ratio);
        assert_eq!(
            row.grab_match_summary,
            "Fuzzy alias match: \"Risa THE ANIMATION\" at 67% (extended alias pass)"
        );
    }

    #[tokio::test]
    async fn record_grab_without_match_leaves_provenance_columns_empty() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid: i64 = sqlx::query_scalar(
            "INSERT INTO series (anilist_id, title) VALUES (1, 'Bebop') RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        record_grab(
            &db,
            sid,
            3,
            &ClassificationResult::unknown(),
            "[G] Bebop - 03",
            "G",
            0,
            false,
        )
        .await
        .unwrap();
        let rows = get_grab_history(&db, sid, 3).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].match_kind.is_empty());
        assert!(rows[0].grab_match_summary.is_empty());
        assert_eq!(rows[0].match_ratio, 0.0);
    }

    #[tokio::test]
    async fn failing_a_release_leaves_the_tag_a_later_grab_took_over() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid: i64 = sqlx::query_scalar(
            "INSERT INTO series (anilist_id, title) VALUES (5, 'Show') RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let cls = ClassificationResult::unknown();
        record_grab(&db, sid, 5, &cls, "[X] Show - 05", "X", 0, false)
            .await
            .unwrap();
        // A later grab of episode 5 owns the tag row now.
        record_grab(&db, sid, 5, &cls, "[Y] Show - 05", "Y", 0, false)
            .await
            .unwrap();
        mark_grab_failed_for_release(&db, sid, "[X] Show - 05")
            .await
            .unwrap();
        let (title, state): (String, String) = sqlx::query_as(
            "SELECT release_title, state FROM episode_quality_tags WHERE series_id = ? AND episode_number = 5",
        )
        .bind(sid)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            (title.as_str(), state.as_str()),
            ("[Y] Show - 05", "grabbed")
        );
    }

    #[tokio::test]
    async fn mark_grab_failed_for_release_fails_history_and_tags_for_the_release() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid: i64 = sqlx::query_scalar(
            "INSERT INTO series (anilist_id, title) VALUES (5, 'Show') RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let cls = ClassificationResult::unknown();
        record_grab(&db, sid, 1, &cls, "[G] Show 01-02", "G", 0, true)
            .await
            .unwrap();
        record_grab(&db, sid, 2, &cls, "[G] Show 01-02", "G", 0, true)
            .await
            .unwrap();
        record_grab(&db, sid, 3, &cls, "[G] Show - 03", "G", 0, false)
            .await
            .unwrap();
        let n = mark_grab_failed_for_release(&db, sid, "[G] Show 01-02")
            .await
            .unwrap();
        assert_eq!(n, 2);
        let states: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode_number, state FROM episode_grab_history WHERE series_id = ? ORDER BY episode_number",
        )
        .bind(sid)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            states,
            vec![
                (1, "failed".into()),
                (2, "failed".into()),
                (3, "grabbed".into())
            ]
        );
        let tag_states: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode_number, state FROM episode_quality_tags WHERE series_id = ? ORDER BY episode_number",
        )
        .bind(sid)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            tag_states,
            vec![
                (1, "failed".into()),
                (2, "failed".into()),
                (3, "grabbed".into())
            ]
        );
    }

    // ─── A grab that ends without importing ─────────────────────────

    fn quality(source: source::Source, resolution: source::Resolution) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution,
            is_remux: false,
            is_bdmv: false,
            web_kind: source::WebKind::Unknown,
            confidence: 1.0,
            needs_review: false,
            evidence: Vec::new(),
            decision_rule: source::DecisionRule::Empty,
        }
    }

    /// (state, source, resolution, release) of an episode's tag row.
    async fn tag_of(
        db: &SqlitePool,
        sid: i64,
        ep: i32,
    ) -> Option<(String, String, String, String)> {
        sqlx::query_as(
            "SELECT state, source, resolution, release_title FROM episode_quality_tags \
             WHERE series_id = ? AND episode_number = ?",
        )
        .bind(sid)
        .bind(ep)
        .fetch_optional(db)
        .await
        .unwrap()
    }

    fn web_file(title: &str) -> Option<(String, String, String, String)> {
        Some((
            "completed".to_string(),
            "Web".to_string(),
            "720p".to_string(),
            title.to_string(),
        ))
    }

    /// Episode `ep` on disk from a WEB 720p release, then a BD 1080p
    /// grab under way for it. Returns the upgrade's history id.
    async fn file_then_upgrade(db: &SqlitePool, sid: i64, ep: i32) -> i64 {
        let web = quality(source::Source::Web, source::Resolution::R720p);
        record_grab(db, sid, ep, &web, "[W] Show - 720p", "W", 1, false)
            .await
            .unwrap();
        mark_completed(db, sid, &[ep]).await.unwrap();
        mark_grab_history_completed(db, sid, ep, "file.mkv", 1)
            .await
            .unwrap();
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        record_grab(db, sid, ep, &bd, "[B] Show - 1080p", "B", 2, false)
            .await
            .unwrap()
    }

    /// The grab-time upsert replaces the episode's one tag row, so a
    /// failed upgrade used to leave the file on disk tagged with the
    /// quality of the release that never landed: at the cutoff, and
    /// never upgraded again.
    #[tokio::test]
    async fn a_failed_upgrade_gives_the_file_its_tag_back() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;

        file_then_upgrade(&db, sid, 1).await;
        mark_grab_failed_for_release(&db, sid, "[B] Show - 1080p")
            .await
            .unwrap();
        assert_eq!(tag_of(&db, sid, 1).await, web_file("[W] Show - 720p"));

        file_then_upgrade(&db, sid, 2).await;
        mark_grab_failed_for_episodes(&db, sid, "[B] Show - 1080p", &[2])
            .await
            .unwrap();
        assert_eq!(tag_of(&db, sid, 2).await, web_file("[W] Show - 720p"));

        let history_id = file_then_upgrade(&db, sid, 3).await;
        mark_grab_failed(&db, history_id).await.unwrap();
        assert_eq!(tag_of(&db, sid, 3).await, web_file("[W] Show - 720p"));

        // With no file under it, a failed grab still reads as failed.
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        record_grab(&db, sid, 4, &bd, "[B] Show - 1080p", "B", 2, false)
            .await
            .unwrap();
        mark_grab_failed_for_release(&db, sid, "[B] Show - 1080p")
            .await
            .unwrap();
        assert_eq!(tag_of(&db, sid, 4).await.unwrap().0, "failed");
    }

    /// Failing one history row used to fail the episode's tag whichever
    /// release it described.
    #[tokio::test]
    async fn failing_a_grab_leaves_a_later_grabs_tag_alone() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        let first = record_grab(&db, sid, 1, &bd, "[A] Show - 01", "A", 1, false)
            .await
            .unwrap();
        record_grab(&db, sid, 1, &bd, "[B] Show - 01", "B", 1, false)
            .await
            .unwrap();

        mark_grab_failed(&db, first).await.unwrap();

        let (state, _, _, release) = tag_of(&db, sid, 1).await.unwrap();
        assert_eq!(
            (state.as_str(), release.as_str()),
            ("grabbed", "[B] Show - 01")
        );
    }

    /// Once an upgrade is imported the file it replaced is gone, and a
    /// later grab that fails goes back to the upgrade's tag, not to the
    /// replaced file's.
    #[tokio::test]
    async fn an_import_forgets_the_tag_it_replaced() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        file_then_upgrade(&db, sid, 1).await;
        mark_completed(&db, sid, &[1]).await.unwrap();

        let web = quality(source::Source::Web, source::Resolution::R720p);
        record_grab(&db, sid, 1, &web, "[C] Show - 01v2", "C", 1, false)
            .await
            .unwrap();
        mark_grab_failed_for_release(&db, sid, "[C] Show - 01v2")
            .await
            .unwrap();

        assert_eq!(
            tag_of(&db, sid, 1).await,
            Some((
                "completed".to_string(),
                "BluRay".to_string(),
                "1080p".to_string(),
                "[B] Show - 1080p".to_string()
            ))
        );
    }

    /// A pinned episode keeps the classification the user gave it when
    /// the grab that was downloading for it goes away, and stops
    /// reading as downloading.
    #[tokio::test]
    async fn removing_a_grab_keeps_a_pinned_rows_classification() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        record_grab(&db, sid, 1, &bd, "[B] Show - 01", "B", 1, false)
            .await
            .unwrap();
        set_manual_override(&db, sid, 1, "Web", "720p", false, false, "")
            .await
            .unwrap();

        clear_grab_rows_for_removal(&db, sid, "[B] Show - 01", None)
            .await
            .unwrap();

        let (state, src, _, _) = tag_of(&db, sid, 1).await.unwrap();
        assert_eq!((state.as_str(), src.as_str()), ("", "Web"));
    }

    async fn grab_row(db: &SqlitePool, sid: i64, title: &str, state: &str) {
        sqlx::query(
            "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
             VALUES (?, '', ?, '[]', ?)",
        )
        .bind(sid)
        .bind(title)
        .bind(state)
        .execute(db)
        .await
        .unwrap();
    }

    async fn history_of(db: &SqlitePool, sid: i64, ep: i32) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT release_title, state FROM episode_grab_history \
             WHERE series_id = ? AND episode_number = ? ORDER BY id",
        )
        .bind(sid)
        .bind(ep)
        .fetch_all(db)
        .await
        .unwrap()
    }

    /// Databases written before a grab's end put its episode's tag
    /// right hold the rows those ends left: a failed upgrade's quality
    /// on the file still on disk, and `grabbed` rows of a pack that was
    /// cancelled or blocklisted from one of its episodes.
    #[tokio::test]
    async fn the_one_time_repair_puts_rows_of_ended_grabs_right() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        // 1: a file, and the tag a failed upgrade left on it.
        file_then_upgrade(&db, sid, 1).await;
        sqlx::query("UPDATE episode_grab_history SET state = 'failed' WHERE state = 'grabbed'")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE episode_quality_tags SET state = 'failed', displaced_tag = NULL \
             WHERE episode_number = 1",
        )
        .execute(&db)
        .await
        .unwrap();
        // 2: left `grabbed` by a pack that was cancelled.
        record_grab(&db, sid, 2, &bd, "[P] Cancelled pack", "P", 1, true)
            .await
            .unwrap();
        grab_row(&db, sid, "[P] Cancelled pack", "removed").await;
        // 3: left `grabbed` by a pack that was blocklisted.
        record_grab(&db, sid, 3, &bd, "[F] Blocklisted pack", "F", 1, true)
            .await
            .unwrap();
        grab_row(&db, sid, "[F] Blocklisted pack", "failed").await;
        // 4: really downloading.
        record_grab(&db, sid, 4, &bd, "[L] Live", "L", 1, false)
            .await
            .unwrap();
        grab_row(&db, sid, "[L] Live", "pending").await;
        // 5: a file, under the `grabbed` tag of an upgrade that was
        // cancelled as part of a pack.
        file_then_upgrade(&db, sid, 5).await;
        sqlx::query(
            "UPDATE episode_quality_tags SET displaced_tag = NULL WHERE episode_number = 5",
        )
        .execute(&db)
        .await
        .unwrap();
        grab_row(&db, sid, "[B] Show - 1080p", "removed").await;

        sqlx::query("DELETE FROM schema_migrations WHERE id = 'tags_of_ended_grabs_v1'")
            .execute(&db)
            .await
            .unwrap();
        repair_tags_of_ended_grabs(&db).await.unwrap();

        // The file's own release again, classified by its title.
        let rebuilt = Some((
            "completed".to_string(),
            "Unknown".to_string(),
            "720p".to_string(),
            "[W] Show - 720p".to_string(),
        ));
        assert_eq!(tag_of(&db, sid, 1).await, rebuilt);
        assert_eq!(tag_of(&db, sid, 2).await, None);
        assert_eq!(
            history_of(&db, sid, 2).await,
            vec![("[P] Cancelled pack".to_string(), "removed".to_string())]
        );
        assert_eq!(tag_of(&db, sid, 3).await.unwrap().0, "failed");
        assert_eq!(
            history_of(&db, sid, 3).await,
            vec![("[F] Blocklisted pack".to_string(), "failed".to_string())]
        );
        assert_eq!(tag_of(&db, sid, 4).await.unwrap().0, "grabbed");
        assert_eq!(history_of(&db, sid, 4).await[0].1, "grabbed");
        assert_eq!(tag_of(&db, sid, 5).await, rebuilt);
        assert_eq!(
            history_of(&db, sid, 5).await,
            vec![
                ("[W] Show - 720p".to_string(), "completed".to_string()),
                ("[B] Show - 1080p".to_string(), "removed".to_string()),
            ]
        );

        // Nor does the next start write anything over it.
        let labels = || async {
            sqlx::query_as::<_, (i32, String)>(
                "SELECT episode_number, quality_tag FROM episode_quality_tags ORDER BY 1",
            )
            .fetch_all(&db)
            .await
            .unwrap()
        };
        let after_the_repair = labels().await;
        assert_eq!(after_the_repair[0], (1, "720p".to_string()));
        crate::models::migrate(&db).await.unwrap();
        assert_eq!(labels().await, after_the_repair);

        // Once: a row that looks the same later is not this repair's.
        sqlx::query("UPDATE episode_quality_tags SET state = 'failed' WHERE episode_number = 1")
            .execute(&db)
            .await
            .unwrap();
        repair_tags_of_ended_grabs(&db).await.unwrap();
        assert_eq!(tag_of(&db, sid, 1).await.unwrap().0, "failed");
    }

    /// Review bug 5: a pack downloading for one library series left its
    /// other series' episodes `grabbed` with no grab behind them, and
    /// every search skips such an episode.
    #[tokio::test]
    async fn the_one_time_repair_clears_grabbed_rows_with_no_grab() {
        let db = in_memory_pool().await;
        let first = seed_series(&db, 1, "Show").await;
        let second = seed_series(&db, 2, "Show 2nd Season").await;
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        let pack = "[G] Show S1+S2 [BD]";
        record_grab(&db, first, 1, &bd, pack, "G", 1, true)
            .await
            .unwrap();
        grab_row(&db, first, pack, "imported").await;
        // The second series: episode 1 with nothing on disk, episode 2
        // with a file under the row.
        record_grab(&db, second, 1, &bd, pack, "G", 1, true)
            .await
            .unwrap();
        let web = quality(source::Source::Web, source::Resolution::R720p);
        record_grab(
            &db,
            second,
            2,
            &web,
            "[W] Show 2nd Season - 02",
            "W",
            1,
            false,
        )
        .await
        .unwrap();
        mark_completed(&db, second, &[2]).await.unwrap();
        record_grab(&db, second, 2, &bd, pack, "G", 1, true)
            .await
            .unwrap();
        // Episode 3 is really downloading, under a name of its own.
        record_grab(&db, second, 3, &bd, "[L] Live", "L", 1, false)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grabbed_torrents (hash, torrent_name, series_id, episode_numbers, state) \
             VALUES ('live', '[L] Live, renamed', ?, '[3]', 'pending')",
        )
        .bind(second)
        .execute(&db)
        .await
        .unwrap();
        // Episode 4 is in a pack routed here from the first series.
        record_grab(&db, second, 4, &bd, "[R] Routed", "R", 1, true)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grabbed_torrents (id, hash, torrent_name, series_id, episode_numbers, state) \
             VALUES (900, 'routed', '[R] Routed', ?, '[9]', 'pending')",
        )
        .bind(first)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO grabbed_torrent_series (grab_id, series_id, file_indices, episode_numbers, matched_subtitle, episode_offset) \
             VALUES (900, ?, '[]', '[4]', '', 0)",
        )
        .bind(second)
        .execute(&db)
        .await
        .unwrap();

        sqlx::query("DELETE FROM schema_migrations WHERE id = 'grabbed_tags_with_no_grab_v1'")
            .execute(&db)
            .await
            .unwrap();
        repair_tags_with_no_grab(&db).await.unwrap();

        assert_eq!(tag_of(&db, second, 1).await, None);
        assert_eq!(
            history_of(&db, second, 1).await,
            vec![(pack.to_string(), "removed".to_string())]
        );
        let file = tag_of(&db, second, 2).await.unwrap();
        assert_eq!(
            (file.0.as_str(), file.3.as_str()),
            ("completed", "[W] Show 2nd Season - 02")
        );
        for (series, episode) in [(first, 1), (second, 3), (second, 4)] {
            assert_eq!(
                tag_of(&db, series, episode).await.unwrap().0,
                "grabbed",
                "series {series} episode {episode}"
            );
        }
    }

    /// A grab row for `series` with a hash and an episode list, and its
    /// id.
    async fn grab_with(
        db: &SqlitePool,
        series: i64,
        hash: &str,
        title: &str,
        episodes: &str,
        state: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
             VALUES (?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(series)
        .bind(hash)
        .bind(title)
        .bind(episodes)
        .bind(state)
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn route_to(db: &SqlitePool, grab: i64, series: i64, episodes: &str) {
        sqlx::query(
            "INSERT INTO grabbed_torrent_series \
                 (grab_id, series_id, file_indices, episode_numbers, matched_subtitle, episode_offset) \
             VALUES (?, ?, '[]', ?, '', 0)",
        )
        .bind(grab)
        .bind(series)
        .bind(episodes)
        .execute(db)
        .await
        .unwrap();
    }

    /// A pack grabbed for one series routes files to a second. However
    /// it ends, the rows it wrote for both end with it: a failed pack
    /// used to leave the second series' episodes `grabbed` for good.
    #[tokio::test]
    async fn a_grab_that_ends_ends_its_rows_for_every_series_it_fed() {
        let db = in_memory_pool().await;
        let first = seed_series(&db, 1, "Show").await;
        let second = seed_series(&db, 2, "Show II").await;
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        let pack = "[G] Show + Show II [BD]";
        for (end, ended_as, tag_after) in [
            (GrabEnd::Failed, "failed", Some("failed")),
            (GrabEnd::Removed, "removed", None),
        ] {
            let grab = grab_with(&db, first, "", pack, "[1]", "pending").await;
            route_to(&db, grab, first, "[1]").await;
            route_to(&db, grab, second, "[1]").await;
            for series in [first, second] {
                record_grab(&db, series, 1, &bd, pack, "G", 1, true)
                    .await
                    .unwrap();
            }

            end_rows_of_grab(&db, grab, first, pack, end).await.unwrap();

            for series in [first, second] {
                assert_eq!(
                    tag_of(&db, series, 1).await.map(|tag| tag.0).as_deref(),
                    tag_after,
                    "series {series}, {end:?}"
                );
                assert_eq!(
                    history_of(&db, series, 1).await.last().unwrap().1,
                    ended_as,
                    "series {series}, {end:?}"
                );
            }
            sqlx::query("DELETE FROM grabbed_torrents")
                .execute(&db)
                .await
                .unwrap();
        }
    }

    /// RSS takes a `v2` beside the `v1` that is still downloading. The
    /// episode has one tag row, the `v2`'s. When only the `v2` goes, the
    /// row goes with it, and the episode is still on its way: the `v1`
    /// holds it. Read off the tag row alone it was missing, and the
    /// next search took a third release.
    #[tokio::test]
    async fn an_episode_is_downloading_while_a_grab_under_way_holds_it() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let sibling = seed_series(&db, 2, "Show II").await;
        let web = quality(source::Source::Web, source::Resolution::R1080p);
        let (v1, v2) = ("[G] Show - 01 (1080p)", "[G] Show - 01v2 (1080p)");
        grab_with(&db, sid, "v1", v1, "[1]", "pending").await;
        let revision = grab_with(&db, sid, "v2", v2, "[1]", "pending").await;
        for title in [v1, v2] {
            record_grab(&db, sid, 1, &web, title, "G", 1, false)
                .await
                .unwrap();
        }

        // Only the `v2` left its client.
        sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE id = ?")
            .bind(revision)
            .execute(&db)
            .await
            .unwrap();
        end_rows_of_grab(&db, revision, sid, v2, GrabEnd::Removed)
            .await
            .unwrap();
        assert_eq!(tag_of(&db, sid, 1).await, None);

        assert_eq!(
            downloading_episodes(&db, sid).await,
            std::collections::HashSet::from([1]),
            "the v1 is still downloading"
        );

        // A pack's route counts for the series it routes to, a tag row
        // counts as before, and a grab that is over holds nothing.
        let pack = grab_with(&db, sid, "pack", "[G] Pack", "[]", "pending").await;
        route_to(&db, pack, sibling, "[3,4]").await;
        record_grab(&db, sibling, 7, &web, "[G] Other", "G", 1, false)
            .await
            .unwrap();
        grab_with(&db, sibling, "done", "[G] Done", "[9]", "imported").await;
        let all = downloading_by_series(&db, None).await.unwrap();
        assert_eq!(all[&sibling], std::collections::HashSet::from([3, 4, 7]));
        assert_eq!(all[&sid], std::collections::HashSet::from([1]));
    }

    /// The rows a grab wrote are undone in one step. Cut between the
    /// tag row and the history row (here by a failing statement; a stop
    /// of Ryokan does the same), the tag was gone and the history row
    /// said `grabbed` for good: whatever looks for a grab's leftovers
    /// starts from the tag. The one-time repair then recorded itself as
    /// done with that row still there.
    #[tokio::test]
    async fn a_grabs_rows_are_undone_whole_or_not_at_all() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let web = quality(source::Source::Web, source::Resolution::R1080p);
        let title = "[G] Show - 01";
        record_grab(&db, sid, 1, &web, title, "G", 1, false)
            .await
            .unwrap();
        sqlx::query("DELETE FROM schema_migrations WHERE id = 'grabbed_tags_with_no_grab_v1'")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER cut BEFORE UPDATE ON episode_grab_history \
             WHEN new.state = 'removed' BEGIN SELECT RAISE(ABORT, 'cut'); END",
        )
        .execute(&db)
        .await
        .unwrap();

        assert!(repair_tags_with_no_grab(&db).await.is_err());
        assert_eq!(
            tag_of(&db, sid, 1).await.unwrap().0,
            "grabbed",
            "the tag row went without its history row"
        );

        sqlx::query("DROP TRIGGER cut").execute(&db).await.unwrap();
        repair_tags_with_no_grab(&db).await.unwrap();
        assert_eq!(tag_of(&db, sid, 1).await, None);
        assert_eq!(
            history_of(&db, sid, 1).await,
            vec![(title.to_string(), "removed".to_string())]
        );
    }

    /// With post-processing off a finished download completes its
    /// episodes' rows by number. The row of a `v2` that is still
    /// downloading is that grab's until it ends, and stays `grabbed`
    /// when the `v1` finishes.
    #[tokio::test]
    async fn completing_an_episode_leaves_the_row_of_a_release_still_downloading() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let web = quality(source::Source::Web, source::Resolution::R1080p);
        let v2 = "[G] Show - 01v2 (1080p)";
        let revision = grab_with(&db, sid, "v2", v2, "[1]", "pending").await;
        record_grab(&db, sid, 1, &web, v2, "G", 1, false)
            .await
            .unwrap();

        // The `v1` finished.
        mark_completed(&db, sid, &[1]).await.unwrap();
        assert_eq!(tag_of(&db, sid, 1).await.unwrap().0, "grabbed");

        // The `v2` finished too.
        sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
            .bind(revision)
            .execute(&db)
            .await
            .unwrap();
        mark_completed(&db, sid, &[1]).await.unwrap();
        assert_eq!(tag_of(&db, sid, 1).await.unwrap().0, "completed");
    }
}
