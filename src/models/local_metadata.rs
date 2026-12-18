use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use sqlx::{Row, SqlitePool};

use crate::services::anilist::{AnimeDetail, RelatedEntry};

#[derive(Debug, Clone)]
pub struct CachedEpisodeMetadata {
    pub episode_number: i32,
    pub title: String,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub aired: String,
    pub source: String,
}

fn relation_is_cacheable(rel: &RelatedEntry) -> bool {
    matches!(rel.media_type.as_str(), "ANIME" | "MUSIC")
}

pub fn normalize_relation_type(rel_type: &str) -> &str {
    match rel_type {
        // MAL/Jikan uses PARENT_STORY for entries that are effectively the franchise
        // parent. Normalizing this lets us dedupe it against incoming SIDE_STORY/PARENT
        // edges instead of rendering the same title twice under slightly different labels.
        "PARENT_STORY" => "PARENT",
        other => other,
    }
}

pub fn reverse_relation_type(rel_type: &str) -> Option<&'static str> {
    match normalize_relation_type(rel_type) {
        "PREQUEL" => Some("SEQUEL"),
        "SEQUEL" => Some("PREQUEL"),
        "SIDE_STORY" => Some("PARENT"),
        "PARENT" => Some("SIDE_STORY"),
        "CHARACTER" => Some("CHARACTER"),
        "SPIN_OFF" => Some("PARENT"),
        // MAL/Jikan "Summary" / "Full Story" links are often one-way editorial
        // pointers rather than true bidirectional graph edges. Reversing them makes
        // recap/compilation entries leak onto pages where MAL does not show them.
        "SUMMARY" => None,
        "FULL_STORY" => None,
        _ => None,
    }
}

/// Which anime a relation names, for de-duplicating a relation list.
/// The AniList id when there is one; the MAL id only for an entry
/// without (a MAL-sourced relation, `provider_id = -mal_id`). Keying on
/// the MAL id first made two AniList entries that share one (#292:
/// Steel Ball Run's 1st STAGE and 2nd - 3rd STAGE, MAL 61469) one
/// entry, so each dropped the other as a link to itself.
pub(crate) fn relation_identity_key(provider_id: i64, mal_id: Option<i64>) -> String {
    if provider_id > 0 {
        format!("al:{provider_id}")
    } else if let Some(mal_id) = mal_id.filter(|m| *m > 0) {
        format!("mal:{mal_id}")
    } else {
        format!("provider:{provider_id}")
    }
}

/// Whether two relation endpoints are the same anime, across providers:
/// two AniList ids decide alone, and a MAL-sourced entry is the AniList
/// entry carrying its MAL id. Used for "is this the page's own series"
/// checks, where a MAL-sourced relation pointing back at an AniList page
/// must still count (the Monogatari self-card).
pub(crate) fn same_relation_entry(a: (i64, Option<i64>), b: (i64, Option<i64>)) -> bool {
    if a.0 > 0 && b.0 > 0 {
        return a.0 == b.0;
    }
    match (a.1.filter(|m| *m > 0), b.1.filter(|m| *m > 0)) {
        (Some(x), Some(y)) => x == y,
        _ => a.0 == b.0,
    }
}

fn relation_dedupe_key(rel: &RelatedEntry) -> (String, String) {
    (
        relation_identity_key(rel.id, rel.id_mal),
        normalize_relation_type(&rel.relation_type).to_string(),
    )
}

async fn replace_relations_table(
    db: &SqlitePool,
    table: &str,
    key_col: &str,
    owner_id: i64,
    owner_detail: Option<&AnimeDetail>,
    relations: &[RelatedEntry],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let delete_sql = format!("DELETE FROM {table} WHERE {key_col} = ?");
    sqlx::query(sqlx::AssertSqlSafe(delete_sql))
        .bind(owner_id)
        .execute(&mut *tx)
        .await?;

    let insert_sql = format!(
        "INSERT INTO {table} ({key_col}, related_provider_id, related_mal_id, title_romaji, title_english, title_native, cover_url, format, status, episodes, relation_type, season_year, media_type) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT({key_col}, related_provider_id, relation_type) DO UPDATE SET related_mal_id=excluded.related_mal_id, title_romaji=excluded.title_romaji, title_english=excluded.title_english, title_native=excluded.title_native, cover_url=excluded.cover_url, format=excluded.format, status=excluded.status, episodes=excluded.episodes, season_year=excluded.season_year, media_type=excluded.media_type, cached_at=CURRENT_TIMESTAMP"
    );
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for rel in relations.iter().filter(|r| relation_is_cacheable(r)) {
        // Skip self-references.
        if rel.id == owner_id {
            continue;
        }
        if owner_detail.is_some_and(|o| same_relation_entry((rel.id, rel.id_mal), (o.id, o.id_mal)))
        {
            continue;
        }
        let key = relation_dedupe_key(rel);
        if !seen.insert(key) {
            continue;
        }
        sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
            .bind(owner_id)
            .bind(rel.id)
            .bind(rel.id_mal)
            .bind(&rel.title_romaji)
            .bind(&rel.title_english)
            .bind(&rel.title_native)
            .bind(&rel.cover_url)
            .bind(&rel.format)
            .bind(&rel.status)
            .bind(rel.episodes)
            .bind(normalize_relation_type(&rel.relation_type))
            .bind(rel.season_year)
            .bind(&rel.media_type)
            .execute(&mut *tx)
            .await?;
    }

    if table == "provider_relations_cache"
        && let Some(owner) = owner_detail
    {
        for rel in relations.iter().filter(|r| relation_is_cacheable(r)) {
            let Some(reverse_type) = reverse_relation_type(&rel.relation_type) else {
                continue;
            };
            // Skip self-references — the owner shouldn't point back to itself.
            if rel.id == owner_id {
                continue;
            }
            // Also skip the owner reached through the other provider.
            if same_relation_entry((rel.id, rel.id_mal), (owner.id, owner.id_mal)) {
                continue;
            }
            sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
                .bind(rel.id)
                .bind(owner.id)
                .bind(owner.id_mal)
                .bind(&owner.title_romaji)
                .bind(&owner.title_english)
                .bind(&owner.title_native)
                .bind(&owner.cover_url)
                .bind(&owner.format)
                .bind(&owner.status)
                .bind(owner.episodes)
                .bind(reverse_type)
                .bind(owner.season_year)
                .bind("ANIME")
                .execute(&mut *tx)
                .await?;
        }
    }

    tx.commit().await?;
    Ok(())
}

