use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::models::log::LogCategory;
use crate::models::{
    artwork_cache, config, local_metadata, mal_entry_titles, metadata_cache, series,
};
use crate::services::{
    anibridge, anilist, anime_relations, artwork, datetime, jikan, kitsu, logger, numbering,
};

const MAX_RELATION_TREE_NODES: usize = 64;

/// How old a relation entry's cached copy may be before a refresh asks
/// its provider again. Under the 12-hour sweep interval, so an airing
/// entry is fetched on every scheduled sweep but not by a refresh shortly
/// after one.
const RELATION_FRESH_SECS: i64 = 6 * 60 * 60;

/// The same for a finished or cancelled entry (6 days).
///
/// Kept more than a sweep interval under the series page's "may be out of
/// date" banner (`METADATA_STALE_WARNING_DAYS`): a reused copy keeps its
/// `cached_at`, so at the banner's age it would warn of an outage that
/// isn't there.
const FINISHED_RELATION_FRESH_SECS: i64 = (metadata_cache::METADATA_STALE_WARNING_DAYS * 24
    - 2 * metadata_cache::METADATA_REFRESH_INTERVAL_HOURS)
    * 3600;
const _: () = assert!(
    FINISHED_RELATION_FRESH_SECS + metadata_cache::METADATA_REFRESH_INTERVAL_HOURS * 3600
        < metadata_cache::METADATA_STALE_WARNING_DAYS * 86400
);

/// Serializes the two library-wide sweeps (the 12h refresh and the manual
/// rebuild). Taken with `try_lock`: a rebuild click during a sweep answers
/// "already running" instead of sweeping the same rows twice.
pub static METADATA_SWEEP_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// `true` when `detail` is `tracked`'s own entry from the provider the
/// row is held under: AniList's detail with the row's AniList id, or,
/// for a MAL-sourced row (`anilist_id = -mal_id`), a detail carrying
/// the negative MAL sentinel (MAL's own, or Kitsu's found through the
/// MAL id mapping, which `fetch_live_detail_for_ids` restamps). Only
/// such a detail settles the series' numbering offset. See
/// `is_trustworthy_write` for the looser "write this data" gate.
///
/// A MAL-sourced row must not accept any detail: Kitsu's title search (the
/// last resort while MAL is down) is a fuzzy match under Kitsu's own
/// positive id, and would rewrite the row and be stored as its AniList id.
fn is_authoritative_detail(tracked: &series::Series, detail: &anilist::AnimeDetail) -> bool {
    if tracked.anilist_id <= 0 {
        return detail.id < 0;
    }
    detail.id > 0 && detail.id == tracked.anilist_id
}

/// The `LogCategory` of the provider that produced `detail`, so log rows
/// land under the right System → Logs filter.
///
/// - `detail.id < 0`: Jikan (the `-mal_id` sentinel). A MAL-sourced
///   series' Kitsu detail found by MAL id carries the same sentinel and is
///   filed here too: nothing on the detail tells them apart.
/// - `detail.id == tracked.anilist_id` (positive): AniList.
/// - any other positive id: Kitsu, whose ids can't collide with AL's.
///
/// `tracked.anilist_id` must be non-zero. `0` is external sync's
/// intermediate state during the MAL→AL merge and would misfile an
/// AniList answer as Kitsu.
pub(crate) fn provider_category_for_detail(
    tracked: &series::Series,
    detail: &anilist::AnimeDetail,
) -> LogCategory {
    debug_assert!(
        tracked.anilist_id != 0,
        "provider_category_for_detail requires a resolved tracked.anilist_id \
         (positive AL id or negative MAL sentinel); got 0, which is the \
         external-sync intermediate state and should never reach the \
         metadata sweep"
    );
    if detail.id < 0 {
        LogCategory::Jikan
    } else if detail.id > 0 && detail.id == tracked.anilist_id {
        LogCategory::AniList
    } else {
        LogCategory::Kitsu
    }
}

/// `true` when `detail` may be written to the row (core metadata,
/// relations, episode cache). Looser than `is_authoritative_detail`: a
/// MAL detail (`id = -mal_id`) is an exact lookup by id, so the refresh
/// writes it through during an AniList outage, unless AniList split the MAL
/// entry (`split_part_own_copy`). Kitsu's title-fuzz result
/// carries a positive Kitsu id that won't equal `tracked.anilist_id`, so
/// it is still refused (the sequel-mismatch defense).
fn is_trustworthy_write(tracked: &series::Series, detail: &anilist::AnimeDetail) -> bool {
    if is_authoritative_detail(tracked, detail) {
        return true;
    }
    detail.id < 0
}

/// AniList's last answer for `tracked`, when AniList split its MAL entry in
/// several. A refresh MAL or Kitsu answered keeps this: they know only the
/// whole MAL entry, whose title, count and status are no part's own, and
/// written onto each part they make the parts the same series to RSS.
///
/// `None` when the entry is not known to be split, or no copy of AniList's
/// is cached (there is nothing to keep).
async fn split_part_own_copy(
    db: &SqlitePool,
    tracked: &series::Series,
) -> Option<anilist::AnimeDetail> {
    let mal_id = tracked.mal_id.filter(|m| *m > 0)?;
    if tracked.anilist_id <= 0 {
        return None;
    }
    // The relations name the other part unless an earlier fallback replaced
    // them. The library's own rows and the stored MAL titles still tell then.
    let split = mal_entry_titles::is_split_member(db, tracked.anilist_id, Some(mal_id)).await
        || mal_entry_titles::age_secs(db, mal_id).await.is_some()
        || series::other_anilist_entry_on_mal_id(db, tracked.anilist_id, mal_id)
            .await
            .ok()
            .flatten()
            .is_some();
    if !split {
        return None;
    }
    let own = |row: Option<metadata_cache::CachedSeriesMetadata>| {
        row.map(|row| row.detail)
            .filter(|detail| detail.id == tracked.anilist_id)
    };
    let of_series = metadata_cache::get_by_series_id(db, tracked.id).await;
    if let Some(copy) = own(of_series.ok().flatten()) {
        return Some(copy);
    }
    // A row just added has none yet; a sibling's relation walk may have
    // cached the entry.
    let of_entry = metadata_cache::get_by_provider_id(db, tracked.anilist_id).await;
    own(of_entry.ok().flatten())
}

fn title_candidates_for_series(tracked: &series::Series) -> Vec<String> {
    let mut titles = vec![
        tracked.title.clone(),
        tracked.title_romaji.clone(),
        tracked.title_english.clone(),
        tracked.title_native.clone(),
    ];
    titles.retain(|t| !t.trim().is_empty());
    titles
}

/// A provider's answer for an entry. Kitsu's is marked because the
/// detail can't tell: found for a MAL-sourced entry it carries the
/// `-mal_id` sentinel as MAL's own does, but it names no relations.
struct LiveDetail {
    detail: anilist::AnimeDetail,
    from_kitsu: bool,
}

impl LiveDetail {
    fn anilist_or_mal(detail: anilist::AnimeDetail) -> Self {
        LiveDetail {
            detail,
            from_kitsu: false,
        }
    }

    fn kitsu(detail: anilist::AnimeDetail) -> Self {
        LiveDetail {
            detail,
            from_kitsu: true,
        }
    }
}

async fn fetch_live_detail(
    tracked: &series::Series,
    force_mal_fallback: bool,
) -> Result<LiveDetail, String> {
    fetch_live_detail_for_ids(
        tracked.anilist_id,
        tracked.mal_id,
        &title_candidates_for_series(tracked),
        tracked.episodes,
        force_mal_fallback,
    )
    .await
}

/// The MAL side of the provider chain for an entry known by its MAL id
/// alone: the MAL provider, then Kitsu through its MAL mapping. Never
/// AniList and never a title search, so the answer is the entry with
/// that id or an error, and its `id` is the MAL sentinel (`-mal_id`)
/// whichever of the two gave it.
pub async fn fetch_detail_by_mal_id(mal_id: i64) -> Result<anilist::AnimeDetail, String> {
    fetch_live_detail_for_ids(-mal_id, Some(mal_id), &[], None, true)
        .await
        .map(|live| live.detail)
}

async fn fetch_live_detail_for_ids(
    provider_id: i64,
    mal_id: Option<i64>,
    title_candidates: &[String],
    episode_count: Option<i32>,
    force_mal_fallback: bool,
) -> Result<LiveDetail, String> {
    // For an AniList entry (and no forced MAL), MAL stands in only when
    // AniList is down. A 429 or an active cooldown is an Err for the
    // caller to retry later: better stale AniList data than a MAL
    // approximation over it.
    //
    // Each provider's failure, in order. The final error leads with the
    // first, so an outage of all three doesn't read as "Kitsu returned no
    // matching anime".
    let mut failures: Vec<String> = Vec::new();
    if provider_id > 0 && !force_mal_fallback {
        if anilist::anilist_cooldown_active() {
            return Err(format!(
                "AniList rate-limit cooldown active for provider_id={} \
                 (no MAL/Kitsu fallback)",
                provider_id
            ));
        }
        match anilist::get_anime_detail_with_options(provider_id, mal_id, false).await {
            Ok(detail) => return Ok(LiveDetail::anilist_or_mal(detail)),
            Err(err) => {
                if anilist::is_rate_limit_error(&err) {
                    tracing::warn!(
                        target: "ryokan::metadata_sync",
                        provider_id,
                        mal_id = ?mal_id,
                        error = %err,
                        "AniList rate-limited (no MAL/Kitsu fallback)"
                    );
                    return Err(err);
                }
                tracing::warn!(
                    target: "ryokan::metadata_sync",
                    provider_id,
                    mal_id = ?mal_id,
                    error = %err,
                    "AniList detail fetch failed; falling back to MAL/Kitsu"
                );
                failures.push(err);
            }
        }
    }

    // `Some(0)` is the external-sync merge's "unknown" placeholder, not a
    // MAL id; Jikan answers it with 400 and the mapping lookup with nothing.
    if let Some(mid) = mal_id.filter(|m| *m > 0) {
        match jikan::get_anime_detail_cached(mid).await {
            Ok(detail) => return Ok(LiveDetail::anilist_or_mal(detail)),
            Err(err) => {
                tracing::warn!(
                    target: "ryokan::metadata_sync",
                    mal_id = mid,
                    error = %err,
                    "Jikan/MAL detail fetch failed; falling back to Kitsu"
                );
                failures.push(if failures.is_empty() {
                    err
                } else {
                    format!("MyAnimeList did not answer either: {err}")
                });
            }
        }

        // Kitsu's MAL mapping is one request and exact. Try it before the
        // title fuzz, which costs 1 to 4 requests and can match a sequel.
        match kitsu::get_anime_detail_by_mal_id(mid).await {
            Ok(Some(mut detail)) => {
                // For an entry known by its MAL id alone, the detail takes
                // the `-mal_id` sentinel: left as Kitsu's own positive id,
                // it would be stored as `series.anilist_id`. An AniList
                // entry's fallback keeps the Kitsu id so the trust checks
                // can tell it isn't that entry's own data.
                if provider_id <= 0 {
                    detail.id = -mid;
                }
                return Ok(LiveDetail::kitsu(detail));
            }
            Ok(None) => {
                tracing::debug!(
                    target: "ryokan::metadata_sync",
                    mal_id = mid,
                    "Kitsu has no mapping for this MAL id; falling back to title fuzz"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "ryokan::metadata_sync",
                    mal_id = mid,
                    error = %err,
                    "Kitsu mapping lookup failed; falling back to title fuzz"
                );
            }
        }
    }

    if !title_candidates.is_empty() {
        return kitsu::get_anime_detail_by_titles(title_candidates, None, episode_count)
            .await
            .map(LiveDetail::kitsu)
            .map_err(|err| {
                failures.push(if failures.is_empty() {
                    err
                } else {
                    format!("Kitsu had no answer either: {err}")
                });
                failures.join(". ")
            });
    }

    anilist::get_anime_detail_with_options(provider_id, mal_id, force_mal_fallback)
        .await
        .map(LiveDetail::anilist_or_mal)
}

