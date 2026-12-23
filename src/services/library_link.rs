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
//!    for a short or mangled query), or [`season`] found it by the show's
//!    whole name.
//!
//! A single release numbered past the end of the entry steps 1 and 2 find
//! is a later part's, which [`cour`] works out, or nobody's for sure.
//!
//! Steps 3 and 4 take the hit only when the release isn't another entry's
//! ([`is_another_entrys`]), and a pack that names its seasons only for one
//! of them. The import lands a person's pick over any file, so a wrong link
//! replaces a right episode.
//!
//! No step takes a one-episode match for a release that holds other entries'
//! episodes (`outgrows`). AniList answers `Kizumonogatari` with the 2024
//! compilation film, and a pack of the three films would be filed as its
//! episodes 1 to 3.
//!
//! Every linked outcome carries the grab's episode list from
//! [`grab_episode_list`], so callers can write the grabbed tags before
//! post-processing runs. For a series whose add is still fetching its
//! metadata the list says nothing yet ([`wait_for_named_adds`]), and step 1
//! gives none for a pack that may be less than its series.

mod cour;
mod season;

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, metadata_cache, series};
use crate::services::download_client::{DownloadClient, wait_for_files};
use crate::services::grab_commit::{
    GrabFor, GrabSeries, file_slot_episodes, grab_episode_list, may_pass_later,
    relative_title_episodes, series_names,
};
use crate::services::identify::{self, Franchise};
use crate::services::manual_import::mapping::entry_from_detail;
use crate::services::manual_import::matching::title_slots;
use crate::services::numbering::{Numbering, NumberingSetting};
use crate::services::post_processing::{self, single_entry};
use crate::services::release_title::{self, ParsedTitle, SeriesAnchors};
use crate::services::{
    anilist, anime_relations, auto_expand, auto_search, library_add, logger, media, rss,
};
use cour::{Holder, Named, PastTheEnd};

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
    /// The hit is a single episode and the release numbers episodes past
    /// it. Nothing is linked or added.
    HoldsMore { al_title: String },
    /// A viable hit, but `manual_search_auto_add` is off.
    AutoAddDisabled { al_id: i64, al_title: String },
    /// The search matched but the detail fetch or the upsert failed. Kept
    /// apart from `NoMatch` so the toast doesn't claim the show isn't on
    /// AniList.
    DetailFetchFailed { al_id: i64, al_title: String },
    /// The database was too busy to add the series, and may take it a moment
    /// later. A caller answers with the error or tries again, since the
    /// download runs and nothing would import it.
    SeriesNotSaved { error: String },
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
            Self::HoldsMore { .. } => "holds_more",
            Self::AutoAddDisabled { .. } => "auto_add_disabled",
            Self::DetailFetchFailed { .. } => "detail_fetch_failed",
            // No page is told: every caller answers with the error.
            Self::SeriesNotSaved { .. } => "series_not_saved",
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
        || franchise.is_some_and(|f| {
            identify::identify_parsed(f, release).is_veto()
                || identify::is_another_film_of_the_run(f, release)
        })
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

/// Where to read the names of the release's files, which say what it holds
/// when its title doesn't (`Complete Movie Pack`).
pub enum ReleaseFiles<'a> {
    /// The client's whole list in its order, each file with whether it is
    /// ticked: one left out of the grab shows what the release is as much
    /// as the others do. Empty when there is none, and the title is all
    /// there is.
    Listed(Vec<(String, bool)>),
    /// Just added to this client, which may still be fetching the list.
    InClient {
        client: &'a dyn DownloadClient,
        hash: &'a str,
    },
}

/// How long a grab waits for the client's file list before the title alone
/// decides. The person is watching the Grab button meanwhile.
const FILE_LIST_WAIT: Duration = Duration::from_secs(10);

impl ReleaseFiles<'_> {
    /// The names and which are ticked. Empty when they can't be had.
    async fn list(self) -> Vec<(String, bool)> {
        match self {
            Self::Listed(files) => files,
            // SABnzbd names a job's files only once it has fetched them.
            Self::InClient { client, .. } if client.protocol() != "torrent" => Vec::new(),
            Self::InClient { client, hash } => wait_for_files(client, hash, FILE_LIST_WAIT)
                .await
                .map(|files| files.into_iter().map(|f| (f.name, true)).collect())
                .unwrap_or_default(),
        }
    }
}

