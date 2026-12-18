//! HTML page handlers for the library section.
//!
//! Split out of `handlers::library::mod`: `index` (home library list),
//! `needs_review_page` (cross-library needs-review feed), and
//! `series_detail` (the per-series page) plus their shared builders.
//! `build_episodes` is in here because it's called by both `series_detail`
//! and the `series_episodes_json` polling endpoint in the `episodes`
//! submodule.

use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse},
};
use sqlx::SqlitePool;

use crate::AppState;
use crate::models::local_metadata::relation_identity_key;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, local_metadata, monitoring, series};
use crate::services::own_season::SeriesFiles;
use crate::services::{
    anilist, artwork, jikan, kitsu, logger, media, monitoring as monitoring_service, own_season,
};

use super::reconcile::{populate_series_cover_urls, resolve_series_context_with};
use super::{Episode, ErrorTemplate, IndexTemplate, RelationCard, RelationGroup, SeriesTemplate};

#[derive(Default, serde::Deserialize)]
pub struct LibraryIndexQuery {
    /// #62 — `?list=<name>` filter. When present + non-empty,
    /// the index handler keeps only series whose
    /// `series_custom_lists` rows match. Echoed back to the
    /// template so the dropdown's selected-option state persists
    /// across navigations.
    #[serde(default)]
    pub list: Option<String>,
    /// `?search=<text>` library search. Case-insensitive substring
    /// match against the series' titles (`shell::title_matches`: the
    /// three languages and the stored `title`); composes with `list`
    /// (set both → series must satisfy both predicates).
    #[serde(default)]
    pub search: Option<String>,
    /// #62 — `?sort=<key>` ordering. Currently supports
    /// `recent` (default; SQL `ORDER BY added_at DESC`) and `score`
    /// (user-score descending — only meaningful when an account is
    /// linked, so the dropdown is hidden otherwise; unrated series
    /// sink to the bottom). Anything unrecognized falls through to
    /// `recent`.
    #[serde(default)]
    pub sort: Option<String>,
    /// `?filter=<name>`: the Filter menu's status choices, Sonarr's
    /// basic set (`monitored`, `unmonitored`, `continuing`, `ended`,
    /// `missing`). Anything else is All. Composes with `list` and
    /// `search`.
    #[serde(default)]
    pub filter: Option<String>,
}

