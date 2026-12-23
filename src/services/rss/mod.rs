use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    sync::{Arc, LazyLock},
};

use regex_lite::Regex;

use crate::services::health::outcomes::{self, Service};
use crate::{
    AppState,
    models::log::LogCategory,
    models::{config, episode_tags, local_metadata, mal_entry_titles, monitoring, rss, series},
    services::grab_commit::{GrabFor, GrabSeries, grab_episode_list},
    services::group_filter::GroupFilter,
    services::scoring,
    services::source::{self, ClassificationResult, Resolution, Source},
    services::upgrade::GrabsSeen,
    services::{
        anilist::AnimeDetail, auto_search, cour_tags, grab_narrowing, identify, indexers,
        library_add, library_root, logger, media, monitoring as monitoring_service, numbering,
        own_season, quality, release_title,
    },
};

pub mod feed;
mod pack_files;
use feed::{build_item_key, fetch_feeds, hashless_item_key};
pub use pack_files::PackRefusal;

/// Why a release whose title ends in `.ass` or `.zip` is not taken, as the
/// automatic search does not (`auto_search::names_a_non_video_file`).
const NOT_A_VIDEO: &str = "The title names a subtitle file or an archive, not a video";

/// The `(rss_seen.source, rss_seen.source_id)` pair for a source.
fn source_dedup_key(s: &RssSource) -> (&'static str, Option<i64>) {
    match s {
        RssSource::Nyaa => ("nyaa", None),
        RssSource::Indexer { id, .. } => ("indexer", Some(*id)),
        RssSource::UserFeed { id, .. } => ("direct", Some(*id)),
    }
}

/// The client an item is sent to: the one downloading it already, else by
/// its source's pin (`config.nyaa_download_client_id`,
/// `indexers.download_client_id`, `direct_rss_feeds.download_client_id`),
/// else a default. An `Err` rejects this item only, with that reason.
/// `direct_feed_pins` is loaded once per sync so the grab loop does no
/// query per item.
async fn resolve_dispatch_for_item(
    state: &AppState,
    cfg: &config::Config,
    item: &RssItem,
    info_hash: &str,
    direct_feed_pins: &std::collections::HashMap<i64, Option<i64>>,
) -> crate::ClientRoute {
    if let Some(route) = state.client_downloading(info_hash).await {
        return route;
    }
    match &item.source {
        RssSource::Nyaa => {
            state
                .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
                .await
        }
        RssSource::Indexer { id, .. } => state.client_for_indexer_with_id(Some(*id)).await,
        // By what the item is: a torrent client answers Ok to an NZB and
        // adds nothing.
        RssSource::UserFeed { id, name, .. } => {
            state
                .client_for_source(
                    name,
                    direct_feed_pins.get(id).copied().flatten(),
                    item_protocol(item),
                )
                .await
        }
    }
}

/// What a feed item's download is, read off its links: a magnet or a
/// `.torrent` is a torrent, a `.nzb` is Usenet. `None` when the links
/// don't say.
pub fn item_protocol(item: &RssItem) -> Option<&'static str> {
    if !item.magnet.is_empty() {
        return Some("torrent");
    }
    let link = item.link.to_ascii_lowercase();
    let download = item.torrent.to_ascii_lowercase();
    if link.contains(".torrent") || download.contains(".torrent") {
        return Some("torrent");
    }
    let nzb = |url: &str| {
        url.split(['?', '#'])
            .next()
            .is_some_and(|p| p.ends_with(".nzb"))
    };
    if nzb(&link) || nzb(&download) {
        return Some("usenet");
    }
    None
}

pub(crate) static RSS_SYNC_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Whether a sync is running right now. The Sync now handler and the
/// scheduled loop ask before they mark a run started, so a refused run
/// does not write over the row of the one still going.
pub fn is_running() -> bool {
    RSS_SYNC_LOCK.try_lock().is_err()
}

// ── Pre-compiled regexes ───────────────────────────────────────────────────
static RE_CORE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:season\s*\d+|\d+(?:st|nd|rd|th)\s+(?:season|cour)|s\d{1,2}(?:e\d{1,4})?|part\s*\d+|cour\s*\d+|final|end(?:ing)?s?)\b").unwrap()
});
// A list of parts in a series' own title ("4th Season Part 1 & 2",
// normalized "part 1 2"), cut whole from its core: `RE_CORE_TITLE` alone
// leaves the "2". Aliases only: in a release title the number after a
// part is its episode (`Part 2 - 05`).
static RE_ALIAS_PART_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bpart\s*\d+(?:\s+(?:and\s+)?\d+)+\b").unwrap());

/// Which feed produced an item: for logs, `rss_seen`, and the client pin
/// (`resolve_dispatch_for_item`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RssSource {
    /// Nyaa's own feed. Out-of-band: never a row in `direct_rss_feeds`
    /// or `indexers`.
    Nyaa,
    /// A `direct_rss_feeds` row.
    UserFeed { id: i64, name: String },
    /// A torznab / newznab indexer with `rss_enabled = 1`. `kind` is its
    /// protocol.
    Indexer { id: i64, name: String, kind: String },
}

