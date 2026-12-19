//! Interactive file-picker endpoints (issue #83).
//!
//! The five endpoints here implement the modal lifecycle documented
//! in `models::pending_grabs` and issue #83's interactive file-picker plan.
//!
//! | Method | Path                               | Purpose                              |
//! |--------|------------------------------------|--------------------------------------|
//! | POST   | `/api/grab/preview`                | Add torrent paused, return preview_id |
//! | GET    | `/api/grab/preview/{preview_id}`   | Poll for file-list readiness         |
//! | POST   | `/api/grab/heartbeat/{preview_id}` | Modal keepalive (~30s cadence)       |
//! | POST   | `/api/grab/confirm`                | Apply user's selections + resume     |
//! | POST   | `/api/grab/cancel`                 | Internal/error-path delete           |
//!
//! The preview POST is non-blocking: it writes the `pending_grabs` row
//! with an empty `file_list_json` and spawns a background task that
//! calls `add_torrent_paused` then `get_files`, writing the result
//! back to the row via `set_file_list`. The modal sees `status:
//! fetching_metadata` on GET until the spawned task completes, then
//! `status: ready` with the file list. That asymmetric shape (fast
//! POST + polled GET) avoids holding a request handler thread for
//! the full metadata-fetch budget while keeping the API surface
//! straightforward — no long-poll, no SSE, no WebSocket.
//!
//! Routes are mounted in `main.rs`'s `protected_routes` block and
//! sit behind the cookie-auth + CSRF layer like every other
//! browser-facing endpoint. Curl-test flow: authenticate to get a
//! session cookie, then `curl -b cookies.txt -X POST .../api/grab/preview ...`.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::pending_grabs;
use crate::services::download_client::{self, AddOutcome};
use crate::services::grab_commit;

/// POST body for `/api/grab/preview`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrabPreviewForm {
    /// Magnet URI or `http(s)://…/*.torrent` URL identifying the
    /// release. Required — used verbatim for the underlying
    /// `DownloadClient::add_torrent_paused` call.
    pub url: String,
    /// v1 info-hash (lowercase hex). Required for qBit-style paused-
    /// add workarounds and for the same-hash dedup check.
    pub info_hash: String,
    /// Target series id. Optional — present when the user triggered
    /// Grab from a specific series-page context. Kept nullable
    /// because a future bare-magnet grab flow may precede series
    /// selection.
    #[serde(default)]
    pub series_id: Option<i64>,
    /// Opaque JSON blob the modal renders in the header before the
    /// file list arrives — typically a serialized `SearchResult`
    /// shape (title, size, seeders, group). Stored verbatim in
    /// `pending_grabs.release_metadata_json` and echoed back on the
    /// GET preview endpoint.
    #[serde(default)]
    pub release_metadata: serde_json::Value,
    /// Multi-client routing — id of the indexer that surfaced this
    /// release. `None` for Nyaa-direct (routes via Nyaa pin), `Some`
    /// for torznab/newznab fan-out (routes via per-indexer pin). The
    /// resolved `download_clients.id` is stamped on the pending row
    /// so confirm/cancel hit the same client.
    #[serde(default)]
    pub indexer_id: Option<i64>,
}

/// POST `/api/grab/preview` response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrabPreviewCreated {
    pub preview_id: String,
    /// Always `"fetching_metadata"` on creation — the modal polls
    /// the GET endpoint until the file list arrives.
    pub status: String,
}

