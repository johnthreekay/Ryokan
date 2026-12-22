//! Which AniList entry a request through the shims is about when the
//! mappings lack its id: the one with its title.
//!
//! Seerr sends every request to its Sonarr and its Radarr, anime or not,
//! and AniList's search finds something for nearly any words (`House of the
//! Dragon` finds Dragon Goes House-Hunting). What is added is monitored and
//! searched at once, so a wrong entry downloads a show nobody asked for,
//! while a refused request can be added by hand. An entry is taken only
//! when it has exactly the request's title and nothing speaks against it.

use axum::http::StatusCode;
use sqlx::SqlitePool;

use crate::models::log::LogCategory;
use crate::services::anilist::AnimeEntry;
use crate::services::{anibridge, anilist, datetime, identify, logger, media};

/// What the request asks for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Wanted {
    /// The request's TVDB id, which the mappings lack.
    Series {
        tvdb_id: i64,
    },
    Film {
        year: Option<i32>,
    },
}

/// What a request's title says it is about.
#[derive(Debug)]
pub(super) enum Found {
    /// The entry with this id.
    Entry(i64),
    /// Nothing certain, and why ([`refuse`]).
    Nothing(String),
}

/// The entry a request with this title is about. An error is a search that
/// failed.
pub(super) async fn find(title: &str, wanted: Wanted) -> Result<Found, String> {
    let mut unmapped = Vec::new();
    let mut renumbered = Vec::new();
    let mut another = None;
    for entry in anilist::search_anime(title).await? {
        if !fits(&entry, title, wanted) {
            continue;
        }
        match mapped(&entry, wanted).await {
            None => unmapped.push(entry.id),
            Some(theirs) if is_second_record(&entry, theirs, wanted).await => {
                renumbered.push(entry.id);
            }
            Some(theirs) => another = Some((entry.id, theirs)),
        }
    }
    let (kind, alike, site) = match wanted {
        Wanted::Series { .. } => ("series", "title", "TVDB"),
        Wanted::Film { .. } => ("film", "title and year", "TMDB"),
    };
    Ok(match (&unmapped[..], &renumbered[..], another) {
        ([id], ..) | ([], [id], None) => Found::Entry(*id),
        ([], [], None) => Found::Nothing(format!("no AniList {kind} has exactly its {alike}")),
        ([], [], Some((id, theirs))) => Found::Nothing(format!(
            "they list the AniList {kind} of its {alike} ({id}) under {site} {theirs}"
        )),
        // Two of one name, and nothing says which.
        _ => Found::Nothing(format!("more than one AniList {kind} has its {alike}")),
    })
}

/// Whether the entry has the request's title and is what it asks for: a
/// film for a film, of the same year give or take one (a release abroad),
/// and numbered episodes for a series.
fn fits(entry: &AnimeEntry, title: &str, wanted: Wanted) -> bool {
    let name = identify::clean_title(title);
    let named = [
        &entry.title_english,
        &entry.title_romaji,
        &entry.title_native,
    ]
    .iter()
    .any(|theirs| identify::clean_title(theirs) == name);
    let single = media::EntryShape::of(&entry.format, entry.episodes).is_single();
    // Not a music video, a trailer or an ad.
    let not_tv = matches!(
        entry.format.trim().to_ascii_uppercase().as_str(),
        "MOVIE" | "OVA" | "ONA" | "SPECIAL" | "TV_SPECIAL"
    );
    !name.is_empty()
        && named
        && match wanted {
            Wanted::Series { .. } => !single && (not_tv || media::is_tv_format(&entry.format)),
            Wanted::Film { year } => {
                single
                    && not_tv
                    && year
                        .zip(entry.season_year)
                        .is_some_and(|(asked, theirs)| asked.abs_diff(theirs) <= 1)
            }
        }
}

/// The id of the request's kind the mappings know the entry under. The
/// request has another, so it is for something else ([`is_second_record`]
/// aside): the live-action One Piece has the anime's title and an id of
/// its own.
async fn mapped(entry: &AnimeEntry, wanted: Wanted) -> Option<i64> {
    // MAL answers while AniList is down, and the mappings keep an entry
    // both have under its AniList id.
    let id = match entry.id_mal {
        Some(mal) if entry.id <= 0 => anibridge::lookup_anilist_by_mal(mal).await,
        _ => None,
    }
    .unwrap_or(entry.id);
    match wanted {
        Wanted::Series { .. } => anibridge::resolve_tvdb(id, entry.id_mal)
            .await
            .map(|(show, _)| show),
        Wanted::Film { .. } => {
            Some(anibridge::resolve_tmdb_movie_id(id, entry.id_mal).await).filter(|film| *film != 0)
        }
    }
}