impl RssSource {
    /// Label for log lines. Keep the strings stable.
    pub fn label(&self) -> String {
        match self {
            RssSource::Nyaa => "nyaa".to_string(),
            RssSource::UserFeed { name, .. } => format!("feed:{name}"),
            RssSource::Indexer { kind, name, .. } => format!("{kind}:{name}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RssItem {
    pub title: String,
    pub link: String,
    pub guid: String,
    pub torrent: String,
    pub magnet: String,
    pub info_hash: String,
    pub group: String,
    pub resolution: String,
    pub is_batch: bool,
    /// The torznab / newznab categories it is filed under; empty when the
    /// feed gives none (Nyaa, a plain RSS feed).
    pub categories: Vec<i32>,
    /// The day it was posted, when the feed says.
    pub posted: Option<time::Date>,
    pub source: RssSource,
    /// A newznab item's post. `None` for a torrent, and for a direct feed.
    pub usenet: Option<crate::models::grabbed_torrents::UsenetPost>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncSummary {
    pub items_seen: i32,
    pub matched: i32,
    pub grabbed: i32,
    pub skipped: i32,
    pub detail: String,
}

#[derive(Clone)]
struct ParsedRelease {
    normalized_title: String,
    /// `normalized_title`'s words in order.
    normalized_words: Vec<String>,
    core_title: String,
    collapsed_title: String,
    collapsed_core_title: String,
    /// The title as `release_title` reads it, the reading every other
    /// path uses; episodes come from it per series (`for_series`).
    title: release_title::ParsedTitle,
    /// The release's own show name (`title.series_title`), normalized,
    /// and its words in order: what an entry name has to fill
    /// (`SeriesMeta::named_by_entry_name`). Empty when the parser read
    /// no series title.
    series_title_normalized: String,
    series_title_words: Vec<String>,
    /// What the normalized title drops: the words in brackets and the marks
    /// (`auto_search::name_marks`).
    dropped_words: Vec<String>,
    /// Every word of the title in order, the ones in brackets too.
    all_words: Vec<String>,
    season_hint: Option<i32>,
    /// A later part of a season (2 or more) that the release's own show
    /// name states (`Show S02 Part 2 - E01`), never one an episode's
    /// title holds (`S03E11 Tokyo No 1 Colony Part 5`).
    name_part: Option<i32>,
    /// The episode claim is bound to a season (`S02E05`, `S2 - 05`).
    season_bound: bool,
    parse_mode: &'static str,
    /// The year it was posted, this one when the source doesn't say.
    posted_year: i32,
}

#[derive(Clone)]
struct MatchResult {
    series: series::Series,
    parsed: ParsedRelease,
    resolved_eps: HashSet<i32>,
    alias_score: f32,
    resolution_mode: &'static str,
}

struct CandidateDecision {
    reject_reason: Option<String>,
    new_episode_count: i32,
    is_upgrade: bool,
}

#[derive(Clone)]
struct SeriesMeta {
    series: series::Series,
    /// How far a series that has not started can be out
    /// (`local_metadata::out_before_start`). `None` for one that has.
    out_before_start: Option<i64>,
    /// Every alias form (titles, their normalized and core forms, the
    /// season variants), each normalized once with its token set, words
    /// and collapsed form: the sweep matches every feed item and about
    /// 5,000 history titles against every row.
    alias_forms: Vec<AliasForm>,
    core_aliases: Vec<String>,
    /// Token sets of `core_aliases`, index for index.
    core_tokens: Vec<HashSet<String>>,
    collapsed_aliases: Vec<String>,
    collapsed_core_aliases: Vec<String>,
    season_num: Option<i32>,
    /// The season the row's own names give with a season word, ordinal,
    /// tag or Roman numeral (`season_num` unless that came only from a
    /// `Part N` / `Cour N`): a release naming this season may be named by
    /// less of an alias (`AliasSet::own_season_words`). A split part's
    /// TVDB season opens the same rule (`own_season_words_for`).
    named_season: Option<i32>,
    /// `named_season` is the season the entry comes beside, not its own
    /// (`SequelBase::side_entry`): "3rd Season: Kanwa - Diablo Nikki" is a
    /// special, and `S3` alone leaves its name out.
    beside_its_season: bool,
    /// The parts of a season the row's own names give (`Part 2`, `Cour
    /// 2`). A release naming another part of the row's season is that
    /// part's (`named_by_season`).
    named_parts: HashSet<i32>,
    /// What an alias may hold beyond a release's name when the release
    /// names `named_season`: every word of the entry's own names
    /// (`auto_search::entry_name_segments`, from the cached detail) and
    /// the season's number. "Jujutsu Kaisen - S03E08" is inside
    /// "JUJUTSU KAISEN Season 3: The Culling Game Part 1".
    own_season_words: HashSet<String>,
    /// The aliases every form above was built from.
    aliases: Vec<String>,
    /// The series' own names for `release_title`'s series-aware reading:
    /// its aliases, and with a cached detail its entry names and
    /// franchise names too (`with_detail`).
    anchors: release_title::SeriesAnchors,
    /// The entry's own names inside its compound titles
    /// (`auto_search::entry_name_segments`) that are distinctive enough to
    /// name it (`EntryName::qualifying`): "Steel Ball Run" for "JoJo no
    /// Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE". Second-tier
    /// aliases (`named_by_entry_name`). Empty without a cached detail.
    entry_names: Vec<EntryName>,
    /// Every word of the series' franchise names
    /// (`auto_search::franchise_names`): what may stand beside an entry
    /// name in a release's show name, and what an alias may hold beyond
    /// the release's title (`alias_holds_item`). Empty without a cached
    /// detail.
    franchise_words: HashSet<String>,
    /// Runs of a franchise name's words written as one ("jojos" for "jojo
    /// s", "jojosbizarre"): how a release may glue them beside an entry
    /// name (`named_by_entry_name`).
    franchise_glued: HashSet<String>,
    /// The series' franchise (`identify::load_franchises_for_details`),
    /// when its metadata is cached: the matcher's winner is checked
    /// against it.
    franchise: Option<Arc<identify::Franchise>>,
    /// The row's own titles and alternate titles, normalized. A release
    /// that holds one whole is named by the entry itself, not by its
    /// franchise (`resolve_episode_numbers`).
    own_names: Vec<String>,
    /// The row's provider titles, for telling a one-episode entry's release
    /// from one of the show it shares a name with.
    own_titles: Vec<OwnTitle>,
    /// AniList's synonyms, normalized. No aliases: they only say which
    /// number a film has (`later_film`).
    synonyms: Vec<String>,
    /// The cached detail lists no related anime entry, so nothing says
    /// whether a show has one of `own_titles` too.
    unrelated: bool,
    /// The seasons the row's own names give, one it only comes beside left
    /// out (`beside_its_season`).
    own_seasons: HashSet<i32>,
    /// The row's names cut at their season marker
    /// (`auto_search::sequel_base`), collapsed, with the season: "mob
    /// psycho 100" and 3 for "Mob Psycho 100 III". Only for the season
    /// the row's own names give (`named_season`). A release naming that
    /// season names the series by one of these (`named_by_season`).
    season_bases: Vec<(String, i32)>,
    /// The same for a name that goes on after its season marker as a side
    /// entry's does ("One Punch Man 2nd Season OVA",
    /// `SequelBase::side_entry`): the season's OVA or specials, named by
    /// the season only in a release that says it is a special.
    side_season_bases: Vec<(String, i32)>,
    /// `season_bases` cut once more, for a part's name whose first cut only
    /// took the part off: "Mushoku Tensei" and 2 for "Mushoku Tensei II:
    /// Isekai Ittara Honki Dasu Part 2". It names every part of the season,
    /// so it counts for a number only this one has (`named_by_season`).
    whole_season_bases: Vec<(String, i32)>,
    /// The row's names cut at the part they end in (`cut_at_part`), a bare
    /// number too when another of them says it is a part: "Nageki no Bourei
    /// wa Intai Shitai" and 2 for "... Shitai 2", which is "Cour 2" in
    /// English (`named_by_part`).
    part_bases: Vec<(String, i32)>,
    /// The names the franchise's absolute-numbered releases carry,
    /// collapsed: every cut name, the franchise names of the cached
    /// detail, and the titles of the entries before this one
    /// (`auto_search::franchise_aliases_for_row`, added by
    /// `series_metas`). They name the series only for a number past its
    /// offset (`named_by_franchise`).
    franchise_names: HashSet<String>,
    /// The row as every grab reads it, with the names of the entries
    /// before it: whether a number past the offset is the series' own
    /// (`GrabSeries::numbers_are_own`).
    grab_series: GrabSeries,
    /// Every word of the names above and of the alias forms: what a
    /// release's show name may hold without naming more than the series
    /// (`names_more`).
    known_words: HashSet<String>,
}

/// One alias form, prepared once per sweep.
#[derive(Clone)]
struct AliasForm {
    normalized: String,
    tokens: HashSet<String>,
    /// `normalized`'s words in order, for the inside-the-alias rule.
    words: Vec<String>,
    /// `normalized` with only its alphanumerics: the cheap pre-check
    /// before `words` are walked.
    collapsed: String,
}

impl AliasForm {
    fn new(normalized: String) -> Self {
        Self {
            tokens: auto_search::token_set(&normalized),
            words: normalized.split_whitespace().map(str::to_string).collect(),
            collapsed: collapse_alias(&normalized),
            normalized,
        }
    }
}

/// The seasons a release named like this title would be read with. A release
/// drops the title's colon, and only then can a low Roman numeral be read as
/// a season (`Show III Final Battle` for "Show III: Final Battle").
fn seasons_named_by(title: &str) -> Vec<i32> {
    let mut seasons = release_title::parse(title).seasons.numbers;
    seasons.extend(
        release_title::parse(&title.replace(':', " "))
            .seasons
            .numbers,
    );
    seasons
}

/// One of a row's provider titles (`SeriesMeta::own_titles`).
#[derive(Clone)]
struct OwnTitle {
    normalized: String,
    /// What normalizing dropped: `movie` for "ONE PIECE (Movie)", a mark that
    /// ends the title (`auto_search::name_marks`). Without it the title is
    /// the show's name.
    qualifier: Vec<String>,
    seasons: Vec<i32>,
    /// A related entry with several episodes has the title too.
    is_a_shows: bool,
    /// The years those entries started.
    show_years: Vec<Option<i32>>,
    /// The show, collapsed, when the title says no more than its name and
    /// what every title may say: `onepiece` for "ONE PIECE: The Movie" and
    /// "ONE PIECE (Movie)".
    only_names: Option<String>,
    /// What the title is the film of, collapsed, when it ends with the movie
    /// word, whether or not a related show has that name: `patlabor` for
    /// "Patlabor: The Movie", `kerorogunsou` for "Keroro Gunsou Movie 1".
    film_of: Option<String>,
    /// The title's parts past the first that say more than that it is a film:
    /// `hidden inventory premature death` for "JUJUTSU KAISEN: Hidden
    /// Inventory / Premature Death – The Movie". None for "Clannad: The Motion
    /// Picture", nor for "Sergeant Keroro: The Super Duper Movie", which has a
    /// second one.
    subtitles: Vec<String>,
    /// No related entry has one of `subtitles`. The title says which film it
    /// is, so a number behind it is that film's place among the show's. Never
    /// for a film that one of its titles calls the first.
    says_which: bool,
    /// [`behind_the_first`] of the title.
    behind_the_first: Option<String>,
}

fn is_movie_word(word: &str) -> bool {
    matches!(
        word,
        "movie" | "movies" | "film" | "films" | "gekijouban" | "劇場版" | "映画"
    )
}

/// The number a word of a title writes: `2`, `02v2`, `2nd`, `ii`. A tag is
/// none (`10bit`, `4K`).
fn number_written(word: &str) -> Option<i32> {
    let suffix = word.trim_start_matches(|c: char| c.is_ascii_digit());
    let revision = suffix.strip_prefix('v');
    let counts = matches!(suffix, "" | "st" | "nd" | "rd" | "th")
        || revision.is_some_and(|v| v.chars().all(|c| c.is_ascii_digit()));
    counts
        .then(|| word[..word.len() - suffix.len()].parse().ok())
        .flatten()
        .or_else(|| release_title::roman_value(word).map(|n| n as i32))
}

/// Whether `words` go on from `name`, collapsed, with film `number`, one
/// movie word and what every title may say aside: `card captor sakura the
/// movie 2` from `cardcaptorsakura`. A second movie word gives a film with a
/// name of its own its place (`The Last: Naruto the Movie (Movie 7)`).
fn counts_on_to<S: AsRef<str>>(words: &[S], name: &str, number: i32) -> bool {
    collapsed_runs(words, name).any(|(_, end)| {
        let mut movie_words = 0;
        let mut rest = words[end + 1..].iter().map(AsRef::as_ref);
        let next = rest.find(|word| {
            movie_words += usize::from(is_movie_word(word));
            movie_words > 1 || !is_movie_word(word) && !auto_search::is_generic_title_token(word)
        });
        // `10-bit`, `60 fps`.
        let measures = matches!(rest.next(), Some("bit" | "bits" | "fps"));
        next.and_then(number_written) == Some(number) && !measures
    })
}

/// Where `words` have film `number` in them (`movie 1`, `the movie 1st`): the
/// index of each such movie word.
fn film_named_at<S: AsRef<str>>(words: &[S], number: i32) -> impl Iterator<Item = usize> + '_ {
    let pairs = words.windows(2).enumerate();
    pairs.filter_map(move |(at, pair)| {
        let is_it =
            is_movie_word(pair[0].as_ref()) && number_written(pair[1].as_ref()) == Some(number);
        is_it.then_some(at)
    })
}

/// Whether one of the film's `names` gives it `number` in the release's own
/// count: `words`, the release's, go on to the number from what that name has
/// before it. "Demon Slayer Movie 2" counts the show's films, and `Demon Slayer
/// Kimetsu no Yaiba Infinity Castle Movie 2` the parts of one.
fn is_numbered_so<'a>(
    words: &[String],
    names: impl IntoIterator<Item = &'a String>,
    number: i32,
) -> bool {
    names.into_iter().any(|name| {
        let own: Vec<&str> = name.split_whitespace().collect();
        film_named_at(&own, number)
            .any(|at| counts_on_to(words, &collapse_alias(&own[..at].concat()), number))
    })
}

/// What a title that numbers its film as the first says behind the number,
/// collapsed: `akazasairai` for "Mugenjou-hen Movie 1 - Akaza Sairai",
/// nothing for "Keroro Gunsou Movie 1". `I` is a number only where it ends a
/// part of the title, not in "Pokémon the Movie: I Choose You!".
fn behind_the_first(title: &str) -> Option<String> {
    let parts = auto_search::normalized_parts(title);
    let words: Vec<(&str, bool)> = parts
        .iter()
        .flat_map(|part| {
            let count = part.split_whitespace().count();
            part.split_whitespace()
                .enumerate()
                .map(move |(at, word)| (word, at + 1 == count))
        })
        .collect();
    let at = words.windows(2).position(|pair| {
        let ((before, _), (word, ends_a_part)) = (pair[0], pair[1]);
        is_movie_word(before) && number_written(word) == Some(1) && (word != "i" || ends_a_part)
    })?;
    Some(words[at + 2..].iter().map(|(word, _)| *word).collect())
}

impl OwnTitle {
    fn new(title: &str) -> Self {
        let last = title.trim_end().char_indices().next_back();
        let mark = last.map_or("", |(at, _)| &title[at..]);
        let mut own = Self {
            normalized: auto_search::normalize_title(title),
            qualifier: [
                auto_search::bracketed_words(title),
                auto_search::name_marks(mark),
            ]
            .concat(),
            seasons: seasons_named_by(title),
            is_a_shows: false,
            show_years: Vec::new(),
            only_names: None,
            film_of: None,
            subtitles: auto_search::normalized_parts(title)
                .into_iter()
                .skip(1)
                .filter(|part| !auto_search::distinctive_words(part).is_empty())
                .filter(|part| {
                    let mut words = part.split_whitespace();
                    !words.any(|word| is_movie_word(word) || word == "picture")
                })
                .collect(),
            says_which: false,
            behind_the_first: behind_the_first(title),
        };
        if !own.qualifier.is_empty() {
            own.compare_with_show(&own.normalized.clone());
        }
        own.film_of = own.before_the_movie_word();
        own
    }

    /// `film_of`, from the title's own words.
    fn before_the_movie_word(&self) -> Option<String> {
        let mut words: Vec<&str> = self.normalized.split_whitespace().collect();
        let is_the_bracket = self.qualifier.iter().any(|w| is_movie_word(w))
            && (self.qualifier.iter())
                .all(|w| is_movie_word(w) || auto_search::is_generic_title_token(w));
        if !is_the_bracket {
            words.pop_if(|word| number_written(word) == Some(1));
            words.pop_if(|word| is_movie_word(word))?;
            words.pop_if(|word| *word == "the");
        }
        (!words.is_empty()).then(|| words.concat())
    }

    /// Fills in `only_names` when `show`, normalized, is that show.
    fn compare_with_show(&mut self, show: &str) {
        let generic = auto_search::is_generic_title_token;
        let says_no_more = self.normalized.strip_prefix(show).is_some_and(|rest| {
            (rest.is_empty() || rest.starts_with(' ')) && rest.split_whitespace().all(generic)
        });
        if says_no_more && self.qualifier.iter().all(|word| generic(word)) {
            self.only_names = Some(collapse_alias(show));
        }
    }

    /// Fills in `says_which` from the related entries' titles, normalized.
    /// With none of them, nothing says whose a subtitle is.
    fn compare_with_related(&mut self, related: &[String]) {
        let is_shared = |part: &String| related.iter().any(|t| holds_whole_words(t, part));
        self.says_which = self.only_names.is_none()
            && !related.is_empty()
            && !self.subtitles.iter().all(is_shared);
    }

    fn is_in(&self, parsed: &ParsedRelease) -> bool {
        holds_whole_words(&parsed.normalized_title, &self.normalized)
    }

    /// Whether the release gives the title in full, and no show has it.
    fn is_given_in_full(&self, parsed: &ParsedRelease) -> bool {
        !self.is_a_shows
            && self.is_in(parsed)
            && self.qualifier.iter().all(|word| {
                parsed.normalized_words.contains(word) || parsed.dropped_words.contains(word)
            })
    }
}

/// An entry name (`SeriesMeta::entry_names`), normalized, with its words.
#[derive(Clone, Debug, PartialEq)]
struct EntryName {
    normalized: String,
    words: Vec<String>,
}

impl EntryName {
    /// The segment as an entry name, when at least two distinct words of
    /// it are neither generic (`the`, `no`, `movie`), nor season or part
    /// markers (`season`, `2nd`, `ii`), nor numbers: "Steel Ball Run"
    /// qualifies, "2nd & 3rd STAGE" does not.
    fn qualifying(segment: &str) -> Option<Self> {
        let normalized = auto_search::normalize_title(segment);
        let words: Vec<String> = normalized.split_whitespace().map(str::to_string).collect();
        let distinctive = auto_search::distinctive_words(&normalized).len();
        (distinctive >= 2).then_some(Self { normalized, words })
    }
}

#[derive(Clone)]
struct PendingCandidate {
    item: RssItem,
    item_key: String,
    found: MatchResult,
    score: i32,
    new_episode_count: i32,
    is_upgrade: bool,
    /// The item's source classification, computed once in the upgrade
    /// gate and reused by the grab.
    classification: ClassificationResult,
}

impl SeriesMeta {
    /// `from_series_with` and no extra aliases.
    #[cfg(test)]
    fn from_series(series: &series::Series) -> Self {
        Self::from_series_with(series, &[])
    }

    /// The row as the matcher reads it, with `extra_aliases` beside its
    /// own titles and alternate titles: full aliases in every form and
    /// in the anchors, as alternate titles are. `series_metas` passes a
    /// split part's MAL entry titles (`mal_entry_titles`). They never
    /// decide the series' season: that is the row's own names' to say.
    fn from_series_with(series: &series::Series, extra_aliases: &[String]) -> Self {
        let mut alias_input = vec![
            series.title.clone(),
            series.title_romaji.clone(),
            series.title_english.clone(),
            series.title_native.clone(),
        ];
        alias_input.extend(series.alternate_title_list());
        let own_aliases = auto_search::dedupe_strings(alias_input.clone());
        let season_num = own_aliases
            .iter()
            .find_map(|alias| release_title::season_marker(alias));
        let named_season = own_aliases
            .iter()
            .find_map(|alias| release_title::named_season(alias));
        let can_be_a_season = auto_search::can_be_a_season(&series.format, series.episodes);
        let beside_its_season = own_aliases
            .iter()
            .any(|alias| auto_search::names_beside_its_season(alias, can_be_a_season));
        let named_parts: HashSet<i32> = own_aliases
            .iter()
            .filter_map(|alias| release_title::parse(alias).seasons.part)
            .collect();
        let part_bases = own_aliases
            .iter()
            .filter_map(|alias| cut_at_part(&auto_search::normalize_title(alias)))
            .filter(|(_, part)| named_parts.contains(part))
            .collect();
        alias_input.extend(extra_aliases.iter().cloned());
        let aliases = auto_search::dedupe_strings(alias_input);

        let anchors = release_title::SeriesAnchors::new(&aliases)
            .with_specials_as_episodes(!media::is_tv_format(&series.format));

        let mut expanded = aliases.clone();
        let mut core_aliases = Vec::new();
        let mut collapsed_aliases = Vec::new();
        let mut collapsed_core_aliases = Vec::new();

        for alias in &aliases {
            let normalized = auto_search::normalize_title(alias);
            if !normalized.is_empty() {
                expanded.push(normalized.clone());
                collapsed_aliases.push(collapse_alias(&normalized));
            }
            let core = normalize_core_title(&RE_ALIAS_PART_LIST.replace_all(&normalized, " "));
            if !core.is_empty() {
                core_aliases.push(core.clone());
                expanded.push(core.clone());
                collapsed_core_aliases.push(collapse_alias(&core));
                if let Some(season) = season_num {
                    expanded.push(format!("{} s{}", core, season));
                    expanded.push(format!("{} season {}", core, season));
                    expanded.push(format!("{} {} season", core, ordinal_suffix(season)));
                }
            }
        }

        // A raw alias and its normalized form are one form here.
        let mut seen_forms: HashSet<String> = HashSet::new();
        let alias_forms = auto_search::dedupe_strings(expanded)
            .iter()
            .map(|alias| auto_search::normalize_title(alias))
            .filter(|normalized| !normalized.is_empty() && seen_forms.insert(normalized.clone()))
            .map(AliasForm::new)
            .collect();
        let alias_forms: Vec<AliasForm> = alias_forms;
        let core_aliases = auto_search::dedupe_strings(core_aliases);
        let core_tokens = core_aliases
            .iter()
            .map(|core| auto_search::token_set(core))
            .collect();
        let own_names: Vec<String> = aliases
            .iter()
            .map(|alias| auto_search::normalize_title(alias))
            .filter(|name| !name.is_empty())
            .collect();
        let own_titles = auto_search::dedupe_strings(vec![
            series.title.clone(),
            series.title_romaji.clone(),
            series.title_english.clone(),
            series.title_native.clone(),
        ])
        .iter()
        .map(|title| OwnTitle::new(title))
        .filter(|title| !title.normalized.is_empty())
        .collect();
        let own_seasons = own_aliases
            .iter()
            .filter(|alias| !auto_search::names_beside_its_season(alias, can_be_a_season))
            .flat_map(|alias| seasons_named_by(alias))
            .collect();
        let mut season_bases: Vec<(String, i32)> = Vec::new();
        let mut side_season_bases: Vec<(String, i32)> = Vec::new();
        let mut whole_season_bases: Vec<(String, i32)> = Vec::new();
        let mut franchise_names: HashSet<String> = HashSet::new();
        let mut known_words: HashSet<String> = alias_forms
            .iter()
            .flat_map(|form| form.words.iter().cloned())
            .collect();
        for alias in &own_aliases {
            let Some(cut) = auto_search::sequel_base(alias, can_be_a_season) else {
                continue;
            };
            let base = auto_search::normalize_title(&cut.name);
            let collapsed = collapse_alias(&base);
            if collapsed.is_empty() {
                continue;
            }
            let own_season = named_season == i32::try_from(cut.position).ok();
            if cut.side_entry {
                if own_season {
                    side_season_bases.push((collapsed, cut.position as i32));
                }
                continue;
            }
            if let Some(whole) = auto_search::sequel_base(&cut.name, can_be_a_season)
                && !whole.side_entry
                && named_season == i32::try_from(whole.position).ok()
            {
                let name = auto_search::normalize_title(&whole.name);
                whole_season_bases.push((collapse_alias(&name), whole.position as i32));
            }
            known_words.extend(auto_search::name_words(&base));
            if own_season {
                season_bases.push((collapsed.clone(), cut.position as i32));
            }
            franchise_names.insert(collapsed);
        }
        Self {
            own_names,
            own_titles,
            synonyms: Vec::new(),
            unrelated: false,
            own_seasons,
            season_bases,
            side_season_bases,
            whole_season_bases,
            part_bases,
            franchise_names,
            known_words,
            series: series.clone(),
            out_before_start: None,
            alias_forms,
            core_aliases,
            core_tokens,
            collapsed_aliases: auto_search::dedupe_strings(collapsed_aliases),
            collapsed_core_aliases: auto_search::dedupe_strings(collapsed_core_aliases),
            season_num,
            named_season,
            beside_its_season,
            named_parts,
            own_season_words: named_season.iter().map(i32::to_string).collect(),
            aliases,
            anchors,
            grab_series: GrabSeries::from_row(series),
            entry_names: Vec::new(),
            franchise_words: HashSet::new(),
            franchise_glued: HashSet::new(),
            franchise: None,
        }
    }

    /// `own_season_words` when a release's season is the series' own:
    /// the season its names give, or the TVDB season a split part counts
    /// in. "JoJo's Bizarre Adventure - S06E08" is Steel Ball Run
    /// 2nd - 3rd STAGE by its tag alone, the way `Mushoku Tensei -
    /// S03E11` is the third season. Not a season the entry only comes
    /// beside (`beside_its_season`).
    fn own_season_words_for(&self, season_hint: Option<i32>) -> Option<&HashSet<String>> {
        let season = season_hint?;
        let numbering = self.series.numbering();
        let split_season =
            numbering.reading == numbering::Reading::Absolute && numbering.tag_counts_on(season);
        let named = self.named_season == Some(season) && !self.beside_its_season;
        (named || split_season).then_some(&self.own_season_words)
    }

    /// The entry's own names and its franchise's words, read off its
    /// cached detail (`series_metadata_cache`). Without one the row
    /// matches by its aliases only.
    ///
    /// Both join the anchors, as the auto-search's extended pass has them
    /// (`GatePrecompute::build_with_anchors`): a release named by them
    /// keeps the number right after the name, `Steel Ball Run - JoJo's
    /// Bizarre Adventure 02` its episode 2.
    fn with_detail(mut self, detail: Option<&crate::services::anilist::AnimeDetail>) -> Self {
        let Some(detail) = detail else {
            return self;
        };
        let franchise_names = auto_search::franchise_names(detail);
        self = self.with_franchise_names(&franchise_names);
        let related = || {
            detail
                .relations
                .iter()
                .filter(|rel| rel.media_type.eq_ignore_ascii_case("ANIME"))
        };
        self.unrelated = related().next().is_none();
        for rel in
            related().filter(|rel| !media::EntryShape::of(&rel.format, rel.episodes).is_single())
        {
            for title in [&rel.title_romaji, &rel.title_english, &rel.title_native] {
                let title = auto_search::normalize_title(title);
                if title.is_empty() {
                    continue;
                }
                for own in &mut self.own_titles {
                    if own.normalized == title && own.qualifier.is_empty() {
                        own.is_a_shows = true;
                        own.show_years.push(rel.season_year);
                    }
                    own.compare_with_show(&title);
                }
            }
        }
        let related_titles: Vec<String> = related()
            .flat_map(|rel| [&rel.title_romaji, &rel.title_english, &rel.title_native])
            .map(|title| auto_search::normalize_title(title))
            .filter(|title| !title.is_empty())
            .collect();
        // A number from 2 on is never the place of the show's first film.
        if self.own_titles.iter().all(|t| t.behind_the_first.is_none()) {
            for own in &mut self.own_titles {
                own.compare_with_related(&related_titles);
            }
        }
        self.synonyms = detail
            .synonyms
            .iter()
            .map(|name| auto_search::normalize_title(name))
            .collect();
        for name in &franchise_names {
            let words: Vec<String> = auto_search::normalize_title(name)
                .split_whitespace()
                .map(str::to_string)
                .collect();
            for start in 0..words.len() {
                for end in start + 2..=words.len() {
                    self.franchise_glued.insert(words[start..end].concat());
                }
            }
            self.franchise_words.extend(words);
        }
        let mut names: Vec<EntryName> = Vec::new();
        let mut name_texts: Vec<String> = Vec::new();
        for segment in auto_search::entry_name_segments(detail) {
            self.own_season_words.extend(
                auto_search::normalize_title(&segment)
                    .split_whitespace()
                    .map(str::to_string),
            );
            let Some(name) = EntryName::qualifying(&segment) else {
                continue;
            };
            if !names.contains(&name) {
                names.push(name);
                name_texts.push(segment);
            }
        }
        // All of them stay anchors. A one-episode entry is matched only by
        // those no other entry has.
        if media::EntryShape::of(&self.series.format, self.series.episodes).is_single() {
            let own = auto_search::entry_names_for_single(detail);
            let mut texts = name_texts.iter();
            names.retain(|_| texts.next().is_some_and(|text| own.contains(text)));
        }
        self.entry_names = names;
        if !name_texts.is_empty() || !franchise_names.is_empty() {
            self.anchors = release_title::SeriesAnchors::new(
                &[&self.aliases[..], &name_texts, &franchise_names].concat(),
            )
            .with_specials_as_episodes(!media::is_tv_format(&self.series.format));
        }
        self
    }

    /// Whether a season 0 tag (`S00E01`) is another entry's special and no
    /// episode of this series (`identify::takes_season_zero`).
    fn is_another_entrys_special(&self, title: &release_title::ParsedTitle) -> bool {
        title.is_season_zero()
            && !identify::takes_season_zero(
                &self.series.format,
                self.series.episodes,
                self.franchise.as_deref(),
            )
    }

    /// The episodes `title` gives, read by this series' names.
    fn reading(&self, title: &release_title::ParsedTitle) -> release_title::SeriesReading {
        if self.is_another_entrys_special(title) {
            return release_title::SeriesReading {
                episodes: HashSet::new(),
                via: release_title::ReadingSource::None,
            };
        }
        title.for_series(&self.anchors)
    }

    fn with_franchise(mut self, franchise: Option<Arc<identify::Franchise>>) -> Self {
        self.franchise = franchise;
        self
    }

    /// The search gate's season rule (`Numbering::season_allowed`), a row
    /// named by no season read as the first.
    fn season_allowed(&self, title: &release_title::ParsedTitle) -> bool {
        self.series
            .numbering()
            .season_allowed(title, self.season_num.unwrap_or(0), &self.anchors)
    }

    /// What the series is to a pack of several seasons whose first is
    /// `first` ([`PackEntry::place`]).
    fn place_in_pack(&self, first: i32, title: &release_title::ParsedTitle) -> Option<InPack> {
        PackEntry {
            format: &self.series.format,
            episodes: self.series.episodes,
            named: self.season_num,
            franchise: self.franchise.as_deref(),
            numbering: self.series.numbering(),
            anchors: &self.anchors,
        }
        .place(first, title)
    }

    /// Whether `title` is a pack of this season and earlier ones. The import
    /// would read the earlier files as this season's, find two for one
    /// episode and refuse it ([`InPack`]).
    fn joins_a_pack_late(&self, title: &release_title::ParsedTitle) -> bool {
        let later_season = first_season_of_pack(title)
            .is_some_and(|first| self.place_in_pack(first, title) == Some(InPack::Later));
        later_season
            || self
                .series
                .numbering()
                .pack_spans_entries(title, &title.for_series(&self.anchors).episodes)
                && !self.begins_a_two_part_pack(title)
    }

    /// Whether `title` is a pack of the row's season, which AniList has as
    /// two entries, and the row the first
    /// ([`identify::holds_the_target_and_the_next`]). Never without a cached
    /// franchise.
    fn begins_a_two_part_pack(&self, title: &release_title::ParsedTitle) -> bool {
        self.franchise.as_ref().is_some_and(|franchise| {
            let numbers = title.for_series(&self.anchors).episodes;
            identify::holds_the_target_and_the_next(franchise, title, &numbers)
        })
    }

    /// More names the franchise's absolute-numbered releases carry
    /// (`franchise_names`).
    fn with_franchise_names(mut self, names: &[String]) -> Self {
        for name in names {
            let normalized = auto_search::normalize_title(name);
            let collapsed = collapse_alias(&normalized);
            if !collapsed.is_empty() {
                self.known_words
                    .extend(auto_search::name_words(&normalized));
                self.franchise_names.insert(collapsed);
            }
        }
        self
    }

    /// The names of the entries before the row, for `grab_series`.
    fn with_earlier_names(mut self, names: &[String]) -> Self {
        self.grab_series = self.grab_series.with_earlier_names(names);
        self
    }

    /// Whether the release's show name still has a word left once the
    /// series' own words are taken out: `Death Note The Musical` for
    /// Death Note, `Toaru Majutsu no Index II` for the first series. Such
    /// a release holds the alias and is not the series. The search gate's
    /// rule (`auto_search::names_more_than_the_series`).
    fn names_more(&self, parsed: &ParsedRelease) -> bool {
        let Some(claimed) = parsed.title.series_title.as_deref() else {
            return false;
        };
        if !auto_search::series_title_names_more(claimed, &self.known_words) {
            return false;
        }
        // Spacing aside: a word of the show name that one of the series'
        // names accounts for when its own words are written together is
        // the series' too ("ReZero" for "Re:Zero", "JoJos" for "JoJo's").
        let words = &parsed.series_title_words;
        let mut known = self.known_words.clone();
        known.extend(
            words
                .iter()
                .filter(|w| self.franchise_glued.contains(*w))
                .cloned(),
        );
        for name in self
            .collapsed_aliases
            .iter()
            .chain(&self.collapsed_core_aliases)
            .chain(&self.franchise_names)
        {
            for (start, end) in collapsed_runs(words, name) {
                known.extend(words[start..=end].iter().cloned());
            }
        }
        auto_search::series_title_names_more(claimed, &known)
    }

    /// Whether the release names the season the row's own names give
    /// and, that season's words aside, is named by the row's name cut at
    /// its season marker: `Mob Psycho 100 S3 - 07` and `Mob Psycho 100
    /// S03E07 ...` for "Mob Psycho 100 III", `Jujutsu Kaisen Season 3 -
    /// 08` for "JUJUTSU KAISEN Season 3: The Culling Game Part 1". What
    /// the search gate matches through `sequel_variant_aliases`. Without
    /// the season, or with another one, the cut name names no entry, and
    /// a release that names a later part of the season than the row's
    /// own names give is that part's: `Diamond no Ace Act II S02 Part 2 -
    /// E01` is not "Diamond no Ace act II: Second Season". A season's OVA
    /// or specials (`side_season_bases`) are named this way only by a
    /// release that says it is a special: `One Punch Man S2 - OVA4`, not
    /// the season's own `S2 - 04`. The name of the whole season
    /// (`whole_season_bases`) is a later part's only with a number counted
    /// on to it: `Mushoku Tensei S2 - 13`, never `S2 - 05`.
    fn named_by_season(&self, parsed: &ParsedRelease) -> bool {
        let Some(season) = parsed.season_hint else {
            return false;
        };
        if parsed
            .name_part
            .is_some_and(|part| !self.named_parts.contains(&part))
        {
            return false;
        }
        let name = collapse_alias(&normalize_core_title(&parsed.series_title_normalized));
        let named = |bases: &[(String, i32)]| {
            bases
                .iter()
                .any(|(base, of)| *of == season && *base == name)
        };
        !name.is_empty()
            && (named(&self.season_bases)
                || (parsed.title.special && named(&self.side_season_bases))
                || (named(&self.whole_season_bases)
                    && self
                        .series
                        .numbering()
                        .counted_on_in_season(
                            season,
                            &parsed.title.for_series(&self.anchors).episodes,
                        )
                        .is_some()))
    }

    /// The release with the number its show name ends in read as the season,
    /// when that names the row (`named_by_season`): `Spy X Family 3 - 01` as
    /// `Spy X Family S3 - 01` for "SPY x FAMILY Season 3". Such a number is
    /// as often a part's, a film's or the name's own, so `identify` has to
    /// be sure of the row.
    ///
    /// `identify` knows only the row's relatives, and the number can be in
    /// the name of another show AniList doesn't link to them:
    /// `White Album 2 - 07`, of 2013, is not "WHITE ALBUM 2nd Season", of
    /// 2009. So the release has to be from the season's own years or the one
    /// on either side.
    fn with_its_number_as_season(&self, parsed: &ParsedRelease) -> Option<ParsedRelease> {
        let season = self.named_season?;
        let (last, name) = parsed.series_title_words.split_last()?;
        let out_long_before = |began: i32| parsed.posted_year < began - 1;
        let out_long_after = |ended: i32| parsed.posted_year > ended + 1;
        if *last != season.to_string()
            || identify::number_after_name(&parsed.title) != Some(season)
            || self.series.season_year.is_some_and(out_long_before)
            || self.series.end_year.is_some_and(out_long_after)
        {
            return None;
        }
        let read = ParsedRelease {
            season_hint: Some(season),
            series_title_normalized: name.join(" "),
            series_title_words: name.to_vec(),
            ..parsed.clone()
        };
        (self.named_by_season(&read) && self.is_identified(parsed)).then_some(read)
    }

    /// Whether the release names the show and the part the row is, in
    /// whatever words the two write it (`part_bases`), and `identify` is sure
    /// of the row: `Nageki no Bourei wa Intai Shitai Part 2 - 05`.
    fn named_by_part(&self, parsed: &ParsedRelease) -> bool {
        parsed.name_part.is_some()
            && parsed.title.seasons.hint_only
            && cut_at_part(&parsed.series_title_normalized)
                .is_some_and(|named| self.part_bases.contains(&named))
            && self.is_identified(parsed)
    }

    /// Whether the release is the row's and no other entry's of its franchise.
    /// Not known without a cached detail, which is a no.
    fn is_identified(&self, parsed: &ParsedRelease) -> bool {
        self.franchise.as_ref().is_some_and(|franchise| {
            identify::identify_parsed(franchise, &parsed.title) == identify::Verdict::Target
        })
    }

    /// Whether the release is named by the franchise alone, with no
    /// season, and the row reads absolute numbers (a rule or walk
    /// offset, never a split or AniList numbering:
    /// `auto_search::franchise_offset`): `Jujutsu Kaisen - 55` for the
    /// third season. It names the series only for a number past the
    /// offset, as in the search's franchise pass, so the caller takes
    /// the match only when the number maps.
    fn named_by_franchise(&self, parsed: &ParsedRelease) -> bool {
        parsed.season_hint.is_none()
            && auto_search::franchise_offset(&self.series) > 0
            && self
                .franchise_names
                .contains(&collapse_alias(&parsed.series_title_normalized))
    }

    /// The row's alias lists as `alias_holds_item` and its siblings read
    /// them for one release.
    fn alias_set(&self, parsed: &ParsedRelease) -> AliasSet<'_> {
        AliasSet {
            alias_forms: &self.alias_forms,
            core_aliases: &self.core_aliases,
            core_tokens: &self.core_tokens,
            collapsed_aliases: &self.collapsed_aliases,
            collapsed_core_aliases: &self.collapsed_core_aliases,
            franchise_words: &self.franchise_words,
            own_season_words: self.own_season_words_for(parsed.season_hint),
        }
    }

    /// Whether an alias of the row names the release exactly: the title
    /// sits inside an alias (`alias_holds_item`), or holds one and names
    /// no more than the series (`names_more`).
    fn alias_names(&self, parsed: &ParsedRelease, item_view: &ItemView<'_>) -> bool {
        let alias_set = self.alias_set(parsed);
        alias_holds_item(item_view, &alias_set)
            || (alias_in_item(item_view, &alias_set) >= 1.0 && !self.names_more(parsed))
    }

    /// Whether another entry of the row's franchise fits the release as
    /// well as the row does (`identify::tied_entry`), in the library or
    /// not. Unknown without a cached detail, which is no tie.
    fn tied_in_franchise(&self, parsed: &ParsedRelease) -> bool {
        self.franchise
            .as_ref()
            .is_some_and(|franchise| identify::tied_entry(franchise, &parsed.title).is_some())
    }

    /// Whether the title's name is one of the row's by `same`
    /// ([`identify::is_the_name_of`], [`identify::is_the_show_of`]).
    fn is_called_as(
        &self,
        title: &release_title::ParsedTitle,
        same: fn(&str, &str) -> bool,
    ) -> bool {
        let mut names = title.series_title.iter().flat_map(|t| t.split(" / "));
        names.any(|name| self.aliases.iter().any(|alias| same(name, alias)))
    }

    /// Whether the row's own names say it is a part after the first
    /// (`Season 3 Part 2`).
    fn named_a_later_part(&self) -> bool {
        self.named_parts.iter().any(|part| *part > 1)
    }

    /// Whether earlier entries share the row's season: its names say it is
    /// a later part, or TVDB has the season start before it.
    fn is_later_part(&self) -> bool {
        self.named_a_later_part() || self.series.numbering().tag_season.is_some()
    }

    /// Whether the release's name leaves open that an earlier part of the
    /// row's season is all it holds: `Umamusume.Cinderella.Gray.S01` for
    /// the second cour, which TVDB keeps in season 1, or `Show S3` for
    /// "Show Season 3 Part 2". Its files have to say (`pack_files`).
    ///
    /// Not a release that names the row's own part. One that names another
    /// part (`Season 4 Part 3` for "The Final Season Part 2") is asked
    /// about whatever else it says. One that names no part is when it gives
    /// the shared season, alone or among others (`Season 2 + Season 1
    /// Recap`), or no season, and fits another entry of the franchise as
    /// well, its range aside where that is one the earlier parts could have.
    /// With no franchise to compare with, nothing says so.
    fn named_by_a_shared_season(&self, parsed: &ParsedRelease) -> bool {
        if !self.is_later_part() {
            return false;
        }
        let tag_season = self.series.numbering().tag_season.map(|tag| tag.season);
        let later_part = self.named_a_later_part();
        let seasons = &parsed.title.seasons;
        if let Some(part) = seasons.part.filter(|_| !seasons.part_is_volume) {
            if self.named_parts.contains(&part) {
                return false;
            }
            if later_part {
                return true;
            }
        }
        let shared = |season: &i32| {
            tag_season == Some(*season) || (later_part && self.named_season.unwrap_or(1) == *season)
        };
        if !seasons.numbers.is_empty() && !seasons.numbers.iter().any(shared) {
            return false;
        }
        self.franchise.as_ref().is_none_or(|franchise| {
            let tied = |title: &release_title::ParsedTitle| {
                identify::tied_entry(franchise, title).is_some()
            };
            franchise.entries().len() < 2
                || tied(&parsed.title)
                || (self.stops_short_of_the_part(parsed) && {
                    let mut title = parsed.title.clone();
                    title.episodes = None;
                    tied(&title)
                })
        })
    }

    /// Whether the title's range starts among the episodes before the row
    /// and ends before the row's last. The groups count a first part's 12 as
    /// `01-13` with a prologue or a recap, a range no entry has the count
    /// for. (`identify` leaves the episode 0 of a `00-12` out.)
    fn stops_short_of_the_part(&self, parsed: &ParsedRelease) -> bool {
        let named = parsed.title.for_series(&self.anchors).episodes;
        let end = self
            .series
            .episodes
            .map(|count| pack_files::before_the_part(&self.series).saturating_add(count));
        pack_files::starts_before_the_part(&self.series, &named)
            && named
                .iter()
                .max()
                .zip(end)
                .is_some_and(|(last, end)| *last < end)
    }

    /// How much of the release's title the row's aliases account for:
    /// the length, in letters and digits, of the longest alias the title
    /// holds whole, or of the whole title when it sits inside an alias.
    /// "Jujutsu Kaisen 0 (1080p)" holds more of the film's name than of
    /// the series'.
    fn alias_reach(&self, parsed: &ParsedRelease, item_view: &ItemView<'_>) -> usize {
        let whole = if alias_holds_item(item_view, &self.alias_set(parsed)) {
            item_view.collapsed.len()
        } else {
            0
        };
        let spaced = self
            .alias_forms
            .iter()
            .filter(|form| holds_whole_words(item_view.normalized, &form.normalized))
            .map(|form| form.collapsed.len());
        let glued = self
            .collapsed_aliases
            .iter()
            .filter(|alias| {
                !alias.is_empty()
                    && item_view.collapsed.contains(alias.as_str())
                    && (!alias.is_ascii()
                        || collapsed_run_with_only(item_view.words, alias, |_| true))
            })
            .map(String::len);
        spaced.chain(glued).fold(whole, usize::max)
    }

    /// Whether the entry is a film AniList gives several episodes ("Fujimoto
    /// Tatsuki 17-26", 8 shorts), so a season or a range can be it.
    fn has_several_episodes(&self) -> bool {
        self.series.episodes.is_some_and(|total| total > 1)
    }

    /// Whether the release gives one of the entry's titles in full, a title
    /// that is no show's as far as the related entries say.
    fn is_given_in_full(&self, parsed: &ParsedRelease) -> bool {
        !self.unrelated && self.own_titles.iter().any(|t| t.is_given_in_full(parsed))
    }

    /// Whether the release holds more than one episode, or one of the show
    /// this one-episode entry shares a name with. By its name alone it
    /// matches: "Piano no Mori" is the film's title and the show's, and
    /// "ONE PIECE (Movie)" without its bracket is only the show's.
    ///
    /// - A season with no episode, unless the entry's own names give that
    ///   season: "Armitage III" is no third season.
    /// - A run of episodes. A film of a numbered set given in full may hold
    ///   its neighbors (`Princess Principal Crown Handler 1-4`), when no
    ///   series of the franchise can have the run.
    /// - An episode of a season, named by the show's name only (`ONE PIECE
    ///   - S23E01`).
    ///
    /// A special's or a film's number is its place among the others. But the
    /// entry is none of a run of specials that doesn't give its title: `Armitage
    /// III OVA 1-4` is the series "Armitage III: Dual Matrix" follows.
    fn is_more_than_the_entry(&self, parsed: &ParsedRelease, episodes: &HashSet<i32>) -> bool {
        let title = &parsed.title;
        if self.has_several_episodes() || title.movie {
            return false;
        }
        let in_full = || {
            self.own_titles
                .iter()
                .filter(|t| t.is_given_in_full(parsed))
        };
        if title.special {
            return episodes.len() > 1 && in_full().next().is_none();
        }
        if episodes.len() > 1 {
            let has_a_number = |own: &OwnTitle| {
                own.normalized
                    .split_whitespace()
                    .any(|word| word.chars().all(|c| c.is_ascii_digit()))
            };
            return !in_full().any(has_a_number)
                || self
                    .franchise
                    .as_ref()
                    .is_some_and(|f| identify::may_be_a_series_episode(f, title));
        }
        let another_season = !title.seasons.hint_only
            && title.seasons.numbers.iter().any(|season| {
                *season > 0
                    && !self.own_seasons.contains(season)
                    && !in_full().any(|own| own.seasons.contains(season))
            });
        let by_the_shows_name =
            || in_full().next().is_none() && self.own_titles.iter().any(|t| t.is_in(parsed));
        another_season && (episodes.is_empty() || by_the_shows_name())
    }

    /// The later film a release is, for a film that is the show's first:
    ///
    /// - A title numbers it `Movie 1` (`is_the_first_and_not`). Its other title
    ///   can be the later films' name too: AniList's second "Demon Slayer:
    ///   Kimetsu no Yaiba Infinity Castle" only has `Part 2` behind it.
    /// - A title is only a related show's name: `One Piece - Movie 9` holds
    ///   "ONE PIECE (Movie)".
    /// - A title ends with the movie word, whatever is related, and the
    ///   release goes on from it with the number: `Patlabor the Movie 2` for
    ///   "Patlabor: The Movie", whose show is "Mobile Police Patlabor". The
    ///   film's other titles count then too ("Space Battleship Yamato" beside
    ///   "Uchuu Senkan Yamato (Movie)").
    ///
    /// Not when a title that says more is in the release (`says_which`:
    /// `Jujutsu Kaisen - Kaigyoku Gyokusetsu (Movie 2)`), nor when a name of
    /// the film gives it that number after the same show's (AniList's "Naruto
    /// Movie 4" is no fourth film of `Naruto Shippuuden`).
    ///
    /// `One Piece Movie - 09` reads as an episode, of `episodes`, and a film
    /// of one episode has no ninth.
    fn later_film(&self, parsed: &ParsedRelease, episodes: &HashSet<i32>) -> Option<i32> {
        let title = &parsed.title;
        let as_an_episode = || {
            let one_film = title.movie && !title.special && !self.has_several_episodes();
            let only = episodes.iter().copied().next();
            only.filter(|_| one_film && episodes.len() == 1)
        };
        let number = title.film.or_else(as_an_episode).filter(|n| *n > 1)?;
        if self.is_the_first_and_not(number, parsed) {
            return Some(number);
        }
        let is_a_shows_film = self.own_titles.iter().any(|t| t.film_of.is_some());
        let is_numbered = |show: &str| {
            self.own_names.iter().chain(&self.synonyms).any(|name| {
                let words: Vec<&str> = name.split_whitespace().collect();
                counts_on_to(&words, show, number)
            })
        };
        let mut is_later = false;
        for own in &self.own_titles {
            let name = own
                .film_of
                .clone()
                .unwrap_or_else(|| collapse_alias(&own.normalized));
            let goes_on = is_a_shows_film
                && !own.says_which
                && counts_on_to(&parsed.all_words, &name, number);
            if !goes_on && !own.is_in(parsed) {
                continue;
            }
            let says_more =
                own.says_which || own.only_names.is_none() && own.film_of.is_none() && !goes_on;
            if says_more || is_numbered(own.only_names.as_ref().unwrap_or(&name)) {
                return None;
            }
            is_later |= goes_on || own.only_names.is_some();
        }
        is_later.then_some(number)
    }

    /// Whether a title of the film calls it the first (`Movie 1`), and nothing
    /// says that a release naming film `number` is this one all the same: the
    /// name that title has behind its number, `Movie 1` as well, or a name of
    /// the film with `number` ([`is_numbered_so`]).
    fn is_the_first_and_not(&self, number: i32, parsed: &ParsedRelease) -> bool {
        let mut own_names = (self.own_titles.iter())
            .filter_map(|own| own.behind_the_first.as_deref())
            .peekable();
        own_names.peek().is_some()
            && !own_names.any(|name| collapsed_runs(&parsed.all_words, name).next().is_some())
            && film_named_at(&parsed.all_words, 1).next().is_none()
            && !is_numbered_so(
                &parsed.all_words,
                self.own_names.iter().chain(&self.synonyms),
                number,
            )
    }

    /// Whether the title is a pack of a season that this OVA or special of
    /// several episodes only comes beside: `Shiki (S01 + OVA)` for "Shiki
    /// Specials". `identify` tells the two apart by the show, and here none
    /// need be related.
    ///
    /// It is the entry itself when the release gives one of its titles in
    /// full (`Hellsing Ultimate S01`), or a name the user or MAL has for it.
    /// "Go-toubun no Hanayome *" without its mark is the show's, and so is a
    /// title the show has too, unless the release states the entry's year
    /// (`You're Under Arrest 1994 S01`) and the show is of another.
    fn comes_beside_the_season(&self, parsed: &ParsedRelease, held: &HashSet<i32>) -> bool {
        let title = &parsed.title;
        let (format, episodes) = (&self.series.format, self.series.episodes);
        if auto_search::can_be_a_season(format, episodes)
            || media::EntryShape::of(format, episodes).is_single()
            || held.len() == 1
            || !title.is_batch()
            || title.special
            || title.seasons.hint_only
        {
            return false;
        }
        let by_year = |own: &OwnTitle| {
            let year = title.year.filter(|y| Some(*y) == self.series.season_year);
            own.is_a_shows && year.is_some() && own.show_years.iter().all(|y| *y != year)
        };
        let in_full = || {
            let names = &self.own_names;
            self.own_titles
                .iter()
                .any(|t| t.is_given_in_full(parsed) || (t.is_in(parsed) && by_year(t)))
                || names.iter().any(|name| {
                    !self.own_titles.iter().any(|t| t.normalized == *name)
                        && holds_whole_words(&parsed.normalized_title, name)
                })
        };
        if in_full() {
            return false;
        }
        let counted = self
            .franchise
            .as_ref()
            .map(|f| f.target().seasons_in_a_pack())
            .unwrap_or_default();
        let mut seasons = title.seasons.numbers.iter().filter(|s| **s > 0).peekable();
        seasons.peek().is_some()
            && seasons.all(|s| !self.own_seasons.contains(s) && !counted.contains(s))
    }

    /// What keeps a release from being this one-episode entry's one
    /// release, if anything. It is another film (`later_film`, or by its
    /// place in a run of films, `identify::is_another_film_of_the_run`), it
    /// holds more than the entry (`is_more_than_the_entry`), or it names no
    /// episode and something else can claim it. A series' disc
    /// release names no episode either (`[Asenshi] Little Witch Academia
    /// [BD 810p AAC]` is the 25-episode series, and the 2013 film has the
    /// same name), so not when another entry of the franchise fits the
    /// title as well, nor when a library row outside the franchise holds
    /// several episodes and is named by the title exactly, by as much of
    /// it (`alias_reach`), in a year the title does not rule out. A
    /// series with its OVA (`Show + OVA`) is a pack.
    ///
    /// One rule for RSS, autobrr and the searches ([`WholeEntry`]).
    fn whole_entry_refusal(
        &self,
        parsed: &ParsedRelease,
        item_view: &ItemView<'_>,
        all_meta: &[SeriesMeta],
        episodes: &HashSet<i32>,
    ) -> Option<WholeEntryRefusal> {
        if let Some(number) = self.later_film(parsed, episodes) {
            return Some(WholeEntryRefusal::LaterFilm(number));
        }
        // A film of several episodes is numbered by them. An alternate title
        // can give the film the number.
        let film = parsed.title.film;
        let is_called_that =
            film.is_some_and(|number| is_numbered_so(&parsed.all_words, &self.own_names, number));
        if !self.has_several_episodes()
            && !is_called_that
            && self
                .franchise
                .as_ref()
                .is_some_and(|f| identify::is_another_film_of_the_run(f, &parsed.title))
        {
            return Some(WholeEntryRefusal::AnotherFilm);
        }
        let more = || {
            self.is_more_than_the_entry(parsed, episodes)
                .then_some(WholeEntryRefusal::MoreThanOne)
        };
        if !episodes.is_empty() {
            return more();
        }
        self.claim_of_another(parsed, item_view, all_meta)
            .or_else(more)
    }

    /// What else can claim a release that says no episode of its own
    /// (`whole_entry_refusal`).
    fn claim_of_another(
        &self,
        parsed: &ParsedRelease,
        item_view: &ItemView<'_>,
        all_meta: &[SeriesMeta],
    ) -> Option<WholeEntryRefusal> {
        if let Some(year) = self.other_year(parsed) {
            return Some(WholeEntryRefusal::OtherYear(year));
        }
        if parsed.title.includes_specials {
            return Some(WholeEntryRefusal::WithSpecials);
        }
        if let Some(tie) = self
            .franchise
            .as_ref()
            .and_then(|franchise| identify::tied_entry(franchise, &parsed.title))
        {
            return Some(WholeEntryRefusal::Claimed(tie));
        }
        let in_franchise = |other: &series::Series| {
            self.franchise.as_ref().is_some_and(|franchise| {
                franchise.entries().iter().any(|entry| {
                    entry.id == other.anilist_id
                        || (other.anilist_id < 0
                            && entry.mal_id.is_some()
                            && entry.mal_id == other.mal_id)
                })
            })
        };
        let year_fits = |other: &series::Series| match (parsed.title.year, other.season_year) {
            (Some(year), Some(start)) => {
                (start..=other.end_year.unwrap_or(start).max(start)).contains(&year)
            }
            _ => true,
        };
        let reach = self.alias_reach(parsed, item_view);
        all_meta
            .iter()
            .find(|other| {
                other.series.id != self.series.id
                    && !media::EntryShape::of(&other.series.format, other.series.episodes)
                        .is_single()
                    && !in_franchise(&other.series)
                    && year_fits(&other.series)
                    && other.alias_names(parsed, item_view)
                    && other.alias_reach(parsed, item_view) >= reach
            })
            .map(|other| {
                WholeEntryRefusal::Claimed(identify::Tie {
                    entry: other.series.anilist_id,
                    title: other.series.title.clone(),
                })
            })
    }

    /// A year the title states that the entry cannot have: another film
    /// of the same name (`The Wind Rises 1976 1080p WEB-DL` for the 2013
    /// film, from a general indexer's Movies), which a film's release has
    /// no episode number to tell apart. A year either side of the entry's
    /// is its own (a festival premiere, a disc dated the next year), and
    /// so is one the entry's names hold (`Pokemon: The Movie 2000`).
    fn other_year(&self, parsed: &ParsedRelease) -> Option<i32> {
        let year = parsed.title.year?;
        let start = self.series.season_year?;
        let end = self.series.end_year.unwrap_or(start).max(start);
        if (start - 1..=end + 1).contains(&year) {
            return None;
        }
        let word = year.to_string();
        let named = self
            .alias_forms
            .iter()
            .any(|form| form.words.contains(&word));
        (!named).then_some(year)
    }

    /// Whether the release's own show name (`release_title`'s series
    /// title) is one of the entry's names (`entry_names`) with nothing
    /// beside it but franchise words, spaced or glued (`JoJos` for "JoJo
    /// s"), and generic words (`the`, `movie`, `ova`): "JoJo no Kimyou na
    /// Bouken: Steel Ball Run" and "Steel Ball Run - JoJo's Bizarre
    /// Adventure" for Steel Ball Run's entries, never "Steel Ball Run
    /// Abridged". The name has to sit on word boundaries. A sequence
    /// marker beside it (`Chapter`, `Final`, `II`, `2nd`) names another
    /// entry: "Crown Handler Chapter 2" (whose series title drops the
    /// 2) is not Chapter 1, "Mushoku Tensei Final" not the first cour.
    /// The season-aware alias rules and the season score decide those.
    fn named_by_entry_name(&self, parsed: &ParsedRelease) -> bool {
        if parsed.series_title_words.is_empty() {
            return false;
        }
        let beside_ok = |word: &str| {
            self.franchise_words.contains(word)
                || self.franchise_glued.contains(word)
                || auto_search::is_generic_title_token(word)
        };
        self.entry_names.iter().any(|name| {
            parsed.series_title_normalized.contains(&name.normalized)
                && word_run_with_only(&parsed.series_title_words, &name.words, beside_ok)
        })
    }
}

/// Whether `needle` occurs in `words` as a run of whole words, with every
/// word outside the run passing `beside_ok`.
fn word_run_with_only(
    words: &[String],
    needle: &[String],
    beside_ok: impl Fn(&str) -> bool,
) -> bool {
    if needle.is_empty() || needle.len() > words.len() {
        return false;
    }
    (0..=words.len() - needle.len()).any(|start| {
        let end = start + needle.len();
        words[start..end] == *needle
            && words[..start]
                .iter()
                .chain(&words[end..])
                .all(|w| beside_ok(w))
    })
}

/// Whether the collapsed text `collapsed` (`collapse_alias`) is a run of
/// whole words of `words`, spacing and punctuation aside: the run's
/// words joined are `collapsed`, so `rezero` is the run `re zero`. The
/// run starts and ends on a word: `ballrun` is in `steel ball run`,
/// `eelball` is not. Every word outside the run has to pass `beside_ok`.
fn collapsed_run_with_only(
    words: &[String],
    collapsed: &str,
    beside_ok: impl Fn(&str) -> bool,
) -> bool {
    collapsed_runs(words, collapsed).any(|(start, end)| {
        words[..start]
            .iter()
            .chain(&words[end + 1..])
            .all(|w| beside_ok(w))
    })
}

/// Every run of whole words of `words` that, joined, is `collapsed`:
/// the first and last word's index.
fn collapsed_runs<'a, S: AsRef<str>>(
    words: &'a [S],
    collapsed: &'a str,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    (0..words.len()).filter_map(move |start| {
        if collapsed.is_empty() {
            return None;
        }
        let mut rest = collapsed;
        for (end, word) in words.iter().enumerate().skip(start) {
            rest = rest.strip_prefix(word.as_ref())?;
            if rest.is_empty() {
                return Some((start, end));
            }
        }
        None
    })
}

