//! One parser for anime release titles and file names.
//!
//! `parse` reads a title into a [`ParsedTitle`]: release group, CRC, year,
//! resolution, seasons, the episode claim, specials / extras / half
//! episodes, revision, and the keywords that make a release a pack. It
//! needs no series knowledge. Callers then ask for a reading:
//!
//! - [`ParsedTitle::is_batch`]: is this a multi-episode pack.
//! - [`ParsedTitle::release_episodes`]: the episodes the title itself
//!   names. A bare number right after the title is never one of them.
//! - [`ParsedTitle::for_series`]: the episodes for a known series. A bare
//!   number right after the series' own name counts here, and a number
//!   inside that name (`Mob Psycho 100`) never does.
//!
//! The rule order is load-bearing; see this crate's `AGENTS.md`.

mod anchors;
#[cfg(test)]
mod corpus;
pub mod file_mode;
#[cfg(test)]
mod fixed;
mod lexer;
mod normalize;
mod rules;
mod vocab;

use std::collections::{BTreeSet, HashSet};

pub use anchors::{ExtraNumber, SeriesAnchors};
pub use file_mode::ReleaseRevision;
pub use normalize::{VIDEO_EXTENSIONS, fold};
pub use rules::dual_names;
pub use vocab::roman_value;

/// Ranges wider than this name no slots (`1-1000` mega-batches); the
/// release is still a batch.
pub const MAX_EXPANDED_RANGE: i32 = 200;

/// Which rule found the episode claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRule {
    /// `S01E05`, `S01E01-E02`, `1x05`.
    Tag,
    /// The number after a ` - ` (or `_-_`).
    Dash,
    /// `E05`, `EP05`, `Ep 05`.
    EpisodePrefix,
    /// `Episode 05`, `#05`, `第05话`, `04 of 12`.
    EpisodeWord,
    /// `OVA 01`, `SP01`, `Specials 01-02`.
    SpecialNumber,
    /// `[03]`, `[08v2]`, `(01-12)`, `[01-12 Fin]`.
    Bracket,
    /// A bare range in the title text: `01-25`, `1100-1104`.
    BareRange,
    /// A season marker then a bare number: `S2 05`, `2nd Season 05`, `II 05`.
    MarkerNumber,
}

/// What the title says about episodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeClaim {
    /// Set when a season marker is bound to these numbers (`S01E05`,
    /// `S2 - 04`). Without one, the numbers may be absolute.
    pub season: Option<i32>,
    pub first: i32,
    pub last: i32,
    /// A non-contiguous list (`Episode 27,69,76`); empty otherwise.
    pub list: Vec<i32>,
    pub rule: ClaimRule,
    /// A range written the way a file name writes one: glued to its
    /// operator, two digits or more on each side (`05-06`, not `05 - 06`
    /// or `5-6`). Always true for a single episode.
    pub tight: bool,
    /// The range's operator is glued to both numbers (`5-6`, `05-06`),
    /// not spaced (`05 - 06`). Always true for a single episode.
    pub glued: bool,
    /// The range opened on a zero-padded title number before its dash
    /// (`Show 01 - 119`): a file name's own episode is the dash's, and so
    /// is a title's when the number is the series' name's
    /// ([`ParsedTitle::is_one_episode_of`]).
    pub opens_before_dash: bool,
}

impl EpisodeClaim {
    pub fn spans_several(&self) -> bool {
        self.last > self.first || self.list.len() > 1
    }

    /// Every episode the claim names, up to [`MAX_EXPANDED_RANGE`].
    pub fn episodes(&self) -> HashSet<i32> {
        if !self.list.is_empty() {
            return self.list.iter().copied().collect();
        }
        if self.last - self.first > MAX_EXPANDED_RANGE {
            return HashSet::new();
        }
        (self.first..=self.last).collect()
    }
}

/// Season facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seasons {
    /// Explicit season numbers. One for a single season; several for a
    /// multi-season pack (`S01-S04`, `S1+S2+S3`). From an `SxxEyy` tag
    /// when there is one.
    pub numbers: Vec<i32>,
    /// `Part N` / `P2` / `Vol N` of a season.
    pub part: Option<i32>,
    /// The part a bracket writes right behind its season (`(Season 1 Part
    /// 2)`, `(Season 1 | Part 02)`), where the brackets say one: an uploader's
    /// name for the pack, which an episode's own `Part 2` is not. `None` for
    /// a pack of several (`[Season 1 Part 1 + 2]`).
    pub noted_part: Option<i32>,
    /// The parts of the first list of them (`Part 1+2+3`, `Part 1 & Part
    /// 2`), which `part` can come before (`Part 6 - Stone Ocean (Part
    /// 1+2)`). Empty when the title lists none.
    pub parts: Vec<i32>,
    /// `part` is a disc volume's number (`S03 Vol.02`), not a part the
    /// season was split in.
    pub part_is_volume: bool,
    /// `numbers` came only from a `Part` / `Cour` hint (`Part 2 - 03`),
    /// with no explicit season marker.
    pub hint_only: bool,
    /// A top-level part marker right before a bracket (`Series Cour 2
    /// (WEB 1080p)`), which names a pack even without a season.
    pub part_pack: bool,
    /// A lone `S01` outside brackets, where an indexer adds one of its own.
    pub loose_first: bool,
}

/// What a title goes on with right after its name
/// ([`ParsedTitle::beside_name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BesideName {
    Number(i32),
    Words,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedTitle {
    pub group: Option<String>,
    /// CRC32 from a bracket, uppercased.
    pub hash: Option<String>,
    /// Best-effort primary title text: the first alternate, markers and
    /// subtitles cut (a search query's shape).
    pub title: Option<String>,
    /// Everything the title says about which show it is: markers,
    /// subtitles and alternates kept, up to the episode or the metadata
    /// (`Kimetsu no Yaiba - Yuukaku-hen`).
    pub series_title: Option<String>,
    /// The opening bracket's text, when it was read as the show's name for
    /// want of any other (`[Oshi No Ko] Season 2 - S01E01`). A reader that
    /// knows more, such as the folder, may take it for a group after all.
    pub bracketed_name: Option<String>,
    pub year: Option<i32>,
    /// The year written beside the show's name (`Show (2023) - 05`, `Show
    /// 2016 01-12`, `[Show][2026][05]`, `Show S01 [2024-2025]`): when that
    /// show or season aired. Never a year inside the metadata (`[BD
    /// 2019]`, `(Channel 2013 Restored)`) or a date (`[2019.12.03]`),
    /// which `year` may be.
    pub name_year: Option<i32>,
    /// `name_year` is a lone year behind a film the title lists after its
    /// seasons or episodes (`Show S01-S04 + Film 2025`): the film's, or
    /// the whole pack's (`Show Season Collection + Movie 2013`).
    pub name_year_after_film: bool,
    /// The year the span ends in when `name_year` starts one (`Show
    /// (1998-2013)`): a pack of everything of the name in between.
    pub name_year_end: Option<i32>,
    /// A span of years wherever the title writes it, metadata before it or
    /// not (`[JAP-ENG] Show [2004-2005]`, `[Complete] (2011-2015)`): from its
    /// first year to the latest one in the title (`(1989-1990) + OVA
    /// (1992)`). A disc or a post has one year, so nothing that began after
    /// the span is in the pack.
    pub year_span: Option<(i32, i32)>,
    /// Vertical resolution (1080 for `1080p` or `1920x1080`).
    pub resolution: Option<u32>,
    pub seasons: Seasons,
    /// The title calls its season the last and gives no number for it
    /// (`The Final Season`, `最终季`), in the name or a note beside it.
    /// Which season that is, only the show's entries can say.
    pub final_season: bool,
    /// The part of it the title names right after those words.
    pub final_season_part: Option<i32>,
    pub episodes: Option<EpisodeClaim>,
    /// A bare number right after the title (`[EA]Dark_Gathering_24_`,
    /// `Mob Psycho 100 (BD)`). Only series context can say whether it is
    /// an episode or part of the name, so no reading without one uses it.
    pub ambiguous_number: Option<i32>,
    /// The number or the words right after the name that `series_title`
    /// leaves out and that are not the title's episode claim (`Show 2
    /// 1080p`, `Show (2013) Other Show S01`): the entry's own number, an
    /// episode's, or the rest of another name.
    pub beside_name: Option<BesideName>,
    /// What the title writes past its name after each ` | ` or ` / ` outside
    /// brackets (`Show S01 (1080p) | Other Name`), as written.
    pub alternates: Vec<String>,
    /// A fraction written where the name ends or an episode goes (`Burn
    /// the Witch - #0.8`), as written. `series_title` stops before it: a
    /// recap's number or the entry's own name, which only the names of the
    /// franchise can say.
    pub fraction: Option<String>,
    /// The padded number `series_title` stops at right before a lone `S01`
    /// (`Digimon Adventure 02 S01`), as written: an episode, or the last
    /// word of the show's name. Only the show's names can say which.
    pub number_before_tag: Option<String>,
    /// The release is a special (`OVA 01`, `- OVA`, `S00E05`, `... OVA`).
    /// What that means is decided by the series' format.
    pub special: bool,
    /// A pack that includes specials (`01-13+OVA`, `S01 + OVAs`).
    pub includes_specials: bool,
    /// A pack of the show's films and nothing of the show itself (`Show -
    /// Movies`, `Show Movie 1~3`), and not a series with its films (`S01 +
    /// Movies`).
    pub only_films: bool,
    /// Creditless OP/ED, PV, CM, preview, trailer, menu.
    pub extra: bool,
    /// A half episode or recap (`- 07.5`, `07_5`, `S01E07.5`, `Ep07.5`,
    /// `S01E07 5 Recap`).
    pub half_episode: bool,
    pub revision: ReleaseRevision,
    /// `Batch`, `Complete`, `全集`, a movie collection.
    pub batch_keyword: bool,
    /// `END`, `Fin`, `完` somewhere in the title.
    pub end_marker: bool,
    /// A bracketed end marker (`[Fin]`, `[01-12 Fin]`).
    pub bracketed_end: bool,
    /// The release is a movie (not a pack that includes one).
    pub movie: bool,
    /// A movie's place among its show's (`Movie 02`, `The Movie 9`), the
    /// first of several (`Movies 2 3 4 5`). No episode number.
    pub film: Option<i32>,
    /// A volume range (`Vol 01-02`): a pack whose numbers are not episodes.
    pub volume_range: bool,
    /// An airing span (`[1983-1984]`): with no episode claim, a whole-run pack.
    pub year_range: bool,
    /// The title names one video file.
    pub single_file: bool,
    /// `special` rests only on a marker ending the title text, which a
    /// series named that way vetoes (see [`ParsedTitle::is_special_for`]).
    special_from_title_word: bool,
    /// The title text ends in a special marker and an indexer's `S01`
    /// (`OAD S01 - 01 ~ 08`). Kept apart from `special`, which would hand
    /// a series' pack of specials to the film or one-episode OVA of its
    /// name: a TV series alone reads this, through
    /// [`ParsedTitle::is_special_for`].
    tagged_special: bool,

    /// The number that opens the name, where it reads as a library file's
    /// episode (`1075 - 20 Years Worth of Prayers!`, `rules::episode_slot`).
    /// Only a file name's reading uses it, and only when the series' names
    /// don't say the number is theirs (`86 - Eighty Six`).
    leading_number: Option<i32>,
    /// The dash's episode where `episodes` is an episode mark before it
    /// (2 in `Episode 23 - The Origin of Blind Obedience - 2`): the one to
    /// read where the mark is part of the show's name (`Monster #8 - 5`).
    dash_past_mark: Option<EpisodeClaim>,
    /// The other numbers written before the one `episodes` reads (23 in
    /// `Show - 23 The Origin of Blind Obedience - 2`,
    /// `rules::numbers_before`).
    earlier_numbers: Vec<rules::EarlierNumber>,
    /// The same for `dash_past_mark`.
    numbers_before_dash: Vec<rules::EarlierNumber>,
    anchor_words: Vec<anchors::Word>,
    /// Alternate names written beside the main one (see
    /// [`ParsedTitle::name_zones`]).
    name_notes: Vec<String>,
    /// The note of them that carries the name on
    /// ([`NameZones::carried_on`]).
    carried_on: Option<String>,
}

/// Where a title names its show, for readers that compare names: the
/// main name's alternates and the notes beside them. The episode's own
/// title is in neither.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct NameZones {
    /// `series_title` split at its ` / ` alternates (a ` | ` reads as one
    /// too): `86 Part 2 | 86 Eighty-Six Part 2` is two names.
    pub names: Vec<String>,
    /// Bracketed alternate names (`(Demon Slayer)`, the other title
    /// brackets of a bracket-only title), the words that go on after one
    /// (`Show (Other Name) - Long Road`) and a ` | ` tail after the
    /// metadata. Weaker than a name: they only break ties, or finish a
    /// name the main one starts.
    pub notes: Vec<String>,
    /// The words of `notes` that go on after a bracketed alternate name.
    /// They say more of which show it is, where a bracket may only write
    /// its name another way.
    pub carried_on: Option<String>,
}