/// The library's address with these choices applied. Defaults are left
/// out, so the plain library is `/`.
fn library_href(sort: &str, list: &str, filter: &str, search: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (key, value, default) in [
        ("sort", sort, "recent"),
        ("list", list, ""),
        ("filter", filter, ""),
        ("search", search, ""),
    ] {
        if !value.is_empty() && value != default {
            parts.push(format!("{key}={}", urlencoding::encode(value)));
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/?{}", parts.join("&"))
    }
}

/// AniList's and MAL's words for a series that will air no more.
fn series_has_ended(status: &str) -> bool {
    matches!(status, "FINISHED" | "FINISHED_AIRING" | "CANCELLED")
}

pub async fn index(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<LibraryIndexQuery>,
) -> Html<String> {
    // Fetch the library list and config concurrently — they're independent
    // and each was previously serialized on the other. `get_all` is the
    // larger query of the two so this shaves the smaller query's RTT off
    // the critical path.
    let (library_res, cfg_res) =
        tokio::join!(series::get_all(&state.db), config::get_config(&state.db),);
    let mut library = library_res.unwrap_or_default();
    let cfg = cfg_res.ok().flatten();

    populate_series_cover_urls(
        &state.db,
        &mut library,
        |item| item.id,
        |item, url| item.cover_url = url,
    )
    .await;

    // #62 — pull the linked account's score_format so library
    // cards can render "You: X" badges per row. Empty string when
    // no account is linked, in which case Series::user_score_display
    // returns None and no badge renders.
    let score_format = crate::models::external_accounts::get_current(&state.db)
        .await
        .ok()
        .flatten()
        .map(|a| a.score_format)
        .unwrap_or_default();

    // #62 — populate the scope-chip row + apply the active
    // filter. Names+counts are alphabetized; empty result means no
    // memberships synced yet (template hides the list chips).
    let list_counts = crate::models::series_custom_lists::list_counts(&state.db)
        .await
        .unwrap_or_default();
    let custom_list_filter = q.list.unwrap_or_default();
    if !custom_list_filter.is_empty() {
        // In-memory filter against the just-loaded library. Cheaper
        // than a JOIN-based query when the library is already cached
        // — the per-series ids set is small enough that the
        // HashSet lookup on each row is sub-microsecond. A stale or
        // unknown `?list=foo` (e.g. user bookmarked the URL, then
        // synced away the last membership) yields an empty
        // matching_ids set and therefore an empty library — chosen
        // over silently dropping the filter so the dropdown's
        // still-selected value lines up with what the user sees,
        // making the staleness obvious instead of mysterious.
        let matching_ids: std::collections::HashSet<i64> =
            crate::models::series_custom_lists::series_ids_in_list(&state.db, &custom_list_filter)
                .await
                .unwrap_or_default()
                .into_iter()
                .collect();
        library.retain(|s| matching_ids.contains(&s.id));
    }

    // Library search. Case-insensitive substring match against the
    // three title fields. Composes with the list filter (set both →
    // series must satisfy both predicates).
    let search_query = q.search.unwrap_or_default();
    if !search_query.trim().is_empty() {
        let needle = search_query.trim().to_lowercase();
        library.retain(|s| super::shell::title_matches(s, &needle));
    }

    // The Filter menu's status choice. Four of the five read only the
    // series row, so they are applied here, before the folder scan
    // below: only the cards that will be shown pay for it. "Missing"
    // needs the card's own count and is applied after.
    let status_filter = match q.filter.as_deref().unwrap_or("") {
        v @ ("monitored" | "unmonitored" | "continuing" | "ended" | "missing") => v,
        _ => "",
    };
    library.retain(|s| match status_filter {
        "monitored" => s.monitor_mode != "none",
        "unmonitored" => s.monitor_mode == "none",
        "continuing" => !series_has_ended(&s.status),
        "ended" => series_has_ended(&s.status),
        _ => true,
    });

    // #62 — sort-by-user-score. SQL already returned series
    // ordered by added_at DESC ("recent"); this is an opt-in
    // re-sort applied AFTER filters so the displayed order matches
    // the displayed set. NULL / 0.0 / negative user_score values
    // (unrated, manually-added pre-PR-C, etc.) sort to the bottom
    // so they don't crowd out the rated ones the user is presumably
    // looking at.
    // Sort selector. SQL already returned series ordered by
    // added_at DESC ("recent"); anything else is an opt-in re-sort
    // applied AFTER filters so the displayed order matches the
    // displayed set. Score-based sorts gate on `!score_format.is_empty()`
    // (an external account is linked); title sorts and oldest-first
    // are universal. Unknown keys fall through to "recent".
    let sort_key = q.sort.as_deref().unwrap_or("recent");
    // The title a card shows (`pick_title` with the chosen language, as
    // the template calls it), case-insensitive: the Title sort's key and
    // every other sort's tiebreaker. It was the English title whatever
    // the cards showed, so with romaji titles "A to Z" read as shuffled.
    let sort_language = cfg
        .as_ref()
        .map(|c| c.title_language.clone())
        .unwrap_or_else(|| "english".to_string());
    let title_key = |s: &series::Series| -> String {
        let picked = crate::services::library_link::pick_title(
            &sort_language,
            &s.title_english,
            &s.title_romaji,
            &s.title_native,
        );
        if picked.is_empty() { &s.title } else { picked }.to_lowercase()
    };
    let sort_value = match sort_key {
        "score" if !score_format.is_empty() => {
            // partial_cmp with NaN-safe ordering: any non-positive
            // or missing score becomes -1.0 so it sinks. Tiebreaker
            // on title keeps the order deterministic across renders
            // for series at the same score.
            library.sort_by(|a, b| {
                let av = a.user_score.filter(|s| *s > 0.0).unwrap_or(-1.0);
                let bv = b.user_score.filter(|s| *s > 0.0).unwrap_or(-1.0);
                bv.partial_cmp(&av)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| title_key(a).cmp(&title_key(b)))
            });
            "score".to_string()
        }
        "score_asc" if !score_format.is_empty() => {
            // Inverse: low → high. Unrated entries still sink — a
            // missing score isn't a 0, conceptually it's "no
            // opinion," and surfacing those above the user's
            // explicit ratings on either end of the range is
            // confusing.
            library.sort_by(|a, b| {
                let av = a.user_score.filter(|s| *s > 0.0).unwrap_or(f64::INFINITY);
                let bv = b.user_score.filter(|s| *s > 0.0).unwrap_or(f64::INFINITY);
                av.partial_cmp(&bv)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| title_key(a).cmp(&title_key(b)))
            });
            "score_asc".to_string()
        }
        "title_asc" => {
            library.sort_by_key(title_key);
            "title_asc".to_string()
        }
        "title_desc" => {
            library.sort_by_key(|s| std::cmp::Reverse(title_key(s)));
            "title_desc".to_string()
        }
        "oldest" => {
            // Sort directly on `added_at` (ISO-8601 from SQLite's
            // CURRENT_TIMESTAMP, lexicographically chronological)
            // rather than reverse-of-SQL-default — the latter would
            // break silently if a future caller's needs reshaped
            // `series::get_all`'s ORDER BY clause.
            library.sort_by(|a, b| {
                a.added_at
                    .cmp(&b.added_at)
                    .then_with(|| title_key(a).cmp(&title_key(b)))
            });
            "oldest".to_string()
        }
        _ => "recent".to_string(),
    };

    // The canonical sort value as the key and direction the Sort menu
    // shows: which row is active, and which way it is ordered now.
    let (sort_key, sort_desc) = match sort_value.as_str() {
        "oldest" => ("recent", false),
        "title_asc" => ("title", false),
        "title_desc" => ("title", true),
        "score" => ("score", true),
        "score_asc" => ("score", false),
        _ => ("recent", true),
    };

    // Per-card completeness summaries ("do I have what's aired?").
    // Three sources, each one round-trip and proportional to the
    // library: a batched folder scan (single spawn_blocking hop), the
    // aired-count GROUP BY, and the active-tag-state slice. Computed
    // AFTER filter + sort so only rendered cards pay for it.
    let media_root = cfg
        .as_ref()
        .map(|c| c.media_root.clone())
        .unwrap_or_default();
    let folder_list: Vec<(i64, String)> = library
        .iter()
        .map(|s| (s.id, s.folder_name.clone()))
        .collect();
    let (disk_map, aired_map, tag_rows, monitored_map) = tokio::join!(
        media::scan_series_folders_batch(&media_root, folder_list),
        local_metadata::aired_episode_counts(&state.db),
        episode_tags::active_states_all_series(&state.db),
        monitoring::get_monitored_all_series(&state.db),
    );
    let totals: HashMap<i64, i64> = library
        .iter()
        .map(|s| (s.id, i64::from(s.episodes.unwrap_or(0))))
        .collect();
    let disk_map = own_season::read_batch(&state.db, disk_map, |id| {
        totals.get(&id).copied().unwrap_or(0)
    })
    .await;
    let aired_map = aired_map.unwrap_or_default();
    let mut monitored_map = monitored_map.unwrap_or_default();
    // An episode that has just aired has no row yet, and a card would not
    // count it as missing. As the Wanted page does.
    if monitoring_service::ensure_rows_for_aired(&state.db, &library, &aired_map).await > 0 {
        monitored_map = monitoring::get_monitored_all_series(&state.db)
            .await
            .unwrap_or(monitored_map);
    }
    let mut completed_by_series: HashMap<i64, std::collections::HashSet<i32>> = HashMap::new();
    let mut downloading_series: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for (sid, ep, tag_state) in tag_rows.unwrap_or_default() {
        if tag_state == "grabbed" {
            downloading_series.insert(sid);
        } else {
            completed_by_series.entry(sid).or_default().insert(ep);
        }
    }
    let mut cards: Vec<(series::Series, super::CardProgress)> = library
        .into_iter()
        .map(|s| {
            let total = i64::from(s.episodes.unwrap_or(0));
            // Downloaded = distinct episode numbers on disk or with a
            // completed grab tag — same union the series page's
            // `downloaded` flag uses, over the files that page shows
            // (`services::own_season`).
            let mut have: std::collections::HashSet<i32> = disk_map
                .get(&s.id)
                .map(SeriesFiles::shown_episodes)
                .unwrap_or_default();
            if let Some(eps) = completed_by_series.get(&s.id) {
                have.extend(eps);
            }
            // A number past the count is an extra (`S01E13` beside
            // twelve), and counted as one it made up for an episode that
            // is missing.
            if total > 0 {
                have.retain(|ep| i64::from(*ep) <= total);
            }
            let downloaded = have.len() as i64;
            // The Wanted page's bound too: one rule, in the model.
            let aired =
                local_metadata::aired_bound(&s.status, total, aired_map.get(&s.id).copied());
            let downloading = downloading_series.contains(&s.id);
            let pct = if aired > 0 {
                (downloaded * 100 / aired).clamp(0, 100)
            } else {
                0
            };
            // While downloading, guarantee a visible sliver even at
            // zero on-disk episodes — an invisible "in flight" state
            // defeats the point of the bar.
            let pct = if downloading { pct.max(6) } else { pct };
            // Aired episodes that are monitored and not here: what
            // the Wanted page lists for the series, and what Sonarr
            // means by "missing". An aired episode nobody asked for
            // (everything before the join point under the default
            // `future` mode) is absent, not missing: counting those
            // turned a series red, and listed it under Filter >
            // Missing, while Wanted had nothing to search for.
            // So is one whose file may be another season's: nothing looks
            // for it.
            let unclear = disk_map
                .get(&s.id)
                .map(SeriesFiles::unclear_episodes)
                .unwrap_or_default();
            let wanted_missing = if s.monitor_mode == "none" {
                0
            } else {
                monitored_map.get(&s.id).map_or(0, |eps| {
                    eps.iter()
                        .filter(|ep| **ep >= 1 && i64::from(**ep) <= aired && !have.contains(*ep))
                        .filter(|ep| !unclear.contains(*ep))
                        .count()
                })
            };
            // Sonarr's key: in flight beats everything, then missing
            // (red when a missing episode is monitored, orange when
            // none of them is), then complete (split by whether the
            // series is still airing).
            let ended = series_has_ended(&s.status);
            // A film's count is one: "1 episode", never "1 episodes".
            let episodes = if aired == 1 { "episode" } else { "episodes" };
            let (card_state, label) = if downloading && aired == 0 {
                // A grab ahead of the first air date: no count to give.
                ("downloading", "Downloading".to_string())
            } else if downloading {
                (
                    "downloading",
                    format!("Downloading: {downloaded} of {aired} aired {episodes} on disk"),
                )
            } else if wanted_missing > 0 {
                (
                    "missing",
                    format!(
                        "Missing episodes, monitored: {downloaded} of {aired} aired {episodes} downloaded"
                    ),
                )
            } else if downloaded < aired {
                (
                    "missing-unmonitored",
                    format!(
                        "Missing episodes, not monitored: {downloaded} of {aired} aired {episodes} downloaded"
                    ),
                )
            } else if aired == 0 {
                // Nothing to count against: not aired yet, or a series
                // whose episode count no provider has given. Before
                // the finished check, which would call the second kind
                // "all 0 episodes downloaded".
                (
                    "continuing",
                    if ended {
                        "No episode count known yet".to_string()
                    } else {
                        "Continuing: nothing has aired yet".to_string()
                    },
                )
            } else if ended {
                (
                    "ended",
                    if aired == 1 {
                        "Ended: 1 episode downloaded".to_string()
                    } else {
                        format!("Ended: all {aired} episodes downloaded")
                    },
                )
            } else {
                (
                    "continuing",
                    if aired == 1 {
                        "Continuing: 1 aired episode downloaded".to_string()
                    } else {
                        format!("Continuing: all {aired} aired episodes downloaded")
                    },
                )
            };
            let progress = super::CardProgress {
                state: card_state.to_string(),
                downloaded,
                aired,
                pct,
                missing: wanted_missing > 0,
                label,
            };
            (s, progress)
        })
        .collect();

    // "Missing episodes" goes by the count, not by the bar's color: a
    // series with one episode downloading and ten missing is purple
    // and still has missing episodes.
    if status_filter == "missing" {
        cards.retain(|(_, prog)| prog.missing);
    }

    // Sort menu. A key's row applies that key's default direction
    // (newest first, A to Z, highest score first); the active key's
    // row links to the other direction instead, and says which way
    // the grid is ordered now.
    let search_text = search_query.trim();
    let sort_row = |label: &str, key: &str, default: &str, flipped: &str, now: (&str, &str)| {
        let active = sort_key == key;
        let target = if active && sort_value == default {
            flipped
        } else {
            default
        };
        super::MenuLink {
            label: label.to_string(),
            href: library_href(target, &custom_list_filter, status_filter, search_text),
            active,
            hint: if !active {
                String::new()
            } else if sort_desc {
                now.0.to_string()
            } else {
                now.1.to_string()
            },
        }
    };
    let mut sort_links = vec![
        sort_row(
            "Recently added",
            "recent",
            "recent",
            "oldest",
            ("Newest first", "Oldest first"),
        ),
        sort_row(
            "Title",
            "title",
            "title_asc",
            "title_desc",
            ("Z to A", "A to Z"),
        ),
    ];
    if !score_format.is_empty() {
        sort_links.push(sort_row(
            "My score",
            "score",
            "score",
            "score_asc",
            ("Highest first", "Lowest first"),
        ));
    }

    // Filter menu: the status choices, then the synced lists.
    let filter_choices = [
        ("All", ""),
        ("Monitored only", "monitored"),
        ("Unmonitored only", "unmonitored"),
        ("Continuing only", "continuing"),
        ("Ended only", "ended"),
        ("Missing episodes", "missing"),
    ];
    let filter_links: Vec<super::MenuLink> = filter_choices
        .iter()
        .map(|(label, value)| super::MenuLink {
            label: (*label).to_string(),
            href: library_href(&sort_value, &custom_list_filter, value, search_text),
            active: status_filter == *value,
            hint: String::new(),
        })
        .collect();
    let filter_label = filter_choices
        .iter()
        .find(|(_, value)| !value.is_empty() && *value == status_filter)
        .map(|(label, _)| (*label).to_string())
        .unwrap_or_default();
    let mut list_links: Vec<super::MenuLink> = Vec::new();
    if !list_counts.is_empty() {
        list_links.push(super::MenuLink {
            label: "Any list".to_string(),
            href: library_href(&sort_value, "", status_filter, search_text),
            active: custom_list_filter.is_empty(),
            hint: String::new(),
        });
        for (name, count) in &list_counts {
            list_links.push(super::MenuLink {
                label: name.clone(),
                href: library_href(&sort_value, name, status_filter, search_text),
                active: *name == custom_list_filter,
                hint: count.to_string(),
            });
        }
    }
    let filtered =
        !status_filter.is_empty() || !custom_list_filter.is_empty() || !search_text.is_empty();

    let recycle_enabled = cfg
        .as_ref()
        .map(|c| !c.recycle_bin_path.trim().is_empty())
        .unwrap_or(false);
    let recycle_count = if recycle_enabled {
        crate::services::recycle::cached_entry_count(
            cfg.as_ref()
                .map(|c| c.recycle_bin_path.as_str())
                .unwrap_or(""),
        )
        .await
    } else {
        0
    };
    let template = IndexTemplate {
        page: "library".to_string(),
        cards,
        title_language: cfg
            .map(|c| c.title_language)
            .unwrap_or_else(|| "english".to_string()),
        card_score_format: if sort_key == "score" {
            score_format
        } else {
            String::new()
        },
        sort_links,
        filter_links,
        list_links,
        search_clear_href: library_href(&sort_value, &custom_list_filter, status_filter, ""),
        clear_href: library_href(&sort_value, "", "", ""),
        search_query: search_text.to_string(),
        custom_list_filter,
        filter_label,
        filtered,
        recycle_enabled,
        recycle_count,
        monitor_choices: super::monitor_picker_choices(&state.db).await,
        sort_value,
        status_filter: status_filter.to_string(),
    };
    Html(template.render().unwrap_or_default())
}

