use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::models::log::LogCategory;
use crate::models::{
    artwork_cache, config, local_metadata, mal_entry_titles, metadata_cache, series,
};
use crate::services::{
    anilist, anime_relations, artwork, datetime, jikan, kitsu, logger, numbering,
};

const MAX_RELATION_TREE_NODES: usize = 64;

/// How old a relation entry's cached copy may be before a refresh asks
/// its provider again. Under the 12-hour sweep interval, so an entry
/// still airing is fetched on every scheduled sweep, but not again by a
/// refresh shortly after one.
const RELATION_FRESH_SECS: i64 = 6 * 60 * 60;

/// The same for a finished or cancelled entry, whose data rarely
/// changes (6 days). A library series' own entry is fetched on every
/// refresh, and its relation cards are read from that entry's edges.
///
/// Kept a whole sweep interval and more under the series page's "may be
/// out of date" banner (`METADATA_STALE_WARNING_DAYS`), which reads a
/// cached entry's age for an entry outside the library too: a reused
/// copy keeps its `cached_at`, so at the banner's age it would warn of
/// a provider outage that is not there.
const FINISHED_RELATION_FRESH_SECS: i64 = (metadata_cache::METADATA_STALE_WARNING_DAYS * 24
    - 2 * metadata_cache::METADATA_REFRESH_INTERVAL_HOURS)
    * 3600;
const _: () = assert!(
    FINISHED_RELATION_FRESH_SECS + metadata_cache::METADATA_REFRESH_INTERVAL_HOURS * 3600
        < metadata_cache::METADATA_STALE_WARNING_DAYS * 86400
);

/// Serializes the two library-wide sweeps, the 12h refresh and the
/// manual rebuild. Same `try_lock` shape as `RSS_SYNC_LOCK`: a rebuild
/// click while a sweep is running answers "already running" instead of
/// starting a second sweep over the same rows. Issue #235's log showed
/// exactly that, two "Rebuilt cached metadata" lines two seconds apart
/// for one series.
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
/// A MAL-sourced row used to accept any detail, on the grounds that it
/// has no AniList id to compare. That let Kitsu's title search through
/// (`kitsu::get_anime_detail_by_titles`, the last resort while MAL is
/// down): a fuzzy match under Kitsu's own positive id, which rewrote
/// the row's title, format and episode count and was then stored as
/// the row's AniList id.
fn is_authoritative_detail(tracked: &series::Series, detail: &anilist::AnimeDetail) -> bool {
    if tracked.anilist_id <= 0 {
        return detail.id < 0;
    }
    detail.id > 0 && detail.id == tracked.anilist_id
}

/// Map a fetched `detail` to the `LogCategory` of the provider that
/// produced it, so per-series success / fallback log rows show up
/// under the correct System → Logs filter.
///
///   - `detail.id < 0`  → Jikan (the negative `-mal_id` sentinel that
///     `services::jikan::*` stamps on every response). For a
///     MAL-sourced series, Kitsu's detail found by MAL id carries the
///     same sentinel (`fetch_live_detail_for_ids`) and is filed here
///     too: nothing on the detail tells the two apart.
///   - `detail.id > 0 && detail.id == tracked.anilist_id` → AniList
///     (canonical AL response for an AL-tracked series).
///   - everything else (positive id that doesn't equal the tracked
///     anilist_id, or any positive id when tracked has no AL id) →
///     Kitsu, since Kitsu's `to_anime_detail` stamps its own positive
///     id space which can't collide with AL or MAL.
///
/// Without this dispatch, every metadata-related log row was filed
/// under `LogCategory::AniList` even when AL was the unhealthy
/// provider and Jikan / Kitsu carried the load — making the System →
/// Logs Jikan/Kitsu filters dead-letter dropdowns and obscuring which
/// provider was actually responsible for each line during an outage.
///
/// **Caller invariant**: `tracked.anilist_id` must be non-zero. The
/// external-sync normalize pipeline uses `0` as an *intermediate*
/// sentinel during the MAL→AL merge, but by the time the metadata
/// sweep reads `tracked.anilist_id` it's been resolved to either a
/// positive AL id or a negative MAL fallback marker. A zero here
/// would mis-route an AL canonical response to Kitsu, so the
/// debug_assert in this function pins the contract.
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