/// Every library row as the matcher reads it: its aliases (a split part's
/// MAL entry titles among them, `mal_entry_titles`), its entry names and
/// franchise words from the cached detail, and its franchise. The cached
/// details are read once for both the names and the franchises.
async fn series_metas(db: &sqlx::SqlitePool, rows: &[series::Series]) -> Vec<SeriesMeta> {
    if rows.is_empty() {
        return Vec::new();
    }
    let details = identify::cached_series_details(db).await;
    let franchises = identify::load_franchises_for_details(db, rows, &details).await;
    named_metas(db, rows, &details)
        .await
        .into_iter()
        .map(|meta| {
            let franchise = franchises.get(&meta.series.id).cloned();
            meta.with_franchise(franchise)
        })
        .collect()
}

/// `series_metas` without the franchises: each row with its aliases and
/// the names its detail in `details` (by series id) gives it.
async fn named_metas(
    db: &sqlx::SqlitePool,
    rows: &[series::Series],
    details: &HashMap<i64, AnimeDetail>,
) -> Vec<SeriesMeta> {
    let mal_titles = mal_entry_titles::all(db).await;
    let mut metas = Vec::with_capacity(rows.len());
    for row in rows {
        // A MAL-fallback row's titles are its MAL entry's already.
        let extra: &[String] = if row.anilist_id > 0 {
            row.mal_id
                .and_then(|mal| mal_titles.get(&mal))
                .map(Vec::as_slice)
                .unwrap_or_default()
        } else {
            &[]
        };
        // Empty, and no query, for a row with no franchise offset.
        let earlier = auto_search::franchise_aliases_for_row(db, row).await;
        let mut meta = SeriesMeta::from_series_with(row, extra)
            .with_detail(details.get(&row.id))
            .with_franchise_names(&earlier)
            .with_earlier_names(&earlier);
        meta.out_before_start = local_metadata::out_before_start(db, row.id, &row.status).await;
        metas.push(meta);
    }
    metas
}

/// What keeps a title from being a one-episode entry's one release
/// (`SeriesMeta::whole_entry_refusal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WholeEntryRefusal {
    /// The title states a year the entry cannot have: another film or
    /// show of the same name.
    OtherYear(i32),
    /// A series with its specials (`Show + OVA`): a pack.
    WithSpecials,
    /// Another entry of the franchise, or a library series outside it,
    /// can claim the title as well.
    Claimed(identify::Tie),
    /// The title counts past the entry
    /// (`identify::counts_past_the_target`): another entry's episode.
    PastTheEntry(i32),
    /// A season, a run of episodes, or an episode of the show the entry
    /// shares a name with.
    MoreThanOne,
    /// A later film of the show, by its number (`SeriesMeta::later_film`).
    LaterFilm(i32),
    /// Another film of the run the entry is one part of, by its place
    /// (`identify::is_another_film_of_the_run`).
    AnotherFilm,
}

impl WholeEntryRefusal {
    /// For a report line and the log.
    pub fn reason(&self) -> String {
        match self {
            Self::OtherYear(year) => format!("dated {year}"),
            Self::WithSpecials => "a series with its specials".to_string(),
            Self::Claimed(tie) => format!("also {}", tie.title),
            Self::PastTheEntry(number) => format!("numbered {number}"),
            Self::MoreThanOne => "episodes of a series".to_string(),
            Self::LaterFilm(number) => format!("movie {number} of the show"),
            Self::AnotherFilm => "another film of the set".to_string(),
        }
    }
}

/// A film or one-episode entry and the library rows beside it, for the
/// search gate (`auto_search::GatePrecompute::with_whole_entry`): the
/// matcher's rule for what is not the entry's one release
/// (`SeriesMeta::whole_entry_refusal`), asked by a caller outside the
/// matcher. Or an OVA or special of several episodes, for the matcher's
/// rule for a season it comes beside (`SeriesMeta::comes_beside_the_season`).
/// Loaded once per search of such an entry.
pub struct WholeEntry {
    /// The entry, then every other library row its rule asks about.
    metas: Vec<SeriesMeta>,
}

impl std::fmt::Debug for WholeEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WholeEntry")
            .field("entry", &self.metas[0].series.title)
            .field("library_rows", &(self.metas.len() - 1))
            .finish()
    }
}

impl WholeEntry {
    /// `detail` is the entry as the search holds it, `row` its library
    /// row when it has one (a search from an untracked series' page has
    /// none), `franchise` the one the search's gate judges by. The other
    /// rows are read as a sweep reads them, without their franchises,
    /// which the rule never asks.
    pub async fn load(
        db: &sqlx::SqlitePool,
        detail: &AnimeDetail,
        row: Option<series::Series>,
        franchise: Arc<identify::Franchise>,
    ) -> Self {
        let own_id = row.as_ref().map(|r| r.id);
        let entry = row.unwrap_or_else(|| unlisted_row(detail));
        let (mut rows, mut details) = (vec![entry], HashMap::new());
        if is_one_episode(&rows[0]) {
            let library = series::get_all(db).await.unwrap_or_default();
            rows.extend(library.into_iter().filter(|other| Some(other.id) != own_id));
            details = identify::cached_series_details(db).await;
        }
        details.insert(rows[0].id, detail.clone());
        let mut metas = named_metas(db, &rows, &details).await;
        metas[0].franchise = Some(franchise);
        Self { metas }
    }

    /// The rule over an entry and library rows built from their details.
    #[cfg(test)]
    pub(crate) fn for_tests(
        entry: &AnimeDetail,
        franchise: Option<Arc<identify::Franchise>>,
        others: &[AnimeDetail],
    ) -> Self {
        let meta = |id: i64, detail: &AnimeDetail| {
            let row = series::Series {
                id,
                ..unlisted_row(detail)
            };
            SeriesMeta::from_series(&row).with_detail(Some(detail))
        };
        let mut metas = vec![meta(0, entry).with_franchise(franchise)];
        metas.extend(others.iter().zip(1..).map(|(detail, id)| meta(id, detail)));
        Self { metas }
    }

    /// A film or one-episode entry, not an OVA of several episodes.
    pub fn is_one_episode(&self) -> bool {
        is_one_episode(&self.metas[0].series)
    }

    /// `SeriesMeta::has_several_episodes` of the entry.
    pub fn has_several_episodes(&self) -> bool {
        self.metas[0].has_several_episodes()
    }

    /// `SeriesMeta::unrelated` of the entry.
    pub fn is_unrelated(&self) -> bool {
        self.metas[0].unrelated
    }

    /// Whether `name` is one of the entry's provider titles.
    pub fn is_titled(&self, name: &str) -> bool {
        let name = auto_search::normalize_title(name);
        let mut titles = self.metas[0].own_titles.iter();
        titles.any(|title| title.normalized == name)
    }

    /// `SeriesMeta::is_given_in_full` of the entry.
    pub fn is_given_in_full(&self, title: &str) -> bool {
        self.metas[0].is_given_in_full(&parse_release(&title_item(title)))
    }

    /// What keeps `title`, which holds `episodes`, from being the entry's
    /// one release, or a release of the OVA.
    pub fn refusal(&self, title: &str, episodes: &HashSet<i32>) -> Option<WholeEntryRefusal> {
        self.judge(title, |entry, parsed, view| {
            if self.is_one_episode() {
                entry.whole_entry_refusal(parsed, view, &self.metas, episodes)
            } else {
                entry
                    .comes_beside_the_season(parsed, episodes)
                    .then_some(WholeEntryRefusal::MoreThanOne)
            }
        })
    }

    /// `SeriesMeta::claim_of_another` of the entry, for a title whose number
    /// is no episode's.
    pub fn claim_of_another(&self, title: &str) -> Option<WholeEntryRefusal> {
        self.judge(title, |entry, parsed, view| {
            entry.claim_of_another(parsed, view, &self.metas)
        })
    }

    fn judge(
        &self,
        title: &str,
        rule: impl Fn(&SeriesMeta, &ParsedRelease, &ItemView<'_>) -> Option<WholeEntryRefusal>,
    ) -> Option<WholeEntryRefusal> {
        let parsed = parse_release(&title_item(title));
        let item_tokens = auto_search::token_set(&parsed.normalized_title);
        let item_core_tokens = auto_search::token_set(&parsed.core_title);
        let item_view = ItemView {
            normalized: &parsed.normalized_title,
            words: &parsed.normalized_words,
            tokens: &item_tokens,
            core: &parsed.core_title,
            core_tokens: &item_core_tokens,
            collapsed: &parsed.collapsed_title,
            collapsed_core: &parsed.collapsed_core_title,
        };
        rule(&self.metas[0], &parsed, &item_view)
    }
}

/// A library series that is a later part of its season, for the automatic
/// searches: the rule a feed item's pack is held to, for a caller outside the
/// matcher.
pub struct LaterPart {
    meta: SeriesMeta,
}

impl LaterPart {
    /// `None` for a series that shares its season with no earlier part.
    /// `detail` is the series as the search holds it, `franchise` the one
    /// the search's gate judges by.
    pub async fn load(
        db: &sqlx::SqlitePool,
        detail: &AnimeDetail,
        row: series::Series,
        franchise: Arc<identify::Franchise>,
    ) -> Option<Self> {
        let details = HashMap::from([(row.id, detail.clone())]);
        let meta = named_metas(db, &[row], &details).await.pop()?;
        meta.is_later_part().then(|| Self {
            meta: meta.with_franchise(Some(franchise)),
        })
    }

    /// Whether the pack `title` can be another part of the season and no
    /// more, so that its files have to say.
    pub fn is_asked_about(&self, title: &str) -> bool {
        self.meta
            .named_by_a_shared_season(&parse_release(&title_item(title)))
    }