/// GET `/api/grab/preview/{id}` response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrabPreviewStatus {
    pub preview_id: String,
    /// One of `"fetching_metadata"` (file list not yet populated),
    /// `"ready"` (file_list is present and the user can pick), or
    /// `"error"` (metadata fetch failed — modal should show the
    /// retry/defaults dialog).
    pub status: String,
    /// Echoed-back release metadata so the modal can render the
    /// header without re-querying the search endpoint.
    pub release_metadata: serde_json::Value,
    /// File list, only populated when `status == "ready"`. Each entry
    /// carries the torrent-internal file path and size in bytes so
    /// the modal can render per-file sizes and a running total.
    #[serde(default)]
    pub file_list: Vec<PreviewFile>,
    /// Human-readable error message, only populated when
    /// `status == "error"`. Modal uses this verbatim in the
    /// retry/defaults dialog.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// True when at least one `grabbed_torrents` row for the preview's
    /// info_hash is in `state='failed'`. Modal renders an inline
    /// "previously blocklisted" warning + an Unblock-and-continue
    /// button that sends `unblock: true` on confirm (plan decision #12).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocklisted: bool,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PreviewFile {
    pub name: String,
    pub size: i64,
    /// The episodes the file name parses to (`Show - 05.mkv` is `[5]`,
    /// `05-06` is `[5, 6]`), empty for extras, specials, and non-media
    /// files. Filled when the list is served, so the picker can
    /// pre-select the files a caller wants: the Wanted page's batch
    /// grab keeps only the missing episodes.
    #[serde(default)]
    pub episodes: Vec<i32>,
    /// Why the file is not part of the show, or empty when it is
    /// ([`file_extra_tags`]). Filled when the list is served, like
    /// `episodes`. The picker's Select and Deselect menus have a row for
    /// each tag the release holds, and its first selection leaves out
    /// every file that has a tag other than `folder`.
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
/// (subtitles, fonts).
///
/// The picker decided this itself once, with patterns of its own that
/// had drifted from the parser's: `\bNC(OP|ED)\b` wants a word break
/// after the letters, so `NCOP1` was neither left out of the first
/// selection nor caught by "Uncheck NCOPs/NCEDs".
pub(crate) fn file_extra_tags(
    name: &str,
    anchors: &crate::services::release_title::SeriesAnchors,
) -> Vec<&'static str> {
    const NOT_MEDIA: [&str; 21] = [
        "txt", "nfo", "md", "url", "jpg", "jpeg", "png", "gif", "webp", "pdf", "htm", "html",
        // Programs: never part of a release, and not to be ticked for a
        // person who goes by the picker's own choice.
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
        // A creditless name the parser reads as no episode without
        // flagging it: a version or a letter glued on (`NCOP2v2`,
        // `NCED01a`). The same for a plain opening or ending with a
        // version (`OP1v2`), which the parser's `op<digits>` rule does
        // not read.
        let glued = words.iter().any(|word| {
            ["ncop", "nced"].iter().any(|mark| {
                word.strip_prefix(mark)
                    .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            }) || versioned_credit(word)
        });
        // And two shapes of file name the parser, which reads release
        // titles, has no show's name to go by or no number to split off:
        // the label alone (`PV2.mkv`, `[Group] OP1 [1080p].mkv`), and a
        // numbered label it knows only without the number (`Trailer2`,
        // `PV2v2`). Not where the name carries an episode of its own.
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

/// [`file_episodes`] for a known series: a number its own name holds is
/// never a file's episode (`Mob Psycho 100 (BD).mkv`), and a bare number
/// reads the way the series' numbering says (#303: a split part's
/// `- 07` is its episode 6, its `- 01` none).
pub(crate) fn file_episodes_for(
    name: &str,
    numbering: impl Into<crate::services::numbering::Numbering>,
    anchors: &crate::services::release_title::SeriesAnchors,
) -> Vec<i32> {
    if !crate::services::auto_search::is_media_filename(name) {
        return Vec::new();
    }
    match crate::services::media::parse_file_path_for(name, anchors) {
        Some(span) if !span.special => {
            crate::services::grab_commit::file_slot_episodes(span, numbering).collect()
        }
        _ => Vec::new(),
    }
}

/// POST body for `/api/grab/confirm`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrabConfirmForm {
    pub preview_id: String,
    /// Indices into the preview's `file_list` the user kept checked.
    /// Files NOT in this list will be marked `wanted=false` on the
    /// underlying torrent; files IN this list are marked
    /// `wanted=true` (matters on qBit where `add_torrent_paused`
    /// leaves every file at priority 0 and confirmation is what
    /// flips the selection back on).
    pub wanted_indices: Vec<usize>,
    /// `true` when the user explicitly clicked "Unblock and continue"
    /// on the inline blocklist warning in the modal. Flips every
    /// prior `state='failed'` row for this hash to `state='replaced'`
    /// with a back-pointer to the new grab id. Omitted / `false`
    /// leaves the blocklist entries alone — the new grab still goes
    /// through (the partial UNIQUE index on `(hash) WHERE state IN
    /// ('pending', 'imported')` doesn't exclude 'failed' rows), but
    /// the Downloads-page blocked list keeps showing the old entry.
    #[serde(default)]
    pub unblock: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrabConfirmResult {
    pub ok: bool,
    /// Error message for a `set_file_wanted(unwanted, false)` call
    /// that didn't land. The grab still commits (per plan decision #10
    /// — best-effort + surface failures); those files stay at the
    /// client's default priority and the modal can warn the user. A
    /// failed write of the *wanted* files is not reported here: it
    /// fails the confirm with 502 and nothing commits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_priority_errors: Vec<String>,
    /// For a grab made with no series (the Search page's picker): how
    /// it was linked to the library, in the direct Search-page grab's
    /// words (`LibraryLinkOutcome::tag`: `linked`, `added`, or why it
    /// was not). Absent for a grab made from a series.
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
        | LibraryLinkOutcome::AutoAddDisabled { al_title, .. }
        | LibraryLinkOutcome::DetailFetchFailed { al_title, .. } => Some(al_title.clone()),
        LibraryLinkOutcome::SearchFailed { .. } | LibraryLinkOutcome::NoMatch { .. } => None,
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

/// Pluck the user-visible release title out of the `release_metadata_json`
/// blob the modal posted on preview. Handles both the expected
/// `{"title": "..."}` shape and the defensive "metadata was garbage"
/// case by returning `None` so the caller can fall back to the
/// info-hash as a stand-in.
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

/// Pull the `is_batch` flag out of the modal's `release_metadata_json`
/// blob. This is the authoritative source — it reflects the search-hit
/// listing's batch classification, not the file count — so the post-
/// download classifier's Layer 4 temporal inference (finished ≥ 1 year
/// ago + batch ⇒ BluRay) gets the same signal as the non-interactive
/// auto-search path. Using `files.len() > 1` as a proxy mis-flags a
/// single-episode release delivered as `.mkv` + `.ass` + `.srt` (common
/// with SubsPlease-style releases) as a batch, which would wrongly
/// BluRay-infer on a finished-series WEB release during reclassification.
/// Returns `None` when the modal posted a blob without the field; the
/// caller's file-count fallback is fine for older modal payloads.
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
/// session, so a second tab or click joins it.
fn in_flight_preview(existing: pending_grabs::PendingGrab) -> GrabPreviewCreated {
    GrabPreviewCreated {
        preview_id: existing.preview_id,
        status: if !existing.error_message.is_empty() {
            "error".to_string()
        } else if existing.file_list_json.is_empty() {
            "fetching_metadata".to_string()
        } else {
            "ready".to_string()
        },
    }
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
    if form.url.trim().is_empty() || form.info_hash.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "url and info_hash are required".to_string(),
        ));
    }

    let info_hash = form.info_hash.trim().to_ascii_lowercase();

    // v1 info-hash is a 40-char lowercase-hex string at the trait
    // boundary; the `pending_grabs` row stores it verbatim and
    // every downstream `DownloadClient` call expects that shape.
    // Reject anything else up front so a misformatted hash (v2's
    // 64-byte SHA-256, a URL-encoded variant, stray whitespace the
    // trim didn't catch, or a caller's typo) fails cleanly with
    // 400 rather than inserting an unusable row that the dedup
    // path later trips over.
    if info_hash.len() != 40 || !info_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "info_hash must be a 40-char lowercase-hex v1 BitTorrent infohash".to_string(),
        ));
    }

    // Whose download the release already is, before the client is asked
    // for anything (`pending_series_for_hash`). Another series' download
    // is not opened in a picker: Confirm writes a file selection into
    // it. One the picker can name no series for (the Search page) is
    // somebody's too.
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

    // Pre-flight same-session dedup. Two browser tabs both hitting
    // Grab on the same release would otherwise race through
    // `add_torrent_paused` twice — Tab 1 creates a paused torrent
    // with we_added_torrent=true, Tab 2 sees AlreadyPresent and
    // stores we_added_torrent=false, and if Tab 1 then cancels its
    // (we_added_torrent=true) delete nukes the torrent out from under
    // Tab 2's still-open modal. Returning Tab 1's existing preview_id
    // to Tab 2 collapses both tabs onto the same session, so whichever
    // tab confirms first wins and the other just sees a 404 on its
    // next poll. Plan decision #6 also wants the eventual "show
    // current priorities" flow for releases already in the client,
    // but that's a follow-up — this only covers the in-flight modal case.
    if let Some(existing) = pending_grabs::get_by_hash(&state.db, &info_hash)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
    {
        return Ok(Json(in_flight_preview(existing)));
    }

    // Multi-client routing — preview locks the dispatch client at
    // add-time. Confirm + cancel read `download_client_id` back from
    // the pending row so resume / set_file_wanted / delete hit the
    // same client (a torrent paused on the seedbox can't be resumed
    // via the local qBit). Pin chain: indexer_id (torznab/newznab
    // fan-out hits) > Nyaa pin (Nyaa-direct) > default.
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
        StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;
    let client_kind = client.sonarr_impl_name().to_string();
    let metadata_json = form.release_metadata.to_string();

    // Run the paused-add synchronously so we know whether the
    // torrent was added fresh or was pre-existing. `we_added_torrent`
    // gates the destructive delete in `grab_cancel` — we can't make
    // that decision after the fact because AddOutcome isn't stored
    // on the row. Blocking the HTTP handler here is acceptable
    // because non-qBit impls return immediately (they don't wait
    // for metadata in `add_torrent_paused`), and qBit's in-impl
    // wait is bounded to 10s.
    //
    // The row is reserved before the add, in one statement, so a second
    // click or tab during the up-to-10 s add joins this session instead
    // of making a second row (see `pending_grabs::reserve`).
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
            Some(existing) => Ok(Json(in_flight_preview(existing))),
            None => Err((
                StatusCode::CONFLICT,
                "Another preview of this release just finished; try again.".to_string(),
            )),
        };
    }
    let outcome = match client.add_torrent_paused(&form.url, &info_hash).await {
        Ok(v) => v,
        Err(e) => {
            let _ = pending_grabs::delete(&state.db, &preview_id).await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, e));
        }
    };
    let we_added = matches!(outcome, AddOutcome::Added);
    let row_kept = pending_grabs::finish_add(&state.db, &preview_id, we_added)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !row_kept {
        // The walkaway sweep dropped the row while the add ran (it can
        // outlast the heartbeat TTL), so nothing would ever resume or
        // cancel the paused torrent. Take back what this add created,
        // unless another preview has picked the hash up since.
        let taken_over = pending_grabs::get_by_hash(&state.db, &info_hash)
            .await
            .map_or(true, |row| row.is_some());
        if we_added && !taken_over {
            let _ = client.delete(&info_hash, true).await;
        }
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            "The download client took too long to add the release. Try again.".to_string(),
        ));
    }

    // Spawn the metadata-wait + file-list-persist. qBit already
    // blocked up to 10s inside add_torrent_paused above and may have
    // the file list ready immediately; Deluge/Transmission/rTorrent
    // return before metadata arrives (add_paused=true is non-blocking
    // by design), so wait_for_files does the cross-client bounded
    // poll. Handler returns preview_id immediately either way.
    let db = state.db.clone();
    let hash = info_hash.clone();
    let preview_id_for_task = preview_id.clone();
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
                let msg = format!("metadata fetch failed: {}", e);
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

