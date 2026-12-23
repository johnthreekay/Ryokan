//! Interactive file-picker endpoints. The modal lifecycle is documented in
//! `models::pending_grabs`.
//!
//! | Method | Path                               | Purpose                               |
//! |--------|------------------------------------|---------------------------------------|
//! | POST   | `/api/grab/preview`                | Add torrent paused, return preview_id |
//! | GET    | `/api/grab/preview/{preview_id}`   | Poll for file-list readiness          |
//! | POST   | `/api/grab/heartbeat/{preview_id}` | Modal keepalive (~30s cadence)        |
//! | POST   | `/api/grab/selection/{preview_id}` | Record the ticked files               |
//! | POST   | `/api/grab/confirm`                | Apply the selection and resume        |
//! | POST   | `/api/grab/cancel`                 | Drop the preview                      |
//!
//! The preview POST adds the torrent paused, then a spawned task waits for
//! the file list and stores it with `set_file_list`. The modal polls the
//! GET until `status` moves from `fetching_metadata` to `ready`, so no
//! request holds a handler for the whole metadata wait.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::models::{episode_tags, pending_grabs};
use crate::services::download_client::{self, AddOutcome};
use crate::services::post_processing::single_entry::{self, PackFile};
use crate::services::{grab_commit, library_add, logger};

/// POST body for `/api/grab/preview`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrabPreviewForm {
    /// Magnet URI or `.torrent` URL, passed verbatim to
    /// `DownloadClient::add_torrent_paused`.
    pub url: String,
    /// v1 info-hash (40 hex characters).
    pub info_hash: String,
    /// The series the grab was made from. `None` from the Search page.
    #[serde(default)]
    pub series_id: Option<i64>,
    /// Opaque JSON (usually a serialized `SearchResult`) the modal shows
    /// in its header. Stored verbatim and echoed back on the GET.
    #[serde(default)]
    pub release_metadata: serde_json::Value,
    /// The indexer that found the release, `None` for Nyaa. Picks the
    /// download client, whose id is stamped on the pending row so confirm
    /// and cancel reach the same client.
    #[serde(default)]
    pub indexer_id: Option<i64>,
}

/// POST `/api/grab/preview` response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrabPreviewCreated {
    pub preview_id: String,
    /// `"fetching_metadata"` for a new preview.
    pub status: String,
}

/// GET `/api/grab/preview/{id}` response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrabPreviewStatus {
    pub preview_id: String,
    /// `"fetching_metadata"`, `"ready"` (file list present) or `"error"`.
    pub status: String,
    /// The release metadata posted with the preview.
    pub release_metadata: serde_json::Value,
    /// Filled only when `status == "ready"`.
    #[serde(default)]
    pub file_list: Vec<PreviewFile>,
    /// Shown verbatim by the modal when `status == "error"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// The hash is blocklisted (a `grabbed_torrents` row in `failed`).
    /// The modal then offers Unblock and continue, which confirms with
    /// `unblock: true`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocklisted: bool,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PreviewFile {
    pub name: String,
    pub size: i64,
    /// The episodes the file name parses to (`Show - 05.mkv` is `[5]`,
    /// `05-06` is `[5, 6]`), empty for extras, specials, and non-media
    /// files, and for a file the import leaves: another entry's, or one
    /// whose season can't be read (`cour_tags::numbering_for`).
    /// For a film or one-episode entry in a pack with its series,
    /// `[1]` for the file named as the entry and empty for the series'
    /// (`post_processing::single_entry`). Filled when the list is served,
    /// so the picker can pre-select the files a caller wants: the Wanted
    /// page's batch grab keeps only the missing episodes.
    #[serde(default)]
    pub episodes: Vec<i32>,
    /// Why the file is not part of the show ([`file_extra_tags`]), empty
    /// when it is. Filled when the list is served. The picker's first
    /// selection leaves out every file with a tag other than `folder`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<String>,
}

/// Why a torrent file is not part of the show, for the picker. A file
/// can have more than one reason (`Extras/Show - NCOP1.mkv` is an
/// opening and sits in an extras folder), and each is a tag:
///
/// - `file`: not media at all (a readme, an NFO, a picture);
/// - `sample`: a sample (the word at either end of the name);
/// - `credits`: the name says opening or ending, creditless or not
///   (`NCOP1`, `NCED 02`, `OP2`, `Creditless ED`);
/// - `promo`: the name says another kind of extra by the release-title
///   parser's reading (a preview, trailer, commercial or menu);
/// - `folder`: it sits under an extras folder and its name does not
///   make it a special.
///
/// None for an episode, a special, or a file that goes with one
/// (subtitles, fonts). Keep this on the parser's reading: the picker's own
/// patterns once drifted from it and missed `NCOP1`.
pub(crate) fn file_extra_tags(
    name: &str,
    anchors: &crate::services::release_title::SeriesAnchors,
) -> Vec<&'static str> {
    const NOT_MEDIA: [&str; 21] = [
        "txt", "nfo", "md", "url", "jpg", "jpeg", "png", "gif", "webp", "pdf", "htm", "html",
        // Programs: never part of a release.
        "exe", "bat", "cmd", "com", "scr", "msi", "lnk", "ps1", "vbs",
    ];
    /// The parser's extras words that mean an opening or an ending.
    const CREDITS: [&str; 12] = [
        "ncop",
        "nced",
        "ncoped",
        "creditless",
        "textless",
        "op",
        "ed",
        "oped",
        "opening",
        "openings",
        "ending",
        "endings",
    ];
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let lower = base.to_lowercase();
    let (stem, ext) = lower.rsplit_once('.').unwrap_or((lower.as_str(), ""));
    let words: Vec<&str> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut tags = Vec::new();
    if NOT_MEDIA.contains(&ext) {
        tags.push("file");
    } else if words.first() == Some(&"sample")
        || words.last() == Some(&"sample")
        || sample_after_episode(&words)
    {
        // `sample.mkv`, `show.s01e01.sample.mkv`, `sample-show.mkv`,
        // and the word anywhere after the episode number
        // (`show.s01e01.sample.1080p-grp.mkv`, `Show - 01 (Sample)
        // [1080p].mkv`). Before the number it is a title's.
        tags.push("sample");
    } else {
        // Credit names the parser doesn't flag: a version or letter glued
        // on (`NCOP2v2`, `NCED01a`, `OP1v2`).
        let glued = words.iter().any(|word| {
            ["ncop", "nced"].iter().any(|mark| {
                word.strip_prefix(mark)
                    .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            }) || versioned_credit(word)
        });
        // Names the release-title parser can't read: the label alone
        // (`PV2.mkv`, `[Group] OP1 [1080p].mkv`) and a numbered label it
        // knows only without the number (`Trailer2`, `PV2v2`). Not when
        // the name carries an episode of its own.
        let label = lone_label(stem).or_else(|| {
            words
                .iter()
                .filter_map(|word| extra_label(word))
                .find(|label| label.numbered && label.tag == "promo")
                .filter(|_| crate::services::media::parse_file_path_for(name, anchors).is_none())
        });
        if glued || label.is_some() || crate::services::release_title::parse(&lower).extra {
            // Which kind: the parser flags the name, not the word. An
            // opening or ending word, bare or numbered (`ED01`), wins.
            let credits = glued
                || label.is_some_and(|label| label.tag == "credits")
                || words.iter().any(|word| {
                    CREDITS.contains(&word.trim_end_matches(|c: char| c.is_ascii_digit()))
                });
            tags.push(if credits { "credits" } else { "promo" });
        }
    }
    if crate::services::media::path_names_extras(name) {
        let special = matches!(
            crate::services::media::parse_file_path_for(name, anchors),
            Some(span) if span.special
        );
        if !special {
            tags.push("folder");
        }
    }
    tags
}

/// A word that labels a file as an extra, as [`file_extra_tags`] tags it.
#[derive(Clone, Copy)]
struct ExtraLabel {
    tag: &'static str,
    /// It carries its number (`pv2`), with a version or without (`pv2v2`).
    numbered: bool,
}

fn extra_label(word: &str) -> Option<ExtraLabel> {
    const LABELS: [(&str, &str); 12] = [
        ("ncop", "credits"),
        ("nced", "credits"),
        ("op", "credits"),
        ("ed", "credits"),
        ("opening", "credits"),
        ("ending", "credits"),
        ("pv", "promo"),
        ("cm", "promo"),
        ("trailer", "promo"),
        ("teaser", "promo"),
        ("preview", "promo"),
        ("menu", "promo"),
    ];
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    LABELS.iter().find_map(|&(label, tag)| {
        let rest = word.strip_prefix(label)?;
        let numbered = digits(rest)
            || rest
                .split_once('v')
                .is_some_and(|(number, version)| digits(number) && digits(version));
        (rest.is_empty() || numbered).then_some(ExtraLabel { tag, numbered })
    })
}

/// The label of a file called nothing but that, its tags in brackets
/// aside. `stem` is lower case.
fn lone_label(stem: &str) -> Option<ExtraLabel> {
    let mut depth = 0_i32;
    let bare: String = stem
        .chars()
        .map(|c| match c {
            '[' | '(' => {
                depth += 1;
                ' '
            }
            ']' | ')' => {
                depth -= 1;
                ' '
            }
            c if depth > 0 || !c.is_alphanumeric() => ' ',
            c => c,
        })
        .collect();
    let mut words = bare.split_whitespace();
    let only = words.next()?;
    words.next().is_none().then(|| extra_label(only))?
}

/// `sample` as a word after the one that reads as the episode (a bare
/// number, or `s01e01`): the release's own mark, not a word of the
/// show's name. `words` are lower case.
fn sample_after_episode(words: &[&str]) -> bool {
    let is_episode = |word: &str| {
        let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
        digits(word)
            || word
                .strip_prefix('s')
                .and_then(|rest| rest.split_once('e'))
                .is_some_and(|(season, episode)| digits(season) && digits(episode))
    };
    words
        .iter()
        .position(|word| is_episode(word))
        .is_some_and(|at| words[at + 1..].contains(&"sample"))
}

/// `op1v2`, `ed02v3`: an opening or ending with a number and then a
/// version, and nothing else in the word. A letter in the version's
/// place is not taken for one, as it is after `ncop` / `nced`: `ed2k`
/// is a word.
fn versioned_credit(word: &str) -> bool {
    let Some(rest) = word.strip_prefix("op").or_else(|| word.strip_prefix("ed")) else {
        return false;
    };
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    rest[digits..]
        .strip_prefix('v')
        .is_some_and(|version| !version.is_empty() && version.chars().all(|c| c.is_ascii_digit()))
}

/// The episodes a torrent file name parses to, series-relative: an
/// absolute-numbered file (`- 56` when `cumulative_prior_episodes` is
/// 47) is episode 9, the number the Wanted page asks the picker for and
/// the import files it under. See `PreviewFile::episodes`.
#[cfg(test)]
pub(crate) fn file_episodes(name: &str, cumulative_prior_episodes: i32) -> Vec<i32> {
    file_episodes_for(name, cumulative_prior_episodes, &Default::default())
}

/// [`file_episodes`] for a known series: a number in the series' own name
/// is never an episode (`Mob Psycho 100 (BD).mkv`), and a bare number
/// reads by the series' numbering (a split part's `- 07` is its episode 6,
/// its `- 01` none). Nor does another season's file hold one, in a pack of
/// several (`cour_tags::is_another_seasons`).
pub(crate) fn file_episodes_for(
    name: &str,
    numbering: impl Into<crate::services::numbering::Numbering>,
    anchors: &crate::services::release_title::SeriesAnchors,
) -> Vec<i32> {
    if !crate::services::auto_search::is_media_filename(name) {
        return Vec::new();
    }
    let numbering = numbering.into();
    match crate::services::media::parse_file_path_for(name, anchors) {
        Some(span)
            if !span.special
                && !crate::services::cour_tags::is_another_seasons(&numbering, name, &span) =>
        {
            crate::services::grab_commit::file_slot_episodes(span, numbering).collect()
        }
        _ => Vec::new(),
    }
}

/// POST body for `/api/grab/confirm`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrabConfirmForm {
    pub preview_id: String,
    /// Indices into the preview's `file_list` the user kept checked. The
    /// rest are set unwanted. The kept ones are set wanted explicitly:
    /// qBit's `add_torrent_paused` leaves every file at priority 0.
    pub wanted_indices: Vec<usize>,
    /// The user clicked Unblock and continue: every `failed` row for the
    /// hash becomes `replaced`, pointing at the new grab. Without it the
    /// grab still goes through, but the blocklist keeps the old entry.
    #[serde(default)]
    pub unblock: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrabConfirmResult {
    pub ok: bool,
    /// Failure to set the unwanted files unwanted. Best effort: the grab
    /// still commits and those files keep the client's default priority.
    /// A failure on the wanted files fails the confirm with 502 instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_priority_errors: Vec<String>,
    /// For a grab made with no series (the Search page): how it was
    /// linked to the library (`LibraryLinkOutcome::tag`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_status: Option<String>,
    /// The linked or added series' title, or the title of the match
    /// that was not linked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_title: Option<String>,
}

/// `link_status` and `series_title` for a link outcome, as the direct
/// Search-page grab reports them: a library series by its title in the
/// user's title language, a match that was not linked by the
/// provider's.
async fn link_report(
    db: &sqlx::SqlitePool,
    outcome: &crate::services::library_link::LibraryLinkOutcome,
) -> (String, Option<String>) {
    use crate::services::library_link::{self, LibraryLinkOutcome};
    let title = match outcome {
        LibraryLinkOutcome::LinkedExisting { series, .. }
        | LibraryLinkOutcome::LinkedByAnilist { series, .. }
        | LibraryLinkOutcome::AutoAdded { series, .. } => {
            let language = library_link::title_language(db).await;
            let picked = library_link::pick_title(
                &language,
                &series.title_english,
                &series.title_romaji,
                &series.title_native,
            );
            Some(if picked.is_empty() {
                series.title.clone()
            } else {
                picked.to_string()
            })
        }
        LibraryLinkOutcome::AmbiguousMatch { al_title, .. }
        | LibraryLinkOutcome::HoldsMore { al_title }
        | LibraryLinkOutcome::AutoAddDisabled { al_title, .. }
        | LibraryLinkOutcome::DetailFetchFailed { al_title, .. } => Some(al_title.clone()),
        LibraryLinkOutcome::SeriesNotSaved { .. }
        | LibraryLinkOutcome::SearchFailed { .. }
        | LibraryLinkOutcome::NoMatch { .. } => None,
    };
    (outcome.tag().to_string(), title)
}

/// POST body for `/api/grab/cancel`: the preview by its id, or, for a
/// page that is going away before the preview request has answered and
/// so has no id yet, by the release's info hash.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrabCancelForm {
    #[serde(default)]
    pub preview_id: String,
    #[serde(default)]
    pub info_hash: Option<String>,
}

/// The `title` from the modal's `release_metadata_json`, `None` when the
/// blob has none.
pub(crate) fn extract_release_title(release_metadata_json: &str) -> Option<String> {
    if release_metadata_json.trim().is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(release_metadata_json).ok()?;
    let title = value.get("title")?.as_str()?.trim();
    if title.is_empty() {
        None
    } else {
        Some(title.into())
    }
}

/// The `is_batch` flag from the modal's `release_metadata_json`: the
/// search listing's own batch reading. Prefer it to `files.len() > 1`,
/// which counts an episode shipped with `.ass` / `.srt` beside it as a
/// batch, and a batch of a finished series is inferred to be BluRay.
pub(crate) fn extract_release_is_batch(release_metadata_json: &str) -> Option<bool> {
    if release_metadata_json.trim().is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(release_metadata_json).ok()?;
    value.get("is_batch").and_then(|v| v.as_bool())
}

fn generate_preview_id() -> String {
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

async fn require_download_client(
    state: &AppState,
) -> Result<
    std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    (StatusCode, String),
> {
    state.default_download_client().await.ok_or((
        StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))
}

/// The response for a preview already in flight for this hash: its
/// session, so a second tab or click joins it. Only for the series it was
/// opened for (or for none, both times): Confirm records the download for
/// the session's own series, whichever page it is clicked on.
fn join_open_preview(
    existing: pending_grabs::PendingGrab,
    series_id: Option<i64>,
) -> Result<Json<GrabPreviewCreated>, (StatusCode, String)> {
    if existing.series_id != series_id {
        return Err((
            StatusCode::CONFLICT,
            "This release is open in another file picker. Confirm or close that one first. \
             If you see none, try again in a few minutes."
                .to_string(),
        ));
    }
    Ok(Json(GrabPreviewCreated {
        preview_id: existing.preview_id,
        status: if !existing.error_message.is_empty() {
            "error".to_string()
        } else if existing.file_list_json.is_empty() {
            "fetching_metadata".to_string()
        } else {
            "ready".to_string()
        },
    }))
}

#[utoipa::path(
    post,
    path = "/api/grab/preview",
    tag = "Grab",
    summary = "Open a pending grab preview (interactive file picker)",
    description = "Adds the torrent in a paused state and returns a \
        preview_id the modal uses to poll for the file list. May block \
        up to ~10s on qBittorrent while it waits for metadata before \
        returning (qBit 5.x can't publish files while stopped, so the \
        AddOutcome — needed to decide whether to store we_added_torrent=true \
        — must be resolved synchronously). Subsequent metadata waiting for \
        the remaining budget runs in a background task; the modal polls \
        GET /api/grab/preview/{id} for readiness.",
    request_body = GrabPreviewForm,
    responses(
        (status = 200, description = "Preview created; poll the GET endpoint for the file list", body = GrabPreviewCreated),
        (status = 400, description = "Missing url/info_hash or download client not configured"),
        (status = 409, description = "The release is already downloading for another series"),
        (status = 500, description = "Torrent add failed"),
    ),
)]
pub async fn grab_preview(
    State(state): State<AppState>,
    Json(form): Json<GrabPreviewForm>,
) -> Result<Json<GrabPreviewCreated>, (StatusCode, String)> {
    outlive_request(add_for_preview(state, form)).await
}

