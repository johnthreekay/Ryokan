//! How a series' release numbers map onto its own episodes.
//!
//! AniList numbers every entry from 1. Release groups often don't: a
//! sequel cour is `Jujutsu Kaisen - 56`, and an entry AniList split out of
//! one MAL entry keeps the MAL entry's numbering (`Steel Ball Run - 07` is
//! 2nd - 3rd STAGE's episode 6, because 1st STAGE was episode 1). The
//! series row carries the offset (`cumulative_prior_episodes`, written
//! only through `anime_relations::cumulative_prior_episodes`), its source
//! (`cumulative_offset_source`) and the user's choice
//! (`episode_numbering`). [`Numbering`] resolves the three into the one
//! rule every reader of a release title or download file name applies.
//!
//! Library files are not read through it. Ryokan names them in the
//! series' own numbering (`naming::validate` parses every template back),
//! and a folder it did not name can hold either, which only the files
//! together can say: `services::own_season` reads those, from the same
//! offset.

use std::collections::{BTreeMap, HashSet};

use time::Date;

/// How long before an episode airs a release of it can be out: an early
/// stream, or an air date some days off. Longer than that, the release is
/// another episode ([`Numbering::posted_too_early`]).
const EARLY_RELEASE_DAYS: i64 = 14;

/// Where `series.cumulative_prior_episodes` came from, as
/// `series.cumulative_offset_source` stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OffsetSource {
    /// Written before the source was recorded, or never written.
    #[default]
    Unknown,
    /// A curated anime-relations rule.
    Rule,
    /// Entries AniList split out of the same MAL entry before this one
    /// (`local_metadata::split_prior_episodes`). Releases follow the MAL
    /// entry, so these read absolute only.
    Split,
    /// The TV PREQUEL walk (`local_metadata::compute_cumulative_prior_episodes`).
    Walk,
}

impl OffsetSource {
    pub fn as_str(self) -> &'static str {
        match self {
            OffsetSource::Unknown => "",
            OffsetSource::Rule => "rule",
            OffsetSource::Split => "split",
            OffsetSource::Walk => "walk",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value.trim() {
            "rule" => OffsetSource::Rule,
            "split" => OffsetSource::Split,
            "walk" => OffsetSource::Walk,
            _ => OffsetSource::Unknown,
        }
    }
}

/// The user's choice on the series page, as `series.episode_numbering`
/// stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NumberingSetting {
    /// Decided from the offset's source (see [`Numbering::resolve`]).
    #[default]
    Automatic,
    /// Releases count from 1 the way AniList numbers the entry.
    AniList,
    /// Releases count on from the entries before this one.
    Absolute,
}

impl NumberingSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            NumberingSetting::Automatic => "",
            NumberingSetting::AniList => "anilist",
            NumberingSetting::Absolute => "absolute",
        }
    }

    /// Unknown values read as automatic, the way the form coerces them
    /// on save.
    pub fn from_str(value: &str) -> Self {
        match value.trim() {
            "anilist" => NumberingSetting::AniList,
            "absolute" => NumberingSetting::Absolute,
            _ => NumberingSetting::Automatic,
        }
    }
}

/// Which numbers of a release stand for an episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// The episode's own number or that number plus the offset: a TV
    /// sequel's releases come both ways.
    Either,
    /// The episode's own number only.
    Relative,
    /// The number plus the offset only: a number at or below the offset
    /// is an earlier entry's.
    Absolute,
}

/// The TVDB season an entry starts part-way into, and how many of that
/// season's episodes come before it. Negative for a season that starts
/// part-way into the entry (`cour_tags::later_season`), which only the
/// reading of one release has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagSeason {
    pub season: i32,
    pub prior: i32,
}

/// What the tags of one season say in one release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeasonReading {
    /// They count on from this many episodes ([`TagSeason::prior`]).
    From(i32),
    /// Which episodes they are can't be told.
    Unknown,
}

/// The [`SeasonReading`] of each season a release numbers another way than
/// the series' releases do as a rule. A pack holds several, and each starts
/// somewhere else in a show AniList keeps as one entry.
///
/// By season from 0, as the prior or one of the two constants: small and
/// `Copy`, as [`Numbering`] is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReleaseSeasons([i16; 64]);

impl ReleaseSeasons {
    const NONE: Self = ReleaseSeasons([Self::AS_THE_SERIES; 64]);
    /// No season has a prior of 0 of its own: its tags count within it.
    const AS_THE_SERIES: i16 = 0;
    const UNKNOWN: i16 = i16::MIN;

    fn slot(season: i32) -> Option<usize> {
        usize::try_from(season).ok()
    }

    fn get(&self, season: i32) -> Option<SeasonReading> {
        match *self.0.get(Self::slot(season)?)? {
            Self::AS_THE_SERIES => None,
            Self::UNKNOWN => Some(SeasonReading::Unknown),
            prior => Some(SeasonReading::From(prior.into())),
        }
    }
}

impl std::fmt::Debug for ReleaseSeasons {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seasons = 0..self.0.len() as i32;
        f.debug_map()
            .entries(seasons.filter_map(|season| Some((season, self.get(season)?))))
            .finish()
    }
}

/// Seasons of a show, small enough to go with a [`Numbering`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SeasonSet(u64);

impl SeasonSet {
    fn contains(self, season: i32) -> bool {
        self.0 & Self::bit(season) != 0
    }

    /// 0 for a number no season has (a year read as one).
    fn bit(season: i32) -> u64 {
        match season {
            0..=63 => 1 << season,
            _ => 0,
        }
    }
}

impl FromIterator<i32> for SeasonSet {
    fn from_iter<T: IntoIterator<Item = i32>>(seasons: T) -> Self {
        SeasonSet(seasons.into_iter().fold(0, |set, s| set | Self::bit(s)))
    }
}

/// The seasons of one download that are other entries' of the show
/// (`own_season::other_seasons`). A tag's number starts over with its
/// season. A folder's need not: groups put one entry of 220 episodes in
/// `Season 01` to `Season 05` and number straight through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OtherSeasons {
    /// The ones whose tag (`S02E05`) says so.
    pub by_tag: SeasonSet,
    /// The ones whose name, a file's or its folder's, does.
    pub by_name: SeasonSet,
    /// The series' own, where its files with no tag count from an earlier
    /// part's first episode: `Season 2/Show - 05` for the season's second
    /// part.
    pub from_an_earlier_part: SeasonSet,
}

impl OtherSeasons {
    /// `seasons`, however a file says that it is of one.
    pub fn all(seasons: impl IntoIterator<Item = i32>) -> Self {
        let seasons: SeasonSet = seasons.into_iter().collect();
        OtherSeasons {
            by_tag: seasons,
            by_name: seasons,
            from_an_earlier_part: SeasonSet::default(),
        }
    }

    pub fn is_empty(self) -> bool {
        self == OtherSeasons::default()
    }

    /// Whether a file of `season` is another entry's. `tagged` is whether
    /// its own tag gives the season.
    pub fn has(self, season: i32, tagged: bool) -> bool {
        match tagged {
            true => self.by_tag.contains(season),
            false => self.by_name.contains(season),
        }
    }
}

/// The day each episode of a series airs, as far as it is known
/// (`local_metadata::episode_air_dates`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AirDates(BTreeMap<i32, Date>);

impl FromIterator<(i32, Date)> for AirDates {
    fn from_iter<T: IntoIterator<Item = (i32, Date)>>(dates: T) -> Self {
        AirDates(dates.into_iter().collect())
    }
}

impl AirDates {
    pub(crate) fn of(&self, episode: i32) -> Option<Date> {
        self.0.get(&episode).copied()
    }

    /// The day before which `episode` has not aired: its own date, or with
    /// none known the last known one of the episodes before it.
    fn no_earlier_than(&self, episode: i32) -> Option<Date> {
        self.0.range(..=episode).next_back().map(|(_, day)| *day)
    }
}

/// A series' offset and reading, resolved once from its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Numbering {
    pub offset: i32,
    pub reading: Reading,
    /// The season whose tags count on from the earlier entries in it
    /// ([`Series::tag_season`]): `S06E07` is Steel Ball Run 2nd - 3rd
    /// STAGE's episode 6, `S01E13` is Spy x Family Part 2's episode 1.
    /// Every other tag counts within its own season.
    ///
    /// Apart from `offset`, because a tag counts from the start of its
    /// season and a bare number from the start of the show: Re:Zero 2nd
    /// Season Part 2's episode 1 is `S02E14` and `- 39`.
    ///
    /// [`Series::tag_season`]: crate::models::series::Series::tag_season
    pub tag_season: Option<TagSeason>,
    /// How many episodes the series has, when known. Under
    /// [`Reading::Either`] a number that is one of them is that episode
    /// and never also an earlier one counted on (see
    /// [`Numbering::accepts`]).
    pub own_count: Option<i32>,
    /// The files' numbers count within the season named before them as a
    /// tag's do (`S2 - 15` is `S02E15`). Said of one release
    /// (`cour_tags::numbering_for`), never of a series: `S2 - 05` is as
    /// often the entry's own fifth.
    pub marks_are_tags: bool,
    /// The seasons this one release numbers in its own way, over
    /// `tag_season` (`cour_tags::numbering_for`). Empty for a series.
    pub release_seasons: ReleaseSeasons,
    /// The seasons whose files hold none of the series' episodes. A tag of
    /// season 1 is the series' own by itself, as Ryokan and some groups name
    /// every entry; beside `S02` files it is the show's first season. Said of
    /// one release (`cour_tags::numbering_for`), empty for a series' row.
    pub other_seasons: OtherSeasons,
    /// The season the series' title gives with a bare number at its end
    /// (`identify::NumberedSeason`), for the searches, which have the
    /// franchise that says so. `None` in the series' row.
    pub numbered_season: Option<i32>,
}

