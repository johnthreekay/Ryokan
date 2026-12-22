//! Links a Search-page grab to a library series, adding the series from
//! AniList when none matches.
//!
//! Resolution chain:
//!
//! 1. The RSS title matcher (`rss::match_library_title`), no API calls.
//! 2. The release title's show name searched on AniList
//!    (`anilist::search_anime`, which handles the MAL fallback and caching),
//!    and again without its season marker. The top hit is the entry, except
//!    for a release of a later season, whose entry [`season`] works out.
//! 3. The hit's id looked up in the library, which catches a release
//!    worded differently from every stored title.
//! 4. Auto-add: the full detail fetched and upserted, when
//!    `config.manual_search_auto_add` is on and the parsed title shares a
//!    substantive token with the hit (guards against an unrelated top hit
//!    for a short or mangled query).
//!
//! Steps 3 and 4 take the hit only when the release isn't another entry's
//! ([`is_another_entrys`]), and a pack that names its seasons only for one
//! of them. The import lands a person's pick over any file, so a wrong link
//! replaces a right episode.
//!
//! Every linked outcome carries the grab's episode list from
//! [`grab_episode_list`], so callers can write the grabbed tags before
//! post-processing runs.

mod season;

use std::collections::HashSet;
use std::sync::LazyLock;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, metadata_cache, series};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list, series_names};
use crate::services::identify::{self, Franchise};
use crate::services::numbering::Numbering;
use crate::services::release_title::{self, ParsedTitle, SeriesAnchors};
use crate::services::{anilist, anime_relations, auto_search, logger, metadata_sync, rss};

/// Result of [`resolve_or_add_series_for_grab`]: enough for the grab
/// handler to write the linkage rows and pick the toast.
#[derive(Debug, Clone)]
pub enum LibraryLinkOutcome {
    /// Matched by the RSS title matcher (no API call).
    LinkedExisting {
        series: series::Series,
        episode_numbers: Vec<i32>,
    },
    /// Matched by the AniList search hit's id (or the one library row of
    /// a MAL hit's id).
    LinkedByAnilist {
        series: series::Series,
        episode_numbers: Vec<i32>,
    },
    /// No library row matched, so the AniList hit was added. The resolver
    /// has already started the metadata hydration.
    AutoAdded {
        series: series::Series,
        episode_numbers: Vec<i32>,
    },
    /// The hit shares no substantive token with the parsed title, a MAL
    /// hit's id names several library series, the release is another
    /// entry's than the hit, or no hit is the season it names. Nothing is
    /// linked or added.
    AmbiguousMatch {
        parsed_title: String,
        al_title: String,
    },
    /// A viable hit, but `manual_search_auto_add` is off.
    AutoAddDisabled { al_id: i64, al_title: String },
    /// The search matched but the detail fetch or the upsert failed. Kept
    /// apart from `NoMatch` so the toast doesn't claim the show isn't on
    /// AniList.
    DetailFetchFailed { al_id: i64, al_title: String },
    /// Neither AniList nor MAL answered the search, so whether they have
    /// the show is unknown.
    SearchFailed { parsed_title: String },
    /// The title named no show, or the search came up empty.
    NoMatch { parsed_title: Option<String> },
}

impl LibraryLinkOutcome {
    /// The grab response's `link_status`. `static/js/search.js` picks the
    /// toast by it, so a new variant needs a new tag.
    pub fn tag(&self) -> &'static str {
        match self {
            Self::LinkedExisting { .. } => "linked",
            Self::LinkedByAnilist { .. } => "linked",
            Self::AutoAdded { .. } => "added",
            Self::AmbiguousMatch { .. } => "ambiguous",
            Self::AutoAddDisabled { .. } => "auto_add_disabled",
            Self::DetailFetchFailed { .. } => "detail_fetch_failed",
            Self::SearchFailed { .. } => "search_failed",
            Self::NoMatch { .. } => "no_match",
        }
    }

    // Deliberately no `series_title()`: `series.title` keeps the language
    // in force at add time, so a display title comes from `pick_title`
    // with the current `config.title_language`.
}

