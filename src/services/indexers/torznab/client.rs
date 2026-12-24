//! `TorznabIndexer`: the HTTP client and [`Indexer`] impl. Each owns its
//! own `reqwest::Client`, so the row's timeout applies, and shares no
//! state with the others.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use reqwest::Client;

use super::super::{
    DEFAULT_REQUEST_TIMEOUT_SECS, Indexer, IndexerCaps, Release, SearchQuery, TORZNAB_CAT_ANIME,
};
use super::parser::{TorznabError, item_count, parse_caps_response, parse_search_response};
use crate::models::indexers as model;

/// [`Indexer`] for any torznab / newznab endpoint (Prowlarr, Jackett, a
/// native indexer): the wire format is the same.
pub struct TorznabIndexer {
    id: i64,
    name: String,
    /// `torznab` or `newznab`.
    kind: String,
    /// Opaque base URL as pasted (ending in `/api`). Only `?t=...` is
    /// appended; never parse or rebuild it.
    base_url: String,
    api_key: String,
    priority: i32,
    is_private_tracker: bool,
    /// Releases below it are dropped before scoring. `0` disables it.
    min_seeders: i32,
    /// The `download_clients` pin; `None` uses the default.
    download_client_id: Option<i64>,
    /// Category ids from the stored caps, else from this client's own
    /// [`caps`](Indexer::caps) answer. Empty until either.
    known_categories: RwLock<Vec<i32>>,
    /// The user's per-indexer override; sent as written when set.
    configured_categories: Vec<i32>,
    http: Client,
}

impl TorznabIndexer {
    /// Fails on an empty URL or a client that can't build.
    pub fn from_row(row: &model::Indexer) -> Result<Self, String> {
        if row.url.trim().is_empty() {
            return Err(format!("indexer #{} has empty URL", row.id));
        }
        let timeout_secs = row
            .request_timeout_secs
            .map(|n| n as u64)
            .or_else(default_timeout_from_env)
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
        let http = Client::builder()
            .user_agent("Ryokan/0.1")
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| format!("reqwest client build failed: {}", e.without_url()))?;
        Ok(Self {
            id: row.id,
            name: row.name.clone(),
            kind: row.kind.clone(),
            base_url: row.url.trim_end_matches('/').to_string(),
            api_key: row.api_key.trim().to_string(),
            priority: row.priority,
            is_private_tracker: row.is_private_tracker,
            min_seeders: row.min_seeders,
            download_client_id: row.download_client_id,
            known_categories: RwLock::new(super::super::known_category_ids(&row.caps_json)),
            configured_categories: row.category_list(),
            http,
        })
    }

    pub fn from_row_arc(row: &model::Indexer) -> Result<Arc<dyn Indexer>, String> {
        Self::from_row(row).map(|i| Arc::new(i) as Arc<dyn Indexer>)
    }

    fn build_url(&self, function: &str, query: &[(&str, String)]) -> String {
        let mut url = format!("{}?t={}", self.base_url, urlencoding::encode(function));
        if !self.api_key.is_empty() {
            url.push_str(&format!("&apikey={}", urlencoding::encode(&self.api_key)));
        }
        for (key, value) in query {
            url.push('&');
            url.push_str(&urlencoding::encode(key));
            url.push('=');
            url.push_str(&urlencoding::encode(value));
        }
        url
    }

    /// The refusal of a request while the indexer's 429 cooldown runs.
    fn not_cooling_down(&self) -> Result<(), String> {
        match super::super::cooldown::remaining(self.id) {
            Some(remaining) => Err(format!(
                "Indexer rate-limited (cooldown {}s remaining)",
                remaining.as_secs()
            )),
            None => Ok(()),
        }
    }

    /// GET the body, read up to `cap` bytes, in the indexer's turn
    /// (`pacing`). Refuses while the indexer's 429 cooldown runs, stamps a
    /// new one on a 429, and turns a non-200 into an error. `<error>`
    /// bodies on a 200 are the parser's.
    async fn fetch(&self, url: &str, cap: usize) -> Result<String, String> {
        self.not_cooling_down()?;
        let _turn = super::super::pacing::turn(self.id).await;
        // A request ahead of this one may have earned a 429 meanwhile.
        self.not_cooling_down()?;
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("indexer request failed: {}", e.without_url()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            // Retry-After in seconds; missing or a date gets the default.
            let retry = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            super::super::cooldown::record_429(self.id, retry);
            // Only an excerpt is shown, so only an excerpt is read.
            let body_excerpt = read_excerpt(resp).await;
            return Err(format!(
                "Indexer rate-limited (429); retry_after={:?}s; body: {}",
                retry,
                truncate_body(&body_excerpt)
            ));
        }
        if !status.is_success() {
            // Prowlarr answers a bad key with 401 before the torznab
            // layer.
            let body = read_excerpt(resp).await;
            return Err(format!(
                "Indexer returned HTTP {}: {}",
                status,
                truncate_body(&body)
            ));
        }
        // A misbehaving indexer behind Prowlarr can return its whole
        // archive for an empty `q`: the cap makes that an error, not an
        // OOM.
        let body = crate::services::http_body::read_capped(resp, cap)
            .await
            .map_err(|e| format!("indexer {e}"))?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Drop releases known to have fewer than `min_seeders`. One whose
    /// count the indexer doesn't report is kept, as Sonarr does: a blank
    /// field saves as 1, and such an indexer would look empty. Never on a
    /// newznab row (the dialog hides the field for newznab).
    fn apply_min_seeders(&self, releases: Vec<Release>) -> Vec<Release> {
        if self.min_seeders <= 0 || self.kind == crate::models::indexers::KIND_NEWZNAB {
            return releases;
        }
        releases
            .into_iter()
            .filter(|r| r.seeders.is_none_or(|n| n >= self.min_seeders))
            .collect()
    }
}