/// Run what a handler does once it asks a download client for a release,
/// to its end, though the page that asked is closed or reloaded meanwhile.
/// axum drops a handler with its request, and an add can take many
/// seconds: cut there, the client keeps a download Ryokan has not recorded,
/// narrowed or taken back.
pub(crate) async fn outlive_request<T: Send + 'static>(
    work: impl std::future::Future<Output = Result<T, (StatusCode, String)>> + Send + 'static,
) -> Result<T, (StatusCode, String)> {
    tokio::spawn(work).await.unwrap_or_else(|e| {
        Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The grab stopped before it was done: {e}"),
        ))
    })
}

async fn add_for_preview(
    state: AppState,
    form: GrabPreviewForm,
) -> Result<Json<GrabPreviewCreated>, (StatusCode, String)> {
    if form.url.trim().is_empty() || form.info_hash.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "url and info_hash are required".to_string(),
        ));
    }

    let info_hash = form.info_hash.trim().to_ascii_lowercase();

    // Every `DownloadClient` call expects a 40-character v1 hash. Refuse
    // anything else (a v2 hash, a URL-encoded one) with 400 rather than
    // store a row the dedup can't use.
    if info_hash.len() != 40 || !info_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "info_hash must be a 40-char lowercase-hex v1 BitTorrent infohash".to_string(),
        ));
    }

    // Another series' live download is not opened in a picker: Confirm
    // would write a file selection into it. Checked before the client is
    // asked anything. With no series (the Search page) any holder counts.
    if let Some(holder) =
        crate::models::grabbed_torrents::pending_series_for_hash(&state.db, &info_hash).await
        && form.series_id != Some(holder)
    {
        return Err((
            StatusCode::CONFLICT,
            if form.series_id.is_some() {
                "This release is already downloading for another series."
            } else {
                "This release is already downloading."
            }
            .to_string(),
        ));
    }

    // A second tab grabbing the same release joins the first's session.
    // Two sessions would race: the first adds the torrent
    // (we_added_torrent=true), the second sees it present (false), and
    // the first's Cancel deletes the torrent under the second's modal.
    if let Some(existing) = pending_grabs::get_by_hash(&state.db, &info_hash)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
    {
        return join_open_preview(existing, form.series_id);
    }

    // The client is fixed here and stamped on the row: confirm and
    // cancel must reach the client holding the paused torrent.
    let (client, dispatch_client_id) = state
        .client_for_pick(&info_hash, form.indexer_id)
        .await
        .map_err(|why| (StatusCode::BAD_REQUEST, why))?;
    let client_kind = client.sonarr_impl_name().to_string();
    let metadata_json = form.release_metadata.to_string();

    // The add runs inline to learn whether this preview added the
    // torrent (`we_added_torrent`, which gates `grab_cancel`'s delete).
    // Only qBit waits for metadata inside the add, at most 10 s. The row
    // is reserved first (`pending_grabs::reserve`) so a click during the
    // add joins this session.
    let preview_id = generate_preview_id();
    let reserved = pending_grabs::reserve(
        &state.db,
        &preview_id,
        &info_hash,
        &client_kind,
        form.indexer_id,
        form.series_id,
        &metadata_json,
        Some(dispatch_client_id),
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !reserved {
        return match pending_grabs::get_by_hash(&state.db, &info_hash)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        {
            Some(existing) => join_open_preview(existing, form.series_id),
            None => Err((
                StatusCode::CONFLICT,
                "Another preview of this release just finished; try again.".to_string(),
            )),
        };
    }
    let lost = grab_without_download(&state.db, &*client, dispatch_client_id, &info_hash).await;
    let ended = || {
        (
            StatusCode::GATEWAY_TIMEOUT,
            "The download client took too long to add the release. Try again.".to_string(),
        )
    };
    // Kept for the take-back below, when the row itself is gone.
    let row = pending_grabs::get(&state.db, &preview_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or_else(ended)?;
    let outcome = match client.add_torrent_paused(&form.url, &info_hash).await {
        Ok(v) => v,
        Err(e) => {
            let _ = pending_grabs::delete(&state.db, &preview_id).await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, e));
        }
    };
    let we_added = matches!(outcome, AddOutcome::Added);
    // Both have to say so: a list can miss a torrent added a moment ago,
    // and an add can call a torrent new that is still loading.
    if we_added && let Some(grab) = lost {
        end_lost_grab(
            &state.db,
            &grab,
            "not found in client when the release was picked again",
        )
        .await;
    }
    let row_kept = pending_grabs::finish_add(&state.db, &preview_id, we_added)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !row_kept {
        // The picker was closed while the add ran, or the walkaway sweep
        // dropped the row, so nothing would resume or cancel the paused
        // torrent. Take back what this add created, unless another
        // preview has the hash now.
        let taken_over = pending_grabs::get_by_hash(&state.db, &info_hash)
            .await
            .map_or(true, |row| row.is_some());
        let row = pending_grabs::PendingGrab {
            we_added_torrent: we_added,
            ..row
        };
        if !taken_over && let Err(e) = take_back_preview(&state.db, &*client, &row).await {
            tracing::warn!(
                target: "ryokan::handlers::grab",
                preview_id = %preview_id,
                hash = %info_hash,
                error = %e,
                "could not take back the torrent of a preview that ended during its add"
            );
        }
        return Err(ended());
    }

    // Wait for the file list in the background. qBit may have it already;
    // the other clients return from the add before metadata arrives.
    let db = state.db.clone();
    let hash = info_hash.clone();
    let preview_id_for_task = preview_id.clone();
    let series_id = form.series_id;
    tokio::spawn(async move {
        let files = match download_client::wait_for_files(
            client.as_ref(),
            &hash,
            std::time::Duration::from_secs(METADATA_WAIT_SECS),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                let msg = no_file_list(client.as_ref(), &hash, &e).await;
                tracing::warn!(
                    target: "ryokan::handlers::grab",
                    preview_id = %preview_id_for_task,
                    error = %e,
                    "wait_for_files failed; modal will flip to status=error"
                );
                if let Err(db_err) = pending_grabs::set_error(&db, &preview_id_for_task, &msg).await
                {
                    tracing::error!(
                        target: "ryokan::handlers::grab",
                        preview_id = %preview_id_for_task,
                        error = %db_err,
                        "set_error failed"
                    );
                }
                return;
            }
        };
        if we_added {
            stop_until_confirmed(&db, client.as_ref(), &preview_id_for_task, &hash, &files).await;
        }
        // The files are shown with the episodes they are of.
        if let Some(series_id) = series_id {
            library_add::wait_for_metadata(&db, &[series_id]).await;
        }
        let preview_files: Vec<PreviewFile> = files
            .into_iter()
            .map(|f| PreviewFile {
                name: f.name,
                size: f.size,
                episodes: Vec::new(),
                extra: Vec::new(),
            })
            .collect();
        let json = match serde_json::to_string(&preview_files) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("serialize file list failed: {}", e);
                tracing::error!(
                    target: "ryokan::handlers::grab",
                    preview_id = %preview_id_for_task,
                    error = %e,
                    "serialize file list failed"
                );
                let _ = pending_grabs::set_error(&db, &preview_id_for_task, &msg).await;
                return;
            }
        };
        if let Err(e) = pending_grabs::set_file_list(&db, &preview_id_for_task, &json).await {
            tracing::error!(
                target: "ryokan::handlers::grab",
                preview_id = %preview_id_for_task,
                error = %e,
                "set_file_list failed"
            );
            let _ = pending_grabs::set_error(&db, &preview_id_for_task, &e).await;
        }
    });

    Ok(Json(GrabPreviewCreated {
        preview_id,
        status: "fetching_metadata".to_string(),
    }))
}

/// Stop a torrent this preview added before the picker opens on it. The
/// add does that itself, except when the metadata outlasts its own wait:
/// then the torrent still runs with its files wanted, and downloads all of
/// them until Confirm. Confirm, the walkaway sweep and
/// [`hand_to_its_grab`] start it again. Left alone when the preview ended
/// meanwhile or a grab holds the release by now.
///
/// Not by skipping the files, which Deluge takes for a finished torrent
/// and may then fail to remove (`download_client/AGENTS.md`).
async fn stop_until_confirmed(
    db: &sqlx::SqlitePool,
    client: &dyn download_client::DownloadClient,
    preview_id: &str,
    info_hash: &str,
    files: &[download_client::DownloadFile],
) {
    if !files.iter().any(|f| f.wanted)
        || !matches!(pending_grabs::get(db, preview_id).await, Ok(Some(_)))
        || grabbed_torrents::pending_series_for_hash(db, info_hash)
            .await
            .is_some()
    {
        return;
    }
    if let Err(e) = client.pause(info_hash).await {
        tracing::warn!(
            target: "ryokan::handlers::grab",
            preview_id = %preview_id,
            error = %e,
            "could not stop a preview's torrent; it may download before Confirm"
        );
    }
}

/// What the picker says when a release's file list did not come. One that
/// waits in the client's download queue is not started, so neither its
/// tracker nor its seeders are why.
async fn no_file_list(
    client: &dyn download_client::DownloadClient,
    info_hash: &str,
    error: &str,
) -> String {
    let queued = client.list_scoped().await.is_ok_and(|items| {
        items.iter().any(|item| {
            item.hash.eq_ignore_ascii_case(info_hash)
                && item.state_kind == download_client::DownloadItemState::DownloadingQueued
        })
    });
    if queued {
        "The download client's queue is full, so this release has not started and its file list \
         has not arrived. Stalled downloads can fill the queue too. Pause or remove one there, or \
         raise its limit of active downloads, then try again."
            .to_string()
    } else {
        format!(
            "metadata fetch failed: {error}. The tracker may be slow or the release may have no \
             seeders yet."
        )
    }
}

/// Metadata wait for the spawned preview task. On qBit the add's own 10 s
/// wait usually wins first; on the other clients this poll owns the wait,
/// and 20 s covers most cold-DHT magnets. A slower one ends as
/// `status: error`. Keep this above qBit's inner budget, or the poll gives
/// up before qBit would.
const METADATA_WAIT_SECS: u64 = 20;

#[utoipa::path(
    get,
    path = "/api/grab/preview/{preview_id}",
    tag = "Grab",
    summary = "Poll a pending grab's file-list readiness",
    description = "Returns `status: fetching_metadata` until the background \
        metadata fetch completes; then `status: ready` with the file list. \
        Returns 404 after the preview has been confirmed, cancelled, or \
        auto-committed by the sweep — modal should show \"already committed\".",
    params(
        ("preview_id" = String, Path, description = "Opaque id from POST /api/grab/preview"),
    ),
    responses(
        (status = 200, description = "Current status", body = GrabPreviewStatus),
        (status = 404, description = "Preview not found (committed, cancelled, or swept)"),
    ),
)]
pub async fn grab_preview_status(
    State(state): State<AppState>,
    Path(preview_id): Path<String>,
) -> Result<Json<GrabPreviewStatus>, (StatusCode, String)> {
    let row = pending_grabs::get(&state.db, &preview_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or((StatusCode::NOT_FOUND, "preview not found".to_string()))?;

    let release_metadata: serde_json::Value = if row.release_metadata_json.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&row.release_metadata_json).unwrap_or(serde_json::Value::Null)
    };

    // Read on every poll, so an unblock from Downloads shows mid-modal.
    let blocklisted = crate::models::grabbed_torrents::is_blocklisted_for(
        &state.db,
        &row.info_hash,
        row.series_id,
    )
    .await
    .unwrap_or(false);

    // An error from the metadata task wins over fetching / ready.
    if !row.error_message.is_empty() {
        return Ok(Json(GrabPreviewStatus {
            preview_id,
            status: "error".to_string(),
            release_metadata,
            file_list: Vec::new(),
            error: row.error_message,
            blocklisted,
        }));
    }

    if row.file_list_json.is_empty() {
        return Ok(Json(GrabPreviewStatus {
            preview_id,
            status: "fetching_metadata".to_string(),
            release_metadata,
            file_list: Vec::new(),
            error: String::new(),
            blocklisted,
        }));
    }

    let mut file_list: Vec<PreviewFile> =
        serde_json::from_str(&row.file_list_json).unwrap_or_default();
    let awaits_metadata = row
        .series_id
        .is_some_and(|id| library_add::awaits_metadata(&state.db, id));
    let series_row = match row.series_id {
        Some(id) => crate::models::series::get_by_id(&state.db, id)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let release_title = extract_release_title(&row.release_metadata_json).unwrap_or_default();
    // Season tags first (`cour_tags`), the bare numbers by the whole pack
    // after (`GrabSeries::numbering_of`), and neither for another entry's
    // files: as the commit records what is ticked, and the import files it.
    let mut own_names: Vec<String> = file_list.iter().map(|f| f.name.clone()).collect();
    let (series, tags_are_read) = match &series_row {
        Some(series_row) => {
            let names = own_names;
            own_names =
                crate::services::auto_expand::without_other_entries(&state.db, series_row, &names)
                    .await;
            let release = crate::services::cour_tags::Release {
                title: &release_title,
                files: &own_names,
                whole_list: &[],
                listed: &names,
                claimed: &[],
                posted: None,
                is_batch: extract_release_is_batch(&row.release_metadata_json)
                    .unwrap_or(names.len() > 1),
                left_over: own_names != names,
            };
            let numbering = if awaits_metadata {
                None
            } else {
                crate::services::cour_tags::numbering_for(&state.db, series_row, None, &release)
                    .await
            };
            let series = crate::services::grab_commit::GrabSeries::of(&state.db, series_row).await;
            match numbering {
                Some(numbering) => (series.with_numbering(numbering), true),
                None => (series, false),
            }
        }
        None => (Default::default(), true),
    };
    // For a film or one-episode entry, the files as the import reads them:
    // in a pack with its series the numbers are the series', and the file
    // named as the film is the one to pick.
    let single = match &series_row {
        Some(row) => {
            let videos = PackFile::all_of(file_list.iter().map(|f| f.name.as_str()));
            single_entry::read_for_series(&state.db, row, videos).await
        }
        None => None,
    };
    // One or two parses per file; a BD pack has hundreds.
    let file_list = tokio::task::spawn_blocking(move || {
        let numbering =
            series.numbering_of(&release_title, file_list.iter().map(|f| f.name.as_str()));
        let anchors = series.anchors();
        for (idx, (f, own_name)) in file_list.iter_mut().zip(&own_names).enumerate() {
            f.episodes = match &single {
                Some(single) if single.entry == Some(idx) => vec![1],
                Some(single) if single.others.contains(&idx) => Vec::new(),
                // The import leaves the pack's files, or reads them once
                // the series' metadata is in.
                _ if !tags_are_read => Vec::new(),
                _ => file_episodes_for(own_name, numbering, anchors),
            };
            f.extra = file_extra_tags(&f.name, anchors)
                .into_iter()
                .map(str::to_string)
                .collect();
        }
        file_list
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("file parse task failed: {e}"),
        )
    })?;
    Ok(Json(GrabPreviewStatus {
        preview_id,
        status: "ready".to_string(),
        release_metadata,
        file_list,
        error: String::new(),
        blocklisted,
    }))
}