/// Cross-client metadata-fetch budget for the spawned preview task.
/// Set to 2× qBit's in-impl 10s budget so:
///
/// * On qBit, the in-impl wait succeeds first (typical case), the
///   outer poll sees a populated file list immediately, and no time
///   is spent retrying what already succeeded.
/// * On Deluge / Transmission / rTorrent, the outer poll owns the
///   wait. 20s covers cold-DHT magnet bootstraps for the overwhelming
///   majority of magnet links. Bare magnets that take longer surface
///   as `status: error` on the next GET poll, flipping the modal to
///   the retry/defaults dialog (plan decision #1).
///
/// Changing either this value or qBit's in-impl budget: they should
/// be tuned as a pair — `OUTER ≥ qBit_inner`. If the inner budget is
/// shortened, qBit's time-at-default-priorities window shrinks with
/// it (issue #5 from the review), but the outer must stay larger or
/// the cross-client poll gives up before qBit would.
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

    // Blocklist status is read once per poll. Cheap single-row
    // SELECT on an indexed hash; keeps the modal's "previously
    // blocklisted" banner accurate even if the user unblocks the
    // release from Downloads mid-poll.
    let blocklisted = crate::models::grabbed_torrents::is_blocklisted_for(
        &state.db,
        &row.info_hash,
        row.series_id,
    )
    .await
    .unwrap_or(false);

    // Error takes precedence over fetching/ready. If the spawned
    // metadata-fetch task marked an error, surface it immediately so
    // the modal can offer retry/defaults without waiting for the TTL
    // sweep to drop the row.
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
    let series_row = match row.series_id {
        Some(id) => crate::models::series::get_by_id(&state.db, id)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let numbering = series_row
        .as_ref()
        .map(crate::models::series::Series::numbering)
        .unwrap_or_default();
    let anchors = series_row
        .as_ref()
        .map(crate::services::grab_commit::series_anchors)
        .unwrap_or_default();
    // One or two parses per file; a BD pack has
    // hundreds, so keep it off the async worker.
    let file_list = tokio::task::spawn_blocking(move || {
        for f in &mut file_list {
            f.episodes = file_episodes_for(&f.name, numbering, &anchors);
            f.extra = file_extra_tags(&f.name, &anchors)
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
        is 502 and the preview stays, so Confirm can be sent again. \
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

    // Multi-client routing — resume + set_file_wanted must hit the
    // same client `add_torrent_paused` landed on at preview time.
    // Falls back to default for legacy rows (NULL stamp).
    let client = match row.download_client_id {
        Some(id) => match state.client_by_id(id).await {
            Some(c) => c,
            None => {
                // Client got deleted or disabled mid-modal. Pre-fix
                // this would silently fall through to the wrong
                // default; instead surface 503 so the modal shows the
                // error and the user can re-grab. The pending row
                // stays for the TTL sweep — manual cleanup via cancel
                // is the user's escape hatch.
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

    // Compute the wanted / unwanted partitions. Any index outside
    // [0, total) in `wanted_indices` is silently ignored — the modal
    // is expected to send valid indices but we defend against a
    // racy modal state where the file list changed mid-flight.
    let wanted: Vec<usize> = form
        .wanted_indices
        .into_iter()
        .filter(|&i| i < total)
        .collect();
    // Nothing selected is not a grab. The picker disables Confirm in
    // that state and the walkaway sweep reads an empty selection as a
    // cancel; here it used to skip every file and then record the
    // title's whole episode range as grabbed (the commit falls back to
    // the title when no selected file names an episode), so the
    // episodes left Wanted for a torrent that downloads nothing.
    if wanted.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "No files selected. Tick at least one file to grab.".to_string(),
        ));
    }
    let wanted_set: std::collections::HashSet<usize> = wanted.iter().copied().collect();
    let unwanted: Vec<usize> = (0..total).filter(|i| !wanted_set.contains(i)).collect();

    let release_title =
        extract_release_title(&row.release_metadata_json).unwrap_or_else(|| row.info_hash.clone());
    // Prefer the search-hit's batch flag; fall back to file count for
    // payloads from older modals that didn't forward it. The fallback
    // is imperfect (`.mkv + subs` produces false positives) but only
    // fires when a modal predating the fix reaches an updated server.
    let is_batch = extract_release_is_batch(&row.release_metadata_json).unwrap_or(total > 1);
    // A grab from the Search page names no series. Its series is
    // looked up here, as the commit would, so the answer can say what
    // it was linked to, or that it was not.
    let mut row = row;
    let mut link = None;

    // Whose download the release is by now, before the client is asked
    // (`pending_series_for_hash`). The preview refuses one that is
    // another series' already, so this is a grab recorded since it
    // opened, or this series' own.
    //
    // * This series' own: the selection only adds to it. The wanted
    //   files are made wanted, nothing is deselected (the files the
    //   first grab chose, or a pack routes to a sibling series, are not
    //   this picker's to skip), and the commit joins the grab.
    // * Another series': refused, with nothing asked of the client.
    //   Confirm used to write the selection into that series' download
    //   and answer OK with nothing recorded.
    //
    // A picker with no series (the Search page) has to be linked to one
    // before that can be told, so for a release that is a download
    // already the link is made first.
    let held_by =
        crate::models::grabbed_torrents::pending_series_for_hash(&state.db, &row.info_hash).await;
    if held_by.is_some() && row.series_id.is_none() && release_title != row.info_hash {
        let (series_id, outcome) = grab_commit::link_series(&state, &release_title, is_batch).await;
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

    let mut file_priority_errors: Vec<String> = Vec::new();
    if !joins
        && !unwanted.is_empty()
        && let Err(e) = client
            .set_file_wanted(&row.info_hash, &unwanted, false)
            .await
    {
        file_priority_errors.push(format!("mark unwanted: {}", e));
    }
    // The wanted write and the resume decide whether anything will
    // download: qBittorrent's paused add leaves every file skipped, and
    // the other clients sit paused until resumed. When either fails the
    // grab is not recorded and the preview stays, so the user can send
    // Confirm again from the open picker (the walkaway sweep refuses to
    // record a grab in the same two cases). Recording it anyway left a
    // `pending` grab and `grabbed` episodes for a torrent with nothing
    // selected, and no picker to retry from.
    if let Err(e) = client.set_file_wanted(&row.info_hash, &wanted, true).await {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "The download client did not accept the file selection, so nothing was grabbed. Try Confirm again. ({e})"
            ),
        ));
    }
    // Resume starts downloading on Deluge / Transmission / rTorrent
    // (they were added paused). On qBit the torrent is already
    // running — resume is idempotent.
    if let Err(e) = client.resume(&row.info_hash).await {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "The download client did not start the torrent, so nothing was grabbed. Try Confirm again. ({e})"
            ),
        ));
    }

    // Library attribution. Writes the `grabbed_torrents` row
    // and kicks off sibling auto-expand on the user-selected subset —
    // files the user unchecked are excluded from the sibling-detection
    // file list so a deselected sibling (user unchecked all its
    // episodes) doesn't get a ghost library row. Decision #7.
    //
    // We run this BEFORE deleting the pending row so a DB panic inside
    // commit leaves the pending row for the sweep to retry; if we
    // deleted first, a failure mid-commit would strand the grab with
    // no library attribution and no retry path.
    let selected_filenames =
        grab_commit::selected_file_names(files.iter().map(|f| f.name.as_str()), &wanted);
    if row.series_id.is_none() && link.is_none() && release_title != row.info_hash {
        let (series_id, outcome) = grab_commit::link_series(&state, &release_title, is_batch).await;
        row.series_id = series_id;
        link = outcome;
    }
    let new_grab_id = match (row.series_id, &link) {
        // Looked up just now, and there is no series to record it for.
        (None, Some(_)) => None,
        _ => {
            grab_commit::commit_grab_and_expand(
                &state,
                &row,
                selected_filenames,
                &release_title,
                is_batch,
            )
            .await
        }
    };

    // Inline unblock (plan decision #12). When the user clicked
    // "Unblock and continue" on the blocklisted-release warning,
    // flip the old `state='failed'` rows for this hash to
    // `state='replaced'` with a back-pointer to the fresh grab so
    // the Downloads-page blocked list drops the stale entry. No-op
    // when there's no new grab id (dedup hit, missing series
    // context) — we don't want to clear the blocklist without a
    // fresh row to point at. Both are scoped to this series: another
    // series' misgrab row for the hash keeps blocking it there.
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
        // Misgrab guardrails: a release the user chose to unblock is
        // theirs to keep; verification must not flag it again.
        let _ = crate::models::grabbed_torrents::whitelist_by_hash(
            &state.db,
            &row.info_hash,
            row.series_id,
        )
        .await;
    }

    // Drop the pending row — the user has committed, so the sweep
    // should never revisit this preview_id.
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

