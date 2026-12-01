use askama::Template;
use axum::{
    Form,
    extract::{Query, State},
    response::{Html, IntoResponse, Json, Response},
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::services::{logger, nyaa, scoring};

#[derive(Template)]
#[template(path = "search.html")]
struct SearchTemplate {
    page: String,
    results: Vec<nyaa::SearchResult>,
    query: String,
    searched: bool,
    has_next: bool,
    /// Issue #83 — `batches_only` (default) or `never`. Threaded
    /// through to search.js via window.searchState so the Grab button
    /// can bypass the modal when the user's set it to `never`.
    grab_preview_mode: String,
    title_language: String,
    /// Why the search has no results when Nyaa did not answer it; the
    /// page says so instead of "No results". Empty otherwise.
    search_error: String,
    /// The search's own category, filter and uploader, rendered back
    /// into the form. "Load more" reads the form for the next page, and
    /// a form that had gone back to its defaults fetched page 2 of a
    /// different search (every uploader's releases under one
    /// uploader's first page).
    category: String,
    filter: String,
    uploader: String,
}

async fn load_grab_preview_mode(state: &AppState) -> String {
    crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.grab_preview_mode)
        .unwrap_or_else(|| "batches_only".to_string())
}

#[derive(Deserialize)]
pub struct SearchForm {
    query: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    uploader: String,
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct PageQuery {
    query: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    uploader: String,
    #[serde(default = "default_page")]
    p: i32,
}

fn default_page() -> i32 {
    1
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct GrabForm {
    url: String,
    /// Optional release title — used for library linkage (v1.3.0 plan
    /// item 6d). When supplied, the grab handler tries to match it
    /// against an existing library series; on match, the grab lands
    /// in `grabbed_torrents` linked to that series and (for batches)
    /// auto_expand runs for sibling-series detection. Empty / absent
    /// = behave like the original grab endpoint (fire-and-forget).
    #[serde(default)]
    title: Option<String>,
    /// Optional info_hash from the frontend. Used both to key the
    /// download-client add and (when matched) as the grabbed_torrents
    /// primary key. Frontend sends it when known.
    #[serde(default)]
    info_hash: Option<String>,
    /// Whether the release was flagged as a batch by the search UI.
    /// Gates auto_expand at grab time.
    #[serde(default)]
    is_batch: Option<bool>,
    /// Multi-client routing — id of the indexer that surfaced this
    /// release. `None` for Nyaa-direct hits (which route via the
    /// Nyaa pin), `Some(id)` for torznab/newznab fan-out hits (which
    /// route via the indexer's per-row pin). Frontend reads this
    /// from `SearchResult.indexer_id` and round-trips it on grab.
    #[serde(default)]
    indexer_id: Option<i64>,
}

/// Helper to build SearchOptions from config.
async fn build_opts(
    state: &AppState,
    query: String,
    category: String,
    filter: String,
    uploader: String,
) -> nyaa::SearchOptions {
    let config = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten();

    let preferred_groups = config
        .as_ref()
        .map(|c| {
            c.preferred_groups
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let preferred_res = config
        .as_ref()
        .map(|c| c.preferred_resolution.clone())
        .unwrap_or_else(|| "1080".to_string());

    let prefer_subs = config.as_ref().map(|c| c.prefer_subs).unwrap_or(true);
    let prefer_revisions = config
        .as_ref()
        .map(|c| {
            crate::services::source::ProperPolicy::from_str(&c.proper_policy).prefers_revisions()
        })
        .unwrap_or(true);

    nyaa::SearchOptions {
        query,
        category: if category.is_empty() {
            "1_0".to_string()
        } else {
            category
        },
        filter: if filter.is_empty() {
            "0".to_string()
        } else {
            filter
        },
        // `nyaa::SearchOptions.user` is the wire-API field name —
        // it's the Nyaa URL parameter `?u=<name>`. The form field
        // ships as `uploader` to dodge browser autofill heuristics
        // that pool every `name="user"` text input across sites
        // (banking, login, etc.).
        user: uploader,
        preferred_groups,
        preferred_resolution: preferred_res,
        prefer_subs,
        prefer_revisions,
    }
}

pub async fn search_page(State(state): State<AppState>) -> Html<String> {
    let (grab_preview_mode, title_language) = tokio::join!(
        load_grab_preview_mode(&state),
        crate::models::config::get_title_language(&state.db),
    );
    let template = SearchTemplate {
        page: "search".to_string(),
        results: Vec::new(),
        query: String::new(),
        searched: false,
        has_next: false,
        grab_preview_mode,
        title_language,
        search_error: String::new(),
        category: String::new(),
        filter: String::new(),
        uploader: String::new(),
    };
    Html(template.render().unwrap_or_default())
}

pub async fn search_submit(
    State(state): State<AppState>,
    Form(form): Form<SearchForm>,
) -> Html<String> {
    let opts = build_opts(
        &state,
        form.query.clone(),
        form.category.clone(),
        form.filter.clone(),
        form.uploader.clone(),
    )
    .await;

    let mut search_error = String::new();
    let mut response = match nyaa::search(&opts, 1).await {
        Ok(resp) => {
            logger::debug(
                &state.db,
                LogCategory::Search,
                &format!("Search: '{}' — {} results", form.query, resp.results.len()),
                "",
            )
            .await;
            resp
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::Nyaa,
                &format!("Search failed: '{}'", form.query),
                &e,
            )
            .await;
            search_error = e;
            nyaa::SearchResponse {
                results: Vec::new(),
                page: 1,
                has_next: false,
            }
        }
    };

    // v1.3.0 — augment the base-score breakdown with Custom Format
    // contributions so the search-page expander shows both the base
    // rules and the CF deltas. SeaDex specs never fire here (no
    // series context = empty hash set), which is deliberate: the
    // manual search page is a generic Nyaa search surface, not a
    // per-series auto-grab path.
    let cfs = state.custom_formats.read().await.clone();
    scoring::apply_cf_breakdown(
        &mut response.results,
        &cfs,
        &std::collections::HashSet::new(),
    );

    let (grab_preview_mode, title_language) = tokio::join!(
        load_grab_preview_mode(&state),
        crate::models::config::get_title_language(&state.db),
    );
    let template = SearchTemplate {
        page: "search".to_string(),
        results: response.results,
        query: form.query,
        searched: true,
        has_next: response.has_next,
        grab_preview_mode,
        title_language,
        search_error,
        category: form.category,
        filter: form.filter,
        uploader: form.uploader,
    };
    Html(template.render().unwrap_or_default())
}

/// JSON API endpoint for loading additional pages.
#[utoipa::path(
    get,
    path = "/api/search/page",
    tag = "Search",
    summary = "Search Nyaa torrents",
    description = "Search Nyaa.si for anime torrents with pagination and filtering options.",
    params(PageQuery),
    responses(
        (status = 200, description = "Paginated search results", body = nyaa::SearchResponse),
        (status = 500, description = "Search failed"),
    ),
)]
pub async fn search_page_api(
    State(state): State<AppState>,
    Query(params): Query<PageQuery>,
) -> Result<Json<nyaa::SearchResponse>, (axum::http::StatusCode, String)> {
    let opts = build_opts(
        &state,
        params.query,
        params.category,
        params.filter,
        params.uploader,
    )
    .await;

    // Nyaa's failure, not Ryokan's: 502, like the other upstream errors.
    let mut response = nyaa::search(&opts, params.p)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;

    // Mirror search_submit, so the scores and their breakdown are the
    // same on page 1 and on every later page.
    let cfs = state.custom_formats.read().await.clone();
    scoring::apply_cf_breakdown(
        &mut response.results,
        &cfs,
        &std::collections::HashSet::new(),
    );

    Ok(Json(response))
}

/// The rows of one results page, as the Search page's table renders
/// them.
#[derive(Template)]
#[template(path = "partials/search/rows.html")]
struct SearchRowsPartial<'a> {
    results: &'a [nyaa::SearchResult],
}

