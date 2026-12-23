//! Interactive search handlers: scored release lists the person picks
//! from (the table partial or JSON), plus `search_batch_releases`.

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Json, Response},
};
use axum_htmx::HxRequest;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags};
use crate::services::{auto_search, grab_narrowing, logger, progress};

use super::super::reconcile::{
    resolve_error_status, resolve_series_context, resolve_tracked_series,
};
use super::auto_search::{AutoSearchQuery, display_title_for_progress};
use super::grab::{join_running_grab, joins_own_download};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};
use crate::services::group_filter::GroupFilter;

/// One row of the interactive-search table, its display fields computed
/// in Rust so the template stays simple and Askama does the escaping.
struct InteractiveSearchRow {
    result: crate::services::nyaa::SearchResult,
    /// `score-high` (>= 80), `score-mid` (>= 40) or `score-low`. The Search
    /// page's bands (60 / 30) differ on purpose: these are per-series hits,
    /// which score higher.
    score_class: &'static str,
    /// `indexer_name`, or "Nyaa" when empty.
    indexer_display: String,
    /// `scoring::seeders_unknown`: the row shows a dash, not 0.
    seeders_unknown: bool,
    /// `result` as JSON for the Grab button's `data-result`, which the
    /// click handler parses. An unknown seeder count is null in it.
    data_result_json: String,
    /// The episode this row's Grab posts for: the partial's episode in
    /// the per-episode flow, the row's own first wanted episode in the
    /// episode-set flow, `None` in the batch flow.
    grab_episode: Option<i32>,
    /// `E03` / `E05-E06` in the episode-set flow, empty elsewhere.
    episode_label: String,
    /// A batch whose title names no episodes (`[UTW] Angel Beats! [BD]`):
    /// the row says so, and its Grab opens the file picker even when grab
    /// previews are off.
    unnumbered_pack: bool,
    /// The franchise entry that fits this release better
    /// (`services::identify`); the list already sorted it below the
    /// series' own releases.
    looks_like: Option<String>,
    /// Set when automatic grabs would refuse this release (its group, or a
    /// dub); the collector already sank it below the rest.
    group_note: Option<GroupNote>,
}

/// The row tag for a release `GroupFilter` refuses, and the reason its
/// tooltip gives.
struct GroupNote {
    tag: &'static str,
    reason: String,
}

/// Which page asked for the partial. On the Wanted page the Grab buttons
/// carry `data-wanted-grab` / `data-wanted-grab-batch` for `wanted.js`
/// instead of the series page's inline calls, which read series-page
/// globals that do not exist there.
#[derive(Debug, Default, serde::Deserialize)]
pub struct InteractiveOrigin {
    /// `wanted` for the Wanted page; absent or anything else is the
    /// series page.
    #[serde(default)]
    pub from: Option<String>,
}

impl InteractiveOrigin {
    fn wanted(&self) -> bool {
        self.from.as_deref() == Some("wanted")
    }
}

#[derive(Template)]
#[template(path = "partials/series/interactive_search_table.html")]
pub(super) struct InteractiveSearchTablePartial {
    rows: Vec<InteractiveSearchRow>,
    /// Rendered when `rows.is_empty()`. When a source failed the search,
    /// it names that source (`search_failed_response`).
    empty_message: std::borrow::Cow<'static, str>,
    /// What to try next, under the lead.
    empty_hint: std::borrow::Cow<'static, str>,
    /// Wanted-page rendering (`InteractiveOrigin`).
    wanted: bool,
    /// Episode-set flow: render the Episode column.
    show_episode: bool,
}

fn build_interactive_search_partial(
    results: Vec<crate::services::nyaa::SearchResult>,
    grab_episode_number: Option<i32>,
    wanted: bool,
    filter: &GroupFilter,
) -> InteractiveSearchTablePartial {
    let rows = results
        .into_iter()
        .map(|result| {
            let score_class = if result.score >= 80 {
                "score-high"
            } else if result.score >= 40 {
                "score-mid"
            } else {
                "score-low"
            };
            let indexer_display = if result.indexer_name.is_empty() {
                "Nyaa".to_string()
            } else {
                result.indexer_name.clone()
            };
            let seeders_unknown = crate::services::scoring::seeders_unknown(&result);
            let mut data_result = serde_json::to_value(&result).unwrap_or_default();
            if seeders_unknown {
                data_result["seeders"] = serde_json::Value::Null;
            }
            let data_result_json = data_result.to_string();
            let unnumbered_pack =
                result.is_batch && !crate::services::release_title::parse(&result.title).is_batch();
            let looks_like = result
                .match_provenance
                .as_ref()
                .and_then(|p| p.identity.as_ref())
                .filter(|i| i.verdict == crate::services::auto_search::IdentityVerdict::Rival)
                .and_then(|i| i.looks_like())
                .map(str::to_string);
            let group_note = filter
                .check(&result.title, &result.group)
                .err()
                .map(|refusal| GroupNote {
                    tag: refusal.tag(),
                    reason: refusal.reason(&result.group),
                });
            InteractiveSearchRow {
                result,
                score_class,
                indexer_display,
                seeders_unknown,
                data_result_json,
                grab_episode: grab_episode_number,
                episode_label: String::new(),
                unnumbered_pack,
                looks_like,
                group_note,
            }
        })
        .collect();
    let (empty_message, empty_hint) = if grab_episode_number.is_some() {
        (
            "No results found.",
            "Recent episodes can take a while to appear on indexers. A batch search may find a season pack that includes this episode. If the series' releases are named unusually, give it custom query tokens in its Edit dialog.",
        )
    } else {
        (
            "No batch releases found.",
            "Batches usually appear after a season finishes airing. Per-episode searches may still find individual releases.",
        )
    };
    InteractiveSearchTablePartial {
        rows,
        empty_message: empty_message.into(),
        empty_hint: empty_hint.into(),
        wanted,
        show_episode: false,
    }
}

