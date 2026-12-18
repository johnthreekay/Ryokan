//! The library's entry points in the app shell: the top bar's search
//! dropdown (`GET /shell/search`) and the Add New page
//! (`GET /library/add`), which the dropdown's "Search for ..." row opens
//! with the query already filled in. Sonarr's header search works the
//! same way: series you have first, then a way to add one you don't.

use askama::Template;
use axum::extract::{Query, State};
use axum::response::Html;
use serde::Deserialize;

use crate::AppState;
use crate::models::{config, series};

use super::reconcile::populate_series_cover_urls;

/// Rows the dropdown lists under "In library". It is a way to jump
/// to one series, not a second library page: the box's own Enter still
/// opens the library filtered by the same text, with every match.
const MAX_MATCHES: usize = 8;

/// Whether `needle` (already trimmed and lowercased) is in one of the
/// series' titles: the three languages, and the stored `title`, which
/// is all a row has when its provider gave one title and no language
/// for it (the dropdown and the card both fall back to it for display,
/// so a series shown under that name has to be findable by it). The
/// library page's `?search=` and the dropdown share this, so the two
/// never disagree about what matches.
pub(crate) fn title_matches(s: &series::Series, needle: &str) -> bool {
    s.title_english.to_lowercase().contains(needle)
        || s.title_romaji.to_lowercase().contains(needle)
        || s.title_native.to_lowercase().contains(needle)
        || s.title.to_lowercase().contains(needle)
}

/// How well a series that matches does: 0 when one of its titles is
/// the text, 1 when one starts with it, 2 when it is only somewhere
/// inside. `sort_by_key` is stable, so equals keep their order.
fn match_rank(s: &series::Series, needle: &str) -> u8 {
    let titles = [&s.title_english, &s.title_romaji, &s.title_native, &s.title];
    let lowered: Vec<String> = titles.iter().map(|t| t.to_lowercase()).collect();
    if lowered.iter().any(|t| t == needle) {
        0
    } else if lowered.iter().any(|t| t.starts_with(needle)) {
        1
    } else {
        2
    }
}

#[derive(Debug, Deserialize)]
pub struct ShellSearchQuery {
    /// The search box's text. Named after the box (`name="search"`),
    /// which is also the library page's parameter, so the same form
    /// works as a plain GET with scripts off.
    #[serde(default)]
    pub search: String,
}

/// One "Existing series" row. The page picks a title language in the
/// browser (`html[data-title-language]`), so every language's line is
/// rendered and CSS shows one: `english` / `romaji` / `native` are the
/// first line with the library card's fallbacks, and `alt_*` the second
/// line shown beside it, which is another of the series' titles or
/// empty when there is none that differs.
#[derive(Debug, PartialEq)]
struct SearchMatch {
    id: i64,
    cover_url: String,
    english: String,
    romaji: String,
    native: String,
    alt_english: String,
    alt_romaji: String,
    alt_native: String,
}

impl SearchMatch {
    fn from_series(s: series::Series) -> Self {
        let first = |order: [&str; 4]| -> String {
            order
                .iter()
                .find(|t| !t.is_empty())
                .copied()
                .unwrap_or_default()
                .to_string()
        };
        let english = first([&s.title_english, &s.title_romaji, &s.title_native, &s.title]);
        let romaji = first([&s.title_romaji, &s.title_english, &s.title_native, &s.title]);
        let native = first([&s.title_native, &s.title_romaji, &s.title_english, &s.title]);
        // The second line: a title the first line is not already showing.
        let other = |shown: &str, candidates: [&str; 2]| -> String {
            candidates
                .iter()
                .find(|t| !t.is_empty() && **t != shown)
                .copied()
                .unwrap_or_default()
                .to_string()
        };
        let alt_english = other(&english, [&s.title_romaji, &s.title_native]);
        let alt_romaji = other(&romaji, [&s.title_english, &s.title_native]);
        let alt_native = other(&native, [&s.title_romaji, &s.title_english]);
        Self {
            id: s.id,
            cover_url: s.cover_url,
            english,
            romaji,
            native,
            alt_english,
            alt_romaji,
            alt_native,
        }
    }
}