    /// Why the pack is not the series', by its files. `indexer_kind` is its
    /// indexer's protocol, `None` for Nyaa's own.
    pub async fn check(
        &self,
        db: &sqlx::SqlitePool,
        pack: &crate::services::nyaa::SearchResult,
        indexer_kind: Option<&str>,
    ) -> Result<(), PackRefusal> {
        let mut item = title_item(&pack.title);
        item.info_hash = pack.info_hash.clone();
        item.torrent = pack.torrent.clone();
        if let (Some(id), Some(kind)) = (pack.indexer_id, indexer_kind) {
            item.source = RssSource::Indexer {
                id,
                name: String::new(),
                kind: kind.to_string(),
            };
        }
        let named = release_title::parse(&pack.title)
            .for_series(&self.meta.anchors)
            .episodes;
        pack_files::check(db, &self.meta.series, &item, &named).await
    }
}

fn is_one_episode(row: &series::Series) -> bool {
    media::EntryShape::of(&row.format, row.episodes).is_single()
}

/// An entry that is not in the library as a row for the matcher: its
/// names and shape, and id 0, which no library row has.
fn unlisted_row(detail: &AnimeDetail) -> series::Series {
    let title = if detail.title_romaji.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    series::Series {
        id: 0,
        anilist_id: detail.id,
        mal_id: detail.id_mal,
        title: title.clone(),
        title_romaji: detail.title_romaji.clone(),
        title_english: detail.title_english.clone(),
        title_native: detail.title_native.clone(),
        cover_url: String::new(),
        format: detail.format.clone(),
        status: detail.status.clone(),
        episodes: detail.episodes,
        season_year: detail.season_year,
        end_year: detail.end_year,
        is_adult: detail.is_adult,
        folder_name: String::new(),
        monitor_mode: String::new(),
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

pub async fn sync_once(state: &AppState, trigger: &str) -> Result<SyncSummary, String> {
    let _guard = RSS_SYNC_LOCK
        .try_lock()
        .map_err(|_| "RSS sync is already running".to_string())?;

    // Checked before `start_run` so a switched-off install writes no run
    // row and no log rows every tick.
    let cfg_master_off = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| !c.rss_master_enabled)
        .unwrap_or(false);
    if cfg_master_off {
        return Ok(SyncSummary {
            items_seen: 0,
            matched: 0,
            grabbed: 0,
            skipped: 0,
            detail: "RSS master switch is off; no sources polled".to_string(),
        });
    }

    let run_id = rss::start_run(&state.db, trigger)
        .await
        .map_err(|e| e.to_string())?;
    let result = match tokio::time::timeout(
        std::time::Duration::from_secs(300),
        sync_once_inner(state, trigger),
    )
    .await
    {
        Ok(inner) => inner,
        Err(_) => Err("RSS sync timed out after 5 minutes".to_string()),
    };

    match &result {
        Ok(summary) => {
            let _ = rss::finish_run(
                &state.db,
                run_id,
                rss::RunSummary {
                    status: "ok",
                    items_seen: summary.items_seen,
                    matched: summary.matched,
                    grabbed: summary.grabbed,
                    skipped: summary.skipped,
                    detail: &summary.detail,
                },
            )
            .await;
        }
        Err(err) => {
            let _ = rss::finish_run(
                &state.db,
                run_id,
                rss::RunSummary {
                    status: "error",
                    items_seen: 0,
                    matched: 0,
                    grabbed: 0,
                    skipped: 0,
                    detail: err,
                },
            )
            .await;
        }
    }

    result
}

/// Whether the built-in Nyaa feed is polled: Nyaa on, its RSS box
/// (`rss_enabled`) ticked, and the older `disable_nyaa_rss` opt-out off.
pub fn nyaa_rss_enabled(cfg: &config::Config) -> bool {
    cfg.nyaa_enabled && cfg.rss_enabled && !cfg.disable_nyaa_rss
}

/// Whether the scheduled sync runs: the switch for all RSS
/// (`rss_master_enabled`), never `rss_enabled`, which is the Nyaa card's
/// own box and would stop indexer and direct feeds with it.
pub fn scheduled_sync_enabled(cfg: &config::Config) -> bool {
    cfg.rss_master_enabled
}

/// Fetches every enabled source: Nyaa, then RSS-enabled indexers, then
/// direct feeds. Items land in that order and the first copy of a release
/// wins the cross-source dedup, so Nyaa's comes first. A failing source is
/// logged and its poll metrics written; the others still run.
async fn fetch_all_sources(
    state: &AppState,
    cfg: &config::Config,
    has_music_series: bool,
    indexer_categories: &[i32],
) -> Vec<RssItem> {
    let mut items: Vec<RssItem> = Vec::new();

    if nyaa_rss_enabled(cfg) {
        let (nyaa_items, failed) = fetch_feeds(cfg.allow_non_english, has_music_series).await;
        // Some of its feeds are enough: Nyaa answers.
        if nyaa_items.is_empty() && !failed.is_empty() {
            outcomes::failed(Service::Nyaa, &failed.join(". "));
        } else {
            outcomes::worked(Service::Nyaa);
        }
        items.extend(nyaa_items);
        if !failed.is_empty() {
            logger::warn(
                &state.db,
                LogCategory::Rss,
                "Nyaa RSS fetch failed; skipping",
                &failed.join(". "),
            )
            .await;
        }
    }

    // Indexers: an empty query over the categories the library needs
    // (`indexers::rss_categories`: anime, plus Movies or XXX when a
    // tracked series would search them).
    let indexer_rows = crate::models::indexers::list_rss_enabled(&state.db)
        .await
        .unwrap_or_default();
    let indexer_snapshot = state.indexers.read().await.clone();
    for row in &indexer_rows {
        let live = indexer_snapshot.iter().find(|i| i.id() == row.id).cloned();
        let Some(indexer) = live else {
            logger::debug(
                &state.db,
                LogCategory::Rss,
                "Indexer-RSS poll: live indexer cache missing row; will pick up after next rebuild",
                &format!("indexer_id={}", row.id),
            )
            .await;
            continue;
        };
        let fetched =
            crate::services::indexers::fetch_indexer_rss(&*indexer, indexer_categories).await;
        crate::services::indexers::tell_health(Service::Indexer(row.id), fetched.as_ref().err());
        match fetched {
            Ok(fetched) => {
                let count = fetched.len() as i32;
                items.extend(fetched);
                let _ =
                    crate::models::indexers::record_rss_poll_metrics(&state.db, row.id, count, "")
                        .await;
            }
            Err(err) => {
                let _ =
                    crate::models::indexers::record_rss_poll_metrics(&state.db, row.id, 0, &err)
                        .await;
                logger::warn(
                    &state.db,
                    LogCategory::Rss,
                    &format!("Indexer-RSS poll failed: {}", row.name),
                    &err,
                )
                .await;
                // A rate-limit cooldown is not "indexer down": no
                // notification for it.
                if !err.starts_with("Indexer rate-limited") {
                    crate::services::notifications::emit_indexer_down(state, row.id, &err).await;
                }
            }
        }
    }

    let direct_rows = crate::models::direct_rss_feeds::list_enabled(&state.db)
        .await
        .unwrap_or_default();
    for row in &direct_rows {
        let source = RssSource::UserFeed {
            id: row.id,
            name: row.name.clone(),
        };
        let fetched = feed::fetch_user_feed(&row.url, source).await;
        crate::services::indexers::tell_health(Service::Feed(row.id), fetched.as_ref().err());
        match fetched {
            Ok(fetched) => {
                let count = fetched.len() as i32;
                if let Some(protocol) = fetched.first().and_then(item_protocol)
                    && protocol != row.detected_protocol
                {
                    let _ = crate::models::direct_rss_feeds::set_detected_protocol(
                        &state.db, row.id, protocol,
                    )
                    .await;
                }
                items.extend(fetched);
                let _ = crate::models::direct_rss_feeds::record_poll_metrics(
                    &state.db, row.id, count, "",
                )
                .await;
            }
            Err(err) => {
                let _ = crate::models::direct_rss_feeds::record_poll_metrics(
                    &state.db, row.id, 0, &err,
                )
                .await;
                logger::warn(
                    &state.db,
                    LogCategory::Rss,
                    &format!("Direct-RSS poll failed: {}", row.name),
                    &err,
                )
                .await;
            }
        }
    }

    items
}

async fn sync_once_inner(state: &AppState, trigger: &str) -> Result<SyncSummary, String> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    // `sync_once` checks this first; repeated for any other caller.
    if !cfg.rss_master_enabled {
        return Ok(SyncSummary {
            items_seen: 0,
            matched: 0,
            grabbed: 0,
            skipped: 0,
            detail: "RSS master switch is off; no sources polled".to_string(),
        });
    }

    let being_added = library_add::takes_no_release_yet(&state.db).await;
    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let has_music_series = tracked.iter().any(|s| s.format == "MUSIC");
    let indexer_categories = crate::services::indexers::rss_categories(
        tracked.iter().map(|s| (s.format.as_str(), s.is_adult)),
    );
    let items = fetch_all_sources(state, &cfg, has_music_series, &indexer_categories).await;
    for row in &tracked {
        let _ = monitoring_service::ensure_series_monitoring_rows(&state.db, row).await;
    }
    // Everything an item is judged against, loaded once for the sweep
    // (`Gates`): the settings, the library as the matcher reads it, and
    // what is already downloading.
    let mut gates = Gates::load(state, &cfg, &tracked, being_added).await;
    // SeaDex, gated as the searches gate it: looked up only when the
    // `seadex_enabled` switch or a SeaDex Custom Format asks for it,
    // and the built-in bonus only when no such CF owns that number.
    // Scoring waits until every item has been through the gates, so
    // the lookup covers only series with an item about to be scored
    // and is one batched request for all of them
    // (`auto_search::seadex_hashes_for_rss`).
    let (seadex_needs_lookup, seadex_boost_enabled) = auto_search::seadex_gates(&cfg, &gates.cfs);
    let no_seadex_hashes: HashSet<String> = HashSet::new();

    // Direct feeds' client pins, read once rather than per item.
    let direct_feed_pins: HashMap<i64, Option<i64>> =
        crate::models::direct_rss_feeds::list_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.id, row.download_client_id))
            .collect();

    let mut items_seen = 0;
    let mut matched = 0;
    let mut grabbed = 0;
    let mut skipped = 0;
    let mut pending: Vec<PendingCandidate> = Vec::new();

    logger::info(
        &state.db,
        LogCategory::Rss,
        "RSS sync started",
        &format!("trigger={} items={}", trigger, items.len()),
    )
    .await;

    // Every grabbed (item_key, source, source_id), read once. Scoped by
    // source so two feeds' equal guids don't collide.
    let already_grabbed = rss::grabbed_item_keys_scoped(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    // A hash is one torrent whichever feed lists it, so it is the one
    // key that counts across sources.
    let grabbed_hashes: HashSet<&str> = already_grabbed
        .iter()
        .map(|(key, _, _)| key.as_str())
        .filter(|key| key.starts_with("hash:"))
        .collect();

    for mut item in items {
        items_seen += 1;
        let item_key = build_item_key(&item);
        let (src_str, src_id) = source_dedup_key(&item.source);
        // `hashless_item_key` is `item_key` again for an item with no
        // hash, and for one that has a hash the key its grab was stored
        // under before the hash was read out of the magnet.
        if grabbed_hashes.contains(item_key.as_str())
            || already_grabbed.contains(&(hashless_item_key(&item), src_str.to_string(), src_id))
        {
            // Counted, never recorded: the `grabbed` row is this check's
            // tombstone. Writing "skipped" over it drops the item from
            // `already_grabbed`, and the next sync grabs it again.
            skipped += 1;
            continue;
        }

        if auto_search::names_a_non_video_file(&item.title) {
            skipped += 1;
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: None,
                    series_title: "",
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "skipped",
                    reason: NOT_A_VIDEO,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        let found = match identified_series_match(&item, &gates.all_meta) {
            SeriesMatch::Found(found) => Some(found),
            SeriesMatch::LooksLike { winner, rival } => {
                skipped += 1;
                let reason = format!(
                    "Looks like {} ({}: {}) | {}",
                    rival.title,
                    rival.tier.as_str(),
                    rival.reason,
                    build_match_diag(&item, Some(&winner), 0)
                );
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &item_key,
                        title: &item.title,
                        link: &item.link,
                        series_id: Some(winner.series.id),
                        series_title: &winner.series.title,
                        group_name: &item.group,
                        is_batch: item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: src_str,
                        source_id: src_id,
                    },
                )
                .await;
                continue;
            }
            SeriesMatch::Tied { winner, reason } => {
                skipped += 1;
                let reason = format!("{reason} | {}", build_match_diag(&item, Some(&winner), 0));
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &item_key,
                        title: &item.title,
                        link: &item.link,
                        series_id: Some(winner.series.id),
                        series_title: &winner.series.title,
                        group_name: &item.group,
                        is_batch: item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: src_str,
                        source_id: src_id,
                    },
                )
                .await;
                continue;
            }
            SeriesMatch::None => None,
        };
        let Some(found) = found else {
            skipped += 1;
            let diag = build_match_diag(&item, None, 0);
            let reason = format!("No tracked series match | {}", diag);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: None,
                    series_title: "",
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "skipped",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        };
        item.is_batch = gates.is_pack(&item, &found);

        // Automatic paths take a release only when its title names the
        // series (a title or alias contained verbatim, or the same words);
        // a token-overlap match is left for interactive search.
        //
        // Deliberately judged on the score-adjusted winner: when it is
        // inexact and an exact match sits lower, the exact one fits worse
        // (a season-less entry for an `S2` release), and taking it would
        // be a wrong-season misgrab. Dropping the item is the safe answer.
        if found.alias_score < 1.0 {
            skipped += 1;
            let reason = format!(
                "Title does not name the series exactly | {}",
                build_match_diag(&item, Some(&found), 0)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        matched += 1;

        // The release filter, monitoring, the file on disk and what is
        // downloading: one refusal, in the gate's own words.
        let accepted = match gates.judge(&item, &found).await {
            Ok(accepted) => accepted,
            Err(reason) => {
                skipped += 1;
                let reason = format!("{} | {}", reason, build_match_diag(&item, Some(&found), 0));
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &item_key,
                        title: &item.title,
                        link: &item.link,
                        series_id: Some(found.series.id),
                        series_title: &found.series.title,
                        group_name: &item.group,
                        is_batch: item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: src_str,
                        source_id: src_id,
                    },
                )
                .await;
                continue;
            }
        };

        pending.push(PendingCandidate {
            item,
            item_key,
            found,
            // Scored below, once the SeaDex hashes are in.
            score: 0,
            new_episode_count: accepted.new_episode_count,
            is_upgrade: accepted.is_upgrade,
            classification: accepted.classification,
        });
    }

    let pending_anilist_ids: Vec<i64> = pending
        .iter()
        .map(|cand| cand.found.series.anilist_id)
        .collect();
    let seadex_hashes =
        auto_search::seadex_hashes_for_rss(&state.db, seadex_needs_lookup, &pending_anilist_ids)
            .await;
    // The Custom Format minimum, as the automatic search applies it.
    // Read here, where the SeaDex hashes a SeaDex Custom Format needs are in.
    let mut scored: Vec<PendingCandidate> = Vec::with_capacity(pending.len());
    for mut cand in pending {
        let hashes = seadex_hashes
            .get(&cand.found.series.anilist_id)
            .unwrap_or(&no_seadex_hashes);
        let (score, cf_score) = score_candidate(
            &state.db,
            &cfg,
            &cand.item,
            &cand.found.series,
            &cand.found.resolved_eps,
            cand.found.alias_score,
            cand.found.parsed.parse_mode,
            &gates.cfs,
            SeaDexScoring {
                hashes,
                boost_enabled: seadex_boost_enabled,
            },
        )
        .await;
        cand.score = score;
        if cf_score < cfg.custom_format_minimum_score {
            skipped += 1;
            let reason = format!(
                "Custom Format score {} is under the minimum of {} | {}",
                cf_score,
                cfg.custom_format_minimum_score,
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let (src_str, src_id) = source_dedup_key(&cand.item.source);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }
        scored.push(cand);
    }
    let pending = scored;

    // Each logical item's candidates, best first, the items in feed
    // order. The best one that can be grabbed wins: a blocklisted release,
    // one no client resolves for, or one the client refuses gives way to
    // the next. Don't fix the winner before that is known, or a
    // blocklisted top scorer blocks its episode at every sync.
    let mut bucket_order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, cand) in pending.iter().enumerate() {
        let bucket = logical_bucket_key(cand);
        if !buckets.contains_key(&bucket) {
            bucket_order.push(bucket.clone());
        }
        buckets.entry(bucket).or_default().push(idx);
    }
    let mut grab_order: Vec<usize> = Vec::with_capacity(pending.len());
    for bucket in &bucket_order {
        let mut ranked = buckets.remove(bucket).unwrap_or_default();
        ranked.sort_by(|a, b| compare_candidates(&pending[*b], &pending[*a]));
        grab_order.extend(ranked);
    }

    // No client at all. Not "no torrent default": a setup with SABnzbd
    // alone grabs, routed per item by `resolve_dispatch_for_item`.
    if state.download_clients.read().await.clients.is_empty() {
        for cand in pending {
            skipped += 1;
            let reason = format!(
                "Download client is not configured | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let (src_str, src_id) = source_dedup_key(&cand.item.source);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
        }
        let detail = format!(
            "Processed {} items | Matched {} | Grabbed {} | Skipped {}",
            items_seen, matched, grabbed, skipped
        );
        logger::info(&state.db, LogCategory::Rss, "RSS sync finished", &detail).await;
        return Ok(SyncSummary {
            items_seen,
            matched,
            grabbed,
            skipped,
            detail,
        });
    }

    let mut pending: Vec<Option<PendingCandidate>> = pending.into_iter().map(Some).collect();
    // Items a release was sent for in this sweep.
    let mut taken: HashSet<String> = HashSet::new();
    // Clients whose add could not reach them (`upgrade::client_unreachable`).
    // Their next candidates are not sent: each would wait out the same
    // timeout.
    let mut unreachable: HashMap<i64, String> = HashMap::new();
    for idx in grab_order {
        let Some(cand) = pending[idx].take() else {
            continue;
        };
        let (cand_src_str, cand_src_id) = source_dedup_key(&cand.item.source);
        let bucket = logical_bucket_key(&cand);
        if taken.contains(&bucket) {
            skipped += 1;
            let reason = format!(
                "Lower score than selected candidate for the same logical episode | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: cand_src_str,
                    source_id: cand_src_id,
                },
            )
            .await;
            continue;
        }
        // Another item sent earlier in this sweep holds some of this
        // one's episodes (`- 20` and `- 21` before the file holding
        // both).
        if gates.history.overlaps(&cand.found) {
            skipped += 1;
            let reason = format!(
                "A release grabbed in this sync already holds episodes of this one | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: cand_src_str,
                    source_id: cand_src_id,
                },
            )
            .await;
            continue;
        }

        let grab_url = if !cand.item.torrent.is_empty() {
            cand.item.torrent.clone()
        } else if !cand.item.magnet.is_empty() {
            cand.item.magnet.clone()
        } else {
            cand.item.link.clone()
        };

        // The item's own hash first (`parse_feed` validated it): a
        // `.torrent` link names none, and a grab without one skips hash
        // dedup and hash-keyed post-processing.
        let mut info_hash = if cand.item.info_hash.is_empty() {
            crate::services::nyaa::extract_hash(&grab_url)
        } else {
            cand.item.info_hash.clone()
        };
        let route =
            resolve_dispatch_for_item(state, &cfg, &cand.item, &info_hash, &direct_feed_pins).await;
        let (mut client, mut dispatch_client_id) = match route {
            Ok(route) => route,
            Err(why) => {
                skipped += 1;
                let reason = format!(
                    "{} | {}",
                    why,
                    build_match_diag(&cand.item, Some(&cand.found), cand.score)
                );
                let (src_str, src_id) = source_dedup_key(&cand.item.source);
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: src_str,
                        source_id: src_id,
                    },
                )
                .await;
                continue;
            }
        };
        // No hash in the feed or a magnet: read it from the .torrent, as
        // the autobrr receiver does. Without one the grab can only be
        // found in the client by name, which a single-file torrent named
        // after its file never matches, so it is marked removed while it
        // downloads. Torrent clients only: fetching an NZB can count
        // against an indexer's daily grab limit. A link that can't be read
        // goes on without a hash. One that was read and holds no torrent
        // is not sent: the client answers Ok and adds nothing.
        if info_hash.is_empty() && client.protocol() == "torrent" {
            use crate::services::torrent_file::ReleaseLink;
            let not_sent = match crate::services::torrent_file::read_release_link(&grab_url).await {
                ReleaseLink::Torrent(hash) => {
                    info_hash = hash;
                    match state.client_downloading(&info_hash).await {
                        Some(Ok(holder)) => {
                            (client, dispatch_client_id) = holder;
                            None
                        }
                        Some(Err(why)) => Some(why),
                        None => None,
                    }
                }
                ReleaseLink::Unread => None,
                ReleaseLink::NoRelease => {
                    Some("The link is a web page, neither a torrent nor an NZB".to_string())
                }
                ReleaseLink::Nzb => {
                    Some("The link is an NZB, and its download client takes torrents".to_string())
                }
            };
            if let Some(why) = not_sent {
                skipped += 1;
                let reason = format!(
                    "{} | {}",
                    why,
                    build_match_diag(&cand.item, Some(&cand.found), cand.score)
                );
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: cand_src_str,
                        source_id: cand_src_id,
                    },
                )
                .await;
                continue;
            }
        }
        // A direct feed can carry NZBs too, and says less of them.
        let usenet_post = (client.protocol() == "usenet").then(|| {
            let from_feed = || crate::models::grabbed_torrents::UsenetPost {
                guid: cand.item.guid.clone(),
                ..Default::default()
            };
            cand.item.usenet.clone().unwrap_or_else(from_feed)
        });
        // Misgrab guardrails: the blocklist wins over RSS matching. A
        // release the sweep removed (or the user failed) is never
        // re-grabbed from a feed, by hash or by exact title.
        if crate::models::grabbed_torrents::is_blocklisted_release(
            &state.db,
            cand.found.series.id,
            &info_hash,
            &cand.item.title,
            usenet_post.as_ref(),
        )
        .await
        {
            skipped += 1;
            let reason = format!(
                "Blocklisted release | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let (src_str, src_id) = source_dedup_key(&cand.item.source);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }
        // A pack that is another library series' download: nothing could
        // be recorded for this one.
        if crate::services::upgrade::downloading_for_another_series(
            &state.db,
            &info_hash,
            cand.found.series.id,
        )
        .await
        {
            skipped += 1;
            let reason = format!(
                "Already downloading for another series | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: cand_src_str,
                    source_id: cand_src_id,
                },
            )
            .await;
            continue;
        }
        if let Some(err) = unreachable.get(&dispatch_client_id) {
            skipped += 1;
            let reason = format!(
                "{} | {}",
                err,
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "error",
                    reason: &reason,
                    source: cand_src_str,
                    source_id: cand_src_id,
                },
            )
            .await;
            continue;
        }
        // What is downloading was read when the sync started. The
        // upgrade search, Wanted's or a person may have grabbed the
        // episode since.
        let covered: Vec<i32> = cand.found.resolved_eps.iter().copied().collect();
        if let Some(other) = gates
            .grabs_seen
            .taken_since(&state.db, cand.found.series.id, &covered)
            .await
        {
            skipped += 1;
            let reason = format!(
                "Grabbed by another search while the sync ran ({other}) | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: cand_src_str,
                    source_id: cand_src_id,
                },
            )
            .await;
            continue;
        }
        // Nyaa and a direct feed have no indexer row.
        let source_indexer = match &cand.item.source {
            RssSource::Indexer { id, .. } => Some(*id),
            RssSource::Nyaa | RssSource::UserFeed { .. } => None,
        };
        // The row first, then the client (`AheadGrab`): a process that
        // dies between the two leaves a grab that is found again, not a
        // download nobody knows about.
        let ahead = crate::models::grabbed_torrents::AheadGrab::write_chosen_under(
            &state.db,
            crate::models::grabbed_torrents::GrabAhead {
                hash: &info_hash,
                torrent_name: &cand.item.title,
                series_id: cand.found.series.id,
                is_batch: cand.item.is_batch,
                download_client_id: Some(dispatch_client_id),
                source_url: &grab_url,
                // Ryokan's own pick: the import replaces a file with it
                // only as an upgrade.
                automatic: true,
                indexer_id: source_indexer,
                usenet_post: usenet_post.as_ref(),
            },
            gates.chosen_under(&cand.found.series),
        )
        .await;
        // Removed while the sync ran: nothing could record the grab.
        if ahead.series_gone() {
            skipped += 1;
            continue;
        }
        // A pack that holds other series' films or seasons brings only this
        // one's.
        let narrow_by = if grab_narrowing::is_downloading(&state.db, &ahead, &info_hash).await {
            None
        } else {
            grab_narrowing::detail_to_narrow_by(
                &state.db,
                &*client,
                &info_hash,
                cand.found.series.id,
                cand.item.is_batch,
            )
            .await
        };
        match grab_narrowing::add(
            &state.db,
            &*client,
            &ahead,
            &grab_url,
            &info_hash,
            &cand.item.title,
            narrow_by.as_ref(),
        )
        .await
        {
            Ok(added) => {
                let canonical_id = added.hash.clone();
                grabbed += 1;
                taken.insert(bucket);
                let action = if cand.is_upgrade { "upgrade" } else { "new" };
                let reason = if cand.item.is_batch {
                    format!(
                        "Accepted best batch candidate ({}) for {} episode(s) | {}",
                        action,
                        cand.new_episode_count.max(1),
                        build_match_diag(&cand.item, Some(&cand.found), cand.score)
                    )
                } else {
                    format!(
                        "Accepted best candidate ({}) for {} episode(s) | {}",
                        action,
                        cand.new_episode_count.max(1),
                        build_match_diag(&cand.item, Some(&cand.found), cand.score)
                    )
                };
                gates.history.insert(&cand.found, &cand.item.title);
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "grabbed",
                        reason: &reason,
                        source: cand_src_str,
                        source_id: cand_src_id,
                    },
                )
                .await;
                // The client's own id (the hash, or SABnzbd's nzo_id), which
                // post-processing matches on.
                let ep_list = recorded_episodes(
                    &state.db,
                    &cand.found.series,
                    &cand.item.title,
                    &covered,
                    cand.item.is_batch,
                )
                .await;
                let grab_id = ahead
                    .sent(
                        &canonical_id,
                        &cand.item.title,
                        cand.found.series.id,
                        &ep_list,
                        cand.item.is_batch,
                    )
                    .await
                    .ok()
                    .flatten();
                gates.grabs_seen.add_own(grab_id);
                if let Some(detail) = &narrow_by {
                    added
                        .recorded(&state.db, &client, grab_id, &cand.item.title, detail)
                        .await;
                }
                // Tag rows only with a grab behind them: this one's own
                // row, or the pending grab of this series the release
                // already is.
                let recorded = grab_id.is_some()
                    || crate::models::grabbed_torrents::join_pending_grab(
                        &state.db,
                        &canonical_id,
                        cand.found.series.id,
                        &ep_list,
                        crate::models::grabbed_torrents::ChosenBy::Ryokan,
                    )
                    .await
                    .is_ok_and(|joined| joined.is_some());
                // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                if let Some(gid) = grab_id {
                    let _ =
                        crate::models::grabbed_torrents::set_source_url(&state.db, gid, &grab_url)
                            .await;
                }
                if let Some(gid) = grab_id {
                    let _ = crate::models::grabbed_torrents::set_download_client(
                        &state.db,
                        gid,
                        Some(dispatch_client_id),
                    )
                    .await;
                    // The source indexer's seed rules, as on every grab
                    // path.
                    crate::services::download_client::stamp_seed_rules(
                        &state.db,
                        &*client,
                        gid,
                        &canonical_id,
                        source_indexer,
                    )
                    .await;
                    // The indexer named in the notification: the indexer's
                    // or the direct feed's name, none for Nyaa.
                    let indexer = match &cand.item.source {
                        RssSource::Nyaa => None,
                        RssSource::UserFeed { name, .. } => Some(name.clone()),
                        RssSource::Indexer { id, .. } => {
                            crate::services::notifications::resolve_indexer_name(state, Some(*id))
                                .await
                        }
                    };
                    crate::services::notifications::emit_grabbed(
                        state,
                        cand.found.series.id,
                        ep_list.first().copied().unwrap_or(0),
                        &cand.item.title,
                        indexer,
                        None,
                        Some(client.sonarr_impl_name().to_string()),
                    )
                    .await;
                }
                let classification = &cand.classification;
                for ep_num in ep_list.iter().filter(|_| recorded) {
                    // Size 0: a feed gives none, and post-processing fills
                    // in the imported file's.
                    let _ = episode_tags::record_grab(
                        &state.db,
                        cand.found.series.id,
                        *ep_num,
                        classification,
                        &cand.item.title,
                        &cand.item.group,
                        0,
                        cand.item.is_batch,
                    )
                    .await;
                }

                // Auto-expand at grab time, so a pack holding a sibling
                // series' files (a Monogatari batch with Owarimonogatari)
                // shows them under that series before the import routes
                // them. AniList ids only: a MAL-fallback row can't walk
                // relations. Detached, with up to 180 s waiting for the
                // file list. A usenet job is routed at import only
                // (`auto_expand_library_from_pack`), and a narrowed pack's
                // other files are skipped.
                if cand.item.is_batch
                    && client.protocol() != "usenet"
                    && added.is_whole()
                    && let Some(grab_id) = grab_id
                    && cand.found.series.anilist_id > 0
                {
                    let db_task = state.db.clone();
                    let client_arc = client.clone();
                    // The grab's hash, which the feed item may not carry.
                    let info_hash_task = info_hash.clone();
                    let provider_id = cand.found.series.anilist_id;
                    let parent_series_id = cand.found.series.id;
                    let ep_list_task = ep_list.clone();
                    let title_task = cand.item.title.clone();
                    let grab_ctx_task = crate::services::auto_expand::AutoExpandGrabContext {
                        classification: classification.clone(),
                        release_group: cand.item.group.clone(),
                        size_bytes: 0,
                    };
                    tokio::spawn(async move {
                        // Cached detail only; without it the import routes.
                        let detail = match crate::models::metadata_cache::get_by_provider_id(
                            &db_task,
                            provider_id,
                        )
                        .await
                        {
                            Ok(Some(row)) => row.detail,
                            _ => return,
                        };
                        let files = match crate::services::download_client::wait_for_files(
                            &*client_arc,
                            &info_hash_task,
                            std::time::Duration::from_secs(180),
                        )
                        .await
                        {
                            Ok(files) => files,
                            Err(_) => return,
                        };
                        let filenames: Vec<String> = files.into_iter().map(|f| f.name).collect();
                        crate::services::auto_expand::expand_from_files(
                            &db_task,
                            &filenames,
                            &detail,
                            parent_series_id,
                            &ep_list_task,
                            grab_id,
                            &title_task,
                            &grab_ctx_task,
                        )
                        .await;
                    });
                }
            }
            Err(err) => {
                ahead.refused().await;
                if crate::services::upgrade::client_unreachable(&err) {
                    unreachable.insert(dispatch_client_id, err.clone());
                }
                skipped += 1;
                let reason = format!(
                    "{} | {}",
                    err,
                    build_match_diag(&cand.item, Some(&cand.found), cand.score)
                );
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "error",
                        reason: &reason,
                        source: cand_src_str,
                        source_id: cand_src_id,
                    },
                )
                .await;
            }
        }
    }

    let detail = format!(
        "Processed {} items | Matched {} | Grabbed {} | Skipped {}",
        items_seen, matched, grabbed, skipped
    );
    logger::info(&state.db, LogCategory::Rss, "RSS sync finished", &detail).await;
    Ok(SyncSummary {
        items_seen,
        matched,
        grabbed,
        skipped,
        detail,
    })
}