#[utoipa::path(
    post,
    path = "/api/grab/heartbeat/{preview_id}",
    tag = "Grab",
    summary = "Keepalive for an open file-picker modal",
    description = "Bumps the pending grab's heartbeat timestamp so the \
        TTL sweep doesn't treat it as abandoned. Modal should call this \
        every ~30s while open. Returns 404 when the preview has already \
        been swept — modal should stop polling and show \"already committed\".",
    params(
        ("preview_id" = String, Path, description = "Opaque id from POST /api/grab/preview"),
    ),
    responses(
        (status = 200, description = "Heartbeat recorded", body = serde_json::Value),
        (status = 404, description = "Preview not found"),
    ),
)]
pub async fn grab_heartbeat(
    State(state): State<AppState>,
    Path(preview_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let bumped = pending_grabs::bump_heartbeat(&state.db, &preview_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !bumped {
        return Err((StatusCode::NOT_FOUND, "preview not found".to_string()));
    }
    Ok(Json(serde_json::json!({"ok": true})))
}

/// POST body for `/api/grab/selection/{preview_id}`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrabSelectionForm {
    /// Indices into the preview's `file_list` currently ticked.
    pub wanted_indices: Vec<usize>,
}

#[utoipa::path(
    post,
    path = "/api/grab/selection/{preview_id}",
    tag = "Grab",
    summary = "Record the file picker's current selection",
    description = "Stores the ticked file indices on the pending grab so \
        the walkaway auto-commit (the sweep that commits an abandoned \
        picker after its heartbeat lapses) takes that selection rather \
        than every file. The modal posts it when the file list arrives, \
        after every change, and from pagehide. Returns 404 once the \
        preview has been committed or swept.",
    params(
        ("preview_id" = String, Path, description = "Opaque id from POST /api/grab/preview"),
    ),
    request_body = GrabSelectionForm,
    responses(
        (status = 200, description = "Selection recorded", body = serde_json::Value),
        (status = 404, description = "Preview not found"),
    ),
)]
pub async fn grab_selection(
    State(state): State<AppState>,
    Path(preview_id): Path<String>,
    Json(form): Json<GrabSelectionForm>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let mut indices = form.wanted_indices;
    indices.sort_unstable();
    indices.dedup();
    let json = serde_json::to_string(&indices)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let stored = pending_grabs::set_wanted_indices(&state.db, &preview_id, &json)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !stored {
        return Err((StatusCode::NOT_FOUND, "preview not found".to_string()));
    }
    Ok(Json(serde_json::json!({"ok": true})))
}

#[utoipa::path(
    post,
    path = "/api/grab/confirm",
    tag = "Grab",
    summary = "Confirm file selections and commit the grab",
    description = "Applies wanted/unwanted priorities per the user's \
        selection, resumes the torrent, and deletes the pending_grabs \
        row. At least one file must be selected (400 otherwise; the \
        picker disables Confirm at zero). A failed write of the \
        unwanted files is best-effort: the grab still commits and the \
        error is reported in the result. If the client rejects the \
        wanted files or the resume, nothing is committed: the response \
        is 502 and the preview stays, so Confirm can be sent again. It \
        also stays when the database does not take the grab (500). If the \
        torrent runs by then and neither Confirm nor a cancel follows, the \
        walkaway sweep records the grab. \
        Returns 404 if the preview was already committed or swept. \
        \
        NOTE: unlike grab_cancel, confirm does NOT gate on \
        we_added_torrent — the user consciously submitted their \
        selection, so overwriting a pre-existing torrent's priorities \
        is the intended behavior (plan decision #6's \"show current \
        priorities + allow re-apply\" same-hash flow). Prior \
        partial-downloaded files remain on disk; qBit/rTorrent don't \
        delete previously-downloaded data when a file flips to skip, \
        so the data-risk on overwrite is low. The exception is a \
        release that is a grab's download already: for the same \
        series the selection is only added to it and the grab takes \
        the picked episodes on, and for another series the answer is \
        409 with nothing changed.",
    request_body = GrabConfirmForm,
    responses(
        (status = 200, description = "Grab committed", body = GrabConfirmResult),
        (status = 400, description = "preview_id missing, file list not yet populated, or no file selected"),
        (status = 404, description = "Preview not found"),
        (status = 409, description = "The release is downloading for another series; nothing was changed"),
        (status = 500, description = "The database did not take the grab; Confirm can be sent again"),
        (status = 502, description = "The download client rejected the selection or the resume; nothing was committed"),
        (status = 503, description = "The preview's download client is no longer available"),
    ),
)]
pub async fn grab_confirm(
    State(state): State<AppState>,
    Json(form): Json<GrabConfirmForm>,
) -> Result<Json<GrabConfirmResult>, (StatusCode, String)> {
    if form.preview_id.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "preview_id required".into()));
    }

    let row = pending_grabs::get(&state.db, &form.preview_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or((StatusCode::NOT_FOUND, "preview not found".to_string()))?;

    if row.file_list_json.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "file list not yet populated; poll GET first".to_string(),
        ));
    }

    let files: Vec<PreviewFile> = serde_json::from_str(&row.file_list_json).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("stored file list corrupt: {}", e),
        )
    })?;
    let total = files.len();

    // The client the preview added to; the default for a row with no
    // stamp.
    let client = match row.download_client_id {
        Some(id) => match state.client_by_id(id).await {
            Some(c) => c,
            None => {
                // The client was deleted or disabled mid-modal. 503, not
                // the default client, which doesn't hold the torrent.
                // The row is left for the TTL sweep.
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!(
                        "download client #{id} is no longer available; the torrent is still in your client but Ryokan can't manage it from this preview"
                    ),
                ));
            }
        },
        None => require_download_client(&state).await?,
    };

    // Indices out of range are ignored.
    let wanted: Vec<usize> = form
        .wanted_indices
        .into_iter()
        .filter(|&i| i < total)
        .collect();
    // Nothing selected is not a grab (the walkaway sweep reads it as a
    // cancel). Committing it would record the title's whole episode range
    // as grabbed for a torrent that downloads nothing.
    if wanted.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "No files selected. Tick at least one file to grab.".to_string(),
        ));
    }
    let wanted_set: std::collections::HashSet<usize> = wanted.iter().copied().collect();
    let unwanted: Vec<usize> = (0..total).filter(|i| !wanted_set.contains(i)).collect();
    // Sibling auto-expand sees only the selected files, so a sibling
    // whose episodes were all unticked gets no library row.
    let selected_filenames =
        grab_commit::selected_file_names(files.iter().map(|f| f.name.as_str()), &wanted);

    let release_title =
        extract_release_title(&row.release_metadata_json).unwrap_or_else(|| row.info_hash.clone());
    // File count only when the modal sent no batch flag
    // (see `extract_release_is_batch`).
    let is_batch = extract_release_is_batch(&row.release_metadata_json).unwrap_or(total > 1);
    // A Search-page grab names no series. It is looked up here, as the
    // commit would, so the answer can say what it was linked to.
    let mut row = row;
    let mut link = None;

    // A live grab of this hash recorded since the preview opened is
    // checked before the client is asked anything. When it is this
    // series' own, the selection only adds to it: nothing is deselected
    // (what the first grab chose, or a pack routes to a sibling, is not
    // this picker's to skip) and the commit joins it. When it is another
    // series', the grab is refused.
    //
    // A picker with no series is linked first, so it can be told which.
    let held_by =
        crate::models::grabbed_torrents::pending_series_for_hash(&state.db, &row.info_hash).await;
    if held_by.is_some() && row.series_id.is_none() && release_title != row.info_hash {
        let (series_id, outcome) =
            grab_commit::link_series(&state, &row, &selected_filenames, &release_title, is_batch)
                .await
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!(
                            "Ryokan could not save the series, so nothing was grabbed. Try Confirm again. ({e})"
                        ),
                    )
                })?;
        row.series_id = series_id;
        link = outcome;
    }
    let joins = match held_by {
        None => false,
        Some(holder) if row.series_id == Some(holder) => true,
        Some(_) => {
            return Err((
                StatusCode::CONFLICT,
                "This release is already downloading for another series. Nothing was grabbed."
                    .to_string(),
            ));
        }
    };

    // Kept before the client is asked: the walkaway sweep goes by it when the
    // grab can't be recorded below, and the picker's own post of it may have
    // been refused as well.
    let selection = serde_json::to_string(&wanted)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    pending_grabs::set_wanted_indices(&state.db, &form.preview_id, &selection)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Ryokan could not save the file selection, so nothing was grabbed. Try Confirm again. ({e})"
                ),
            )
        })?;

    let mut file_priority_errors: Vec<String> = Vec::new();
    if !joins
        && !unwanted.is_empty()
        && let Err(e) = client
            .set_file_wanted(&row.info_hash, &unwanted, false)
            .await
    {
        file_priority_errors.push(format!("mark unwanted: {}", e));
    }
    // Without the wanted write and the resume nothing downloads (qBit's
    // paused add skips every file; the others stay paused). When either
    // fails nothing is recorded and the preview stays, so Confirm can be
    // sent again. The walkaway sweep refuses the same two cases.
    if let Err(e) = client.set_file_wanted(&row.info_hash, &wanted, true).await {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "The download client did not accept the file selection, so nothing was grabbed. Try Confirm again. ({e})"
            ),
        ));
    }
    if let Err(e) = client.resume(&row.info_hash).await {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "The download client did not start the torrent, so nothing was grabbed. Try Confirm again. ({e})"
            ),
        ));
    }
    // Last, so that a Confirm that failed leaves another app's torrent with
    // that app. A grab recorded for one Ryokan does not list would be marked
    // removed.
    if !row.we_added_torrent
        && let Err(e) = client.take_over(&row.info_hash).await
    {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "The download client did not hand the torrent to Ryokan, so nothing was grabbed. Try Confirm again. ({e})"
            ),
        ));
    }

    pending_grabs::note_started(&form.preview_id, &wanted);

    // Commit before deleting the pending row: a failed commit leaves it for
    // another Confirm, or for the sweep.
    let not_saved = |e: String| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "The torrent started, but Ryokan could not save the grab. Try Confirm again. ({e})"
            ),
        )
    };
    if row.series_id.is_none() && link.is_none() && release_title != row.info_hash {
        let (series_id, outcome) =
            grab_commit::link_series(&state, &row, &selected_filenames, &release_title, is_batch)
                .await
                .map_err(not_saved)?;
        row.series_id = series_id;
        link = outcome;
    }
    let new_grab_id = match (row.series_id, &link) {
        // Looked up just now, and there is no series to record it for.
        (None, Some(_)) => None,
        _ => grab_commit::commit_grab_and_expand(
            &state,
            &row,
            selected_filenames,
            &release_title,
            is_batch,
        )
        .await
        .map_err(not_saved)?,
    };

    // The picked files are the grab's own now. Not for an abandoned picker
    // (`grab_sweep`): it opens with every file ticked, another film's too.
    if joins
        && let Some(id) = new_grab_id
        && let Err(e) = crate::models::grabbed_torrents::add_own_files(&state.db, id, &wanted).await
    {
        logger::warn(
            &state.db,
            LogCategory::Grab,
            "The picked files were not added to the grab, so they may not be imported",
            &format!("{release_title}: {e}"),
        )
        .await;
    }

    // Unblock: needs a new grab id for the `replaced` rows to point at.
    // Scoped to this series: another series' misgrab row for the hash
    // keeps blocking it there.
    if form.unblock
        && let Some(new_id) = new_grab_id
    {
        let _ = crate::models::grabbed_torrents::unblock_by_hash(
            &state.db,
            &row.info_hash,
            new_id,
            row.series_id,
        )
        .await;
        // A release the user unblocked is never flagged again.
        let _ = crate::models::grabbed_torrents::whitelist_by_hash(
            &state.db,
            &row.info_hash,
            row.series_id,
        )
        .await;
    }

    pending_grabs::delete(&state.db, &form.preview_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let (link_status, series_title) = match &link {
        Some(outcome) => {
            let (status, title) = link_report(&state.db, outcome).await;
            (Some(status), title)
        }
        None => (None, None),
    };
    Ok(Json(GrabConfirmResult {
        ok: file_priority_errors.is_empty(),
        file_priority_errors,
        link_status,
        series_title,
    }))
}

/// How old a grab is before a client that doesn't list it has lost it.
/// qBittorrent and rTorrent fetch a `.torrent` link after answering the
/// add, so the download shows up moments later.
const GRAB_ARRIVAL_SECS: i64 = 5;

/// The `pending` grab of this release when `client` no longer has its
/// download: removed in the client's own UI a moment ago, and no reconcile
/// has ended the row yet. Asked before the release is added again, which
/// puts the hash back and hides the loss from every reconcile.
///
/// `None` when in doubt: a list that failed (a client restarting), or a
/// grab that went to another client. A held misgrab is the misgrab
/// sweep's to end.
///
/// The client's whole list is read, not Ryokan's part of it: a torrent
/// that has lost its label is still there.
async fn grab_without_download(
    db: &sqlx::SqlitePool,
    client: &dyn crate::services::download_client::DownloadClient,
    client_id: i64,
    info_hash: &str,
) -> Option<GrabbedTorrent> {
    let pending = || async {
        grabbed_torrents::get_pending_by_hash(db, info_hash)
            .await
            .ok()
            .flatten()
    };
    // A grab whose client has not answered yet has its row and no torrent.
    let series_id = pending().await?.series_id;
    drop(grabbed_torrents::close_series_gate(series_id).await);
    let grab = pending().await?;
    if grab.download_client_id != Some(client_id) || grab.verification.as_deref() == Some("misgrab")
    {
        return None;
    }
    let gone = || async {
        client.list_all().await.is_ok_and(|items| {
            !items
                .iter()
                .any(|item| item.hash.eq_ignore_ascii_case(info_hash))
        })
    };
    if !gone().await {
        return None;
    }
    let age = crate::services::datetime::sqlite_age_secs(&grab.grabbed_at)?;
    if age < GRAB_ARRIVAL_SECS {
        let wait = (GRAB_ARRIVAL_SECS - age.max(0)) as u64;
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        if !gone().await {
            return None;
        }
    }
    Some(grab)
}

/// End the series' own grab of a release its client no longer has, for a
/// path that grabs the release again with no picker. Called before that
/// grab's row is written: joined to the old row, the release would be added
/// plainly and all of a pack would download.
///
/// The picker also waits for its add to call the release new. An add that
/// narrows does not say, so this goes by the client's list alone.
pub(crate) async fn end_own_grab_if_lost(
    db: &sqlx::SqlitePool,
    client: &dyn crate::services::download_client::DownloadClient,
    client_id: i64,
    series_id: Option<i64>,
    info_hash: &str,
) {
    let holder = grabbed_torrents::pending_series_for_hash(db, info_hash).await;
    if holder.is_none() || holder != series_id {
        return;
    }
    if let Some(grab) = grab_without_download(db, client, client_id, info_hash).await {
        end_lost_grab(
            db,
            &grab,
            "not found in client when the release was grabbed again",
        )
        .await;
    }
}

/// End a grab whose download has left its client, as the reconcile would.
/// `how` says in the log how that is known.
///
/// Left `pending`, it would pass for the owner of the same release picked
/// again: Confirm would skip no unticked file, closing the picker would
/// start the whole release, and the pick would go to the client the old
/// download was in.
pub(crate) async fn end_lost_grab(db: &sqlx::SqlitePool, grab: &GrabbedTorrent, how: &str) {
    let ended =
        grabbed_torrents::end_unless_filing(db, grab.id, grabbed_torrents::Ending::Removed).await;
    if !matches!(ended, Ok(grabbed_torrents::Ended::Yes)) {
        return;
    }
    let _ = episode_tags::end_rows_of_grab(
        db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Removed,
    )
    .await;
    logger::info(
        db,
        LogCategory::Grab,
        &format!("Item removed from download client: '{}'", grab.torrent_name),
        &format!("Marking as removed ({how})"),
    )
    .await;
}

/// Take the torrent a preview added out of its client, for a preview that
/// ends without a grab. Not when it is a recorded grab by now: a preview
/// row can outlive its own commit, and deleting would leave the episodes
/// marked grabbed with nothing coming.
///
/// A grab recorded before the preview opened doesn't count: its torrent
/// had left the client, and the re-added one is nobody's.
///
/// Never with its files. The add stops the torrent before it downloads (on
/// all but Deluge with every file skipped), so whatever it holds on disk
/// was there before the add (a release downloaded before Ryokan, a torrent
/// removed with its data kept), which the client adopts by hash-checking
/// it. A check still running reads as no progress, so the file list can't
/// prove the folder empty either. On rTorrent the delete would take the
/// whole folder.
pub(crate) async fn take_back_preview(
    db: &sqlx::SqlitePool,
    client: &dyn crate::services::download_client::DownloadClient,
    row: &pending_grabs::PendingGrab,
) -> Result<(), String> {
    use crate::models::grabbed_torrents::HashGrabbed;
    if !row.we_added_torrent || row.info_hash.is_empty() {
        return Ok(());
    }
    if crate::models::grabbed_torrents::grabbed_since(db, &row.info_hash, row.created_at).await
        == HashGrabbed::Since
    {
        return hand_to_its_grab(db, client, &row.info_hash).await;
    }
    // The preview's row can outlive this when the database is busy.
    pending_grabs::forget_started(&row.preview_id);
    client.delete(&row.info_hash, false).await
}

