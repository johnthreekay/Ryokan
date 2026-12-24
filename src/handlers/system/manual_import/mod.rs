//! Manual import wizard.
//!
//! `GET /library/import` renders the wizard: the start form when no
//! session is in the URL, the scanning / failed states while the
//! preview job runs, and the per-series preview once it is ready.
//! `POST /library/import` validates the start form and kicks off
//! `services::manual_import::start_preview`, then redirects to the
//! session URL. The override controls on each preview card post to
//! `/library/import/{session}/group/{idx}` and get the re-rendered
//! card back (HTMX) or a redirect to the page (plain form POST).
//!
//! All filesystem and AniList work lives in `services::manual_import`;
//! this module shapes the session for the templates and maps actions.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use askama::Template;
use axum::{
    Form,
    extract::{Path, Query, RawQuery, State},
    response::{Html, IntoResponse, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use crate::AppState;
use crate::handlers::responses::htmx_aware_redirect;
use crate::models::monitoring::MonitorChoice;
use crate::models::{config, series};
use crate::services::anilist::AnimeEntry;
use crate::services::manual_import::{
    self, ImportMode, ImportOptions, ImportReport, ImportSession, SessionStatus,
    import::{import_progress_id, start_import},
    preview::{self, FileView, GroupCounts, GroupView, ProjectionContext, SessionSummary},
    session,
    walk::{self, WalkStats},
};
use crate::services::media;
use crate::services::recycle::human_bytes;

#[derive(Deserialize, Default)]
pub struct PageQuery {
    #[serde(default)]
    pub session: String,
}

#[derive(Deserialize, Default)]
pub struct StartForm {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub follow_symlinks: Option<String>,
    #[serde(default)]
    pub include_hidden: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct GroupActionForm {
    /// `skip` / `unskip` / `pick` / `unpick` / `research` /
    /// `toggle_file` / `select_all` / `select_none` / `set_monitor`.
    #[serde(default)]
    pub action: String,
    /// `set_monitor`: a monitor picker's value for this series.
    #[serde(default)]
    pub monitor: String,
    #[serde(default)]
    pub candidate: Option<usize>,
    #[serde(default)]
    pub file: Option<usize>,
    #[serde(default)]
    pub query: String,
    /// `pick_id`: provider id (positive AniList, negative MAL).
    #[serde(default)]
    pub id: Option<i64>,
}

/// A change to the whole review, from its bottom bar.
#[derive(Deserialize, Default)]
pub struct BulkActionForm {
    /// `select_all` / `select_none` (which series are imported),
    /// `set_monitor` (the monitor choice of every selected series),
    /// `set_mode` (how files reach the media root).
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub monitor: String,
    #[serde(default)]
    pub mode: String,
}

#[derive(Deserialize, Default)]
pub struct PickerQuery {
    #[serde(default)]
    pub q: String,
}

/// Start-form echo so a validation error keeps what was typed.
struct StartFormView {
    path: String,
    follow_symlinks: bool,
    include_hidden: bool,
}

/// One provider candidate as the picker shows it.
struct CandidateView {
    #[allow(dead_code)]
    index: usize,
    id: i64,
    title: String,
    subtitle: String,
    cover_url: String,
    format: String,
    year: String,
    episodes: String,
    external_href: String,
    /// `AniList` / `MAL`.
    source_label: &'static str,
    /// The group's current pick.
    is_current: bool,
}

/// The picker's result list, swapped in by the search-as-you-type input.
/// `g` carries the fields the partial reads off a `GroupCard`, so one
/// partial serves both.
struct PickerCtx {
    idx: usize,
    query: String,
    picker_rows: Vec<CandidateView>,
    picker_error: String,
}

#[derive(Template)]
#[template(path = "partials/system/import_picker_results.html")]
struct PickerResultsPartial {
    session_id: String,
    g: PickerCtx,
}

/// Everything the group card partial needs. Built from a
/// [`manual_import::SeriesGroup`] plus its [`GroupView`] projection.
struct GroupCard {
    idx: usize,
    parsed_title: String,
    /// `Season 2` when the files carry a season past the first.
    season_label: String,
    year_label: String,
    /// The series name was read from a folder rather than filenames.
    title_from_folder: bool,
    query: String,
    file_count: usize,
    size: String,
    kind: &'static str,
    kind_label: &'static str,
    pick: Option<CandidateView>,
    /// Ranked candidates for the picker's initial list, current
    /// pick marked.
    picker_rows: Vec<CandidateView>,
    picker_error: String,
    low_confidence: bool,
    search_error: String,
    skipped: bool,
    existing_title: String,
    /// Internal id of the library series this group merges into, for
    /// the link (`/series/{id}` resolves internal ids first).
    existing_series_id: i64,
    files: Vec<FileView>,
    counts: GroupCounts,
    /// Another group in this preview picked the same series.
    duplicate_of: String,
    /// Inline error from the last override action on this card.
    action_error: String,
    /// The row's checkbox can be ticked: it has a match. A series
    /// with none has nothing to import until one is found.
    selectable: bool,
    /// The row's monitor choice (`SeriesGroup.monitor`).
    monitor: String,
    /// See [`RenderContext::recycles`].
    recycles: bool,
    /// Sent beside another card's answer, to be swapped in by its id.
    oob: bool,
}

/// A folder scanned before, on the start page.
struct FolderView {
    id: i64,
    path: String,
    follow_symlinks: bool,
    include_hidden: bool,
    /// SQLite timestamp text; base.js draws it as "3 days ago".
    last_scanned_at: String,
    /// The folder is still there for Ryokan to read.
    exists: bool,
    /// One line on what a scan of it would run into: whether it shares
    /// a disk with the media root (so hardlinks work), or that it is
    /// gone.
    status: String,
}

/// What the review's bar counts: the series that can be ticked, and how
/// many are.
#[derive(Clone, Default)]
struct Selection {
    /// Series with a match, ticked or not.
    selectable: usize,
    /// Of those, the ticked ones with a file ticked: what the import will
    /// take.
    selected: usize,
    all_selected: bool,
    /// Every row's box is ticked, so a click on the bar's box unticks them.
    /// A row with no file ticked leaves `all_selected` false, and ticking
    /// the rows again would change nothing.
    every_row_ticked: bool,
    /// Some are ticked and some are not: the bar's box is drawn with
    /// a dash, neither ticked nor empty.
    partial: bool,
}

fn selection(session: &ImportSession) -> Selection {
    let mut sel = Selection::default();
    let mut rows_ticked = 0;
    for g in session.groups.iter().filter(|g| g.pick.is_some()) {
        sel.selectable += 1;
        if !g.skipped {
            rows_ticked += 1;
            sel.selected += usize::from(g.files.iter().any(|f| f.selected));
        }
    }
    sel.every_row_ticked = sel.selectable > 0 && rows_ticked == sel.selectable;
    sel.all_selected = sel.selectable > 0 && sel.selected == sel.selectable;
    sel.partial = sel.selected > 0 && sel.selected < sel.selectable;
    sel
}

/// A live session on the start page's "Recent scans" list.
struct RecentView {
    id: String,
    root: String,
    /// `Scanning` / `Ready to review` / `Importing` / `Imported` / `Failed`.
    status: &'static str,
}

fn recent_status(status: &SessionStatus) -> &'static str {
    match status {
        SessionStatus::Scanning => "Scanning",
        SessionStatus::Ready => "Ready to review",
        SessionStatus::Importing => "Importing",
        SessionStatus::Done(_) => "Imported",
        SessionStatus::ScanFailed(_) | SessionStatus::ImportFailed(_) => "Failed",
    }
}

/// A file with no series hint at all, listed under its own heading.
struct UnmatchedView {
    rel_path: String,
    episode_label: String,
    quality_label: String,
    size: String,
}

#[derive(Template)]
#[template(path = "partials/system/import_group.html")]
struct GroupPartial {
    session_id: String,
    g: GroupCard,
    /// The row's monitor select (`models::monitoring::picker_choices`).
    monitor_choices: Vec<MonitorChoice>,
}

/// The review's list: the cross-filesystem warning and every series
/// row. Included by the page, and returned whole by a bar action,
/// which changes many rows at once.
#[derive(Template)]
#[template(path = "partials/system/import_review.html")]
struct ReviewPartial {
    session_id: String,
    cross_fs_warning: bool,
    write_size: String,
    groups: Vec<GroupCard>,
    monitor_choices: Vec<MonitorChoice>,
}

#[derive(Template)]
#[template(path = "import.html")]
struct ImportTemplate {
    page: String,
    title_language: String,
    media_root: String,
    /// `start` / `scanning` / `ready` / `importing` / `done` / `failed`.
    step: &'static str,
    /// Start-form validation error.
    error: String,
    /// Inline notice on the preview (e.g. a refused confirm).
    notice: String,
    /// Progress id the page watches while scanning or importing.
    progress_id: String,
    report: ImportReport,
    report_size: String,
    form: StartFormView,
    session_id: String,
    root: String,
    mode_past: &'static str,
    follow_symlinks: bool,
    include_hidden: bool,
    stats: WalkStats,
    total_size: String,
    summary: SessionSummary,
    write_size: String,
    /// Hardlink mode across filesystems: the import would copy.
    cross_fs_warning: bool,
    /// What failed, as the message names it before the folder.
    failed_job: &'static str,
    failed_message: String,
    groups: Vec<GroupCard>,
    unmatched: Vec<UnmatchedView>,
    /// Start page only: live sessions, newest first.
    recent: Vec<RecentView>,
    /// Start page only: folders scanned before, newest first.
    folders: Vec<FolderView>,
    /// Start page only: free space where imported files land.
    media_free: String,
    /// Always false on the page; the summary / confirm partials set
    /// it when rendered standalone for an out-of-band swap.
    oob: bool,
    /// The review's bar and rows (the same names the partials use).
    sel: Selection,
    monitor_choices: Vec<MonitorChoice>,
    monitor_default: String,
    /// The session's `ImportMode` slug, for the bar's select.
    mode: &'static str,
}

/// Summary strip, re-rendered out-of-band after every card action.
#[derive(Template)]
#[template(path = "partials/system/import_summary.html")]
struct SummaryStripPartial {
    session_id: String,
    root: String,
    stats: WalkStats,
    total_size: String,
    summary: SessionSummary,
    oob: bool,
}

/// Sticky confirm bar, re-rendered out-of-band after every card action.
#[derive(Template)]
#[template(path = "partials/system/import_confirm.html")]
struct ConfirmBarPartial {
    session_id: String,
    mode_past: &'static str,
    summary: SessionSummary,
    write_size: String,
    /// Why the last confirm was refused; shown in the bar.
    error: String,
    oob: bool,
    sel: Selection,
    monitor_choices: Vec<MonitorChoice>,
    monitor_default: String,
    mode: &'static str,
}

fn confirm_bar(
    session: &ImportSession,
    ctx: &RenderContext,
    summary: SessionSummary,
    error: String,
    oob: bool,
) -> ConfirmBarPartial {
    ConfirmBarPartial {
        session_id: session.id.clone(),
        mode_past: session.mode.past_tense(),
        write_size: human_bytes(summary.write_bytes),
        summary,
        error,
        oob,
        sel: selection(session),
        monitor_choices: ctx.monitor_choices.clone(),
        monitor_default: session.monitor_default.clone(),
        mode: session.mode.as_str(),
    }
}

/// The two out-of-band blocks for a Ready session.
fn oob_totals(session: &ImportSession, ctx: &RenderContext, views: &[GroupView]) -> String {
    let summary = preview::summarize(session, views);
    let strip = SummaryStripPartial {
        session_id: session.id.clone(),
        root: session.root.display().to_string(),
        stats: session.stats.clone(),
        total_size: human_bytes(session.stats.total_bytes),
        summary: summary.clone(),
        oob: true,
    };
    let bar = confirm_bar(session, ctx, summary, String::new(), true);
    format!(
        "{}{}",
        strip.render().unwrap_or_default(),
        bar.render().unwrap_or_default()
    )
}

fn format_display(format: &str) -> String {
    match format.to_ascii_uppercase().as_str() {
        "" => "TBA".to_string(),
        "TV_SHORT" => "TV Short".to_string(),
        "MOVIE" => "Movie".to_string(),
        "SPECIAL" => "Special".to_string(),
        "MUSIC" => "Music".to_string(),
        other => other.to_string(),
    }
}

fn candidate_view(index: usize, entry: &AnimeEntry, pref: &str) -> CandidateView {
    let title = preview::entry_title(entry, pref).to_string();
    let subtitle = [
        &entry.title_english,
        &entry.title_romaji,
        &entry.title_native,
    ]
    .into_iter()
    .find(|s| !s.is_empty() && **s != title)
    .cloned()
    .unwrap_or_default();
    let external_href = if entry.id > 0 {
        format!("https://anilist.co/anime/{}", entry.id)
    } else if let Some(mal) = entry.id_mal {
        format!("https://myanimelist.net/anime/{mal}")
    } else {
        String::new()
    };
    CandidateView {
        index,
        id: entry.id,
        title,
        subtitle,
        cover_url: entry.cover_url.clone(),
        format: format_display(&entry.format),
        year: entry.season_year.map(|y| y.to_string()).unwrap_or_default(),
        episodes: match entry.episodes {
            Some(n) => format!("{n} ep"),
            None => "? ep".to_string(),
        },
        external_href,
        source_label: if entry.source == "mal" {
            "MAL"
        } else {
            "AniList"
        },
        is_current: false,
    }
}

fn picker_rows(group: &manual_import::SeriesGroup, pref: &str) -> Vec<CandidateView> {
    group
        .candidates
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut v = candidate_view(i, e, pref);
            v.is_current = group.pick == Some(i);
            v
        })
        .collect()
}

