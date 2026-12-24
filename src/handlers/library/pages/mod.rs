//! The library's HTML pages: `index`, `needs_review_page` and
//! `series_detail`, plus `build_episodes`, which `series_episodes_json`
//! shares.

use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::Html,
};
use sqlx::SqlitePool;

use crate::AppState;
use crate::models::local_metadata::relation_identity_key;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, local_metadata, monitoring, series};
use crate::services::{
    anilist, artwork, jikan, kitsu, logger, media, monitoring as monitoring_service, own_season,
};

use super::cleanup::FolderPlan;
use super::reconcile::{populate_series_cover_urls, resolve_series_context_with};
use super::{Episode, ErrorTemplate, IndexTemplate, RelationCard, RelationGroup, SeriesTemplate};

#[derive(Default, serde::Deserialize)]
pub struct LibraryIndexQuery {
    /// `?list=<name>`: only series on that synced custom list.
    #[serde(default)]
    pub list: Option<String>,
    /// `?search=<text>`: case-insensitive substring of any title
    /// (`shell::title_matches`).
    #[serde(default)]
    pub search: Option<String>,
    /// `?sort=<key>`: `recent` (default), `oldest`, `title_asc`,
    /// `title_desc`, and with a linked account `score` / `score_asc`.
    /// Anything else is `recent`.
    #[serde(default)]
    pub sort: Option<String>,
    /// `?filter=<name>`: the Filter menu's status choice, Sonarr's basic
    /// set (`monitored`, `unmonitored`, `continuing`, `ended`, `missing`).
    /// Anything else is All.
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
    // Independent, so fetched concurrently.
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

    // The linked account's score format; empty with no account.
    let score_format = crate::models::external_accounts::get_current(&state.db)
        .await
        .ok()
        .flatten()
        .map(|a| a.score_format)
        .unwrap_or_default();

    // Custom lists, alphabetized with counts; empty until a list syncs.
    let list_counts = crate::models::series_custom_lists::list_counts(&state.db)
        .await
        .unwrap_or_default();
    let custom_list_filter = q.list.unwrap_or_default();
    if !custom_list_filter.is_empty() {
        // A stale `?list=` (a bookmark to a list since synced away)
        // shows an empty library rather than dropping the filter, so the
        // selected list and the grid agree.
        let matching_ids: std::collections::HashSet<i64> =
            crate::models::series_custom_lists::series_ids_in_list(&state.db, &custom_list_filter)
                .await
                .unwrap_or_default()
                .into_iter()
                .collect();
        library.retain(|s| matching_ids.contains(&s.id));
    }

    // Library search; composes with the list filter.
    let search_query = q.search.unwrap_or_default();
    if !search_query.trim().is_empty() {
        let needle = search_query.trim().to_lowercase();
        library.retain(|s| super::shell::title_matches(s, &needle));
    }

    // Four of the five status choices read only the series row, so they
    // apply before the folder scan below and only shown cards pay for it.
    // "Missing" needs the card's count and is applied after.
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