impl Default for Numbering {
    fn default() -> Self {
        Numbering::relative()
    }
}

/// A bare offset reads as [`Reading::Either`]. Callers with a series row
/// use [`crate::models::series::Series::numbering`].
impl From<i32> for Numbering {
    fn from(offset: i32) -> Self {
        Numbering::either(offset)
    }
}

/// The series page's line under the Episode numbering select: what
/// "Automatic" means for this series, and what a choice does when there
/// is nothing to count on from.
pub fn setting_hint(
    offset: i32,
    source: OffsetSource,
    setting: NumberingSetting,
    tag_season: Option<TagSeason>,
) -> String {
    let offset = offset.max(0);
    let first_absolute = offset.saturating_add(1);
    if offset == 0 {
        match tag_season {
            Some(TagSeason { season, prior }) if setting != NumberingSetting::AniList => {
                return format!(
                    "Releases are read from episode 1, except ones tagged like TVDB, where episode 1 is S{season:02}E{:02}. Pick AniList if its release groups number it from 1.",
                    prior.saturating_add(1)
                );
            }
            Some(_) => {}
            None => {
                return "No earlier episodes are known for this series, so releases are read from episode 1 whichever numbering is picked."
                    .to_string();
            }
        }
    }
    match setting {
        NumberingSetting::Absolute => format!(
            "Releases count on from the earlier entries: episode 1 is numbered {first_absolute}, and a number up to {offset} belongs to an earlier entry."
        ),
        NumberingSetting::AniList => {
            "Releases number this series from 1, the way AniList does.".to_string()
        }
        NumberingSetting::Automatic if source == OffsetSource::Split => format!(
            "Automatic: this series continues an entry it shares with earlier parts on MyAnimeList and TVDB, so episode 1 is numbered {first_absolute}. Pick AniList if its release groups number it from 1."
        ),
        NumberingSetting::Automatic => format!(
            "Automatic: a release may number episode 1 as 1 or as {first_absolute}, counting the earlier seasons. Pick one when the release groups for this series agree on it."
        ),
    }
}

/// The season of the title's episode claim when it is a real season tag
/// (`S01E07`, `1x07`), the claim [`Numbering::for_tag`] reads within its
/// season. A season marker before a bare number (`S2 - 05`) is not one:
/// the import reads those as bare numbers, unless the release shows that
/// they count as tags ([`Numbering::marks_are_tags`]).
pub fn season_tag(parsed: &crate::services::release_title::ParsedTitle) -> Option<i32> {
    parsed
        .episodes
        .as_ref()
        .filter(|claim| claim.rule == crate::services::release_title::ClaimRule::Tag)
        .and_then(|claim| claim.season)
}

impl Numbering {
    /// No offset: every number is the series' own.
    pub const fn relative() -> Self {
        Numbering {
            offset: 0,
            reading: Reading::Relative,
            tag_season: None,
            own_count: None,
            marks_are_tags: false,
            release_seasons: ReleaseSeasons::NONE,
            other_seasons: OtherSeasons {
                by_tag: SeasonSet(0),
                by_name: SeasonSet(0),
                from_an_earlier_part: SeasonSet(0),
            },
            numbered_season: None,
        }
    }

    /// The reading for an offset with no known source.
    pub fn either(offset: i32) -> Self {
        Numbering::resolve(offset, OffsetSource::Unknown, NumberingSetting::Automatic)
    }

    /// The rule for a series with offset `offset` from `source` and the
    /// user's `setting`. An offset of 0 (or below) is always relative:
    /// there is nothing to count on from.
    pub fn resolve(offset: i32, source: OffsetSource, setting: NumberingSetting) -> Self {
        let offset = offset.max(0);
        if offset == 0 {
            return Numbering::relative();
        }
        let reading = match setting {
            NumberingSetting::AniList => Reading::Relative,
            NumberingSetting::Absolute => Reading::Absolute,
            NumberingSetting::Automatic if source == OffsetSource::Split => Reading::Absolute,
            NumberingSetting::Automatic => Reading::Either,
        };
        Numbering {
            offset,
            reading,
            tag_season: None,
            own_count: None,
            marks_are_tags: false,
            release_seasons: ReleaseSeasons::NONE,
            other_seasons: OtherSeasons::default(),
            numbered_season: None,
        }
    }

    /// The same rule knowing the series has `count` episodes.
    pub fn with_own_count(self, count: Option<i32>) -> Self {
        Numbering {
            own_count: count
                .and_then(|c| crate::services::anilist::plausible_episode_count(c.into())),
            ..self
        }
    }

    /// The same rule with the tags of `tag_season` counting on
    /// ([`Numbering::tag_season`]).
    pub fn with_tag_season(self, tag_season: Option<TagSeason>) -> Self {
        Numbering { tag_season, ..self }
    }

    /// The same rule for a release whose season markers count as tags
    /// ([`Numbering::marks_are_tags`]).
    pub fn with_marks_as_tags(self) -> Self {
        Numbering {
            marks_are_tags: true,
            ..self
        }
    }

    /// The same rule for a release whose tags of `season` read as `reading`
    /// says. A season that can't be told stays so: its files can name it in
    /// two ways, each read by itself. `None` for a season there is no room
    /// for, which no show has.
    pub fn with_release_season(mut self, season: i32, reading: SeasonReading) -> Option<Self> {
        let slot = ReleaseSeasons::slot(season)?;
        let slot = self.release_seasons.0.get_mut(slot)?;
        *slot = match reading {
            SeasonReading::From(prior) if *slot != ReleaseSeasons::UNKNOWN => {
                i16::try_from(prior).unwrap_or(ReleaseSeasons::UNKNOWN)
            }
            _ => ReleaseSeasons::UNKNOWN,
        };
        Some(self)
    }

    /// The same rule without how this one release numbers its seasons: as
    /// the series' releases are read. Whose the seasons are stays known
    /// ([`Numbering::other_seasons`]).
    pub fn of_the_series(mut self) -> Self {
        self.release_seasons = ReleaseSeasons::NONE;
        self.marks_are_tags = false;
        self
    }

    /// Whether the season a file of this release names doesn't say which
    /// episodes it holds ([`SeasonReading::Unknown`]). It is none of the
    /// series' then, whatever its number.
    pub fn is_unread(&self, span: &crate::services::media::EpisodeSpan) -> bool {
        span.season
            .or(span.marked_season)
            .and_then(|season| self.release_seasons.get(season))
            == Some(SeasonReading::Unknown)
    }

    /// The season a file's number counts within: its tag's, or its
    /// marker's where this release's markers count as tags.
    pub fn season_of(&self, span: &crate::services::media::EpisodeSpan) -> Option<i32> {
        span.season.or_else(|| {
            span.marked_season
                .filter(|season| self.marks_are_tags && self.tag_counts_on(*season))
        })
    }

    /// The offset absolute numbers carry, 0 when none are read (no
    /// offset, or AniList numbering chosen).
    pub fn absolute_offset(&self) -> i32 {
        match self.reading {
            Reading::Relative => 0,
            Reading::Either | Reading::Absolute => self.offset,
        }
    }

    /// How many episodes a tag of `season` counts on from
    /// ([`Numbering::release_seasons`], [`Numbering::tag_season`]), `None`
    /// when it counts within its season.
    pub fn tag_prior(&self, season: i32) -> Option<i32> {
        match self.release_seasons.get(season) {
            Some(SeasonReading::From(prior)) => Some(prior),
            Some(SeasonReading::Unknown) => None,
            None => self
                .tag_season
                .filter(|tag| tag.season == season)
                .map(|tag| tag.prior),
        }
    }

    /// True when a tag of `season` counts on from the earlier entries.
    pub fn tag_counts_on(&self, season: i32) -> bool {
        self.tag_prior(season).is_some()
    }

    /// Whether a file of `season` in this release holds none of the series'
    /// episodes ([`Numbering::other_seasons`]). `span` is what its name says.
    pub fn leaves_out(&self, season: i32, span: &crate::services::media::EpisodeSpan) -> bool {
        let others = self.other_seasons;
        let counts_in = self.season_of(span);
        if counts_in == Some(season) {
            // A later season of a show in one entry is one of the others
            // until the mappings have placed it.
            return others.has(season, true) && !self.tag_counts_on(season);
        }
        // A number read as the season's tag would be is the series' own.
        let reads_as_its_tag = || {
            counts_in.is_none()
                && self
                    .tag_prior(season)
                    .is_some_and(|prior| span.first > prior && self.run_offset(span.first) == prior)
        };
        others.has(season, false)
            || others.from_an_earlier_part.contains(season) && !reads_as_its_tag()
    }