fn preferred_title_for_log(detail: &anilist::AnimeDetail) -> &str {
    if !detail.title_english.trim().is_empty() {
        &detail.title_english
    } else if !detail.title_romaji.trim().is_empty() {
        &detail.title_romaji
    } else {
        &detail.title_native
    }
}

fn episode_needs_kitsu_backfill<F>(ep_count: i32, mut has_jikan_title: F) -> bool
where
    F: FnMut(i32) -> bool,
{
    if ep_count <= 1 {
        return false;
    }

    (1..=ep_count).any(|ep_num| !has_jikan_title(ep_num))
}

/// Which episode provider gave its whole list. One that was not asked had
/// nothing to add and counts as having answered.
#[derive(Clone, Copy)]
struct Answered {
    mal: bool,
    kitsu: bool,
}

impl Answered {
    fn all(self) -> bool {
        self.mal && self.kitsu
    }
}

/// `cache_id` is the AniList id the list is cached under: the tracked
/// series' own during a fallback refresh, whose `detail` is the MAL or
/// Kitsu one (`id = -mal_id`). The list goes through
/// [`keep_stored_episodes`] before it replaces a stored one.
async fn build_episode_cache(
    db: &SqlitePool,
    cache_id: i64,
    detail: &anilist::AnimeDetail,
    force_kitsu_fallback: bool,
) -> (Vec<local_metadata::CachedEpisodeMetadata>, Answered) {
    let mal_eps = fetch_mal_episodes(db, detail).await;
    let split = mal_entry_split(db, cache_id, detail.id_mal).await;
    merge_episode_cache(db, detail, force_kitsu_fallback, mal_eps, split).await
}

/// The MAL entry's episode list (Jikan's episode cache, else Tenrai),
/// in the MAL entry's numbering, and whether MAL answered for all of it.
/// Not asked for a one-episode movie, special, OVA or ONA.
async fn fetch_mal_episodes(
    db: &SqlitePool,
    detail: &anilist::AnimeDetail,
) -> (HashMap<i32, jikan::EpisodeInfo>, bool) {
    let episodic_format = !matches!(detail.format.as_str(), "MOVIE" | "SPECIAL" | "OVA" | "ONA");
    if episodic_format || detail.effective_episode_count() > 1 {
        jikan::fetch_episode_list_for_detail(db, detail).await
    } else {
        (HashMap::new(), true)
    }
}

/// The rest of [`build_episode_cache`], from the MAL list `mal_eps`
/// ([`fetch_mal_episodes`]) and the entry's [`mal_entry_split`]: the
/// Kitsu backfill and one row per episode. An episode no provider lists
/// has the source `series`.
async fn merge_episode_cache(
    db: &SqlitePool,
    detail: &anilist::AnimeDetail,
    force_kitsu_fallback: bool,
    (mal_eps, mal_answered): (HashMap<i32, jikan::EpisodeInfo>, bool),
    split: i32,
) -> (Vec<local_metadata::CachedEpisodeMetadata>, Answered) {
    // The effective count, so an airing series with no AniList count
    // (One Piece) still gets rows from `nextAiringEpisode - 1`; without them
    // monitoring has no episodes.
    let ep_count = detail.effective_episode_count();

    // Jikan and Kitsu list the MAL entry's episodes. For a later part of
    // an entry AniList split, AniList episode `e` is MAL's `e + split`
    // (Steel Ball Run 2nd - 3rd STAGE's episode 1 is MAL 61469's episode 2).
    let mut jikan_eps =
        shift_mal_episodes(mal_eps, split, |e: &mut jikan::EpisodeInfo| &mut e.title);

    // AniList gives a show on a break neither a count nor a next episode.
    // MAL lists what has aired, so its last episode is the count. Not
    // Kitsu's list (it runs past what has aired), and not for an entry that
    // hasn't started.
    let ep_count = if ep_count == 0 && !local_metadata::not_started(&detail.status) {
        jikan_eps
            .keys()
            .copied()
            .filter(|n| anilist::plausible_episode_count((*n).into()).is_some())
            .max()
            .unwrap_or(0)
    } else {
        ep_count
    };

    let should_try_kitsu = ep_count > 1
        && (force_kitsu_fallback
            || episode_needs_kitsu_backfill(ep_count, |ep_num| {
                jikan_eps
                    .get(&ep_num)
                    .map(|info| !info.title.trim().is_empty())
                    .unwrap_or(false)
            }));

    let (kitsu_eps, kitsu_answered) = if should_try_kitsu {
        let (episodes, answered) = kitsu::fetch_episode_list_fallback(db, detail.id_mal).await;
        let own = shift_mal_episodes(episodes, split, |e: &mut kitsu::EpisodeInfo| &mut e.title);
        (own, answered)
    } else {
        (HashMap::new(), true)
    };
    // Log when Kitsu supplies titles, so a series wearing another
    // provider's titles has a line explaining it. Quiet when Kitsu had
    // nothing, so relation entries with no mapping don't spam the log.
    if !kitsu_eps.is_empty() {
        let reason = if force_kitsu_fallback {
            "forced"
        } else {
            "mal_empty"
        };
        logger::info(
            db,
            LogCategory::Kitsu,
            &format!(
                "Episode titles for {} came from Kitsu",
                preferred_title_for_log(detail)
            ),
            &format!(
                "mal_id={:?}, reason={}, kitsu_episodes={}, jikan_episodes={}",
                detail.id_mal,
                reason,
                kitsu_eps.len(),
                jikan_eps.len()
            ),
        )
        .await;
    }

    let mut merged = Vec::new();
    for ep_num in 1..=ep_count {
        let fallback_title = if ep_count <= 1 {
            if !detail.title_english.trim().is_empty() {
                detail.title_english.clone()
            } else if !detail.title_romaji.trim().is_empty() {
                detail.title_romaji.clone()
            } else {
                detail.title_native.clone()
            }
        } else {
            String::new()
        };

        let local = if force_kitsu_fallback {
            kitsu_eps
                .get(&ep_num)
                .map(|kitsu| {
                    (
                        if !kitsu.title.trim().is_empty() {
                            kitsu.title.clone()
                        } else {
                            fallback_title.clone()
                        },
                        kitsu.aired.clone(),
                        "kitsu".to_string(),
                    )
                })
                .or_else(|| {
                    jikan_eps.get(&ep_num).map(|j| {
                        (
                            if !j.title.trim().is_empty() {
                                j.title.clone()
                            } else {
                                fallback_title.clone()
                            },
                            j.aired.clone(),
                            "jikan".to_string(),
                        )
                    })
                })
        } else {
            jikan_eps
                .remove(&ep_num)
                .map(|j| {
                    (
                        if !j.title.trim().is_empty() {
                            j.title
                        } else {
                            fallback_title.clone()
                        },
                        j.aired,
                        "jikan".to_string(),
                    )
                })
                .or_else(|| {
                    kitsu_eps.get(&ep_num).map(|kitsu| {
                        (
                            if !kitsu.title.trim().is_empty() {
                                kitsu.title.clone()
                            } else {
                                fallback_title.clone()
                            },
                            kitsu.aired.clone(),
                            "kitsu".to_string(),
                        )
                    })
                })
        };

        let (title, aired, source) =
            local.unwrap_or((fallback_title.clone(), String::new(), "series".to_string()));
        merged.push(local_metadata::CachedEpisodeMetadata {
            episode_number: ep_num,
            title: title.clone(),
            title_romaji: title.clone(),
            title_english: title.clone(),
            title_native: title,
            aired,
            source,
        });
    }

    let answered = Answered {
        mal: mal_answered,
        kitsu: kitsu_answered,
    };
    (merged, answered)
}

/// Completes `merged` from the `stored` list it is about to replace: an
/// episode no provider listed keeps its stored title and air date when the
/// provider they came from could not be asked. Imports take their names
/// from this list, and nothing renames them later. What that provider no
/// longer lists goes (a corrected MAL id).
///
/// With no known count MAL's list is the count, so while MAL fails the
/// stored episodes past the end of `merged` stay too.
fn keep_stored_episodes(
    merged: &mut Vec<local_metadata::CachedEpisodeMetadata>,
    answered: Answered,
    mut stored: HashMap<i32, local_metadata::CachedEpisodeMetadata>,
    detail: &anilist::AnimeDetail,
) {
    let provider_failed = |source: &str| match source {
        "jikan" => !answered.mal,
        "kitsu" => !answered.kitsu,
        _ => false,
    };
    for row in merged.iter_mut().filter(|row| row.source == "series") {
        if let Some(kept) = stored
            .remove(&row.episode_number)
            .filter(|kept| provider_failed(&kept.source))
        {
            *row = kept;
        }
    }
    if !answered.mal && count_unknown(detail) {
        let listed = merged.len() as i32;
        let mut past_the_end: Vec<_> = stored
            .into_values()
            .filter(|row| row.episode_number > listed)
            .collect();
        past_the_end.sort_by_key(|row| row.episode_number);
        merged.extend(past_the_end);
    }
}

/// How far into its MAL entry the AniList entry `anilist_id` starts: the
/// episodes of the earlier parts AniList split out of the same MAL entry
/// (`local_metadata::split_prior_episodes`, read from cached relations),
/// else the library row's stored split when the relations are a fallback
/// provider's (MAL's name no AniList entry), else 0. A fact about MAL's
/// episode list, so no TVDB confirmation is needed.
pub(crate) async fn mal_entry_split(db: &SqlitePool, anilist_id: i64, mal_id: Option<i64>) -> i32 {
    if anilist_id <= 0 {
        return 0;
    }
    if let Some(split) = local_metadata::split_prior_episodes(db, anilist_id, mal_id).await {
        return split;
    }
    match series::get_by_anilist_id(db, anilist_id).await {
        Ok(Some(row))
            if numbering::OffsetSource::from_str(&row.cumulative_offset_source)
                == numbering::OffsetSource::Split =>
        {
            row.cumulative_prior_episodes.max(0)
        }
        _ => 0,
    }
}

/// How long a split MAL entry's stored titles stand before a refresh asks
/// MAL again. The parts of one entry share the row.
const MAL_ENTRY_TITLES_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;

/// The MAL entry titles to store: romaji, then English. Never synonyms:
/// RSS reads each stored title as a full alias, and a short one ("SBR")
/// would match inside unrelated release titles.
fn mal_entry_title_list(detail: &anilist::AnimeDetail) -> Vec<String> {
    vec![detail.title_romaji.clone(), detail.title_english.clone()]
}

/// When AniList split the series' MAL entry
/// (`mal_entry_titles::is_split_member`), store that MAL entry's own
/// titles: release groups follow the MAL entry, and no AniList part
/// carries its names.
///
/// - A MAL detail of the entry already is its titles. Its relations name
///   no AniList entry, so a row stored by an earlier AniList refresh
///   stands as proof of the split.
/// - An AniList detail fetches the titles unless the stored row is
///   younger than [`MAL_ENTRY_TITLES_MAX_AGE_SECS`].
/// - Any other detail (Kitsu) means MAL just failed: nothing is fetched.
///
/// A failed fetch or write is a debug line and the stored titles stay.
async fn store_split_mal_entry_titles(
    db: &SqlitePool,
    anilist_id: i64,
    mal_id: Option<i64>,
    detail: &anilist::AnimeDetail,
    authoritative_detail: bool,
) {
    let Some(mal_id) = mal_id.filter(|m| *m > 0) else {
        return;
    };
    if anilist_id <= 0 {
        return;
    }
    let stored_age = mal_entry_titles::age_secs(db, mal_id).await;
    let in_hand = detail.id < 0 && detail.id_mal == Some(mal_id);
    let member = mal_entry_titles::is_split_member(db, anilist_id, Some(mal_id)).await
        || (in_hand && stored_age.is_some());
    if !member {
        return;
    }
    let titles = if in_hand {
        mal_entry_title_list(detail)
    } else {
        if !authoritative_detail
            || stored_age.is_some_and(|age| age < MAL_ENTRY_TITLES_MAX_AGE_SECS)
        {
            return;
        }
        match jikan::get_anime_titles(mal_id).await {
            Ok((romaji, english)) => vec![romaji, english],
            Err(e) => {
                tracing::debug!(
                    target: "ryokan::metadata_sync",
                    anilist_id,
                    mal_id,
                    "MAL titles for a split entry not fetched: {e}"
                );
                return;
            }
        }
    };
    if let Err(e) = mal_entry_titles::set(db, mal_id, &titles).await {
        tracing::debug!(
            target: "ryokan::metadata_sync",
            anilist_id,
            mal_id,
            "MAL titles for a split entry not stored: {e}"
        );
    }
}