/// What a release that named a series exactly is judged against, loaded
/// once per sweep or per pushed release (`judge_push`). One set of checks
/// for both: a new check goes in `judge`, never in one caller.
struct Gates<'a> {
    state: &'a AppState,
    cfg: &'a config::Config,
    /// One compiled Custom Format snapshot for the whole pass, so every
    /// item is scored against the same profile.
    cfs: Arc<Vec<crate::services::custom_formats::CompiledCustomFormat>>,
    /// Upgrade policy for the on-disk gate: quality cutoff, proper
    /// policy, and the Custom Format cutoff / increment.
    policy: source::UpgradePolicy,
    /// The settings those two are from, for the grabs' rows.
    settings: source::UpgradeSettings,
    /// The private trackers' ids, for the upgrade gate's
    /// `allow_pt_upgrades` check.
    private_trackers: HashSet<i64>,
    /// Anchors the revision window.
    now_secs: i64,
    /// The grabs that were there when the rest of this was read, for the
    /// look right before each grab.
    grabs_seen: GrabsSeen,
    bd_only: bool,
    all_meta: Vec<SeriesMeta>,
    /// The series just added whose rows were read before their metadata was
    /// in.
    being_added: HashSet<i64>,
    history: CanonicalHistory,
    /// Each series' files with the episodes only a file of an unclear
    /// season holds, its tag rows and monitored episodes: read once each.
    disk_cache: HashMap<i64, (Vec<media::EpisodeFile>, HashSet<i32>)>,
    monitored_cache: HashMap<i64, HashSet<i32>>,
    quality_tags_cache: HashMap<i64, HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>>,
}

/// A release that passed the gates.
struct Accepted {
    new_episode_count: i32,
    is_upgrade: bool,
    /// The release's source classification, reused by the grab's tag rows.
    classification: ClassificationResult,
}

impl<'a> Gates<'a> {
    /// `being_added` is what [`library_add::takes_no_release_yet`] said before
    /// `tracked` was read: a fetch can end in between.
    async fn load(
        state: &'a AppState,
        cfg: &'a config::Config,
        tracked: &[series::Series],
        being_added: Vec<i64>,
    ) -> Gates<'a> {
        let being_added = being_added
            .into_iter()
            .chain(library_add::takes_no_release_yet(&state.db).await)
            .collect();
        // The client the queue is read from: the built-in Nyaa's (the
        // torrent default unless the Nyaa card names another). Every
        // grab still pending is read from the database, whichever
        // client it went to.
        let nyaa_client = match cfg.nyaa_download_client_id {
            Some(id) => state.client_by_id(id).await,
            None => None,
        };
        let queue_client = match nyaa_client {
            Some(client) => Some(client),
            None => state.default_download_client().await,
        };
        let grabs_seen = GrabsSeen::read(&state.db, None).await;
        let all_meta = series_metas(&state.db, tracked).await;
        let history = load_canonical_history(&state.db, queue_client.as_deref(), &all_meta).await;
        let policy = source::UpgradePolicy::from_config(cfg);
        Gates {
            state,
            cfg,
            cfs: state.custom_formats.read().await.clone(),
            settings: source::UpgradeSettings::read(&state.db, &policy).await,
            policy,
            private_trackers: crate::services::indexers::private_tracker_ids(&state.indexers).await,
            now_secs: crate::services::datetime::now_unix(),
            grabs_seen,
            bd_only: quality::FinishedSeriesMode::from_str(&cfg.finished_series_quality)
                == quality::FinishedSeriesMode::BdOnly,
            all_meta,
            being_added,
            history,
            disk_cache: HashMap::new(),
            monitored_cache: HashMap::new(),
            quality_tags_cache: HashMap::new(),
        }
    }

    /// The fingerprint of the upgrade settings a release of the series was
    /// judged by. `None` for one [`Self::judge`] has not looked at.
    fn chosen_under(&self, series: &series::Series) -> Option<String> {
        let tags = self.quality_tags_cache.get(&series.id)?;
        self.settings
            .for_series(series.allow_upgrades, tags.values())
    }

    /// Whether the release is a special for the series it matched, whose
    /// own name may end in the marker.
    fn names_special(&self, found: &MatchResult) -> bool {
        self.all_meta
            .iter()
            .find(|m| m.series.id == found.series.id)
            .is_some_and(|m| found.parsed.title.is_special_for(&m.anchors))
    }

    /// Whether `item` is still a pack now that its series is known. The
    /// feed's flag knows none, and takes `Digimon Adventure 02 - 25` for
    /// episodes 2 to 25.
    fn is_pack(&self, item: &RssItem, found: &MatchResult) -> bool {
        item.is_batch
            && !self
                .all_meta
                .iter()
                .find(|m| m.series.id == found.series.id)
                .is_some_and(|m| found.parsed.title.is_one_episode_of(&m.anchors))
    }

    /// The episode `found` was read as, when `item` was posted weeks before
    /// it aired and the number can be an earlier one counted on
    /// (`Numbering::posted_too_early`). The item's own day decides: a feed
    /// made from a search lists a show's releases for months, and a refused
    /// item is judged again on every sync, so by today's date it would pass
    /// once the episode is near. With no day given (a push) it counts as
    /// posted today.
    async fn numbered_ahead_of_air(&self, item: &RssItem, found: &MatchResult) -> Option<i32> {
        let numbering = found.series.numbering();
        if !numbering.reads_both_ways() {
            return None;
        }
        let episode = *found.resolved_eps.iter().min()?;
        let meta = self
            .all_meta
            .iter()
            .find(|m| m.series.id == found.series.id)?;
        let title = &found.parsed.title;
        let numbers = title.for_series(&meta.anchors).episodes;
        let aired =
            crate::models::local_metadata::episode_air_dates(&self.state.db, found.series.id)
                .await
                .ok()?;
        numbering
            .posted_too_early(
                title,
                &numbers,
                episode,
                item.posted.unwrap_or_else(crate::services::datetime::today),
                &aired,
            )
            .then_some(episode)
    }

    /// Every check between "the title names this series exactly" and
    /// scoring. `Err` is the reason the release is not taken, as the
    /// decision log words it.
    async fn judge(&mut self, item: &RssItem, found: &MatchResult) -> Result<Accepted, String> {
        let db = &self.state.db;
        // Neither its relations nor the episodes before it are known, so
        // another season's release passes for its own. A feed item is judged
        // again at the next sync.
        if self.being_added.contains(&found.series.id) {
            return Err("Just added, and its metadata is not in yet".to_string());
        }
        // A film or one-episode entry, and a season, a run of episodes, or
        // a title that names no episode and that a series of the same name
        // can claim as well. Refused here, before the finished-entry pack
        // path below could take it (`[MiniMTBB] Little Witch Academia S1
        // (BD 1080p)` for the film).
        if found.resolution_mode == CLAIMED_BY_ANOTHER {
            return Err(
                "Could be a whole series, or another show or film of the same name".to_string(),
            );
        }
        // The same for a range no numbering of the series explains: with no
        // episodes resolved, a batch would pass for one that names no range.
        if found.resolution_mode == PAST_THE_END {
            return Err("Its episode range runs past the last episode of the season".to_string());
        }
        let meta = self
            .all_meta
            .iter()
            .find(|m| m.series.id == found.series.id);
        // A sequel announced under its show's name is named by every
        // release of the season before it. What has not aired has no
        // release.
        if let Some(out) = meta.and_then(|m| m.out_before_start)
            && (out == 0 || found.resolved_eps.iter().any(|ep| i64::from(*ep) > out))
        {
            return Err("Not aired yet, so this is another season or show".to_string());
        }
        // A remake that has begun can be the one meant, but not by a release
        // posted before it: a feed made from a search lists those as well.
        // With no day given (a push) it counts as posted today, and so does
        // one posted before this series began too: it is neither's.
        let began = found.series.season_year;
        let posted = item
            .posted
            .map(|day| day.year())
            .filter(|year| began.is_some_and(|began| *year >= began));
        if let Some(later) = meta
            .and_then(|m| m.franchise.as_ref())
            .and_then(|f| identify::later_namesake(f, &found.parsed.title, posted))
        {
            return Err(format!(
                "Could be {}, a later show of the same name",
                later.title
            ));
        }
        if let Some(other) = meta
            .and_then(|m| m.franchise.as_ref())
            .and_then(|f| identify::named_by_marks_alone(f, &found.parsed.title))
        {
            return Err(format!("Has the exact name of {other}"));
        }
        if let Some(episode) = self.numbered_ahead_of_air(item, found).await {
            return Err(format!(
                "Posted long before episode {episode} airs, so the number counts on from an earlier season"
            ));
        }
        if meta.is_some_and(|m| m.joins_a_pack_late(&found.parsed.title)) {
            return Err("Holds earlier seasons too, which the import can't tell apart".to_string());
        }
        if let Err(refusal) =
            GroupFilter::new(self.cfg, &found.series.only_groups).check(&item.title, &item.group)
        {
            return Err(refusal.reason(&item.group));
        }

        // Filed as something that is no episode of this series, whatever
        // its title says.
        let series = &found.series;
        if !indexers::filed_for_series(
            &item.categories,
            &indexers::search_categories(&series.format, series.is_adult),
        ) {
            return Err(format!(
                "Filed under categories that don't fit the series ({:?})",
                item.categories
            ));
        }

        // A special (`OVA 01`, `- SP1`) of a TV series is not one of its
        // episodes. The interactive picker is the way to grab one; the
        // import then files it under Specials. `is_special_for` is the
        // automatic search's rule: it also knows a pack of specials
        // (`OAD - 01 ~ 08`), which the file-name check reads as the show's
        // own name.
        if media::is_tv_format(&found.series.format)
            && (media::is_special_release(&item.title) || self.names_special(found))
        {
            return Err("Special release of a TV series".to_string());
        }
        if self
            .all_meta
            .iter()
            .find(|m| m.series.id == found.series.id)
            .is_some_and(|m| m.is_another_entrys_special(&found.parsed.title))
        {
            return Err(
                "Tagged season 0, a special of the show and no episode of this series".to_string(),
            );
        }

        let monitored_eps = if let Some(cached) = self.monitored_cache.get(&found.series.id) {
            cached.clone()
        } else {
            let values: HashSet<i32> =
                monitoring::get_grabbable_episode_numbers(db, found.series.id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
            self.monitored_cache.insert(found.series.id, values.clone());
            values
        };
        let actionable_eps: HashSet<i32> = found
            .resolved_eps
            .iter()
            .copied()
            .filter(|ep| monitored_eps.contains(ep))
            .collect();

        let (disk_files, unclear) = if let Some(cached) = self.disk_cache.get(&found.series.id) {
            cached
        } else {
            let files = library_root::held_files(
                db,
                self.cfg,
                found.series.id,
                &found.series.folder_name,
                i64::from(found.series.episodes.unwrap_or(0)),
            )
            .await
            .files;
            self.disk_cache
                .entry(found.series.id)
                .or_insert((files.present(), files.unclear_episodes()))
        };
        let qtags = if let Some(cached) = self.quality_tags_cache.get(&found.series.id) {
            cached
        } else {
            let tags = episode_tags::get_for_series(db, found.series.id)
                .await
                .unwrap_or_default();
            self.quality_tags_cache
                .entry(found.series.id)
                .or_insert(tags)
        };
        // Classified once per item. `classify_release` fetches the
        // description only for an ambiguous title, and caches it.
        let classification = source::classify_release(
            db,
            &item.title,
            Some(&item.resolution),
            Some(source::NyaaContext {
                info_hash: &item.info_hash,
                view_url: &item.link,
                is_batch: item.is_batch,
            }),
            Some(source::SeriesContext {
                status: &found.series.status,
                season_year: found.series.season_year,
                end_year: found.series.end_year,
            }),
        )
        .await;
        // BD only, as the automatic search applies it: a finished
        // series takes no release classified as anything but BluRay (an
        // unknown source passes).
        if self.bd_only
            && matches!(
                found.series.status.as_str(),
                "FINISHED" | "FINISHED_AIRING" | "CANCELLED"
            )
            && !source::passes_bd_only_filter(&classification)
        {
            return Err("Not a BluRay release, and finished series take BluRay only".to_string());
        }
        let classification = if disk_files.is_empty() {
            classification
        } else {
            source::ask_page_of_guessed_bluray(db, classification, &item.info_hash, &item.link)
                .await
        };
        // The release's Custom Format total, for the upgrade gate's
        // comparison with the file on disk. No size (a feed gives none)
        // and no SeaDex on either side: the file on disk has no hash to
        // look up, so a pick on one side only would tilt every comparison.
        let incoming_cf_score = crate::services::custom_formats::total_cf_score_for_release(
            &self.cfs,
            &classification,
            &item.title,
            &item.group,
            0,
            &item.info_hash,
            &HashSet::new(),
        );
        let gate = UpgradeGate {
            series_allows_upgrades: found.series.allow_upgrades,
            private_tracker_blocked: !found.series.allow_pt_upgrades
                && matches!(&item.source, RssSource::Indexer { id, .. } if self.private_trackers.contains(id)),
            policy: &self.policy,
            cfs: &self.cfs,
            now_secs: self.now_secs,
            incoming_title: &item.title,
            incoming_revision: media::parse_release_revision(&item.title),
            incoming_group: &item.group,
            incoming_cf_score,
            series_monitors_episodes: !monitored_eps.is_empty(),
            unclear,
        };
        let decision = evaluate_candidate(
            &found.series,
            item,
            &classification,
            disk_files,
            &actionable_eps,
            &found.resolved_eps,
            &gate,
            qtags,
        );
        if let Some(reason) = decision.reject_reason {
            return Err(reason);
        }

        // What is already downloading (the gate above judged disk files
        // only). The item queued at this revision or later, or another
        // queued release holding some of its episodes, keeps it out. A
        // lower revision queued is the `v1` downloading when its `v2`
        // posts: the `v2` would replace it at import, so the file rules
        // apply (`judge_queued_revision`).
        let incoming_version = media::parse_release_revision(&item.title).version;
        if let Some(queued) = self.history.queued(found, incoming_version) {
            return Err(if queued.revision > incoming_version {
                format!("A v{} of this episode is already queued", queued.revision)
            } else {
                "Logical episode is already queued".to_string()
            });
        }
        if self.history.overlaps(found) {
            return Err("A queued release already holds episodes of this one".to_string());
        }
        if !decision.is_upgrade
            && let Some(queued) = self.history.lower_revision(found, incoming_version)
        {
            judge_queued_revision(&self.policy, queued, &item.group)?;
        }

        // Last: it may have to read the release's link.
        if item.is_batch
            && let Some(meta) = meta
            && meta.named_by_a_shared_season(&found.parsed)
        {
            let named = found.parsed.title.for_series(&meta.anchors).episodes;
            if found.resolved_eps.is_empty()
                || pack_files::starts_before_the_part(&found.series, &named)
            {
                pack_files::check(&self.state.db, &found.series, item, &named)
                    .await
                    .map_err(|refusal| refusal.to_string())?;
            }
        }

        Ok(Accepted {
            new_episode_count: decision.new_episode_count,
            is_upgrade: decision.is_upgrade,
            classification,
        })
    }
}

/// The episodes a grab records on its row and tags as downloading, as the
/// searches record them: the ones its title `named`, or for a pack that names
/// no range every episode of the series (`grab_episode_list`). Recorded with
/// none, nothing shows the season downloading and a search fetches it again.
pub(crate) async fn recorded_episodes(
    db: &sqlx::SqlitePool,
    series: &series::Series,
    title: &str,
    named: &[i32],
    is_batch: bool,
) -> Vec<i32> {
    if !named.is_empty() || !is_batch {
        return named.to_vec();
    }
    grab_episode_list(
        title,
        &GrabSeries::of(db, series).await,
        GrabFor::Whole,
        true,
    )
}

/// [`recorded_episodes`] for a release a person picks on the Search page. The
/// sweep refuses a pack that may be less than its series, or reads its files
/// first. Here the title is all there is, so a pack that names no range is
/// for the whole series only where nothing says otherwise. One left with
/// none gets its episodes from the client's file list (`auto_expand`).
async fn picked_episodes(
    db: &sqlx::SqlitePool,
    found: &MatchResult,
    meta: &SeriesMeta,
    title: &str,
    is_batch: bool,
) -> Vec<i32> {
    let mut named: Vec<i32> = found.resolved_eps.iter().copied().collect();
    named.sort_unstable();
    if !named.is_empty() || !is_batch {
        return named;
    }
    let series = &found.series;
    let release = &found.parsed.title;
    let seasons = &release.seasons;
    // A range the series has no place for is not a range left out.
    let has_a_range = !release.for_series(&meta.anchors).episodes.is_empty();
    let is_a_part = release.volume_range
        || seasons
            .part
            .is_some_and(|part| seasons.part_is_volume || !meta.named_parts.contains(&part));
    if has_a_range || is_a_part || meta.named_by_a_shared_season(&found.parsed) {
        return Vec::new();
    }
    // `S01` of a show that AniList has as one entry over every season.
    let in_season = match seasons.numbers.iter().max() {
        Some(season) => cour_tags::last_in_season(&cour_tags::placements_of(series).await, *season),
        None => Some(i32::MAX),
    };
    let counted = local_metadata::aired_episode_counts(db)
        .await
        .ok()
        .and_then(|counts| counts.get(&series.id).copied());
    let total = i64::from(series.episodes.unwrap_or(0));
    let aired = local_metadata::aired_bound(&series.status, total, counted);
    let mut all = recorded_episodes(db, series, title, &named, is_batch).await;
    all.retain(|ep| in_season.is_some_and(|last| *ep <= last) && i64::from(*ep) <= aired);
    all
}

/// A pushed release (autobrr) that Ryokan takes.
pub struct PushedGrab {
    pub series: series::Series,
    /// Series-relative, in order. Empty for a pack that names no range.
    pub episodes: Vec<i32>,
    /// The title says it is a pack (`release_title::release_fields`).
    pub is_batch: bool,
    /// For the grab's tag rows.
    pub classification: ClassificationResult,
    pub group: String,
    /// The grabs that stood when the push was judged, for the receiver's
    /// look right before it sends (`GrabsSeen::taken_since`), as the
    /// sweep looks before each grab.
    pub(crate) grabs_seen: GrabsSeen,
}

/// Judge a release pushed to Ryokan the way the sweep judges a feed
/// item: the same matcher, then the same gates (`Gates::judge`), then
/// the Custom Format minimum. `url` is the push's download link, read only
/// when the files have to say what a pack holds (`pack_files`).
/// `indexer_id` is the push's indexer row, when it matched one, for the
/// private-tracker rule. `Err` is the reason the push is not taken.
pub async fn judge_push(
    state: &AppState,
    cfg: &config::Config,
    title: &str,
    info_hash: &str,
    url: &str,
    indexer_id: Option<i64>,
) -> Result<PushedGrab, String> {
    const NO_SERIES: &str = "no tracked series matched the release title";
    if auto_search::names_a_non_video_file(title) {
        return Err(NOT_A_VIDEO.to_string());
    }
    let being_added = library_add::takes_no_release_yet(&state.db).await;
    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    if tracked.is_empty() {
        return Err(NO_SERIES.to_string());
    }
    let mut gates = Gates::load(state, cfg, &tracked, being_added).await;
    let mut item = title_item(title);
    item.info_hash = info_hash.to_string();
    item.torrent = url.to_string();
    if let Some(id) = indexer_id {
        let indexers = state.indexers.read().await.clone();
        let kind = indexers.iter().find(|i| i.id() == id).map(|i| i.kind());
        item.source = RssSource::Indexer {
            id,
            name: String::new(),
            kind: kind.unwrap_or_default().to_string(),
        };
    }
    let found = match identified_series_match(&item, &gates.all_meta) {
        SeriesMatch::Found(found) => found,
        SeriesMatch::LooksLike { rival, .. } => {
            return Err(format!(
                "Looks like {} ({}: {})",
                rival.title,
                rival.tier.as_str(),
                rival.reason
            ));
        }
        SeriesMatch::Tied { reason, .. } => return Err(reason),
        SeriesMatch::None => return Err(NO_SERIES.to_string()),
    };
    item.is_batch = gates.is_pack(&item, &found);
    // As for a feed item: an automatic grab takes a release only when
    // its title names the series, not when it merely shares words.
    if found.alias_score < 1.0 {
        return Err("Title does not name the series exactly".to_string());
    }
    let _ = monitoring_service::ensure_series_monitoring_rows(&state.db, &found.series).await;
    let accepted = gates.judge(&item, &found).await?;

    // The Custom Format minimum, with the SeaDex picks a SeaDex Custom
    // Format reads. Looked up only when a minimum is set.
    if cfg.custom_format_minimum_score > i32::MIN {
        let (seadex_needs_lookup, _) = auto_search::seadex_gates(cfg, &gates.cfs);
        let seadex_hashes = auto_search::seadex_hashes_for_rss(
            &state.db,
            seadex_needs_lookup,
            &[found.series.anilist_id],
        )
        .await;
        let no_hashes = HashSet::new();
        let cf_score = crate::services::custom_formats::total_cf_score_for_release(
            &gates.cfs,
            &accepted.classification,
            &item.title,
            &item.group,
            0,
            &item.info_hash,
            seadex_hashes
                .get(&found.series.anilist_id)
                .unwrap_or(&no_hashes),
        );
        if cf_score < cfg.custom_format_minimum_score {
            return Err(format!(
                "Custom Format score {} is under the minimum of {}",
                cf_score, cfg.custom_format_minimum_score
            ));
        }
    }

    let mut episodes: Vec<i32> = found.resolved_eps.iter().copied().collect();
    episodes.sort_unstable();
    Ok(PushedGrab {
        series: found.series,
        episodes,
        is_batch: item.is_batch,
        classification: accepted.classification,
        group: item.group,
        grabs_seen: gates.grabs_seen,
    })
}

