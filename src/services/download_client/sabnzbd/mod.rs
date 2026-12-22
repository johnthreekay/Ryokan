//! SABnzbd implementation of [`DownloadClient`]. Speaks the SAB API
//! (<https://sabnzbd.org/wiki/configuration/4.0/api>) with `?apikey=` on
//! every request; there is no session.
//!
//! Usenet has no precomputed id: SAB returns an opaque `nzo_id`
//! (`SABnzbd_nzo_...`, a UUID since 5.x) from `mode=addurl`, and every
//! later call keys off it. So this impl overrides
//! [`DownloadClient::add_torrent_returning_id`]; callers store the id on
//! `grabbed_torrents.hash` and pass it back as `info_hash`, used verbatim
//! (Sonarr's `Download(...) -> string`).
//!
//! Wire quirks (SAB 4.x):
//! - Every call is `GET <base>/api?apikey=...&mode=...&output=json`. The
//!   configured base is used as typed: `/sabnzbd` (`URL_BASE`) is a
//!   per-install setting, not the default on the linuxserver image or the
//!   Ubuntu package, so the user includes it in the base when set.
//! - `addurl` answers `{"status":true,"nzo_ids":[...]}`. An empty `nzo_ids`
//!   can be SAB's duplicate detection: `AlreadyPresent` when a queue slot's
//!   `url` matches, otherwise an error so a real failure isn't silent.
//! - No per-file selection: an NZB is opaque until SAB extracts it.
//!   `set_file_wanted` is a no-op and `add_torrent_with_file_filter`
//!   returns `FullDownload`.
//! - Known gap: the picker doesn't get the `nzo_id` back, so its row would
//!   hold a BT-style hash that never matches and is marked removed after
//!   60s. It opens only for a release with an info hash, which a newznab
//!   result never has. Every other grab stores the real id, and none goes
//!   through `add_torrent_with_file_filter`.
//! - `priority=-1` adds at SAB's "Paused" priority. Fine for the picker:
//!   an NZB lists its files up front.
//! - `cat=<label>` is both the scope filter and SAB's output folder
//!   selector, like the qBit category.
//! - `storage` (the unpacked output path) exists only on history slots,
//!   so `content_path` is empty while queued.
//! - `Failed` covers more than bad releases (`HistorySlot::failure`), and
//!   SAB writes the reason in its own interface language (`messages`).
//! - Retry in SAB runs the job again under a new `nzo_id`
//!   (`post_processing::retried`).

use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashSet;
use std::time::Duration;

mod config;
mod messages;
#[cfg(test)]
mod wiremock_tests;

use super::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};

/// Keeps a hung daemon from stalling the grab path.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// History slots asked for per request (`fetch_history`).
const HISTORY_PAGE: usize = 200;
/// Pages read at most: 10,000 jobs of Ryokan's category.
const HISTORY_MAX_PAGES: usize = 50;

/// Ends the message of a job with missing articles, in every language.
const NOT_COMPLETE: &str = "sabnzbd.org/not-complete";

/// Add a scheme to a bare `host:port`: `http://` for local addresses,
/// `https://` otherwise. reqwest would read `localhost:8085` as scheme
/// `localhost`.
fn normalize_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_local = lower.starts_with("localhost")
        || lower.starts_with("127.")
        || lower.starts_with("10.")
        || lower.starts_with("192.168.")
        || lower.starts_with("172.16.")
        || lower.starts_with("172.17.")
        || lower.starts_with("172.18.")
        || lower.starts_with("172.19.")
        || lower.starts_with("172.20.")
        || lower.starts_with("172.21.")
        || lower.starts_with("172.22.")
        || lower.starts_with("172.23.")
        || lower.starts_with("172.24.")
        || lower.starts_with("172.25.")
        || lower.starts_with("172.26.")
        || lower.starts_with("172.27.")
        || lower.starts_with("172.28.")
        || lower.starts_with("172.29.")
        || lower.starts_with("172.30.")
        || lower.starts_with("172.31.");
    if is_local {
        format!("http://{}", trimmed)
    } else {
        format!("https://{}", trimmed)
    }
}

pub struct SabClient {
    /// `http://host:port`, or with the install's `URL_BASE` appended.
    base_url: String,
    api_key: String,
    /// The row's label: stamped on every add, filtered on in `list_scoped`.
    category: String,
    http: Client,
    /// The add path's last category check failed. It is made before every
    /// add, and a failure that lasts (a read-only key) is logged once.
    category_check_failed: std::sync::atomic::AtomicBool,
}

impl SabClient {
    /// `username` is unused (API key only); kept for the BT impls' shape.
    pub fn new(base_url: &str, _username: &str, api_key: &str, category: &str) -> Self {
        let http = Client::builder()
            .user_agent("Ryokan/0.1")
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            base_url: normalize_base_url(base_url),
            api_key: api_key.to_string(),
            category: category.to_string(),
            http,
            category_check_failed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The base as configured plus `/api`. Don't add `/sabnzbd`: it is a
    /// per-install `URL_BASE`, absent on most installs, and guessing it
    /// 404s.
    fn endpoint(&self) -> String {
        format!("{}/api", self.base_url)
    }

    /// `params` plus `apikey` and `output=json`.
    fn make_query<'a>(&'a self, params: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut q: Vec<(&str, &str)> = Vec::with_capacity(params.len() + 2);
        q.push(("apikey", self.api_key.as_str()));
        q.push(("output", "json"));
        q.extend_from_slice(params);
        q
    }

    /// Queue states: `Queued`, `Grabbing`, `Downloading`, `Paused`,
    /// `Verifying`, `Repairing`, `Extracting`, `Moving`, `Running`. History
    /// adds `Completed` and `Failed`.
    fn map_state(status: &str, is_history: bool) -> DownloadItemState {
        match status {
            "Downloading" | "Grabbing" | "Running" => DownloadItemState::Downloading,
            "Queued" => DownloadItemState::DownloadingQueued,
            "Paused" => DownloadItemState::Paused,
            // SAB's own post-processing: not ready to import yet.
            "Verifying" | "Repairing" | "Extracting" | "Moving" => {
                DownloadItemState::CheckingDownload
            }
            "Completed" => DownloadItemState::PausedComplete,
            "Failed" => DownloadItemState::Errored,
            _ => {
                // An unknown history state is usually "completed with an
                // issue": treat it as complete, so the import takes what is
                // there and the stall timer fails the grab otherwise. Not
                // Errored (blocklists; only SAB's "Failed" earns it), and
                // not CheckingDownload, which never starts the stall clock.
                if is_history {
                    DownloadItemState::PausedComplete
                } else {
                    DownloadItemState::Downloading
                }
            }
        }
    }
}