/// `/library/review` used to render its own page. It's now a System
/// tab (`/system?tab=review`) — redirect there so anything
/// bookmarked, linked, or cached still resolves.
///
/// Phase C / D of the hx-boost rollout: under `hx-boost` an `<a>`
/// click is fetched with `fetch`, which transparently follows 3xx
/// redirects — htmx never sees the redirect, only the final
/// destination's HTML. The pushState'd URL stays at the ORIGINAL
/// click target (`/library/review`) while the rendered content is
/// the destination (`/system?tab=review`), producing an awkward
/// URL/content mismatch in the address bar.
///
/// `htmx_aware_redirect_from_req` solves this: HTMX callers get
/// `200 OK` with `HX-Redirect: /system?tab=review`, which htmx
/// translates into a real `window.location` navigation that updates
/// both URL and content together. Plain (non-HTMX) callers — direct
/// browser nav, bookmarks, third-party links — fall through to the
/// `Redirect::permanent` path so search-engine cache invalidation
/// and deep-linking still work the way 308 promises.
pub async fn needs_review_page(
    req: axum::http::Request<axum::body::Body>,
) -> axum::response::Response {
    let is_htmx = req
        .headers()
        .get("HX-Request")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if is_htmx {
        crate::handlers::responses::htmx_aware_redirect(true, "/system?tab=review")
    } else {
        // Non-HTMX path keeps the 308 (vs the helper's 303) so
        // search engines and HTTP caches treat the redirect as
        // permanent — a 303 from `htmx_aware_redirect` would invite
        // re-fetching `/library/review` indefinitely.
        axum::response::Redirect::permanent("/system?tab=review").into_response()
    }
}

