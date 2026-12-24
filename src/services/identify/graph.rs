//! The franchise as plain data, and its build into entry cards.
//!
//! [`FranchiseGraph`] is what the loader reads out of the metadata caches
//! and what the test fixtures vendor: entries, relation edges, TVDB seasons
//! and curated absolute offsets. [`FranchiseGraph::build`] works out the
//! numbering frames, so fixtures run the same build production does.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::names::NameForm;
use super::reading;
use super::shared::{self, Span};
use crate::models::local_metadata::aired_later;
use crate::services::anime_relations;
use crate::services::auto_search::numbered_show;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FranchiseGraph {
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: Vec<GraphEdge>,
    /// TVDB show and season per entry (anibridge).
    #[serde(default)]
    pub tvdb: Vec<TvdbRow>,
    /// Curated absolute offsets (anime-relations), which override the
    /// TV PREQUEL walk.
    #[serde(default)]
    pub offsets: Vec<OffsetRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: i64,
    #[serde(default)]
    pub mal_id: Option<i64>,
    #[serde(default)]
    pub title_romaji: String,
    #[serde(default)]
    pub title_english: String,
    #[serde(default)]
    pub title_native: String,
    #[serde(default)]
    pub synonyms: Vec<String>,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub episodes: Option<i32>,
    /// AniList's own count, where that includes an episode 0 `episodes`
    /// leaves out (`anibridge::counted_with_zero`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted_with_zero: Option<i32>,
    #[serde(default)]
    pub season_year: Option<i32>,
    #[serde(default)]
    pub end_year: Option<i32>,
}

/// `to` is `from`'s `relation` (`PREQUEL`: `to` came before `from`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: i64,
    pub to: i64,
    pub relation: String,
}

/// One TVDB season an entry sits in (anibridge's `TvdbPlacement`): TVDB
/// episode = the entry's episode + `episode_offset`, when known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TvdbRow {
    pub id: i64,
    pub tvdb_id: i64,
    pub season: i32,
    #[serde(default)]
    pub episode_offset: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OffsetRow {
    pub id: i64,
    pub episodes: i32,
}

/// A relation, with AniList's and MAL's spellings folded together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    Prequel,
    Sequel,
    Parent,
    SideStory,
    SpinOff,
    Alternative,
    Summary,
    FullStory,
    Other,
}

impl Relation {
    pub fn parse(raw: &str) -> Self {
        let key: String = raw
            .trim()
            .chars()
            .map(|c| {
                if c == '-' || c == ' ' {
                    '_'
                } else {
                    c.to_ascii_uppercase()
                }
            })
            .collect();
        match key.as_str() {
            "PREQUEL" => Self::Prequel,
            "SEQUEL" => Self::Sequel,
            "PARENT" | "PARENT_STORY" => Self::Parent,
            "SIDE_STORY" => Self::SideStory,
            "SPIN_OFF" | "SPINOFF" => Self::SpinOff,
            "ALTERNATIVE" | "ALTERNATIVE_SETTING" | "ALTERNATIVE_VERSION" => Self::Alternative,
            "SUMMARY" => Self::Summary,
            "FULL_STORY" => Self::FullStory,
            _ => Self::Other,
        }
    }

    /// An edge of the main chain (`PREQUEL` / `SEQUEL` / `PARENT`).
    pub fn is_chain(self) -> bool {
        matches!(self, Self::Prequel | Self::Sequel | Self::Parent)
    }

    /// An edge the franchise takes one hop through.
    pub fn is_side(self) -> bool {
        matches!(
            self,
            Self::SideStory | Self::SpinOff | Self::Alternative | Self::Summary | Self::FullStory
        )
    }
}

/// The names of one entry, by field. Comparisons between two entries
/// read only the fields both have, so an entry missing its English title
/// or synonyms can lose a veto but never gain one.
#[derive(Debug, Clone, Default)]
pub(super) struct NameFields {
    pub romaji: Vec<NameForm>,
    pub english: Vec<NameForm>,
    pub native: Vec<NameForm>,
    pub synonyms: Vec<NameForm>,
    /// The library series' alternate titles (target only).
    pub alternates: Vec<NameForm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Romaji,
    English,
    Native,
    Synonyms,
    Alternates,
}

impl NameFields {
    pub fn get(&self, field: Field) -> &[NameForm] {
        match field {
            Field::Romaji => &self.romaji,
            Field::English => &self.english,
            Field::Native => &self.native,
            Field::Synonyms => &self.synonyms,
            Field::Alternates => &self.alternates,
        }
    }

    pub fn has(&self, field: Field) -> bool {
        !self.get(field).is_empty()
    }

    pub fn all(&self) -> impl Iterator<Item = &NameForm> {
        Self::ALL.into_iter().flat_map(|field| self.get(field))
    }

    fn all_mut(&mut self) -> impl Iterator<Item = &mut NameForm> {
        [
            &mut self.romaji,
            &mut self.english,
            &mut self.native,
            &mut self.synonyms,
            &mut self.alternates,
        ]
        .into_iter()
        .flatten()
    }

    /// Fields that name the entry: romaji, English, native, alternates.
    pub const CANONICAL: [Field; 4] = [
        Field::Romaji,
        Field::English,
        Field::Native,
        Field::Alternates,
    ];
    pub const ALL: [Field; 5] = [
        Field::Romaji,
        Field::English,
        Field::Native,
        Field::Synonyms,
        Field::Alternates,
    ];
}

/// A season of a TVDB show that holds an entry. The number alone says which
/// only within one show: an OVA can be season 2 of a show of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TvdbPlace {
    pub show: i64,
    pub season: i32,
    /// The offset from the entry's episodes to the season's, when known.
    pub before: Option<i32>,
}

impl TvdbPlace {
    /// Whether an episode of the season is one of the entry's `count`.
    pub fn holds(&self, count: Option<i32>, episode: i32) -> Option<bool> {
        let (before, count) = self.before.zip(count)?;
        Some((before + 1..=before + count).contains(&episode))
    }
}