#[async_trait]
impl DownloadClient for SabClient {
    async fn test(&self) -> Result<String, String> {
        // `mode=version` needs no API key, so a queue probe follows to
        // catch a bad key at Test time rather than at the first grab.
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "version")]))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB returned HTTP {}", resp.status()));
        }
        let body: VersionResponse = resp
            .json()
            .await
            .map_err(|e| format!("SAB version parse failed: {}", e.without_url()))?;
        let version = body.version;

        // Only the status matters here.
        let auth_resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "queue"), ("start", "0"), ("limit", "1")]))
            .send()
            .await
            .map_err(|e| format!("SAB queue probe failed: {}", e.without_url()))?;
        if auth_resp.status().as_u16() == 401 || auth_resp.status().as_u16() == 403 {
            // SAB's 403 body is plain text ("API Key Required" /
            // "API Key Incorrect").
            let detail = auth_resp.text().await.unwrap_or_default();
            let trimmed = detail.trim();
            return Err(if trimmed.is_empty() {
                "SAB API key missing or invalid. Set the API Key field on the SABnzbd download-client row.".to_string()
            } else {
                format!(
                    "SAB API key missing or invalid: {}. Set the API Key field on the SABnzbd download-client row.",
                    trimmed
                )
            });
        }
        if !auth_resp.status().is_success() {
            return Err(format!(
                "SAB queue probe returned HTTP {}",
                auth_resp.status()
            ));
        }

        // Create the category if missing. A failure is a warning on the
        // toast, not a failed test.
        let mut warnings = Vec::new();
        let created = match self.ensure_category().await {
            Ok(true) => format!(" (created category '{}' in SAB)", self.category),
            Ok(false) => String::new(),
            Err(e) => {
                warnings.push(e);
                String::new()
            }
        };
        // Warnings too, though Sonarr's Test fails on them: a failed test
        // reads as "Unreachable" on the pill and in a notification.
        warnings.extend(self.settings_in_the_way().await);

        // The bare version: the Settings pill adds the client name itself.
        Ok(super::with_test_warnings(
            format!("{version}{created}"),
            &warnings,
        ))
    }

    /// Part of [`test`](Self::test)'s answer too, which the pill shows.
    async fn settings_warning(&self) -> Option<String> {
        let warnings = self.settings_in_the_way().await;
        (!warnings.is_empty()).then(|| warnings.join(". "))
    }

    async fn add_torrent(&self, url: &str, _info_hash: &str) -> Result<AddOutcome, String> {
        super::check_release_url(url)?;
        // Drops the nzo_id. New code uses `add_torrent_returning_id`.
        let (outcome, _id) = self.add_torrent_returning_id(url, _info_hash).await?;
        Ok(outcome)
    }

    async fn add_torrent_returning_id(
        &self,
        url: &str,
        _info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        super::check_release_url(url)?;
        // An unknown `cat` falls back to SAB's default category, and
        // `list_scoped` never sees the job. Checked before every add: the
        // user can delete or rename the category in SAB at any time.
        let just_created_category = self.ensure_category_for_add().await;

        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[
                ("mode", "addurl"),
                ("name", url),
                ("cat", self.category.as_str()),
            ]))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            // Only a 401/403 body says something useful ("API Key
            // Incorrect"); others are proxy or server pages.
            let status = resp.status();
            let detail = if matches!(status.as_u16(), 401 | 403) {
                resp.text().await.unwrap_or_default()
            } else {
                String::new()
            };
            let trimmed = detail.trim();
            if trimmed.is_empty() {
                return Err(format!("SAB add returned HTTP {status}"));
            }
            return Err(format!("SAB add returned HTTP {status}: {trimmed}"));
        }
        // With a missing key (often the NZB Key pasted for the API Key)
        // some SAB versions answer 200 with an HTML page, not JSON: look
        // for "API Key" in it to say so.
        let body_bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("SAB addurl read body failed: {}", e.without_url()))?;
        let body: AddUrlResponse = match serde_json::from_slice(&body_bytes) {
            Ok(b) => b,
            Err(e) => {
                let body_text = std::str::from_utf8(&body_bytes).unwrap_or_default();
                if body_text.to_ascii_lowercase().contains("api key") {
                    return Err(format!(
                        "SAB rejected addurl: API key missing. Set the API Key field on the SABnzbd download-client row (Settings → Download Clients, the SABnzbd card). Use SAB's full API Key (not the NZB Key — Ryokan needs queue access too). Find it in SABnzbd → Config → General → Security → API Key. SAB body: {}",
                        body_text.trim()
                    ));
                }
                return Err(format!("SAB addurl parse failed: {e}"));
            }
        };
        if !body.status {
            let raw_error = body.error.unwrap_or_else(|| "no error provided".into());
            if raw_error.to_ascii_lowercase().contains("api key") {
                return Err(format!(
                    "SAB rejected addurl: API key missing or invalid. Use the full API Key (not the NZB Key) from SABnzbd → Config → General → Security. SAB error: {raw_error}"
                ));
            }
            return Err(format!("SAB rejected addurl: {raw_error}"));
        }
        if let Some(id) = body.nzo_ids.into_iter().next() {
            // SAB doesn't promise a just-created category is visible to
            // the next addurl, so re-tag the slot (see
            // `maybe_change_cat_after_add`).
            self.maybe_change_cat_after_add(just_created_category, &id)
                .await;
            return Ok((AddOutcome::Added, id));
        }
        // Empty nzo_ids with status:true is SAB's duplicate detection.
        // AlreadyPresent only when the URL is found, else an error.
        // No re-tag here: the slot predates this add and may be another
        // tool's.
        let already = self.find_id_for_url(url).await;
        match already {
            Some(id) => Ok((AddOutcome::AlreadyPresent, id)),
            None => Err("SAB addurl returned no nzo_id and no matching queue/history slot".into()),
        }
    }

    async fn add_torrent_paused(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        super::check_release_url(url)?;
        let (outcome, _id) = self.add_torrent_paused_returning_id(url, info_hash).await?;
        Ok(outcome)
    }

    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        info_hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        super::check_release_url(url)?;
        // No per-file selection in SAB: add it all.
        let _ = self.add_torrent(url, info_hash).await?;
        Ok(SelectiveOutcome::FullDownload)
    }

    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        let queue = self.fetch_queue().await?;
        let history = self.fetch_history().await?;
        let queue_total = queue.slots.len();
        let history_total = history.slots.len();
        let mut out: Vec<DownloadItem> = Vec::with_capacity(queue_total + history_total);

        // No category configured: everything. Otherwise a case-insensitive
        // match, plus slots with no category: SAB can drop a `cat=` it
        // doesn't know, and filtering those out would mark Ryokan's own
        // fresh jobs removed. Another tool's uncategorized jobs show up too.
        let configured = self.category.trim();
        let want_lower = configured.to_ascii_lowercase();
        let category_matches = |slot_cat: &str| -> bool {
            if configured.is_empty() {
                return true;
            }
            let s = slot_cat.trim();
            s.is_empty() || s.eq_ignore_ascii_case(&want_lower)
        };

        // For the debug line below when every slot is dropped.
        let mut dropped_cats: Vec<String> = Vec::new();

        for slot in queue.slots {
            if category_matches(&slot.cat) {
                out.push(DownloadItem {
                    hash: slot.nzo_id,
                    name: slot.filename,
                    // Queue slots give size only as text ("1.2 GB"), and
                    // nothing reads it off a queue item.
                    size: 0,
                    progress: parse_percentage(&slot.percentage),
                    dlspeed: parse_speed_bytes(&slot.kbpersec),
                    state: slot.status.clone(),
                    category: slot.cat,
                    eta: parse_eta_seconds(&slot.timeleft),
                    save_path: String::new(),
                    content_path: String::new(),
                    state_kind: Self::map_state(&slot.status, false),
                    seeding_done: false,
                });
            } else {
                dropped_cats.push(slot.cat);
            }
        }
        for slot in history.slots {
            if !category_matches(&slot.category) {
                dropped_cats.push(slot.category);
                continue;
            }
            // `storage` can be the job folder, a file inside it, or the
            // parent complete dir. Narrow it to the job folder, or the
            // import walks and the delete removes other grabs' files.
            let canonical_job_path = canonical_job_path(&slot.storage, &slot.name);
            let state_kind = if slot.status == "Failed" {
                slot.failure()
            } else {
                Self::map_state(&slot.status, true)
            };

            out.push(DownloadItem {
                hash: slot.nzo_id,
                name: slot.name,
                size: slot.bytes,
                progress: 1.0,
                dlspeed: 0,
                state: slot.status.clone(),
                category: slot.category,
                eta: 0,
                save_path: canonical_job_path.clone(),
                content_path: canonical_job_path,
                state_kind,
                seeding_done: false,
            });
        }

        // Only when every slot was dropped: the seen categories against
        // the configured one show the mismatch.
        let total = queue_total + history_total;
        if total > 0 && out.is_empty() {
            let unique: std::collections::BTreeSet<&str> =
                dropped_cats.iter().map(String::as_str).collect();
            tracing::debug!(
                "sab list_scoped: dropped every slot via category filter — configured_category={:?} queue_slots={} history_slots={} seen_categories={:?}",
                configured,
                queue_total,
                history_total,
                unique,
            );
        }

        Ok(out)
    }

    /// What a client with no category lists.
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        let unscoped = Self {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            category: String::new(),
            http: self.http.clone(),
            category_check_failed: std::sync::atomic::AtomicBool::new(false),
        };
        unscoped.list_scoped().await
    }

    async fn finished_storage(&self, id: &str) -> Result<Option<String>, String> {
        let history = self.fetch_history().await?;
        Ok(history
            .slots
            .into_iter()
            .find(|slot| slot.nzo_id.eq_ignore_ascii_case(id))
            .map(|slot| slot.storage))
    }

    async fn get_files(&self, info_hash: &str) -> Result<Vec<DownloadFile>, String> {
        // `{"files":[{"filename","mb","mbleft",...}]}`, empty until SAB has
        // parsed the NZB (the trait's "not ready").
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "get_files"), ("value", info_hash)]))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB get_files HTTP {}", resp.status()));
        }
        // An answer that can't be read is an error: an empty list says
        // "not ready yet", and the caller waits on it.
        let body: GetFilesResponse = resp
            .json()
            .await
            .map_err(|e| format!("SAB get_files parse failed: {}", e.without_url()))?;
        Ok(body
            .files
            .into_iter()
            .map(|f| {
                let total_mb = f.mb;
                let left_mb = f.mbleft;
                let progress = if total_mb > 0.0 {
                    ((total_mb - left_mb) / total_mb).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                DownloadFile {
                    name: f.filename,
                    size: (total_mb * 1024.0 * 1024.0) as i64,
                    progress,
                    wanted: true,
                }
            })
            .collect())
    }

    async fn pause(&self, info_hash: &str) -> Result<(), String> {
        self.queue_action("pause", info_hash).await
    }

    async fn resume(&self, info_hash: &str) -> Result<(), String> {
        self.queue_action("resume", info_hash).await
    }

    async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), String> {
        // Queue first. `mode=queue&name=delete` answers `status: false`
        // for an id it doesn't hold; `mode=history&name=delete` answers
        // `true` for any id at all (SAB 5.0.1). Asking history first
        // returned Ok for an in-flight job and left it downloading.
        let one = "1";
        let zero = "0";
        let del_value = if delete_files { one } else { zero };

        let mut q: Vec<(&str, &str)> = vec![
            ("mode", "queue"),
            ("name", "delete"),
            ("value", info_hash),
            ("del_files", del_value),
        ];
        let body = self.send_delete_probe(&q).await?;
        if body.status {
            return Ok(());
        }

        // History's `true` for an unknown id is harmless here.
        q = vec![
            ("mode", "history"),
            ("name", "delete"),
            ("value", info_hash),
            ("del_files", del_value),
        ];
        let body = self.send_delete_probe(&q).await?;
        if body.status {
            Ok(())
        } else {
            Err(format!(
                "SAB delete failed: {}",
                body.error.unwrap_or_else(|| "no error provided".into())
            ))
        }
    }

    async fn set_file_wanted(
        &self,
        _info_hash: &str,
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }

    fn sonarr_impl_name(&self) -> &'static str {
        // Sonarr's own spelling, which the shims report.
        "Sabnzbd"
    }

    fn protocol(&self) -> &'static str {
        "usenet"
    }
}