/// A library row as the search would have found it.
fn entry_of(row: &series::Series) -> anilist::AnimeEntry {
    anilist::AnimeEntry {
        id: row.anilist_id,
        id_mal: row.mal_id,
        title_romaji: row.title_romaji.clone(),
        title_english: row.title_english.clone(),
        title_native: row.title_native.clone(),
        cover_url: row.cover_url.clone(),
        format: row.format.clone(),
        status: row.status.clone(),
        status_display: String::new(),
        episodes: row.episodes,
        season_year: row.season_year,
        source: String::new(),
        average_score: None,
    }
}

/// The numbers an entry's names carry, Roman ones included. A film series'
/// releases number each film by its place, so a `- 02` is the one episode
/// of `Kizumonogatari II` or `... Chapter 2`, not one past it. A number of
/// the show's own name (`shows`, [`numbers_of_the_show`]) counts only where
/// the entry has it once more: `Persona 3 the Movie #1` is the first film.
fn numbers_in_names(entry: &anilist::AnimeEntry, shows: &HashSet<i32>) -> HashSet<i32> {
    let mut numbers = HashSet::new();
    for name in [
        &entry.title_romaji,
        &entry.title_english,
        &entry.title_native,
    ] {
        let mut shows = shows.clone();
        numbers.extend(
            name.split(|c: char| !c.is_ascii_digit())
                .filter_map(|run| run.parse::<i32>().ok())
                .filter(|number| !shows.remove(number)),
        );
        // One letter is a word or an initial (`X`), not a number.
        numbers.extend(
            name.split(|c: char| !c.is_alphanumeric())
                .filter(|word| word.len() > 1 && word.chars().all(|c| c.is_ascii_uppercase()))
                .filter_map(release_title::roman_value)
                .map(|n| n as i32),
        );
    }
    numbers
}

/// The numbers in the name a pack's numbered files share, given with each
/// file's own: 3 for `Persona 3 the Movie - 01` and `- 02`. One that is
/// every file's own as well can be the film's place (`Movie 2 - 02`).
fn numbers_of_the_show<'a>(files: impl Iterator<Item = (&'a str, i32)>) -> HashSet<i32> {
    let mut shared: Option<HashSet<i32>> = None;
    let mut own = HashSet::new();
    for (name, number) in files {
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        let show = release_title::parse(base).series_title.unwrap_or_default();
        let numbers: HashSet<i32> = show
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|run| run.parse().ok())
            .collect();
        let still = match shared {
            Some(shared) => &shared & &numbers,
            None => numbers,
        };
        if still.is_empty() {
            return still;
        }
        shared = Some(still);
        own.insert(number);
    }
    let mut shared = shared.unwrap_or_default();
    if own.len() == 1 {
        shared.retain(|number| !own.contains(number));
    }
    shared
}

/// Whether `name` gives `number` as the film's place in its series and then
/// names the film: `Made In Abyss Movie 3 - Dawn Of The Deep Soul`. Without
/// the film's own name after it, `Movie 3` can be any film's.
fn is_the_films_place(name: &str, number: i32, entry: &anilist::AnimeEntry) -> bool {
    post_processing::FILM_NUMBER
        .captures_iter(name)
        .any(|caps| {
            caps.get(1).is_some_and(|m| {
                m.as_str().parse() == Ok(number) && al_entry_shares_token(&name[m.end()..], entry)
            })
        })
}