/// Take the torrent a preview added out of its client, for a preview
/// that ends without a grab. Only a torrent the preview itself added,
/// and not one that is a recorded grab by now: a confirm that committed
/// and then failed to drop the preview's row (or the sweep committing
/// it at the same moment) leaves that row behind a grab that is real,
/// and the cancel the picker sends on close deleted its download,
/// leaving the episodes marked grabbed with nothing coming.
///
/// A grab recorded before the preview opened is not that. Its torrent
/// had left the client, or the preview would have found it there, and
/// one added again and left behind was nobody's: never resumed, never
/// imported, never removed. It goes, and only its files stay, since what
/// lies in the download folder can be what that earlier grab left there.
pub(crate) async fn take_back_preview(
    db: &sqlx::SqlitePool,
    client: &dyn crate::services::download_client::DownloadClient,
    row: &pending_grabs::PendingGrab,
) -> Result<(), String> {
    use crate::models::grabbed_torrents::HashGrabbed;
    if !row.we_added_torrent || row.info_hash.is_empty() {
        return Ok(());
    }
    let delete_files =
        match crate::models::grabbed_torrents::grabbed_since(db, &row.info_hash, row.created_at)
            .await
        {
            HashGrabbed::Since => return hand_to_its_grab(db, client, &row.info_hash).await,
            HashGrabbed::Before => false,
            HashGrabbed::Never => true,
        };
    client.delete(&row.info_hash, delete_files).await
}

