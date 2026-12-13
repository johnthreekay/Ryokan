use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

/// Shared reqwest client for artwork downloads. cache_image runs once
/// per cover/banner/relation-card import — many in a row when the
/// metadata sweep refreshes a series — and previously rebuilt the TLS
/// pool every call. Timeouts (10s connect, 30s overall) bound a hung
/// CDN connection so it can't pin a pool slot waiting for TCP keepalive.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("building the artwork reqwest client should not fail")
});

use crate::models::artwork_cache;

fn sanitize_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Largest artwork Ryokan downloads. Covers and banners are well under
/// 2 MB; the URL comes from a metadata provider, so the cap is what stops
/// a hostile one from making Ryokan buffer an unbounded body.
const ARTWORK_BODY_CAP: usize = 20 << 20;

/// The image type `bytes` actually holds, read from its magic number, or
/// `None` when it is none of the formats artwork is shown in. Artwork is
/// stored and served under this type, never the upstream `Content-Type`:
/// a provider URL answering `text/html` was otherwise cached and served
/// back from Ryokan's own origin as a page.
pub fn sniff_image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(&bytes[8..12], b"avif" | b"avis")
    {
        Some("image/avif")
    } else {
        None
    }
}

fn extension_for(content_type: &str, url: &str) -> &'static str {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("avif") {
        "avif"
    } else if ct.contains("png") || url.ends_with(".png") {
        "png"
    } else if ct.contains("webp") || url.ends_with(".webp") {
        "webp"
    } else if ct.contains("gif") || url.ends_with(".gif") {
        "gif"
    } else {
        "jpg"
    }
}

fn blob_filename(blob_hash: &str, content_type: &str, source_url: &str) -> String {
    format!("{}.{}", blob_hash, extension_for(content_type, source_url))
}

/// Artwork blob cache root: `RYOKAN_MEDIA_CACHE_DIR`, else
/// `<data dir>/cache/artwork` (`services::paths`, #259).
pub fn media_cache_dir() -> PathBuf {
    let base =
        crate::services::paths::override_or_data_path("RYOKAN_MEDIA_CACHE_DIR", "cache/artwork");
    // Always store absolute paths. Older builds wrote the relative
    // default ("data/cache/artwork/blobs/<hash>.jpg") straight into
    // image_blobs.local_path; those rows then break whenever the
    // process CWD changes (e.g. a Docker image that later adds
    // WORKDIR or sets RYOKAN_MEDIA_CACHE_DIR). Canonicalizing here
    // means every new write records an absolute path regardless of
    // how the env is configured.
    std::path::absolute(&base).unwrap_or(base)
}

/// Where the blob `local_path` names actually lives: the cache's
/// `blobs/` directory plus the stored file name, never the stored
/// directory. `local_path` comes from the database, and a restored
/// database could name any file (`/dev/zero`, the data dir's
/// `.ryokan-key`) to be served at `/media/art`, copied into the library
/// as a poster, or unlinked by the orphan cleanup.
///
/// Also covers rows that still name an old place: `local_path` is
/// absolute, so a moved data directory (#259: `/data` to `/config`) or a
/// restore onto another layout leaves it pointing there. Blob file names
/// are content-addressed, so the file of that name under the current
/// root is the same image.
pub fn blob_path_in_cache(stored: &str) -> Option<PathBuf> {
    Some(
        media_cache_dir()
            .join("blobs")
            .join(Path::new(stored).file_name()?),
    )
}

pub fn local_url(cache_key: &str, last_write: i64) -> String {
    format!("/media/art/{}?v={}", cache_key, last_write)
}

/// The anime an artwork cache key names: the AniList id when there is
/// one, the MAL id for a MAL-sourced entry. MAL first gave two AniList
/// entries that share a MAL id (#292: Steel Ball Run's stages, MAL
/// 61469) one cover.
pub fn canonical_identity_key(provider_id: i64, mal_id: Option<i64>) -> String {
    if provider_id > 0 {
        format!("al-{}", provider_id)
    } else if let Some(mid) = mal_id.filter(|mid| *mid > 0) {
        format!("mal-{}", mid)
    } else {
        format!("prov-{}", provider_id)
    }
}

pub fn series_relation_cover_key(
    series_id: i64,
    related_provider_id: i64,
    related_mal_id: Option<i64>,
) -> String {
    format!(
        "series-{}-relation-{}-cover",
        series_id,
        canonical_identity_key(related_provider_id, related_mal_id)
    )
}

pub fn provider_cover_key(provider_id: i64, mal_id: Option<i64>) -> String {
    format!(
        "provider-{}-cover",
        canonical_identity_key(provider_id, mal_id)
    )
}

pub fn provider_banner_key(provider_id: i64, mal_id: Option<i64>) -> String {
    format!(
        "provider-{}-banner",
        canonical_identity_key(provider_id, mal_id)
    )
}

pub async fn first_cached_url(db: &SqlitePool, cache_keys: &[String], source_url: &str) -> String {
    for key in cache_keys {
        if let Ok(Some(url)) = artwork_cache::get_local_url(db, key).await {
            return url;
        }
    }
    source_url.to_string()
}

/// A reference written, or confirmed by its host, is not asked about
/// again for at least this long. A refresh run again soon after (by
/// hand, or after a restart) and repeat views of an entry's page then
/// ask nothing, while half the sweep's 12 hours still lets every sweep
/// ask once.
const CHECKED_RECENTLY_SECS: i64 = 6 * 60 * 60;

/// The longest a host's own word on freshness is taken for. AniList's
/// image host calls an image fresh for a month and Kitsu's for a year;
/// a week is the longest an image replaced behind an unchanged URL goes
/// unnoticed (the owner's choice). "Rebuild metadata cache" asks again
/// at once (`artwork_cache::ask_again_for_series`).
const FRESH_MAX_SECS: i64 = 7 * 24 * 60 * 60;

// `artwork_cache::cleanup_orphans` takes a provider's artwork that was
// not written or confirmed for `PROVIDER_REF_MAX_AGE_DAYS` as unused,
// and a reference inside its unasked time is neither written nor
// confirmed. The two windows have to stay well apart.
const _: () = assert!(FRESH_MAX_SECS * 2 < artwork_cache::PROVIDER_REF_MAX_AGE_DAYS * 86_400);