impl SabClient {
    /// `add_torrent_paused` keeping the nzo_id. Paused is `priority=-1`.
    async fn add_torrent_paused_returning_id(
        &self,
        url: &str,
        _info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        super::check_release_url(url)?;
        // As in `add_torrent_returning_id`.
        let just_created_category = self.ensure_category_for_add().await;

        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[
                ("mode", "addurl"),
                ("name", url),
                ("cat", self.category.as_str()),
                ("priority", "-1"),
            ]))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB add returned HTTP {}", resp.status()));
        }
        // With a missing key (often the NZB Key pasted for the API Key)
        // some SAB versions answer 200 with an HTML page, not JSON: look
        // for "API Key" in it to say so.
        let body_bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("SAB addurl read body failed: {}", e.without_url()))?;
        let body: AddUrlResponse = match serde_json::from_slice(&body_bytes) {
            Ok(b) => b,
            Err(e) => {
                let body_text = std::str::from_utf8(&body_bytes).unwrap_or_default();
                if body_text.to_ascii_lowercase().contains("api key") {
                    return Err(format!(
                        "SAB rejected addurl: API key missing. Set the API Key field on the SABnzbd download-client row (Settings → Download Clients, the SABnzbd card). Use SAB's full API Key (not the NZB Key — Ryokan needs queue access too). Find it in SABnzbd → Config → General → Security → API Key. SAB body: {}",
                        body_text.trim()
                    ));
                }
                return Err(format!("SAB addurl parse failed: {e}"));
            }
        };
        if !body.status {
            let raw_error = body.error.unwrap_or_else(|| "no error provided".into());
            if raw_error.to_ascii_lowercase().contains("api key") {
                return Err(format!(
                    "SAB rejected addurl: API key missing or invalid. Use the full API Key (not the NZB Key) from SABnzbd → Config → General → Security. SAB error: {raw_error}"
                ));
            }
            return Err(format!("SAB rejected addurl: {raw_error}"));
        }
        if let Some(id) = body.nzo_ids.into_iter().next() {
            // Same re-tag as the unpaused add.
            self.maybe_change_cat_after_add(just_created_category, &id)
                .await;
            Ok((AddOutcome::Added, id))
        } else {
            let id = self
                .find_id_for_url(url)
                .await
                .ok_or_else(|| "SAB addurl returned no nzo_id".to_string())?;
            Ok((AddOutcome::AlreadyPresent, id))
        }
    }

    async fn fetch_queue(&self) -> Result<QueueBlock, String> {
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "queue")]))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB queue HTTP {}", resp.status()));
        }
        let body: QueueResponse = resp
            .json()
            .await
            .map_err(|e| format!("SAB queue parse failed: {}", e.without_url()))?;
        Ok(body.queue)
    }

    /// Every history job of Ryokan's category, and the newest of the
    /// others. Asked with no `limit`, SAB answers one page of its own
    /// `history_limit` (10 by default, jobs waiting to unpack included), and
    /// a job of Ryokan's past that page reads as removed by the user. So
    /// the category is paged to its end; the unfiltered page keeps the jobs
    /// SAB filed with no category (it drops a `cat=` it doesn't know), which
    /// are fresh ones. With no category set, or one SAB's `cat=` filter
    /// would split (a comma), everything is paged.
    async fn fetch_history(&self) -> Result<HistoryBlock, String> {
        let configured = self.category.trim();
        if configured.is_empty() || configured.contains(',') {
            return self.fetch_history_pages(None).await;
        }
        let mut block = self.fetch_history_page(0, None).await?;
        // SAB compares categories exactly and stores them in lower case.
        let lower = configured.to_ascii_lowercase();
        let cats = if lower == configured {
            lower
        } else {
            format!("{configured},{lower}")
        };
        let own = self.fetch_history_pages(Some(&cats)).await?;
        let seen: HashSet<String> = block.slots.iter().map(|s| s.nzo_id.clone()).collect();
        block
            .slots
            .extend(own.slots.into_iter().filter(|s| !seen.contains(&s.nzo_id)));
        Ok(block)
    }

    /// Pages `mode=history` (only categories `cats` when given) until a
    /// page comes back short, at most `HISTORY_MAX_PAGES` pages.
    async fn fetch_history_pages(&self, cats: Option<&str>) -> Result<HistoryBlock, String> {
        let mut block = HistoryBlock::default();
        let mut seen: HashSet<String> = HashSet::new();
        for page in 0..HISTORY_MAX_PAGES {
            let got = self.fetch_history_page(page * HISTORY_PAGE, cats).await?;
            let full = got.slots.len() >= HISTORY_PAGE;
            // A job finishing between two pages shifts the list down by one.
            block.slots.extend(
                got.slots
                    .into_iter()
                    .filter(|s| seen.insert(s.nzo_id.clone())),
            );
            if !full {
                break;
            }
        }
        Ok(block)
    }

    async fn fetch_history_page(
        &self,
        start: usize,
        cats: Option<&str>,
    ) -> Result<HistoryBlock, String> {
        let start = start.to_string();
        let limit = HISTORY_PAGE.to_string();
        let mut params = vec![
            ("mode", "history"),
            ("start", start.as_str()),
            ("limit", limit.as_str()),
        ];
        if let Some(cats) = cats {
            params.push(("cat", cats));
        }
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&params))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB history HTTP {}", resp.status()));
        }
        let body: HistoryResponse = resp
            .json()
            .await
            .map_err(|e| format!("SAB history parse failed: {}", e.without_url()))?;
        Ok(body.history)
    }

    /// The queue or history slot added from `url`, after an add answered
    /// with no nzo_id. Best effort: SAB doesn't always keep the URL as sent.
    async fn find_id_for_url(&self, url: &str) -> Option<String> {
        let url_norm = url.trim().to_ascii_lowercase();
        if let Ok(queue) = self.fetch_queue().await {
            for slot in queue.slots {
                if slot.url.to_ascii_lowercase() == url_norm {
                    return Some(slot.nzo_id);
                }
            }
        }
        if let Ok(history) = self.fetch_history().await {
            for slot in history.slots {
                if slot.url.to_ascii_lowercase() == url_norm {
                    return Some(slot.nzo_id);
                }
            }
        }
        None
    }

    /// One leg of the delete (queue, then history). A 401/403 keeps SAB's
    /// plain-text body (`API Key Incorrect`); parsed as JSON it would read
    /// as "no error provided".
    async fn send_delete_probe(&self, params: &[(&str, &str)]) -> Result<StatusResponse, String> {
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(params))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let detail = if matches!(status.as_u16(), 401 | 403) {
                resp.text().await.unwrap_or_default()
            } else {
                String::new()
            };
            let trimmed = detail.trim();
            if trimmed.is_empty() {
                return Err(format!("SAB delete returned HTTP {status}"));
            }
            return Err(format!("SAB delete returned HTTP {status}: {trimmed}"));
        }
        Ok(resp.json().await.unwrap_or_default())
    }

    async fn queue_action(&self, name: &str, nzo_id: &str) -> Result<(), String> {
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "queue"), ("name", name), ("value", nzo_id)]))
            .send()
            .await
            .map_err(|e| format!("SAB request failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB queue {name} HTTP {}", resp.status()));
        }
        let body: StatusResponse = resp.json().await.unwrap_or_default();
        if body.status {
            Ok(())
        } else {
            Err(format!(
                "SAB queue {name} failed: {}",
                body.error.unwrap_or_else(|| "no error provided".into())
            ))
        }
    }

    /// `{"categories":["*","books",...]}`. A real list always holds `"*"`
    /// (the default), so an empty one is an error (a malformed body, or a
    /// proxy stripping the key).
    async fn get_cats(&self) -> Result<Vec<String>, String> {
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "get_cats")]))
            .send()
            .await
            .map_err(|e| format!("SAB get_cats failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB get_cats HTTP {}", resp.status()));
        }
        let body: GetCatsResponse = resp
            .json()
            .await
            .map_err(|e| format!("SAB get_cats parse failed: {}", e.without_url()))?;
        if body.categories.is_empty() {
            return Err(
                "SAB get_cats returned an empty list — likely a proxy stripping the apikey or a malformed response"
                    .into(),
            );
        }
        Ok(body.categories)
    }

    /// What in SAB's own settings keeps every finished job of the category
    /// from being imported, each with what to change. Sonarr's Test looks
    /// for the same (`Sabnzbd.cs::TestCategory`). A section that can't be
    /// read says nothing.
    async fn settings_in_the_way(&self) -> Vec<String> {
        let (sorters, categories, misc) = tokio::join!(
            self.get_config_section("sorters"),
            self.get_config_section("categories"),
            self.get_config_section("misc"),
        );
        config::in_the_way(
            self.category.trim(),
            &sorters.unwrap_or_default(),
            &categories.unwrap_or_default(),
            &misc.unwrap_or_default(),
        )
    }

    /// One section of SAB's config, as it answers it.
    async fn get_config_section(&self, section: &str) -> Option<serde_json::Value> {
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "get_config"), ("section", section)]))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let mut body: serde_json::Value = resp.json().await.ok()?;
        Some(body.get_mut("config")?.get_mut(section)?.take())
    }

    /// Create the configured category in SAB when missing: `Ok(true)` when
    /// created, `Ok(false)` when present or none is configured. SAB files a
    /// job with an unknown category under its default, where `list_scoped`
    /// never sees it.
    ///
    /// Creates with `dir=<category>`; the rest takes SAB's defaults, and an
    /// existing category is never touched.
    async fn ensure_category(&self) -> Result<bool, String> {
        let configured = self.category.trim();
        if configured.is_empty() {
            return Ok(false);
        }
        let cats = self.get_cats().await?;
        if cats.iter().any(|c| c.eq_ignore_ascii_case(configured)) {
            return Ok(false);
        }

        // `set_config` needs the full API key, not the NZB key: a 401/403
        // says so. The name goes as both `keyword` (4.x) and `name` (5.x);
        // SAB ignores the one it doesn't know.
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[
                ("mode", "set_config"),
                ("section", "categories"),
                ("keyword", configured),
                ("name", configured),
                ("dir", configured),
            ]))
            .send()
            .await
            .map_err(|e| format!("SAB set_config failed: {}", e.without_url()))?;
        let status = resp.status();
        if matches!(status.as_u16(), 401 | 403) {
            let detail = resp.text().await.unwrap_or_default();
            let trimmed = detail.trim();
            return Err(format!(
                "SAB rejected category creation (HTTP {}{}); the configured API key may be the read-only nzb_key. Use the full API key on the SABnzbd download-client row.",
                status,
                if trimmed.is_empty() {
                    String::new()
                } else {
                    format!(": {trimmed}")
                },
            ));
        }
        if !status.is_success() {
            return Err(format!(
                "SAB set_config HTTP {} when creating category '{}'",
                status, configured
            ));
        }
        // The body varies by version (`{"status":true}` or the new
        // category); the HTTP status is the answer.
        Ok(true)
    }

    /// [`ensure_category`] for the add path. `true` only when this call
    /// created the category. A failure is logged, never fails the grab;
    /// Test shows it.
    async fn ensure_category_for_add(&self) -> bool {
        use std::sync::atomic::Ordering;
        let result = self.ensure_category().await;
        let failed_before = self
            .category_check_failed
            .swap(result.is_err(), Ordering::Relaxed);
        match result {
            Ok(true) => {
                tracing::info!(
                    target: "ryokan::sabnzbd",
                    category = %self.category,
                    "SAB add path created missing category"
                );
                true
            }
            Ok(false) => false,
            Err(e) => {
                if !failed_before {
                    tracing::warn!(
                        target: "ryokan::sabnzbd",
                        category = %self.category,
                        error = %e,
                        "SAB ensure_category failed (will retry on the next add)"
                    );
                }
                false
            }
        }
    }

    /// Re-tag the just-added job when this add created its category. SAB
    /// doesn't promise a fresh `set_config` is visible to the next
    /// `addurl`, so the job may have landed in the default category. A
    /// failure is logged; the add has succeeded.
    async fn maybe_change_cat_after_add(&self, just_created: bool, nzo_id: &str) {
        if !just_created || nzo_id.is_empty() {
            return;
        }
        if let Err(e) = self.change_cat(nzo_id, &self.category).await {
            tracing::warn!(
                target: "ryokan::sabnzbd",
                category = %self.category,
                nzo_id = %nzo_id,
                error = %e,
                "SAB change_cat after auto-create failed; the just-added job may be in SAB's default bucket. Manual fix: re-tag in SAB's UI."
            );
        }
    }

    /// `mode=change_cat`, which works on queue jobs only (SAB 5.0 docs).
    async fn change_cat(&self, nzo_id: &str, cat: &str) -> Result<(), String> {
        let resp = self
            .http
            .get(self.endpoint())
            .query(&self.make_query(&[("mode", "change_cat"), ("value", nzo_id), ("value2", cat)]))
            .send()
            .await
            .map_err(|e| format!("SAB change_cat failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("SAB change_cat HTTP {}", resp.status()));
        }
        let body: StatusResponse = resp.json().await.unwrap_or_default();
        if body.status {
            Ok(())
        } else {
            Err(format!(
                "SAB change_cat: {}",
                body.error.unwrap_or_else(|| "no error provided".into())
            ))
        }
    }
}