/// The same results as the phone layout's cards.
#[derive(Template)]
#[template(path = "partials/search/cards.html")]
struct SearchCardsPartial<'a> {
    results: &'a [nyaa::SearchResult],
}

/// What "Load more" on the Search page gets back: the next page of
/// results already rendered, to append to the table and to the card
/// list, with what the button needs to know.
#[derive(Serialize)]
pub struct SearchMore {
    rows: String,
    cards: String,
    count: usize,
    has_next: bool,
}

/// `GET /search/more`: the next page of results for the Search page,
/// rendered by the same two partials as the first page. The page
/// used to fetch [`search_page_api`]'s JSON and build each row and
/// card in script, a second copy of the template that had drifted
/// from it (the script's cards had a score breakdown, the template's
/// did not). The JSON endpoint is unchanged for other callers.
pub async fn search_more(
    State(state): State<AppState>,
    Query(params): Query<PageQuery>,
) -> Result<Json<SearchMore>, (axum::http::StatusCode, String)> {
    let Json(response) = search_page_api(State(state), Query(params)).await?;
    Ok(Json(render_more(&response.results, response.has_next)))
}

fn render_more(results: &[nyaa::SearchResult], has_next: bool) -> SearchMore {
    SearchMore {
        rows: SearchRowsPartial { results }.render().unwrap_or_default(),
        cards: SearchCardsPartial { results }.render().unwrap_or_default(),
        count: results.len(),
        has_next,
    }
}