/// Where one entry's episodes sit in each numbering a release may use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Frames {
    /// Episodes before this entry along its TV PREQUEL chain (a curated
    /// offset when there is one).
    pub absolute: i32,
    /// The TVDB seasons, never season 0, the specials.
    pub tvdb: Vec<TvdbPlace>,
    /// The TVDB show those seasons are of, when it is one show.
    pub tvdb_show: Option<i64>,
    /// The first year of the TVDB show (`JoJo's Bizarre Adventure (2012)`
    /// for every JoJo TV entry).
    pub tvdb_start_year: Option<i32>,
    /// The numberings the entry shares with others, and its numbers there.
    pub spans: Vec<Span>,
}

impl Frames {
    /// The TVDB shows whose season 1 holds the entry.
    pub fn first_season_of(&self) -> impl Iterator<Item = i64> + '_ {
        self.tvdb.iter().filter(|p| p.season == 1).map(|p| p.show)
    }
}

/// The season a series' title gives with a bare number at its end: 2 for
/// "Bungou Stray Dogs Wan! 2" ([`FranchiseGraph::numbered_season`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberedSeason {
    pub season: i32,
    /// Its romaji and English titles without the number.
    pub shows: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EntryCard {
    pub id: i64,
    pub mal_id: Option<i64>,
    /// A display title: romaji, else English, else native.
    pub title: String,
    pub format: String,
    pub episodes: Option<i32>,
    /// [`GraphNode::counted_with_zero`].
    pub(super) counted_with_zero: Option<i32>,
    pub season_year: Option<i32>,
    pub end_year: Option<i32>,
    pub(super) names: NameFields,
    /// Seasons the entry answers to: its names' markers, the number its
    /// title ends in ([`NumberedSeason`]) and its TVDB season; season 1 for a
    /// first TV entry with none of them.
    pub(super) seasons: Vec<i32>,
    pub(super) numbered_season: Option<NumberedSeason>,
    pub(super) parts: Vec<i32>,
    /// Whether a name of the entry calls it the final season. `None` in a
    /// franchise with no entry named so, where a title's `The Final
    /// Season` picks out nothing.
    pub(super) final_season: Option<bool>,
    /// A movie series' part number (`Kizumonogatari II`).
    pub(super) sequence: Option<i32>,
    /// The part numbers its romaji and English titles write, each with the
    /// words of the show before it.
    pub(super) counted: Vec<(Vec<String>, i32)>,
    /// The same of its synonyms, which can count other films than the titles
    /// do (`Naruto Movie 4` is the first `Naruto Shippuuden` one).
    pub(super) counted_by_synonyms: Vec<(Vec<String>, i32)>,
    pub(super) frames: Frames,
    /// Reached from the target through `PREQUEL` / `SEQUEL` / `PARENT`
    /// edges alone (the target included).
    pub on_chain: bool,
    /// The entries its `SEQUEL` edges lead to.
    pub(super) sequels: Vec<i64>,
    /// The entry's Latin titles (romaji, English, synonyms, the target's
    /// alternates) as `names::clean_title` reads them: a title that is exactly
    /// one of these names the entry outright, as Sonarr matches a series.
    pub(super) exact_names: Vec<String>,
    /// The same titles as `names::marked_title` reads them, marks kept.
    pub(super) marked_names: Vec<String>,
    /// The fractions in any of the entry's names (`BURN THE WITCH #0.8`).
    pub(super) fractions: Vec<String>,
    /// Its romaji and English titles up to each subtitle, cleaned the same
    /// way: `ONE PIECE` and `ONE PIECE: Episode of Sabo` of `ONE PIECE:
    /// Episode of Sabo - 3-Kyoudai no Kizuna ...`.
    pub(super) short_names: Vec<String>,
    /// Their last subtitles: `The End of Evangelion`.
    pub(super) last_subtitles: Vec<String>,
}

impl EntryCard {
    pub(super) fn is_tv(&self) -> bool {
        matches!(self.format.as_str(), "TV" | "TV_SHORT")
    }

    /// A show of several episodes, on TV or the web: no film, OVA or
    /// special.
    pub(super) fn is_series(&self) -> bool {
        (self.is_tv() || self.format == "ONA") && !self.is_single_entry()
    }

    /// The seasons a pack of several (`Seasons 1-4`) counts the entry as.
    /// An OVA or special is a season only where TVDB numbers it as one
    /// (`Strike the Blood II`, all of `Ginga Eiyuu Densetsu`), whatever
    /// number its name carries: `Golden Kamuy 2nd Season OVA` comes
    /// beside the seasons.
    pub fn seasons_in_a_pack(&self) -> Vec<i32> {
        if matches!(self.format.as_str(), "OVA" | "SPECIAL") {
            self.frames.tvdb.iter().map(|place| place.season).collect()
        } else {
            self.seasons.clone()
        }
    }

    /// Whether a name, as `names::clean_title` and `names::marked_title` read
    /// it, is one of the entry's titles, to the last mark it writes.
    pub(super) fn is_titled(&self, clean: &str, marked: &str) -> bool {
        let (titles, name) = if clean == marked {
            (&self.exact_names, clean)
        } else {
            (&self.marked_names, marked)
        };
        titles.iter().any(|title| title == name)
    }

    /// One release is the whole entry (`media::EntryShape`).
    pub(super) fn is_single_entry(&self) -> bool {
        crate::services::media::EntryShape::of(&self.format, self.episodes).is_single()
    }
}