/// A search source, Nyaa or a configured indexer, that failed a query
/// while an interactive search ran.
pub(super) struct FailedSource {
    /// `Nyaa` or the indexer's name.
    name: String,
    error: String,
}

/// The sources that failed while a search ran.
pub(super) struct SearchFailures {
    failed: Vec<FailedSource>,
    /// Another source answered every query, so the empty list is that
    /// source's answer and only the failed ones are unknown.
    others_answered: bool,
}

/// The sources this search asked that failed at or after `started`: Nyaa
/// (when on) and every configured indexer. The collectors keep only the
/// hits, so this is where a failed query shows.
pub(super) async fn search_failures(
    state: &AppState,
    cfg: &config::Config,
    started: std::time::Instant,
    asked: crate::services::nyaa::Asked,
) -> SearchFailures {
    let indexers = state.indexers.read().await.clone();
    let mut failed = Vec::new();
    // With the Nyaa card off no collector asks Nyaa, and a failure on
    // record is the Search page's.
    if cfg.nyaa_enabled
        && let Some(error) = crate::services::nyaa::search_failure_since_for(started, asked)
    {
        failed.push(FailedSource {
            name: "Nyaa".to_string(),
            error,
        });
    }
    failed.extend(
        crate::services::indexers::search_failures_since(started, &indexers)
            .into_iter()
            .map(|f| FailedSource {
                name: f.indexer_name,
                error: f.error,
            }),
    );
    let asked = usize::from(cfg.nyaa_enabled) + indexers.len();
    SearchFailures {
        others_answered: failed.len() < asked,
        failed,
    }
}

/// The answer for an empty list when a source failed while the search
/// ran, which is not "no releases": the table partial naming what failed
/// for the modal (a 200, since htmx does not swap error statuses), a 502
/// for an API caller. Return it before caching, or the outage's empty list
/// is served for five minutes. `None` when the search found something or
/// every source answered.
async fn search_failure_response(
    state: &AppState,
    cfg: &config::Config,
    found_nothing: bool,
    started: std::time::Instant,
    is_htmx: bool,
    wanted: bool,
) -> Option<Result<Response, (StatusCode, String)>> {
    if !found_nothing {
        return None;
    }
    let asked = crate::services::nyaa::Asked::by_person();
    let failures = search_failures(state, cfg, started, asked).await;
    if failures.failed.is_empty() {
        return None;
    }
    Some(search_failed_response(&failures, is_htmx, wanted))
}

/// `A`, `A and B`, `A, B, and C`; past three names, the first two and
/// a count.
fn source_list(names: &[&str]) -> String {
    let mut names: Vec<&str> = names.to_vec();
    names.dedup();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).to_string(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b}, and {c}"),
        [a, b, rest @ ..] => format!("{a}, {b}, and {} other sources", rest.len()),
    }
}

/// An error as a clause of a sentence: no trailing colon or period, and
/// without the log-only parts of an indexer's error (a body excerpt, often
/// HTML, and a 429's `retry_after=Some(30)s`).
fn error_clause(error: &str) -> &str {
    const RATE_LIMITED: &str = "Indexer rate-limited (429)";
    let error = error.trim();
    let error = if error.starts_with(RATE_LIMITED) {
        RATE_LIMITED
    } else if error.starts_with("Indexer returned HTTP ") {
        error.find(": ").map_or(error, |at| &error[..at])
    } else {
        error
    };
    error.trim_end_matches([':', '.']).trim_end()
}

/// The failed sources' errors for the modal. An error shared by several
/// sources (every indexer behind one Prowlarr) is given once, led by
/// their names; Nyaa's errors name Nyaa themselves.
fn failure_detail(failed: &[FailedSource]) -> String {
    let mut by_error: Vec<(&str, Vec<&str>)> = Vec::new();
    for source in failed {
        let error = error_clause(&source.error);
        match by_error.iter_mut().find(|(e, _)| *e == error) {
            Some((_, names)) => names.push(&source.name),
            None => by_error.push((error, vec![&source.name])),
        }
    }
    match by_error.as_slice() {
        [(error, _)] => (*error).to_string(),
        many => many
            .iter()
            .map(|(error, names)| match names.as_slice() {
                [name] if error.starts_with(*name) => (*error).to_string(),
                _ => format!("{}: {error}", source_list(names)),
            })
            .collect::<Vec<_>>()
            .join(". "),
    }
}