async fn load_canonical_history(
    db: &sqlx::SqlitePool,
    client: Option<&dyn crate::services::download_client::DownloadClient>,
    all_meta: &[SeriesMeta],
) -> CanonicalHistory {
    let mut history = CanonicalHistory::default();

    // Every grab still in flight, whichever path made it. Not a
    // flagged misgrab: it is waiting for the user, not for an import.
    let pending = crate::models::grabbed_torrents::get_all_pending(db)
        .await
        .unwrap_or_default();
    let ids: Vec<i64> = pending.iter().map(|grab| grab.id).collect();
    let mut routes = crate::models::grabbed_torrents::get_series_routes_for_grabs(db, &ids)
        .await
        .unwrap_or_default();
    for grab in &pending {
        history.insert_grab(grab, all_meta);
        // What a pack holds for another library series than the one it
        // was grabbed for (auto-expand's routes) is downloading for that
        // series too, under its own numbering.
        for route in routes.remove(&grab.id).unwrap_or_default() {
            if route.series_id != grab.series_id {
                history.insert_route(&route, &grab.torrent_name);
            }
        }
    }

    // What the client holds beyond that. A torrent some grab accounts
    // for is left to the grab: pending, it is in above; imported,
    // failed or removed, Ryokan knows what became of it, and the seeding
    // copy of an imported file must not keep that file's upgrade out.
    // One no grab knows (added by hand to Ryokan's category) is taken
    // to be downloading.
    if let Some(client) = client
        && let Ok(torrents) = client.list_scoped().await
    {
        let grabs = rss::grab_identities(db).await.unwrap_or_default();
        for torrent in torrents {
            if !grabs.accounts_for(&torrent.hash, &torrent.name) {
                history.insert_title(&torrent.name, all_meta);
            }
        }
    }

    history
}

/// The library series a release title names, by the sweep's matcher
/// (`identified_series_match`), and the episodes a grab of it records
/// (`picked_episodes`). `None` when no series clears it or the winner's
/// franchise gives the release to an entry the library doesn't track. For
/// the Search page's grab.
pub async fn match_library_title(
    db: &sqlx::SqlitePool,
    title: &str,
    is_batch: bool,
) -> Option<(series::Series, Vec<i32>)> {
    let all_series = series::get_all(db).await.ok()?;
    if all_series.is_empty() {
        return None;
    }
    let all_meta = series_metas(db, &all_series).await;
    // `source` is unused by the matcher.
    let fields = release_title::release_fields(title);
    let pseudo = RssItem {
        usenet: None,
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: fields.group,
        resolution: fields.resolution,
        is_batch,
        categories: Vec::new(),
        posted: None,
        source: RssSource::Nyaa,
    };
    let found = identified_series_match(&pseudo, &all_meta).found()?;
    let meta = all_meta.iter().find(|m| m.series.id == found.series.id)?;
    let eps = picked_episodes(db, &found, meta, title, is_batch).await;
    Some((found.series, eps))
}

/// The library series a title names outright, and the series' own episodes
/// it is of. The title can be a release's or no more than the show's name.
pub async fn series_named_by(
    db: &sqlx::SqlitePool,
    title: &str,
) -> Result<Option<(series::Series, Vec<i32>)>, sqlx::Error> {
    let all_meta = series_metas(db, &series::get_all(db).await?).await;
    let mut item = title_item(title);
    // As it reads, else as all of the show.
    for is_batch in [item.is_batch, true] {
        item.is_batch = is_batch;
        let found = identified_series_match(&item, &all_meta).found();
        if let Some(found) = found.filter(|found| found.alias_score >= 1.0) {
            let mut episodes: Vec<i32> = found.resolved_eps.into_iter().collect();
            episodes.sort_unstable();
            return Ok(Some((found.series, episodes)));
        }
    }
    Ok(None)
}

/// A release the history holds for a logical item: its revision and
/// group, so a later revision of the same item can be judged against
/// the one already queued.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryRelease {
    pub revision: u32,
    pub group: String,
}

/// One release in flight for a series and what it delivers.
#[derive(Debug)]
struct HistoryEntry {
    /// The series' own episodes. Empty for a pack that names no range,
    /// which holds its whole series.
    episodes: HashSet<i32>,
    release: HistoryRelease,
}

/// What is downloading or waiting to be imported, by library series: the
/// grabs still pending (`load_canonical_history`), what the client holds
/// that no grab accounts for, and what this sweep has sent. The revision
/// lives on the entry, so a `v2` is not swallowed as "already queued" by
/// its `v1` (`queued`) while the `v1` is still there to judge the `v2`
/// against (`lower_revision`, the queue check).
///
/// Built from live state, never `rss_seen`: a failed, removed or
/// misgrabbed grab must not keep its episode out, and a file on disk is
/// the file gate's to judge (`episode_is_upgradeable`).
#[derive(Debug, Default)]
struct CanonicalHistory {
    /// By library series id, never by name: a show and its remake, or two
    /// cours of one season, share a name and count alike, and an episode
    /// of the one is none of the other's.
    items: HashMap<i64, Vec<HistoryEntry>>,
}

impl CanonicalHistory {
    fn insert(&mut self, found: &MatchResult, title: &str) {
        self.push(found.series.id, found.resolved_eps.clone(), title);
    }

    fn push(&mut self, series_id: i64, episodes: HashSet<i32>, title: &str) {
        self.items.entry(series_id).or_default().push(HistoryEntry {
            episodes,
            release: HistoryRelease {
                revision: media::parse_release_revision(title).version,
                group: release_title::release_fields(title).group,
            },
        });
    }

    /// A title from the client's queue, matched against the library the
    /// way the sweep matches a feed item.
    fn insert_title(&mut self, title: &str, all_meta: &[SeriesMeta]) {
        if let Some(found) = identified_series_match(&title_item(title), all_meta).found() {
            self.insert(&found, title);
        }
    }

    /// A grab still pending: its own series and episode list, which say
    /// more than its title does (a pick of three files from a pack, a
    /// release grabbed by hand under a name the matcher would not take).
    /// A grab with no list (its client has not answered yet), and a pack
    /// recorded with all its title can mean, is read from its title, and
    /// holds its whole series when that names no episode: a later revision
    /// of a pack that names no range is then the same item.
    fn insert_grab(
        &mut self,
        grab: &crate::models::grabbed_torrents::GrabbedTorrent,
        all_meta: &[SeriesMeta],
    ) {
        let mut resolved: HashSet<i32> = grab.episode_numbers.iter().copied().collect();
        let whole = || {
            all_meta
                .iter()
                .find(|meta| grab.is_batch && meta.series.id == grab.series_id)
                .map(|meta| {
                    grab_episode_list(&grab.torrent_name, &meta.grab_series, GrabFor::Whole, true)
                })
                .is_some_and(|all| !all.is_empty() && all.iter().all(|ep| resolved.contains(ep)))
        };
        if (resolved.is_empty() || whole())
            && let Some(found) =
                identified_series_match(&title_item(&grab.torrent_name), all_meta).found()
            && found.series.id == grab.series_id
        {
            resolved = found.resolved_eps;
        }
        self.push(grab.series_id, resolved, &grab.torrent_name);
    }

    /// The files of a pending pack that go to another library series
    /// (`grabbed_torrent_series`, written by auto-expand once the client
    /// lists the pack's files): that series' own episodes, numbered as
    /// it numbers them. The grab's row names only the series the pack
    /// was grabbed for, so without this a routed episode reads as not
    /// downloading. A route that lists no episode holds its whole series.
    fn insert_route(
        &mut self,
        route: &crate::models::grabbed_torrents::GrabSeriesRoute,
        title: &str,
    ) {
        let episodes = route.episode_numbers.iter().copied().collect();
        self.push(route.series_id, episodes, title);
    }

    /// The entries that deliver exactly what `found` does.
    fn same_item(&self, found: &MatchResult) -> Vec<&HistoryEntry> {
        self.items
            .get(&found.series.id)
            .into_iter()
            .flatten()
            .filter(|held| held.episodes == found.resolved_eps)
            .collect()
    }

    /// The highest revision of the item at or above `revision` that is
    /// queued, if any. A `v1` posting after its `v2` was queued is that.
    fn queued(&self, found: &MatchResult, revision: u32) -> Option<&HistoryRelease> {
        self.same_item(found)
            .into_iter()
            .map(|held| &held.release)
            .filter(|r| r.revision >= revision)
            .max_by_key(|r| r.revision)
    }

    /// True when this revision of the item, or a later one, is queued.
    #[cfg(test)]
    fn contains(&self, found: &MatchResult, revision: u32) -> bool {
        self.queued(found, revision).is_some()
    }

    /// The highest revision of the item below `revision` that is
    /// queued, if any: what a `v2` would replace before the `v1`
    /// reaches the disk.
    fn lower_revision(&self, found: &MatchResult, revision: u32) -> Option<&HistoryRelease> {
        self.same_item(found)
            .into_iter()
            .map(|held| &held.release)
            .filter(|r| r.revision < revision)
            .max_by_key(|r| r.revision)
    }

    /// Whether a queued release that is another item holds some of
    /// `found`'s episodes: a single while the file holding it and its
    /// neighbor downloads, or the other way round, or an episode while
    /// its pack does (`- 20`, `- 21` and `- 20-21` are two downloads, not
    /// three). A pack that names no range holds every episode of its series.
    fn overlaps(&self, found: &MatchResult) -> bool {
        let episodes = &found.resolved_eps;
        self.items
            .get(&found.series.id)
            .into_iter()
            .flatten()
            .any(|held| {
                held.episodes != *episodes
                    && (episodes.is_empty()
                        || held.episodes.is_empty()
                        || !held.episodes.is_disjoint(episodes))
            })
    }
}

/// A title as a feed item, for the matcher only: a queued torrent's
/// name or a grab's title.
fn title_item(title: &str) -> RssItem {
    let fields = release_title::release_fields(title);
    RssItem {
        usenet: None,
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: fields.group,
        resolution: fields.resolution,
        is_batch: fields.is_batch,
        categories: Vec::new(),
        posted: None,
        source: RssSource::Nyaa,
    }
}

/// Sonarr's queue check for a revision: what a release has to satisfy
/// to be grabbed while a lower revision of the same item is still
/// downloading, or grabbed and not yet on disk. The file gate
/// (`episode_is_upgradeable`) never sees that release, so the same two
/// rules it applies to a file apply here: the proper policy has to
/// allow revision upgrades, and the release has to come from the
/// queued one's group. `Err` carries the decision-log reason.
fn judge_queued_revision(
    policy: &source::UpgradePolicy,
    queued: &HistoryRelease,
    incoming_group: &str,
) -> Result<(), String> {
    let held = format!(
        "A v{} of this episode is already queued or grabbed",
        queued.revision
    );
    if policy.propers != source::ProperPolicy::PreferAndUpgrade {
        return Err(format!("{held}; revision upgrades are disabled"));
    }
    let queued_group = queued.group.trim();
    let incoming_group = incoming_group.trim();
    if queued_group.is_empty() || incoming_group.is_empty() {
        return Err(format!(
            "{held}; the release group is unknown, and a revision has to come from the group that made it"
        ));
    }
    if !queued_group.eq_ignore_ascii_case(incoming_group) {
        return Err(format!(
            "{held} from {queued_group}; a revision has to come from the same group"
        ));
    }
    Ok(())
}

fn compare_candidates(a: &PendingCandidate, b: &PendingCandidate) -> Ordering {
    // A `v2` and its `v1` share a bucket; at equal score the later
    // revision wins, so one feed window listing both grabs one.
    let revision = |c: &PendingCandidate| media::parse_release_revision(&c.item.title).version;
    a.score
        .cmp(&b.score)
        .then_with(|| revision(a).cmp(&revision(b)))
        .then_with(|| (!a.item.is_batch).cmp(&(!b.item.is_batch)))
        .then_with(|| resolution_rank(&a.item.resolution).cmp(&resolution_rank(&b.item.resolution)))
        .then_with(|| a.item.group.cmp(&b.item.group))
        .then_with(|| a.item.title.cmp(&b.item.title))
}

/// The within-sweep bucket: every release of the same logical item
/// competes for one grab, a `v1` and its `v2` included. The revision is
/// deliberately not in the key: it lives on `CanonicalHistory`, where it
/// keeps a later `v2` from being swallowed as "already queued".
fn logical_bucket_key(cand: &PendingCandidate) -> String {
    logical_episode_key(&cand.found)
}

/// The logical item a release delivers: the series and the episode set. A
/// pack and a single file holding the same episodes are one item, so a
/// sweep never grabs both. A pack that names no range is its series' own
/// item, never one bucket shared by every such pack.
fn logical_episode_key(found: &MatchResult) -> String {
    let episodes = if found.resolved_eps.is_empty() {
        "all".to_string()
    } else {
        format_episode_set(&found.resolved_eps)
    };
    format!("series:{}|{episodes}", found.series.id)
}

/// The series' SeaDex picks for scoring one item: `hashes` feed the
/// SeaDex Custom Format spec, and `boost_enabled` (the second half of
/// `auto_search::seadex_gates`) adds the built-in SeaDex bonus when no
/// such CF owns that number.
struct SeaDexScoring<'a> {
    hashes: &'a HashSet<String>,
    boost_enabled: bool,
}

#[allow(clippy::too_many_arguments)]
async fn score_candidate(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    item: &RssItem,
    found: &series::Series,
    parsed_eps: &HashSet<i32>,
    alias_score: f32,
    parse_mode: &str,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    seadex: SeaDexScoring<'_>,
) -> (i32, i32) {
    let preferred_source = Source::from_str(&cfg.preferred_source);
    let preferred_resolution = Resolution::from_str(&cfg.preferred_resolution);
    // Scoring uses the coarse Source rank: the BluRay sub-tier is dropped.
    let (cutoff_source, _, _) = source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = Resolution::from_str(&cfg.cutoff_resolution);
    let finished_mode = quality::FinishedSeriesMode::from_str(&cfg.finished_series_quality);

    let classification = source::classify_release(
        db,
        &item.title,
        Some(&item.resolution),
        Some(source::NyaaContext {
            info_hash: &item.info_hash,
            view_url: &item.link,
            is_batch: item.is_batch,
        }),
        Some(source::SeriesContext {
            status: &found.status,
            season_year: found.season_year,
            end_year: found.end_year,
        }),
    )
    .await;
    let mut score = source::score_classification(
        &classification,
        preferred_source,
        preferred_resolution,
        cutoff_source,
        cutoff_resolution,
    );

    score += quality::preferred_group_bonus(
        &item.group,
        &quality::parse_group_list(&cfg.preferred_groups),
    );
    score += (alias_score * 50.0) as i32;

    if !item.is_batch {
        score += 25;
    } else if is_finished_status(&found.status)
        || finished_mode != quality::FinishedSeriesMode::SameAsAiring
    {
        score += 5;
    } else {
        score -= 15;
    }

    if item.resolution == cfg.preferred_resolution {
        score += 20;
    }
    if parsed_eps.is_empty() {
        score -= 60;
    } else {
        score += 15;
    }

    match parse_mode {
        "season_episode" | "season_dash_episode" | "season_episode_range" => score += 25,
        "absolute" | "absolute_dash" | "after_name" => score += 15,
        "range" => score += 10,
        _ => score -= 10,
    }
    // Release revision: same bonus the Nyaa scorer gives a `v2` /
    // PROPER / REPACK, off under the `do_not_prefer` proper policy.
    if source::ProperPolicy::from_str(&cfg.proper_policy).prefers_revisions()
        && let Some((delta, _)) =
            scoring::revision_bonus(media::parse_release_revision(&item.title))
    {
        score += delta;
    }
    // Audio preference, as in the searches.
    score += scoring::audio_preference_delta(&item.title, cfg.prefer_subs).unwrap_or(0);

    // Custom Formats, as in the searches. The sum saturates, so a
    // 10k-magnitude TRaSH score can't wrap. A feed gives no size, so a
    // Size spec never matches here.
    let cf_score = crate::services::custom_formats::total_cf_score_for_release(
        cfs,
        &classification,
        &item.title,
        &item.group,
        0,
        &item.info_hash,
        seadex.hashes,
    );
    score = score.saturating_add(cf_score);
    // The searches' SeaDex bonus (`apply_cf_seadex_overlay`), so a
    // curated pick wins its episode's bucket here as it wins a search.
    if seadex.boost_enabled
        && !item.info_hash.is_empty()
        && seadex.hashes.contains(&item.info_hash.to_ascii_lowercase())
    {
        score = score.saturating_add(crate::services::seadex::SEADEX_SCORE_BOOST);
    }

    (score, cf_score)
}

fn resolution_rank(value: &str) -> i32 {
    match value.trim() {
        "2160" => 2160,
        "1080" => 1080,
        "720" => 720,
        "480" => 480,
        _ => 0,
    }
}

/// Everything the on-disk upgrade gate needs beyond the item's
/// classification: the user's policy, the compiled Custom Formats
/// (to score the file on disk), and the release's own revision, group
/// and CF total. No SeaDex hashes: both sides are scored without them
/// (`incoming_cf_score` included), as the upgrade sweep scores them.
pub(crate) struct UpgradeGate<'a> {
    /// The series' Upgrades switch. Off, RSS takes only missing
    /// episodes, as the daily upgrade sweep and the series search do.
    pub series_allows_upgrades: bool,
    /// The item is from an indexer marked as a private tracker and the
    /// series does not take upgrades from those
    /// (`series.allow_pt_upgrades`). A missing episode is still taken:
    /// only replacing a file is an upgrade.
    pub private_tracker_blocked: bool,
    pub policy: &'a source::UpgradePolicy,
    pub cfs: &'a [crate::services::custom_formats::CompiledCustomFormat],
    /// Unix seconds "now", for the file-age window.
    pub now_secs: i64,
    pub incoming_title: &'a str,
    pub incoming_revision: media::ReleaseRevision,
    pub incoming_group: &'a str,
    pub incoming_cf_score: i32,
    /// The series has a monitored episode. A pack that names no range
    /// is taken for a finished series with an empty folder only then:
    /// nothing monitored is nothing wanted.
    pub series_monitors_episodes: bool,
    /// The episodes only a file of an unclear season holds
    /// (`own_season::SeriesFiles::unclear_episodes`).
    pub unclear: &'a HashSet<i32>,
}