/// The episodes a release holds for one series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesReading {
    pub episodes: HashSet<i32>,
    pub via: ReadingSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadingSource {
    /// The title's own episode claim.
    Structural,
    /// A bare number right after the series' name.
    AfterName,
    /// Nothing the series could place.
    None,
}

pub fn parse(title: &str) -> ParsedTitle {
    rules::parse(title)
}

/// Whether `text` is season or part markers and nothing else (`Season 2`,
/// `Final Season Part 2`): it says which season, never which show.
pub fn is_season_words(text: &str) -> bool {
    rules::is_season_words(text)
}

/// What a release source stores beside a title, from one parse: the
/// group (empty when none), the resolution as bare digits (`"1080"`,
/// empty when none) and the batch flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFields {
    pub group: String,
    pub resolution: String,
    pub is_batch: bool,
}

pub fn release_fields(title: &str) -> ReleaseFields {
    release_fields_of(parse(title))
}

/// [`release_fields`] from a reading the caller already has.
pub fn release_fields_of(parsed: ParsedTitle) -> ReleaseFields {
    ReleaseFields {
        is_batch: parsed.is_batch(),
        resolution: parsed
            .resolution
            .and_then(resolution_tier)
            .map(|r| r.to_string())
            .unwrap_or_default(),
        group: parsed.group.unwrap_or_default(),
    }
}

/// The standard tier (480, 576, 720, 1080, 2160) a height falls in, with
/// `Resolution::from_dimensions`' bounds: `540` is the 480 tier, `1036` /
/// `1040` the 1080 tier.
pub fn resolution_tier(height: u32) -> Option<u32> {
    match height {
        2000.. => Some(2160),
        1000.. => Some(1080),
        700.. => Some(720),
        560.. => Some(576),
        460.. => Some(480),
        _ => None,
    }
}

/// The season a series name advertises (`2nd Season`, `Season 3`,
/// `Made in Abyss III`, `Part 2`), read the way a release title is, plus a
/// Roman numeral before a subtitle colon (`DanMachi IV: Fuka Shou`), which
/// release titles do not read. For AniList titles and aliases.
pub fn season_marker(name: &str) -> Option<i32> {
    parse(name)
        .season_hint()
        .filter(|s| *s > 0)
        .or_else(|| rules::roman_before_colon(name).map(|n| n as i32))
}

/// [`season_marker`], except a season read only from a `Part N` / `Cour N`
/// (`seasons.hint_only`): "Made in Abyss: Mezameru Shinpi Part 2" is a
/// movie's second part, not season 2. A name that is all brackets, as disc
/// releases are called, is read by the bracket that names the show
/// (`[BDMV][Mob Psycho 100 II][Vol.1-Vol.6 Fin]`): in any other one a
/// numeral is an alternate title's.
pub fn named_season(name: &str) -> Option<i32> {
    let parsed = parse(name);
    match parsed.season_hint().filter(|s| *s > 0) {
        Some(_) if parsed.seasons.hint_only => None,
        Some(season) => Some(season),
        None => season_marker(name).or_else(|| {
            let show = parsed.series_title.as_deref()?;
            let unread = parsed.seasons.numbers.is_empty() && show != name;
            unread.then(|| season_marker(show))?
        }),
    }
}

/// What a name writes right behind its season tag, which can say of itself
/// which episode the tag means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BesideTag {
    /// The number in a bracket of its own: 52 in `S02E27 (052)`.
    pub number: Option<i32>,
    /// The episode's title, up to a bracket or the metadata: `Pan is Born`
    /// in `S02E03 Pan is Born 1080p`. Empty when there is none.
    pub title: String,
}

pub fn beside_tag(name: &str) -> BesideTag {
    rules::beside_tag(name)
}

/// Every season the name of a disc, or of a folder of them, says is in it:
/// [`named_season`]'s, each one of a box (`Show S1+S2 [BDMV]`, `Season 1 &
/// 2`) and a disc tag's (`Show.S02D01`). For a reader that must not miss
/// one. A release's title is not read so: one disc is no season pack.
pub fn disc_seasons(name: &str) -> BTreeSet<i32> {
    // In a release's title `{...}` is a note nothing is read from. A box can
    // say its seasons there: `[BDMV] El-Hazard {Season 1-2} (US)`.
    let name = &name.replace('{', "(").replace('}', ")");
    let mut seasons = parse(name).seasons;
    if seasons.hint_only {
        seasons.numbers.clear();
    }
    let unread = rules::disc_seasons(name).into_iter().map(|n| n as i32);
    seasons
        .numbers
        .into_iter()
        .chain(named_season(name))
        .chain(unread)
        .filter(|season| *season > 0)
        .collect()
}

impl ParsedTitle {
    /// A multi-episode pack: a batch keyword, a claim spanning several
    /// episodes (unless the title names one file), a season or volume
    /// pack with no episode claim, an airing span (`[1983-1984]`) with no
    /// claim, or a bracketed end marker with no claim.
    /// A movie, an extras release, or a single file is never a season pack.
    pub fn is_batch(&self) -> bool {
        // One video file is never a pack, whatever its name says
        // (`Doraemon Movies 2020 - ....mkv`).
        if self.extra || self.single_file {
            return false;
        }
        if self.batch_keyword {
            return true;
        }
        if let Some(claim) = &self.episodes {
            return claim.spans_several();
        }
        // A movie is one release, unless several seasons come with it
        // (`Season 1-5 + Embers of Fire Movie`).
        if self.movie && self.seasons.numbers.len() < 2 || self.half_episode {
            return false;
        }
        if self.volume_range || self.year_range {
            return true;
        }
        // An OVA of season 2 is one special, not a season pack; season 0
        // is the specials season, so `S00 Specials` is a pack.
        if self.special && self.seasons.numbers != [0] {
            return false;
        }
        if !self.seasons.numbers.is_empty() && (!self.seasons.hint_only || self.seasons.part_pack) {
            return true;
        }
        self.bracketed_end
    }

    /// Whether the release names no episode slot of its own: a special,
    /// an extra, or a half episode.
    pub fn names_no_slot(&self) -> bool {
        self.special || self.extra || self.half_episode
    }

    /// The episodes the title names, with no series knowledge.
    pub fn release_episodes(&self) -> HashSet<i32> {
        if self.names_no_slot() {
            return HashSet::new();
        }
        self.episodes
            .as_ref()
            .map(EpisodeClaim::episodes)
            .unwrap_or_default()
    }

    /// Whether the title names a season other than `expected`: never when
    /// it names none; a multi-season pack conflicts only when `expected`
    /// is outside it. An expected season of 0 is read as 1. Season 0 is
    /// the specials season, never a conflict (`S00E01` of an OVA entry, a
    /// TV special): what a special means is the series' format's call.
    pub fn conflicts_with_season(&self, expected: i32) -> bool {
        let expected = expected.max(1);
        self.seasons.numbers.iter().any(|&n| n > 0) && !self.seasons.numbers.contains(&expected)
    }

    /// One or more disc volumes (`Vol 2`, `Vol 01-02`): a pack of some of a
    /// season's episodes, and nothing says which.
    pub fn is_of_volumes(&self) -> bool {
        self.volume_range || self.seasons.part_is_volume
    }

    /// Whether the title's only season is 0 (`S00E01`), where TVDB files a
    /// show's specials. It is a place in the show's numbering and not a
    /// name, so whose number it is depends on where the entry is filed
    /// (`identify::takes_season_zero`); `OVA 01` is the format's call.
    pub fn is_season_zero(&self) -> bool {
        self.seasons.numbers == [0]
    }

    /// Whether the release is a sequel ([`ParsedTitle::names_a_sequel`])
    /// and season `expected` of the series `anchors` name is the first (0,
    /// a series named by no season, is read as 1). Not for a series whose
    /// own name says "sequel" the same way: AniList calls an announced
    /// season `Kingdom (Zoku-hen)`.
    pub fn is_sequel_to(&self, expected: i32, anchors: &SeriesAnchors) -> bool {
        expected <= 1 && !anchors.say_sequel() && self.names_a_sequel()
    }

    /// Whether a note beside the name says the release is a sequel, and not
    /// which (`Houkago Shounen Hanako-kun (Zoku-hen) - 02`): some season
    /// after the first, though its episodes count from 1 and a group may tag
    /// it `S01`. A pack of several seasons can hold the first.
    pub fn names_a_sequel(&self) -> bool {
        self.seasons.numbers.len() < 2
            && self
                .name_notes
                .iter()
                .any(|note| vocab::is_sequel_note(note))
    }

    /// What one file's name holds, the import's question: the episode
    /// claim (a loose range keeps its first number, a run longer than
    /// [`file_mode::MAX_FILE_SPAN`] is no file), else a bare number right
    /// after the title (a file name has no series context to doubt it),
    /// never an extra, a half episode or a bare special. A number that
    /// opens the name comes before both (`leading_number`).
    pub fn file_span(&self) -> Option<file_mode::EpisodeSpan> {
        if self.extra || self.half_episode {
            return None;
        }
        if let Some(n) = self.leading_number
            && !self.special
        {
            return Some(file_mode::EpisodeSpan::single(None, n));
        }
        if let Some(claim) = &self.episodes {
            if claim.opens_before_dash {
                return Some(file_mode::EpisodeSpan {
                    season: None,
                    first: claim.last,
                    last: claim.last,
                    special: self.file_special(),
                    marked_season: None,
                });
            }
            let first = claim.list.first().copied().unwrap_or(claim.first);
            // A loose range keeps its first number for a tag or `Episode
            // 5-6` (no follow-set), or a spaced pair (`- 05 - 06`, the dash
            // slot's own number). A glued malformed run in any other slot
            // (`- 5-10`) names no file. A run longer than one file holds is
            // a pack.
            let keeps_first =
                matches!(claim.rule, ClaimRule::Tag | ClaimRule::EpisodeWord) || !claim.glued;
            let last = if !claim.list.is_empty() || claim.last < first {
                first
            } else if !claim.tight {
                if !keeps_first {
                    return None;
                }
                first
            } else if claim.last - first + 1 > file_mode::MAX_FILE_SPAN {
                // A tag keeps its own episode (`S01E01-02-1080`); any other
                // over-long run names no file.
                if claim.rule != ClaimRule::Tag {
                    return None;
                }
                first
            } else {
                claim.last
            };
            // Only a tag names a file's season: the import and the scanner
            // read `S3 - 01` as a relative episode with no season. A part
            // stated beside the marker may be what the number counts in.
            let tagged = claim.rule == ClaimRule::Tag;
            return Some(file_mode::EpisodeSpan {
                season: claim.season.filter(|_| tagged),
                first,
                last,
                special: self.file_special(),
                marked_season: claim
                    .season
                    .filter(|_| !tagged && self.seasons.part.is_none()),
            });
        }
        // `Chihayafuru 2 - OVA - ...`: a bare special names no episode,
        // and the title's own number is not one.
        if self.special {
            return None;
        }
        self.ambiguous_number.map(|n| file_mode::EpisodeSpan {
            season: None,
            first: n,
            last: n,
            special: self.file_special(),
            marked_season: None,
        })
    }

    /// What a series' names say about a file name's bare reading `plain`
    /// (the episode the name reads without them):
    /// `None` when they say nothing (no name found, the episode came from
    /// a marked claim such as a dash or a tag, or nothing readable follows
    /// the name), `Some(Some(n))` for the number right after the name
    /// (`[EA]Kaiju_No_8_08_` is 8; `One Piece 151 - 100 Million Man!` is
    /// 151, whatever the dash's number), `Some(None)` when the number is the
    /// name's own (`Mob Psycho 100 (BD)`, a bare range or marker number
    /// written only inside the name).
    pub fn name_reading(&self, anchors: &SeriesAnchors, plain: i32) -> Option<Option<i32>> {
        if anchors.is_empty() {
            return None;
        }
        match &self.episodes {
            Some(c)
                if matches!(c.rule, ClaimRule::BareRange | ClaimRule::MarkerNumber)
                    && anchors.name_holds_numbers(&self.anchor_words, &[c.first, c.last]) =>
            {
                Some(None)
            }
            Some(_) => anchors
                .contested_slot_after_name(&self.anchor_words)
                .map(Some),
            None => {
                if let Some(n) = anchors
                    .episode_after_name(&self.anchor_words)
                    .or_else(|| anchors.contested_slot_after_name(&self.anchor_words))
                {
                    return Some(Some(n));
                }
                // `[EA]Fruits_Basket_2019_05_`, `K Project 05`: the name is
                // found but the number is not the name's; the plain reading
                // stands. `Mob.Psycho.100.Reigen` (a residual reading) is.
                anchors
                    .name_holds_numbers(&self.anchor_words, &[plain])
                    .then_some(None)
            }
        }
    }

