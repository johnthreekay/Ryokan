//! Interactive search handlers — the user-driven counterparts to the
//! auto-search pipeline. Each endpoint takes a query, scores Nyaa
//! results, and returns them as JSON (no automatic grab decision —
//! the user picks which release to grab).
//!
//! `search_batch_releases` is here too, even though it returns batch-
//! flavored results: it shares the per-series search shape with the
//! single-episode interactive search and is gated on the same caller
//! permissions, so it sits closer to the per-episode interactive
//! handlers than to the auto-search pipeline.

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
use crate::services::{auto_search, logger, progress};

use super::super::reconcile::{
    resolve_error_status, resolve_series_context, resolve_tracked_series,
};
use super::auto_search::{AutoSearchQuery, display_title_for_progress};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};
use crate::services::group_filter::GroupFilter;

/// Pre-computed display fields for one row in the interactive-search
/// table. Mirrors the AL-search migration's `SearchResultRow` shape:
/// title-language picking and JSON-in-attribute payload built in Rust
/// so the Askama template stays simple and Askama auto-escape replaces
/// the prior hand-rolled `escHtml` / `escAttr` calls in JS.
struct InteractiveSearchRow {
    result: crate::services::nyaa::SearchResult,
    /// `"score-high"`, `"score-mid"`, or `"score-low"` — same thresholds
    /// (>=80 / >=40 / else) the JS used at
    /// `series_interactive_search.js::renderInteractiveResults`. The
    /// `r.score >= 60` cutoff in `templates/search.html` is a different
    /// surface (manual Nyaa search) and isn't shared here on purpose;
    /// interactive search shows scored hits per series, where the band
    /// boundaries shift higher.
    score_class: &'static str,
    /// `indexer_name` falls back to "Nyaa" when empty so the column
    /// always renders a source attribution.
    indexer_display: String,
    /// Pre-serialized JSON of `result`. Embedded into the Grab button's
    /// `data-result` attribute; the JS click handler reads it via
    /// `JSON.parse(btn.dataset.result)` instead of the previous
    /// module-scope `_isearchResults[idx]` array, so the rendered DOM
    /// is the source of truth for grab metadata.
    data_result_json: String,
    /// The episode this row's Grab posts for: the partial's episode in
    /// the per-episode flow, the row's own first wanted episode in the
    /// episode-set flow, `None` in the batch flow.
    grab_episode: Option<i32>,
    /// `E03` / `E05-E06` in the episode-set flow, empty elsewhere.
    episode_label: String,
    /// Offered as a batch although its title names nothing of what it
    /// holds (`[UTW] Angel Beats! [BD]`, the batch collector's
    /// `BatchList::Interactive`): the row says so, and its Grab opens the
    /// file picker even when grab previews are off.
    unnumbered_pack: bool,
    /// The franchise entry that fits this release better
    /// (`services::identify`, a rival the interactive list keeps): the
    /// row says so, and the score line already sorted it below the
    /// series' own releases.
    looks_like: Option<String>,
    /// #330 — Set when the series' group filter refuses this release's
    /// group: automatic grabs skip it, and the collector already sank it
    /// below the releases they would take.
    group_note: Option<GroupNote>,
}

/// The row tag for a release the group filter refuses, and the reason
/// its tooltip gives.
struct GroupNote {
    tag: &'static str,
    reason: String,
}