/// Renumber a MAL-numbered episode list into a split part's own
/// numbering: MAL episode `split + e` becomes `e`, and the earlier parts'
/// episodes drop out. A provider's placeholder title (`Episode 9`, what
/// Kitsu lists for an untitled episode) names the MAL number, so it is
/// renumbered with it.
pub(crate) fn shift_mal_episodes<T>(
    episodes: HashMap<i32, T>,
    split: i32,
    title: impl Fn(&mut T) -> &mut String,
) -> HashMap<i32, T> {
    if split <= 0 {
        return episodes;
    }
    episodes
        .into_iter()
        .filter(|(n, _)| *n > split)
        .map(|(n, mut info)| {
            let own = n - split;
            let t = title(&mut info);
            if t.trim() == format!("Episode {n}") {
                *t = format!("Episode {own}");
            }
            (own, info)
        })
        .collect()
}

async fn cache_provider_detail(
    db: &SqlitePool,
    cache_provider_id: i64,
    detail: &anilist::AnimeDetail,
    force_kitsu_fallback: bool,
) -> Result<(), String> {
    if cache_provider_id == 0 {
        return Ok(());
    }

    cache_provider_entry(db, cache_provider_id, detail).await?;
    let (mut merged, answered) =
        build_episode_cache(db, cache_provider_id, detail, force_kitsu_fallback).await;
    if !answered.all() {
        let stored = local_metadata::get_episode_map_for_provider(db, cache_provider_id)
            .await
            .map_err(|e| e.to_string())?;
        keep_stored_episodes(&mut merged, answered, stored, detail);
    }
    local_metadata::replace_episode_metadata_for_provider(db, cache_provider_id, &merged)
        .await
        .map_err(|e| e.to_string())?;

    // No artwork here: this runs for every entry of a relation tree (21 MB
    // for one large franchise). An entry outside the library gets its art
    // when its page is viewed (`artwork::cache_provider_images_on_view`).
    Ok(())
}

/// `cache_provider_detail` without the episode list: the entry's detail
/// and its relations.
async fn cache_provider_entry(
    db: &SqlitePool,
    cache_provider_id: i64,
    detail: &anilist::AnimeDetail,
) -> Result<(), String> {
    metadata_cache::upsert_provider(db, cache_provider_id, detail.id_mal, detail)
        .await
        .map_err(|e| e.to_string())?;
    local_metadata::replace_relations_for_provider(db, cache_provider_id, detail)
        .await
        .map_err(|e| e.to_string())
}

/// The cached detail of relation entry `id` when the walk may use it
/// instead of asking its provider: always for an entry this sweep cached
/// (`sweep_cached`), and outside a rebuild for a cached copy that
/// - is the entry's own, not a fallback provider's answer under its id,
/// - is younger than [`RELATION_FRESH_SECS`] (or
///   [`FINISHED_RELATION_FRESH_SECS`] once finished),
/// - and was cached by a walk, as its episode list shows. A page view
///   caches the detail alone, without the relations the offset walks read.
async fn reusable_detail(
    db: &SqlitePool,
    id: i64,
    rebuild: bool,
    sweep_cached: &HashSet<i64>,
) -> Option<anilist::AnimeDetail> {
    let cached_this_sweep = sweep_cached.contains(&id);
    if rebuild && !cached_this_sweep {
        return None;
    }
    let row = metadata_cache::get_by_provider_id(db, id)
        .await
        .ok()
        .flatten()?;
    if row.detail.id != id {
        return None;
    }
    if cached_this_sweep {
        return Some(row.detail);
    }
    let max_age = if row.detail.is_finished() {
        FINISHED_RELATION_FRESH_SECS
    } else {
        RELATION_FRESH_SECS
    };
    let fresh =
        datetime::sqlite_age_secs(&row.cached_at).is_some_and(|age| (0..max_age).contains(&age));
    if !fresh
        || !metadata_cache::provider_has_episodes(db, id)
            .await
            .unwrap_or(false)
    {
        return None;
    }
    Some(row.detail)
}

/// Whether entry `id`'s relation rows name a neighbor its cached `copy`
/// does not. A neighbor's write puts the reverse edge into `id`'s rows, so
/// such a copy predates the neighbor (a newly announced sequel) and
/// writing it would drop that edge: the walk asks again instead. A one-way
/// relation looks the same and costs one request a sweep.
async fn copy_misses_a_neighbor(db: &SqlitePool, id: i64, copy: &anilist::AnimeDetail) -> bool {
    let Ok(rows) = local_metadata::get_relations_for_provider(db, id).await else {
        return true;
    };
    rows.iter()
        .any(|row| !copy.relations.iter().any(|rel| rel.id == row.id))
}

/// Logs a series taking its offset from the anime-relations file, so
/// System → Logs shows why a `- 105` release imports as episode 7.
pub async fn log_rule_offset(
    db: &SqlitePool,
    tracked: &series::Series,
    rule: &anime_relations::Offset,
) {
    logger::info(
        db,
        LogCategory::AniList,
        &format!(
            "Absolute-numbering offset for {} set from anime-relations: {}",
            tracked.title, rule.episodes
        ),
        &format!(
            "series_id={}, anilist_id={}, mal_id={:?}, source_anilist_id={:?}, source_mal_id={:?}",
            tracked.id, tracked.anilist_id, tracked.mal_id, rule.source.anilist, rule.source.mal
        ),
    )
    .await;
}

/// What a metadata refresh does with the offset decision
/// ([`plan_offset_write`]).
#[derive(Debug, PartialEq)]
pub(crate) enum OffsetPlan {
    /// Leave the stored offset, source and season as they are.
    Keep,
    /// Store this offset and its source.
    Write(i32, anime_relations::OffsetSource),
    /// Store the TV walk's answer (`anime_relations::walk_only`).
    Walk,
}

/// The refresh writer's rule for `series.cumulative_prior_episodes`,
/// given the decision point's answer (`None`: a split was found but the
/// TVDB mappings that confirm one are not loaded), whether the detail
/// came from AniList, and what is stored:
///
/// - A curated rule is written whatever the detail's provider: it does
///   not read relations.
/// - A fallback provider's detail (MAL / Kitsu) replaced the AniList
///   relation rows the split and the walk read, so it never overwrites a
///   known offset (an AniList outage would reset every sequel to 0).
/// - An undecided split keeps a stored split, and otherwise stores the
///   walk, so a TV sequel's offset isn't held back by mappings that
///   failed to load.
pub(crate) fn plan_offset_write(
    decision: Option<(i32, anime_relations::OffsetSource)>,
    authoritative_detail: bool,
    stored_known: bool,
    stored_split: bool,
) -> OffsetPlan {
    match decision {
        Some((offset, source @ anime_relations::OffsetSource::Rule(_))) => {
            OffsetPlan::Write(offset, source)
        }
        _ if !authoritative_detail && stored_known => OffsetPlan::Keep,
        Some((offset, source)) => OffsetPlan::Write(offset, source),
        None if stored_split => OffsetPlan::Keep,
        None => OffsetPlan::Walk,
    }
}

/// Logs a series starting to count on from the parts AniList split out of
/// its MAL entry: its releases read absolute only from then on, so this
/// explains why `- 01` no longer matches.
pub async fn log_split_offset(db: &SqlitePool, tracked: &series::Series, offset: i32) {
    logger::info(
        db,
        LogCategory::AniList,
        &format!(
            "Episode numbering for {} continues its MAL entry: offset {}",
            tracked.title, offset
        ),
        &format!(
            "series_id={}, anilist_id={}, mal_id={:?}, previous_offset={}, previous_source={:?}",
            tracked.id,
            tracked.anilist_id,
            tracked.mal_id,
            tracked.cumulative_prior_episodes,
            tracked.cumulative_offset_source
        ),
    )
    .await;
}

/// Stores the split offset for every library series that lacks it: a
/// cache-only pass of the decision point's split step, run at boot once
/// the TVDB mappings load, so a split part reads its releases right
/// before its next refresh. Rows with a curated rule are left to the
/// refresh. Returns how many rows changed.
pub async fn apply_split_offsets(db: &SqlitePool) -> usize {
    let Ok(rows) = series::get_all(db).await else {
        return 0;
    };
    let mut changed = 0;
    for row in rows {
        if row.anilist_id <= 0 || row.mal_id.is_none_or(|m| m <= 0) {
            continue;
        }
        // A curated rule outranks a split and is left to the refresh.
        let Some((split, source @ anime_relations::OffsetSource::Split { tvdb_season })) =
            anime_relations::cumulative_prior_episodes(db, row.anilist_id, row.mal_id).await
        else {
            continue;
        };
        let tag_season = Some(numbering::TagSeason {
            season: tvdb_season,
            prior: split,
        });
        if split == row.cumulative_prior_episodes
            && row.cumulative_offset_source == numbering::OffsetSource::Split.as_str()
            && row.tag_season() == tag_season
        {
            continue;
        }
        // The relations the split was read from are AniList's own rows
        // (a MAL-sourced relation has no positive AniList id to walk).
        if series::update_cumulative_prior_episodes(
            db,
            row.id,
            split,
            source.stored(),
            tag_season,
            true,
        )
        .await
        .is_ok()
        {
            log_split_offset(db, &row, split).await;
            changed += 1;
        }
    }
    changed
}

/// Stores the TVDB season each library series starts part-way into
/// (`anibridge::tag_season`) where the row says otherwise: a cache-only
/// pass run at boot once the TVDB mappings load, beside
/// [`apply_split_offsets`] (whose rows it leaves alone), so a series reads
/// its TVDB tags right before its next refresh. Returns how many rows
/// changed.
pub async fn apply_tag_seasons(db: &SqlitePool) -> usize {
    let Ok(rows) = series::get_all(db).await else {
        return 0;
    };
    let mut changed = 0;
    for row in rows {
        let source = numbering::OffsetSource::from_str(&row.cumulative_offset_source);
        if source == numbering::OffsetSource::Split {
            continue;
        }
        let Some(tag_season) =
            crate::services::anibridge::tag_season(row.anilist_id, row.cumulative_prior_episodes)
                .await
        else {
            continue;
        };
        if tag_season == row.tag_season() {
            continue;
        }
        if series::update_cumulative_prior_episodes(
            db,
            row.id,
            row.cumulative_prior_episodes,
            source,
            tag_season,
            false,
        )
        .await
        .is_ok()
        {
            changed += 1;
        }
    }
    changed
}

/// Makes sure a rule's source entry is in `provider_metadata_cache`, so
/// the search path reads its titles (`anime_relations::source_titles`)
/// without asking AniList. Rules exist for entries AniList doesn't link
/// (Dragon Ball Kai for Kai 2014), so the source may not be cached as a
/// PREQUEL. Soft-fails: no franchise aliases until the next refresh.
pub async fn hydrate_rule_source(
    db: &SqlitePool,
    series_provider_id: i64,
    rule: &anime_relations::Offset,
    force_kitsu_fallback: bool,
) {
    let Some(source_id) = rule.source.anilist else {
        return;
    };
    if source_id == series_provider_id {
        return;
    }
    match metadata_cache::get_by_provider_id(db, source_id).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => {
            tracing::debug!(
                target: "ryokan::metadata_sync",
                "anime-relations source {source_id} cache read failed: {e}"
            );
            return;
        }
    }
    match anilist::get_anime_detail(source_id).await {
        Ok(detail) => {
            if let Err(e) =
                cache_provider_detail(db, source_id, &detail, force_kitsu_fallback).await
            {
                tracing::debug!(
                    target: "ryokan::metadata_sync",
                    "anime-relations source {source_id} cache write failed: {e}"
                );
            }
        }
        Err(e) => {
            tracing::debug!(
                target: "ryokan::metadata_sync",
                "anime-relations source {source_id} fetch failed: {e}"
            );
        }
    }
}