    /// The episodes the `numbers` of a release of season `season` are when
    /// its group numbers the season on through its parts: `Mushoku Tensei
    /// S2 - 13`, after a first part of 12, is Part 2's episode 1. `None`
    /// unless they can only be that: past the series' own count, and within
    /// it once counted on.
    ///
    /// For a number with no real tag, which counts on from
    /// [`Numbering::offset`] wherever a file is read. So only where that is
    /// what comes before the entry in its season: Re:Zero 2nd Season Part 2's
    /// `S2 - 14` would be imported as its episode 14.
    pub fn counted_on_in_season(
        &self,
        season: i32,
        numbers: &HashSet<i32>,
    ) -> Option<HashSet<i32>> {
        let prior = self
            .tag_prior(season)
            .filter(|prior| self.reading == Reading::Either && *prior == self.offset)?;
        let count = self.own_count?;
        let (first, last) = (*numbers.iter().min()?, *numbers.iter().max()?);
        (first > prior && last > count && last - prior <= count)
            .then(|| numbers.iter().map(|n| n - prior).collect())
    }

    /// The reading for the numbers of a release whose claim is a real
    /// season tag of season `tag_season` (`S01E07`), `None` for every
    /// other claim. A tag of [`Numbering::tag_season`] reads absolute
    /// only, from the episodes before the entry in that season (`S01E13`
    /// is no episode 13 of Spy x Family Part 2). Any other tag counts
    /// within its season, so under [`Reading::Absolute`] it reads
    /// relative.
    pub fn for_tag(self, tag_season: Option<i32>) -> Self {
        let Some(season) = tag_season else {
            return self;
        };
        match self.tag_prior(season) {
            Some(prior) if prior > 0 => Numbering {
                offset: prior,
                reading: Reading::Absolute,
                ..self
            },
            _ if self.reading == Reading::Absolute => Numbering {
                reading: Reading::Relative,
                ..self
            },
            _ => self,
        }
    }

    /// The reading for a target already counted on by `offset`, as the
    /// franchise pass searches one: every number as it stands. The season
    /// the entry's tags count on in stays one of its own (`S01E16` for a
    /// second cour's episode 3 after 13), unless those tags start from
    /// another episode than `offset` and the target is no number of theirs.
    pub fn counted_on(self, offset: i32) -> Self {
        Numbering {
            tag_season: self
                .tag_season
                .filter(|tag| tag.prior == offset)
                .map(|tag| TagSeason { prior: 0, ..tag }),
            numbered_season: self.numbered_season,
            ..Numbering::relative()
        }
    }

    /// Whether the bare `numbers` of one release are a range the series
    /// could hold by its length, but one that starts inside the series'
    /// count and ends past it: New-raws' `S2 - 12~24` for a season of 13.
    /// The season's own numbers would stop at its last episode, so the low
    /// ones are not its episodes 12 and 13 either.
    ///
    /// Three numbers or more. Two can be one file, and a double-length
    /// finale is often one episode more to a group than to AniList.
    fn runs_past_the_end(&self, numbers: &HashSet<i32>) -> bool {
        let (Some(count), Some(&first), Some(&last)) =
            (self.own_count, numbers.iter().min(), numbers.iter().max())
        else {
            return false;
        };
        numbers.len() > 2 && first <= count && last > count && last - first < count
    }

    /// Whether such a range is the series' episodes counted on from the
    /// entries before it: past the offset, and inside the count once the
    /// offset is off (`12~24` after a first season of 11 is 1 to 13).
    pub fn counts_on_past_the_end(&self, numbers: &HashSet<i32>) -> bool {
        self.reading == Reading::Either
            && self.runs_past_the_end(numbers)
            && numbers
                .iter()
                .all(|n| *n > self.offset && self.own_count.is_some_and(|c| n - self.offset <= c))
    }

    /// Whether the bare `numbers` of a pack run from the part before the
    /// series to the series' last episode: `38` to `59` for ten episodes
    /// after 49. None of them is a number the series itself has, so the ones
    /// up to the offset are the earlier part's.
    ///
    /// It has to end on that very number, as a run counted from another start
    /// passes it or stops short. Ask it for a later part of a season only:
    /// for a second season of 12 after a first of 24, `13` to `36` can be the
    /// 24 of a third one, counted on from the second.
    pub fn runs_into_the_series(&self, numbers: &HashSet<i32>) -> bool {
        let Some(count) = self.own_count.filter(|count| *count > 1) else {
            return false;
        };
        let last = self.offset.saturating_add(count);
        self.reading == Reading::Either
            && self.offset > 0
            && numbers.iter().all(|n| (count + 1..=last).contains(n))
            && (self.offset..=last).all(|n| numbers.contains(&n))
    }

    /// Whether the bare `numbers` are one run as long as the series, ending
    /// past its count, from a start nothing known explains: `(14-26)` for 13
    /// episodes after 12, whose group counts 13 before them. It is this
    /// season one number off, or another entry's pack.
    ///
    /// A run of any other length says less: `(13-25)` for 12 after 12 has an
    /// extra episode, and `(14-20)` is a part of something.
    fn counts_from_elsewhere(&self, numbers: &HashSet<i32>) -> bool {
        let (Some(count), Some(&first), Some(&last)) =
            (self.own_count, numbers.iter().min(), numbers.iter().max())
        else {
            return false;
        };
        let starts_after = |before: i32| first == before.saturating_add(1);
        numbers.len() > 2
            && usize::try_from(count).is_ok_and(|count| numbers.len() == count)
            && last - first < count
            && last > count
            && !starts_after(self.absolute_offset())
            && !self.tag_season.is_some_and(|tag| starts_after(tag.prior))
    }

    /// The season a release's `numbers` count in: its tag's. With no tag it is
    /// the TVDB season the series starts part-way into, for a range with no
    /// number that is one of the series' episodes by its own count or by
    /// [`Numbering::offset`]: `S4 - 29~35` says what `S04E29-35` does.
    fn season_counted_in(&self, tag: Option<i32>, numbers: &HashSet<i32>) -> Option<i32> {
        let count = self.own_count.unwrap_or(0);
        let held = |n: &i32| {
            let counted_on = n.saturating_sub(self.absolute_offset());
            *n <= count || (1..=count).contains(&counted_on)
        };
        tag.or_else(|| {
            self.tag_season
                .filter(|_| numbers.len() > 1 && !numbers.iter().any(held))
                .map(|tag| tag.season)
        })
    }

    /// Whether the season a release counts in puts its `numbers` past the
    /// series' last episode there. All of them, as `S04E29-35` for The Final
    /// Season Part 2, which is `S04E17` to `S04E28`, or a range that isn't cut
    /// where the series is ([`Numbering::runs_past_the_end`]), as `S04E27-35`.
    fn is_past_the_end_of(&self, season: Option<i32>, numbers: &HashSet<i32>) -> bool {
        let prior = season
            .and_then(|season| self.tag_prior(season))
            .filter(|prior| *prior > 0);
        let (Some(prior), Some(count)) = (prior, self.own_count) else {
            return false;
        };
        let own: HashSet<i32> = numbers.iter().map(|n| n.saturating_sub(prior)).collect();
        !own.is_empty() && own.iter().all(|n| *n > count) || self.runs_past_the_end(&own)
    }

    /// The reading for a whole release holding `numbers`: a season tag's
    /// ([`Numbering::for_tag`]), or absolute for a range that counts on past
    /// the series' end.
    ///
    /// `None` when nothing says which episodes the range holds, so no
    /// automatic path takes it: its season puts it past the series' end
    /// ([`Numbering::is_past_the_end_of`]), or it is the whole season
    /// counted from a number that fits neither the season nor the offset, or
    /// the title names a later season and its range runs past that season's
    /// end without fitting the offset.
    pub fn for_release(
        self,
        release: &crate::services::release_title::ParsedTitle,
        numbers: &HashSet<i32>,
    ) -> Option<Self> {
        let tag = season_tag(release);
        if tag.is_none() && self.counts_from_elsewhere(numbers) {
            return None;
        }
        if self.is_past_the_end_of(self.season_counted_in(tag, numbers), numbers) {
            return None;
        }
        if tag.is_some() || self.reading == Reading::Absolute || !self.runs_past_the_end(numbers) {
            return Some(self.for_tag(tag));
        }
        if self.counts_on_past_the_end(numbers) {
            return Some(Numbering {
                reading: Reading::Absolute,
                ..self
            });
        }
        let names_a_later_season =
            !release.seasons.hint_only && release.season_hint().is_some_and(|season| season > 1);
        (!names_a_later_season).then_some(self)
    }

    /// True when the release numbers `parsed` hold episode `episode`.
    /// Under [`Reading::Absolute`] every number has to be past the
    /// offset: a run reaching back into an earlier part (`- 01-02` for
    /// Steel Ball Run 2nd - 3rd STAGE) is no release of this one, which is
    /// how the import and RSS read it too. Under [`Reading::Either`] the
    /// counted-on number is read only past the series' own count: in a
    /// sequel longer than what came before it (Mob Psycho 100 II, 13
    /// episodes after 12) `- 13` is its finale, and taken as episode 1
    /// an upgrade replaced the real episode 1 with it.
    pub fn accepts(&self, parsed: &HashSet<i32>, episode: i32) -> bool {
        let counted_on = episode.saturating_add(self.offset);
        let relative = || parsed.contains(&episode);
        let absolute = || self.offset > 0 && parsed.contains(&counted_on);
        let own = || self.own_count.is_some_and(|count| counted_on <= count);
        match self.reading {
            Reading::Relative => relative(),
            Reading::Absolute => absolute() && parsed.iter().all(|n| *n > self.offset),
            Reading::Either => relative() || absolute() && !own(),
        }
    }