/// True when `entry` is a single episode and the release numbers episodes
/// past it, so what it holds is another entry's, or several entries'.
/// `series` is how the entry reads the release.
///
/// Only a number is evidence, or the film's own file left unticked. A film's
/// release with no number is the film whatever else lies beside it (a
/// trailer, a second encode), and a batch flag says nothing: BD groups put
/// `[Fin]` on a single film too. Specials and extras are a film's own bonus
/// files.
///
/// What the import would not file as the entry's doesn't count either: the
/// files beside one named as the entry (`single_entry`), and the files of a
/// batch that auto-expand gives to a sibling entry.
///
/// The import reads the ticked files alone, so they are judged alone too.
/// The first film of a pack is no episode 1 of the third, but only the third
/// film's own file says so, by its number or by its name (`tri_3_Kokuhaku`
/// reads as none): left unticked, the first would be filed as it. With that
/// file ticked, the rest of a run of films says nothing more.
async fn outgrows(
    state: &AppState,
    entry: &anilist::AnimeEntry,
    series: &GrabSeries,
    title: &str,
    is_batch: bool,
    files: ReleaseFiles<'_>,
) -> bool {
    if entry.episodes != Some(1) {
        return false;
    }
    let files = files.list().await;
    if files.is_empty() {
        let own_numbers = numbers_in_names(entry, &HashSet::new());
        let numbers = relative_title_episodes(title, series, None);
        return !release_title::parse(title).is_special_for(series.anchors())
            && numbers.iter().any(|n| *n > 1 && !own_numbers.contains(n))
            && !matches!(numbers.as_slice(), [only] if is_the_films_place(title, *only, entry));
    }

    // As auto-expand and the import read them: a file left out is an empty
    // name in its place.
    let picked: Vec<String> = files
        .iter()
        .map(|(name, ticked)| if *ticked { name.clone() } else { String::new() })
        .collect();
    let files: Vec<String> = files.into_iter().map(|(name, _)| name).collect();
    let is_ticked = |index: usize| !picked[index].is_empty();

    let numbering = series.numbering_of(title, files.iter().map(String::as_str));
    let videos: Vec<(usize, Option<media::EpisodeSpan>)> = files
        .iter()
        .enumerate()
        .filter(|(_, name)| {
            auto_search::is_media_filename(name)
                && crate::handlers::grab::file_extra_tags(name, series.anchors()).is_empty()
                && !post_processing::is_sample_file(name)
        })
        .map(|(index, name)| (index, media::parse_file_path_for(name, series.anchors())))
        .collect();
    if let [(index, Some(span))] = videos.as_slice()
        && span.first == span.last
        && is_the_films_place(&files[*index], span.first, entry)
    {
        return false;
    }
    let numbered = videos.iter().filter_map(|(index, span)| {
        let span = span.filter(|span| !span.special && span.first == span.last)?;
        Some((files[*index].as_str(), span.first))
    });
    let own_numbers = numbers_in_names(entry, &numbers_of_the_show(numbered));
    let is_past = |episode: i32| episode > 1 && !own_numbers.contains(&episode);
    // `pinned_offset`: see `PackSiblings::pinned_offset`.
    let goes_past = |span: &Option<media::EpisodeSpan>, pinned_offset: Option<i32>| {
        span.is_some_and(|span| {
            !span.special
                && span.season != Some(0)
                && match pinned_offset {
                    Some(offset) => span.last - offset > 1,
                    None => file_slot_episodes(span, numbering).any(is_past),
                }
        })
    };
    // The entry's own film, by its place in the run.
    let own_films: Vec<usize> = videos
        .iter()
        .filter(|(_, span)| {
            span.is_some_and(|span| {
                !span.special && span.first == span.last && own_numbers.contains(&span.first)
            })
        })
        .map(|(index, _)| *index)
        .collect();
    let own_film_ticked = own_films.iter().any(|index| is_ticked(*index));
    let own_film_left_out = !own_films.is_empty() && !own_film_ticked;
    let by_number = own_film_left_out || videos.iter().any(|(_, span)| goes_past(span, None));
    // `Part 1` too: the second film's titles may count it in a word
    // (`Kouhen`), which only `identify` reads.
    let may_be_another_film = |index: usize| {
        identify::film_number(&release_title::parse(&files[index]))
            .is_some_and(|number| !own_numbers.contains(&number))
    };
    if !by_number
        && videos
            .iter()
            .all(|(index, _)| is_ticked(*index) && !may_be_another_film(*index))
    {
        return false;
    }

    // A MAL entry has no relations to tell more by.
    if by_number && entry.id <= 0 {
        return true;
    }
    // The import's own copy first: a film in the library is judged with
    // AniList down.
    let detail = match metadata_cache::get_by_provider_id(&state.db, entry.id).await {
        Ok(Some(cached)) => cached.detail,
        _ => match anilist::get_anime_detail(entry.id).await {
            Ok(detail) => detail,
            Err(_) => return by_number,
        },
    };
    let franchise = identify::load_franchise(&state.db, &detail, 0, &[]).await;
    let mut videos_read = single_entry::PackFile::all_of(files.iter().map(String::as_str));
    for file in &mut videos_read {
        file.wanted = is_ticked(file.idx);
    }
    let anchors = series.anchors().clone();
    // Several parses a file, and a pack can hold hundreds.
    let Ok(read) = tokio::task::spawn_blocking(move || {
        single_entry::read_for_a_match(&videos_read, &anchors, Some(&franchise))
    })
    .await
    else {
        return true;
    };
    // `Movie II` has no number the readers of episodes see.
    let is_another_film = |(index, span): &(usize, Option<media::EpisodeSpan>)| {
        span.is_none() && read.others.contains(index)
    };
    let by_number = by_number || videos.iter().any(is_another_film);
    if read.entry.is_some() || !by_number && !read.left_out {
        return false;
    }
    // Only a batch is expanded, and only an AniList entry's.
    if !is_batch || entry.id <= 0 {
        return true;
    }
    let own_film_left_out = own_film_left_out || read.left_out;
    let mut lists = vec![(&picked, own_film_left_out)];
    // `others` are a series' episodes, one of which has the film's number.
    if !own_film_ticked || !read.others.is_empty() {
        lists.push((&files, false));
    }
    for (names, film_left_out) in lists {
        let pack = auto_expand::siblings_of_single_entry(
            &state.db,
            title,
            names,
            &detail,
            numbering,
            series.anchors(),
        )
        .await;
        let pinned_offset = pack.pinned_offset(numbering);
        let all_by_name = !pack.siblings.is_empty() && pack.siblings.iter().all(|s| !s.by_number);
        let routed: HashSet<usize> = pack
            .siblings
            .into_iter()
            .flat_map(|sibling| sibling.file_indices)
            .collect();
        let is_anothers = |video: &(usize, Option<media::EpisodeSpan>)| {
            let (index, span) = video;
            !names[*index].is_empty()
                && !routed.contains(index)
                && (film_left_out || goes_past(span, pinned_offset) || is_another_film(video))
        };
        if videos.iter().any(is_anothers) {
            return true;
        }
        // Each ticked file names the entry it goes to, whatever the rest is.
        if film_left_out && all_by_name {
            return false;
        }
    }
    false
}