/// What a release title says about which show it is
/// (`release_title`'s `series_title`: markers, subtitles and alternates
/// kept, up to the episode or the metadata). `None` when it names none
/// (`S02E04E05.720p`) or is blank.
pub fn extract_anime_title(release_title: &str) -> Option<String> {
    crate::services::release_title::parse(release_title)
        .series_title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Tokens of 3+ characters that never identify a show (form markers,
/// codecs, sources, resolutions, English fillers). Without them `Show OVA`
/// and `OVA Anthology` would share a token.
static SUBSTANTIVE_STOPWORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        // Anime-form markers.
        "ova", "ona", "oad", "oav", "amv", "ncop", "nced", "raw", "dub", "sub", "subs",
        // Source / encode / container.
        "web", "bdmv", "bluray", "dvdrip", "hdtv", "webrip", "bdrip", "hdrip", "mkv", "mp4", "m4v",
        "avc", "hevc", "h264", "h265", "x264", "x265", "aac", "flac", "opus", "ass", "srt",
        // Resolution / quality fields.
        "1080", "1080p", "2160", "2160p", "720p", "480p",
        // Season and part words the parsed series title keeps.
        "season", "seasons", "saison", "part", "cour",
        // English fillers that survive the 3-char filter.
        "the", "and", "for", "with", "from", "but", "you", "all", "any", "are", "was", "has",
        "have", "had", "her", "his", "him", "she", "they", "them", "our", "out", "who", "not",
        "its",
    ])
});

/// True when `parsed` and `candidate` share an alphanumeric token of at
/// least 3 characters that is not in [`SUBSTANTIVE_STOPWORDS`]
/// (case-insensitive). Numeric tokens such as "100" count.
pub fn share_substantive_token(parsed: &str, candidate: &str) -> bool {
    fn tokens(s: &str) -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.chars().count() >= 3 && !SUBSTANTIVE_STOPWORDS.contains(t))
            .map(|t| t.to_string())
            .collect()
    }
    let parsed_tokens = tokens(parsed);
    if parsed_tokens.is_empty() {
        return false;
    }
    let candidate_tokens = tokens(candidate);
    parsed_tokens.iter().any(|t| candidate_tokens.contains(t))
}

/// True when `parsed` shares a substantive token with any of the entry's
/// three titles: groups name a show in different languages.
fn al_entry_shares_token(parsed: &str, entry: &anilist::AnimeEntry) -> bool {
    [
        &entry.title_romaji,
        &entry.title_english,
        &entry.title_native,
    ]
    .iter()
    .any(|slot| !slot.is_empty() && share_substantive_token(parsed, slot))
}

/// The title in the language `pref` names (`config.title_language`), else
/// the next non-empty one (AniList often has no English title for an
/// unlicensed show). An unknown `pref` reads as "english", as the
/// settings save coerces it.
pub fn pick_title<'a>(
    pref: &str,
    title_english: &'a str,
    title_romaji: &'a str,
    title_native: &'a str,
) -> &'a str {
    let chain: [&str; 3] = match pref {
        "romaji" => [title_romaji, title_english, title_native],
        "native" => [title_native, title_romaji, title_english],
        _ => [title_english, title_romaji, title_native],
    };
    chain.into_iter().find(|s| !s.is_empty()).unwrap_or("")
}

fn entry_display_title<'a>(pref: &str, entry: &'a anilist::AnimeEntry) -> &'a str {
    pick_title(
        pref,
        &entry.title_english,
        &entry.title_romaji,
        &entry.title_native,
    )
}

fn detail_display_title<'a>(pref: &str, detail: &'a anilist::AnimeDetail) -> &'a str {
    pick_title(
        pref,
        &detail.title_english,
        &detail.title_romaji,
        &detail.title_native,
    )
}

/// `config.title_language`, "english" when unset or unreadable.
pub async fn title_language(db: &sqlx::SqlitePool) -> String {
    config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.title_language)
        .unwrap_or_else(|| "english".to_string())
}