/// Walks and caches the relation tree under `root_provider_id`, whose own
/// entry the caller has just cached. Entries in `sweep_cached` (which
/// gains each one cached here), and outside a `rebuild` fresh ones, are
/// read from the cache instead; their relations are still walked and
/// written, so the walk leaves the same relation rows. Returns false when
/// some relative couldn't be read.
async fn hydrate_relation_tree(
    db: &SqlitePool,
    root_provider_id: i64,
    root_detail: &anilist::AnimeDetail,
    force_mal_fallback: bool,
    force_kitsu_fallback: bool,
    rebuild: bool,
    sweep_cached: &mut HashSet<i64>,
) -> bool {
    // The AniList and MAL trees are never mixed: the root's provider picks
    // the mode (positive id AniList, negative MAL), and MAL entries in an
    // AniList walk would add MAL-only siblings (JoJo Part 6 is 3 entries on
    // MAL, 2 on AniList). Rate-limited AniList relations are deferred and
    // retried, never replaced by MAL.
    const MAX_AL_RETRY_ROUNDS: usize = 3;
    const COOLDOWN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    // Cap on cooldown waits across all retry rounds of one walk. Uncapped,
    // three rounds of AniList's 300 s cooldown could hold a manual rebuild
    // for 15 minutes. What is left goes to the next refresh.
    const MAX_HYDRATION_WAIT_TOTAL: std::time::Duration = std::time::Duration::from_secs(300);

    if root_provider_id == 0 {
        return true;
    }

    let mal_mode = force_mal_fallback || root_detail.id < 0;
    // False once a relative couldn't be read: the relation rows (and any
    // offset summed over them) are then short of the tree.
    let mut whole = true;

    let mut seen: HashSet<i64> = HashSet::new();
    let mut queue: VecDeque<(i64, Option<i64>)> = VecDeque::new();
    let mut deferred: VecDeque<(i64, Option<i64>)> = VecDeque::new();
    queue.push_back((root_provider_id, root_detail.id_mal));
    seen.insert(root_provider_id);
    let mut processed = 0usize;
    let mut al_round = 0usize;
    let mut total_cooldown_wait = std::time::Duration::ZERO;

    loop {
        // Ids already sent in a batch this round. The batch runs when the
        // walk reaches an id not yet in it, so each BFS level goes out in
        // `Page(media(id_in:[]))` requests and the per-id fetch below is a
        // DETAIL_CACHE hit.
        let mut prefetched: HashSet<i64> = HashSet::new();
        // Details of prefetched ids the walk reads from the cache
        // (`reusable_detail`), taken out of the batch. At most one level.
        let mut reusable: HashMap<i64, anilist::AnimeDetail> = HashMap::new();

        while let Some((provider_id, mal_id)) = queue.pop_front() {
            if processed >= MAX_RELATION_TREE_NODES {
                break;
            }

            // Skipped in MAL mode (Jikan has no batch endpoint) and when
            // AL is in cooldown (the batch helper would short-circuit).
            if !mal_mode
                && provider_id > 0
                && provider_id != root_provider_id
                && !prefetched.contains(&provider_id)
                && !anilist::anilist_cooldown_active()
            {
                let budget = MAX_RELATION_TREE_NODES - processed;
                let level: Vec<i64> = std::iter::once(provider_id)
                    .chain(
                        queue
                            .iter()
                            .map(|(id, _)| *id)
                            .filter(|id| *id > 0 && *id != root_provider_id),
                    )
                    .filter(|id| !prefetched.contains(id))
                    .take(budget)
                    .collect();
                prefetched.extend(level.iter().copied());
                let mut to_fetch = Vec::with_capacity(level.len());
                for id in level {
                    match reusable_detail(db, id, rebuild, sweep_cached).await {
                        Some(detail) => {
                            reusable.insert(id, detail);
                        }
                        None => to_fetch.push(id),
                    }
                }
                let pending_ids = anilist::ids_without_fresh_detail(&to_fetch).await;
                if !pending_ids.is_empty()
                    && let Err(e) = anilist::get_anime_details_batch(&pending_ids).await
                {
                    // Best-effort: the per-id loop below still fetches,
                    // and defers on a cooldown the batch recorded.
                    tracing::debug!(
                        target: "ryokan::metadata_sync",
                        error = %e,
                        "AniList batch prefetch failed; falling back to per-id"
                    );
                }
            }

            // The root was cached by the caller. A reused entry's detail
            // and episode list are not written again.
            let mut reused = if provider_id == root_provider_id {
                None
            } else if prefetched.contains(&provider_id) {
                reusable.remove(&provider_id)
            } else {
                reusable_detail(db, provider_id, rebuild, sweep_cached).await
            };
            // Checked here, not at the prefetch: an entry of this level
            // written before it may have named it.
            if let Some(copy) = &reused
                && !sweep_cached.contains(&provider_id)
                && copy_misses_a_neighbor(db, provider_id, copy).await
            {
                reused = None;
            }
            let (detail, fetched) = if provider_id == root_provider_id {
                (Cow::Borrowed(root_detail), false)
            } else if let Some(detail) = reused {
                (Cow::Owned(detail), false)
            } else {
                match fetch_live_detail_for_ids(
                    provider_id,
                    mal_id,
                    &Vec::new(),
                    None,
                    force_mal_fallback,
                )
                .await
                {
                    // Not cached: the empty relation list would delete
                    // the entry's rows, and with them the link through
                    // which a search finds the franchise's other seasons.
                    Ok(live) if live.from_kitsu => {
                        whole = false;
                        continue;
                    }
                    Ok(live) => (Cow::Owned(live.detail), true),
                    Err(err) => {
                        // Only AniList rate limits are worth retrying.
                        if anilist::is_rate_limit_error(&err) && !mal_mode {
                            deferred.push_back((provider_id, mal_id));
                        } else {
                            whole = false;
                        }
                        continue;
                    }
                }
            };

            // On AniList's tree, MAL stood in for this entry. Its
            // relations name no AniList entry, so written under the
            // AniList id they would cut every walk through it short (a
            // third season's offset fell to the second's count). An
            // AniList copy already cached stays.
            if fetched && !mal_mode && provider_id > 0 && detail.id != provider_id {
                whole = false;
                let own_copy = metadata_cache::get_by_provider_id(db, provider_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|row| row.detail.id == provider_id);
                if own_copy {
                    continue;
                }
            }

            processed += 1;
            if fetched {
                if cache_provider_detail(db, provider_id, &detail, force_kitsu_fallback)
                    .await
                    .is_ok()
                    && detail.id == provider_id
                {
                    sweep_cached.insert(provider_id);
                }
            } else if provider_id != root_provider_id {
                // Relations are written anyway, in walk order: writing an
                // entry's relations drops the reverse edges its neighbors
                // wrote into its rows, and only the neighbor writing its own
                // puts them back.
                let _ =
                    local_metadata::replace_relations_for_provider(db, provider_id, &detail).await;
            }

            for related in &detail.relations {
                let id_valid = if mal_mode {
                    related.id != 0
                } else {
                    related.id > 0
                };
                if id_valid
                    && matches!(related.media_type.as_str(), "ANIME" | "MUSIC")
                    && seen.insert(related.id)
                {
                    queue.push_back((related.id, related.id_mal));
                }
            }
        }

        let wait_budget_exhausted = total_cooldown_wait >= MAX_HYDRATION_WAIT_TOTAL;
        if deferred.is_empty() || al_round >= MAX_AL_RETRY_ROUNDS || wait_budget_exhausted {
            // Whatever is still deferred waits for the next refresh.
            if !deferred.is_empty() {
                whole = false;
                tracing::warn!(
                    target: "ryokan::metadata_sync",
                    root_provider_id,
                    dropped = deferred.len(),
                    retry_rounds = al_round,
                    cooldown_wait_secs = total_cooldown_wait.as_secs(),
                    wait_budget_exhausted,
                    "relation hydration left {} relations unfetched after AniList \
                     retry budget exhausted; next sweep will retry",
                    deferred.len()
                );
            }
            break;
        }

        let wait_start = std::time::Instant::now();
        let remaining_budget = MAX_HYDRATION_WAIT_TOTAL.saturating_sub(total_cooldown_wait);
        while anilist::anilist_cooldown_active() {
            // Budget spent: the outer loop drops what is deferred.
            if wait_start.elapsed() >= remaining_budget {
                break;
            }
            tokio::time::sleep(COOLDOWN_POLL_INTERVAL).await;
        }
        total_cooldown_wait += wait_start.elapsed();

        queue.append(&mut deferred);
        al_round += 1;
    }
    whole
}