async fn get_relations_table(
    db: &SqlitePool,
    table: &str,
    key_col: &str,
    owner_id: i64,
) -> Result<Vec<RelatedEntry>, sqlx::Error> {
    let sql = format!(
        "SELECT related_provider_id, related_mal_id, title_romaji, title_english, title_native, cover_url, format, status, episodes, relation_type, season_year, media_type FROM {table} WHERE {key_col} = ? ORDER BY relation_type, related_provider_id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().map(row_to_related).collect())
}

pub async fn get_incoming_relations_for_provider(
    db: &SqlitePool,
    provider_id: i64,
    mal_id: Option<i64>,
) -> Result<Vec<RelatedEntry>, sqlx::Error> {
    // When provider_id is negative (MAL-sourced, id = -mal_id), the related_provider_id
    // column stores the negated MAL ID and related_mal_id stores the positive MAL ID.
    // We match on both but must deduplicate since both can match the same row. The MAL id
    // matches only across providers (one side MAL-sourced): an AniList row pointing at
    // another AniList entry of the same MAL id is about that sibling (#292).
    // Important: for incoming relations, provider_relations_cache rows describe the *target*
    // in their title/cover columns because those columns are copied from the related entry at
    // insert time. Using those columns here makes the source relation card render as the current
    // series, which is exactly the self-card bug seen on Monogatari pages. Always hydrate the
    // source card from provider_metadata_cache instead.
    let rows = sqlx::query(
        r#"
        SELECT pr.provider_id AS source_provider_id,
               CASE
                   WHEN pm.mal_id IS NOT NULL THEN pm.mal_id
                   WHEN pr.provider_id < 0 THEN -pr.provider_id
                   ELSE NULL
               END AS source_mal_id,
               COALESCE(json_extract(pm.detail_json, '$.title_romaji'), '') AS title_romaji,
               COALESCE(json_extract(pm.detail_json, '$.title_english'), '') AS title_english,
               COALESCE(json_extract(pm.detail_json, '$.title_native'), '') AS title_native,
               COALESCE(json_extract(pm.detail_json, '$.cover_url'), '') AS cover_url,
               COALESCE(json_extract(pm.detail_json, '$.format'), '') AS format,
               COALESCE(json_extract(pm.detail_json, '$.status'), '') AS status,
               json_extract(pm.detail_json, '$.episodes') AS episodes,
               pr.relation_type AS relation_type,
               json_extract(pm.detail_json, '$.season_year') AS season_year,
               'ANIME' AS media_type
        FROM provider_relations_cache pr
        LEFT JOIN provider_metadata_cache pm ON pm.provider_id = pr.provider_id
        WHERE pr.related_provider_id = ?
           OR (? IS NOT NULL AND pr.related_mal_id = ?
               AND (pr.related_provider_id <= 0 OR ? <= 0))
        GROUP BY pr.provider_id, pr.relation_type
        ORDER BY pr.relation_type, pr.provider_id
        "#,
    )
    .bind(provider_id)
    .bind(mal_id)
    .bind(mal_id)
    .bind(provider_id)
    .fetch_all(db)
    .await?;

    let mut seen: HashSet<(String, String)> = HashSet::new();
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let rel_type: String = row.get("relation_type");
            let reverse = reverse_relation_type(&rel_type)?;
            let source_id: i64 = row.get("source_provider_id");
            let source_mal: Option<i64> = row.get::<Option<i64>, _>("source_mal_id");
            let key = (
                relation_identity_key(source_id, source_mal),
                reverse.to_string(),
            );
            if !seen.insert(key) {
                return None;
            }
            Some(RelatedEntry {
                id: source_id,
                id_mal: source_mal,
                title_romaji: row.get("title_romaji"),
                title_english: row.get("title_english"),
                title_native: row.get("title_native"),
                cover_url: row.get("cover_url"),
                format: row.get("format"),
                status: row.get("status"),
                status_display: row.get::<String, _>("status").replace('_', " "),
                episodes: row.get::<Option<i32>, _>("episodes"),
                relation_type: reverse.to_string(),
                season_year: row.get::<Option<i32>, _>("season_year"),
                media_type: row.get("media_type"),
            })
        })
        .collect())
}

fn row_to_related(row: sqlx::sqlite::SqliteRow) -> RelatedEntry {
    RelatedEntry {
        id: row.get("related_provider_id"),
        id_mal: row.get::<Option<i64>, _>("related_mal_id"),
        title_romaji: row.get("title_romaji"),
        title_english: row.get("title_english"),
        title_native: row.get("title_native"),
        cover_url: row.get("cover_url"),
        format: row.get("format"),
        status: row.get("status"),
        status_display: row.get::<String, _>("status").replace('_', " "),
        episodes: row.get::<Option<i32>, _>("episodes"),
        relation_type: row.get("relation_type"),
        season_year: row.get::<Option<i32>, _>("season_year"),
        media_type: row.get("media_type"),
    }
}

pub async fn replace_relations_for_series(
    db: &SqlitePool,
    series_id: i64,
    detail: &AnimeDetail,
) -> Result<(), sqlx::Error> {
    replace_relations_table(
        db,
        "series_relations_cache",
        "series_id",
        series_id,
        Some(detail),
        &detail.relations,
    )
    .await
}

pub async fn replace_relations_for_provider(
    db: &SqlitePool,
    provider_id: i64,
    detail: &AnimeDetail,
) -> Result<(), sqlx::Error> {
    replace_relations_table(
        db,
        "provider_relations_cache",
        "provider_id",
        provider_id,
        Some(detail),
        &detail.relations,
    )
    .await
}

pub async fn get_relations_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<RelatedEntry>, sqlx::Error> {
    get_relations_table(db, "series_relations_cache", "series_id", series_id).await
}

pub async fn get_relations_for_provider(
    db: &SqlitePool,
    provider_id: i64,
) -> Result<Vec<RelatedEntry>, sqlx::Error> {
    get_relations_table(db, "provider_relations_cache", "provider_id", provider_id).await
}

/// #30 — Walk the PREQUEL chain backwards from `root_provider_id` and
/// collect the titles of every ancestor along the way. Used to build
/// franchise-root Nyaa queries so absolute-numbered releases surface
/// (e.g. `[SubsPlease] Jujutsu Kaisen - 56` for a JJK S3 E9 target —
/// the S3 AL entry's own titles carry the "Shimetsu Kaiyuu / Culling
/// Game Part 1" subtitle, which no SubsPlease release uses).
///
/// Returns up to a small set of unique titles. Same walk rules as
/// [`compute_cumulative_prior_episodes`]: TV-format only, pick the
/// larger episode-count branch, cycle-guarded. Titles come from
/// `provider_metadata_cache.detail_json` so they match what
/// `collect_aliases` would produce for that entry if it were fetched
/// directly.
pub async fn resolve_franchise_aliases(db: &SqlitePool, root_provider_id: i64) -> Vec<String> {
    const MAX_DEPTH: usize = 20;

    if root_provider_id == 0 {
        return Vec::new();
    }

    let mut out: Vec<String> = Vec::new();
    let mut current = root_provider_id;
    let mut visited: HashSet<i64> = HashSet::new();
    visited.insert(current);

    for _ in 0..MAX_DEPTH {
        let row = sqlx::query(
            "SELECT pr.related_provider_id, \
                    COALESCE(json_extract(pm.detail_json, '$.title_romaji'), '') AS title_romaji, \
                    COALESCE(json_extract(pm.detail_json, '$.title_english'), '') AS title_english, \
                    COALESCE(json_extract(pm.detail_json, '$.title_native'), '') AS title_native \
             FROM provider_relations_cache pr \
             LEFT JOIN provider_metadata_cache pm ON pm.provider_id = pr.related_provider_id \
             WHERE pr.provider_id = ? AND pr.relation_type = 'PREQUEL' AND pr.format = 'TV' \
             ORDER BY COALESCE(pr.episodes, 0) DESC \
             LIMIT 1",
        )
        .bind(current)
        .fetch_optional(db)
        .await
        .ok()
        .flatten();

        let Some(row) = row else { break };
        let prev_id: i64 = row.get("related_provider_id");
        if !visited.insert(prev_id) {
            break;
        }
        for col in ["title_romaji", "title_english", "title_native"] {
            let t: String = row.try_get(col).unwrap_or_default();
            if !t.trim().is_empty() {
                out.push(t);
            }
        }
        current = prev_id;
    }

    // Lowercase-dedupe preserving first occurrence.
    let mut seen: HashSet<String> = HashSet::new();
    out.into_iter()
        .filter(|t| seen.insert(t.to_lowercase()))
        .collect()
}

