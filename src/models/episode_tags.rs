use sqlx::{Row, SqlitePool};

use crate::models::grabbed_torrents;
use crate::services::auto_search::{MatchProvenance, history_summary};
use crate::services::source::{ClassificationResult, FellShort};

/// One row of the library-wide "needs review" list ([`get_needs_review`]).
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct NeedsReviewEntry {
    pub series_id: i64,
    pub series_anilist_id: i64,
    /// English title, falling back to romaji: the fallback when a
    /// language variant below is empty.
    pub series_title: String,
    /// Title variants for the language preference; empty when absent.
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
    /// BD and web variant flags, so the override dropdown pre-fills the
    /// specific variant (`bluray_remux`, `webrip`) rather than the plain
    /// source.
    pub is_remux: bool,
    pub is_bdmv: bool,
    /// `WEBDL` / `WEBRip`, or empty when unknown.
    pub web_kind: String,
    pub classification_confidence: f32,
    /// Serialized `Vec<SourceEvidence>` from classification time, shown
    /// as the reason for the flag. Empty for rows older than the column.
    pub classification_evidence: String,
}

/// Every episode flagged `needs_review` across the library, with its
/// series. Overridden rows are filtered too, defensively: an override
/// clears the flag, but an old row could have both.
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
    /// The library file name once imported; the release title until then.
    /// `release_title` keeps a pack's title even on per-episode rows.
    pub file_name: String,
    /// For a batch, the whole torrent's size on every episode row. For a
    /// single episode, refined to the imported file's size. Zero when
    /// never known.
    pub size_bytes: i64,
    /// Whether `size_bytes` is a pack total.
    pub is_batch: bool,
    pub grabbed_at: String,
    pub state: String,
    /// Info hash (or usenet job id) of the newest `grabbed_torrents` row
    /// with this series and release title; empty when unknown. Matched
    /// against the progress poll to show what the client is doing.
    pub grab_hash: String,
    /// The client-side path of this row's own torrent (matched as for
    /// `grab_hash`), empty until post-processing sees it complete.
    /// `file_name` is the library side.
    #[serde(default)]
    #[sqlx(default)]
    pub client_content_path: String,
    /// How the release title matched the series at grab time. Empty and 0
    /// for old rows and for paths without provenance (RSS, autobrr, the
    /// picker).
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
    /// A sentence built from the four match columns; empty for old rows.
    #[serde(default)]
    #[sqlx(default)]
    pub grab_match_summary: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
pub struct EpisodeQualityTag {
    pub episode_number: i32,
    pub quality_tag: String,
    pub release_title: String,
    pub release_group: String,
    pub state: String,
    /// "BluRay", "Web", "DVD", "HDTV", "TV", "Unknown", or empty for old
    /// rows.
    pub source: String,
    /// "1080p", "720p", ..., or empty.
    pub resolution: String,
    pub is_remux: bool,
    /// A raw BDMV / BD-Raw disc release. Exclusive with `is_remux` in the
    /// label.
    pub is_bdmv: bool,
    /// WEB-DL vs WEBRip when the name told; empty for bare WEB or non-web.
    pub web_kind: String,
    pub classification_confidence: f32,
    pub needs_review: bool,
    /// Pinned by the user; `update_classification` leaves it alone.
    pub manual_override: bool,
    /// Serialized `Vec<SourceEvidence>`. Empty for old and overridden rows.
    pub classification_evidence: String,
    /// When the full post-download classifier last ran on the file
    /// (`update_classification`, `record_file_on_disk`); NULL
    /// after a grab-time write. The library sweep skips an unknown-source
    /// row that has it, so an undecidable file isn't re-probed every pass.
    pub classification_attempted_at: Option<String>,
    /// Ryokan chose `release_title` itself
    /// (`grabbed_torrents::titles_picked_by_ryokan`). Not a column: the
    /// readers below fill it in.
    #[sqlx(skip)]
    pub picked_by_ryokan: bool,
    /// The episode's upgrades on the blocklist for having less resolution
    /// than they named (`grabbed_torrents::upgrades_that_fell_short`). Not a
    /// column either.
    #[sqlx(skip)]
    pub fell_short: Vec<FellShort>,
    /// Ryokan grabbed `release_title` for the series. Otherwise the title is
    /// the name of a file it found (the library sweep, Library Import),
    /// which mostly leaves out what a Custom Format reads, so the file has
    /// no score to beat.
    pub grabbed_release: bool,
}

/// [`EpisodeQualityTag::grabbed_release`] for a series id and a title, by
/// the grabs kept for it, its own or a pack's routed to it.
fn grabbed_release_sql(series_id: &str, title: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM grabbed_torrents g
                  WHERE g.torrent_name = {title}
                    AND (g.series_id = {series_id}
                         OR EXISTS (SELECT 1 FROM grabbed_torrent_series r
                                     WHERE r.grab_id = g.id AND r.series_id = {series_id})))"
    )
}

/// Whether Ryokan grabbed a release of this title for the series. `false`
/// for an empty title and on a failed read.
pub async fn is_grabbed_release(db: &SqlitePool, series_id: i64, title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    let sql = format!("SELECT {}", grabbed_release_sql("?1", "?2"));
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(series_id)
        .bind(title)
        .fetch_one(db)
        .await
        .unwrap_or(false)
}

/// Record a grab: a history row, and an upsert of the episode's tag row.
///
/// A row with `manual_override` keeps its tag columns; the history row is
/// written regardless.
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

/// [`record_grab`] plus the match provenance the search stamped on the
/// winning candidate. Without it the provenance columns stay empty.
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
    // A serialize failure only loses the evidence trail, not the row.
    let evidence_json = serde_json::to_string(&classification.evidence).unwrap_or_default();

    // `file_name` starts as the release title; the import replaces it.
    let is_batch_i: i64 = if is_batch { 1 } else { 0 };

    // One transaction: a history row with no tag row leaves the episode
    // looking ungrabbed, with no way to open its history.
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

    // The manual_override guard: a pinned row's tag is left as is.
    //
    // One tag row per episode has to say both what the file on disk is
    // and what is downloading. A grab over a `completed` row keeps that
    // row's columns in `displaced_tag`, and a grab that ends without
    // importing puts them back (`restore_displaced_tags`). A second grab
    // over a `grabbed` row leaves `displaced_tag` alone: it still
    // describes the file.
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
    let rows: Vec<EpisodeQualityTag> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT episode_number, quality_tag, release_title, release_group, state,
                source, resolution, is_remux,
                COALESCE(is_bdmv, 0) AS is_bdmv,
                COALESCE(web_kind, '') AS web_kind,
                classification_confidence, needs_review,
                COALESCE(manual_override, 0) AS manual_override,
                COALESCE(classification_evidence, '') AS classification_evidence,
                classification_attempted_at,
                {} AS grabbed_release
         FROM episode_quality_tags t WHERE series_id = ?",
        grabbed_release_sql("t.series_id", "t.release_title")
    )))
    .bind(series_id)
    .fetch_all(db)
    .await?;
    let picked = grabbed_torrents::titles_picked_by_ryokan(db, Some(series_id))
        .await
        .unwrap_or_default();
    let mut fell_short = grabbed_torrents::upgrades_that_fell_short(db, Some(series_id))
        .await
        .unwrap_or_default();

    Ok(rows
        .into_iter()
        .map(|mut t| {
            t.picked_by_ryokan = picked.contains(&(series_id, t.release_title.clone()));
            t.fell_short = fell_short
                .remove(&(series_id, t.episode_number))
                .unwrap_or_default();
            (t.episode_number, t)
        })
        .collect())
}

/// Every series' quality tags in one query, keyed by series id then
/// episode.
pub async fn get_for_all_series(
    db: &SqlitePool,
) -> Result<
    std::collections::HashMap<i64, std::collections::HashMap<i32, EpisodeQualityTag>>,
    sqlx::Error,
> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT series_id, episode_number, quality_tag, release_title, release_group, state,
                source, resolution, is_remux,
                COALESCE(is_bdmv, 0) AS is_bdmv,
                COALESCE(web_kind, '') AS web_kind,
                classification_confidence, needs_review,
                COALESCE(manual_override, 0) AS manual_override,
                COALESCE(classification_evidence, '') AS classification_evidence,
                classification_attempted_at,
                {} AS grabbed_release
         FROM episode_quality_tags t",
        grabbed_release_sql("t.series_id", "t.release_title")
    )))
    .fetch_all(db)
    .await?;
    let picked = grabbed_torrents::titles_picked_by_ryokan(db, None)
        .await
        .unwrap_or_default();
    let mut fell_short = grabbed_torrents::upgrades_that_fell_short(db, None)
        .await
        .unwrap_or_default();
    let mut out: std::collections::HashMap<i64, std::collections::HashMap<i32, EpisodeQualityTag>> =
        std::collections::HashMap::new();
    for row in rows {
        let series_id: i64 = row.try_get("series_id")?;
        let mut tag = <EpisodeQualityTag as sqlx::FromRow<_>>::from_row(&row)?;
        tag.picked_by_ryokan = picked.contains(&(series_id, tag.release_title.clone()));
        tag.fell_short = fell_short
            .remove(&(series_id, tag.episode_number))
            .unwrap_or_default();
        out.entry(series_id)
            .or_default()
            .insert(tag.episode_number, tag);
    }
    Ok(out)
}

/// The episodes of each series that are on their way: the tag row is
/// `grabbed`, or a pending grab holds it (its own episodes, and those a
/// pack's route names for a sibling series). One series, or every series
/// with `None`.
///
/// Automatic searches go by this, never by the tag row alone. An episode
/// can have two downloads (RSS takes a `v2` beside its `v1`); when the
/// one the row names ends, the row no longer shows the other, and a
/// search would take a third release.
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

/// Every `completed` or `grabbed` tag in the library, for the library
/// cards' progress bars. Failed tags leave an episode missing and are
/// left out.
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

/// An episode's grab history, newest first, unbounded (one episode's
/// grabs stay few).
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

/// Overwrite a tag row's classification columns (and `quality_tag`) with
/// the post-download verdict, and stamp `classification_attempted_at`.
/// Rows with `manual_override` are left alone: the user's tag wins.
///
/// `read_for` is the row as it stood when the file was picked to classify.
/// A probe can take a minute, and a grab or an import may have made the row
/// another release's since. Then nothing is written, and `false` comes
/// back.
pub async fn update_classification(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
    read_for: &EpisodeQualityTag,
) -> Result<bool, sqlx::Error> {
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

    let written = sqlx::query(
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
           AND COALESCE(manual_override, 0) = 0
           AND release_title = ? AND state = ?
           AND classification_attempted_at IS ?",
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
    .bind(&read_for.release_title)
    .bind(&read_for.state)
    .bind(&read_for.classification_attempted_at)
    .execute(db)
    .await?;

    Ok(written.rows_affected() > 0)
}

/// The verdict of a library file whose tag row is a download's: it goes
/// under the row, in `displaced_tag`, as the file the download would
/// replace. `false` when the row is no such download's.
pub async fn classify_file_under_download(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
    file_release: &str,
) -> Result<bool, sqlx::Error> {
    let written = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE episode_quality_tags SET
             displaced_tag = json_set(
                 COALESCE(displaced_tag,
                          json_object('release_title', ?3, 'release_group', '')),
                 '$.quality_tag', ?4, '$.source', ?5, '$.resolution', ?6,
                 '$.is_remux', ?7, '$.is_bdmv', ?8, '$.web_kind', ?9,
                 '$.classification_confidence', ?10, '$.needs_review', ?11,
                 '$.classification_evidence', ?12,
                 '$.classification_attempted_at', CURRENT_TIMESTAMP),
             updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ?1 AND episode_number = ?2 AND state = 'grabbed'
           AND COALESCE(manual_override, 0) = 0 AND {STILL_DOWNLOADING}"
    )))
    .bind(series_id)
    .bind(episode_number)
    .bind(file_release)
    .bind(classification.label())
    .bind(classification.source.as_str())
    .bind(classification.resolution.as_str())
    .bind(i64::from(classification.is_remux))
    .bind(i64::from(classification.is_bdmv))
    .bind(classification.web_kind.as_str())
    .bind(f64::from(classification.confidence))
    .bind(i64::from(classification.needs_review))
    .bind(serde_json::to_string(&classification.evidence).unwrap_or_default())
    .execute(db)
    .await?;
    Ok(written.rows_affected() > 0)
}

