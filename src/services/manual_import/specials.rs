//! Whose specials a `Season 00` or `Specials` folder holds.
//!
//! A file kept there is a special of the folder's show, and its number
//! counts that show's specials, not the episodes of the entry it matched.
//! An OVA with an AniList entry of its own is kept in the same folder under
//! its own name (`Attack on Titan/Specials/Shingeki no Kyojin: Kuinaki
//! Sentaku - 01`), and there the number is the entry's.
//!
//! The two are told apart by looking the folder's show up. The names alone
//! cannot: `Guimi Zhi Zhu` is part of `Guimi Zhi Zhu: Xiaochou Pian` as
//! `Attack on Titan` is of `Attack on Titan: No Regrets`, and only the first
//! two are one show. A folder called what several entries' names begin with
//! is the show's when AniList puts the match behind or under another of them
//! ([`is_side_entry_of`]). Whatever stays unclear is a special, since a
//! special taken for an episode can replace the real one.

use std::collections::HashMap;
use std::path::Path;

use super::parse::{self, ShowFolder};
use super::{CandidateFile, SeriesGroup, mapping, matching};
use crate::services::anilist::{self, AnimeEntry};
use crate::services::media;

/// Set each file's `special_by_place` for the group's current pick.
pub async fn settle(group: &mut SeriesGroup) {
    let Some(pick) = group.picked().cloned() else {
        return;
    };
    let mut asked = Asked::default();
    for f in &mut group.files {
        f.special_by_place = is_special(f, &pick, &mut asked).await;
    }
}

/// AniList's answers for folder names, each asked for once. `None` is a
/// failed search.
#[derive(Default)]
struct Asked(HashMap<ShowFolder, Option<Vec<AnimeEntry>>>);

impl Asked {
    async fn hits(&mut self, folder: &ShowFolder) -> Option<&[AnimeEntry]> {
        if !self.0.contains_key(folder) {
            let hits = search(folder).await.ok();
            self.0.insert(folder.clone(), hits);
        }
        self.0.get(folder)?.as_deref()
    }
}

/// A folder's title searched and ranked as a group's title is.
async fn search(folder: &ShowFolder) -> Result<Vec<AnimeEntry>, String> {
    let (title, season) = parse::split_season_marker(&folder.title);
    let query = matching::build_query(&title, season);
    let (_, hits) = super::first_answer(&title, &query, true).await?;
    let input = matching::RankInput {
        title: &title,
        season,
        year: folder.year,
        file_count: 0,
    };
    let mut ranked = matching::rank_entries(&input, hits);
    matching::put_the_show_first(&input, true, &mut ranked);
    Ok(ranked)
}

/// Whether a file called `title` names `pick` in full, and `pick` is an OVA,
/// special or film that AniList lists after or under another entry `folder`
/// is part of the name of (`Kaguya-sama wa Kokurasetai`). The folder is then
/// the show's and not `pick`'s.
///
/// A season follows another as well, but its own extras are numbered under
/// its name. The show itself follows none, whichever entry the search has
/// first.
async fn is_side_entry_of(folder: &str, title: &str, pick: &AnimeEntry) -> bool {
    let no_season = matches!(
        pick.format.to_ascii_uppercase().as_str(),
        "OVA" | "SPECIAL" | "MOVIE"
    );
    if !no_season || !matching::is_called(title, matching::title_slots(pick)) {
        return false;
    }
    let Ok(detail) = anilist::get_anime_detail(pick.id).await else {
        return false;
    };
    detail.relations.iter().any(|r| {
        matches!(r.relation_type.as_str(), "PREQUEL" | "PARENT")
            && r.media_type == "ANIME"
            && [&r.title_romaji, &r.title_english, &r.title_native]
                .into_iter()
                .any(|name| matching::says_no_more(folder, name))
    })
}

async fn is_special(f: &CandidateFile, pick: &AnimeEntry, asked: &mut Asked) -> bool {
    let span = media::parse_file_path(&f.rel_path);
    if span.is_some_and(|s| s.season == Some(0)) {
        return true;
    }
    let Some(folder) = parse::specials_folder(&f.path, Path::new(&f.rel_path)) else {
        return false;
    };
    // Settled whatever the folder is (`CandidateFile::is_special_of`), so
    // nothing is looked up.
    if f.special && media::is_tv_format(&pick.format) || matching::is_the_specials(pick) {
        return true;
    }
    // The name calls it a special as well. Only an OVA or special entry
    // numbers its own episodes that way.
    let own_marker = matches!(pick.format.to_ascii_uppercase().as_str(), "OVA" | "SPECIAL");
    if span.is_some_and(|s| s.special) && !own_marker {
        return true;
    }
    let Some(title) = f.parsed_title.as_deref() else {
        return true;
    };

    if let Some(show) = &folder.show {
        // The file is called what the folder is.
        if matching::says_no_more(title, &show.title) {
            return true;
        }
        let Some(hits) = asked.hits(show).await else {
            return true;
        };
        if let Some(top) = hits.first() {
            if top.id == pick.id {
                return true;
            }
            // A MAL answer has no AniList id to compare.
            if top.id > 0 && pick.id > 0 {
                let Ok(detail) = anilist::get_anime_detail(top.id).await else {
                    return true;
                };
                let names = mapping::every_name(&detail);
                // The first hit for a name several entries share is a guess.
                // The show's full name says whose folder it is, and so does
                // a match that can only be a side entry of that show.
                if names.iter().any(|n| matching::same_name(&show.title, n))
                    || is_side_entry_of(&show.title, title, pick).await
                {
                    // Past the entry's count the number is not its own.
                    let past_the_end = pick
                        .episodes
                        .is_some_and(|count| count > 0 && f.episodes().any(|n| n > count));
                    return past_the_end || !matching::names_only(title, pick, &names);
                }
            }
        }
        // It may be the match's own show, by a name AniList does not have.
        let same =
            |e: &AnimeEntry| e.id == pick.id || (e.id_mal.is_some() && e.id_mal == pick.id_mal);
        if parse::same_show(&show.title, title) || hits.iter().any(same) {
            return true;
        }
    }
    // `Anime/Specials/Show OVA/01.mkv`: a collection of shows, each in its
    // own folder.
    for inner in &folder.inside {
        if parse::same_show(&inner.title, title) {
            return false;
        }
        let hits = asked.hits(inner).await.unwrap_or_default();
        if hits.first().is_some_and(|e| e.id == pick.id) {
            return false;
        }
    }
    true
}