pub async fn series_detail(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Query(kind): Query<super::SeriesIdKind>,
) -> Html<String> {
    // One config read serves the whole page: the error and success
    // paths, the resolver's MAL switch, and the episode list's media
    // root and Kitsu switch.
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let force_mal_fallback = cfg.as_ref().map(|c| c.force_mal_fallback).unwrap_or(false);
    let title_language_fallback = || {
        cfg.as_ref()
            .map(|c| c.title_language.clone())
            .unwrap_or_else(|| "english".to_string())
    };
    // A bare id is a library id on this route, and nothing else: every
    // link the app writes to a series outside the library says
    // `?by=anilist`. The resolver would read an id no row has as an
    // AniList id, so the address of a series that was removed (another
    // tab's grid, a bookmark) opened whichever anime has that number.
    if !kind.by_anilist() && matches!(series::get_by_id(&state.db, request_id).await, Ok(None)) {
        let template = ErrorTemplate {
            page: "library".to_string(),
            title: "Series Not Found".to_string(),
            message: "This series is not in the library. It may have been removed.".to_string(),
            detail: String::new(),
            title_language: title_language_fallback(),
        };
        return Html(template.render().unwrap_or_default());
    }
    let resolve_res =
        resolve_series_context_with(&state.db, request_id, kind.by_anilist(), force_mal_fallback)
            .await;
    let recycle_enabled = cfg
        .as_ref()
        .map(|c| !c.recycle_bin_path.trim().is_empty())
        .unwrap_or(false);
    let (db_series, provider_id, mut detail, detail_from_series_cache) = match resolve_res {
        Ok(v) => v,
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::AniList,
                &format!("Failed to fetch detail for {}", request_id),
                &e,
            )
            .await;
            let (title, message, tech_detail) = if e.contains("403") {
                (
                    "Metadata Provider Unavailable".to_string(),
                    "The metadata API is temporarily unavailable. This usually resolves itself within a few hours. Try again later.".to_string(),
                    e,
                )
            } else if e.contains("not found") || e.contains("Not Found") {
                (
                    "Series Not Found".to_string(),
                    format!(
                        "Could not find a series with ID {}. It may have been removed from the metadata provider.",
                        request_id
                    ),
                    e,
                )
            } else {
                (
                    "Something Went Wrong".to_string(),
                    "An error occurred while loading this series. Please try again.".to_string(),
                    e,
                )
            };
            let template = ErrorTemplate {
                page: "library".to_string(),
                title,
                message,
                detail: tech_detail,
                title_language: title_language_fallback(),
            };
            return Html(template.render().unwrap_or_default());
        }
    };
    let is_tracked = db_series.is_some();
    let db_id = db_series.as_ref().map(|s| s.id);
    let folder_name = db_series
        .as_ref()
        .map(|s| s.folder_name.clone())
        .unwrap_or_default();

    // Ensure monitoring rows first — this writes to DB, and `build_episodes`
    // below reads the monitored set, so these cannot run concurrently
    // without a read-your-writes race. The small reads beside it touch
    // no monitor row; everything *after* this point is read-only and
    // fans out in parallel.
    let monitor_mode_manual_override = db_series
        .as_ref()
        .map(|s| s.monitor_mode_manual_override)
        .unwrap_or(false);
    // The detail is passed only when it is the series' cached row, which
    // is what `ensure` would read for the episode count otherwise.
    let ensure_fut = async {
        let tracked = db_series.as_ref()?;
        let cached_detail = detail_from_series_cache.then_some(&detail);
        Some(
            match monitoring_service::ensure_series_monitoring_rows_with_detail(
                &state.db,
                tracked,
                cached_detail,
            )
            .await
            {
                Ok(summary) => summary.mode.as_str().to_string(),
                Err(_) => tracked.monitor_mode.clone(),
            },
        )
    };

    // #62: whether this series came from the watch-list sync: an
    // account is linked, and the row's
    // synced_from_external_account_id points at it. It gates the
    // "pinned" note and the remove dialog's exclusion box, which only
    // mean something for a series the list holds. The "Sync from
    // AL/MAL" row itself is offered whenever an account is linked
    // (`monitor_choices` below): choosing it on a series the list does
    // not hold yet is how it starts following the list once it does.
    // Read in one statement with whether any series uses Future Seasons.
    let series_flags_fut = sqlx::query_as::<_, (Option<i64>, i64)>(
        "SELECT (SELECT synced_from_external_account_id FROM series WHERE id = ?), \
         EXISTS(SELECT 1 FROM series WHERE monitor_mode = 'future_seasons')",
    )
    .bind(db_id.unwrap_or(0))
    .fetch_one(&state.db);
    // #62 — read AL custom-list memberships for the badge row.
    // Empty when this series isn't on any user-defined list; the
    // template hides the row in that case. Sorted alphabetically by
    // the model layer so the badge order is stable across renders.
    let custom_lists_fut = async {
        match db_id {
            Some(id) => crate::models::series_custom_lists::list_for_series(&state.db, id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|m| m.list_name)
                .collect(),
            None => Vec::new(),
        }
    };
    let (ensured_mode, series_flags, linked_account, custom_list_memberships) = tokio::join!(
        ensure_fut,
        series_flags_fut,
        crate::models::external_accounts::get_current(&state.db),
        custom_lists_fut,
    );
    let monitor_mode = ensured_mode.unwrap_or_else(|| "future".to_string());
    let (synced_from, future_seasons_in_use) = series_flags
        .map(|(synced_from, in_use)| (synced_from, in_use != 0))
        .unwrap_or((None, false));
    let linked_account = linked_account.ok().flatten();
    let can_sync_from_external_account = matches!(
        (linked_account.as_ref(), synced_from),
        (Some(acct), Some(sf)) if acct.id == sf
    );
    let sync_provider_label = match linked_account.as_ref().map(|a| a.provider.as_str()) {
        Some(crate::models::external_accounts::PROVIDER_ANILIST) => "AniList".to_string(),
        Some(crate::models::external_accounts::PROVIDER_MAL) => "MyAnimeList".to_string(),
        _ => String::new(),
    };
    // The menu's rows, shared with the Add New and bulk dialogs.
    let monitor_choices = crate::models::monitoring::picker_choices(
        (!sync_provider_label.is_empty()).then_some(sync_provider_label.as_str()),
    );
    // With an account linked and no manual mode pinned, the series
    // follows the list (the sync writes the list's mode onto any
    // unpinned row it finds there), so the menu shows the sync row as
    // chosen. Otherwise the row matching the current monitor_mode is.
    // Computed here so the template doesn't need a multi-clause
    // condition per row.
    let monitor_mode_select_value = if linked_account.is_some() && !monitor_mode_manual_override {
        crate::models::monitoring::SYNC_CHOICE.to_string()
    } else {
        monitor_mode.clone()
    };

    // #62 — render the "You: X" badge string per the linked
    // account's score_format. Hidden when no account is linked, the
    // series has no user_score, or the score is the unrated
    // sentinel. Computed here so the template just renders the
    // already-formatted string.
    let user_score_display = match (db_series.as_ref(), linked_account.as_ref()) {
        (Some(row), Some(acct)) => {
            crate::services::user_score::format_user_score(row.user_score, &acct.score_format)
        }
        _ => None,
    };

    // Fan out the four remaining independent read paths. Each one was
    // previously awaited serially — on a cold cache that meant 4+
    // sequential DB round trips + the build_episodes fs-walk + the
    // relation-group artwork lookups all stacked end to end. Running
    // them concurrently collapses the total wait to ~max(...) instead
    // of sum(...). cfg is read at the top of the handler, before
    // resolve_series_context, so it's already in scope here.
    let relation_groups_fut = build_relation_groups(&state.db, db_id, &detail);

    let media_root = cfg
        .as_ref()
        .map(|c| c.media_root.clone())
        .unwrap_or_default();
    let force_kitsu_fallback = cfg
        .as_ref()
        .map(|c| c.force_kitsu_fallback)
        .unwrap_or(false);
    let episodes_fut = build_episodes(
        &state.db,
        &detail,
        db_id,
        &folder_name,
        &media_root,
        force_kitsu_fallback,
    );

    let cover_key = db_series.as_ref().map(|s| format!("series-{}-cover", s.id));
    let banner_key = db_series
        .as_ref()
        .map(|s| format!("series-{}-banner", s.id));
    let cover_url_src = detail.cover_url.clone();
    let banner_url_src = detail.banner_url.clone();
    let detail_id = detail.id;
    let detail_mal_id = detail.id_mal;
    let db_for_art = state.db.clone();
    let cover_fut = async move {
        if let Some(key) = cover_key {
            artwork::cached_or_source_url(&db_for_art, &key, &cover_url_src).await
        } else if detail_id != 0 {
            artwork::first_cached_url(
                &db_for_art,
                &[
                    artwork::provider_cover_key(detail_id, detail_mal_id),
                    format!("provider-{}-cover", detail_id),
                ],
                &cover_url_src,
            )
            .await
        } else {
            cover_url_src
        }
    };
    let db_for_banner = state.db.clone();
    let banner_fut = async move {
        if let Some(key) = banner_key {
            artwork::cached_or_source_url(&db_for_banner, &key, &banner_url_src).await
        } else if detail_id != 0 {
            artwork::first_cached_url(
                &db_for_banner,
                &[
                    artwork::provider_banner_key(detail_id, detail_mal_id),
                    format!("provider-{}-banner", detail_id),
                ],
                &banner_url_src,
            )
            .await
        } else {
            banner_url_src
        }
    };

    // #15b — last metadata refresh + the SQL-derived `is_fresh` flag,
    // folded into the existing concurrent fan-out so it doesn't add a
    // sequential round-trip on top. Cheap (indexed provider_id lookup,
    // WAL-cached) but the pattern of the surrounding handler is "every
    // independent read goes in the join!" so stick with that.
    //
    // Issue #106 — `is_stale` is computed by SQLite at fetch time like
    // `is_fresh`, but against `METADATA_STALE_WARNING_DAYS` rather than
    // the 12-hour refresh window. A row is past the refresh window
    // between any two sweeps, so keying the banner on `!is_fresh` put
    // it on nearly every page view; a week without a successful refresh
    // is the shape of a provider outage, which is what the banner is
    // for. Reuse the value that came back from the query rather than
    // re-deriving it from `cached_at` client-side.
    let db_for_refresh = state.db.clone();
    let refresh_fut = async move {
        crate::models::metadata_cache::freshness_by_provider_id(&db_for_refresh, provider_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    };

    let (relation_groups, episodes_out, cover_url, banner_url, refresh_meta) = tokio::join!(
        relation_groups_fut,
        episodes_fut,
        cover_fut,
        banner_fut,
        refresh_fut,
    );
    let (metadata_refreshed_at, metadata_is_stale) = refresh_meta;
    let (episodes, on_disk_count, downloaded_count, size_display, monitored_count) = episodes_out;
    // An entry outside the library has its own art cached by its page
    // views, not by every metadata refresh whose relation tree holds it.
    // Every view starts the task, cached or not: `cache_image` asks the
    // host only for a changed URL or once the image's unasked time is
    // over, and its confirmation keeps a viewed entry's art from aging out.
    if db_series.is_none()
        && detail_id != 0
        && !(detail.cover_url.trim().is_empty() && detail.banner_url.trim().is_empty())
    {
        artwork::cache_provider_images_on_view(
            &state.db,
            detail_id,
            detail_mal_id,
            detail.cover_url.clone(),
            detail.banner_url.clone(),
        );
    }
    detail.cover_url = cover_url;
    detail.banner_url = banner_url;

    let title_language = title_language_fallback();

    let ep_total = detail.effective_episode_count();
    // #15a — render AL and MAL links independently. AL link is hidden
    // for the Jikan-fallback sentinel case (detail.id < 0); MAL link is
    // hidden only when no MAL id is known.
    let anilist_url = if detail.id > 0 {
        format!("https://anilist.co/anime/{}", detail.id)
    } else {
        String::new()
    };
    let mal_url = detail
        .id_mal
        .filter(|id| *id > 0)
        .map(|id| format!("https://myanimelist.net/anime/{}", id))
        .unwrap_or_default();

    let all_monitored = ep_total > 0 && monitored_count >= ep_total;
    let allow_upgrades = db_series.as_ref().map(|s| s.allow_upgrades).unwrap_or(true);
    // default off (untracked series have no upgrade sweep
    // anyway, so the default is moot for the .unwrap_or() branch).
    let allow_pt_upgrades = db_series
        .as_ref()
        .map(|s| s.allow_pt_upgrades)
        .unwrap_or(false);
    let custom_query_tokens = db_series
        .as_ref()
        .map(|s| s.custom_query_tokens.clone())
        .unwrap_or_default();
    let restrict_to_uploader = db_series
        .as_ref()
        .map(|s| s.restrict_to_uploader.clone())
        .unwrap_or_default();
    let alternate_titles = db_series
        .as_ref()
        .map(|s| s.alternate_titles.clone())
        .unwrap_or_default();
    let only_groups = db_series
        .as_ref()
        .map(|s| s.only_groups.clone())
        .unwrap_or_default();
    let episode_numbering = db_series
        .as_ref()
        .map(|s| {
            crate::services::numbering::NumberingSetting::from_str(&s.episode_numbering)
                .as_str()
                .to_string()
        })
        .unwrap_or_default();
    let hint = db_series
        .as_ref()
        .map(|s| {
            use crate::services::numbering::{self, NumberingSetting, OffsetSource};
            numbering::setting_hint(
                s.cumulative_prior_episodes,
                OffsetSource::from_str(&s.cumulative_offset_source),
                NumberingSetting::from_str(&s.episode_numbering),
            )
        })
        .unwrap_or_default();
    let default_custom_query_tokens = cfg
        .as_ref()
        .map(|c| c.default_custom_query_tokens.clone())
        .unwrap_or_default();
    let default_restrict_to_uploader = cfg
        .as_ref()
        .map(|c| c.default_restrict_to_uploader.clone())
        .unwrap_or_default();
    // #330 — What a blank "Only grab from groups" falls back to: the
    // strict Preferred Group list, or any group.
    let default_only_groups = cfg
        .as_ref()
        .map(|c| {
            crate::services::group_filter::GroupFilter::new(c, "")
                .allowed()
                .join(", ")
        })
        .unwrap_or_default();
    let post_processing_enabled = cfg
        .as_ref()
        .map(|c| c.post_processing_enabled)
        .unwrap_or(false);
    let grab_preview_mode = cfg
        .as_ref()
        .map(|c| c.grab_preview_mode.clone())
        .unwrap_or_else(|| "batches_only".to_string());
    // Issue #219 — the read lock releases before the template renders.
    let adult_without_indexers =
        super::adult_needs_indexer(detail.is_adult, state.indexers.read().await.len());
    // The synopsis is on the page now, not folded away: a description
    // cached before the sanitizer collapsed its breaks would show three
    // empty lines over the source credit.
    detail.description = crate::services::html::collapse_breaks(&detail.description);
    let template = SeriesTemplate {
        page: "library".to_string(),
        route_id: db_id.unwrap_or(provider_id),
        detail,
        is_tracked,
        db_id,
        folder_name,
        media_root,
        episodes,
        ep_total,
        on_disk_count,
        downloaded_count,
        size_display,
        title_language,
        relation_groups,
        anilist_url,
        mal_url,
        metadata_refreshed_at,
        metadata_is_stale,
        adult_without_indexers,
        recycle_enabled,
        monitor_mode,
        monitor_mode_manual_override,
        can_sync_from_external_account,
        sync_provider_label,
        monitor_mode_select_value,
        monitor_choices,
        future_seasons_in_use,
        user_score_display,
        custom_list_memberships,
        monitored_count,
        all_monitored,
        allow_upgrades,
        allow_pt_upgrades,
        custom_query_tokens,
        restrict_to_uploader,
        alternate_titles,
        only_groups,
        episode_numbering,
        hint,
        oob: false,
        default_custom_query_tokens,
        default_restrict_to_uploader,
        default_only_groups,
        post_processing_enabled,
        grab_preview_mode,
    };
    Html(template.render().unwrap_or_default())
}