/// The tag row and the `completed` history row of a library file for an
/// episode that has no tag row. `false`, with nothing written, when a grab
/// or an import has made one since the file was picked to classify. A
/// history row that says the same already is not written twice.
///
/// For the library scan and Reclassify, which found the file there. The
/// history row says so (`written_by`): its release is only the likely one.
#[allow(clippy::too_many_arguments)]
pub async fn record_file_on_disk(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    classification: &ClassificationResult,
    release_title: &str,
    file_name: &str,
    size_bytes: i64,
    is_batch: bool,
) -> Result<bool, sqlx::Error> {
    let quality_tag = classification.label();
    let mut tx = db.begin().await?;
    let written = sqlx::query(
        "INSERT INTO episode_quality_tags (
             series_id, episode_number, quality_tag, release_title, release_group, state,
             source, resolution, is_remux, is_bdmv, web_kind,
             classification_confidence, needs_review, classification_evidence,
             classification_attempted_at)
         VALUES (?, ?, ?, ?, '', 'completed', ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(series_id, episode_number) DO NOTHING",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(&quality_tag)
    .bind(release_title)
    .bind(classification.source.as_str())
    .bind(classification.resolution.as_str())
    .bind(i64::from(classification.is_remux))
    .bind(i64::from(classification.is_bdmv))
    .bind(classification.web_kind.as_str())
    .bind(f64::from(classification.confidence))
    .bind(i64::from(classification.needs_review))
    .bind(serde_json::to_string(&classification.evidence).unwrap_or_default())
    .execute(&mut *tx)
    .await?;
    if written.rows_affected() == 0 {
        return Ok(false);
    }
    // Library Import wrote the row of a file matched by hand as it landed.
    // Another file of that name gets a row of its own, without the mark.
    let on_record = sqlx::query(
        "UPDATE episode_grab_history SET quality_tag = ?
         WHERE id = (SELECT id FROM episode_grab_history
                      WHERE series_id = ? AND episode_number = ? AND state = 'completed'
                        AND picked_by_hand = 1 AND release_title = ? AND file_name = ?
                        AND size_bytes = ?
                      ORDER BY id DESC LIMIT 1)",
    )
    .bind(&quality_tag)
    .bind(series_id)
    .bind(episode_number)
    .bind(release_title)
    .bind(file_name)
    .bind(size_bytes)
    .execute(&mut *tx)
    .await?;
    if on_record.rows_affected() > 0 {
        tx.commit().await?;
        return Ok(true);
    }
    sqlx::query(
        "INSERT INTO episode_grab_history (
             series_id, episode_number, quality_tag, release_title, release_group,
             file_name, size_bytes, is_batch, state, written_by)
         SELECT ?1, ?2, ?3, ?4, '', ?5, ?6, ?7, 'completed', 'scan'
          WHERE NOT EXISTS (SELECT 1 FROM episode_grab_history
                             WHERE series_id = ?1 AND episode_number = ?2
                               AND release_title = ?4 AND file_name = ?5
                               AND state = 'completed' AND picked_by_hand = 0)",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(&quality_tag)
    .bind(release_title)
    .bind(file_name)
    .bind(size_bytes)
    .bind(i64::from(is_batch))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// A release's file is back in the library from the recycle bin: its history
/// row is written again, `completed` and the newest. Every release of an
/// episode lands under one file name, so with none of their rows `completed`
/// the file would pass for the last one that went.
///
/// A pinned row the delete blanked is this release's again
/// ([`name_pinned_row`]). Nothing is written where the release has no row
/// naming the file (by stem: a script may have changed its container). A
/// file matched by hand stays so, and another of its name does not become it
/// ([`record_picked_by_hand`]).
///
/// The row keeps its `written_by`: a file that was only found in the library
/// is no import after a restore either. An old file can share the import's
/// stem or whole name, so the row with the very name goes first, then the one
/// with the file's size. The scan's row of a pack's file has that too, and an
/// import's has the pack's, which is no one file's of several.
pub async fn record_restored_file(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    release_title: &str,
    file_name: &str,
    size_bytes: i64,
) -> Result<(), sqlx::Error> {
    let stem = file_name
        .rfind('.')
        .map_or(file_name, |dot| &file_name[..=dot]);
    let mut tx = db.begin().await?;
    let written = sqlx::query(
        "INSERT INTO episode_grab_history (
             series_id, episode_number, quality_tag, release_title, release_group,
             file_name, size_bytes, is_batch, state, written_by,
             match_kind, match_phase, matched_alias, match_ratio, picked_by_hand)
         SELECT series_id, episode_number, quality_tag, release_title, release_group,
                ?4, CASE WHEN COALESCE(is_batch, 0) = 1 THEN size_bytes ELSE ?5 END,
                is_batch, 'completed', written_by,
                match_kind, match_phase, matched_alias, match_ratio,
                picked_by_hand = 1 AND size_bytes = ?5
           FROM episode_grab_history
          WHERE series_id = ?1 AND episode_number = ?2 AND release_title = ?3
            AND instr(file_name, ?6) = 1
          ORDER BY (picked_by_hand = 1 AND size_bytes = ?5) DESC, file_name = ?4 DESC,
                   (size_bytes = ?5) DESC, grabbed_at DESC, id DESC
          LIMIT 1",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(release_title)
    .bind(file_name)
    .bind(size_bytes)
    .bind(stem)
    .execute(&mut *tx)
    .await?;
    if written.rows_affected() > 0 {
        let blanked = sqlx::query(
            "UPDATE episode_quality_tags SET state = 'completed'
             WHERE series_id = ? AND episode_number = ?
               AND manual_override = 1 AND state = ''",
        )
        .bind(series_id)
        .bind(episode_number)
        .execute(&mut *tx)
        .await?;
        if blanked.rows_affected() > 0 {
            name_pinned_row(&mut *tx, series_id, episode_number, release_title).await?;
        }
    }
    tx.commit().await
}

/// Put on record that a person said which series a library file is, in
/// Library Import. Its name may be nothing the series goes by, and the row
/// the scan writes for a file says only that it was found.
///
/// The row that names the file for the episode gets the mark, or a new one
/// does. `quality_tag` is only a new row's. `size_bytes` is the file's on
/// disk: the mark is that file's alone (`ReleaseNames::picked_by_hand`).
pub async fn record_picked_by_hand(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    quality_tag: &str,
    release_title: &str,
    file_name: &str,
    size_bytes: i64,
) -> Result<(), sqlx::Error> {
    let marked = sqlx::query(
        "UPDATE episode_grab_history
            SET picked_by_hand = 1, written_by = 'import', size_bytes = ?
         WHERE series_id = ? AND episode_number = ? AND state = 'completed'
           AND release_title = ? AND file_name = ?",
    )
    .bind(size_bytes)
    .bind(series_id)
    .bind(episode_number)
    .bind(release_title)
    .bind(file_name)
    .execute(db)
    .await?;
    if marked.rows_affected() > 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO episode_grab_history (
             series_id, episode_number, quality_tag, release_title, release_group,
             file_name, size_bytes, is_batch, state, written_by, picked_by_hand)
         VALUES (?, ?, ?, ?, '', ?, ?, 0, 'completed', 'import', 1)",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(quality_tag)
    .bind(release_title)
    .bind(file_name)
    .bind(size_bytes)
    .execute(db)
    .await?;
    Ok(())
}

/// Pin a user's classification for an episode: upsert the row (inserted
/// for a file the classifier never saw) with `manual_override = 1` and
/// `needs_review` cleared.
///
/// An empty `source` removes the pin: the row goes back to what the title of
/// its own release says, else of the newest one that landed, or is deleted
/// when the history has neither, for the library scan to write again from
/// the file. A release that is only downloading is neither: its grab left
/// the pinned row alone, and the row is about the file on disk.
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
        // History rows carry no structured columns, so the classification
        // is re-read from the release title alone (no group, ffprobe or
        // folder layers). It sticks unless it comes out unknown:
        // `scan_library_for_unclassified` only retries unknown sources, and
        // only those it has not tried, so the stamp goes too.
        //
        // One transaction, taken for writing at once: an import that lands
        // between the read and the write would be written over.
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let existing: Option<(String, String)> = sqlx::query_as(
            "SELECT h.release_title, h.release_group
             FROM episode_quality_tags t
             JOIN episode_grab_history h
               ON h.series_id = t.series_id AND h.episode_number = t.episode_number
             WHERE t.series_id = ? AND t.episode_number = ?
               AND (h.state = 'completed'
                    OR (h.state = 'grabbed' AND h.release_title = t.release_title))
             ORDER BY h.release_title = t.release_title DESC, h.grabbed_at DESC, h.id DESC
             LIMIT 1",
        )
        .bind(series_id)
        .bind(episode_number)
        .fetch_optional(&mut *tx)
        .await?;

        match existing {
            None => {
                sqlx::query(
                    "DELETE FROM episode_quality_tags
                     WHERE series_id = ? AND episode_number = ?",
                )
                .bind(series_id)
                .bind(episode_number)
                .execute(&mut *tx)
                .await?;
            }
            Some((release_title, release_group)) => {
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
                         release_title = ?,
                         release_group = ?,
                         quality_tag = ?,
                         source = ?,
                         resolution = ?,
                         is_remux = ?,
                         is_bdmv = ?,
                         web_kind = ?,
                         classification_confidence = ?,
                         needs_review = ?,
                         classification_evidence = '',
                         classification_attempted_at = NULL,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE series_id = ? AND episode_number = ?",
                )
                .bind(&release_title)
                .bind(&release_group)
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
                .execute(&mut *tx)
                .await?;
            }
        }
        return tx.commit().await;
    }

    // Reuse `label()` so the manual and automatic labels can't drift.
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

    // The evidence trail is blanked: a stale one from an earlier
    // automatic classify would mislead.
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
    // The parsed enums' canonical strings, never the raw input.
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

/// Record the file an import landed for an episode: its release and its
/// classification.
///
/// The episode's one tag row can belong to another release when the file
/// lands:
///
/// * a grab still downloading (a `v2` beside its `v1`, which RSS takes on
///   purpose). The row stays that grab's, and the landed file goes under
///   it as what it displaced: restored if the grab ends without
///   importing, replaced if it lands.
/// * the file this one replaced, for a release from the file picker
///   (which leaves the row alone when it grabs). The row becomes the
///   landed file's, release and group included.
///
/// A pinned row keeps its classification and takes the landed file's
/// release ([`name_pinned_row`]).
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
        name_pinned_row(&mut *tx, series_id, episode_number, release_title).await?;
    }
    tx.commit().await
}