/// #30 — Walk the PREQUEL chain backwards from `root_provider_id` through
/// `provider_relations_cache` and return the cumulative episode count.
///
/// Used to accept absolute-numbered Nyaa releases against a relative-numbered
/// AL cour target. `[SubsPlease] Jujutsu Kaisen - 56` is JJK S3 E9 because
/// S1 (24 episodes) + S2 (23 episodes) = 47, and 47 + 9 = 56. The cumulative
/// offset for S3 is therefore 47. First-season entries and entries whose
/// relation cache is empty return `0`.
///
/// Why this is a pure cache read:
/// - `metadata_sync::hydrate_relation_tree` already BFS-walks the whole
///   franchise graph and writes both forward and reverse edges to
///   `provider_relations_cache`.
/// - We never fetch AL here — this function is called on the
///   refresh/add-series hot path and must not fan out to the network.
///
/// Format filter:
/// - TV-only. SubsPlease-style absolute numbering is a TV release
///   convention; movies and specials are not part of the cour count
///   (`Jujutsu Kaisen 0` does not bump S3's absolute offset from 47 to
///   48). ONA is deliberately excluded for the same reason — most
///   ONAs are one-off series not folded into a TV franchise's
///   cumulative count.
///
/// Branching:
/// - When an entry has multiple TV PREQUELs (rare, but shows with both
///   a main prequel and a prequel side-story do exist), pick the one
///   with the largest episode count. Main shows always outlast
///   side-stories in episode count, so this picks the canonical chain
///   without extra metadata.
///
/// Air order:
/// - AniList's PREQUEL is story order. Nekomonogatari (Kuro) aired in
///   2012 and is the listed prequel of Bakemonogatari (2009), which
///   gave Bakemonogatari an offset of 4: `- 05` to `- 15` read as its
///   episodes 1 to 11, and its own packs failed the import. A prequel
///   whose first year is after the entry's is passed over (the next
///   longest that is not takes its place). Years only, and only when
///   both are known: two cours of one year count as before.
///
/// Cycle guard:
/// - Small cap on walk depth (20 hops) and a `visited` set. Relation
///   graphs have no legitimate reason to cycle, but a bad cache row
///   could in principle form a loop.
pub async fn compute_cumulative_prior_episodes(db: &SqlitePool, root_provider_id: i64) -> i32 {
    const MAX_DEPTH: usize = 20;

    if root_provider_id == 0 {
        return 0;
    }

    let mut offset: i32 = 0;
    let mut current = root_provider_id;
    let mut current_year = entry_start_year(db, root_provider_id).await;
    let mut visited: HashSet<i64> = HashSet::new();
    visited.insert(current);

    for _ in 0..MAX_DEPTH {
        let rows: Vec<(i64, Option<i32>, Option<i32>)> = sqlx::query_as(
            "SELECT related_provider_id, episodes, season_year \
             FROM provider_relations_cache \
             WHERE provider_id = ? AND relation_type = 'PREQUEL' AND format = 'TV' \
             ORDER BY COALESCE(episodes, 0) DESC",
        )
        .bind(current)
        .fetch_all(db)
        .await
        .unwrap_or_default();

        let Some((prev_id, prev_episodes, prev_year)) = rows
            .into_iter()
            .find(|(_, _, year)| !aired_later(*year, current_year))
        else {
            break;
        };

        if !visited.insert(prev_id) {
            break;
        }
        offset = offset.saturating_add(prev_episodes.unwrap_or(0).max(0));
        current = prev_id;
        current_year = match prev_year {
            Some(year) => Some(year),
            None => entry_start_year(db, prev_id).await,
        };
    }

    offset
}

/// Whether the cached relations give the entry a PREQUEL of any format
/// (a film, an OVA) that did not air after it. A failed read answers
/// yes: "nothing comes before it" has to be known.
pub async fn has_earlier_entry(db: &SqlitePool, provider_id: i64) -> bool {
    let prequels: Result<Vec<Option<i32>>, sqlx::Error> = sqlx::query_scalar(
        "SELECT season_year FROM provider_relations_cache \
         WHERE provider_id = ? AND relation_type = 'PREQUEL'",
    )
    .bind(provider_id)
    .fetch_all(db)
    .await;
    let Ok(prequels) = prequels else {
        return true;
    };
    if prequels.is_empty() {
        return false;
    }
    let own_year = entry_start_year(db, provider_id).await;
    prequels.iter().any(|year| !aired_later(*year, own_year))
}

/// True when a relative that started in `relative_year` aired after an
/// entry that started in `entry_year`. False when either is unknown.
pub fn aired_later(relative_year: Option<i32>, entry_year: Option<i32>) -> bool {
    matches!((relative_year, entry_year), (Some(relative), Some(entry)) if relative > entry)
}