/// [`LibraryLinkOutcome::HoldsMore`], logged here: the picker's commit
/// logs no outcome of its own.
async fn holds_more(
    state: &AppState,
    title_pref: &str,
    entry: &anilist::AnimeEntry,
    title: &str,
) -> LibraryLinkOutcome {
    let al_title = entry_display_title(title_pref, entry).to_string();
    logger::info(
        &state.db,
        LogCategory::Grab,
        &format!(
            "Manual grab not linked: the closest match, \"{al_title}\", has one episode and the release holds more"
        ),
        title,
    )
    .await;
    LibraryLinkOutcome::HoldsMore { al_title }
}

/// [`cour`]'s answer for the row the matcher took, whose `episodes` are the
/// release's as it reads them. Offline.
async fn holder_past_row(
    db: &sqlx::SqlitePool,
    release: &ParsedTitle,
    is_batch: bool,
    row: &series::Series,
    episodes: &[i32],
) -> Holder {
    // A number the row reads as an episode it has is that one.
    if row
        .episodes
        .is_some_and(|count| episodes.iter().any(|ep| *ep <= count))
    {
        return Holder::Itself;
    }
    let named = Named {
        id: row.anilist_id,
        names: series_names(row),
        episodes: row.episodes,
        offset: row.cumulative_prior_episodes,
    };
    let Some(past) = PastTheEnd::of(release, is_batch, named) else {
        return Holder::Itself;
    };
    let cached = metadata_cache::get_by_series_id(db, row.id)
        .await
        .ok()
        .flatten();
    past.holder(db, cached.as_ref().map(|cached| &cached.detail))
        .await
}