    /// Whether the number this name reads as its episode counts a disc's
    /// extras for the series `anchors` names: `Show - Interview 4`, but not
    /// `Show - 05 - Interview 2` (the first number) nor a tag (`S00E01 -
    /// Omake 1`).
    pub fn extra_number(&self, anchors: &SeriesAnchors) -> ExtraNumber {
        let words = &self.anchor_words;
        match (&self.episodes, self.ambiguous_number) {
            (Some(claim), _) => match claim.rule {
                ClaimRule::Tag => ExtraNumber::No,
                ClaimRule::Bracket => self
                    .series_title
                    .as_deref()
                    .map_or(ExtraNumber::No, |t| anchors.title_counts_extras(t)),
                _ => {
                    let first = claim.list.first().copied().unwrap_or(claim.first);
                    anchors.number_counts_extras(words, first, false)
                }
            },
            (None, Some(n)) => anchors.number_counts_extras(words, n, true),
            (None, None) => ExtraNumber::No,
        }
    }

    /// Whether the number counts a disc's extras and is no episode of the TV
    /// series `anchors` names. Never for an entry of another format, which
    /// can be those extras under a name of its own, nor for a series with
    /// no names to compare.
    pub fn numbers_an_extra_of(&self, anchors: &SeriesAnchors) -> bool {
        anchors.name_a_tv_series() && self.extra_number(anchors) == ExtraNumber::Certain
    }

    /// Whether the number is that of a film of the TV series `anchors` names
    /// (`Show - Movie 01`): no episode by [`Self::numbers_an_extra_of`], but
    /// no disc's extra either.
    pub fn numbers_a_film_of(&self, anchors: &SeriesAnchors) -> bool {
        let several = |w: &anchors::Word| w.text == "movies";
        self.numbers_an_extra_of(anchors) && (self.movie || self.anchor_words.iter().any(several))
    }

    /// Whether the release is a pack of the films of the TV series `anchors`
    /// names, with nothing of the series in it.
    pub fn is_the_films_of(&self, anchors: &SeriesAnchors) -> bool {
        self.only_films && anchors.name_a_tv_series()
    }

    /// Whether an untagged episode number is followed by nothing but the
    /// label of an extra made of that episode (`- 18 Storyboards`).
    pub fn label_follows_number(&self) -> bool {
        let tagged = matches!(&self.episodes, Some(claim) if claim.rule == ClaimRule::Tag);
        !tagged && anchors::ends_on_a_labeled_number(&self.anchor_words)
    }

    /// Whether the name is only an extra's label and number, with no show
    /// in it (`Interview 04.mkv`).
    pub fn names_only_an_extra(&self) -> bool {
        anchors::opens_on_extra_label(&self.anchor_words)
    }

    /// Whether a file name's episode is one of two numbers, and the series'
    /// names say which (`One Piece 151 - 100 Million Man!`, `Mob Psycho 100
    /// - 12 Title`, `Monster #8 - 5`).
    fn names_settle_it(&self) -> bool {
        self.dash_past_mark.is_some() || self.anchor_words.iter().any(|w| w.contested_slot)
    }

    /// The episode claim for a series: the dash's where every episode mark
    /// before it is part of the series' name.
    fn claim_for(&self, anchors: &SeriesAnchors) -> Option<&EpisodeClaim> {
        self.dash_past_mark
            .as_ref()
            .filter(|_| anchors.hold_the_marks(&self.anchor_words))
            .or(self.episodes.as_ref())
    }

    /// Whether the number read may not be the file's episode, for a caller
    /// about to delete the file. An earlier number can be the episode instead,
    /// unless it stands where the series' name has it: an episode mark before
    /// a dash's number (`Show E5 - Title - 10`), or any other number (`Show -
    /// 23 The Origin of Blind Obedience - 2`, `Show (23) Title #2`). Which of
    /// the two it is, the name does not say: `Show - 800 Million - 05` is the
    /// same shape. And a mark that is part of the series' name says nothing
    /// (`Marginal#4 - 07 Title`).
    pub fn may_be_another_episode(&self, anchors: &SeriesAnchors) -> bool {
        let words = &self.anchor_words;
        let name_holds_marks = anchors.hold_the_marks(words);
        let others = if self.dash_past_mark.is_some() && name_holds_marks {
            &self.numbers_before_dash
        } else {
            let by_dash = self
                .episodes
                .as_ref()
                .is_some_and(|c| c.rule == ClaimRule::Dash);
            let read_off_the_name = (0..words.len())
                .any(|at| words[at].claimed_mark && anchors.holds_the_mark(words, at));
            if by_dash && !name_holds_marks || read_off_the_name {
                return true;
            }
            &self.earlier_numbers
        };
        // The show's own where it stands as a name writes it, unless the file
        // writes it more often than the name does (`3-gatsu no Lion - 03 Title
        // - 2`, where `3-gatsu` is a word).
        others.iter().any(|n| {
            let text = n.value.to_string();
            let in_words = words.iter().filter(|w| w.num.is_none() && w.text == text);
            let alone = others.iter().filter(|other| other.value == n.value);
            alone.count() + in_words.count() > anchors.times_written(n.value)
                || !anchors.hold_the_number(words, n)
        })
    }

    /// The same title for a known series: its claim ([`Self::claim_for`]),
    /// and no leading number where the series' names say that number is the
    /// show's, or that the show's name comes after it (`02 - Show - 5`).
    fn read_for(mut self, anchors: &SeriesAnchors) -> Self {
        self.episodes = self.claim_for(anchors).cloned();
        if self
            .leading_number
            .is_some_and(|n| anchors.write_number(n) || anchors.are_written_in(&self.anchor_words))
        {
            self.leading_number = None;
        }
        self
    }

    /// A file name's special flag: a marker that is part of the title
    /// before the first dash (`Kekkon Special - 01`) is the name.
    fn file_special(&self) -> bool {
        self.special && !self.special_from_title_word
    }