    /// True when a number can be one of the series' own episodes and an
    /// earlier one counted on: the series has, or may have, more episodes
    /// than came before it.
    pub fn reads_both_ways(&self) -> bool {
        self.reading == Reading::Either
            && self.offset > 0
            && self.own_count.is_none_or(|count| count > self.offset)
    }

    /// Whether `release`, which names `episode` among its `numbers`, was
    /// out on `posted`, too early to hold it as the series' own.
    ///
    /// [`Numbering::accepts`] takes a number the series has for the
    /// series' own, as most groups mean it. A few write the season and
    /// still count on from the one before: New-raws' `Oshi No Ko S2 - 12`,
    /// after a first season of 11, is episode 1. Nothing in such a title
    /// says so, but it is out with episode 1, months before 12 airs.
    ///
    /// Only for a release whose numbers all read both ways, and never on a
    /// missing date. One out before the counted-on episode aired as well
    /// says nothing: the whole season was out early.
    pub fn posted_too_early(
        &self,
        release: &crate::services::release_title::ParsedTitle,
        numbers: &HashSet<i32>,
        episode: i32,
        posted: Date,
        aired: &AirDates,
    ) -> bool {
        let (Some(&first), Some(&last)) = (numbers.iter().min(), numbers.iter().max()) else {
            return false;
        };
        if !self
            .for_release(release, numbers)
            .is_some_and(|reading| reading.reads_both_ways())
            || !numbers.contains(&episode)
            || first <= self.offset
        {
            return false;
        }
        let too_early_for = |day: Date| (day - posted).whole_days() > EARLY_RELEASE_DAYS;
        aired.no_earlier_than(last).is_some_and(too_early_for)
            && !aired
                .0
                .get(&(first - self.offset))
                .is_some_and(|day| too_early_for(*day))
    }

    /// [`Numbering::accepts`] for a pack. The import reads a pack's
    /// files one at a time and skips an earlier part's (`01` in Steel
    /// Ball Run's `01-12`), so a run reaching back past the offset still
    /// holds this part's episodes; only a single file is refused for it.
    pub fn pack_accepts(&self, parsed: &HashSet<i32>, episode: i32) -> bool {
        match self.reading {
            Reading::Absolute => {
                self.offset > 0 && parsed.contains(&episode.saturating_add(self.offset))
            }
            Reading::Either | Reading::Relative => self.accepts(parsed, episode),
        }
    }

    /// Whether the pack `release`, its bare `numbers` as the series' names
    /// read them, can hold an earlier entry's episodes and this one's,
    /// numbered through (`01-24` for twelve episodes after twelve). The
    /// import reads each file on its own, so `01` and `13` are both episode
    /// 1 and it refuses the pack. Not when the series has every number
    /// itself, nor while its count is unknown.
    ///
    /// The numbers of a season in two entries are the same: ask
    /// [`identify::holds_the_target_and_the_next`] too.
    ///
    /// [`identify::holds_the_target_and_the_next`]: crate::services::identify::holds_the_target_and_the_next
    pub fn pack_spans_entries(
        &self,
        release: &crate::services::release_title::ParsedTitle,
        numbers: &HashSet<i32>,
    ) -> bool {
        let (Some(&first), Some(&last)) = (numbers.iter().min(), numbers.iter().max()) else {
            return false;
        };
        self.reading == Reading::Either
            && self.offset > 0
            && release.is_batch()
            && season_tag(release).is_none()
            && first <= self.offset
            && last.saturating_sub(self.offset) >= first
            && self.own_count.is_some_and(|count| last > count)
    }

    /// [`Numbering::pack_spans_entries`] by the season `release` gives, which
    /// counts from its own start: `S2 (01-25)` holds the thirteen episodes
    /// before Re:Zero 2nd Season Part 2 and its twelve, 38 episodes into the
    /// show. A title that names a part as well is that part's own (`2nd
    /// Season Part 2 (01-14)`, two extras at the end).
    ///
    /// It says where the pack begins, not that the series can't take it:
    /// where its files give the season (`S02E14`), the import places them.
    pub fn pack_spans_its_season(
        &self,
        release: &crate::services::release_title::ParsedTitle,
        numbers: &HashSet<i32>,
    ) -> bool {
        let (Some(&first), Some(&last)) = (numbers.iter().min(), numbers.iter().max()) else {
            return false;
        };
        let seasons = &release.seasons;
        let names_a_part =
            seasons.part.is_some() && !seasons.part_is_volume && seasons.parts.is_empty();
        let before = release
            .season_hint()
            .filter(|_| !seasons.hint_only && !names_a_part)
            .and_then(|season| self.tag_prior(season));
        release.is_batch()
            && season_tag(release).is_none()
            && before.is_some_and(|before| first <= before && last.saturating_sub(before) >= first)
            && self.own_count.is_some_and(|count| last > count)
    }

    /// True when a release whose seasons `parsed` reads may be this
    /// series under the season gate: its own `expected` season, the one its
    /// title only numbers ([`Numbering::numbered_season`]), or the TVDB
    /// season its tags count on in (`S06E07` for Steel Ball Run 2nd -
    /// 3rd STAGE, whose own name names no season). Unless every number
    /// counts on, only a real tag says TVDB's season: Bungo Stray Dogs 5 is
    /// in TVDB's third, and `3rd Season - 05` is another entry's. `anchors`
    /// are the series' names: a sequel to them is another season with no
    /// number ([`ParsedTitle::is_sequel_to`]).
    ///
    /// [`ParsedTitle::is_sequel_to`]: crate::services::release_title::ParsedTitle::is_sequel_to
    pub fn season_allowed(
        &self,
        parsed: &crate::services::release_title::ParsedTitle,
        expected: i32,
        anchors: &crate::services::release_title::SeriesAnchors,
    ) -> bool {
        let fits = |season: i32| {
            !parsed.conflicts_with_season(season) && !parsed.is_sequel_to(season, anchors)
        };
        fits(expected)
            || self.numbered_season.is_some_and(fits)
            || self.tag_season.is_some_and(|tag| {
                fits(tag.season)
                    && (self.reading == Reading::Absolute || season_tag(parsed) == Some(tag.season))
            })
    }

    /// The offset a file name's span (`season` from
    /// [`Numbering::season_of`]) starting at `first` is read with: a tag
    /// counts within its season
    /// (offset 0) unless it names [`Numbering::tag_season`]; a bare number
    /// per [`Numbering::run_offset`].
    pub fn file_offset(&self, season: Option<i32>, first: i32) -> i32 {
        match season {
            Some(season) => self.tag_prior(season).unwrap_or(0),
            None => self.run_offset(first),
        }
    }

    /// The number a search query names for `episode`: the absolute one
    /// when only that reading counts, else the episode's own (the
    /// franchise pass queries the absolute number under
    /// [`Reading::Either`]).
    pub fn query_episode(&self, episode: i32) -> i32 {
        match self.reading {
            Reading::Absolute => episode.saturating_add(self.offset),
            Reading::Either | Reading::Relative => episode,
        }
    }