/// Maximum number of missing trailing Jikan episodes we'll tolerate before
/// falling back to Kitsu. MAL typically lags AniList's airing schedule by 1-2
/// episodes for long-running series (One Piece being the canonical case).
/// Without this tolerance, every One Piece page load re-runs the Kitsu title
/// search (`best_candidate` hits the Kitsu HTTP API before checking the
/// episode cache) to backfill 1-2 trailing episodes. And for long-running
/// shows Kitsu over-counts anyway — it lists episodes past the actual aired
/// count — so falling back here wouldn't even give us accurate titles.
const JIKAN_MAL_LAG_TOLERANCE: i32 = 10;

fn episode_needs_kitsu_backfill<F>(ep_count: i32, mut has_jikan_title: F) -> bool
where
    F: FnMut(i32) -> bool,
{
    if ep_count <= 1 {
        return false;
    }

    let missing = (1..=ep_count)
        .filter(|ep_num| !has_jikan_title(*ep_num))
        .count() as i32;
    missing > JIKAN_MAL_LAG_TOLERANCE
}

/// The file shown for each episode `1..=ep_count`: the first of the
/// series' own files (`SeriesFiles::shown`) in scan order that holds the
/// episode. A multi-episode file (issue #246) answers for
/// every episode in its span, so `S01E05-E06` fills both rows. Built
/// once so the page does not scan every file for every episode.
fn disk_files_by_episode(
    disk_files: &[media::EpisodeFile],
    ep_count: i32,
) -> HashMap<i32, &media::EpisodeFile> {
    let mut by_episode = HashMap::new();
    for f in disk_files {
        for ep in f.episode_number.max(1)..=f.episode_last.min(ep_count) {
            by_episode.entry(ep).or_insert(f);
        }
    }
    by_episode
}

/// A pinned tag's label, for an episode whose file is on disk: the
/// user's own word for that file, which the row shows in place of the
/// quality read from the file's name. A file named `[WEB 1080p]` pinned
/// to WEB 720p went on reading WEB-1080p beside a red override button.
/// A tag that is not pinned gives way to the name: nothing says it is
/// still this file's, and while an upgrade downloads it is the incoming
/// release's.
fn pinned_label(
    on_disk: bool,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
) -> Option<String> {
    tag.filter(|t| on_disk && t.manual_override && !t.quality_tag.is_empty())
        .map(|t| t.quality_tag.clone())
}

