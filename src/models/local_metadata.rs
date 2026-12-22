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
        // MAL's name for PARENT. Normalized so it dedupes against PARENT edges
        // instead of showing one title twice under two labels.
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
        // MAL's Summary / Full Story links are one-way: reversed, recaps would
        // show on pages where MAL doesn't list them.
        "SUMMARY" => None,
        "FULL_STORY" => None,
        _ => None,
    }
}

/// Which anime a relation names, for de-duplicating a relation list: the
/// AniList id when there is one, the MAL id only for a MAL-sourced entry.
/// Don't key on the MAL id first: AniList can split one MAL entry into
/// several, and each part would drop the others as itself.
pub(crate) fn relation_identity_key(provider_id: i64, mal_id: Option<i64>) -> String {
    if provider_id > 0 {
        format!("al:{provider_id}")
    } else if let Some(mal_id) = mal_id.filter(|m| *m > 0) {
        format!("mal:{mal_id}")
    } else {
        format!("provider:{provider_id}")
    }
}

/// Whether two relation endpoints are the same anime across providers:
/// two AniList ids decide alone, and a MAL-sourced entry matches the
/// AniList entry carrying its MAL id. For "is this the page's own series"
/// checks.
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
            if rel.id == owner_id {
                continue;
            }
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
    // Matches on the provider id and on the MAL id, so results are deduped.
    // The MAL id matches only when one side is MAL-sourced: an AniList row
    // naming another AniList entry with the same MAL id is about that
    // sibling.
    // The relation row's title and cover columns describe the target (this
    // series), so the source card is read from provider_metadata_cache.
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

/// Titles of every TV ancestor on the PREQUEL chain, deduped
/// case-insensitively, for franchise-root searches: absolute-numbered
/// releases use the root's name (`Jujutsu Kaisen - 56` for S3 E9), not a
/// later season's subtitle. Walks like [`compute_cumulative_prior_episodes`]
/// (larger branch, cycle guard) but without its air-order check.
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

    let mut seen: HashSet<String> = HashSet::new();
    out.into_iter()
        .filter(|t| seen.insert(t.to_lowercase()))
        .collect()
}

/// Episodes of every TV entry before `root_provider_id` on its PREQUEL
/// chain, the offset of absolute-numbered releases: JJK S3 E9 is
/// `Jujutsu Kaisen - 56` because S1 (24) + S2 (23) = 47. `0` with no
/// prequel or no cached relations.
///
/// - A cache read only: it runs on the add and refresh paths and must not
///   reach the network. The metadata refresh caches the whole graph.
/// - TV only. Films, specials and ONAs are not in the absolute count
///   (`Jujutsu Kaisen 0` does not make S3's offset 48).
/// - With several TV prequels, the one with the most episodes is the main
///   chain (a side story is shorter).
/// - AniList's PREQUEL is story order, so a prequel that started airing in
///   a later year is passed over for the next one: Nekomonogatari (Kuro,
///   2012) is listed before Bakemonogatari (2009). Only when both years
///   are known.
/// - 20 hops at most, with a cycle guard against a bad cache row.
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

/// Episodes of the earlier parts of a MAL entry AniList split: walk the
/// PREQUEL edges, any format, while the prequel carries `mal_id`, and sum
/// their counts. Steel Ball Run 2nd - 3rd STAGE gives 1 (1st STAGE's one
/// episode); Stone Ocean, another MAL entry, ends the walk.
///
/// `None` with no such prequel (the first part, an ordinary entry, a
/// MAL-fallback row) or when a prequel's count is unknown: a guessed
/// offset would misnumber every release. A cache read, with the same hop
/// cap and cycle guard as the TV walk.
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

/// `get_episode_table` as one JSON array built by SQLite, with each
/// localized title equal to `title` sent as `null`. For a long series
/// (One Piece) one value is far cheaper than a thousand decoded rows.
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