/// A target and the entries it could be confused with.
#[derive(Debug, Clone)]
pub struct Franchise {
    pub(super) target: usize,
    pub(super) entries: Vec<EntryCard>,
    /// The target's place among specials (or OVAs, or ONAs) that are one
    /// release each and follow one another: 2 for the second of two, 1
    /// for one that follows a series. Always 1 for a film: a film is
    /// numbered by its own name (`EntryCard::sequence`), and the fifth
    /// Detective Conan film is no `Detective Conan 005`.
    pub(super) place_in_run: i32,
    /// The target is filed among a show's specials
    /// ([`FranchiseGraph::is_among_specials`]).
    pub(super) among_specials: bool,
    /// The franchise without the target's alternate titles, for a target
    /// whose own titles call it the final season.
    pub(super) own_titled: Option<Box<Franchise>>,
    /// `reading::written_apart`. The entries' names have these words in
    /// their pieces.
    pub(super) apart: HashMap<String, Vec<String>>,
    /// Set by `load`, which has the mappings.
    pub(super) season_zero: Option<super::specials::SeasonZero>,
}

impl Franchise {
    pub fn target(&self) -> &EntryCard {
        &self.entries[self.target]
    }

    pub fn entries(&self) -> &[EntryCard] {
        &self.entries
    }

    /// The season the target's title gives with a bare number at its end.
    pub fn numbered_season(&self) -> Option<&NumberedSeason> {
        self.target().numbered_season.as_ref()
    }

    /// How many of its entries are one release each: films, one-episode
    /// OVAs and specials.
    pub fn single_entries(&self) -> usize {
        self.entries.iter().filter(|e| e.is_single_entry()).count()
    }

    pub fn entry(&self, id: i64) -> Option<&EntryCard> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Whether `title` is a title of another entry than the target.
    pub fn titles_another(&self, title: &str) -> bool {
        let clean = super::names::clean_title(title);
        let marked = super::names::marked_title(title);
        let mut entries = self.entries.iter().enumerate();
        !clean.is_empty()
            && entries.any(|(i, entry)| i != self.target && entry.is_titled(&clean, &marked))
    }

    /// Every entry reached from `entry` through `SEQUEL` edges.
    pub(super) fn seasons_after(&self, entry: &EntryCard) -> Vec<&EntryCard> {
        entries_after(&self.entries, entry)
    }

    /// Whether an entry of the target's main chain besides it is known to
    /// sit in TVDB season `season`, so a title tagged with that season can
    /// be told apart from the target's.
    pub fn knows_another_in_season(&self, season: i32) -> bool {
        self.entries.iter().enumerate().any(|(i, entry)| {
            i != self.target
                && entry.on_chain
                && entry.frames.tvdb.iter().any(|place| place.season == season)
        })
    }
}

impl FranchiseGraph {
    /// The franchise as seen from `target`, every node an entry. `None`
    /// when the target is not a node.
    pub fn build(&self, target: i64, alternates: &[String]) -> Option<Franchise> {
        self.build_with_names(target, alternates, &mut |node| node_names(node, &[]))
    }