/// Whether the request's id is TheTVDB's second record of the show the
/// mappings know as `theirs`. A new anime can have two there until one is
/// deleted, which may be the one the mappings took.
///
/// The request has nothing that ties the two together, so both have to be
/// new: the entry by its year, and the request's record by its number,
/// since TheTVDB counts up. A remake's anime is older than that, and an
/// earlier drama of the same manga has a lower number. One made after the
/// anime is refused before this: Seerr calls a show an anime only when TMDB
/// does.
async fn is_second_record(entry: &AnimeEntry, theirs: i64, wanted: Wanted) -> bool {
    let Wanted::Series { tvdb_id } = wanted else {
        return false;
    };
    let last_year = datetime::today().year() - 1;
    tvdb_id > theirs
        && entry.season_year.is_some_and(|year| year >= last_year)
        && anibridge::lookup_by_tvdb(tvdb_id, None).await.is_empty()
}

/// Refuse a request, so that Seerr marks it failed. Seerr shows no reason,
/// so the log has it.
pub(super) async fn refuse(
    db: &SqlitePool,
    title: &str,
    id: &str,
    why: &str,
) -> (StatusCode, String) {
    logger::warn(
        db,
        LogCategory::Library,
        &format!("Seerr add: nothing added for {title}. It is not an anime Ryokan knows."),
        &format!("{id}. The anime mappings don't have it, and {why}. If it is an anime, add it from Add New."),
    )
    .await;
    (
        StatusCode::NOT_FOUND,
        format!(
            "{title} is not an anime Ryokan knows, so nothing was added. If it is one, add it from Add New in Ryokan."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIES: Wanted = Wanted::Series { tvdb_id: 1 };

    /// An entry as AniList's search answers it.
    fn entry(
        (romaji, english): (&str, &str),
        format: &str,
        episodes: Option<i32>,
        season_year: Option<i32>,
    ) -> AnimeEntry {
        AnimeEntry {
            id: 1,
            id_mal: None,
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: format.to_string(),
            status: "FINISHED".to_string(),
            status_display: String::new(),
            episodes,
            season_year,
            source: "anilist".to_string(),
            average_score: None,
        }
    }

    /// AniList's answers to requests for popular shows and films
    /// (December 2026), each its first hit.
    #[test]
    fn a_hit_that_only_shares_words_is_not_the_request() {
        let film = |year| Wanted::Film { year: Some(year) };
        for (asked, wanted, hit, format, episodes, year) in [
            (
                "House of the Dragon",
                SERIES,
                ("Dragon, Ie wo Kau.", "Dragon Goes House-Hunting"),
                "TV",
                12,
                Some(2021),
            ),
            (
                "The Boys",
                SERIES,
                ("BOYS BE ...", ""),
                "TV",
                13,
                Some(2000),
            ),
            (
                "Invincible",
                SERIES,
                ("Shi Fang Wu Sheng", "The Invincible"),
                "ONA",
                16,
                Some(2023),
            ),
            // The same name, and a film.
            (
                "The Bear",
                SERIES,
                ("Mori no Kuma-san", "The Bear"),
                "MOVIE",
                1,
                None,
            ),
            (
                "Wicked",
                film(2024),
                ("Youjuu Toshi", "Wicked City"),
                "MOVIE",
                1,
                Some(1987),
            ),
            (
                "Interstellar",
                film(2014),
                ("Xingji Yi You", "Interstellar Wanderer"),
                "ONA",
                12,
                Some(2022),
            ),
            // The same name, from 2005.
            ("Flow", film(2024), ("Flow", "Flow"), "MOVIE", 1, None),
        ] {
            let hit = entry(hit, format, Some(episodes), year);
            assert!(!fits(&hit, asked, wanted), "{asked}");
        }
    }

    #[tokio::test]
    async fn an_entry_the_mappings_have_is_known_by_either_id() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_mappings_for_tests(
            r#"{
                "anilist:21": {"mal:21": {"1-1180": "1-1180"}, "tvdb_show:81797:s1": {"1-8": "1-8"}},
                "anilist:43": {"mal:43": {"1": "1"}, "tmdb_movie:9323": {"1": "1"}}
            }"#,
        )
        .await;
        let hit = |id, mal| AnimeEntry {
            id,
            id_mal: Some(mal),
            ..entry(("", ""), "", None, None)
        };
        let film = Wanted::Film { year: None };
        for (id, mal, wanted, theirs) in [(21, 21, SERIES, 81797), (43, 43, film, 9323)] {
            assert_eq!(mapped(&hit(id, mal), wanted).await, Some(theirs));
            // MAL's, while AniList is down.
            assert_eq!(mapped(&hit(-mal, mal), wanted).await, Some(theirs));
        }
        assert_eq!(mapped(&hit(22, 22), SERIES).await, None);
        assert_eq!(mapped(&hit(-22, 22), film).await, None);
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_second_record_is_a_new_one_of_a_new_entry() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_mappings_for_tests(
            r#"{
                "anilist:196187": {"tvdb_show:465973:s1": {"1-12": "1-12"}},
                "anilist:1": {"tvdb_show:480000:s1": {"1-12": "1-12"}}
            }"#,
        )
        .await;
        let this_year = datetime::today().year();
        let hit = |year| entry(("", ""), "TV", Some(12), year);
        let theirs = 465973;
        for (tvdb_id, year, second) in [
            (483430, Some(this_year), true),
            (483430, Some(this_year - 1), true),
            (483430, Some(this_year + 1), true),
            // A remake, whose anime is older.
            (483430, Some(this_year - 2), false),
            (483430, None, false),
            // An earlier drama of the name.
            (386048, Some(this_year), false),
            // The mappings' own, for a season they lack.
            (465973, Some(this_year), false),
            // Another show of the mappings.
            (480000, Some(this_year), false),
        ] {
            let wanted = Wanted::Series { tvdb_id };
            assert_eq!(
                is_second_record(&hit(year), theirs, wanted).await,
                second,
                "{tvdb_id} {year:?}"
            );
        }
        let film = Wanted::Film {
            year: Some(this_year),
        };
        assert!(!is_second_record(&hit(Some(this_year)), theirs, film).await);
        anibridge::clear_cache_for_tests().await;
    }

    #[test]
    fn an_entry_of_the_requests_title_and_kind_is_it() {
        let show = |format, episodes| entry(("Fan Show", "The Fan Show!"), format, episodes, None);
        for title in ["Fan Show", "The Fan Show", "the fan-show"] {
            assert!(fits(&show("TV", None), title, SERIES), "{title}");
        }
        for title in ["", "!", "Fan Show 2", "Show"] {
            assert!(!fits(&show("TV", None), title, SERIES), "{title}");
        }
        assert!(fits(&show("ONA", Some(16)), "Fan Show", SERIES));
        for (format, episodes) in [("MUSIC", 1), ("MUSIC", 3), ("OVA", 1), ("", 12)] {
            let hit = show(format, Some(episodes));
            assert!(!fits(&hit, "Fan Show", SERIES), "{format}");
        }

        let film = |format, year| entry(("Fan Film", ""), format, Some(1), year);
        let asked = |year| Wanted::Film { year };
        for year in [2023, 2024, 2025] {
            assert!(fits(
                &film("MOVIE", Some(year)),
                "Fan Film",
                asked(Some(2024))
            ));
        }
        assert!(fits(
            &film("SPECIAL", Some(2024)),
            "Fan Film",
            asked(Some(2024))
        ));
        for (hit, year) in [
            (film("MOVIE", Some(2022)), Some(2024)),
            // Either year unknown.
            (film("MOVIE", None), Some(2024)),
            (film("MOVIE", Some(2024)), None),
            (film("MOVIE", Some(2024)), Some(0)),
            (film("TV", Some(2024)), Some(2024)),
            (film("MUSIC", Some(2024)), Some(2024)),
        ] {
            assert!(!fits(&hit, "Fan Film", asked(year)), "{hit:?} {year:?}");
        }
    }
}