#[derive(Template)]
#[template(path = "partials/shell/search_results.html")]
struct SearchResultsPartial {
    query: String,
    matches: Vec<SearchMatch>,
}

/// `GET /shell/search?search=<text>`: the dropdown under the top bar's
/// search box. Blank text answers with an empty body, which the page
/// shows as no dropdown at all. Anything else lists the library's
/// matches and always ends with the row that opens Add New for the
/// same text.
pub async fn search(
    State(state): State<AppState>,
    Query(q): Query<ShellSearchQuery>,
) -> Html<String> {
    let query = q.search.trim().to_string();
    if query.is_empty() {
        return Html(String::new());
    }
    let needle = query.to_lowercase();
    let mut library = series::get_all(&state.db).await.unwrap_or_default();
    library.retain(|s| title_matches(s, &needle));
    // Best match first, then the library's own order (newest added):
    // with more matches than rows, a title that is the text, or starts
    // with it, must not be the one cut off behind eight newer series
    // that merely contain it.
    library.sort_by_key(|s| match_rank(s, &needle));
    library.truncate(MAX_MATCHES);
    populate_series_cover_urls(
        &state.db,
        &mut library,
        |item| item.id,
        |item, url| item.cover_url = url,
    )
    .await;
    let partial = SearchResultsPartial {
        query,
        matches: library.into_iter().map(SearchMatch::from_series).collect(),
    };
    Html(partial.render().unwrap_or_default())
}

#[derive(Debug, Deserialize)]
pub struct AddPageQuery {
    /// Text to search for as the page opens (`/library/add?q=toaru`).
    #[serde(default)]
    pub q: String,
    /// `mal` when the search is to ask MyAnimeList; anything else is
    /// AniList. The page keeps both in its address as the box and the
    /// source buttons change (add_series.js), so a refresh, Back or a
    /// shared link shows the same results.
    #[serde(default)]
    pub source: String,
}

#[derive(Template)]
#[template(path = "add.html")]
struct AddTemplate {
    page: String,
    title_language: String,
    query: String,
    /// The source buttons are drawn for MyAnimeList (`?source=mal`).
    source_mal: bool,
    /// The monitor dialog's rows (`monitor_picker_choices`).
    monitor_choices: Vec<crate::models::monitoring::MonitorChoice>,
}

