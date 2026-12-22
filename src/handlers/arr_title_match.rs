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
use crate::services::{anibridge, anilist, identify, logger, media};

/// What the request asks for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Wanted {
    Series,
    Film { year: Option<i32> },
}

/// The entry a request with this title is about, `None` when none is
/// certain. An error is a search that failed.
pub(super) async fn find(title: &str, wanted: Wanted) -> Result<Option<AnimeEntry>, String> {
    let mut found = None;
    for entry in anilist::search_anime(title).await? {
        if !fits(&entry, title, wanted) || mapped(&entry, wanted).await {
            continue;
        }
        // Two of one name, and nothing says which.
        if found.replace(entry).is_some() {
            return Ok(None);
        }
    }
    Ok(found)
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
            Wanted::Series => !single && (not_tv || media::is_tv_format(&entry.format)),
            Wanted::Film { year } => {
                single
                    && not_tv
                    && year
                        .zip(entry.season_year)
                        .is_some_and(|(asked, theirs)| asked.abs_diff(theirs) <= 1)
            }
        }
}

/// Whether the mappings know the entry under an id of the request's kind.
/// It is not the request's then, which they lack: the live-action One Piece
/// has the anime's title and an id of its own.
async fn mapped(entry: &AnimeEntry, wanted: Wanted) -> bool {
    // MAL answers while AniList is down, and the mappings keep an entry
    // both have under its AniList id.
    let id = match entry.id_mal {
        Some(mal) if entry.id <= 0 => anibridge::lookup_anilist_by_mal(mal).await,
        _ => None,
    }
    .unwrap_or(entry.id);
    match wanted {
        Wanted::Series => anibridge::resolve_tvdb(id, entry.id_mal).await.is_some(),
        Wanted::Film { .. } => anibridge::resolve_tmdb_movie_id(id, entry.id_mal).await != 0,
    }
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
                Wanted::Series,
                ("Dragon, Ie wo Kau.", "Dragon Goes House-Hunting"),
                "TV",
                12,
                Some(2021),
            ),
            (
                "The Boys",
                Wanted::Series,
                ("BOYS BE ...", ""),
                "TV",
                13,
                Some(2000),
            ),
            (
                "Invincible",
                Wanted::Series,
                ("Shi Fang Wu Sheng", "The Invincible"),
                "ONA",
                16,
                Some(2023),
            ),
            // The same name, and a film.
            (
                "The Bear",
                Wanted::Series,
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
        for (id, mal, wanted) in [(21, 21, Wanted::Series), (43, 43, film)] {
            assert!(mapped(&hit(id, mal), wanted).await);
            // MAL's, while AniList is down.
            assert!(mapped(&hit(-mal, mal), wanted).await);
        }
        assert!(!mapped(&hit(22, 22), Wanted::Series).await);
        assert!(!mapped(&hit(-22, 22), film).await);
        anibridge::clear_cache_for_tests().await;
    }

    #[test]
    fn an_entry_of_the_requests_title_and_kind_is_it() {
        let show = |format, episodes| entry(("Fan Show", "The Fan Show!"), format, episodes, None);
        for title in ["Fan Show", "The Fan Show", "the fan-show"] {
            assert!(fits(&show("TV", None), title, Wanted::Series), "{title}");
        }
        for title in ["", "!", "Fan Show 2", "Show"] {
            assert!(!fits(&show("TV", None), title, Wanted::Series), "{title}");
        }
        assert!(fits(&show("ONA", Some(16)), "Fan Show", Wanted::Series));
        for (format, episodes) in [("MUSIC", 1), ("MUSIC", 3), ("OVA", 1), ("", 12)] {
            let hit = show(format, Some(episodes));
            assert!(!fits(&hit, "Fan Show", Wanted::Series), "{format}");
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