    /// [`FranchiseGraph::build`], with each non-target entry's names from
    /// `names` (a memo shared across builds: reading a name runs the
    /// release-title parser).
    pub(super) fn build_with_names(
        &self,
        target: i64,
        alternates: &[String],
        names: &mut dyn FnMut(&GraphNode) -> NameFields,
    ) -> Option<Franchise> {
        let target_index = self.nodes.iter().position(|n| n.id == target)?;
        let by_id: HashMap<i64, &GraphNode> = self.nodes.iter().map(|n| (n.id, n)).collect();
        let prequels = self.tv_prequels(&by_id);
        let curated: HashMap<i64, i32> = self
            .offsets
            .iter()
            .filter(|row| {
                by_id.get(&row.id).is_none_or(|n| {
                    anime_relations::offset_for(n.id, n.mal_id)
                        .filter(|rule| rule.episodes == row.episodes)
                        .is_none_or(|rule| self.rule_describes(n, &rule))
                })
            })
            .map(|o| (o.id, o.episodes))
            .collect();

        let mut entries: Vec<EntryCard> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let node_names = if i == target_index && !alternates.is_empty() {
                    node_names(node, alternates)
                } else {
                    names(node)
                };
                let absolute = curated
                    .get(&node.id)
                    .copied()
                    .unwrap_or_else(|| walk_offset(node.id, &prequels, &by_id));
                let alternates = if i == target_index { alternates } else { &[] };
                card(node, node_names, alternates, absolute)
            })
            .collect();

        // The first year of each TVDB show, from its numbered seasons
        // (a pilot filed under specials is no start).
        let mut start_years: HashMap<i64, i32> = HashMap::new();
        for row in self.tvdb.iter().filter(|r| r.season > 0) {
            if let Some(year) = by_id.get(&row.id).and_then(|n| n.season_year) {
                start_years
                    .entry(row.tvdb_id)
                    .and_modify(|y| *y = (*y).min(year))
                    .or_insert(year);
            }
        }
        for entry in &mut entries {
            let mut shows = HashSet::new();
            for row in self
                .tvdb
                .iter()
                .filter(|r| r.id == entry.id && r.season > 0)
            {
                shows.insert(row.tvdb_id);
                entry.frames.tvdb.push(TvdbPlace {
                    show: row.tvdb_id,
                    season: row.season,
                    before: row.episode_offset,
                });
                if !entry.seasons.contains(&row.season) {
                    entry.seasons.push(row.season);
                }
                if let Some(year) = start_years.get(&row.tvdb_id) {
                    let start = entry.frames.tvdb_start_year.get_or_insert(*year);
                    *start = (*start).min(*year);
                }
            }
            if shows.len() == 1 {
                entry.frames.tvdb_show = shows.into_iter().next();
            }
        }
        let chain = self.chain_from(target);
        let mut spans = shared::spans_of(self);
        let has_final_season = entries.iter().any(|e| e.final_season == Some(true));
        for entry in &mut entries {
            entry.on_chain = chain.contains(&entry.id);
            entry.final_season = entry.final_season.filter(|_| has_final_season);
            entry.frames.spans = spans.remove(&entry.id).unwrap_or_default();
        }
        for edge in &self.edges {
            let (before, after) = match Relation::parse(&edge.relation) {
                Relation::Sequel => (edge.from, edge.to),
                Relation::Prequel => (edge.to, edge.from),
                _ => continue,
            };
            if let Some(entry) = entries.iter_mut().find(|e| e.id == before)
                && !entry.sequels.contains(&after)
            {
                entry.sequels.push(after);
            }
        }
        let numbered: Vec<Option<NumberedSeason>> = self
            .nodes
            .iter()
            .zip(&entries)
            .map(|(node, entry)| self.numbered_season(node, entry, &entries))
            .collect();
        for (entry, numbered) in entries.iter_mut().zip(numbered) {
            if let Some(NumberedSeason { season, .. }) = numbered
                && !entry.seasons.contains(&season)
            {
                entry.seasons.push(season);
            }
            entry.numbered_season = numbered;
        }
        let final_season = entries[target_index].final_season == Some(true);
        let own_titled = if final_season && !alternates.is_empty() {
            self.build_with_names(target, &[], names)
                .filter(|own| own.target().final_season == Some(true))
                .map(Box::new)
        } else {
            None
        };
        // The final season is its own part 1 once another entry is named its
        // part 2: `The Final Season Part 2` is not it. By its own titles: a
        // special that a person also calls `The Final Season` is no part 1.
        let second_parts: HashSet<String> = entries
            .iter()
            .filter(|e| e.final_season == Some(true) && e.parts.contains(&2))
            .flat_map(|e| e.exact_names.iter().cloned())
            .collect();
        for (i, entry) in entries.iter_mut().enumerate() {
            let own_names = match &own_titled {
                Some(own) if i == target_index => &own.target().exact_names,
                _ => &entry.exact_names,
            };
            if entry.final_season == Some(true)
                && entry.parts.is_empty()
                && own_names
                    .iter()
                    .any(|name| second_parts.contains(&format!("{name}part2")))
            {
                entry.parts.push(1);
            }
        }
        // A first TV entry with no season marker and no TVDB row is
        // season 1 by convention. Not one whose TV prequels were passed
        // over because they aired later: Tsukimonogatari, "Monogatari
        // (Season 6)" to one group, is no first season.
        for entry in &mut entries {
            if entry.seasons.is_empty()
                && entry.is_tv()
                && entry.frames.absolute == 0
                && !prequels.contains_key(&entry.id)
            {
                entry.seasons.push(1);
            }
        }
        self.mark_first_parts(&mut entries);
        let apart = reading::written_apart(&entries);
        if !apart.is_empty() {
            for form in entries.iter_mut().flat_map(|e| e.names.all_mut()) {
                form.respell(|said| reading::split(&apart, said));
            }
            for (show, _) in entries
                .iter_mut()
                .flat_map(|e| e.counted.iter_mut().chain(&mut e.counted_by_synonyms))
            {
                *show = reading::split(&apart, &*show);
            }
        }
        Some(Franchise {
            target: target_index,
            place_in_run: self.place_in_run(target, &entries),
            among_specials: self.is_among_specials(&entries[target_index]),
            entries,
            own_titled,
            apart,
            season_zero: None,
        })
    }

    /// Whether TVDB files `entry` in season 0, the specials of a show. One
    /// it files in a regular season as well (an OVA with a show of its own)
    /// only when season 0 starts with it. An entry not in the mappings goes
    /// by its name (`Quanzhi Gaoshou Specials`).
    fn is_among_specials(&self, entry: &EntryCard) -> bool {
        let mut placed = self.tvdb.iter().filter(|r| r.id == entry.id).peekable();
        if placed.peek().is_none() {
            return [&entry.names.romaji, &entry.names.english]
                .into_iter()
                .flatten()
                .any(|name| name.format_word);
        }
        let (specials, regular): (Vec<&TvdbRow>, Vec<&TvdbRow>) =
            placed.partition(|r| r.season == 0);
        !specials.is_empty()
            && (regular.is_empty() || specials.iter().any(|r| r.episode_offset == Some(0)))
    }

    /// `Franchise::place_in_run` for `target`.
    fn place_in_run(&self, target: i64, entries: &[EntryCard]) -> i32 {
        let card = |id: i64| {
            entries
                .iter()
                .find(|e| e.id == id && e.is_single_entry() && e.format != "MOVIE")
        };
        let mut run: Vec<i64> = vec![target];
        while let Some(entry) = run.last().and_then(|id| card(*id)) {
            let before = self
                .edges
                .iter()
                .filter_map(|edge| match Relation::parse(&edge.relation) {
                    Relation::Prequel if edge.from == entry.id => Some(edge.to),
                    Relation::Sequel if edge.to == entry.id => Some(edge.from),
                    _ => None,
                })
                .find(|id| {
                    !run.contains(id) && card(*id).is_some_and(|e| e.format == entry.format)
                });
            match before {
                Some(id) => run.push(id),
                None => break,
            }
        }
        i32::try_from(run.len()).unwrap_or(i32::MAX)
    }

    /// A series that says no part, with a sequel that is the second part of
    /// the same season, is the first: `Hataraku Maou-sama!! Part 2 - 05` is
    /// not Hataraku Maou-sama!!'s.
    fn mark_first_parts(&self, entries: &mut [EntryCard]) {
        let sequels: Vec<(i64, i64)> = self
            .edges
            .iter()
            .filter_map(|edge| match Relation::parse(&edge.relation) {
                Relation::Sequel => Some((edge.from, edge.to)),
                Relation::Prequel => Some((edge.to, edge.from)),
                _ => None,
            })
            .collect();
        let firsts: Vec<usize> = (0..entries.len())
            .filter(|&i| {
                let first = &entries[i];
                first.parts.is_empty()
                    && first.is_series()
                    && entries.iter().any(|second| {
                        second.is_series()
                            && second.parts.contains(&2)
                            && sequels.contains(&(first.id, second.id))
                            && first.seasons.iter().any(|s| second.seasons.contains(s))
                    })
            })
            .collect();
        for i in firsts {
            entries[i].parts.push(1);
        }
    }

    /// The season of a series whose title ends in a bare number.
    ///
    /// The number alone can be the name's own (`Mob Psycho 100`, `Kaiju No. 8`).
    /// It is the season when an earlier series of the franchise has the title
    /// without it, or with the number before it ("Chihayafuru 2" for
    /// "Chihayafuru 3").
    ///
    /// Not where another title calls it a part ("Cour 2"), nor where TVDB has
    /// another entry in that season: `Bungo Stray Dogs S3` can be the third
    /// season or the fourth, which is TVDB's `S03`.
    fn numbered_season(
        &self,
        node: &GraphNode,
        entry: &EntryCard,
        entries: &[EntryCard],
    ) -> Option<NumberedSeason> {
        let titles: Vec<(&str, i32)> = [&node.title_romaji, &node.title_english]
            .into_iter()
            .filter_map(|title| reading::cut_at_number(title))
            .collect();
        if titles.is_empty() || !entry.is_series() {
            return None;
        }
        let earlier = entries_before(entries, entry);
        let is_proven = |show: &str, number: i32| {
            let before = match number {
                2 => super::names::clean_title(show),
                _ => super::names::clean_title(&format!("{show} {}", number - 1)),
            };
            let titled = |node: &GraphNode| {
                [&node.title_romaji, &node.title_english]
                    .into_iter()
                    .any(|title| super::names::clean_title(title) == before)
            };
            earlier.iter().any(|e| {
                e.is_series()
                    && self
                        .nodes
                        .iter()
                        .any(|node| node.id == e.id && titled(node))
            })
        };
        let season = titles
            .iter()
            .find(|(show, number)| is_proven(show, *number))
            .map(|(_, number)| *number)?;
        let sits_in = |e: &EntryCard| e.frames.tvdb.iter().any(|place| place.season == season);
        let starts_it = entry
            .frames
            .tvdb
            .iter()
            .any(|place| place.season == season && place.before == Some(0));
        let later = entries_after(entries, entry);
        if entry.parts.contains(&season)
            || !starts_it && earlier.iter().chain(&later).any(|e| sits_in(e))
        {
            return None;
        }
        let shows = titles
            .into_iter()
            .filter(|(show, number)| *number == season && is_proven(show, *number))
            .map(|(show, _)| show.to_string())
            .collect();
        Some(NumberedSeason { season, shows })
    }

    /// Every node reached from `start` through chain edges: prequels and
    /// sequels either way, parents upward.
    fn chain_from(&self, start: i64) -> HashSet<i64> {
        let mut seen: HashSet<i64> = HashSet::from([start]);
        let mut queue = vec![start];
        while let Some(id) = queue.pop() {
            for edge in &self.edges {
                let relation = Relation::parse(&edge.relation);
                if !relation.is_chain() {
                    continue;
                }
                // A `PARENT` edge leads up only: whose parent `id` is, is
                // a child (a side story).
                let next = if edge.from == id {
                    edge.to
                } else if edge.to == id && relation != Relation::Parent {
                    edge.from
                } else {
                    continue;
                };
                if seen.insert(next) {
                    queue.push(next);
                }
            }
        }
        seen
    }

    /// False when an anime-relations rule is for another entry than
    /// AniList's, decided as `anime_relations::offset_for_entry` decides it,
    /// but from this graph's edges instead of the cached rows.
    pub(super) fn rule_describes(&self, node: &GraphNode, rule: &anime_relations::Offset) -> bool {
        let relations: Vec<Relation> = self
            .edges
            .iter()
            .filter_map(|edge| {
                let relation = Relation::parse(&edge.relation);
                if edge.from == node.id && Some(edge.to) == rule.source.anilist {
                    Some(relation)
                } else if edge.to == node.id && Some(edge.from) == rule.source.anilist {
                    // Read from the source's side.
                    Some(match relation {
                        Relation::Sequel => Relation::Prequel,
                        Relation::Prequel => Relation::Sequel,
                        other => other,
                    })
                } else {
                    None
                }
            })
            .collect();
        let source_relation = if relations.contains(&Relation::Prequel) {
            Some("PREQUEL")
        } else {
            (!relations.is_empty()).then_some("OTHER")
        };
        rule.describes(node.episodes, source_relation)
    }

    /// Each node's TV prequels (the related node's format TV), from
    /// `PREQUEL` edges and reversed `SEQUEL` edges.
    fn tv_prequels(&self, by_id: &HashMap<i64, &GraphNode>) -> HashMap<i64, Vec<i64>> {
        let mut out: HashMap<i64, Vec<i64>> = HashMap::new();
        let is_tv = |id: i64| by_id.get(&id).is_some_and(|n| n.format == "TV");
        for edge in &self.edges {
            let (entry, prequel) = match Relation::parse(&edge.relation) {
                Relation::Prequel => (edge.from, edge.to),
                Relation::Sequel => (edge.to, edge.from),
                _ => continue,
            };
            if is_tv(prequel) && by_id.contains_key(&entry) {
                let list = out.entry(entry).or_default();
                if !list.contains(&prequel) {
                    list.push(prequel);
                }
            }
        }
        out
    }
}

