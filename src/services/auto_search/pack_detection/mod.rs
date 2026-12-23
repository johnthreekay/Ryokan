//! Sibling-series detection in multi-series packs (Monogatari split saga,
//! JoJo P3/P4 box), so each file routes to its own AniList entry, plus a
//! one-hop relation graft for sagas AniList doesn't link directly
//! (Owarimonogatari and its 2nd Season).

use std::collections::{HashMap, HashSet};

use crate::models::local_metadata::same_relation_entry;
use crate::services::anilist::{AnimeDetail, RelatedEntry};
use crate::services::identify::{self, Franchise};
use crate::services::post_processing::OVERFLOW_ALLOWANCE;
use crate::services::release_title::{ParsedTitle, SeriesAnchors};
use crate::services::{media, release_title};

use super::aliases::holds_name;
use super::{
    is_media_filename, is_season_marker_token, normalize_subtitle, trailing_subtitle_of,
    within_episode_slack,
};

pub struct SiblingMatch {
    pub anilist_id: i64,
    pub mal_id: Option<i64>,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover_url: String,
    pub format: String,
    pub status: String,
    pub episodes: Option<i32>,
    pub season_year: Option<i32>,
    /// What produced the match (e.g. the subtitle "Stardust Crusaders"),
    /// logged at grab time.
    pub matched_subtitle: String,
    /// Indices into the torrent's file list. Each index appears in one
    /// sibling only. Empty when the pack names the sibling on `specials`
    /// alone: none of its episodes is known to be here.
    pub file_indices: Vec<usize>,
    /// Files that name the sibling and are numbered among the show's
    /// specials (`S00E20 - Lost Girls (Part 1)`): not in `file_indices`,
    /// since which of its episodes they are is not known.
    pub specials: Vec<usize>,
    /// How many episodes to subtract from each file's parsed number to
    /// get this sibling's own episode.
    ///
    /// For subtitle and filename matches: `min_ep - 1` when the
    /// sibling's smallest file number is past the parent's last episode
    /// (numbering continuous with the parent: `S07E14 - Owarimonogatari
    /// Second Season` is its episode 1), else 0 (arc-local numbering).
    /// `min_ep - 1` rather than the parent's count, because a BD can split
    /// a merged long episode and push the sibling past `parent_cap + 1`.
    /// For the numeric packing: the start of the sibling's range.
    pub episode_offset: i32,
    /// Whether nothing but where the files' numbers fall gives them to this
    /// sibling.
    pub by_number: bool,
}

impl SiblingMatch {
    /// `rel` with no files yet.
    pub(crate) fn of(rel: &RelatedEntry) -> Self {
        Self {
            anilist_id: rel.id,
            mal_id: rel.id_mal,
            title_romaji: rel.title_romaji.clone(),
            title_english: rel.title_english.clone(),
            title_native: rel.title_native.clone(),
            cover_url: rel.cover_url.clone(),
            format: rel.format.clone(),
            status: rel.status.clone(),
            episodes: rel.episodes,
            season_year: rel.season_year,
            matched_subtitle: String::new(),
            file_indices: Vec::new(),
            specials: Vec::new(),
            episode_offset: 0,
            by_number: false,
        }
    }
}

/// Relation types that can be in-pack siblings. Excludes source material
/// (`ADAPTATION`, `SOURCE`, `COMPILATION`, `CONTAINS`), which never
/// appears in an anime torrent, and the noisy `CHARACTER` / `OTHER`. A
/// cheap pre-filter only: the subtitle match and the episode-count cap do
/// the real false-positive filtering.
pub(crate) fn is_pack_candidate_relation(relation_type: &str) -> bool {
    !matches!(
        relation_type,
        "ADAPTATION" | "SOURCE" | "COMPILATION" | "CONTAINS" | "CHARACTER" | "OTHER"
    )
}

/// Maximum depth-1 AniList fetches per auto-expand grab, to stay inside
/// the background rate limit on a deeply linked franchise.
pub const TRANSITIVE_WALK_MAX_FETCHES: usize = 10;

/// Relation types worth walking one hop further. Narrower than
/// [`is_pack_candidate_relation`], since each hop is an AniList fetch:
/// franchise-core links only. Owarimonogatari (AL 21262) does not list
/// its 2nd Season (AL 99423), but its PREQUEL reaches it.
pub fn is_transitive_walk_source(relation_type: &str) -> bool {
    matches!(
        relation_type,
        "PREQUEL" | "SEQUEL" | "PARENT" | "SIDE_STORY" | "SPIN_OFF"
    )
}

/// The depth-1 relations to graft onto `parent.relations`: for each
/// direct relation passing [`is_transitive_walk_source`] and present in
/// `neighbor_details` (fetched by the caller, within
/// [`TRANSITIVE_WALK_MAX_FETCHES`]), that neighbor's own relations that
/// pass [`is_pack_candidate_relation`] and aren't the parent or already
/// listed.
///
/// One hop only: it catches the missing-edge sagas, while depth 2 would
/// graft side stories of side stories at another fetch per hop.
pub fn transitive_relation_graft(
    parent: &AnimeDetail,
    neighbor_details: &std::collections::HashMap<i64, AnimeDetail>,
) -> Vec<RelatedEntry> {
    if parent.id <= 0 {
        return Vec::new();
    }
    // Seeded with the parent and every direct relation, so a neighbor
    // can't re-add either.
    let mut seen: std::collections::HashSet<i64> =
        std::collections::HashSet::with_capacity(parent.relations.len() + 1);
    seen.insert(parent.id);
    for direct in &parent.relations {
        seen.insert(direct.id);
    }

    let mut graft: Vec<RelatedEntry> = Vec::new();
    for direct in &parent.relations {
        if !is_transitive_walk_source(&direct.relation_type) {
            continue;
        }
        if !direct.media_type.eq_ignore_ascii_case("ANIME") {
            continue;
        }
        let Some(neighbor_detail) = neighbor_details.get(&direct.id) else {
            continue;
        };
        for hop in &neighbor_detail.relations {
            if hop.id <= 0 {
                continue;
            }
            if !seen.insert(hop.id) {
                continue;
            }
            if !hop.media_type.eq_ignore_ascii_case("ANIME") {
                continue;
            }
            if !is_pack_candidate_relation(&hop.relation_type) {
                continue;
            }
            graft.push(hop.clone());
        }
    }
    graft
}