/// Library state the projection reads, gathered once per render.
struct RenderContext {
    media_root: String,
    title_pref: String,
    series_folder_format: String,
    season_folder_format: String,
    episode_file_format: String,
    owned_folders: HashSet<String>,
    disk_folders: HashSet<String>,
    /// There is a recycle bin for what a Replace takes away.
    recycles: bool,
    /// The monitor picker's rows for the account linked now.
    monitor_choices: Vec<MonitorChoice>,
}

async fn render_context(state: &AppState) -> RenderContext {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let media_root = cfg.media_root.trim().to_string();
    let recycles = !cfg.recycle_bin_path.trim().is_empty();
    let title_pref = if cfg.title_language.is_empty() {
        "english".to_string()
    } else {
        cfg.title_language
    };
    let series_folder_format = cfg.series_folder_format;
    let season_folder_format = cfg.season_folder_format;
    let episode_file_format = cfg.episode_file_format;
    let owned_folders: HashSet<String> = series::get_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.folder_name)
        .filter(|f| !f.is_empty())
        .collect();
    let disk_folders: HashSet<String> =
        media::list_media_folders(&media_root).into_iter().collect();
    RenderContext {
        media_root,
        title_pref,
        series_folder_format,
        season_folder_format,
        episode_file_format,
        owned_folders,
        disk_folders,
        recycles,
        monitor_choices: crate::handlers::library::monitor_picker_choices(&state.db).await,
    }
}