/// Every entry reached from `entry` through `SEQUEL` edges.
fn entries_after<'a>(entries: &'a [EntryCard], entry: &EntryCard) -> Vec<&'a EntryCard> {
    along(entries, entry, |e, other| e.sequels.contains(&other.id))
}

/// Every entry those edges lead to `entry` from.
fn entries_before<'a>(entries: &'a [EntryCard], entry: &EntryCard) -> Vec<&'a EntryCard> {
    along(entries, entry, |e, other| other.sequels.contains(&e.id))
}

/// Every entry reached from `start` by the steps `leads` allows, itself left
/// out.
fn along<'a>(
    entries: &'a [EntryCard],
    start: &EntryCard,
    leads: impl Fn(&EntryCard, &EntryCard) -> bool,
) -> Vec<&'a EntryCard> {
    let mut reached: Vec<&EntryCard> = Vec::new();
    let mut queue = vec![start];
    while let Some(entry) = queue.pop() {
        for next in entries.iter().filter(|other| leads(entry, other)) {
            if next.id != start.id && !reached.iter().any(|e| e.id == next.id) {
                reached.push(next);
                queue.push(next);
            }
        }
    }
    reached
}

/// The TV PREQUEL walk of `local_metadata::compute_cumulative_prior_episodes`:
/// the longest TV prequel at each step that did not air later
/// (`local_metadata::aired_later`), at most 20 hops.
fn walk_offset(
    id: i64,
    prequels: &HashMap<i64, Vec<i64>>,
    by_id: &HashMap<i64, &GraphNode>,
) -> i32 {
    let mut offset = 0i32;
    let mut current = id;
    let mut visited: HashSet<i64> = HashSet::from([id]);
    for _ in 0..20 {
        let year = |id: &i64| by_id.get(id).and_then(|n| n.season_year);
        let Some(prev) = prequels.get(&current).and_then(|list| {
            list.iter()
                .copied()
                .filter(|p| !aired_later(year(p), year(&current)))
                .max_by_key(|p| by_id.get(p).and_then(|n| n.episodes).unwrap_or(0))
        }) else {
            break;
        };
        if !visited.insert(prev) {
            break;
        }
        let episodes = by_id.get(&prev).and_then(|n| n.episodes).unwrap_or(0);
        offset = offset.saturating_add(episodes.max(0));
        current = prev;
    }
    offset
}