/// The longest `ETag` or `Last-Modified` kept. A real one is a few
/// dozen characters; anything longer is not worth sending back.
const VALIDATOR_MAX_LEN: usize = 512;

/// A response's validator header as it can be stored and sent back.
fn validator(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= VALIDATOR_MAX_LEN)
        .unwrap_or_default()
        .to_string()
}

/// A number of seconds out of a header value. Digits only; one too
/// large to hold counts as the largest.
fn header_seconds(value: &str) -> Option<u64> {
    let value = value.trim().trim_matches('"');
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(value.parse().unwrap_or(u64::MAX))
}

/// How long a response says its image stays fresh, in seconds, at most
/// `FRESH_MAX_SECS`: its `Cache-Control: max-age` less the `Age` a CDN
/// had already held it for (AniList's images arrive up to four weeks
/// old). Zero when the header is missing, says `no-cache` or `no-store`,
/// or gives a `max-age` that is not a number. `s-maxage` is addressed
/// to shared caches and is not read.
fn fresh_secs(cache_control: Option<&str>, age: Option<&str>) -> i64 {
    let mut max_age = None;
    for directive in cache_control.unwrap_or_default().split(',') {
        let (name, value) = match directive.split_once('=') {
            Some((name, value)) => (name.trim(), value),
            None => (directive.trim(), ""),
        };
        if name.eq_ignore_ascii_case("no-cache") || name.eq_ignore_ascii_case("no-store") {
            return 0;
        }
        if name.eq_ignore_ascii_case("max-age") && max_age.is_none() {
            max_age = Some(header_seconds(value).unwrap_or(0));
        }
    }
    // Of an `Age` that is a list, the first member counts.
    let age = age
        .and_then(|a| a.split(',').next())
        .and_then(header_seconds)
        .unwrap_or(0);
    max_age
        .unwrap_or(0)
        .saturating_sub(age)
        .min(FRESH_MAX_SECS as u64) as i64
}

/// How long from now the host of an image it just sent or confirmed is
/// not asked again: the time it called the image fresh for, and never
/// less than `CHECKED_RECENTLY_SECS`.
fn unasked_secs(resp: &reqwest::Response) -> i64 {
    // Every `Cache-Control` line counts: a `no-cache` can arrive on a
    // line of its own (nginx's `expires` beside an `add_header`). One
    // that cannot be read could be that line.
    let mut cache_control = Vec::new();
    for line in resp.headers().get_all(reqwest::header::CACHE_CONTROL) {
        match line.to_str() {
            Ok(line) => cache_control.push(line),
            Err(_) => return CHECKED_RECENTLY_SECS,
        }
    }
    let age = resp
        .headers()
        .get(reqwest::header::AGE)
        .and_then(|v| v.to_str().ok());
    fresh_secs(Some(&cache_control.join(",")), age).max(CHECKED_RECENTLY_SECS)
}

/// Caches the image at `source_url` under `cache_key` and returns the
/// URL it is served at.
///
/// The metadata sweep calls this for every cover and banner on every
/// refresh, and it used to download each one again every time. Now a
/// reference to the same URL whose image is still on disk is asked
/// about, not downloaded. No request at all goes out while the host's
/// last answer still calls the image fresh (`unasked_secs`: six hours
/// at least, a week at most). After that the request is a conditional
/// one with the `ETag` / `Last-Modified` the image came with, which a
/// host answers with an empty 304 (AniList's sends `Last-Modified`). A
/// host that sends neither is fetched in full, as before, and so is
/// anything whose URL changed or whose file is gone.
pub async fn cache_image(
    db: &SqlitePool,
    cache_key: &str,
    parent_kind: &str,
    parent_id: Option<i64>,
    image_kind: &str,
    source_url: &str,
) -> Result<Option<String>, String> {
    if source_url.trim().is_empty() {
        return Ok(None);
    }

    let safe_key = sanitize_key(cache_key);
    let known = artwork_cache::get_ref_state(db, &safe_key)
        .await
        .map_err(|e| e.to_string())?;

    // Only a reference to this same URL, whose image is where reads
    // look for it, can stand in for a download.
    let mut held = None;
    if let Some(k) = known.as_ref().filter(|k| k.source_url == source_url) {
        let on_disk = artwork_cache::get_blob_path(db, &k.blob_hash)
            .await
            .map_err(|e| e.to_string())?
            .as_deref()
            .and_then(blob_path_in_cache)
            .is_some_and(|p| p.is_file());
        if on_disk {
            held = Some(k);
        }
    }
    // More time left than is ever stored means the clock was set back
    // since the reference was written: ask.
    if let Some(k) = held
        && (1..=FRESH_MAX_SECS).contains(&k.unasked_secs)
    {
        return Ok(Some(local_url(&safe_key, k.last_write)));
    }

    let mut request = HTTP_CLIENT
        .get(source_url)
        .header("User-Agent", "Ryokan/0.1");
    if let Some(k) = held {
        if !k.etag.is_empty() {
            request = request.header(reqwest::header::IF_NONE_MATCH, k.etag.as_str());
        }
        if !k.last_modified.is_empty() {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, k.last_modified.as_str());
        }
    }
    let resp = request
        .send()
        .await
        .map_err(|e| format!("artwork request failed: {}", e))?;

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED
        && let Some(k) = held
    {
        // Unchanged: nothing to read or write but the time it was
        // confirmed, which the provider age rule goes by
        // (`artwork_cache::cleanup_orphans`), and how long the host
        // need not be asked again.
        artwork_cache::touch_ref(db, &safe_key, unasked_secs(&resp))
            .await
            .map_err(|e| e.to_string())?;
        return Ok(Some(local_url(&safe_key, k.last_write)));
    }

    if !resp.status().is_success() {
        return Err(format!(
            "artwork request failed with HTTP {}",
            resp.status()
        ));
    }

    let etag = validator(&resp, reqwest::header::ETAG);
    let last_modified = validator(&resp, reqwest::header::LAST_MODIFIED);
    let unasked = unasked_secs(&resp);
    let bytes = crate::services::http_body::read_capped(resp, ARTWORK_BODY_CAP)
        .await
        .map_err(|e| format!("artwork body failed: {e}"))?;
    let content_type = sniff_image_type(&bytes)
        .ok_or("artwork is not a JPEG, PNG, GIF, WebP or AVIF image")?
        .to_string();

    let blob_hash = hex::encode(Sha256::digest(&bytes));
    let dir = media_cache_dir().join("blobs");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create artwork dir failed: {}", e))?;

    // Check whether we already have a row for this hash, and if so whether
    // the on-disk file is still where the DB says it is. `has_blob` used to
    // only return a bool; that meant a row with a stale relative path (or
    // a blob file that had been deleted out from under us) would short-
    // circuit the write forever, because the ref row would get refreshed
    // while the broken blob row sat untouched. Self-heal: if the stored
    // path is missing, rewrite the file to the current (absolute) path
    // and upsert_blob so image_blobs is updated in place.
    //
    // "Missing" is judged where reads look (`blob_path_in_cache`), not at
    // the stored path: after the cache dir moved, the old file still sat
    // at the stored path, so the blob was never written under the new
    // root and every `/media/art` request for it 404ed.
    let existing_path = artwork_cache::get_blob_path(db, &blob_hash)
        .await
        .map_err(|e| e.to_string())?;

    let file_is_live = existing_path
        .as_deref()
        .and_then(blob_path_in_cache)
        .is_some_and(|p| p.is_file());

    if !file_is_live {
        let filename = blob_filename(&blob_hash, &content_type, source_url);
        let path = dir.join(&filename);
        if !path.exists() {
            std::fs::write(&path, &bytes).map_err(|e| format!("write artwork failed: {}", e))?;
        }
        artwork_cache::upsert_blob(
            db,
            &blob_hash,
            &path.to_string_lossy(),
            &content_type,
            bytes.len() as i64,
        )
        .await
        .map_err(|e| e.to_string())?;
    }

    // `/media/art` is served immutable under `?v=<last_write>`, so a new
    // stamp makes every browser download the image again. Keep it when
    // the reference already names this blob and its file was there; the
    // fetch itself still runs, since a provider can replace the image
    // behind an unchanged URL.
    let kept = known
        .as_ref()
        .filter(|k| file_is_live && k.blob_hash == blob_hash)
        .map(|k| k.last_write);
    let last_write = kept.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    });
    if let Err(e) = artwork_cache::upsert_ref(
        db,
        artwork_cache::RefUpsert {
            cache_key: &safe_key,
            parent_kind,
            parent_id,
            image_kind,
            source_url,
            blob_hash: &blob_hash,
            last_write,
            etag: &etag,
            last_modified: &last_modified,
            unasked_secs: unasked,
        },
    )
    .await
    {
        // The callers drop this function's error, which is nearly
        // always a provider's image host not answering. A reference
        // the database refuses is a different thing: the image is on
        // disk by now, nothing points at it, and the next refresh
        // downloads it again. That went unseen for provider artwork
        // (a foreign key), so it is said, once an hour.
        if crate::services::logger::first_in_window(
            "artwork-reference-not-saved",
            std::time::Duration::from_secs(3600),
        ) {
            crate::services::logger::warn(
                db,
                crate::models::log::LogCategory::Media,
                "Artwork reference not saved",
                &format!("{safe_key}: {e}"),
            )
            .await;
        }
        return Err(e.to_string());
    }

    Ok(Some(local_url(&safe_key, last_write)))
}