/// Whether a candidate is taken, judged against the files on disk.
/// `parsed_eps` is the monitored part of `covered_eps`. Pure: the caller
/// does every lookup.
#[allow(clippy::too_many_arguments)]
fn evaluate_candidate(
    found: &series::Series,
    item: &RssItem,
    incoming: &ClassificationResult,
    disk_files: &[media::EpisodeFile],
    parsed_eps: &HashSet<i32>,
    covered_eps: &HashSet<i32>,
    gate: &UpgradeGate<'_>,
    quality_tags: &HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
) -> CandidateDecision {
    let existing_ep_numbers: HashSet<i32> = disk_files.iter().flat_map(|f| f.episodes()).collect();
    // The import replaces every on-disk episode the release holds,
    // monitored or not (`future` monitoring leaves every on-disk episode
    // out of `parsed_eps`), so the overwrite rules read `covered_eps`.
    let not_upgradeable = covered_eps
        .iter()
        .filter(|ep| {
            existing_ep_numbers.contains(ep)
                && episode_is_upgradeable(ep, covered_eps, disk_files, incoming, gate, quality_tags)
                    .is_err()
        })
        .count() as i32;

    if item.is_batch {
        if !parsed_eps.is_empty() {
            // Every covered episode must be missing or a real upgrade:
            // the import takes every file of the pack, so one sidegrade
            // or downgrade would replace a file on disk.
            let new_count = parsed_eps
                .iter()
                .filter(|ep| !existing_ep_numbers.contains(ep))
                .count() as i32;
            let upgrade_count = parsed_eps
                .iter()
                .filter(|ep| {
                    existing_ep_numbers.contains(ep)
                        && episode_is_upgradeable(
                            ep,
                            parsed_eps,
                            disk_files,
                            incoming,
                            gate,
                            quality_tags,
                        )
                        .is_ok()
                })
                .count() as i32;
            let actionable = new_count + upgrade_count;

            if actionable == 0 {
                return CandidateDecision {
                    reject_reason: Some(
                        "Batch episodes are already on disk at or above cutoff".to_string(),
                    ),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            if not_upgradeable > 0 {
                let covered = covered_eps.len() as i32;
                return CandidateDecision {
                    reject_reason: Some(format!(
                        "Batch would overwrite {} non-upgradeable episode(s) on disk (pack covers {} total, only {} are missing-or-upgradeable). Manual search bypasses this gate if you explicitly want to replace those episodes.",
                        not_upgradeable,
                        covered,
                        covered - not_upgradeable
                    )),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            return CandidateDecision {
                reject_reason: None,
                new_episode_count: actionable,
                is_upgrade: upgrade_count > 0 && new_count == 0,
            };
        }

        // The pack's range is known and none of it is monitored (a
        // series set to None included). Only a pack that names no range
        // goes on to the finished-series path below.
        if !covered_eps.is_empty() {
            return CandidateDecision {
                reject_reason: Some(
                    "Batch release does not include monitored episodes".to_string(),
                ),
                new_episode_count: 0,
                is_upgrade: false,
            };
        }

        if is_finished_status(&found.status) {
            if !gate.series_monitors_episodes {
                return CandidateDecision {
                    reject_reason: Some("Series has no monitored episodes".to_string()),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            // A finished series' pack with no range is taken only with
            // nothing on disk: with its range unknown, no per-episode
            // upgrade check is possible before the import overwrites.
            if !existing_ep_numbers.is_empty() {
                return CandidateDecision {
                    reject_reason: Some(format!(
                        "Finished-series batch rejected: series has {} episode(s) on disk and the pack's episode range is unknown — can't verify whether the batch would overwrite them with worse quality. Manual search bypasses this gate if you explicitly want to replace those episodes.",
                        existing_ep_numbers.len()
                    )),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            return CandidateDecision {
                reject_reason: None,
                new_episode_count: 0,
                is_upgrade: false,
            };
        }

        return CandidateDecision {
            reject_reason: Some("Batch release does not include monitored episodes".to_string()),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }

    if parsed_eps.is_empty() {
        return CandidateDecision {
            reject_reason: Some("Resolved episode is not monitored".to_string()),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }

    let new_count = parsed_eps
        .iter()
        .filter(|ep| !existing_ep_numbers.contains(ep))
        .count() as i32;
    let mut upgrade_count: i32 = 0;
    let mut first_rejection: Option<source::UpgradeRejection> = None;
    let mut on_disk: Vec<i32> = parsed_eps
        .iter()
        .copied()
        .filter(|ep| existing_ep_numbers.contains(ep))
        .collect();
    on_disk.sort_unstable();
    for ep in &on_disk {
        match episode_is_upgradeable(ep, parsed_eps, disk_files, incoming, gate, quality_tags) {
            Ok(_) => upgrade_count += 1,
            Err(rejection) => {
                first_rejection.get_or_insert(rejection);
            }
        }
    }
    let actionable = new_count + upgrade_count;

    if actionable == 0 {
        // The gate's own words for the lowest episode it refused (a
        // `v2` from another group, a file at the cutoff, a span the
        // release does not cover).
        let reason = match first_rejection {
            Some(rejection) => format!("Episode is already on disk: {rejection}"),
            None => "Episode is already on disk at or above cutoff".to_string(),
        };
        return CandidateDecision {
            reject_reason: Some(reason),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }
    // One file holding several episodes (`- 05-06 (...).mkv`) replaces
    // every on-disk episode it covers, so each must be missing or an
    // upgrade, as for a batch.
    if covered_eps.len() > 1 && not_upgradeable > 0 {
        return CandidateDecision {
            reject_reason: Some(format!(
                "Multi-episode release would overwrite {not_upgradeable} non-upgradeable episode(s) on disk (it covers {}, only {} are missing-or-upgradeable). Manual search bypasses this gate if you explicitly want to replace those episodes.",
                covered_eps.len(),
                covered_eps.len() as i32 - not_upgradeable
            )),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }

    CandidateDecision {
        reject_reason: None,
        new_episode_count: actionable,
        is_upgrade: upgrade_count > 0 && new_count == 0,
    }
}

/// Whether the release would upgrade the file on disk for `ep`. `Err`
/// carries the gate's reason (`source::judge_upgrade`), `Ok` the kind of
/// upgrade.
///
/// The existing side is rebuilt from the tag row: classification,
/// revision and group from its release title, its Custom Format total,
/// and its age from the file's mtime. A file with no tag row has no known
/// group, so a revision can never replace it (Sonarr's "existing release
/// group is unknown"), and no score to beat, while quality upgrades still
/// can.
fn episode_is_upgradeable(
    ep: &i32,
    parsed_eps: &HashSet<i32>,
    disk_files: &[media::EpisodeFile],
    incoming: &ClassificationResult,
    gate: &UpgradeGate<'_>,
    quality_tags: &HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    let Some(existing) = disk_files.iter().find(|f| f.holds(*ep)) else {
        // Not on disk: callers never ask. The conservative answer.
        return Err(source::UpgradeRejection::ExistingUnclassified);
    };
    if gate.unclear.contains(ep) {
        return Err(own_season::SeriesFiles::refusal(existing));
    }
    if !gate.series_allows_upgrades {
        return Err(source::UpgradeRejection::SeriesUpgradesOff);
    }
    if gate.private_tracker_blocked {
        return Err(source::UpgradeRejection::PrivateTracker);
    }
    // A multi-episode file is only replaced by a release that covers
    // every episode it holds; the import would otherwise retire the file
    // and lose the rest (Sonarr's "same episodes" rule).
    if existing.is_multi_episode() && !existing.episodes().all(|e| parsed_eps.contains(&e)) {
        return Err(source::UpgradeRejection::SpanNotCovered);
    }
    let tag = quality_tags.get(ep);
    if tag.is_some_and(|t| t.manual_override) {
        return Err(source::UpgradeRejection::Pinned);
    }
    let existing_classification = auto_search::resolve_existing_classification(existing, tag);
    // A file with no tag row has no release title: no group (so no
    // revision) and no score, since the renamed library file is not a
    // release title. Nor has a file Ryokan never grabbed a score: its
    // stored title is its file name. The group is read from the title as the
    // incoming one is, not from the row's group column, which older rows
    // filled with another reader's value.
    let (release_title, release_group, scorable) = match tag {
        Some(t) if !t.release_title.is_empty() => (
            t.release_title.as_str(),
            release_title::release_fields(&t.release_title).group,
            t.grabbed_release,
        ),
        _ => (existing.filename.as_str(), String::new(), false),
    };
    let release_group = release_group.as_str();
    // Size 0 on both sides: RssItem carries no size, so a Size spec
    // matching only the file on disk would tilt the comparison.
    let existing_cf_score = scorable.then(|| {
        crate::services::custom_formats::total_cf_score_for_release(
            gate.cfs,
            &existing_classification,
            release_title,
            release_group,
            0,
            "",
            &HashSet::new(),
        )
    });
    let existing_file = source::ExistingFile {
        classification: &existing_classification,
        release_title: if scorable { release_title } else { "" },
        revision: media::parse_release_revision(release_title),
        release_group,
        cf_score: existing_cf_score,
        age_days: existing
            .modified_secs
            .map(|m| (gate.now_secs - m).max(0) / 86_400),
        picked_by_ryokan: tag.is_some_and(|t| t.picked_by_ryokan),
        fell_short: tag.map_or(&[], |t| &t.fell_short),
    };
    let candidate = source::UpgradeCandidate {
        classification: incoming,
        title: gate.incoming_title,
        revision: gate.incoming_revision,
        release_group: gate.incoming_group,
        cf_score: gate.incoming_cf_score,
    };
    source::judge_upgrade(gate.policy, &existing_file, &candidate, true)
}

fn is_finished_status(status: &str) -> bool {
    matches!(status, "FINISHED" | "FINISHED_AIRING")
}

/// Tie-break between equal match scores: exact alias, the item's own
/// season (for a pack of several, [`InPack`]), episodes within the series'
/// known count, then a series with something out. [`settle_tie`] has the
/// rows this leaves equal.
type MatchTie = (bool, u8, bool, bool);

/// What a series is to a pack of several seasons, the best match last.
/// The import places the files of the first season it holds and leaves
/// the others'. For a later season it finds two files for one episode,
/// and fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum InPack {
    /// A film or other one-episode entry, which comes beside the seasons.
    Beside,
    /// Not its first season.
    Later,
    /// A show nothing gives a season for: more likely the first than one
    /// that something calls a later one.
    Unplaced,
    First,
}

/// An entry held against a pack of several seasons: a library row
/// (`SeriesMeta::place_in_pack`), or the answer to an AniList search,
/// which may have no row yet (`library_link`).
pub(crate) struct PackEntry<'a> {
    pub format: &'a str,
    pub episodes: Option<i32>,
    /// The season its own names give.
    pub named: Option<i32>,
    pub franchise: Option<&'a identify::Franchise>,
    pub numbering: numbering::Numbering,
    pub anchors: &'a release_title::SeriesAnchors,
}

impl PackEntry<'_> {
    /// Whether `title` is a pack of several seasons that holds nothing of
    /// the entry.
    pub(crate) fn left_out_of(&self, title: &release_title::ParsedTitle) -> bool {
        first_season_of_pack(title).is_some_and(|first| self.place(first, title).is_none())
    }

    /// What the entry is to a pack of several seasons whose first is
    /// `first`; `None` when the pack holds nothing of it.
    ///
    /// Its own names give its season, else the franchise data does: a
    /// later season named by its arc (`Shingeki no Kyojin: The Final
    /// Season`, TVDB's 4) is no first season, and Naruto Shippuden is in
    /// `Seasons 8-21`. An OVA of several episodes that is no season of its
    /// own is refused, though the pack may hold it: the import reads the
    /// first season's `S01E01` as its episode 1 (One Punch Man's six), or
    /// finds two files for it and fails.
    fn place(&self, first: i32, title: &release_title::ParsedTitle) -> Option<InPack> {
        // The search gate's rule, for an entry of `season` (0 when nothing
        // gives one, read as the first).
        let allowed = |season: i32| self.numbering.season_allowed(title, season, self.anchors);
        let format = self.format.trim().to_ascii_uppercase();
        let is_side_format = matches!(format.as_str(), "OVA" | "SPECIAL");
        if media::EntryShape::of(&format, self.episodes).is_single() {
            return allowed(self.named.unwrap_or(0)).then_some(InPack::Beside);
        }
        let seasons = match (self.named, self.franchise) {
            (Some(own), _) if !is_side_format => vec![own],
            (_, Some(franchise)) => franchise.target().seasons_in_a_pack(),
            (_, None) => Vec::new(),
        };
        if is_side_format && seasons.is_empty() {
            return None;
        }
        let holds = seasons.iter().any(|s| title.seasons.numbers.contains(s));
        if !holds && !allowed(seasons.first().copied().unwrap_or(0)) {
            return None;
        }
        Some(if seasons.is_empty() {
            InPack::Unplaced
        } else if seasons.contains(&first) && !is_side_format {
            InPack::First
        } else {
            InPack::Later
        })
    }
}

/// The first season a pack of several names (`Seasons 1-2`), season 0
/// aside. `None` for a title that names one season or none.
fn first_season_of_pack(title: &release_title::ParsedTitle) -> Option<i32> {
    let seasons = || title.seasons.numbers.iter().copied().filter(|&n| n > 0);
    seasons().min().filter(|_| seasons().count() > 1)
}

#[cfg(test)]
fn best_series_match(item: &RssItem, all_meta: &[SeriesMeta]) -> Option<MatchResult> {
    best_series_match_among(item, all_meta, |_| true)
}

/// The best match among the rows `may_match` admits, the oldest row of a tie.
fn best_series_match_among(
    item: &RssItem,
    all_meta: &[SeriesMeta],
    may_match: impl Fn(&SeriesMeta) -> bool,
) -> Option<MatchResult> {
    let best = best_series_matches_among(item, all_meta, may_match);
    best.into_iter().next().map(|(_, result)| result)
}

/// The rows `may_match` admits that match best, all of them alike, the
/// oldest first.
fn best_series_matches_among<'a>(
    item: &RssItem,
    all_meta: &'a [SeriesMeta],
    may_match: impl Fn(&SeriesMeta) -> bool,
) -> Vec<(&'a SeriesMeta, MatchResult)> {
    let parsed = parse_release(item);
    let item_tokens = auto_search::token_set(&parsed.normalized_title);
    let item_core_tokens = auto_search::token_set(&parsed.core_title);
    let item_view = ItemView {
        normalized: &parsed.normalized_title,
        words: &parsed.normalized_words,
        tokens: &item_tokens,
        core: &parsed.core_title,
        core_tokens: &item_core_tokens,
        collapsed: &parsed.collapsed_title,
        collapsed_core: &parsed.collapsed_core_title,
    };

    let mut best: Option<(f32, MatchTie)> = None;
    let mut matches = Vec::new();
    for meta in all_meta.iter().filter(|meta| may_match(meta)) {
        let Some((score, tie, result)) = match_against(&parsed, &item_view, meta, all_meta) else {
            continue;
        };
        let rank = best.map_or(Ordering::Greater, |(best_score, best_tie)| {
            if (score - best_score).abs() > f32::EPSILON {
                score.total_cmp(&best_score)
            } else {
                tie.cmp(&best_tie)
            }
        });
        if rank == Ordering::Less {
            continue;
        }
        if rank == Ordering::Greater {
            best = Some((score, tie));
            matches.clear();
        }
        matches.push((meta, result));
    }
    matches.sort_by_key(|(meta, _)| meta.series.id);
    matches
}

/// One row's match for a release: its season- and episode-adjusted
/// score and tie-break, or `None` below the bar. A number after the show's
/// name is read as the season only where the title as it stands doesn't name
/// the row and an episode of it.
fn match_against(
    parsed: &ParsedRelease,
    item_view: &ItemView<'_>,
    meta: &SeriesMeta,
    all_meta: &[SeriesMeta],
) -> Option<(f32, MatchTie, MatchResult)> {
    let matched = match_as_read(parsed, item_view, meta, all_meta);
    if matched
        .as_ref()
        .is_some_and(|(_, _, m)| m.alias_score >= 1.0)
    {
        return matched;
    }
    meta.with_its_number_as_season(parsed)
        .and_then(|read| match_as_read(&read, item_view, meta, all_meta))
        .or(matched)
}

/// [`match_against`] for one reading of the title.
fn match_as_read(
    parsed: &ParsedRelease,
    item_view: &ItemView<'_>,
    meta: &SeriesMeta,
    all_meta: &[SeriesMeta],
) -> Option<(f32, MatchTie, MatchResult)> {
    // An alias in a title that names more is another show's or another
    // entry's (`names_more`): only the words the two share count then.
    let mut alias_score = if meta.alias_names(parsed, item_view) {
        1.0
    } else {
        alias_token_overlap(item_view, &meta.alias_set(parsed))
    };
    // A real alias wins a tie over a name cut at its season and over an
    // entry name: the season's own row over its OVA's, whose name was
    // cut to the same season.
    let exact_alias = alias_score >= 1.0;
    // The series' name cut at its season marker, in a release naming
    // that season, names the series exactly too (`named_by_season`), and so
    // does its name with its part in other words (`named_by_part`).
    if !exact_alias && (meta.named_by_season(parsed) || meta.named_by_part(parsed)) {
        alias_score = 1.0;
    }
    // So does an entry name standing alone, or beside franchise and
    // generic words (`named_by_entry_name`): "JoJo no Kimyou na Bouken:
    // Steel Ball Run - 09" for 2nd - 3rd STAGE, which no alias holds
    // whole.
    if alias_score < 1.0 && meta.named_by_entry_name(parsed) {
        alias_score = 1.0;
    }
    // The franchise's name alone names the series for an absolute
    // number only (`named_by_franchise`).
    let by_franchise = alias_score < 1.0 && meta.named_by_franchise(parsed);
    if by_franchise {
        alias_score = 1.0;
    }
    if alias_score < 0.82 {
        return None;
    }
    // `Show (Zoku-hen) - 02` says "sequel" and `Show (Seasons 1-2)` names
    // two seasons: neither gives one season number for the score below to
    // judge.
    let in_pack = match first_season_of_pack(&parsed.title) {
        Some(first) => Some(meta.place_in_pack(first, &parsed.title)?),
        None if parsed.title.names_a_sequel() && !meta.season_allowed(&parsed.title) => {
            return None;
        }
        None => None,
    };

    let siblings = related_family(meta, all_meta);
    let reading = meta.reading(&parsed.title);
    // The release holds one of the row's own titles whole: its number
    // is the entry's own.
    let own_name = meta
        .own_names
        .iter()
        .any(|name| holds_whole_words(&parsed.normalized_title, name));
    if meta.comes_beside_the_season(parsed, &reading.episodes) {
        return None;
    }
    let (resolved_eps, resolution_mode) = resolve_episode_numbers(
        parsed,
        &reading.episodes,
        meta,
        &siblings,
        own_name,
        &|| {
            meta.whole_entry_refusal(parsed, item_view, all_meta, &reading.episodes)
                .is_none()
        },
    );
    // The franchise's name says nothing of which entry, so the number
    // has to: one that another entry holds under its own numbering is
    // not this series' (`Mushoku Tensei - 18` is the first season's,
    // though the second season's second cour counts from 13).
    if by_franchise && (resolution_mode != "absolute_mapped" || meta.tied_in_franchise(parsed)) {
        return None;
    }

    // The TVDB season it starts part-way into is the series' own too
    // (`S06E07` for Steel Ball Run 2nd - 3rd STAGE).
    let numbering = meta.series.numbering();
    let own_season =
        |season: i32| meta.season_num == Some(season) || numbering.tag_counts_on(season);
    let mut score = alias_score;
    if let Some(item_season) = parsed.season_hint {
        match meta.season_num {
            _ if own_season(item_season) => score += 0.55,
            Some(_) => score -= 0.45,
            // A series named by no season is its first: an item naming
            // season 2+ is another entry's, episodes or not.
            None if item_season > 1 => score -= 0.45,
            None => score -= 0.10,
        }
    }
    if !reading.episodes.is_empty() {
        if resolved_eps.is_empty() {
            score -= 0.45;
        } else {
            score += 0.22;
        }
    }
    if !resolved_eps.is_empty() {
        score += 0.08;
    }

    if score < 0.88 {
        return None;
    }

    let mut matched = parsed.clone();
    if reading.via == release_title::ReadingSource::AfterName {
        matched.parse_mode = "after_name";
    }
    // Ties: an exact alias (an entry name is not one), then the item's
    // own season (the first of a pack of several), then episodes this
    // series can place. A season tag is taken as written, so a number past
    // the series' known count (`S01E06` for one-episode Steel Ball Run 1st
    // STAGE) places nothing: the row that shares the alias and holds that
    // episode wins the tie. Last, one with something out: an announced cour
    // would hold back every weekly of the cour on the air.
    // An episode 0 is no number past the count. Else `S3 - 00` is the
    // announced cour's, which has no count to be past.
    let placed = !resolved_eps.is_empty()
        && meta
            .series
            .episodes
            .is_none_or(|total| resolved_eps.iter().all(|n| (0..=total).contains(n)));
    let tie = (
        exact_alias,
        in_pack.map_or_else(
            || u8::from(parsed.season_hint.is_some_and(own_season)),
            |place| place as u8,
        ),
        placed,
        meta.out_before_start != Some(0),
    );
    let result = MatchResult {
        series: meta.series.clone(),
        parsed: matched,
        resolved_eps,
        alias_score,
        resolution_mode,
    };
    Some((score, tie, result))
}

/// What the matcher made of a release once `identify` has seen its
/// winner.
enum SeriesMatch {
    Found(MatchResult),
    /// The winner's franchise has an entry that fits the release better,
    /// and it is not a tracked series the release also matches.
    LooksLike {
        winner: MatchResult,
        rival: identify::Rival,
    },
    /// Another entry fits the release just as well, and the winner may not
    /// take it: the entry is tracked too (Sonarr's ambiguous release, which
    /// neither takes), or the title's name says more than either's
    /// (`identify::names_past_a_tie`).
    Tied {
        winner: MatchResult,
        reason: String,
    },
    None,
}

impl SeriesMatch {
    fn found(self) -> Option<MatchResult> {
        match self {
            SeriesMatch::Found(m) => Some(m),
            SeriesMatch::LooksLike { .. } | SeriesMatch::Tied { .. } | SeriesMatch::None => None,
        }
    }
}

/// Which of the rows that match a release alike it goes to: the match to
/// judge further, or the answer. Which one was added first says nothing.
///
/// - Not a row whose import can't take the pack (`joins_a_pack_late`).
/// - The row whose own franchise says the release is its. Not by a year
///   behind a season tag, which can be the disc's, when the other's
///   can't tell the two apart (`Tokyo Ghoul S01E05 (2015)`).
/// - With none, the one another of them says it is: `WORKING!!!` could be
///   the first season's to the third, and is the third's to the first two.
///   None of them when it has the full name of an entry that is no row
///   here. Then the rows whose franchise names no other entry.
/// - The row of the part the title names, the first of several, or no later
///   part where it names none: `Show S4 - 23` is not "Show 4th Season Part
///   3".
/// - The series of a title that adds its specials (`Show + Specials`).
/// - The show of the title's name that began in the year beside it
///   (`Ranma1-2 2024 S01`). Else the one titled just that, which a season
///   tag with no year leaves open.
/// - A series rather than its film or OVA when the title says neither.
/// - The first film of a pack that holds them all.
///
/// Rows still alike are Sonarr's ambiguous release, and neither takes it.
fn settle_tie(mut tied: Vec<(&SeriesMeta, MatchResult)>) -> ControlFlow<SeriesMatch, MatchResult> {
    if tied.len() < 2 {
        return match tied.pop() {
            Some((_, only)) => ControlFlow::Continue(only),
            None => ControlFlow::Break(SeriesMatch::None),
        };
    }
    let title = tied[0].1.parsed.title.clone();
    let mut sides: Vec<TiedRow<'_>> = tied
        .into_iter()
        .map(|(row, found)| TiedRow {
            row,
            found,
            verdict: row
                .franchise
                .as_ref()
                .map(|f| identify::identify_parsed(f, &title)),
        })
        .collect();
    let year = title.name_year.filter(|_| !title.name_year_after_film);
    let is_of_the_year = |s: &TiedRow<'_>| year.is_some() && s.row.series.season_year == year;

    prefer(&mut sides, |s| !s.row.joins_a_pack_late(&title));
    let only_by_year: HashSet<i64> = sides
        .iter()
        .filter(|s| !title.seasons.numbers.is_empty() && is_of_the_year(s))
        .filter(|s| sides.iter().any(|o| !is_of_the_year(o) && o.ties_with(s)))
        .map(|s| s.row.series.id)
        .collect();
    prefer(&mut sides, |s| {
        matches!(s.verdict, Some(identify::Verdict::Target))
            && !only_by_year.contains(&s.row.series.id)
    });
    let named: Vec<usize> = (0..sides.len())
        .filter(|&i| !sides[i].is_anothers() && sides.iter().any(|s| s.gives_to(&sides[i])))
        .collect();
    if let [named] = named[..] {
        return ControlFlow::Break(SeriesMatch::Found(sides.swap_remove(named).found));
    }
    // The release has the full name of an entry that is none of these rows: a
    // row that can't tell the two apart is no better for that.
    let of_no_row =
        |s: &TiedRow<'_>| s.is_named_as_another() && !sides.iter().any(|other| s.gives_to(other));
    if let Some(at) = sides.iter().position(of_no_row) {
        return ControlFlow::Continue(sides.swap_remove(at).found);
    }
    prefer(&mut sides, |s| !s.is_anothers());
    // All of them another entry's: the caller looks for its row.
    if sides[0].is_anothers() {
        return ControlFlow::Continue(sides.swap_remove(0).found);
    }
    // Of a pack of several parts, the first it holds.
    let seasons = &title.seasons;
    let part = seasons.parts.iter().min().copied().or(seasons.part);
    prefer(&mut sides, |s| {
        match part.filter(|_| !seasons.part_is_volume) {
            Some(part) if part > 1 => s.row.named_parts.contains(&part),
            _ => !s.row.is_later_part(),
        }
    });
    if title.includes_specials && !title.special {
        prefer(&mut sides, |s| {
            auto_search::can_be_a_season(&s.row.series.format, s.row.series.episodes)
        });
    }
    let is_dated =
        |s: &TiedRow<'_>| is_of_the_year(s) && s.row.is_called_as(&title, identify::is_the_show_of);
    if sides.iter().any(is_dated) {
        prefer(&mut sides, is_dated);
    } else if year.is_some() || title.seasons.numbers.is_empty() {
        prefer(&mut sides, |s| {
            s.row.is_called_as(&title, identify::is_the_name_of)
        });
    }
    if !title.special && !title.movie {
        prefer(&mut sides, |s| {
            auto_search::can_be_a_season(&s.row.series.format, s.row.series.episodes)
        });
    }
    if title.is_batch() && sides.iter().all(|s| is_one_episode(&s.row.series)) {
        let first = |s: &TiedRow<'_>| {
            (
                s.row.series.season_year.unwrap_or(i32::MAX),
                s.row.series.anilist_id,
            )
        };
        sides.sort_by_key(first);
        sides.truncate(1);
    }
    let other = sides.get(1).map(|other| other.row.series.title.clone());
    let winner = sides.swap_remove(0).found;
    match other {
        None => ControlFlow::Continue(winner),
        Some(other) => ControlFlow::Break(SeriesMatch::Tied {
            winner,
            reason: format!("Fits {other} as well, also in the library"),
        }),
    }
}

/// One of the rows [`settle_tie`] decides between.
struct TiedRow<'a> {
    row: &'a SeriesMeta,
    found: MatchResult,
    /// What the row's own franchise makes of the release. `None` with no
    /// cached metadata.
    verdict: Option<identify::Verdict>,
}

impl TiedRow<'_> {
    fn is_anothers(&self) -> bool {
        matches!(self.verdict, Some(identify::Verdict::Rival(_)))
    }

    /// Whether the release has the full name of another entry of the row's
    /// franchise.
    fn is_named_as_another(&self) -> bool {
        matches!(
            &self.verdict,
            Some(identify::Verdict::Rival(rival)) if rival.tier == identify::Tier::NamesFully
        )
    }

    /// Whether entry `entry` of the row's franchise is `other`.
    fn is_other(&self, entry: i64, other: &TiedRow<'_>) -> bool {
        self.row
            .franchise
            .as_ref()
            .is_some_and(|f| is_entry(&other.row.series, f, entry))
    }

    /// Whether the row's franchise says the release is `other`'s.
    fn gives_to(&self, other: &TiedRow<'_>) -> bool {
        match &self.verdict {
            Some(identify::Verdict::Rival(rival)) => {
                rival.entry.is_some_and(|entry| self.is_other(entry, other))
            }
            _ => false,
        }
    }

    /// Whether the row's franchise says the release fits `other` as well.
    fn ties_with(&self, other: &TiedRow<'_>) -> bool {
        match &self.verdict {
            Some(identify::Verdict::Ambiguous { entry, .. }) => self.is_other(*entry, other),
            _ => false,
        }
    }
}

/// Drops the rows `wanted` refuses, unless it refuses all of them.
fn prefer(sides: &mut Vec<TiedRow<'_>>, wanted: impl Fn(&TiedRow<'_>) -> bool) {
    if sides.iter().any(&wanted) {
        sides.retain(wanted);
    }
}

/// Whether the library row `row` is entry `entry` of `franchise`.
fn is_entry(row: &series::Series, franchise: &identify::Franchise, entry: i64) -> bool {
    row.anilist_id == entry
        || franchise
            .entry(entry)
            .and_then(|e| e.mal_id)
            .is_some_and(|mal| row.anilist_id < 0 && row.mal_id == Some(mal))
}

/// The first part of a season in two entries, for a pack of both parts that
/// the matcher gave the second. The season's name names both, so the second
/// can win. It is refused the pack (`Gates::judge`), or gets nothing of it
/// where the files have bare numbers. Grabbed for the first, the import files
/// both parts.
///
/// Only a row of the same franchise that the pack is known to begin with. One
/// that is merely not refused can be another show the title fits: `Lupin the
/// Third (Seasons 1-3)` and the 2012 series about Fujiko Mine.
fn first_part_of_pack(
    item: &RssItem,
    all_meta: &[SeriesMeta],
    winner: &MatchResult,
) -> Option<MatchResult> {
    let title = &winner.parsed.title;
    all_meta
        .iter()
        .find(|m| m.series.id == winner.series.id)
        .filter(|m| {
            let numbers = title.for_series(&m.anchors).episodes;
            m.joins_a_pack_late(title)
                || m.series.numbering().pack_spans_its_season(title, &numbers)
        })?;
    best_series_match_among(item, all_meta, |m| {
        m.begins_a_two_part_pack(title)
            && m.franchise.as_ref().is_some_and(|f| {
                f.entries()
                    .iter()
                    .any(|e| is_entry(&winner.series, f, e.id))
            })
    })
}

/// The best match ([`settle_tie`]), then `identify` on it. When another entry
/// of the winner's franchise fits the release better, that entry takes it
/// if it is a tracked series the release also matches and its own
/// franchise agrees; otherwise only a tracked series that the year in the
/// title is does. Never a runner-up by score: the runner-up is the series
/// the release fits worse. When another tracked series fits it just as
/// well (a tie), neither takes it, as Sonarr rejects a release two library
/// series match. A tie with an untracked entry is the winner's, unless the
/// title's name says more than both.
fn identified_series_match(item: &RssItem, all_meta: &[SeriesMeta]) -> SeriesMatch {
    let winner = match settle_tie(best_series_matches_among(item, all_meta, |_| true)) {
        ControlFlow::Continue(winner) => winner,
        ControlFlow::Break(answer) => return answer,
    };
    let winner = first_part_of_pack(item, all_meta, &winner).unwrap_or(winner);
    let Some(franchise) = all_meta
        .iter()
        .find(|m| m.series.id == winner.series.id)
        .and_then(|m| m.franchise.as_ref())
    else {
        return SeriesMatch::Found(winner);
    };
    // The other library row that is that entry, if any.
    let row_for = |franchise: &identify::Franchise, entry: i64| {
        all_meta
            .iter()
            .find(|m| m.series.id != winner.series.id && is_entry(&m.series, franchise, entry))
    };
    let mut rival = match identify::identify_parsed(franchise, &winner.parsed.title) {
        identify::Verdict::Rival(rival) => rival,
        // A tracked sequel with nothing out is no other reading: every
        // weekly of the season before it would be refused for it.
        identify::Verdict::Ambiguous { entry, title }
            if row_for(franchise, entry).is_some_and(|m| m.out_before_start != Some(0)) =>
        {
            return SeriesMatch::Tied {
                winner,
                reason: format!("Fits {title} as well, also in the library"),
            };
        }
        identify::Verdict::Ambiguous { entry, title }
            if identify::names_past_a_tie(franchise, entry, &winner.parsed.title) =>
        {
            return SeriesMatch::Tied {
                winner,
                reason: format!("Fits {title} as well, and its name says more than either"),
            };
        }
        _ => return SeriesMatch::Found(winner),
    };
    if let Some(row) = rival.entry.and_then(|entry| row_for(franchise, entry)) {
        let parsed = parse_release(item);
        let item_tokens = auto_search::token_set(&parsed.normalized_title);
        let item_core_tokens = auto_search::token_set(&parsed.core_title);
        let item_view = ItemView {
            normalized: &parsed.normalized_title,
            words: &parsed.normalized_words,
            tokens: &item_tokens,
            core: &parsed.core_title,
            core_tokens: &item_core_tokens,
            collapsed: &parsed.collapsed_title,
            collapsed_core: &parsed.collapsed_core_title,
        };
        let matched = |row| match_against(&parsed, &item_view, row, all_meta).map(|(_, _, m)| m);
        if let Some(result) = matched(row) {
            // The row's franchise is asked as well. To Railgun S, `Railgun T
            // S01` is the first season's by its tag; to the first season it
            // is Railgun T's by its name.
            let Some((theirs, identify::Verdict::Rival(second))) = row
                .franchise
                .as_ref()
                .map(|f| (f, identify::identify_parsed(f, &winner.parsed.title)))
            else {
                return SeriesMatch::Found(result);
            };
            // A third series it names has to take the release as its own: a
            // tie is no reason to pass it on twice.
            if let Some(third) = second.entry.and_then(|entry| row_for(theirs, entry))
                && third.franchise.as_ref().is_some_and(|f| {
                    matches!(
                        identify::identify_parsed(f, &winner.parsed.title),
                        identify::Verdict::Target | identify::Verdict::Spans
                    )
                })
                && let Some(result) = matched(third)
            {
                return SeriesMatch::Found(result);
            }
            // The name says more than a season tag: `New Game!! S01` is the
            // second season's, which TVDB has as season 2.
            let names_winner = second
                .entry
                .is_some_and(|entry| is_entry(&winner.series, theirs, entry));
            match (rival.tier.is_by_name(), second.tier.is_by_name()) {
                (true, false) => return SeriesMatch::Found(result),
                (false, true) if names_winner => return SeriesMatch::Found(winner),
                _ => rival = second,
            }
        }
    }
    // The winner's franchise need not hold the show the title is about,
    // and the library still may: the series that the year beside the name
    // is takes it (`Pocket Monsters (2023) - 05`), by its own franchise.
    let by_year = best_series_match_among(item, all_meta, |m| {
        m.franchise
            .as_ref()
            .is_some_and(|f| identify::is_target_by_year(f, &winner.parsed.title))
    });
    match by_year {
        Some(result) => SeriesMatch::Found(result),
        None => SeriesMatch::LooksLike { winner, rival },
    }
}

fn family_offset_for(meta: &SeriesMeta, family: &[SeriesMeta]) -> i32 {
    let target_season = meta.season_num.unwrap_or(1);
    let mut offset = 0i32;
    for entry in family {
        let season = entry.season_num.unwrap_or(1);
        if season >= target_season {
            break;
        }
        offset += entry.series.episodes.unwrap_or(0).max(0);
    }
    offset
}

fn related_family<'a>(target: &'a SeriesMeta, all_meta: &'a [SeriesMeta]) -> Vec<SeriesMeta> {
    let mut related: Vec<SeriesMeta> = all_meta
        .iter()
        .filter(|meta| shares_core_alias(target, meta))
        .cloned()
        .collect();
    related.sort_by(compare_series_meta);
    related
}

fn shares_core_alias(a: &SeriesMeta, b: &SeriesMeta) -> bool {
    if a.series.id == b.series.id {
        return true;
    }
    for ac in &a.collapsed_core_aliases {
        for bc in &b.collapsed_core_aliases {
            if !ac.is_empty() && ac == bc {
                return true;
            }
        }
    }
    for ac in &a.core_aliases {
        for bc in &b.core_aliases {
            if ac == bc {
                return true;
            }
            let at = auto_search::token_set(ac);
            let bt = auto_search::token_set(bc);
            if auto_search::token_overlap_ratio(&at, &bt) >= 0.95
                && auto_search::token_overlap_ratio(&bt, &at) >= 0.95
            {
                return true;
            }
        }
    }
    false
}

fn compare_series_meta(a: &SeriesMeta, b: &SeriesMeta) -> Ordering {
    match (a.season_num, b.season_num) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.series.id.cmp(&b.series.id),
    }
}

/// An item title's views (normalized, core, and the collapsed
/// alphanumeric-only form of each), bundled so they can't be swapped at a
/// call site.
struct ItemView<'a> {
    normalized: &'a str,
    /// `normalized`'s words in order.
    words: &'a [String],
    tokens: &'a HashSet<String>,
    core: &'a str,
    core_tokens: &'a HashSet<String>,
    collapsed: &'a str,
    collapsed_core: &'a str,
}

/// A `SeriesMeta`'s alias lists, bundled like `ItemView`.
struct AliasSet<'a> {
    alias_forms: &'a [AliasForm],
    core_aliases: &'a [String],
    core_tokens: &'a [HashSet<String>],
    collapsed_aliases: &'a [String],
    collapsed_core_aliases: &'a [String],
    /// The series' franchise words (`SeriesMeta::franchise_words`): an
    /// alias may hold them beyond the item's title.
    franchise_words: &'a HashSet<String>,
    /// `SeriesMeta::own_season_words` when the item names the series'
    /// own season (`SeriesMeta::named_season`): an alias may hold them
    /// beyond the item's title too.
    own_season_words: Option<&'a HashSet<String>>,
}