/// What an automatic search reports when it found nothing: `nothing`
/// ("no matching release found"), unless a source failed. With no source
/// left that answered, only that failure is known.
pub(super) fn nothing_found(nothing: &str, failures: &SearchFailures) -> String {
    let failed = &failures.failed;
    if failed.is_empty() {
        return nothing.to_string();
    }
    let names: Vec<&str> = failed.iter().map(|f| f.name.as_str()).collect();
    let failed = format!(
        "{} could not be searched ({})",
        source_list(&names),
        failure_detail(failed)
    );
    if failures.others_answered {
        format!("{nothing}, and {failed}")
    } else {
        failed
    }
}

fn search_failed_response(
    failures: &SearchFailures,
    is_htmx: bool,
    wanted: bool,
) -> Result<Response, (StatusCode, String)> {
    let failed = &failures.failed;
    if !is_htmx {
        // Nyaa's errors name Nyaa themselves; an indexer's say only
        // what went wrong.
        let body = failed
            .iter()
            .map(|f| {
                if f.error.starts_with(&f.name) {
                    f.error.clone()
                } else {
                    format!("{}: {}", f.name, f.error)
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err((StatusCode::BAD_GATEWAY, body));
    }
    let names: Vec<&str> = failed.iter().map(|f| f.name.as_str()).collect();
    let next_step = if failures.others_answered {
        "Nothing was found elsewhere. Close this and search again in a moment."
    } else {
        "This is not an empty result: close this and search again in a moment."
    };
    let partial = InteractiveSearchTablePartial {
        rows: Vec::new(),
        empty_message: format!("{} could not be searched.", source_list(&names)).into(),
        empty_hint: format!("{}. {next_step}", failure_detail(failed)).into(),
        wanted,
        show_episode: false,
    };
    partial
        .render()
        .map(|html| Html(html).into_response())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// The episode-set flow's table: one row per release, an Episode
/// column naming the wanted episodes it holds, and a Grab that posts
/// for the first of them (a multi-episode file records the run it
/// names, as the per-episode grab does).
fn build_episode_set_partial(
    hits: Vec<auto_search::EpisodeSetHit>,
    wanted: bool,
    filter: &GroupFilter,
) -> InteractiveSearchTablePartial {
    let rows = hits
        .into_iter()
        .map(|hit| {
            let mut row = build_interactive_search_partial(vec![hit.result], None, wanted, filter)
                .rows
                .pop()
                .expect("one result in, one row out");
            row.episode_label = episode_range_label(&hit.episodes);
            row.grab_episode = hit.episodes.first().copied();
            row
        })
        .collect();
    InteractiveSearchTablePartial {
        rows,
        empty_message: "No single-episode releases found.".into(),
        empty_hint: "Batch releases are left out of this list on purpose. Pick Batch releases at the top to look for a season pack, or search one episode at a time.".into(),
        wanted,
        show_episode: true,
    }
}

/// `E03` for one episode, `E03-E05` for a run, `E03, E07` otherwise.
fn episode_range_label(episodes: &[i32]) -> String {
    match episodes {
        [] => String::new(),
        [one] => format!("E{one:02}"),
        [first, .., last] if (last - first) as usize == episodes.len() - 1 => {
            format!("E{first:02}-E{last:02}")
        }
        many => many
            .iter()
            .map(|e| format!("E{e:02}"))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn render_interactive_partial(
    results: Vec<crate::services::nyaa::SearchResult>,
    grab_episode_number: Option<i32>,
    wanted: bool,
    filter: &GroupFilter,
) -> Result<Response, (StatusCode, String)> {
    let partial = build_interactive_search_partial(results, grab_episode_number, wanted, filter);
    let html = partial
        .render()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Html(html).into_response())
}

/// The release filter for the series an interactive request names: row
/// reads only, never a metadata fetch, so cache hits can afford it. A
/// failed read falls back to the global filter, or none; it only decides
/// the row marks and order.
async fn group_filter_for_request(state: &AppState, request_id: i64) -> GroupFilter {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let row = resolve_tracked_series(&state.db, request_id)
        .await
        .ok()
        .flatten();
    GroupFilter::for_series(&cfg, row.as_ref())
}

/// The per-episode and batch lists' answer: the releases the filter
/// refuses sunk below the rest (again, since a cached list may predate a
/// filter change), then the partial or the JSON list.
fn respond_with_results(
    mut results: Vec<crate::services::nyaa::SearchResult>,
    grab_episode_number: Option<i32>,
    is_htmx: bool,
    wanted: bool,
    filter: &GroupFilter,
) -> Result<Response, (StatusCode, String)> {
    crate::services::group_filter::sink_refused(&mut results, filter);
    if is_htmx {
        render_interactive_partial(results, grab_episode_number, wanted, filter)
    } else {
        Ok(Json(results).into_response())
    }
}

/// Test-only access to the private partial builder.
#[cfg(test)]
pub(super) mod test_helpers {
    pub fn build_partial_for_test(
        results: Vec<crate::services::nyaa::SearchResult>,
        grab_episode_number: Option<i32>,
        wanted: bool,
    ) -> super::InteractiveSearchTablePartial {
        super::build_interactive_search_partial(
            results,
            grab_episode_number,
            wanted,
            &super::GroupFilter::default(),
        )
    }

    pub fn build_filtered_partial_for_test(
        results: Vec<crate::services::nyaa::SearchResult>,
        filter: &super::GroupFilter,
    ) -> super::InteractiveSearchTablePartial {
        super::build_interactive_search_partial(results, Some(1), false, filter)
    }

    pub fn build_episode_set_partial_for_test(
        hits: Vec<crate::services::auto_search::EpisodeSetHit>,
        wanted: bool,
    ) -> super::InteractiveSearchTablePartial {
        super::build_episode_set_partial(hits, wanted, &super::GroupFilter::default())
    }

    pub fn episode_range_label(episodes: &[i32]) -> String {
        super::episode_range_label(episodes)
    }

    /// The answer for a search that Nyaa alone was asked and failed.
    pub fn search_failed_response(
        error: &str,
        is_htmx: bool,
    ) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
        sources_failed_response(&[("Nyaa", error)], false, is_htmx)
    }

    /// The answer for a search these `(source, error)` pairs failed;
    /// `others_answered` when another source answered with nothing.
    pub fn sources_failed_response(
        failed: &[(&str, &str)],
        others_answered: bool,
        is_htmx: bool,
    ) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
        let failures = super::SearchFailures {
            failed: failed
                .iter()
                .map(|(name, error)| super::FailedSource {
                    name: (*name).to_string(),
                    error: (*error).to_string(),
                })
                .collect(),
            others_answered,
        };
        super::search_failed_response(&failures, is_htmx, false)
    }
}

/// `?episodes=3,4,5` for the episode-set search.
#[derive(Debug, Default, serde::Deserialize)]
pub struct EpisodeSetQuery {
    /// Comma-separated episode numbers; anything unparseable or not
    /// positive is dropped.
    #[serde(default)]
    pub episodes: String,
    /// See `InteractiveOrigin::from`.
    #[serde(default)]
    pub from: Option<String>,
}

impl EpisodeSetQuery {
    fn episode_list(&self) -> Vec<i32> {
        let mut eps: Vec<i32> = self
            .episodes
            .split(',')
            .filter_map(|s| s.trim().parse::<i32>().ok())
            .filter(|e| *e > 0)
            .collect();
        eps.sort_unstable();
        eps.dedup();
        eps
    }
}

/// Interactive search for several episodes at once: every release that
/// is not a batch and names one of the episodes, from one series-level
/// sweep. The Wanted page's "Episodes 3-11" entry.
#[utoipa::path(
    get,
    path = "/api/series/{anilist_id}/interactive-search-episodes",
    tag = "Library",
    summary = "Interactive search for a set of episodes",
    description = "One series-level search, filtered to releases that are not batches and whose title names one of the given episodes. Ordered by episode, then score.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episodes" = String, Query, description = "Comma-separated episode numbers, e.g. `3,4,5`"),
        ("from" = Option<String>, Query, description = "Set to `wanted` by the Wanted page; the HTMX partial then carries data attributes for its delegated Grab handlers"),
    ),
    responses(
        (status = 200, description = "Search results", body = Vec<auto_search::EpisodeSetHit>),
        (status = 400, description = "No usable episode numbers"),
        (status = 502, description = "Metadata fetch failed, or nothing was found and Nyaa or an indexer did not answer the search"),
    ),
)]
pub async fn interactive_search_episodes(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Query(q): Query<EpisodeSetQuery>,
    Path(request_id): Path<i64>,
) -> Result<Response, (StatusCode, String)> {
    let episodes = q.episode_list();
    if episodes.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "No episode numbers to search for".to_string(),
        ));
    }
    let wanted = q.from.as_deref() == Some("wanted");

    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();
    let filter = GroupFilter::for_series(&cfg, tracked_row.as_ref());

    let cfs = state.custom_formats.read().await.clone();

    // The 5-minute cache holds the raw results; the episode-set selection
    // is cheap and runs on every hit.
    let mut key_episodes = episodes.clone();
    key_episodes.sort_unstable();
    key_episodes.dedup();
    let cache_key =
        crate::services::interactive_search_cache::Key::EpisodeSet(request_id, key_episodes);
    let hits = match crate::services::interactive_search_cache::get(
        &state.interactive_search_cache,
        cache_key.clone(),
    ) {
        Some(cached) => {
            auto_search::select_episode_set(&state.db, &detail, &cfg, (*cached).clone(), &episodes)
                .await
        }
        None => {
            let started = std::time::Instant::now();
            let results = auto_search::search_episode_set(
                &state.db,
                &detail,
                &cfg,
                &episodes,
                &cfs,
                &state.indexers,
            )
            .await;
            let hits = auto_search::select_episode_set(
                &state.db,
                &detail,
                &cfg,
                results.clone(),
                &episodes,
            )
            .await;
            // Before the cache. Judged on the selected hits: the sources
            // that answered may have returned only packs.
            if let Some(response) =
                search_failure_response(&state, &cfg, hits.is_empty(), started, is_htmx, wanted)
                    .await
            {
                return response;
            }
            crate::services::interactive_search_cache::insert(
                &state.interactive_search_cache,
                cache_key,
                results,
            );
            hits
        }
    };

    if is_htmx {
        let html = build_episode_set_partial(hits, wanted, &filter)
            .render()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html).into_response())
    } else {
        Ok(Json(hits).into_response())
    }
}