/// A clone of `parent` with [`transitive_relation_graft`] appended to its
/// relations.
pub fn expand_parent_with_transitive_relations(
    parent: &AnimeDetail,
    neighbor_details: &std::collections::HashMap<i64, AnimeDetail>,
) -> AnimeDetail {
    let graft = transitive_relation_graft(parent, neighbor_details);
    if graft.is_empty() {
        return parent.clone();
    }
    tracing::debug!(
        "auto-expand: transitive walk grafted {} additional relation(s) onto parent id={}",
        graft.len(),
        parent.id
    );
    let mut expanded = parent.clone();
    expanded.relations.extend(graft);
    expanded
}

/// What is on record about a pack and its parent's relations besides the
/// relation cards. All but `numbered_apart`, `sequels` and `continuations` is
/// only for a series told by its whole name (`FullName`): two seasons can share
/// that name.
#[derive(Default)]
pub struct PackFacts {
    /// The release's own title.
    pub release: String,
    /// The season an entry's episodes begin, by AniList id. One whose season
    /// nothing tells is absent.
    pub seasons: HashMap<i64, i32>,
    /// A relation's own relations, by its AniList id. One whose details are
    /// not at hand is absent.
    pub relations: HashMap<i64, Vec<RelatedEntry>>,
    /// Files of a season that numbers its own episodes from 1, in a pack of
    /// several. Season 1's `S01E13` to `S01E25` are not what comes after a
    /// later part's twelve episodes, so the range fallback passes them over.
    pub numbered_apart: HashSet<usize>,
    /// The sequels an entry lists itself, by its AniList id: the parent's, and
    /// those of each relation whose details are at hand, without the ones that
    /// are not next in the airing order. The parent's relations hold its
    /// neighbors' too, under the neighbor's own wording.
    /// Empty where the pack may not begin with the parent.
    pub sequels: HashMap<i64, Vec<i64>>,
    /// The entries whose episodes a pack's numbers alone may run on into: the
    /// parent's sequels, and those of the season before and after it. `None`
    /// goes by the wording of each relation.
    pub continuations: Option<HashSet<i64>>,
}

/// Sibling anime entries of the parent whose own episodes are in a
/// pack's file list. Best effort.
///
/// Empty for a non-AniList parent (`id <= 0`, the MAL fallback): MAL
/// splits sagas AniList merges (Stone Ocean is 3 MAL entries, 1 AniList
/// entry), so MAL siblings would duplicate library rows. The grab goes on
/// without expansion.
///
/// A file matching several sibling subtitles ("Stardust" and "Stardust
/// Crusaders") goes to the longest. A sibling whose match set overshoots
/// its episode count (`within_episode_slack`) is dropped. A sibling whose
/// title has no trailing subtitle goes to the episode-range fallback,
/// which runs only when no subtitle matched.
pub fn detect_sibling_entries_in_pack(
    filenames: &[String],
    parent_detail: &AnimeDetail,
) -> Vec<SiblingMatch> {
    detect_siblings_numbered_from(filenames, parent_detail, 0, &PackFacts::default())
}

/// [`detect_sibling_entries_in_pack`] for a pack whose files number the
/// parent's own episodes on from `parent_offset` earlier ones: a second
/// season after twelve episodes is `13` to `25`, and the third begins at
/// `26`. Read from `1`, most of the second season's own files would be
/// taken for the third's.
pub fn detect_siblings_numbered_from(
    filenames: &[String],
    parent_detail: &AnimeDetail,
    parent_offset: i32,
    facts: &PackFacts,
) -> Vec<SiblingMatch> {
    detect_siblings(filenames, parent_detail, parent_offset, true, facts)
}

/// [`detect_siblings_numbered_from`] by subtitle only, with no
/// episode-range fallback: for a pack whose numbers say nothing about
/// where the parent's episodes end.
pub fn detect_siblings_by_subtitle(
    filenames: &[String],
    parent_detail: &AnimeDetail,
    parent_offset: i32,
    facts: &PackFacts,
) -> Vec<SiblingMatch> {
    detect_siblings(filenames, parent_detail, parent_offset, false, facts)
}

