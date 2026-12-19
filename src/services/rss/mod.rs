use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use regex_lite::Regex;

use crate::{
    AppState,
    models::log::LogCategory,
    models::{config, episode_tags, mal_entry_titles, monitoring, rss, series},
    services::group_filter::GroupFilter,
    services::source::{self, ClassificationResult, Resolution, Source},
    services::upgrade::GrabsSeen,
    services::{
        anilist::AnimeDetail, auto_search, identify, logger, media,
        monitoring as monitoring_service, numbering, own_season, quality, release_title,
    },
};

pub mod feed;
use feed::{build_item_key, fetch_feeds, hashless_item_key};

/// multi-rss commit F — flatten an `RssSource` to the
/// `(source_str, source_id_opt)` pair `rss_seen.source` +
/// `rss_seen.source_id` actually store. Used at every record_decision
/// callsite + the dedup-key check below.
fn source_dedup_key(s: &RssSource) -> (&'static str, Option<i64>) {
    match s {
        RssSource::Nyaa => ("nyaa", None),
        RssSource::Indexer { id, .. } => ("indexer", Some(*id)),
        RssSource::UserFeed { id, .. } => ("direct", Some(*id)),
    }
}

/// multi-rss commit F — resolve the per-item dispatch client based
/// on the item's source. Each source has its own pin column:
///   * Nyaa → `config.nyaa_download_client_id`
///   * Indexer → `indexers.download_client_id`
///   * UserFeed → `direct_rss_feeds.download_client_id`
///
/// Returns `None` when no client is configured at all (pool empty).
/// The caller treats this as a per-item reject; other items in the
/// same sync tick may still resolve to a client (e.g. if a single
/// indexer's pin points at a deleted client, that indexer's items
/// reject but everything else still flows).
///
/// `direct_feed_pins` is pre-loaded by the caller from the same
/// `list_enabled` query the fan-out used; passing it down avoids
/// an N×SELECT-per-item lookup inside the grab loop. Indexer + Nyaa
/// pins resolve through the in-memory caches already (`state
/// .indexers` / `state.download_clients`); only direct feeds
/// needed this dimension. PR 112 review #5.
async fn resolve_dispatch_for_item(
    state: &AppState,
    cfg: &config::Config,
    item: &RssItem,
    direct_feed_pins: &std::collections::HashMap<i64, Option<i64>>,
) -> Option<(
    std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    i64,
)> {
    match &item.source {
        RssSource::Nyaa => {
            state
                .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
                .await
        }
        RssSource::Indexer { id, .. } => state.client_for_indexer_with_id(Some(*id)).await,
        RssSource::UserFeed { id, .. } => {
            // Direct-feed pin lookup via the pre-loaded HashMap —
            // no DB round-trip per item.
            let pin = direct_feed_pins.get(id).copied().unwrap_or(None);
            let pool = state.download_clients.read().await.clone();
            if let Some(pinned) = pin
                && let Some(client) = pool.clients.get(&pinned)
            {
                return Some((client.clone(), pinned));
            }
            // No pin: the default for what the item is. An NZB went to
            // the torrent default with everything else, which answered
            // Ok and added nothing.
            let default_id = pool.default_for_protocol(item_protocol(item).unwrap_or("torrent"))?;
            let client = pool.clients.get(&default_id)?.clone();
            Some((client, default_id))
        }
    }
}

/// What a feed item's download is, read off its links: a magnet or a
/// `.torrent` is a torrent, a `.nzb` is Usenet. `None` when the links
/// don't say. The feed's Test button reads the first item with it, and
/// the client pin is checked against its answer.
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
// Core-title normalisation
static RE_CORE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:season\s*\d+|\d+(?:st|nd|rd|th)\s+season|s\d{1,2}(?:e\d{1,4})?|part\s*\d+|cour\s*\d+|final|end(?:ing)?s?)\b").unwrap()
});
// A list of parts in a series' own title ("4th Season Part 1 & 2",
// normalized "part 1 2"), cut whole from its core: `RE_CORE_TITLE` alone
// leaves the "2". Aliases only: in a release title the number after a
// part is its episode (`Part 2 - 05`).
static RE_ALIAS_PART_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bpart\s*\d+(?:\s+(?:and\s+)?\d+)+\b").unwrap());

/// Multi-RSS — provenance attribution for each item the sync
/// loop sees. Carried alongside the item through dedup, scoring, and
/// grab so logs / grab-row routing can answer "which feed produced
/// this release". Also drives per-source download-client pin
/// resolution: a Nyaa-direct item routes through `config
/// .nyaa_download_client_id`; a `UserFeed` item through the feed's
/// own `download_client_id`; an `Indexer` item through the
/// indexer's `download_client_id`. Cross-feed dedup keeps
/// the highest-priority source when the same release shows up in
/// multiple places.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RssSource {
    /// The historical Nyaa-direct path. Stays out-of-band per
    /// the codebase's "Nyaa is the protected hot path" rule —
    /// never gets a row in `rss_feeds` or `indexers`.
    Nyaa,
    /// User-configured RSS URL from the `rss_feeds` table
    /// (multi-rss Option A). Carries the row id so the grab
    /// path can re-read the row's `download_client_id` if
    /// needed without holding a borrow across the sync.
    UserFeed { id: i64, name: String },
    /// torznab/newznab indexer with `rss_enabled = 1` (multi-rss
    /// Option B). `kind` distinguishes torrent-vs-NZB at grab
    /// time so the protocol guard can route to the right
    /// download client; `id` is the `indexers` row id.
    Indexer { id: i64, name: String, kind: String },
}

impl RssSource {
    /// Short slug for log lines / `rss_seen.source` column. Stable
    /// strings so log-grep / DB queries don't break across releases.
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
    /// Multi-RSS — which feed produced this item. The legacy
    /// Nyaa-only sync writes `RssSource::Nyaa` everywhere; the
    /// multi-source fan-out populates this distinctly per
    /// feed.
    pub source: RssSource,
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
    season_hint: Option<i32>,
    /// A later part of a season (2 or more) that the release's own show
    /// name states (`Show S02 Part 2 - E01`), never one an episode's
    /// title holds (`S03E11 Tokyo No 1 Colony Part 5`).
    name_part: Option<i32>,
    /// The episode claim is bound to a season (`S02E05`, `S2 - 05`).
    season_bound: bool,
    parse_mode: &'static str,
}

#[derive(Clone)]
struct MatchResult {
    series: series::Series,
    parsed: ParsedRelease,
    resolved_eps: HashSet<i32>,
    canonical_abs_eps: HashSet<i32>,
    family_key: String,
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
    /// The row's names cut at their season marker
    /// (`auto_search::sequel_base`), collapsed, with the season: "mob
    /// psycho 100" and 3 for "Mob Psycho 100 III". Only for the season
    /// the row's own names give (`named_season`). A release naming that
    /// season names the series by one of these (`named_by_season`).
    season_bases: Vec<(String, i32)>,
    /// The same for a name that goes on after its season marker with a
    /// side entry's word ("One Punch Man 2nd Season OVA",
    /// `SequelBase::side_entry`): the season's OVA or specials, named by
    /// the season only in a release that says it is a special.
    side_season_bases: Vec<(String, i32)>,
    /// The names the franchise's absolute-numbered releases carry,
    /// collapsed: every cut name, the franchise names of the cached
    /// detail, and the titles of the entries before this one
    /// (`auto_search::franchise_aliases_for_row`, added by
    /// `series_metas`). They name the series only for a number past its
    /// offset (`named_by_franchise`).
    franchise_names: HashSet<String>,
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
        let distinctive: HashSet<&str> = words
            .iter()
            .map(String::as_str)
            .filter(|w| {
                w.chars().count() > 1
                    && !auto_search::is_generic_title_token(w)
                    && !auto_search::is_season_marker_token(w)
                    && !w.chars().all(|c| c.is_ascii_digit())
            })
            .collect();
        (distinctive.len() >= 2).then_some(Self { normalized, words })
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
    /// Full pre-disk classification of this item — filename layer,
    /// group-map, temporal, and description-body-when-ambiguous
    /// combined. Computed once in the upgrade gate and reused by the
    /// grab path so the same item isn't classified twice per cycle.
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
        let named_parts = own_aliases
            .iter()
            .filter_map(|alias| release_title::parse(alias).seasons.part)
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
        let mut season_bases: Vec<(String, i32)> = Vec::new();
        let mut side_season_bases: Vec<(String, i32)> = Vec::new();
        let mut franchise_names: HashSet<String> = HashSet::new();
        let mut known_words: HashSet<String> = alias_forms
            .iter()
            .flat_map(|form| form.words.iter().cloned())
            .collect();
        for alias in &own_aliases {
            let Some(cut) = auto_search::sequel_base(alias) else {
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
            known_words.extend(auto_search::name_words(&base));
            if own_season {
                season_bases.push((collapsed.clone(), cut.position as i32));
            }
            franchise_names.insert(collapsed);
        }
        Self {
            own_names,
            season_bases,
            side_season_bases,
            franchise_names,
            known_words,
            series: series.clone(),
            alias_forms,
            core_aliases,
            core_tokens,
            collapsed_aliases: auto_search::dedupe_strings(collapsed_aliases),
            collapsed_core_aliases: auto_search::dedupe_strings(collapsed_core_aliases),
            season_num,
            named_season,
            named_parts,
            own_season_words: named_season.iter().map(i32::to_string).collect(),
            aliases,
            anchors,
            entry_names: Vec::new(),
            franchise_words: HashSet::new(),
            franchise_glued: HashSet::new(),
            franchise: None,
        }
    }