// ── Wire-format response shapes ─────────────────────────────────────

#[derive(Deserialize)]
struct VersionResponse {
    version: String,
}

#[derive(Deserialize, Default)]
struct GetCatsResponse {
    #[serde(default)]
    categories: Vec<String>,
}

#[derive(Deserialize, Default)]
struct AddUrlResponse {
    #[serde(default)]
    status: bool,
    #[serde(default)]
    nzo_ids: Vec<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize, Default)]
struct StatusResponse {
    #[serde(default)]
    status: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize, Default)]
struct QueueResponse {
    #[serde(default)]
    queue: QueueBlock,
}

#[derive(Deserialize, Default)]
struct QueueBlock {
    #[serde(default)]
    slots: Vec<QueueSlot>,
}

#[derive(Deserialize)]
struct QueueSlot {
    nzo_id: String,
    filename: String,
    #[serde(default)]
    cat: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    percentage: String,
    #[serde(default)]
    kbpersec: String,
    #[serde(default)]
    timeleft: String,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize, Default)]
struct HistoryResponse {
    #[serde(default)]
    history: HistoryBlock,
}

#[derive(Deserialize, Default)]
struct HistoryBlock {
    #[serde(default)]
    slots: Vec<HistorySlot>,
}

#[derive(Deserialize)]
struct HistorySlot {
    nzo_id: String,
    name: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    storage: String,
    #[serde(default)]
    bytes: i64,
    #[serde(default)]
    url: String,
    #[serde(default)]
    fail_message: Option<String>,
    /// `future` on a job that never got past fetching its NZB.
    #[serde(default)]
    report: Option<String>,
}