/// Search batch releases only for a series (no single-episode grabs).
#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/search-batch",
    tag = "Library",
    summary = "Search for batch releases",
    description = "Search for batch/complete-series torrent releases and grab the best match. A file already in the library is only replaced as an upgrade, and a batch that brings nothing else is not grabbed.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    responses(
        (status = 200, description = "Batch search report", body = auto_search::AutoSearchReport),
        (status = 404, description = "No batch found that brings the series anything"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn search_batch_releases(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Query(q): Query<AutoSearchQuery>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    crate::handlers::grab::outlive_request(search_and_send_batch(state, request_id, q)).await
}

async fn search_and_send_batch(
    state: AppState,
    request_id: i64,
    q: AutoSearchQuery,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    let progress_handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    if let Some(h) = &progress_handle {
        h.emit("start", "info", "Searching for batch release…", None, false)
            .await;
    }

    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let series_id_for_grab = tracked_row.as_ref().map(|s| s.id);

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let cfs = state.custom_formats.read().await.clone();

    if let Some(h) = &progress_handle {
        h.emit(
            "search",
            "info",
            format!("Searching: {}", display_title_for_progress(&detail)),
            None,
            false,
        )
        .await;
    }

    // Filter to batches before picking the best, not after: the top
    // result of a popular show is usually a weekly single episode.
    let search_started = std::time::Instant::now();
    let (best, looked_close) = auto_search::find_best_batch_for_target_with_diag(
        &state.db,
        &detail,
        &cfg,
        &auto_search::SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;

    // Is there a client any result could be sent to? The client itself is
    // resolved per release below, so an NZB goes to SABnzbd.
    if let Err(why) = crate::services::upgrade::grab_routes(&state, &cfg).await {
        if let Some(h) = &progress_handle {
            h.emit("error", "error", &why, None, true).await;
        }
        return Err((axum::http::StatusCode::BAD_REQUEST, why));
    }

    match best {
        None => {
            // As on the episode path: name batches the title gate turned
            // away.
            let message = match looked_close.describe("batch release") {
                Some(message) => message,
                None => {
                    let asked = crate::services::nyaa::Asked::Automatically;
                    let failures = search_failures(&state, &cfg, search_started, asked).await;
                    nothing_found("No batch release found", &failures)
                }
            };
            if let Some(h) = &progress_handle {
                h.emit("done", "warn", &message, None, true).await;
            }
            Err((axum::http::StatusCode::NOT_FOUND, message))
        }
        Some(result) => {
            // The client downloading it already, else the indexer's client
            // pin, or the Nyaa card's client.
            let route = state
                .client_for_grab(
                    &result.info_hash,
                    result.indexer_id,
                    cfg.nyaa_download_client_id,
                )
                .await;
            let (qbit, dispatch_client_id) = match route {
                Ok(route) => route,
                Err(why) => {
                    if let Some(h) = &progress_handle {
                        h.emit("error", "error", &why, None, true).await;
                    }
                    return Err((axum::http::StatusCode::BAD_REQUEST, why));
                }
            };
            // A pack of a franchise's films or seasons is narrowed to this
            // entry's files, as on the other grab paths. The `.torrent`
            // link then goes first: it carries the file list.
            let wants_selective =
                grab_narrowing::narrows_to_series(&*qbit, &result.info_hash, &detail);
            let url = if wants_selective && !result.torrent.is_empty() {
                result.torrent.clone()
            } else if !result.magnet.is_empty() {
                result.magnet.clone()
            } else {
                result.torrent.clone()
            };
            if url.is_empty() {
                if let Some(h) = &progress_handle {
                    h.emit(
                        "error",
                        "error",
                        "No magnet/torrent URL for batch release",
                        None,
                        true,
                    )
                    .await;
                }
                return Err((
                    axum::http::StatusCode::BAD_GATEWAY,
                    "No magnet/torrent URL for batch release".to_string(),
                ));
            }
            let classification = crate::services::source::classify_release(
                &state.db,
                &result.title,
                Some(&result.resolution),
                Some(crate::services::source::NyaaContext {
                    info_hash: &result.info_hash,
                    view_url: &result.link,
                    is_batch: result.is_batch,
                }),
                Some(crate::services::source::SeriesContext {
                    status: &detail.status,
                    season_year: detail.season_year,
                    end_year: detail.end_year,
                }),
            )
            .await;
            // Every covered episode gets its tag row at grab time. A title
            // with no range falls back to the series' episode count.
            let ep_nums = match series_id_for_grab {
                Some(sid) => grab_episode_list(
                    &result.title,
                    &GrabSeries::load(&state.db, sid)
                        .await
                        .with_episode_count(detail.episodes),
                    GrabFor::Whole,
                    true,
                ),
                None => Vec::new(),
            };
            if let Some(series) = &tracked_row
                && let Some(refusal) = no_file_of_it_lands(
                    &state,
                    &cfg,
                    &cfs,
                    series,
                    &result,
                    &classification,
                    &ep_nums,
                )
                .await
            {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!("Batch not grabbed: {}", result.title),
                    &format!("It has no missing episode, and it {refusal}"),
                )
                .await;
                let why = if refusal.rejection
                    == crate::services::source::UpgradeRejection::PrivateTracker
                {
                    "It has no episode you're missing. It has an upgrade for the ones you have, but it is from a private tracker, and Upgrades from private trackers is off for this series."
                } else {
                    "It has no episode you're missing and no upgrade for the ones you have."
                };
                let message = format!(
                    "The best batch found is {}. {why} To take it anyway, use Pick a batch release.",
                    result.title
                );
                if let Some(h) = &progress_handle {
                    h.emit("done", "warn", &message, None, true).await;
                }
                return Err((axum::http::StatusCode::NOT_FOUND, message));
            }
            if let Some(h) = &progress_handle {
                h.emit(
                    "grab",
                    "info",
                    format!("Grabbing {}", result.title),
                    None,
                    false,
                )
                .await;
            }
            crate::handlers::grab::end_own_grab_if_lost(
                &state.db,
                &*qbit,
                dispatch_client_id,
                series_id_for_grab,
                &result.info_hash,
            )
            .await;
            // The row first, then the client (`AheadGrab`).
            let ahead = match series_id_for_grab {
                Some(sid) => {
                    crate::models::grabbed_torrents::AheadGrab::write(
                        &state.db,
                        crate::models::grabbed_torrents::GrabAhead {
                            hash: &result.info_hash,
                            torrent_name: &result.title,
                            series_id: sid,
                            is_batch: result.is_batch,
                            download_client_id: Some(dispatch_client_id),
                            source_url: &url,
                            automatic: false,
                            indexer_id: result.indexer_id,
                            usenet_post: result.usenet.as_ref(),
                        },
                    )
                    .await
                }
                None => crate::models::grabbed_torrents::AheadGrab::none(&state.db),
            }
            .found_by_batch_search()
            .await;
            // Removed while the search ran: nothing could record the grab.
            if ahead.series_gone() {
                let message = "This series is no longer in the library.".to_string();
                if let Some(h) = &progress_handle {
                    h.emit("done", "warn", &message, None, true).await;
                }
                return Err((axum::http::StatusCode::NOT_FOUND, message));
            }
            let joins_own =
                match joins_own_download(&state.db, &ahead, &result.info_hash, series_id_for_grab)
                    .await
                {
                    Ok(joins_own) => joins_own,
                    Err((status, message)) => {
                        if let Some(h) = &progress_handle {
                            h.emit("done", "warn", &message, None, true).await;
                        }
                        return Err((status, message));
                    }
                };
            let wants_selective = wants_selective && !joins_own;
            let added = match grab_narrowing::add(
                &state.db,
                &*qbit,
                &ahead,
                &url,
                &result.info_hash,
                &result.title,
                wants_selective.then_some(&detail),
            )
            .await
            {
                Ok(added) => added,
                Err(e) => {
                    ahead.refused().await;
                    if let Some(h) = &progress_handle {
                        let h = h.clone();
                        let err = e.clone();
                        tokio::spawn(async move {
                            h.emit(
                                "error",
                                "error",
                                "qBittorrent rejected the torrent",
                                Some(err),
                                true,
                            )
                            .await;
                        });
                    }
                    return Err((axum::http::StatusCode::BAD_GATEWAY, e));
                }
            };
            let effective_hash = added.hash.clone();
            let tier_label = classification.label();
            logger::info(
                &state.db,
                LogCategory::Grab,
                &format!("Grabbed batch: {}", result.title),
                &format!(
                    "group={}, score={}, tier={}{}{}",
                    result.group,
                    result.score,
                    tier_label,
                    added.log_suffix(),
                    crate::services::auto_search::MatchProvenance::log_suffix(
                        result.match_provenance.as_ref()
                    )
                ),
            )
            .await;
            if let Some(sid) = series_id_for_grab {
                let (grab_id, not_saved) = match ahead
                    .sent(
                        &effective_hash,
                        &result.title,
                        sid,
                        &ep_nums,
                        result.is_batch,
                    )
                    .await
                {
                    Ok(id) => (id, None),
                    Err(e) => (None, Some(e)),
                };
                added
                    .recorded(&state.db, &qbit, grab_id, &result.title, &detail)
                    .await;
                // As in `grab::grab_batch_result`: an OK has a grab
                // behind it.
                if grab_id.is_none()
                    && let Err((status, message)) = join_running_grab(
                        &state.db,
                        &effective_hash,
                        sid,
                        &ep_nums,
                        crate::models::grabbed_torrents::ChosenBy::BatchSearch,
                        not_saved,
                    )
                    .await
                {
                    if let Some(h) = &progress_handle {
                        h.emit("done", "warn", &message, None, true).await;
                    }
                    return Err((status, message));
                }
                // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                if let Some(gid) = grab_id {
                    let _ =
                        crate::models::grabbed_torrents::set_source_url(&state.db, gid, &url).await;
                }
                // So a later delete goes to the client that took the add.
                if let Some(gid) = grab_id {
                    let _ = crate::models::grabbed_torrents::set_download_client(
                        &state.db,
                        gid,
                        Some(dispatch_client_id),
                    )
                    .await;
                    // The source indexer's seed rules, as on every grab
                    // path.
                    crate::services::download_client::stamp_seed_rules(
                        &state.db,
                        &*qbit,
                        gid,
                        &effective_hash,
                        result.indexer_id,
                    )
                    .await;
                    let indexer = crate::services::notifications::resolve_indexer_name(
                        &state,
                        result.indexer_id,
                    )
                    .await;
                    crate::services::notifications::emit_grabbed(
                        &state,
                        sid,
                        ep_nums.first().copied().unwrap_or(0),
                        &result.title,
                        indexer,
                        Some(result.score),
                        Some(qbit.sonarr_impl_name().to_string()),
                    )
                    .await;
                }
                for ep_num in &ep_nums {
                    let _ = episode_tags::record_grab_with_match(
                        &state.db,
                        sid,
                        *ep_num,
                        &classification,
                        &result.title,
                        &result.group,
                        result.size_bytes,
                        result.is_batch,
                        result.match_provenance.as_ref(),
                    )
                    .await;
                }
            } else {
                added
                    .recorded(&state.db, &qbit, None, &result.title, &detail)
                    .await;
            }
            if let Some(h) = &progress_handle {
                h.emit(
                    "done",
                    "success",
                    "Batch grabbed",
                    Some(format!("{} ({})", result.title, tier_label)),
                    true,
                )
                .await;
            }
            Ok(Json(auto_search::AutoSearchReport {
                notes: Vec::new(),
                grabbed: vec![auto_search::AutoSearchHit {
                    target_label: "Batch".to_string(),
                    release_title: result.title,
                    release_group: result.group,
                    quality_tier: tier_label,
                    url,
                    score: result.score,
                }],
                skipped: vec![],
                quality_profile: cfg.quality_profile,
                cancelled: false,
            }))
        }
    }
}