impl RenderContext {
    fn projection(&self) -> ProjectionContext<'_> {
        ProjectionContext {
            media_root: &self.media_root,
            owned_folders: &self.owned_folders,
            disk_folders: &self.disk_folders,
            title_pref: &self.title_pref,
            series_folder_format: &self.series_folder_format,
            season_folder_format: &self.season_folder_format,
            episode_file_format: &self.episode_file_format,
        }
    }
}

fn build_card(
    idx: usize,
    group: &manual_import::SeriesGroup,
    view: GroupView,
    ctx: &RenderContext,
    duplicate_of: String,
    action_error: String,
) -> GroupCard {
    let pref = ctx.title_pref.as_str();
    GroupCard {
        idx,
        parsed_title: group.name(),
        season_label: group
            .season
            .filter(|s| *s > 1)
            .map(|s| format!("Season {s}"))
            .unwrap_or_default(),
        year_label: group.year.map(|y| y.to_string()).unwrap_or_default(),
        title_from_folder: group
            .files
            .iter()
            .any(|f| f.title_source == manual_import::parse::TitleSource::ParentFolder),
        query: group.query.clone(),
        file_count: group.files.len(),
        size: human_bytes(group.total_bytes()),
        kind: view.kind.as_str(),
        kind_label: view.kind.label(),
        pick: group
            .pick
            .and_then(|i| group.candidates.get(i).map(|e| candidate_view(i, e, pref))),
        picker_rows: picker_rows(group, pref),
        picker_error: String::new(),
        low_confidence: group.low_confidence,
        search_error: group.search_error.clone().unwrap_or_default(),
        skipped: group.skipped,
        existing_title: group
            .existing
            .as_ref()
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        existing_series_id: group.existing.as_ref().map(|e| e.id).unwrap_or(0),
        files: view.files,
        counts: view.counts,
        duplicate_of,
        action_error,
        selectable: group.pick.is_some(),
        monitor: group.monitor.clone(),
        recycles: ctx.recycles,
        oob: false,
    }
}