/// Whether the release is another entry's than the one the search found.
/// The search asks for the show's name without the note beside it, and the
/// first answer is usually the franchise's first entry, so a release the
/// matcher has just refused for that entry comes back to it here: `Houkago
/// Shounen Hanako-kun (Zoku-hen) - 02`, `Stardust Crusaders (Battle In
/// Egypt) Episode 01`, `Demon Slayer - Kimetsu no Yaiba S4+S5`. `names`
/// are the hit's own titles.
fn is_another_entrys(
    release: &ParsedTitle,
    names: &[String],
    (format, episodes): (&str, Option<i32>),
    numbering: Numbering,
    franchise: Option<&Franchise>,
) -> bool {
    let named = names
        .iter()
        .find_map(|name| release_title::season_marker(name));
    let anchors = SeriesAnchors::new(names);
    // One season's number is `identify`'s to judge: a series can carry one
    // its own name doesn't have.
    let sequel = release.names_a_sequel()
        && !numbering.season_allowed(release, named.unwrap_or(0), &anchors);
    // A pack of several is refused by the matcher's rule. `identify` needs
    // the entry the pack is for, which is out of its reach when only the
    // hit's direct relations are cached.
    let left_out = || {
        rss::PackEntry {
            format,
            episodes,
            named,
            franchise,
            numbering,
            anchors: &anchors,
        }
        .left_out_of(release)
    };
    sequel
        || left_out()
        || franchise.is_some_and(|f| identify::identify_parsed(f, release).is_veto())
}

/// [`is_another_entrys`] for a library row. With no cached metadata only
/// the row's names can say.
async fn is_another_entrys_than_row(
    db: &sqlx::SqlitePool,
    release: &ParsedTitle,
    row: &series::Series,
) -> bool {
    let franchise = match metadata_cache::get_by_series_id(db, row.id).await {
        Ok(Some(cached)) => Some(
            identify::load_franchise(
                db,
                &cached.detail,
                row.cumulative_prior_episodes,
                &row.alternate_title_list(),
            )
            .await,
        ),
        _ => None,
    };
    is_another_entrys(
        release,
        &series_names(row),
        (&row.format, row.episodes),
        row.numbering(),
        franchise.as_deref(),
    )
}

/// Store what the rules and the TVDB mappings alone say of where a row just
/// added starts. The metadata refresh stores the whole of it, but the grab's
/// episode list is written now, and a download can be done first: `S04E37`
/// is the third part's episode 13, and no episode of it before this.
async fn store_known_start(
    db: &sqlx::SqlitePool,
    anilist_id: i64,
    mal_id: Option<i64>,
    series_id: i64,
) {
    let Ok(Some(row)) = series::get_by_id(db, series_id).await else {
        return;
    };
    let Some((offset, source)) =
        anime_relations::cumulative_prior_episodes(db, anilist_id, mal_id).await
    else {
        return;
    };
    let tag_season = source.tag_season_to_store(&row, anilist_id, offset).await;
    if offset == 0 && tag_season.is_none() {
        return;
    }
    let decided = matches!(source, anime_relations::OffsetSource::Rule(_));
    if let Err(e) = series::update_cumulative_prior_episodes(
        db,
        series_id,
        offset,
        source.stored(),
        tag_season,
        decided,
    )
    .await
    {
        tracing::warn!(
            series_id,
            "failed to store where an added series starts: {e}"
        );
    }
}