fn detect_siblings(
    filenames: &[String],
    parent_detail: &AnimeDetail,
    parent_offset: i32,
    range_fallback: bool,
    facts: &PackFacts,
) -> Vec<SiblingMatch> {
    if parent_detail.id <= 0 {
        return Vec::new();
    }

    let parent_label = if !parent_detail.title_english.is_empty() {
        parent_detail.title_english.as_str()
    } else {
        parent_detail.title_romaji.as_str()
    };
    tracing::debug!(
        "auto-expand: detect_siblings starting parent='{}' parent_anilist_id={} parent_episodes={:?} relations={} files={}",
        parent_label,
        parent_detail.id,
        parent_detail.episodes,
        parent_detail.relations.len(),
        filenames.len()
    );

    // A sibling's subtitle that the parent's own names hold is the
    // franchise's name, which the parent's own files carry too: "Demon
    // Slayer: Kimetsu no Yaiba" gives `Kimetsu no Yaiba`, in every file of
    // the Mugen Train Arc's pack, and "Frieren: Beyond Journey's End" every
    // file of a Season 2 pack named in English. Routed by it, the parent's
    // episodes replaced the sibling's on disk.
    let parent_names: Vec<String> = [
        &parent_detail.title_romaji,
        &parent_detail.title_english,
        &parent_detail.title_native,
    ]
    .into_iter()
    .chain(&parent_detail.synonyms)
    .map(|name| normalize_subtitle(name))
    .filter(|name| !name.is_empty())
    .collect();
    // One episode can't be mistaken for a sibling's whole run, so a film or
    // special can still be told from the series it is named after.
    let parent_is_single = parent_detail.episodes == Some(1);
    let entries = if parent_is_single {
        Namesake::all_of(parent_detail, facts)
    } else {
        Vec::new()
    };

    // One entry per relation with a usable subtitle, by index into
    // `parent_detail.relations`.
    let mut candidates: Vec<(usize, String, String)> = Vec::new(); // (rel_idx, raw subtitle, normalized needle)
    // The candidates told by their whole name instead, by index into
    // `candidates`.
    let mut by_full_name: HashMap<usize, FullName> = HashMap::new();
    for (rel_idx, rel) in parent_detail.relations.iter().enumerate() {
        let rel_label = if !rel.title_english.is_empty() {
            rel.title_english.as_str()
        } else {
            rel.title_romaji.as_str()
        };
        if !rel.media_type.eq_ignore_ascii_case("ANIME") {
            tracing::debug!(
                "auto-expand: subtitle skip rel='{}' reason=media_type={}",
                rel_label,
                rel.media_type
            );
            continue;
        }
        if !is_pack_candidate_relation(&rel.relation_type) {
            tracing::debug!(
                "auto-expand: subtitle skip rel='{}' reason=relation_type={}",
                rel_label,
                rel.relation_type
            );
            continue;
        }
        let sibling_title = if !rel.title_english.is_empty() {
            rel.title_english.as_str()
        } else if !rel.title_romaji.is_empty() {
            rel.title_romaji.as_str()
        } else {
            tracing::debug!(
                "auto-expand: subtitle skip rel_idx={} reason=no-title relation_type={}",
                rel_idx,
                rel.relation_type
            );
            continue;
        };
        let Some(subtitle) = trailing_subtitle_of(sibling_title) else {
            tracing::debug!(
                "auto-expand: subtitle skip rel='{}' reason=no-trailing-subtitle relation_type={}",
                sibling_title,
                rel.relation_type
            );
            continue;
        };
        let needle = normalize_subtitle(&subtitle);
        if needle.is_empty() {
            tracing::debug!(
                "auto-expand: subtitle skip rel='{}' reason=empty-needle subtitle='{}'",
                sibling_title,
                subtitle
            );
            continue;
        }
        if parent_names.iter().any(|name| name.contains(&needle)) {
            let full_name = parent_is_single
                .then(|| FullName::of(rel, facts, &entries))
                .flatten();
            let Some(name) = full_name else {
                tracing::debug!(
                    "auto-expand: subtitle skip rel='{}' reason=in-parents-name needle='{}'",
                    sibling_title,
                    needle
                );
                continue;
            };
            by_full_name.insert(candidates.len(), name);
        }
        tracing::debug!(
            "auto-expand: subtitle candidate rel='{}' relation_type={} subtitle='{}' needle='{}'",
            sibling_title,
            rel.relation_type,
            subtitle,
            needle
        );
        candidates.push((rel_idx, subtitle, needle));
    }
    tracing::debug!(
        "auto-expand: subtitle path produced {} candidate(s)",
        candidates.len()
    );

    // No early return on empty `candidates`: the episode-range fallback
    // below can still find siblings with no usable subtitle (Egypt-hen,
    // Second Season).

    // Each media file goes to the candidate with the longest matching
    // needle (Stardust inside Stardust Crusaders).
    let release = release_title::parse(&facts.release);
    let mut winner_by_file: std::collections::HashMap<usize, (usize, usize)> =
        std::collections::HashMap::new(); // file_idx → (candidate_idx, needle_len)
    for (file_idx, name) in filenames.iter().enumerate() {
        if !is_media_filename(name) {
            continue;
        }
        let normalized = normalize_subtitle(name);
        let mut best: Option<(usize, usize)> = None; // (candidate_idx, needle_len)
        for (cand_idx, (_, _, needle)) in candidates.iter().enumerate() {
            let matched_len = match by_full_name.get(&cand_idx) {
                Some(full) => full.match_len(name, &release),
                None => holds_name(&normalized, needle).then_some(needle.len()),
            };
            let Some(len) = matched_len else {
                continue;
            };
            match best {
                Some((_, cur_len)) if cur_len >= len => {}
                _ => best = Some((cand_idx, len)),
            }
        }
        if let Some(pick) = best {
            winner_by_file.insert(file_idx, pick);
        }
    }

    // Bucket files by winning candidate.
    let mut per_candidate: Vec<Vec<usize>> = vec![Vec::new(); candidates.len()];
    for (file_idx, (cand_idx, _)) in winner_by_file {
        per_candidate[cand_idx].push(file_idx);
    }
    for list in per_candidate.iter_mut() {
        list.sort_unstable();
    }

    // Drop candidates with no files or past their episode-count cap.
    let mut out: Vec<SiblingMatch> = Vec::new();
    // Siblings whose files are known to count the sibling's own episodes.
    let mut own_numbers: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for (cand_idx, (rel_idx, subtitle, _)) in candidates.into_iter().enumerate() {
        let mut file_indices = std::mem::take(&mut per_candidate[cand_idx]);
        if file_indices.is_empty() {
            continue;
        }
        let rel: &RelatedEntry = &parent_detail.relations[rel_idx];
        if !within_episode_slack(file_indices.len(), rel.episodes.unwrap_or(0)) {
            continue;
        }
        if let Some(full) = by_full_name.get(&cand_idx) {
            // A pack of the series alone is no release of the film: the
            // grab would read as imported without it. An episode under the
            // series' name is the series', also one past its count or of
            // another season.
            let holds_more = filenames.iter().enumerate().any(|(idx, name)| {
                is_media_filename(name)
                    && !file_indices.contains(&idx)
                    && !media::path_names_extras(name)
                    && !release_title::parse(file_name(name)).extra
                    && !full.names_an_episode(name)
            });
            if !holds_more || !full.is_its_run(file_indices.iter().map(|&i| filenames[i].as_str()))
            {
                tracing::debug!(
                    "auto-expand: subtitle skip rel_id={} reason=not-the-series-run files={} holds_more={}",
                    rel.id,
                    file_indices.len(),
                    holds_more
                );
                continue;
            }
            own_numbers.insert(rel.id);
        }
        let (specials, episode_offset) = split_off_specials(&mut file_indices, filenames, rel);
        out.push(SiblingMatch {
            anilist_id: rel.id,
            mal_id: rel.id_mal,
            title_romaji: rel.title_romaji.clone(),
            title_english: rel.title_english.clone(),
            title_native: rel.title_native.clone(),
            cover_url: rel.cover_url.clone(),
            format: rel.format.clone(),
            status: rel.status.clone(),
            episodes: rel.episodes,
            season_year: rel.season_year,
            matched_subtitle: subtitle,
            file_indices,
            specials,
            // Set by the offset pass below when there is none yet.
            episode_offset,
            by_number: false,
        });
    }

    // Episode-range fallback, only when no subtitle matched (it can't
    // supplement partial matches): attribute files numbered past the
    // parent's count to siblings whose episode counts fit the range.
    if out.is_empty() && range_fallback {
        let mut in_the_run = filenames.to_vec();
        for &at in &facts.numbered_apart {
            in_the_run[at].clear();
        }
        out.extend(detect_sibling_via_episode_range(
            &in_the_run,
            parent_detail,
            parent_offset,
            facts,
        ));
    }

    // Offsets for the siblings that have none yet (see
    // `SiblingMatch::episode_offset`).
    let parent_cap = parent_detail.episodes.unwrap_or(0);
    if parent_cap > 0 {
        // The numeric packing has set its siblings' offsets already.
        for m in out
            .iter_mut()
            .filter(|m| m.episode_offset == 0 && !own_numbers.contains(&m.anilist_id))
        {
            m.episode_offset = compute_sibling_episode_offset(
                &m.file_indices,
                filenames,
                parent_offset + parent_cap,
            );
        }
    }

    out
}