/// `picked AL id -> parsed title of the first non-skipped group that
/// picked it`, for the "also matched by" flag.
fn duplicate_picks(session: &ImportSession) -> HashMap<i64, String> {
    let mut first: HashMap<i64, String> = HashMap::new();
    for g in &session.groups {
        if g.skipped {
            continue;
        }
        if let Some(e) = g.picked() {
            first.entry(e.id).or_insert_with(|| g.parsed_title.clone());
        }
    }
    first
}

fn duplicate_for(firsts: &HashMap<i64, String>, group: &manual_import::SeriesGroup) -> String {
    if group.skipped {
        return String::new();
    }
    group
        .picked()
        .and_then(|e| firsts.get(&e.id))
        .filter(|t| **t != group.parsed_title)
        .cloned()
        .unwrap_or_default()
}

/// Every group's outcome projection; what the summary needs.
fn project_views(session: &ImportSession, ctx: &RenderContext) -> Vec<GroupView> {
    preview::project_groups(&session.groups, &ctx.projection())
}

fn build_cards(session: &ImportSession, ctx: &RenderContext) -> (Vec<GroupCard>, Vec<GroupView>) {
    let firsts = duplicate_picks(session);
    let views = project_views(session, ctx);
    let cards = session
        .groups
        .iter()
        .zip(views.iter())
        .enumerate()
        .map(|(idx, (g, v))| {
            build_card(
                idx,
                g,
                v.clone(),
                ctx,
                duplicate_for(&firsts, g),
                String::new(),
            )
        })
        .collect();
    (cards, views)
}

fn empty_form() -> StartFormView {
    StartFormView {
        path: String::new(),
        follow_symlinks: false,
        include_hidden: false,
    }
}

fn base_template(ctx: &RenderContext) -> ImportTemplate {
    ImportTemplate {
        // Its own `page` value: base.html lists it under Library and
        // marks the entry active from this.
        page: "library_import".to_string(),
        title_language: ctx.title_pref.clone(),
        media_root: ctx.media_root.clone(),
        step: "start",
        error: String::new(),
        notice: String::new(),
        progress_id: String::new(),
        report: ImportReport::default(),
        report_size: String::new(),
        form: empty_form(),
        session_id: String::new(),
        root: String::new(),
        mode_past: ImportMode::Hardlink.past_tense(),
        follow_symlinks: false,
        include_hidden: false,
        stats: WalkStats::default(),
        total_size: String::new(),
        summary: SessionSummary::default(),
        write_size: String::new(),
        cross_fs_warning: false,
        failed_job: "",
        failed_message: String::new(),
        groups: Vec::new(),
        unmatched: Vec::new(),
        recent: Vec::new(),
        folders: Vec::new(),
        media_free: String::new(),
        oob: false,
        sel: Selection::default(),
        monitor_choices: ctx.monitor_choices.clone(),
        monitor_default: manual_import::DEFAULT_MONITOR.to_string(),
        mode: ImportMode::Hardlink.as_str(),
    }
}

fn recent_sessions(state: &AppState) -> Vec<RecentView> {
    session::list(&state.import_sessions)
        .into_iter()
        .map(|s| RecentView {
            id: s.id.clone(),
            root: s.root.display().to_string(),
            status: recent_status(&s.status),
        })
        .collect()
}

fn render(t: ImportTemplate) -> Html<String> {
    Html(t.render().unwrap_or_default())
}

fn session_url(id: &str) -> String {
    format!("/library/import?session={id}")
}

/// `GET /system/import`, the wizard's old address: redirects to
/// `/library/import` with the query (`?session=`) kept, for bookmarks.
pub async fn moved(HxRequest(is_htmx): HxRequest, RawQuery(query): RawQuery) -> Response {
    let url = match query.filter(|q| !q.is_empty()) {
        Some(q) => format!("/library/import?{q}"),
        None => "/library/import".to_string(),
    };
    htmx_aware_redirect(is_htmx, &url)
}

/// The folder picker's content: one folder's sub-folders, with a way
/// up and a button that takes the folder shown.
#[derive(Template)]
#[template(path = "partials/system/import_browse.html")]
struct BrowsePartial {
    listing: manual_import::browse::FolderListing,
    /// `hx-vals` for the "up" row, pre-serialized like `rows`.
    parent_vals: Option<String>,
    rows: Vec<BrowseRow>,
    max_folders: usize,
}

struct BrowseRow {
    name: String,
    /// The row's `hx-vals`: `{"path": "<its folder>"}` as JSON, built
    /// here so a quote or a backslash in a folder name is escaped as
    /// JSON before the template escapes it as HTML.
    vals: String,
}

#[derive(Deserialize, Default)]
pub struct BrowseForm {
    #[serde(default)]
    path: String,
}

fn browse_vals(path: &str) -> String {
    serde_json::json!({ "path": path }).to_string()
}