    /// The offset a bare run starting at `first` is read with when
    /// nothing else says which numbering it uses: under
    /// [`Reading::Either`] a run past the offset is absolute, under the
    /// other two the reading decides.
    /// The caller drops a number that comes out at or below 0.
    pub fn run_offset(&self, first: i32) -> i32 {
        match self.reading {
            Reading::Relative => 0,
            Reading::Absolute => self.offset,
            Reading::Either if self.offset > 0 && first > self.offset => self.offset,
            Reading::Either => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn set(nums: &[i32]) -> HashSet<i32> {
        nums.iter().copied().collect()
    }

    #[rstest]
    #[case::no_offset_is_relative(
        0,
        OffsetSource::Split,
        NumberingSetting::Automatic,
        Reading::Relative
    )]
    #[case::split_reads_absolute(
        1,
        OffsetSource::Split,
        NumberingSetting::Automatic,
        Reading::Absolute
    )]
    #[case::walk_reads_either(47, OffsetSource::Walk, NumberingSetting::Automatic, Reading::Either)]
    #[case::rule_reads_either(12, OffsetSource::Rule, NumberingSetting::Automatic, Reading::Either)]
    #[case::unknown_reads_either(
        47,
        OffsetSource::Unknown,
        NumberingSetting::Automatic,
        Reading::Either
    )]
    #[case::anilist_wins(1, OffsetSource::Split, NumberingSetting::AniList, Reading::Relative)]
    #[case::absolute_wins(47, OffsetSource::Walk, NumberingSetting::Absolute, Reading::Absolute)]
    #[case::absolute_without_offset(
        0,
        OffsetSource::Walk,
        NumberingSetting::Absolute,
        Reading::Relative
    )]
    fn resolve_picks_the_reading(
        #[case] offset: i32,
        #[case] source: OffsetSource,
        #[case] setting: NumberingSetting,
        #[case] reading: Reading,
    ) {
        assert_eq!(Numbering::resolve(offset, source, setting).reading, reading);
    }

    #[test]
    fn a_pack_numbered_through_two_seasons_spans_them() {
        let spans = |numbering: Numbering, title: &str| {
            let release = crate::services::release_title::parse(title);
            let anchors = crate::services::release_title::SeriesAnchors::default();
            let numbers = release.for_series(&anchors).episodes;
            numbering.pack_spans_entries(&release, &numbers)
        };
        let both =
            "[SubsPlease] Sono Bisque Doll wa Koi wo Suru (01-24) (1080p) [Unofficial Batch]";
        let second = Numbering::either(12).with_own_count(Some(12));
        assert!(spans(second, both));
        // Its own run, counted on or not, and a tag's own season.
        assert!(!spans(second, "[Group] Show (13-24) (1080p) [Batch]"));
        assert!(!spans(second, "[Group] Show (01-12) (1080p) [Batch]"));
        assert!(!spans(second, "[Group] Show S02E01-E24 (1080p) [Batch]"));
        // A sequel longer than what came before has the whole run itself.
        let longer = Numbering::either(12).with_own_count(Some(24));
        assert!(!spans(longer, both));
        // Its count unknown, a first season, and a split part, which drops
        // the earlier part's files.
        assert!(!spans(Numbering::either(12), both));
        assert!(!spans(Numbering::relative().with_own_count(Some(12)), both));
        let split = Numbering::resolve(12, OffsetSource::Split, NumberingSetting::Automatic);
        assert!(!spans(split.with_own_count(Some(12)), both));
    }

    #[test]
    fn a_pack_of_the_named_season_spans_its_parts() {
        let second_part = Numbering::either(38)
            .with_own_count(Some(12))
            .with_tag_season(Some(TagSeason {
                season: 2,
                prior: 13,
            }));
        let spans = |title: &str| {
            let release = crate::services::release_title::parse(title);
            let anchors = crate::services::release_title::SeriesAnchors::default();
            let numbers = release.for_series(&anchors).episodes;
            assert!(numbers.len() > 2, "{title}");
            second_part.pack_spans_its_season(&release, &numbers)
        };
        for title in [
            "[Group] Show S2 (01-25) (1080p) [Batch]",
            "[Group] Show 2nd Season (01-25) (1080p) [Batch]",
            "[Group] Show S2 Part 1+2 (01-25) (1080p) [Batch]",
        ] {
            assert!(spans(title), "{title}");
        }
        for title in [
            // Its own episodes, counted from the season's start, the part's
            // and the show's.
            "[Group] Show S2 (14-25) (1080p) [Batch]",
            "[Group] Show S2 (01-12) (1080p) [Batch]",
            "[Group] Show S2 (39-50) (1080p) [Batch]",
            // With two extras at the end.
            "[Group] Show 2nd Season Part 2 (01-14) [Batch]",
            // The first part's.
            "[Group] Show S2 (01-13) (1080p) [Batch]",
            // The first season's, which has as many.
            "[Group] Show S1 (01-25) (1080p) [Batch]",
            "[Group] Show (01-25) (1080p) [Batch]",
        ] {
            assert!(!spans(title), "{title}");
        }
    }

    #[test]
    fn negative_offsets_read_as_none() {
        assert_eq!(
            Numbering::resolve(-3, OffsetSource::Walk, NumberingSetting::Absolute),
            Numbering::relative()
        );
    }

    #[test]
    fn steel_ball_run_reads_one_number_per_episode() {
        // 2nd - 3rd STAGE: offset 1 from the split, absolute only.
        let n = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic);
        assert!(n.accepts(&set(&[7]), 6), "- 07 is episode 6");
        assert!(!n.accepts(&set(&[6]), 6), "- 06 is episode 5");
        assert!(!n.accepts(&set(&[1]), 1), "- 01 is 1st STAGE's");
        assert!(n.accepts(&set(&[2]), 1));
        assert_eq!(n.query_episode(6), 7);
        assert_eq!(n.run_offset(1), 1, "- 01 comes out as episode 0, no slot");
        assert_eq!(n.run_offset(7), 1);
    }

    #[test]
    fn either_keeps_the_thirty_rule() {
        let n = Numbering::either(47);
        assert!(n.accepts(&set(&[5]), 5));
        assert!(n.accepts(&set(&[52]), 5));
        assert!(!n.accepts(&set(&[6]), 5));
        assert_eq!(n.query_episode(5), 5);
        assert_eq!(n.run_offset(47), 0, "at the offset stays relative");
        assert_eq!(n.run_offset(48), 47);
    }

    #[test]
    fn relative_ignores_the_offset() {
        let n = Numbering::resolve(47, OffsetSource::Walk, NumberingSetting::AniList);
        assert!(n.accepts(&set(&[5]), 5));
        assert!(!n.accepts(&set(&[52]), 5));
        assert_eq!(n.absolute_offset(), 0);
        assert_eq!(n.run_offset(52), 0);
    }

    #[test]
    fn a_tag_stays_relative_under_absolute_unless_it_names_the_split_season() {
        let n = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 6,
                prior: 1,
            }));
        assert_eq!(n.for_tag(Some(1)).reading, Reading::Relative);
        assert_eq!(n.for_tag(Some(6)), n, "S06E07 counts on from 1st STAGE");
        assert_eq!(n.for_tag(None), n);
        assert!(n.for_tag(Some(6)).accepts(&set(&[7]), 6));
        assert_eq!(n.file_offset(Some(6), 7), 1);
        assert_eq!(n.file_offset(Some(1), 7), 0);
        assert_eq!(n.file_offset(None, 7), 1);
        let either = Numbering::either(47).with_tag_season(Some(TagSeason {
            season: 3,
            prior: 47,
        }));
        assert_eq!(either.for_tag(Some(1)), either);
        assert_eq!(either.file_offset(Some(1), 52), 0);
        assert_eq!(either.file_offset(None, 52), 47);
        assert_eq!(Numbering::either(47).file_offset(Some(3), 52), 0);
    }

    /// A rule's entry that TVDB keeps inside an earlier entry's season
    /// (Spy x Family Part 2, offset 12, TVDB `S01E13` to `S01E25`): a tag
    /// of that season counts on, any other within its season.
    #[test]
    fn a_tag_of_the_season_a_rule_sits_in_counts_on() {
        let n = Numbering::resolve(12, OffsetSource::Rule, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 1,
                prior: 12,
            }));
        assert_eq!(n.reading, Reading::Either);
        assert_eq!(n.file_offset(Some(1), 13), 12, "S01E13 is episode 1");
        assert_eq!(n.file_offset(Some(1), 25), 12);
        assert_eq!(n.file_offset(Some(2), 5), 0, "S02E05 counts within S02");
        assert_eq!(n.file_offset(None, 13), 12);
        assert_eq!(n.file_offset(None, 5), 0);
        let tagged = n.for_tag(Some(1));
        assert_eq!(tagged.reading, Reading::Absolute);
        assert!(tagged.accepts(&set(&[13]), 1));
        assert!(!tagged.accepts(&set(&[13]), 13), "S01E13 is no episode 13");
        assert!(!tagged.accepts(&set(&[1]), 1), "S01E01 is the first cour's");
        assert_eq!(n.for_tag(Some(2)), n);
        assert_eq!(n.for_tag(None), n);
    }

    /// The franchise pass counts episode 3 on to 16 itself, so the tag
    /// adds nothing more and still names one of the cour's seasons.
    #[test]
    fn a_target_counted_on_beforehand_keeps_the_season_its_tags_count_in() {
        let own = Numbering::either(13).with_tag_season(Some(TagSeason {
            season: 1,
            prior: 13,
        }));
        let pass = own.counted_on(13);
        let anchors = crate::services::release_title::SeriesAnchors::default();
        let release = |title: &str| crate::services::release_title::parse(title);
        let first = release("[Group] Show S01E16 (1080p).mkv");
        assert!(!Numbering::relative().season_allowed(&first, 2, &anchors));
        assert!(pass.season_allowed(&first, 2, &anchors));
        assert!(!pass.season_allowed(&release("[Group] Show S03E16.mkv"), 2, &anchors));
        assert!(pass.for_tag(Some(1)).accepts(&set(&[16]), 16));
        assert!(!pass.for_tag(Some(1)).accepts(&set(&[29]), 16));
        assert!(pass.for_tag(None).accepts(&set(&[16]), 16));
        // Re:Zero 2nd Season Part 2 is 13 into season 2 and 38 into the
        // show: 41 is no number of season 2.
        let rezero = Numbering::either(38).with_tag_season(Some(TagSeason {
            season: 2,
            prior: 13,
        }));
        assert_eq!(rezero.counted_on(38), Numbering::relative());
    }

    /// "Show 2" says no season, so its releases may be tagged as a first one
    /// (`Show 2 S01E05`). Its number adds the second and takes nothing away.
    #[test]
    fn a_season_the_title_only_numbers_is_one_more_that_is_allowed() {
        let own = Numbering {
            numbered_season: Some(2),
            ..Numbering::either(12)
        };
        let anchors = crate::services::release_title::SeriesAnchors::default();
        for (title, allowed) in [
            ("[Group] Show S2 - 05 (1080p).mkv", true),
            ("[Group] Show 2nd Season - 05 (1080p).mkv", true),
            ("[Group] Show 2 - 05 (1080p).mkv", true),
            ("[Group] Show 2 S01E05 (1080p).mkv", true),
            ("[Group] Show S3 - 05 (1080p).mkv", false),
        ] {
            let release = crate::services::release_title::parse(title);
            assert_eq!(
                own.season_allowed(&release, 0, &anchors),
                allowed,
                "{title}"
            );
            let pass = own.counted_on(12);
            assert_eq!(
                pass.season_allowed(&release, 0, &anchors),
                allowed,
                "{title}"
            );
        }
    }

    /// Mushoku Tensei II Part 2, 12 episodes after 12 in TVDB's season 2.
    #[test]
    fn a_season_numbered_on_through_its_parts_reads_past_the_count_only() {
        let part = |offset, prior, count| {
            Numbering::resolve(offset, OffsetSource::Rule, NumberingSetting::Automatic)
                .with_tag_season(Some(TagSeason { season: 2, prior }))
                .with_own_count(count)
        };
        let n = part(12, 12, Some(12));
        assert_eq!(n.counted_on_in_season(2, &set(&[13])), Some(set(&[1])));
        assert_eq!(n.counted_on_in_season(2, &set(&[24])), Some(set(&[12])));
        assert_eq!(
            n.counted_on_in_season(2, &set(&[13, 14])),
            Some(set(&[1, 2]))
        );
        // The first part's, a season's of both parts, and past the season.
        for numbers in [&[5][..], &[12, 13], &[25], &[]] {
            assert_eq!(n.counted_on_in_season(2, &set(numbers)), None);
        }
        assert_eq!(n.counted_on_in_season(1, &set(&[13])), None);
        // `- 13` can be the finale of a part of 13, and of one with no count.
        for count in [Some(13), None] {
            assert_eq!(
                part(12, 12, count).counted_on_in_season(2, &set(&[13])),
                None
            );
        }
        // A bare 14 of Re:Zero's is no episode past the 38 before it.
        let n = part(38, 13, Some(12));
        assert_eq!(n.counted_on_in_season(2, &set(&[14])), None);
    }

    /// Re:Zero 2nd Season Part 2: 38 episodes before it in the show, 13 in
    /// TVDB's season 2. A tag counts from the one, a bare number from the
    /// other.
    #[test]
    fn a_tag_counts_from_its_season_and_a_bare_number_from_the_show() {
        let n = Numbering::resolve(38, OffsetSource::Rule, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 2,
                prior: 13,
            }));
        assert_eq!(n.file_offset(Some(2), 14), 13, "S02E14 is episode 1");
        assert_eq!(n.file_offset(Some(2), 1), 13, "S02E01 is Part 1's");
        assert_eq!(n.file_offset(Some(1), 5), 0);
        assert_eq!(n.file_offset(None, 40), 38, "- 40 is episode 2");
        assert_eq!(n.file_offset(None, 2), 0);
        let tagged = n.for_tag(Some(2));
        assert!(tagged.accepts(&set(&[15]), 2));
        assert!(!tagged.accepts(&set(&[2]), 2));
        assert!(!tagged.accepts(&set(&[40]), 2));
        assert!(n.for_tag(None).accepts(&set(&[40]), 2));
        assert_eq!(n.query_episode(2), 2);
        // No TV season before it (an ONA cour): the tag counts on all the
        // same, and a bare number is the entry's own.
        let ona = Numbering::relative().with_tag_season(Some(TagSeason {
            season: 1,
            prior: 13,
        }));
        assert_eq!(ona.file_offset(Some(1), 14), 13);
        assert_eq!(ona.file_offset(None, 14), 0);
        assert!(ona.for_tag(Some(1)).accepts(&set(&[14]), 1));
        assert!(!ona.for_tag(Some(1)).accepts(&set(&[1]), 1));
        assert!(ona.for_tag(None).accepts(&set(&[1]), 1));
    }

    /// `S2 - 15` is `S02E15` only for a release said to be numbered so, and
    /// only behind the marker of the season the entry sits in.
    #[test]
    fn a_marker_is_a_tag_only_where_the_release_says_so() {
        let span = |name: &str| crate::services::media::parse_episode_span(name).unwrap();
        let marked = span("re zero kara hajimeru isekai seikatsu s2 - 15.mkv");
        assert_eq!((marked.season, marked.marked_season), (None, Some(2)));
        let series = Numbering::resolve(38, OffsetSource::Rule, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 2,
                prior: 13,
            }));
        let release = series.with_marks_as_tags();
        assert_eq!(series.season_of(&marked), None);
        assert_eq!(release.season_of(&marked), Some(2));
        assert_eq!(release.file_offset(release.season_of(&marked), 15), 13);
        for (name, season) in [
            ("show s02e15.mkv", Some(2)),
            ("show s3 - 15.mkv", None),
            ("show - 40.mkv", None),
        ] {
            assert_eq!(release.season_of(&span(name)), season, "{name}");
            assert_eq!(series.season_of(&span(name)), season, "{name}");
        }
    }

    /// Hunter x Hunter (2011) is one entry, and TVDB's `S02E01` its episode
    /// 59, `S03E01` its 137.
    #[test]
    fn each_season_of_a_release_has_its_own_reading() {
        let span = |name: &str| crate::services::media::parse_episode_span(name).unwrap();
        let read = |readings: &[(i32, SeasonReading)]| {
            readings
                .iter()
                .try_fold(Numbering::relative(), |n, (season, reading)| {
                    n.with_release_season(*season, *reading)
                })
        };
        let n = read(&[
            (2, SeasonReading::From(-58)),
            (3, SeasonReading::From(-136)),
            (4, SeasonReading::Unknown),
        ])
        .unwrap();
        assert_eq!(n.file_offset(Some(1), 5), 0);
        assert_eq!(n.file_offset(Some(2), 1), -58);
        assert_eq!(n.file_offset(Some(3), 1), -136);
        for (name, unread) in [
            ("show s03e01.mkv", false),
            ("show s04e01.mkv", true),
            ("show s4 - 01.mkv", true),
            ("show - 01.mkv", false),
        ] {
            assert_eq!(n.is_unread(&span(name)), unread, "{name}");
        }
        // Read as nothing under one of its names, it is nothing under both.
        for readings in [
            [SeasonReading::Unknown, SeasonReading::From(-58)],
            [SeasonReading::From(-58), SeasonReading::Unknown],
        ] {
            let n = read(&readings.map(|reading| (2, reading))).unwrap();
            assert!(n.is_unread(&span("show s02e01.mkv")), "{readings:?}");
            assert_eq!(n.tag_prior(2), None);
        }
        // A film's or an OVA's season 0 as well.
        let n = read(&[(0, SeasonReading::Unknown)]).unwrap();
        assert!(n.is_unread(&span("show s00e01.mkv")));
        assert!(!n.is_unread(&span("show s01e01.mkv")));
        assert_eq!(read(&[(64, SeasonReading::Unknown)]), None);
        assert_eq!(read(&[(-1, SeasonReading::Unknown)]), None);
    }

    #[test]
    fn an_absolute_run_never_reaches_into_the_earlier_part() {
        let n = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic);
        assert!(
            !n.accepts(&set(&[1, 2]), 1),
            "- 01-02 holds 1st STAGE's episode"
        );
        assert!(n.accepts(&set(&[2, 3]), 1));
        // Either never had the rule.
        assert!(Numbering::either(1).accepts(&set(&[1, 2]), 1));
        // A pack's files are imported one at a time, 1st STAGE's skipped.
        let pack: Vec<i32> = (1..=12).collect();
        assert!(n.pack_accepts(&set(&pack), 1));
        assert!(n.pack_accepts(&set(&pack), 11));
        assert!(!n.pack_accepts(&set(&pack), 12));
        assert!(Numbering::either(1).pack_accepts(&set(&pack), 12));
    }

    #[test]
    fn the_hint_never_offers_a_choice_that_changes_nothing() {
        let none = None;
        let zero = setting_hint(0, OffsetSource::Walk, NumberingSetting::Absolute, none);
        assert!(zero.contains("whichever numbering is picked"), "{zero}");
        assert!(!zero.contains("Pick"), "{zero}");
        let split = setting_hint(1, OffsetSource::Split, NumberingSetting::Automatic, none);
        assert!(split.contains("episode 1 is numbered 2"), "{split}");
        // Only its TVDB tags count on, and only AniList turns that off.
        let tags = Some(TagSeason {
            season: 1,
            prior: 13,
        });
        let hint = |setting| setting_hint(0, OffsetSource::Walk, setting, tags);
        let tagged = hint(NumberingSetting::Automatic);
        assert!(tagged.contains("S01E14"), "{tagged}");
        assert_eq!(tagged, hint(NumberingSetting::Absolute));
        let anilist = hint(NumberingSetting::AniList);
        assert!(!anilist.contains("S01E14"), "{anilist}");
        assert!(!anilist.contains("whichever"), "{anilist}");
        for hint in [
            zero,
            split,
            tagged,
            anilist,
            setting_hint(47, OffsetSource::Walk, NumberingSetting::Automatic, none),
            setting_hint(47, OffsetSource::Walk, NumberingSetting::AniList, none),
            setting_hint(47, OffsetSource::Walk, NumberingSetting::Absolute, none),
        ] {
            assert!(!hint.contains('\u{2014}'), "no em dash: {hint}");
        }
    }

    #[test]
    fn stored_strings_round_trip() {
        for s in [
            OffsetSource::Unknown,
            OffsetSource::Rule,
            OffsetSource::Split,
            OffsetSource::Walk,
        ] {
            assert_eq!(OffsetSource::from_str(s.as_str()), s);
        }
        for s in [
            NumberingSetting::Automatic,
            NumberingSetting::AniList,
            NumberingSetting::Absolute,
        ] {
            assert_eq!(NumberingSetting::from_str(s.as_str()), s);
        }
        assert_eq!(
            NumberingSetting::from_str("tvdb"),
            NumberingSetting::Automatic
        );
    }

    /// A sequel longer than what came before it: its own later numbers
    /// are its own episodes, never earlier ones counted on. Past its
    /// count the counted-on reading stands, and with no count both do.
    #[test]
    fn a_number_that_is_one_of_the_series_own_episodes_is_that_episode() {
        let mob2 = Numbering::either(12).with_own_count(Some(13));
        assert!(mob2.accepts(&set(&[13]), 13));
        assert!(!mob2.accepts(&set(&[13]), 1), "the finale is not episode 1");
        assert!(mob2.accepts(&set(&[1]), 1));
        let jjk2 = Numbering::either(24).with_own_count(Some(23));
        assert!(
            jjk2.accepts(&set(&[25]), 1),
            "past the count it is counted on"
        );
        assert!(jjk2.accepts(&set(&[47]), 23));
        let unknown = Numbering::either(12);
        assert!(unknown.accepts(&set(&[13]), 1));
        // Under a split the counted-on number is the only reading.
        let split = Numbering::resolve(12, OffsetSource::Split, NumberingSetting::Automatic)
            .with_own_count(Some(13));
        assert!(split.accepts(&set(&[13]), 1));
    }

    /// Shaped like Oshi no Ko's second season: 13 episodes after 11, the
    /// first on 2024-07-03 and the twelfth on 2024-09-25.
    fn oshi_no_ko_2() -> (Numbering, AirDates) {
        let days = [
            "2024-07-03",
            "2024-07-10",
            "2024-07-17",
            "2024-07-24",
            "2024-07-31",
            "2024-08-07",
            "2024-08-21",
            "2024-08-28",
            "2024-09-04",
            "2024-09-11",
            "2024-09-18",
            "2024-09-25",
            "2024-10-02",
        ];
        let aired = (1..).zip(days.map(day)).collect();
        (
            Numbering::resolve(11, OffsetSource::Walk, NumberingSetting::Automatic)
                .with_own_count(Some(13)),
            aired,
        )
    }

    fn day(text: &str) -> Date {
        crate::services::datetime::parse_date(text).unwrap()
    }

    fn too_early(
        numbering: Numbering,
        aired: &AirDates,
        title: &str,
        episode: i32,
        posted: &str,
    ) -> bool {
        let release = crate::services::release_title::parse(title);
        let numbers = release.release_episodes();
        numbering.posted_too_early(&release, &numbers, episode, day(posted), aired)
    }

    #[rstest]
    // Out the day episode 1 aired: the group counts on.
    #[case::counted_on(
        "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv",
        12,
        "2024-07-03",
        true
    )]
    #[case::out_with_its_own_episode(
        "[Erai-raws] Oshi no Ko 2nd Season - 12 [1080p][HEVC]",
        12,
        "2024-09-25",
        false
    )]
    // Streamed a week ahead, or dated a day late.
    #[case::a_week_early("[Group] Oshi no Ko S2 - 12 [1080p]", 12, "2024-09-18", false)]
    #[case::a_later_disc("[Group] Oshi no Ko S2 - 12 (BD 1080p)", 12, "2025-02-01", false)]
    // The number has one reading only.
    #[case::no_earlier_reading("[Group] Oshi no Ko S2 - 11 [1080p]", 11, "2024-07-03", false)]
    #[case::found_for_the_counted_on_one(
        "[Group] Oshi no Ko S2 - 14 [1080p]",
        3,
        "2024-07-17",
        false
    )]
    // Out before episode 1 aired too: the season was, not the number.
    #[case::the_season_was_early("[Group] Oshi no Ko S2 - 12 [1080p]", 12, "2024-05-01", false)]
    fn a_release_out_long_before_its_episode_counts_on(
        #[case] title: &str,
        #[case] episode: i32,
        #[case] posted: &str,
        #[case] expected: bool,
    ) {
        let (numbering, aired) = oshi_no_ko_2();
        assert_eq!(
            too_early(numbering, &aired, title, episode, posted),
            expected
        );
    }

    #[test]
    fn a_missing_date_or_a_chosen_numbering_leaves_the_number_alone() {
        let title = "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv";
        let (numbering, aired) = oshi_no_ko_2();
        let early =
            |numbering, aired: &AirDates| too_early(numbering, aired, title, 12, "2024-07-03");
        assert!(early(numbering, &aired));
        assert!(!early(numbering, &AirDates::default()));
        for setting in [NumberingSetting::AniList, NumberingSetting::Absolute] {
            let chosen =
                Numbering::resolve(11, OffsetSource::Walk, setting).with_own_count(Some(13));
            assert!(!early(chosen, &aired), "{setting:?}");
        }
        // Episode 12 has no date yet and episode 11 is weeks away.
        let airing: AirDates = (1..).zip(aired.0.values().copied()).take(11).collect();
        assert!(early(numbering, &airing));
        // Nothing past the premiere is dated.
        let premiere: AirDates = [(1, day("2024-07-03"))].into_iter().collect();
        assert!(!early(numbering, &premiere));
    }

    /// The episodes of a season of `count` after `offset` that `title`
    /// holds, `None` when the release can't be placed.
    fn held(title: &str, numbering: Numbering) -> Option<Vec<i32>> {
        let release = crate::services::release_title::parse(title);
        let numbers = release.release_episodes();
        let reading = numbering.for_release(&release, &numbers)?;
        let count = numbering.own_count.unwrap_or(30);
        Some(
            (1..=count)
                .filter(|ep| reading.pack_accepts(&numbers, *ep))
                .collect(),
        )
    }

    fn after(offset: i32, count: i32) -> Numbering {
        Numbering::resolve(offset, OffsetSource::Walk, NumberingSetting::Automatic)
            .with_own_count(Some(count))
    }

    /// Oshi no Ko's second season has 13 episodes after 11, and New-raws
    /// posted all of them as `12~24`.
    #[test]
    fn a_range_past_the_seasons_end_counts_on_from_the_season_before() {
        let oshi = after(11, 13);
        let all = Some((1..=13).collect::<Vec<i32>>());
        for title in [
            "[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv",
            "[Group] Oshi no Ko 2nd Season (12-24) (BD 1080p)",
            "[Group] Oshi no Ko - 12-24 (BD 1080p) [Batch]",
        ] {
            assert_eq!(held(title, oshi), all, "{title}");
        }
        // Part of it: 12 and 13 are episodes 1 and 2, not the last two.
        assert_eq!(
            held("[New-raws] Oshi No Ko S2 - 12~20 [1080p].mkv", oshi),
            Some((1..=9).collect())
        );
    }

    #[rstest]
    // Counted on from some other number of episodes, or from one that is
    // not known.
    #[case::another_offset("[Group] Show S2 - 12~24 [1080p]", after(12, 13))]
    #[case::no_offset("[Group] Show S2 - 12~24 [1080p]", after(0, 13))]
    #[case::past_the_count_once_mapped("[Group] Show S2 - 13~25 [1080p]", after(11, 13))]
    #[case::anilist_numbering_chosen(
        "[Group] Show S2 - 12~24 [1080p]",
        Numbering::resolve(11, OffsetSource::Walk, NumberingSetting::AniList)
            .with_own_count(Some(13))
    )]
    fn a_range_past_the_seasons_end_that_fits_no_count_is_not_placed(
        #[case] title: &str,
        #[case] numbering: Numbering,
    ) {
        assert_eq!(held(title, numbering), None);
    }

    // Thirteen episodes before a second season after twelve, or no count of
    // the earlier ones at all.
    #[rstest]
    #[case::one_past_the_offset("[Group] Oshi no Ko 2nd Season (14-26) [Batch]", after(12, 13))]
    #[case::two_past_the_offset("[Group] Oshi no Ko 2nd Season (13-24) [Batch]", after(11, 12))]
    #[case::no_offset("[Group] Oshi no Ko 2nd Season (14-26) [Batch]", after(0, 13))]
    #[case::no_offset_either("[HorribleSubs] No Guns Life S2(13-24) [720p]", after(0, 12))]
    #[case::three_past_the_offset(
        "A Will Eternal / Yi Nian Yong Heng - Season 3 [107-165] (1080p) [AnimeXin Subs]",
        after(103, 59)
    )]
    #[case::anilist_numbering_chosen(
        "[Group] Oshi no Ko 2nd Season (13-24) [Batch]",
        Numbering::resolve(12, OffsetSource::Walk, NumberingSetting::AniList)
            .with_own_count(Some(12))
    )]
    #[case::absolute_numbering_chosen(
        "[Group] Oshi no Ko 2nd Season (14-26) [Batch]",
        Numbering::resolve(12, OffsetSource::Walk, NumberingSetting::Absolute)
            .with_own_count(Some(13))
    )]
    // The season after it.
    #[case::another_seasons(
        "[SubsPlease] Kanojo, Okarishimasu (25-36) (1080p) [Batch]",
        after(12, 12)
    )]
    // A first season whose group counts ten of something before it.
    #[case::no_season_named("[Mangamannn] Slayers - 011-036 (480i DVD)", after(0, 26))]
    fn a_whole_season_counted_from_an_unknown_number_is_not_placed(
        #[case] title: &str,
        #[case] numbering: Numbering,
    ) {
        assert_eq!(held(title, numbering), None);
    }

    /// Dr. Stone's third part of its fourth season has 81 episodes before it
    /// in the show and 24 in the season.
    #[test]
    fn a_run_from_the_start_of_the_part_in_its_season_is_left_to_its_files() {
        let part = after(81, 13).with_tag_season(Some(TagSeason {
            season: 4,
            prior: 24,
        }));
        let read = |title: &str| {
            let release = crate::services::release_title::parse(title);
            part.for_release(&release, &release.release_episodes())
        };
        assert_eq!(
            read("[SubsPlease] Dr. Stone S4 (25-37) (720p) [Batch]"),
            Some(part)
        );
        assert_eq!(
            read("[SubsPlease] Dr. Stone (82-94) (720p) [Batch]"),
            Some(part)
        );
        assert_eq!(
            read("[SubsPlease] Dr. Stone S4 (26-38) (720p) [Batch]"),
            None
        );
    }

    /// The Final Season Part 2: 75 episodes before its 12, which are TVDB's
    /// `S04E17` to `S04E28`.
    fn final_season_part_2() -> Numbering {
        after(75, 12).with_tag_season(Some(TagSeason {
            season: 4,
            prior: 16,
        }))
    }

    #[rstest]
    // The two specials after it, as TVDB numbers them and cut into seven.
    #[case::the_specials("[Group] Attack on Titan S04E29-30 [1080p]")]
    #[case::the_specials_in_parts("[Group] Attack on Titan S04E29-35 [1080p]")]
    #[case::a_tag_on_both_ends("[Group] Attack on Titan S04E29-S04E35 [1080p]")]
    #[case::one_episode("[Group] Attack on Titan S04E29 [1080p]")]
    // Cut where the series isn't.
    #[case::its_last_and_the_specials("[Group] Attack on Titan S04E28-30 [1080p]")]
    #[case::its_last_two_and_the_specials("[Group] Attack on Titan S04E27-35 [1080p]")]
    // The season without a tag.
    #[case::the_season_as_a_marker("[Group] Attack on Titan S4 - 29~35 [1080p] [Batch]")]
    #[case::the_season_in_words("[Group] Attack on Titan 4th Season - 29-35 [1080p] [Batch]")]
    #[case::a_marker_and_its_last_two("[Group] Attack on Titan S4 - 27~35 [1080p] [Batch]")]
    #[case::no_season_named("[Group] Attack on Titan (29-35) [1080p] [Batch]")]
    #[case::the_specials_by_their_part(
        "[EMBER] Shingeki no Kyojin (2023) (Season 4 Part 03 [EP: 29-31]) [1080p] [Dual Audio HEVC WEBRip DDP] (Attack on Titan Season 4 Part 3) (Batch)"
    )]
    fn a_range_past_the_series_last_episode_is_not_placed(#[case] title: &str) {
        assert_eq!(held(title, final_season_part_2()), None);
    }

    /// A second cour of 13 after 12, which the next season counts on from.
    #[test]
    fn the_next_seasons_range_is_past_a_second_cours_last_episode() {
        let cour = after(12, 13).with_tag_season(Some(TagSeason {
            season: 1,
            prior: 12,
        }));
        assert_eq!(
            held("[SubsPlease] Spy x Family (26-37) (1080p) [Batch]", cour),
            None
        );
        assert_eq!(
            held("[SubsPlease] Spy x Family (13-25) (1080p) [Batch]", cour),
            Some((1..=13).collect())
        );
    }

    #[rstest]
    #[case::the_whole_part("[Group] Attack on Titan S04E17-28 [1080p]", 1..=12)]
    #[case::some_of_it("[Group] Attack on Titan S04E20-25 [1080p]", 4..=9)]
    #[case::the_whole_season("[Group] Attack on Titan S04E01-28 [1080p]", 1..=12)]
    // The whole part, whatever comes after it.
    #[case::the_part_and_the_specials("[Group] Attack on Titan S04E17-30 [1080p]", 1..=12)]
    #[case::the_season_and_the_specials("[Group] Attack on Titan S04E01-30 [1080p]", 1..=12)]
    // Two numbers can be one file, a finale AniList counts once.
    #[case::two_numbers("[Group] Attack on Titan S04E28-29 [1080p]", 12..=12)]
    fn a_tagged_range_that_holds_the_series_is_placed(
        #[case] title: &str,
        #[case] episodes: std::ops::RangeInclusive<i32>,
    ) {
        assert_eq!(
            held(title, final_season_part_2()),
            Some(episodes.collect::<Vec<i32>>())
        );
    }

    #[rstest]
    #[case::unknown_count(final_season_part_2().with_own_count(None))]
    // Its place in the season is not on record.
    #[case::no_tag_season(final_season_part_2().with_tag_season(None))]
    #[case::another_season(
        final_season_part_2().with_tag_season(Some(TagSeason { season: 5, prior: 16 }))
    )]
    fn a_tag_is_judged_only_where_the_series_place_is_known(#[case] numbering: Numbering) {
        assert!(held("[Group] Attack on Titan S04E29-35 [1080p]", numbering).is_some());
    }

    #[rstest]
    #[case::its_own_numbers("[Group] Show S2 - 01~13 [1080p]", after(11, 13))]
    #[case::the_end_of_its_own("[Group] Show S2 - 11~13 [1080p]", after(11, 13))]
    #[case::all_past_the_count("[Group] Show S2(13-24) [720p]", after(12, 12))]
    #[case::an_extra_episode("[Group] Show S2 (13-25) [720p]", after(12, 12))]
    #[case::part_of_the_season("[Group] Show S2 (14-20) [720p]", after(12, 13))]
    #[case::two_cours("[Group] Show S2 (01-24) [720p]", after(0, 13))]
    #[case::a_tag_of_the_whole_season("[Group] Show S02E14-S02E26 [720p]", after(12, 13))]
    #[case::a_short_entry("[Group] Show S2 - 03-04 [720p]", after(0, 2))]
    // Longer than the season: two cours, or two seasons.
    #[case::more_than_the_season("[Group] Show S2 - 01~24 [1080p]", after(11, 13))]
    // One file, a finale AniList counts once.
    #[case::two_numbers("[Group] Show S2 - 13-14 [1080p]", after(11, 13))]
    // A tag counts within its season.
    #[case::a_season_tag("[Group] Show S02E12-S02E24 [1080p]", after(11, 13))]
    // The last of one season and the next: no season named, no claim.
    #[case::no_season_named("[Group] Show - 11-20 [1080p]", after(11, 13))]
    #[case::unknown_count("[Group] Show S2 - 12~24 [1080p]", Numbering::either(11))]
    // The part's place in its season, and in the show.
    #[case::the_part_in_its_season("[Group] Show S4 (17-28) [1080p]", final_season_part_2())]
    #[case::some_of_the_part("[Group] Show S4 - 20~25 [1080p]", final_season_part_2())]
    #[case::the_whole_season("[Group] Show S4 (01-28) [1080p]", final_season_part_2())]
    #[case::the_part_and_more("[Group] Show S4 (17-30) [1080p]", final_season_part_2())]
    #[case::the_part_in_the_show("[Group] Show (76-87) [1080p]", final_season_part_2())]
    #[case::the_season_in_the_show("[Group] Show (60-87) [1080p]", final_season_part_2())]
    #[case::past_an_unknown_count(
        "[Group] Show S4 - 29~35 [1080p]",
        final_season_part_2().with_own_count(None)
    )]
    fn any_other_range_keeps_the_series_reading(#[case] title: &str, #[case] numbering: Numbering) {
        let release = crate::services::release_title::parse(title);
        let numbers = release.release_episodes();
        assert!(!numbers.is_empty(), "{title}");
        assert_eq!(numbering.for_release(&release, &numbers), Some(numbering));
    }

    /// Attack on Titan Season 3 Part 2: ten episodes after 49.
    #[rstest]
    #[case::both_parts(38..=59, true)]
    #[case::from_the_end_of_the_first(48..=59, true)]
    #[case::the_first_part(38..=49, false)]
    #[case::the_series_alone(50..=59, false)]
    #[case::one_episode_short(38..=58, false)]
    // The group counts one more before it.
    #[case::one_number_on(39..=60, false)]
    // `1` to `10` can be its own.
    #[case::the_whole_show(1..=59, false)]
    #[case::from_its_own_last_number(10..=59, false)]
    fn a_pack_runs_into_the_series_past_its_own_numbers(
        #[case] numbers: std::ops::RangeInclusive<i32>,
        #[case] expected: bool,
    ) {
        assert_eq!(
            after(49, 10).runs_into_the_series(&numbers.collect()),
            expected
        );
    }

    #[test]
    fn a_pack_runs_into_no_series_that_can_have_its_numbers() {
        let run = |first, last| (first..=last).collect::<HashSet<i32>>();
        // As long as what came before, or its count unknown.
        assert!(!after(12, 12).runs_into_the_series(&run(1, 24)));
        assert!(!after(12, 12).runs_into_the_series(&run(12, 24)));
        assert!(!Numbering::either(49).runs_into_the_series(&run(38, 59)));
        // A film's file is told by its name.
        assert!(!after(2, 1).runs_into_the_series(&run(2, 3)));
        // The next entry's 24 counted on from 24 episodes after 26.
        assert!(!after(26, 24).runs_into_the_series(&run(25, 48)));
        // Every number is read one way already.
        let chosen = Numbering::resolve(49, OffsetSource::Walk, NumberingSetting::AniList);
        assert!(
            !chosen
                .with_own_count(Some(10))
                .runs_into_the_series(&run(38, 59))
        );
    }
}