/// Build the episode list for a single series (no chain walking).
/// `media_root` and `force_kitsu_fallback` are the config's, read once by
/// the caller.
pub(super) async fn build_episodes(
    db: &SqlitePool,
    detail: &anilist::AnimeDetail,
    db_id: Option<i64>,
    folder_name: &str,
    media_root: &str,
    force_kitsu_fallback: bool,
) -> (Vec<Episode>, i32, i32, String, i32) {
    let ep_count = detail.effective_episode_count();
    // Fan out the independent pre-fetches in parallel:
    //   1. disk file walk (blocking pool)
    //   2. cached episode metadata map (DB, with a fallback path)
    //   3. monitored-episode set (DB, only when the series is tracked)
    //   4. per-episode quality tags (DB, only when the series is tracked)
    //   5. the airing schedule's aired bound (DB, only when tracked)
    let disk_files_fut = async move {
        let files = media::scan_series_folder(media_root, folder_name).await;
        let read = own_season::read_files(db, db_id.unwrap_or(0), i64::from(ep_count), files).await;
        read.shown().cloned().collect::<Vec<_>>()
    };

    let detail_id = detail.id;
    let cached_eps_fut = async move {
        if let Some(sid) = db_id {
            let rows = local_metadata::get_episode_map_compact_for_series(db, sid)
                .await
                .unwrap_or_default();
            if rows.is_empty() && detail_id != 0 {
                local_metadata::get_episode_map_compact_for_provider(db, detail_id)
                    .await
                    .unwrap_or_default()
            } else {
                rows
            }
        } else if detail_id != 0 {
            local_metadata::get_episode_map_compact_for_provider(db, detail_id)
                .await
                .unwrap_or_default()
        } else {
            HashMap::new()
        }
    };

    let monitored_fut = async move {
        match db_id {
            Some(id) => monitoring::get_monitored_episode_numbers(db, id)
                .await
                .unwrap_or_default()
                .into_iter()
                .collect::<std::collections::HashSet<i32>>(),
            None => std::collections::HashSet::new(),
        }
    };

    let quality_tags_fut = async move {
        match db_id {
            Some(id) => episode_tags::get_for_series(db, id)
                .await
                .unwrap_or_default(),
            None => std::collections::HashMap::new(),
        }
    };

    // How far a library series has aired, by its cached dates and the
    // airing schedule: `local_metadata::aired_through`, the answer
    // monitoring, Wanted and the library card give.
    let aired_count_fut = async move {
        match db_id {
            Some(id) => local_metadata::aired_episode_count(db, id).await.ok(),
            None => None,
        }
    };

    let (disk_files, mut cached_eps, monitored_lookup, quality_tags, aired_count) = tokio::join!(
        disk_files_fut,
        cached_eps_fut,
        monitored_fut,
        quality_tags_fut,
        aired_count_fut,
    );
    let cached_matches_force =
        !force_kitsu_fallback || cached_eps.values().any(|ep| ep.source == "kitsu");
    let use_cached_eps = !cached_eps.is_empty() && cached_matches_force;

    let episodic_format = !matches!(detail.format.as_str(), "MOVIE" | "SPECIAL" | "OVA" | "ONA");
    // Issue #56: airing series whose episode total isn't known yet
    // (typical for MAL-fed currently-airing entries — Jikan reports
    // `episodes: null`) need the Jikan episodes endpoint as the *source*
    // of episode rows, not just titles. Without the `is_airing` arm an
    // ONA-format airing show like JoJo SBR ends up with `episodic_format
    // = false` AND `ep_count == 0`, so Jikan is skipped, the main
    // 1..=ep_count render loop emits nothing, and the page reads as a
    // zero-episode series even though `/anime/{id}/episodes` would have
    // returned the aired list.
    let is_airing_status = matches!(detail.status.as_str(), "RELEASING" | "CURRENTLY_AIRING");
    let should_fetch_jikan = !use_cached_eps
        && detail.id_mal.is_some()
        && (episodic_format || ep_count > 1 || is_airing_status);
    // #303 — The MAL lists are the MAL entry's; a split part starts
    // `split` episodes into it, as the cached episode map already does.
    let split = if use_cached_eps {
        0
    } else {
        crate::services::metadata_sync::mal_entry_split(db, detail.id, detail.id_mal).await
    };
    let jikan_eps = if should_fetch_jikan {
        crate::services::metadata_sync::shift_mal_episodes(
            jikan::fetch_episode_titles_for_detail(db, detail).await,
            split,
            |e: &mut jikan::EpisodeInfo| &mut e.title,
        )
    } else {
        HashMap::new()
    };

    // Promote the larger of (fresh Jikan fetch, locally-cached episode
    // map) into ep_count for airing series whose total wasn't known.
    // The downstream render loop (`for ep_num in 1..=ep_count`), the
    // template's `ep_total > 0` section gate, and the monitoring
    // counters all key off ep_count, so without this the fetched
    // episodes stay invisible.
    //
    // Both arms are needed: `jikan_eps` is only populated when
    // `should_fetch_jikan` fires, which requires `!use_cached_eps`. On
    // the cached path Jikan was skipped and `jikan_eps` stays empty, so
    // the promotion from `jikan_eps.len()` alone would be a no-op —
    // leaving an airing series rendered empty on every revisit after
    // the initial sync populated the local episode map.
    let ep_count = ep_count.max(jikan_eps.len() as i32).max(if use_cached_eps {
        cached_eps.len() as i32
    } else {
        0
    });

    let should_try_kitsu = !use_cached_eps
        && ep_count > 1
        && (force_kitsu_fallback
            || episode_needs_kitsu_backfill(ep_count.max(0), |ep_num| {
                jikan_eps
                    .get(&ep_num)
                    .map(|info| !info.title.trim().is_empty())
                    .unwrap_or(false)
            }));
    let kitsu_eps: HashMap<i32, kitsu::EpisodeInfo> = if should_try_kitsu {
        crate::services::metadata_sync::shift_mal_episodes(
            kitsu::fetch_episode_titles_fallback(db, detail.id_mal).await,
            split,
            |e: &mut crate::services::kitsu::EpisodeInfo| &mut e.title,
        )
    } else {
        HashMap::new()
    };

    let is_tracked = db_id.is_some();

    let mut episodes = Vec::with_capacity(ep_count.max(0) as usize);
    let mut on_disk_count = 0i32;
    let mut downloaded_count = 0i32;
    let mut total_size: u64 = 0;
    // A multi-episode file (issue #246) is one file on disk: its size
    // counts once however many rows it fills.
    let mut sized_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut monitored_count = 0i32;

    // For the unaired-vs-missing split below. Date-only, UTC: provider
    // air dates are calendar dates, not timestamps.
    let today = crate::services::datetime::today();
    let aired_through = aired_count.map(|counted| {
        local_metadata::aired_through_from(
            counted,
            &detail.status,
            i64::from(ep_count),
            detail.next_airing_episode,
        )
    });
    let before_next_airing = detail.next_airing_episode.map(|n| i64::from(n) - 1);

    let disk_by_episode = disk_files_by_episode(&disk_files, ep_count);
    for ep_num in 1..=ep_count.max(0) {
        let disk_match = disk_by_episode.get(&ep_num).copied();

        let (on_disk, quality, size_display, size_bytes, filename) = match disk_match {
            Some(f) => (
                true,
                f.quality.clone(),
                f.size_display.clone(),
                f.size_bytes as i64,
                f.filename.clone(),
            ),
            None => (false, String::new(), String::new(), 0i64, String::new()),
        };

        if on_disk {
            on_disk_count += 1;
            if let Some(f) = disk_match
                && sized_files.insert(f.filename.clone())
            {
                total_size += f.size_bytes;
            }
        }

        let use_series_fallback = ep_count <= 1;
        let fallback_title = if use_series_fallback {
            preferred_title(
                &detail.title_english,
                &detail.title_romaji,
                &detail.title_native,
            )
        } else {
            String::new()
        };
        let fallback_romaji = if use_series_fallback {
            non_empty_or(&detail.title_romaji, &fallback_title)
        } else {
            String::new()
        };
        let fallback_english = if use_series_fallback {
            non_empty_or(&detail.title_english, &fallback_title)
        } else {
            String::new()
        };
        let fallback_native = if use_series_fallback {
            non_empty_or(&detail.title_native, &fallback_title)
        } else {
            String::new()
        };

        let (ep_title, ep_title_romaji, ep_title_english, ep_title_native, ep_aired) =
            if use_cached_eps {
                // Each episode is read once, so its strings move out.
                if let Some(info) = cached_eps.remove(&ep_num) {
                    (
                        non_empty_or_owned(info.title, &fallback_title),
                        non_empty_or_owned(info.title_romaji, &fallback_romaji),
                        non_empty_or_owned(info.title_english, &fallback_english),
                        non_empty_or_owned(info.title_native, &fallback_native),
                        info.aired,
                    )
                } else {
                    (
                        fallback_title.clone(),
                        fallback_romaji.clone(),
                        fallback_english.clone(),
                        fallback_native.clone(),
                        String::new(),
                    )
                }
            } else if force_kitsu_fallback {
                if let Some(kitsu_info) = kitsu_eps.get(&ep_num) {
                    let t = if !kitsu_info.title.trim().is_empty() {
                        kitsu_info.title.clone()
                    } else {
                        fallback_title.clone()
                    };
                    (t.clone(), t.clone(), t.clone(), t, kitsu_info.aired.clone())
                } else {
                    match jikan_eps.get(&ep_num) {
                        Some(info) if !info.title.trim().is_empty() => (
                            info.title.clone(),
                            info.title.clone(),
                            info.title.clone(),
                            info.title.clone(),
                            info.aired.clone(),
                        ),
                        Some(info) => (
                            fallback_title.clone(),
                            fallback_romaji.clone(),
                            fallback_english.clone(),
                            fallback_native.clone(),
                            info.aired.clone(),
                        ),
                        None => (
                            fallback_title,
                            fallback_romaji,
                            fallback_english,
                            fallback_native,
                            String::new(),
                        ),
                    }
                }
            } else {
                match jikan_eps.get(&ep_num) {
                    Some(info) if !info.title.trim().is_empty() => (
                        info.title.clone(),
                        info.title.clone(),
                        info.title.clone(),
                        info.title.clone(),
                        info.aired.clone(),
                    ),
                    Some(info) => (
                        fallback_title.clone(),
                        fallback_romaji.clone(),
                        fallback_english.clone(),
                        fallback_native.clone(),
                        info.aired.clone(),
                    ),
                    None => {
                        // Try Kitsu fallback for episode title/air date.
                        if let Some(kitsu_info) = kitsu_eps.get(&ep_num) {
                            let t = if !kitsu_info.title.trim().is_empty() {
                                kitsu_info.title.clone()
                            } else {
                                fallback_title.clone()
                            };
                            (t.clone(), t.clone(), t.clone(), t, kitsu_info.aired.clone())
                        } else {
                            (
                                fallback_title,
                                fallback_romaji,
                                fallback_english,
                                fallback_native,
                                String::new(),
                            )
                        }
                    }
                }
            };

        let monitored = monitored_lookup.contains(&ep_num);
        if monitored {
            monitored_count += 1;
        }

        // Quality display: a pinned tag is what the user says the file
        // is and wins over the name's reading; otherwise the disk file's
        // quality takes precedence, falling back to the grab tag.
        let (display_quality, quality_state) =
            if let Some(pinned) = pinned_label(on_disk, quality_tags.get(&ep_num)) {
                (pinned, "disk".to_string())
            } else if !quality.is_empty() {
                (quality.clone(), "disk".to_string())
            } else if let Some(tag) = quality_tags.get(&ep_num) {
                (tag.quality_tag.clone(), tag.state.clone())
            } else {
                (String::new(), String::new())
            };

        let tag = quality_tags.get(&ep_num);
        let class_source = tag.map(|t| t.source.clone()).unwrap_or_default();
        let class_resolution = tag.map(|t| t.resolution.clone()).unwrap_or_default();
        let class_is_remux = tag.map(|t| t.is_remux).unwrap_or(false);
        let class_is_bdmv = tag.map(|t| t.is_bdmv).unwrap_or(false);
        let class_web_kind = tag.map(|t| t.web_kind.clone()).unwrap_or_default();
        let needs_review = tag.map(|t| t.needs_review).unwrap_or(false);
        let manual_override = tag.map(|t| t.manual_override).unwrap_or(false);

        let downloaded = on_disk || quality_state == "completed";
        if downloaded {
            downloaded_count += 1;
        }
        // Unaired-vs-missing split (display only). A library series
        // asks the one aired rule, where the airing schedule's exact
        // time beats the provider's date: read from the date first, a
        // late-night episode stayed "Unaired" until midnight UTC, hours
        // after the calendar and Wanted had it as missing. A series
        // that is not in the library has no schedule rows, so its
        // episodes go by their own date (date-only: one airing today
        // counts as aired), then the detail's next airing episode,
        // then the status: an unfinished series usually lacks dates
        // for what providers haven't seen yet, and a finished one has
        // certainly aired everything. `quality_state.is_empty()`
        // keeps failed grabs red: a failed grab on an unaired episode
        // means someone grabbed a release for it, so "actionable" is
        // the right read.
        let unaired = !downloaded
            && quality_state.is_empty()
            && match aired_through {
                Some(aired) => i64::from(ep_num) > aired,
                None => {
                    match crate::services::datetime::parse_date(ep_aired.get(..10).unwrap_or("")) {
                        Some(d) => d > today,
                        None => match before_next_airing {
                            Some(aired) => i64::from(ep_num) > aired,
                            None => !detail.is_finished(),
                        },
                    }
                }
            };
        episodes.push(Episode {
            number: ep_num,
            title: ep_title,
            title_romaji: ep_title_romaji,
            title_english: ep_title_english,
            title_native: ep_title_native,
            aired: ep_aired,
            on_disk,
            downloaded,
            quality: display_quality,
            quality_state,
            size_display,
            size_bytes,
            filename,
            can_auto_search: is_tracked,
            monitored,
            unaired,
            class_source,
            class_resolution,
            class_is_remux,
            class_is_bdmv,
            class_web_kind,
            manual_override,
            needs_review,
        });
    }

    // Surface episodes the main 1..=ep_count loop didn't render. Two
    // cases:
    //   1. ep_count == 0 — movies or airing shows with no episodes yet;
    //      the main loop emits no rows, so every disk file lands here.
    //   2. ep_count > 0 but a release partitioned the series into more
    //      files than AniList's reported episode count. Canonical case:
    //      the [smol] Owarimonogatari BD splits the 48-min aired ep 1
    //      back into two ~24-min files, so S1 has 13 files on disk vs
    //      AL's 12 eps. Auto-expand backfills a grab-tag row for the
    //      overflow ep at grab time AND routes the file to the parent
    //      folder at post-process time. Both pre-import ("downloading"
    //      row from the grab tag) and post-import ("imported" row from
    //      the disk file) need to render — without this pass, the main
    //      loop only iterated 1..=ep_count and the overflow was
    //      orphaned in either state. See issue #45.
    let mut rendered_eps: std::collections::HashSet<i32> =
        episodes.iter().map(|e| e.number).collect();

    // Pass 1: on-disk files past ep_count. Takes precedence — a file
    // on disk carries size/filename/quality that a bare grab tag
    // doesn't, and we want the "imported" state to win over any stale
    // "grabbed" tag if the user somehow hits this for both sources.
    for f in &disk_files {
        if f.episode_number <= 0 {
            continue;
        }
        // One row per episode the file holds (issue #246).
        for ep in f.episodes() {
            if rendered_eps.contains(&ep) {
                continue;
            }

            on_disk_count += 1;
            downloaded_count += 1;
            if sized_files.insert(f.filename.clone()) {
                total_size += f.size_bytes;
            }
            let monitored = monitored_lookup.contains(&ep);
            if monitored {
                monitored_count += 1;
            }
            let (display_quality, quality_state) =
                if let Some(pinned) = pinned_label(true, quality_tags.get(&ep)) {
                    (pinned, "disk".to_string())
                } else if !f.quality.is_empty() {
                    (f.quality.clone(), "disk".to_string())
                } else if let Some(tag) = quality_tags.get(&ep) {
                    (tag.quality_tag.clone(), tag.state.clone())
                } else {
                    (String::new(), String::new())
                };
            let tag = quality_tags.get(&ep);
            let class_source = tag.map(|t| t.source.clone()).unwrap_or_default();
            let class_resolution = tag.map(|t| t.resolution.clone()).unwrap_or_default();
            let class_is_remux = tag.map(|t| t.is_remux).unwrap_or(false);
            let class_is_bdmv = tag.map(|t| t.is_bdmv).unwrap_or(false);
            let class_web_kind = tag.map(|t| t.web_kind.clone()).unwrap_or_default();
            let needs_review = tag.map(|t| t.needs_review).unwrap_or(false);
            let manual_override = tag.map(|t| t.manual_override).unwrap_or(false);
            rendered_eps.insert(ep);
            episodes.push(Episode {
                number: ep,
                title: String::new(),
                title_romaji: String::new(),
                title_english: String::new(),
                title_native: String::new(),
                aired: String::new(),
                on_disk: true,
                // This branch only runs when the file already exists under
                // media_root (on_disk=true), so `downloaded` is
                // unconditionally true regardless of tag state.
                downloaded: true,
                quality: display_quality,
                quality_state,
                size_display: f.size_display.clone(),
                size_bytes: f.size_bytes as i64,
                filename: f.filename.clone(),
                can_auto_search: is_tracked,
                monitored,
                // On disk by definition in this pass, so never unaired.
                unaired: false,
                class_source,
                class_resolution,
                class_is_remux,
                class_is_bdmv,
                class_web_kind,
                manual_override,
                needs_review,
            });
        }
    }

    // Pass 2: grab-tag rows past ep_count with no matching disk file
    // yet. This is what makes the overflow row render as "downloading"
    // immediately after the batch is queued — auto-expand writes the
    // grab tag, the torrent is still downloading so nothing is on disk,
    // and without this pass the row would be invisible until post-
    // processing imports it.
    if ep_count > 0 {
        for (&ep_num, tag) in quality_tags.iter() {
            if ep_num <= ep_count {
                continue;
            }
            if rendered_eps.contains(&ep_num) {
                continue;
            }

            let monitored = monitored_lookup.contains(&ep_num);
            if monitored {
                monitored_count += 1;
            }
            // `downloaded` tracks completed-state episodes; an overflow
            // tag in 'grabbed' state is mid-download so it counts only
            // when the tag has already been flipped to 'completed' by
            // post-processing. Mirrors the main loop's treatment.
            let downloaded = tag.state == "completed";
            if downloaded {
                downloaded_count += 1;
            }
            rendered_eps.insert(ep_num);
            episodes.push(Episode {
                number: ep_num,
                title: String::new(),
                title_romaji: String::new(),
                title_english: String::new(),
                title_native: String::new(),
                aired: String::new(),
                on_disk: false,
                downloaded,
                quality: tag.quality_tag.clone(),
                quality_state: tag.state.clone(),
                size_display: String::new(),
                size_bytes: 0,
                filename: String::new(),
                can_auto_search: is_tracked,
                monitored,
                // Has a grab tag by definition in this pass (grabbed or
                // completed), so the unaired display state never applies.
                unaired: false,
                class_source: tag.source.clone(),
                class_resolution: tag.resolution.clone(),
                class_is_remux: tag.is_remux,
                class_is_bdmv: tag.is_bdmv,
                class_web_kind: tag.web_kind.clone(),
                manual_override: tag.manual_override,
                needs_review: tag.needs_review,
            });
        }
    }

    episodes.sort_by_key(|e| std::cmp::Reverse(e.number));

    let size_display = format_size(total_size);
    (
        episodes,
        on_disk_count,
        downloaded_count,
        size_display,
        monitored_count,
    )
}