/// `GET /library/add`: the Add New page, a sub-page of Library. It is
/// the Add Series dialog's search as a page of its own, so a search has
/// a URL: a refresh repeats it and Back leaves it.
pub async fn add_page(
    State(state): State<AppState>,
    Query(q): Query<AddPageQuery>,
) -> Html<String> {
    let title_language = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.title_language)
        .unwrap_or_else(|| "english".to_string());
    let template = AddTemplate {
        // Its own `page` value: base.html lists it under Library and
        // marks the entry active from this.
        page: "library_add".to_string(),
        title_language,
        query: q.q.trim().to_string(),
        source_mal: q.source.trim().eq_ignore_ascii_case("mal"),
        monitor_choices: super::monitor_picker_choices(&state.db).await,
    };
    Html(template.render().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    async fn set_titles(db: &sqlx::SqlitePool, id: i64, english: &str, romaji: &str, native: &str) {
        sqlx::query(
            "UPDATE series SET title_english = ?, title_romaji = ?, title_native = ? WHERE id = ?",
        )
        .bind(english)
        .bind(romaji)
        .bind(native)
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    }

    async fn dropdown(state: &AppState, text: &str) -> String {
        search(
            State(state.clone()),
            Query(ShellSearchQuery {
                search: text.to_string(),
            }),
        )
        .await
        .0
    }

    #[tokio::test]
    async fn blank_text_answers_with_nothing_to_show() {
        let db = in_memory_pool().await;
        seed_series(&db, 1, "Show").await;
        let state = build_test_app_state(db, None);
        assert_eq!(dropdown(&state, "").await, "");
        assert_eq!(dropdown(&state, "   ").await, "");
    }

    #[tokio::test]
    async fn lists_library_matches_by_any_title_then_the_add_row() {
        let db = in_memory_pool().await;
        let railgun = seed_series(&db, 1, "Railgun").await;
        set_titles(
            &db,
            railgun,
            "A Certain Scientific Railgun",
            "Toaru Kagaku no Railgun",
            "",
        )
        .await;
        let other = seed_series(&db, 2, "Frieren").await;
        set_titles(&db, other, "Frieren", "Sousou no Frieren", "").await;
        let state = build_test_app_state(db, None);

        // Found by the romaji title; the row links by library id.
        let body = dropdown(&state, "  TOARU ").await;
        assert!(body.contains("In library"), "{body}");
        assert!(
            body.contains(&format!("href=\"/series/{railgun}\"")),
            "{body}"
        );
        assert!(body.contains("A Certain Scientific Railgun"), "{body}");
        assert!(
            !body.contains(&format!("href=\"/series/{other}\"")),
            "{body}"
        );
        // The trimmed text, as typed, goes on to the Add New page.
        assert!(body.contains("href=\"/library/add?q=TOARU\""), "{body}");
        assert!(body.contains("Search for TOARU"), "{body}");
    }

    #[tokio::test]
    async fn a_series_with_only_its_stored_title_is_found_by_it() {
        // No title in any of the three languages: the row is listed
        // under its stored title and has to be found by it.
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Lone Title").await;
        set_titles(&db, id, "", "", "").await;
        let state = build_test_app_state(db, None);
        let body = dropdown(&state, "lone").await;
        assert!(body.contains(&format!("href=\"/series/{id}\"")), "{body}");
        assert!(body.contains("Lone Title"), "{body}");
    }

    #[tokio::test]
    async fn no_library_match_still_offers_to_add() {
        let db = in_memory_pool().await;
        seed_series(&db, 1, "Show").await;
        let state = build_test_app_state(db, None);
        let body = dropdown(&state, "zz & <b>").await;
        assert!(!body.contains("In library"), "{body}");
        assert!(body.contains("Add new series"), "{body}");
        // Escaped in the text and encoded in the link.
        assert!(body.contains("Search for zz &#38; &#60;b&#62;"), "{body}");
        assert!(
            body.contains("href=\"/library/add?q=zz%20%26%20%3Cb%3E\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn caps_the_list_at_the_row_limit() {
        let db = in_memory_pool().await;
        for i in 0..(MAX_MATCHES as i64 + 3) {
            seed_series(&db, 100 + i, &format!("Same Name {i}")).await;
        }
        let state = build_test_app_state(db, None);
        let body = dropdown(&state, "same name").await;
        assert_eq!(body.matches("class=\"tsr-item\"").count(), MAX_MATCHES);
    }

    #[tokio::test]
    async fn an_exact_or_leading_match_is_not_cut_off_by_newer_series() {
        let db = in_memory_pool().await;
        // Seeded first, so it is the oldest and last in library order.
        let exact = seed_series(&db, 1, "Monster").await;
        let leading = seed_series(&db, 2, "Monster Musume").await;
        for i in 0..(MAX_MATCHES as i64 + 2) {
            seed_series(&db, 100 + i, &format!("Little Monster Friends {i}")).await;
        }
        let state = build_test_app_state(db, None);
        let body = dropdown(&state, "monster").await;
        let at = |id: i64| {
            body.find(&format!("href=\"/series/{id}\""))
                .unwrap_or(usize::MAX)
        };
        assert!(
            at(exact) < at(leading),
            "the exact title comes first: {body}"
        );
        assert!(
            at(leading) != usize::MAX,
            "the leading match is listed: {body}"
        );
        assert_eq!(body.matches("class=\"tsr-item\"").count(), MAX_MATCHES);
    }

    #[tokio::test]
    async fn second_line_is_a_title_the_first_line_is_not_showing() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7, "Stored").await;
        // One row, re-titled for each case and read back as a `Series`.
        let series = async |english: &str, romaji: &str, native: &str| {
            set_titles(&db, id, english, romaji, native).await;
            series::get_by_id(&db, id).await.unwrap().unwrap()
        };
        let m =
            SearchMatch::from_series(series("A Certain Dark Item", "Toaru Anbu no Item", "").await);
        assert_eq!(m.english, "A Certain Dark Item");
        assert_eq!(m.alt_english, "Toaru Anbu no Item");
        assert_eq!(m.romaji, "Toaru Anbu no Item");
        assert_eq!(m.alt_romaji, "A Certain Dark Item");
        // No native title: that view falls back to romaji, and its
        // second line is the English one, never the same text twice.
        assert_eq!(m.native, "Toaru Anbu no Item");
        assert_eq!(m.alt_native, "A Certain Dark Item");

        // Identical titles leave the second line empty.
        let same = SearchMatch::from_series(series("K-On!", "K-On!", "").await);
        assert_eq!(same.alt_english, "");
        assert_eq!(same.alt_romaji, "");

        // Nothing but the stored title.
        let bare = SearchMatch::from_series(series("", "", "").await);
        assert_eq!(bare.english, "Stored");
        assert_eq!(bare.alt_english, "");
    }

    #[tokio::test]
    async fn add_page_fills_in_the_query_and_marks_its_sidebar_entry() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let body = add_page(
            State(state),
            Query(AddPageQuery {
                q: "  toaru \"x\" ".to_string(),
                source: String::new(),
            }),
        )
        .await
        .0;
        assert!(body.contains("value=\"toaru &#34;x&#34;\""), "{body}");
        // With no source in the address the page is drawn for AniList.
        assert!(
            body.contains("data-source=\"al\" aria-pressed=\"true\"")
                && body.contains("data-source=\"mal\" aria-pressed=\"false\""),
            "{body}"
        );
        // The search input writes the page's address as it searches.
        assert!(
            body.contains("hx-on::config:request=\"beforeAddSearch(event)\""),
            "{body}"
        );
        assert!(
            body.contains(
                "href=\"/library/add\" class=\"side-link side-sub active\" aria-current=\"page\""
            ),
            "{body}"
        );
        assert!(
            body.contains("href=\"/\" class=\"side-link active-parent\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn add_page_is_drawn_for_the_source_in_its_address() {
        // `?source=mal` is what the page writes while MyAnimeList is
        // the source, so a refresh has to come back drawn that way and
        // not flash AniList until the script has run.
        for (source, mal) in [
            ("mal", true),
            (" MAL ", true),
            ("al", false),
            ("nope", false),
        ] {
            let db = in_memory_pool().await;
            let state = build_test_app_state(db, None);
            let body = add_page(
                State(state),
                Query(AddPageQuery {
                    q: String::new(),
                    source: source.to_string(),
                }),
            )
            .await
            .0;
            let (al, other) = if mal {
                ("false", "true")
            } else {
                ("true", "false")
            };
            assert!(
                body.contains(&format!("data-source=\"al\" aria-pressed=\"{al}\""))
                    && body.contains(&format!("data-source=\"mal\" aria-pressed=\"{other}\"")),
                "{source:?}: {body}"
            );
            let filled = if mal {
                "btn-primary\" data-source=\"mal\""
            } else {
                "btn-primary\" data-source=\"al\""
            };
            assert!(body.contains(filled), "{source:?}: {body}");
        }
    }
}