/// [`cour`]'s answer for the search's first hit, with the entry to go on
/// with. `Err` names an entry that could not be looked up.
async fn holder_past_hit(
    db: &sqlx::SqlitePool,
    release: &ParsedTitle,
    is_batch: bool,
    hit: &anilist::AnimeEntry,
) -> Result<(Holder, anilist::AnimeEntry), (i64, String)> {
    let offset = match series::get_by_anilist_id(db, hit.id).await {
        Ok(Some(row)) => row.cumulative_prior_episodes,
        _ => anime_relations::offset_for(hit.id, hit.id_mal).map_or(0, |rule| rule.episodes),
    };
    let named = Named {
        id: hit.id,
        names: title_slots(hit).map(str::to_string).collect(),
        episodes: hit.episodes,
        offset,
    };
    let Some(past) = PastTheEnd::of(release, is_batch, named) else {
        return Ok((Holder::Itself, hit.clone()));
    };
    // A one-episode hit's relations decide nothing here, and a film in the
    // library is linked with AniList down.
    let detail = match hit.episodes {
        Some(1) => None,
        _ => Some(
            anilist::get_anime_detail(hit.id)
                .await
                .map_err(|error| (hit.id, error))?,
        ),
    };
    let part = match past.holder(db, detail.as_ref()).await {
        Holder::Part(part) => part,
        other => return Ok((other, hit.clone())),
    };
    let entry = entry_from_detail(
        &anilist::get_anime_detail(part.id)
            .await
            .map_err(|error| (part.id, error))?,
    );
    if past.fits(&part, entry.episodes) {
        Ok((Holder::Part(part), entry))
    } else {
        Ok((Holder::Nowhere, hit.clone()))
    }
}

async fn ambiguous_row(
    db: &sqlx::SqlitePool,
    title: &str,
    row: &series::Series,
) -> LibraryLinkOutcome {
    let named = pick_title(
        &title_language(db).await,
        &row.title_english,
        &row.title_romaji,
        &row.title_native,
    )
    .to_string();
    LibraryLinkOutcome::AmbiguousMatch {
        parsed_title: extract_anime_title(title).unwrap_or_default(),
        al_title: if named.is_empty() {
            row.title.clone()
        } else {
            named
        },
    }
}

/// Wait for the metadata of the series just added that `title` can name, for
/// a caller about to ask [`resolve_or_add_series_for_grab`]: until it is in,
/// such a series cannot be told from the show's other seasons, nor its
/// episodes numbered. Answers every series whose metadata is not in even now.
pub async fn wait_for_named_adds(db: &sqlx::SqlitePool, title: &str) -> Vec<i64> {
    let mut named = Vec::new();
    for id in library_add::awaiting_metadata(db) {
        if let Ok(Some(row)) = series::get_by_id(db, id).await
            && al_entry_shares_token(title, &entry_of(&row))
        {
            named.push(id);
        }
    }
    library_add::wait_for_metadata(db, &named).await;
    library_add::awaiting_metadata(db)
}

/// The episodes of the library series `row` that the release `title` holds,
/// for a grab linked to it before its metadata was in, `posted` that day. None
/// when the release is another entry's after all.
pub(crate) async fn episodes_of_linked(
    db: &sqlx::SqlitePool,
    row: &series::Series,
    title: &str,
    is_batch: bool,
    posted: Option<time::Date>,
) -> Vec<i32> {
    let release = release_title::parse(title);
    if let Some((named, episodes)) = rss::match_library_title(db, title, is_batch).await {
        return match holder_past_row(db, &release, is_batch, &named, &episodes).await {
            Holder::Itself if named.id == row.id => episodes,
            Holder::Part(part) if part.id == row.anilist_id => part.episodes,
            _ => Vec::new(),
        };
    }
    // Linked by the AniList search, under a name the row does not have.
    if is_another_entrys_than_row(db, &release, row).await {
        return Vec::new();
    }
    let grab_series = GrabSeries::of(db, row).await.posted(posted);
    recorded_episodes(title, &release, &grab_series, is_batch)
}