/// `rebuild` (the manual rebuild) asks every provider again, whatever is
/// cached. It takes no lesser answer for it: what may be written is
/// `is_trustworthy_write`'s call either way.
///
/// `sweep_cached`: the entries the running sweep has cached
/// (`hydrate_relation_tree`); gains this series' own entry.
async fn refresh_series_metadata_inner(
    db: &SqlitePool,
    tracked: &series::Series,
    force_mal_fallback: bool,
    rebuild: bool,
    sweep_cached: &mut HashSet<i64>,
) -> Result<anilist::AnimeDetail, String> {
    let LiveDetail {
        mut detail,
        from_kitsu,
    } = fetch_live_detail(tracked, force_mal_fallback).await?;
    let authoritative_detail = is_authoritative_detail(tracked, &detail);
    let trustworthy_write = is_trustworthy_write(tracked, &detail);
    // Kitsu's answer for a MAL-sourced series updates its record, which
    // keeps the relations MAL named. The provider copy, since a series just
    // added may be cached only as another's relative.
    if from_kitsu
        && trustworthy_write
        && let Ok(Some(cached)) = metadata_cache::get_by_provider_id(db, tracked.anilist_id).await
        && cached.detail.id == detail.id
    {
        detail.relations = cached.detail.relations;
    }
    let standin_count = detail.episodes.filter(|n| *n > 0);
    keep_own_episode_count(db, tracked, &mut detail).await;

    // The manual rebuild promises a re-fetch: expire this series' Jikan
    // episode cache (a `__RYOKAN_EMPTY__` row would otherwise stand for its
    // 7-day TTL) and drop Kitsu's remembered mapping answer. Relatives stay
    // cache-driven. Not when Kitsu had to answer: MAL has just failed.
    if rebuild
        && !from_kitsu
        && let Some(mid) = detail.id_mal.filter(|m| *m > 0)
    {
        kitsu::forget_mal_mapping(mid);
        if let Err(err) = jikan::invalidate_episode_cache(db, mid).await {
            tracing::warn!(
                target: "ryokan::metadata_sync",
                series_id = tracked.id,
                mal_id = mid,
                "failed to expire the Jikan episode cache before rebuild: {err}"
            );
        }
    }

    // The rebuild re-asks the image hosts too, ignoring their freshness
    // times. An unchanged image is still not downloaded.
    if rebuild && let Err(err) = artwork_cache::ask_again_for_series(db, tracked.id).await {
        tracing::warn!(
            target: "ryokan::metadata_sync",
            series_id = tracked.id,
            "failed to clear the artwork freshness times before rebuild: {err}"
        );
    }

    let force_kitsu_fallback = config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|cfg| cfg.force_kitsu_fallback)
        .unwrap_or(false);

    // The id the row is held under, which a refresh never changes: a
    // MAL-sourced row stays `-mal_id` until `series::upsert` promotes it.
    // Everything below is cached under this id, never `detail.id` (which
    // could be Kitsu's own).
    let stored_anilist_id = tracked.anilist_id;

    // Never a Kitsu answer for an AniList series, the one its MAL id finds
    // included. Kitsu's details name no relations, and written here they
    // would delete the links to the other seasons, which are what lets a
    // search turn another season's release away. Nor MAL's whole entry onto
    // a part AniList split off it.
    let split_part = if authoritative_detail {
        None
    } else {
        split_part_own_copy(db, tracked).await
    };
    if split_part.is_none() && trustworthy_write {
        let primary_title = if !detail.title_english.trim().is_empty() {
            &detail.title_english
        } else {
            &detail.title_romaji
        };
        series::refresh_core_metadata(
            db,
            tracked.id,
            series::SeriesCore {
                anilist_id: stored_anilist_id,
                mal_id: detail.id_mal,
                title: primary_title,
                title_romaji: &detail.title_romaji,
                title_english: &detail.title_english,
                title_native: &detail.title_native,
                cover_url: &detail.cover_url,
                format: &detail.format,
                status: &detail.status,
                episodes: detail.episodes,
                season_year: detail.season_year,
                end_year: detail.end_year,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        series::set_is_adult(db, tracked.id, detail.is_adult)
            .await
            .map_err(|e| e.to_string())?;

        metadata_cache::upsert(db, tracked.id, stored_anilist_id, detail.id_mal, &detail)
            .await
            .map_err(|e| e.to_string())?;

        // Genres for the library filter. Best-effort: the cache above is
        // the source, and the next refresh rewrites this.
        if let Err(e) =
            crate::models::series_genres::replace_for_series(db, tracked.id, &detail.genres).await
        {
            tracing::warn!(
                "series_genres::replace_for_series failed for series_id={}: {e}",
                tracked.id
            );
        }

        artwork::cache_series_detail_artwork(db, tracked.id, &detail).await;
        for related in detail
            .relations
            .iter()
            .filter(|r| matches!(r.media_type.as_str(), "ANIME" | "MUSIC"))
        {
            artwork::cache_relation_artwork(
                db,
                tracked.id,
                related.id,
                related.id_mal,
                &related.cover_url,
            )
            .await;
        }

        // Kitsu's answer says nothing about relations, so the rows stand.
        if !from_kitsu {
            local_metadata::replace_relations_for_series(db, tracked.id, &detail)
                .await
                .map_err(|e| e.to_string())?;
        }
        if stored_anilist_id != 0 {
            if from_kitsu {
                metadata_cache::upsert_provider(db, stored_anilist_id, detail.id_mal, &detail)
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                cache_provider_entry(db, stored_anilist_id, &detail).await?;
            }
        }
        // Built before the walk: the walk asks Tenrai for each relative,
        // and a 429 there arms the Jikan cooldown, which would leave a new
        // series' list empty until the next refresh.
        let mal_eps = fetch_mal_episodes(db, &detail).await;
        let split = mal_entry_split(db, stored_anilist_id, detail.id_mal).await;
        let (mut merged, answered) =
            merge_episode_cache(db, &detail, force_kitsu_fallback, mal_eps.clone(), split).await;
        if !answered.all() {
            let stored = local_metadata::get_episode_map_for_series(db, tracked.id)
                .await
                .map_err(|e| e.to_string())?;
            keep_stored_episodes(&mut merged, answered, stored, &detail);
        }
        write_own_episode_lists(
            db,
            tracked.id,
            stored_anilist_id,
            &detail,
            &merged,
            sweep_cached,
        )
        .await?;
        // Relations kept past Kitsu's answer are not walked: MAL has just
        // failed, and Kitsu's answers for the relatives are not cached. The
        // tree then counts as missing a relative.
        let whole_tree = if from_kitsu && !detail.relations.is_empty() {
            false
        } else {
            hydrate_relation_tree(
                db,
                stored_anilist_id,
                &detail,
                force_mal_fallback,
                force_kitsu_fallback,
                rebuild,
                sweep_cached,
            )
            .await
        };

        // The absolute-numbering offset (rule, then split, then PREQUEL
        // walk). After `hydrate_relation_tree`, so the cache covers the
        // whole chain. `None`: a split was found but the TVDB mappings that
        // confirm it aren't loaded.
        let decision = anime_relations::cumulative_prior_episodes(
            db,
            stored_anilist_id,
            detail.id_mal.or(tracked.mal_id),
        )
        .await;
        // A fallback detail's relations replaced the AniList rows above,
        // so its walk must not overwrite an offset already known.
        let stored_known = series::absolute_offset_if_known(db, tracked.id)
            .await
            .ok()
            .flatten()
            .is_some();
        let stored_split = numbering::OffsetSource::from_str(&tracked.cumulative_offset_source)
            == numbering::OffsetSource::Split;
        // Likewise for a tree missing a relative: the sums come up short.
        let offset_authoritative = authoritative_detail && whole_tree;
        let write =
            match plan_offset_write(decision, offset_authoritative, stored_known, stored_split) {
                OffsetPlan::Keep => None,
                OffsetPlan::Write(cumulative, source) => Some((cumulative, source)),
                OffsetPlan::Walk => Some(anime_relations::walk_only(db, stored_anilist_id).await),
            };
        if let Some((cumulative, offset_source)) = write {
            // With nothing before it the walk ends where it starts, however
            // much of the rest of the tree is missing.
            let starts_the_chain = authoritative_detail
                && cumulative == 0
                && !local_metadata::has_earlier_entry(db, stored_anilist_id).await;
            let offset_known = matches!(offset_source, anime_relations::OffsetSource::Rule(_))
                || offset_authoritative
                || starts_the_chain;
            let tag_season = offset_source
                .tag_season_to_store(tracked, stored_anilist_id, cumulative)
                .await;
            if let Err(err) = series::update_cumulative_prior_episodes(
                db,
                tracked.id,
                cumulative,
                offset_source.stored(),
                tag_season,
                offset_known,
            )
            .await
            {
                tracing::warn!(
                    target: "ryokan::metadata_sync",
                    series_id = tracked.id,
                    "failed to persist cumulative_prior_episodes: {err}"
                );
            } else {
                match offset_source {
                    anime_relations::OffsetSource::Rule(rule) => {
                        if cumulative != tracked.cumulative_prior_episodes {
                            log_rule_offset(db, tracked, &rule).await;
                        }
                        hydrate_rule_source(db, stored_anilist_id, &rule, force_kitsu_fallback)
                            .await;
                    }
                    anime_relations::OffsetSource::Split { .. }
                        if cumulative != tracked.cumulative_prior_episodes || !stored_split =>
                    {
                        log_split_offset(db, tracked, cumulative).await;
                    }
                    _ => {}
                }
            }
        }

        // After the relation writes above, which `is_split_member` reads.
        store_split_mal_entry_titles(
            db,
            stored_anilist_id,
            detail.id_mal.or(tracked.mal_id),
            &detail,
            authoritative_detail,
        )
        .await;

        // The walk can move the split the list was built at (a third part
        // counts the first only once the second's relations are cached).
        // Renumbered from the MAL list in hand, with no request. Nothing is
        // kept from the stored list here: its numbers are the old split's.
        let split_now = mal_entry_split(db, stored_anilist_id, detail.id_mal).await;
        if split_now != split {
            let (merged, _) =
                merge_episode_cache(db, &detail, force_kitsu_fallback, mal_eps, split_now).await;
            write_own_episode_lists(
                db,
                tracked.id,
                stored_anilist_id,
                &detail,
                &merged,
                sweep_cached,
            )
            .await?;
        }

        if !authoritative_detail {
            logger::info(
                db,
                provider_category_for_detail(tracked, &detail),
                &format!(
                    "Rebuilt cached metadata from fallback source for {}",
                    tracked.title
                ),
                &format!(
                    "provider_detail_id={}, preserved_anilist_id={}, mal_id={:?}",
                    detail.id, tracked.anilist_id, detail.id_mal
                ),
            )
            .await;
        }
    } else {
        logger::info(
            db,
            LogCategory::AniList,
            &if split_part.is_some() {
                format!(
                    "Keeping AniList's data for {}: AniList splits its MyAnimeList entry",
                    tracked.title
                )
            } else {
                format!("Preserving cached AniList relations for {}", tracked.title)
            },
            &format!(
                "degraded provider detail id={} anilist_id={}",
                detail.id, tracked.anilist_id
            ),
        )
        .await;
        // The MAL entry's titles are what its releases go by.
        if split_part.is_some() {
            store_split_mal_entry_titles(
                db,
                stored_anilist_id,
                detail.id_mal.or(tracked.mal_id),
                &detail,
                false,
            )
            .await;
        }
        // Rebuild the episode list only from the series' own entry under
        // another provider. A title match's list is some other entry's,
        // and Missing / Future Episodes are decided from its dates. A split
        // part's list has the part's own length.
        if answers_for_mal_id(tracked, &detail) {
            // Listed at the part's own count where AniList's copy names it,
            // else at the provider's own: MAL's titles are not asked for
            // when an ONA has one episode, and a part of a longer entry
            // would lose its own.
            let entry = split_part.unwrap_or_else(|| anilist::AnimeDetail {
                episodes: standin_count.or(detail.episodes),
                ..detail.clone()
            });
            let (mut merged, answered) =
                build_episode_cache(db, stored_anilist_id, &entry, force_kitsu_fallback).await;
            if !answered.all() {
                let stored = local_metadata::get_episode_map_for_series(db, tracked.id)
                    .await
                    .map_err(|e| e.to_string())?;
                keep_stored_episodes(&mut merged, answered, stored, &entry);
            }
            // Kitsu keeps as one entry what AniList splits, and the series
            // page shows every episode listed here: end the list at the
            // series' own count.
            if let Some(count) = tracked.episodes.filter(|n| *n > 0) {
                merged.retain(|ep| ep.episode_number <= count);
            }
            if !(merged.is_empty() && count_unknown(&entry)) {
                local_metadata::replace_episode_metadata(db, tracked.id, &merged)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }

    Ok(detail)
}

/// Writes a series' episode list, and the same list under its entry
/// (`stored_anilist_id`) unless that id is 0. The entry counts as
/// cached this sweep when `detail` is its own.
async fn write_own_episode_lists(
    db: &SqlitePool,
    series_id: i64,
    stored_anilist_id: i64,
    detail: &anilist::AnimeDetail,
    merged: &[local_metadata::CachedEpisodeMetadata],
    sweep_cached: &mut HashSet<i64>,
) -> Result<(), String> {
    // Nothing known is no reason to drop the stored list: monitoring
    // counts a series with no count by it.
    if merged.is_empty() && count_unknown(detail) {
        return Ok(());
    }
    if stored_anilist_id != 0 {
        local_metadata::replace_episode_metadata_for_provider(db, stored_anilist_id, merged)
            .await
            .map_err(|e| e.to_string())?;
        if detail.id == stored_anilist_id {
            sweep_cached.insert(stored_anilist_id);
        }
    }
    local_metadata::replace_episode_metadata(db, series_id, merged)
        .await
        .map_err(|e| e.to_string())
}

/// True for an entry that has started and whose detail gives neither
/// an episode count nor a next episode to count back from.
fn count_unknown(detail: &anilist::AnimeDetail) -> bool {
    detail.effective_episode_count() == 0 && !local_metadata::not_started(&detail.status)
}

/// True when `detail` is the entry `tracked` names by its MAL id: a
/// fallback provider's answer to a lookup by that id (Kitsu's mapping),
/// as opposed to Kitsu's title search, whose match carries no MAL id
/// and may be the show's sequel or its specials.
fn answers_for_mal_id(tracked: &series::Series, detail: &anilist::AnimeDetail) -> bool {
    detail
        .id_mal
        .is_some_and(|mid| mid > 0 && tracked.mal_id == Some(mid))
}

/// Give the MAL entry's detail the series' own episode count, when it
/// stands in for the series' AniList entry and can't tell it: MAL has no
/// count while an entry airs, and where AniList split the entry its count
/// is all the parts' (Steel Ball Run 1st STAGE is one episode of 12). The
/// count then written to the row would list the other parts' episodes, and
/// Wanted would search for them.
///
/// Called before the refresh replaces the relations that show the split.
/// The MAL entry's titles are stored here for that reason: they are what
/// still shows it at the next refresh (`store_split_mal_entry_titles`).
async fn keep_own_episode_count(
    db: &SqlitePool,
    tracked: &series::Series,
    detail: &mut anilist::AnimeDetail,
) {
    let Some(own) = tracked.episodes.filter(|n| *n > 0) else {
        return;
    };
    let Some(mal_id) = tracked.mal_id else {
        return;
    };
    if tracked.anilist_id <= 0
        || is_authoritative_detail(tracked, detail)
        || !answers_for_mal_id(tracked, detail)
    {
        return;
    }
    let mut split = mal_entry_titles::is_split(db, mal_id).await;
    if !split && mal_entry_titles::is_split_member(db, tracked.anilist_id, Some(mal_id)).await {
        split = true;
        if detail.id < 0
            && let Err(e) = mal_entry_titles::set(db, mal_id, &mal_entry_title_list(detail)).await
        {
            tracing::debug!(
                target: "ryokan::metadata_sync",
                anilist_id = tracked.anilist_id,
                mal_id,
                "MAL titles for a split entry not stored: {e}"
            );
        }
    }
    if split || detail.episodes.is_none_or(|n| n <= 0) {
        detail.episodes = Some(own);
    }
}

pub async fn refresh_series_metadata(
    db: &SqlitePool,
    tracked: &series::Series,
    force_mal_fallback: bool,
) -> Result<anilist::AnimeDetail, String> {
    refresh_series_metadata_inner(db, tracked, force_mal_fallback, false, &mut HashSet::new()).await
}

/// Sweep driver for the manual rebuild (`rebuild_artifacts`) and the
/// periodic refresh.
///
/// A series AniList rate-limits is deferred, not failed: after the main
/// pass the sweep waits out the cooldown and retries, up to
/// `MAX_RETRY_ROUNDS`. Anything still deferred then counts as failed.
///
/// Returns how many series succeeded, were kept and failed. Kept: a
/// rebuild found nothing it may write (only Kitsu answered), so the
/// series' records stand as they were.
async fn run_metadata_sweep(
    db: &SqlitePool,
    rebuild_artifacts: bool,
) -> Result<(usize, usize, usize), String> {
    const MAX_RETRY_ROUNDS: usize = 3;
    const COOLDOWN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    // Sustained bursts trip AniList's rate limit even under its per-minute
    // average; a second between series has stayed under it in practice.
    const INTER_SERIES_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
    // Cap on cooldown waits across all retry rounds. In a sustained
    // outage other callers re-arm the cooldown faster than it clears, and
    // the wait would never end.
    const MAX_COOLDOWN_WAIT_TOTAL: std::time::Duration = std::time::Duration::from_secs(300);

    let sweep_label = if rebuild_artifacts {
        "Cached metadata rebuild"
    } else {
        "Metadata refresh"
    };
    let per_series_fail_label = if rebuild_artifacts {
        "Failed to rebuild cached metadata"
    } else {
        "Metadata refresh failed"
    };

    // Held for the whole sweep, retry rounds included.
    let _sweep_guard = METADATA_SWEEP_LOCK
        .try_lock()
        .map_err(|_| format!("{} is already running", sweep_label))?;

    // Without them a sweep due at startup stores AniList's own count for
    // the first series, its episode 0 included.
    anibridge::wait_if_expected().await;

    let tracked = match series::get_all(db).await {
        Ok(items) => items,
        Err(err) => {
            logger::error(
                db,
                LogCategory::AniList,
                &format!("{} sweep failed", sweep_label),
                &err.to_string(),
            )
            .await;
            return Ok((0, 0, 1));
        }
    };

    let force_mal_fallback = crate::models::config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.force_mal_fallback)
        .unwrap_or(false);

    let mut succeeded = 0usize;
    let mut kept = 0usize;
    let mut failed = 0usize;
    let mut deferred: Vec<series::Series> = Vec::new();
    // Entries cached so far in this sweep, so an entry several series'
    // trees share is cached once.
    let mut sweep_cached: HashSet<i64> = HashSet::new();

    let should_defer = |tracked: &series::Series| -> bool {
        anilist::anilist_cooldown_active() && tracked.anilist_id > 0 && !force_mal_fallback
    };

    let total = tracked.len();
    for (idx, tracked) in tracked.into_iter().enumerate() {
        if should_defer(&tracked) {
            deferred.push(tracked);
            if idx + 1 < total {
                tokio::time::sleep(INTER_SERIES_DELAY).await;
            }
            continue;
        }

        match refresh_series_metadata_inner(
            db,
            &tracked,
            force_mal_fallback,
            rebuild_artifacts,
            &mut sweep_cached,
        )
        .await
        {
            Ok(detail) if rebuild_artifacts && !is_trustworthy_write(&tracked, &detail) => {
                kept += 1;
            }
            Ok(detail) => {
                succeeded += 1;
                if rebuild_artifacts {
                    logger::info(
                        db,
                        provider_category_for_detail(&tracked, &detail),
                        &format!("Rebuilt cached metadata for {}", tracked.title),
                        &format!(
                            "provider_id={}, anilist_id={}, mal_id={:?}, episodes={:?}",
                            detail.id, tracked.anilist_id, detail.id_mal, detail.episodes
                        ),
                    )
                    .await;
                }
            }
            Err(err) => {
                // This call may have been the 429 that armed the cooldown.
                if should_defer(&tracked) {
                    deferred.push(tracked);
                } else {
                    failed += 1;
                    logger::warn(
                        db,
                        LogCategory::AniList,
                        &format!("{} for {}", per_series_fail_label, tracked.title),
                        &err,
                    )
                    .await;
                }
            }
        }
        if idx + 1 < total {
            tokio::time::sleep(INTER_SERIES_DELAY).await;
        }
    }

    let mut round = 0;
    let mut total_cooldown_wait = std::time::Duration::ZERO;
    while !deferred.is_empty() && round < MAX_RETRY_ROUNDS {
        if anilist::anilist_cooldown_active() {
            let remaining_budget = MAX_COOLDOWN_WAIT_TOTAL.saturating_sub(total_cooldown_wait);
            if remaining_budget.is_zero() {
                logger::warn(
                    db,
                    LogCategory::AniList,
                    &format!(
                        "{}: cooldown wait budget exhausted with {} series still deferred; \
                         marking remaining as failed",
                        sweep_label,
                        deferred.len()
                    ),
                    "",
                )
                .await;
                break;
            }
            logger::info(
                db,
                LogCategory::AniList,
                &format!(
                    "{}: waiting for AniList cooldown ({} series deferred, retry round {})",
                    sweep_label,
                    deferred.len(),
                    round + 1
                ),
                "",
            )
            .await;
            let wait_start = std::time::Instant::now();
            while anilist::anilist_cooldown_active() {
                if wait_start.elapsed() >= remaining_budget {
                    break;
                }
                tokio::time::sleep(COOLDOWN_POLL_INTERVAL).await;
            }
            total_cooldown_wait += wait_start.elapsed();
        }

        let to_retry = std::mem::take(&mut deferred);
        let total = to_retry.len();
        for (idx, tracked) in to_retry.into_iter().enumerate() {
            match refresh_series_metadata_inner(
                db,
                &tracked,
                force_mal_fallback,
                rebuild_artifacts,
                &mut sweep_cached,
            )
            .await
            {
                Ok(detail) if rebuild_artifacts && !is_trustworthy_write(&tracked, &detail) => {
                    kept += 1;
                }
                Ok(detail) => {
                    succeeded += 1;
                    if rebuild_artifacts {
                        logger::info(
                            db,
                            provider_category_for_detail(&tracked, &detail),
                            &format!("Rebuilt cached metadata for {}", tracked.title),
                            &format!(
                                "provider_id={}, anilist_id={}, mal_id={:?}, episodes={:?}",
                                detail.id, tracked.anilist_id, detail.id_mal, detail.episodes
                            ),
                        )
                        .await;
                    }
                }
                Err(err) => {
                    if should_defer(&tracked) {
                        deferred.push(tracked);
                    } else {
                        failed += 1;
                        logger::warn(
                            db,
                            LogCategory::AniList,
                            &format!("{} for {}", per_series_fail_label, tracked.title),
                            &err,
                        )
                        .await;
                    }
                }
            }
            if idx + 1 < total {
                tokio::time::sleep(INTER_SERIES_DELAY).await;
            }
        }
        round += 1;
    }

    if !deferred.is_empty() {
        failed += deferred.len();
        for tracked in &deferred {
            logger::warn(
                db,
                LogCategory::AniList,
                &format!(
                    "{} skipped after {} retry rounds: {}",
                    sweep_label, MAX_RETRY_ROUNDS, tracked.title
                ),
                "AniList still rate-limited; will retry on next sweep",
            )
            .await;
        }
    }

    // A rebuild always logs a summary; a refresh only when it did something.
    if rebuild_artifacts || succeeded > 0 || failed > 0 {
        let detail = if rebuild_artifacts {
            format!("rebuilt={succeeded}, skipped={kept}, failed={failed}")
        } else {
            format!("refreshed={}, failed={}", succeeded, failed)
        };
        logger::info(
            db,
            LogCategory::AniList,
            &format!("{} sweep complete", sweep_label),
            &detail,
        )
        .await;
    }

    Ok((succeeded, kept, failed))
}

/// Series rebuilt, skipped (`run_metadata_sweep`'s kept) and failed.
/// `Err` only when another sweep holds `METADATA_SWEEP_LOCK`; per-series
/// failures are counted in the tuple, not surfaced as `Err`.
pub async fn rebuild_cached_metadata_for_all(
    db: &SqlitePool,
) -> Result<(usize, usize, usize), String> {
    run_metadata_sweep(db, true).await
}

/// Same `Err` contract as `rebuild_cached_metadata_for_all`.
pub async fn refresh_all_series_metadata(db: &SqlitePool) -> Result<(usize, usize), String> {
    let (refreshed, _, failed) = run_metadata_sweep(db, false).await?;
    Ok((refreshed, failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The refresh writer's rule. A rule always writes; a fallback
    /// detail never overwrites a known offset; an undecided split keeps a
    /// stored split and otherwise stores the walk.
    #[test]
    fn plan_offset_write_follows_the_writer_rules() {
        use anime_relations::OffsetSource as Src;
        let rule = anime_relations::offset_for(20958, None).expect("AoT S2 rule");
        let split = Src::Split { tvdb_season: 6 };
        // AniList detail: the decision is written, an undecided one walks.
        assert_eq!(
            plan_offset_write(Some((1, split)), true, true, false),
            OffsetPlan::Write(1, split)
        );
        assert_eq!(
            plan_offset_write(None, true, false, false),
            OffsetPlan::Walk
        );
        assert_eq!(plan_offset_write(None, true, true, true), OffsetPlan::Keep);
        // Fallback detail: a known offset stays, an unknown one is written.
        assert_eq!(
            plan_offset_write(Some((0, Src::Walk)), false, true, false),
            OffsetPlan::Keep
        );
        assert_eq!(
            plan_offset_write(Some((0, Src::Walk)), false, false, false),
            OffsetPlan::Write(0, Src::Walk)
        );
        assert_eq!(plan_offset_write(None, false, true, true), OffsetPlan::Keep);
        // A rule reads no relations: written whatever the provider.
        assert_eq!(
            plan_offset_write(Some((25, Src::Rule(rule))), false, true, true),
            OffsetPlan::Write(25, Src::Rule(rule))
        );
    }

    /// The title shift reads the split from the relations the refresh
    /// wrote, and from the stored row when a fallback provider's
    /// relations replaced them.
    #[tokio::test]
    async fn mal_entry_split_reads_relations_then_the_stored_split() {
        let db = crate::test_support::in_memory_pool().await;
        assert_eq!(mal_entry_split(&db, 210482, Some(61469)).await, 0);
        sqlx::query(
            "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, related_mal_id, episodes, format, relation_type, media_type) \
             VALUES (210482, 190327, 61469, 1, 'ONA', 'PREQUEL', 'ANIME')",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(mal_entry_split(&db, 210482, Some(61469)).await, 1);
        // An unconfirmed split (no TVDB placement) still shifts titles:
        // MAL's episode list is the MAL entry's whatever groups do.
        sqlx::query("DELETE FROM provider_relations_cache")
            .execute(&db)
            .await
            .unwrap();
        let id = crate::test_support::seed_series(&db, 210482, "SBR").await;
        series::update_cumulative_prior_episodes(
            &db,
            id,
            1,
            numbering::OffsetSource::Split,
            Some(numbering::TagSeason {
                season: 6,
                prior: 1,
            }),
            true,
        )
        .await
        .unwrap();
        assert_eq!(mal_entry_split(&db, 210482, Some(61469)).await, 1);
        assert_eq!(mal_entry_split(&db, -61469, Some(61469)).await, 0);
    }

    /// The boot pass stores a confirmed split for a series written
    /// before the source existed, and leaves an unconfirmed one alone.
    #[tokio::test]
    async fn apply_split_offsets_stores_a_confirmed_split_only() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let second = crate::test_support::seed_series(&db, 210482, "SBR 2nd - 3rd STAGE").await;
        let seal = crate::test_support::seed_series(&db, 185729, "Throne of Seal 3").await;
        for (id, mal) in [(second, 61469), (seal, 52684)] {
            sqlx::query("UPDATE series SET mal_id = ? WHERE id = ?")
                .bind(mal)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        for (owner, prequel, mal, episodes) in
            [(210482, 190327, 61469, 1), (185729, 153499, 52684, 130)]
        {
            sqlx::query(
                "INSERT INTO provider_relations_cache \
                 (provider_id, related_provider_id, related_mal_id, episodes, format, relation_type, media_type) \
                 VALUES (?, ?, ?, ?, 'ONA', 'PREQUEL', 'ANIME')",
            )
            .bind(owner)
            .bind(prequel)
            .bind(mal)
            .bind(episodes)
            .execute(&db)
            .await
            .unwrap();
        }
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[(210482, 262954, 6, Some(1))])
            .await;
        assert_eq!(apply_split_offsets(&db).await, 1);
        let row = series::get_by_id(&db, second).await.unwrap().unwrap();
        assert_eq!(row.cumulative_prior_episodes, 1);
        assert_eq!(row.cumulative_offset_source, "split");
        assert_eq!(
            series::absolute_offset_if_known(&db, second).await.unwrap(),
            Some(1)
        );
        let row = series::get_by_id(&db, seal).await.unwrap().unwrap();
        assert_eq!(row.cumulative_prior_episodes, 0);
        // A second pass has nothing left to do.
        assert_eq!(apply_split_offsets(&db).await, 0);
    }

    /// The boot pass stores the TVDB season each entry starts part-way into
    /// and how far, which is not how many episodes the show has before it,
    /// and clears one the mappings no longer bear out. A writer keeps what
    /// is stored while the mappings are not loaded.
    #[tokio::test]
    async fn apply_tag_seasons_stores_where_the_mappings_start_an_entry_in_its_season() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let tag = |season, prior| Some(numbering::TagSeason { season, prior });
        // (AniList id, offset, source, stored season, expected)
        let rows = [
            (142838, 12, "rule", None, tag(1, 12)),
            // 38 episodes before it in the show, 13 in its season.
            (119661, 38, "rule", None, tag(2, 13)),
            // No TV season before it.
            (210032, 0, "walk", None, tag(1, 13)),
            // Two starts in one season: the offset says which.
            (108891, 13, "rule", None, tag(1, 13)),
            (103302, 0, "walk", None, None),
            (20751, 12, "rule", None, None),
            // The season's own start.
            (20474, 26, "walk", None, None),
            (20799, 24, "rule", Some(3), tag(2, 25)),
            (99999, 24, "rule", Some(3), None),
            // Specials are no season to count on in.
            (99998, 3, "walk", None, None),
        ];
        for (id, offset, source, season, _) in &rows {
            let id = crate::test_support::seed_series(&db, *id, "Show").await;
            sqlx::query(
                "UPDATE series SET cumulative_prior_episodes = ?, cumulative_offset_source = ?, \
                 cumulative_offset_season = ? WHERE id = ?",
            )
            .bind(offset)
            .bind(source)
            .bind(season)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        }
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[
            (142838, 405920, 1, Some(12)),
            (119661, 305089, 2, Some(13)),
            (210032, 467753, 1, Some(13)),
            (108891, 358181, 1, Some(0)),
            (108891, 358181, 1, Some(13)),
            (103302, 358181, 1, Some(0)),
            (103302, 358181, 1, Some(13)),
            (20751, 79214, 2, Some(0)),
            (20751, 79214, 2, Some(10)),
            (20474, 262954, 2, Some(0)),
            (20799, 262954, 2, Some(25)),
            (99998, 262954, 0, Some(3)),
        ])
        .await;

        assert_eq!(apply_tag_seasons(&db).await, 6);
        for (id, offset, source, _, expected) in &rows {
            let row = series::get_by_anilist_id(&db, *id).await.unwrap().unwrap();
            assert_eq!(row.tag_season(), *expected, "{id}");
            assert_eq!(row.cumulative_prior_episodes, *offset, "{id}");
            assert_eq!(row.cumulative_offset_source, *source, "{id}");
        }
        assert_eq!(apply_tag_seasons(&db).await, 0);

        crate::services::anibridge::clear_cache_for_tests().await;
        let row = series::get_by_anilist_id(&db, 119661)
            .await
            .unwrap()
            .unwrap();
        let walk = anime_relations::OffsetSource::Walk;
        assert_eq!(walk.tag_season_to_store(&row, 119661, 13).await, tag(2, 13));
    }

    /// A split part stores its MAL entry's romaji and English
    /// titles, never its synonyms. An AniList refresh fetches them (here
    /// from the seeded Jikan detail cache, so nothing reaches the network)
    /// at most once a week; a MAL detail is stored as it is; a Kitsu
    /// detail fetches nothing.
    #[tokio::test]
    async fn a_split_part_stores_its_mal_entry_titles() {
        // A MAL id no other test seeds: the Jikan detail cache is global.
        const MAL: i64 = 961_469;
        let db = crate::test_support::in_memory_pool().await;
        let mal_detail = |romaji: &str, english: &str, synonyms: &[&str]| {
            let mut d = detail_fixture(-MAL);
            d.id_mal = Some(MAL);
            d.title_romaji = romaji.into();
            d.title_english = english.into();
            d.synonyms = synonyms.iter().map(|s| s.to_string()).collect();
            d
        };
        let mut al_detail = detail_fixture(910_002);
        al_detail.id_mal = Some(MAL);
        al_detail.title_romaji = "SBR 2nd - 3rd STAGE".into();
        jikan::seed_detail_cache_for_tests(
            MAL,
            mal_detail(
                "Steel Ball Run: JoJo no Kimyou na Bouken",
                "STEEL BALL RUN JoJo's Bizarre Adventure",
                &["SBR"],
            ),
        )
        .await;

        // No split in the relations: nothing is stored.
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &al_detail, true).await;
        assert!(mal_entry_titles::all(&db).await.is_empty());

        sqlx::query(
            "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, related_mal_id, episodes, format, relation_type, media_type) \
             VALUES (910002, 910001, ?, 1, 'ONA', 'PREQUEL', 'ANIME')",
        )
        .bind(MAL)
        .execute(&db)
        .await
        .unwrap();
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &al_detail, true).await;
        let pool = &db;
        let stored = move || async move { mal_entry_titles::all(pool).await.remove(&MAL) };
        assert_eq!(
            stored().await.unwrap(),
            [
                "Steel Ball Run: JoJo no Kimyou na Bouken",
                "STEEL BALL RUN JoJo's Bizarre Adventure",
            ],
            "the synonym SBR is never stored"
        );

        // A fresh row is not fetched again; a week-old one is.
        jikan::seed_detail_cache_for_tests(MAL, mal_detail("Renamed", "", &[])).await;
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &al_detail, true).await;
        assert_eq!(stored().await.unwrap().len(), 2);
        sqlx::query("UPDATE mal_entry_titles SET cached_at = datetime('now', '-8 days')")
            .execute(&db)
            .await
            .unwrap();
        // A Kitsu detail (MAL just failed) fetches nothing, stale or not.
        let kitsu = detail_fixture(4242);
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &kitsu, false).await;
        assert_eq!(stored().await.unwrap().len(), 2);
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &al_detail, true).await;
        assert_eq!(stored().await.unwrap(), ["Renamed"]);

        // A MAL fallback refresh replaced the AniList relations with
        // MAL's; the stored row still marks the split, and the titles in
        // hand are stored without a fetch.
        sqlx::query("DELETE FROM provider_relations_cache")
            .execute(&db)
            .await
            .unwrap();
        let in_hand = mal_detail("Steel Ball Run", "STEEL BALL RUN JoJo", &["SBR"]);
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &in_hand, false).await;
        assert_eq!(
            stored().await.unwrap(),
            ["Steel Ball Run", "STEEL BALL RUN JoJo"]
        );
        // With no row and no split relation, a MAL detail proves nothing.
        sqlx::query("DELETE FROM mal_entry_titles")
            .execute(&db)
            .await
            .unwrap();
        store_split_mal_entry_titles(&db, 910_002, Some(MAL), &in_hand, false).await;
        assert!(stored().await.is_none());
        // A MAL-fallback row is never a split part.
        store_split_mal_entry_titles(&db, -MAL, Some(MAL), &in_hand, true).await;
        assert!(stored().await.is_none());

        jikan::clear_detail_cache_entry_for_tests(MAL).await;
    }

    /// A split part reads the MAL entry's episode `e + split` as
    /// its episode `e`; the earlier parts' episodes drop out.
    #[test]
    fn mal_episodes_shift_into_a_split_part_numbering() {
        let ep = |title: &str| jikan::EpisodeInfo {
            title: title.to_string(),
            aired: String::new(),
        };
        let mal: HashMap<i32, jikan::EpisodeInfo> = HashMap::from([
            (1, ep("Steel Ball Run")),
            (2, ep("The Sheriff's Request to Mountain Tim")),
            (7, ep("Tusk, Part 1")),
            (9, ep("Episode 9")),
        ]);
        fn title(e: &mut jikan::EpisodeInfo) -> &mut String {
            &mut e.title
        }
        let shifted = shift_mal_episodes(mal.clone(), 1, title);
        let titles: std::collections::BTreeMap<i32, &str> = shifted
            .iter()
            .map(|(n, e)| (*n, e.title.as_str()))
            .collect();
        assert_eq!(
            titles,
            std::collections::BTreeMap::from([
                (1, "The Sheriff's Request to Mountain Tim"),
                (6, "Tusk, Part 1"),
                // A placeholder names the MAL number; it moves with it.
                (8, "Episode 8"),
            ])
        );
        assert_eq!(shift_mal_episodes(mal.clone(), 0, title).len(), 4);
    }

    fn series_fixture(anilist_id: i64) -> series::Series {
        series::Series {
            is_adult: false,
            id: 1,
            anilist_id,
            mal_id: None,
            title: String::new(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: String::new(),
            episodes: None,
            season_year: None,
            end_year: None,
            folder_name: String::new(),
            monitor_mode: "all".into(),
            allow_upgrades: true,
            allow_pt_upgrades: false,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            only_groups: String::new(),
            cumulative_prior_episodes: 0,
            cumulative_offset_source: String::new(),
            cumulative_offset_season: None,
            cumulative_offset_season_prior: None,
            episode_numbering: String::new(),
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    fn mal_list(len: i32) -> HashMap<i32, jikan::EpisodeInfo> {
        (1..=len)
            .map(|n| {
                (
                    n,
                    jikan::EpisodeInfo {
                        title: format!("Listed {n}"),
                        aired: "2024-01-01".to_string(),
                    },
                )
            })
            .collect()
    }

    /// A show on a break has no count and no `nextAiringEpisode`: MAL's
    /// list gives the count.
    #[tokio::test]
    async fn an_entry_with_no_count_takes_the_episodes_mal_lists() {
        let db = crate::test_support::in_memory_pool().await;
        let mut detail = detail_fixture(101184);
        detail.format = "TV".to_string();
        detail.status = "HIATUS".to_string();
        let (merged, _) = merge_episode_cache(&db, &detail, false, (mal_list(20), true), 0).await;
        assert_eq!(merged.len(), 20);
        assert_eq!(merged[19].title, "Listed 20");

        // An entry that has not started has no episodes, whatever a
        // provider lists for it.
        detail.status = "NOT_YET_RELEASED".to_string();
        let (merged, _) = merge_episode_cache(&db, &detail, false, (mal_list(3), true), 0).await;
        assert!(merged.is_empty());
    }

    /// A show on a break has no count, so MAL's list is its length. When
    /// MAL fails, its last list may be shorter than the stored one.
    #[test]
    fn a_list_a_provider_failed_on_keeps_the_stored_episodes_past_its_end() {
        let row = |n: i32, title: &str, source: &str| local_metadata::CachedEpisodeMetadata {
            episode_number: n,
            title: title.to_string(),
            title_romaji: title.to_string(),
            title_english: title.to_string(),
            title_native: title.to_string(),
            aired: String::new(),
            source: source.to_string(),
        };
        let stored = || {
            (1..=14)
                .map(|n| (n, row(n, if n == 13 { "" } else { "Stored" }, "kitsu")))
                .collect::<HashMap<_, _>>()
        };
        let last_known = || {
            (1..=12)
                .map(|n| match n {
                    12 => row(n, "", "series"),
                    _ => row(n, "Listed", "jikan"),
                })
                .collect::<Vec<_>>()
        };
        let mut detail = detail_fixture(101186);
        detail.format = "TV".to_string();
        detail.status = "HIATUS".to_string();

        let mut merged = last_known();
        let none = Answered {
            mal: false,
            kitsu: false,
        };
        keep_stored_episodes(&mut merged, none, stored(), &detail);
        let titles: Vec<(i32, &str)> = merged
            .iter()
            .map(|ep| (ep.episode_number, ep.title.as_str()))
            .collect();
        assert_eq!(titles.len(), 14);
        assert_eq!(
            titles[10..],
            [(11, "Listed"), (12, "Stored"), (13, ""), (14, "Stored")]
        );

        // MAL answered: its list is the count, and Kitsu's title stays.
        let kitsu_failed = Answered {
            mal: true,
            kitsu: false,
        };
        let mut merged = last_known();
        keep_stored_episodes(&mut merged, kitsu_failed, stored(), &detail);
        assert_eq!(merged.len(), 12);
        assert_eq!(merged[11].title, "Stored");
        // A title of MAL's own that MAL no longer lists goes.
        let mut merged = last_known();
        let from_mal = HashMap::from([(12, row(12, "Stored", "jikan"))]);
        keep_stored_episodes(&mut merged, kitsu_failed, from_mal, &detail);
        assert_eq!(merged[11].title, "");

        // AniList's count is the end of the list when it gives one.
        detail.episodes = Some(12);
        let mut merged = last_known();
        keep_stored_episodes(&mut merged, none, stored(), &detail);
        assert_eq!(merged.len(), 12);
        assert_eq!(merged[11].title, "Stored");
    }

    /// With no count and no list from anywhere there is nothing to
    /// write, and the list stored before stays.
    #[tokio::test]
    async fn an_empty_list_for_an_entry_with_no_count_keeps_the_stored_one() {
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 101185, "On A Break").await;
        let stored: Vec<local_metadata::CachedEpisodeMetadata> = (1..=4)
            .map(|n| local_metadata::CachedEpisodeMetadata {
                episode_number: n,
                title: format!("Kept {n}"),
                title_romaji: String::new(),
                title_english: String::new(),
                title_native: String::new(),
                aired: "2024-01-01".to_string(),
                source: "jikan".to_string(),
            })
            .collect();
        local_metadata::replace_episode_metadata(&db, series_id, &stored)
            .await
            .unwrap();
        let mut detail = detail_fixture(101185);
        detail.status = "RELEASING".to_string();
        write_own_episode_lists(&db, series_id, 101185, &detail, &[], &mut HashSet::new())
            .await
            .unwrap();
        let kept = local_metadata::get_episode_map_for_series(&db, series_id)
            .await
            .unwrap();
        assert_eq!(kept.len(), 4);

        // A count of its own is an answer: a list that long is written.
        detail.episodes = Some(1);
        write_own_episode_lists(
            &db,
            series_id,
            101185,
            &detail,
            &stored[..1],
            &mut HashSet::new(),
        )
        .await
        .unwrap();
        let kept = local_metadata::get_episode_map_for_series(&db, series_id)
            .await
            .unwrap();
        assert_eq!(kept.len(), 1);
    }

    fn detail_fixture(id: i64) -> anilist::AnimeDetail {
        anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: String::new(),
            status: String::new(),
            status_display: String::new(),
            episodes: None,
            duration: None,
            season: String::new(),
            season_year: None,
            end_year: None,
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

    #[test]
    fn a_mal_sourced_row_takes_only_a_mal_entry_detail_as_its_own() {
        // A MAL-sourced row: MAL's detail and Kitsu's (found by MAL id)
        // both carry the `-mal_id` sentinel.
        let tracked = series_fixture(-12345);
        assert!(is_authoritative_detail(&tracked, &detail_fixture(-12345)));

        // Kitsu's title search answers under Kitsu's own positive id: a
        // fuzzy match, never the row's own.
        let fuzzy = detail_fixture(4242);
        assert!(!is_authoritative_detail(&tracked, &fuzzy));
        assert!(!is_trustworthy_write(&tracked, &fuzzy));

        // An empty answer (id 0) is nobody's entry.
        let empty = detail_fixture(0);
        assert!(!is_authoritative_detail(&tracked, &empty));
        assert!(!is_trustworthy_write(&tracked, &empty));
    }

    #[test]
    fn detail_with_matching_id_is_authoritative() {
        let tracked = series_fixture(1234);
        let detail = detail_fixture(1234);
        assert!(is_authoritative_detail(&tracked, &detail));
    }

    #[test]
    fn detail_with_mismatched_id_is_not_authoritative() {
        // Kitsu's title fuzz can return a sequel: same name, other id.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(9999);
        assert!(!is_authoritative_detail(&tracked, &detail));
    }

    #[test]
    fn detail_with_zero_id_is_not_authoritative_for_real_al_series() {
        // An empty answer with id 0 is rejected.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(0);
        assert!(!is_authoritative_detail(&tracked, &detail));
    }

    /// During an AniList outage a MAL detail (`id = -mal_id`) is not
    /// authoritative for an AniList row, but is still written through.
    #[test]
    fn negative_id_jikan_fallback_is_trustworthy_for_write() {
        let tracked = series_fixture(1234);
        let detail = detail_fixture(-5678);
        assert!(!is_authoritative_detail(&tracked, &detail));
        assert!(
            is_trustworthy_write(&tracked, &detail),
            "MAL fallback (exact mal_id lookup, not fuzzy) must be \
             trustworthy enough to overwrite stale AL data on a refresh"
        );
    }

    #[test]
    fn provider_category_routes_negative_id_to_jikan() {
        let tracked = series_fixture(1234);
        let detail = detail_fixture(-5678);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::Jikan
        );
    }

    #[test]
    fn provider_category_routes_matching_positive_id_to_anilist() {
        let tracked = series_fixture(1234);
        let detail = detail_fixture(1234);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::AniList
        );
    }

    #[test]
    fn provider_category_routes_mismatched_positive_id_to_kitsu() {
        // Kitsu's own id: positive, not equal to tracked.anilist_id.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(9999);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::Kitsu
        );
    }

    #[test]
    fn provider_category_for_mal_only_series_uses_jikan() {
        // A MAL-only series with its own sentinel back still routes to Jikan.
        let tracked = series_fixture(-12345);
        let detail = detail_fixture(-12345);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::Jikan
        );
    }

    #[test]
    fn provider_category_for_zero_id_routes_to_kitsu_not_jikan() {
        // Pins the `detail.id < 0` boundary: id 0 is an empty answer, not
        // the MAL sentinel, so it must not route to Jikan.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(0);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::Kitsu,
            "detail.id=0 must NOT route to Jikan — that's the < vs <= boundary"
        );
    }

    #[test]
    fn is_trustworthy_write_rejects_zero_id_detail() {
        // Pins the `detail.id < 0` boundary: id 0 must not be written over
        // a real row.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(0);
        assert!(!is_authoritative_detail(&tracked, &detail));
        assert!(
            !is_trustworthy_write(&tracked, &detail),
            "detail.id=0 must NOT be trustworthy — that's the < vs <= boundary"
        );
    }

    /// Kitsu's title-fuzz result carries Kitsu's own positive id and may
    /// be a sequel: both gates reject it.
    #[test]
    fn kitsu_title_fuzz_mismatched_id_is_not_trustworthy() {
        let tracked = series_fixture(1234);
        let detail = detail_fixture(9999); // positive but mismatched
        assert!(!is_authoritative_detail(&tracked, &detail));
        assert!(
            !is_trustworthy_write(&tracked, &detail),
            "positive id ≠ tracked.anilist_id is a Kitsu sequel-match \
             risk — must not overwrite the row"
        );
    }

    #[test]
    fn title_candidates_drop_empty_and_whitespace_entries() {
        let mut s = series_fixture(1);
        s.title = "Show".into();
        s.title_romaji = "".into();
        s.title_english = "   ".into(); // whitespace-only → dropped
        s.title_native = "ショウ".into();
        let candidates = title_candidates_for_series(&s);
        assert_eq!(candidates, vec!["Show".to_string(), "ショウ".to_string()]);
    }

    #[test]
    fn title_candidates_returns_empty_when_all_titles_blank() {
        let s = series_fixture(1);
        assert!(title_candidates_for_series(&s).is_empty());
    }

    #[test]
    fn episode_needs_kitsu_backfill_short_circuits_for_single_episode() {
        // A one-episode entry never needs Kitsu; the closure isn't called.
        assert!(!episode_needs_kitsu_backfill(0, |_| unreachable!()));
        assert!(!episode_needs_kitsu_backfill(1, |_| unreachable!()));
    }

    #[test]
    fn episode_needs_kitsu_backfill_false_when_jikan_has_all_titles() {
        let result = episode_needs_kitsu_backfill(12, |_n| true);
        assert!(!result);
    }

    #[test]
    fn episode_needs_kitsu_backfill_true_when_any_title_missing() {
        let result = episode_needs_kitsu_backfill(12, |n| n != 7);
        assert!(result);
    }

    #[test]
    fn episode_needs_kitsu_backfill_true_when_all_titles_missing() {
        let result = episode_needs_kitsu_backfill(5, |_| false);
        assert!(result);
    }

    #[tokio::test]
    async fn refresh_all_series_metadata_returns_zero_zero_on_empty_db() {
        let db = crate::test_support::in_memory_pool().await;
        let (refreshed, failed) = refresh_all_series_metadata(&db)
            .await
            .expect("no other sweep holds the lock");
        assert_eq!(refreshed, 0);
        assert_eq!(failed, 0);
    }

    #[tokio::test]
    async fn sweeps_report_already_running_while_the_lock_is_held() {
        // Both entry points share `METADATA_SWEEP_LOCK`: a second caller
        // gets a readable Err instead of a duplicate sweep.
        let db = crate::test_support::in_memory_pool().await;
        let guard = METADATA_SWEEP_LOCK.lock().await;
        let err = refresh_all_series_metadata(&db)
            .await
            .expect_err("refresh must not run while the lock is held");
        assert_eq!(err, "Metadata refresh is already running");
        let err = rebuild_cached_metadata_for_all(&db)
            .await
            .expect_err("rebuild must not run while the lock is held");
        assert_eq!(err, "Cached metadata rebuild is already running");
        drop(guard);
        // Released: the same call goes through again.
        assert_eq!(refresh_all_series_metadata(&db).await, Ok((0, 0)));
    }

    #[tokio::test]
    async fn rebuild_cached_metadata_for_all_returns_triple_zero_on_empty_db() {
        let db = crate::test_support::in_memory_pool().await;
        let (rebuilt, skipped, failed) = rebuild_cached_metadata_for_all(&db)
            .await
            .expect("no other sweep holds the lock");
        assert_eq!(rebuilt, 0);
        assert_eq!(skipped, 0);
        assert_eq!(failed, 0);
    }
}