/// Name a pinned episode's row after the file that landed for it. The pin is
/// on the quality, which stays, and the row leaves `grabbed`. `false` when
/// the episode has no pinned row.
///
/// The group is dropped, unless the pin was set on this very release with no
/// file under it. The user chose the quality for the file that was there,
/// and `group_source_map::compute_suggestions` takes a pinned row's group
/// and source for their word on that group.
pub async fn name_pinned_row<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    series_id: i64,
    episode_number: i32,
    release_title: &str,
) -> Result<bool, sqlx::Error> {
    let named = sqlx::query(
        "UPDATE episode_quality_tags
         SET release_title = ?1,
             release_group = CASE WHEN release_title = ?1 AND displaced_tag IS NULL
                 THEN release_group ELSE '' END,
             state = CASE state WHEN 'grabbed' THEN 'completed' ELSE state END,
             displaced_tag = NULL, updated_at = CURRENT_TIMESTAMP
         WHERE series_id = ?2 AND episode_number = ?3
           AND COALESCE(manual_override, 0) = 1",
    )
    .bind(release_title)
    .bind(series_id)
    .bind(episode_number)
    .execute(db)
    .await?;
    Ok(named.rows_affected() > 0)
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
/// Matched by release, not newest grab: with two downloads of an episode,
/// the newest may not be the one that landed.
///
/// A grab that wrote no row (the file picker writes none for an episode
/// with a file on disk) gets one here, so the file's release is known. A
/// `completed` row is not written twice: the one the library scan wrote for
/// an older file of this name becomes the import's. A row whose group the grab
/// did not know (a pack's, for another series it also holds) gets it here.
pub async fn complete_grab_history(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    landed: &LandedFile<'_>,
) -> Result<(), sqlx::Error> {
    let completed = sqlx::query(
        "UPDATE episode_grab_history
         SET state = 'completed',
             written_by = 'import',
             file_name = ?,
             size_bytes = CASE WHEN COALESCE(is_batch, 0) = 1 THEN size_bytes ELSE ? END,
             release_group = CASE WHEN release_group = '' THEN ? ELSE release_group END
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
    .bind(landed.release_group)
    .bind(series_id)
    .bind(episode_number)
    .bind(landed.release_title)
    .execute(db)
    .await?
    .rows_affected();
    if completed > 0 {
        return Ok(());
    }
    let there = sqlx::query(
        "UPDATE episode_grab_history SET written_by = 'import'
         WHERE series_id = ? AND episode_number = ?
           AND release_title = ? AND file_name = ? AND state = 'completed'",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(landed.release_title)
    .bind(landed.file_name)
    .execute(db)
    .await?
    .rows_affected();
    if there > 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO episode_grab_history
             (series_id, episode_number, quality_tag, release_title, release_group,
              file_name, size_bytes, is_batch, state, written_by)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'completed', 'import')",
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

/// Mark the given episodes' `grabbed` tag rows `completed` after an
/// import, in one UPDATE.
///
/// `displaced_tag` is dropped: the file it described is the one this
/// import replaced. A row of another release still downloading is left
/// alone: it is that grab's until it ends ([`record_landed`]).
pub async fn mark_completed(
    db: &SqlitePool,
    series_id: i64,
    episode_numbers: &[i32],
) -> Result<(), sqlx::Error> {
    if episode_numbers.is_empty() {
        return Ok(());
    }
    // sqlx doesn't expand slices on SQLite: splice in one placeholder per
    // episode and bind each.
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

/// Mark the episode's newest `grabbed` history row `completed`, with the
/// library file name and (non-batch rows only: a batch row keeps the pack
/// total) the file's size.
///
/// Only for a caller that has just written that row itself (Library
/// Import). An import goes by its release ([`complete_grab_history`]).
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
             written_by = 'import',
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

/// Clear an episode's tag after its file is deleted. An unpinned row is
/// deleted. A pinned row keeps its classification but gets `state = ''`,
/// so the series page stops showing the gone file as downloaded.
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

/// Mark the episode's newest `completed` history row `replaced` when an
/// upgrade lands over it (a cancelled grab is `removed` instead). No-op
/// when there is none.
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

/// Mark the episode's newest `grabbed` or `completed` history row
/// `removed` (a removal can come before or after the import).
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
/// Pinned tag rows are kept, `state` included (unlike
/// [`clear_episode_tag`]): the torrent going away doesn't mean the file
/// left disk. The history rows become `removed` regardless.
pub async fn clear_tags_for_removal(
    db: &SqlitePool,
    series_id: i64,
    episode_numbers: &[i32],
) -> Result<(), sqlx::Error> {
    for &ep in episode_numbers {
        sqlx::query(
            "DELETE FROM episode_quality_tags
             WHERE series_id = ? AND episode_number = ?
               AND COALESCE(manual_override, 0) = 0",
        )
        .bind(series_id)
        .bind(ep)
        .execute(db)
        .await?;

        // `completed` too: the files are going, so no import stands.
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

/// Put back the tag rows this release's grab displaced (the columns kept
/// in `displaced_tag`), so the episode describes the file on disk again.
/// Every way a grab ends without importing calls this first; a row with
/// nothing kept is left for the caller to fail or delete. `episodes`
/// narrows it.
///
/// A row pinned since the grab keeps its classification. It gets the
/// file's release back too, or the file would pass for the release that
/// never landed, which is then refused as the one already there.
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
        "UPDATE episode_quality_tags SET
             release_title = json_extract(displaced_tag, '$.release_title'),
             release_group = json_extract(displaced_tag, '$.release_group'),
             state = 'completed', displaced_tag = NULL, updated_at = CURRENT_TIMESTAMP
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

/// [`restore_displaced_tags`] for one episode, with the grab's history left
/// as it is.
pub async fn give_back_displaced_tag(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
    episode_number: i32,
) -> Result<(), sqlx::Error> {
    let mut conn = db.acquire().await?;
    restore_displaced_tags(&mut conn, series_id, release_title, Some(&[episode_number])).await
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
/// client): undo what it wrote for the series, and nothing else. Its
/// `grabbed` tag rows go back to the file they displaced or are deleted;
/// its `grabbed` history rows become `removed`. `episodes` narrows it.
///
/// Rows are the grab's own when they carry its release title, as in
/// [`mark_grab_failed_for_release`]. Don't go by episode number
/// ([`clear_tags_for_removal`]): that also clears an earlier import's tag
/// and another download of the episode still under way.
///
/// A pinned row keeps its classification and loses only the `grabbed`
/// state, which nothing would ever move on again.
///
/// One transaction, like the failing writes below: a tag row gone with
/// its history row still `grabbed` is never found again, since every
/// search for a grab's leftovers starts from the tag.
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

/// End the rows a finished grab wrote and never filled, for every series
/// it fed: its own and each sibling a pack routes files to
/// (`grabbed_torrent_series`). Each `grabbed` row goes back to the file it
/// displaced; the rest fail or are undone, as the grab ended.
///
/// Every way a grab ends without importing all it claimed comes here, by way
/// of `services::grab_end`.
/// Ending only the grab's own series would leave siblings' episodes
/// `grabbed` with nothing behind them, and every search skips those.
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

/// The episode's file is gone while a grab for it is under way: forget
/// the displaced row so a failed grab doesn't bring a deleted file's tag
/// back. The `grabbed` row stays.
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

/// One history row as the library scan reads it. `file_name` holds the
/// release title until the import, so only a `completed` row names a
/// file that was on disk.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FileRecord {
    pub episode_number: i32,
    pub release_title: String,
    pub release_group: String,
    pub file_name: String,
    /// The file's size, or the whole download's for a batch.
    pub size_bytes: i64,
    pub is_batch: bool,
    pub state: String,
    /// `import` (Library Import too) for a file Ryokan placed, `scan` (or
    /// Reclassify) for one that was found there. Empty until a grab lands,
    /// and on every row older than the column, which can be either's.
    pub written_by: String,
    /// Library Import's row for a file whose series a person picked
    /// ([`record_picked_by_hand`]).
    pub picked_by_hand: bool,
}

/// The history rows of a series whose `file_name` contains `part`, newest
/// first. An empty `part` is in every one.
pub async fn file_records_naming(
    db: &SqlitePool,
    series_id: i64,
    part: &str,
) -> Result<Vec<FileRecord>, sqlx::Error> {
    sqlx::query_as(
        "SELECT episode_number, release_title, release_group, file_name, size_bytes, \
                COALESCE(is_batch, 0) AS is_batch, state, written_by, picked_by_hand \
         FROM episode_grab_history \
         WHERE series_id = ?1 AND (?2 = '' OR instr(file_name, ?2) > 0) \
         ORDER BY grabbed_at DESC, id DESC",
    )
    .bind(series_id)
    .bind(part)
    .fetch_all(db)
    .await
}

/// Every history row of a series by episode, newest first.
pub async fn file_records_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<std::collections::HashMap<i32, Vec<FileRecord>>, sqlx::Error> {
    let rows = file_records_naming(db, series_id, "").await?;
    let mut by_episode: std::collections::HashMap<i32, Vec<FileRecord>> = Default::default();
    for row in rows {
        by_episode.entry(row.episode_number).or_default().push(row);
    }
    Ok(by_episode)
}

/// Whether an episode's tag row is `completed` (a file that landed).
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

/// The series' episodes whose tag row is `completed`.
pub async fn completed_episodes(db: &SqlitePool, series_id: i64) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags \
         WHERE series_id = ? AND state = 'completed' AND episode_number > 0",
    )
    .bind(series_id)
    .fetch_all(db)
    .await
}

/// Whether any series has an episode whose file was seen in the library: a
/// `completed` tag row with a history row that names the file. A download
/// finished with post-processing off has only the first. True on a failed
/// read.
pub async fn any_library_file_on_record(db: &SqlitePool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS (SELECT 1 FROM episode_quality_tags t \
         JOIN episode_grab_history h \
           ON h.series_id = t.series_id AND h.episode_number = t.episode_number \
         WHERE t.state = 'completed' AND h.state = 'completed' AND h.file_name != '')",
    )
    .fetch_one(db)
    .await
    .map_or(true, |found| found != 0)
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

/// Mark a grab history entry failed, and the episode's tag with it when
/// that grab wrote it: a displaced file tag comes back, and a tag a later
/// grab wrote is left alone.
pub async fn mark_grab_failed(
    db: &SqlitePool,
    history_id: i64,
) -> Result<(i64, i32, String), sqlx::Error> {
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

    // Only the tag this grab wrote (by release title), never a later
    // grab's or a library file's.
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

/// [`mark_grab_failed_for_release`] for `episodes` only. A batch can
/// refuse one file while its others land in the same pass, and the
/// release-wide form would fail rows `mark_completed` (which promotes
/// only `grabbed`) is about to need.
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

/// Fail every `grabbed` history row this release wrote for the series
/// (auto-expand backfill included) and its matching tags. Keyed by
/// release title because callers hold the grab row, not history ids.
pub async fn mark_grab_failed_for_release(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
) -> Result<u64, sqlx::Error> {
    // `BEGIN IMMEDIATE`: the read comes before the writes, and a deferred
    // transaction that has read is refused the write lock at once if
    // another connection wrote meanwhile. Callers ignore the error, so
    // the rows would stay `grabbed`.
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
    // Only the tag rows this release wrote: failing a later grab's row
    // would leave its imported file tagged `failed` (`mark_completed`
    // promotes `grabbed` only). A row that displaced a file's tag gets
    // that tag back instead.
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
    /// is then dead only if the import left no file for the episode,
    /// which only the folder tells.
    pub behind_imported: bool,
    /// A grab of the row's release failed for the series.
    pub behind_failed: bool,
}

/// How long [`grabbed_rows_with_no_download`] leaves a freshly written
/// `grabbed` row alone. Some writers complete a `grabbed` row a statement
/// later, and a grab's tag rows can be a moment ahead of its routes.
pub const GRABBED_ROW_SETTLE_SECS: i64 = 600;

/// Every `grabbed` tag row with nothing `pending` that could still fill
/// it. One series, or the whole library with `None`.
///
/// A row is not listed while any pending grab
///
/// * carries its release title, for any series (a pack's routes are
///   written after its rows);
/// * is for its series and names its episode, or names none (a grab
///   joined under another title, a row written ahead of the client's
///   answer, a pack read by its files);
/// * routes files to its series.
///
/// So a row whose import is under way is never listed: that grab stays
/// `pending` until it has written its rows.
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

/// One-time repair (`schema_migrations` id `tags_of_ended_grabs_v1`) of
/// rows left wrong by grabs that ended before grab endings fixed their
/// tags. Three shapes:
///
/// * A `grabbed` history row whose grab is over (no `pending` or
///   `imported` grab of that release for the series, and one that
///   failed, was removed or was replaced). It becomes `failed` or
///   `removed`, as the grab did.
/// * A `grabbed` tag row in the same position, which every search
///   skipped as downloading. It becomes `failed`, or is deleted when the
///   grab was removed and no file is known for the episode.
/// * A `failed` tag row on an episode with a `completed` history row: a
///   failed upgrade's quality on the file still on disk, which read as
///   at the cutoff. The row is rebuilt from that history row
///   ([`restore_overwritten_file_tags`]). A pinned row keeps its
///   classification and gets the rest back.
pub async fn repair_tags_of_ended_grabs(db: &SqlitePool) -> Result<(), sqlx::Error> {
    use crate::models::group_source_map::{
        ensure_schema_migrations_table, mark_migration_applied, migration_already_applied,
    };
    const ID: &str = "tags_of_ended_grabs_v1";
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
    ];
    let mut tx = db.begin().await?;
    for sql in statements {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
    }
    restore_from_history(&mut tx).await?;
    mark_migration_applied(&mut tx, ID).await?;
    tx.commit().await
}

/// Give files their own tags back where a grab wrote over one and kept no
/// copy, as versions without `displaced_tag` did. A `failed` row on an
/// episode with a `completed` history row describes the release that never
/// landed, so it is put right now. A `grabbed` one gets the file's tag
/// kept in `displaced_tag`, so a grab that was under way when the version
/// changed ends like any other.
///
/// Every start, not once: the older version may have run in between. A row
/// that is right matches neither case.
pub async fn restore_overwritten_file_tags(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    restore_from_history(&mut tx).await?;
    tx.commit().await
}

/// What a library file is, from its history row: what its release title
/// says, and where that names no source, the group table's as the classify
/// sweep has it, or else the recorded label's. Left Unknown at a known
/// resolution, a WEB file would take any WEB release for an upgrade.
///
/// A `BD` only the label has is not believed. It was mostly a guess (an old
/// show's batch, a raw group once listed as BluRay), and a wrong one ends
/// the file's upgrades for good. Unless source and resolution are both
/// known neither is given, so that nothing is judged against the file
/// before the sweep has read it.
async fn quality_on_record(
    db: &mut sqlx::SqliteConnection,
    release_title: &str,
    label: &str,
) -> Result<ClassificationResult, sqlx::Error> {
    use crate::services::source::{Resolution, Source, WebKind};

    let mut class = crate::services::source::classify_release_sync(release_title, None);
    let recorded = ClassificationResult::from_label(label);
    if class.source == Source::Unknown {
        let group = crate::services::source_filename::classify_filename(release_title)
            .release_group
            .unwrap_or_default();
        let listed: Option<(String, String, f32)> = sqlx::query_as(
            "SELECT source, COALESCE(web_kind, ''), confidence
             FROM group_source_map WHERE group_name = ?",
        )
        .bind(group)
        .fetch_optional(&mut *db)
        .await?;
        if let Some((source, web_kind, confidence)) = listed {
            class.source = Source::from_str(&source);
            class.web_kind = WebKind::from_str(&web_kind);
            class.confidence = confidence;
        } else if recorded.source != Source::BluRay {
            class.source = recorded.source;
            class.web_kind = recorded.web_kind;
        }
    }
    if class.resolution == Resolution::Unknown {
        class.resolution = recorded.resolution;
    }
    if class.source == Source::Unknown || class.resolution == Resolution::Unknown {
        return Ok(ClassificationResult::unknown());
    }
    Ok(class)
}

async fn restore_from_history(db: &mut sqlx::SqliteConnection) -> Result<(), sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Overwritten {
        series_id: i64,
        episode_number: i32,
        state: String,
        release_title: String,
        file_quality_tag: String,
        file_release_title: String,
        file_release_group: String,
    }

    let rows: Vec<Overwritten> = sqlx::query_as(
        "SELECT t.series_id, t.episode_number, t.state, t.release_title,
                h.quality_tag AS file_quality_tag,
                h.release_title AS file_release_title,
                h.release_group AS file_release_group
         FROM episode_quality_tags t
         JOIN episode_grab_history h ON h.id = (
             SELECT id FROM episode_grab_history
             WHERE series_id = t.series_id AND episode_number = t.episode_number
               AND state = 'completed'
             ORDER BY grabbed_at DESC, id DESC LIMIT 1)
         WHERE t.state = 'failed' OR (t.state = 'grabbed' AND t.displaced_tag IS NULL)",
    )
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let class = quality_on_record(db, &row.file_release_title, &row.file_quality_tag).await?;
        let file_tag = serde_json::json!({
            "quality_tag": class.label(),
            "release_title": row.file_release_title,
            "release_group": row.file_release_group,
            "source": class.source.as_str(),
            "resolution": class.resolution.as_str(),
            "is_remux": i64::from(class.is_remux),
            "is_bdmv": i64::from(class.is_bdmv),
            "web_kind": class.web_kind.as_str(),
            "classification_confidence": class.confidence,
            "needs_review": 0,
            "classification_evidence": "",
            "classification_attempted_at": null,
        });
        // Then a failed row ends the way a failing grab ends one.
        sqlx::query(
            "UPDATE episode_quality_tags SET displaced_tag = ?, state = 'grabbed'
             WHERE series_id = ? AND episode_number = ?",
        )
        .bind(file_tag.to_string())
        .bind(row.series_id)
        .bind(row.episode_number)
        .execute(&mut *db)
        .await?;
        if row.state == "failed" {
            let episode = [row.episode_number];
            restore_displaced_tags(db, row.series_id, &row.release_title, Some(&episode)).await?;
        }
    }
    Ok(())
}

/// One-time repair (`schema_migrations` id `grabbed_tags_with_no_grab_v1`)
/// of `grabbed` tag rows with no grab behind them, which every search
/// skips. They are cleared as a cancelled grab's are.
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

    /// A tag says Ryokan picked its release only when every imported grab of
    /// that title was automatic.
    #[tokio::test]
    async fn a_tag_knows_whether_ryokan_picked_its_release() {
        let db = crate::test_support::in_memory_pool().await;
        let id = seed_series(&db).await;
        let web = crate::services::source::classify_release_sync("[G] Show - 01 (1080p)", None);
        for (ep, title) in [
            (1, "ours"),
            (2, "theirs"),
            (3, "both"),
            (4, "coming"),
            (5, ""),
        ] {
            record_grab(&db, id, ep, &web, title, "G", 13, false)
                .await
                .unwrap();
        }
        for (hash, title, automatic, state) in [
            ("a1", "ours", 1, "imported"),
            ("a2", "theirs", 0, "imported"),
            ("a3", "both", 1, "imported"),
            ("a4", "both", 0, "imported"),
            ("a5", "coming", 1, "pending"),
        ] {
            sqlx::query(
                "INSERT INTO grabbed_torrents (hash, torrent_name, series_id, automatic, state) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(hash)
            .bind(title)
            .bind(id)
            .bind(automatic)
            .bind(state)
            .execute(&db)
            .await
            .unwrap();
        }
        let one = get_for_series(&db, id).await.unwrap();
        let all = get_for_all_series(&db).await.unwrap();
        for tags in [&one, &all[&id]] {
            let picked: Vec<bool> = (1..=5).map(|ep| tags[&ep].picked_by_ryokan).collect();
            assert_eq!(picked, [true, false, false, false, false]);
        }
    }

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

    /// A `completed` row flips too, and only the newest one.
    #[tokio::test]
    async fn mark_grab_history_removed_flips_latest_completed_row() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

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

    /// An in-flight grab reads back as `grabbed`: the series page's poll
    /// shows an empty state as Missing mid-download.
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

    #[tokio::test]
    async fn clear_tags_for_removal_flips_completed_history_to_removed() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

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

    /// Blocklisting a release must not destroy a pinned classification.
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

    /// Deleting a file must not destroy a pinned classification.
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

    /// A pinned row survives its file's deletion, but `state` clears so
    /// the episode stops showing as downloaded.
    #[tokio::test]
    async fn clear_episode_tag_resets_state_on_pinned_row() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        let cls = synthetic_classification(Source::Web, Resolution::R1080p);
        record_grab(
            &db,
            sid,
            1,
            &cls,
            "[Group] Test - 01 (1080p).mkv",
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

        let before = get_for_series(&db, sid).await.expect("get");
        assert!(before[&1].manual_override);
        assert_eq!(before[&1].state, "completed");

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

    /// Clearing a pin with no live grab deletes the row.
    #[tokio::test]
    async fn clear_manual_override_without_grab_deletes_row() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

        set_manual_override(&db, sid, 1, "", "", false, false, "")
            .await
            .expect("clear manual override");

        let tags = get_for_series(&db, sid).await.expect("get for series");
        assert!(
            !tags.contains_key(&1),
            "row should have been deleted when no live grab exists"
        );
    }

    /// Clearing a pin with a live grab reverts to that grab's
    /// classification, not the pinned values.
    #[tokio::test]
    async fn clear_manual_override_with_grab_reverts_to_classification() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let sid = seed_series(&db).await;

        let web_cls = synthetic_classification(Source::Web, Resolution::R1080p);
        record_grab(
            &db,
            sid,
            1,
            &web_cls,
            "[Group] Test - 01 (1080p) [abcd].mkv",
            "SubsPlease",
            1_000_000,
            false,
        )
        .await
        .expect("record grab");

        set_manual_override(&db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .expect("set manual override");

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

    /// A later grab leaves a pinned row's classification alone.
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
            "[Group] Test - 01 (720p).mkv",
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

    /// The wire key is `client_content_path` (never the old
    /// `qbit_content_path`): the episode modal reads it, and a rename
    /// would hide the output path silently.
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

    /// `episode_grab_history` has no `updated_at` column; setting it fails
    /// the UPDATE, and callers ignore the error.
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
            "[Group] Grisaia",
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

    /// A failed upgrade must not leave the file tagged with the quality
    /// of the release that never landed (at the cutoff, never upgraded
    /// again).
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

    /// (quality, state, release, group) of a tag row.
    async fn named(db: &SqlitePool, sid: i64, ep: i32) -> (String, String, String, String) {
        sqlx::query_as(
            "SELECT quality_tag, state, release_title, release_group FROM episode_quality_tags \
             WHERE series_id = ? AND episode_number = ?",
        )
        .bind(sid)
        .bind(ep)
        .fetch_one(db)
        .await
        .unwrap()
    }

    fn row(quality: &str, state: &str, release: &str, group: &str) -> [String; 4] {
        [quality, state, release, group].map(str::to_string)
    }

    /// An episode pinned while its upgrade downloads: however the upgrade
    /// ends without importing, the row names the release the file on disk
    /// came from, under the user's quality.
    #[tokio::test]
    async fn an_ended_upgrade_gives_a_pinned_row_its_files_release_back() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let upgrade = "[B] Show - 1080p";
        let mut history = Vec::new();
        for ep in 1..=4 {
            history.push(file_then_upgrade(&db, sid, ep).await);
            set_manual_override(&db, sid, ep, "Web", "480p", false, false, "")
                .await
                .unwrap();
        }

        mark_grab_failed(&db, history[0]).await.unwrap();
        mark_grab_failed_for_episodes(&db, sid, upgrade, &[2])
            .await
            .unwrap();
        clear_grab_rows_for_removal(&db, sid, upgrade, Some(&[3]))
            .await
            .unwrap();
        mark_grab_failed_for_release(&db, sid, upgrade)
            .await
            .unwrap();

        for ep in 1..=4 {
            assert_eq!(
                <[String; 4]>::from(named(&db, sid, ep).await),
                row("WEB-480p", "completed", "[W] Show - 720p", "W"),
                "episode {ep}"
            );
        }
    }

    /// What lands for a pinned episode gives the row its release and
    /// leaves the quality, which is no word on the new group: a `v1` whose
    /// `v2` the row was already about, a release picked by hand over the
    /// pinned file, and the next file of an episode whose pinned one was
    /// deleted.
    #[tokio::test]
    async fn a_file_landing_for_a_pinned_episode_gives_the_row_its_release() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let web = quality(source::Source::Web, source::Resolution::R1080p);
        let pin = |ep| {
            let db = db.clone();
            async move {
                set_manual_override(&db, sid, ep, "Web", "480p", false, false, "")
                    .await
                    .unwrap();
            }
        };
        let (v1, v2, picked) = ("[A] Show - 01", "[B] Show - 01v2", "[C] Show - 02");
        for (title, group) in [(v1, "A"), (v2, "B")] {
            record_grab(&db, sid, 1, &web, title, group, 1, false)
                .await
                .unwrap();
            grab_row(&db, sid, title, "pending").await;
        }
        pin(1).await;
        for ep in [2, 3] {
            record_grab(&db, sid, ep, &web, "[W] Show - 720p", "W", 1, false)
                .await
                .unwrap();
            mark_completed(&db, sid, &[ep]).await.unwrap();
            pin(ep).await;
        }
        clear_episode_tag(&db, sid, 3).await.unwrap();

        for (ep, title, group) in [(1, v1, "A"), (2, picked, "C"), (3, picked, "C")] {
            record_landed(&db, sid, ep, &web, title, group)
                .await
                .unwrap();
        }

        for (ep, expected) in [
            (1, row("WEB-480p", "completed", v1, "")),
            (2, row("WEB-480p", "completed", picked, "")),
            (3, row("WEB-480p", "", picked, "")),
        ] {
            assert_eq!(
                <[String; 4]>::from(named(&db, sid, ep).await),
                expected,
                "episode {ep}"
            );
        }
    }

    /// Suggested mappings takes a pin for the user's word on a group. A pin
    /// set for the file that was there says nothing of the group whose
    /// release replaced it, or is about to.
    #[tokio::test]
    async fn a_pin_is_no_word_on_the_group_that_lands_after_it() {
        use crate::models::group_source_map::compute_suggestions;
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let web = quality(source::Source::Web, source::Resolution::R1080p);
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        let grab = |ep, class: &ClassificationResult, group: &'static str| {
            let (db, class) = (db.clone(), class.clone());
            async move {
                let title = format!("[{group}] Show");
                record_grab(&db, sid, ep, &class, &title, group, 1, true)
                    .await
                    .unwrap();
            }
        };
        let pin = |ep| {
            let db = db.clone();
            async move {
                set_manual_override(&db, sid, ep, "Web", "1080p", false, false, "")
                    .await
                    .unwrap();
            }
        };
        let land = |ep, group: &'static str| {
            let (db, bd) = (db.clone(), bd.clone());
            async move {
                record_landed(&db, sid, ep, &bd, &format!("[{group}] Show"), group)
                    .await
                    .unwrap();
            }
        };
        // Two episodes each: a file pinned and left alone, one pinned and
        // then replaced by hand, one pinned while its upgrade downloads,
        // and a first download pinned before it lands.
        for ep in 1..=6 {
            grab(ep, &web, if ep <= 2 { "Kept" } else { "Old" }).await;
            mark_completed(&db, sid, &[ep]).await.unwrap();
        }
        for ep in [5, 6] {
            grab(ep, &bd, "Upgrade").await;
        }
        for ep in [7, 8] {
            grab(ep, &bd, "First").await;
        }
        for ep in 1..=8 {
            pin(ep).await;
        }
        for ep in [3, 4] {
            grab(ep, &bd, "Picked").await;
            land(ep, "Picked").await;
        }
        let suggested = || async {
            let mut all: Vec<(String, &str, i64)> = compute_suggestions(&db, 2)
                .await
                .unwrap()
                .into_iter()
                .map(|s| (s.group_name, s.source.as_str(), s.episode_count))
                .collect();
            all.sort();
            all
        };
        let right = vec![
            ("First".to_string(), "Web", 2),
            ("Kept".to_string(), "Web", 2),
        ];
        assert_eq!(suggested().await, right, "while the upgrade downloads");

        for (ep, group) in [(5, "Upgrade"), (6, "Upgrade"), (7, "First"), (8, "First")] {
            land(ep, group).await;
        }
        assert_eq!(suggested().await, right, "once everything landed");
    }

    /// Unpinning an episode reads the release its row names. Another one
    /// that is only downloading is not what the file is, and is not left on
    /// it when the download goes away.
    #[tokio::test]
    async fn unpinning_reads_no_release_that_is_only_downloading() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let file = "[W] Show - 01 (720p WEB-DL)";
        let (upgrade, picked) = ("[B] Show - 01 (BD 1080p)", "[P] Show - 01 (480p DVD)");
        let grab = |ep, title: &'static str, group: &'static str| {
            let db = db.clone();
            async move {
                let class = source::classify_release_sync(title, None);
                record_grab(&db, sid, ep, &class, title, group, 1, false)
                    .await
                    .unwrap();
            }
        };
        for ep in [1, 2, 4, 5] {
            grab(ep, file, "W").await;
            mark_completed(&db, sid, &[ep]).await.unwrap();
            // 2 finished with post-processing off, which leaves the history
            // row as the grab wrote it.
            if ep != 2 {
                mark_grab_history_completed(&db, sid, ep, "Show - S01E01.mkv", 1)
                    .await
                    .unwrap();
            }
        }
        // 4 is pinned while its upgrade downloads. 5's row still names a
        // refused upgrade, as an older version left it.
        grab(4, upgrade, "B").await;
        grab(5, upgrade, "B").await;
        mark_grab_failed_for_episodes(&db, sid, upgrade, &[5])
            .await
            .unwrap();
        sqlx::query("UPDATE episode_quality_tags SET release_title = ? WHERE episode_number = 5")
            .bind(upgrade)
            .execute(&db)
            .await
            .unwrap();
        // What came before the pin is older than the next grab.
        sqlx::query("UPDATE episode_grab_history SET grabbed_at = datetime('now', '-1 day')")
            .execute(&db)
            .await
            .unwrap();
        // 3 has a file Ryokan had no record of when it was pinned.
        for ep in 1..=5 {
            set_manual_override(&db, sid, ep, "Web", "1080p", false, false, "")
                .await
                .unwrap();
            grab(ep, picked, "P").await;
        }

        for ep in 1..=5 {
            set_manual_override(&db, sid, ep, "", "", false, false, "")
                .await
                .unwrap();
        }

        let web = web_file(file);
        let downloading = Some((
            "grabbed".to_string(),
            "BluRay".to_string(),
            "1080p".to_string(),
            upgrade.to_string(),
        ));
        for (ep, expected) in [
            (1, web.clone()),
            (2, web.clone()),
            (3, None),
            (4, downloading),
            (5, web.clone()),
        ] {
            assert_eq!(tag_of(&db, sid, ep).await, expected, "episode {ep}");
        }

        for title in [picked, upgrade] {
            clear_grab_rows_for_removal(&db, sid, title, None)
                .await
                .unwrap();
        }
        for ep in [1, 2, 4, 5] {
            assert_eq!(tag_of(&db, sid, ep).await, web, "episode {ep}, canceled");
        }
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

    /// Old databases hold a failed upgrade's quality on the file still
    /// on disk, and `grabbed` rows of packs cancelled or blocklisted from
    /// one of their episodes.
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

        // The file's own release again, of the quality on record for it.
        let rebuilt = web_file("[W] Show - 720p");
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
        assert_eq!(after_the_repair[0], (1, "WEB-720p".to_string()));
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

    /// Upgrades that a version without `displaced_tag` sent, still
    /// downloading when this one starts, or failed while the older version
    /// ran again. The file gets its own tag back however and whenever the
    /// grab ends.
    #[tokio::test]
    async fn a_grab_from_before_the_kept_tag_gives_the_file_its_tag_back() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let upgrade = "[B] Show - 1080p";
        for ep in 1..=5 {
            file_then_upgrade(&db, sid, ep).await;
        }
        // 4 was pinned since; 5 failed under the older version.
        sqlx::query(
            "UPDATE episode_quality_tags SET displaced_tag = NULL,
                 manual_override = episode_number = 4,
                 state = CASE episode_number WHEN 5 THEN 'failed' ELSE state END",
        )
        .execute(&db)
        .await
        .unwrap();
        // 6: a first download, with no file under it.
        let bd = quality(source::Source::BluRay, source::Resolution::R1080p);
        record_grab(&db, sid, 6, &bd, upgrade, "B", 2, false)
            .await
            .unwrap();
        grab_row(&db, sid, upgrade, "pending").await;

        // The one-time repairs are in the ledger already.
        crate::models::migrate(&db).await.unwrap();

        // What is downloading still says so.
        for ep in [1, 2, 3, 4, 6] {
            let tag = tag_of(&db, sid, ep).await.unwrap();
            assert_eq!((tag.0.as_str(), tag.3.as_str()), ("grabbed", upgrade));
        }
        let file = web_file("[W] Show - 720p");
        assert_eq!(tag_of(&db, sid, 5).await, file);

        // One imports; one is cancelled; the rest fail.
        record_landed(&db, sid, 1, &bd, upgrade, "B").await.unwrap();
        clear_grab_rows_for_removal(&db, sid, upgrade, Some(&[2]))
            .await
            .unwrap();
        let grab: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap();
        end_rows_of_grab(&db, grab, sid, upgrade, GrabEnd::Failed)
            .await
            .unwrap();
        crate::models::migrate(&db).await.unwrap();

        let landed = tag_of(&db, sid, 1).await.unwrap();
        assert_eq!(
            (landed.0.as_str(), landed.3.as_str()),
            ("completed", upgrade)
        );
        assert_eq!(tag_of(&db, sid, 2).await, file);
        assert_eq!(tag_of(&db, sid, 3).await, file);
        let pinned = tag_of(&db, sid, 4).await.unwrap();
        assert_eq!(
            (pinned.0.as_str(), pinned.1.as_str(), pinned.2.as_str()),
            ("completed", "BluRay", "1080p"),
            "the user's pin stays"
        );
        assert_eq!(pinned.3, file.as_ref().unwrap().3, "on the file's release");
        assert_eq!(tag_of(&db, sid, 6).await.unwrap().0, "failed");
    }

    /// A title that names no source is no unknown file: with its WEB lost,
    /// any WEB release would pass for an upgrade of it.
    #[tokio::test]
    async fn a_file_that_gets_its_tag_back_keeps_its_source() {
        use crate::services::auto_search::resolve_existing_classification;
        use crate::services::source::{Resolution, Source, WebKind, is_valid_upgrade};
        const SUBS: &str = "[SubsPlease] Show Title - 01 (1080p) [A6802FB7].mkv";
        const RAWS: &str = "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv";
        const PLAIN: &str = "[W] Show Title - 01 [1080p].mkv";
        const EMBER: &str = "[EMBER] Show Title - 01 [1080p].mkv";
        let web = Some((Source::Web, "1080p"));
        let cases = [
            // The group table's, whatever was recorded.
            (SUBS, "WEB-1080p", web),
            (SUBS, "1080p", web),
            (RAWS, "BD-1080p", web),
            // A group the table does not have: what was recorded.
            (PLAIN, "WEB-1080p", web),
            // The table's kind of WEB, and the label's.
            (EMBER, "WEB-1080p", web),
            (PLAIN, "WEBRip-1080p", web),
            (PLAIN, "DVD-1080p", Some((Source::Dvd, "1080p"))),
            ("Show Title - S01E01.mkv", "WEB-1080p", web),
            // The title first.
            (
                "[W] Show Title - 01 [BDRip][1080p].mkv",
                "WEB-1080p",
                Some((Source::BluRay, "1080p")),
            ),
            // Nothing sure: left to the sweep, and no upgrade until then.
            (PLAIN, "BD-1080p", None),
            (PLAIN, "1080p", None),
            ("Show Title - S01E01.mkv", "Unknown", None),
        ];
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        for (ep, (title, label, _)) in (1..).zip(cases) {
            sqlx::query(
                "INSERT INTO episode_grab_history
                     (series_id, episode_number, quality_tag, release_title, file_name, state)
                 VALUES (?, ?, ?, ?, 'file.mkv', 'completed')",
            )
            .bind(sid)
            .bind(ep)
            .bind(label)
            .bind(title)
            .execute(&db)
            .await
            .unwrap();
            let bd = quality(Source::BluRay, Resolution::R1080p);
            record_grab(&db, sid, ep, &bd, "[B] Show - 1080p", "B", 2, false)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE episode_quality_tags SET state = 'failed'")
            .execute(&db)
            .await
            .unwrap();
        crate::models::migrate(&db).await.unwrap();

        let tags = get_for_series(&db, sid).await.unwrap();
        for (ep, (title, label, expected)) in (1..).zip(cases) {
            let tag = &tags[&ep];
            let case = format!("{title} recorded as {label}: {tag:?}");
            assert_eq!(
                (tag.state.as_str(), tag.release_title.as_str()),
                ("completed", title)
            );
            let (source, resolution) = match expected {
                Some((source, resolution)) => (source.as_str(), resolution),
                None => ("Unknown", "Unknown"),
            };
            assert_eq!(
                (tag.source.as_str(), tag.resolution.as_str()),
                (source, resolution),
                "{case}"
            );
            assert_eq!(tag.classification_attempted_at, None, "{case}");
            let file = crate::services::media::EpisodeFile {
                filename: "file.mkv".into(),
                episode_number: ep,
                episode_last: ep,
                season_number: Some(1),
                quality: String::new(),
                size_bytes: 1,
                size_display: String::new(),
                modified_secs: None,
                is_special: false,
            };
            let on_disk = resolve_existing_classification(&file, Some(tag));
            let another_web = quality(Source::Web, Resolution::R1080p);
            let unclassified =
                on_disk.source == Source::Unknown && on_disk.resolution == Resolution::Unknown;
            assert_eq!(unclassified, expected.is_none(), "{case}");
            assert!(
                unclassified
                    || on_disk.source == Source::Dvd
                    || !is_valid_upgrade(&on_disk, &another_web),
                "{case}"
            );
        }
        for ep in [5, 6] {
            assert_eq!(tags[&ep].web_kind, WebKind::WebRip.as_str(), "{ep}");
        }
    }

    /// A row knows whether its title is a release Ryokan grabbed for the
    /// series, itself or through a pack routed to it, or a file's name.
    #[tokio::test]
    async fn a_row_tells_a_grabbed_release_from_a_files_name() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 1, "Show").await;
        let sequel = seed_series(&db, 2, "Show 2nd Season").await;
        let web = quality(source::Source::Web, source::Resolution::R1080p);
        let titles = ["[G] Show - 01", "[P] Show S1+S2", "Show - S01E03.mkv"];
        for series in [sid, sequel] {
            for (ep, title) in (1..).zip(titles) {
                assert!(
                    record_file_on_disk(&db, series, ep, &web, title, "file.mkv", 1, false)
                        .await
                        .unwrap()
                );
            }
        }
        grab_row(&db, sid, titles[0], "imported").await;
        // The torrent has left the client: still the file's release.
        grab_row(&db, sid, titles[1], "removed").await;
        sqlx::query(
            "INSERT INTO grabbed_torrent_series (grab_id, series_id)
             SELECT id, ? FROM grabbed_torrents WHERE torrent_name = ?",
        )
        .bind(sequel)
        .bind(titles[1])
        .execute(&db)
        .await
        .unwrap();

        let all = get_for_all_series(&db).await.unwrap();
        for (series, expected) in [(sid, [true, true, false]), (sequel, [false, true, false])] {
            let one = get_for_series(&db, series).await.unwrap();
            for ((ep, title), grabbed) in (1..).zip(titles).zip(expected) {
                assert_eq!(one[&ep].grabbed_release, grabbed, "{series} {title}");
                assert_eq!(all[&series][&ep].grabbed_release, grabbed);
                assert_eq!(is_grabbed_release(&db, series, title).await, grabbed);
            }
        }
        assert!(!is_grabbed_release(&db, sid, "").await);
    }

    /// A pack downloading for one series left another series' episodes
    /// `grabbed` with no grab behind them.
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
    /// it ends, the rows it wrote for both end with it.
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

    /// RSS takes a `v2` beside a `v1` still downloading, and the one tag
    /// row is the `v2`'s. When only the `v2` goes, the row goes with it,
    /// but the `v1` still holds the episode.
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

    /// A grab's rows are undone in one transaction. Cut between the tag
    /// row and the history row (here by a failing statement), the history
    /// row would stay `grabbed` for good, since every search for a grab's
    /// leftovers starts from the tag.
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

    /// With post-processing off, a finished download completes rows by
    /// episode number. A `v2` still downloading keeps its `grabbed` row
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

    /// The library scan files an old `.mp4` under the release that left the
    /// `.mkv` beside it.
    #[tokio::test]
    async fn a_restored_file_keeps_who_wrote_its_history_row() {
        const RELEASE: &str = "[Group] Show - 12 (WEB 1080p)";
        let db = in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 1, "Show").await;
        let unknown = ClassificationResult::unknown();
        record_file_on_disk(&db, id, 12, &unknown, RELEASE, "S01E12.mp4", 1, false)
            .await
            .unwrap();
        let landed = LandedFile {
            release_title: RELEASE,
            release_group: "Group",
            quality_tag: "WEB-1080p",
            file_name: "S01E12.mkv",
            size_bytes: 1,
            is_batch: false,
        };
        complete_grab_history(&db, id, 12, &landed).await.unwrap();
        for (file, written_by) in [
            ("S01E12.mp4", "scan"),
            ("S01E12.mkv", "import"),
            ("S01E12.avi", "import"),
        ] {
            sqlx::query("UPDATE episode_grab_history SET state = 'removed'")
                .execute(&db)
                .await
                .unwrap();
            record_restored_file(&db, id, 12, RELEASE, file, 1)
                .await
                .unwrap();
            let on_disk: Vec<(String, String)> = sqlx::query_as(
                "SELECT file_name, written_by FROM episode_grab_history WHERE state = 'completed'",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            assert_eq!(on_disk, [(file.to_string(), written_by.to_string())]);
        }
    }

    /// Two files of one name, one matched by hand in Library Import and one
    /// the library scan found. The size says which of them is back.
    #[tokio::test]
    async fn a_restored_file_takes_no_mark_of_another_of_its_name() {
        const RELEASE: &str = "Show - 05.mkv";
        const NAME: &str = "S01E05.mkv";
        for is_batch in [false, true] {
            let db = in_memory_pool().await;
            let id = crate::test_support::seed_series(&db, 1, "Show").await;
            record_picked_by_hand(&db, id, 5, "", RELEASE, NAME, 700)
                .await
                .unwrap();
            let unknown = ClassificationResult::unknown();
            record_file_on_disk(&db, id, 5, &unknown, RELEASE, NAME, 500, is_batch)
                .await
                .unwrap();
            sqlx::query("UPDATE episode_grab_history SET is_batch = ?")
                .bind(is_batch)
                .execute(&db)
                .await
                .unwrap();
            for (size, marks) in [
                (700, ("import", true)),
                (500, ("scan", false)),
                (700, ("import", true)),
            ] {
                sqlx::query("UPDATE episode_grab_history SET state = 'removed'")
                    .execute(&db)
                    .await
                    .unwrap();
                record_restored_file(&db, id, 5, RELEASE, NAME, size)
                    .await
                    .unwrap();
                let on_disk: Vec<(i64, String, bool)> = sqlx::query_as(
                    "SELECT size_bytes, written_by, picked_by_hand
                       FROM episode_grab_history WHERE state = 'completed'",
                )
                .fetch_all(&db)
                .await
                .unwrap();
                let marks = (size, marks.0.to_string(), marks.1);
                assert_eq!(on_disk, [marks], "is_batch: {is_batch}");
            }
        }
    }
}