/// Whether the import would land no file of the batch the button found
/// (`upgrade::brings_nothing`), so it is not worth its download. Read off the
/// release's name and page, as every automatic search does. Without
/// post-processing nothing is imported, and the download is all there is.
/// The private tracker is the reason only of a batch that has an upgrade.
async fn no_file_of_it_lands(
    state: &AppState,
    cfg: &config::Config,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    series: &crate::models::series::Series,
    result: &crate::services::nyaa::SearchResult,
    classification: &crate::services::source::ClassificationResult,
    ep_nums: &[i32],
) -> Option<crate::services::upgrade::CoverageRefusal> {
    if !cfg.post_processing_enabled || cfg.media_root.is_empty() {
        return None;
    }
    let files = crate::services::library_root::held_files(
        &state.db,
        cfg,
        series.id,
        &series.folder_name,
        i64::from(series.episodes.unwrap_or(0)),
    )
    .await
    .files;
    let present = files.present_episodes();
    if ep_nums.is_empty() || !ep_nums.iter().all(|ep| present.contains(ep)) {
        return None;
    }
    let classification = crate::services::source::ask_page_of_guessed_bluray(
        &state.db,
        classification.clone(),
        &result.info_hash,
        &result.link,
    )
    .await;
    let private_trackers = if series.allow_pt_upgrades {
        std::collections::HashSet::new()
    } else {
        crate::services::indexers::private_tracker_ids(&state.indexers).await
    };
    let mut context = crate::services::upgrade::CoverageContext {
        policy: &crate::services::source::UpgradePolicy::from_config(cfg),
        cfs,
        quality_tags: &episode_tags::get_for_series(&state.db, series.id)
            .await
            .unwrap_or_default(),
        disk_files: &files.present(),
        releases: &crate::services::upgrade::GrabbedReleases::read(&state.db, series.id).await,
        unclear: &files.unclear_episodes(),
        downloading: &std::collections::HashSet::new(),
        series_allows_upgrades: series.allow_upgrades,
        private_tracker_blocked: false,
    };
    crate::services::upgrade::brings_nothing(&context, ep_nums, &classification, result).or_else(
        || {
            context.private_tracker_blocked = result
                .indexer_id
                .is_some_and(|id| private_trackers.contains(&id));
            crate::services::upgrade::brings_nothing(&context, ep_nums, &classification, result)
        },
    )
}