/// `true` when `detail` is *trustworthy enough to write* to the row
/// (core metadata, relations, episode cache), even if it isn't the
/// canonical AL detail. Looser than `is_authoritative_detail` because
/// it treats Jikan's negative-id fallback (`detail.id = -mal_id`) as
/// trustworthy — `mal_id` is an exact lookup, not a fuzzy title match,
/// so the data is correct just from a different provider.
///
/// Used so the periodic refresh writes MAL data through during an AL
/// outage instead of taking the "Preserving cached AniList relations"
/// branch and pinning every series to whatever stale row was last
/// written before AL went down.
///
/// Kitsu's title-fuzz fallback returns a positive id from Kitsu's own
/// id space that won't equal `tracked.anilist_id`, so the function
/// correctly rejects those — that's the sequel-mismatch defense the
/// `is_authoritative_detail` check was built around, preserved here.
fn is_trustworthy_write(tracked: &series::Series, detail: &anilist::AnimeDetail) -> bool {
    if is_authoritative_detail(tracked, detail) {
        return true;
    }
    detail.id < 0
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

async fn fetch_live_detail(
    tracked: &series::Series,
    force_mal_fallback: bool,
) -> Result<anilist::AnimeDetail, String> {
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
/// whichever of the two gave it. For an add that names a MAL id
/// (`library_add::look_up`).
pub async fn fetch_detail_by_mal_id(mal_id: i64) -> Result<anilist::AnimeDetail, String> {
    fetch_live_detail_for_ids(-mal_id, Some(mal_id), &[], None, true).await
}

async fn fetch_live_detail_for_ids(
    provider_id: i64,
    mal_id: Option<i64>,
    title_candidates: &[String],
    episode_count: Option<i32>,
    force_mal_fallback: bool,
) -> Result<anilist::AnimeDetail, String> {
    // Fallback policy: when an entry has a real AniList ID and the user
    // hasn't explicitly opted into MAL, MAL is only used when AL is
    // genuinely *down* (5xx, network error, parse failure, etc.). A 429
    // rate-limit means AL is responding but throttling us — we surface
    // an Err so the caller can defer-and-retry, preserving AL fidelity
    // instead of silently substituting MAL data. Persistent rate-limits
    // are the user's own library not getting fully refreshed; we'd
    // rather leave the previous AL data in place than overwrite it with
    // a MAL approximation.
    // Why each provider gave no answer, in the order they were asked.
    // When none does, the error is the first one's with the others
    // after it: reported as the last fallback's alone, an outage of all
    // three read "Kitsu returned no matching anime".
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
            Ok(detail) => return Ok(detail),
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
            Ok(detail) => return Ok(detail),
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

        // Kitsu can resolve a MAL id directly via its mappings filter
        // in one round-trip — try that before the multi-query title-fuzz
        // path, which costs 1–4 requests and risks a sequel false match.
        match kitsu::get_anime_detail_by_mal_id(mid).await {
            Ok(Some(mut detail)) => {
                // A Kitsu detail carries Kitsu's own id, a positive
                // number. For an entry known by its MAL id alone
                // (`provider_id` is the `-mal_id` sentinel) the mapping
                // names the entry MAL itself would have answered for,
                // so the detail takes that entry's sentinel. Left as it
                // came, the Kitsu id was stored as `series.anilist_id`
                // by the refresh and by an add by MAL id, and read from
                // then on as an AniList id. An AniList entry's fallback
                // keeps the Kitsu id: it is not that entry's own data,
                // and the trust checks tell it apart by the id.
                if provider_id <= 0 {
                    detail.id = -mid;
                }
                return Ok(detail);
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
            .map_err(|err| {
                failures.push(if failures.is_empty() {
                    err
                } else {
                    format!("Kitsu had no answer either: {err}")
                });
                failures.join(". ")
            });
    }

    anilist::get_anime_detail_with_options(provider_id, mal_id, force_mal_fallback).await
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

/// `cache_id` is the AniList id the list is cached under: the tracked
/// series' own during a fallback refresh, whose `detail` is the MAL or
/// Kitsu one (`id = -mal_id`).
async fn build_episode_cache(
    db: &SqlitePool,
    cache_id: i64,
    detail: &anilist::AnimeDetail,
    force_kitsu_fallback: bool,
) -> Vec<local_metadata::CachedEpisodeMetadata> {
    let mal_eps = fetch_mal_episodes(db, detail).await;
    let split = mal_entry_split(db, cache_id, detail.id_mal).await;
    merge_episode_cache(db, detail, force_kitsu_fallback, mal_eps, split).await
}

/// The MAL entry's episode list (Jikan's episode cache, else Tenrai),
/// in the MAL entry's numbering. Not asked for a one-episode movie,
/// special, OVA or ONA.
async fn fetch_mal_episodes(
    db: &SqlitePool,
    detail: &anilist::AnimeDetail,
) -> HashMap<i32, jikan::EpisodeInfo> {
    let episodic_format = !matches!(detail.format.as_str(), "MOVIE" | "SPECIAL" | "OVA" | "ONA");
    if episodic_format || detail.effective_episode_count() > 1 {
        jikan::fetch_episode_titles_for_detail(db, detail).await
    } else {
        HashMap::new()
    }
}

/// The rest of [`build_episode_cache`], from the MAL list `mal_eps`
/// ([`fetch_mal_episodes`]) and the entry's [`mal_entry_split`]: the
/// Kitsu backfill and one row per episode.
async fn merge_episode_cache(
    db: &SqlitePool,
    detail: &anilist::AnimeDetail,
    force_kitsu_fallback: bool,
    mal_eps: HashMap<i32, jikan::EpisodeInfo>,
    split: i32,
) -> Vec<local_metadata::CachedEpisodeMetadata> {
    // Use the effective count so airing series (episodes=null on AniList)
    // still get an episode cache built from `nextAiringEpisode - 1`. Without
    // this, shows like One Piece end up with zero rows in
    // `series_episode_metadata`, which in turn leaves `episode_monitor_state`
    // empty and breaks the monitoring UI.
    let ep_count = detail.effective_episode_count();

    // #303 — Jikan and Kitsu list the MAL entry's episodes. When AniList
    // split that entry and this is a later part, AniList episode `e` is
    // the MAL entry's `e + split` (Steel Ball Run 2nd - 3rd STAGE's
    // episode 1 is MAL 61469's episode 2; read 1:1 it wore 1st STAGE's
    // title and air date).
    let mut jikan_eps =
        shift_mal_episodes(mal_eps, split, |e: &mut jikan::EpisodeInfo| &mut e.title);

    // AniList gives a show on a break neither a count nor a next
    // episode, which read as no episodes at all: the list was built
    // empty over the one stored, with MAL's list in hand. MAL lists
    // what has aired, so its last episode is the count. Not Kitsu's
    // list, which runs past what has aired, and not for an entry that
    // has not started.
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

    let kitsu_eps = if should_try_kitsu {
        shift_mal_episodes(
            kitsu::fetch_episode_titles_fallback(db, detail.id_mal).await,
            split,
            |e: &mut kitsu::EpisodeInfo| &mut e.title,
        )
    } else {
        HashMap::new()
    };
    // Say so in System → Logs when Kitsu actually supplies titles. Until
    // #235 the hand-off from MAL to Kitsu left no trace in the UI, so a
    // series wearing another provider's titles had no line to explain
    // it. Quiet when Kitsu had nothing, so relation-tree entries with no
    // mapping don't spam the log.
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

    merged
}

/// How far into its MAL entry the AniList entry `anilist_id` starts
/// (#303): the episodes of the earlier parts AniList split out of the
/// same MAL entry (`local_metadata::split_prior_episodes`, a cache read
/// of the relations the refresh has just written), else the library
/// row's stored split when its relations are a fallback provider's (an
/// AniList outage replaces them with MAL's, which name no AniList
/// entry), else 0. A fact about MAL's episode list, so no TVDB
/// confirmation: Throne of Seal 3's episode 1 is MAL 52684's episode 131
/// however its releases are numbered.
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

/// #303 — How long a split MAL entry's stored titles stand before a
/// refresh asks MAL again: the parts of one entry share the row, and the
/// 12h refresh would otherwise fetch it twice a day per part.
const MAL_ENTRY_TITLES_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;

/// The titles a MAL entry's detail carries that are stored, in order:
/// its romaji title and its English title. Never its synonyms: RSS reads
/// each stored title as a full alias, and a short synonym ("SBR") inside
/// any collapsed release title would match it, where AniList's synonyms
/// only enter the auto-search's extended pass.
fn mal_entry_title_list(detail: &anilist::AnimeDetail) -> Vec<String> {
    vec![detail.title_romaji.clone(), detail.title_english.clone()]
}

/// #303 — When AniList split the series' MAL entry into several entries
/// (`mal_entry_titles::is_split_member`, read from the relations the
/// refresh has just written), store that MAL entry's own titles: release
/// groups follow the MAL entry, and no AniList part carries its names.
///
/// - A MAL (Jikan) detail of the entry is its titles already, so they
///   are stored without a fetch. Such a refresh has replaced the AniList
///   relations with MAL's, which name no AniList entry, so a row an
///   earlier AniList refresh stored stands as the proof of the split.
/// - An AniList detail fetches the MAL entry's titles
///   (`jikan::get_anime_titles`: the detail cache, else one request)
///   unless the stored row is younger than
///   [`MAL_ENTRY_TITLES_MAX_AGE_SECS`].
/// - Any other detail (Kitsu) means MAL failed moments ago: nothing is
///   fetched and the stored row stands.
///
/// Soft throughout: a failed fetch or write is a debug line and the
/// stored titles stay.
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
    let merged = build_episode_cache(db, cache_provider_id, detail, force_kitsu_fallback).await;
    local_metadata::replace_episode_metadata_for_provider(db, cache_provider_id, &merged)
        .await
        .map_err(|e| e.to_string())?;

    // No artwork here: this runs for every entry of a relation tree, and
    // downloading each one's cover and banner cost 21 MB for one large
    // franchise. A library series' own art and its relation cards are
    // cached by the refresh under `series-` keys; an entry outside the
    // library gets its art when its page is viewed
    // (`artwork::cache_provider_images_on_view`).
    Ok(())
}

/// `cache_provider_detail` less the episode list: the entry's detail
/// and its relations. The refresh writes a series' own entry this way
/// and its episode list once, with the series' own, before the
/// relation walk.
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
/// in place of asking its provider and caching the entry's detail and
/// episode list again: always
/// for an entry this sweep cached (`sweep_cached`), and outside a
/// rebuild for an entry whose cached copy
/// - is the entry's own, not a fallback provider's answer stored
///   under its id,
/// - is younger than [`RELATION_FRESH_SECS`], or
///   [`FINISHED_RELATION_FRESH_SECS`] once the entry has finished,
/// - and was cached by a walk, as its episode list shows. A page view
///   caches an entry's detail alone, without its relations or episode
///   list, and the offset walks read those relations.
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
/// does not. A neighbor's write puts the reverse of its relation into
/// `id`'s rows (`replace_relations_for_provider`), so such a copy
/// predates the neighbor (a sequel announced since, for one), and
/// writing it would drop that edge: the walk asks again instead. A
/// one-way relation looks the same and costs that entry one request a
/// sweep, as before reuse. A new entry nothing has written yet is found
/// only once the copy ages out (Future Seasons refreshes its chains
/// daily, `future_seasons::refresh_chain`).
async fn copy_misses_a_neighbor(db: &SqlitePool, id: i64, copy: &anilist::AnimeDetail) -> bool {
    let Ok(rows) = local_metadata::get_relations_for_provider(db, id).await else {
        return true;
    };
    rows.iter()
        .any(|row| !copy.relations.iter().any(|rel| rel.id == row.id))
}

/// #206 — One `AniList` info line when a series takes its
/// absolute-numbering offset from the vendored anime-relations file
/// and the stored value changes, so System → Logs shows why a `- 105`
/// release imports as episode 7.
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
///   relation rows the split and the walk read, so it never overwrites
///   an offset already known: an AniList outage used to reset every
///   sequel's offset to 0, and a split part's with it.
/// - An undecided split keeps a stored split (a refresh must not drop
///   it to the walk for one round), and otherwise stores the walk, as
///   before #303, so `{episode.absolute}` and a TV sequel's offset are
///   not held back by mappings that failed to load.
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

/// #303 — Say in System → Logs when a series' numbering starts counting
/// on from the entries AniList split out of its MAL entry: from here on
/// its releases read absolute only, so a user wondering why `- 01` no
/// longer matches it has a line to find.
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

/// #303 — Store the split offset for every library series whose stored
/// offset does not have it yet: a cache-only pass of the decision point's
/// split step, run once the TVDB mappings are loaded at boot. Without it
/// an install upgrading with a split part in the library would read that
/// part's releases the old way, RSS included, until the series' next
/// metadata refresh. Rows with a curated rule are left to the refresh
/// (the rule wins there). The episode titles move to the part's own
/// numbering on that refresh, which has to fetch them. Returns how many
/// rows changed.
pub async fn apply_split_offsets(db: &SqlitePool) -> usize {
    let Ok(rows) = series::get_all(db).await else {
        return 0;
    };
    let mut changed = 0;
    for row in rows {
        if row.anilist_id <= 0 || row.mal_id.is_none_or(|m| m <= 0) {
            continue;
        }
        // The single decision point: a curated rule outranks a split and
        // is left to the refresh; only a split it confirms is stored here.
        let Some((split, source @ anime_relations::OffsetSource::Split { tvdb_season })) =
            anime_relations::cumulative_prior_episodes(db, row.anilist_id, row.mal_id).await
        else {
            continue;
        };
        if split == row.cumulative_prior_episodes
            && row.cumulative_offset_source == numbering::OffsetSource::Split.as_str()
            && row.cumulative_offset_season == Some(tvdb_season)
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
            source.tag_season(),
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

/// #206 — Make sure a rule's source entry sits in
/// `provider_metadata_cache`, so the search path can read its titles
/// (`anime_relations::source_titles`) without touching AniList. The
/// source is usually already there as a cached PREQUEL, but the rules
/// exist precisely for the entries AniList does not link (Dragon Ball
/// Kai for Kai 2014), so this is the one place a missing source is
/// fetched. Soft-fails: a rate-limited AniList just means no franchise
/// aliases until the next refresh.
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

/// Walks and caches the relation tree under `root_provider_id`, whose
/// own entry the caller has just cached. `sweep_cached` holds the
/// entries the running sweep has cached (it gains each one cached
/// here); those, and outside a `rebuild` fresh ones, are read from the
/// cache instead (`reusable_detail`, `copy_misses_a_neighbor`). Their
/// relations are walked and written all the same, so the walk reaches
/// the same entries and leaves the same relation rows.
async fn hydrate_relation_tree(
    db: &SqlitePool,
    root_provider_id: i64,
    root_detail: &anilist::AnimeDetail,
    force_mal_fallback: bool,
    force_kitsu_fallback: bool,
    rebuild: bool,
    sweep_cached: &mut HashSet<i64>,
) -> bool {
    // Trees stay strictly separate. AL mode walks AL's relation graph
    // (positive AL IDs only); MAL mode walks MAL's, where Jikan stamps
    // each card with `id = -mal_id` as a "no AL mapping" sentinel. Mode
    // is determined by which provider gave us the root: positive root
    // detail id = AL, negative = MAL fallback (or user opted into MAL).
    // We never interleave the two — a MAL fallback mid-walk would
    // pollute AL's graph with MAL-only siblings (e.g. JoJo Part 6 is 3
    // entries on MAL but 2 on AL).
    //
    // Rate-limited AL relations defer-and-retry within the walk, but we
    // never substitute MAL on rate-limit; "MAL only when AL is down"
    // means non-rate-limit errors (5xx/network), which fetch_live_detail
    // already handles inline before this walker is even called.
    const MAX_AL_RETRY_ROUNDS: usize = 3;
    const COOLDOWN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    // Hard ceiling on total cooldown waits across all retry rounds for
    // a single hydration. With MAX_AL_RETRY_ROUNDS=3 and AniList's
    // 300s ANILIST_COOLDOWN_MAX, the worst-case naïve wait is ~15
    // minutes — long enough that a manual rebuild click feels broken
    // during a sustained AL outage. Cap at 5 minutes total so the
    // request returns predictably; remaining deferred relations get
    // picked up by the next periodic refresh.
    const MAX_HYDRATION_WAIT_TOTAL: std::time::Duration = std::time::Duration::from_secs(300);

    if root_provider_id == 0 {
        return true;
    }

    let mal_mode = force_mal_fallback || root_detail.id < 0;
    // False once a relative could not be read from the provider the
    // walk is on: the relation rows are then short of the tree, and so
    // is anything summed over them.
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
        // walk reaches an id not yet in it, so each BFS level's ids go in
        // `Page(media(id_in:[]))` requests and the per-id fetch below is
        // a DETAIL_CACHE hit. (It used to run once before the round, when
        // the queue held only the root, so every relation cost a request.)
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
                    // Best-effort prefetch: a failure here just means
                    // the per-id loop below pays the historical cost.
                    // Cooldown / 429 has been recorded by the batch
                    // helper already; the per-id loop will defer too.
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
                    Ok(detail) => (Cow::Owned(detail), true),
                    Err(err) => {
                        // Only AL rate-limits are worth retrying. MAL
                        // failures or genuine AL-down errors are already
                        // terminal by the time this returns.
                        if anilist::is_rate_limit_error(&err) && !mal_mode {
                            deferred.push_back((provider_id, mal_id));
                        } else {
                            whole = false;
                        }
                        continue;
                    }
                }
            };

            // On AniList's tree, an answer that is not AniList's: it
            // failed for this one entry and MAL or Kitsu stood in. The
            // answer's relations are that provider's, which name no
            // AniList entry, so written under the AniList id they cut
            // every walk through this entry short (a third season's
            // offset fell to the second's count alone). An AniList
            // copy already cached stays, relations and all.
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
                // Its relations are written all the same, in the walk's
                // order: writing an entry's relations drops the reverse
                // edges its neighbors wrote into its rows (a side story
                // naming the root as its parent), and only the neighbor
                // writing its own puts them back.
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
            // Anything still deferred after the retry budget is left out
            // of this sweep's cache — the next periodic refresh picks it
            // up. We don't substitute MAL on rate-limit (would mix trees
            // and downgrade fidelity).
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
            // Stop polling if the per-hydration wait budget is exhausted —
            // the next iteration of the outer loop will drop the
            // remaining deferred and exit. Without this guard a
            // pathological AL outage could pin the sweep for ~15 min.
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

/// `sweep_cached`: the entries the running sweep has cached
/// (`hydrate_relation_tree`); gains this series' own entry.
async fn refresh_series_metadata_inner(
    db: &SqlitePool,
    tracked: &series::Series,
    force_mal_fallback: bool,
    allow_degraded_cache_rebuild: bool,
    sweep_cached: &mut HashSet<i64>,
) -> Result<anilist::AnimeDetail, String> {
    let detail = fetch_live_detail(tracked, force_mal_fallback).await?;
    let authoritative_detail = is_authoritative_detail(tracked, &detail);
    let trustworthy_write = is_trustworthy_write(tracked, &detail);

    // The manual rebuild promises a re-fetch, so drop this series' Jikan
    // episode cache before the merges below read it. Without this a
    // `__RYOKAN_EMPTY__` row left by an empty or cold Tenrai answer
    // survived every rebuild for its 7-day TTL and kept the Kitsu
    // fallback in charge of the titles (#235). Relations hydrated below
    // stay cache-driven: one Tenrai episodes request per tracked series
    // per rebuild, paced by the sweep's inter-series delay. Kitsu's
    // remembered mapping answer for the MAL id goes too, so a mapping
    // Kitsu added since its "no mapping" is found.
    if allow_degraded_cache_rebuild && let Some(mid) = detail.id_mal.filter(|m| *m > 0) {
        kitsu::forget_mal_mapping(mid);
        if let Err(err) = jikan::invalidate_episode_cache(db, mid).await {
            tracing::warn!(
                target: "ryokan::metadata_sync",
                series_id = tracked.id,
                mal_id = mid,
                "failed to drop the Jikan episode cache before rebuild: {err}"
            );
        }
    }

    // The fresh fetch covers the series' images too: their hosts are
    // asked again below, whatever time they gave for which an image
    // stays fresh. An unchanged image is still not downloaded.
    if allow_degraded_cache_rebuild
        && let Err(err) = artwork_cache::ask_again_for_series(db, tracked.id).await
    {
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

    // The id the row is held under, which a refresh never changes
    // (`series::refresh_core_metadata` does not write the column): an
    // AniList row takes only its own entry's detail as authoritative,
    // and a MAL-sourced row stays `-mal_id` until `series::upsert`
    // promotes it. Everything below is cached under this id. It used
    // to be `detail.id` for an authoritative detail, which for a
    // MAL-sourced row was whatever answered, Kitsu's own id included.
    let stored_anilist_id = tracked.anilist_id;

    // The rebuild also writes a fallback provider's answer that is not
    // the series' own detail, when it was looked up by the series' MAL
    // id. Never Kitsu's title search: the rebuild flag used to let that
    // through whole, and the match (a sequel, the specials) replaced
    // the row's title, format and count, its relations, and the
    // AniList entry's cached copy.
    let exact_fallback = answers_for_mal_id(tracked, &detail);
    if trustworthy_write || (allow_degraded_cache_rebuild && exact_fallback) {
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

        // #62 — extract genres into the per-row side table for
        // the library filter. Best-effort: a write failure here logs
        // but doesn't fail the whole metadata refresh — the cache
        // upsert above is the canonical source and the side table
        // can be rebuilt from it on the next tick.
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

        local_metadata::replace_relations_for_series(db, tracked.id, &detail)
            .await
            .map_err(|e| e.to_string())?;

        if stored_anilist_id != 0 {
            cache_provider_entry(db, stored_anilist_id, &detail).await?;
        }
        // One build for the entry's list and the series' own, before
        // the walk. The walk asks Tenrai for each relative it caches,
        // and a 429 there arms the Jikan cooldown: a list asked after
        // it came back empty for a series added a moment ago, whose
        // titles then waited for the next refresh. Written now, the
        // rows are what the series page reads while the walk runs.
        let mal_eps = fetch_mal_episodes(db, &detail).await;
        let split = mal_entry_split(db, stored_anilist_id, detail.id_mal).await;
        let merged =
            merge_episode_cache(db, &detail, force_kitsu_fallback, mal_eps.clone(), split).await;
        write_own_episode_lists(
            db,
            tracked.id,
            stored_anilist_id,
            &detail,
            &merged,
            sweep_cached,
        )
        .await?;
        let whole_tree = hydrate_relation_tree(
            db,
            stored_anilist_id,
            &detail,
            force_mal_fallback,
            force_kitsu_fallback,
            allow_degraded_cache_rebuild,
            sweep_cached,
        )
        .await;

        // #30 — With the franchise graph freshly cached, walk the PREQUEL
        // chain and store the cumulative prior-cour episode count on
        // the series row. Search reads this at query time to match
        // absolute-numbered Nyaa titles against relative-numbered AL
        // episodes. Must run AFTER hydrate_relation_tree so the cache
        // covers the whole chain, not just the immediate neighbors.
        //
        // #206 — A curated anime-relations rule for this entry wins
        // over the walk; see `services::anime_relations`.
        //
        // #303 — A split of the series' own MAL entry comes between the
        // two (`OffsetSource::Split`); `None` means the TVDB mappings
        // that confirm a split are not loaded yet, and the stored offset
        // stands until a refresh can decide.
        let decision = anime_relations::cumulative_prior_episodes(
            db,
            stored_anilist_id,
            detail.id_mal.or(tracked.mal_id),
        )
        .await;
        // Known once a curated rule or an authoritative AniList detail
        // produced it; a fallback provider's walk sees no relations and
        // would stamp a wrong zero as final.
        //
        // A fallback detail's relations are the fallback's own (they
        // replaced the AniList rows above), so its walk is not allowed
        // to overwrite an offset an AniList refresh already settled: an
        // AniList outage used to reset every sequel's offset to 0, and a
        // split sibling's with it.
        let stored_known = series::absolute_offset_if_known(db, tracked.id)
            .await
            .ok()
            .flatten()
            .is_some();
        let stored_split = numbering::OffsetSource::from_str(&tracked.cumulative_offset_source)
            == numbering::OffsetSource::Split;
        // The same holds for a tree a relative is missing from: the
        // split and the walk sum over relation rows that are short of
        // it, and their answer does not replace a known offset.
        let offset_authoritative = authoritative_detail && whole_tree;
        let write =
            match plan_offset_write(decision, offset_authoritative, stored_known, stored_split) {
                OffsetPlan::Keep => None,
                OffsetPlan::Write(cumulative, source) => Some((cumulative, source)),
                OffsetPlan::Walk => Some(anime_relations::walk_only(db, stored_anilist_id).await),
            };
        if let Some((cumulative, offset_source)) = write {
            let offset_known = matches!(offset_source, anime_relations::OffsetSource::Rule(_))
                || offset_authoritative;
            if let Err(err) = series::update_cumulative_prior_episodes(
                db,
                tracked.id,
                cumulative,
                offset_source.stored(),
                offset_source.tag_season(),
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

        // #303 — A part of a split MAL entry keeps that entry's titles,
        // the names release groups use. After the relations writes
        // above, which `is_split_member` reads.
        store_split_mal_entry_titles(
            db,
            stored_anilist_id,
            detail.id_mal.or(tracked.mal_id),
            &detail,
            authoritative_detail,
        )
        .await;

        // #303 — The walk and the offset step can move the split the
        // list was built at: a third part of a split MAL entry counts
        // its first part only once the walk has cached the second
        // part's relations. Renumbered from the MAL list in hand, with
        // no request.
        let split_now = mal_entry_split(db, stored_anilist_id, detail.id_mal).await;
        if split_now != split {
            let merged =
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
            &format!("Preserving cached AniList relations for {}", tracked.title),
            &format!(
                "degraded provider detail id={} anilist_id={}",
                detail.id, tracked.anilist_id
            ),
        )
        .await;
        // The episode list is rebuilt only from the series' own entry
        // under another provider's name. A title match's list is that
        // match's: its count, and no title or air date, since it has
        // no MAL id to ask for them. It replaced the stored list, and
        // Missing and Future Episodes are decided from those dates.
        if exact_fallback {
            let merged =
                build_episode_cache(db, stored_anilist_id, &detail, force_kitsu_fallback).await;
            if !(merged.is_empty() && count_unknown(&detail)) {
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
    // No count from the detail and no list from MAL: nothing is known,
    // which is no reason to drop the list stored before. Monitoring
    // counts a series with no count by that list.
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

pub async fn refresh_series_metadata(
    db: &SqlitePool,
    tracked: &series::Series,
    force_mal_fallback: bool,
) -> Result<anilist::AnimeDetail, String> {
    refresh_series_metadata_inner(db, tracked, force_mal_fallback, false, &mut HashSet::new()).await
}

/// Shared sweep driver for the manual rebuild and the periodic refresh.
/// `rebuild_artifacts = true` runs the full rebuild path (re-derives
/// episode metadata, artwork, etc. via refresh_series_metadata_inner's
/// `rebuild` flag); `false` runs the lighter periodic refresh.
///
/// Defer-and-retry policy: when a series is rate-limited by AniList,
/// it's parked in `deferred` instead of counted as `failed`. After the
/// main pass completes, the helper waits for the AniList cooldown to
/// clear and re-runs the deferred series. This is what makes the
/// manual rebuild button do what its name promises — a sweep that hits
/// rate limiting won't leave the user with stale or substituted data
/// for half their library; it'll finish what it started.
///
/// Bounded by `MAX_RETRY_ROUNDS` so a sustained AniList outage doesn't
/// pin the sweep forever; anything still deferred at the end counts as
/// failed and the next periodic refresh will pick it up.
async fn run_metadata_sweep(
    db: &SqlitePool,
    rebuild_artifacts: bool,
) -> Result<(usize, usize), String> {
    const MAX_RETRY_ROUNDS: usize = 3;
    const COOLDOWN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    // Inter-series spacing: AniList allows 30 req/min for anonymous
    // clients, but in practice sustained bursts trip rate limits
    // even when the per-minute average is low. A 1-second sleep
    // between iterations paces the sweep at ~50 req/min worst-case
    // (one request every 1 + call-duration seconds, where the call
    // itself takes 0.5–2s for a typical entry), which empirically
    // stays under the rate limit on a small library.
    const INTER_SERIES_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
    // Hard ceiling on total cooldown waits across all retry rounds for
    // a single sweep. Without this, a sustained AL outage where
    // concurrent callers (library page renders, RSS-driven scoring,
    // transitive relation walks) keep observing 5xx responses
    // re-arms the cooldown every ~60s — faster than the poll
    // interval clears it — so the inner wait loop spins forever and
    // the manual `metadata_rebuild` task row stays at status='running'
    // until the process restarts. Mirrors the matching cap in
    // `hydrate_relation_tree`.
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
            return Ok((0, 1));
        }
    };

    let force_mal_fallback = crate::models::config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.force_mal_fallback)
        .unwrap_or(false);

    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut deferred: Vec<series::Series> = Vec::new();
    // Entries cached so far in this sweep, so an entry several series'
    // trees share is cached once (a sweep of a 49-series library made
    // 1,118 visits to 688 entries).
    let mut sweep_cached: HashSet<i64> = HashSet::new();

    let should_defer = |tracked: &series::Series| -> bool {
        anilist::anilist_cooldown_active() && tracked.anilist_id > 0 && !force_mal_fallback
    };

    // ── Main pass ────────────────────────────────────────────────────────
    let total = tracked.len();
    for (idx, tracked) in tracked.into_iter().enumerate() {
        // Pre-check: if AL cooldown is already active, don't burn the
        // call — defer immediately. (Saves a guaranteed-to-fail HTTP
        // round trip per series.)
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
                // Post-check: this call may have been the 429 that just
                // tripped the cooldown. If so, defer instead of failing
                // so the retry round picks it up.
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

    // ── Retry rounds for deferred series ─────────────────────────────────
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

    // Anything still deferred after MAX_RETRY_ROUNDS counts as failed —
    // at that point AniList is sustainedly unavailable and we should
    // surface that rather than spin. Next periodic refresh will pick it up.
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

    // Match the previous summary-log behaviour: rebuild always logs;
    // refresh only logs when something happened.
    if rebuild_artifacts || succeeded > 0 || failed > 0 {
        let detail = if rebuild_artifacts {
            format!("rebuilt={}, skipped=0, failed={}", succeeded, failed)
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

    Ok((succeeded, failed))
}

/// `Err` only when another sweep holds `METADATA_SWEEP_LOCK`; per-series
/// failures are counted in the tuple, not surfaced as `Err`.
pub async fn rebuild_cached_metadata_for_all(
    db: &SqlitePool,
) -> Result<(usize, usize, usize), String> {
    let (rebuilt, failed) = run_metadata_sweep(db, true).await?;
    // The middle "skipped" counter has been zero for a while — the
    // sweep doesn't have a "skip without trying" branch — but the
    // tuple shape is part of the handler contract so keep it.
    Ok((rebuilt, 0, failed))
}

/// Same `Err` contract as `rebuild_cached_metadata_for_all`.
pub async fn refresh_all_series_metadata(db: &SqlitePool) -> Result<(usize, usize), String> {
    run_metadata_sweep(db, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #303: the refresh writer's rule. A rule always writes; a fallback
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
            Some(6),
            true,
        )
        .await
        .unwrap();
        assert_eq!(mal_entry_split(&db, 210482, Some(61469)).await, 1);
        assert_eq!(mal_entry_split(&db, -61469, Some(61469)).await, 0);
    }

    /// #303: the boot pass stores a confirmed split for a series written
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

    /// #303: a split part stores its MAL entry's romaji and English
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

    /// #303: a split part reads the MAL entry's episode `e + split` as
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

    /// AniList drops `nextAiringEpisode` for a show on a break while
    /// its count stays null. The count then read as zero and the list
    /// was built empty, with MAL's twenty episodes in hand.
    #[tokio::test]
    async fn an_entry_with_no_count_takes_the_episodes_mal_lists() {
        let db = crate::test_support::in_memory_pool().await;
        let mut detail = detail_fixture(101184);
        detail.format = "TV".to_string();
        detail.status = "HIATUS".to_string();
        let merged = merge_episode_cache(&db, &detail, false, mal_list(20), 0).await;
        assert_eq!(merged.len(), 20);
        assert_eq!(merged[19].title, "Listed 20");

        // An entry that has not started has no episodes, whatever a
        // provider lists for it.
        detail.status = "NOT_YET_RELEASED".to_string();
        let merged = merge_episode_cache(&db, &detail, false, mal_list(3), 0).await;
        assert!(merged.is_empty());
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

    // ── is_authoritative_detail ──────────────────────────────────────

    #[test]
    fn a_mal_sourced_row_takes_only_a_mal_entry_detail_as_its_own() {
        // `series.anilist_id = -mal_id`: MAL's detail carries the same
        // sentinel, and so does Kitsu's when it was found through the
        // MAL id mapping (`fetch_live_detail_for_ids` restamps it).
        let tracked = series_fixture(-12345);
        assert!(is_authoritative_detail(&tracked, &detail_fixture(-12345)));

        // Kitsu's title search answers under Kitsu's own positive id.
        // It is a fuzzy match, and it used to be written over the row
        // with its id stored as the row's AniList id.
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
        // Title-fuzz fallback path (Kitsu by titles) can return a
        // sequel — same name, different id. Reject it so the caller
        // doesn't overwrite the canonical row's metadata.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(9999);
        assert!(!is_authoritative_detail(&tracked, &detail));
    }

    #[test]
    fn detail_with_zero_id_is_not_authoritative_for_real_al_series() {
        // Some upstreams return an empty result with id=0 — explicitly
        // rejected even when tracked is a real positive-id AL series.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(0);
        assert!(!is_authoritative_detail(&tracked, &detail));
    }

    // ── is_trustworthy_write ─────────────────────────────────────────

    /// Regression for the 2026-04-28 AL outage. When AL is Unavailable
    /// and Jikan succeeds, `fetch_live_detail` returns an `AnimeDetail`
    /// whose id is the negative MAL sentinel (`-mal_id`).
    /// `is_authoritative_detail` correctly rejects these (so the row's
    /// `anilist_id` column doesn't get clobbered with the negative
    /// sentinel), but the looser `is_trustworthy_write` accepts them
    /// so the periodic refresh writes the MAL data through instead of
    /// leaving the user's row pinned to whatever stale data was
    /// written before AL went down.
    #[test]
    fn negative_id_jikan_fallback_is_trustworthy_for_write() {
        let tracked = series_fixture(1234);
        // Detail from a Jikan fallback during AL outage — id = -mal_id.
        let detail = detail_fixture(-5678);
        // Strict authoritative check still rejects (the row's anilist_id
        // column should NOT be overwritten with -5678).
        assert!(!is_authoritative_detail(&tracked, &detail));
        // But the looser write gate accepts it so the data lands in
        // metadata_cache + relations + episode rows.
        assert!(
            is_trustworthy_write(&tracked, &detail),
            "MAL fallback (exact mal_id lookup, not fuzzy) must be \
             trustworthy enough to overwrite stale AL data on a refresh"
        );
    }

    // ── provider_category_for_detail ─────────────────────────────────

    #[test]
    fn provider_category_routes_negative_id_to_jikan() {
        // -mal_id sentinel from a Jikan/MAL fallback during AL outage.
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
        // Kitsu's title-fuzz / by-mal-id paths stamp Kitsu's own id
        // space — positive but not equal to tracked.anilist_id.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(9999);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::Kitsu
        );
    }

    #[test]
    fn provider_category_for_mal_only_series_uses_jikan() {
        // MAL-only tracked series (anilist_id <= 0) with the matching
        // negative sentinel back from Jikan still routes to Jikan.
        let tracked = series_fixture(-12345);
        let detail = detail_fixture(-12345);
        assert_eq!(
            provider_category_for_detail(&tracked, &detail),
            LogCategory::Jikan
        );
    }

    #[test]
    fn provider_category_for_zero_id_routes_to_kitsu_not_jikan() {
        // Pin the `detail.id < 0` sign-boundary at line 62. Mutating to
        // `<=` would route id=0 to Jikan instead of falling through to
        // Kitsu — wrong because id=0 isn't the negative-mal_id sentinel
        // Jikan responses use, it's an empty / sentinel-error value
        // from a provider that doesn't fit either AL or MAL shape.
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
        // Pin the `detail.id < 0` sign-boundary at line 91. Mutating to
        // `<=` would treat id=0 as trustworthy and write zeroed-out
        // metadata over a real series row.
        let tracked = series_fixture(1234);
        let detail = detail_fixture(0);
        // Sanity: not authoritative (already pinned by an earlier test).
        assert!(!is_authoritative_detail(&tracked, &detail));
        assert!(
            !is_trustworthy_write(&tracked, &detail),
            "detail.id=0 must NOT be trustworthy — that's the < vs <= boundary"
        );
    }

    /// Kitsu's title-fuzz fallback (the multi-query path used when the
    /// series has no MAL id) returns a positive id from Kitsu's own id
    /// space. If that id differs from tracked.anilist_id, the match
    /// could be a sequel — silently overwriting the row's metadata
    /// would corrupt it. Both gates must reject this case.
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

    // ── title_candidates_for_series ──────────────────────────────────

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
        // No fuzz-match seed available — caller is expected to skip
        // the title-fuzz path entirely on an empty list.
        let s = series_fixture(1);
        assert!(title_candidates_for_series(&s).is_empty());
    }

    // ── episode_needs_kitsu_backfill ─────────────────────────────────

    #[test]
    fn episode_needs_kitsu_backfill_short_circuits_for_single_episode() {
        // ep_count <= 1 → never need Kitsu (movies, OVAs, etc. don't
        // need per-episode title backfill). The closure is never even
        // consulted; we mark it `unreachable!` to prove that.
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
        // Episode 7 missing a title → fall back to Kitsu.
        let result = episode_needs_kitsu_backfill(12, |n| n != 7);
        assert!(result);
    }

    #[test]
    fn episode_needs_kitsu_backfill_true_when_all_titles_missing() {
        let result = episode_needs_kitsu_backfill(5, |_| false);
        assert!(result);
    }

    // ── run_metadata_sweep / refresh_all_series_metadata ─────────────

    #[tokio::test]
    async fn refresh_all_series_metadata_returns_zero_zero_on_empty_db() {
        // No series rows → run_metadata_sweep iterates an empty list
        // and returns (0 refreshed, 0 failed). The shape of the tuple
        // is part of the handler contract for `system::api_metadata_refresh`.
        let db = crate::test_support::in_memory_pool().await;
        let (refreshed, failed) = refresh_all_series_metadata(&db)
            .await
            .expect("no other sweep holds the lock");
        assert_eq!(refreshed, 0);
        assert_eq!(failed, 0);
    }

    #[tokio::test]
    async fn sweeps_report_already_running_while_the_lock_is_held() {
        // #235: two rebuild sweeps ran over the same series two
        // seconds apart. Both entry points now share
        // `METADATA_SWEEP_LOCK` with the `try_lock` shape the other
        // supervised tasks use, so the second caller gets a readable
        // Err instead of a duplicate sweep.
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
        // Three-tuple shape (rebuilt, skipped, failed) — kept for
        // handler contract even though the middle slot has been
        // hard-coded zero since the sweep refactor.
        let db = crate::test_support::in_memory_pool().await;
        let (rebuilt, skipped, failed) = rebuild_cached_metadata_for_all(&db)
            .await
            .expect("no other sweep holds the lock");
        assert_eq!(rebuilt, 0);
        assert_eq!(skipped, 0);
        assert_eq!(failed, 0);
    }
}