    /// The title's name zones: the main name's alternates and the notes
    /// beside them.
    pub fn name_zones(&self) -> NameZones {
        let names = self
            .series_title
            .as_deref()
            .map(|t| {
                t.split(" / ")
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        NameZones {
            names,
            notes: self.name_notes.clone(),
            carried_on: self.carried_on.clone(),
        }
    }

    /// The single season the title names, if exactly one.
    pub fn season_hint(&self) -> Option<i32> {
        match self.seasons.numbers.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    /// Whether the release is a special for a known series: a trailing
    /// `Special` / `OVA` that belongs to the series' own name is not one.
    pub fn is_special_for(&self, anchors: &SeriesAnchors) -> bool {
        if self.special && !self.special_from_title_word {
            return true;
        }
        (self.special || self.tagged_special) && !anchors.name_ends_in_marker(&self.anchor_words)
    }

    /// A release that names the show and nothing of what it holds: no
    /// episode, season, special, extra or movie, and not one video file
    /// (`[UTW] Angel Beats! [BD][h264-720p AC3]`). Over the AnimeTosho
    /// corpus such titles held four or more files 68% of the time and one
    /// file 19%, so only the interactive batch list offers one (its grab
    /// opens the file picker), never the automatic batch grab. A number the
    /// series' own name holds is no episode (`Mob Psycho 100 (BD)`). Any
    /// other bare number is something the title names (`Mob Psycho 100 3
    /// [BD]` is the third season's pack).
    pub fn is_unnumbered_pack_for(&self, anchors: &SeriesAnchors) -> bool {
        let special = self.is_special_for(anchors) && !anchors.specials_are_episodes();
        let bare_number_is_the_names = self
            .ambiguous_number
            .is_none_or(|n| anchors.name_holds_numbers(&self.anchor_words, &[n]));
        bare_number_is_the_names
            && !self.is_batch()
            && !self.single_file
            && !self.movie
            && !self.extra
            && !self.half_episode
            && !special
            && self.seasons.numbers.is_empty()
            && self.for_series(anchors).episodes.is_empty()
    }

    /// Whether the pack the title seems to be is one episode of the series
    /// `anchors` name: `Digimon Adventure 02 - 25` is a range (`Naruto 051 -
    /// 100`) until the series' name is known to end in that `02`. A range
    /// from 1, or one its title calls a batch, stays one: a name can end in
    /// `01` (AniList has "Digimon Adventure 01"), and `01 - 54` is a pack.
    ///
    /// [`ParsedTitle::is_batch`] knows no series, so a reader that does
    /// asks this beside it.
    pub fn is_one_episode_of(&self, anchors: &SeriesAnchors) -> bool {
        !self.batch_keyword
            && self.episodes.as_ref().is_some_and(|claim| {
                claim.opens_before_dash
                    && claim.first > 1
                    && anchors.padded_name_before(&self.anchor_words, claim.first, claim.last)
            })
    }

    /// The episodes for a known series: the title's own claim (unless a
    /// bare range, marker number or episode mark belongs to the name, or
    /// the range opens on the name's own number), else a bare
    /// number right after the longest alias found word for word. A
    /// special names no episode of a TV series; for any other format
    /// its number is the episode.
    pub fn for_series(&self, anchors: &SeriesAnchors) -> SeriesReading {
        let special = self.is_special_for(anchors) && !anchors.specials_are_episodes();
        if self.extra || self.half_episode || special {
            return SeriesReading {
                episodes: HashSet::new(),
                via: ReadingSource::None,
            };
        }
        // A bare range or marker number in the title text can be the
        // series' own (`Tatsuki Fujimoto 17-26`); the name vetoes it.
        if let Some(claim) = self.claim_for(anchors)
            && !(matches!(claim.rule, ClaimRule::BareRange | ClaimRule::MarkerNumber)
                && anchors.name_holds_numbers(&self.anchor_words, &[claim.first, claim.last]))
        {
            return SeriesReading {
                episodes: if self.is_one_episode_of(anchors) {
                    HashSet::from([claim.last])
                } else {
                    claim.episodes()
                },
                via: ReadingSource::Structural,
            };
        }
        match anchors.episode_after_name(&self.anchor_words) {
            Some(ep) => SeriesReading {
                episodes: HashSet::from([ep]),
                via: ReadingSource::AfterName,
            },
            None => SeriesReading {
                episodes: HashSet::new(),
                via: ReadingSource::None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BesideName, roman_value, season_marker};

    #[test]
    fn a_series_name_advertises_its_season() {
        assert_eq!(season_marker("Kusuriya no Hitorigoto 2nd Season"), Some(2));
        assert_eq!(season_marker("Shingeki no Kyojin Season 3 Part 2"), Some(3));
        assert_eq!(season_marker("Made in Abyss III"), Some(3));
        assert_eq!(season_marker("Mob Psycho 100 II"), Some(2));
        assert_eq!(season_marker("[Oshi no Ko] 2nd Season"), Some(2));
        assert_eq!(season_marker("86: Eighty Six Part 2"), Some(2));
        assert_eq!(season_marker("青之箱 第二季"), Some(2));
        // A title's own number, a lone Part 1 and no marker name no season.
        assert_eq!(season_marker("Chihayafuru 2"), None);
        assert_eq!(season_marker("Steins;Gate 0"), None);
        assert_eq!(season_marker("Kimetsu no Yaiba: Yuukaku-hen"), None);
        assert_eq!(season_marker("Lupin III: Part 6"), Some(6));
    }

    /// Real Nyaa titles with the `S01` Prowlarr's and Jackett's Nyaa add,
    /// for Sonarr, to a name that states no season. After a special marker
    /// it is no season of a TV series.
    #[test]
    fn a_season_one_tag_after_a_special_marker_is_a_tv_series_special() {
        for (title, names) in [
            (
                "[Erai-raws] Shingeki no Kyojin OAD S01  - 01 ~ 08 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
                &["Shingeki no Kyojin", "Attack on Titan"][..],
            ),
            (
                "[Erai-raws] Shingeki no Kyojin OAD S01  - 08 END [1080p][Multiple Subtitle].mkv",
                &["Shingeki no Kyojin", "Attack on Titan"],
            ),
            (
                "[LostYears] Attack on Titan OAD S01 (01-08) (WEB 1080p x265 10-bit AAC FLAC) [Dual-Audio] | Shingeki no Kyojin OAD (Batch)",
                &["Shingeki no Kyojin", "Attack on Titan"],
            ),
            (
                "[SubsPlease] Kamisama Kiss Specials S01 (01-05) (1080p) [Batch]",
                &["Kamisama Kiss"],
            ),
            (
                "[Erai-raws] Watashi no Shiawase na Kekkon Special S01  - 01 ~ 03 [1080p NF WEB-DL AVC AAC][MultiSub] [BATCH]",
                &["Watashi no Shiawase na Kekkon"],
            ),
            (
                "[IceBlue] Jujutsu Kaisen Special S01  - [Multi-Sub][Legendado] 1080p WEB-DL",
                &["Jujutsu Kaisen"],
            ),
            (
                "[Fluke] Mob Psycho 100 Specials S01 (BD 1080p HEVC Opus)",
                &["Mob Psycho 100"],
            ),
            (
                "[SubsPlease] Lord of Mysteries - Specials S01 (01-03) (1080p) [Batch]",
                &["Lord of Mysteries"],
            ),
        ] {
            let parsed = super::parse(title);
            let tv = super::SeriesAnchors::new(names);
            assert!(parsed.is_special_for(&tv), "{title}");
            assert!(parsed.for_series(&tv).episodes.is_empty(), "{title}");
        }

        // An entry that is the special keeps its episodes and its pack.
        let ova = super::SeriesAnchors::new(&["Show Title OVA"]).with_specials_as_episodes(true);
        let ranged = super::parse("[Group] Show Title OVA S01 - 01 ~ 03 [1080p]");
        assert_eq!(
            ranged.for_series(&ova).episodes,
            std::collections::HashSet::from([1, 2, 3])
        );
        assert!(super::parse("[Group] Show Title OVA S01 [Blu-ray][1080p]").is_batch());
    }

    #[test]
    fn a_season_that_is_the_shows_own_is_no_specials_tag() {
        // A season with its special.
        let tv = super::SeriesAnchors::new(&["Show Title"]);
        for title in [
            "[Kametsu] Free! Eternal Summer + Special S01 (BD 720p Hi10 AAC) [Dual-Audio]",
            "[ShadyCrab] Fullmetal Alchemist Brotherhood + OVAs + Specials S01 [BD 1080p Hi10 FLAC] [Dual Audio]",
            "[Mo7tas] Fate/strange Fake + TV Special S01 [BD 1080p] [Multi language subs]",
        ] {
            let parsed = super::parse(title);
            assert!(!parsed.is_special_for(&tv) && parsed.is_batch(), "{title}");
        }
        // A series named that way keeps its first season, under any tag.
        let own = super::SeriesAnchors::new(&["A Returner's Magic Should Be Special"]);
        for (title, first, last) in [
            (
                "[Group] A Returner's Magic Should Be Special S01 - 05 [1080p]",
                5,
                5,
            ),
            (
                "[Group] A Returner's Magic Should Be Special S01 - 01 ~ 13 [1080p][BATCH]",
                1,
                13,
            ),
            (
                "[Group] A Returner's Magic Should Be Special S01E05 [1080p]",
                5,
                5,
            ),
        ] {
            let parsed = super::parse(title);
            assert!(!parsed.is_special_for(&own), "{title}");
            assert_eq!(
                parsed.for_series(&own).episodes,
                (first..=last).collect(),
                "{title}"
            );
        }
        assert!(
            !super::parse(
                "[Delta] A Returner's Magic Should Be Special S01 BATCH [1080p CR-WEB-DL AAC-192 H.264]"
            )
            .is_special_for(&own)
        );
        // An episode tag, and a season those indexers never add, are the
        // release's own.
        for title in [
            "[Group] Show Title Special S01E05 [1080p]",
            "[Group] Show Title Special S02 - 05 [1080p]",
        ] {
            assert!(!super::parse(title).is_special_for(&tv), "{title}");
        }
    }

    #[test]
    fn release_fields_read_group_and_resolution() {
        let f = |t: &str| super::release_fields(t);
        assert_eq!(
            f("[SubsPlease] Sora wa Akai Kawa no Hotori - 17 (1080p) [0113A1E2].mkv").group,
            "SubsPlease"
        );
        assert_eq!(f("Show - 01").group, "");
        assert_eq!(f("[unclosed group rest").group, "");
        assert_eq!(f("[漢字組] Show").group, "漢字組");
        assert_eq!(f("[] Show").group, "");
        assert_eq!(
            f("Show - 01 1080p H.264-VARYG (Dual-Audio, Multi-Subs)").group,
            "VARYG"
        );
        assert_eq!(
            f("[Group] Show 1080p HEVC + 720p AVC dual-track").resolution,
            "1080"
        );
        assert_eq!(f("[Group] Show 1080P").resolution, "1080");
        assert_eq!(f("[Group] Show - 01").resolution, "");
        assert_eq!(f("[Group] Show 10-bit 1080 BluRay").resolution, "1080");
        assert_eq!(f("[Group] Show - 01 (1920x1080p)").resolution, "1080");
        assert!(f("[Group] Show - 01-12 (1080p)").is_batch);
    }

    #[test]
    fn a_huge_season_range_is_no_range() {
        // The range must not be expanded: nine digits is gigabytes.
        let start = std::time::Instant::now();
        for title in [
            "Season 1-999999999",
            "S1-999999999",
            "Season 1 - Season 999999999",
        ] {
            assert!(super::parse(title).seasons.numbers.len() <= 2, "{title}");
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(
            super::parse("[Group] Show Seasons 1-3 (BD)")
                .seasons
                .numbers,
            [1, 2, 3]
        );
    }

    #[test]
    fn a_padded_season_or_title_number_opens_no_range() {
        let claim = |t: &str| super::parse(t).episodes.map(|c| (c.first, c.last));
        assert_eq!(claim("[Group] Show Season 02 - 05 [1080p]"), Some((5, 5)));
        assert_eq!(claim("[Group] Cyborg 009 - 12 [DVD]"), Some((12, 12)));
        assert_eq!(
            claim("[HorribleSubs] Black Clover 01 - 119 [1080p] [Batch]"),
            Some((1, 119))
        );
    }

    #[test]
    fn a_part_after_a_roman_numeral_is_the_season() {
        assert_eq!(
            super::parse("Lupin III - Part 6 - 07 - ENG 1080p WEB x264 -NanDesuKa (HIDIVE).mkv")
                .season_hint(),
            Some(6)
        );
    }

    #[test]
    fn a_first_season_tag_beside_a_later_season_is_no_second_season() {
        let seasons = |t: &str| super::parse(t).seasons.numbers;
        assert_eq!(seasons("[Group] Mob Psycho 100 II S01 [BD 1080p]"), [2]);
        assert_eq!(
            seasons("[Group]_Show_Title_Season_02_ S01 (1920x1080_Blu-Ray_FLAC)"),
            [2]
        );
        assert_eq!(
            seasons(
                "[Group] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka V S01  - 01~15 [1080p]"
            ),
            [5]
        );
        assert_eq!(seasons("[Group] Show Title S01 [BD 1080p]"), [1]);
        // Extras listed after it are no season.
        assert_eq!(seasons("[Group] Show Title II S01 + OVA [BD 1080p]"), [2]);
        assert_eq!(
            seasons("[Group] Show Title II S01 & 2 OVAs [BD 1080p]"),
            [2]
        );
        // Nor do those listed before it hide the later season's marker.
        assert_eq!(
            seasons("[Group] Show Title II + Specials S01 [BD 1080p]"),
            [2]
        );
        assert_eq!(
            seasons("[Group] Show Title Season 3 + 2 OVAs S01 [BD 1080p]"),
            [3]
        );
        // Written as a list, or with a tag of its own, it is one.
        assert_eq!(
            seasons("[Group] Show Title S1 + 2nd Season [BD 1080p]"),
            [1, 2]
        );
        assert_eq!(
            seasons("[Group] Show Title S1 + OVA + 2nd Season [BD 1080p]"),
            [1, 2]
        );
        assert_eq!(
            seasons("[Group] Show Title S1, OVA & Season 2 [BD 1080p]"),
            [1, 2]
        );
        assert_eq!(
            seasons("[Group] Show Title II S1 + 3rd Season [BD 1080p]"),
            [1, 2, 3]
        );
        // The later season's marker can follow it in the name, but not in a
        // bracket, which holds other names, nor as a part.
        assert_eq!(
            seasons(
                "[AniArchive] Dubu Wangu 2 S01 [www][1920x1080][HEVC 10bit] (独步万古 第二季) (Glorious Revenge of Ye Feng 2)"
            ),
            [2]
        );
        assert_eq!(
            seasons(
                "[KanadeBestGirl] Hibike! Euphonium 3 S01 (BDRip 1080p AV1 JPN CHS CHT ENG Aliciä) / 吹响吧！上低音号 第三季 / 吹響吧！上低音號 第三季 / 简繁内封 / Sound! Euphonium 3"
            ),
            [3]
        );
        assert_eq!(
            seasons("[Group] Show Title S01  - Part II [BD 1080p]"),
            [1, 2]
        );
        assert_eq!(
            seasons(
                "Baki Hanma S01 MULTi 1080p WEB AV1 E-AC-3 -Tsundere-Raws (NF) (VF, FRENCH, VOSTFR, Hanma Baki: Son of Ogre, Baki Saison 3)"
            ),
            [1, 3]
        );
        assert_eq!(seasons("[Group] Show Title S01-S02 [BD 1080p]"), [1, 2]);
        assert_eq!(seasons("[Group] Show Title S01-03 OAV [BD]"), [1, 2, 3]);
    }

    #[test]
    fn a_lone_first_season_tag_is_loose_outside_brackets() {
        let loose = |t: &str| super::parse(t).seasons.loose_first;
        assert!(loose("[Group] Show Title S01 [BD 1080p]"));
        assert!(loose("[Group] Show Title Vol 1~2 S01 (BD 1080p)"));
        assert!(loose("[Group]  S01 (2019) Show Title [BD 1080p]"));
        assert!(loose("[Group] Show Title S01 + OVA [BD 1080p]"));
        assert!(!loose("[Group] Show Title [S01] [BD 1080p]"));
        assert!(!loose("[Group] Show Title (S01+02+Movie) [BD 1080p]"));
        assert!(!loose("[Group] Show Title S02 [BD 1080p]"));
        assert!(!loose("[Group] Show Title [BD 1080p]"));
    }

    #[test]
    fn extras_a_plus_lists_beside_the_season_are_no_part_of_the_name() {
        let names = |t: &str| {
            let title = format!("[Group] {t} [BD 1080p]");
            super::parse(&title).name_zones().names
        };
        for (title, name) in [
            ("Show Title S01+OVA", "Show Title S01"),
            ("Show Title - S01+OVA", "Show Title - S01"),
            ("Show Title - S01 + OVA", "Show Title - S01"),
            ("Show Title - S01+Movie", "Show Title - S01"),
            ("Show Title - S01-S02+OVA", "Show Title - S01-S02"),
            ("Show Title S01+SP", "Show Title S01"),
            ("Show Title S01 + Extras", "Show Title S01"),
            ("Show Title Season 1+OVAs+Specials", "Show Title Season 1"),
            // Before the season, where a number still ends the name.
            ("Show Title + OVA S01", "Show Title S01"),
            ("Show Title + 2 OVAs & Specials S01", "Show Title S01"),
            ("Show Title 2 + Specials S01", "Show Title 2 S01"),
            // Between two seasons.
            (
                "Show Title S1 + OVA + 2nd Season",
                "Show Title S1 2nd Season",
            ),
            // Not listed by a plus, or beside no season.
            ("Show Title S01 OVA", "Show Title S01 OVA"),
            ("Show Title 2 + OVA", "Show Title"),
        ] {
            assert_eq!(names(title), [name], "{title}");
        }
        // The name goes on behind them.
        for (title, both) in [
            (
                "Show Title S01 + OVA | Other Name",
                ["Show Title S01", "Other Name"],
            ),
            (
                "Show Title - S01+OVA / Other Name",
                ["Show Title - S01", "Other Name"],
            ),
        ] {
            assert_eq!(names(title), both, "{title}");
        }
    }

    #[test]
    fn a_season_tag_before_the_first_bracket_is_not_the_name() {
        let names = |t: &str| super::parse(t).name_zones().names;
        assert_eq!(names("[Group]  S01 [BDMV] Show Title"), ["Show Title"]);
    }

    #[test]
    fn extras_listed_after_a_plus_keep_the_pack() {
        for title in [
            "[Group] Show S01 [BD 1080p] + NCOP/NCED",
            "[Group] Show S01 [BD 1080p] + NCOP, NCED",
        ] {
            let p = super::parse(title);
            assert!(!p.extra && p.is_batch(), "{title}");
        }
    }

    #[test]
    fn every_bracket_v_tail_is_a_revision() {
        assert_eq!(
            super::parse("[Group]Vinland Saga - 05 [1080p]v2")
                .revision
                .version,
            2
        );
    }

    #[test]
    fn a_numbered_film_is_told_from_an_extra_and_an_episode() {
        let film = |name: &str| {
            let show = super::SeriesAnchors::new(&["Steins;Gate"]);
            super::parse(name).numbers_a_film_of(&show)
        };
        for name in [
            "[Judas] Steins;Gate - Movie 01 - Load Region of Deja Vu.mkv",
            "[Group] Steins;Gate Movies 01.mkv",
            "Movie 1 - Ephemeral Bond.mkv",
        ] {
            assert!(film(name), "{name}");
        }
        for name in [
            "[Judas] Steins;Gate - S01E01.mkv",
            "[Group] Steins;Gate - Interview 01.mkv",
            "[Group] Steins;Gate - 07 - Movie Night.mkv",
            // The release shortens another entry's name.
            "[Group] Gate Movie - 01.mkv",
        ] {
            assert!(!film(name), "{name}");
        }
    }

    #[test]
    fn a_marker_ending_an_episode_title_is_no_special() {
        assert!(!super::parse("[Group] Show - 05 - Something Special [1080p]").special);
        assert!(super::parse("[Group] Show - Christmas Special [1080p]").special);
        assert!(super::parse("[Group] Kekkon Special - 01 [1080p]").special);
    }

    #[test]
    fn a_roman_numeral_before_a_subtitle_colon_is_the_season() {
        assert_eq!(
            super::season_marker(
                "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV: Fuka Shou - Yakusai-hen"
            ),
            Some(4)
        );
        assert_eq!(super::season_marker("Lupin III: Part 6"), Some(6));
    }

    #[test]
    fn season_zero_conflicts_with_no_season() {
        assert!(!super::parse("Attack.on.Titan.S00E01.OAD.1080p.BluRay").conflicts_with_season(1));
        assert!(!super::parse("My Happy Marriage S00E02 1080p").conflicts_with_season(2));
        assert!(super::parse("Show S03E02 1080p").conflicts_with_season(2));
    }

    #[test]
    fn release_fields_give_a_resolution_tier() {
        let res = |t: &str| super::release_fields(t).resolution;
        assert_eq!(
            res("[DarkWispers] Damekko Doubutsu | Useless Animals (DVD 720x540 H264 Hi10p AC3)"),
            "480"
        );
        assert_eq!(res("[G] Show - 01 (BD 1920x1036 HEVC)"), "1080");
        assert_eq!(res("[G] Show - 01 (720p + 1080p)"), "1080");
        assert_eq!(res("[G] Show - 01 [1080p]"), "1080");
    }

    #[test]
    fn group_review_shapes() {
        let group = |t: &str| super::release_fields(t).group;
        assert_eq!(
            group("(Hi10)_Toradora!_-_01_(BD_720p)_(Kametsu)"),
            "Kametsu"
        );
        assert_eq!(group("Show 01-26 DVD-Rip"), "");
        assert_eq!(group("Show - 01 (1080p) [A1B2C3D4] | Alt Title"), "");
    }

    #[test]
    fn series_title_keeps_what_names_the_show() {
        let st = |t: &str| super::parse(t).series_title;
        assert_eq!(
            st("[Fraud] Mob Psycho 100 III (BD 1080p HEVC Opus) [Dual Audio] | Season 3/S03")
                .as_deref(),
            Some("Mob Psycho 100 III")
        );
        assert_eq!(
            st("[SubsPlease] Bleach - Sennen Kessen Hen - 50 (1080p) [22C2464E].mkv").as_deref(),
            Some("Bleach - Sennen Kessen Hen")
        );
        // A bare number ending the zone is the episode's place.
        assert_eq!(
            st("[G] Mob Psycho 100 (BD 1080p)").as_deref(),
            Some("Mob Psycho")
        );
        assert_eq!(
            st("[EA]Dark_Gathering_25_Final_[1920x1080]").as_deref(),
            Some("Dark Gathering")
        );
        assert_eq!(
            st("[GroupA]Series Title 01 Episode Name [GroupB]").as_deref(),
            Some("Series Title")
        );
        assert_eq!(
            st("86 (Eighty Six) - S01E01 - Undertaker.mkv").as_deref(),
            Some("86")
        );
        assert_eq!(
            st("[Doomdos] - Shin Tennis no Oujisama U-17 World Cup - Kesshou Member Ketteisen - S01E04 [1080p LFTLNET WEB-DL] [The Prince of Tennis II_ U-17 World Cup - Final Member Selection Match]").as_deref(),
            Some("Shin Tennis no Oujisama U-17 World Cup - Kesshou Member Ketteisen")
        );
        assert!(
            st("[喵萌奶茶屋&LoliHouse] 乱马 1/2 2024年版 / Ranma ½ / Ranma 1/2 (2024) - 28 [WebRip 1080p HEVC-10bit AAC][简繁日内封字幕]")
                .is_some_and(|t| t.ends_with("Ranma 1/2"))
        );
        // Bracket-only titles: the first title bracket with Latin letters.
        assert_eq!(
            st("[Airota][Yuru Camp Season 3][01][BDRip 1080p AVC AAC][CHS].mp4").as_deref(),
            Some("Yuru Camp Season 3")
        );
        assert_eq!(
            st("[SweetSub][冰之城墙][Koori no Jouheki][18][WebRip][1080P][AVC 8bit][简日双语]")
                .as_deref(),
            Some("Koori no Jouheki")
        );
        // A name that opens with its episode names no show.
        assert_eq!(st("S02E04E05.720p.BluRay-FUTV"), None);
        // After `2nd Season` the number is the episode; `Movie 02` keeps its
        // number; a plain note inside the name is read past.
        assert_eq!(
            st("[EA]Oshi_no_Ko_2nd_Season_12_[1920x1080][HEVC][AA83802C].mkv").as_deref(),
            Some("Oshi no Ko 2nd Season")
        );
        assert_eq!(
            st("[A&C] One Piece - Movie 02 (BD 1080p HEVC) [Multi-Subs] [v2]").as_deref(),
            Some("One Piece - Movie 02")
        );
        assert_eq!(
            st("[G] Kimetsu no Yaiba (Demon Slayer) Mugen Ressha-hen - 05").as_deref(),
            Some("Kimetsu no Yaiba Mugen Ressha-hen")
        );
        // Punctuation, a lead dash, a bracket inside a word, a title number
        // before the episode mark, and a range start.
        assert_eq!(
            st("[Fuchs] Sound! Euphonium - S00E08 (BD 1080p x265 Opus/AAC 2.0) [Dual-Audio] [Multi-Audio] (Japanese, German/Deutsch, English Dubs) [OV] [OmU] [OmeU] [DF] [Synchro] | Hibike! | Auf die Plätze, fertig, Monaka | Ready, Set, Monaka (S01E14) (OVA)").as_deref(),
            Some("Sound! Euphonium")
        );
        assert_eq!(
            st("[MTBB] KIZUMONOGATARI -Koyomi Vamp- (2024) (BD 1080p)").as_deref(),
            Some("KIZUMONOGATARI Koyomi Vamp")
        );
        assert_eq!(
            st("[ANi]  用【循環利息】強制收回借出的魔力 - 04 [1080P][Baha][WEB-DL][AAC AVC][CHT][MP4]")
                .as_deref(),
            Some("用[循環利息]強制收回借出的魔力")
        );
        assert_eq!(
            st("[Exiled-Destiny]_Log_Horizon_2_Ep11_[BD_720P_8Bit]_(9BCCFE15).mkv").as_deref(),
            Some("Log Horizon 2")
        );
        assert_eq!(
            st("[Group] Show 2nd Season 01-12 (BD 1080p)").as_deref(),
            Some("Show 2nd Season")
        );
        assert_eq!(
            st("Master Mosquiton `99 (1999, eng softsubs)").as_deref(),
            Some("Master Mosquiton")
        );
    }

    #[test]
    fn second_review_shapes() {
        let p = super::parse;
        // A qualifier makes an extras phrase a label.
        for t in [
            "[Group] Show - 01 - Clean Opening [BD 1080p]",
            "[Group] Show - 03 - Non-Credit Ending [BD 1080p]",
            "[Group] Show - 12 - Next Preview [BD 1080p]",
        ] {
            assert!(p(t).extra, "{t}");
        }
        // The episode's mark must come before the special marker.
        assert!(p("[Group] Show - Recap Special - 01 [1080p]").special);
        assert!(p("[Group] Show - Christmas Special [01]").special);
        // Volumes are no episode; a later one-digit number is no episode.
        assert!(p("[Group] Show Vol 01 - 06 [BD 1080p]").episodes.is_none());
        let cours = p("[Group] Show - 01-13 - 2 Cours [BD]")
            .episodes
            .expect("a range");
        assert_eq!((cours.first, cours.last), (1, 13));
        // A language note is no group; the group follows `DVD-Rip-`.
        assert_eq!(
            super::release_fields("Show - 05 (1080p) (Japanese)").group,
            ""
        );
        assert_eq!(
            super::release_fields("Show 01-26 DVD-Rip-Group").group,
            "Group"
        );
        // `II` / `III` before a colon open a name.
        assert_eq!(super::season_marker("Lupin III: Cagliostro no Shiro"), None);
        assert_eq!(
            super::season_marker("Kizumonogatari II: Nekketsu-hen"),
            None
        );
    }

    #[test]
    fn big_corpus_batch_shapes() {
        // From the 29k-title corpus, each settled by the torrent's file count.
        let p = super::parse;
        assert!(
            !p("[BlueMoon] Doraemon Movies 2020 - Nobita's New Dinosaur [1080p][36A0BB51].mkv")
                .is_batch()
        );
        assert!(
            !p("Final_Fantasy_Advent_Children_Complete_(2009)_[1080p,BluRay,x264,DTS]_-_THORA.mkv")
                .is_batch()
        );
        let chihayafuru = p(
            "[ShowY] Chihayafuru S3 - 23 Like a Boatsman Adrift [1080p x265 10bit][Multiple Subs]",
        );
        assert!(!chihayafuru.is_batch());
        assert_eq!(
            chihayafuru
                .release_episodes()
                .into_iter()
                .collect::<Vec<_>>(),
            [23]
        );
        assert!(p("Inuyasha 1-167 old fansubs tvrip (japanese audio english sub)").is_batch());
        assert!(p("[Ranmaru'sBoys] Haikara-san ga Tooru 1-14 TV (1978) [BD AVC OPUS]").is_batch());
        assert!(p("Qin's Moon S6 ep 1-6").is_batch());
        assert!(
            p("[Unofficial HorribleSubs Batch][720p] Bermuda Triangle Colorful Pastrale")
                .is_batch()
        );
        assert!(
            p("[HuangSubs] Perfect World Season 1-5 + Embers of Fire Movie (1080p) | (完美世界, Wanmei Shijie)")
                .is_batch()
        );
        assert!(
            p("[DB] 86 Part 2 | 86 Eighty-Six Part 2 [Dual Audio 10bit BD1080p][HEVC-x265]")
                .is_batch()
        );
        // Still one episode or a weekly.
        assert!(
            !p("[Erai-raws] Chitose-kun wa Ramune Bin no Naka Part 2 - 03 [1080p CR WEB-DL AVC AAC][MultiSub][53F7EE37]")
                .is_batch()
        );
        assert!(!p("[Group] Show 5-6 Day Trip [1080p]").is_batch());
    }

    /// The number before a dash opens a range, except for a series whose
    /// name ends in it.
    #[test]
    fn a_padded_number_opens_a_range_unless_the_series_name_ends_in_it() {
        use super::{SeriesAnchors, parse};
        let sorted = |eps: std::collections::HashSet<i32>| {
            let mut eps: Vec<i32> = eps.into_iter().collect();
            eps.sort_unstable();
            eps
        };
        let digimon = &["Digimon Adventure 02", "Digimon: Digital Monsters 02"][..];
        let birdy = &["Tetsuwan Birdy DECODE:02", "Birdy the Mighty: Decode 02"][..];
        for (title, names, episode) in [
            ("[Group] Digimon Adventure 02 - 03 [1080p]", digimon, 3),
            ("[Group] Digimon Digital Monsters 02 - 25", digimon, 25),
            (
                "[Rodododgy] Digimon Adventure 02 - 28 (BD 720p) [Dual Audio] FIX",
                digimon,
                28,
            ),
            ("[Group] Tetsuwan Birdy Decode 02 - 09 [BD 720p]", birdy, 9),
        ] {
            let parsed = parse(title);
            let anchors = SeriesAnchors::new(names);
            assert_eq!(sorted(parsed.for_series(&anchors).episodes), [episode]);
            assert!(parsed.is_one_episode_of(&anchors), "{title}");
            assert!(parsed.is_batch(), "{title}");
        }

        let packs: &[(&str, &[&str], i32, i32)] = &[
            // Another series' names, and none.
            (
                "[Group] Digimon Adventure 02 - 25",
                &["Digimon Adventure"],
                2,
                25,
            ),
            ("[Shippuden.co.il] Naruto 051 - 100", &["Naruto"], 51, 100),
            ("Dragon Ball 014 - 020 BD REMUX", &[], 14, 20),
            // The number as the searches write a sequel's place, a season
            // and a film: none is the name's own.
            (
                "[Group] Show Title 03 - 04 [BD]",
                &["Show Title - 03"],
                3,
                4,
            ),
            ("[Group] Show Title 03 - 04 [BD]", &["Show Title 3"], 3, 4),
            ("[Group] Show Title 03 - 04 [BD]", &["Show Title 003"], 3, 4),
            (
                "[Group] Show Title Movie 02 - 05 [BD]",
                &["Show Title Movie 02"],
                2,
                5,
            ),
            // A name in another script is not its number alone.
            (
                "[Group] Show Title 02 - 04 [BD]",
                &["超時空世紀オーガス02"],
                2,
                4,
            ),
            // From 1, and said to be a batch.
            (
                "[Group] Digimon Adventure 01 - 54",
                &["Digimon Adventure 01"],
                1,
                54,
            ),
            (
                "[Group] Digimon Adventure 02 - 50 [Batch]",
                &["Digimon Adventure 02"],
                2,
                50,
            ),
            (
                "[HorribleSubs] Black Clover 01 - 119 [1080p] [Batch]",
                &["Black Clover"],
                1,
                119,
            ),
        ];
        for &(title, names, first, last) in packs {
            let parsed = parse(title);
            let anchors = SeriesAnchors::new(names);
            assert_eq!(
                sorted(parsed.for_series(&anchors).episodes),
                (first..=last).collect::<Vec<_>>(),
                "{title} for {names:?}"
            );
            assert!(!parsed.is_one_episode_of(&anchors), "{title}");
            assert!(parsed.is_batch(), "{title}");
        }
    }

    #[test]
    fn a_name_keeps_a_padded_year_like_number_before_its_subtitle() {
        for title in [
            "[OZC]Mobile Suit Gundam 0083 Stardust Memory BD Box E03 [1080p] (Blu-ray Dual Audio)",
            "[OZC]Mobile Suit Gundam 0083 Stardust Memory Remastered Episode 3 (Dual Audio)",
        ] {
            let parsed = super::parse(title);
            assert!(
                parsed
                    .series_title
                    .as_deref()
                    .is_some_and(|t| t.starts_with("Mobile Suit Gundam 0083 Stardust Memory")),
                "{title}: {:?}",
                parsed.series_title
            );
            assert_eq!(parsed.release_episodes(), [3].into(), "{title}");
        }
        // A three-digit number padded that way is an episode's.
        assert_eq!(
            super::parse("[Group] Show Title 095 Going Wild [1080p]")
                .series_title
                .as_deref(),
            Some("Show Title")
        );
    }

    /// `Dual` is an audio word only beside the metadata. Read as one in a
    /// name, it ends the title at "Armitage III", with the numeral a season.
    #[test]
    fn a_name_keeps_the_word_dual() {
        for (title, name) in [
            (
                "Armitage III Dual Matrix (DVD x264 Dual-Audio Opus) [eva]",
                "Armitage III Dual Matrix",
            ),
            (
                "[Exiled-Destiny] Armitage III Dual Matrix (Movie) [Dual Audio]",
                "Armitage III Dual Matrix",
            ),
            (
                "[Exiled-Destiny] Armitage III: Dual Matrix [640x480 AC3 5.1 Dual Audio]",
                "Armitage III: Dual Matrix",
            ),
            ("Armitage Dual Matrix Xvid.avi", "Armitage Dual Matrix"),
            (
                "[BDMV] Dual! Parallel Trouble Adventure (1999) US SDBD, Discotek",
                "Dual! Parallel Trouble Adventure",
            ),
            (
                "[Erai-raws] Guilty Gear Strive: Dual Rulers - 05 [1080p CR WEB-DL AVC AAC][MultiSub][F863FAAB]",
                "Guilty Gear Strive: Dual Rulers",
            ),
        ] {
            let parsed = super::parse(title);
            assert_eq!(parsed.series_title.as_deref(), Some(name), "{title}");
            assert_eq!(parsed.season_hint(), None, "{title}");
        }
        for (title, name) in [
            ("[Group] Show Title Dual Audio [1080p]", "Show Title"),
            ("[Group] Show Title Dual Áudio [1080p]", "Show Title"),
            ("Show.Title.DUAL.x264-GROUP", "Show Title"),
            ("Show.Title.DUAL.AAC2.0.H.264-GROUP", "Show Title"),
            (
                "Uzumaki [2024] S01 COMPLETE 1080p BDRip x265 DTS-HD MA 2.0 Dual Kira [SEV]",
                "Uzumaki",
            ),
            ("[Group] Show Title - 05 Dual Mystery [1080p]", "Show Title"),
            (
                "[Phoenix-no-Seinto.es] Girls Bravo Dual - Second Season 01-02",
                "Girls Bravo",
            ),
        ] {
            let parsed = super::parse(title);
            assert_eq!(parsed.series_title.as_deref(), Some(name), "{title}");
        }
        assert_eq!(
            super::parse("[Group] Show Title - 05 Dual Mystery [1080p]").release_episodes(),
            [5].into()
        );
    }

    #[test]
    fn a_fraction_where_the_name_ends_is_kept_beside_the_title() {
        let fraction = |title: &str| super::parse(title).fraction;
        for title in [
            "[SubsPlease] Burn the Witch - #0.8 (1080p) [6CE13449].mkv",
            "[ASW] Burn the Witch - #0.8 [1080p HEVC x265 10Bit][AAC]",
            "[KDS] BURN THE WITCH #0.8 [WEB 1080p] (Sub. Español).mkv",
            "[Erai-raws] Burn the Witch 0.8 - Special [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            "【喵萌奶茶屋】★01月新番★[BURN THE WITCH][0.8][1080p][繁日雙語][招募翻譯]",
        ] {
            assert_eq!(fraction(title).as_deref(), Some("0.8"), "{title}");
            let name = super::parse(title).series_title.unwrap_or_default();
            assert!(!name.contains("0.8"), "{title}: {name}");
        }
        // With the season an indexer adds.
        for (title, number) in [
            (
                "[Beatrice-Raws] Evangelion 1.0 S01 (1.11) You Are (Not) Alone [BDRip 3840x2160 HEVC TrueHD]",
                "1.0",
            ),
            (
                "[Beatrice-Raws] Evangelion 2.0 S01 (2.22) You Can (Not) Advance [BDRip 3840x2160 HEVC TrueHD]",
                "2.0",
            ),
            (
                "[Erai-raws] Burn the Witch 0.8 S01  - Special [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
                "0.8",
            ),
        ] {
            assert_eq!(fraction(title).as_deref(), Some(number), "{title}");
        }
        for title in [
            // Tags no indexer adds.
            "[Group] Show Title 1.5 S02 [1080p]",
            "[Group] Show Title 1.5 S01E05 [1080p]",
            // The special and the series in one release.
            "[NanakoRaws] Burn The Witch - 0.8 + Season 1 (1080p).mkv",
            // The name's own, and the sound's.
            "[Beatrice-Raws] Evangelion 1.0 You Are (Not) Alone [BDRip 1080p]",
            "Naruto Shippuden BDrip Multi Audio DD 2.0 (EP 101 - 143) 1080p 10bit AV1",
            "[Group] Show Title - 05 [1080p AAC 2.0]",
        ] {
            assert_eq!(fraction(title), None, "{title}");
        }
    }

    /// Without the series' names the number may be the episode or the end of
    /// the name, so neither reading loses it.
    #[test]
    fn a_padded_number_before_an_added_season_is_kept_beside_the_title() {
        let read = |title: &str| {
            let parsed = super::parse(title);
            (
                parsed.series_title.unwrap_or_default(),
                parsed.number_before_tag,
            )
        };
        for (title, name) in [
            (
                "[Exiled-Destiny] Super Dimension Century Orguss 02 S01 [Dual Audio]",
                "Super Dimension Century Orguss",
            ),
            ("[Nii-sama] New Game!! 02 S01 [720p]", "New Game!!"),
        ] {
            let number = Some("02".to_string());
            assert_eq!(read(title), (name.to_string(), number), "{title}");
        }
        // Still in the name.
        for (title, name) in [
            ("[Nii-sama] New Game!! 12 S01 [720p]", "New Game!! 12 S01"),
            ("[Group] Mob Psycho 100 S01 [1080p]", "Mob Psycho 100 S01"),
            ("[Group] Cyborg 009 S01 [1080p]", "Cyborg 009 S01"),
        ] {
            assert_eq!(read(title), (name.to_string(), None), "{title}");
        }
        for title in [
            "[Group] Show Title 02 [1080p]",
            "[Group] Show Title 02 S02 [1080p]",
            "[Group] Show Title 02 S01E02 [1080p]",
            "[Group] Show Title - 02 S01 [1080p]",
            "[Group] Show Title 01-02 S01 [1080p]",
        ] {
            assert_eq!(read(title).1, None, "{title}");
        }
    }

    #[test]
    fn blind_sample_shapes() {
        // From 1,000 random titles labeled without the parser's output.
        let p = super::parse;
        let group = |t: &str| super::parse(t).group;
        // A date is no number to read; `Remaster` is metadata.
        assert_eq!(
            p("Doraemon - 1986.07.18 (0875) - Camouflaging Scribble Pen [DR][Orange-Flash]")
                .ambiguous_number,
            None
        );
        assert_eq!(
            p("One Piece 0122 Remaster (BDRip 1080p x264 AC3 Multi)").ambiguous_number,
            Some(122)
        );
        // A special's number beats a later `Episode 0`; `+ 2 OVAs` stays a pack.
        let ova =
            p("[A&C] One Piece - OVA 03 - Strong World Episode 0 (WEB 1080p HEVC) [Multi-Subs]");
        assert!(ova.special && ova.release_episodes().is_empty());
        let pack = p(
            "[/a/nonymous] Strawberry Marshmallow (2005) S01+ 2 OVAs (480p DVD Remux 2.0 AC-3) Ichigo Mashimaro 苺ましまろ",
        );
        assert!(!pack.special && pack.is_batch());
        // A disc volume is a pack.
        assert!(p("[BlurayDesuYo] DanMachi - Vol. 5 (BD 1920x1080 10bit FLAC)").is_batch());
        // Lupin III is a name; `V` before a dash episode and `Ⅱ` are seasons.
        assert_eq!(
            p("[Underwater-FFF] Lupin III - Daisuke Jigen's Gravestone (BD 720p)").season_hint(),
            None
        );
        assert_eq!(super::season_marker("Lupin III"), None);
        assert_eq!(p("[New-raws] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka V - 13 [1080p] [ENG].mkv").season_hint(), Some(5));
        assert!(!p("[Group] Show V (1080p)").is_batch());
        assert_eq!(
            p("[Doomdos] - Clevatess Ⅱ - 第05话 - [1080p BILIBILI COM WEB-DL]").season_hint(),
            Some(2)
        );
        // Numbers that belong to the release, not an episode.
        assert_eq!(
            p("Yu-Gi-Oh! Duel Monsters S02 - Batch 1 [DVDrip JP MULTI]").ambiguous_number,
            None
        );
        // Every volume of a list, not the first alone.
        for title in [
            "[Group] Alpha 8 Bravo Vol.1 & 2 [BD 1080p]",
            "[Group] Alpha 8 Bravo Vol 1, 2 and 3 [BD 1080p]",
        ] {
            assert_eq!(p(title).ambiguous_number, None, "{title}");
        }
        assert_eq!(
            p("[Group] Alpha & 24 [BD 1080p]").ambiguous_number,
            Some(24)
        );
        assert_eq!(
            p("[Erai-raws] Stand By Me Doraemon 2 - Movie [720p][Multiple Subtitle]")
                .ambiguous_number,
            None
        );
        // A glued `ED01` is an extra.
        assert!(
            p("[SakuraCircle] Crayon Shin-chan - ED01 (DVD 640x480 h264 AAC) [D06CD954].mp4").extra
        );
        // Scene and web group tails.
        assert_eq!(group("RINGING FATE S01E07v2 1080p WEB H.264 E-AC-3 -Tsundere-Raws (AMZN) (Mingyun Quan Tai)").as_deref(), Some("Tsundere-Raws"));
        assert_eq!(
            group("All.You.Need.Is.Kill.2025.1080p.BluRay.REMUX.AVC.DUAL.DTS-HD.MA.5.1-BLURANiUM")
                .as_deref(),
            Some("BLURANiUM")
        );
        assert_eq!(
            group("K-ON!_(2009)_[1080p,BluRay,x264]_-_THORA").as_deref(),
            Some("THORA")
        );
        assert_eq!(
            group("(HI10)_Kizumonogatari_-_03_(BD_720p)_(ReinForce-Tactical).mkv").as_deref(),
            Some("ReinForce-Tactical")
        );
        assert_eq!(
            group("Series.Title.S01E02.1080p.BluRay.Remux.AVC.FLAC.2.0-E.N.D"),
            None
        );
        assert_eq!(
            group("[G] Show - 05 [1080p][Multi-Subs]").as_deref(),
            Some("G")
        );
    }

    #[test]
    fn a_number_before_a_packs_bracket_is_the_names() {
        for (title, name) in [
            (
                "[HorribleSubs] Steins;Gate 0 (01-23) [1080p] (Unofficial Batch)",
                "Steins;Gate 0",
            ),
            ("[Group] Show 3 (01-12) [1080p]", "Show 3"),
            ("[Group] Show 3 [01-12 Fin][1080p]", "Show 3"),
            ("[Group] Show 100 (01-12) [1080p]", "Show 100"),
            ("[Group] Show 02 (01-50) [1080p]", "Show 02"),
            // Its first season, a year, and brackets that hold no pack.
            ("[Group] Show 1 (01-12) [1080p]", "Show"),
            ("[Group] Show 2016 (01-12) [1080p]", "Show"),
            ("[Group] Show 05 (17) [1080p]", "Show"),
            ("[Group] Show 05 (1080p)", "Show"),
        ] {
            let parsed = super::parse(title);
            assert_eq!(parsed.series_title.as_deref(), Some(name), "{title}");
        }
        assert_eq!(
            super::parse("[Group] Show 3 (01-12) [1080p]").release_episodes(),
            (1..=12).collect()
        );
    }

    #[test]
    fn what_stands_right_after_the_name_is_told_from_the_episode() {
        let beside = |t: &str| super::parse(t).beside_name;
        for title in [
            "Show 2 1080p WEB-DL AAC2.0 H.264-GRP (Batch)",
            "Show (2) 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show 2 (2022) S01E05 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show (2022) 2 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show.2.COMPLETE.1080p.WEB-DL.AAC2.0.H.264-GRP",
            "Show 2",
        ] {
            assert_eq!(beside(title), Some(BesideName::Number(2)), "{title}");
        }
        for title in [
            "Show 2.0 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show (2013) Other Show S01E04 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show (2022) II 1080p WEB-DL AAC2.0 H.264-GRP",
        ] {
            assert_eq!(beside(title), Some(BesideName::Words), "{title}");
        }
        // The episode, a pack's range, a season, a year and metadata.
        for title in [
            "Show - 05 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show S01E05 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show (2022) - 05 [1080p]",
            "Show 01-12 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show 2 (01-10) 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show S01 1080p WEB-DL AAC2.0 H.264-GRP",
            "Show 2022 1080p WEB-DL AAC2.0 H.264-GRP",
            "[Group] Show (BD 1080p) [Batch]",
            "Show",
        ] {
            assert_eq!(beside(title), None, "{title}");
        }
        // Whether this is an episode, only the series can say.
        assert_eq!(
            beside("Mob Psycho 100 (BD 1080p)"),
            Some(BesideName::Number(100))
        );
    }

    #[test]
    fn names_past_the_metadata_are_kept_as_written() {
        let alternates = |t: &str| super::parse(t).alternates;
        assert_eq!(
            alternates(
                "[Group] Show S01 (BD 1080p) [A | B] | Other Name (TV) | Season 2 / 別の名前 S02"
            ),
            ["Other Name (TV)", "Season 2", "別の名前 S02"]
        );
        // One before the metadata is part of the name already, and a glued
        // slash is no bar.
        assert!(alternates("[Group] Show | Other Name - 05 (BD 1080p)").is_empty());
        assert!(alternates("[Group] Ranma 1/2 - 05 (BD 1080p)").is_empty());
    }

    #[test]
    fn name_zones_split_alternates_and_keep_notes_apart() {
        let zones = |t: &str| super::parse(t).name_zones();
        let z =
            zones("[DB] 86 Part 2 | 86 Eighty-Six Part 2 [Dual Audio 10bit BD1080p][HEVC-x265]");
        assert_eq!(z.names, ["86 Part 2", "86 Eighty-Six Part 2"]);
        let z = zones("[G] Kimetsu no Yaiba (Demon Slayer) Mugen Ressha-hen - 05");
        assert_eq!(z.names, ["Kimetsu no Yaiba Mugen Ressha-hen"]);
        assert_eq!(z.notes, ["Demon Slayer"]);
        let z =
            zones("[SweetSub][冰之城墙][Koori no Jouheki][18][WebRip][1080P][AVC 8bit][简日双语]");
        assert_eq!(z.names, ["Koori no Jouheki"]);
        assert_eq!(z.notes, ["冰之城墙"]);
        let z = zones("Show - 01 (1080p) [A1B2C3D4] | Alt Title");
        assert_eq!(z.names, ["Show"]);
        assert_eq!(z.notes, ["Alt Title"]);
        // What the name goes on with past a bracketed alternate name.
        for (title, name, notes) in [
            (
                "[SOSSubs] Pocket Monsters (Pokemon) - Full Diamond & Pearl (Eps 1-193 + Movies 10-23 + Specials and Bonus Content) ENG SOFTSUB",
                "Pocket Monsters",
                ["Pokemon", "Full Diamond & Pearl"].as_slice(),
            ),
            (
                "[Raze] Shingeki no Kyojin (Attack on Titan) - The Final Season Part 3 - Part 1 x265 10bit 1080p 143.8561fps.mkv",
                "Shingeki no Kyojin",
                &["Attack on Titan", "The Final Season Part 3 - Part 1"],
            ),
            // The episode, with its own title or not, and metadata.
            (
                "[Group] Show (Other Name) - 05 - Long Road [1080p]",
                "Show",
                &["Other Name"],
            ),
            (
                "[Group] Show (Other Name) - S01E05 - Long Road [1080p]",
                "Show",
                &["Other Name"],
            ),
            (
                "Crayon Shin-chan (クレヨンしんちゃん) - 0127c - Japanese with English subtitles [DVD][ATTKC]",
                "Crayon Shin-chan",
                &["クレヨンしんちゃん"],
            ),
            // Past an episode or a bracket of metadata it is no name.
            (
                "[Group] Show - 05 (Other Name) - Long Road [1080p]",
                "Show",
                &["Other Name"],
            ),
            ("[Group] Show (BD 1080p) - Long Road", "Show", &[]),
        ] {
            let z = zones(title);
            assert_eq!(z.names, [name], "{title}");
            assert_eq!(z.notes, notes, "{title}");
            // A bracket alone carries nothing on.
            assert_eq!(z.carried_on.as_deref(), notes.get(1).copied(), "{title}");
        }
        // Groups, metadata and CRCs are no notes; `Ranma 1/2` is one name.
        let z = zones(
            "[Erai-raws] Ranma 1/2 (2024) 3rd Season - 04 [1080p NF WEB-DL AVC AAC][MultiSub][29B988F4]",
        );
        assert_eq!(z.names, ["Ranma 1/2"]);
        assert!(z.notes.is_empty(), "{:?}", z.notes);
        assert_eq!(zones("[Group][Show][01][1080p]").names, ["Show"]);
        assert!(zones("S02E04E05.720p.BluRay-FUTV").names.is_empty());
    }

    #[test]
    fn a_final_season_is_read_from_the_name_and_its_notes() {
        for title in [
            "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)",
            "[AnimeRG] Shingeki no Kyojin (The Final Season) - 08 [1080p 10bit Dual Audio] (Attack on Titan - 67).mkv",
            "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 02 (1080p) [49B60365].mkv",
            "[Group][番組 最终季][01][1080p]",
            "[Group][番組最終季][01][1080p]",
            "[Group] Show - 05 [1080p] (Show The Final Season)",
        ] {
            assert!(super::parse(title).final_season, "{title}");
        }
        for title in [
            "[Group] Show - 05 [1080p]",
            "[Group] Show: The Final - 05 [1080p]",
            "[Group] Show Season 3 - 12 FINAL [1080p]",
            "[Group] Show - S01E12 - The Final Season [1080p]",
        ] {
            assert!(!super::parse(title).final_season, "{title}");
        }
    }

    #[test]
    fn a_range_after_the_final_season_is_no_list_of_seasons() {
        for (title, seasons) in [
            (
                "[Sunshine] Shingeki no Kyojin - The Final Season 1-28",
                &[][..],
            ),
            ("[Group] Show The Final Season 01-28 [1080p]", &[]),
            // A lone number counts its parts.
            (
                "[AnaF] Shingeki no Kyojin - The Final Season 2 - 01 [B7F41CBC].mkv",
                &[2],
            ),
            ("[Group] Show Season 1-4 [1080p]", &[1, 2, 3, 4]),
        ] {
            assert_eq!(super::parse(title).seasons.numbers, seasons, "{title}");
        }
    }

    #[test]
    fn the_final_seasons_part_is_the_one_named_right_after_it() {
        for (title, part) in [
            (
                "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)",
                Some(1),
            ),
            (
                "[7³ACG x Sakurato] Shingeki no Kyojin 進撃の巨人 The Final Season (Part.2) [BDRip 1080p x265 FLAC]",
                Some(2),
            ),
            (
                "[Marchi&NB] Shingeki no Kyojin, The Final Season [Part Two] - Bluray (Arabic Subtitle)",
                Some(2),
            ),
            (
                "[Dough-Fansubs] Beastars S03E01-12 [1080p NF WEB-DL AAC][Beastars Final Season Part 1]",
                Some(1),
            ),
            // After the number the season also has.
            (
                "[Anime Time] Attack on Titan (Season 4) Part 2 [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch] Shingeki No Kyojin The Final Season",
                Some(2),
            ),
            (
                "[Group] Show S04 Part 2 [1080p] (Show Final Season)",
                Some(2),
            ),
            // An episode's own part.
            (
                "[Group] Show S04E05 - Name Part 2 [1080p] (Show Final Season)",
                None,
            ),
            // The special's own two parts.
            (
                "[Anime Land] Shingeki no Kyojin (The Final Season – The Final Part) - Part 2 (1080p HEVC AAC) ARABIC [BFC8AD0A].mkv",
                None,
            ),
            ("[Group] Show The Final Season [1080p]", None),
            ("[Group] Show The Final Season - 02 [1080p]", None),
            ("[Group] Show Part 2 - 05 [1080p]", None),
            ("[Group] Show Season 3 Part 2 - 05 [1080p]", None),
        ] {
            assert_eq!(super::parse(title).final_season_part, part, "{title}");
        }
    }

    #[test]
    fn a_note_that_only_says_sequel_is_another_season_than_the_first() {
        // An expected season of 0 is a series named by no season.
        let first = super::SeriesAnchors::new(&["Show", "Houkago Shounen Hanako-kun"]);
        for title in [
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 01 [480p][Multiple Subtitle][830DBDAD].mkv",
            "[Group] Show (Zokuhen) - 02 [1080p]",
            "[Group] Show (Zoku Hen) - S01E02 [1080p]",
            "[Group][Show][続編][02][1080p]",
        ] {
            let parsed = super::parse(title);
            assert!(parsed.is_sequel_to(0, &first), "{title}");
            assert!(parsed.is_sequel_to(1, &first), "{title}");
        }
        // It doesn't say which later season it is.
        let sequel = super::parse("[Group] Show (Zoku-hen) - 02 [1080p]");
        assert!(!sequel.is_sequel_to(2, &first));
        assert!(!sequel.is_sequel_to(3, &first));
        // An entry AniList names by the same word is the sequel itself.
        for name in [
            "Show (Zoku-hen)",
            "Show Zokuhen",
            "番組（続編）",
            "番組続編",
        ] {
            let own = super::SeriesAnchors::new(&["Another Show", name]);
            assert!(!sequel.is_sequel_to(0, &own), "{name}");
        }
        // Not one whose name only holds `Zoku`.
        let zoku = super::SeriesAnchors::new(&["Zoku Show", "Show Zoku", "Show Hen"]);
        assert!(sequel.is_sequel_to(0, &zoku));
        // A group of that name, the word in a show's own name, and a pack
        // of the first season with the next say nothing of the sort.
        for title in [
            "[Zoku] One Piece - Season 1 Voyage 8 (867-878) [1080p] [Funi WEB] [English Audio]",
            "[CyC] Zoku Natsume Yuujinchou (BD 1080p Hi10 x264 FLAC)",
            "[SallySubs] Yahari Ore no Seishun Love Comedy wa Machigatteiru Zoku [BD 1080p FLAC]",
            "[SubsPlease] Houkago Shounen Hanako-kun - 02 (1080p) [2CA9D193].mkv",
            "[Group] Show (Zoku-hen) S01-S02 [BD 1080p]",
        ] {
            assert!(!super::parse(title).is_sequel_to(1, &first), "{title}");
        }
    }

    #[test]
    fn the_year_beside_the_name_is_told_from_other_years() {
        let year = |t: &str| super::parse(t).name_year;
        for (title, expected) in [
            (
                "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
                2023,
            ),
            (
                "[NanakoRaws] Pocket Monsters (2023) - 056 (1080p).mkv (include JPsub)",
                2023,
            ),
            (
                "[Some-Stuffs] Pocket Monsters (2019) (1080p) 001-070 [Mini-Batch] (PM19 | PM2019 | Pokemon 2019 | Pokémon Journeys The Series)",
                2019,
            ),
            (
                "[NewbSubs] Berserk 2016 01-12 (1080p Blu-ray Dual Audio x265 AAC) [NoobSubs]",
                2016,
            ),
            (
                "Hunter.x.Hunter.2011.1080-10p.E001-E148+Movies.Edited.for.Content.(EFC)",
                2011,
            ),
            (
                "[GM-Team][国漫][记忆管理局][The Memory Bureau][2026][05][AVC][GB][1080P]",
                2026,
            ),
            (
                "Orb : On the Movements of the Earth S01 [2024-2025] 1080p BDRip x265 FLAC 2.0 Kira [SEV]",
                2024,
            ),
            (
                "[Ironclad] Magic Knight Rayearth - S01E01 [WEB.1080p.AV1] | Magic Knight Rayearth (2026) (Multi-Subs) (Weekly)",
                2026,
            ),
            (
                "[Leopard-Raws] Ranma 1/2 (2024) - 28 RAW (NTV 1280x720 x264 AAC).mp4",
                2024,
            ),
            (
                "Pokemon Horizons The Series S01E090-E101 1080p NF WEB-DL MULTi AAC2.0 H 264-VARYG (Pocket Monsters (2023), Multi-Audio, Multi-Subs)",
                2023,
            ),
            (
                "[EMBER] Frieren: Beyond Journey`s End (2023) (Season 1) [1080p] [Dual Audio HEVC WEBRip DDP] (Sousou no Frieren) (Batch)",
                2023,
            ),
        ] {
            assert_eq!(year(title), Some(expected), "{title}");
        }
        for title in [
            // A disc's or a broadcast's year, in the metadata.
            "(Subtitles only) [IIDX-RAWS] Dragon Ball GT 1-64 + Special (Animax 2013 Restored)",
            "[Group] Show Name - 05 [BD 2019]",
            "[Group] Show Name [BD][2019]",
            "[Group] Show Name 1080p BluRay 2019",
            // A date: the release's, or the episode's.
            "[CMEN][2019.12.03][BDMV] K-ON! (けいおん!) ULTIMATE COLLECTION",
            "Doraemon - 1979.07.04 (0081) - The Day When I was Born (Remastered)[Orange-Flash][588C37A4].mkv",
            "Doraemon - 1295 (1994.08.04) - Life Do-Over Machine [Orange-Flash][C50373FC].mkv",
            // A number of the name, and no year at all.
            "[Group] Show 2077 Runners - 05 (1080p)",
            "[SubsPlease] Kaizoku Oujo - 07 (720p) [2085C1C2].mkv",
            "[Group] Show Name - 05 (1920x1080)",
        ] {
            assert_eq!(year(title), None, "{title}");
        }
    }

    /// Real titles.
    #[test]
    fn a_list_of_parts_names_every_part() {
        let parts = |title: &str| super::parse(title).seasons.parts;
        for (title, expected) in [
            (
                "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 1+2+3) [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]",
                vec![1, 2, 3],
            ),
            (
                "[Anime Time] Attack on Titan - Shingeki no Kyojin (Season 4) [Part 1 + Part 2] [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch] Attack on Titan The Final Season",
                vec![1, 2],
            ),
            (
                "[EMBER] 86 Eighty Six (2021) (Season 1 [Part 01+Part 02] + Specials) [BDRip] [1080p Dual Audio HEVC 10 bits DDP] (Batch)",
                vec![1, 2],
            ),
            (
                "[EMBER] Shingeki no Kyojin (2023) (Season 4 Part 03+04) [BDRip] [1080p Dual Audio HEVC 10 bits DDP] (Attack on Titan Season 4 Part 4 | Shingeki no Kyojin: The Final Season - Kanketsu-hen Kouhen) (Batch)",
                vec![3, 4],
            ),
            (
                "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 2) [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]",
                vec![],
            ),
            (
                "[Erai-raws] 86 Eighty-Six Part 2 - 01 ~ 12 [1080p][Multiple Subtitle]",
                vec![],
            ),
            ("[Group] Show Title Part 1 + 2 OVAs [1080p]", vec![]),
            ("[Group] Show Title Part 1 + 3 [1080p]", vec![]),
        ] {
            assert_eq!(parts(title), expected, "{title}");
        }
    }

    #[test]
    fn a_lone_year_behind_a_film_the_pack_lists_is_told_apart() {
        for (title, year, after_film) in [
            (
                "[Xspitfire911] Kimetsu No Yaiba S01 > S04 + FILM Mugenjou Hen 2025 BDRIP 1080p X265 10bit VOSTFR",
                2025,
                true,
            ),
            (
                "[TheFantastics] Psycho-Pass - S01 & S02 + Film 2015 VOSTFR (Bluray x264 10bits 1080p DTS / FLAC)",
                2015,
                true,
            ),
            // The show's year, which the title alone can't tell from the
            // film's (of 2015).
            (
                "Date A Live Season Collection +OVA + Movie 2013 720p BluRay x264 10bit AAC-Shiniori",
                2013,
                true,
            ),
            ("[Group] Show 01-24 + Movie (2015) [1080p]", 2015, true),
            // A span is the whole pack's.
            (
                "[SanKyuu] OVERLORD | オーバーロード S1-S4 + Movie 3 The Sacred Kingdom (2015-2024) [BD 1080p AV1 OPUS][Dual-Audio]",
                2015,
                false,
            ),
            (
                "Osomatsu-san S1+S2+S3+Movies 2015-2020 720p BluRay WEB-DL x264 10bit AAC-Shiniori",
                2015,
                false,
            ),
            (
                "[Group] Show S1-S3 + Movie 2015 - 2020 [1080p]",
                2015,
                false,
            ),
            // Beside the name, behind the seasons, behind an OVA.
            (
                "[EMBER] Fruits Basket (2019-2022) (Season 1+2+3+Movie) (Complete) [BDRip] [1080p Dual Audio HEVC 10 bits] (Batch)",
                2019,
                false,
            ),
            (
                "[sekkusu&ok] Fruits Basket (2019) S1 & S2 & S3 (The Final) - [Multi-Subs + VOSTFR] [1080p WEB-DL]",
                2019,
                false,
            ),
            ("[Group] Show Movie + S1 + S2 (2019) [1080p]", 2019, false),
            (
                "[jaaj] Clannad S01+S02+OVA (2007) (BD 1080p AV1 OPUS)",
                2007,
                false,
            ),
            // A film alone, dated as itself.
            ("[Group] Show Movie 2015 [1080p]", 2015, false),
        ] {
            let parsed = super::parse(title);
            assert_eq!(
                (parsed.name_year, parsed.name_year_after_film),
                (Some(year), after_film),
                "{title}"
            );
        }
    }

    #[test]
    fn a_span_of_years_beside_the_name_keeps_its_end() {
        let years = |t: &str| {
            let parsed = super::parse(t);
            (parsed.name_year, parsed.name_year_end)
        };
        for (title, expected) in [
            (
                "[K E D O] Hunter X Hunter – ALL (1998-2013) – Series + Movies + OVAs – 360p-1080p – Dual Audio, Eng Sub",
                (Some(1998), Some(2013)),
            ),
            (
                "Orb : On the Movements of the Earth S01 [2024-2025] 1080p BDRip x265 FLAC 2.0 Kira [SEV]",
                (Some(2024), Some(2025)),
            ),
            (
                "[Group] Show Name (2017 - 2023) [1080p]",
                (Some(2017), Some(2023)),
            ),
            (
                "[Pokefans] Pocket Monsters (2019) 01-40",
                (Some(2019), None),
            ),
            (
                "[Group] Show Name (2019) - 2023 [1080p]",
                (Some(2019), None),
            ),
        ] {
            assert_eq!(years(title), expected, "{title}");
        }
    }

    /// Real titles, but for those by `[Group]`.
    #[test]
    fn a_span_of_years_is_read_wherever_the_title_has_it() {
        for (title, expected) in [
            // Metadata ahead of the name, or between it and the years.
            (
                "[V2] [JAP-ENG] Monster [2004-2005] COMPLETE (Series+Manga+OSTs+Extras) DVDRip x265 AC-3 DD 2.0 Kira [SEV]",
                Some((2004, 2005)),
            ),
            (
                "[Deadmau- RAWS]  Yuru Yuri / ゆるゆり [S01-03 + OVA + Specials + Movie] [Complete] (2011-2015) BDRip",
                Some((2011, 2015)),
            ),
            (
                "【BDMV】[キャッツ♥アイ] (CAT'S EYE) CAT'S♥EYE: Season 1 + 2 (1983-1984) (Discotek Media, US)",
                Some((1983, 1984)),
            ),
            // Beside the name, the dash spaced or not.
            (
                "[Anime Time] Monster (2004 - 2005) Complete [Dual Audio] [DVD][480p][HEVC 10bit x265][AAC][Eng Sub] [Batch]",
                Some((2004, 2005)),
            ),
            (
                "Dragon Ball (TV Series 1986–1989) DVD9 RETAIL",
                Some((1986, 1989)),
            ),
            // A later year the title gives is in the pack as well.
            (
                "[MrManager] Patlabor - The TV Series (1989-1990) + The New Files OVA (1990-1992) BDRemux (Dual Audio)",
                Some((1989, 1992)),
            ),
            (
                "[Group] Show Name (2013-2015) + Movie (2018) [1080p]",
                Some((2013, 2018)),
            ),
            // One year, a date, and numbers that are no years.
            ("[Pokefans] Pocket Monsters (2019) 01-40", None),
            ("[Group] Show Name (2019) - 2023 [1080p]", None),
            (
                "[CMEN][2019.12.03][BDMV] K-ON! (けいおん!) ULTIMATE COLLECTION",
                None,
            ),
            ("[Group] Show Name 1100-1104 [BD 2019]", None),
        ] {
            assert_eq!(super::parse(title).year_span, expected, "{title}");
        }
    }

    #[test]
    fn what_stands_beside_a_tag_is_its_number_or_its_title() {
        for (name, number, title) in [
            (
                "[Group] Show S02E27 (052) (BD 1080p HEVC).mkv",
                Some(52),
                "",
            ),
            ("[Group] Show - S11E01 (0382) [1080p].mkv", Some(382), ""),
            ("[Group] Show S18E30 (0720) [1080p].mkv", Some(720), ""),
            ("[Group] Show S02E01-E02 (014-015).mkv", Some(14), ""),
            // A year, a height, a lone digit and a checksum are no episode.
            ("Show S02E27 (2019) 1080p.mkv", None, ""),
            ("Show S02E27 [720] [Group].mkv", None, ""),
            ("Show S02E27 (2) [Group].mkv", None, ""),
            ("[Group] Show - S02E27 [83629107].mkv", None, ""),
            (
                "One Piece S14E16 Unwavering Justice The Navys Proud Log 1080p CR WEB-DL.AAC2.0 H 264-VARYG (Multi-Subs)",
                None,
                "Unwavering Justice The Navys Proud Log",
            ),
            (
                "S11E01 - Kakashi Hatake, the Hokage.mkv",
                None,
                "Kakashi Hatake, the Hokage",
            ),
            (
                "DRAGON BALL SUPER S02 E03 - Pan is Born 1080p.mkv",
                None,
                "Pan is Born",
            ),
            (
                "[Yameii] ONE PIECE - S23E01 [English Dub] [CR WEB-DL 720p H264 AAC] [ACF8D8C0]",
                None,
                "",
            ),
            (
                "Dragon.Ball.Super.S04E24.DUBBED.720p.HDTV.x264-CRiMSON",
                None,
                "",
            ),
            ("[Group] Show - 05 (052) [1080p].mkv", None, ""),
        ] {
            let beside = super::beside_tag(name);
            assert_eq!(
                (beside.number, beside.title.trim_matches(['-', ' '])),
                (number, title),
                "{name}"
            );
        }
    }

    #[test]
    fn roman_numerals_decode_in_any_case() {
        assert_eq!(roman_value("iv"), Some(4));
        assert_eq!(roman_value("X"), Some(10));
        assert_eq!(roman_value("I"), Some(1));
        assert_eq!(roman_value("XI"), None);
        assert_eq!(roman_value("vix"), None);
    }
}