/// Takes the files tagged season 0 out of a sibling's `files`, and says how
/// far the ones it leaves count past the sibling's own episodes. The tag
/// counts the show's specials as TVDB lists them, which has the three
/// episodes of "Attack on Titan: Lost Girls" at `S00E20`, `E22` and `E23`,
/// so which episode one is can't be told from its number, only of a whole
/// run (`cour_tags::specials_before`).
///
/// A TV sibling keeps them: the import files them as its specials.
fn split_off_specials(
    files: &mut Vec<usize>,
    filenames: &[String],
    sibling: &RelatedEntry,
) -> (Vec<usize>, i32) {
    if media::is_tv_format(&sibling.format) {
        return (Vec::new(), 0);
    }
    let span_of = |idx: &usize| media::parse_file_path(&filenames[*idx]);
    let spans: Vec<_> = files.iter().map(span_of).collect();
    if let Some(before) = crate::services::cour_tags::specials_before(&spans, sibling.episodes) {
        return (Vec::new(), before);
    }
    let (specials, own) = std::mem::take(files)
        .into_iter()
        .partition(|idx| span_of(idx).is_some_and(|span| span.season == Some(0)));
    *files = own;
    (specials, 0)
}

/// The file's own name, its folders left out.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// A series whose film or special carries the series' name on ("Hajime no
/// Ippo: The Fighting!" and its "The Fighting! - Champion Road"). The
/// film's file and a later season's hold the subtitle as well, so a file is
/// the series' only when it says the series' whole name and nothing after
/// it, in a run that is most of the series.
///
/// The name alone does not say which season: "Kaguya-sama: Love is War?" is
/// the second one, by a mark no file name keeps. So the series' own season
/// has to be known, and a file has to agree with it.
struct FullName<'a> {
    /// Its titles, normalized.
    names: Vec<String>,
    anchors: SeriesAnchors,
    season: i32,
    began: Option<i32>,
    episodes: i32,
    /// The other entries with several episodes that share a name.
    namesakes: Vec<&'a Namesake>,
    /// Whether the series' own relations were looked at for `namesakes`,
    /// not only the parent's.
    relations_known: bool,
}

/// An entry with several episodes, as another that has its name sees it.
struct Namesake {
    id: (i64, Option<i64>),
    names: Vec<String>,
    season: Option<i32>,
}

/// `s2`, `2nd`, `season`, `ii`: not the kinds of a special (`ova`).
fn says_a_season(word: &str) -> bool {
    let kind = ["movie", "film", "ova", "oad", "ona", "special", "specials"];
    let number = word.strip_prefix('s').unwrap_or(word);
    number.parse::<u32>().is_ok() || is_season_marker_token(word) && !kind.contains(&word)
}

/// The season an entry's own titles give.
fn titled_season(rel: &RelatedEntry) -> Option<i32> {
    [&rel.title_romaji, &rel.title_english]
        .into_iter()
        .find_map(|title| release_title::named_season(title))
}

impl Namesake {
    fn of(rel: &RelatedEntry, facts: &PackFacts) -> Self {
        let titles = [&rel.title_romaji, &rel.title_english];
        Self {
            id: (rel.id, rel.id_mal),
            // A remake's year is left out of a file's title when it is read
            // ("Dragon Quest: Dai no Daibouken (2020)").
            names: titles
                .iter()
                .flat_map(|title| {
                    let read = release_title::parse(title);
                    let without_year = read.name_year.and(read.series_title);
                    [
                        Some(normalize_subtitle(title)),
                        without_year.map(|t| normalize_subtitle(&t)),
                    ]
                })
                .flatten()
                .filter(|name| !name.is_empty())
                .collect(),
            season: titled_season(rel).or_else(|| facts.seasons.get(&rel.id).copied()),
        }
    }

    /// Every one among the parent's relations and theirs.
    fn all_of(parent: &AnimeDetail, facts: &PackFacts) -> Vec<Self> {
        let mut seen = std::collections::HashSet::new();
        parent
            .relations
            .iter()
            .chain(facts.relations.values().flatten())
            .filter(|rel| {
                rel.media_type.eq_ignore_ascii_case("ANIME")
                    && is_pack_candidate_relation(&rel.relation_type)
                    && rel.episodes != Some(1)
                    && seen.insert(rel.id)
            })
            .map(|rel| Self::of(rel, facts))
            .collect()
    }
}

impl<'a> FullName<'a> {
    /// `None` for an entry with one episode, a count nobody knows, or a
    /// season nothing tells.
    fn of(rel: &RelatedEntry, facts: &PackFacts, entries: &'a [Namesake]) -> Option<Self> {
        let titles = [&rel.title_romaji, &rel.title_english];
        let names: Vec<String> = titles
            .iter()
            .map(|title| normalize_subtitle(title))
            .filter(|name| !name.is_empty())
            .collect();
        let namesakes = entries
            .iter()
            .filter(|other| {
                !same_relation_entry(other.id, (rel.id, rel.id_mal))
                    && other.names.iter().any(|name| names.contains(name))
            })
            .collect();
        Some(Self {
            names,
            anchors: SeriesAnchors::new(&titles)
                .with_specials_as_episodes(!media::is_tv_format(&rel.format)),
            season: titled_season(rel).or_else(|| facts.seasons.get(&rel.id).copied())?,
            began: rel.season_year,
            episodes: rel.episodes.filter(|n| *n > 1)?,
            namesakes,
            relations_known: facts.relations.contains_key(&rel.id),
        })
    }