#[cfg(test)]
fn score_alias_overlap(item: &ItemView<'_>, meta: &AliasSet<'_>) -> f32 {
    // The item's title inside an alias names the series only when the
    // rest of the alias says nothing more about which entry it is.
    if alias_holds_item(item, meta) {
        return 1.0;
    }
    alias_in_item(item, meta).max(alias_token_overlap(item, meta))
}

/// The "item contains the alias" direction of `score_alias_overlap`: 1.0
/// when an alias form, a core alias or a collapsed alias is in the
/// item's title on word boundaries, else 0.
fn alias_in_item(item: &ItemView<'_>, meta: &AliasSet<'_>) -> f32 {
    let verbatim = meta
        .alias_forms
        .iter()
        .any(|form| holds_whole_words(item.normalized, &form.normalized))
        || meta
            .core_aliases
            .iter()
            .any(|core| holds_whole_words(item.core, core));
    if verbatim {
        return 1.0;
    }
    meta.collapsed_aliases
        .iter()
        .chain(meta.collapsed_core_aliases.iter())
        .map(|alias| {
            if alias.is_empty() {
                return 0.0;
            }
            // Spacing and punctuation aside, the alias is the title, or
            // a run of its whole words (`ReZero kara ...` for "Re:Zero
            // kara ..."). A name with no word breaks of its own (kanji,
            // kana) counts anywhere in the title.
            let inside = item.collapsed.contains(alias.as_str())
                && (!alias.is_ascii() || collapsed_run_with_only(item.words, alias, |_| true));
            if item.collapsed == *alias || item.collapsed_core == *alias || inside {
                1.0
            } else {
                0.0
            }
        })
        .fold(0.0f32, f32::max)
}

/// The share of words an item's title and an alias have in common, the
/// lower of the two directions: what a title that holds no alias whole
/// scores, always under 1.0 unless the two are the same words.
fn alias_token_overlap(item: &ItemView<'_>, meta: &AliasSet<'_>) -> f32 {
    let alias_max = meta
        .alias_forms
        .iter()
        .map(|form| {
            let overlap_ab = auto_search::token_overlap_ratio(item.tokens, &form.tokens);
            let overlap_ba = auto_search::token_overlap_ratio(&form.tokens, item.tokens);
            overlap_ab.min(overlap_ba)
        })
        .fold(0.0f32, f32::max);

    let core_max = meta
        .core_tokens
        .iter()
        .map(|core_tokens| {
            let overlap_ab = auto_search::token_overlap_ratio(item.core_tokens, core_tokens);
            let overlap_ba = auto_search::token_overlap_ratio(core_tokens, item.core_tokens);
            overlap_ab.min(overlap_ba)
        })
        .fold(0.0f32, f32::max);

    alias_max.max(core_max)
}

/// The "alias contains the item" direction of `score_alias_overlap`, for
/// the item's title and its core (season words dropped): the item's words
/// are a run of whole words of an alias form, spacing and punctuation
/// aside (`collapsed_run_with_only`), and every alias word left over is a
/// season or part marker, a generic title word, or one of the series'
/// franchise words. "Jujutsu Kaisen" is inside "Jujutsu Kaisen 2nd
/// Season"; "Steel Ball Run" is not inside "Steel Ball Run 1st STAGE",
/// and the franchise name "JoJos Bizarre Adventure" is not inside "STEEL
/// BALL RUN JoJo's Bizarre Adventure".
///
/// When the item names the season the series' own names give
/// (`own_season_words`), the entry's own names and the season's number
/// may be left over too: "Jujutsu Kaisen - S03E08" is inside "JUJUTSU
/// KAISEN Season 3: The Culling Game Part 1", "Mairimashita! Iruma-kun -
/// S04E23" inside "Mairimashita! Iruma-kun 4". A split part's TVDB season
/// opens it as well: "JoJos Bizarre Adventure S06E08" is Steel
/// Ball Run 2nd - 3rd STAGE's episode 7. Without a season the franchise
/// name names no entry.
///
/// The words are walked only for an alias form whose collapsed text
/// contains the item's: this runs for every feed item and history title
/// against every row.
fn alias_holds_item(item: &ItemView<'_>, meta: &AliasSet<'_>) -> bool {
    let beside_ok = |word: &str| {
        auto_search::is_season_marker_token(word)
            || auto_search::is_generic_title_token(word)
            || meta.franchise_words.contains(word)
            || meta.own_season_words.is_some_and(|w| w.contains(word))
    };
    let holds = |form: &AliasForm, needle: &str| {
        !needle.is_empty()
            && form.collapsed.contains(needle)
            && collapsed_run_with_only(&form.words, needle, beside_ok)
    };
    meta.alias_forms
        .iter()
        .any(|form| holds(form, item.collapsed) || holds(form, item.collapsed_core))
}

/// Whether `needle` is in `haystack` as whole words, both normalized
/// (words split by single spaces): "nana" is in "nana 02", not in
/// "banana fish 01". A needle that starts or ends in a character outside
/// ASCII has no word break to ask for on that side (kanji and kana run
/// together).
fn holds_whole_words(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let open_start = needle.chars().next().is_some_and(|c| !c.is_ascii());
    let open_end = needle.chars().next_back().is_some_and(|c| !c.is_ascii());
    let bytes = haystack.as_bytes();
    haystack.match_indices(needle).any(|(start, _)| {
        let end = start + needle.len();
        (open_start || start == 0 || bytes[start - 1] == b' ')
            && (open_end || end == bytes.len() || bytes[end] == b' ')
    })
}

fn normalize_core_title(value: &str) -> String {
    RE_CORE_TITLE
        .replace_all(value, " ")
        .split_whitespace()
        .filter(|token| !matches!(*token, "season" | "part" | "cour"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A normalized name cut at the part it ends in, collapsed, with the part:
/// "show" and 2 for `show part 2`, `show cour 2` and `show 2`.
fn cut_at_part(name: &str) -> Option<(String, i32)> {
    let (name, part) = name.rsplit_once(' ')?;
    let name = [" part", " cour"]
        .iter()
        .find_map(|marker| name.strip_suffix(marker))
        .unwrap_or(name);
    Some((collapse_alias(name), part.parse().ok()?))
}

fn collapse_alias(value: &str) -> String {
    value.chars().filter(|ch| ch.is_alphanumeric()).collect()
}

fn parse_release(item: &RssItem) -> ParsedRelease {
    let title = release_title::parse(&item.title);
    let mut normalized_title = auto_search::normalize_title(&item.title);
    // `[SubsPlease][Oshi no Ko][01][1080p]` is all bracket groups and
    // normalizes to nothing; the show's name is the parser's series title.
    // With no series title either, the empty views match no series.
    if normalized_title.is_empty()
        && let Some(series_title) = title.series_title.as_deref()
    {
        normalized_title = auto_search::normalize_title(series_title);
    }
    let core_title = normalize_core_title(&normalized_title);
    let collapsed_title = collapse_alias(&normalized_title);
    let collapsed_core_title = collapse_alias(&core_title);
    let claim = title.episodes.as_ref();
    let season_bound = claim.is_some_and(|c| c.season.is_some());
    let parse_mode = match claim {
        None => "unknown",
        Some(c) if season_bound && c.spans_several() => "season_episode_range",
        Some(_) if season_bound => "season_episode",
        Some(c) if c.spans_several() => "range",
        // `Show Part 2 - 05`: a dash episode under a season hint the claim
        // does not bind.
        Some(c) if c.rule == release_title::ClaimRule::Dash && title.season_hint().is_some() => {
            "season_dash_episode"
        }
        Some(c) if c.rule == release_title::ClaimRule::Dash => "absolute_dash",
        Some(_) => "absolute",
    };
    let series_title_normalized = title
        .series_title
        .as_deref()
        .map(auto_search::normalize_title)
        .unwrap_or_default();
    let series_title_words = series_title_normalized
        .split_whitespace()
        .map(str::to_string)
        .collect();
    // Read from the name alone, and only when the title holds a part at
    // all.
    let name_part = title
        .seasons
        .part
        .and(title.series_title.as_deref())
        .and_then(|name| release_title::parse(name).seasons.part)
        .filter(|part| *part > 1);
    ParsedRelease {
        normalized_words: normalized_title
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        normalized_title,
        core_title,
        collapsed_title,
        collapsed_core_title,
        series_title_normalized,
        series_title_words,
        dropped_words: [
            auto_search::bracketed_words(&item.title),
            auto_search::name_marks(&item.title),
        ]
        .concat(),
        all_words: item
            .title
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect(),
        season_hint: title.season_hint(),
        name_part,
        season_bound,
        parse_mode,
        posted_year: item
            .posted
            .unwrap_or_else(crate::services::datetime::today)
            .year(),
        title,
    }
}

/// `MatchResult::resolution_mode` for a title a one-episode entry matches
/// that is not its one release (`SeriesMeta::whole_entry_refusal`).
const CLAIMED_BY_ANOTHER: &str = "claimed_by_another";

/// The same for a range that runs past the season's last episode and doesn't
/// fit the count on from the one before either, or that its season tag puts
/// past the series' last episode (`Numbering::for_release`).
const PAST_THE_END: &str = "past_the_end";

/// The series-relative episodes `reading` (the title's episodes for
/// this series) holds. A season-bound claim (`S02E05`) is relative. An
/// unbound number past the series' absolute offset is absolute, unless
/// the release counts in the series' own (`GrabSeries::numbers_are_own`):
/// the offset is `cumulative_prior_episodes` when the PREQUEL walk or a
/// curated rule set it, else the episodes of the tracked seasons before
/// this one. A series named by its season (`2nd Season`) takes no
/// unbound number at or below that offset: `Show - 05` is the first
/// season's.
///
/// The episode 0 of a pack (`00-12`, three others or more) is left out, as
/// `identify` and the searches' episode list do: no count has it and the
/// import files none.
fn resolve_episode_numbers(
    parsed: &ParsedRelease,
    reading: &HashSet<i32>,
    meta: &SeriesMeta,
    family: &[SeriesMeta],
    own_name: bool,
    nothing_else_claims: &dyn Fn() -> bool,
) -> (HashSet<i32>, &'static str) {
    let single = media::EntryShape::of(&meta.series.format, meta.series.episodes).is_single();
    if single && !reading.is_empty() && !nothing_else_claims() {
        return (HashSet::new(), CLAIMED_BY_ANOTHER);
    }
    let without_zero: HashSet<i32> = reading.iter().copied().filter(|n| *n != 0).collect();
    // Two left can be one file: an episode 0 in parts (`第0-2话`).
    let reading = if without_zero.len() > 2 {
        &without_zero
    } else {
        reading
    };
    // Under a single absolute reading (a split part) every number
    // counts on from the earlier parts; only a tag of another season
    // counts within it. A tag of the TVDB season the series starts
    // part-way into counts on under any reading (`S01E13` is Spy x Family
    // Part 2's episode 1).
    let numbering = meta.series.numbering();
    let tag = numbering::season_tag(&parsed.title);
    let tag_prior = tag.and_then(|season| numbering.tag_prior(season));
    let absolute = (numbering.reading == numbering::Reading::Absolute
        && meta.series.cumulative_prior_episodes > 0)
        || tag_prior.is_some();
    if let Some(item_season) = parsed.season_hint {
        match meta.season_num {
            _ if absolute && numbering.tag_counts_on(item_season) => {}
            Some(season) if season != item_season => {
                return (HashSet::new(), "season_hint_miss");
            }
            None if item_season > 1 => {
                return (HashSet::new(), "season_hint_miss");
            }
            _ => {}
        }
    }
    let Some(&first) = reading.iter().min() else {
        // A film or one-episode entry's release names no episode: it is
        // episode 1, as the grab side records it
        // (`grab_commit::grab_episode_list`). Not an extra, and not a
        // title something else can claim (`whole_entry_refusal`), which
        // `Gates::judge` refuses, pack or special or not: a pack of a
        // series' specials names no episode either. A pack nothing else
        // claims follows the pack rules.
        let title = &parsed.title;
        if !single || title.extra || title.half_episode {
            return (HashSet::new(), "unresolved");
        }
        if !nothing_else_claims() {
            return (HashSet::new(), CLAIMED_BY_ANOTHER);
        }
        return if title.special || title.is_batch() {
            (HashSet::new(), "unresolved")
        } else {
            (HashSet::from([1]), "single_entry")
        };
    };
    let fits = |eps: &HashSet<i32>| {
        meta.series
            .episodes
            .map(|total| eps.iter().all(|n| (1..=total).contains(n)))
            .unwrap_or(true)
    };
    if absolute {
        if tag.is_some() && tag_prior.is_none() {
            return (reading.clone(), "explicit_season");
        }
        // A whole season from a number the offset doesn't give, or a tag past
        // the part's end (`S04E29-35` for one that ends at `S04E28`). As a
        // plain miss it would pass for a pack that names no range.
        if numbering.for_release(&parsed.title, reading).is_none() {
            return (HashSet::new(), PAST_THE_END);
        }
    } else {
        // `S2 - 13` of a season numbered on through its parts, as the grab's
        // list and the import read it.
        if let Some(counted_on) = parsed
            .season_hint
            .and_then(|season| numbering.counted_on_in_season(season, reading))
        {
            return (counted_on, "absolute_mapped");
        }
        // `S2 - 12~24` for a season of 13 can't be its own numbers: mapped
        // below when it counts on from the season before.
        let whole = match numbering.for_release(&parsed.title, reading) {
            Some(whole) => whole,
            // Its offset is not known yet, and the range starts where the
            // tracked seasons before it end: mapped below.
            None if parsed.season_hint.is_none()
                && meta.series.cumulative_prior_episodes == 0
                && first == family_offset_for(meta, family).saturating_add(1) =>
            {
                numbering
            }
            None => return (HashSet::new(), PAST_THE_END),
        };
        let counts_on = tag.is_none() && whole.reading == numbering::Reading::Absolute;
        if parsed.season_bound && !counts_on {
            return (reading.clone(), "explicit_season");
        }
        // `[Part.2][13-24TV]` counts on from the first part, as the grab's
        // list and the import read it.
        if parsed.season_hint.is_some()
            && !counts_on
            && !meta
                .grab_series
                .is_a_part_counted_on(&parsed.title, reading)
        {
            return if fits(reading) {
                (reading.clone(), "season_hint_relative")
            } else {
                (HashSet::new(), "season_hint_abs_miss")
            };
        }
    }
    // The series' own offset reads the way its numbering says: AniList
    // numbering never maps, and a split part (absolute only) takes no bare
    // number at or below its offset, as a season-named sequel doesn't.
    let (offset, absolute_only) = if let Some(prior) = tag_prior {
        (prior, true)
    } else if meta.series.cumulative_prior_episodes > 0 {
        match numbering.reading {
            numbering::Reading::Relative => (0, false),
            numbering::Reading::Absolute => (numbering.offset, true),
            numbering::Reading::Either => (numbering.offset, false),
        }
    } else {
        (family_offset_for(meta, family), false)
    };
    if offset > 0 && first > offset {
        // Past the offset and still the series' own, as the grab's list and
        // the import read it: `Naruto Shippuuden (427-500)`.
        if tag_prior.is_none()
            && meta
                .grab_series
                .numbers_are_own(&parsed.title, reading.iter().copied())
        {
            return (reading.clone(), "own_numbers");
        }
        let mapped: HashSet<i32> = reading.iter().map(|n| n - offset).collect();
        return if fits(&mapped) {
            (mapped, "absolute_mapped")
        } else {
            (HashSet::new(), "absolute_miss")
        };
    }
    // `own_name`: the release is named by the entry's own title, not
    // by the franchise's, so the number is the entry's own (Erai-raws'
    // `Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08` is the third
    // season's episode 8). A split part's numbers always count on.
    if offset > 0 && (absolute_only || (meta.season_num.is_some_and(|s| s > 1) && !own_name)) {
        return (HashSet::new(), "absolute_miss");
    }
    if fits(reading) {
        (reading.clone(), "absolute_direct")
    } else {
        (HashSet::new(), "unresolved")
    }
}

fn ordinal_suffix(value: i32) -> String {
    let suffix = match value % 100 {
        11..=13 => "th",
        _ => match value % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{}{}", value, suffix)
}

fn format_episode_set(values: &HashSet<i32>) -> String {
    let mut items: Vec<i32> = values.iter().copied().collect();
    items.sort_unstable();
    if items.is_empty() {
        return "none".to_string();
    }
    items
        .into_iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn build_match_diag(item: &RssItem, found: Option<&MatchResult>, score: i32) -> String {
    let parsed = parse_release(item);
    let title_eps = parsed.title.release_episodes();
    let (season_numbers_str, raw_numbers_str) = if parsed.season_bound {
        (
            format_episode_set(&title_eps),
            format_episode_set(&HashSet::new()),
        )
    } else {
        (
            format_episode_set(&HashSet::new()),
            format_episode_set(&title_eps),
        )
    };
    let resolved_eps_str = found
        .map(|m| format_episode_set(&m.resolved_eps))
        .unwrap_or_else(|| "none".to_string());
    let series_label = found.map(|m| m.series.title.as_str()).unwrap_or("none");
    let explicit_season = parsed
        .season_hint
        .map(|v| v.to_string())
        .unwrap_or_else(|| "none".to_string());
    let resolution_mode = found.map(|m| m.resolution_mode).unwrap_or("none");
    format!(
        "series={} | group={} | batch={} | season={} | rel={} | abs={} | resolved={} | score={} | parse={} | mode={} | core={}",
        series_label,
        if item.group.trim().is_empty() {
            "none"
        } else {
            item.group.trim()
        },
        item.is_batch,
        explicit_season,
        season_numbers_str,
        raw_numbers_str,
        resolved_eps_str,
        score,
        parsed.parse_mode,
        resolution_mode,
        parsed.core_title
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod nyaa_gate_tests {
    use super::*;

    #[test]
    fn nyaa_feed_needs_the_card_on_and_its_rss_toggle_on() {
        let mut cfg = config::Config {
            rss_enabled: true,
            disable_nyaa_rss: false,
            nyaa_enabled: true,
            ..Default::default()
        };
        assert!(nyaa_rss_enabled(&cfg));
        cfg.nyaa_enabled = false;
        assert!(!nyaa_rss_enabled(&cfg), "the card's master switch wins");
        cfg.nyaa_enabled = true;
        cfg.disable_nyaa_rss = true;
        assert!(
            !nyaa_rss_enabled(&cfg),
            "the older opt-out is still honored"
        );
        cfg.disable_nyaa_rss = false;
        cfg.rss_enabled = false;
        assert!(!nyaa_rss_enabled(&cfg));
    }

    #[test]
    fn the_scheduled_sync_follows_the_master_switch_not_the_nyaa_box() {
        // Nyaa's own feed off, RSS on: indexer and direct feeds are
        // still polled on schedule.
        let mut cfg = config::Config {
            rss_master_enabled: true,
            rss_enabled: false,
            ..Default::default()
        };
        assert!(scheduled_sync_enabled(&cfg));
        cfg.nyaa_enabled = false;
        assert!(scheduled_sync_enabled(&cfg), "Nyaa off altogether too");
        // The master switch off stops it whatever the Nyaa card says.
        cfg.rss_master_enabled = false;
        cfg.rss_enabled = true;
        cfg.nyaa_enabled = true;
        assert!(!scheduled_sync_enabled(&cfg));
    }
}