/// The episodes a grab of `title` records for `series`. None for a disc volume
/// that names none: it is less than the series, and the client's file list
/// says which it holds (`auto_expand`).
fn recorded_episodes(
    title: &str,
    release: &ParsedTitle,
    series: &GrabSeries,
    is_batch: bool,
) -> Vec<i32> {
    let mut episodes = grab_episode_list(title, series, GrabFor::Whole, is_batch);
    let names_none = release.for_series(series.anchors()).episodes.is_empty();
    if episodes.len() > 1 && names_none && release.is_of_volumes() {
        episodes.clear();
    }
    episodes
}

/// Orchestrator. See module docs for the resolution chain.
pub async fn resolve_or_add_series_for_grab(
    state: &AppState,
    title: &str,
    is_batch: bool,
    files: ReleaseFiles<'_>,
) -> LibraryLinkOutcome {
    let release = release_title::parse(title);

    // 1. Cheap fuzzy match (no API).
    if let Some((row, eps)) = rss::match_library_title(&state.db, title, is_batch).await {
        let found = match holder_past_row(&state.db, &release, is_batch, &row, &eps).await {
            Holder::Itself => Some((row, eps)),
            Holder::Part(part) => match series::get_by_anilist_id(&state.db, part.id).await {
                Ok(Some(tracked)) => {
                    if is_another_entrys_than_row(&state.db, &release, &tracked).await {
                        return ambiguous_row(&state.db, title, &row).await;
                    }
                    Some((tracked, part.episodes))
                }
                // Not in the library: added below.
                _ => None,
            },
            Holder::Nowhere => return ambiguous_row(&state.db, title, &row).await,
        };
        if let Some((series, episode_numbers)) = found {
            // The matcher reads the title alone, which can be the whole run's.
            if series.episodes == Some(1) {
                let entry = entry_of(&series);
                let grab_series = GrabSeries::of(&state.db, &series).await;
                if outgrows(state, &entry, &grab_series, title, is_batch, files).await {
                    return holds_more(state, &title_language(&state.db).await, &entry, title)
                        .await;
                }
            }
            return LibraryLinkOutcome::LinkedExisting {
                series,
                episode_numbers,
            };
        }
    }

    // 2. The title's own name for the show.
    let Some(parsed_title) = extract_anime_title(title) else {
        return LibraryLinkOutcome::NoMatch { parsed_title: None };
    };

    // One read, so the stored title and the toast agree.
    let title_pref = title_language(&state.db).await;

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
            None => season::Found::show(&parsed_title, &hits),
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
    let Some(season::Found {
        entry: mut top,
        last,
        by_name,
    }) = found
    else {
        return match closest {
            Some(hit) => ambiguous(&hit),
            None => LibraryLinkOutcome::NoMatch {
                parsed_title: Some(parsed_title),
            },
        };
    };

    // A later season's entry was found by its number already.
    let mut part_episodes = None;
    if later.is_none() {
        match holder_past_hit(&state.db, &release, is_batch, &top).await {
            Ok((Holder::Itself, _)) => {}
            Ok((Holder::Part(part), entry)) => {
                part_episodes = Some(part.episodes);
                top = entry;
            }
            Ok((Holder::Nowhere, _)) => return ambiguous(&top),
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
                    al_title: entry_display_title(&title_pref, &top).to_string(),
                };
            }
        }
    }

    // 4. The hit's id in the library.
    let mut existing = series::get_by_anilist_id(&state.db, top.id)
        .await
        .ok()
        .flatten();

    // 4b. A MAL hit (AniList down) can name several library series, since
    //     AniList splits some MAL entries in two. Link only when there is
    //     one; never guess between them.
    if existing.is_none() && top.id < 0 {
        let mut rows = series::get_all_by_mal_id(&state.db, -top.id)
            .await
            .unwrap_or_default();
        if rows.len() > 1 {
            return ambiguous(&top);
        }
        existing = rows.pop();
    }
    if let Some(existing) = existing {
        if is_another_entrys_than_row(&state.db, &release, &existing).await {
            return ambiguous(&top);
        }
        let grab_series = GrabSeries::of(&state.db, &existing).await;
        if outgrows(state, &top, &grab_series, title, is_batch, files).await {
            return holds_more(state, &title_pref, &top, title).await;
        }
        let mut eps = match part_episodes {
            Some(episodes) => episodes,
            None => recorded_episodes(title, &release, &grab_series, is_batch),
        };
        eps.retain(|ep| *ep <= last);
        return LibraryLinkOutcome::LinkedByAnilist {
            series: existing,
            episode_numbers: eps,
        };
    }

    // 5. Refuse an auto-add when the hit shares no substantive token. The
    //    show's whole name will do: `Ao Ashi` has none of `Aoashi`'s.
    if !by_name && !al_entry_shares_token(&parsed_title, &top) {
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
    let numbering = anime_relations::cumulative_prior_episodes(&state.db, top.id, top.id_mal)
        .await
        .map_or(Numbering::relative(), |(offset, source)| {
            Numbering::resolve(offset, source.stored(), NumberingSetting::Automatic)
        });
    let entry_series = GrabSeries::from_entry(&top, numbering);
    if outgrows(state, &top, &entry_series, title, is_batch, files).await {
        return holds_more(state, &title_pref, &top, title).await;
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
    let (id, created) = match library_add::upsert_series(&state.db, core).await {
        Ok(added) => added,
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                "Manual grab auto-add: series upsert failed",
                &e.to_string(),
            )
            .await;
            if may_pass_later(&e) {
                return LibraryLinkOutcome::SeriesNotSaved {
                    error: e.to_string(),
                };
            }
            return LibraryLinkOutcome::DetailFetchFailed {
                al_id: top.id,
                al_title: entry_display_title(&title_pref, &top).to_string(),
            };
        }
    };
    if created {
        library_add::store_known_start(&state.db, detail.id, detail.id_mal, id).await;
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

    library_add::hydrate_beside_grab(&state.db, std::slice::from_ref(&series_row));

    let mut eps = match part_episodes {
        Some(episodes) => episodes,
        None => recorded_episodes(
            title,
            &release,
            &GrabSeries::of(&state.db, &series_row)
                .await
                .with_episode_count(detail.episodes),
            is_batch,
        ),
    };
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

    fn own_numbers(name: &str, files: &[(&str, i32)]) -> Vec<i32> {
        let entry = anilist::AnimeEntry {
            id: 1,
            id_mal: None,
            title_romaji: String::new(),
            title_english: name.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "MOVIE".to_string(),
            status: String::new(),
            status_display: String::new(),
            episodes: Some(1),
            season_year: None,
            source: String::new(),
            average_score: None,
        };
        let shows = numbers_of_the_show(files.iter().copied());
        let mut numbers: Vec<i32> = numbers_in_names(&entry, &shows).into_iter().collect();
        numbers.sort_unstable();
        numbers
    }

    #[test]
    fn a_number_of_the_shows_name_is_not_the_films() {
        let run = [
            ("[Group] Show 3 the Movie - 01 [BD].mkv", 1),
            ("Pack/[Group] Show 3 the Movie - 02 [BD].mkv", 2),
        ];
        assert_eq!(own_numbers("Show 3 the Movie #1 Harbor", &run), [1]);
        assert_eq!(own_numbers("Show 3 the Movie #3 Falling", &run), [3]);
        assert_eq!(own_numbers("Show the Movie Part 2", &run), [2]);
        // The file's own number again, and names that share none.
        let film = [("[Group] Show Movie 2 - 02 [BD].mkv", 2)];
        assert_eq!(own_numbers("Show Movie 2 Harbor", &film), [2]);
        let films = [
            ("[Group] Show 3 the Movie - 01 [BD].mkv", 1),
            ("[Group] Harbor - 02 [BD].mkv", 2),
        ];
        assert_eq!(own_numbers("Show 3 the Movie #1 Harbor", &films), [1, 3]);
    }
}