/// The year an entry started airing: its cached detail's, else the
/// library row's.
async fn entry_start_year(db: &SqlitePool, provider_id: i64) -> Option<i32> {
    let cached: Option<i32> = sqlx::query_scalar(
        "SELECT json_extract(detail_json, '$.season_year') FROM provider_metadata_cache \
         WHERE provider_id = ?",
    )
    .bind(provider_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten();
    if cached.is_some() {
        return cached;
    }
    sqlx::query_scalar("SELECT season_year FROM series WHERE anilist_id = ?")
        .bind(provider_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .flatten()
}

/// #303 — The episodes of the entries AniList split out of the same MAL
/// entry before `anilist_id`: walk its PREQUEL edges, any format, while
/// the prequel carries `mal_id`, and sum their counts. Steel Ball Run
/// 2nd - 3rd STAGE (210482) shares MAL 61469 with its prequel 1st STAGE
/// (190327, one episode), so this is 1; Stone Ocean, a different MAL
/// entry, ends the walk.
///
/// `None` when the entry has no such prequel (the first part of a split,
/// every ordinary entry, a MAL-fallback row whose negative id has no
/// AniList relations), and when a prequel's count is unknown: a guessed
/// offset would misnumber every release. A pure cache read, like the TV
/// walk; same hop cap and cycle guard.
pub async fn split_prior_episodes(
    db: &SqlitePool,
    anilist_id: i64,
    mal_id: Option<i64>,
) -> Option<i32> {
    const MAX_DEPTH: usize = 20;
    let mal_id = mal_id.filter(|m| *m > 0)?;
    if anilist_id <= 0 {
        return None;
    }
    let mut offset: i32 = 0;
    let mut current = anilist_id;
    let mut visited: HashSet<i64> = HashSet::from([current]);
    let mut found = false;
    for _ in 0..MAX_DEPTH {
        let row = sqlx::query(
            "SELECT pr.related_provider_id, \
                    COALESCE(pr.episodes, json_extract(pm.detail_json, '$.episodes')) AS episodes \
             FROM provider_relations_cache pr \
             LEFT JOIN provider_metadata_cache pm ON pm.provider_id = pr.related_provider_id \
             WHERE pr.provider_id = ? AND pr.relation_type = 'PREQUEL' \
               AND pr.related_mal_id = ? AND pr.related_provider_id > 0 \
             ORDER BY COALESCE(pr.episodes, 0) DESC \
             LIMIT 1",
        )
        .bind(current)
        .bind(mal_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten();
        let Some(row) = row else { break };
        let prev_id: i64 = row.get("related_provider_id");
        if !visited.insert(prev_id) {
            break;
        }
        let episodes: Option<i64> = row.try_get("episodes").ok().flatten();
        let episodes = crate::services::anilist::plausible_episode_count(episodes?)?;
        offset = offset.saturating_add(episodes);
        found = true;
        current = prev_id;
    }
    found.then_some(offset)
}

async fn replace_episode_table(
    db: &SqlitePool,
    table: &str,
    key_col: &str,
    owner_id: i64,
    episodes: &[CachedEpisodeMetadata],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let delete_sql = format!("DELETE FROM {table} WHERE {key_col} = ?");
    sqlx::query(sqlx::AssertSqlSafe(delete_sql))
        .bind(owner_id)
        .execute(&mut *tx)
        .await?;
    let insert_sql = format!(
        "INSERT INTO {table} ({key_col}, episode_number, title, title_romaji, title_english, title_native, aired, source, cached_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)"
    );
    for ep in episodes {
        sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
            .bind(owner_id)
            .bind(ep.episode_number)
            .bind(&ep.title)
            .bind(&ep.title_romaji)
            .bind(&ep.title_english)
            .bind(&ep.title_native)
            .bind(&ep.aired)
            .bind(&ep.source)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn get_episode_table(
    db: &SqlitePool,
    table: &str,
    key_col: &str,
    owner_id: i64,
) -> Result<HashMap<i32, CachedEpisodeMetadata>, sqlx::Error> {
    let sql = format!(
        "SELECT episode_number, title, title_romaji, title_english, title_native, aired, source FROM {table} WHERE {key_col} = ? ORDER BY episode_number ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .fetch_all(db)
        .await?;
    let mut out = HashMap::new();
    for row in rows {
        let ep = CachedEpisodeMetadata {
            episode_number: row.get("episode_number"),
            title: row.get("title"),
            title_romaji: row.get("title_romaji"),
            title_english: row.get("title_english"),
            title_native: row.get("title_native"),
            aired: row.get("aired"),
            source: row.get("source"),
        };
        out.insert(ep.episode_number, ep);
    }
    Ok(out)
}

/// `get_episode_table` as one row: the list built by SQLite as a JSON
/// array, with each localized title that equals `title` sent as `null`.
/// For One Piece that is one value instead of 1,180 rows of seven
/// columns, each copied on the worker thread and looked up by name.
async fn get_episode_table_compact(
    db: &SqlitePool,
    table: &str,
    key_col: &str,
    owner_id: i64,
) -> Result<HashMap<i32, CachedEpisodeMetadata>, sqlx::Error> {
    type CompactRow = (
        i32,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
    );
    // No ORDER BY: the rows go into a map, and a sorted subquery made
    // SQLite copy every column of every row first.
    let sql = format!(
        "SELECT json_group_array(json_array(episode_number, title, NULLIF(title_romaji, title), \
         NULLIF(title_english, title), NULLIF(title_native, title), aired, source)) \
         FROM {table} WHERE {key_col} = ?"
    );
    let json: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .fetch_one(db)
        .await?;
    let rows: Vec<CompactRow> =
        serde_json::from_str(&json).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    let mut out = HashMap::with_capacity(rows.len());
    for (episode_number, title, romaji, english, native, aired, source) in rows {
        let ep = CachedEpisodeMetadata {
            episode_number,
            title_romaji: romaji.unwrap_or_else(|| title.clone()),
            title_english: english.unwrap_or_else(|| title.clone()),
            title_native: native.unwrap_or_else(|| title.clone()),
            title,
            aired,
            source,
        };
        out.insert(episode_number, ep);
    }
    Ok(out)
}

pub async fn replace_episode_metadata(
    db: &SqlitePool,
    series_id: i64,
    episodes: &[CachedEpisodeMetadata],
) -> Result<(), sqlx::Error> {
    replace_episode_table(
        db,
        "series_episode_metadata",
        "series_id",
        series_id,
        episodes,
    )
    .await
}

pub async fn replace_episode_metadata_for_provider(
    db: &SqlitePool,
    provider_id: i64,
    episodes: &[CachedEpisodeMetadata],
) -> Result<(), sqlx::Error> {
    replace_episode_table(
        db,
        "provider_episode_metadata",
        "provider_id",
        provider_id,
        episodes,
    )
    .await
}

pub async fn get_episode_map_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<HashMap<i32, CachedEpisodeMetadata>, sqlx::Error> {
    get_episode_table(db, "series_episode_metadata", "series_id", series_id).await
}

pub async fn get_episode_map_for_provider(
    db: &SqlitePool,
    provider_id: i64,
) -> Result<HashMap<i32, CachedEpisodeMetadata>, sqlx::Error> {
    get_episode_table(db, "provider_episode_metadata", "provider_id", provider_id).await
}

/// `get_episode_map_for_series` read as one statement, for the series
/// page's episode list. Same map, same values.
pub async fn get_episode_map_compact_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<HashMap<i32, CachedEpisodeMetadata>, sqlx::Error> {
    get_episode_table_compact(db, "series_episode_metadata", "series_id", series_id).await
}

/// `get_episode_map_for_provider` read as one statement.
pub async fn get_episode_map_compact_for_provider(
    db: &SqlitePool,
    provider_id: i64,
) -> Result<HashMap<i32, CachedEpisodeMetadata>, sqlx::Error> {
    get_episode_table_compact(db, "provider_episode_metadata", "provider_id", provider_id).await
}

/// How far each series has aired: the highest episode known to have
/// aired, from the cached air dates and the airing schedule together.
/// This and `aired_state` are the one answer to "has this episode
/// aired": the library cards' completeness bars, the Wanted page, the
/// searches, monitoring and the series page all read it (the last two
/// through `aired_through`), so an episode is never missing on one page
/// and unaired on another.
/// Notes on the dated half (`DATED_AIRED`):
/// - `episode_number >= 1` skips the negative-cache sentinel row
///   (episode 0) the Jikan/Kitsu fallback writes.
/// - `length(aired) >= 10` skips the unknown markers ('' and '-').
/// - The substr comparison is lexicographic, which is chronological
///   for ISO dates; `date('now')` renders as `YYYY-MM-DD` in UTC.
/// - It is the highest dated episode, not a count of them: a list with
///   one undated row in the middle is still aired through its last
///   dated one.
/// - A slot in the schedule is an exact time and a provider's date is a
///   day in Japan, so the slot wins: an episode at or past the first
///   slot still ahead has not aired, whatever its date says.
/// - A series is in the map only when something counts for it. A 0 is
///   a count too: its first slot is still ahead, or its cached entry
///   names episode 1 as the next. A series that is not in the map has
///   nothing to go by ([`Aired::Unknown`]).
pub async fn aired_episode_counts(db: &SqlitePool) -> Result<HashMap<i64, i64>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, i64)>(sqlx::AssertSqlSafe(format!(
        "SELECT series_id, MAX(n) FROM (
             {before_next}
             UNION ALL
             SELECT m.series_id AS series_id, MAX(m.episode_number) AS n
             FROM series_episode_metadata m
             WHERE {DATED_AIRED}
             GROUP BY m.series_id
             UNION ALL
             SELECT series_id, {SCHEDULE_BOUND} AS n FROM episode_airings
             GROUP BY series_id
         ) GROUP BY series_id",
        before_next = *BEFORE_NEXT,
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// True for a series that has not started, in any provider's words:
/// AniList's `NOT_YET_RELEASED`, MyAnimeList's `Not yet aired` (stored
/// as `NOT_YET_AIRED`), Kitsu's `upcoming`, `unreleased` and `tba`. A
/// series held under MyAnimeList alone, and one refreshed from a
/// fallback while AniList was down, carry those. Every place that asks
/// "has it started" asks here: compared with AniList's word alone, a
/// series MyAnimeList called not yet aired had aired in full.
pub fn not_started(status: &str) -> bool {
    let word = status.trim().to_ascii_uppercase().replace([' ', '-'], "_");
    matches!(
        word.as_str(),
        "NOT_YET_RELEASED" | "NOT_YET_AIRED" | "UPCOMING" | "UNRELEASED" | "TBA"
    )
}

/// How far a series has aired. "None has", "every one has" and "nothing
/// says" are three answers: read as one number, the last was either of
/// the others, and Future Episodes monitored nothing of a series on the
/// day it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aired {
    /// Episodes `1..=n` have aired and none past them. 0: none has.
    Through(i64),
    /// The series has started and has not ended, and it has no dated
    /// episode, no slot in the schedule and no next episode.
    Unknown,
}

impl Aired {
    /// The bound for a reader that lists or looks for aired episodes
    /// (the library card, Wanted, the series page, the searches): with
    /// nothing to go by an episode may have aired, so every one of
    /// `total` counts. Honest for a series whose provider gives no
    /// dates at all, which would otherwise never be searched.
    pub fn or_total(self, total: i64) -> i64 {
        match self {
            Aired::Through(n) => n,
            Aired::Unknown => total,
        }
    }
}

/// How far a series has aired, from its status, its episode count (0
/// when unknown) and `aired_episode_counts`' answer for it.
///
/// A series that has ended has aired every episode it has, whatever
/// the cached episode list carries dates for, which is what the series
/// page already says of an undated episode. The list can be shorter
/// than the count: MAL files Suzumiya Haruhi no Yuuutsu (2009) as its
/// 14 new episodes and AniList as all 28, so 14 rows were dated, the
/// card read "28 / 14" beside a series page saying 28 / 28, and Wanted
/// never listed episodes 15 to 28. The statuses are the three
/// `AnimeDetail::is_finished` takes.
///
/// Otherwise the count, when there is one, and a count of 0 is one. A
/// series that has not started has aired nothing.
pub fn aired_state(status: &str, total: i64, counted: Option<i64>) -> Aired {
    let ended = matches!(status, "FINISHED" | "FINISHED_AIRING" | "CANCELLED");
    if ended && total > 0 {
        return Aired::Through(total);
    }
    match counted {
        Some(n) if n > 0 => Aired::Through(n),
        _ if not_started(status) => Aired::Through(0),
        Some(_) => Aired::Through(0),
        None => Aired::Unknown,
    }
}

/// How many of a series' episodes have aired, for the library card's
/// "have / aired", the Wanted page's missing list and the searches: the
/// one rule they read, [`aired_state`] with every episode counted when
/// nothing says how far the series has aired ([`Aired::or_total`]).
pub fn aired_bound(status: &str, total: i64, counted: Option<i64>) -> i64 {
    aired_state(status, total, counted).or_total(total)
}

/// The dated half of the aired count, over `series_episode_metadata m`:
/// see `aired_episode_counts`.
const DATED_AIRED: &str = "m.episode_number >= 1
               AND length(m.aired) >= 10
               AND substr(m.aired, 1, 10) <= date('now')
               AND m.episode_number < COALESCE(
                   (SELECT MIN(a.episode) FROM episode_airings a
                     WHERE a.series_id = m.series_id AND a.airing_at > unixepoch()),
                   2147483647)";

/// The airing schedule's answer to "how many episodes have aired", for
/// a `GROUP BY series_id` over `episode_airings`: the last episode
/// whose slot has passed, or the one before the next slot, whichever
/// is higher (a series whose past slots were never stamped has future
/// slots only). A provider with no episode list
/// leaves every air date blank (Tenrai for a season in progress), and
/// without this bound every such episode reads as unaired.
const SCHEDULE_BOUND: &str = "MAX(
                 COALESCE(MAX(CASE WHEN airing_at <= unixepoch() THEN episode END), 0),
                 COALESCE(MIN(CASE WHEN airing_at > unixepoch() THEN episode END) - 1, 0))";

/// The cached detail's answer, as `(series_id, n)` rows: the episodes
/// before its next airing one have aired. All there is to go by for a
/// series added a moment ago, with no slot and no date yet. Without it
/// monitoring and the series page, which hold the detail, said four
/// episodes had aired while Wanted and the searches took all twelve for
/// aired. An ended series counts in full whatever this says, so its
/// detail is not read.
static BEFORE_NEXT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT c.series_id AS series_id,
                json_extract(c.detail_json, '$.next_airing_episode') - 1 AS n
         FROM series_metadata_cache c JOIN series s ON s.id = c.series_id
         WHERE s.status NOT IN ('FINISHED', 'FINISHED_AIRING', 'CANCELLED')
           AND json_extract(c.detail_json, '$.next_airing_episode') BETWEEN 1 AND {}",
        crate::services::anilist::MAX_PLAUSIBLE_EPISODES
    )
});

/// `aired_episode_counts` for one series, for the readers that hold
/// one (the Wanted page's per-series search menu, a search's bound,
/// `aired_through`) and must not scan the library. `None` is a series
/// that is not in that map: nothing counts for it.
pub async fn aired_episode_count(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    let dated = sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(format!(
        "SELECT MAX(m.episode_number) FROM series_episode_metadata m
         WHERE m.series_id = ? AND {DATED_AIRED}"
    )))
    .bind(series_id)
    .fetch_one(db)
    .await?;
    let before_next = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
        "SELECT n FROM ({}) WHERE series_id = ?",
        *BEFORE_NEXT
    )))
    .bind(series_id)
    .fetch_optional(db)
    .await?;
    let scheduled = scheduled_aired_bound(db, series_id).await?;
    Ok([dated, scheduled, before_next].into_iter().flatten().max())
}