/// Which page asked for the partial. The Wanted page renders the same
/// table, but its Grab buttons carry `data-wanted-grab` /
/// `data-wanted-grab-batch` for `wanted.js`'s delegated handlers instead
/// of the series page's inline `grabInteractiveResult` calls, which read
/// series-page globals (`SD`, the episode rows) that do not exist there.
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
    /// Rendered when `rows.is_empty()`. Per-episode shows "No results
    /// found."; batch shows "No batch releases found." — matches the
    /// pre-migration JS copy verbatim. When a source failed the search,
    /// the message names that source instead (`search_failed_response`).
    empty_message: std::borrow::Cow<'static, str>,
    /// Direction line under the lead — what to try next, in the same
    /// voice as the calendar's empty state. An empty result with no
    /// next step is a dead end.
    empty_hint: std::borrow::Cow<'static, str>,
    /// Wanted-page rendering: data attributes on the Grab buttons, no
    /// inline handlers. See `InteractiveOrigin`.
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
            let data_result_json = serde_json::to_string(&result).unwrap_or_else(|_| "{}".into());
            let unnumbered_pack =
                result.is_batch && !crate::services::release_title::parse(&result.title).is_batch();
            let looks_like = result
                .match_provenance
                .as_ref()
                .and_then(|p| p.identity.as_ref())
                .filter(|i| i.verdict == crate::services::auto_search::IdentityVerdict::Rival)
                .and_then(|i| i.looks_like())
                .map(str::to_string);
            let group_note = filter.check(&result.group).err().map(|refusal| GroupNote {
                tag: refusal.tag(),
                reason: refusal.reason(&result.group),
            });
            InteractiveSearchRow {
                result,
                score_class,
                indexer_display,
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

/// The sources this search asked that failed at or after `started`:
/// Nyaa (`nyaa::search_failure_since_for` the search's `asked`, when the
/// built-in search is on)
/// and every configured indexer (`indexers::search_failures_since`).
/// The collectors keep only the hits, so this is where a failed query
/// shows.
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

/// What an interactive search answers when its list is empty *and* a
/// source failed while it ran: the list is empty because Nyaa or an
/// indexer did not answer, which is not "no releases". The modal gets
/// the table partial naming what failed (a 200, since error statuses
/// are not swapped), an API caller a 502. The caller returns this
/// before it caches: an outage's empty list would otherwise be served
/// for the next five minutes. `None` when the search found something
/// or every source answered every query. A list that has rows is shown
/// and cached as it is, whatever failed beside it.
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

/// An error as a clause of a sentence: no trailing colon or period
/// (`Indexer returned HTTP 502 Bad Gateway: ` with an empty body), and
/// without what an indexer's error carries for the log: an excerpt of
/// the response body, which is often an HTML page, and a 429's wait as
/// `retry_after=Some(30)s`.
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

/// The failed sources' errors for the modal. One error is given once,
/// whoever shares it (every indexer behind one Prowlarr that is down
/// fails alike); different errors are each led by their sources, except
/// one that names its source itself, as Nyaa's do.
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

/// #330 — The group filter for the series an interactive request names:
/// two short row reads (`resolve_tracked_series`), never a metadata
/// fetch, so the cache-hit paths can afford it. A failed read is the
/// global filter alone, or none; it only decides the row marks and order.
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

/// The per-episode and batch lists' answer: the releases the group
/// filter refuses sunk below the rest (again, since a cached list was
/// ordered under the filter of five minutes ago), then the partial or
/// the JSON list.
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

/// Test-only seam for the partial builder. The underlying fn + struct
/// are private to this module so callers in `tests/mod.rs` can't see
/// them; this re-exports them under `cfg(test)` without leaking into
/// production builds.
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

    // The same 5-minute cache as the other two interactive searches,
    // over the raw results (the sweep plus the per-episode probes);
    // the episode-set selection is cheap and runs on every hit.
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
            // Before the cache: an outage's empty list would otherwise
            // be served for the next five minutes. Judged on the hits,
            // the list the user sees: the sources that did answer may
            // have returned only packs.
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
    description = "Search for batch/complete-series torrent releases and grab the best match.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    responses(
        (status = 200, description = "Batch search report", body = auto_search::AutoSearchReport),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn search_batch_releases(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Query(q): Query<AutoSearchQuery>,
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

    // Pick the best *batch* — filtering to is_batch pre-selection instead
    // of post-selection. The old code called find_best_for_target and
    // post-filtered, which returned None whenever the top-scored result
    // was a single-episode weekly release (i.e. almost every popular show
    // with active weekly seeders).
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

    // Up-front "any client configured?" check: is there a client any
    // result could be sent to (`upgrade::grab_routes`; a torrent default
    // alone used to be asked for, which refused a setup with SABnzbd
    // only). The per-release client resolution lives below in the
    // `Some(result)` arm so a newznab (NZB) result from a SAB-pinned
    // indexer routes to SAB instead of the torrent default — see
    // `auto_search.rs` for the same fix.
    if crate::services::upgrade::grab_routes(&state, &cfg)
        .await
        .is_empty()
    {
        if let Some(h) = &progress_handle {
            let h = h.clone();
            tokio::spawn(async move {
                h.emit(
                    "error",
                    "error",
                    "Download client not configured",
                    None,
                    true,
                )
                .await;
            });
        }
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Download client not configured".to_string(),
        ));
    }

    match best {
        None => {
            // Same hint as the episode path: a batch the exact title
            // gate turned away is worth telling the user about (an
            // alternate title on the series page admits a loose name; a
            // batch that fit another entry better is named as such).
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
            // Per-release client routing: resolve through the indexer
            // pin so an NZB result from a newznab (SAB-pinned)
            // indexer dispatches to SAB, not to the torrent default,
            // and a Nyaa result goes to the Nyaa card's client.
            // Mirrors `run_auto_search_targets_with_upgrades` and the
            // manual-grab handler in `grab.rs`.
            let (qbit, dispatch_client_id) = match state
                .client_for_release_with_id(result.indexer_id, cfg.nyaa_download_client_id)
                .await
            {
                Some(pair) => pair,
                None => {
                    if let Some(h) = &progress_handle {
                        let h = h.clone();
                        tokio::spawn(async move {
                            h.emit(
                                "error",
                                "error",
                                "No download client configured for this indexer",
                                None,
                                true,
                            )
                            .await;
                        });
                    }
                    return Err((
                        axum::http::StatusCode::BAD_REQUEST,
                        "No download client configured for this indexer".to_string(),
                    ));
                }
            };
            let url = if !result.magnet.is_empty() {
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
            // The row first, then the client (`AheadGrab`): a process
            // that dies between the two leaves a grab that is found
            // again, not a download nobody knows about.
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
                        },
                    )
                    .await
                }
                None => crate::models::grabbed_torrents::AheadGrab::none(&state.db),
            };
            // Removed while the search ran: nothing could record the grab.
            if ahead.series_gone() {
                let message = "This series is no longer in the library.".to_string();
                if let Some(h) = &progress_handle {
                    h.emit("done", "warn", &message, None, true).await;
                }
                return Err((axum::http::StatusCode::NOT_FOUND, message));
            }
            // The id the client knows the download by: the info hash for
            // a torrent, SABnzbd's `nzo_id` for an NZB (which has no
            // hash). `add_torrent` drops it, and a Usenet batch was
            // recorded under an empty id and marked removed.
            let added = qbit.add_torrent_returning_id(&url, &result.info_hash).await;
            let effective_hash = match &added {
                Ok((_, id)) => id.clone(),
                Err(_) => String::new(),
            };
            if let Err(e) = added {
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
            let tier_label = classification.label();
            logger::info(
                &state.db,
                LogCategory::Grab,
                &format!("Grabbed batch: {}", result.title),
                &format!(
                    "group={}, score={}, tier={}{}",
                    result.group,
                    result.score,
                    tier_label,
                    crate::services::auto_search::MatchProvenance::log_suffix(
                        result.match_provenance.as_ref()
                    )
                ),
            )
            .await;
            if let Some(sid) = series_id_for_grab {
                // Episode list from the batch title so every covered
                // episode gets a per-episode `episode_quality_tags` row at
                // grab time, not just at post-processing time. Without
                // this the UI shows UNKNOWN for every episode of a
                // freshly-grabbed batch — and if the user has
                // post-processing disabled the rows never get created at
                // all. Same helper as every grab path
                // (`grab_commit::grab_episode_list`): series-relative, and
                // a title with no range (e.g. "Jellyfish Can't Swim in the
                // Night") falls back to the series' episode count, capped
                // at 1000.
                let ep_nums = grab_episode_list(
                    &result.title,
                    &GrabSeries::load(&state.db, sid)
                        .await
                        .with_episode_count(detail.episodes),
                    GrabFor::Whole,
                    true,
                );
                let grab_id = ahead
                    .sent(
                        &effective_hash,
                        &result.title,
                        sid,
                        &ep_nums,
                        result.is_batch,
                    )
                    .await
                    .ok()
                    .flatten();
                // As in `grab::grab_batch_result`: an OK has a grab
                // behind it.
                if grab_id.is_none()
                    && crate::models::grabbed_torrents::join_pending_grab(
                        &state.db,
                        &effective_hash,
                        sid,
                        &ep_nums,
                        true,
                    )
                    .await
                    .is_none()
                {
                    let message =
                        "This release is already downloading for another series.".to_string();
                    if let Some(h) = &progress_handle {
                        h.emit("done", "warn", &message, None, true).await;
                    }
                    return Err((axum::http::StatusCode::CONFLICT, message));
                }
                // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                if let Some(gid) = grab_id {
                    let _ =
                        crate::models::grabbed_torrents::set_source_url(&state.db, gid, &url).await;
                }
                // Stamp the resolved download_client_id on the grab
                // row so per-grab delete routing
                // (`state.resolve_grab_client`) sends the eventual
                // delete to the same client that received the add.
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
                    // Issue #118 — fire `Grabbed` on the interactive
                    // batch auto-grab path. Same context shape as
                    // auto_search (indexer + score + client_kind).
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
    // 5-minute TTL cache so rapid reloads of the picker modal during
    // UI iteration don't hammer Nyaa. Scope-limited to interactive
    // search only; auto-search / RSS / manual grabs still go direct.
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

    // Same single-entry collapse as auto_search_episode — the interactive
    // picker otherwise returns zero results for movies.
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

    // Layer 3 (group-map) enrichment. Auto-search already runs the full
    // source pipeline so its classification is complete, but the interactive
    // picker shows results straight from nyaa::parse_results where only
    // Layer 1 (filename tokens) has fired. Filling source via the
    // group table here is what lets SubsPlease releases label as WEB-DL
    // and VCB-Studio as BluRay when the filename alone is silent.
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

/// Interactive batch search: return all scored batch candidates so the user
/// can pick one. Uses the same query sweep as the auto batch search
/// (`find_best_batch_for_target`) so the interactive and auto paths surface
/// the same candidate pool — the only difference is that this returns every
/// hit instead of picking the top.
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
    // 5-minute TTL cache — see interactive_search_episode for rationale.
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