pub async fn cache_series_detail_artwork(
    db: &SqlitePool,
    series_id: i64,
    detail: &crate::services::anilist::AnimeDetail,
) {
    let _ = cache_image(
        db,
        &format!("series-{}-cover", series_id),
        "series",
        Some(series_id),
        "cover",
        &detail.cover_url,
    )
    .await;
    let _ = cache_image(
        db,
        &format!("series-{}-banner", series_id),
        "series",
        Some(series_id),
        "banner",
        &detail.banner_url,
    )
    .await;
}

pub async fn cache_relation_artwork(
    db: &SqlitePool,
    series_id: i64,
    related_provider_id: i64,
    related_mal_id: Option<i64>,
    source_url: &str,
) {
    let _ = cache_image(
        db,
        &series_relation_cover_key(series_id, related_provider_id, related_mal_id),
        "series_relation",
        Some(series_id),
        "cover",
        source_url,
    )
    .await;
}

/// A provider entry's own cover and banner, found by key alone: the
/// series page of an entry outside the library reads them, and so does
/// every relation card that names the entry. They have no parent
/// (`artwork_cache::SERIES_PARENT_KINDS`) and are dropped by age.
///
/// There is deliberately no per-relation copy under the provider
/// (`provider-<id>-relation-<id>-cover`): the sweep used to download
/// one for every relation of every entry in a tree, and nothing has
/// ever read that key. The tree walk no longer caches these either (21
/// MB for one large franchise); the entry's page does, when it is
/// viewed ([`cache_provider_images_on_view`]).
async fn cache_provider_images(
    db: &SqlitePool,
    provider_id: i64,
    mal_id: Option<i64>,
    cover_url: &str,
    banner_url: &str,
) {
    let _ = cache_image(
        db,
        &provider_cover_key(provider_id, mal_id),
        "provider",
        None,
        "cover",
        cover_url,
    )
    .await;
    let _ = cache_image(
        db,
        &provider_banner_key(provider_id, mal_id),
        "provider",
        None,
        "banner",
        banner_url,
    )
    .await;
}

/// Most entries whose artwork page views are caching at once.
const ON_VIEW_MAX: usize = 64;

/// Entries whose on-view artwork task is running, by provider id.
static ON_VIEW_IN_FLIGHT: LazyLock<InFlight> = LazyLock::new(|| InFlight::new(ON_VIEW_MAX));

/// A bounded set of ids with work running: an id is in it from a
/// successful [`InFlight::claim`] until that claim is dropped.
struct InFlight {
    ids: std::sync::Mutex<std::collections::HashSet<i64>>,
    cap: usize,
}

struct InFlightClaim<'a> {
    set: &'a InFlight,
    id: i64,
}

impl InFlight {
    fn new(cap: usize) -> Self {
        Self {
            ids: std::sync::Mutex::new(std::collections::HashSet::new()),
            cap,
        }
    }

    /// `None` when the id already has work running or the set is full.
    fn claim(&self, id: i64) -> Option<InFlightClaim<'_>> {
        let mut ids = self.ids.lock().unwrap();
        if ids.len() >= self.cap || !ids.insert(id) {
            return None;
        }
        Some(InFlightClaim { set: self, id })
    }
}