/// Interactive search: return all scored candidates for an episode without grabbing.
#[utoipa::path(
    get,
    path = "/api/series/{anilist_id}/interactive-search/{episode_number}",
    tag = "Library",
    summary = "Interactive episode search",
    description = "Search Nyaa for all available releases of a specific episode, returning scored results for manual selection.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number to search for"),
        ("from" = Option<String>, Query, description = "Set to `wanted` by the Wanted page; the HTMX partial then carries data attributes for its delegated Grab handlers instead of the series page's inline calls"),
    ),
    responses(
        (status = 200, description = "Search results", body = Vec<crate::services::nyaa::SearchResult>),
        (status = 502, description = "Metadata fetch failed, or nothing was found and Nyaa or an indexer did not answer the search"),
    ),
)]
pub async fn interactive_search_episode(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Query(origin): Query<InteractiveOrigin>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
) -> Result<Response, (StatusCode, String)> {
    // 5-minute cache so reopening the modal doesn't hit Nyaa again.
    // Interactive search only.
    let cache_key =
        crate::services::interactive_search_cache::Key::Episode(request_id, episode_number);
    if let Some(cached) = crate::services::interactive_search_cache::get(
        &state.interactive_search_cache,
        cache_key.clone(),
    ) {
        let cached_vec: Vec<_> = (*cached).clone();
        let filter = group_filter_for_request(&state, request_id).await;
        return respond_with_results(
            cached_vec,
            Some(episode_number),
            is_htmx,
            origin.wanted(),
            &filter,
        );
    }

    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let cfs = state.custom_formats.read().await.clone();

    // Single for single-entry media, as in `auto_search_episode`.
    let target = auto_search::SearchTarget::for_episode(&detail, episode_number);
    let started = std::time::Instant::now();
    let mut results = auto_search::find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        false,
        &cfs,
        &state.indexers,
    )
    .await;
    // Before the cache: an outage's empty list would otherwise be
    // served for the next five minutes.
    if let Some(response) = search_failure_response(
        &state,
        &cfg,
        results.is_empty(),
        started,
        is_htmx,
        origin.wanted(),
    )
    .await
    {
        return response;
    }

    // These results have only the title's source tokens; the group table
    // labels a silent title (SubsPlease as WEB-DL, VCB-Studio as BluRay).
    crate::services::nyaa::enrich_results_with_group_map(&state.db, &mut results).await;

    crate::services::interactive_search_cache::insert(
        &state.interactive_search_cache,
        cache_key,
        results.clone(),
    );
    let filter = GroupFilter::for_series(&cfg, tracked_row.as_ref());
    respond_with_results(
        results,
        Some(episode_number),
        is_htmx,
        origin.wanted(),
        &filter,
    )
}