/// `get_episode_map_for_series` read as one statement. Same map.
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
/// aired, from the cached air dates, the airing schedule and the cached
/// next episode together. With [`aired_state`] this is the one answer to
/// "has this episode aired", so every page agrees.
///
/// The dated half (`DATED_AIRED`):
/// - `episode_number >= 1` skips the negative-cache sentinel (episode 0).
/// - `length(aired) >= 10` skips the unknown markers ('' and '-').
/// - ISO dates compare as text; `date('now')` is `YYYY-MM-DD` in UTC.
/// - It is the highest dated episode, not a count, so an undated row in
///   the middle doesn't hold it back.
/// - A schedule slot is an exact time while a provider's date is a day in
///   Japan, so the slot wins: an episode at or past the first slot still
///   ahead has not aired.
///
/// A series is in the map only when something counts for it, and 0 is a
/// count. A series missing from the map is [`Aired::Unknown`].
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
/// AniList's `NOT_YET_RELEASED`, MAL's `Not yet aired`, Kitsu's
/// `upcoming`, `unreleased` and `tba`. A series refreshed from a fallback
/// carries those, so ask here rather than compare AniList's word.
pub fn not_started(status: &str) -> bool {
    let word = status.trim().to_ascii_uppercase().replace([' ', '-'], "_");
    matches!(
        word.as_str(),
        "NOT_YET_RELEASED" | "NOT_YET_AIRED" | "UPCOMING" | "UNRELEASED" | "TBA"
    )
}

/// How far a series has aired. "None has" and "nothing says" are
/// different answers and must not collapse into one number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aired {
    /// Episodes `1..=n` have aired and none past them. 0: none has.
    Through(i64),
    /// The series has started and has not ended, and it has no dated
    /// episode, no slot in the schedule and no next episode.
    Unknown,
}

impl Aired {
    /// The bound for a reader that lists or searches aired episodes:
    /// with nothing to go by every one of `total` counts, or a series
    /// whose provider gives no dates would never be searched.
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
/// An ended series has aired every episode, whatever the cached list
/// dates: the list can be shorter than the count (MAL files Suzumiya
/// Haruhi no Yuuutsu (2009) as 14 episodes, AniList as 28). The statuses
/// are the ones `AnimeDetail::is_finished` takes.
///
/// Otherwise the count, where 0 is a count. A series that has not started
/// has aired nothing.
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

/// How many of a series' episodes have aired: [`aired_state`] then
/// [`Aired::or_total`].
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

/// The schedule's aired count, for a `GROUP BY series_id` over
/// `episode_airings`: the last episode whose slot has passed or the one
/// before the next slot, whichever is higher (past slots may never have
/// been stamped). Needed when the provider gives no air dates (Tenrai for
/// a season in progress).
const SCHEDULE_BOUND: &str = "MAX(
                 COALESCE(MAX(CASE WHEN airing_at <= unixepoch() THEN episode END), 0),
                 COALESCE(MIN(CASE WHEN airing_at > unixepoch() THEN episode END) - 1, 0))";

/// The cached detail's aired count, as `(series_id, n)` rows: the
/// episodes before its next airing one. All there is for a series added a
/// moment ago. Ended series are skipped (they count in full anyway).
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

/// `aired_episode_counts` for one series, without scanning the library.
/// `None` when nothing counts for it.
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

/// How long before its slot an episode may be released: AniList gives the
/// television time, and a stream can be hours ahead of it.
const RELEASED_AHEAD_SECS: i64 = 24 * 60 * 60;

/// The last episode a release can hold of a series that has not started,
/// 0 when nothing can be out yet. `None` for one that has: a release may
/// run ahead of its dates (a whole season put online on one day), and a
/// feed offers it once.
///
/// More than 0 for the hours between a premiere and the refresh that
/// reads the new status.
pub async fn out_before_start(db: &SqlitePool, series_id: i64, status: &str) -> Option<i64> {
    if !not_started(status) {
        return None;
    }
    let aired = aired_episode_count(db, series_id).await.unwrap_or(None);
    let until = crate::services::datetime::now_unix() + RELEASED_AHEAD_SECS;
    let due = crate::models::episode_airings::last_episode_by(db, series_id, until)
        .await
        .unwrap_or(None);
    Some(aired.max(due).unwrap_or(0))
}

/// How far one library series has aired: [`aired_state`] over
/// `aired_episode_count`. `total` is the episode count (0 when unknown);
/// `next_airing_episode` is the cached detail's, when the caller holds it.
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