/// A library row a relation card can link to: (series id, AniList id,
/// MAL id).
type RelationLibraryRow = (i64, i64, Option<i64>);

/// The library rows any of the relations could resolve to, in one
/// query: every row whose AniList id is a relation's provider id or
/// whose MAL id is a relation's MAL id, oldest first. A failed read
/// leaves every card untracked, as a failed per-card lookup did.
async fn relation_library_rows(
    db: &SqlitePool,
    relations: &[&anilist::RelatedEntry],
) -> Vec<RelationLibraryRow> {
    let mut anilist_ids: Vec<i64> = relations
        .iter()
        .map(|r| r.id)
        .filter(|id| *id != 0)
        .collect();
    anilist_ids.sort_unstable();
    anilist_ids.dedup();
    let mut mal_ids: Vec<i64> = relations
        .iter()
        .filter_map(|r| r.id_mal)
        .filter(|mid| *mid > 0)
        .collect();
    mal_ids.sort_unstable();
    mal_ids.dedup();
    if anilist_ids.is_empty() && mal_ids.is_empty() {
        return Vec::new();
    }
    let in_list = |n: usize| {
        if n == 0 {
            "NULL".to_string()
        } else {
            vec!["?"; n].join(",")
        }
    };
    let sql = format!(
        "SELECT id, anilist_id, mal_id FROM series WHERE anilist_id IN ({}) OR mal_id IN ({}) ORDER BY id",
        in_list(anilist_ids.len()),
        in_list(mal_ids.len()),
    );
    let mut q = sqlx::query_as::<_, RelationLibraryRow>(sqlx::AssertSqlSafe(sql));
    for id in anilist_ids.iter().chain(mal_ids.iter()) {
        q = q.bind(*id);
    }
    q.fetch_all(db).await.unwrap_or_default()
}

/// Resolve the best link ID for a relation card from the rows
/// `relation_library_rows` read. If the related entry is tracked in the
/// library (by AniList ID or MAL ID), return the DB series ID so the
/// link always navigates to `/series/<db_id>`. Otherwise fall back to
/// the provider ID (which may be negative for MAL-sourced entries, but
/// the detail resolver in `resolve_series_context` knows how to handle
/// that). The rules are `series::get_by_anilist_id`'s and
/// `series::get_by_mal_id_for_entry`'s, tried in the same order.
fn relation_card_id(
    rows: &[RelationLibraryRow],
    provider_id: i64,
    mal_id: Option<i64>,
) -> (i64, bool) {
    let by_anilist = |aid: i64| rows.iter().find(|(_, a, _)| *a == aid).map(|(id, ..)| *id);
    // Try AniList ID first (positive IDs).
    if provider_id > 0
        && let Some(id) = by_anilist(provider_id)
    {
        return (id, true);
    }
    // Try MAL ID: only a MAL-fallback row for an AniList entry, since
    // a sequel AniList splits off can share its MAL id (#292). Rows are
    // oldest first, so this is the lowest id, as in that query.
    if let Some(mid) = mal_id.filter(|mid| *mid > 0)
        && let Some((id, ..)) = rows
            .iter()
            .find(|(_, a, m)| *m == Some(mid) && (provider_id <= 0 || *a < 0))
    {
        return (*id, true);
    }
    // For MAL-sourced entries, the anilist_id column stores -mal_id.
    if provider_id < 0
        && let Some(id) = by_anilist(provider_id)
    {
        return (id, true);
    }
    (provider_id, false)
}

/// The artwork keys tried for a relation card's cover, best first; empty
/// when the card has no identity to look up and keeps its source URL.
fn relation_cover_keys(db_id: Option<i64>, rel_id: i64, rel_mal: Option<i64>) -> Vec<String> {
    if let Some(series_id) = db_id {
        vec![
            artwork::series_relation_cover_key(series_id, rel_id, rel_mal),
            format!("series-{}-relation-{}-cover", series_id, rel_id),
            artwork::provider_cover_key(rel_id, rel_mal),
            format!("provider-{}-cover", rel_id),
        ]
    } else if rel_id != 0 || rel_mal.is_some() {
        vec![
            artwork::provider_cover_key(rel_id, rel_mal),
            format!("provider-{}-cover", rel_id),
        ]
    } else {
        Vec::new()
    }
}

fn relation_richness(rel: &anilist::RelatedEntry) -> i32 {
    let mut score = 0;
    if !rel.cover_url.trim().is_empty() {
        score += 4;
    }
    if !rel.format.trim().is_empty() && rel.format != "TBA" {
        score += 2;
    }
    if !rel.status.trim().is_empty() && rel.status != "TBA" {
        score += 2;
    }
    if rel.episodes.unwrap_or(0) > 0 {
        score += 1;
    }
    if !preferred_title(&rel.title_english, &rel.title_romaji, &rel.title_native)
        .trim()
        .is_empty()
    {
        score += 1;
    }
    score
}