#[utoipa::path(
    post,
    path = "/api/grab",
    tag = "Search",
    summary = "Grab a torrent",
    description = "Send a torrent URL to qBittorrent for download.",
    request_body = GrabForm,
    responses(
        (status = 200, description = "Torrent added", body = serde_json::Value),
        (status = 400, description = "qBittorrent not configured"),
        (status = 500, description = "Failed to add torrent"),
    ),
)]
pub async fn grab_release(
    State(state): State<AppState>,
    Json(form): Json<GrabForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    // A supplied hash has to be a real one (qBittorrent reads `all` as
    // every torrent); see `download_client::normalize_info_hash`.
    let form_hash = match form.info_hash.as_deref().unwrap_or("").trim() {
        "" => String::new(),
        raw => crate::services::download_client::normalize_info_hash(raw).ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "info_hash must be a 40- or 64-character hex info-hash".to_string(),
        ))?,
    };
    // Pin chain: indexer_id (when the result came from a torznab/newznab
    // fan-out) > Nyaa pin (Nyaa-direct results) > default. The manual-
    // search page only invokes `nyaa::search` today, so any form arriving
    // here without `indexer_id` is implicitly Nyaa-direct and routes
    // through the Nyaa pin. Pre-PR-F-followup this always hit the default.
    let resolved = if form.indexer_id.is_some() {
        state.client_for_indexer_with_id(form.indexer_id).await
    } else {
        let cfg = crate::models::config::get_config(&state.db)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        state
            .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
            .await
    };
    let (client, dispatch_client_id) = resolved.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;

    let info_hash = if !form_hash.is_empty() {
        form_hash
    } else {
        crate::services::nyaa::extract_hash(&form.url)
    };
    // Every other grab writes its row before this call
    // (`grabbed_torrents::AheadGrab`). This one cannot: which series
    // the release belongs to is only worked out below, and that can add
    // a series to the library, which must not happen for a release the
    // client then refuses.
    let (_outcome, canonical_id) = client
        .add_torrent_returning_id(&form.url, &info_hash)
        .await
        .map_err(|e| {
            let db = state.db.clone();
            let err_msg = e.clone();
            tokio::spawn(async move {
                logger::error(
                    &db,
                    LogCategory::DownloadClient,
                    "Manual grab failed",
                    &err_msg,
                )
                .await;
            });
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e)
        })?;

    logger::info(
        &state.db,
        LogCategory::Grab,
        "Manual grab sent to download client",
        &form.url,
    )
    .await;

    // Library linkage. Pre-1.7 this was a fire-and-forget spawn that
    // only matched against the existing library via the RSS-style
    // fuzzy title matcher and silently no-op'd on miss. Now resolved
    // synchronously through `library_link::resolve_or_add_series_for_grab`
    // so the response can carry the linked / auto-added series title
    // for the search-page toast. The chain is fuzzy-match → title
    // parse → AL search → AL-ID lookup → auto-add (gated by
    // `config.manual_search_auto_add`, default ON). See module docs.
    //
    // The canonical id is the client-returned hash (BT: equals
    // info_hash; SAB: nzo_id) so post-processing's `list_scoped`
    // matching works for both protocols. Pre-add `info_hash` is only
    // the pre-computed BT shape; SAB grabs would silently never
    // import if we recorded that instead of the returned id.
    let title = form.title.clone().unwrap_or_default();
    let is_batch = form.is_batch.unwrap_or(false);
    let hash = canonical_id.clone();
    let mut link_outcome: Option<crate::services::library_link::LibraryLinkOutcome> = None;
    if !title.is_empty() && !hash.is_empty() {
        let outcome =
            crate::services::library_link::resolve_or_add_series_for_grab(&state, &title, is_batch)
                .await;

        // Apply linkage side effects on the three "linked" branches.
        // Ambiguous / disabled / no-match get logged but produce no
        // grabbed_torrents row — that's the right behavior for the
        // user's "auto-add toggle off" / "AL match too weak" cases.
        match &outcome {
            crate::services::library_link::LibraryLinkOutcome::LinkedExisting {
                series,
                episode_numbers,
            }
            | crate::services::library_link::LibraryLinkOutcome::LinkedByAnilist {
                series,
                episode_numbers,
            }
            | crate::services::library_link::LibraryLinkOutcome::AutoAdded {
                series,
                episode_numbers,
            } => {
                let was_added = matches!(
                    &outcome,
                    crate::services::library_link::LibraryLinkOutcome::AutoAdded { .. }
                );
                let grab_id = crate::models::grabbed_torrents::record_grab(
                    &state.db,
                    &hash,
                    &title,
                    series.id,
                    episode_numbers,
                    is_batch,
                )
                .await
                .ok()
                .flatten();
                // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                if let Some(gid) = grab_id {
                    let _ =
                        crate::models::grabbed_torrents::set_source_url(&state.db, gid, &form.url)
                            .await;
                }
                if let Some(gid) = grab_id {
                    let _ = crate::models::grabbed_torrents::set_download_client(
                        &state.db,
                        gid,
                        Some(dispatch_client_id),
                    )
                    .await;
                    // Issue #118 — fire `Grabbed` for the manual
                    // search-page path. Nyaa-direct (no indexer
                    // attribution); the search page doesn't run a
                    // scoring pass so `score = None`. `client_kind`
                    // pulled from the resolved client handle.
                    crate::services::notifications::emit_grabbed(
                        &state,
                        series.id,
                        episode_numbers.first().copied().unwrap_or(0),
                        &title,
                        None,
                        None,
                        Some(client.sonarr_impl_name().to_string()),
                    )
                    .await;
                }

                // Populate episode_quality_tags so the series page
                // shows each grabbed episode in 'grabbed' state right
                // away (don't wait for post-processing).
                let classification = crate::services::source::classify_release(
                    &state.db,
                    &title,
                    None,
                    Some(crate::services::source::NyaaContext {
                        info_hash: &hash,
                        view_url: "",
                        is_batch,
                    }),
                    Some(crate::services::source::SeriesContext {
                        status: &series.status,
                        season_year: series.season_year,
                        end_year: series.end_year,
                    }),
                )
                .await;
                for ep in episode_numbers {
                    let _ = crate::models::episode_tags::record_grab(
                        &state.db,
                        series.id,
                        *ep,
                        &classification,
                        &title,
                        "",
                        0,
                        is_batch,
                    )
                    .await;
                }

                let action = if was_added {
                    "auto-added series and linked"
                } else {
                    "linked to series"
                };
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab {}: {} ({} ep{})",
                        action,
                        series.title,
                        episode_numbers.len(),
                        if episode_numbers.len() == 1 { "" } else { "s" }
                    ),
                    &title,
                )
                .await;

                // Batch grabs get sibling-series detection via
                // auto_expand at metadata-available time — same path
                // RSS + auto-search use. Skipped when the series's
                // provider_id is negative (Jikan-fallback sentinel,
                // no AL graph to walk). The 180s metadata wait is
                // why this stays in a `tokio::spawn`.
                if is_batch
                    && series.anilist_id > 0
                    && let Some(grab_id) = grab_id
                {
                    let db_expand = state.db.clone();
                    let client_expand = client.clone();
                    let hash_expand = hash.clone();
                    let title_expand = title.clone();
                    let series_id_expand = series.id;
                    let provider_id_expand = series.anilist_id;
                    let ep_list_expand = episode_numbers.clone();
                    let classification_expand = classification.clone();
                    tokio::spawn(async move {
                        let detail = match crate::models::metadata_cache::get_by_provider_id(
                            &db_expand,
                            provider_id_expand,
                        )
                        .await
                        {
                            Ok(Some(row)) => row.detail,
                            _ => return,
                        };
                        let files = match crate::services::download_client::wait_for_files(
                            &*client_expand,
                            &hash_expand,
                            std::time::Duration::from_secs(180),
                        )
                        .await
                        {
                            Ok(files) => files,
                            Err(_) => return,
                        };
                        let filenames: Vec<String> = files.into_iter().map(|f| f.name).collect();
                        let ctx = crate::services::auto_expand::AutoExpandGrabContext {
                            classification: classification_expand,
                            release_group: String::new(),
                            size_bytes: 0,
                        };
                        crate::services::auto_expand::expand_from_files(
                            &db_expand,
                            &filenames,
                            &detail,
                            series_id_expand,
                            &ep_list_expand,
                            grab_id,
                            &title_expand,
                            &ctx,
                        )
                        .await;
                    });
                }
            }
            crate::services::library_link::LibraryLinkOutcome::AmbiguousMatch {
                parsed_title,
                al_title,
            } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not linked: AL match for \"{}\" was ambiguous (\"{}\")",
                        parsed_title, al_title
                    ),
                    &title,
                )
                .await;
            }
            crate::services::library_link::LibraryLinkOutcome::AutoAddDisabled {
                al_title, ..
            } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not auto-added (toggle off): AL match \"{}\"",
                        al_title
                    ),
                    &title,
                )
                .await;
            }
            crate::services::library_link::LibraryLinkOutcome::DetailFetchFailed {
                al_title,
                ..
            } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not linked: AL detail fetch failed for matched series \"{}\"",
                        al_title
                    ),
                    &title,
                )
                .await;
            }
            crate::services::library_link::LibraryLinkOutcome::NoMatch { parsed_title } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not linked: no library or AL match (parsed=\"{}\")",
                        parsed_title.as_deref().unwrap_or("")
                    ),
                    &title,
                )
                .await;
            }
        }

        link_outcome = Some(outcome);
    }

    // Build the response so the frontend toast can surface the
    // linkage outcome with the resolved series title. New `tag()`
    // strings on `LibraryLinkOutcome` MUST be matched in
    // `static/js/search.js` or the toast falls back to "Sent".
    let link_status = link_outcome
        .as_ref()
        .map(|o| o.tag())
        .unwrap_or("not_attempted");
    // Derive the toast's series title from the user's CURRENT
    // `config.title_language` preference, picking from
    // `series.title_english` / `_romaji` / `_native` rather than the
    // `series.title` column (which was frozen in whatever language
    // was active at series-add time and doesn't update on later
    // preference changes). For the AL-only branches the
    // `al_title` was already derived with the current pref inside
    // the resolver, so no second pick is needed there.
    let title_pref = crate::services::library_link::title_language(&state.db).await;
    let series_title: Option<String> = match &link_outcome {
        Some(crate::services::library_link::LibraryLinkOutcome::LinkedExisting {
            series, ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::LinkedByAnilist {
            series, ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::AutoAdded { series, .. }) => {
            let picked = crate::services::library_link::pick_title(
                &title_pref,
                &series.title_english,
                &series.title_romaji,
                &series.title_native,
            );
            // pick_title can return "" only when all three slots are
            // empty — degenerate; fall back to the persisted
            // series.title rather than emitting an empty toast.
            Some(if picked.is_empty() {
                series.title.clone()
            } else {
                picked.to_string()
            })
        }
        Some(crate::services::library_link::LibraryLinkOutcome::AmbiguousMatch {
            al_title,
            ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::AutoAddDisabled {
            al_title,
            ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::DetailFetchFailed {
            al_title,
            ..
        }) => Some(al_title.clone()),
        Some(crate::services::library_link::LibraryLinkOutcome::NoMatch { .. }) | None => None,
    };
    let detail = match &link_outcome {
        Some(crate::services::library_link::LibraryLinkOutcome::AmbiguousMatch {
            parsed_title,
            al_title,
        }) => Some(format!(
            "Parsed \"{}\" matched AL \"{}\" but tokens did not overlap",
            parsed_title, al_title
        )),
        Some(crate::services::library_link::LibraryLinkOutcome::AutoAddDisabled {
            al_title,
            ..
        }) => Some(format!("AL match \"{}\"; auto-add toggle is off", al_title)),
        Some(crate::services::library_link::LibraryLinkOutcome::DetailFetchFailed {
            al_title,
            ..
        }) => Some(format!(
            "Matched AL \"{}\" but detail fetch failed; will retry on next sync",
            al_title
        )),
        Some(crate::services::library_link::LibraryLinkOutcome::NoMatch { parsed_title }) => {
            Some(format!(
                "No library or AL match (parsed=\"{}\")",
                parsed_title.as_deref().unwrap_or("")
            ))
        }
        _ => None,
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "link_status": link_status,
        "series_title": series_title,
        "detail": detail,
        // Canonical id from the download client (BT: info_hash; SAB:
        // nzo_id). The frontend stores it on the Grab button so the
        // post-grab "Cancel" action knows what to delete via
        // /api/downloads/delete. Without this, manual-search SAB
        // grabs (when newznab indexers are wired up to the search
        // page) couldn't cancel — `row.dataset.infoHash` is the
        // pre-add BT hash, useless for SAB queue lookups.
        "hash": canonical_id,
    })))
}