/// The torrent a preview added is a grab's download by now (recorded
/// while the picker was open), and the preview ends without having
/// started it. It is still as the paused add left it: stopped, and on
/// qBittorrent with every file skipped. The grab's own add found it
/// there and changed nothing, so nothing would download and the grab
/// would wait out the stall timer. It is started, and when no file is
/// wanted at all (nobody has chosen since) every file is, as after a
/// plain add. Files somebody chose stay as chosen.
///
/// Only for a grab that is known to be under way: a table that cannot be
/// read also reads as "grabbed since", and then the torrent is left as
/// it is.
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
    // By id, or by the release's hash when the page left before the
    // preview request answered (a closed or reloaded tab: no id ever
    // reached it, and the walkaway sweep then grabbed every file of a
    // release nobody confirmed). A cancel that lands while the add is
    // still running finds the reserved row with nothing added yet and
    // drops it; `grab_preview` then sees its row gone and takes back
    // the torrent it has just added.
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

    // Same multi-client lookup as confirm — cancel must hit the same
    // client the preview added the torrent to. Legacy NULL stamp →
    // fall back to default. A vanished client (deleted/disabled mid-
    // modal) skips the destructive delete but still drops the
    // pending row so the modal state doesn't linger; the torrent
    // stays orphaned in the unreachable client and the user must
    // remove it from that client's UI manually (Ryokan has no handle
    // to it once the row is gone from `download_clients`, and
    // `rebuild_clients_cache` only refreshes the in-memory pool — it
    // doesn't reach into a removed client to clean up).
    let client_opt: Option<std::sync::Arc<dyn crate::services::download_client::DownloadClient>> =
        match row.download_client_id {
            Some(id) => state.client_by_id(id).await,
            None => state.default_download_client().await,
        };

    // Only delete the torrent if THIS preview added it fresh. If the
    // torrent was already in the client at add time (AlreadyPresent),
    // the user may have partial-downloaded it from a prior grab or
    // added it manually outside Ryokan — cancelling the preview
    // doesn't give us permission to delete data we didn't create.
    // The pending_grabs row is still dropped either way so the modal-
    // state doesn't linger.
    //
    // Nor when the download is a recorded grab (`take_back_preview`).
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
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use async_trait::async_trait;

    /// Minimal DownloadClient stub that accepts every call. Used by
    /// caller-level tests that need `grab_confirm` to clear
    /// `require_download_client` + `set_file_wanted` + `resume`
    /// without actually hitting a running qBittorrent.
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

    // Unit tests against the handler functions directly (not via a
    // live Axum router) so we can assert on concrete response types
    // without a full HTTP round-trip. Download client interactions
    // are minimized — these tests mostly exercise the database and
    // serialization paths. End-to-end client behavior gets its
    // coverage from the `live_smoke*` tests on each
    // `DownloadClient` impl.

    // A valid 40-char lowercase-hex v1 infohash — use this whenever
    // the test wants to clear the hex-validation gate in
    // `grab_preview` and reach the downstream path under test.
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
        // Clears the hex-validation gate (hash is 40-char lowercase
        // hex) and reaches `require_download_client`, which returns
        // 400 because the fixture's `AppState` has None as the
        // download client.
        assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))));
    }

    #[tokio::test]
    async fn preview_rejects_non_hex_info_hash_with_400() {
        // Regression guard on the PR 89 review fix: a v2 hash
        // (64 hex chars), a bare title, or any non-40-char input
        // must not reach the DB. Cheap check at the top of
        // `grab_preview`.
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

        // Garbage non-hex — 40 chars but with a "z".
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

    // Pre-flight same-session dedup: when a pending_grabs row already
    // exists for this info_hash, the handler returns the existing
    // preview_id before touching the download client. Exercised by
    // seeding a row and checking the response short-circuits to 200.
    // The no-client test above proves the short-circuit is *before*
    // `require_download_client`, which is the whole point — we don't
    // want Tab 2 to add the torrent a second time.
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
        // Row exists but file_list_json is empty, so modal sees
        // "fetching_metadata" on its first status poll.
        assert_eq!(res.status, "fetching_metadata");
    }

    #[tokio::test]
    async fn preview_does_not_dedupe_onto_error_row_from_prior_tab() {
        // Regression guard on the PR 89 review fix: when a prior
        // Tab-1's metadata fetch failed and wrote `error_message`,
        // Tab 2 opening the same release must NOT be short-circuited
        // onto Tab 1's failure — otherwise the user sees an
        // immediate "error" for ~2 min until the TTL sweep drops
        // the row. Instead, `get_by_hash`'s `error_message = ''`
        // filter makes the error row invisible to dedup; Tab 2
        // falls through to the full add_torrent_paused path.
        //
        // Here we observe that fall-through via the
        // `require_download_client` short-circuit — with no client
        // configured, the handler reaches that check and returns
        // BadRequest rather than reusing the errored row's
        // preview_id.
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
        // Reached `require_download_client` → BadRequest. If the
        // dedup had incorrectly returned the error row we'd have
        // gotten `Ok(status: "error")` instead.
        assert!(
            matches!(res, Err((StatusCode::BAD_REQUEST, _))),
            "error-row dedup suppression failed; got {res:?}"
        );
    }

    /// An add as slow as rTorrent's metadata wait: the walkaway sweep
    /// drops the reserved row while it runs (simulated by deleting it
    /// from inside the add). Records the hashes it is asked to delete.
    struct SweptDuringAddClient {
        db: sqlx::SqlitePool,
        deletes: std::sync::Mutex<Vec<String>>,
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
        async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
            self.deletes.lock().unwrap().push(hash.to_string());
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
        // The torrent used to stay paused in the client with no preview
        // row to resume or cancel it.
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
            vec![VALID_HASH.to_string()]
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
        // Defensive: modal posts release_metadata with title; a
        // browser extension or curl probe could send garbage. We
        // never want a bad payload to take down the grab-commit
        // helper, so extract_release_title returns Option and
        // callers fall back to info_hash.
        assert_eq!(extract_release_title(""), None);
        assert_eq!(extract_release_title("not json at all"), None);
        assert_eq!(extract_release_title("{\"size\":\"1 GB\"}"), None);
        assert_eq!(
            extract_release_title("{\"title\":\"[Group] Show - 01.mkv\"}"),
            Some("[Group] Show - 01.mkv".into())
        );
        // Whitespace-only title falls through to None so the caller
        // uses the info_hash stand-in rather than writing a blank
        // `torrent_name`.
        assert_eq!(extract_release_title("{\"title\":\"   \"}"), None);
    }

    #[tokio::test]
    async fn extract_release_is_batch_prefers_metadata_over_file_count() {
        // Regression guard on the PR 90 review fix (§1): callers must
        // not proxy `is_batch` off `files.len() > 1`, because a single-
        // episode release shipped as `.mkv + .ass + .srt` has three
        // files but is NOT a batch. Layer 4 reclassification would
        // then wrongly infer BluRay on a finished-series WEB release.
        // The authoritative source is the search-hit listing's batch
        // flag, which the modal forwards through `release_metadata.is_batch`.

        // `None` when no metadata → caller falls back to file count.
        assert_eq!(extract_release_is_batch(""), None);
        assert_eq!(extract_release_is_batch("{\"title\":\"x\"}"), None);

        // Explicit `false` → single-episode release; caller MUST NOT
        // fall back to file-count heuristic.
        assert_eq!(
            extract_release_is_batch("{\"title\":\"x\",\"is_batch\":false}"),
            Some(false)
        );

        // Explicit `true` → batch.
        assert_eq!(
            extract_release_is_batch("{\"title\":\"Pack\",\"is_batch\":true}"),
            Some(true)
        );

        // Garbage JSON / wrong types fall through to None so the caller
        // falls back to the file-count proxy. Better to get a possibly-
        // wrong default than to panic on a bad payload.
        assert_eq!(extract_release_is_batch("not json"), None);
        assert_eq!(
            extract_release_is_batch("{\"is_batch\":\"yes\"}"),
            None,
            "string shouldn't coerce to bool"
        );
    }

    #[tokio::test]
    async fn grab_confirm_with_unblock_whitelists_the_hash() {
        // Misgrab guardrails: a release the user consciously unblocks is
        // never flagged by verification again.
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
        // Caller-level regression guard for the PR 90 bug fix. A future
        // refactor could silently re-introduce `files.len() > 1` at the
        // confirm call site without the `extract_release_is_batch` unit
        // test failing (the helper would keep returning `Some(false)`,
        // the caller would just ignore it). This test exercises the
        // full path: 3 files posted (`.mkv + .ass + .srt`), explicit
        // `is_batch: false` in release_metadata → asserts the written
        // grabbed_torrents row has `is_batch = 0`, not 1.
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
    //
    // Dogfood a3: an empty selection, or a client that rejects the
    // selection, used to end in a `pending` grab row and `grabbed`
    // episodes for a torrent with every file skipped.

    /// A client whose picker calls can be made to fail one at a time.
    #[derive(Default)]
    struct FlakyClient {
        fail_wanted: std::sync::atomic::AtomicBool,
        fail_unwanted: std::sync::atomic::AtomicBool,
        fail_resume: std::sync::atomic::AtomicBool,
        calls: std::sync::Mutex<Vec<String>>,
        /// What `get_files` answers.
        files: std::sync::Mutex<Vec<DownloadFile>>,
    }

    #[async_trait]
    impl DownloadClient for FlakyClient {
        async fn test(&self) -> Result<String, String> {
            Ok("flaky".into())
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
            Ok(self.files.lock().unwrap().clone())
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push("resume".into());
            if self.fail_resume.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("qbit resume failed: 503".into());
            }
            Ok(())
        }
        async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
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
        // The Search page's picker posts no series. The commit then
        // wrote no grab row, so the batch downloaded and was never
        // imported, while the same grab without the picker (`/api/grab`)
        // matched the library series and recorded it.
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

    /// The pack is downloading for this very series already: RSS took
    /// it a moment ago, for episode 1. A person then picks episodes 1
    /// and 2 of it in the file picker. The pick joins that grab, as a
    /// pick from an interactive list does: the episodes go onto its
    /// list and are tagged, and the release is the person's from here
    /// on. Nothing in the download is deselected: what the first grab
    /// wanted is not the picker's to skip. The commit used to return at
    /// the pending row, with nothing recorded and an OK.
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

    /// The same, with the pack downloading for another series. Confirm
    /// wrote the selection into that series' download, deselecting
    /// every unticked file, and answered OK with nothing recorded. It is
    /// refused before the client is asked for anything.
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

    /// A release that is another series' download is not opened in a
    /// picker at all, and neither is one the picker can name no series
    /// for (the Search page's). For its own series it opens.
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

    #[tokio::test]
    async fn confirm_still_commits_when_only_the_unwanted_write_fails() {
        // Plan decision #10 stands for the files the user unticked: the
        // wanted ones are set and running, so the grab is real and the
        // result carries the warning.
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
        // A prior grab of the same hash with state='failed' should
        // flip `blocklisted: true` on the preview response so the
        // modal can render the inline unblock banner. Plan decision
        // #12.
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 101, "Test Series").await;
        // Seed a failed grab row on the hash we're about to preview.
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
        // Open a preview on the same hash.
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
        // Direct check on the model helper — confirm path wiring
        // covered separately. Verifies the UPDATE targets only
        // state='failed' rows and writes the back-pointer.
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

    /// A page that goes away before the preview request has answered
    /// has no preview id to cancel by. It names the release instead.
    /// Without this the reserved row stayed, nothing ever heartbeat
    /// it, and the walkaway sweep grabbed every file of a release
    /// nobody had confirmed.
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

    /// A release imported before, whose torrent has left the client
    /// since: the preview adds it again. Closing the picker found the
    /// old grab and left the torrent there, paused, with nothing to
    /// resume, import or remove it.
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

    /// The preview added the torrent, paused and with every file
    /// skipped, and an automatic grab of the same release was recorded
    /// while the picker was open: its own add found the torrent there
    /// and changed nothing. Closing the picker left the torrent as the
    /// preview had it, so that grab's download never started. It is
    /// started, with every file wanted, as that grab's add meant it.
    /// Files somebody has chosen since are left as chosen.
    #[tokio::test]
    async fn cancel_starts_a_torrent_that_became_a_grabs_download() {
        for chosen in [false, true] {
            let db = in_memory_pool().await;
            let client = std::sync::Arc::new(FlakyClient::default());
            *client.files.lock().unwrap() = (0..3)
                .map(|i| DownloadFile {
                    name: format!("file {i}.mkv"),
                    size: 1,
                    progress: 0.0,
                    wanted: chosen && i == 0,
                })
                .collect();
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

    /// A preview's row can outlive its own commit (the confirm recorded
    /// the grab and then failed to drop the row, or the sweep committed
    /// it at the same moment). The picker's cancel on close then found
    /// a row that said "this preview added the torrent" and deleted
    /// the download of a grab that was real, leaving its episodes
    /// marked grabbed with nothing coming.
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
            "[kikuri] Show 2nd Season - NCED1 (BD 1080p HEVC Opus).mkv",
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
        // JJK S3 E9 ships as `- 56` with 47 prior episodes; the Wanted
        // page asks the picker for episode 9 and must find this file.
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