impl Drop for InFlightClaim<'_> {
    fn drop(&mut self) {
        self.set.ids.lock().unwrap().remove(&self.id);
    }
}

/// Caches an entry's own cover and banner in the background, on every
/// view of the series page of an entry outside the library. The first
/// view shows the source URLs and the next the cached copies; a later
/// one lets [`cache_image`] fetch a changed URL, or confirm an unchanged
/// one once its unasked time is over. Starts nothing (returns `false`)
/// while a task for the same entry runs or [`ON_VIEW_MAX`] do.
pub fn cache_provider_images_on_view(
    db: &SqlitePool,
    provider_id: i64,
    mal_id: Option<i64>,
    cover_url: String,
    banner_url: String,
) -> bool {
    let Some(claim) = ON_VIEW_IN_FLIGHT.claim(provider_id) else {
        return false;
    };
    let db = db.clone();
    tokio::spawn(async move {
        let _claim = claim;
        cache_provider_images(&db, provider_id, mal_id, &cover_url, &banner_url).await;
    });
    true
}

/// Waits until no on-view task for `provider_id` runs (5 s at most).
#[cfg(test)]
pub(crate) async fn on_view_settled(provider_id: i64) {
    for _ in 0..100 {
        if !ON_VIEW_IN_FLIGHT.ids.lock().unwrap().contains(&provider_id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the on-view artwork task for {provider_id} did not end");
}

pub async fn cached_or_source_url(db: &SqlitePool, cache_key: &str, source_url: &str) -> String {
    artwork_cache::get_local_url(db, cache_key)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| source_url.to_string())
}

pub async fn load_bytes(db: &SqlitePool, cache_key: &str) -> Option<(Vec<u8>, String)> {
    let entry = artwork_cache::get(db, cache_key).await.ok().flatten()?;
    // Use tokio::fs::read so the artwork serving path doesn't block a
    // runtime worker — Seerr does a lot of artwork lookups during
    // discovery scans and the sync read would stack up behind itself.
    let bytes = tokio::fs::read(blob_path_in_cache(&entry.local_path)?)
        .await
        .ok()?;
    Some((bytes, entry.content_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── blob_path_in_cache ───────────────────────────────────────

    #[test]
    fn blob_path_in_cache_keeps_only_the_stored_file_name() {
        let blobs = media_cache_dir().join("blobs");
        for stored in [
            "/data/cache/artwork/blobs/abc.jpg",
            "/old/root/blobs/abc.jpg",
            "data/cache/artwork/blobs/abc.jpg",
        ] {
            assert_eq!(blob_path_in_cache(stored), Some(blobs.join("abc.jpg")));
        }
        assert_eq!(
            blob_path_in_cache("/data/.ryokan-key"),
            Some(blobs.join(".ryokan-key")),
            "never the stored directory"
        );
        assert_eq!(blob_path_in_cache(""), None);
        assert_eq!(blob_path_in_cache("/"), None);
    }

    // ─── sanitize_key ─────────────────────────────────────────────

    #[test]
    fn sanitize_key_preserves_alphanumeric_and_dash_and_underscore() {
        assert_eq!(sanitize_key("abc-123_XYZ"), "abc-123_XYZ");
    }

    #[test]
    fn sanitize_key_replaces_slashes_and_spaces_with_dash() {
        // Cache keys flow into URL paths and filesystem filenames —
        // anything that isn't [A-Za-z0-9_-] gets dashed to avoid a
        // caller from injecting path segments or breaking the URL.
        assert_eq!(
            sanitize_key("provider/id with space"),
            "provider-id-with-space"
        );
    }

    #[test]
    fn sanitize_key_replaces_dots_and_colons() {
        // `.` and `:` are path-traversal hazards and URL-parse
        // hazards respectively — both get dashed.
        assert_eq!(sanitize_key("foo.bar:baz"), "foo-bar-baz");
    }

    #[test]
    fn sanitize_key_empty_input_returns_empty() {
        assert_eq!(sanitize_key(""), "");
    }

    // ─── extension_for ────────────────────────────────────────────

    #[test]
    fn extension_for_png_content_type_returns_png() {
        assert_eq!(extension_for("image/png", "http://example.com/img"), "png");
    }

    #[test]
    fn extension_for_webp_content_type_returns_webp() {
        assert_eq!(
            extension_for("image/webp", "http://example.com/img"),
            "webp"
        );
    }

    #[test]
    fn extension_for_falls_back_to_jpg_on_unknown_content_type() {
        // Default is jpg — JPEG is the most common provider format
        // and covers the unknown-content-type case without forcing a
        // rediscovery on every new shape.
        assert_eq!(extension_for("application/octet-stream", ""), "jpg");
    }

    #[test]
    fn extension_for_falls_back_to_url_suffix_when_content_type_silent() {
        // AniList sometimes returns `image/jpeg` for PNGs and vice
        // versa. URL suffix is the tiebreaker.
        assert_eq!(
            extension_for("image/jpeg", "http://cdn.example.com/art.png"),
            "png"
        );
    }

    // ─── blob_filename ────────────────────────────────────────────

    #[test]
    fn blob_filename_combines_hash_and_extension() {
        assert_eq!(
            blob_filename("abc123", "image/png", "http://x.com/i.png"),
            "abc123.png"
        );
    }

    #[test]
    fn blob_filename_uses_jpg_default_for_unknown_types() {
        assert_eq!(
            blob_filename("deadbeef", "application/json", "http://x.com/i"),
            "deadbeef.jpg"
        );
    }

    // ─── local_url ────────────────────────────────────────────────

    #[test]
    fn local_url_embeds_cache_key_and_cachebust_param() {
        // The `?v=<epoch>` query param forces browser revalidation
        // when the artwork's last_write changes — without it every
        // Jellyfin client caches a stale cover forever.
        assert_eq!(
            local_url("provider-al-12345-cover", 1_700_000_000),
            "/media/art/provider-al-12345-cover?v=1700000000"
        );
    }

    // ─── canonical_identity_key ───────────────────────────────────

    #[test]
    fn canonical_identity_key_prefers_the_anilist_id() {
        // #292: AniList entries that share a MAL id are different
        // anime with different covers.
        assert_eq!(canonical_identity_key(190327, Some(61469)), "al-190327");
        assert_ne!(
            canonical_identity_key(190327, Some(61469)),
            canonical_identity_key(210482, Some(61469))
        );
        // A MAL-sourced entry keys on its MAL id.
        assert_eq!(canonical_identity_key(-61469, Some(61469)), "mal-61469");
    }

    #[test]
    fn canonical_identity_key_falls_back_to_anilist_id_when_mal_absent() {
        assert_eq!(canonical_identity_key(123, None), "al-123");
    }

    #[test]
    fn canonical_identity_key_ignores_non_positive_mal_id() {
        // A negative or zero mal_id is the Jikan-fallback sentinel
        // shape (`-mal_id` stored in `series.anilist_id` for
        // series added via the MAL fallback). Filter those out so
        // we don't generate a `mal-0` cache key.
        assert_eq!(canonical_identity_key(123, Some(0)), "al-123");
        assert_eq!(canonical_identity_key(123, Some(-1)), "al-123");
    }

    #[test]
    fn canonical_identity_key_uses_prov_prefix_for_negative_provider_id() {
        // Negative provider_id is the sentinel for MAL-fallback series
        // without an AniList mapping. Emit `prov-<negid>` so the key
        // is still disambiguated but doesn't claim to be an AL id.
        assert_eq!(canonical_identity_key(-12345, None), "prov--12345");
    }

    // ─── provider_cover_key / provider_banner_key ─────────────────

    #[test]
    fn provider_cover_key_combines_identity_key_with_cover_suffix() {
        assert_eq!(provider_cover_key(123, Some(456)), "provider-al-123-cover");
    }

    #[test]
    fn provider_banner_key_combines_identity_key_with_banner_suffix() {
        assert_eq!(
            provider_banner_key(123, Some(456)),
            "provider-al-123-banner"
        );
    }

    #[test]
    fn provider_cover_and_banner_keys_share_identity_prefix() {
        // If the identity prefix diverges between cover and banner,
        // a series-rename + re-scan would double-write one of the
        // two. Pin the invariant that they share the prefix.
        let cover = provider_cover_key(42, None);
        let banner = provider_banner_key(42, None);
        let cover_prefix = cover.trim_end_matches("-cover");
        let banner_prefix = banner.trim_end_matches("-banner");
        assert_eq!(cover_prefix, banner_prefix);
    }

    // ─── series_relation_cover_key ────────────────────────────────

    #[test]
    fn series_relation_cover_key_includes_parent_series_and_related_identity() {
        assert_eq!(
            series_relation_cover_key(10, 20, Some(30)),
            "series-10-relation-al-20-cover"
        );
    }

    #[test]
    fn sniff_image_type_reads_the_magic_number_not_the_name() {
        assert_eq!(
            sniff_image_type(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]),
            Some("image/jpeg")
        );
        assert_eq!(
            sniff_image_type(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            Some("image/png")
        );
        assert_eq!(sniff_image_type(b"GIF89a\x01\0\x01\0"), Some("image/gif"));
        assert_eq!(
            sniff_image_type(b"RIFF\x24\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(
            sniff_image_type(b"\0\0\0\x1cftypavif\0\0\0\0"),
            Some("image/avif")
        );
    }

    #[test]
    fn sniff_image_type_refuses_pages_and_other_files() {
        for body in [
            &b"<!doctype html><script>alert(1)</script>"[..],
            b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>",
            b"{\"Code\":\"Success\",\"AccessKeyId\":\"x\"}",
            b"RIFF\x24\0\0\0WAVEfmt ",
            b"\0\0\0\x1cftypisom\0\0\0\0",
            b"",
        ] {
            assert_eq!(
                sniff_image_type(body),
                None,
                "{:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    /// A JPEG-shaped body unique to this process, test and call, so its
    /// content-addressed blob name is too.
    fn unique_jpeg(tag: &str) -> Vec<u8> {
        let mut bytes = b"\xFF\xD8\xFF\xE0".to_vec();
        bytes.extend_from_slice(
            format!(
                "{}-{tag}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )
            .as_bytes(),
        );
        bytes
    }

    /// Caches `bytes` under `key` from a mock server and returns the
    /// served URL. The image's address is named after its bytes, as a
    /// provider's is (a new cover is a new file name), because wiremock
    /// hands the same server, and so the same origin, to one call after
    /// another.
    async fn cache_bytes(db: &SqlitePool, key: &str, bytes: &[u8]) -> String {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .mount(&server)
            .await;
        let name = &hex::encode(Sha256::digest(bytes))[..16];
        cache_image(
            db,
            key,
            "series",
            None,
            "cover",
            &format!("{}/{name}.jpg", server.uri()),
        )
        .await
        .unwrap()
        .expect("cached")
    }

    /// Sets every reference's stamp to 1000, so a new stamp shows even
    /// within the same second, and clears the time before which its
    /// host is not asked, so the next caching asks again.
    async fn backdate_stamps(db: &SqlitePool) {
        sqlx::query("UPDATE image_refs SET last_write = 1000, ask_after = 0")
            .execute(db)
            .await
            .unwrap();
    }

    /// Brings every reference's "ask after" time `secs` closer, as if
    /// that long had passed.
    async fn let_time_pass(db: &SqlitePool, secs: i64) {
        sqlx::query("UPDATE image_refs SET ask_after = ask_after - ?")
            .bind(secs)
            .execute(db)
            .await
            .unwrap();
    }

    async fn unasked(db: &SqlitePool, key: &str) -> i64 {
        artwork_cache::get_ref_state(db, key)
            .await
            .unwrap()
            .unwrap()
            .unasked_secs
    }

    /// A mock host for one image that names a freshness time: a plain
    /// request gets `bytes` with `Last-Modified` and `cache_control`,
    /// a conditional one a 304 with the same `cache_control`.
    async fn fresh_image_host(
        bytes: &[u8],
        cache_control: &'static str,
        conditional_requests: u64,
    ) -> (wiremock::MockServer, String) {
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header_exists("if-modified-since"))
            .respond_with(ResponseTemplate::new(304).insert_header("cache-control", cache_control))
            .with_priority(1)
            .expect(conditional_requests)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(bytes.to_vec())
                    .insert_header("last-modified", A_DATE)
                    .insert_header("cache-control", cache_control),
            )
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/cover.jpg", server.uri());
        (server, url)
    }

    /// One image address on a mock host that answers a plain request
    /// with `bytes` and the given validator header, and a conditional
    /// request (one carrying `conditional_header`) with `to_conditional`.
    /// Returns the server, to verify how often each was asked, and the
    /// image's URL.
    async fn image_host(
        bytes: &[u8],
        validator: Option<(&'static str, &'static str)>,
        conditional_header: &'static str,
        to_conditional: wiremock::ResponseTemplate,
        plain_requests: u64,
        conditional_requests: u64,
    ) -> (wiremock::MockServer, String) {
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header_exists(conditional_header))
            .respond_with(to_conditional)
            .with_priority(1)
            .expect(conditional_requests)
            .mount(&server)
            .await;
        let mut plain = ResponseTemplate::new(200).set_body_bytes(bytes.to_vec());
        if let Some((name, value)) = validator {
            plain = plain.insert_header(name, value);
        }
        Mock::given(method("GET"))
            .respond_with(plain)
            .expect(plain_requests)
            .mount(&server)
            .await;
        let url = format!("{}/cover.jpg", server.uri());
        (server, url)
    }

    async fn cache_at(db: &SqlitePool, key: &str, url: &str) -> String {
        cache_image(db, key, "series", None, "cover", url)
            .await
            .unwrap()
            .expect("cached")
    }

    const A_DATE: &str = "Wed, 25 Nov 2026 07:35:48 GMT";

    #[tokio::test]
    async fn an_unchanged_image_is_asked_about_and_not_downloaded_again() {
        // Every refresh downloaded every cover and banner again. A host
        // that sent `Last-Modified` (AniList's does) is now asked "since
        // then?", and its empty 304 keeps the image, its stamp and its URL.
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("unchanged");
        let key = "test-conditional-cover";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header_exists("if-modified-since"))
            .respond_with(ResponseTemplate::new(304))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(bytes.clone())
                    .insert_header("last-modified", A_DATE),
            )
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/cover.jpg", server.uri());

        cache_at(&db, key, &url).await;
        backdate_stamps(&db).await;

        // Asked again after the window: one conditional request.
        assert_eq!(cache_at(&db, key, &url).await, local_url(key, 1000));
        let state = artwork_cache::get_ref_state(&db, key)
            .await
            .unwrap()
            .unwrap();
        assert!(
            (CHECKED_RECENTLY_SECS - 60..=CHECKED_RECENTLY_SECS).contains(&state.unasked_secs),
            "a 304 that names no freshness time is good for the six hours: {}",
            state.unasked_secs
        );
        assert_eq!(state.last_modified, A_DATE);

        // And once more straight away: no request at all.
        assert_eq!(cache_at(&db, key, &url).await, local_url(key, 1000));
        server.verify().await;
        // The date went back exactly as it came (the mock's own header
        // matcher splits a value at its comma, so it is read here).
        let sent: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter_map(|r| r.headers.get("if-modified-since"))
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        assert_eq!(sent, vec![A_DATE.to_string()]);
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn an_etag_is_sent_back_as_if_none_match() {
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("etag");
        let key = "test-etag-cover";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("if-none-match", "\"v1\""))
            .respond_with(ResponseTemplate::new(304))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(bytes.clone())
                    .insert_header("etag", "\"v1\""),
            )
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/cover.jpg", server.uri());

        cache_at(&db, key, &url).await;
        backdate_stamps(&db).await;
        assert_eq!(cache_at(&db, key, &url).await, local_url(key, 1000));
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn an_image_replaced_behind_the_same_address_is_downloaded_and_gets_a_new_url() {
        // The conditional request is how a replaced image is noticed:
        // the host answers it with the new bytes.
        let db = crate::test_support::in_memory_pool().await;
        let first = unique_jpeg("replaced-first");
        let second = unique_jpeg("replaced-second");
        let key = "test-replaced-cover";
        let newer = "Thu, 26 Nov 2026 09:00:00 GMT";
        let (server, url) = image_host(
            &first,
            Some(("last-modified", A_DATE)),
            "if-modified-since",
            wiremock::ResponseTemplate::new(200)
                .set_body_bytes(second.clone())
                .insert_header("last-modified", newer),
            1,
            1,
        )
        .await;

        cache_at(&db, key, &url).await;
        backdate_stamps(&db).await;
        let served = cache_at(&db, key, &url).await;
        assert_ne!(served, local_url(key, 1000));
        let state = artwork_cache::get_ref_state(&db, key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.blob_hash, hex::encode(Sha256::digest(&second)));
        assert_eq!(state.last_modified, newer);
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&first));
        let _ = std::fs::remove_file(blob_file(&second));
    }

    #[tokio::test]
    async fn a_host_that_sends_no_validator_is_downloaded_again_as_before() {
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("no-validator");
        let key = "test-no-validator-cover";
        let (server, url) = image_host(
            &bytes,
            None,
            "if-modified-since",
            wiremock::ResponseTemplate::new(500),
            2,
            0,
        )
        .await;

        cache_at(&db, key, &url).await;
        backdate_stamps(&db).await;
        // The same bytes came back, so the URL holds.
        assert_eq!(cache_at(&db, key, &url).await, local_url(key, 1000));
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn an_image_checked_within_the_window_costs_no_request() {
        // One sweep reaches the same entry through every library series
        // whose relation tree holds it.
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("recent");
        let (server, url) = image_host(
            &bytes,
            Some(("last-modified", A_DATE)),
            "if-modified-since",
            wiremock::ResponseTemplate::new(304),
            1,
            0,
        )
        .await;

        let first = cache_at(&db, "test-recent-cover", &url).await;
        for _ in 0..3 {
            assert_eq!(cache_at(&db, "test-recent-cover", &url).await, first);
        }
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn a_missing_file_or_a_new_address_is_downloaded_whatever_was_just_checked() {
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("held");
        let key = "test-held-cover";
        // Three plain downloads, never a conditional request: there is
        // nothing on disk, or nothing for that address, to keep.
        let (server, url) = image_host(
            &bytes,
            Some(("last-modified", A_DATE)),
            "if-modified-since",
            wiremock::ResponseTemplate::new(304),
            3,
            0,
        )
        .await;

        cache_at(&db, key, &url).await;
        // The blob file is gone (a cleared cache folder).
        std::fs::remove_file(blob_file(&bytes)).unwrap();
        cache_at(&db, key, &url).await;
        assert!(blob_file(&bytes).is_file());
        // The same key now names another address (a cover's URL changed).
        cache_at(&db, key, &format!("{url}?v=2")).await;
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    const DAY: i64 = 24 * 60 * 60;

    #[test]
    fn the_time_an_image_stays_fresh_is_read_off_its_response() {
        // AniList's image host, as measured: a month, of which its CDN
        // had used up 16.8 days. More than a week is left, so a week.
        let anilist = Some("public, max-age=2678400, s-maxage=2419200");
        assert_eq!(fresh_secs(anilist, Some("1450135")), FRESH_MAX_SECS);
        // The oldest its CDN serves (`s-maxage`, four weeks): three days.
        assert_eq!(fresh_secs(anilist, Some("2419200")), 3 * DAY);
        assert_eq!(fresh_secs(anilist, Some("2419200, 5")), 3 * DAY);
        // MAL's counts its own time down and sends no `Age`.
        assert_eq!(fresh_secs(Some("max-age=226412"), None), 226_412);
        // Kitsu's says a year.
        assert_eq!(
            fresh_secs(Some("max-age=31536000"), Some("770481")),
            FRESH_MAX_SECS
        );

        // Nothing said, or said not to: no time at all.
        assert_eq!(fresh_secs(None, None), 0);
        assert_eq!(fresh_secs(Some("public"), None), 0);
        assert_eq!(fresh_secs(Some("no-cache, max-age=600"), None), 0);
        assert_eq!(fresh_secs(Some("max-age=600, No-Store"), None), 0);
        // Held by a CDN for longer than it is fresh.
        assert_eq!(fresh_secs(Some("max-age=600"), Some("900")), 0);

        // Spelling.
        assert_eq!(fresh_secs(Some("Max-Age = \"600\" , public"), None), 600);
        assert_eq!(fresh_secs(Some("max-age=600, max-age=900"), None), 600);
        assert_eq!(fresh_secs(Some("max-age=600"), Some("old")), 600);
        assert_eq!(
            fresh_secs(Some("max-age=99999999999999999999999"), None),
            FRESH_MAX_SECS
        );
        for unreadable in [
            "max-age",
            "max-age=",
            "max-age=soon",
            "max-age=-5",
            "max-age=1.5",
        ] {
            assert_eq!(fresh_secs(Some(unreadable), None), 0, "{unreadable}");
        }
    }

    #[tokio::test]
    async fn an_image_its_host_calls_fresh_is_not_asked_about_until_that_time_is_up() {
        // The conditional requests of a refresh went out one at a time,
        // about seven seconds for a series with 181 images. A host that
        // says how long its image stays fresh is taken at its word.
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("fresh");
        let key = "test-fresh-cover";
        let (server, url) = fresh_image_host(&bytes, "max-age=172800", 1).await;

        let first = cache_at(&db, key, &url).await;
        // A day on, long past the six hours every reference gets: the
        // host is still not asked.
        let_time_pass(&db, DAY).await;
        assert_eq!(cache_at(&db, key, &url).await, first);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // Its two days are up: one conditional request, and the 304's
        // own word starts the time again.
        let_time_pass(&db, DAY).await;
        assert_eq!(cache_at(&db, key, &url).await, first);
        let left = unasked(&db, key).await;
        assert!((2 * DAY - 60..=2 * DAY).contains(&left), "{left}");
        assert_eq!(cache_at(&db, key, &url).await, first);
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn a_no_cache_on_a_header_line_of_its_own_counts() {
        // nginx sends two `Cache-Control` lines when `expires 30d` and
        // `add_header Cache-Control no-cache` are both set. Read alone,
        // the first would hold the host off for a week.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("two-lines");
        let key = "test-two-lines-cover";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(bytes.clone())
                    .append_header("cache-control", "max-age=2592000")
                    .append_header("cache-control", "no-cache"),
            )
            .mount(&server)
            .await;

        cache_at(&db, key, &format!("{}/cover.jpg", server.uri())).await;
        let left = unasked(&db, key).await;
        assert!(
            (CHECKED_RECENTLY_SECS - 60..=CHECKED_RECENTLY_SECS).contains(&left),
            "{left}"
        );
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn a_host_is_taken_at_its_word_for_a_week_at_most() {
        // Kitsu's image host says a year.
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("year");
        let key = "test-year-cover";
        let (server, url) = fresh_image_host(&bytes, "max-age=31536000", 1).await;

        let first = cache_at(&db, key, &url).await;
        let left = unasked(&db, key).await;
        assert!(
            (FRESH_MAX_SECS - 60..=FRESH_MAX_SECS).contains(&left),
            "{left}"
        );
        let_time_pass(&db, FRESH_MAX_SECS).await;
        assert_eq!(cache_at(&db, key, &url).await, first);
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[tokio::test]
    async fn a_time_further_ahead_than_is_ever_stored_is_not_trusted() {
        // The clock was set back after the reference was written. Its
        // time would otherwise hold the host off for as long as the
        // clock was wrong by.
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("clock");
        let key = "test-clock-cover";
        let (server, url) = fresh_image_host(&bytes, "max-age=172800", 1).await;

        let first = cache_at(&db, key, &url).await;
        let_time_pass(&db, -30 * DAY).await;
        assert_eq!(cache_at(&db, key, &url).await, first);
        // Asked, and the time is a real one again.
        assert!(unasked(&db, key).await <= 2 * DAY);
        server.verify().await;
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    fn blob_file(bytes: &[u8]) -> PathBuf {
        media_cache_dir()
            .join("blobs")
            .join(format!("{}.jpg", hex::encode(Sha256::digest(bytes))))
    }

    #[tokio::test]
    async fn provider_artwork_is_kept_for_an_entry_that_is_no_library_series() {
        // `image_refs.parent_id` is a foreign key to `series(id)`. The
        // provider's id went into it, so the reference was refused
        // unless a library series happened to have that number, after
        // the image had been downloaded and its blob written: every
        // refresh fetched the cover again and left it with no reference.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("provider");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
        let url = format!("{}/cover.jpg", server.uri());

        // An AniList entry, and a MAL-sourced one (`-mal_id`), which no
        // series id can ever equal.
        for provider_id in [21, -31886] {
            cache_provider_images(&db, provider_id, None, &url, "").await;
            let key = provider_cover_key(provider_id, None);
            assert!(
                artwork_cache::get_local_url(&db, &key)
                    .await
                    .unwrap()
                    .is_some(),
                "no reference was saved for {key}"
            );
        }
        let _ = std::fs::remove_file(blob_file(&bytes));
    }

    #[test]
    fn on_view_work_refuses_a_running_entry_and_any_entry_past_its_cap() {
        let set = InFlight::new(ON_VIEW_MAX);
        let first = set.claim(1).expect("a free id is claimed");
        assert!(set.claim(1).is_none(), "a second start while it runs");
        let rest: Vec<_> = (2..=ON_VIEW_MAX as i64)
            .map(|id| set.claim(id).expect("under the cap"))
            .collect();
        assert!(set.claim(ON_VIEW_MAX as i64 + 1).is_none(), "the 65th id");
        drop(first);
        assert!(set.claim(1).is_some(), "free again once its work ends");
        drop(rest);
        assert!(set.ids.lock().unwrap().is_empty(), "every id leaves");
    }

    #[tokio::test]
    async fn a_page_view_caches_an_entry_s_cover_and_banner_once() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("on-view");
        let server = MockServer::start().await;
        // Slow enough that the second view comes while the first runs.
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(bytes.clone())
                    .set_delay(Duration::from_millis(300)),
            )
            .expect(2)
            .mount(&server)
            .await;
        let cover = format!("{}/cover.jpg", server.uri());
        let banner = format!("{}/banner.jpg", server.uri());
        const ID: i64 = 9_900_001;

        let view = || cache_provider_images_on_view(&db, ID, None, cover.clone(), banner.clone());
        assert!(view(), "the first view starts the task");
        assert!(!view(), "a second view while it runs starts nothing");
        on_view_settled(ID).await;
        for key in [provider_cover_key(ID, None), provider_banner_key(ID, None)] {
            assert!(
                artwork_cache::get_local_url(&db, &key)
                    .await
                    .unwrap()
                    .is_some(),
                "{key} cached"
            );
        }
        let _ = std::fs::remove_file(blob_file(&bytes));
        server.verify().await;
    }

    #[tokio::test]
    async fn caching_the_same_image_again_keeps_its_url() {
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("same");
        let key = "test-stamp-same-cover";
        cache_bytes(&db, key, &bytes).await;
        backdate_stamps(&db).await;

        let url = cache_bytes(&db, key, &bytes).await;
        let _ = std::fs::remove_file(blob_file(&bytes));
        assert_eq!(url, local_url(key, 1000));
        assert_eq!(
            artwork_cache::get_local_url(&db, key).await.unwrap(),
            Some(local_url(key, 1000))
        );
    }

    #[tokio::test]
    async fn caching_different_bytes_under_the_same_key_changes_its_url() {
        let db = crate::test_support::in_memory_pool().await;
        let first = unique_jpeg("first");
        let second = unique_jpeg("second");
        let key = "test-stamp-changed-cover";
        cache_bytes(&db, key, &first).await;
        backdate_stamps(&db).await;

        let url = cache_bytes(&db, key, &second).await;
        let _ = std::fs::remove_file(blob_file(&first));
        let _ = std::fs::remove_file(blob_file(&second));
        assert_ne!(url, local_url(key, 1000));
        assert_eq!(
            artwork_cache::get_local_url(&db, key).await.unwrap(),
            Some(url)
        );
    }

    #[tokio::test]
    async fn a_reference_whose_blob_file_was_deleted_gets_it_back_and_a_new_url() {
        let db = crate::test_support::in_memory_pool().await;
        let bytes = unique_jpeg("deleted");
        let key = "test-stamp-deleted-cover";
        cache_bytes(&db, key, &bytes).await;
        backdate_stamps(&db).await;
        std::fs::remove_file(blob_file(&bytes)).unwrap();

        let url = cache_bytes(&db, key, &bytes).await;
        let restored = blob_file(&bytes).is_file();
        let served = load_bytes(&db, key).await.map(|(b, _)| b);
        let _ = std::fs::remove_file(blob_file(&bytes));
        assert!(restored, "the blob file is written again");
        assert_eq!(served, Some(bytes));
        assert_ne!(url, local_url(key, 1000));
    }

    #[tokio::test]
    async fn a_blob_left_at_an_old_cache_root_is_written_again_under_the_current_one() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // The image this test serves, unique so its content-addressed
        // blob name is too.
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut bytes = b"\xFF\xD8\xFF\xE0".to_vec();
        bytes.extend_from_slice(nonce.as_bytes());
        let hash = hex::encode(Sha256::digest(&bytes));

        // The row points into a cache root the data dir has since moved
        // away from, and the old file is still there.
        let old_root = std::env::temp_dir().join(format!("ryokan-old-art-{nonce}"));
        std::fs::create_dir_all(old_root.join("blobs")).unwrap();
        let old_blob = old_root.join("blobs").join(format!("{hash}.jpg"));
        std::fs::write(&old_blob, &bytes).unwrap();
        let db = crate::test_support::in_memory_pool().await;
        artwork_cache::upsert_blob(
            &db,
            &hash,
            &old_blob.to_string_lossy(),
            "image/jpeg",
            bytes.len() as i64,
        )
        .await
        .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
        let key = format!("test-{nonce}-cover");
        cache_image(
            &db,
            &key,
            "series",
            None,
            "cover",
            &format!("{}/cover.jpg", server.uri()),
        )
        .await
        .unwrap();

        let current = media_cache_dir().join("blobs").join(format!("{hash}.jpg"));
        let served = load_bytes(&db, &sanitize_key(&key)).await;
        let _ = std::fs::remove_file(&current);
        let _ = std::fs::remove_dir_all(&old_root);
        assert_eq!(
            served.map(|(b, _)| b),
            Some(bytes),
            "the image is served from the current root"
        );
        assert_eq!(
            artwork_cache::get_blob_path(&db, &hash).await.unwrap(),
            Some(current.to_string_lossy().into_owned())
        );
    }
}