/// How far one library series has aired: [`aired_state`] over
/// `aired_episode_count`, for monitoring and the series page, which ask
/// about single episodes. `total` is the series' episode count (0 when
/// unknown) and `next_airing_episode` the cached detail's, when the
/// caller holds it: the episodes before it have aired, which is all
/// there is to go by for a series with neither a schedule row nor a
/// dated episode.
pub async fn aired_through(
    db: &SqlitePool,
    series_id: i64,
    status: &str,
    total: i64,
    next_airing_episode: Option<i32>,
) -> Aired {
    let counted = aired_episode_count(db, series_id).await.unwrap_or(None);
    aired_through_from(counted, status, total, next_airing_episode)
}

/// `aired_through` for a caller that has read `aired_episode_count`
/// already (the series page reads it beside its other queries).
pub fn aired_through_from(
    counted: Option<i64>,
    status: &str,
    total: i64,
    next_airing_episode: Option<i32>,
) -> Aired {
    let before_next = next_airing_episode.map(|n| i64::from(n) - 1);
    aired_state(status, total, counted.max(before_next))
}

/// How many episodes the airing schedule says have aired, or `None`
/// when the series has no schedule rows. The schedule half of
/// `aired_episode_count`.
pub async fn scheduled_aired_bound(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(format!(
        "SELECT CASE WHEN COUNT(*) = 0 THEN NULL ELSE {SCHEDULE_BOUND} END
         FROM episode_airings WHERE series_id = ?"
    )))
    .bind(series_id)
    .fetch_one(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh in-memory pool with the full migration applied. We need
    /// the whole migration because `provider_relations_cache` depends
    /// on earlier CREATE TABLE statements running first.
    async fn test_pool() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("migrate");
        db
    }

    async fn insert_prequel(
        db: &SqlitePool,
        provider_id: i64,
        related_id: i64,
        episodes: Option<i32>,
        format: &str,
    ) {
        sqlx::query(
            "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, episodes, format, relation_type, media_type) \
             VALUES (?, ?, ?, ?, 'PREQUEL', 'ANIME')",
        )
        .bind(provider_id)
        .bind(related_id)
        .bind(episodes)
        .bind(format)
        .execute(db)
        .await
        .expect("insert prequel");
    }

    /// One relation edge: `(id, id_mal, type, format, episodes)`.
    type Edge<'a> = (i64, Option<i64>, &'a str, &'a str, Option<i32>);

    /// A detail with the given relations.
    fn detail_with_relations(id: i64, id_mal: Option<i64>, relations: &[Edge<'_>]) -> AnimeDetail {
        let relations: Vec<serde_json::Value> = relations
            .iter()
            .map(|(rid, rmal, rel, format, episodes)| {
                serde_json::json!({
                    "id": rid, "id_mal": rmal, "title_romaji": format!("R{rid}"),
                    "title_english": "", "title_native": "", "cover_url": "",
                    "format": format, "status": "FINISHED", "status_display": "",
                    "episodes": episodes, "relation_type": rel, "season_year": null,
                    "media_type": "ANIME"
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id, "id_mal": id_mal, "title_romaji": format!("T{id}"),
            "title_english": "", "title_native": "", "cover_url": "", "banner_url": "",
            "format": "TV", "status": "FINISHED", "status_display": "", "episodes": 11,
            "duration": null, "season": "", "season_year": null, "end_year": null,
            "description": "", "genres": [], "average_score": null,
            "average_score_display": null, "score_is_ten_point": false, "score_class": "",
            "next_airing_episode": null, "next_airing_at": null, "synonyms": [],
            "streaming_episodes": [], "relations": relations
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn split_siblings_on_one_mal_id_keep_their_relations() {
        // #292: 1st STAGE (190327) and 2nd - 3rd STAGE (210482) share
        // MAL 61469. Keyed on the MAL id, each relation to the other was
        // dropped as a self-reference, and the prequel walk lost it.
        let db = test_pool().await;
        let second = detail_with_relations(
            210482,
            Some(61469),
            &[(190327, Some(61469), "PREQUEL", "TV", Some(1))],
        );
        replace_relations_for_provider(&db, 210482, &second)
            .await
            .unwrap();
        let cached = get_relations_for_provider(&db, 210482).await.unwrap();
        assert_eq!(cached.len(), 1, "{cached:?}");
        assert_eq!(cached[0].id, 190327);
        assert_eq!(compute_cumulative_prior_episodes(&db, 210482).await, 1);

        // A MAL-sourced relation back to the owner is still the owner.
        let first = detail_with_relations(
            190327,
            Some(61469),
            &[(-61469, Some(61469), "SEQUEL", "TV", None)],
        );
        replace_relations_for_provider(&db, 190327, &first)
            .await
            .unwrap();
        assert!(
            get_relations_for_provider(&db, 190327)
                .await
                .unwrap()
                .is_empty()
        );

        // Stone Ocean's SEQUEL edge names 1st STAGE: it is 1st STAGE's
        // incoming PREQUEL, never 2nd - 3rd STAGE's.
        let stone_ocean = detail_with_relations(
            146722,
            Some(51367),
            &[(190327, Some(61469), "SEQUEL", "TV", Some(1))],
        );
        replace_relations_for_provider(&db, 146722, &stone_ocean)
            .await
            .unwrap();
        let into_first = get_incoming_relations_for_provider(&db, 190327, Some(61469))
            .await
            .unwrap();
        assert!(into_first.iter().any(|r| r.id == 146722), "{into_first:?}");
        let into_second = get_incoming_relations_for_provider(&db, 210482, Some(61469))
            .await
            .unwrap();
        assert!(
            !into_second.iter().any(|r| r.id == 146722),
            "{into_second:?}"
        );
        // A MAL-sourced page still finds edges by its MAL id.
        let into_mal = get_incoming_relations_for_provider(&db, -61469, Some(61469))
            .await
            .unwrap();
        assert!(into_mal.iter().any(|r| r.id == 146722), "{into_mal:?}");
    }

    #[tokio::test]
    async fn cumulative_prior_is_zero_for_first_season_entry() {
        // No PREQUEL rows at all — offset must be 0 so the legacy
        // strict-relative filter behavior is preserved for single-cour
        // shows and for new adds before the relation cache is populated.
        let db = test_pool().await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 1).await, 0);
    }

    #[tokio::test]
    async fn cumulative_prior_sums_tv_chain() {
        // JJK S3 (id=3) ← S2 (id=2, 23 ep) ← S1 (id=1, 24 ep).
        // Expected offset = 24 + 23 = 47.
        let db = test_pool().await;
        insert_prequel(&db, 3, 2, Some(23), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 3).await, 47);
    }

    #[tokio::test]
    async fn cumulative_prior_skips_movie_prequels() {
        // JJK 0 (MOVIE) is a prequel to JJK S1 but SubsPlease absolute
        // numbering does NOT include it — S1 E1 = absolute 1, not 2.
        // The walker must filter by format = 'TV' to match that
        // convention.
        let db = test_pool().await;
        // S3 ← S2 (TV, 23) ← S1 (TV, 24) ← JJK 0 (MOVIE, 1)
        insert_prequel(&db, 3, 2, Some(23), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
        // Movie prequel present in the cache but different format.
        insert_prequel(&db, 1, 0, Some(1), "MOVIE").await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 3).await, 47);
    }

    #[tokio::test]
    async fn cumulative_prior_handles_null_episodes() {
        // An entry with NULL episodes (still-airing prequel, or a
        // relation row written before AL populated the count) must not
        // crash the walker or produce a negative offset — it just
        // contributes zero.
        let db = test_pool().await;
        insert_prequel(&db, 2, 1, None, "TV").await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 2).await, 0);
    }

    #[tokio::test]
    async fn cumulative_prior_picks_larger_tv_prequel_on_branch() {
        // Two TV PREQUELs from the same node (uncommon but possible
        // when both a main show and a prequel side-story point
        // backwards). The canonical main chain is always the entry
        // with more episodes, so the walker picks the higher count.
        let db = test_pool().await;
        insert_prequel(&db, 10, 5, Some(12), "TV").await; // side-story
        insert_prequel(&db, 10, 6, Some(24), "TV").await; // main
        assert_eq!(compute_cumulative_prior_episodes(&db, 10).await, 24);
    }

    async fn insert_provider_titles(
        db: &SqlitePool,
        provider_id: i64,
        romaji: &str,
        english: &str,
        native: &str,
    ) {
        let json = serde_json::json!({
            "title_romaji": romaji,
            "title_english": english,
            "title_native": native,
        });
        sqlx::query(
            "INSERT INTO provider_metadata_cache (provider_id, mal_id, detail_json) \
             VALUES (?, NULL, ?)",
        )
        .bind(provider_id)
        .bind(json.to_string())
        .execute(db)
        .await
        .expect("insert provider detail");
    }

    #[tokio::test]
    async fn franchise_aliases_returns_root_titles_via_prequel_chain() {
        // JJK S3 (id=3) ← S2 (id=2) ← S1 (id=1, the root).
        // Franchise aliases for S3 must include S1's titles so the
        // absolute-number query path can actually hit SubsPlease uploads
        // titled just "Jujutsu Kaisen".
        let db = test_pool().await;
        insert_prequel(&db, 3, 2, Some(23), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
        insert_provider_titles(
            &db,
            2,
            "Jujutsu Kaisen 2nd Season",
            "JUJUTSU KAISEN Season 2",
            "呪術廻戦 2期",
        )
        .await;
        insert_provider_titles(&db, 1, "Jujutsu Kaisen", "JUJUTSU KAISEN", "呪術廻戦").await;

        let aliases = resolve_franchise_aliases(&db, 3).await;
        // The root's romaji "Jujutsu Kaisen" must surface somewhere —
        // the english variant "JUJUTSU KAISEN" has the same lowercase
        // key so the case-insensitive dedupe can legitimately fold one
        // into the other, but the franchise-base alias must appear.
        assert!(
            aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case("Jujutsu Kaisen")),
            "franchise-root base title must appear, got {aliases:?}"
        );
        // Native title has a distinct lowercase key, so it must appear
        // as its own entry.
        assert!(
            aliases.iter().any(|a| a == "呪術廻戦"),
            "root native title must appear, got {aliases:?}"
        );
        // Intermediate S2 titles should also surface since SubsPlease /
        // similar might use S2-era aliases on pack titles during the
        // cross-cour transition.
        assert!(
            aliases
                .iter()
                .any(|a| a.contains("2nd Season") || a.contains("Season 2")),
            "intermediate S2 title should appear, got {aliases:?}"
        );
    }

    #[tokio::test]
    async fn franchise_aliases_empty_for_first_season_entry() {
        // No PREQUEL rows — nothing to surface.
        let db = test_pool().await;
        assert!(resolve_franchise_aliases(&db, 1).await.is_empty());
    }

    #[tokio::test]
    async fn franchise_aliases_dedupes_case_insensitive() {
        // Same title appearing in multiple ancestor language fields
        // (or at multiple chain depths) must collapse to one entry.
        let db = test_pool().await;
        insert_prequel(&db, 2, 1, Some(12), "TV").await;
        insert_provider_titles(&db, 1, "Same Title", "SAME TITLE", "").await;
        let aliases = resolve_franchise_aliases(&db, 2).await;
        assert_eq!(
            aliases.len(),
            1,
            "expected case-insensitive dedupe, got {aliases:?}"
        );
    }

    #[tokio::test]
    async fn cumulative_prior_terminates_on_cycle() {
        // Defensive: if a bad cache row points A → B → A, the walker
        // must stop rather than loop to MAX_DEPTH.
        let db = test_pool().await;
        insert_prequel(&db, 1, 2, Some(12), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
        // Start at 1: visit 2 (add 12), then 2's PREQUEL is 1 which is
        // already visited → stop. Offset should be 12, not unbounded.
        assert_eq!(compute_cumulative_prior_episodes(&db, 1).await, 12);
    }

    /// A TV PREQUEL edge with the year the prequel started airing.
    async fn insert_prequel_aired(
        db: &SqlitePool,
        provider_id: i64,
        related_id: i64,
        episodes: i32,
        year: Option<i32>,
    ) {
        sqlx::query(
            "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, episodes, format, relation_type, media_type, season_year) \
             VALUES (?, ?, ?, 'TV', 'PREQUEL', 'ANIME', ?)",
        )
        .bind(provider_id)
        .bind(related_id)
        .bind(episodes)
        .bind(year)
        .execute(db)
        .await
        .expect("insert prequel");
    }

    /// The year an entry started airing, as its cached detail has it.
    async fn cache_entry_year(db: &SqlitePool, provider_id: i64, year: i32) {
        sqlx::query("INSERT INTO provider_metadata_cache (provider_id, detail_json) VALUES (?, ?)")
            .bind(provider_id)
            .bind(serde_json::json!({ "season_year": year }).to_string())
            .execute(db)
            .await
            .expect("cache entry");
    }

    /// AniList's PREQUEL is story order. Nekomonogatari (Kuro) aired in
    /// 2012 and is listed as the prequel of Bakemonogatari (2009), whose
    /// releases have never been numbered from 5.
    #[tokio::test]
    async fn a_prequel_that_aired_later_is_not_counted() {
        let db = test_pool().await;
        let (bake, kuro, nise, second) = (5081, 15689, 11597, 17074);
        cache_entry_year(&db, bake, 2009).await;
        insert_prequel_aired(&db, bake, kuro, 4, Some(2012)).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, bake).await, 0);

        // Monogatari Second Season (2013) still counts all three before
        // it: each step back is to an entry that aired no later.
        cache_entry_year(&db, second, 2013).await;
        insert_prequel_aired(&db, second, kuro, 4, Some(2012)).await;
        insert_prequel_aired(&db, kuro, nise, 11, Some(2012)).await;
        insert_prequel_aired(&db, nise, bake, 15, Some(2009)).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, second).await, 30);
    }

    /// The year check needs both years. With either unknown the prequel
    /// counts, as it always did.
    #[tokio::test]
    async fn a_prequel_counts_when_a_year_is_unknown() {
        let db = test_pool().await;
        insert_prequel_aired(&db, 1, 2, 12, Some(2030)).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 1).await, 12);
        cache_entry_year(&db, 3, 2020).await;
        insert_prequel_aired(&db, 3, 4, 13, None).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 3).await, 13);
        // A later prequel is passed over for one that came before.
        cache_entry_year(&db, 5, 2020).await;
        insert_prequel_aired(&db, 5, 6, 24, Some(2022)).await;
        insert_prequel_aired(&db, 5, 7, 12, Some(2019)).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 5).await, 12);
    }

    /// The aired count takes the airing schedule when the provider's
    /// episode list has no dates, and the higher of the two otherwise.
    #[tokio::test]
    async fn aired_count_uses_the_airing_schedule_when_dates_are_blank() {
        let db = test_pool().await;
        for id in 1..=4 {
            sqlx::query(
                "INSERT INTO series (id, anilist_id, title, title_romaji, title_english,
                    title_native, cover_url, format, status, folder_name)
                 VALUES (?, ?, 't', 't', 't', '', '', 'TV', 'RELEASING', ?)",
            )
            .bind(id)
            .bind(1000 + id)
            .bind(format!("f{id}"))
            .execute(&db)
            .await
            .expect("series row");
        }
        let airing = |sid: i64, ep: i64, offset: i64| {
            let db = db.clone();
            async move {
                sqlx::query(
                    "INSERT INTO episode_airings (series_id, episode, airing_at)
                     VALUES (?, ?, unixepoch() + ?)",
                )
                .bind(sid)
                .bind(ep)
                .bind(offset)
                .execute(&db)
                .await
                .expect("airing row");
            }
        };
        // 1: future slots only, from episode 7. Six have aired.
        airing(1, 7, 3600).await;
        airing(1, 8, 608_400).await;
        // 2: past slots only (the finale aired last week). Three aired.
        airing(2, 2, -700_000).await;
        airing(2, 3, -90_000).await;
        // 3: first episode still to come. None aired.
        airing(3, 1, 3600).await;
        // 4: no schedule at all.

        let counts = aired_episode_counts(&db).await.expect("counts");
        assert_eq!(counts.get(&1), Some(&6));
        assert_eq!(counts.get(&2), Some(&3));
        assert_eq!(counts.get(&3), Some(&0));
        assert_eq!(counts.get(&4), None);
        // The first episode still to come is a count of none. No schedule
        // at all is no count.
        for (sid, want) in [(1, Some(6)), (2, Some(3)), (3, Some(0)), (4, None)] {
            assert_eq!(aired_episode_count(&db, sid).await.expect("count"), want);
        }
        assert_eq!(scheduled_aired_bound(&db, 3).await.expect("bound"), Some(0));
        assert_eq!(scheduled_aired_bound(&db, 4).await.expect("bound"), None);
    }

    /// A series row and its cached episode dates and airing slots, for
    /// the aired-count tests. `dates` are days from today, `slots`
    /// seconds from now.
    async fn seed_airing_series(
        db: &SqlitePool,
        id: i64,
        dates: &[(i32, Option<i64>)],
        slots: &[(i32, i64)],
    ) {
        sqlx::query(
            "INSERT INTO series (id, anilist_id, title, title_romaji, title_english,
                title_native, cover_url, format, status, folder_name)
             VALUES (?, ?, 't', 't', 't', '', '', 'TV', 'RELEASING', ?)",
        )
        .bind(id)
        .bind(2000 + id)
        .bind(format!("aired{id}"))
        .execute(db)
        .await
        .expect("series row");
        for (ep, days) in dates {
            sqlx::query(
                "INSERT INTO series_episode_metadata
                    (series_id, episode_number, title, aired, source)
                 VALUES (?, ?, 'e', COALESCE(date('now', ? || ' days'), '-'), 'jikan')",
            )
            .bind(id)
            .bind(ep)
            .bind(days)
            .execute(db)
            .await
            .expect("episode row");
        }
        for (ep, offset) in slots {
            sqlx::query(
                "INSERT INTO episode_airings (series_id, episode, airing_at)
                 VALUES (?, ?, unixepoch() + ?)",
            )
            .bind(id)
            .bind(ep)
            .bind(offset)
            .execute(db)
            .await
            .expect("airing row");
        }
    }

    /// A provider's date is a day in Japan and a slot an exact time. An
    /// evening episode's date arrives in UTC hours before its slot, and
    /// it has not aired until the slot has passed.
    #[tokio::test]
    async fn a_dated_episode_whose_slot_is_still_ahead_has_not_aired() {
        let db = test_pool().await;
        seed_airing_series(
            &db,
            1,
            &[(1, Some(-14)), (2, Some(-7)), (3, Some(0)), (4, Some(0))],
            &[(2, -600_000), (3, 7_200), (4, 612_000)],
        )
        .await;
        assert_eq!(aired_episode_count(&db, 1).await.expect("count"), Some(2));
        assert_eq!(aired_episode_counts(&db).await.expect("counts")[&1], 2);
        assert_eq!(
            aired_through(&db, 1, "RELEASING", 12, None).await,
            Aired::Through(2)
        );
    }

    /// A late-night episode airs on the UTC day before its date in
    /// Japan: once its slot has passed it has aired, though the cached
    /// date is tomorrow's.
    #[tokio::test]
    async fn an_episode_whose_slot_has_passed_has_aired_before_its_date() {
        let db = test_pool().await;
        seed_airing_series(
            &db,
            1,
            &[(1, Some(-7)), (2, Some(1))],
            &[(1, -608_400), (2, -3_600), (3, 601_200)],
        )
        .await;
        assert_eq!(aired_episode_count(&db, 1).await.expect("count"), Some(2));
        assert_eq!(
            aired_through(&db, 1, "RELEASING", 12, None).await,
            Aired::Through(2)
        );
    }

    /// The dated half is the highest dated episode: one undated row in
    /// the middle of the list does not hold the last aired one back.
    #[tokio::test]
    async fn the_aired_count_is_the_highest_dated_episode() {
        let db = test_pool().await;
        seed_airing_series(
            &db,
            1,
            &[
                (1, Some(-35)),
                (2, Some(-28)),
                (3, Some(-21)),
                (4, None),
                (5, Some(-7)),
                (6, Some(7)),
            ],
            &[],
        )
        .await;
        assert_eq!(aired_episode_count(&db, 1).await.expect("count"), Some(5));
        assert_eq!(aired_episode_counts(&db).await.expect("counts")[&1], 5);
    }

    /// With no slot and no date, the cached detail's next airing episode
    /// says how far the series has aired.
    #[tokio::test]
    async fn the_next_airing_episode_bounds_a_series_with_no_dates() {
        let db = test_pool().await;
        seed_airing_series(&db, 1, &[], &[]).await;
        let through = |status: &'static str, next| {
            let db = db.clone();
            async move { aired_through(&db, 1, status, 12, next).await }
        };
        assert_eq!(through("RELEASING", Some(5)).await, Aired::Through(4));
        // The first episode is the next one: none has aired.
        assert_eq!(through("RELEASING", Some(1)).await, Aired::Through(0));
        // Nothing at all to go by.
        assert_eq!(through("RELEASING", None).await, Aired::Unknown);
        assert_eq!(through("NOT_YET_RELEASED", None).await, Aired::Through(0));
        assert_eq!(through("FINISHED", Some(5)).await, Aired::Through(12));
    }

    /// Review bug 12: monitoring and the series page read the cached next
    /// episode for a series with no dates, while Wanted, the library
    /// card and the searches counted every episode as aired. The count
    /// they all read has it now.
    #[tokio::test]
    async fn the_aired_count_reads_the_cached_next_episode() {
        let db = test_pool().await;
        for (id, next) in [(1_i64, Some(5)), (2, None), (3, Some(5))] {
            seed_airing_series(&db, id, &[], &[]).await;
            sqlx::query(
                "INSERT INTO series_metadata_cache (series_id, provider_id, detail_json) VALUES (?, ?, ?)",
            )
            .bind(id)
            .bind(2000 + id)
            .bind(serde_json::json!({ "next_airing_episode": next }).to_string())
            .execute(&db)
            .await
            .expect("cached detail");
        }
        // A slot that has passed since the detail was cached counts on.
        sqlx::query(
            "INSERT INTO episode_airings (series_id, episode, airing_at)
             VALUES (3, 5, unixepoch() - 60)",
        )
        .execute(&db)
        .await
        .expect("airing row");
        let counts = aired_episode_counts(&db).await.expect("counts");
        for (id, counted) in [(1_i64, Some(4)), (2, None), (3, Some(5))] {
            assert_eq!(aired_episode_count(&db, id).await.expect("count"), counted);
            assert_eq!(counts.get(&id).copied(), counted, "series {id}");
        }
        assert_eq!(aired_bound("RELEASING", 12, counts.get(&1).copied()), 4);
    }

    fn cached_ep(
        n: i32,
        title: &str,
        romaji: &str,
        english: &str,
        native: &str,
        aired: &str,
        source: &str,
    ) -> CachedEpisodeMetadata {
        CachedEpisodeMetadata {
            episode_number: n,
            title: title.to_string(),
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: native.to_string(),
            aired: aired.to_string(),
            source: source.to_string(),
        }
    }

    type EpisodeFields = (String, String, String, String, String, String);

    fn fields(map: &HashMap<i32, CachedEpisodeMetadata>) -> Vec<(i32, EpisodeFields)> {
        let mut out: Vec<(i32, EpisodeFields)> = map
            .iter()
            .map(|(k, e)| {
                assert_eq!(*k, e.episode_number);
                (
                    *k,
                    (
                        e.title.clone(),
                        e.title_romaji.clone(),
                        e.title_english.clone(),
                        e.title_native.clone(),
                        e.aired.clone(),
                        e.source.clone(),
                    ),
                )
            })
            .collect();
        out.sort_by_key(|(k, _)| *k);
        out
    }

    /// The series page's one-statement read gives the map the row
    /// reader gives: a localized title equal to `title` travels as
    /// `null` and comes back as `title`, one that differs (or is empty
    /// while `title` is not) stays itself.
    #[tokio::test]
    async fn the_compact_episode_read_matches_the_row_read() {
        let db = test_pool().await;
        let sid = crate::test_support::seed_series(&db, 21, "One Piece").await;
        let episodes = vec![
            // All four the same: three nulls on the wire.
            cached_ep(1, "Same", "Same", "Same", "Same", "1999-10-20", "jikan"),
            // All distinct.
            cached_ep(
                2,
                "Title",
                "Romaji",
                "English",
                "ネイティブ",
                "1999-11-17",
                "kitsu",
            ),
            // Some equal, some empty.
            cached_ep(3, "Title", "Title", "", "Native", "", "jikan"),
            // Empty title: empty strings stay empty.
            cached_ep(4, "", "", "Only English", "", "-", ""),
            // The negative-cache sentinel row.
            cached_ep(0, "", "", "", "", "", "jikan"),
        ];
        replace_episode_metadata(&db, sid, &episodes)
            .await
            .expect("write");
        let rows = get_episode_map_for_series(&db, sid).await.expect("rows");
        let compact = get_episode_map_compact_for_series(&db, sid)
            .await
            .expect("compact");
        assert_eq!(rows.len(), 5);
        assert_eq!(fields(&compact), fields(&rows));
        assert_eq!(compact[&2].title_native, "ネイティブ");
        assert_eq!(compact[&3].title_romaji, "Title");
        assert_eq!(compact[&3].title_english, "");

        replace_episode_metadata_for_provider(&db, 8888, &episodes)
            .await
            .expect("write provider");
        let rows = get_episode_map_for_provider(&db, 8888).await.expect("rows");
        let compact = get_episode_map_compact_for_provider(&db, 8888)
            .await
            .expect("compact");
        assert_eq!(fields(&compact), fields(&rows));

        // No rows: an empty map, as the row reader gives.
        assert!(
            get_episode_map_compact_for_series(&db, sid + 1)
                .await
                .expect("empty")
                .is_empty()
        );
    }

    /// Text SQLite has to escape for JSON comes back byte for byte.
    #[tokio::test]
    async fn the_compact_episode_read_keeps_text_that_json_escapes() {
        let db = test_pool().await;
        let sid = crate::test_support::seed_series(&db, 22, "Escapes").await;
        let odd = "Say \"Hi\" \\ back\\slash\nnew line\ttab\u{1}\u{1f} 海賊王 🏴‍☠️ \u{2028}";
        let episodes = vec![
            cached_ep(1, odd, odd, "plain", odd, "2001-01-01", "jikan"),
            cached_ep(2, "plain", odd, odd, "\"", "x\"y", "\\"),
            cached_ep(3, "[1,2]", "{\"a\":1}", "null", "", "true", "0"),
        ];
        replace_episode_metadata(&db, sid, &episodes)
            .await
            .expect("write");
        let rows = get_episode_map_for_series(&db, sid).await.expect("rows");
        let compact = get_episode_map_compact_for_series(&db, sid)
            .await
            .expect("compact");
        assert_eq!(fields(&compact), fields(&rows));
        assert_eq!(compact[&1].title, odd);
        assert_eq!(compact[&3].title_english, "null");
    }

    /// The bound the library card and the Wanted page count against. An
    /// ended series has aired every episode it has: MAL's list for
    /// Suzumiya Haruhi no Yuuutsu (2009) dates 14 of AniList's 28, and
    /// the card read "28 / 14".
    #[test]
    fn an_ended_series_has_aired_every_episode_it_has() {
        for status in ["FINISHED", "FINISHED_AIRING", "CANCELLED"] {
            assert_eq!(aired_bound(status, 28, Some(14)), 28, "{status}");
            assert_eq!(aired_bound(status, 28, None), 28, "{status}");
        }
        // A list longer than the count adds no episode the series page
        // has no row for.
        assert_eq!(aired_bound("FINISHED", 12, Some(13)), 12);
        // No count known: the dated rows are all there is to go by.
        assert_eq!(aired_bound("FINISHED", 0, Some(14)), 14);
        assert_eq!(aired_bound("FINISHED", 0, None), 0);
        // Still airing: what has aired so far, never the whole run.
        assert_eq!(aired_bound("RELEASING", 28, Some(14)), 14);
        assert_eq!(aired_bound("HIATUS", 28, Some(14)), 14);
        // Nothing dated and no schedule: the total, except before the
        // first episode.
        assert_eq!(aired_bound("RELEASING", 12, None), 12);
        assert_eq!(aired_bound("NOT_YET_RELEASED", 12, None), 0);
        assert_eq!(aired_bound("NOT_YET_RELEASED", 12, Some(2)), 2);
    }

    /// "None has aired", "nothing says" and "every one has" are three
    /// answers. A count of 0 (the first slot is still ahead, or the
    /// entry's next episode is its first) used to read as no count, and
    /// with no count every episode had aired.
    #[test]
    fn a_count_of_none_is_not_a_missing_count() {
        assert_eq!(aired_state("RELEASING", 12, Some(0)), Aired::Through(0));
        assert_eq!(aired_state("RELEASING", 12, None), Aired::Unknown);
        assert_eq!(aired_state("HIATUS", 0, None), Aired::Unknown);
        assert_eq!(aired_state("FINISHED", 12, None), Aired::Through(12));
        // The readers that list aired episodes count every episode of a
        // series nothing is known of, and none on its first day.
        assert_eq!(aired_bound("RELEASING", 12, Some(0)), 0);
        assert_eq!(aired_bound("RELEASING", 0, Some(0)), 0);
        assert_eq!(aired_bound("RELEASING", 12, None), 12);
    }

    /// Every provider's word for a series that has not started reads as
    /// AniList's. MyAnimeList's was taken for "airing, nothing known",
    /// so its unaired series had aired in full.
    #[test]
    fn not_started_in_any_provider_s_words() {
        for status in [
            "NOT_YET_RELEASED",
            "NOT_YET_AIRED",
            "Not yet aired",
            "not_yet_aired",
            "UPCOMING",
            "UNRELEASED",
            " tba ",
        ] {
            assert!(not_started(status), "{status:?}");
            assert_eq!(aired_state(status, 12, None), Aired::Through(0), "{status}");
            assert_eq!(aired_bound(status, 12, None), 0, "{status}");
        }
        for status in [
            "RELEASING",
            "CURRENTLY_AIRING",
            "CURRENT",
            "HIATUS",
            "FINISHED",
            "FINISHED_AIRING",
            "CANCELLED",
            "",
        ] {
            assert!(!not_started(status), "{status:?}");
        }
    }
}