fn merge_relation_metadata(
    primary: &anilist::RelatedEntry,
    fallback: &anilist::RelatedEntry,
) -> anilist::RelatedEntry {
    let mut merged = primary.clone();

    if merged.title_romaji.trim().is_empty() {
        merged.title_romaji = fallback.title_romaji.clone();
    }
    if merged.title_english.trim().is_empty() {
        merged.title_english = fallback.title_english.clone();
    }
    if merged.title_native.trim().is_empty() {
        merged.title_native = fallback.title_native.clone();
    }
    if merged.cover_url.trim().is_empty() {
        merged.cover_url = fallback.cover_url.clone();
    }
    if merged.format.trim().is_empty() || merged.format == "TBA" {
        merged.format = fallback.format.clone();
    }
    if merged.status.trim().is_empty() || merged.status == "TBA" {
        merged.status = fallback.status.clone();
        merged.status_display = fallback.status_display.clone();
    }
    if merged.episodes.is_none() || merged.episodes == Some(0) {
        merged.episodes = fallback.episodes;
    }
    if merged.season_year.is_none() {
        merged.season_year = fallback.season_year;
    }
    if merged.id_mal.is_none() {
        merged.id_mal = fallback.id_mal;
    }
    if merged.media_type.trim().is_empty() {
        merged.media_type = fallback.media_type.clone();
    }

    merged
}

/// Group the detail's relations by type for display as cards.
async fn build_relation_groups(
    db: &SqlitePool,
    db_id: Option<i64>,
    detail: &anilist::AnimeDetail,
) -> Vec<RelationGroup> {
    let cached_relations = if let Some(series_id) = db_id {
        let rows = local_metadata::get_relations_for_series(db, series_id)
            .await
            .unwrap_or_default();
        if rows.is_empty() && detail.id != 0 {
            local_metadata::get_relations_for_provider(db, detail.id)
                .await
                .unwrap_or_default()
        } else {
            rows
        }
    } else if detail.id != 0 {
        local_metadata::get_relations_for_provider(db, detail.id)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Treat the current AniList detail payload as the canonical relation graph whenever it is
    // available. Cached relation rows can be stale from older MAL/Jikan hydration passes, which is
    // how the same title ends up rendered twice under two different relation tags.
    let has_authoritative_relations = !detail.relations.is_empty();
    let mut relations = if has_authoritative_relations {
        detail.relations.clone()
    } else {
        cached_relations.clone()
    };

    if has_authoritative_relations {
        let by_identity: HashMap<String, usize> = relations
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r.media_type.as_str(), "ANIME" | "MUSIC"))
            .map(|(idx, r)| (relation_identity_key(r.id, r.id_mal), idx))
            .collect();

        for cached in cached_relations {
            if !matches!(cached.media_type.as_str(), "ANIME" | "MUSIC") {
                continue;
            }
            let key = relation_identity_key(cached.id, cached.id_mal);
            let Some(idx) = by_identity.get(&key).copied() else {
                continue;
            };
            let merged = merge_relation_metadata(&relations[idx], &cached);
            relations[idx] = merged;
        }
    }

    if !has_authoritative_relations && (detail.id != 0 || detail.id_mal.is_some()) {
        let existing_relation_keys: std::collections::HashSet<String> = relations
            .iter()
            .filter(|r| matches!(r.media_type.as_str(), "ANIME" | "MUSIC"))
            .map(|r| relation_identity_key(r.id, r.id_mal))
            .collect();
        let incoming =
            local_metadata::get_incoming_relations_for_provider(db, detail.id, detail.id_mal)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|r| {
                    !existing_relation_keys.contains(&relation_identity_key(r.id, r.id_mal))
                        && !relations.iter().any(|e| {
                            local_metadata::same_relation_entry((e.id, e.id_mal), (r.id, r.id_mal))
                        })
                })
                .collect::<Vec<_>>();
        relations.extend(incoming);
    }

    let mut deduped: Vec<anilist::RelatedEntry> = Vec::new();
    let mut deduped_index: HashMap<(String, String), usize> = HashMap::new();
    for related in relations {
        if !matches!(related.media_type.as_str(), "ANIME" | "MUSIC") {
            continue;
        }
        // Skip self-references: relations that point back to the current series.
        if local_metadata::same_relation_entry(
            (related.id, related.id_mal),
            (detail.id, detail.id_mal),
        ) {
            continue;
        }
        let related_key = relation_identity_key(related.id, related.id_mal);
        let normalized_type =
            local_metadata::normalize_relation_type(&related.relation_type).to_string();
        let key = (related_key, normalized_type);
        if let Some(idx) = deduped_index.get(&key).copied() {
            if relation_richness(&deduped[idx]) < relation_richness(&related) {
                deduped[idx] = related;
            }
        } else {
            deduped_index.insert(key, deduped.len());
            deduped.push(related);
        }
    }
    let relations = deduped;

    let type_order = [
        "PREQUEL",
        "SEQUEL",
        "SIDE_STORY",
        "ALTERNATIVE",
        "SUMMARY",
        "FULL_STORY",
        "SPIN_OFF",
        "OTHER",
        "CHARACTER",
        "PARENT",
        "ADAPTATION",
    ];

    // Resolve every card's link id and cover with two batched reads: the
    // library rows of all the related ids, and their cached artwork.
    let card_relations: Vec<&anilist::RelatedEntry> = relations
        .iter()
        .filter(|r| matches!(r.media_type.as_str(), "ANIME" | "MUSIC"))
        .collect();
    let mut cover_keys: Vec<String> = card_relations
        .iter()
        .flat_map(|r| relation_cover_keys(db_id, r.id, r.id_mal))
        .collect();
    cover_keys.sort_unstable();
    cover_keys.dedup();
    let (library_rows, cached_covers) = tokio::join!(
        relation_library_rows(db, &card_relations),
        crate::models::artwork_cache::get_local_urls_batch(db, &cover_keys),
    );
    let cached_covers = cached_covers.unwrap_or_default();

    let mut resolved: HashMap<usize, (i64, bool, String)> = HashMap::new();
    for (idx, related) in relations.iter().enumerate() {
        if !matches!(related.media_type.as_str(), "ANIME" | "MUSIC") {
            continue;
        }
        let (card_id, tracked) = relation_card_id(&library_rows, related.id, related.id_mal);
        let cover_url = relation_cover_keys(db_id, related.id, related.id_mal)
            .iter()
            .find_map(|k| cached_covers.get(k).cloned())
            .unwrap_or_else(|| related.cover_url.clone());
        resolved.insert(idx, (card_id, tracked, cover_url));
    }

    let mut groups: HashMap<String, Vec<RelationCard>> = HashMap::new();

    for (idx, related) in relations.iter().enumerate() {
        if !matches!(related.media_type.as_str(), "ANIME" | "MUSIC") {
            continue;
        }
        let Some((card_id, tracked, cover_url)) = resolved.remove(&idx) else {
            continue;
        };

        let normalized_relation_type =
            local_metadata::normalize_relation_type(&related.relation_type).to_string();
        let cards = groups.entry(normalized_relation_type).or_default();

        cards.push(RelationCard {
            id: card_id,
            tracked,
            title: preferred_title(
                &related.title_english,
                &related.title_romaji,
                &related.title_native,
            ),
            title_romaji: related.title_romaji.clone(),
            title_english: related.title_english.clone(),
            title_native: related.title_native.clone(),
            cover_url,
            format: related.format.clone(),
            status: related.status.clone(),
            episodes: related.episodes,
        });
    }

    let mut result: Vec<RelationGroup> = groups
        .into_iter()
        .map(|(rel_type, mut entries)| {
            entries.sort_by(|a, b| {
                let a_title = a.title.to_ascii_lowercase();
                let b_title = b.title.to_ascii_lowercase();
                a_title
                    .cmp(&b_title)
                    .then_with(|| {
                        a.title_romaji
                            .to_ascii_lowercase()
                            .cmp(&b.title_romaji.to_ascii_lowercase())
                    })
                    .then_with(|| a.id.cmp(&b.id))
            });
            let label = format_relation_label(&rel_type);
            RelationGroup {
                relation_type: rel_type,
                label,
                entries,
            }
        })
        .collect();

    result.sort_by_key(|g| {
        type_order
            .iter()
            .position(|t| *t == g.relation_type)
            .unwrap_or(99)
    });
    result
}

fn format_relation_label(rel_type: &str) -> String {
    match rel_type {
        "PREQUEL" => "Prequel".to_string(),
        "SEQUEL" => "Sequel".to_string(),
        "SIDE_STORY" => "Side Story".to_string(),
        "ALTERNATIVE" => "Alternative".to_string(),
        "SUMMARY" => "Summary".to_string(),
        "FULL_STORY" => "Full Story".to_string(),
        "SPIN_OFF" => "Spin Off".to_string(),
        "OTHER" => "Other".to_string(),
        "CHARACTER" => "Character".to_string(),
        "PARENT" => "Parent".to_string(),
        "ADAPTATION" => "Adaptation".to_string(),
        other => other.replace('_', " "),
    }
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    if !value.trim().is_empty() {
        value.to_string()
    } else {
        fallback.to_string()
    }
}

/// [`non_empty_or`] for a value the caller owns: kept without a copy.
fn non_empty_or_owned(value: String, fallback: &str) -> String {
    if !value.trim().is_empty() {
        value
    } else {
        fallback.to_string()
    }
}

fn preferred_title(english: &str, romaji: &str, native: &str) -> String {
    if !english.is_empty() {
        english.to_string()
    } else if !romaji.is_empty() {
        romaji.to_string()
    } else {
        native.to_string()
    }
}

fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 1.0 {
        format!("{:.1} GiB", gb)
    } else if bytes >= 1024 * 1024 {
        format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KiB", (bytes as f64 / 1024.0).max(1.0))
    }
}

#[cfg(test)]
mod tests;