impl HistorySlot {
    /// What a `Failed` job's failure says. `Errored` blocklists the release
    /// and deletes its data, so only words that blame the release earn it.
    /// Any other job waits for a person, whose Retry may be all it needs: a
    /// full disk, a folder SAB can't write to, a file it could not move or a
    /// par2 that was killed (both without a message), words not known here.
    fn failure(&self) -> DownloadItemState {
        if self.report.as_deref() == Some("future") {
            DownloadItemState::NotFetched
        } else if blames_the_release(self.fail_message.as_deref().unwrap_or_default().trim()) {
            DownloadItemState::Errored
        } else {
            DownloadItemState::Warning
        }
    }
}

/// Every language is tried: a job keeps the words it was filed with when
/// the user changes SAB's language.
fn blames_the_release(message: &str) -> bool {
    message.contains(NOT_COMPLETE)
        || messages::RELEASE_AT_FAULT
            .iter()
            .flat_map(|(english, translated)| std::iter::once(english).chain(*translated))
            .any(|text| is_message(message, text))
}

/// Whether `message` is `text` with its `%s` filled in.
fn is_message(message: &str, text: &str) -> bool {
    match text.split_once("%s") {
        Some((before, after)) => message
            .strip_prefix(before)
            .is_some_and(|rest| rest.ends_with(after)),
        None => message == text,
    }
}