/// `aired_through` for a caller that already read `aired_episode_count`.
pub fn aired_through_from(
    counted: Option<i64>,
    status: &str,
    total: i64,
    next_airing_episode: Option<i32>,
) -> Aired {
    let before_next = next_airing_episode.map(|n| i64::from(n) - 1);
    aired_state(status, total, counted.max(before_next))
}

/// The day each episode of a library series airs: its slot in the
/// schedule, else the provider's date. An episode with neither is left out.
pub async fn episode_air_dates(
    db: &SqlitePool,
    series_id: i64,
) -> Result<crate::services::numbering::AirDates, sqlx::Error> {
    use crate::services::datetime;
    let dated: Vec<(i32, String)> = sqlx::query_as(
        "SELECT episode_number, aired FROM series_episode_metadata
         WHERE series_id = ? AND episode_number >= 1",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    let slots: Vec<(i32, i64)> =
        sqlx::query_as("SELECT episode, airing_at FROM episode_airings WHERE series_id = ?")
            .bind(series_id)
            .fetch_all(db)
            .await?;
    let dated = dated
        .into_iter()
        .filter_map(|(ep, day)| Some((ep, datetime::parse_date(day.get(..10)?)?)));
    let slots = slots
        .into_iter()
        .filter_map(|(ep, at)| Some((ep, datetime::from_unix(at)?.date())));
    // The slots last: they win over the dates.
    Ok(dated.chain(slots).collect())
}

/// The schedule's aired count for one series, `None` with no schedule rows.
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
        // 1st STAGE (190327) and 2nd - 3rd STAGE (210482) share MAL 61469;
        // neither may drop the other as a self-reference.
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
        let db = test_pool().await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 1).await, 0);
    }

    #[tokio::test]
    async fn cumulative_prior_sums_tv_chain() {
        // JJK S3 (3) <- S2 (2, 23 eps) <- S1 (1, 24 eps).
        let db = test_pool().await;
        insert_prequel(&db, 3, 2, Some(23), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 3).await, 47);
    }

    #[tokio::test]
    async fn cumulative_prior_skips_movie_prequels() {
        // JJK 0 (MOVIE) is S1's prequel but not in the absolute count.
        let db = test_pool().await;
        insert_prequel(&db, 3, 2, Some(23), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
        insert_prequel(&db, 1, 0, Some(1), "MOVIE").await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 3).await, 47);
    }

    #[tokio::test]
    async fn cumulative_prior_handles_null_episodes() {
        // An unknown count (a prequel still airing) contributes zero.
        let db = test_pool().await;
        insert_prequel(&db, 2, 1, None, "TV").await;
        assert_eq!(compute_cumulative_prior_episodes(&db, 2).await, 0);
    }

    #[tokio::test]
    async fn cumulative_prior_picks_larger_tv_prequel_on_branch() {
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
        // JJK S3 (3) <- S2 (2) <- S1 (1, the root).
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
        // The English "JUJUTSU KAISEN" may fold into the romaji.
        assert!(
            aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case("Jujutsu Kaisen")),
            "franchise-root base title must appear, got {aliases:?}"
        );
        assert!(
            aliases.iter().any(|a| a == "呪術廻戦"),
            "root native title must appear, got {aliases:?}"
        );
        assert!(
            aliases
                .iter()
                .any(|a| a.contains("2nd Season") || a.contains("Season 2")),
            "intermediate S2 title should appear, got {aliases:?}"
        );
    }

    #[tokio::test]
    async fn franchise_aliases_empty_for_first_season_entry() {
        let db = test_pool().await;
        assert!(resolve_franchise_aliases(&db, 1).await.is_empty());
    }

    #[tokio::test]
    async fn franchise_aliases_dedupes_case_insensitive() {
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
        // A bad cache row forming 1 -> 2 -> 1 stops at the revisit.
        let db = test_pool().await;
        insert_prequel(&db, 1, 2, Some(12), "TV").await;
        insert_prequel(&db, 2, 1, Some(24), "TV").await;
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

    /// Nekomonogatari (Kuro, 2012) is AniList's prequel of Bakemonogatari
    /// (2009), whose releases are not numbered from 5.
    #[tokio::test]
    async fn a_prequel_that_aired_later_is_not_counted() {
        let db = test_pool().await;
        let (bake, kuro, nise, second) = (5081, 15689, 11597, 17074);
        cache_entry_year(&db, bake, 2009).await;
        insert_prequel_aired(&db, bake, kuro, 4, Some(2012)).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, bake).await, 0);

        // Monogatari Second Season (2013) counts all three before it.
        cache_entry_year(&db, second, 2013).await;
        insert_prequel_aired(&db, second, kuro, 4, Some(2012)).await;
        insert_prequel_aired(&db, kuro, nise, 11, Some(2012)).await;
        insert_prequel_aired(&db, nise, bake, 15, Some(2009)).await;
        assert_eq!(compute_cumulative_prior_episodes(&db, second).await, 30);
    }

    /// The year check needs both years; with either unknown the prequel
    /// counts.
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
        // 1: future slots only, from episode 7. 2: past slots only.
        // 3: first episode still to come. 4: no schedule.
        airing(1, 7, 3600).await;
        airing(1, 8, 608_400).await;
        airing(2, 2, -700_000).await;
        airing(2, 3, -90_000).await;
        airing(3, 1, 3600).await;

        let counts = aired_episode_counts(&db).await.expect("counts");
        assert_eq!(counts.get(&1), Some(&6));
        assert_eq!(counts.get(&2), Some(&3));
        assert_eq!(counts.get(&3), Some(&0));
        assert_eq!(counts.get(&4), None);
        for (sid, want) in [(1, Some(6)), (2, Some(3)), (3, Some(0)), (4, None)] {
            assert_eq!(aired_episode_count(&db, sid).await.expect("count"), want);
        }
        assert_eq!(scheduled_aired_bound(&db, 3).await.expect("bound"), Some(0));
        assert_eq!(scheduled_aired_bound(&db, 4).await.expect("bound"), None);
    }

    #[tokio::test]
    async fn what_can_be_out_of_a_series_that_has_not_started() {
        let db = test_pool().await;
        const HOUR: i64 = 3600;
        // No dates at all; a premiere days away; one in the next hours;
        // one an hour past, with the status not refreshed yet.
        seed_airing_series(&db, 1, &[(1, None)], &[]).await;
        seed_airing_series(&db, 2, &[], &[(1, 72 * HOUR)]).await;
        seed_airing_series(&db, 3, &[], &[(1, 6 * HOUR), (2, 174 * HOUR)]).await;
        seed_airing_series(&db, 4, &[], &[(1, -HOUR), (2, 167 * HOUR)]).await;
        for (id, out) in [(1, 0), (2, 0), (3, 1), (4, 1)] {
            for status in ["NOT_YET_RELEASED", "Not yet aired"] {
                assert_eq!(
                    out_before_start(&db, id, status).await,
                    Some(out),
                    "{id} {status}"
                );
            }
            // A started series is never held to its dates here.
            assert_eq!(out_before_start(&db, id, "RELEASING").await, None);
        }
    }

    /// A series with cached episode dates (days from today) and airing
    /// slots (seconds from now).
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

    /// An evening episode's Japan date arrives in UTC hours before its
    /// slot; it has not aired until the slot passes.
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

    /// A late-night episode airs on the UTC day before its Japan date.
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

    #[tokio::test]
    async fn the_next_airing_episode_bounds_a_series_with_no_dates() {
        let db = test_pool().await;
        seed_airing_series(&db, 1, &[], &[]).await;
        let through = |status: &'static str, next| {
            let db = db.clone();
            async move { aired_through(&db, 1, status, 12, next).await }
        };
        assert_eq!(through("RELEASING", Some(5)).await, Aired::Through(4));
        assert_eq!(through("RELEASING", Some(1)).await, Aired::Through(0));
        assert_eq!(through("RELEASING", None).await, Aired::Unknown);
        assert_eq!(through("NOT_YET_RELEASED", None).await, Aired::Through(0));
        assert_eq!(through("FINISHED", Some(5)).await, Aired::Through(12));
    }

    /// The shared count reads the cached next episode, so every page
    /// agrees for a series with no dates.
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

    #[tokio::test]
    async fn the_compact_episode_read_matches_the_row_read() {
        let db = test_pool().await;
        let sid = crate::test_support::seed_series(&db, 21, "One Piece").await;
        let episodes = vec![
            cached_ep(1, "Same", "Same", "Same", "Same", "1999-10-20", "jikan"),
            cached_ep(
                2,
                "Title",
                "Romaji",
                "English",
                "ネイティブ",
                "1999-11-17",
                "kitsu",
            ),
            cached_ep(3, "Title", "Title", "", "Native", "", "jikan"),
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

    /// MAL's list for Suzumiya Haruhi no Yuuutsu (2009) dates 14 of
    /// AniList's 28 episodes.
    #[test]
    fn an_ended_series_has_aired_every_episode_it_has() {
        for status in ["FINISHED", "FINISHED_AIRING", "CANCELLED"] {
            assert_eq!(aired_bound(status, 28, Some(14)), 28, "{status}");
            assert_eq!(aired_bound(status, 28, None), 28, "{status}");
        }
        assert_eq!(aired_bound("FINISHED", 12, Some(13)), 12);
        // No episode count known: the dated rows decide.
        assert_eq!(aired_bound("FINISHED", 0, Some(14)), 14);
        assert_eq!(aired_bound("FINISHED", 0, None), 0);
        assert_eq!(aired_bound("RELEASING", 28, Some(14)), 14);
        assert_eq!(aired_bound("HIATUS", 28, Some(14)), 14);
        // Nothing to go by: the total, unless not yet started.
        assert_eq!(aired_bound("RELEASING", 12, None), 12);
        assert_eq!(aired_bound("NOT_YET_RELEASED", 12, None), 0);
        assert_eq!(aired_bound("NOT_YET_RELEASED", 12, Some(2)), 2);
    }

    #[test]
    fn a_count_of_none_is_not_a_missing_count() {
        assert_eq!(aired_state("RELEASING", 12, Some(0)), Aired::Through(0));
        assert_eq!(aired_state("RELEASING", 12, None), Aired::Unknown);
        assert_eq!(aired_state("HIATUS", 0, None), Aired::Unknown);
        assert_eq!(aired_state("FINISHED", 12, None), Aired::Through(12));
        assert_eq!(aired_bound("RELEASING", 12, Some(0)), 0);
        assert_eq!(aired_bound("RELEASING", 0, Some(0)), 0);
        assert_eq!(aired_bound("RELEASING", 12, None), 12);
    }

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
    #[tokio::test]
    async fn an_episodes_slot_wins_over_the_providers_date() {
        use crate::services::datetime::parse_date;
        let db = test_pool().await;
        sqlx::query(
            "INSERT INTO series (id, anilist_id, title, folder_name) VALUES (1, 1, 't', '')",
        )
        .execute(&db)
        .await
        .expect("series");
        // 1: dated. 2: dated and in the schedule. 3 and 4: no usable date.
        // 5: in the schedule only.
        for (episode, aired) in [(1, "2024-07-03"), (2, "2024-07-10"), (3, "-"), (4, "")] {
            sqlx::query(
                "INSERT INTO series_episode_metadata (series_id, episode_number, aired)
                 VALUES (1, ?, ?)",
            )
            .bind(episode)
            .bind(aired)
            .execute(&db)
            .await
            .expect("dated");
        }
        // 2024-07-17 and 2024-08-07, both 14:00 UTC.
        for (episode, at) in [(2, 1_721_224_800_i64), (5, 1_723_039_200)] {
            sqlx::query(
                "INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (1, ?, ?)",
            )
            .bind(episode)
            .bind(at)
            .execute(&db)
            .await
            .expect("slot");
        }
        let want = [(1, "2024-07-03"), (2, "2024-07-17"), (5, "2024-08-07")]
            .into_iter()
            .map(|(episode, day)| (episode, parse_date(day).expect("a day")))
            .collect();
        assert_eq!(episode_air_dates(&db, 1).await.expect("dates"), want);
    }
}