#[async_trait::async_trait]
impl Indexer for TorznabIndexer {
    fn id(&self) -> i64 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn kind(&self) -> &str {
        &self.kind
    }
    fn priority(&self) -> i32 {
        self.priority
    }
    fn is_private_tracker(&self) -> bool {
        self.is_private_tracker
    }
    fn download_client_id(&self) -> Option<i64> {
        self.download_client_id
    }
    fn is_searched(&self) -> bool {
        // Whatever is asked for: the fallback alone can come up empty.
        !self.configured_categories.is_empty()
            || !super::super::resolve_request_categories(
                &[TORZNAB_CAT_ANIME],
                &self.known_categories.read().unwrap(),
            )
            .is_empty()
    }

    async fn caps(&self) -> Result<IndexerCaps, String> {
        let url = self.build_url("caps", &[]);
        let body = self.fetch(&url, CAPS_BODY_CAP).await?;
        let caps = tokio::task::spawn_blocking(move || parse_caps_response(&body))
            .await
            .map_err(|e| format!("indexer caps parse failed: {e}"))??;
        *self.known_categories.write().unwrap() = super::super::caps_category_ids(&caps);
        Ok(caps)
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Release>, String> {
        Ok(self.search_counted(query).await?.0)
    }

    async fn search_counted(&self, query: &SearchQuery) -> Result<(Vec<Release>, usize), String> {
        let mut params: Vec<(&str, String)> = Vec::new();
        if !query.q.is_empty() {
            params.push(("q", query.q.clone()));
        }
        let requested = if query.categories.is_empty() {
            vec![TORZNAB_CAT_ANIME]
        } else {
            query.categories.clone()
        };
        let cats = if self.configured_categories.is_empty() {
            super::super::resolve_request_categories(
                &requested,
                &self.known_categories.read().unwrap(),
            )
        } else {
            self.configured_categories.clone()
        };
        if cats != requested {
            tracing::debug!(
                "indexer {}: asking for categories {:?} instead of {:?} (caps)",
                self.name,
                cats,
                requested
            );
        }
        // Nothing it lists can hold video (`resolve_request_categories`).
        // An answer with no releases, not a failed search.
        if cats.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let cat_csv = cats
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        params.push(("cat", cat_csv));
        if let Some(limit) = query.limit {
            params.push(("limit", limit.to_string()));
        }
        if let Some(offset) = query.offset {
            params.push(("offset", offset.to_string()));
        }

        let url = self.build_url("tvsearch", &params);
        let body = self.fetch(&url, SEARCH_BODY_CAP).await?;
        // A full page is ~15 ms of parsing in a release build.
        let (id, priority) = (self.id, self.priority);
        let (name, kind) = (self.name.clone(), self.kind.clone());
        let (parsed, answered) = tokio::task::spawn_blocking(move || {
            parse_search_response(&body, &kind, id, priority, &name)
                .map(|parsed| (parsed, item_count(&body)))
        })
        .await
        .map_err(|e| format!("indexer response parse failed: {e}"))??;
        let mut releases = match parsed {
            Ok(rs) => rs,
            Err(e) => return Err(format_torznab_error(&e)),
        };
        // An item that names no category is under one that was asked for.
        for release in &mut releases {
            if release.categories.is_empty() {
                release.categories.clone_from(&cats);
            }
        }
        Ok((self.apply_min_seeders(releases), answered))
    }
}

/// A [`TorznabError`] as a message, with the protocol's code class.
fn format_torznab_error(err: &TorznabError) -> String {
    let category = match err.code {
        100 | 101 => "credentials",
        102 => "permissions",
        200 | 201 => "parameter",
        202 | 203 => "function",
        300 => "missing",
        900 => "server",
        910 => "disabled",
        _ => "other",
    };
    format!(
        "Indexer error code {} ({}): {}",
        err.code, category, err.description
    )
}

/// Largest search response read. Far above a real page (1,000 items
/// is ~650 KB), far below a memory problem on a small host.
const SEARCH_BODY_CAP: usize = 10 * 1024 * 1024;

/// Largest caps response read. Prowlarr's is a few KB; Jackett's
/// aggregate with every tracker's own categories stays well under 1 MB.
const CAPS_BODY_CAP: usize = 2 * 1024 * 1024;

/// An error or 429 body is shown as a 240-character excerpt; nothing
/// past this is read.
const ERROR_BODY_CAP: usize = 16 * 1024;

/// The first [`ERROR_BODY_CAP`] bytes of an error body, for the
/// excerpt. Stops reading there rather than failing, so a long proxy
/// error page still shows its start.
async fn read_excerpt(mut resp: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < ERROR_BODY_CAP {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = ERROR_BODY_CAP - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

fn truncate_body(s: &str) -> String {
    const MAX_CHARS: usize = 240;
    let mut iter = s.chars();
    let prefix: String = iter.by_ref().take(MAX_CHARS).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn default_timeout_from_env() -> Option<u64> {
    // The form's range: 0 would time out every search, a huge value
    // would hold the search loop for hours.
    std::env::var("RYOKAN_INDEXER_DEFAULT_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=600).contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row() -> model::Indexer {
        model::Indexer {
            id: 7,
            name: "Test".to_string(),
            kind: model::KIND_TORZNAB.to_string(),
            url: "https://prowlarr.local/1/api".to_string(),
            api_key: "secret".to_string(),
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 1,
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn from_row_rejects_empty_url() {
        let mut row = sample_row();
        row.url = String::new();
        assert!(TorznabIndexer::from_row(&row).is_err());
    }

    #[test]
    fn from_row_trims_trailing_slash_on_base_url() {
        let mut row = sample_row();
        row.url = "https://prowlarr.local/1/api/".to_string();
        let idx = TorznabIndexer::from_row(&row).expect("must build");
        assert_eq!(idx.base_url, "https://prowlarr.local/1/api");
    }

    #[test]
    fn build_url_appends_apikey_and_function() {
        let idx = TorznabIndexer::from_row(&sample_row()).unwrap();
        let url = idx.build_url("caps", &[]);
        assert!(
            url.starts_with("https://prowlarr.local/1/api?t=caps"),
            "wrong shape: {url}"
        );
        assert!(url.contains("&apikey=secret"));
    }

    #[test]
    fn build_url_omits_apikey_when_empty() {
        // Prowlarr would 401 an empty `apikey=`.
        let mut row = sample_row();
        row.api_key = String::new();
        let idx = TorznabIndexer::from_row(&row).unwrap();
        let url = idx.build_url("caps", &[]);
        assert!(!url.contains("apikey="), "must omit empty apikey: {url}");
    }

    #[test]
    fn build_url_url_encodes_query_values() {
        let idx = TorznabIndexer::from_row(&sample_row()).unwrap();
        let url = idx.build_url(
            "tvsearch",
            &[("q", "Show with spaces & ampersand".to_string())],
        );
        assert!(
            url.contains("Show%20with%20spaces%20%26%20ampersand"),
            "url: {url}"
        );
    }

    #[test]
    fn build_url_passes_multiple_query_params_in_order() {
        let idx = TorznabIndexer::from_row(&sample_row()).unwrap();
        let url = idx.build_url(
            "tvsearch",
            &[
                ("q", "test".to_string()),
                ("cat", "5070".to_string()),
                ("limit", "10".to_string()),
            ],
        );
        assert!(url.contains("&q=test"));
        assert!(url.contains("&cat=5070"));
        assert!(url.contains("&limit=10"));
    }

    #[test]
    fn apply_min_seeders_filters_below_threshold() {
        let mut row = sample_row();
        row.min_seeders = 5;
        let idx = TorznabIndexer::from_row(&row).unwrap();
        let releases = vec![
            sample_release(10),
            sample_release(4),
            sample_release(5), // exactly at the floor — kept
            sample_release(0),
        ];
        let filtered = idx.apply_min_seeders(releases);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|r| r.seeders >= Some(5)));
    }

    #[test]
    fn apply_min_seeders_leaves_usenet_alone() {
        // A newznab item has no seeders to count, whatever it says, and
        // the floor a blank field saves is 1.
        let mut row = sample_row();
        row.kind = crate::models::indexers::KIND_NEWZNAB.to_string();
        row.min_seeders = 1;
        let idx = TorznabIndexer::from_row(&row).unwrap();
        let kept = idx.apply_min_seeders(vec![sample_release(0), sample_release(0)]);
        assert_eq!(kept.len(), 2, "usenet items are not judged by seeders");

        // The same floor on a torrent row still drops them.
        row.kind = crate::models::indexers::KIND_TORZNAB.to_string();
        let idx = TorznabIndexer::from_row(&row).unwrap();
        let kept = idx.apply_min_seeders(vec![sample_release(0), sample_release(3)]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].seeders, Some(3));
    }

    #[test]
    fn apply_min_seeders_zero_disables_filter() {
        let mut row = sample_row();
        row.min_seeders = 0;
        let idx = TorznabIndexer::from_row(&row).unwrap();
        let releases = vec![sample_release(0), sample_release(5)];
        let kept = idx.apply_min_seeders(releases);
        assert_eq!(kept.len(), 2, "min_seeders=0 keeps everything");
    }

    fn sample_release(seeders: i32) -> Release {
        Release {
            usenet: false,
            indexer_id: 7,
            indexer_priority: 25,
            indexer_name: "TestIndexer".to_string(),
            title: "Show".to_string(),
            guid: "g".to_string(),
            link: String::new(),
            magnet: String::new(),
            publish_date: 0,
            size_bytes: 0,
            seeders: Some(seeders),
            leechers: 0,
            info_hash: String::new(),
            categories: Vec::new(),
            download_volume_factor: None,
            upload_volume_factor: None,
            extra: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn format_torznab_error_categorizes_codes() {
        assert!(
            format_torznab_error(&TorznabError {
                code: 100,
                description: "bad key".to_string()
            })
            .contains("credentials")
        );
        assert!(
            format_torznab_error(&TorznabError {
                code: 200,
                description: "missing q".to_string()
            })
            .contains("parameter")
        );
        assert!(
            format_torznab_error(&TorznabError {
                code: 999,
                description: "unknown".to_string()
            })
            .contains("other")
        );
        assert!(
            format_torznab_error(&TorznabError {
                code: 910,
                description: "API disabled".to_string()
            })
            .contains("disabled")
        );
        assert!(
            format_torznab_error(&TorznabError {
                code: 102,
                description: "permissions".to_string()
            })
            .contains("permissions")
        );
        assert!(
            format_torznab_error(&TorznabError {
                code: 300,
                description: "no such item".to_string()
            })
            .contains("missing")
        );
    }
}