#[derive(Deserialize, Default)]
struct GetFilesResponse {
    #[serde(default)]
    files: Vec<GetFilesEntry>,
}

#[derive(Deserialize, Default)]
struct GetFilesEntry {
    #[serde(default)]
    filename: String,
    #[serde(default, deserialize_with = "number_or_text")]
    mb: f64,
    #[serde(default, deserialize_with = "number_or_text")]
    mbleft: f64,
}

/// SAB writes these numbers as text (`"mb": "1398.20"`).
fn number_or_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .ok_or_else(|| serde::de::Error::custom(format!("not a number: {value}")))
}

// ── Wire-format helpers ─────────────────────────────────────────────

/// SAB's `storage` narrowed to the job's own folder. It comes as:
///
/// 1. The job folder (`/complete/<title>`): kept. SAB names it
///    `<title>.1`, `<title>.2`, ... when the name is taken (a second
///    download of a release whose first folder is still there); that is
///    the job's folder too, and appending the title to it named a path
///    that does not exist, so the job was never imported.
/// 2. A file inside it (`/complete/<title>/file.mkv`, single-file extracts
///    on some versions): the title-named ancestor.
/// 3. A video in a folder that is not the job's
///    (`/tv/<show>/Season 1/<show> - S01E07.mkv`): a Sorter moved it, or
///    the category makes no job folder. SAB names a file only when it is
///    alone in its folder, so it is the job's own: kept.
/// 4. The complete dir alone (`/complete`, when SAB lost track of the
///    extraction, or the folder of case 3 once it holds more than one
///    file): `<storage>/<title>`, not checked on disk since these are SAB's
///    paths, which may not be Ryokan's. In the shared folder nothing tells
///    the job's file from the others, so that path names nothing and the
///    import waits, saying so.
///
/// Without this the import walks the whole complete dir, claims other
/// grabs' files, and deleting one episode removes its neighbors' sources.
fn canonical_job_path(storage: &str, title: &str) -> String {
    if storage.is_empty() {
        return String::new();
    }
    if title.is_empty() {
        return storage.to_string();
    }
    let ancestor = title_matching_ancestor(storage, title);
    // Case 2 goes before case 1 for a job named `<name>.mkv`: it has a file
    // of that name in its folder of that name, and the folder is the job's.
    let file_named_as_its_folder =
        ancestor.is_some() && crate::services::post_processing::is_video_file(title);
    // Case 1.
    if let Some(name) = std::path::Path::new(storage)
        .file_name()
        .and_then(|n| n.to_str())
        && names_job_folder(name, title)
        && !file_named_as_its_folder
    {
        return storage.to_string();
    }
    // Case 2.
    if let Some(found) = ancestor {
        return found;
    }
    // Case 3.
    if crate::services::post_processing::is_video_file(storage) {
        return storage.to_string();
    }
    // Case 4.
    std::path::PathBuf::from(storage)
        .join(title)
        .display()
        .to_string()
}