/// `POST /library/import/browse`: the folder picker. Answers with the
/// folders in `path` (or the nearest existing folder above it, saying
/// so), always 200: an unreadable folder is a note in the dialog, not an
/// error htmx would refuse to swap in. A POST so a path is never in a
/// URL. The start form's other fields ride along and are ignored.
pub async fn browse(Form(form): Form<BrowseForm>) -> Html<String> {
    let requested = form.path;
    let listing =
        tokio::task::spawn_blocking(move || manual_import::browse::list_folders(&requested))
            .await
            .unwrap_or_else(|_| manual_import::browse::list_folders(""));
    let partial = BrowsePartial {
        parent_vals: listing.parent.as_deref().map(browse_vals),
        rows: listing
            .folders
            .iter()
            .map(|f| BrowseRow {
                name: f.name.clone(),
                vals: browse_vals(&f.path),
            })
            .collect(),
        max_folders: manual_import::browse::MAX_FOLDERS,
        listing,
    };
    Html(partial.render().unwrap_or_default())
}

pub async fn page(State(state): State<AppState>, Query(q): Query<PageQuery>) -> Html<String> {
    render_session_page(&state, q.session.trim(), String::new()).await
}

/// The wizard page for `session_id` in whatever state it is in.
/// `notice` renders above the preview (confirm refusals).
async fn render_session_page(state: &AppState, id: &str, notice: String) -> Html<String> {
    let ctx = render_context(state).await;
    let mut t = base_template(&ctx);
    if id.is_empty() {
        fill_start(state, &ctx, &mut t).await;
        return render(t);
    }
    let session = if session::is_valid_id(id) {
        session::get(&state.import_sessions, id)
    } else {
        None
    };
    let Some(session) = session else {
        t.error = "That preview has expired. Start a new scan.".to_string();
        fill_start(state, &ctx, &mut t).await;
        return render(t);
    };

    t.session_id = session.id.clone();
    t.root = session.root.display().to_string();
    t.mode_past = session.mode.past_tense();
    t.follow_symlinks = session.follow_symlinks;
    t.include_hidden = session.include_hidden;
    t.notice = notice;
    match &session.status {
        SessionStatus::Scanning => {
            t.step = "scanning";
            t.progress_id = session.id.clone();
        }
        SessionStatus::Importing => {
            t.step = "importing";
            t.progress_id = import_progress_id(&session.id);
        }
        SessionStatus::Done(report) => {
            t.step = "done";
            t.report_size = human_bytes(report.bytes_written);
            t.report = (**report).clone();
        }
        SessionStatus::ScanFailed(msg) | SessionStatus::ImportFailed(msg) => {
            t.step = "failed";
            t.failed_job = match session.status {
                SessionStatus::ImportFailed(_) => "import from",
                _ => "scan of",
            };
            t.failed_message = msg.clone();
        }
        SessionStatus::Ready => {
            t.step = "ready";
            let (cards, views) = build_cards(&session, &ctx);
            let summary = preview::summarize(&session, &views);
            t.write_size = human_bytes(summary.write_bytes);
            t.summary = summary;
            t.groups = cards;
            t.stats = session.stats.clone();
            t.total_size = human_bytes(session.stats.total_bytes);
            t.cross_fs_warning = cross_fs_warning(&session);
            t.sel = selection(&session);
            t.monitor_default = session.monitor_default.clone();
            t.mode = session.mode.as_str();
            t.unmatched = session
                .unmatched_files
                .iter()
                .map(|f| UnmatchedView {
                    rel_path: f.rel_path.clone(),
                    episode_label: preview::episode_label(f.episode, f.episode_count),
                    quality_label: f.quality_label.clone(),
                    size: human_bytes(f.size_bytes),
                })
                .collect();
        }
    }
    render(t)
}

/// Hardlink mode across filesystems or mounts: the import would copy, and
/// the review says so.
fn cross_fs_warning(session: &ImportSession) -> bool {
    session.mode == ImportMode::Hardlink && session.cross_fs == Some(true)
}

/// The start page's lists: the scans still open, the folders scanned
/// before with what a scan of each would run into, and the free space
/// where imported files land. A few `stat`s, done off the request's
/// thread: a folder on a mount that has gone away can take its time.
async fn fill_start(state: &AppState, ctx: &RenderContext, t: &mut ImportTemplate) {
    t.recent = recent_sessions(state);
    let remembered = crate::models::import_folders::list(&state.db)
        .await
        .unwrap_or_default();
    let media_root = ctx.media_root.clone();
    let (folders, media_free) = tokio::task::spawn_blocking(move || {
        let root = std::path::Path::new(&media_root);
        let folders = remembered
            .into_iter()
            .map(|f| {
                let path = std::path::Path::new(&f.path);
                let exists = path.is_dir();
                let status = if !exists {
                    "Ryokan cannot see this folder any more.".to_string()
                } else if media_root.is_empty() {
                    String::new()
                } else {
                    match crate::services::recycle::same_filesystem(path, root) {
                        Some(true) => {
                            "On the same disk as the media root, so hardlinks work.".to_string()
                        }
                        Some(false) => {
                            "On a different disk or Docker mount from the media root, so files are copied or moved."
                                .to_string()
                        }
                        None => String::new(),
                    }
                };
                FolderView {
                    id: f.id,
                    path: f.path,
                    follow_symlinks: f.follow_symlinks,
                    include_hidden: f.include_hidden,
                    last_scanned_at: f.last_scanned_at,
                    exists,
                    status,
                }
            })
            .collect::<Vec<_>>();
        let free = if media_root.is_empty() {
            None
        } else {
            crate::services::backup::free_bytes(root)
        };
        (folders, free.map(human_bytes).unwrap_or_default())
    })
    .await
    .unwrap_or_default();
    t.folders = folders;
    t.media_free = media_free;
}