/// Interactive batch search: every scored batch candidate, from the same
/// query sweep as the automatic batch search.
#[utoipa::path(
    get,
    path = "/api/series/{anilist_id}/interactive-search-batch",
    tag = "Library",
    summary = "Interactive batch search",
    description = "Search Nyaa for batch/complete releases of a series, returning scored results for manual selection.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("from" = Option<String>, Query, description = "Set to `wanted` by the Wanted page; the HTMX partial then carries data attributes for its delegated Grab handlers instead of the series page's inline calls"),
    ),
    responses(
        (status = 200, description = "Batch search results", body = Vec<crate::services::nyaa::SearchResult>),
        (status = 502, description = "Metadata fetch failed, or nothing was found and Nyaa or an indexer did not answer the search"),
    ),
)]
pub async fn interactive_search_batches(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Query(origin): Query<InteractiveOrigin>,
    Path(request_id): Path<i64>,
) -> Result<Response, (StatusCode, String)> {
    // 5-minute cache, as in `interactive_search_episode`.
    let cache_key = crate::services::interactive_search_cache::Key::Batch(request_id);
    if let Some(cached) = crate::services::interactive_search_cache::get(
        &state.interactive_search_cache,
        cache_key.clone(),
    ) {
        let cached_vec: Vec<_> = (*cached).clone();
        let filter = group_filter_for_request(&state, request_id).await;
        return respond_with_results(cached_vec, None, is_htmx, origin.wanted(), &filter);
    }

    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let cfs = state.custom_formats.read().await.clone();

    let started = std::time::Instant::now();
    let mut results = auto_search::collect_scored_batches_for_target(
        &state.db,
        &detail,
        &cfg,
        &auto_search::SearchTarget::Single,
        &cfs,
        &state.indexers,
        auto_search::BatchList::Interactive,
    )
    .await;
    if let Some(response) = search_failure_response(
        &state,
        &cfg,
        results.is_empty(),
        started,
        is_htmx,
        origin.wanted(),
    )
    .await
    {
        return response;
    }

    crate::services::nyaa::enrich_results_with_group_map(&state.db, &mut results).await;

    crate::services::interactive_search_cache::insert(
        &state.interactive_search_cache,
        cache_key,
        results.clone(),
    );
    let filter = GroupFilter::for_series(&cfg, tracked_row.as_ref());
    respond_with_results(results, None, is_htmx, origin.wanted(), &filter)
}