    /// The length of the name, when the file says it and no more, is one of
    /// the series' episodes, and is no other entry's by its season, its year
    /// or a name they share. `release` is the release's own title, read.
    fn match_len(&self, path: &str, release: &ParsedTitle) -> Option<usize> {
        let mut names = path.rsplit(['/', '\\']).map(release_title::parse);
        let file = names.next()?;
        let title = normalize_subtitle(file.series_title.as_deref()?);
        if !self.names.contains(&title) || self.span(path).is_none() {
            return None;
        }
        let said: Vec<ParsedTitle> = [file].into_iter().chain(names).collect();
        let another_season = said.iter().chain([release]).any(|name| {
            let seasons = &name.seasons;
            seasons.part.is_some()
                || !seasons.numbers.is_empty() && !seasons.numbers.contains(&self.season)
        });
        let year = said.iter().find_map(|name| name.name_year);
        if another_season || year.is_some_and(|year| self.is_another_shows(year)) {
            return None;
        }
        let says_season = said
            .iter()
            .any(|name| name.seasons.numbers == [self.season]);
        let shared = self
            .namesakes
            .iter()
            .filter(|other| other.names.contains(&title))
            .any(|other| !says_season || other.season.is_none_or(|season| season == self.season));
        // A bare name is the first season's by habit. A later one's is its
        // own only when the earlier one is known to have another.
        let may_be_an_earlier_one = !says_season && self.season > 1 && !self.relations_known;
        (!shared && !may_be_an_earlier_one).then_some(title.len())
    }

    /// Whether a year beside the name is another show's: a remake's, or the
    /// original's. A later season's files can carry the first one's year,
    /// and a disc the year after.
    fn is_another_shows(&self, year: i32) -> bool {
        self.began
            .is_some_and(|began| year > began + 1 || self.season == 1 && year < began - 1)
    }

    /// Whether the file is an episode under the series' name, whatever its
    /// number and season (`Show - 76`, `Show S2 - 01`).
    fn names_an_episode(&self, path: &str) -> bool {
        let file = release_title::parse(file_name(path));
        let title = normalize_subtitle(file.series_title.as_deref().unwrap_or_default());
        self.names.iter().any(|name| {
            title.strip_prefix(name.as_str()).is_some_and(|rest| {
                rest.is_empty()
                    || rest.starts_with(' ') && rest.split_whitespace().all(says_a_season)
            })
        }) && media::parse_file_path_for(path, &self.anchors).is_some_and(|span| !span.special)
    }

    fn span(&self, path: &str) -> Option<media::EpisodeSpan> {
        media::parse_file_path_for(path, &self.anchors)
            .filter(|span| !span.special && span.first > 0 && span.last <= self.episodes)
    }

    /// Whether the files are the series from its first episode on, three
    /// quarters of it at least, each episode once (`61` and `61v2` are one).
    /// A few films or part of a later season under the bare name are too
    /// few, numbers counted on from an earlier season don't begin at 1, and
    /// a second season under the same name repeats the first's.
    fn is_its_run<'f>(&self, files: impl Iterator<Item = &'f str>) -> bool {
        let mut versions = std::collections::HashSet::new();
        let mut episodes = std::collections::HashSet::new();
        for path in files {
            let Some(span) = self.span(path) else {
                continue;
            };
            let version = release_title::parse(file_name(path)).revision.version;
            for episode in span.episodes() {
                episodes.insert(episode);
                if !versions.insert((episode, version)) {
                    return false;
                }
            }
        }
        episodes.contains(&1) && episodes.len() * 4 >= self.episodes as usize * 3
    }
}

/// `min_ep - 1` when the sibling's smallest parsed episode is past
/// `parent_cap`, else 0. See [`SiblingMatch::episode_offset`].
fn compute_sibling_episode_offset(
    file_indices: &[usize],
    filenames: &[String],
    parent_cap: i32,
) -> i32 {
    if parent_cap <= 0 {
        return 0;
    }
    let min_ep = file_indices
        .iter()
        .filter_map(|&i| filenames.get(i))
        .filter(|n| is_media_filename(n))
        .filter_map(|n| media::parse_episode_number(&n.to_ascii_lowercase()))
        .map(|(_, ep)| ep)
        .min();
    match min_ep {
        Some(m) if m > parent_cap => m - 1,
        _ => 0,
    }
}