fn checkbox_on(v: &Option<String>) -> bool {
    v.as_deref()
        .is_some_and(|s| matches!(s, "1" | "on" | "true"))
}

/// Start-form validation: the session to start, or the message to show.
/// Its path checks are a couple of `stat`s, fine on the request thread.
fn validate_start(form: &StartForm, media_root: &str) -> Result<ImportSession, String> {
    let path = form.path.trim();
    if media_root.is_empty() {
        return Err(
            "Set a media root under Settings before importing. Imported files are placed under it."
                .to_string(),
        );
    }
    if path.is_empty() {
        return Err("Enter the folder to scan.".to_string());
    }
    let root = PathBuf::from(path);
    if !root.is_absolute() {
        return Err("Enter an absolute path, for example /mnt/anime.".to_string());
    }
    if !root.is_dir() {
        return Err(format!(
            "{} is not a folder Ryokan can read. Check the path, and if Ryokan runs in Docker make sure the folder is mounted into the container.",
            root.display()
        ));
    }
    if walk::is_inside(&root, std::path::Path::new(media_root)) {
        return Err(format!(
            "{} is inside your Ryokan media root ({}). Ryokan already tracks files there; point the wizard at a folder outside it.",
            root.display(),
            media_root
        ));
    }
    let mode = if form.mode.trim().is_empty() {
        ImportMode::Hardlink
    } else {
        ImportMode::parse(&form.mode).ok_or_else(|| "Unknown import mode.".to_string())?
    };
    Ok(ImportSession::new(
        session::mint_id(),
        root,
        mode,
        checkbox_on(&form.follow_symlinks),
        checkbox_on(&form.include_hidden),
    ))
}

pub async fn start(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<StartForm>,
) -> Response {
    let ctx = render_context(&state).await;
    match validate_start(&form, &ctx.media_root) {
        Ok(session) => {
            let id = session.id.clone();
            // Remembered for the start page's list, as typed. A failed
            // write only costs the shortcut.
            let _ = crate::models::import_folders::remember(
                &state.db,
                &session.root.display().to_string(),
                session.follow_symlinks,
                session.include_hidden,
            )
            .await;
            manual_import::start_preview(&state, session).await;
            htmx_aware_redirect(is_htmx, &session_url(&id))
        }
        Err(msg) => {
            let mut t = base_template(&ctx);
            fill_start(&state, &ctx, &mut t).await;
            t.error = msg;
            t.form = StartFormView {
                path: form.path.trim().to_string(),
                follow_symlinks: checkbox_on(&form.follow_symlinks),
                include_hidden: checkbox_on(&form.include_hidden),
            };
            render(t).into_response()
        }
    }
}

/// Apply one override action. Errors are user-facing strings the card
/// shows inline.
async fn apply_group_action(
    state: &AppState,
    session_id: &str,
    idx: usize,
    form: &GroupActionForm,
) -> Result<(), String> {
    let set_group = |f: &dyn Fn(&mut manual_import::SeriesGroup)| -> Result<(), String> {
        session::update(&state.import_sessions, session_id, |s| {
            match s.groups.get_mut(idx) {
                Some(g) => {
                    f(g);
                    Ok(())
                }
                None => Err("Unknown series in this preview".to_string()),
            }
        })
        .unwrap_or_else(|| Err("Preview session not found".to_string()))
    };
    // A row with no match was passed by the bar's "set every ticked
    // series", so on its first match it takes what the bar shows. A row
    // unticked while the bar was set keeps its own choice, on purpose
    // (pinned by `the_bar_ticks_every_row_and_sets_their_defaults` in the
    // browser suite).
    let first_match = matches!(form.action.as_str(), "pick" | "pick_id")
        && session::get(&state.import_sessions, session_id)
            .and_then(|s| s.groups.get(idx).map(|g| g.pick.is_none()))
            .unwrap_or(false);
    let result = match form.action.as_str() {
        "skip" => set_group(&|g| g.skipped = true),
        "unskip" => set_group(&|g| g.skipped = false),
        "pick" => {
            let Some(candidate) = form.candidate else {
                return Err("Pick a series".to_string());
            };
            manual_import::pick_candidate(state, session_id, idx, Some(candidate)).await
        }
        "unpick" => manual_import::pick_candidate(state, session_id, idx, None).await,
        "pick_id" => {
            let Some(id) = form.id else {
                return Err("Pick a series".to_string());
            };
            manual_import::pick_by_id(state, session_id, idx, id).await
        }
        "research" => manual_import::research_group(state, session_id, idx, &form.query).await,
        "toggle_file" => {
            let Some(file) = form.file else {
                return Err("Unknown file".to_string());
            };
            set_group(&|g| {
                if let Some(f) = g.files.get_mut(file) {
                    f.set_selected(!f.selected);
                }
            })
        }
        "select_all" => set_group(&|g| g.files.iter_mut().for_each(|f| f.set_selected(true))),
        "select_none" => set_group(&|g| g.files.iter_mut().for_each(|f| f.set_selected(false))),
        "set_monitor" => {
            let choice = monitor_choice(&form.monitor)?;
            set_group(&|g| g.monitor = choice.to_string())
        }
        other => Err(format!("Unknown action {other}")),
    };
    if first_match && result.is_ok() {
        let _ = session::update(&state.import_sessions, session_id, |s| {
            let default = s.monitor_default.clone();
            if let Some(g) = s.groups.get_mut(idx)
                && g.pick.is_some()
            {
                g.monitor = default;
            }
        });
    }
    result
}