    // SQL returns `added_at DESC` ("recent"); any other sort is applied
    // here, after the filters. Score sorts need a linked account. Unknown
    // keys are "recent".
    let sort_key = q.sort.as_deref().unwrap_or("recent");
    // The title a card shows (`pick_title` in the chosen language),
    // lowercased: the Title sort's key and every sort's tiebreaker.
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
            // Unrated (missing or non-positive) sinks; title breaks ties.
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
            // Unrated still sinks: no score is not a low score.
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
            // By `added_at` itself (SQLite's sortable timestamp), not by
            // reversing the SQL order.
            library.sort_by(|a, b| {
                a.added_at
                    .cmp(&b.added_at)
                    .then_with(|| title_key(a).cmp(&title_key(b)))
            });
            "oldest".to_string()
        }
        _ => "recent".to_string(),
    };

    // The Sort menu's key and direction for the canonical value.
    let (sort_key, sort_desc) = match sort_value.as_str() {
        "oldest" => ("recent", false),
        "title_asc" => ("title", false),
        "title_desc" => ("title", true),
        "score" => ("score", true),
        "score_asc" => ("score", false),
        _ => ("recent", true),
    };

    // Per-card summaries, after filter and sort so only shown cards pay.
    let media_root = cfg
        .as_ref()
        .map(|c| c.media_root.clone())
        .unwrap_or_default();
    let counts = super::counts::LibraryCounts::load(&state.db, &media_root, &library).await;
    let mut cards: Vec<(series::Series, super::CardProgress)> = library
        .into_iter()
        .map(|s| {
            let super::counts::SeriesCounts {
                aired,
                downloaded,
                missing: wanted_missing,
                downloading,
            } = counts.of(&s);
            let pct = if aired > 0 {
                (downloaded * 100 / aired).clamp(0, 100)
            } else {
                0
            };
            // A download in flight always shows a sliver of bar.
            let pct = if downloading { pct.max(6) } else { pct };
            // Sonarr's key: in flight beats everything, then missing (red
            // if a missing episode is monitored, else orange), then
            // complete (split by whether the series still airs).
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
                // Not aired yet, or no provider has given a count. Checked
                // before "ended", which would read "all 0 episodes
                // downloaded".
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

    // "Missing episodes" goes by the count, not the bar's color: a purple
    // card can still be missing episodes.
    if status_filter == "missing" {
        cards.retain(|(_, prog)| prog.missing);
    }

    // A key's row applies its default direction (newest, A to Z, highest
    // first); the active key's row links to the other direction and says
    // which way the grid is ordered now.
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

#[derive(Template)]
#[template(path = "needs_review.html")]
struct NeedsReviewTemplate {
    page: String,
    review_entries: Vec<crate::models::episode_tags::NeedsReviewEntry>,
    title_language: String,
}

/// `GET /library/needs-review`: the episodes whose source or resolution
/// Ryokan is unsure of. Not `/library/review`: older versions answered
/// that with a permanent redirect to System, which browsers remember.
pub async fn needs_review_page(State(state): State<AppState>) -> Html<String> {
    let mut review_entries = crate::models::episode_tags::get_needs_review(&state.db)
        .await
        .unwrap_or_default();
    super::reconcile::populate_series_cover_urls(
        &state.db,
        &mut review_entries,
        |e| e.series_id,
        |entry, url| entry.cover_url = url,
    )
    .await;
    let title_language = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map_or_else(|| "english".to_string(), |c| c.title_language);
    let template = NeedsReviewTemplate {
        page: "library_review".to_string(),
        review_entries,
        title_language,
    };
    Html(template.render().unwrap_or_default())
}

pub async fn series_detail(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Query(kind): Query<super::SeriesIdKind>,
) -> Html<String> {
    // One config read for the whole page.
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let force_mal_fallback = cfg.as_ref().map(|c| c.force_mal_fallback).unwrap_or(false);
    let title_language_fallback = || {
        cfg.as_ref()
            .map(|c| c.title_language.clone())
            .unwrap_or_else(|| "english".to_string())
    };
    // A bare id here is a library id and nothing else: every link to a
    // series outside the library says `?by=anilist`. The resolver would
    // read an unknown id as an AniList id, so a removed series' address
    // (another tab, a bookmark) would open whichever anime has that number.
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

    // Ensure monitoring rows first: it writes, and `build_episodes` below
    // reads the monitored set. The reads beside it touch no monitor row,
    // and everything after it is read-only and runs concurrently.
    let monitor_mode_manual_override = db_series
        .as_ref()
        .map(|s| s.monitor_mode_manual_override)
        .unwrap_or(false);
    // The detail goes along only when it is the series' cached row, which
    // `ensure` would otherwise read for the episode count.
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

    // Whether the series came from the watch-list sync (an account is
    // linked and `synced_from_external_account_id` is it): gates the
    // "pinned" note and the remove dialog's exclusion box. The "Sync from
    // AL/MAL" row is offered whenever an account is linked, since choosing
    // it is how a series starts following the list. Read in one statement
    // with whether any series uses Future Seasons.
    let series_flags_fut = sqlx::query_as::<_, (Option<i64>, i64)>(
        "SELECT (SELECT synced_from_external_account_id FROM series WHERE id = ?), \
         EXISTS(SELECT 1 FROM series WHERE monitor_mode = 'future_seasons')",
    )
    .bind(db_id.unwrap_or(0))
    .fetch_one(&state.db);
    // AL custom lists the series is on, sorted by the model.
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
    // With an account linked and no mode pinned the series follows the
    // list (the sync writes its mode onto unpinned rows), so the sync row
    // is the selection. Otherwise the current `monitor_mode` is.
    let monitor_mode_select_value = if linked_account.is_some() && !monitor_mode_manual_override {
        crate::models::monitoring::SYNC_CHOICE.to_string()
    } else {
        monitor_mode.clone()
    };

    // The "You: X" badge; `None` with no account or no score.
    let user_score_display = match (db_series.as_ref(), linked_account.as_ref()) {
        (Some(row), Some(acct)) => {
            crate::services::user_score::format_user_score(row.user_score, &acct.score_format)
        }
        _ => None,
    };

    // The remaining independent reads, run concurrently.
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

    // Last refresh time and the stale flag, computed by SQLite against
    // `METADATA_STALE_WARNING_DAYS`, not the 12-hour refresh window (see
    // `SeriesTemplate::metadata_is_stale`).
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
    let (episodes, removal, downloaded_count, size_display, monitored_count) = episodes_out;
    // An entry outside the library caches its art on page views, not on
    // every refresh whose relation tree holds it. Every view starts the
    // task: `cache_image` asks the host only for a changed URL or once
    // the image is due, and the view keeps the art from aging out.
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
    // AL link hidden for a MAL-fallback series (negative id); MAL link
    // hidden only with no MAL id.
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
    // Off by default; an untracked series has no upgrade sweep anyway.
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
                s.tag_season(),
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
    // What a blank "Only grab from groups" falls back to: the strict
    // Preferred Group list, or any group.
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
    // The read lock is released before the template renders.
    let adult_without_indexers =
        super::adult_needs_indexer(detail.is_adult, state.indexers.read().await.len());
    // A description cached before the sanitizer collapsed its breaks would
    // show empty lines over the source credit.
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
        removal,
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

/// Missing trailing Jikan episode titles tolerated before falling back to
/// Kitsu. MAL lags AniList by an episode or two on long runners (One
/// Piece), and Kitsu's title search runs before its cache check and
/// over-counts long shows anyway.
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

/// The file shown for each episode `1..=ep_count`: the first of
/// `disk_files` that holds it (`own_season::surest_first`). A multi-episode
/// file fills every row of its span. Built once so the page doesn't scan
/// every file per episode.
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

/// A pinned tag's label for an episode whose file is on disk: the user's
/// own word for the file, shown over the quality read from its name. An
/// unpinned tag gives way to the name, since it may be an incoming
/// upgrade's.
fn pinned_label(
    on_disk: bool,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
) -> Option<String> {
    tag.filter(|t| on_disk && t.manual_override && !t.quality_tag.is_empty())
        .map(|t| t.quality_tag.clone())
}

/// The episode list for one series (no chain walk), and what deleting its
/// files would take, read from the same folder scan. `media_root` and
/// `force_kitsu_fallback` come from the caller's config read.
pub(super) async fn build_episodes(
    db: &SqlitePool,
    detail: &anilist::AnimeDetail,
    db_id: Option<i64>,
    folder_name: &str,
    media_root: &str,
    force_kitsu_fallback: bool,
) -> (Vec<Episode>, FolderPlan, i32, String, i32) {
    let ep_count = detail.effective_episode_count();
    // Independent reads, run concurrently: the folder scan, the cached
    // episode map, and for a library series the monitored set, the tags
    // and the aired count.
    let disk_files_fut = async move {
        let scan = media::scan_series_videos(media_root, folder_name).await;
        let files = scan.episodes.clone();
        let removal = match db_id {
            Some(id) => FolderPlan::read(db, id, scan).await,
            None => FolderPlan::default(),
        };
        let series_id = db_id.unwrap_or(0);
        let read = own_season::read_files(db, series_id, i64::from(ep_count), files).await;
        let read = own_season::surest_first(db, series_id, read).await;
        (read.shown().cloned().collect::<Vec<_>>(), removal)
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

    // How far a library series has aired (`local_metadata::aired_through`,
    // the same answer monitoring, Wanted and the card give).
    let aired_count_fut = async move {
        match db_id {
            Some(id) => local_metadata::aired_episode_count(db, id).await.ok(),
            None => None,
        }
    };

    let slots_fut = async move {
        match db_id {
            Some(id) => crate::models::episode_airings::slots_of(db, id)
                .await
                .unwrap_or_default(),
            None => HashMap::new(),
        }
    };

    let ((disk_files, removal), mut cached_eps, monitored_lookup, quality_tags, aired_count, slots) = tokio::join!(
        disk_files_fut,
        cached_eps_fut,
        monitored_fut,
        quality_tags_fut,
        aired_count_fut,
        slots_fut,
    );
    let cached_matches_force =
        !force_kitsu_fallback || cached_eps.values().any(|ep| ep.source == "kitsu");
    let use_cached_eps = !cached_eps.is_empty() && cached_matches_force;

    let episodic_format = !matches!(detail.format.as_str(), "MOVIE" | "SPECIAL" | "OVA" | "ONA");
    // An airing series with no known total (MAL often reports `episodes:
    // null`) needs Jikan's episode list as the source of its rows, not just
    // titles: an airing ONA like JoJo SBR would otherwise render no
    // episodes at all.
    let is_airing_status = matches!(detail.status.as_str(), "RELEASING" | "CURRENTLY_AIRING");
    let should_fetch_jikan = !use_cached_eps
        && detail.id_mal.is_some()
        && (episodic_format || ep_count > 1 || is_airing_status);
    // The MAL lists are the MAL entry's; a split part starts `split`
    // episodes into it, as the cached episode map already does.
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

    // An airing series with no known total takes its count from the Jikan
    // fetch or the cached map, whichever is larger: the render loop, the
    // template's `ep_total > 0` gate and the monitoring counts all key off
    // `ep_count`. Both are needed, since Jikan is skipped on the cached
    // path.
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
    let mut downloaded_count = 0i32;
    let mut total_size: u64 = 0;
    // A multi-episode file counts its size once.
    let mut sized_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut monitored_count = 0i32;

    // Date-only, UTC: provider air dates are calendar dates.
    let today = crate::services::datetime::today();
    let aired_through = aired_count.map(|counted| {
        local_metadata::aired_through_from(
            counted,
            &detail.status,
            i64::from(ep_count),
            detail.next_airing_episode,
        )
        .or_total(i64::from(ep_count))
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

        if let Some(f) = disk_match
            && sized_files.insert(f.filename.clone())
        {
            total_size += f.size_bytes;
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

        // A provider lists an episode once it has aired, the schedule before.
        let ep_aired = if ep_aired.is_empty() {
            slots
                .get(&ep_num)
                .and_then(|&at| crate::services::datetime::from_unix(at))
                .map(|at| crate::services::datetime::format_date(at.date()))
                .unwrap_or_default()
        } else {
            ep_aired
        };

        let monitored = monitored_lookup.contains(&ep_num);
        if monitored {
            monitored_count += 1;
        }

        // A pinned tag wins over the name's reading, then the disk file's
        // quality, then the grab tag.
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
        // Unaired or missing (display only). A library series asks the one
        // aired rule, where the schedule's exact time beats a provider's
        // date (read by date, a late-night episode stayed "Unaired" until
        // midnight UTC while Wanted had it missing). A series outside the
        // library has no schedule rows: its episode's own date (today
        // counts as aired), then the next airing episode, then the status.
        // A failed grab (`quality_state` set) stays red: someone wanted it.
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

    // Episodes the main loop didn't render: everything when `ep_count` is
    // 0 (movies, airing shows with no count yet), and files past AniList's
    // count (the [smol] Owarimonogatari BD splits the 48-minute episode 1
    // into two files, 13 for AniList's 12). Auto-expand writes a tag for
    // the overflow episode and routes its file here, and both the
    // downloading and the imported row must show.
    let mut rendered_eps: std::collections::HashSet<i32> =
        episodes.iter().map(|e| e.number).collect();

    // Pass 1: files past `ep_count`. A file wins over a bare grab tag: it
    // has size, name and quality, and "imported" beats a stale "grabbed".
    for f in &disk_files {
        if f.episode_number <= 0 {
            continue;
        }
        // One row per episode the file holds.
        for ep in f.episodes() {
            if rendered_eps.contains(&ep) {
                continue;
            }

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
                downloaded: true,
                quality: display_quality,
                quality_state,
                size_display: f.size_display.clone(),
                size_bytes: f.size_bytes as i64,
                filename: f.filename.clone(),
                can_auto_search: is_tracked,
                monitored,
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

    // Pass 2: grab tags past `ep_count` with no file yet, so an overflow
    // episode auto-expand tagged shows as downloading before its import.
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
            // Counts as downloaded only once post-processing made the tag
            // `completed`, as in the main loop.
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
        removal,
        downloaded_count,
        size_display,
        monitored_count,
    )
}

/// A library row a relation card can link to: (series id, AniList id,
/// MAL id).
type RelationLibraryRow = (i64, i64, Option<i64>);

/// The library rows any of the relations could resolve to, in one query:
/// AniList id or MAL id matches, oldest first. A failed read leaves every
/// card untracked.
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

/// A relation card's link id and whether it is in the library: the library
/// series id when tracked, else the provider id (negative for a MAL
/// entry). Same rules and order as `series::get_by_anilist_id` and
/// `series::get_by_mal_id_for_entry`.
fn relation_card_id(
    rows: &[RelationLibraryRow],
    provider_id: i64,
    mal_id: Option<i64>,
) -> (i64, bool) {
    let by_anilist = |aid: i64| rows.iter().find(|(_, a, _)| *a == aid).map(|(id, ..)| *id);
    if provider_id > 0
        && let Some(id) = by_anilist(provider_id)
    {
        return (id, true);
    }
    // By MAL id: only a MAL-fallback row for an AniList entry, since a
    // sequel AniList splits off can share its MAL id. Rows are oldest
    // first, as in that query.
    if let Some(mid) = mal_id.filter(|mid| *mid > 0)
        && let Some((id, ..)) = rows
            .iter()
            .find(|(_, a, m)| *m == Some(mid) && (provider_id <= 0 || *a < 0))
    {
        return (*id, true);
    }
    // A MAL-sourced entry stores -mal_id as its anilist_id.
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

    // The AniList detail's relations are canonical when present: cached
    // rows from older MAL hydration can be stale, and mixing them showed a
    // title twice under two relation types.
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

    // Every card's link id and cover in two batched reads.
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
pub(super) mod tests;