/// Orchestrator. See module docs for the resolution chain.
pub async fn resolve_or_add_series_for_grab(
    state: &AppState,
    title: &str,
    is_batch: bool,
) -> LibraryLinkOutcome {
    // 1. Cheap fuzzy match (no API).
    if let Some((s, eps)) = rss::match_library_title(&state.db, title, is_batch).await {
        return LibraryLinkOutcome::LinkedExisting {
            series: s,
            episode_numbers: eps,
        };
    }

    // 2. The title's own name for the show.
    let Some(parsed_title) = extract_anime_title(title) else {
        return LibraryLinkOutcome::NoMatch { parsed_title: None };
    };

    // One read, so the stored title and the toast agree.
    let title_pref = title_language(&state.db).await;

    let release = release_title::parse(title);
    let ambiguous = |hit: &anilist::AnimeEntry| LibraryLinkOutcome::AmbiguousMatch {
        parsed_title: parsed_title.clone(),
        al_title: entry_display_title(&title_pref, hit).to_string(),
    };

    // 3. AniList search (MAL fallback inside).
    let later = season::LaterSeason::of(&release);
    let bare_name = later
        .as_ref()
        .map(|later| later.bare_name.as_str())
        .filter(|name| *name != parsed_title);
    let mut found = None;
    let mut closest = None;
    for query in std::iter::once(parsed_title.as_str()).chain(bare_name) {
        let hits = match anilist::search_anime(query).await {
            Ok(hits) => hits,
            Err(e) => {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    &format!("Manual grab not linked: the search for \"{query}\" failed"),
                    &e,
                )
                .await;
                return LibraryLinkOutcome::SearchFailed { parsed_title };
            }
        };
        let Some(top) = hits.first() else {
            continue;
        };
        found = match &later {
            None => Some(season::Found::whole(top)),
            Some(later) => match later.entry(&hits).await {
                Ok(found) => found,
                Err((al_id, e)) => {
                    logger::warn(
                        &state.db,
                        LogCategory::Library,
                        &format!("Manual grab not linked: AL detail fetch failed for id={al_id}"),
                        &e,
                    )
                    .await;
                    return LibraryLinkOutcome::DetailFetchFailed {
                        al_id,
                        al_title: entry_display_title(&title_pref, top).to_string(),
                    };
                }
            },
        };
        if found.is_some() {
            break;
        }
        closest.get_or_insert_with(|| top.clone());
    }
    let Some(season::Found { entry: top, last }) = found else {
        return match closest {
            Some(hit) => ambiguous(&hit),
            None => LibraryLinkOutcome::NoMatch {
                parsed_title: Some(parsed_title),
            },
        };
    };

    // 4. The hit's id in the library.
    if let Ok(Some(existing)) = series::get_by_anilist_id(&state.db, top.id).await {
        if is_another_entrys_than_row(&state.db, &release, &existing).await {
            return ambiguous(&top);
        }
        let mut eps = grab_episode_list(
            title,
            &GrabSeries::of(&state.db, &existing).await,
            GrabFor::Whole,
            is_batch,
        );
        eps.retain(|ep| *ep <= last);
        return LibraryLinkOutcome::LinkedByAnilist {
            series: existing,
            episode_numbers: eps,
        };
    }

    // 4b. A MAL hit (AniList down) can name several library series, since
    //     AniList splits some MAL entries in two. Link only when there is
    //     one; never guess between them.
    if top.id < 0 {
        let rows = series::get_all_by_mal_id(&state.db, -top.id)
            .await
            .unwrap_or_default();
        match rows.len() {
            0 => {}
            1 => {
                let existing = rows.into_iter().next().expect("one row");
                if is_another_entrys_than_row(&state.db, &release, &existing).await {
                    return ambiguous(&top);
                }
                let eps = grab_episode_list(
                    title,
                    &GrabSeries::of(&state.db, &existing).await,
                    GrabFor::Whole,
                    is_batch,
                );
                return LibraryLinkOutcome::LinkedByAnilist {
                    series: existing,
                    episode_numbers: eps,
                };
            }
            _ => return ambiguous(&top),
        }
    }

    // 5. Refuse an auto-add when the hit shares no substantive token.
    if !al_entry_shares_token(&parsed_title, &top) {
        return ambiguous(&top);
    }

    // 6. The auto-add toggle.
    let auto_add = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.manual_search_auto_add)
        .unwrap_or(true);
    if !auto_add {
        return LibraryLinkOutcome::AutoAddDisabled {
            al_id: top.id,
            al_title: entry_display_title(&title_pref, &top).to_string(),
        };
    }

    // 7. Fetch the detail and upsert.
    let detail = match anilist::get_anime_detail(top.id).await {
        Ok(d) => d,
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Manual grab auto-add: AL detail fetch failed for id={}",
                    top.id
                ),
                &e,
            )
            .await;
            return LibraryLinkOutcome::DetailFetchFailed {
                al_id: top.id,
                al_title: entry_display_title(&title_pref, &top).to_string(),
            };
        }
    };

    let franchise = identify::load_franchise(&state.db, &detail, 0, &[]).await;
    if is_another_entrys(
        &release,
        &auto_search::collect_aliases(&detail),
        (&detail.format, detail.episodes),
        Numbering::relative(),
        Some(&franchise),
    ) {
        return ambiguous(&top);
    }

    let display_title = detail_display_title(&title_pref, &detail).to_string();
    let core = series::SeriesCore {
        anilist_id: detail.id,
        mal_id: detail.id_mal,
        title: &display_title,
        title_romaji: &detail.title_romaji,
        title_english: &detail.title_english,
        title_native: &detail.title_native,
        cover_url: &detail.cover_url,
        format: &detail.format,
        status: &detail.status,
        episodes: detail.episodes,
        season_year: detail.season_year,
        end_year: detail.end_year,
    };
    let (id, created) = match crate::services::library_add::upsert_series(&state.db, core).await {
        Ok(added) => added,
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                "Manual grab auto-add: series upsert failed",
                &e.to_string(),
            )
            .await;
            return LibraryLinkOutcome::DetailFetchFailed {
                al_id: top.id,
                al_title: entry_display_title(&title_pref, &top).to_string(),
            };
        }
    };
    if created {
        store_known_start(&state.db, detail.id, detail.id_mal, id).await;
    }
    let series_row = match series::get_by_id(&state.db, id).await {
        Ok(Some(s)) => s,
        _ => {
            return LibraryLinkOutcome::DetailFetchFailed {
                al_id: top.id,
                al_title: entry_display_title(&title_pref, &top).to_string(),
            };
        }
    };

    // The same detached metadata hydration the Add New page starts.
    let db_clone = state.db.clone();
    let series_clone = series_row.clone();
    tokio::spawn(async move {
        if let Err(e) =
            metadata_sync::refresh_series_metadata(&db_clone, &series_clone, false).await
        {
            logger::warn(
                &db_clone,
                LogCategory::AniList,
                &format!(
                    "Failed to hydrate metadata for auto-added series {}",
                    series_clone.title
                ),
                &e,
            )
            .await;
        }
    });

    let mut eps = grab_episode_list(
        title,
        &GrabSeries::of(&state.db, &series_row)
            .await
            .with_episode_count(detail.episodes),
        GrabFor::Whole,
        is_batch,
    );
    eps.retain(|ep| *ep <= last);
    LibraryLinkOutcome::AutoAdded {
        series: series_row,
        episode_numbers: eps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_anime_title_handles_grouped_release() {
        let parsed = extract_anime_title("[Group] Mob Psycho 100 - 12 [1080p].mkv");
        assert_eq!(parsed.as_deref(), Some("Mob Psycho 100"));
    }

    #[test]
    fn extract_anime_title_handles_batch_with_range() {
        let parsed =
            extract_anime_title("[Group] Ousama Ranking S01 (BDRip 1080p HEVC FLAC) [Dual-Audio]");
        // The season marker may ride along; only a usable title is checked.
        let parsed = parsed.expect("a title from a clean BD batch");
        assert!(
            parsed.to_lowercase().contains("ousama") || parsed.to_lowercase().contains("ranking"),
            "expected the parsed title to contain a substantive token from the release title; got {:?}",
            parsed
        );
    }

    #[test]
    fn extract_anime_title_returns_none_for_empty() {
        assert_eq!(extract_anime_title(""), None);
        assert_eq!(extract_anime_title("    "), None);
    }

    #[test]
    fn extract_anime_title_strips_nul_bytes_without_panic() {
        let parsed = extract_anime_title("[Group] Tit\0le - 01");
        assert!(parsed.is_some(), "NUL strip should leave a parsable title");
    }

    #[test]
    fn share_substantive_token_matches_overlapping_words() {
        assert!(share_substantive_token(
            "Mob Psycho 100",
            "Mob Psycho 100 III"
        ));
        assert!(share_substantive_token(
            "Ousama Ranking",
            "Ranking of Kings"
        ));
    }

    #[test]
    fn share_substantive_token_rejects_unrelated_pairs() {
        assert!(!share_substantive_token("Mob Psycho 100", "Spy x Family"));
        // No shared 3+-char token even though both have "of".
        assert!(!share_substantive_token("Land of the Lustrous", "Of Time"));
    }

    #[test]
    fn share_substantive_token_drops_short_tokens() {
        // 2-char tokens never count.
        assert!(!share_substantive_token("OP NCOP", "ED NCED"));
    }

    #[test]
    fn share_substantive_token_rejects_stopword_only_overlap() {
        assert!(!share_substantive_token("Show OVA", "OVA Anthology"));
        assert!(!share_substantive_token(
            "The Eminence in Shadow",
            "The Quintessential Quintuplets"
        ));
        // A real shared token still matches among stop-words.
        assert!(share_substantive_token(
            "The Mob Psycho 100 OVA",
            "Mob Psycho 100 III"
        ));
    }

    #[test]
    fn a_sequel_note_is_judged_by_the_hits_own_names() {
        let refused = |release: &str, names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            is_another_entrys(
                &release_title::parse(release),
                &names,
                ("TV", Some(12)),
                Numbering::relative(),
                None,
            )
        };
        let noted = "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]";
        assert!(refused(
            noted,
            &["Houkago Shounen Hanako-kun", "After-school Hanako-kun"]
        ));
        assert!(!refused(
            noted,
            &[
                "Houkago Shounen Hanako-kun 2",
                "After-school Hanako-kun Season 2"
            ]
        ));
        assert!(!refused(
            "[SubsPlease] Houkago Shounen Hanako-kun - 02 (1080p) [2CA9D193].mkv",
            &["Houkago Shounen Hanako-kun", "After-school Hanako-kun"]
        ));
        assert!(!refused(
            "[Group] Kingdom (Zoku-hen) - 02 [1080p]",
            &["Kingdom (Zoku-hen)"]
        ));
        // A season number alone decides nothing here.
        assert!(!refused("[Group] Kingdom S02E02 [1080p]", &["Kingdom"]));
    }

    /// A show's seasons on one chain: id, romaji, English title, format and
    /// TVDB season.
    type Season = (i64, &'static str, &'static str, &'static str, i32);

    fn franchise_of(seasons: &[Season], target: i64) -> Franchise {
        identify::FranchiseGraph {
            nodes: seasons
                .iter()
                .map(|&(id, romaji, english, format, _)| identify::GraphNode {
                    id,
                    title_romaji: romaji.to_string(),
                    title_english: english.to_string(),
                    format: format.to_string(),
                    episodes: Some(12),
                    ..Default::default()
                })
                .collect(),
            edges: seasons
                .windows(2)
                .map(|pair| identify::GraphEdge {
                    from: pair[1].0,
                    to: pair[0].0,
                    relation: "PREQUEL".to_string(),
                })
                .collect(),
            tvdb: seasons
                .iter()
                .map(|season| identify::TvdbRow {
                    id: season.0,
                    tvdb_id: 1,
                    season: season.4,
                    episode_offset: Some(0),
                })
                .collect(),
            ..Default::default()
        }
        .build(target, &[])
        .expect("the target is a node")
    }

    /// Real titles and AniList's names. `identify` lets the last season
    /// through: no other entry fits the title better by its name.
    #[test]
    fn a_pack_of_seasons_is_refused_for_a_season_outside_it() {
        let konosuba: &[Season] = &[
            (
                21202,
                "Kono Subarashii Sekai ni Shukufuku wo!",
                "KONOSUBA -God's blessing on this wonderful world!",
                "TV",
                1,
            ),
            (
                21699,
                "Kono Subarashii Sekai ni Shukufuku wo! 2",
                "KONOSUBA -God's blessing on this wonderful world! 2",
                "TV",
                2,
            ),
            (
                136804,
                "Kono Subarashii Sekai ni Shukufuku wo! 3",
                "KONOSUBA -God's blessing on this wonderful world! 3",
                "TV",
                3,
            ),
            (
                187924,
                "Kono Subarashii Sekai ni Shukufuku wo! 4",
                "",
                "TV",
                4,
            ),
        ];
        let kimi: &[Season] = &[
            (
                6045,
                "Kimi ni Todoke",
                "Kimi ni Todoke: From Me to You",
                "TV",
                1,
            ),
            (
                9656,
                "Kimi ni Todoke 2ND SEASON",
                "Kimi ni Todoke: From Me to You Season 2",
                "TV",
                2,
            ),
            (
                168872,
                "Kimi ni Todoke 3RD SEASON",
                "Kimi ni Todoke: From Me to You Season 3",
                "ONA",
                3,
            ),
        ];
        for (seasons, title) in [
            (
                konosuba,
                "[Anime Time] KonoSuba - God\u{2019}s Blessing On This Wonderful World! (Season 1,2,3 + OVA + Movie) [BD] [Dual Audio][1080p][HEVC 10bit x265][OPUS][Multi Sub] [Batch] Kono Subarashii Sekai ni Shukufuku o!",
            ),
            (
                kimi,
                "Kimi ni Todoke - From Me to You - S1-2 [1080][Dual-Audio][Multi-Subs][KiChiDo]",
            ),
        ] {
            let release = release_title::parse(title);
            for (at, &(id, romaji, english, format, _)) in seasons.iter().enumerate() {
                let refused = is_another_entrys(
                    &release,
                    &[romaji.to_string(), english.to_string()],
                    (format, Some(12)),
                    Numbering::relative(),
                    Some(&franchise_of(seasons, id)),
                );
                assert_eq!(refused, at + 1 == seasons.len(), "{romaji}: {title}");
            }
        }
    }

    /// With no metadata cached only the names say which season a row is,
    /// and one they give no season for is the first.
    #[test]
    fn a_pack_of_seasons_is_judged_by_the_names_alone_before_the_metadata_is_in() {
        let refused = |title: &str, name: &str| {
            is_another_entrys(
                &release_title::parse(title),
                &[name.to_string()],
                ("TV", Some(12)),
                Numbering::relative(),
                None,
            )
        };
        let first_two = "[Judas] Mob Psycho 100 (Seasons 1-2 + OVA + Specials) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)";
        assert!(!refused(first_two, "Mob Psycho 100"));
        assert!(!refused(first_two, "Mob Psycho 100 II"));
        assert!(refused(first_two, "Mob Psycho 100 III"));
        let later = "[Tenrai-Sensei] Demon Slayer - Kimetsu no Yaiba S4+S5 [BD][1080p][HEVC 10bit x265][Dual Audio]  Katanakaji no Sato-hen (Swordsmith Village Arc) | Hashira Geiko-hen (Hashira Training Arc)";
        assert!(refused(later, "Kimetsu no Yaiba"));
    }

    #[test]
    fn pick_title_returns_user_preferred_slot_when_filled() {
        assert_eq!(
            pick_title("english", "Eng", "Rom", "Nat"),
            "Eng",
            "english pref → english slot"
        );
        assert_eq!(
            pick_title("romaji", "Eng", "Rom", "Nat"),
            "Rom",
            "romaji pref → romaji slot"
        );
        assert_eq!(
            pick_title("native", "Eng", "Rom", "Nat"),
            "Nat",
            "native pref → native slot"
        );
    }

    #[test]
    fn pick_title_falls_back_through_chain_when_preferred_slot_empty() {
        assert_eq!(
            pick_title("english", "", "Romaji Title", "ロマジ"),
            "Romaji Title"
        );
        assert_eq!(pick_title("romaji", "", "", "ネイティブ"), "ネイティブ");
        // Unknown pref reads as english.
        assert_eq!(pick_title("klingon", "Eng", "Rom", "Nat"), "Eng");
    }

    #[test]
    fn pick_title_returns_empty_when_all_slots_empty() {
        assert_eq!(pick_title("english", "", "", ""), "");
    }
}