/// A monitor picker's value, checked against the picker's own list so
/// a typo is refused and not read as Future Episodes.
fn monitor_choice(raw: &str) -> Result<&'static str, String> {
    let raw = raw.trim();
    crate::models::monitoring::picker_choices(None)
        .into_iter()
        .map(|c| c.value)
        .find(|v| *v == raw)
        .ok_or_else(|| "Unknown monitor mode.".to_string())
}

/// Apply one change from the review's bar to the whole session.
fn apply_bulk_action(
    state: &AppState,
    session_id: &str,
    form: &BulkActionForm,
) -> Result<(), String> {
    let on_session = |f: &dyn Fn(&mut ImportSession)| -> Result<(), String> {
        session::update(&state.import_sessions, session_id, |s| {
            if s.status == SessionStatus::Ready {
                f(s);
                Ok(())
            } else {
                Err("This preview is no longer open for changes.".to_string())
            }
        })
        .unwrap_or_else(|| Err("Preview session not found".to_string()))
    };
    match form.action.as_str() {
        // Only a series with a match can be ticked; one without has
        // nothing to import either way.
        "select_all" => on_session(&|s| {
            s.groups
                .iter_mut()
                .filter(|g| g.pick.is_some())
                .for_each(|g| g.skipped = false)
        }),
        "select_none" => on_session(&|s| {
            s.groups
                .iter_mut()
                .filter(|g| g.pick.is_some())
                .for_each(|g| g.skipped = true)
        }),
        "set_monitor" => {
            let choice = monitor_choice(&form.monitor)?;
            on_session(&|s| {
                s.monitor_default = choice.to_string();
                s.groups
                    .iter_mut()
                    .filter(|g| g.pick.is_some() && !g.skipped)
                    .for_each(|g| g.monitor = choice.to_string());
            })
        }
        "set_mode" => {
            let mode =
                ImportMode::parse(&form.mode).ok_or_else(|| "Unknown import mode.".to_string())?;
            on_session(&|s| s.mode = mode)
        }
        other => Err(format!("Unknown action {other}")),
    }
}

/// `POST /library/import/{session}/bulk`: the review's bar. Select all or
/// none, give every selected series a monitor choice, or change how files
/// reach the media root. Under htmx the answer is the whole list (these
/// touch many rows) plus the summary and the bar out of band. A refusal
/// goes into the bar.
pub async fn bulk_action(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path(session_id): Path<String>,
    Form(form): Form<BulkActionForm>,
) -> Response {
    if !session::is_valid_id(&session_id) {
        return htmx_aware_redirect(is_htmx, "/library/import");
    }
    if !session::exists(&state.import_sessions, &session_id) {
        return htmx_aware_redirect(is_htmx, &session_url(&session_id));
    }
    let error = apply_bulk_action(&state, &session_id, &form)
        .err()
        .unwrap_or_default();
    if !is_htmx {
        return htmx_aware_redirect(false, &session_url(&session_id));
    }
    let Some(session) = session::get(&state.import_sessions, &session_id) else {
        return htmx_aware_redirect(true, &session_url(&session_id));
    };
    if session.status != SessionStatus::Ready {
        return htmx_aware_redirect(true, &session_url(&session_id));
    }
    let ctx = render_context(&state).await;
    let (cards, views) = build_cards(&session, &ctx);
    let summary = preview::summarize(&session, &views);
    let review = ReviewPartial {
        session_id: session.id.clone(),
        cross_fs_warning: cross_fs_warning(&session),
        write_size: human_bytes(summary.write_bytes),
        groups: cards,
        monitor_choices: ctx.monitor_choices.clone(),
    };
    let strip = SummaryStripPartial {
        session_id: session.id.clone(),
        root: session.root.display().to_string(),
        stats: session.stats.clone(),
        total_size: human_bytes(session.stats.total_bytes),
        summary: summary.clone(),
        oob: true,
    };
    let bar = confirm_bar(&session, &ctx, summary, error, true);
    Html(format!(
        "{}{}{}",
        review.render().unwrap_or_default(),
        strip.render().unwrap_or_default(),
        bar.render().unwrap_or_default()
    ))
    .into_response()
}

/// `POST /library/import-folders/{id}/delete`: take a folder off the
/// start page's list. Nothing on disk is touched.
pub async fn forget_folder(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path(id): Path<i64>,
) -> Response {
    let _ = crate::models::import_folders::forget(&state.db, id).await;
    htmx_aware_redirect(is_htmx, "/library/import")
}