/// A grab was recorded while the picker was open, and its add found the
/// preview's torrent still paused (on qBit, every file skipped). Start it,
/// and when no file is wanted make every file wanted, as a plain add
/// would. Files somebody chose stay as chosen.
///
/// Only for a grab known to be under way: an unreadable table also reads
/// as "grabbed since", and then the torrent is left alone.
async fn hand_to_its_grab(
    db: &sqlx::SqlitePool,
    client: &dyn crate::services::download_client::DownloadClient,
    info_hash: &str,
) -> Result<(), String> {
    if crate::models::grabbed_torrents::pending_series_for_hash(db, info_hash)
        .await
        .is_none()
    {
        return Ok(());
    }
    let files = client.get_files(info_hash).await?;
    if !files.is_empty() && files.iter().all(|f| !f.wanted) {
        let all: Vec<usize> = (0..files.len()).collect();
        client.set_file_wanted(info_hash, &all, true).await?;
    }
    client.resume(info_hash).await
}

#[utoipa::path(
    post,
    path = "/api/grab/cancel",
    tag = "Grab",
    summary = "Cancel a pending grab",
    description = "Deletes the torrent from the download client (when the \
        preview added it) and drops the pending_grabs row. The file picker \
        calls it whenever it is closed without Confirm, and when its page \
        goes away: only Confirm grabs.",
    request_body = GrabCancelForm,
    responses(
        (status = 200, description = "Canceled", body = serde_json::Value),
        (status = 404, description = "Preview not found"),
        (status = 500, description = "Download client error"),
    ),
)]
pub async fn grab_cancel(
    State(state): State<AppState>,
    Json(form): Json<GrabCancelForm>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // By hash when the page left before the preview answered with an id.
    // Otherwise the walkaway sweep would grab every file. A cancel during
    // the add drops the reserved row, and `add_for_preview`, which goes on
    // without its page, then takes back the torrent it added.
    let by_hash = form
        .info_hash
        .as_deref()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit()));
    let found = if !form.preview_id.is_empty() {
        pending_grabs::get(&state.db, &form.preview_id).await
    } else if let Some(hash) = by_hash {
        pending_grabs::get_by_hash(&state.db, &hash).await
    } else {
        Ok(None)
    };
    let row = found
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or((StatusCode::NOT_FOUND, "preview not found".to_string()))?;
    let preview_id = row.preview_id.clone();

    // The client the preview added to, as in confirm. A vanished client
    // skips the delete; the torrent stays there for the user to remove.
    let client_opt: Option<std::sync::Arc<dyn crate::services::download_client::DownloadClient>> =
        match row.download_client_id {
            Some(id) => state.client_by_id(id).await,
            None => state.default_download_client().await,
        };

    // Delete only a torrent this preview added and that is not a
    // recorded grab (`take_back_preview`). One already in the client may
    // be the user's own. The row is dropped either way.
    if let Some(client) = client_opt
        && let Err(e) = take_back_preview(&state.db, &*client, &row).await
    {
        tracing::warn!(
            target: "ryokan::handlers::grab",
            preview_id = %preview_id,
            hash = %row.info_hash,
            error = %e,
            "download client delete failed during cancel; proceeding with pending-row cleanup"
        );
    }

    pending_grabs::delete(&state.db, &preview_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(serde_json::json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
    };
    use crate::test_support::{
        NARUTO_SHIPPUDEN, build_test_app_state, in_memory_pool, seed_sequel, seed_series,
    };
    use async_trait::async_trait;

    /// A `DownloadClient` that accepts every call.
    struct NoopClient;

    #[async_trait]
    impl DownloadClient for NoopClient {
        async fn test(&self) -> Result<String, String> {
            Ok("noop".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    // Passes `grab_preview`'s hash check.
    const VALID_HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

    #[tokio::test]
    async fn preview_status_404_when_missing() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let res = grab_preview_status(State(state), Path("nope".to_string())).await;
        assert!(matches!(res, Err((StatusCode::NOT_FOUND, _))));
    }

    #[tokio::test]
    async fn preview_status_fetching_then_ready() {
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{\"title\":\"t\"}",
            true,
            None,
        )
        .await
        .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let status = grab_preview_status(State(state.clone()), Path("pid-1".to_string()))
            .await
            .unwrap();
        assert_eq!(status.status, "fetching_metadata");
        assert!(status.file_list.is_empty());

        // Populate file list → status flips to ready.
        let files = vec![PreviewFile {
            name: "episode_1.mkv".into(),
            size: 8192,
            episodes: Vec::new(),
            extra: Vec::new(),
        }];
        pending_grabs::set_file_list(&db, "pid-1", &serde_json::to_string(&files).unwrap())
            .await
            .unwrap();

        let status = grab_preview_status(State(state), Path("pid-1".to_string()))
            .await
            .unwrap();
        assert_eq!(status.status, "ready");
        assert_eq!(status.file_list.len(), 1);
        assert_eq!(status.file_list[0].name, "episode_1.mkv");
    }

    /// `251` of a sequel with 220 episodes before it and 500 of its own.
    #[tokio::test]
    async fn preview_labels_a_long_sequels_files_with_its_own_numbers() {
        let db = in_memory_pool().await;
        let series_id = seed_sequel(&db, &NARUTO_SHIPPUDEN).await;
        pending_grabs::create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            Some(series_id),
            "{\"title\":\"Naruto Shippuden 251-500 1080p AV1 BD+WEB Dual Audio\"}",
            true,
            None,
        )
        .await
        .unwrap();
        let files: Vec<PreviewFile> = (251..=500)
            .map(|n| PreviewFile {
                name: format!("Naruto Shippuden {n} [1080p BD AV1 Dual Audio].mkv"),
                size: 8192,
                episodes: Vec::new(),
                extra: Vec::new(),
            })
            .collect();
        pending_grabs::set_file_list(&db, "pid-1", &serde_json::to_string(&files).unwrap())
            .await
            .unwrap();

        let state = build_test_app_state(db, None);
        let status = grab_preview_status(State(state), Path("pid-1".to_string()))
            .await
            .unwrap();
        let labels: Vec<Vec<i32>> = status
            .file_list
            .iter()
            .map(|f| f.episodes.clone())
            .collect();
        assert_eq!(labels, (251..=500).map(|n| vec![n]).collect::<Vec<_>>());
    }

    /// A pack of both seasons, opened for the second one's second part:
    /// only `S02E14` to `S02E25` are its episodes, and season 1's files are
    /// labelled with none.
    #[tokio::test]
    async fn preview_labels_only_the_series_own_season_of_a_pack_of_two() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1, "Show Title").await;
        crate::services::cour_tags::fixtures::make_rezero_part_2(&db, series_id).await;
        pending_grabs::create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            Some(series_id),
            "{\"title\":\"[Group] Re Zero S1+S2+OVAs+Movies [BD][1080p]\"}",
            true,
            None,
        )
        .await
        .unwrap();
        let mut files: Vec<PreviewFile> = Vec::new();
        for season in [1, 2] {
            files.extend((1..=25).map(|n| PreviewFile {
                name: format!("Season {season}/ReZERO - S{season:02}E{n:02}.mkv"),
                size: 8192,
                episodes: Vec::new(),
                extra: Vec::new(),
            }));
        }
        pending_grabs::set_file_list(&db, "pid-1", &serde_json::to_string(&files).unwrap())
            .await
            .unwrap();

        let state = build_test_app_state(db, None);
        let status = grab_preview_status(State(state), Path("pid-1".to_string()))
            .await
            .unwrap();
        let labelled: Vec<(&str, &[i32])> = status
            .file_list
            .iter()
            .filter(|f| !f.episodes.is_empty())
            .map(|f| (f.name.as_str(), f.episodes.as_slice()))
            .collect();
        let expected: Vec<(String, Vec<i32>)> = (1..=12)
            .map(|n| (format!("Season 2/ReZERO - S02E{}.mkv", n + 13), vec![n]))
            .collect();
        assert_eq!(
            labelled,
            expected
                .iter()
                .map(|(name, eps)| (name.as_str(), eps.as_slice()))
                .collect::<Vec<_>>()
        );
    }

    /// A long show's pack in season folders is its own from the first file
    /// to the last.
    #[tokio::test]
    async fn preview_labels_every_folder_of_a_long_show() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        for show in crate::services::cour_tags::fixtures::LONG_SHOWS {
            let db = in_memory_pool().await;
            let series_id = seed_series(&db, 1, "Show Title").await;
            show.make(&db, series_id).await;
            pending_grabs::create(
                &db,
                "pid-1",
                "abc",
                "qbittorrent",
                None,
                Some(series_id),
                "{\"title\":\"[Group] Show Title S1+S2+S3+S4 [BD][1080p]\"}",
                true,
                None,
            )
            .await
            .unwrap();
            let files: Vec<PreviewFile> = show
                .files()
                .into_iter()
                .map(|name| PreviewFile {
                    name,
                    size: 8192,
                    episodes: Vec::new(),
                    extra: Vec::new(),
                })
                .collect();
            pending_grabs::set_file_list(&db, "pid-1", &serde_json::to_string(&files).unwrap())
                .await
                .unwrap();

            let state = build_test_app_state(db, None);
            let status = grab_preview_status(State(state), Path("pid-1".to_string()))
                .await
                .unwrap();
            let labels: Vec<Vec<i32>> = status
                .file_list
                .iter()
                .map(|f| f.episodes.clone())
                .collect();
            let expected: Vec<Vec<i32>> = (1..=show.episodes).map(|n| vec![n]).collect();
            assert_eq!(labels, expected);
        }
    }

    /// The Wanted page ticks the files whose `episodes` hold the wanted
    /// one, 1 for a film. In a pack with the series that is the film's own
    /// file, not the season's `S01E01`, and the grab covers the film alone.
    #[tokio::test]
    async fn preview_offers_the_films_own_file_as_its_episode() {
        use crate::models::metadata_cache;
        use crate::services::anilist::AnimeDetail;

        let db = in_memory_pool().await;
        let film = seed_series(&db, 131573, "JUJUTSU KAISEN 0").await;
        sqlx::query("UPDATE series SET format = 'MOVIE', episodes = 1 WHERE id = ?")
            .bind(film)
            .execute(&db)
            .await
            .unwrap();
        let detail: AnimeDetail = serde_json::from_value(serde_json::json!({
            "id": 131573,
            "id_mal": null,
            "title_romaji": "Jujutsu Kaisen 0",
            "title_english": "JUJUTSU KAISEN 0",
            "title_native": "",
            "cover_url": "",
            "banner_url": "",
            "format": "MOVIE",
            "status": "FINISHED",
            "status_display": "Finished",
            "episodes": 1,
            "duration": 104,
            "season": "",
            "season_year": 2021,
            "end_year": 2021,
            "description": "",
            "genres": [],
            "average_score": null,
            "average_score_display": null,
            "score_is_ten_point": false,
            "score_class": "",
            "next_airing_episode": null,
            "next_airing_at": null,
            "synonyms": [],
            "streaming_episodes": [],
            "relations": [{
                "id": 113415,
                "id_mal": null,
                "title_romaji": "Jujutsu Kaisen",
                "title_english": "JUJUTSU KAISEN",
                "title_native": "",
                "cover_url": "",
                "format": "TV",
                "status": "FINISHED",
                "status_display": "Finished",
                "episodes": 24,
                "relation_type": "SEQUEL",
                "season_year": 2020,
                "media_type": "ANIME",
            }],
        }))
        .unwrap();
        metadata_cache::upsert(&db, film, 131573, None, &detail)
            .await
            .unwrap();
        let mut names: Vec<String> = (1..=24)
            .map(|n| {
                format!("[Sokudo] Jujutsu Kaisen - S01E{n:02} [1080p BD AV1][multi audio].mkv")
            })
            .collect();
        names.push("[Sokudo] Jujutsu Kaisen 0 [1080p BD AV1][multi audio].mkv".to_string());
        let files: Vec<PreviewFile> = names
            .iter()
            .map(|name| PreviewFile {
                name: name.clone(),
                size: 8192,
                episodes: Vec::new(),
                extra: Vec::new(),
            })
            .collect();
        pending_grabs::create(
            &db,
            "pid-film",
            VALID_HASH,
            "qbittorrent",
            None,
            Some(film),
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "pid-film", &serde_json::to_string(&files).unwrap())
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let status = grab_preview_status(State(state), Path("pid-film".to_string()))
            .await
            .unwrap();
        let offered: Vec<usize> = status
            .file_list
            .iter()
            .enumerate()
            .filter(|(_, f)| f.episodes.contains(&1))
            .map(|(idx, _)| idx)
            .collect();
        assert_eq!(offered, [24]);
        assert!(status.file_list[..24].iter().all(|f| f.episodes.is_empty()));

        // Every file kept, and the film's alone.
        for kept in [(0..25).collect(), vec![24]] {
            let kept = grab_commit::selected_file_names(names.iter().map(String::as_str), &kept);
            let title = "[Sokudo] Jujutsu Kaisen S1+0 Movie [1080p BD AV1][dual audio]";
            let series = grab_commit::GrabSeries::load(&db, film).await;
            let covers = grab_commit::committed_episodes(&db, film, title, &kept, &series).await;
            assert_eq!(covers, [1]);
        }
    }

    #[tokio::test]
    async fn heartbeat_200_when_present_404_when_gone() {
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let ok = grab_heartbeat(State(state.clone()), Path("pid-1".to_string())).await;
        assert!(ok.is_ok());

        pending_grabs::delete(&db, "pid-1").await.unwrap();
        let missing = grab_heartbeat(State(state), Path("pid-1".to_string())).await;
        assert!(matches!(missing, Err((StatusCode::NOT_FOUND, _))));
    }

    #[tokio::test]
    async fn confirm_rejects_empty_preview_id() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "".to_string(),
                wanted_indices: vec![0],
                unblock: false,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));
    }

    #[tokio::test]
    async fn confirm_404_when_missing() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "nope".to_string(),
                wanted_indices: vec![],
                unblock: false,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::NOT_FOUND, _))));
    }

    #[tokio::test]
    async fn confirm_400_when_file_list_empty() {
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-1".to_string(),
                wanted_indices: vec![],
                unblock: false,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));
    }

    #[tokio::test]
    async fn preview_rejects_empty_url_or_hash() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let res = grab_preview(
            State(state.clone()),
            Json(GrabPreviewForm {
                url: "".into(),
                info_hash: "abc".into(),
                series_id: None,
                release_metadata: serde_json::Value::Null,
                indexer_id: None,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));

        let res = grab_preview(
            State(state),
            Json(GrabPreviewForm {
                url: "magnet:?xt=urn:btih:abc".into(),
                info_hash: "".into(),
                series_id: None,
                release_metadata: serde_json::Value::Null,
                indexer_id: None,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));
    }

    #[tokio::test]
    async fn preview_400_when_client_not_configured() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let res = grab_preview(
            State(state),
            Json(GrabPreviewForm {
                url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                info_hash: VALID_HASH.into(),
                series_id: Some(42),
                release_metadata: serde_json::json!({"title": "test"}),
                indexer_id: None,
            }),
        )
        .await;
        // Past the hash check, `require_download_client` answers 400:
        // the fixture has no client.
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));
    }

    #[tokio::test]
    async fn preview_rejects_non_hex_info_hash_with_400() {
        // A v2 hash, a bare title, or any non-40-hex input never reaches
        // the database.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        // 64-char "v2-like" input.
        let too_long = "a".repeat(64);
        let res = grab_preview(
            State(state.clone()),
            Json(GrabPreviewForm {
                url: "magnet:?xt=urn:btih:abc".into(),
                info_hash: too_long,
                series_id: None,
                release_metadata: serde_json::Value::Null,
                indexer_id: None,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));

        // 40 characters, not hex.
        let bad_chars = "z".repeat(40);
        let res = grab_preview(
            State(state),
            Json(GrabPreviewForm {
                url: "magnet:?xt=urn:btih:abc".into(),
                info_hash: bad_chars,
                series_id: None,
                release_metadata: serde_json::Value::Null,
                indexer_id: None,
            }),
        )
        .await;
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));
    }

    // A live preview for the hash is returned before the client is
    // touched: with no client configured, the call still succeeds.
    #[tokio::test]
    async fn preview_dedupes_same_hash_in_flight_modal() {
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "pid-existing",
            VALID_HASH,
            "qbittorrent",
            None,
            None,
            "{\"title\":\"tab-1 snapshot\"}",
            true,
            None,
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let res = grab_preview(
            State(state),
            Json(GrabPreviewForm {
                url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                info_hash: VALID_HASH.into(),
                series_id: None,
                release_metadata: serde_json::json!({"title": "tab-2 request"}),
                indexer_id: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(res.preview_id, "pid-existing");
        assert_eq!(res.status, "fetching_metadata");
    }

    /// The picker open for one series is not handed to another series' page,
    /// nor to the Search page: its Confirm would record the download for the
    /// series it was opened for.
    #[tokio::test]
    async fn an_open_preview_is_joined_only_for_its_own_series() {
        let db = in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 309, "First").await;
        let second = crate::test_support::seed_series(&db, 310, "Second").await;
        pending_grabs::create(
            &db,
            "pid-first",
            VALID_HASH,
            "qbittorrent",
            None,
            Some(first),
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(NoopClient)));
        let preview = |series_id: Option<i64>| {
            grab_preview(
                State(state.clone()),
                Json(GrabPreviewForm {
                    url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                    info_hash: VALID_HASH.into(),
                    series_id,
                    release_metadata: serde_json::json!({"title": PACK_TITLE}),
                    indexer_id: None,
                }),
            )
        };

        for series_id in [Some(second), None] {
            let (status, text) = preview(series_id).await.expect_err("not joined");
            assert_eq!(status, StatusCode::CONFLICT, "{series_id:?}");
            assert!(text.contains("open in another file picker"), "{text}");
        }
        let open = pending_grabs::get_by_hash(&db, VALID_HASH)
            .await
            .unwrap()
            .expect("the first picker's session is still there");
        assert_eq!(
            (open.preview_id.as_str(), open.series_id),
            ("pid-first", Some(first))
        );

        let joined = preview(Some(first)).await.expect("a second tab of its own");
        assert_eq!(joined.preview_id, "pid-first");
    }

    #[tokio::test]
    async fn preview_does_not_dedupe_onto_error_row_from_prior_tab() {
        // A preview whose metadata fetch failed is not joined: a new one
        // would see that error until the TTL sweep. The fall-through
        // shows as the no-client 400.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "pid-failed",
            VALID_HASH,
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_error(&db, "pid-failed", "metadata fetch timed out")
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        let res = grab_preview(
            State(state),
            Json(GrabPreviewForm {
                url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                info_hash: VALID_HASH.into(),
                series_id: None,
                release_metadata: serde_json::Value::Null,
                indexer_id: None,
            }),
        )
        .await;
        assert!(
            matches!(res, Err((StatusCode::BAD_REQUEST, _))),
            "error-row dedup suppression failed; got {res:?}"
        );
    }

    /// An add as slow as rTorrent's metadata wait: the walkaway sweep
    /// drops the reserved row while it runs (simulated by deleting it
    /// from inside the add). Records the hashes it is asked to delete,
    /// and whether with their files.
    struct SweptDuringAddClient {
        db: sqlx::SqlitePool,
        deletes: std::sync::Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl DownloadClient for SweptDuringAddClient {
        async fn test(&self) -> Result<String, String> {
            Ok("ok".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            sqlx::query("DELETE FROM pending_grabs")
                .execute(&self.db)
                .await
                .unwrap();
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
            self.deletes
                .lock()
                .unwrap()
                .push((hash.to_string(), delete_files));
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "rTorrent"
        }
    }

    #[tokio::test]
    async fn a_preview_swept_during_a_slow_add_takes_its_torrent_back() {
        // Otherwise the torrent stays paused with no row to resume or
        // cancel it.
        let db = in_memory_pool().await;
        let client = std::sync::Arc::new(SweptDuringAddClient {
            db: db.clone(),
            deletes: std::sync::Mutex::new(Vec::new()),
        });
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let res = grab_preview(
            State(state),
            Json(GrabPreviewForm {
                url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                info_hash: VALID_HASH.into(),
                series_id: None,
                release_metadata: serde_json::Value::Null,
                indexer_id: None,
            }),
        )
        .await;
        assert!(
            matches!(res, Err((StatusCode::GATEWAY_TIMEOUT, _))),
            "got {res:?}"
        );
        assert_eq!(
            *client.deletes.lock().unwrap(),
            vec![(VALID_HASH.to_string(), false)],
            "files already in the download folder were adopted by the add"
        );
        assert_eq!(pending_grabs::count(&db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn the_add_refreshes_the_preview_heartbeat() {
        // The reserve stamps the heartbeat before the add; the add's
        // answer stamps it again so a slow add doesn't read as a
        // walkaway on the sweep's next tick.
        let db = in_memory_pool().await;
        assert!(
            pending_grabs::reserve(&db, "pid", VALID_HASH, "rTorrent", None, None, "{}", None)
                .await
                .unwrap()
        );
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = heartbeat_at - 3600")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(pending_grabs::list_expired(&db).await.unwrap().len(), 1);
        assert!(pending_grabs::finish_add(&db, "pid", true).await.unwrap());
        assert!(pending_grabs::list_expired(&db).await.unwrap().is_empty());
        let row = pending_grabs::get(&db, "pid").await.unwrap().unwrap();
        assert!(row.we_added_torrent);
        assert!(!pending_grabs::finish_add(&db, "gone", true).await.unwrap());
    }

    #[tokio::test]
    async fn extract_release_title_handles_missing_and_present_shapes() {
        assert_eq!(extract_release_title(""), None);
        assert_eq!(extract_release_title("not json at all"), None);
        assert_eq!(extract_release_title("{\"size\":\"1 GB\"}"), None);
        assert_eq!(
            extract_release_title("{\"title\":\"[Group] Show - 01.mkv\"}"),
            Some("[Group] Show - 01.mkv".into())
        );
        // A blank title would write a blank `torrent_name`.
        assert_eq!(extract_release_title("{\"title\":\"   \"}"), None);
    }

    #[tokio::test]
    async fn extract_release_is_batch_prefers_metadata_over_file_count() {
        // `None` when absent: the caller falls back to file count.
        assert_eq!(extract_release_is_batch(""), None);
        assert_eq!(extract_release_is_batch("{\"title\":\"x\"}"), None);

        // An explicit `false` wins over the file count.
        assert_eq!(
            extract_release_is_batch("{\"title\":\"x\",\"is_batch\":false}"),
            Some(false)
        );

        assert_eq!(
            extract_release_is_batch("{\"title\":\"Pack\",\"is_batch\":true}"),
            Some(true)
        );

        // Bad JSON or a wrong type is `None`, never a panic.
        assert_eq!(extract_release_is_batch("not json"), None);
        assert_eq!(
            extract_release_is_batch("{\"is_batch\":\"yes\"}"),
            None,
            "string shouldn't coerce to bool"
        );
    }

    #[tokio::test]
    async fn grab_confirm_with_unblock_whitelists_the_hash() {
        // A release the user unblocks is never flagged by verification
        // again.
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 304, "Unblock Series").await;
        let hash = VALID_HASH;
        let old = crate::models::grabbed_torrents::record_grab(
            &db,
            hash,
            "[Group] Unblock - 01 [1080p]",
            series_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        crate::models::grabbed_torrents::mark_failed_by_hash_with_reason(&db, hash, "misgrab")
            .await
            .unwrap();
        let release_metadata = serde_json::json!({
            "title": "[Group] Unblock - 01 [1080p]",
            "size": "1.2 GB",
            "seeders": 100,
            "group": "Group",
            "is_batch": false,
        });
        let file_list = serde_json::json!([
            {"name": "[Group] Unblock - 01 [1080p].mkv", "size": 1_000_000_000_i64},
        ]);
        pending_grabs::create(
            &db,
            "pid-unblock",
            hash,
            "qbittorrent",
            None,
            Some(series_id),
            &release_metadata.to_string(),
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "pid-unblock", &file_list.to_string())
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(NoopClient)));
        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-unblock".into(),
                wanted_indices: vec![0],
                unblock: true,
            }),
        )
        .await;
        assert!(res.is_ok(), "confirm with unblock should succeed: {res:?}");
        assert!(
            crate::models::grabbed_torrents::is_whitelisted_hash(&db, hash, series_id).await,
            "unblocking whitelists the hash"
        );
        let old_state: String =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
                .bind(old)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(old_state, "replaced");
    }

    #[tokio::test]
    async fn grab_confirm_honors_release_metadata_is_batch_over_file_count() {
        // The confirm path itself must use the flag: three files
        // (`.mkv + .ass + .srt`) with `is_batch: false` record
        // `is_batch = 0`.
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 303, "Single Episode Series").await;
        let hash = VALID_HASH;
        let release_metadata = serde_json::json!({
            "title": "[Group] Single Ep - 05 [1080p]",
            "size": "1.2 GB",
            "seeders": 100,
            "group": "Group",
            "is_batch": false,
        });
        let file_list = serde_json::json!([
            {"name": "[Group] Single Ep - 05 [1080p].mkv", "size": 1_000_000_000_i64},
            {"name": "[Group] Single Ep - 05 [1080p].en.ass", "size": 20_000},
            {"name": "[Group] Single Ep - 05 [1080p].en.srt", "size": 18_000},
        ]);
        pending_grabs::create(
            &db,
            "pid-subs",
            hash,
            "qbittorrent",
            None,
            Some(series_id),
            &release_metadata.to_string(),
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "pid-subs", &file_list.to_string())
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(NoopClient)));
        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-subs".into(),
                wanted_indices: vec![0, 1, 2],
                unblock: false,
            }),
        )
        .await;
        assert!(
            res.is_ok(),
            "confirm should succeed with NoopClient: {res:?}"
        );

        let is_batch: i64 =
            sqlx::query_scalar("SELECT is_batch FROM grabbed_torrents WHERE hash = ?")
                .bind(hash)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            is_batch, 0,
            "release_metadata.is_batch=false MUST beat the files.len()>1 proxy"
        );
    }

    // ── Confirm must not record a grab that will not download ────────

    /// A client whose picker calls can be made to fail one at a time.
    #[derive(Default)]
    struct FlakyClient {
        fail_wanted: std::sync::atomic::AtomicBool,
        fail_unwanted: std::sync::atomic::AtomicBool,
        fail_resume: std::sync::atomic::AtomicBool,
        fail_take_over: std::sync::atomic::AtomicBool,
        calls: std::sync::Mutex<Vec<String>>,
        /// What `get_files` answers.
        files: std::sync::Mutex<Vec<DownloadFile>>,
        /// What `list_scoped` answers.
        listed: std::sync::Mutex<Vec<DownloadItem>>,
        /// The add says that it was asked, and answers once let go.
        add_waits: Option<[std::sync::Arc<tokio::sync::Notify>; 2]>,
    }

    #[async_trait]
    impl DownloadClient for FlakyClient {
        async fn test(&self) -> Result<String, String> {
            Ok("flaky".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            if let Some([asked, go]) = &self.add_waits {
                asked.notify_one();
                go.notified().await;
                self.calls.lock().unwrap().push("added".into());
            }
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(self.listed.lock().unwrap().clone())
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(self.files.lock().unwrap().clone())
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push("pause".into());
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push("resume".into());
            if self.fail_resume.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("qbit resume failed: 503".into());
            }
            Ok(())
        }
        async fn take_over(&self, _hash: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push("take over".into());
            if self
                .fail_take_over
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err("rtorrent request failed: timed out".into());
            }
            Ok(())
        }
        async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
            self.calls.lock().unwrap().push("delete".into());
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            files: &[usize],
            wanted: bool,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("wanted={wanted} {files:?}"));
            let fail = if wanted {
                &self.fail_wanted
            } else {
                &self.fail_unwanted
            };
            if fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("qbit filePrio failed: 503".into());
            }
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    /// A magnet whose metadata outlasts qBittorrent's own wait inside the
    /// add: the torrent is running with every file wanted when the list
    /// arrives, and would download all of it behind the open picker.
    #[tokio::test]
    async fn a_torrent_whose_files_arrive_late_is_stopped_before_the_picker_opens() {
        let pack = |wanted: [bool; 3]| -> Vec<DownloadFile> {
            (1..=3)
                .zip(wanted)
                .map(|(n, wanted)| DownloadFile {
                    name: format!("Pack/[Group] Pack Series - {n:02} [1080p].mkv"),
                    size: 1,
                    progress: 0.0,
                    wanted,
                })
                .collect()
        };
        // One file off is qBittorrent's own list of excluded names. All of
        // them off is the add's work, and a grab's download is not the
        // picker's: both are left alone.
        for (wanted, held_by_a_grab, expected) in [
            ([true; 3], false, vec!["pause"]),
            ([true, false, true], false, vec!["pause"]),
            ([false; 3], false, vec![]),
            ([true; 3], true, vec![]),
        ] {
            let db = in_memory_pool().await;
            let series_id = seed_series(&db, 305, "Pack Series").await;
            let client = std::sync::Arc::new(FlakyClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            let preview_id = {
                let Json(created) = grab_preview(
                    State(state.clone()),
                    Json(GrabPreviewForm {
                        url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                        info_hash: VALID_HASH.into(),
                        series_id: Some(series_id),
                        release_metadata: serde_json::json!({"title": PACK_TITLE}),
                        indexer_id: None,
                    }),
                )
                .await
                .expect("preview opens");
                created.preview_id
            };
            if held_by_a_grab {
                crate::models::grabbed_torrents::record_grab(
                    &db,
                    VALID_HASH,
                    PACK_TITLE,
                    series_id,
                    &[1, 2, 3],
                    true,
                )
                .await
                .unwrap();
            }
            *client.files.lock().unwrap() = pack(wanted);

            let mut ready = false;
            for _ in 0..100 {
                let row = pending_grabs::get(&db, &preview_id).await.unwrap().unwrap();
                if !row.file_list_json.is_empty() {
                    ready = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(ready, "the file list came in");
            assert_eq!(
                *client.calls.lock().unwrap(),
                expected,
                "wanted={wanted:?} held={held_by_a_grab}"
            );
        }
    }

    /// The message names the queue only for a release that waits in it.
    #[tokio::test]
    async fn a_queued_release_is_not_blamed_on_its_tracker() {
        for (state_kind, hash, queued) in [
            (DownloadItemState::DownloadingQueued, VALID_HASH, true),
            (DownloadItemState::Downloading, VALID_HASH, false),
            (DownloadItemState::DownloadingQueued, "another", false),
        ] {
            let client = FlakyClient::default();
            client.listed.lock().unwrap().push(DownloadItem {
                hash: hash.to_ascii_uppercase(),
                name: PACK_TITLE.into(),
                size: 0,
                progress: 0.0,
                dlspeed: 0,
                state: String::new(),
                category: String::new(),
                eta: 0,
                save_path: String::new(),
                content_path: String::new(),
                state_kind,
                seeding_done: false,
            });
            let said =
                no_file_list(&client, VALID_HASH, "metadata fetch timed out after 20s").await;
            assert_eq!(said.contains("queue is full"), queued, "{said}");
            assert_eq!(said.contains("tracker may be slow"), !queued, "{said}");
        }
    }

    /// The page is closed while the client waits for the release's file
    /// list. What follows that wait is done all the same, and once the
    /// page has said that it is gone, the torrent goes too.
    #[tokio::test]
    async fn a_page_closed_during_the_add_does_not_cut_it_short() {
        for says_so in [false, true] {
            let db = in_memory_pool().await;
            let [asked, go] = [(); 2].map(|()| std::sync::Arc::new(tokio::sync::Notify::new()));
            let client = std::sync::Arc::new(FlakyClient {
                add_waits: Some([asked.clone(), go.clone()]),
                ..Default::default()
            });
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            let request = tokio::spawn(grab_preview(
                State(state.clone()),
                Json(GrabPreviewForm {
                    url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                    info_hash: VALID_HASH.into(),
                    series_id: None,
                    release_metadata: serde_json::json!({"title": PACK_TITLE}),
                    indexer_id: None,
                }),
            ));
            asked.notified().await;
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
            if says_so {
                let _ = grab_cancel(
                    State(state.clone()),
                    Json(GrabCancelForm {
                        preview_id: String::new(),
                        info_hash: Some(VALID_HASH.into()),
                    }),
                )
                .await
                .expect("cancel");
            }
            go.notify_one();

            let mut end = (Vec::new(), None);
            for _ in 0..200 {
                let row = pending_grabs::get_by_hash(&db, VALID_HASH).await.unwrap();
                end = (
                    client.calls.lock().unwrap().clone(),
                    row.map(|row| row.we_added_torrent),
                );
                if end.1 == Some(true) || end.0.iter().any(|call| call == "delete") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let expected: (Vec<String>, Option<bool>) = if says_so {
                (vec!["added".into(), "delete".into()], None)
            } else {
                (vec!["added".into()], Some(true))
            };
            assert_eq!(end, expected, "says_so={says_so}");
        }
    }

    const PACK_TITLE: &str = "[Group] Pack Series - 01-03 [1080p]";

    /// A three-file batch preview, file list in, ready to confirm.
    async fn seed_pack_preview(db: &sqlx::SqlitePool, preview_id: &str) -> i64 {
        let series_id = crate::test_support::seed_series(db, 305, "Pack Series").await;
        let release_metadata = serde_json::json!({
            "title": PACK_TITLE,
            "size": "3.6 GB",
            "seeders": 100,
            "group": "Group",
            "is_batch": true,
        });
        let file_list = serde_json::json!([
            {"name": "[Group] Pack Series - 01 [1080p].mkv", "size": 1_000_000_000_i64},
            {"name": "[Group] Pack Series - 02 [1080p].mkv", "size": 1_000_000_000_i64},
            {"name": "[Group] Pack Series - 03 [1080p].mkv", "size": 1_000_000_000_i64},
        ]);
        pending_grabs::create(
            db,
            preview_id,
            VALID_HASH,
            "qbittorrent",
            None,
            Some(series_id),
            &release_metadata.to_string(),
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(db, preview_id, &file_list.to_string())
            .await
            .unwrap();
        series_id
    }

    /// (grab rows, tag rows, preview still there) after a confirm.
    async fn commit_footprint(db: &sqlx::SqlitePool, preview_id: &str) -> (i64, i64, bool) {
        let grabs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
            .fetch_one(db)
            .await
            .unwrap();
        let tags: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags")
            .fetch_one(db)
            .await
            .unwrap();
        let preview = pending_grabs::get(db, preview_id).await.unwrap().is_some();
        (grabs, tags, preview)
    }

    #[tokio::test]
    async fn confirm_links_a_search_page_pack_to_its_library_series() {
        // The Search page's picker posts no series. The commit must
        // still match the library series and record the grab, as
        // `/api/grab` does.
        let db = in_memory_pool().await;
        let series_id = seed_pack_preview(&db, "pid-search").await;
        sqlx::query("UPDATE pending_grabs SET series_id = NULL WHERE preview_id = 'pid-search'")
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(NoopClient)));
        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-search".into(),
                wanted_indices: vec![0, 1, 2],
                unblock: false,
            }),
        )
        .await;
        let Json(result) = res.expect("confirm");
        assert_eq!(result.link_status.as_deref(), Some("linked"));
        assert_eq!(result.series_title.as_deref(), Some("Pack Series"));

        let row: Option<(i64, String, String)> = sqlx::query_as(
            "SELECT series_id, episode_numbers, state FROM grabbed_torrents WHERE hash = ?",
        )
        .bind(VALID_HASH)
        .fetch_optional(&db)
        .await
        .unwrap();
        assert_eq!(
            row,
            Some((series_id, "[1,2,3]".to_string(), "pending".to_string())),
            "the grab is recorded against the series its title names"
        );
        let grabbed_tags: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ? AND state = 'grabbed'",
        )
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(grabbed_tags, 3);
    }

    /// The torrent was in the client before the picker opened, under another
    /// app's label. Confirm takes it over once the rest has gone through, and
    /// a torrent the preview added has nothing to take over.
    #[tokio::test]
    async fn confirm_takes_over_only_a_torrent_the_preview_did_not_add() {
        for we_added in [false, true] {
            let db = in_memory_pool().await;
            seed_pack_preview(&db, "pid-held").await;
            sqlx::query("UPDATE pending_grabs SET we_added_torrent = ?")
                .bind(we_added)
                .execute(&db)
                .await
                .unwrap();
            let client = std::sync::Arc::new(FlakyClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            let confirm = || {
                grab_confirm(
                    State(state.clone()),
                    Json(GrabConfirmForm {
                        preview_id: "pid-held".into(),
                        wanted_indices: vec![0, 1, 2],
                        unblock: false,
                    }),
                )
            };
            if !we_added {
                client
                    .fail_take_over
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let (status, _) = confirm().await.expect_err("nothing is committed");
                assert_eq!(status, StatusCode::BAD_GATEWAY);
                assert_eq!(commit_footprint(&db, "pid-held").await, (0, 0, true));
                client
                    .fail_take_over
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                client.calls.lock().unwrap().clear();
            }
            let _ = confirm().await.expect("confirm");
            let mut expected = vec!["wanted=true [0, 1, 2]", "resume"];
            if !we_added {
                expected.push("take over");
            }
            assert_eq!(*client.calls.lock().unwrap(), expected);
            assert_eq!(commit_footprint(&db, "pid-held").await, (1, 3, false));
        }
    }

    /// RSS took the pack for this series (episode 1); a person then picks
    /// episodes 1 and 2 in the picker. The pick joins that grab: the
    /// episodes go onto its list and are tagged, and nothing in the
    /// download is deselected.
    #[tokio::test]
    async fn a_pack_confirmed_while_it_downloads_for_its_series_joins_that_grab() {
        let db = in_memory_pool().await;
        let series_id = seed_pack_preview(&db, "pid-join").await;
        let auto = crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            PACK_TITLE,
            series_id,
            &[1],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET automatic = 1 WHERE id = ?")
            .bind(auto)
            .execute(&db)
            .await
            .unwrap();
        let client = std::sync::Arc::new(FlakyClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let Json(result) = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-join".into(),
                wanted_indices: vec![0, 1],
                unblock: false,
            }),
        )
        .await
        .expect("confirm");

        assert!(result.ok);
        assert_eq!(
            *client.calls.lock().unwrap(),
            ["wanted=true [0, 1]", "resume"],
            "the unticked file is not deselected in a download that is under way"
        );
        let episodes: String =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                .bind(auto)
                .fetch_one(&db)
                .await
                .unwrap();
        let (grabs, tags, preview) = commit_footprint(&db, "pid-join").await;
        let automatic = crate::models::grabbed_torrents::is_automatic(&db, auto).await;
        assert_eq!(
            (episodes.as_str(), grabs, tags, automatic, preview),
            ("[1,2]", 1, 2, false, false),
            "(episode list, grab rows, grabbed tag rows, still Ryokan's own pick, preview open)"
        );
    }

    /// The same, with the database busy as the pick is to join the grab.
    /// Confirm says so and the preview stays, or the picked episode would be on
    /// no grab's list. Pressed again, it joins. When the browser is gone
    /// instead, the walkaway sweep joins it.
    #[tokio::test]
    async fn a_pick_the_database_kept_from_joining_is_joined_on_the_next_try() {
        for browser_dies in [false, true] {
            let db = in_memory_pool().await;
            let series_id = seed_pack_preview(&db, "pid-join-busy").await;
            crate::models::grabbed_torrents::record_grab(
                &db,
                VALID_HASH,
                PACK_TITLE,
                series_id,
                &[1],
                true,
            )
            .await
            .unwrap()
            .unwrap();
            sqlx::query(
                "CREATE TRIGGER busy BEFORE UPDATE OF episode_numbers ON grabbed_torrents \
                 BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
            )
            .execute(&db)
            .await
            .unwrap();
            let client = std::sync::Arc::new(FlakyClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            let confirm = || {
                grab_confirm(
                    State(state.clone()),
                    Json(GrabConfirmForm {
                        preview_id: "pid-join-busy".into(),
                        wanted_indices: vec![1],
                        unblock: false,
                    }),
                )
            };

            let res = confirm().await;
            let Err((status, message)) = res else {
                panic!("the picked episode is on no grab: {res:?}");
            };
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(message.contains("database is locked"), "{message}");
            assert_eq!(
                grabs(&db).await,
                [("pending".to_string(), "[1]".to_string())]
            );
            assert_eq!(commit_footprint(&db, "pid-join-busy").await, (1, 0, true));

            sqlx::query("DROP TRIGGER busy").execute(&db).await.unwrap();
            if browser_dies {
                sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
                    .execute(&db)
                    .await
                    .unwrap();
                assert_eq!(crate::services::grab_sweep::sweep_once(&state).await, Ok(1));
            } else {
                assert!(confirm().await.expect("the retry joins").ok);
            }
            let case = format!("browser dies: {browser_dies}");
            assert_eq!(
                grabs(&db).await,
                [("pending".to_string(), "[1,2]".to_string())],
                "{case}"
            );
            assert_eq!(grabbed_tags(&db).await, [2], "{case}");
            assert!(!commit_footprint(&db, "pid-join-busy").await.2, "{case}");
        }
    }

    /// The same, with the pack downloading for another series: refused
    /// before the client is asked for anything.
    #[tokio::test]
    async fn a_pack_confirmed_while_another_series_downloads_it_is_refused_untouched() {
        let db = in_memory_pool().await;
        seed_pack_preview(&db, "pid-other").await;
        let other = crate::test_support::seed_series(&db, 306, "Other Series").await;
        crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            PACK_TITLE,
            other,
            &[1, 2, 3],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        let client = std::sync::Arc::new(FlakyClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let answer = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-other".into(),
                wanted_indices: vec![0],
                unblock: false,
            }),
        )
        .await;

        assert!(
            matches!(answer, Err((StatusCode::CONFLICT, _))),
            "{answer:?}"
        );
        assert!(
            client.calls.lock().unwrap().is_empty(),
            "the other series' download was changed: {:?}",
            client.calls.lock().unwrap()
        );
        let (grabs, tags, _) = commit_footprint(&db, "pid-other").await;
        assert_eq!((grabs, tags), (1, 0), "the one grab is the other series'");
    }

    /// Another series' download doesn't open in a picker, nor in one with
    /// no series (the Search page's). For its own series it opens.
    #[tokio::test]
    async fn a_preview_of_another_series_download_is_refused() {
        let db = in_memory_pool().await;
        let owner = crate::test_support::seed_series(&db, 307, "Owner").await;
        let other = crate::test_support::seed_series(&db, 308, "Other").await;
        crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            PACK_TITLE,
            owner,
            &[1],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(NoopClient)));
        let preview = |series_id: Option<i64>| {
            grab_preview(
                State(state.clone()),
                Json(GrabPreviewForm {
                    url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                    info_hash: VALID_HASH.into(),
                    series_id,
                    release_metadata: serde_json::json!({"title": PACK_TITLE}),
                    indexer_id: None,
                }),
            )
        };

        for series_id in [Some(other), None] {
            let answer = preview(series_id).await;
            assert!(
                matches!(answer, Err((StatusCode::CONFLICT, _))),
                "{series_id:?}: {answer:?}"
            );
            assert!(
                pending_grabs::get_by_hash(&db, VALID_HASH)
                    .await
                    .unwrap()
                    .is_none(),
                "{series_id:?}: nothing is reserved, so nothing was added"
            );
        }
        let _ = preview(Some(owner))
            .await
            .expect("its own series' download");
    }

    #[tokio::test]
    async fn confirm_400_when_no_file_is_selected() {
        let db = in_memory_pool().await;
        seed_pack_preview(&db, "pid-none").await;
        let client = std::sync::Arc::new(FlakyClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        // Nothing ticked, and indices that name no file: the same thing.
        for wanted_indices in [vec![], vec![3, 99]] {
            let res = grab_confirm(
                State(state.clone()),
                Json(GrabConfirmForm {
                    preview_id: "pid-none".into(),
                    wanted_indices,
                    unblock: false,
                }),
            )
            .await;
            assert!(
                matches!(res, Err((StatusCode::BAD_REQUEST, _))),
                "an empty selection is refused: {res:?}"
            );
        }

        assert_eq!(
            commit_footprint(&db, "pid-none").await,
            (0, 0, true),
            "no grab, no grabbed episodes, and the preview is still open"
        );
        assert!(
            client.calls.lock().unwrap().is_empty(),
            "the client is not told to skip every file"
        );
    }

    #[tokio::test]
    async fn confirm_keeps_the_preview_when_the_client_rejects_the_wanted_files() {
        let db = in_memory_pool().await;
        seed_pack_preview(&db, "pid-flaky").await;
        let client = std::sync::Arc::new(FlakyClient::default());
        client
            .fail_wanted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let confirm = || {
            grab_confirm(
                State(state.clone()),
                Json(GrabConfirmForm {
                    preview_id: "pid-flaky".into(),
                    wanted_indices: vec![0, 1],
                    unblock: false,
                }),
            )
        };

        let res = confirm().await;
        let Err((status, message)) = res else {
            panic!("a rejected selection is not a grab: {res:?}");
        };
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(message.contains("qbit filePrio failed"), "{message}");
        assert_eq!(
            commit_footprint(&db, "pid-flaky").await,
            (0, 0, true),
            "nothing recorded, and the preview stays for a retry"
        );
        assert!(
            !client.calls.lock().unwrap().contains(&"resume".to_string()),
            "a torrent with nothing selected is not resumed"
        );

        // The client is back: the same Confirm goes through.
        client
            .fail_wanted
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let res = confirm().await.expect("the retry commits");
        assert!(res.ok);
        let (grabs, tags, preview) = commit_footprint(&db, "pid-flaky").await;
        assert_eq!((grabs, preview), (1, false));
        assert_eq!(tags, 2, "episodes 1 and 2 read as grabbed");
    }

    #[tokio::test]
    async fn confirm_keeps_the_preview_when_the_client_does_not_resume() {
        let db = in_memory_pool().await;
        seed_pack_preview(&db, "pid-paused").await;
        let client = std::sync::Arc::new(FlakyClient::default());
        client
            .fail_resume
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let state = build_test_app_state(db.clone(), Some(client));

        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-paused".into(),
                wanted_indices: vec![0, 1, 2],
                unblock: false,
            }),
        )
        .await;

        assert!(
            matches!(res, Err((StatusCode::BAD_GATEWAY, _))),
            "a torrent left paused is not a grab: {res:?}"
        );
        assert_eq!(commit_footprint(&db, "pid-paused").await, (0, 0, true));
    }

    /// The database is busy when the grab of the started torrent is to be
    /// recorded. Confirm says so and the preview stays: pressed again, it
    /// records the grab. When the browser is gone instead, the walkaway sweep
    /// does, for the files confirmed and without asking the client again.
    #[tokio::test]
    async fn confirm_keeps_the_preview_when_the_database_refuses_the_grab() {
        // A commit starts auto-expand, which asks the metadata providers.
        for base in [
            "RYOKAN_ANILIST_API_BASE",
            "JIKAN_API_BASE",
            "RYOKAN_KITSU_API_BASE",
        ] {
            unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
        }
        for browser_dies in [false, true] {
            let db = in_memory_pool().await;
            seed_pack_preview(&db, "pid-busy").await;
            // The picker's own post, from before the last file was unticked.
            pending_grabs::set_wanted_indices(&db, "pid-busy", "[0,1,2]")
                .await
                .unwrap();
            sqlx::query(
                "CREATE TRIGGER busy BEFORE INSERT ON grabbed_torrents \
                 BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
            )
            .execute(&db)
            .await
            .unwrap();
            let client = std::sync::Arc::new(FlakyClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            let confirm = || {
                grab_confirm(
                    State(state.clone()),
                    Json(GrabConfirmForm {
                        preview_id: "pid-busy".into(),
                        wanted_indices: vec![0, 1],
                        unblock: false,
                    }),
                )
            };

            let res = confirm().await;
            let Err((status, message)) = res else {
                panic!("a grab with no row is never imported: {res:?}");
            };
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(message.contains("database is locked"), "{message}");
            assert_eq!(commit_footprint(&db, "pid-busy").await, (0, 0, true));
            let asked = client.calls.lock().unwrap().clone();
            assert_eq!(asked, ["wanted=false [2]", "wanted=true [0, 1]", "resume"]);

            sqlx::query("DROP TRIGGER busy").execute(&db).await.unwrap();
            if browser_dies {
                sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
                    .execute(&db)
                    .await
                    .unwrap();
                assert_eq!(crate::services::grab_sweep::sweep_once(&state).await, Ok(1));
                assert_eq!(*client.calls.lock().unwrap(), asked);
            } else {
                assert!(confirm().await.expect("the retry commits").ok);
            }
            let case = format!("browser dies: {browser_dies}");
            assert_eq!(
                grabs(&db).await,
                [("pending".to_string(), "[1,2]".to_string())],
                "{case}"
            );
            assert_eq!(grabbed_tags(&db).await, [1, 2], "{case}");
            assert!(pending_grabs::get(&db, "pid-busy").await.unwrap().is_none());
        }
    }

    /// The database takes no write at all: nothing is started, and the
    /// message says that nothing was grabbed.
    #[tokio::test]
    async fn confirm_starts_nothing_when_the_selection_cannot_be_saved() {
        let db = in_memory_pool().await;
        seed_pack_preview(&db, "pid-locked").await;
        sqlx::query(
            "CREATE TRIGGER busy BEFORE UPDATE ON pending_grabs \
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
        )
        .execute(&db)
        .await
        .unwrap();
        let client = std::sync::Arc::new(FlakyClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-locked".into(),
                wanted_indices: vec![0, 1],
                unblock: false,
            }),
        )
        .await;

        let Err((status, message)) = res else {
            panic!("nothing was saved: {res:?}");
        };
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(message.contains("nothing was grabbed"), "{message}");
        assert!(client.calls.lock().unwrap().is_empty());
        assert_eq!(commit_footprint(&db, "pid-locked").await, (0, 0, true));
    }

    #[tokio::test]
    async fn confirm_still_commits_when_only_the_unwanted_write_fails() {
        // Failing to untick files is best effort: the wanted ones are
        // set and running, so the grab commits with a warning.
        let db = in_memory_pool().await;
        seed_pack_preview(&db, "pid-partial").await;
        let client = std::sync::Arc::new(FlakyClient::default());
        client
            .fail_unwanted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let state = build_test_app_state(db.clone(), Some(client));

        let res = grab_confirm(
            State(state),
            Json(GrabConfirmForm {
                preview_id: "pid-partial".into(),
                wanted_indices: vec![0],
                unblock: false,
            }),
        )
        .await
        .expect("a partial priority failure still commits");

        assert!(!res.ok);
        assert_eq!(res.file_priority_errors.len(), 1, "{res:?}");
        let (grabs, _, preview) = commit_footprint(&db, "pid-partial").await;
        assert_eq!((grabs, preview), (1, false));
    }

    #[tokio::test]
    async fn preview_status_surfaces_blocklist_flag() {
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 101, "Test Series").await;
        let grab_id = crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            "earlier grab",
            series_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        crate::models::grabbed_torrents::mark_failed(&db, grab_id)
            .await
            .unwrap();
        pending_grabs::create(
            &db,
            "pid-blocked",
            VALID_HASH,
            "qbittorrent",
            None,
            Some(series_id),
            "{\"title\":\"Test Release\"}",
            true,
            None,
        )
        .await
        .unwrap();

        let state = build_test_app_state(db, None);
        let resp = grab_preview_status(State(state), Path("pid-blocked".to_string()))
            .await
            .expect("preview status should succeed");
        assert!(
            resp.blocklisted,
            "blocklisted flag should fire when a failed row exists for the hash"
        );
    }

    #[tokio::test]
    async fn unblock_by_hash_flips_failed_to_replaced() {
        // Only `failed` rows change, and they get the back-pointer.
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 202, "Other Series").await;
        let stale = crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            "old",
            series_id,
            &[],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        crate::models::grabbed_torrents::mark_failed(&db, stale)
            .await
            .unwrap();

        let affected = crate::models::grabbed_torrents::unblock_by_hash(
            &db,
            VALID_HASH,
            99999,
            Some(series_id),
        )
        .await
        .unwrap();
        assert_eq!(affected, 1);

        let (state, replaced_by): (String, Option<i64>) =
            sqlx::query_as("SELECT state, replaced_by_grab_id FROM grabbed_torrents WHERE id = ?")
                .bind(stale)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(state, "replaced");
        assert_eq!(replaced_by, Some(99999));
    }

    /// A client that takes everything and notes what it is asked to
    /// delete.
    #[derive(Default)]
    struct DeleteRecordingClient {
        deletes: std::sync::Mutex<Vec<String>>,
        /// Whether each of `deletes` took the files too.
        with_files: std::sync::Mutex<Vec<bool>>,
    }

    #[async_trait]
    impl DownloadClient for DeleteRecordingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("ok".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
            self.deletes.lock().unwrap().push(hash.to_string());
            self.with_files.lock().unwrap().push(delete_files);
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "qBittorrent"
        }
    }

    async fn open_preview(state: &AppState) -> String {
        let Json(created) = grab_preview(
            State(state.clone()),
            Json(GrabPreviewForm {
                url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                info_hash: VALID_HASH.into(),
                series_id: None,
                release_metadata: serde_json::json!({"title": "[G] Show - 01-12"}),
                indexer_id: None,
            }),
        )
        .await
        .expect("preview opens");
        created.preview_id
    }

    /// A page that leaves before the preview answers has no id and
    /// cancels by hash, or the walkaway sweep would grab the release.
    #[tokio::test]
    async fn cancel_by_info_hash_reaches_a_preview_that_has_no_id_yet() {
        // While the add is still running: the row is reserved and
        // nothing has been added, so there is nothing to delete.
        let db = in_memory_pool().await;
        let client = std::sync::Arc::new(DeleteRecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        assert!(
            pending_grabs::reserve(
                &db,
                "p-reserved",
                VALID_HASH,
                "qBittorrent",
                None,
                None,
                "{}",
                None
            )
            .await
            .unwrap()
        );
        let _ = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id: String::new(),
                info_hash: Some(VALID_HASH.to_uppercase()),
            }),
        )
        .await
        .expect("cancel by hash");
        assert!(
            pending_grabs::get(&db, "p-reserved")
                .await
                .unwrap()
                .is_none()
        );
        assert!(client.deletes.lock().unwrap().is_empty());

        // After the add: the torrent this preview added goes with it.
        let preview_id = open_preview(&state).await;
        let _ = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id: String::new(),
                info_hash: Some(VALID_HASH.into()),
            }),
        )
        .await
        .expect("cancel by hash");
        assert!(
            pending_grabs::get(&db, &preview_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(*client.deletes.lock().unwrap(), [VALID_HASH]);

        // Neither an id nor a usable hash names nothing.
        for info_hash in [None, Some("not-a-hash".to_string())] {
            let res = grab_cancel(
                State(state.clone()),
                Json(GrabCancelForm {
                    preview_id: String::new(),
                    info_hash,
                }),
            )
            .await;
            assert!(
                matches!(res, Err((StatusCode::NOT_FOUND, _))),
                "got {res:?}"
            );
        }
    }

    /// A release already in the download folder (downloaded before Ryokan,
    /// or removed from the client with its data kept) is adopted by the
    /// preview's add. Closing the picker takes the torrent back and leaves
    /// the disk alone: the preview downloads nothing, so no file is its own.
    #[tokio::test]
    async fn closing_the_picker_leaves_the_files_in_the_download_folder() {
        let db = in_memory_pool().await;
        let client = std::sync::Arc::new(DeleteRecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let preview_id = open_preview(&state).await;
        let _ = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id,
                info_hash: None,
            }),
        )
        .await
        .expect("cancel");
        assert_eq!(*client.deletes.lock().unwrap(), [VALID_HASH]);
        assert_eq!(*client.with_files.lock().unwrap(), [false]);
    }

    /// A release imported before whose torrent has left the client: the
    /// preview adds it again, and closing the picker must take it back
    /// despite the old grab.
    #[tokio::test]
    async fn cancel_takes_back_a_release_that_was_imported_before() {
        let db = in_memory_pool().await;
        let client = std::sync::Arc::new(DeleteRecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let series = crate::test_support::seed_series(&db, 1, "Show").await;
        let old = crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            "[G] Show - 01-12",
            series,
            &[1, 2],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        crate::models::grabbed_torrents::mark_imported(&db, old)
            .await
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-3 days')")
            .execute(&db)
            .await
            .unwrap();
        let cancel = |preview_id: String| {
            grab_cancel(
                State(state.clone()),
                Json(GrabCancelForm {
                    preview_id,
                    info_hash: None,
                }),
            )
        };

        // The torrent was in the client already: not the picker's.
        let preview_id = open_preview(&state).await;
        pending_grabs::finish_add(&db, &preview_id, false)
            .await
            .unwrap();
        let _ = cancel(preview_id).await.expect("cancel");
        assert!(client.deletes.lock().unwrap().is_empty());

        let _ = cancel(open_preview(&state).await).await.expect("cancel");
        assert_eq!(*client.deletes.lock().unwrap(), [VALID_HASH]);
        assert_eq!(
            *client.with_files.lock().unwrap(),
            [false],
            "what the earlier grab left in the download folder stays"
        );
        let state_of_old: String =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
                .bind(old)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(state_of_old, "imported", "the history is left alone");
    }

    /// An automatic grab of the release was recorded while the picker was
    /// open, and its add found the preview's paused torrent. Closing the
    /// picker starts it with every file wanted (`hand_to_its_grab`).
    #[tokio::test]
    async fn cancel_starts_a_torrent_that_became_a_grabs_download() {
        for chosen in [false, true] {
            let db = in_memory_pool().await;
            let client = std::sync::Arc::new(FlakyClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            let preview_id = open_preview(&state).await;
            let series = crate::test_support::seed_series(&db, 1, "Show").await;
            crate::models::grabbed_torrents::record_grab(
                &db,
                VALID_HASH,
                "[G] Show - 01-12",
                series,
                &[1, 2],
                true,
            )
            .await
            .unwrap();
            // Only now: the preview stops a torrent no grab holds.
            *client.files.lock().unwrap() = (0..3)
                .map(|i| DownloadFile {
                    name: format!("file {i}.mkv"),
                    size: 1,
                    progress: 0.0,
                    wanted: chosen && i == 0,
                })
                .collect();

            let _ = grab_cancel(
                State(state.clone()),
                Json(GrabCancelForm {
                    preview_id,
                    info_hash: None,
                }),
            )
            .await
            .expect("cancel");

            let expected: &[&str] = if chosen {
                &["resume"]
            } else {
                &["wanted=true [0, 1, 2]", "resume"]
            };
            assert_eq!(*client.calls.lock().unwrap(), expected, "chosen: {chosen}");
        }
    }

    /// A client that keeps its torrents: a paused add of one it has
    /// changes nothing and answers `AlreadyPresent`.
    #[derive(Default)]
    struct HoldingClient {
        /// By hash: which of the pack's files are wanted, and whether it
        /// runs.
        torrents: std::sync::Mutex<std::collections::HashMap<String, (Vec<bool>, bool)>>,
        /// The paused add skips every file, as on all but Deluge.
        add_skips_files: bool,
        list_fails: bool,
        /// How long the paused add waits for the file list before it
        /// answers, with the torrent in the client all the while.
        add_takes: std::time::Duration,
        /// How many episodes come before the number of the first file.
        numbers_after: usize,
    }

    impl HoldingClient {
        fn held(&self) -> Option<(Vec<bool>, bool)> {
            self.torrents.lock().unwrap().get(VALID_HASH).cloned()
        }

        fn hold(&self, wanted: bool, running: bool) {
            self.torrents
                .lock()
                .unwrap()
                .insert(VALID_HASH.into(), (vec![wanted; 3], running));
        }
    }

    #[async_trait]
    impl DownloadClient for HoldingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("ok".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            Err("the picker adds paused".into())
        }
        async fn add_torrent_paused(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            if self.held().is_some() {
                return Ok(AddOutcome::AlreadyPresent);
            }
            self.hold(true, true);
            tokio::time::sleep(self.add_takes).await;
            self.hold(!self.add_skips_files, false);
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Err("the picker adds paused".into())
        }
        async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
            self.list_scoped().await
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            if self.list_fails {
                return Err("Deluge daemon still starting".into());
            }
            Ok(self
                .held()
                .map(|(_, running)| DownloadItem {
                    hash: VALID_HASH.to_uppercase(),
                    name: PACK_TITLE.into(),
                    size: 3,
                    progress: 0.0,
                    dlspeed: 0,
                    state: if running { "Downloading" } else { "Paused" }.into(),
                    category: "ryokan".into(),
                    eta: 0,
                    save_path: String::new(),
                    content_path: String::new(),
                    state_kind: Default::default(),
                    seeding_done: false,
                })
                .into_iter()
                .collect())
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            let (wanted, _) = self.held().unwrap_or_default();
            Ok(wanted
                .into_iter()
                .enumerate()
                .map(|(i, wanted)| DownloadFile {
                    name: format!(
                        "[Group] Pack Series - {:02} [1080p].mkv",
                        self.numbers_after + i + 1
                    ),
                    size: 1,
                    progress: 0.0,
                    wanted,
                })
                .collect())
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, hash: &str) -> Result<(), String> {
            let mut torrents = self.torrents.lock().unwrap();
            torrents.get_mut(hash).ok_or("not found")?.1 = true;
            Ok(())
        }
        async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
            self.torrents.lock().unwrap().remove(hash);
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            hash: &str,
            files: &[usize],
            wanted: bool,
        ) -> Result<(), String> {
            let mut torrents = self.torrents.lock().unwrap();
            let held = torrents.get_mut(hash).ok_or("not found")?;
            for &i in files {
                held.0[i] = wanted;
            }
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "Deluge"
        }
    }

    /// Open the picker on the pack for its series and wait for the files.
    async fn open_pack(state: &AppState, series_id: i64) -> String {
        // A confirm starts auto-expand, which asks the metadata providers.
        for base in [
            "RYOKAN_ANILIST_API_BASE",
            "JIKAN_API_BASE",
            "RYOKAN_KITSU_API_BASE",
        ] {
            unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
        }
        let Json(created) = grab_preview(
            State(state.clone()),
            Json(GrabPreviewForm {
                url: format!("magnet:?xt=urn:btih:{VALID_HASH}"),
                info_hash: VALID_HASH.into(),
                series_id: Some(series_id),
                release_metadata: serde_json::json!({"title": PACK_TITLE, "is_batch": true}),
                indexer_id: None,
            }),
        )
        .await
        .expect("preview opens");
        for _ in 0..200 {
            let row = pending_grabs::get(&state.db, &created.preview_id)
                .await
                .unwrap()
                .expect("the preview is open");
            if !row.file_list_json.is_empty() {
                return created.preview_id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the file list never arrived");
    }

    async fn confirm_files(state: &AppState, preview_id: String, wanted: &[usize]) {
        let Json(result) = grab_confirm(
            State(state.clone()),
            Json(GrabConfirmForm {
                preview_id,
                wanted_indices: wanted.to_vec(),
                unblock: false,
            }),
        )
        .await
        .expect("confirm");
        assert!(result.ok);
    }

    /// The page is closed or reloaded while the picker still waits for the
    /// file list: its request is cut, and the cancel it sends on the way
    /// out has only the hash. The add ends without its page, and the
    /// torrent goes.
    #[tokio::test]
    async fn a_page_that_leaves_during_the_add_leaves_no_torrent_behind() {
        let client = std::sync::Arc::new(HoldingClient {
            add_skips_files: true,
            add_takes: std::time::Duration::from_millis(300),
            ..Default::default()
        });
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let cut = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            open_pack(&state, series_id),
        )
        .await;
        assert!(cut.is_err(), "the add had not answered yet");
        assert_eq!(client.held(), Some((vec![true; 3], true)));
        let _ = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id: String::new(),
                info_hash: Some(VALID_HASH.into()),
            }),
        )
        .await
        .expect("cancel by hash");

        for _ in 0..200 {
            if client.held().is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(client.held(), None, "the release would download in full");
        assert_eq!(pending_grabs::count(&db).await.unwrap(), 0);
    }

    /// As above, but by the time the add ends another path has grabbed the
    /// release for the library. The torrent is that grab's now.
    #[tokio::test]
    async fn a_page_that_leaves_during_the_add_takes_no_grab_with_it() {
        let client = std::sync::Arc::new(HoldingClient {
            add_skips_files: true,
            add_takes: std::time::Duration::from_millis(300),
            ..Default::default()
        });
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let cut = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            open_pack(&state, series_id),
        )
        .await;
        assert!(cut.is_err(), "the add had not answered yet");
        sqlx::query("DELETE FROM pending_grabs")
            .execute(&db)
            .await
            .unwrap();
        grabbed_torrents::record_grab(&db, VALID_HASH, PACK_TITLE, series_id, &[1, 2, 3], true)
            .await
            .unwrap();

        let runs_whole = Some((vec![true; 3], true));
        // Past the add's end, which first stops the torrent.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        for _ in 0..200 {
            if client.held() == runs_whole {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(client.held(), runs_whole);
    }

    /// The pack's series was added a moment ago, and nothing says yet that
    /// 35 episodes come before it. The picker opens once that is known, with
    /// the files under the series' own numbers.
    #[tokio::test]
    async fn the_picker_waits_for_the_metadata_of_a_series_just_added() {
        let client = std::sync::Arc::new(HoldingClient {
            numbers_after: 35,
            ..Default::default()
        });
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let fetching = library_add::begin_fetch(&db, series_id);
        let state = build_test_app_state(db.clone(), Some(client));
        let metadata = tokio::spawn({
            let db = db.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                sqlx::query(
                    "UPDATE series SET format = 'TV', episodes = 11, \
                     cumulative_prior_episodes = 35 WHERE id = ?",
                )
                .bind(series_id)
                .execute(&db)
                .await
                .unwrap();
                fetching.done().await;
            }
        });

        let preview_id = open_pack(&state, series_id).await;
        assert!(metadata.is_finished(), "the picker did not wait");
        let status = grab_preview_status(State(state.clone()), Path(preview_id.clone()))
            .await
            .unwrap();
        let labels: Vec<_> = status
            .file_list
            .iter()
            .map(|f| f.episodes.clone())
            .collect();
        assert_eq!(labels, [[1], [2], [3]]);

        confirm_files(&state, preview_id, &[0, 1]).await;
        assert_eq!(grabs(&db).await, [("pending".into(), "[1,2]".into())]);
    }

    /// The metadata took longer than the picker waits: the files are shown
    /// with no episodes, and the grab claims none until it is in. Then it is
    /// for the ticked files, not for all its title names.
    #[tokio::test]
    async fn a_pick_before_the_metadata_is_in_gets_its_episodes_with_it() {
        let db = in_memory_pool().await;
        let series_id = seed_pack_preview(&db, "pid-early").await;
        let fetching = library_add::begin_fetch(&db, series_id);
        let client = std::sync::Arc::new(FlakyClient::default());
        let state = build_test_app_state(db.clone(), Some(client));

        let status = grab_preview_status(State(state.clone()), Path("pid-early".to_string()))
            .await
            .unwrap();
        assert_eq!(status.status, "ready");
        assert!(status.file_list.iter().all(|f| f.episodes.is_empty()));

        confirm_files(&state, "pid-early".to_string(), &[1, 2]).await;
        assert_eq!(grabs(&db).await, [("pending".into(), "[]".into())]);
        assert!(grabbed_tags(&db).await.is_empty());

        fetching.done().await;
        assert_eq!(grabs(&db).await, [("pending".into(), "[2,3]".into())]);
        assert_eq!(grabbed_tags(&db).await, [2, 3]);
    }

    async fn cancel_preview(state: &AppState, preview_id: String) {
        let _ = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id,
                info_hash: None,
            }),
        )
        .await
        .expect("cancel");
    }

    /// Confirm started the torrent and could not record the grab, and the
    /// picker is closed with the database still busy: the torrent goes and the
    /// preview's row stays. The walkaway sweep records no grab for it.
    #[tokio::test]
    async fn a_pick_canceled_while_the_database_is_busy_is_no_grab() {
        let client = std::sync::Arc::new(HoldingClient::default());
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let preview_id = open_pack(&state, series_id).await;
        for (name, write) in [
            ("no_grab", "INSERT ON grabbed_torrents"),
            ("no_delete", "DELETE ON pending_grabs"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE TRIGGER {name} BEFORE {write} \
                 BEGIN SELECT RAISE(ABORT, 'database is locked'); END"
            )))
            .execute(&db)
            .await
            .unwrap();
        }

        let confirmed = grab_confirm(
            State(state.clone()),
            Json(GrabConfirmForm {
                preview_id: preview_id.clone(),
                wanted_indices: vec![0, 1],
                unblock: false,
            }),
        )
        .await;
        assert!(confirmed.is_err(), "{confirmed:?}");
        assert_eq!(client.held(), Some((vec![true, true, false], true)));
        let canceled = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id: preview_id.clone(),
                info_hash: None,
            }),
        )
        .await;
        assert!(canceled.is_err(), "{canceled:?}");
        assert_eq!(client.held(), None);
        assert_eq!(commit_footprint(&db, &preview_id).await, (0, 0, true));

        for name in ["no_grab", "no_delete"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER {name}")))
                .execute(&db)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(crate::services::grab_sweep::sweep_once(&state).await, Ok(1));
        assert_eq!(commit_footprint(&db, &preview_id).await, (0, 0, false));
    }

    /// The pack grabbed whole through the picker eight seconds ago, then
    /// removed from the client. Its row is still `pending`: no reconcile
    /// ends a grab this young.
    async fn pack_grabbed_and_removed(client: &std::sync::Arc<HoldingClient>) -> (AppState, i64) {
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let preview_id = open_pack(&state, series_id).await;
        confirm_files(&state, preview_id, &[0, 1, 2]).await;
        assert_eq!(client.held(), Some((vec![true; 3], true)));
        age_grabs(&db, 8).await;
        client.delete(VALID_HASH, true).await.unwrap();
        assert_eq!(grabs(&db).await, [("pending".into(), "[1,2,3]".into())]);
        (state, series_id)
    }

    async fn age_grabs(db: &sqlx::SqlitePool, secs: i64) {
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', ?)")
            .bind(format!("-{secs} seconds"))
            .execute(db)
            .await
            .unwrap();
    }

    /// (state, episodes) of every grab, oldest first.
    async fn grabs(db: &sqlx::SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT state, episode_numbers FROM grabbed_torrents ORDER BY id")
            .fetch_all(db)
            .await
            .unwrap()
    }

    /// The episodes that read as downloading.
    async fn grabbed_tags(db: &sqlx::SqlitePool) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags \
             WHERE state = 'grabbed' ORDER BY episode_number",
        )
        .fetch_all(db)
        .await
        .unwrap()
    }

    /// A batch removed and picked again seconds later: what is ticked now
    /// is what downloads, and the grab is for those episodes alone. The
    /// same when the browser dies and the walkaway sweep commits the ticks.
    #[tokio::test]
    async fn a_pack_removed_and_picked_again_downloads_only_the_ticked_files() {
        for add_skips_files in [false, true] {
            for walked_away in [false, true] {
                let client = std::sync::Arc::new(HoldingClient {
                    add_skips_files,
                    ..Default::default()
                });
                let (state, series_id) = pack_grabbed_and_removed(&client).await;

                let preview_id = open_pack(&state, series_id).await;
                if walked_away {
                    pending_grabs::set_wanted_indices(&state.db, &preview_id, "[0,1]")
                        .await
                        .unwrap();
                    sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
                        .execute(&state.db)
                        .await
                        .unwrap();
                    crate::services::grab_sweep::sweep_once(&state)
                        .await
                        .unwrap();
                } else {
                    confirm_files(&state, preview_id, &[0, 1]).await;
                }

                let case = format!("skips: {add_skips_files}, walked away: {walked_away}");
                assert_eq!(
                    client.held(),
                    Some((vec![true, true, false], true)),
                    "{case}"
                );
                assert_eq!(
                    grabs(&state.db).await,
                    [
                        ("removed".to_string(), "[1,2,3]".to_string()),
                        ("pending".to_string(), "[1,2]".to_string()),
                    ],
                    "{case}"
                );
                assert_eq!(grabbed_tags(&state.db).await, [1, 2], "{case}");
            }
        }
    }

    /// A pack removed on the Downloads page, then picked again once another
    /// client is the default: it downloads there, and its grab says so. The
    /// client it was in first may be turned off by then.
    #[tokio::test]
    async fn a_pack_removed_on_the_downloads_page_is_picked_into_the_new_default() {
        for turned_off in [false, true] {
            let first = std::sync::Arc::new(HoldingClient::default());
            let second = std::sync::Arc::new(HoldingClient::default());
            let db = in_memory_pool().await;
            let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
            let state = build_test_app_state(db.clone(), Some(first.clone()));
            for (id, name) in [(1, "First"), (2, "Second")] {
                sqlx::query(
                    "INSERT INTO download_clients (id, name, kind, url) \
                     VALUES (?, ?, 'deluge', 'http://c')",
                )
                .bind(id)
                .bind(name)
                .execute(&db)
                .await
                .unwrap();
            }
            let preview_id = open_pack(&state, series_id).await;
            confirm_files(&state, preview_id, &[0, 1, 2]).await;

            let _ = crate::handlers::downloads::api_delete_torrent(
                State(state.clone()),
                Json(
                    serde_json::from_value(serde_json::json!({"hash": VALID_HASH, "client_id": 1}))
                        .unwrap(),
                ),
            )
            .await
            .expect("remove");
            assert_eq!(
                grabs(&db).await,
                [("removed".to_string(), "[1,2,3]".to_string())]
            );
            assert!(grabbed_tags(&db).await.is_empty());

            let mut pool = crate::DownloadClientPool {
                clients: Default::default(),
                default_torrent_id: Some(2),
                default_usenet_id: None,
            };
            pool.clients
                .insert(2, second.clone() as std::sync::Arc<dyn DownloadClient>);
            if !turned_off {
                pool.clients
                    .insert(1, first.clone() as std::sync::Arc<dyn DownloadClient>);
            }
            *state.download_clients.write().await = std::sync::Arc::new(pool);

            let preview_id = open_pack(&state, series_id).await;
            confirm_files(&state, preview_id, &[0, 1]).await;

            let case = format!("turned off: {turned_off}");
            assert_eq!(first.held(), None, "{case}");
            assert_eq!(
                second.held(),
                Some((vec![true, true, false], true)),
                "{case}"
            );
            let pending: Vec<(Option<i64>, String)> = sqlx::query_as(
                "SELECT download_client_id, episode_numbers FROM grabbed_torrents \
                 WHERE state = 'pending'",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            assert_eq!(pending, [(Some(2), "[1,2]".to_string())], "{case}");
        }
    }

    /// A batch removed, then the picker opened on it again and closed:
    /// nothing downloads and nothing reads as downloading.
    #[tokio::test]
    async fn closing_the_picker_on_a_pack_just_removed_starts_nothing() {
        for add_skips_files in [false, true] {
            let client = std::sync::Arc::new(HoldingClient {
                add_skips_files,
                ..Default::default()
            });
            let (state, series_id) = pack_grabbed_and_removed(&client).await;

            let preview_id = open_pack(&state, series_id).await;
            cancel_preview(&state, preview_id).await;

            assert_eq!(client.held(), None, "skips: {add_skips_files}");
            assert_eq!(
                grabs(&state.db).await,
                [("removed".to_string(), "[1,2,3]".to_string())]
            );
            assert!(grabbed_tags(&state.db).await.is_empty());
        }
    }

    /// A pack still downloading is only added to, and closing its picker
    /// changes nothing.
    #[tokio::test]
    async fn a_pack_still_in_the_client_keeps_its_grab() {
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let client = std::sync::Arc::new(HoldingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let first = open_pack(&state, series_id).await;
        confirm_files(&state, first, &[0]).await;
        age_grabs(&db, 8).await;

        let again = open_pack(&state, series_id).await;
        cancel_preview(&state, again).await;
        assert_eq!(client.held(), Some((vec![true, false, false], true)));
        assert_eq!(grabs(&db).await, [("pending".into(), "[1]".into())]);

        let again = open_pack(&state, series_id).await;
        confirm_files(&state, again, &[1]).await;
        assert_eq!(client.held(), Some((vec![true, true, false], true)));
        assert_eq!(grabs(&db).await, [("pending".into(), "[1,2]".into())]);
    }

    /// The preview ends a grab only when the client that has it answered
    /// without it: not on a failed list, not for a grab sent to another
    /// client, and not a misgrab held for the user to judge.
    #[tokio::test]
    async fn a_preview_ends_no_grab_it_cannot_tell_is_lost() {
        let cases = [
            ("list failed", ""),
            (
                "another client",
                "UPDATE grabbed_torrents SET download_client_id = 2",
            ),
            (
                "held misgrab",
                "UPDATE grabbed_torrents SET verification = 'misgrab', misgrab_action = 'flagged'",
            ),
        ];
        for (case, change) in cases {
            let db = in_memory_pool().await;
            let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
            let grab = grabbed_torrents::record_grab(
                &db,
                VALID_HASH,
                PACK_TITLE,
                series_id,
                &[1, 2, 3],
                true,
            )
            .await
            .unwrap()
            .unwrap();
            grabbed_torrents::set_download_client(&db, grab, Some(1))
                .await
                .unwrap();
            age_grabs(&db, 8).await;
            if !change.is_empty() {
                sqlx::query(change).execute(&db).await.unwrap();
            }
            let client = std::sync::Arc::new(HoldingClient {
                list_fails: change.is_empty(),
                ..Default::default()
            });
            let state = build_test_app_state(db.clone(), Some(client));

            let _ = open_pack(&state, series_id).await;

            assert_eq!(
                grabs(&db).await,
                [("pending".to_string(), "[1,2,3]".to_string())],
                "{case}"
            );
        }
    }

    /// A grab made a moment ago whose torrent the client is still
    /// fetching: the preview waits for it instead of calling it lost.
    #[tokio::test]
    async fn a_grab_still_on_its_way_to_the_client_is_not_lost() {
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
        let grab =
            grabbed_torrents::record_grab(&db, VALID_HASH, PACK_TITLE, series_id, &[1, 2, 3], true)
                .await
                .unwrap()
                .unwrap();
        grabbed_torrents::set_download_client(&db, grab, Some(1))
            .await
            .unwrap();
        age_grabs(&db, 2).await;
        let client = std::sync::Arc::new(HoldingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let arriving = client.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            arriving.hold(true, true);
        });

        let preview_id = open_pack(&state, series_id).await;
        cancel_preview(&state, preview_id).await;

        assert_eq!(client.held(), Some((vec![true; 3], true)));
        assert_eq!(grabs(&db).await, [("pending".into(), "[1,2,3]".into())]);
    }

    /// A preview row that outlived its own commit: the cancel on close
    /// must not delete the real grab's download.
    #[tokio::test]
    async fn cancel_leaves_the_download_of_a_grab_that_was_recorded() {
        let db = in_memory_pool().await;
        let client = std::sync::Arc::new(DeleteRecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let preview_id = open_preview(&state).await;
        let series = crate::test_support::seed_series(&db, 1, "Show").await;
        crate::models::grabbed_torrents::record_grab(
            &db,
            VALID_HASH,
            "[G] Show - 01-12",
            series,
            &[1, 2],
            true,
        )
        .await
        .unwrap();

        let _ = grab_cancel(
            State(state.clone()),
            Json(GrabCancelForm {
                preview_id: preview_id.clone(),
                info_hash: None,
            }),
        )
        .await
        .expect("cancel");
        assert!(
            client.deletes.lock().unwrap().is_empty(),
            "a recorded grab's download is not the preview's to delete"
        );
        // The row still goes, so the picker's state does not linger.
        assert!(
            pending_grabs::get(&db, &preview_id)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod file_episode_tests {
    use super::file_episodes;

    #[test]
    fn media_files_parse_extras_and_junk_do_not() {
        assert_eq!(file_episodes("[Group] Show - 02 (1080p).mkv", 0), vec![2]);
        assert_eq!(file_episodes("Show/Season 1/Show - S01E03.mkv", 0), vec![3]);
        assert_eq!(
            file_episodes("[Group] Show - 05-06 (1080p).mkv", 0),
            vec![5, 6]
        );
        assert!(file_episodes("[Group] Show - NCOP1.mkv", 0).is_empty());
        // And the picker is told why (`PreviewFile.extra`).
        let tags = |name: &str| crate::handlers::grab::file_extra_tags(name, &Default::default());
        for name in [
            "[Group] Show - NCOP1.mkv",
            "[YuushaNi] Love Live! 2nd Season - NCED01 (BD AV1 1920x1080 OPUS).mkv",
            "[Group] Show - NCOP 02.mkv",
            "[Group] Show - NCED.mkv",
            "[Group] Show - NCOP2v2 [1080p].mkv",
            "show-nced01a.mkv",
            "[Group] Show - Creditless OP.mkv",
            "[Group] Show - ED02.mkv",
            // A plain opening or ending with a version.
            "[Group] Show - OP1v2.mkv",
            "[Group] Show - ED02v3 [1080p].mkv",
        ] {
            assert_eq!(tags(name), ["credits"], "{name}");
        }
        for name in ["[Group] Show - Menu.mkv", "[Group] Show - Trailer.mkv"] {
            assert_eq!(tags(name), ["promo"], "{name}");
        }
        // A word that only holds the letters is a title's.
        assert!(tags("[Group] Syncopation - 03.mkv").is_empty());
        assert_eq!(tags("Show/sample.mkv"), ["sample"]);
        assert_eq!(tags("Show/[Group] Show - 01.sample.mkv"), ["sample"]);
        // After the episode number, with the release's tags behind it.
        assert_eq!(tags("show.s01e01.sample.1080p-grp.mkv"), ["sample"]);
        assert_eq!(tags("Show - 01 (Sample) [1080p].mkv"), ["sample"]);
        assert_eq!(tags("Show/readme.txt"), ["file"]);
        assert_eq!(tags("Show/Show - 01 (1080p).mkv.exe"), ["file"]);
        assert_eq!(tags("Show/setup.bat"), ["file"]);
        // A file can have two reasons: what it is, and where it sits.
        assert_eq!(
            tags("Show/Extras/[Group] Show - NCOP1.mkv"),
            ["credits", "folder"]
        );
        assert_eq!(tags("Show/Extras/cover.jpg"), ["file", "folder"]);
        assert_eq!(tags("Show/Extras/Interview with the cast.mkv"), ["folder"]);
        // The show itself, and what goes with it.
        for name in [
            "[Group] Show - 01 (1080p).mkv",
            "Show/[Group] Show - 05 - Opening Night.mkv",
            "Show/[Group] Show - 01.ass",
            "Show/Specials/[Group] Show - OVA 01.mkv",
            "Show/Extras/[Group] Show - OVA 01.mkv",
            // "Sample" inside a title is a word of the title.
            "Show/A Sample of Things - 03.mkv",
            // Nor is a word that merely starts like a versioned ending.
            "Show/[Group] Show - 04 - Ed2k Days.mkv",
        ] {
            assert!(tags(name).is_empty(), "{name}");
        }
        assert!(
            file_episodes("[Group] Show - OVA 01.mkv", 0).is_empty(),
            "a special is not an episode slot"
        );
        assert!(file_episodes("readme - 01.txt", 0).is_empty());
    }

    #[test]
    fn absolute_numbered_files_map_to_the_series_relative_slot() {
        // `- 56` with 47 prior episodes is episode 9, the number the
        // Wanted page asks the picker for.
        assert_eq!(
            file_episodes("[S] Jujutsu Kaisen - 56 (1080p).mkv", 47),
            vec![9]
        );
        assert_eq!(
            file_episodes("[S] Jujutsu Kaisen - 56-57 (1080p).mkv", 47),
            vec![9, 10]
        );
        // Already relative: a first-season number, or a SxxExx name.
        assert_eq!(
            file_episodes("[S] Jujutsu Kaisen - 09 (1080p).mkv", 47),
            vec![9]
        );
        assert_eq!(file_episodes("Jujutsu Kaisen - S03E09.mkv", 47), vec![9]);
    }
}