    /// `own_season_words` when a release's season is the series' own:
    /// the season its names give, or (#303) the TVDB season a split part
    /// counts in. "JoJo's Bizarre Adventure - S06E08" is Steel Ball Run
    /// 2nd - 3rd STAGE by its tag alone, the way `Mushoku Tensei -
    /// S03E11` is the third season.
    fn own_season_words_for(&self, season_hint: Option<i32>) -> Option<&HashSet<String>> {
        let season = season_hint?;
        let numbering = self.series.numbering();
        let split_season = numbering.reading == numbering::Reading::Absolute
            && numbering.tag_season == Some(season);
        (self.named_season == Some(season) || split_season).then_some(&self.own_season_words)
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
        self.entry_names = names;
        if !name_texts.is_empty() || !franchise_names.is_empty() {
            self.anchors = release_title::SeriesAnchors::new(
                &[&self.aliases[..], &name_texts, &franchise_names].concat(),
            )
            .with_specials_as_episodes(!media::is_tv_format(&self.series.format));
        }
        self
    }

    fn with_franchise(mut self, franchise: Option<Arc<identify::Franchise>>) -> Self {
        self.franchise = franchise;
        self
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

    /// Whether the release's show name still has a word left once the
    /// series' own words are taken out: `Death Note The Musical` for
    /// Death Note, `Toaru Majutsu no Index II` for the first series. The
    /// search gate's rule (`auto_search::names_more_than_the_series`),
    /// episode titles after the name excepted there. Such a release
    /// holds the alias and is not the series.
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
    /// the season's own `S2 - 04`.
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
                || (parsed.title.special && named(&self.side_season_bases)))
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

    /// What keeps a release that names no episode from being this
    /// one-episode entry's one release, if anything. A series' disc
    /// release names no episode either (`[Asenshi] Little Witch Academia
    /// [BD 810p AAC]` is the 25-episode series, and the 2013 film has the
    /// same name), so not when another entry of the franchise fits the
    /// title as well. The franchise says nothing of a library row it does
    /// not hold (two entries AniList does not relate, or a row with no
    /// cached detail): there, not when such a row holds several episodes
    /// and is named by the title exactly, by as much of it
    /// (`alias_reach`), in a year the title does not rule out. And a
    /// series with its OVA (`Show + OVA`) is a pack.
    ///
    /// One rule for RSS, autobrr and the searches
    /// (`resolve_episode_numbers`, [`WholeEntry`]).
    fn whole_entry_refusal(
        &self,
        parsed: &ParsedRelease,
        item_view: &ItemView<'_>,
        all_meta: &[SeriesMeta],
    ) -> Option<WholeEntryRefusal> {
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
fn collapsed_runs<'a>(
    words: &'a [String],
    collapsed: &'a str,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    (0..words.len()).filter_map(move |start| {
        if collapsed.is_empty() {
            return None;
        }
        let mut rest = collapsed;
        for (end, word) in words.iter().enumerate().skip(start) {
            rest = rest.strip_prefix(word.as_str())?;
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
        metas.push(
            SeriesMeta::from_series_with(row, extra)
                .with_detail(details.get(&row.id))
                // Empty, and no query, for a row with no franchise offset.
                .with_franchise_names(&auto_search::franchise_aliases_for_row(db, row).await),
        );
    }
    metas
}

/// What keeps a title that names no episode from being a one-episode
/// entry's one release (`SeriesMeta::whole_entry_refusal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WholeEntryRefusal {
    /// A series with its specials (`Show + OVA`): a pack.
    WithSpecials,
    /// Another entry of the franchise, or a library series outside it,
    /// can claim the title as well.
    Claimed(identify::Tie),
}

impl WholeEntryRefusal {
    /// For a report line and the log.
    pub fn reason(&self) -> String {
        match self {
            Self::WithSpecials => "a series with its specials".to_string(),
            Self::Claimed(tie) => format!("also {}", tie.title),
        }
    }
}

/// A film or one-episode entry and the library rows beside it, for the
/// search gate (`auto_search::GatePrecompute::with_whole_entry`): the
/// matcher's rule for a title that names no episode
/// (`SeriesMeta::whole_entry_refusal`), asked by a caller outside the
/// matcher. Loaded once per search of such an entry.
pub struct WholeEntry {
    /// The entry, then every other library row.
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
        let others = series::get_all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|other| Some(other.id) != own_id);
        let mut details = identify::cached_series_details(db).await;
        details.insert(entry.id, detail.clone());
        let rows: Vec<series::Series> = std::iter::once(entry).chain(others).collect();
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

    /// What keeps `title`, which names no episode, from being the
    /// entry's one release.
    pub fn refusal(&self, title: &str) -> Option<WholeEntryRefusal> {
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
        self.metas[0].whole_entry_refusal(&parsed, &item_view, &self.metas)
    }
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

    // PR 112 review #3 — hoist the master-flag check up to here
    // so an off install doesn't write a `rss_runs` row + two log
    // rows every 60s tick. The cheap config read is a single
    // SELECT; we eat that to honor the kill switch's intent
    // ("don't poll, don't make noise"). Returning the same
    // SyncSummary shape the inner function would for the
    // master-off branch keeps callers' summary parsing stable.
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

/// multi-rss commit F — fan out across every enabled source and
/// return the merged `Vec<RssItem>`. Each item carries its own
/// `RssSource` attribution (set by the per-source fetch helper)
/// so the rest of `sync_once_inner` is feed-source-blind on the
/// hot path.
///
/// Per-source error isolation: a failing source logs + writes its
/// `last_poll_error` row but doesn't poison the rest of the
/// fan-out. The success path writes `last_polled_at` +
/// `last_item_count` so the Settings UI's status chips reflect
/// the most recent run.
///
/// Sources fetched (in the order their items land in the merged
/// vec — relevant for the cross-source dedup tiebreak: first
/// occurrence wins):
///   1. Nyaa (when `cfg.rss_enabled` is on),
///   2. each `indexers` row with `enabled=1 AND rss_enabled=1`,
///   3. each `direct_rss_feeds` row with `enabled=1`.
///
/// The order matches the plan's "Nyaa is the protected hot path"
/// invariant — Nyaa's items go in first so a release surfaced on
/// both Nyaa and an indexer attributes to Nyaa for grab routing,
/// matching the v1 behavior.
/// Whether the built-in Nyaa feed is polled: the Nyaa card's RSS toggle
/// (`rss_enabled`, with the older `disable_nyaa_rss` opt-out still
/// honored) and the card's master switch. Indexer and direct feeds
/// have their own per-row flags; `rss_master_enabled` above them all.
pub fn nyaa_rss_enabled(cfg: &config::Config) -> bool {
    cfg.nyaa_enabled && cfg.rss_enabled && !cfg.disable_nyaa_rss
}