pub async fn group_action(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path((session_id, idx)): Path<(String, usize)>,
    Form(form): Form<GroupActionForm>,
) -> Response {
    // A malformed id never reaches a URL (the plain-POST redirect would
    // panic on a control character). An expired one goes to the page,
    // which offers a fresh start.
    if !session::is_valid_id(&session_id) {
        return htmx_aware_redirect(is_htmx, "/library/import");
    }
    if !session::exists(&state.import_sessions, &session_id) {
        return htmx_aware_redirect(is_htmx, &session_url(&session_id));
    }
    let series_at_idx = |s: &ImportSession| s.groups.get(idx).and_then(preview::series_of);
    let series_before =
        session::get(&state.import_sessions, &session_id).and_then(|s| series_at_idx(&s));
    let action_error = apply_group_action(&state, &session_id, idx, &form)
        .await
        .err()
        .unwrap_or_default();

    if !is_htmx {
        return htmx_aware_redirect(
            false,
            &format!("{}#import-group-{}", session_url(&session_id), idx),
        );
    }
    let Some(session) = session::get(&state.import_sessions, &session_id) else {
        return htmx_aware_redirect(true, &session_url(&session_id));
    };
    if idx >= session.groups.len() {
        return htmx_aware_redirect(true, &session_url(&session_id));
    }
    let ctx = render_context(&state).await;
    let views = project_views(&session, &ctx);
    let firsts = duplicate_picks(&session);
    let render_card = |i: usize, action_error: String, oob: bool| {
        let group = &session.groups[i];
        let mut g = build_card(
            i,
            group,
            views[i].clone(),
            &ctx,
            duplicate_for(&firsts, group),
            action_error,
        );
        g.oob = oob;
        GroupPartial {
            session_id: session_id.clone(),
            g,
            monitor_choices: ctx.monitor_choices.clone(),
        }
        .render()
        .unwrap_or_default()
    };
    let mut html = render_card(idx, action_error, false);
    // Two cards of one series share its episodes: a tick or a pick on one
    // can hand an episode to the other's copy, or take it back.
    let touched = [series_before, series_at_idx(&session)];
    for (i, group) in session.groups.iter().enumerate() {
        let series = preview::series_of(group);
        if i != idx && series.is_some() && touched.contains(&series) {
            html.push_str(&render_card(i, String::new(), true));
        }
    }
    // Then the summary strip and confirm bar, so the totals follow every
    // skip / tick / pick.
    html.push_str(&oob_totals(&session, &ctx, &views));
    Html(html).into_response()
}

/// The picker's result list: the ranked candidates when `q` is empty,
/// a live provider search otherwise. Always 200 so the swap lands;
/// failures render inline.
pub async fn picker_candidates(
    State(state): State<AppState>,
    Path((session_id, idx)): Path<(String, usize)>,
    Query(q): Query<PickerQuery>,
) -> Html<String> {
    // One character fires a provider search against the shared
    // 30/min budget for nothing useful; treat it as "no query".
    let query = match q.q.trim() {
        t if t.chars().count() >= 2 => t.to_string(),
        _ => String::new(),
    };
    let ctx = render_context(&state).await;
    let group = if session::is_valid_id(&session_id) {
        session::get(&state.import_sessions, &session_id).and_then(|s| s.groups.get(idx).cloned())
    } else {
        None
    };
    let Some(group) = group else {
        let partial = PickerResultsPartial {
            session_id,
            g: PickerCtx {
                idx,
                query,
                picker_rows: Vec::new(),
                picker_error: "This preview has expired. Start a new scan.".to_string(),
            },
        };
        return Html(partial.render().unwrap_or_default());
    };
    let (rows, error) = if query.is_empty() {
        (picker_rows(&group, &ctx.title_pref), String::new())
    } else {
        match manual_import::live_search(&state, &session_id, idx, &query).await {
            Ok(hits) => {
                let current = group.picked().map(|e| e.id);
                (
                    hits.iter()
                        .enumerate()
                        .map(|(i, e)| {
                            let mut v = candidate_view(i, e, &ctx.title_pref);
                            v.is_current = current == Some(e.id);
                            v
                        })
                        .collect(),
                    String::new(),
                )
            }
            Err(e) => (Vec::new(), format!("Search failed: {e}")),
        }
    };
    let partial = PickerResultsPartial {
        session_id,
        g: PickerCtx {
            idx,
            query,
            picker_rows: rows,
            picker_error: error,
        },
    };
    Html(partial.render().unwrap_or_default())
}

/// Confirm: start the import job for a Ready preview with something to
/// write. A refusal goes into the confirm bar under htmx, or into the
/// re-rendered page for a plain POST.
pub async fn confirm(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path(session_id): Path<String>,
) -> Response {
    if !session::is_valid_id(&session_id) {
        return htmx_aware_redirect(is_htmx, "/library/import");
    }
    let Some(session) = session::get(&state.import_sessions, &session_id) else {
        return htmx_aware_redirect(is_htmx, &session_url(&session_id));
    };
    if session.status != SessionStatus::Ready {
        return htmx_aware_redirect(is_htmx, &session_url(&session_id));
    }
    let ctx = render_context(&state).await;
    let views = project_views(&session, &ctx);
    let summary = preview::summarize(&session, &views);

    let refusal: Option<String> = if ctx.media_root.is_empty() {
        Some("Set a media root under Settings before importing.".to_string())
    } else if summary.writes == 0 {
        Some(
            "Nothing to import: every file is excluded, already present, or unmatched.".to_string(),
        )
    } else {
        start_import(&state, &session_id, ImportOptions::default())
            .await
            .err()
    };
    let Some(msg) = refusal else {
        return htmx_aware_redirect(is_htmx, &session_url(&session_id));
    };
    if is_htmx {
        let bar = confirm_bar(&session, &ctx, summary, msg, false);
        Html(bar.render().unwrap_or_default()).into_response()
    } else {
        render_session_page(&state, &session_id, msg)
            .await
            .into_response()
    }
}

/// Cancel a running import. The job stops between files; the page
/// shows the partial report when it lands.
pub async fn cancel(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path(session_id): Path<String>,
) -> Response {
    if !session::is_valid_id(&session_id) {
        return htmx_aware_redirect(is_htmx, "/library/import");
    }
    session::update(&state.import_sessions, &session_id, |s| {
        if s.status == SessionStatus::Importing {
            s.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    htmx_aware_redirect(is_htmx, &session_url(&session_id))
}

pub async fn discard(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path(session_id): Path<String>,
) -> Response {
    if session::is_valid_id(&session_id) {
        session::remove(&state.import_sessions, &session_id);
    }
    htmx_aware_redirect(is_htmx, "/library/import")
}

#[cfg(test)]
mod tests;