fn forms(names: &[String]) -> Vec<NameForm> {
    names
        .iter()
        .filter(|n| !n.trim().is_empty())
        .map(|n| NameForm::of(n))
        .filter(|f| !f.is_empty())
        .collect()
}

/// An entry's names as `identify` reads them.
pub(super) fn node_names(node: &GraphNode, alternates: &[String]) -> NameFields {
    NameFields {
        romaji: forms(std::slice::from_ref(&node.title_romaji)),
        english: forms(std::slice::from_ref(&node.title_english)),
        native: forms(std::slice::from_ref(&node.title_native)),
        synonyms: forms(&node.synonyms),
        alternates: forms(alternates),
    }
}

fn card(node: &GraphNode, names: NameFields, alternates: &[String], absolute: i32) -> EntryCard {
    let mut seasons: Vec<i32> = Vec::new();
    let mut parts: Vec<i32> = Vec::new();
    let mut sequence = None;
    for field in NameFields::CANONICAL {
        for form in names.get(field) {
            if let Some(s) = form.season
                && !seasons.contains(&s)
            {
                seasons.push(s);
            }
            if let Some(p) = form.part
                && !parts.contains(&p)
            {
                parts.push(p);
            }
            if sequence.is_none() {
                sequence = form.sequence;
            }
        }
    }
    let final_season = NameFields::ALL
        .iter()
        .flat_map(|field| names.get(*field))
        .any(|form| form.final_season);
    let title = [&node.title_romaji, &node.title_english, &node.title_native]
        .into_iter()
        .find(|t| !t.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| node.id.to_string());
    let latin_titles = || {
        [&node.title_romaji, &node.title_english]
            .into_iter()
            .chain(&node.synonyms)
            .chain(alternates)
    };
    let mut exact_names: Vec<String> = latin_titles()
        .map(|t| super::names::clean_title(t))
        .filter(|t| !t.is_empty())
        .collect();
    exact_names.sort();
    exact_names.dedup();
    let mut marked_names: Vec<String> = latin_titles()
        .filter(|t| !super::names::clean_title(t).is_empty())
        .map(|t| super::names::marked_title(t))
        .collect();
    marked_names.sort();
    marked_names.dedup();
    let fractions = latin_titles()
        .chain([&node.title_native])
        .flat_map(|t| reading::fractions(t))
        .map(str::to_string)
        .collect();
    let mut short_names: Vec<String> = [&node.title_romaji, &node.title_english]
        .into_iter()
        .flat_map(|t| super::names::before_each_subtitle(t))
        .map(super::names::clean_title)
        .filter(|t| !t.is_empty() && !exact_names.contains(t))
        .collect();
    short_names.sort();
    short_names.dedup();
    let last_subtitles = [&node.title_romaji, &node.title_english]
        .into_iter()
        .filter_map(|t| super::names::last_subtitle(t))
        .map(super::names::clean_title)
        .filter(|t| !t.is_empty())
        .collect();
    let counted = |titles: &mut dyn Iterator<Item = &String>| {
        titles
            .filter_map(|title| numbered_show(title))
            .map(|(show, number)| (NameForm::of(&show).latin, number))
            .collect()
    };
    EntryCard {
        id: node.id,
        mal_id: node.mal_id,
        title,
        format: node.format.clone(),
        episodes: node.episodes.filter(|n| *n > 0),
        counted_with_zero: node.counted_with_zero,
        season_year: node.season_year,
        end_year: node.end_year,
        names,
        seasons,
        numbered_season: None,
        parts,
        final_season: Some(final_season),
        sequence,
        counted: counted(&mut [&node.title_romaji, &node.title_english].into_iter()),
        counted_by_synonyms: counted(&mut node.synonyms.iter()),
        frames: Frames {
            absolute,
            ..Frames::default()
        },
        on_chain: false,
        sequels: Vec::new(),
        exact_names,
        marked_names,
        fractions,
        short_names,
        last_subtitles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, romaji: &str, format: &str, episodes: i32, year: i32) -> GraphNode {
        GraphNode {
            id,
            title_romaji: romaji.to_string(),
            format: format.to_string(),
            episodes: Some(episodes),
            season_year: Some(year),
            ..GraphNode::default()
        }
    }

    fn prequel(from: i64, to: i64) -> GraphEdge {
        GraphEdge {
            from,
            to,
            relation: "PREQUEL".to_string(),
        }
    }

    #[test]
    fn relation_spellings_fold_together() {
        assert_eq!(Relation::parse("PARENT_STORY"), Relation::Parent);
        assert_eq!(Relation::parse("SPIN-OFF"), Relation::SpinOff);
        assert_eq!(
            Relation::parse("ALTERNATIVE_VERSION"),
            Relation::Alternative
        );
        assert_eq!(
            Relation::parse("alternative setting"),
            Relation::Alternative
        );
        assert_eq!(Relation::parse("FULL_STORY"), Relation::FullStory);
        assert!(Relation::parse("SEQUEL").is_chain());
        assert!(Relation::parse("SUMMARY").is_side());
        assert_eq!(Relation::parse("CHARACTER"), Relation::Other);
    }

    #[test]
    fn absolute_offsets_follow_the_tv_chain_and_curated_rules_win() {
        let graph = FranchiseGraph {
            nodes: vec![
                node(1, "Jujutsu Kaisen", "TV", 24, 2020),
                node(2, "Jujutsu Kaisen 2nd Season", "TV", 23, 2023),
                node(
                    3,
                    "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
                    "TV",
                    12,
                    2026,
                ),
                node(4, "Jujutsu Kaisen 0", "MOVIE", 1, 2021),
            ],
            // S3's prequel through a reversed SEQUEL edge; the movie is no
            // part of the count.
            edges: vec![
                prequel(2, 1),
                GraphEdge {
                    from: 2,
                    to: 3,
                    relation: "SEQUEL".to_string(),
                },
                prequel(2, 4),
            ],
            ..FranchiseGraph::default()
        };
        let f = graph.build(3, &[]).expect("target is a node");
        let abs = |id| f.entry(id).unwrap().frames.absolute;
        assert_eq!((abs(1), abs(2), abs(3), abs(4)), (0, 24, 47, 0));
        assert_eq!(f.entry(1).unwrap().seasons, [1]);
        assert_eq!(f.entry(2).unwrap().seasons, [2]);

        let mut curated = graph.clone();
        curated.offsets.push(OffsetRow {
            id: 3,
            episodes: 50,
        });
        let f = curated.build(3, &[]).unwrap();
        assert_eq!(f.entry(3).unwrap().frames.absolute, 50);
        assert!(graph.build(99, &[]).is_none());
    }

    /// The two wrong offsets the library's own rule avoids
    /// (`local_metadata::compute_cumulative_prior_episodes`,
    /// `anime_relations::offset_for_entry`), by the same two checks.
    #[test]
    fn a_prequel_that_aired_later_and_a_rule_for_another_entry_give_no_offset() {
        // Nekomonogatari (Kuro), 2012, is Bakemonogatari's prequel by
        // story. Bakemonogatari's own episodes count from 1; the second
        // season's count on from every entry before it.
        let graph = FranchiseGraph {
            nodes: vec![
                node(5081, "Bakemonogatari", "TV", 15, 2009),
                node(11597, "Nisemonogatari", "TV", 11, 2012),
                node(15689, "Nekomonogatari (Kuro)", "TV", 4, 2012),
                node(17074, "Monogatari Series: Second Season", "TV", 26, 2013),
            ],
            edges: vec![
                prequel(5081, 15689),
                prequel(11597, 5081),
                prequel(15689, 11597),
                prequel(17074, 15689),
            ],
            ..FranchiseGraph::default()
        };
        let f = graph.build(5081, &[]).unwrap();
        let abs = |id| f.entry(id).unwrap().frames.absolute;
        assert_eq!((abs(5081), abs(11597), abs(17074)), (0, 15, 30));
        // It has prequels, so nothing says it is a first season.
        assert!(f.entry(5081).unwrap().seasons.is_empty());

        // Taiga's rule describes MAL's 14 new Haruhi episodes; AniList's
        // 2009 entry is all 28, with the 2006 series an alternative.
        let offset = |relation: &str, episodes| {
            let graph = FranchiseGraph {
                nodes: vec![
                    node(849, "Suzumiya Haruhi no Yuuutsu", "TV", 14, 2006),
                    GraphNode {
                        mal_id: Some(4382),
                        ..node(
                            4382,
                            "Suzumiya Haruhi no Yuuutsu (2009)",
                            "TV",
                            episodes,
                            2009,
                        )
                    },
                ],
                edges: vec![GraphEdge {
                    from: 4382,
                    to: 849,
                    relation: relation.to_string(),
                }],
                offsets: vec![OffsetRow {
                    id: 4382,
                    episodes: 14,
                }],
                ..FranchiseGraph::default()
            };
            let f = graph.build(4382, &[]).unwrap();
            f.entry(4382).unwrap().frames.absolute
        };
        assert_eq!(offset("ALTERNATIVE", 28), 0);
        // An entry of the length the rule gives keeps it, and so does a
        // longer one that follows its source.
        assert_eq!(offset("ALTERNATIVE", 14), 14);
        assert_eq!(offset("PREQUEL", 28), 14);
    }

    #[test]
    fn tvdb_rows_give_seasons_offsets_and_the_shows_first_year() {
        let row = |id, season, episode_offset| TvdbRow {
            id,
            tvdb_id: 262954,
            season,
            episode_offset,
        };
        let graph = FranchiseGraph {
            nodes: vec![
                node(1, "JoJo no Kimyou na Bouken", "TV", 26, 2012),
                node(
                    2,
                    "JoJo no Kimyou na Bouken: Stardust Crusaders",
                    "TV",
                    24,
                    2014,
                ),
                node(
                    3,
                    "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                    "TV",
                    24,
                    2015,
                ),
                node(4, "Kishibe Rohan wa Ugokanai", "OVA", 4, 2007),
            ],
            edges: vec![prequel(2, 1), prequel(3, 2)],
            tvdb: vec![
                row(1, 1, Some(0)),
                row(2, 2, Some(0)),
                row(3, 2, Some(24)),
                // A special filed under season 0 starts nothing.
                row(4, 0, None),
            ],
            ..FranchiseGraph::default()
        };
        let f = graph.build(3, &[]).unwrap();
        let egypt = f.entry(3).unwrap();
        let place = TvdbPlace {
            show: 262954,
            season: 2,
            before: Some(24),
        };
        assert_eq!(egypt.frames.tvdb, [place]);
        assert_eq!(egypt.frames.tvdb_start_year, Some(2012));
        assert_eq!(egypt.seasons, [2]);
        let rohan = f.entry(4).unwrap();
        assert!(rohan.frames.tvdb.is_empty() && rohan.seasons.is_empty());
    }

    /// The season `target` is by its title's number, and the names of the
    /// show without it.
    fn numbered(graph: &FranchiseGraph, target: i64) -> Option<(i32, Vec<String>)> {
        let franchise = graph.build(target, &[]).unwrap();
        let numbered = franchise.numbered_season()?;
        assert!(franchise.target().seasons.contains(&numbered.season));
        Some((numbered.season, numbered.shows.clone()))
    }

    #[test]
    fn a_titles_number_is_its_season_when_an_earlier_series_has_the_rest() {
        let wan: FranchiseGraph = serde_json::from_str(include_str!(
            "../../../tests/fixtures/franchises/bungou-stray-dogs.json"
        ))
        .unwrap();
        let shows = ["Bungou Stray Dogs Wan!", "Bungo Stray Dogs WAN!"].map(str::to_string);
        assert_eq!(numbered(&wan, 201667), Some((2, shows.to_vec())));
        assert_eq!(numbered(&wan, 120150), None);
        // Not in the mappings yet: no first season for want of a TVDB row.
        let mut unmapped = wan.clone();
        unmapped.tvdb.clear();
        let franchise = unmapped.build(201667, &[]).unwrap();
        assert_eq!(franchise.target().seasons, [2]);

        // "Bungo Stray Dogs 3" is TVDB's season 2, and season 3 the next
        // entry. Without the mappings its number is all there is.
        assert_eq!(numbered(&wan, 103223), None);
        let third = Some((3, vec!["Bungo Stray Dogs".to_string()]));
        assert_eq!(numbered(&unmapped, 103223), third);

        // The entry right before the third is a film.
        let konosuba = FranchiseGraph {
            nodes: vec![
                node(1, "Kono Subarashii Sekai ni Shukufuku wo!", "TV", 10, 2016),
                node(
                    2,
                    "Kono Subarashii Sekai ni Shukufuku wo! 2",
                    "TV",
                    10,
                    2017,
                ),
                node(
                    3,
                    "Kono Subarashii Sekai ni Shukufuku wo! Kurenai Densetsu",
                    "MOVIE",
                    1,
                    2019,
                ),
                node(
                    4,
                    "Kono Subarashii Sekai ni Shukufuku wo! 3",
                    "TV",
                    11,
                    2024,
                ),
            ],
            edges: vec![prequel(2, 1), prequel(3, 2), prequel(4, 3)],
            ..FranchiseGraph::default()
        };
        let show = || vec!["Kono Subarashii Sekai ni Shukufuku wo!".to_string()];
        assert_eq!(numbered(&konosuba, 2), Some((2, show())));
        assert_eq!(numbered(&konosuba, 4), Some((3, show())));
    }

    #[test]
    fn a_number_of_the_name_or_of_a_part_is_no_season() {
        let named = [
            ("Mob Psycho 100", None),
            ("86", None),
            ("Kaijuu 8-gou", Some("Kaiju No. 8")),
            ("Alien 9", None),
        ];
        for (romaji, english) in named {
            let mut first = node(1, romaji, "TV", 12, 2016);
            first.title_english = english.unwrap_or_default().to_string();
            let mut second = node(2, &format!("{romaji} 2nd Season"), "TV", 12, 2019);
            second.title_english = english.map(|e| format!("{e} Season 2")).unwrap_or_default();
            let graph = FranchiseGraph {
                nodes: vec![first, second],
                edges: vec![prequel(2, 1)],
                ..FranchiseGraph::default()
            };
            assert_eq!(numbered(&graph, 1), None, "{romaji}");
            assert_eq!(numbered(&graph, 2), None, "{romaji}");
        }
        // The series before it has another name, the number is written as part
        // of the name, or the entry is no series.
        for (first, second, format, episodes) in [
            ("Show Title: The Beginning", "Show Title 2", "TV", 12),
            ("Digimon Adventure", "Digimon Adventure 02", "TV", 50),
            ("Show Title", "Show Title Part 2", "TV", 12),
            ("Show Title", "Show Title 3", "TV", 12),
            ("Show Title", "Show Title 2", "OVA", 2),
            ("Show Title", "Show Title 2", "MOVIE", 1),
        ] {
            let graph = FranchiseGraph {
                nodes: vec![
                    node(1, first, "TV", 12, 1999),
                    node(2, second, format, episodes, 2000),
                ],
                edges: vec![prequel(2, 1)],
                ..FranchiseGraph::default()
            };
            assert_eq!(numbered(&graph, 2), None, "{second}");
        }
        // English calls it a part.
        let mut second = node(2, "Nageki no Bourei wa Intai Shitai 2", "TV", 11, 2025);
        second.title_english = "Let This Grieving Soul Retire Cour 2".to_string();
        let graph = FranchiseGraph {
            nodes: vec![
                node(1, "Nageki no Bourei wa Intai Shitai", "TV", 13, 2024),
                second,
            ],
            edges: vec![prequel(2, 1)],
            ..FranchiseGraph::default()
        };
        assert_eq!(numbered(&graph, 2), None);
    }
}