/// Set on `/api/torrents` when some, but not all, download clients
/// failed to list: the percent-encoded notice the Downloads page shows
/// above the rows that did load.
pub const QUEUE_WARNING_HEADER: &str = "x-ryokan-queue-warning";

#[utoipa::path(
    get,
    path = "/api/torrents",
    tag = "Downloads",
    summary = "List active torrents",
    description = "Returns the queue of every configured download client. When one client fails and another answers, the list holds what answered and the `X-Ryokan-Queue-Warning` response header carries a percent-encoded notice naming the client that failed. When no client answers the response is 502 with that notice as its body: an empty list would read as an empty queue.",
    responses(
        (status = 200, description = "Torrent list", body = Vec<crate::services::download_client::DownloadItem>),
        (status = 400, description = "Download client not configured"),
        (status = 502, description = "No download client could be reached"),
    ),
)]
pub async fn get_torrents(State(state): State<AppState>) -> Response {
    // The same loader the server-rendered queue tab uses
    // (`handlers::downloads`), so the page and its poll agree.
    let loaded = crate::handlers::downloads::load_queue(&state).await;
    if loaded.nothing_loaded {
        let status = if state.download_clients.read().await.clients.is_empty() {
            axum::http::StatusCode::BAD_REQUEST
        } else {
            axum::http::StatusCode::BAD_GATEWAY
        };
        return (status, loaded.error).into_response();
    }
    let mut response = Json(loaded.items).into_response();
    if !loaded.error.is_empty()
        && let Ok(value) = axum::http::HeaderValue::from_str(&urlencoding::encode(&loaded.error))
    {
        response.headers_mut().insert(QUEUE_WARNING_HEADER, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[tokio::test]
    async fn a_grab_with_an_info_hash_that_is_not_a_hash_is_refused() {
        // qBittorrent reads `all` as every torrent; it must never reach
        // a client or be stored. Refused before any client is resolved,
        // so the fixture needs none.
        let state = build_test_app_state(in_memory_pool().await, None);
        for bad in ["all".to_string(), "a|b".to_string(), "a".repeat(41)] {
            let res = grab_release(
                State(state.clone()),
                Json(GrabForm {
                    url: "https://nyaa.si/download/1.torrent".into(),
                    title: None,
                    info_hash: Some(bad.clone()),
                    is_batch: None,
                    indexer_id: None,
                }),
            )
            .await;
            match res {
                Err((code, msg)) => {
                    assert_eq!(code, axum::http::StatusCode::BAD_REQUEST, "{bad}");
                    assert!(msg.contains("info_hash"), "{bad}: {msg}");
                }
                Ok(_) => panic!("{bad} was accepted"),
            }
        }
    }
}

#[cfg(test)]
mod form_tests {
    //! The results page renders the search's own options back into the
    //! form, because "Load more" reads the form for the next page.
    use super::*;

    #[test]
    fn the_results_page_keeps_the_search_s_category_filter_and_uploader() {
        let html = SearchTemplate {
            page: "search".to_string(),
            results: Vec::new(),
            query: "frieren".to_string(),
            searched: true,
            has_next: false,
            grab_preview_mode: "batches_only".to_string(),
            title_language: "english".to_string(),
            search_error: String::new(),
            category: "1_2".to_string(),
            filter: "2".to_string(),
            uploader: "Subs\"Please".to_string(),
        }
        .render()
        .expect("search page renders");
        assert!(html.contains(r#"<option value="1_2" selected>"#), "{html}");
        assert!(html.contains(r#"<option value="2" selected>"#), "{html}");
        assert!(!html.contains(r#"<option value="1_0" selected>"#), "{html}");
        // Escaped: an uploader name is typed text.
        assert!(html.contains(r#"value="Subs&#34;Please""#), "{html}");
    }
}

#[cfg(test)]
mod more_tests {
    //! "Load more" answers with the next page already rendered, by the
    //! partials the first page uses. These pin what the page's script
    //! and stylesheet rely on in that markup.
    use super::*;
    use crate::services::scoring::ScoreComponent;

    fn result(title: &str) -> nyaa::SearchResult {
        nyaa::SearchResult {
            match_provenance: None,
            title: title.to_string(),
            link: "https://nyaa.si/view/1".to_string(),
            magnet: "magnet:?xt=urn:btih:abc".to_string(),
            torrent: String::new(),
            size: "1.4 GiB".to_string(),
            size_bytes: 1_503_238_553,
            seeders: 12,
            leechers: 3,
            downloads: 40,
            group: "SubsPlease".to_string(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: false,
            score: 72,
            info_hash: "abc".to_string(),
            score_breakdown: vec![ScoreComponent {
                label: "Seeders".to_string(),
                delta: 12,
                detail: None,
            }],
            upload_date: "2026-11-30 12:34".to_string(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    #[test]
    fn a_page_comes_back_as_rows_and_cards_for_the_same_results() {
        let results = vec![
            result("[SubsPlease] Show - 01"),
            result("[SubsPlease] Show - 02"),
        ];
        let more = render_more(&results, true);
        assert_eq!(more.count, 2);
        assert!(more.has_next);
        assert_eq!(more.rows.matches("<tr").count(), 2);
        assert_eq!(more.cards.matches("class=\"result-card ").count(), 2);

        // What the column sort reads off a row.
        for attr in [
            "data-score=\"72\"",
            "data-size=\"1503238553\"",
            "data-seeders=\"12\"",
            "data-date=\"2026-11-30 12:34\"",
        ] {
            assert!(more.rows.contains(attr), "row lacks {attr}");
        }
        // The date alone in the cell, the full time on hover.
        assert!(
            more.rows
                .contains("title=\"2026-11-30 12:34 UTC\">2026-11-30<")
        );
        // The score with its breakdown, and the batch tag.
        assert!(more.rows.contains("score-badge score-high"));
        assert!(more.rows.contains("sc-delta-pos"));
        assert!(more.rows.contains("tag-batch"));
        // A Grab button carrying the magnet, in the row and in the card.
        let grab = "data-grab-url=\"magnet:?xt=urn:btih:abc\"";
        assert!(more.rows.contains(grab));
        assert!(more.cards.contains(grab));
    }

    #[test]
    fn a_release_title_is_escaped_and_a_script_link_is_dropped() {
        let mut bad = result("<img src=x onerror=alert(1)>");
        bad.link = "javascript:alert(1)".to_string();
        let more = render_more(&[bad], false);
        assert!(!more.rows.contains("<img src=x"));
        assert!(more.rows.contains("&#60;img") || more.rows.contains("&lt;img"));
        assert!(!more.rows.contains("javascript:"));
        assert!(!more.cards.contains("javascript:"));
        assert!(!more.cards.contains("<img src=x"));
    }

    #[test]
    fn an_empty_page_is_empty_markup() {
        let more = render_more(&[], false);
        assert_eq!(more.count, 0);
        assert!(!more.rows.contains("<tr"));
        assert!(!more.cards.contains("result-card"));
    }
}