/// `name` is the folder SAB gives a job titled `title`: the title, or
/// the title with the `.N` SAB adds when that name is taken.
fn names_job_folder(name: &str, title: &str) -> bool {
    name == title
        || name
            .strip_prefix(title)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The outermost ancestor of `path` named `title` ([`names_job_folder`]),
/// as Sonarr's `Sabnzbd.cs::GetHistory` finds it: for
/// `/complete/<title>/<title>/f.mkv` the upper folder wins.
fn title_matching_ancestor(path: &str, title: &str) -> Option<String> {
    if title.is_empty() || path.is_empty() {
        return None;
    }
    let mut found: Option<std::path::PathBuf> = None;
    let mut current = std::path::Path::new(path).parent();
    while let Some(dir) = current {
        if let Some(name) = dir.file_name().and_then(|n| n.to_str())
            && names_job_folder(name, title)
        {
            found = Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    found.map(|p| p.display().to_string())
}

/// What SAB says is at a finished job's `storage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reported {
    /// The job's own folder.
    Folder,
    /// The job's one video, in a folder that is not the job's.
    Video,
    /// A folder that may hold more than the job.
    Unclear,
}

/// Where a finished job's files are and what is there, for a delete.
/// [`canonical_job_path`] settles for the likeliest folder, which is enough
/// for an import: a wrong one finds nothing, or files that are judged. Here
/// it would be someone else's folder gone, so two folders of the job's name
/// on the path (a job `anime` in the category folder `anime`), or a job
/// named like its category, are not told apart. Nor is anything of a job
/// with no name.
pub(crate) fn reported_output<'a>(
    storage: &'a str,
    title: &str,
    category: &str,
) -> (Reported, &'a std::path::Path) {
    let storage = std::path::Path::new(storage.trim_end_matches('/'));
    if title.trim().is_empty() {
        return (Reported::Unclear, storage);
    }
    let name = |path: &std::path::Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let is_video = crate::services::post_processing::is_video_file(&name(storage));
    // Innermost first.
    let mut own: Vec<&std::path::Path> = storage
        .ancestors()
        .filter(|path| names_job_folder(&name(path), title))
        .collect();
    // `<title>.mkv/<title>.mkv`: a job named after its one video.
    if own.len() > 1 && is_video && own[0] == storage {
        own.remove(0);
    }
    match own[..] {
        [] if is_video => (Reported::Video, storage),
        [] => (Reported::Unclear, storage),
        [folder] if !name(folder).eq_ignore_ascii_case(category.trim()) => {
            (Reported::Folder, folder)
        }
        [.., outermost] => (Reported::Unclear, outermost),
    }
}

/// SAB's percentage string ("47") as 0.47, clamped to 0..=1.
fn parse_percentage(s: &str) -> f64 {
    s.trim()
        .parse::<f64>()
        .map(|n| (n / 100.0).clamp(0.0, 1.0))
        .unwrap_or(0.0)
}

/// `kbpersec` (a KiB/s string like `"1234.5"`) as bytes per second.
fn parse_speed_bytes(s: &str) -> i64 {
    s.trim()
        .parse::<f64>()
        .map(|kb| (kb * 1024.0) as i64)
        .unwrap_or(0)
}

/// `timeleft` (`"H:MM:SS"`) in seconds; anything else is 0.
fn parse_eta_seconds(s: &str) -> i64 {
    let parts: Vec<&str> = s.trim().split(':').collect();
    match parts.len() {
        3 => {
            let h: i64 = parts[0].parse().unwrap_or(0);
            let m: i64 = parts[1].parse().unwrap_or(0);
            let sec: i64 = parts[2].parse().unwrap_or(0);
            h * 3600 + m * 60 + sec
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_appends_api_to_bare_base() {
        let c = SabClient::new("http://host:8080", "", "k", "anime");
        assert_eq!(c.endpoint(), "http://host:8080/api");
    }

    #[test]
    fn endpoint_appends_api_when_base_has_url_base_prefix() {
        let c = SabClient::new("http://host:8080/sabnzbd", "", "k", "anime");
        assert_eq!(c.endpoint(), "http://host:8080/sabnzbd/api");
    }

    #[test]
    fn endpoint_strips_trailing_slash_from_base() {
        let c = SabClient::new("http://host:8080/", "", "k", "anime");
        assert_eq!(c.endpoint(), "http://host:8080/api");
    }

    #[test]
    fn title_matching_ancestor_finds_job_dir_when_storage_is_a_file_path() {
        let storage = "/downloads/complete/MyJob.S01E01/file.mkv";
        let title = "MyJob.S01E01";
        let got = title_matching_ancestor(storage, title);
        assert_eq!(got, Some("/downloads/complete/MyJob.S01E01".to_string()));
    }

    /// Only parents are checked; `canonical_job_path` handles the path
    /// itself.
    #[test]
    fn title_matching_ancestor_returns_none_when_storage_is_already_job_dir() {
        let storage = "/downloads/complete/MyJob";
        let title = "MyJob";
        assert_eq!(title_matching_ancestor(storage, title), None);
    }

    #[test]
    fn title_matching_ancestor_returns_none_for_parent_only_storage() {
        let storage = "/downloads/complete";
        let title = "MyJob.S01E01";
        assert_eq!(title_matching_ancestor(storage, title), None);
    }

    #[test]
    fn title_matching_ancestor_picks_outermost_match() {
        let storage = "/downloads/MyJob/inner/MyJob/file.mkv";
        let title = "MyJob";
        assert_eq!(
            title_matching_ancestor(storage, title),
            Some("/downloads/MyJob".to_string())
        );
    }

    #[test]
    fn title_matching_ancestor_handles_empty_inputs() {
        assert_eq!(title_matching_ancestor("", "MyJob"), None);
        assert_eq!(title_matching_ancestor("/a/b", ""), None);
    }

    #[test]
    fn canonical_job_path_uses_storage_when_basename_matches_title() {
        assert_eq!(
            canonical_job_path("/downloads/complete/MyJob.S01E01", "MyJob.S01E01"),
            "/downloads/complete/MyJob.S01E01"
        );
    }

    #[test]
    fn canonical_job_path_recovers_job_dir_from_file_path() {
        assert_eq!(
            canonical_job_path("/downloads/complete/MyJob.S01E01/file.mkv", "MyJob.S01E01"),
            "/downloads/complete/MyJob.S01E01"
        );
    }

    /// Walking the bare complete dir would sweep in other grabs' files.
    #[test]
    fn canonical_job_path_constructs_candidate_for_parent_only_storage() {
        assert_eq!(
            canonical_job_path("/downloads/complete", "MyJob.S01E01"),
            "/downloads/complete/MyJob.S01E01"
        );
    }

    /// SABnzbd adds `.1` to a job folder whose name is taken (a second
    /// download of a release whose first folder is still in `complete/`).
    /// `storage` is then the file inside `<title>.1` (SABnzbd 5.2.0 for a
    /// one-file job) or the `.1` folder itself (several files).
    #[test]
    fn canonical_job_path_of_a_job_in_a_suffixed_folder_is_that_folder() {
        let title = "[Group] Show Title - 11 (1080p) [A0B0C00B]";
        let folder = format!("/downloads/complete/ryokan/{title}.1");
        assert_eq!(
            canonical_job_path(&format!("{folder}/{title}.mkv"), title),
            folder
        );
        assert_eq!(canonical_job_path(&folder, title), folder);
        let second = format!("/downloads/complete/ryokan/{title}.12");
        assert_eq!(canonical_job_path(&second, title), second);
        // Not a suffix SAB writes: the bare complete-dir rule stands.
        assert_eq!(
            canonical_job_path("/downloads/complete/ryokan/Other.1", title),
            format!("/downloads/complete/ryokan/Other.1/{title}")
        );
    }

    /// A Sorter for the category, with the series string of SABnzbd's own
    /// page: `storage` is the renamed file, or the season folder once that
    /// holds more than one.
    #[test]
    fn canonical_job_path_of_a_sorted_file_is_the_file() {
        let title = "[SubsPlease] Kusuriya no Hitorigoto - 07 (1080p) [1CD005C2]";
        let season = "/downloads/complete/anime/Kusuriya No Hitorigoto/Season 1";
        let file = format!("{season}/Kusuriya No Hitorigoto - S01E07 -.mkv");
        assert_eq!(canonical_job_path(&file, title), file);
        // Whose files these are can't be told, so no folder that exists.
        assert_eq!(
            canonical_job_path(season, title),
            format!("{season}/{title}")
        );
    }

    /// A category whose Folder ends in `*` makes no job folder.
    #[test]
    fn canonical_job_path_of_a_file_in_the_category_folder_is_the_file() {
        let title = "[SubsPlease] Kusuriya no Hitorigoto - 09 (1080p) [B53F460B]";
        let file = format!("/downloads/complete/anime/{title}.mkv");
        assert_eq!(canonical_job_path(&file, title), file);
    }

    #[test]
    fn canonical_job_path_of_a_job_named_like_its_file_is_the_folder() {
        let title = "[Group] Show Title - 11.mkv";
        assert_eq!(
            canonical_job_path(&format!("/downloads/complete/{title}/{title}"), title),
            format!("/downloads/complete/{title}")
        );
        assert_eq!(
            canonical_job_path(&format!("/downloads/complete/{title}"), title),
            format!("/downloads/complete/{title}")
        );
    }

    /// What a delete may go by: the job's one folder, or the video SAB
    /// names in a folder that is not the job's.
    #[test]
    fn reported_output_is_only_what_is_surely_the_jobs() {
        use Reported::*;
        let video = "[Group] Show - 05.mkv";
        let cases: [(&str, &str, Reported, &str); 13] = [
            ("/c/anime/Job", "Job", Folder, "/c/anime/Job"),
            ("/c/anime/Job/", "Job", Folder, "/c/anime/Job"),
            ("/c/anime/Job.1/a.mkv", "Job", Folder, "/c/anime/Job.1"),
            // Named after its video, with and without other files.
            (
                "/c/anime/[Group] Show - 05.mkv/[Group] Show - 05.mkv",
                video,
                Folder,
                "/c/anime/[Group] Show - 05.mkv",
            ),
            (
                "/c/anime/[Group] Show - 05.mkv",
                video,
                Folder,
                "/c/anime/[Group] Show - 05.mkv",
            ),
            (
                "/c/tv/Show/Season 1/Show - S01E05.mkv",
                "Job",
                Video,
                "/c/tv/Show/Season 1/Show - S01E05.mkv",
            ),
            ("/c/tv/Show/Season 1", "Job", Unclear, "/c/tv/Show/Season 1"),
            ("/c/anime/anime/a.mkv", "anime", Unclear, "/c/anime"),
            ("/c/anime/anime", "anime", Unclear, "/c/anime"),
            // The category makes no job folders.
            ("/c/anime/a.mkv", "anime", Unclear, "/c/anime"),
            ("/c/anime/Job/Job", "Job", Unclear, "/c/anime/Job"),
            // A job with no name.
            ("/c/anime/", "", Unclear, "/c/anime"),
            ("/c/anime/a.mkv", " ", Unclear, "/c/anime/a.mkv"),
        ];
        for (storage, title, reported, path) in cases {
            assert_eq!(
                reported_output(storage, title, "anime"),
                (reported, std::path::Path::new(path)),
                "{storage}"
            );
        }
    }

    /// A title that is a file name gives the job folder and the one file
    /// in it the same name. The folder is the job's, never the file.
    #[test]
    fn canonical_job_path_of_a_title_that_is_a_file_name_is_its_folder() {
        for title in [
            "[Group] Show Title - 02 (1080p) [A0B0C00B].mkv",
            "[Group] Show Title - 02 (1080p) [A0B0C00B].MP4",
        ] {
            let folder = format!("/downloads/complete/ryokan/{title}");
            let second = format!("{folder}.1");
            for folder in [folder, second] {
                assert_eq!(
                    canonical_job_path(&format!("{folder}/{title}"), title),
                    folder
                );
                assert_eq!(
                    canonical_job_path(&format!("{folder}/a1b2c3.mkv"), title),
                    folder
                );
                // Several files: SABnzbd gives the folder itself.
                assert_eq!(canonical_job_path(&folder, title), folder);
            }
        }
    }

    /// Without a video extension the last part is a folder.
    #[test]
    fn canonical_job_path_keeps_a_title_named_folder_inside_the_job_folder() {
        let storage = "/downloads/complete/MyJob.S01/MyJob.S01";
        assert_eq!(canonical_job_path(storage, "MyJob.S01"), storage);
    }

    #[test]
    fn canonical_job_path_handles_empty_inputs() {
        assert_eq!(canonical_job_path("", "MyJob"), "");
        assert_eq!(
            canonical_job_path("/downloads/complete", ""),
            "/downloads/complete"
        );
    }

    #[test]
    fn parse_percentage_handles_int_string() {
        assert_eq!(parse_percentage("0"), 0.0);
        assert_eq!(parse_percentage("47"), 0.47);
        assert_eq!(parse_percentage("100"), 1.0);
        assert_eq!(parse_percentage(""), 0.0);
    }

    #[test]
    fn parse_percentage_clamps_above_100() {
        assert_eq!(parse_percentage("150"), 1.0);
    }

    #[test]
    fn parse_speed_bytes_converts_kib_to_bytes() {
        assert_eq!(parse_speed_bytes("1024"), 1024 * 1024);
        assert_eq!(parse_speed_bytes("0"), 0);
        assert_eq!(parse_speed_bytes(""), 0);
    }

    #[test]
    fn parse_eta_seconds_handles_h_mm_ss() {
        assert_eq!(parse_eta_seconds("0:00:00"), 0);
        assert_eq!(parse_eta_seconds("0:01:30"), 90);
        assert_eq!(parse_eta_seconds("2:30:00"), 9000);
        assert_eq!(parse_eta_seconds("unknown"), 0);
        assert_eq!(parse_eta_seconds(""), 0);
    }

    #[test]
    fn map_state_routes_known_strings_through_the_normalized_enum() {
        assert_eq!(
            SabClient::map_state("Downloading", false),
            DownloadItemState::Downloading
        );
        assert_eq!(
            SabClient::map_state("Queued", false),
            DownloadItemState::DownloadingQueued
        );
        assert_eq!(
            SabClient::map_state("Paused", false),
            DownloadItemState::Paused
        );
        assert_eq!(
            SabClient::map_state("Verifying", false),
            DownloadItemState::CheckingDownload
        );
        assert_eq!(
            SabClient::map_state("Completed", true),
            DownloadItemState::PausedComplete
        );
        assert_eq!(
            SabClient::map_state("Failed", true),
            DownloadItemState::Errored
        );
    }

    /// Every text of every language SABnzbd ships, as its catalogs have it.
    #[test]
    fn only_a_message_that_blames_the_release_reads_as_one() {
        let texts = |list: &[messages::Message]| -> Vec<String> {
            list.iter()
                .flat_map(|(english, translated)| std::iter::once(english).chain(*translated))
                .map(|text| text.replace("%s", "[Group] Show Title - 05.part07.rar"))
                .collect()
        };
        for message in texts(messages::RELEASE_AT_FAULT) {
            assert!(blames_the_release(&message), "{message}");
        }
        for message in texts(messages::LOCAL_FAILURES) {
            assert!(!blames_the_release(&message), "{message}");
            // unrar's own line, which SABnzbd adds to some of them.
            let quoted = format!("{message} in the file 05.mkv");
            assert!(!blames_the_release(&quoted), "{quoted}");
        }
    }

    #[test]
    fn sonarr_impl_name_is_sabnzbd() {
        let c = SabClient::new("http://localhost:8080", "", "key", "");
        assert_eq!(c.sonarr_impl_name(), "Sabnzbd");
    }

    #[test]
    fn map_state_unknown_history_status_waits_instead_of_failing() {
        // Errored blocklists; only SAB's own "Failed" earns it.
        assert_eq!(
            SabClient::map_state("Something New", true),
            DownloadItemState::PausedComplete
        );
        assert!(SabClient::map_state("Something New", true).is_complete());
        assert_eq!(
            SabClient::map_state("Failed", true),
            DownloadItemState::Errored
        );
    }

    /// Live smoke against a real SAB; needs `RYOKAN_SAB_E2E=1` and
    /// `RYOKAN_SAB_API_KEY`.
    #[tokio::test]
    #[ignore]
    async fn live_smoke() {
        if std::env::var("RYOKAN_SAB_E2E").as_deref() != Ok("1") {
            return;
        }
        let url =
            std::env::var("RYOKAN_SAB_URL").unwrap_or_else(|_| "http://127.0.0.1:8085".to_string());
        let key = std::env::var("RYOKAN_SAB_API_KEY")
            .expect("RYOKAN_SAB_API_KEY must be set for live smoke");
        let cat = std::env::var("RYOKAN_SAB_CAT").unwrap_or_else(|_| "anime".to_string());
        let client = SabClient::new(&url, "", &key, &cat);
        let version = client.test().await.expect("test() must succeed");
        eprintln!("connected: {version}");
        let items = client
            .list_scoped()
            .await
            .expect("list_scoped must succeed");
        eprintln!("scoped items: {}", items.len());
    }
}