/// Fallback: attribute files numbered past the parent's last episode
/// (`parent_cap`: its count plus `parent_offset`) to sibling relations,
/// after a filename-title pre-pass. Each packing round picks the best
/// unclaimed candidate for the next slot `[base+1..=base+sib_cap]`
/// (starting at `base = parent_cap`), then advances `base` by `sib_cap`.
///
/// A candidate is eligible if it
///
/// 1. passes [`is_pack_candidate_relation`],
/// 2. is a `SEQUEL` or its title extends the parent's (Owarimonogatari's
///    listed SEQUEL is Tsukimonogatari, but its continuation is
///    Owarimonogatari Second Season),
/// 3. has a known episode count, and
/// 4. has at least `ceil(sib_cap * 0.75)` (at least 1) remaining files in
///    its range. Partial fit is allowed: absolute-numbered packs often
///    bundle tail siblings (a one-episode sequel film) missing from the
///    relation pool.
///
/// The packing goes by numbers alone, so it leaves three things to a file name:
/// a winner that is no sequel (`PackFacts::continuations`), which also ends it,
/// since a sequel that fits no better is as much a guess; at most
/// [`OVERFLOW_ALLOWANCE`] files right past the end of a series, which the
/// import files as its extra episodes; and, for a series of several episodes,
/// any relation of one, which a single stray number would fill.
///
/// The winner has the most files in range, then a title-prefix match,
/// then the smaller `sib_cap`. Of several that tie on all three, the one the
/// entry before it lists as its sequel wins (`PackFacts::sequels`), if the parent is a
/// series and the pack holds any of its episodes: the second cour and the
/// season after it can both have twelve. Any other tie stops the loop:
/// partial results over a guess.
fn detect_sibling_via_episode_range(
    filenames: &[String],
    parent_detail: &AnimeDetail,
    parent_offset: i32,
    facts: &PackFacts,
) -> Vec<SiblingMatch> {
    let parent_cap = parent_detail.episodes.unwrap_or(0);
    tracing::debug!(
        "auto-expand: fallback start parent_cap={} relations={}",
        parent_cap,
        parent_detail.relations.len()
    );
    if parent_cap <= 0 {
        tracing::debug!(
            "auto-expand: fallback bail reason=parent_cap<=0 (parent has no episode count)"
        );
        return Vec::new();
    }
    let parent_cap = parent_cap + parent_offset;

    // Parse episodes per file (media files only).
    let mut overflow: Vec<(usize, i32)> = Vec::new();
    let mut media_count: usize = 0;
    let mut parsed_count: usize = 0;
    let mut holds_the_parent = false;
    for (idx, name) in filenames.iter().enumerate() {
        if !is_media_filename(name) {
            continue;
        }
        media_count += 1;
        let Some((season, ep)) = media::parse_episode_number(&name.to_ascii_lowercase()) else {
            continue;
        };
        parsed_count += 1;
        // `S00E26` is the show's 26th special and no 26th episode.
        if season == Some(0) {
            continue;
        }
        if ep > parent_cap {
            overflow.push((idx, ep));
        } else if ep > parent_offset {
            holds_the_parent = true;
        }
    }
    tracing::debug!(
        "auto-expand: fallback overflow scan media_files={} parsed={} overflow_files={} parent_cap={}",
        media_count,
        parsed_count,
        overflow.len(),
        parent_cap
    );
    if overflow.is_empty() {
        tracing::debug!(
            "auto-expand: fallback bail reason=no-overflow-files (no parsed ep > parent_cap)"
        );
        return Vec::new();
    }
    let overflow_min = overflow.iter().map(|(_, e)| *e).min().unwrap();
    let overflow_max = overflow.iter().map(|(_, e)| *e).max().unwrap();
    let overflow_count = overflow.len();
    tracing::debug!(
        "auto-expand: fallback overflow range [{}..={}] count={}",
        overflow_min,
        overflow_max,
        overflow_count
    );

    // A film (or any one-episode entry) counts as an episode only in a run
    // of films, `01` to `08`, each its own entry. A series' run in the same
    // pack starts at its own episode 1: packed after the film, every file
    // would land an episode too low.
    let parent_is_single = parent_detail.episodes == Some(1);
    if parent_is_single {
        // The run is counted from its first film. `parent_offset` has the
        // films before this one when the pack says its place.
        let follows_a_film = parent_detail.relations.iter().any(|rel| {
            rel.relation_type.eq_ignore_ascii_case("PREQUEL") && rel.episodes == Some(1)
        });
        if follows_a_film && parent_offset == 0 {
            tracing::debug!("auto-expand: fallback bail reason=not-the-first-of-its-run");
            return Vec::new();
        }
        let franchise = Franchise::from_detail(parent_detail, &[]);
        let a_series_run = overflow.iter().any(|(idx, _)| {
            let path = &filenames[*idx];
            let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
            let parsed = release_title::parse(base);
            identify::may_be_a_series_episode(&franchise, &parsed)
                && !identify::may_count_its_parts(&franchise, base, &parsed, overflow_max)
        });
        if a_series_run {
            tracing::debug!("auto-expand: fallback bail reason=series-run-beside-a-single-entry");
            return Vec::new();
        }
    }

    // Parent title prefixes (English and romaji) for continuation
    // matching.
    let parent_en = normalize_subtitle(&parent_detail.title_english);
    let parent_ro = normalize_subtitle(&parent_detail.title_romaji);
    let parent_prefixes: Vec<&str> = [parent_en.as_str(), parent_ro.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    tracing::debug!(
        "auto-expand: fallback parent prefixes en='{}' ro='{}'",
        parent_en,
        parent_ro
    );

    // Viable candidates, collected once. Range fit is decided per round,
    // against the current `base`.
    struct RangeCandidate {
        rel_idx: usize,
        sib_cap: i32,
        title_prefix_matched: bool,
        /// The numbers may run on into it.
        continues: bool,
    }
    let mut candidates: Vec<RangeCandidate> = Vec::new();
    for (rel_idx, rel) in parent_detail.relations.iter().enumerate() {
        let rel_label = if !rel.title_english.is_empty() {
            rel.title_english.as_str()
        } else {
            rel.title_romaji.as_str()
        };
        if !rel.media_type.eq_ignore_ascii_case("ANIME") {
            tracing::debug!(
                "auto-expand: fallback skip rel='{}' reason=media_type={}",
                rel_label,
                rel.media_type
            );
            continue;
        }
        if !is_pack_candidate_relation(&rel.relation_type) {
            tracing::debug!(
                "auto-expand: fallback skip rel='{}' reason=relation_type={}",
                rel_label,
                rel.relation_type
            );
            continue;
        }
        let sib_cap = match rel.episodes {
            Some(n) if n > 0 => n,
            _ => {
                tracing::debug!(
                    "auto-expand: fallback skip rel='{}' reason=no-episode-count episodes={:?} relation_type={}",
                    rel_label,
                    rel.episodes,
                    rel.relation_type
                );
                continue;
            }
        };

        if parent_is_single && sib_cap > 1 {
            tracing::debug!(
                "auto-expand: fallback skip rel='{}' reason=series-after-a-single-entry sib_cap={}",
                rel_label,
                sib_cap
            );
            continue;
        }

        // The relation's title starts with a parent prefix and is longer
        // (equal would be a self-match, not a continuation).
        let rel_en = normalize_subtitle(&rel.title_english);
        let rel_ro = normalize_subtitle(&rel.title_romaji);
        let title_prefix_matched = parent_prefixes.iter().any(|p| {
            let p_len = p.len();
            (!rel_en.is_empty() && rel_en.len() > p_len && rel_en.starts_with(p))
                || (!rel_ro.is_empty() && rel_ro.len() > p_len && rel_ro.starts_with(p))
        });
        let is_sequel = rel.relation_type.eq_ignore_ascii_case("SEQUEL");
        if !title_prefix_matched && !is_sequel {
            tracing::debug!(
                "auto-expand: fallback skip rel='{}' reason=neither-sequel-nor-title-prefix relation_type={} rel_en='{}' rel_ro='{}'",
                rel_label,
                rel.relation_type,
                rel_en,
                rel_ro
            );
            continue;
        }

        tracing::debug!(
            "auto-expand: fallback candidate rel='{}' sib_cap={} title_prefix_matched={} is_sequel={}",
            rel_label,
            sib_cap,
            title_prefix_matched,
            is_sequel
        );
        candidates.push(RangeCandidate {
            rel_idx,
            sib_cap,
            title_prefix_matched,
            continues: match &facts.continuations {
                Some(ids) => ids.contains(&rel.id),
                None => is_sequel,
            },
        });
    }

    if candidates.is_empty() {
        tracing::debug!("auto-expand: fallback bail reason=zero-viable-candidates");
        return Vec::new();
    }

    // An overflow far past every candidate's capacity together is a pack
    // whose siblings mostly aren't in the graph: attribute nothing.
    let total_candidate_capacity: i32 = candidates.iter().map(|c| c.sib_cap).sum();
    if !within_episode_slack(overflow_count, total_candidate_capacity) {
        tracing::debug!(
            "auto-expand: fallback bail reason=overflow-exceeds-total-capacity overflow_count={} total_capacity={}",
            overflow_count,
            total_candidate_capacity
        );
        return Vec::new();
    }

    // Claims shared by the filename pre-pass and the packing loop, which
    // skips what the pre-pass took.
    let mut results: Vec<SiblingMatch> = Vec::new();
    let mut claimed_rel_idxs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut claimed_file_idxs: std::collections::HashSet<usize> = std::collections::HashSet::new();

    // ── Filename-subtitle pre-pass ────────────────────────────────
    //
    // A release can split files differently from AniList's count: the
    // [smol] Owarimonogatari BD splits AniList's 48-minute episode 1 in
    // two, so its 13 files run S07E01-E13 and Owari S2 runs S07E14-E20.
    // Packing from `parent_cap = 12` would send S07E13 to S2. The file
    // names say which is which, so each overflow file is first matched
    // against the parent's and the candidates' titles, longest wins. A
    // candidate matched here is claimed and skipped by the packing.
    //
    // Needles under 8 characters are skipped: short titles collide with
    // episode markers and group tags ("Show 2" in "Show - 02"). Short
    // titles (Bleach, Naruto) fall through to the packing, which handles
    // them. Don't lower the floor without a check against episode-marker
    // shapes.
    #[derive(Clone, Copy)]
    enum NeedleSource {
        Parent,
        Candidate(usize), // index into `candidates`
    }
    const MIN_FILENAME_NEEDLE_LEN: usize = 8;
    let mut needles: Vec<(NeedleSource, String)> = Vec::new();
    for p in [parent_en.as_str(), parent_ro.as_str()] {
        if p.len() >= MIN_FILENAME_NEEDLE_LEN && !needles.iter().any(|(_, n)| n == p) {
            needles.push((NeedleSource::Parent, p.to_string()));
        }
    }
    for (cand_idx, cand) in candidates.iter().enumerate() {
        let rel = &parent_detail.relations[cand.rel_idx];
        let en = normalize_subtitle(&rel.title_english);
        let ro = normalize_subtitle(&rel.title_romaji);
        for n in [en, ro] {
            if n.len() >= MIN_FILENAME_NEEDLE_LEN && !needles.iter().any(|(_, x)| x == &n) {
                needles.push((NeedleSource::Candidate(cand_idx), n));
            }
        }
    }
    tracing::debug!(
        "auto-expand: fallback filename-subtitle needles={}",
        needles.len()
    );

    let mut filename_claimed_by_cand: std::collections::HashMap<usize, Vec<usize>> =
        std::collections::HashMap::new();
    // Parent matches apply only when a sibling matched too: in a pack
    // with bare numbers every file matches the parent's title, and
    // claiming them would leave the packing nothing.
    let mut filename_claimed_parent: Vec<usize> = Vec::new();
    for (f_idx, ep) in overflow.iter() {
        let norm = normalize_subtitle(&filenames[*f_idx]);
        let mut best: Option<(NeedleSource, usize)> = None;
        for (source, needle) in &needles {
            if !holds_name(&norm, needle) {
                continue;
            }
            let len = needle.len();
            match best {
                Some((_, cur)) if cur >= len => {}
                _ => best = Some((*source, len)),
            }
        }
        match best {
            Some((NeedleSource::Parent, len)) => {
                filename_claimed_parent.push(*f_idx);
                tracing::debug!(
                    "auto-expand: fallback filename-subtitle file_idx={} ep={} → parent (needle_len={})",
                    f_idx,
                    ep,
                    len
                );
            }
            Some((NeedleSource::Candidate(cand_idx), len)) => {
                filename_claimed_by_cand
                    .entry(cand_idx)
                    .or_default()
                    .push(*f_idx);
                tracing::debug!(
                    "auto-expand: fallback filename-subtitle file_idx={} ep={} → candidate[{}] (needle_len={})",
                    f_idx,
                    ep,
                    cand_idx,
                    len
                );
            }
            None => {}
        }
    }

    let have_sibling_evidence = !filename_claimed_by_cand.is_empty();
    if have_sibling_evidence {
        for f_idx in &filename_claimed_parent {
            claimed_file_idxs.insert(*f_idx);
        }
        tracing::debug!(
            "auto-expand: fallback filename-subtitle applied {} parent pre-claims",
            filename_claimed_parent.len()
        );
    } else if !filename_claimed_parent.is_empty() {
        tracing::debug!(
            "auto-expand: fallback filename-subtitle discarded {} parent pre-claims (no sibling evidence)",
            filename_claimed_parent.len()
        );
    }

    for (cand_idx, mut file_indices) in filename_claimed_by_cand.into_iter() {
        let cand = &candidates[cand_idx];
        let rel = &parent_detail.relations[cand.rel_idx];
        if !within_episode_slack(file_indices.len(), cand.sib_cap) {
            tracing::debug!(
                "auto-expand: fallback filename-subtitle skip cand[{}] reason=slack-cap files={} sib_cap={}",
                cand_idx,
                file_indices.len(),
                cand.sib_cap
            );
            continue;
        }
        file_indices.sort_unstable();
        claimed_rel_idxs.insert(cand.rel_idx);
        for f in &file_indices {
            claimed_file_idxs.insert(*f);
        }
        let label = if !rel.title_english.is_empty() {
            rel.title_english.as_str()
        } else {
            rel.title_romaji.as_str()
        };
        tracing::debug!(
            "auto-expand: fallback filename-subtitle emitted sibling rel='{}' id={} files={}",
            label,
            rel.id,
            file_indices.len()
        );
        results.push(SiblingMatch {
            anilist_id: rel.id,
            mal_id: rel.id_mal,
            title_romaji: rel.title_romaji.clone(),
            title_english: rel.title_english.clone(),
            title_native: rel.title_native.clone(),
            cover_url: rel.cover_url.clone(),
            format: rel.format.clone(),
            status: rel.status.clone(),
            episodes: rel.episodes,
            season_year: rel.season_year,
            matched_subtitle: "episode-range fallback (filename subtitle match)".to_string(),
            file_indices,
            specials: Vec::new(),
            episode_offset: 0, // set by the caller's offset pass
            by_number: false,
        });
    }

    // ── Iterative sequential packing ──────────────────────────────
    let mut base: i32 = parent_cap;
    // The entry whose episodes end at `base`.
    let mut before: i64 = parent_detail.id;
    // Set once a tie was settled by the sequel links. Every later boundary
    // rests on them, so only they lead on from there.
    let mut by_links = false;

    loop {
        let listed = |rel_idx: usize| {
            let id = parent_detail.relations[rel_idx].id;
            let next = facts.sequels.get(&before);
            next.is_some_and(|ids| ids.contains(&id))
        };
        let remaining_files: Vec<(usize, i32)> = overflow
            .iter()
            .filter(|(f_idx, ep)| !claimed_file_idxs.contains(f_idx) && *ep > base)
            .copied()
            .collect();
        if remaining_files.is_empty() {
            break;
        }
        // The import files a few episodes numbered on from the last one with
        // the series they are numbered on from: a split episode, an OVA.
        // Once another season took its run, what is left is not the
        // grabbed series' to keep.
        if !parent_is_single && base == parent_cap && remaining_files.len() <= OVERFLOW_ALLOWANCE {
            tracing::debug!(
                "auto-expand: fallback packing stop reason=numbered-on-extras base={} files={}",
                base,
                remaining_files.len()
            );
            break;
        }

        // Score every unclaimed candidate for this round.
        struct Scored {
            rel_idx: usize,
            sib_cap: i32,
            file_indices: Vec<usize>,
            title_prefix_matched: bool,
            continues: bool,
        }
        let mut scored: Vec<Scored> = Vec::new();
        for cand in &candidates {
            if claimed_rel_idxs.contains(&cand.rel_idx) || (by_links && !listed(cand.rel_idx)) {
                continue;
            }
            // One file past a series' end is as likely its own extra episode
            // as this film, special or promotional video. Only a name says
            // it is one of those.
            if !parent_is_single && cand.sib_cap == 1 {
                continue;
            }
            let expected_min = base + 1;
            let expected_max = base + cand.sib_cap;
            let in_range: Vec<usize> = remaining_files
                .iter()
                .filter(|(_, ep)| *ep >= expected_min && *ep <= expected_max)
                .map(|(idx, _)| *idx)
                .collect();
            // A one-episode film fits in a run of films; a 12-episode
            // sibling can't win on one file.
            let threshold = ((cand.sib_cap as f32) * 0.75).ceil() as i32;
            let threshold = threshold.max(1) as usize;
            if in_range.len() < threshold {
                continue;
            }
            scored.push(Scored {
                rel_idx: cand.rel_idx,
                sib_cap: cand.sib_cap,
                file_indices: in_range,
                title_prefix_matched: cand.title_prefix_matched,
                continues: cand.continues,
            });
        }

        if scored.is_empty() {
            tracing::debug!(
                "auto-expand: fallback packing stop reason=no-viable-candidate-for-round base={}",
                base
            );
            break;
        }

        scored.sort_by(|a, b| {
            b.file_indices
                .len()
                .cmp(&a.file_indices.len())
                .then(b.title_prefix_matched.cmp(&a.title_prefix_matched))
                .then(a.sib_cap.cmp(&b.sib_cap))
        });

        let fits = |s: &Scored| (s.file_indices.len(), s.title_prefix_matched, s.sib_cap);
        let best = fits(&scored[0]);
        scored.retain(|s| fits(s) == best);
        if scored.len() > 1 {
            let tied = scored.len();
            // Any one-episode relation fits the next number, so in a run of
            // films a special among the sequels would take a film's file.
            scored.retain(|s| !parent_is_single && holds_the_parent && listed(s.rel_idx));
            if scored.len() != 1 {
                tracing::debug!(
                    "auto-expand: fallback packing stop reason=round-ambiguous base={} candidates_tied={}",
                    base,
                    tied
                );
                break;
            }
            by_links = true;
        }

        let winner = scored.into_iter().next().unwrap();
        if !winner.continues {
            tracing::debug!(
                "auto-expand: fallback packing stop reason=best-fit-is-no-sequel base={}",
                base
            );
            break;
        }
        claimed_rel_idxs.insert(winner.rel_idx);
        for f in &winner.file_indices {
            claimed_file_idxs.insert(*f);
        }

        let rel = &parent_detail.relations[winner.rel_idx];
        let chosen_label = if !rel.title_english.is_empty() {
            rel.title_english.as_str()
        } else {
            rel.title_romaji.as_str()
        };
        tracing::debug!(
            "auto-expand: fallback packing round picked rel='{}' anilist_id={} sib_cap={} files={} base_before={} base_after={}",
            chosen_label,
            rel.id,
            winner.sib_cap,
            winner.file_indices.len(),
            base,
            base + winner.sib_cap
        );

        let mut file_indices = winner.file_indices.clone();
        file_indices.sort_unstable();
        results.push(SiblingMatch {
            anilist_id: rel.id,
            mal_id: rel.id_mal,
            title_romaji: rel.title_romaji.clone(),
            title_english: rel.title_english.clone(),
            title_native: rel.title_native.clone(),
            cover_url: rel.cover_url.clone(),
            format: rel.format.clone(),
            status: rel.status.clone(),
            episodes: rel.episodes,
            season_year: rel.season_year,
            matched_subtitle: format!(
                "episode-range fallback ({}..={})",
                base + 1,
                base + winner.sib_cap
            ),
            file_indices,
            // Where its range begins, not its lowest file: a pack short
            // of the sibling's first episode would file every later one
            // an episode too low.
            episode_offset: base,
            by_number: true,
            specials: Vec::new(),
        });
        base += winner.sib_cap;
        before = rel.id;
    }

    tracing::debug!(
        "auto-expand: fallback packing done siblings={} remaining_overflow_unattributed={}",
        results.len(),
        overflow_count - claimed_file_idxs.len()
    );
    results
}

#[cfg(test)]
mod tests;