/// Whether the scheduled sync runs: the switch for all RSS
/// (`rss_master_enabled`, General). The loop used to ask `rss_enabled`,
/// the Nyaa card's own box, so with Nyaa's feed off no indexer or direct
/// feed was polled on schedule while System showed auto sync as on.
pub fn scheduled_sync_enabled(cfg: &config::Config) -> bool {
    cfg.rss_master_enabled
}

async fn fetch_all_sources(
    state: &AppState,
    cfg: &config::Config,
    has_music_series: bool,
    indexer_categories: &[i32],
) -> Vec<RssItem> {
    let mut items: Vec<RssItem> = Vec::new();

    // 1. Nyaa — gate on `cfg.rss_enabled` (legacy v1 flag, plan
    //    decision #8 keeps its semantics) AND `!cfg.disable_nyaa_rss`
    //    (Nyaa-specific opt-out for users who only
    //    want indexer-RSS / direct-RSS feeds polled). Master flag
    //    has already been honored at the sync_once_inner top.
    if nyaa_rss_enabled(cfg) {
        let (nyaa_items, failed) = fetch_feeds(cfg.allow_non_english, has_music_series).await;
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

    // 2. Indexer-RSS — every torznab/newznab indexer with
    //    `rss_enabled = 1`. Each fetch runs `Indexer::search()`
    //    with empty `q` against `?t=tvsearch&cat=<what the library
    //    needs>` (`indexers::rss_categories`: anime, plus Movies or
    //    XXX when a tracked series would search them), narrowed by
    //    the caps or replaced by the row's override inside the
    //    client, and short-circuits on the existing rate-limit
    //    cooldown state machine in `services/indexers/torznab/client.rs`.
    let indexer_rows = crate::models::indexers::list_rss_enabled(&state.db)
        .await
        .unwrap_or_default();
    let indexer_snapshot = state.indexers.read().await.clone();
    for row in &indexer_rows {
        // Look up the live `Arc<dyn Indexer>` from the in-memory
        // cache so we don't re-instantiate the reqwest client per
        // tick. The cache is rebuilt on every indexer upsert (see
        // commit G's cache-invalidation hook), so a freshly-flipped
        // `rss_enabled` row is reachable on the next tick.
        let live = indexer_snapshot.iter().find(|i| i.id() == row.id).cloned();
        let Some(indexer) = live else {
            // DB has the row but cache is stale — log + skip.
            logger::debug(
                &state.db,
                LogCategory::Rss,
                "Indexer-RSS poll: live indexer cache missing row; will pick up after next rebuild",
                &format!("indexer_id={}", row.id),
            )
            .await;
            continue;
        };
        match crate::services::indexers::fetch_indexer_rss(&*indexer, indexer_categories).await {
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
                // Opportunistic IndexerDown notification with per-id
                // 1h dedup. Suppress the cooldown shape since that's
                // the upstream's own rate-limit signaling and not an
                // "indexer is down" condition the user needs paged
                // about — once the cooldown lifts, the next tick
                // either succeeds (no event) or returns a real error
                // (real event). The string-prefix match here mirrors
                // the project-wide tag-prefix error convention; the
                // exact prefix is set in
                // `services/indexers/torznab/client.rs`'s 429 path.
                if !err.starts_with("Indexer rate-limited") {
                    crate::services::notifications::emit_indexer_down(state, row.id, &err).await;
                }
            }
        }
    }

    // 3. Direct feeds — every `direct_rss_feeds` row with
    //    `enabled = 1`. `feed::fetch_user_feed` already stamps
    //    `RssSource::UserFeed { id, name }` per the source we
    //    pass in. Each feed gets its own poll-metrics row write
    //    so the Settings UI's chip is accurate per-feed.
    let direct_rows = crate::models::direct_rss_feeds::list_enabled(&state.db)
        .await
        .unwrap_or_default();
    for row in &direct_rows {
        let source = RssSource::UserFeed {
            id: row.id,
            name: row.name.clone(),
        };
        match feed::fetch_user_feed(&row.url, source).await {
            Ok(fetched) => {
                let count = fetched.len() as i32;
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

    // multi-rss commit F — master kill switch. Off short-circuits
    // before any fetch fires; the supervised-task loop stays alive
    // so flipping the master back on takes effect within one tick
    // (no restart needed). Per the plan's truth table, the master
    // overrides every per-source flag.
    //
    // PR 112 review #3 — the outer `sync_once` already
    // short-circuits on the master flag before writing a
    // `rss_runs` row, so this branch is defense-in-depth (covers
    // a future caller that bypasses `sync_once`). The cheap
    // re-read is acceptable for the redundancy.
    if !cfg.rss_master_enabled {
        return Ok(SyncSummary {
            items_seen: 0,
            matched: 0,
            grabbed: 0,
            skipped: 0,
            detail: "RSS master switch is off; no sources polled".to_string(),
        });
    }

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
    let mut gates = Gates::load(state, &cfg, &tracked).await;
    // SeaDex, gated as the searches gate it: looked up only when the
    // `seadex_enabled` switch or a SeaDex Custom Format asks for it,
    // and the built-in bonus only when no such CF owns that number.
    // Scoring waits until every item has been through the gates, so
    // the lookup covers only series with an item about to be scored
    // and is one batched request for all of them
    // (`auto_search::seadex_hashes_for_rss`).
    let (seadex_needs_lookup, seadex_boost_enabled) = auto_search::seadex_gates(&cfg, &gates.cfs);
    let no_seadex_hashes: HashSet<String> = HashSet::new();

    // PR 112 review #5 — pre-load every direct feed's
    // `download_client_id` pin into a HashMap so the per-item
    // grab dispatcher resolves in-memory rather than firing one
    // SELECT per direct-fed item. The fan-out's `list_enabled`
    // call already pulled these rows from the DB; we re-query
    // here so the snapshot is fresh at grab time (a feed pin
    // edited mid-tick still gets honored). Single SELECT vs
    // N×items.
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

    // One SELECT instead of N: pre-load every previously-grabbed
    // (item_key, source, source_id) triple so the per-item dedup
    // check is an in-memory HashSet lookup rather than a round-
    // trip per feed item. Multi-rss commit F: scoped variant pins
    // per-source so a SubsPlease item with `guid=12345` doesn't
    // collide with an unrelated Nyaa item that happens to share
    // the GUID.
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

    for item in items {
        items_seen += 1;
        let item_key = build_item_key(&item);
        let (src_str, src_id) = source_dedup_key(&item.source);
        // `hashless_item_key` is `item_key` again for an item with no
        // hash, and for one that has a hash the key its grab was stored
        // under before the hash was read out of the magnet.
        if grabbed_hashes.contains(item_key.as_str())
            || already_grabbed.contains(&(hashless_item_key(&item), src_str.to_string(), src_id))
        {
            // Counted, never recorded: the `grabbed` row is this
            // check's own tombstone and the log's record of the grab.
            // Writing "skipped" over it dropped the item from
            // `already_grabbed`, so every second sync grabbed it again
            // for as long as it stayed in the feed.
            skipped += 1;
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
            SeriesMatch::Shared { winner, other } => {
                skipped += 1;
                let reason = format!(
                    "Fits {other} as well, also in the library | {}",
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

        // Automatic paths take a release only when its title names the
        // series (a title or alias contained verbatim, or the same words);
        // a token-overlap match is left for interactive search.
        //
        // The check reads the winner `best_series_match` picked by its
        // season- and episode-adjusted score, on purpose. When that
        // winner is inexact and an exact match sits lower, the exact one
        // is the series the release fits worse (a season-less entry for
        // a `S2` release, a wrong episode range); grabbing it there would
        // be the wrong-season misgrab the adjustments exist to prevent.
        // Dropping the item is the safe answer, and the sequel-variant
        // aliases (`SeriesMeta::from_series`) keep the right season exact
        // in the common case.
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

        // The group filter, monitoring, the file on disk and what is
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
    // The Custom Format minimum, as the automatic search applies it
    // (`apply_cf_seadex_overlay`): a release whose Custom Format total is
    // under it is not taken, whatever else it scores. Read here, where
    // the SeaDex hashes a SeaDex Custom Format needs are in.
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

    // Each logical item's candidates, best first, the items in the order
    // the feeds listed them. The best one that can be grabbed is: a
    // blocklisted release, one no client resolves for, or one the client
    // refuses gives way to the next. The winner used to be fixed here
    // and the rest refused for their lower score before it was known to
    // be grabbable, so a blocklisted release that outscored the others
    // kept its episode from being grabbed at every sync.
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

    // No client at all. Per-item dispatch routing happens inside the
    // grab loop via `resolve_dispatch_for_item`. This asked for the
    // torrent default, so a setup with SABnzbd alone had every item
    // refused here before its own routing was tried.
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

        // The feed's own `<nyaa:infoHash>` first (`parse_feed` has
        // validated it): a `.torrent` link, which is preferred over
        // the magnet and is all Nyaa's feed carries, names no hash, and
        // a grab recorded without one skips the client's and
        // `record_grab`'s hash dedup and hash-keyed post-processing.
        let mut info_hash = if cand.item.info_hash.is_empty() {
            crate::services::nyaa::extract_hash(&grab_url)
        } else {
            cand.item.info_hash.clone()
        };
        // multi-rss commit F — resolve the dispatch client per-item
        // based on the source's pin (Nyaa pin / indexer pin /
        // direct-feed pin). A pin pointing at a deleted client
        // returns None — record the per-item rejection without
        // shutting down the whole sync (other items in this tick
        // may have valid pins).
        let Some((client, dispatch_client_id)) =
            resolve_dispatch_for_item(state, &cfg, &cand.item, &direct_feed_pins).await
        else {
            skipped += 1;
            let reason = format!(
                "No download client resolves for source {} | {}",
                cand.item.source.label(),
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
        };
        // No hash in the feed or in a magnet: read it from the .torrent,
        // as the autobrr receiver does. Recorded without one, the grab
        // could only be found in the client by name, which a single-file
        // torrent named after its file never matches, and it was marked
        // removed while it downloaded. Torrent clients only: fetching an
        // NZB can count against an indexer's daily grab limit. A link
        // that can't be read goes on without a hash, as before. One that
        // was read and holds no torrent is not sent: the client answers
        // Ok, adds nothing, and the item was recorded as grabbed and
        // never tried again.
        if info_hash.is_empty() && client.protocol() == "torrent" {
            use crate::services::torrent_file::ReleaseLink;
            let no_torrent = match crate::services::torrent_file::read_release_link(&grab_url).await
            {
                ReleaseLink::Torrent(hash) => {
                    info_hash = hash;
                    None
                }
                ReleaseLink::Unread => None,
                ReleaseLink::NoRelease => {
                    Some("The link is a web page, neither a torrent nor an NZB")
                }
                ReleaseLink::Nzb => {
                    Some("The link is an NZB, and its download client takes torrents")
                }
            };
            if let Some(why) = no_torrent {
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
        // use the returning-id variant so SAB grabs persist
        // their `nzo_id` instead of the pre-computed BT-style hash.
        // For BT clients the returned id equals `info_hash` (default
        // impl), no behavior change.
        // Misgrab guardrails: the blocklist wins over RSS matching. A
        // release the sweep removed (or the user failed) is never
        // re-grabbed from a feed, by hash or by exact title.
        if crate::models::grabbed_torrents::is_blocklisted_release(
            &state.db,
            cand.found.series.id,
            &info_hash,
            &cand.item.title,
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
        // The row first, then the client (`AheadGrab`): a process that
        // dies between the two leaves a grab that is found again, not a
        // download nobody knows about.
        let ahead = crate::models::grabbed_torrents::AheadGrab::write(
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
            },
        )
        .await;
        // Removed while the sync ran: nothing could record the grab.
        if ahead.series_gone() {
            skipped += 1;
            continue;
        }
        match client.add_torrent_returning_id(&grab_url, &info_hash).await {
            Ok((_outcome, canonical_id)) => {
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
                // Record for post-processing. Persist the canonical
                // id returned by the client (BT: matches info_hash;
                // SAB: nzo_id) so post-processing's match-by-hash
                // works for both.
                let ep_list: Vec<i32> = cand.found.resolved_eps.iter().copied().collect();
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
                // Tag rows only with a grab behind them: this one's own
                // row, or the pending grab of this series the release
                // already is.
                let recorded = grab_id.is_some()
                    || crate::models::grabbed_torrents::join_pending_grab(
                        &state.db,
                        &canonical_id,
                        cand.found.series.id,
                        &ep_list,
                        false,
                    )
                    .await
                    .is_some();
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
                    // path. Nyaa and a direct feed have no indexer row.
                    let source_indexer = match &cand.item.source {
                        RssSource::Indexer { id, .. } => Some(*id),
                        RssSource::Nyaa | RssSource::UserFeed { .. } => None,
                    };
                    crate::services::download_client::stamp_seed_rules(
                        &state.db,
                        &*client,
                        gid,
                        &canonical_id,
                        source_indexer,
                    )
                    .await;
                    // Issue #118 — fire `Grabbed`. RSS path doesn't
                    // run a scoring pass (feed → match-by-title is
                    // direct), so `score = None`. Indexer attribution
                    // is the source's name: indexer-RSS rows carry an
                    // indexers-table id we resolve via the cache;
                    // direct user-feed rows surface their feed name
                    // verbatim; Nyaa-direct stays None.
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
                // Reuse the pre-disk classification computed earlier
                // during the upgrade gate (stashed on the pending
                // candidate). Saves a second DB + potential HTTP round
                // trip per grabbed item.
                let classification = &cand.classification;
                for ep_num in ep_list.iter().filter(|_| recorded) {
                    // RSS items don't carry size info in the feed — the
                    // grab history row starts at 0 and post-processing
                    // fills it in with the actual imported file size at
                    // import time. For batches, every per-episode row
                    // of the pack carries the same pack-total zero here
                    // until post-processing refines to per-file size.
                    //
                    // `is_batch` is threaded through from the RSS item
                    // so episode_grab_history.is_batch correctly flags
                    // rows that came from a pack. Older comments here
                    // asserted RSS feeds only surface single-episode
                    // releases — that's no longer true: RSS now handles
                    // batches (see the evaluate_candidate batch branch)
                    // and the flag feeds the Needs Review UI and the
                    // post-processing sibling-routing safety net.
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

                // Grab-time sibling detection for batch grabs — without
                // this, a Monogatari-batch that actually contains
                // Owarimonogatari files has its per-sibling grab_history
                // rows transiently attributed to the parent series until
                // post-processing's import-time safety net re-routes
                // them. Files end up in the right folder either way,
                // but the series page reads grab history for progress
                // display so the UI looked wrong in the meantime.
                //
                // Only runs on batch grabs with a positive provider_id
                // (AniList-sourced series). Jikan-fallback series with
                // synthetic negative ids can't walk AL relations to
                // discover siblings, so auto_expand isn't useful there.
                // The `tokio::spawn` is fire-and-forget with a 180s
                // metadata wait inside — the RSS sync cycle finishes
                // long before this completes.
                if cand.item.is_batch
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
                        // Cache-only detail lookup: if metadata hasn't
                        // been cached yet (unusual for a series the
                        // user has added) we fall back to letting
                        // post-processing handle sibling routing at
                        // import time.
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
/// once: for a sweep's every feed item, or for one pushed release
/// (`judge_push`). One set of checks for both, since the autobrr
/// receiver had none of them: it grabbed a push for an unmonitored
/// episode, for one already on disk, and for one already downloading.
struct Gates<'a> {
    state: &'a AppState,
    cfg: &'a config::Config,
    /// One compiled Custom Format snapshot for the whole pass, so every
    /// item is scored against the same profile.
    cfs: Arc<Vec<crate::services::custom_formats::CompiledCustomFormat>>,
    /// Upgrade policy for the on-disk gate: quality cutoff, proper
    /// policy, and the Custom Format cutoff / increment.
    policy: source::UpgradePolicy,
    /// The private trackers' ids, for the upgrade gate: RSS replaced a
    /// file from one whatever the series' own box said, which only the
    /// daily upgrade search honored.
    private_trackers: HashSet<i64>,
    /// Anchors the revision window.
    now_secs: i64,
    /// The grabs that were there when the rest of this was read, for the
    /// look right before each grab.
    grabs_seen: GrabsSeen,
    bd_only: bool,
    all_meta: Vec<SeriesMeta>,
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
    /// Full pre-disk classification of the release (filename layer,
    /// group map, temporal, and the description body when ambiguous),
    /// computed once and reused by the grab's tag rows.
    classification: ClassificationResult,
}

impl<'a> Gates<'a> {
    async fn load(
        state: &'a AppState,
        cfg: &'a config::Config,
        tracked: &[series::Series],
    ) -> Gates<'a> {
        // The client the queue is read from: the built-in Nyaa's (the
        // torrent default unless the Nyaa card names another). Every
        // grab still pending is read from the database, whichever
        // client it went to.
        let queue_client = state
            .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
            .await
            .map(|(client, _)| client);
        let grabs_seen = GrabsSeen::read(&state.db, None).await;
        let all_meta = series_metas(&state.db, tracked).await;
        let history = load_canonical_history(&state.db, queue_client.as_deref(), &all_meta).await;
        Gates {
            state,
            cfg,
            cfs: state.custom_formats.read().await.clone(),
            policy: source::UpgradePolicy::from_config(cfg),
            private_trackers: crate::services::indexers::private_tracker_ids(&state.indexers).await,
            now_secs: crate::services::datetime::now_unix(),
            grabs_seen,
            bd_only: quality::FinishedSeriesMode::from_str(&cfg.finished_series_quality)
                == quality::FinishedSeriesMode::BdOnly,
            all_meta,
            history,
            disk_cache: HashMap::new(),
            monitored_cache: HashMap::new(),
            quality_tags_cache: HashMap::new(),
        }
    }

    /// Every check between "the title names this series exactly" and
    /// scoring. `Err` is the reason the release is not taken, as the
    /// decision log words it.
    async fn judge(&mut self, item: &RssItem, found: &MatchResult) -> Result<Accepted, String> {
        let db = &self.state.db;
        // A film or one-episode entry, and a title that names no episode
        // and that a series of the same name can claim as well. Read as
        // no episode it was refused further down, unless it was titled
        // as a pack: `[MiniMTBB] Little Witch Academia S1 (BD 1080p)`,
        // the series' first season, went to the film as a finished
        // entry's pack with nothing on disk.
        if found.resolution_mode == CLAIMED_BY_ANOTHER {
            return Err("Names no episode and could be a series of the same name".to_string());
        }
        // #330 — The series' group filter: its own "Only grab from
        // groups" list, else the strict Preferred Group list, and the
        // Blocked Group list (a group the series' own list names passes
        // it). Before the switch this gate treated any non-empty
        // Preferred Group list as strict; the migration turned the
        // switch on for installs that had one.
        if let Err(refusal) =
            GroupFilter::new(self.cfg, &found.series.only_groups).check(&item.group)
        {
            return Err(refusal.reason(&item.group));
        }

        // A special (`OVA 01`, `- SP1`) of a TV series is not one of its
        // episodes. The interactive picker is the way to grab one; the
        // import then files it under Specials.
        if media::is_tv_format(&found.series.format) && media::is_special_release(&item.title) {
            return Err("Special release of a TV series".to_string());
        }

        let monitored_eps = if let Some(cached) = self.monitored_cache.get(&found.series.id) {
            cached.clone()
        } else {
            let values: HashSet<i32> =
                monitoring::get_monitored_episode_numbers(db, found.series.id)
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
            let files = own_season::read_files(
                db,
                found.series.id,
                i64::from(found.series.episodes.unwrap_or(0)),
                media::scan_series_folder(&self.cfg.media_root, &found.series.folder_name).await,
            )
            .await;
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
        // Classify the incoming release once per item using the full
        // pre-disk pipeline (filename + group-map + temporal +
        // description-body-when-ambiguous).
        //
        // Description-body fetching inside `classify_release` is
        // already self-gated: clean L1+L3+L4 verdicts skip the HTTP
        // entirely; ambiguous items fetch once and cache via
        // `nyaa_description_cache` so downstream (scoring, grab) hits
        // the cache.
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
        // unknown source passes). RSS read the setting for a pack's
        // score alone and queued the WEB-DL the search had just refused.
        if self.bd_only
            && matches!(
                found.series.status.as_str(),
                "FINISHED" | "FINISHED_AIRING" | "CANCELLED"
            )
            && !source::passes_bd_only_filter(&classification)
        {
            return Err("Not a BluRay release, and finished series take BluRay only".to_string());
        }
        // The release's own Custom Format total, compared against the
        // on-disk file's inside the upgrade gate. Same evaluator call
        // `score_candidate` makes; RssItem carries no size, so Size
        // specs stay unmatched on this side too. Both sides are scored
        // without SeaDex, as the sweep scores them
        // (`upgrade::judge_release_for_episode`): the file on disk
        // carries no hash to look up, so a pick on the incoming side
        // only would tilt every comparison.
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

        // What is already downloading, then Sonarr's queue check: the
        // gate above judged disk files only. The item itself queued at
        // this revision or a later one, or another queued release that
        // holds some of its episodes, keeps it out. A lower revision of
        // the item queued while the episode is not on disk is the `v1`
        // downloading when its `v2` posts: the release would replace it
        // at import, so the rules for a file apply here too
        // (`judge_queued_revision`).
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

        Ok(Accepted {
            new_episode_count: decision.new_episode_count,
            is_upgrade: decision.is_upgrade,
            classification,
        })
    }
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
/// the Custom Format minimum. `indexer_id` is the push's indexer row,
/// when it matched one, for the private-tracker rule. `Err` is the
/// reason the push is not taken.
pub async fn judge_push(
    state: &AppState,
    cfg: &config::Config,
    title: &str,
    info_hash: &str,
    indexer_id: Option<i64>,
) -> Result<PushedGrab, String> {
    const NO_SERIES: &str = "no tracked series matched the release title";
    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    if tracked.is_empty() {
        return Err(NO_SERIES.to_string());
    }
    let mut gates = Gates::load(state, cfg, &tracked).await;
    let mut item = title_item(title);
    item.info_hash = info_hash.to_string();
    if let Some(id) = indexer_id {
        item.source = RssSource::Indexer {
            id,
            name: String::new(),
            kind: String::new(),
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
        SeriesMatch::Shared { other, .. } => {
            return Err(format!("Fits {other} as well, also in the library"));
        }
        SeriesMatch::None => return Err(NO_SERIES.to_string()),
    };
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
                history.insert_route(&route, &grab.torrent_name, all_meta);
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

/// Match a release title against every tracked series in the library
/// and return the best match's series id + resolved episode set, or
/// `None` if no series cleared the matcher's confidence threshold or the
/// winner's franchise gives the release to an entry the library doesn't
/// track (`identified_series_match`, the sweep's rule).
/// Used by the manual-search grab path (v1.3.0 plan item 6d) to
/// link grabs to existing library entries without re-implementing
/// the RSS matcher.
///
/// `is_batch` comes from the caller (the search UI already knows),
/// so we don't need to re-run `detect_batch` here. Returns the
/// resolved episode numbers so the grab recorder can populate
/// episode_grab_history correctly.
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
    // Synthetic RssItem for the matcher — `source` doesn't matter
    // here because this path is title-only matching for the
    // post-grab attribution helper, not a sync-time fetch.
    let fields = release_title::release_fields(title);
    let pseudo = RssItem {
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: fields.group,
        resolution: fields.resolution,
        is_batch,
        source: RssSource::Nyaa,
    };
    let found = identified_series_match(&pseudo, &all_meta).found()?;
    let eps: Vec<i32> = found.resolved_eps.iter().copied().collect();
    Some((found.series, eps))
}

/// A release the history holds for a logical item: its revision and
/// group, so a later revision of the same item can be judged against
/// the one already queued.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryRelease {
    pub revision: u32,
    pub group: String,
}

/// One release in flight and what it delivers.
#[derive(Debug)]
struct HistoryEntry {
    series_id: i64,
    /// Its episodes, numbered across the family as `logical_episode_key`
    /// numbers them. Empty for a pack that names no range, which holds
    /// its whole series.
    episodes: HashSet<i32>,
    release: HistoryRelease,
}

/// What is downloading or waiting to be imported, by series family: the
/// grabs still pending (`load_canonical_history`), what the client holds
/// that no grab accounts for, and what this sweep has sent. The revision
/// lives on the entry, so a `v2` is not swallowed as "already queued" by
/// its `v1` (`queued`) while the `v1` is still there to judge the `v2`
/// against (`lower_revision`, the queue check).
///
/// It used to be read from every title RSS ever grabbed (`rss_seen`),
/// whatever became of the grab. A grab that failed, was removed or was
/// flagged a misgrab then kept every other release of its episode out
/// for 30 days, and an imported one kept out the upgrade of its own
/// file, which is the file gate's to judge (`episode_is_upgradeable`).
#[derive(Debug, Default)]
struct CanonicalHistory {
    /// By series family (`MatchResult::family_key`).
    items: HashMap<String, Vec<HistoryEntry>>,
}

impl CanonicalHistory {
    fn insert(&mut self, found: &MatchResult, title: &str) {
        self.push(
            &found.family_key,
            found.series.id,
            logical_episodes(found).clone(),
            title,
        );
    }

    fn push(&mut self, family_key: &str, series_id: i64, episodes: HashSet<i32>, title: &str) {
        self.items
            .entry(family_key.to_string())
            .or_default()
            .push(HistoryEntry {
                series_id,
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
    /// A grab with no list (a pack that names no range, or one whose
    /// client has not answered yet) is read from its title, and holds
    /// its whole series when that names no episode either.
    fn insert_grab(
        &mut self,
        grab: &crate::models::grabbed_torrents::GrabbedTorrent,
        all_meta: &[SeriesMeta],
    ) {
        let Some(meta) = all_meta.iter().find(|m| m.series.id == grab.series_id) else {
            return;
        };
        let mut resolved: HashSet<i32> = grab.episode_numbers.iter().copied().collect();
        if resolved.is_empty()
            && let Some(found) =
                identified_series_match(&title_item(&grab.torrent_name), all_meta).found()
            && found.series.id == grab.series_id
        {
            resolved = found.resolved_eps;
        }
        self.push_resolved(meta, resolved, &grab.torrent_name, all_meta);
    }

    /// The files of a pending pack that go to another library series
    /// (`grabbed_torrent_series`, written by auto-expand once the client
    /// lists the pack's files): that series' own episodes, numbered as
    /// it numbers them. The grab's row names only the series the pack
    /// was grabbed for, so a routed episode read as not downloading and
    /// a single release of it was taken beside the pack. A route that
    /// lists no episode holds its whole series, as a pack does.
    fn insert_route(
        &mut self,
        route: &crate::models::grabbed_torrents::GrabSeriesRoute,
        title: &str,
        all_meta: &[SeriesMeta],
    ) {
        let Some(meta) = all_meta.iter().find(|m| m.series.id == route.series_id) else {
            return;
        };
        let resolved = route.episode_numbers.iter().copied().collect();
        self.push_resolved(meta, resolved, title, all_meta);
    }

    /// `push` for a series' own (relative) episodes: under its family,
    /// numbered across it.
    fn push_resolved(
        &mut self,
        meta: &SeriesMeta,
        resolved: HashSet<i32>,
        title: &str,
        all_meta: &[SeriesMeta],
    ) {
        let family = related_family(meta, all_meta);
        let canonical = canonical_absolute_numbers(meta, &family, &resolved);
        self.push(
            &canonical_family_key(&family),
            meta.series.id,
            if canonical.is_empty() {
                resolved
            } else {
                canonical
            },
            title,
        );
    }

    /// The entries that deliver exactly what `found` does.
    fn same_item(&self, found: &MatchResult) -> Vec<&HistoryEntry> {
        let episodes = logical_episodes(found);
        self.items
            .get(&found.family_key)
            .into_iter()
            .flatten()
            .filter(|held| {
                if episodes.is_empty() || held.episodes.is_empty() {
                    episodes.is_empty()
                        && held.episodes.is_empty()
                        && held.series_id == found.series.id
                } else {
                    held.episodes == *episodes
                }
            })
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
    /// its pack does. A pack that names no range holds every episode of
    /// its series. One sweep used to send three downloads for two
    /// episodes (`- 20`, `- 21`, `- 20-21`).
    fn overlaps(&self, found: &MatchResult) -> bool {
        let episodes = logical_episodes(found);
        self.items
            .get(&found.family_key)
            .into_iter()
            .flatten()
            .any(|held| {
                if episodes.is_empty() || held.episodes.is_empty() {
                    held.series_id == found.series.id
                        && !(episodes.is_empty() && held.episodes.is_empty())
                } else {
                    held.episodes != *episodes && !held.episodes.is_disjoint(episodes)
                }
            })
    }
}

/// A title as a feed item, for the matcher only: a queued torrent's
/// name or a grab's title.
fn title_item(title: &str) -> RssItem {
    let fields = release_title::release_fields(title);
    RssItem {
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: fields.group,
        resolution: fields.resolution,
        is_batch: fields.is_batch,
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

/// The within-sweep bucket: every release that delivers the same
/// logical item competes for one grab, a `v1` and its `v2` included
/// (`compare_candidates` prefers the higher revision at equal score).
/// The revision is deliberately not part of this key; it belongs to
/// the history (`CanonicalHistory`), where it keeps a later `v2` from
/// being swallowed as "already queued".
fn logical_bucket_key(cand: &PendingCandidate) -> String {
    logical_episode_key(&cand.found)
}

/// The episodes a release delivers, numbered across its family. Empty
/// when none resolved: a pack that names no range.
fn logical_episodes(found: &MatchResult) -> &HashSet<i32> {
    if found.canonical_abs_eps.is_empty() {
        &found.resolved_eps
    } else {
        &found.canonical_abs_eps
    }
}

/// The logical item a release delivers: series family and the episode
/// set. A pack and a single file holding the same episodes are one item,
/// so a sweep never grabs both. A pack that names no range is its
/// series' own item: keyed by nothing, every such pack in the library
/// shared one bucket and one sweep took one of them.
fn logical_episode_key(found: &MatchResult) -> String {
    let episodes = logical_episodes(found);
    if episodes.is_empty() {
        return format!("{}|series:{}|all", found.family_key, found.series.id);
    }
    format!("{}|{}", found.family_key, format_episode_set(episodes))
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
    // Scoring uses the coarse Source rank, so collapse any BluRay sub-tier
    // (bluray_remux/bluray_bdmv) back to plain BluRay here. Upgrade-detection
    // and anywhere else that needs the sub-tier already went through
    // `parse_cutoff_source` at their own call sites.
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
            crate::services::scoring::revision_bonus(media::parse_release_revision(&item.title))
    {
        score += delta;
    }

    // CF overlay — the auto-search and upgrade paths fold the user's
    // compiled Custom Formats into scoring at the equivalent layer; RSS
    // used to skip this and silently rank candidates by the heuristic
    // pieces above only. `total_cf_score_for_release` saturates the
    // sum across CFs so a 10k-magnitude TRaSH boost can't wrap to a
    // negative on overflow. RssItem doesn't carry size_bytes today, so
    // CFs with a Size spec (rare in TRaSH-anime) won't match — known
    // limitation, separable from this fix.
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

/// Decide whether an RSS candidate should be grabbed. `incoming` is
/// the pre-disk classification of the release (filename + group-map +
/// temporal + description-when-ambiguous) computed once by the caller
/// — passed in here for the upgrade gate and reused later by the
/// grab path for `episode_tags::record_grab`, so we only classify
/// each item once per cycle even when it reaches the grab stage.
///
/// Synchronous: no DB or HTTP inside this function. All the live
/// lookups happen in the caller before calling this. That also makes
/// the function unit-testable without a pool or mock client.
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
            // Pack-level decision: accept only when every episode in
            // the pack's *covered* range is either missing from disk
            // or a genuine upgrade over what's on disk. This matches
            // the behavior we'd want Sonarr-style — per-episode upgrade
            // evaluation — without the complication of selective-file
            // download in RSS, because `do_file_op` in post-processing
            // imports *every* file from the torrent folder and
            // `fs::rename`/`fs::copy`/`fs::hard_link` silently overwrite
            // on conflict. Grabbing a pack where even one covered
            // episode would be a sidegrade or downgrade means that
            // episode gets clobbered at import time — possibly with a
            // worse-quality version from a different group. So the
            // conservative rule is "every covered episode in the pack
            // must be actionable" (missing or upgradeable).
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

        // The pack's range is known and none of it is monitored. Only a
        // pack that names no range goes on to the finished-series path
        // below: `parsed_eps` is the monitored part of the range, so it
        // is empty here for a series set to None too, and that series
        // got the whole pack.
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
            // Finished-series batch with no parsed range. The convenience
            // path is: user adds an old series, a BD batch shows up,
            // grab it. But we can only grab blindly when nothing is on
            // disk — otherwise `do_file_op` in post-processing would
            // silently overwrite existing episodes with whatever the
            // batch contains, with no per-episode upgrade check
            // possible (the pack's episode range is unknown). Safer to
            // reject and let the user grab intentionally via manual
            // search when they have existing episodes.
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

/// Decide whether the release would upgrade the file on disk for
/// `ep`. `Err` carries the gate's reason (`source::judge_upgrade`),
/// `Ok` the kind of upgrade.
///
/// The multi-episode span rule (issue #246) runs first: a file holding
/// several episodes is only replaced by a release that covers every
/// one of them. The existing side is rehydrated from the tag row
/// (structured columns, else its release title), its revision and
/// group from the same row's release title and group, its Custom
/// Format total from the compiled set against that release title,
/// and its age from the file's mtime. A file with no tag row has no
/// known group, so a revision can never replace it (Sonarr's
/// "existing release group is unknown"), while quality and score
/// upgrades still can.
///
/// Caller is responsible for running the incoming classification once
/// per item (it's expensive enough — group-map DB lookup + potentially
/// a description fetch — that re-doing it per covered episode in a
/// batch would be wasteful).
fn episode_is_upgradeable(
    ep: &i32,
    parsed_eps: &HashSet<i32>,
    disk_files: &[media::EpisodeFile],
    incoming: &ClassificationResult,
    gate: &UpgradeGate<'_>,
    quality_tags: &HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    let Some(existing) = disk_files.iter().find(|f| f.holds(*ep)) else {
        // Not on disk: a new episode, not an upgrade. Callers never
        // ask about one, so any verdict here is unreachable in
        // practice; "unclassified" is the conservative one.
        return Err(source::UpgradeRejection::ExistingUnclassified);
    };
    if gate.unclear.contains(ep) {
        return Err(source::UpgradeRejection::SeasonUnclear);
    }
    if !gate.series_allows_upgrades {
        return Err(source::UpgradeRejection::SeriesUpgradesOff);
    }
    if gate.private_tracker_blocked {
        return Err(source::UpgradeRejection::PrivateTracker);
    }
    // A multi-episode file (issue #246) is only replaced by a release
    // that covers every episode it holds; the import would otherwise
    // retire the file and lose the rest (Sonarr's "same episodes" rule).
    if existing.is_multi_episode() && !existing.episodes().all(|e| parsed_eps.contains(&e)) {
        return Err(source::UpgradeRejection::SpanNotCovered);
    }
    let tag = quality_tags.get(ep);
    if tag.is_some_and(|t| t.manual_override) {
        return Err(source::UpgradeRejection::Pinned);
    }
    let existing_classification = auto_search::resolve_existing_classification(existing, tag);
    // A file with no tag row has no release title: no group (so no
    // revision) and no score. The renamed library file is not a
    // release title and is not scored. The group is read from the stored
    // title the way the incoming one is: a row written before
    // `release_fields` holds another reader's group.
    let (release_title, release_group, scorable) = match tag {
        Some(t) if !t.release_title.is_empty() => (
            t.release_title.as_str(),
            release_title::release_fields(&t.release_title).group,
            true,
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
        revision: media::parse_release_revision(release_title),
        release_group,
        cf_score: existing_cf_score,
        age_days: existing
            .modified_secs
            .map(|m| (gate.now_secs - m).max(0) / 86_400),
    };
    let candidate = source::UpgradeCandidate {
        classification: incoming,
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
/// season, episodes within the series' known count, then the oldest row.
type MatchTie = (bool, bool, bool, std::cmp::Reverse<i64>);

fn best_series_match(item: &RssItem, all_meta: &[SeriesMeta]) -> Option<MatchResult> {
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

    let mut best: Option<(f32, MatchTie, MatchResult)> = None;
    for meta in all_meta {
        let Some((score, tie, result)) = match_against(&parsed, &item_view, meta, all_meta) else {
            continue;
        };
        let better = match &best {
            None => true,
            Some((best_score, best_tie, _)) => {
                score > *best_score + f32::EPSILON
                    || ((score - *best_score).abs() <= f32::EPSILON && tie > *best_tie)
            }
        };
        if better {
            best = Some((score, tie, result));
        }
    }

    best.map(|(_, _, result)| result)
}

/// One row's match for a release: its season- and episode-adjusted
/// score and tie-break, or `None` below the bar.
fn match_against(
    parsed: &ParsedRelease,
    item_view: &ItemView<'_>,
    meta: &SeriesMeta,
    all_meta: &[SeriesMeta],
) -> Option<(f32, MatchTie, MatchResult)> {
    // `score_alias_overlap`, except that an alias in a title that names
    // more is another show's or another entry's (`names_more`): only
    // the words the two share count then.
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
    // that season, names the series exactly too (`named_by_season`).
    if !exact_alias && meta.named_by_season(parsed) {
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

    let siblings = related_family(meta, all_meta);
    let reading = parsed.title.for_series(&meta.anchors);
    // The release holds one of the row's own titles whole: its number
    // is the entry's own.
    let own_name = meta
        .own_names
        .iter()
        .any(|name| holds_whole_words(&parsed.normalized_title, name));
    let (resolved_eps, resolution_mode) = resolve_episode_numbers(
        parsed,
        &reading.episodes,
        meta,
        &siblings,
        own_name,
        &|| {
            meta.whole_entry_refusal(parsed, item_view, all_meta)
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
    let canonical_abs_eps = canonical_absolute_numbers(meta, &siblings, &resolved_eps);
    let family_key = canonical_family_key(&siblings);

    // #303 — A split part's own season is also the TVDB season its
    // offset counts in (`S06E07` for Steel Ball Run 2nd - 3rd STAGE).
    let numbering = meta.series.numbering();
    let own_season = |season: i32| {
        meta.season_num == Some(season)
            || (numbering.reading == numbering::Reading::Absolute
                && numbering.tag_season == Some(season))
    };
    let mut score = alias_score;
    if let Some(item_season) = parsed.season_hint {
        match meta.season_num {
            _ if own_season(item_season) => score += 0.55,
            Some(_) => score -= 0.45,
            // A series named by no season is its first: an item naming
            // season 2+ is another entry's, episodes or not (a pack with
            // none used to clear the bar and grab for a finished series).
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
    if !canonical_abs_eps.is_empty() {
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
    // own season, then episodes this series can place, then the oldest
    // row. List order used to decide. An explicit season tag is taken as
    // written, so a number past the series' known count (`S01E06` for
    // one-episode Steel Ball Run 1st STAGE, #303) places nothing: the row
    // that shares the alias and holds that episode wins the tie.
    let placed = !resolved_eps.is_empty()
        && meta
            .series
            .episodes
            .is_none_or(|total| resolved_eps.iter().all(|n| (1..=total).contains(n)));
    let tie = (
        exact_alias,
        parsed.season_hint.is_some_and(own_season),
        placed,
        std::cmp::Reverse(meta.series.id),
    );
    let result = MatchResult {
        series: meta.series.clone(),
        parsed: matched,
        resolved_eps,
        canonical_abs_eps,
        family_key,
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
    /// Another tracked series fits the release just as well: Sonarr's
    /// ambiguous release, which neither takes.
    Shared {
        winner: MatchResult,
        other: String,
    },
    None,
}

impl SeriesMatch {
    fn found(self) -> Option<MatchResult> {
        match self {
            SeriesMatch::Found(m) => Some(m),
            SeriesMatch::LooksLike { .. } | SeriesMatch::Shared { .. } | SeriesMatch::None => None,
        }
    }
}

/// `best_series_match`, then `identify` on the winner. When another entry
/// of the winner's franchise fits the release better, that entry takes it
/// if it is a tracked series the release also matches; otherwise nothing
/// does. Never a runner-up by score: the runner-up is the series the
/// release fits worse. When another tracked series fits it just as well
/// (a tie), neither takes it, as Sonarr rejects a release two library
/// series match.
fn identified_series_match(item: &RssItem, all_meta: &[SeriesMeta]) -> SeriesMatch {
    let Some(winner) = best_series_match(item, all_meta) else {
        return SeriesMatch::None;
    };
    let Some(franchise) = all_meta
        .iter()
        .find(|m| m.series.id == winner.series.id)
        .and_then(|m| m.franchise.as_ref())
    else {
        return SeriesMatch::Found(winner);
    };
    // The library row that is franchise entry `entry`, if any.
    let row_for = |entry: i64| {
        all_meta.iter().find(|m| {
            m.series.id != winner.series.id
                && (m.series.anilist_id == entry
                    || franchise
                        .entry(entry)
                        .and_then(|e| e.mal_id)
                        .is_some_and(|mal| m.series.anilist_id < 0 && m.series.mal_id == Some(mal)))
        })
    };
    let rival = match identify::identify_parsed(franchise, &winner.parsed.title) {
        identify::Verdict::Rival(rival) => rival,
        identify::Verdict::Ambiguous { entry, title } if row_for(entry).is_some() => {
            return SeriesMatch::Shared {
                winner,
                other: title,
            };
        }
        _ => return SeriesMatch::Found(winner),
    };
    let rival_row = row_for(rival.entry);
    if let Some(row) = rival_row {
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
        if let Some((_, _, result)) = match_against(&parsed, &item_view, row, all_meta) {
            return SeriesMatch::Found(result);
        }
    }
    SeriesMatch::LooksLike { winner, rival }
}

fn canonical_family_key(family: &[SeriesMeta]) -> String {
    let mut keys: Vec<String> = family
        .iter()
        .flat_map(|meta| meta.collapsed_core_aliases.iter().cloned())
        .filter(|value| !value.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .next()
        .unwrap_or_else(|| "unknownfamily".to_string())
}

fn canonical_absolute_numbers(
    meta: &SeriesMeta,
    family: &[SeriesMeta],
    resolved_eps: &HashSet<i32>,
) -> HashSet<i32> {
    if resolved_eps.is_empty() {
        return HashSet::new();
    }
    // #303 — A split part names no season, so the family adds nothing;
    // its own offset keeps its episode 1 apart from the earlier part's
    // (Steel Ball Run 2nd - 3rd STAGE's `- 02` and 1st STAGE's `- 01`
    // are two items, not one).
    let split = match numbering::OffsetSource::from_str(&meta.series.cumulative_offset_source) {
        numbering::OffsetSource::Split => meta.series.cumulative_prior_episodes.max(0),
        _ => 0,
    };
    let offset = family_offset_for(meta, family) + split;
    resolved_eps.iter().map(|ep| ep + offset).collect()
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

/// Four parallel views of an RSS item title — normalized, core-only,
/// and a collapsed (alphanumeric-only) variant of each — grouped so
/// `score_alias_overlap` can take a single bundle instead of six
/// positional `&str`/`&HashSet` args. Four `&str`s that happen to be
/// next to each other in a signature is exactly the kind of thing the
/// compiler can't protect you from at the call site.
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

/// The four parallel alias lists on a `SeriesMeta`, bundled together
/// for the same reason as `ItemView`: four `&[String]` args in a row
/// is a positional-swap hazard.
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
            // kana) counts anywhere in the title, as it always did.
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
/// BALL RUN JoJo's Bizarre Adventure". Any substring used to count, with
/// no word boundaries in the collapsed forms.
///
/// When the item names the season the series' own names give
/// (`own_season_words`), the entry's own names and the season's number
/// may be left over too: "Jujutsu Kaisen - S03E08" is inside "JUJUTSU
/// KAISEN Season 3: The Culling Game Part 1", "Mairimashita! Iruma-kun -
/// S04E23" inside "Mairimashita! Iruma-kun 4". A split part's TVDB season
/// (#303) opens it as well: "JoJos Bizarre Adventure S06E08" is Steel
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
/// "banana fish 01". Any substring used to count, so NANA took Banana
/// Fish. A needle that starts or ends in a character outside ASCII has
/// no word break to ask for on that side (kanji and kana run together).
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
        season_hint: title.season_hint(),
        name_part,
        season_bound,
        parse_mode,
        title,
    }
}

/// `MatchResult::resolution_mode` for a title that names no episode,
/// matched by a one-episode entry, that something else can claim as well
/// (`SeriesMeta::whole_entry_refusal`).
const CLAIMED_BY_ANOTHER: &str = "claimed_by_another";

/// The series-relative episodes `reading` (the title's episodes for
/// this series) holds. A season-bound claim (`S02E05`) is relative. An
/// unbound number past the series' absolute offset is absolute: the
/// offset is `cumulative_prior_episodes` when the PREQUEL walk or a
/// curated rule set it, else the episodes of the tracked seasons before
/// this one. A series named by its season (`2nd Season`) takes no
/// unbound number at or below that offset: `Show - 05` is the first
/// season's.
fn resolve_episode_numbers(
    parsed: &ParsedRelease,
    reading: &HashSet<i32>,
    meta: &SeriesMeta,
    family: &[SeriesMeta],
    own_name: bool,
    nothing_else_claims: &dyn Fn() -> bool,
) -> (HashSet<i32>, &'static str) {
    // #303 — Under a single absolute reading (a split part) every number
    // counts on from the earlier parts, the TVDB season the split counts
    // in included (`S06E07`); only a tag of another season counts within
    // it.
    let numbering = meta.series.numbering();
    let absolute = numbering.reading == numbering::Reading::Absolute
        && meta.series.cumulative_prior_episodes > 0;
    let tag = numbering::season_tag(&parsed.title);
    if let Some(item_season) = parsed.season_hint {
        match meta.season_num {
            _ if absolute && numbering.tag_season == Some(item_season) => {}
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
        // A film or a one-episode entry is one release, and that release
        // names no episode: it is the entry's episode 1, as the grab
        // side records it (`grab_commit::grab_episode_list`). Not a
        // trailer or a creditless ending, which name the entry and are
        // not it. Not a title a series of the same name can claim, or
        // one that is the series with its OVA
        // (`SeriesMeta::whole_entry_refusal`): that is nothing of the
        // entry's, a pack of it included (`Gates::judge`). And not a
        // pack nothing else claims, whose rules are the pack's own.
        let title = &parsed.title;
        let single = media::EntryShape::of(&meta.series.format, meta.series.episodes).is_single();
        if !single || title.extra || title.half_episode || title.special {
            return (HashSet::new(), "unresolved");
        }
        if !nothing_else_claims() {
            return (HashSet::new(), CLAIMED_BY_ANOTHER);
        }
        return if title.is_batch() {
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
        if tag.is_some() && tag != numbering.tag_season {
            return (reading.clone(), "explicit_season");
        }
    } else {
        if parsed.season_bound {
            return (reading.clone(), "explicit_season");
        }
        if parsed.season_hint.is_some() {
            return if fits(reading) {
                (reading.clone(), "season_hint_relative")
            } else {
                (HashSet::new(), "season_hint_abs_miss")
            };
        }
    }
    // #303 — The series' own offset reads the way its numbering says:
    // AniList numbering never maps, and a split part (absolute only)
    // takes no bare number at or below its offset, the way a season-
    // named sequel never has.
    let (offset, absolute_only) = if meta.series.cumulative_prior_episodes > 0 {
        match numbering.reading {
            numbering::Reading::Relative => (0, false),
            numbering::Reading::Absolute => (numbering.offset, true),
            numbering::Reading::Either => (numbering.offset, false),
        }
    } else {
        (family_offset_for(meta, family), false)
    };
    if offset > 0 && first > offset {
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
    let canonical_abs_str = found
        .map(|m| format_episode_set(&m.canonical_abs_eps))
        .unwrap_or_else(|| "none".to_string());
    let series_label = found.map(|m| m.series.title.as_str()).unwrap_or("none");
    let explicit_season = parsed
        .season_hint
        .map(|v| v.to_string())
        .unwrap_or_else(|| "none".to_string());
    let resolution_mode = found.map(|m| m.resolution_mode).unwrap_or("none");
    let family_key = found.map(|m| m.family_key.as_str()).unwrap_or("none");
    format!(
        "series={} | family={} | group={} | batch={} | season={} | rel={} | abs={} | resolved={} | canonical_abs={} | score={} | parse={} | mode={} | core={}",
        series_label,
        family_key,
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
        canonical_abs_str,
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
