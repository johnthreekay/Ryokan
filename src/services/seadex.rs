//! SeaDex (releases.moe) client: a community-curated "best release" list
//! keyed by AniList id.
//!
//! Only Nyaa-hosted, muxed, `isBest` torrents count ([`is_usable`]).
//! AnimeBytes needs credentials Ryokan doesn't have, AnimeTosho and
//! RuTracker aren't supported, and an unmuxed release would leave the user
//! muxing sidecars by hand, so a Nyaa search is the better fallback.
//! SeaDex ships each torrent's info hash, so a magnet needs no Nyaa fetch.

// `pick_best` and `to_magnet_uri` have no caller outside tests.
#![allow(dead_code)]

use std::sync::LazyLock;
use std::time::Duration;

use crate::services::http_body::CappedBody;
use crate::services::nyaa::NYAA_TRACKER_SET;
use serde::Deserialize;

/// SeaDex's API on its own host: `releases.moe` answers every call with
/// a 301 to it, one more connection and round trip per lookup.
const SEADEX_API: &str = "https://seadex.moe/api/collections/entries/records";

/// Score bump for a candidate whose info hash is a SeaDex best for the
/// series. Not applied when a `SeaDexBestSpecification` Custom Format is
/// installed (`custom_formats::has_seadex_cf`).
pub const SEADEX_SCORE_BOOST: i32 = 10_000;

static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(Duration::from_secs(15))
        .build()
        .expect("building the SeaDex reqwest client should not fail")
});

// ───────────────────────────────────────────────────────────────────────────
// Public types
// ───────────────────────────────────────────────────────────────────────────

/// A SeaDex entry (one AniList ID → zero or more curated torrents).
#[derive(Debug, Clone)]
pub struct SeaDexEntry {
    pub anilist_id: i64,
    pub pocketbase_id: String,
    pub notes: String,
    pub incomplete: bool,
    pub torrents: Vec<SeaDexTorrent>,
}

/// A torrent record, fields verbatim from the API.
#[derive(Debug, Clone)]
pub struct SeaDexTorrent {
    pub release_group: String,
    /// `"Nyaa"`, `"AB"`, `"AnimeTosho"` or `"RuTracker"`. Only `"Nyaa"` is used.
    pub tracker: String,
    /// Full URL for public trackers. Relative for AnimeBytes, and sometimes
    /// not a URL at all (`"Chihiro"` at alID=151126).
    pub url: String,
    /// Lowercase 40-char hex for public trackers, `"<redacted>"` for AnimeBytes.
    pub info_hash: String,
    pub is_best: bool,
    pub dual_audio: bool,
    pub files: Vec<SeaDexFile>,
}

#[derive(Debug, Clone)]
pub struct SeaDexFile {
    pub length: i64,
    pub name: String,
}

// ───────────────────────────────────────────────────────────────────────────
// Internal JSON shape (PocketBase)
// ───────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PbListResponse {
    #[serde(default)]
    items: Vec<PbRecord>,
}

#[derive(Deserialize)]
struct PbRecord {
    #[serde(default, rename = "alID")]
    al_id: i64,
    #[serde(default)]
    id: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    incomplete: bool,
    #[serde(default)]
    expand: Option<PbExpand>,
}

#[derive(Deserialize)]
struct PbExpand {
    #[serde(default)]
    trs: Vec<PbTorrent>,
}

#[derive(Deserialize)]
struct PbTorrent {
    #[serde(default, rename = "releaseGroup")]
    release_group: String,
    #[serde(default)]
    tracker: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "infoHash")]
    info_hash: String,
    #[serde(default, rename = "isBest")]
    is_best: bool,
    #[serde(default, rename = "dualAudio")]
    dual_audio: bool,
    #[serde(default)]
    files: Vec<PbFile>,
}

#[derive(Deserialize)]
struct PbFile {
    #[serde(default)]
    length: i64,
    #[serde(default)]
    name: String,
}

impl From<PbRecord> for SeaDexEntry {
    fn from(r: PbRecord) -> Self {
        let torrents = r
            .expand
            .map(|e| e.trs.into_iter().map(Into::into).collect())
            .unwrap_or_default();
        SeaDexEntry {
            anilist_id: r.al_id,
            pocketbase_id: r.id,
            notes: r.notes,
            incomplete: r.incomplete,
            torrents,
        }
    }
}

impl From<PbTorrent> for SeaDexTorrent {
    fn from(t: PbTorrent) -> Self {
        SeaDexTorrent {
            release_group: t.release_group,
            tracker: t.tracker,
            url: t.url,
            info_hash: t.info_hash,
            is_best: t.is_best,
            dual_audio: t.dual_audio,
            files: t.files.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<PbFile> for SeaDexFile {
    fn from(f: PbFile) -> Self {
        SeaDexFile {
            length: f.length,
            name: f.name,
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Lookup
// ───────────────────────────────────────────────────────────────────────────

/// Look up a SeaDex entry by AniList id. `Ok(None)` when SeaDex has no
/// record. Caching is the caller's (`auto_search::seadex_lookup`).
pub async fn lookup(anilist_id: i64) -> Result<Option<SeaDexEntry>, String> {
    let url = format!("{}?filter=alID%3D{}&expand=trs", SEADEX_API, anilist_id,);

    let response = HTTP_CLIENT
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("SeaDex request failed: {e}"))?;

    // PocketBase answers a missing record with 200 and no items, so any
    // non-200 is an error.
    if !response.status().is_success() {
        return Err(format!(
            "SeaDex API returned HTTP {}",
            response.status().as_u16()
        ));
    }

    let body = response
        .text_capped()
        .await
        .map_err(|e| format!("SeaDex read body failed: {e}"))?;

    parse_list_response(&body)
}

/// AniList ids per OR-batched query. The limit is URL length (about 14
/// characters per id), not PocketBase's page size.
pub(crate) const SEADEX_BATCH_SIZE: usize = 50;

/// Look up many AniList ids with PocketBase's `||` filter, in chunks of
/// [`SEADEX_BATCH_SIZE`], `SEADEX_BATCH_PARALLELISM` at a time. Every
/// requested id is in the map, `None` for a miss. A failed chunk fails the
/// whole call, so the caller can fall back to single lookups.
pub async fn lookup_batch(
    anilist_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Option<SeaDexEntry>>, String> {
    let mut out: std::collections::HashMap<i64, Option<SeaDexEntry>> =
        std::collections::HashMap::with_capacity(anilist_ids.len());
    // Every requested id starts as a miss, so a missing key never means
    // "not asked".
    for id in anilist_ids {
        out.entry(*id).or_insert(None);
    }

    let chunk_urls: Vec<String> = anilist_ids
        .chunks(SEADEX_BATCH_SIZE)
        .filter(|c| !c.is_empty())
        .map(|chunk| {
            // `(alID=A||alID=B||...)` with the operators percent-encoded.
            let mut filter = String::with_capacity(chunk.len() * 16);
            for (i, id) in chunk.iter().enumerate() {
                if i > 0 {
                    filter.push_str("%7C%7C");
                }
                filter.push_str("alID%3D");
                filter.push_str(&id.to_string());
            }
            // One page holds the whole chunk.
            format!(
                "{}?filter={}&expand=trs&perPage={}",
                SEADEX_API,
                filter,
                chunk.len()
            )
        })
        .collect();

    use tokio::sync::Semaphore;
    let permits = std::sync::Arc::new(Semaphore::new(SEADEX_BATCH_PARALLELISM));
    let mut join_set: tokio::task::JoinSet<Result<Vec<SeaDexEntry>, String>> =
        tokio::task::JoinSet::new();
    for url in chunk_urls {
        let permits = permits.clone();
        join_set.spawn(async move {
            let _permit = permits
                .acquire()
                .await
                .map_err(|e| format!("SeaDex batch semaphore closed: {e}"))?;
            let response = HTTP_CLIENT
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("SeaDex batch request failed: {e}"))?;
            if !response.status().is_success() {
                return Err(format!(
                    "SeaDex batch API returned HTTP {}",
                    response.status().as_u16()
                ));
            }
            let body = response
                .text_capped()
                .await
                .map_err(|e| format!("SeaDex batch read body failed: {e}"))?;
            parse_list_response_multi(&body)
        });
    }
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(entries)) => {
                for entry in entries {
                    out.insert(entry.anilist_id, Some(entry));
                }
            }
            Ok(Err(e)) => {
                // Stop the other chunks: the call has already failed.
                join_set.shutdown().await;
                return Err(e);
            }
            Err(join_err) => {
                join_set.shutdown().await;
                return Err(format!("SeaDex batch task join failed: {join_err}"));
            }
        }
    }

    Ok(out)
}

/// Batch chunks in flight at once. Cloudflare in front of SeaDex limits
/// far above this.
const SEADEX_BATCH_PARALLELISM: usize = 2;

fn parse_list_response(body: &str) -> Result<Option<SeaDexEntry>, String> {
    let parsed: PbListResponse =
        serde_json::from_str(body).map_err(|e| format!("SeaDex parse failed: {e}"))?;

    Ok(parsed.items.into_iter().next().map(Into::into))
}

/// [`parse_list_response`] for a batch: every entry in the page.
fn parse_list_response_multi(body: &str) -> Result<Vec<SeaDexEntry>, String> {
    let parsed: PbListResponse =
        serde_json::from_str(body).map_err(|e| format!("SeaDex batch parse failed: {e}"))?;
    Ok(parsed.items.into_iter().map(Into::into).collect())
}

// ───────────────────────────────────────────────────────────────────────────
// Filters
// ───────────────────────────────────────────────────────────────────────────

fn file_kind(name: &str) -> FileKind {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "mkv" | "mp4" | "m2ts" | "ts" | "avi" | "mov" | "webm" => FileKind::Video,
        "mka" | "flac" | "opus" | "aac" | "ac3" | "dts" | "wav" => FileKind::AudioSidecar,
        "ass" | "srt" | "ssa" | "sub" | "vtt" | "idx" | "pgs" | "sup" => FileKind::SubSidecar,
        _ => FileKind::Other,
    }
}

pub(crate) fn is_subtitle_file(name: &str) -> bool {
    file_kind(name) == FileKind::SubSidecar
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum FileKind {
    Video,
    AudioSidecar,
    SubSidecar,
    Other,
}

/// True when the editor notes say the release is unmuxed, or the files
/// have sidecars beside the videos: audio count at least the video count,
/// or sub count at least the video count with no audio.
pub fn is_unmuxed(torrent: &SeaDexTorrent, notes: &str) -> bool {
    // The notes use `unmuxed` / `unmux` / `needs mux` in running prose, so a
    // substring test is enough.
    let notes_lower = notes.to_ascii_lowercase();
    if notes_lower.contains("unmuxed")
        || notes_lower.contains("unmux")
        || notes_lower.contains("needs mux")
    {
        return true;
    }

    // A muxed release has no sidecars.
    let mut video_count = 0i32;
    let mut audio_count = 0i32;
    let mut sub_count = 0i32;
    for f in &torrent.files {
        match file_kind(&f.name) {
            FileKind::Video => video_count += 1,
            FileKind::AudioSidecar => audio_count += 1,
            FileKind::SubSidecar => sub_count += 1,
            FileKind::Other => {}
        }
    }

    if video_count == 0 {
        return false;
    }

    if audio_count >= video_count {
        return true;
    }
    if sub_count >= video_count && audio_count == 0 {
        return true;
    }

    false
}

/// True for a real Nyaa view page. SeaDex has entries whose tracker says
/// Nyaa while the URL is something else (`url="Chihiro"`).
fn looks_like_nyaa_url(url: &str) -> bool {
    // Not a substring test: that passed `https://evil.example/?nyaa.si/view/1`.
    crate::services::nyaa::view_page_url(url).is_some()
}

/// A torrent is usable when all hold:
/// - `is_best` (a non-best torrent is not a fallback);
/// - `tracker == "Nyaa"` (a positive match, so a new tracker is excluded);
/// - the URL is a real Nyaa view page;
/// - `info_hash` is a real hash (not empty, not `"<redacted>"`);
/// - not [`is_unmuxed`].
pub fn is_usable(torrent: &SeaDexTorrent, notes: &str) -> bool {
    if !torrent.is_best {
        return false;
    }
    if torrent.tracker != "Nyaa" {
        return false;
    }
    if !looks_like_nyaa_url(&torrent.url) {
        return false;
    }
    if torrent.info_hash.is_empty() || torrent.info_hash.eq_ignore_ascii_case("<redacted>") {
        return false;
    }
    if is_unmuxed(torrent, notes) {
        return false;
    }
    true
}

// ───────────────────────────────────────────────────────────────────────────
// Selection
// ───────────────────────────────────────────────────────────────────────────

/// Every usable best info hash, lowercased. Several torrents can be
/// `isBest` (different groups or containers) and the scoring boost applies
/// to all of them.
pub fn best_hashes(entry: &SeaDexEntry) -> std::collections::HashSet<String> {
    entry
        .torrents
        .iter()
        .filter(|t| is_usable(t, &entry.notes))
        .map(|t| t.info_hash.to_ascii_lowercase())
        .collect()
}

/// Pick one torrent from an entry:
///
/// 1. Keep only [`is_usable`] torrents.
/// 2. When both dual-audio and subs-only are present, keep the kind
///    `prefer_subs` asks for.
/// 3. Most files wins (a full pack over patches), then the smaller info
///    hash, so repeated lookups agree.
///
/// `None` when nothing is usable: the caller falls back to a Nyaa search.
pub fn pick_best(entry: &SeaDexEntry, prefer_subs: bool) -> Option<&SeaDexTorrent> {
    let usable: Vec<&SeaDexTorrent> = entry
        .torrents
        .iter()
        .filter(|t| is_usable(t, &entry.notes))
        .collect();
    if usable.is_empty() {
        return None;
    }

    // The dual-audio filter applies only when the pool has both kinds.
    let has_dub = usable.iter().any(|t| t.dual_audio);
    let has_sub = usable.iter().any(|t| !t.dual_audio);
    let filtered: Vec<&SeaDexTorrent> = if has_dub && has_sub {
        let want_dual = !prefer_subs;
        usable
            .iter()
            .copied()
            .filter(|t| t.dual_audio == want_dual)
            .collect()
    } else {
        usable.clone()
    };

    // Unreachable under the guard above, kept as a fallback.
    let pool: Vec<&SeaDexTorrent> = if filtered.is_empty() {
        usable
    } else {
        filtered
    };

    // Most files wins, then the smaller info hash, for a stable pick.
    pool.into_iter().max_by(|a, b| {
        a.files
            .len()
            .cmp(&b.files.len())
            .then_with(|| b.info_hash.cmp(&a.info_hash))
    })
}

// ───────────────────────────────────────────────────────────────────────────
// Magnet construction
// ───────────────────────────────────────────────────────────────────────────

/// A magnet for a SeaDex torrent with the Nyaa tracker set. `dn` is the
/// release group, a display hint while the client fetches metadata.
pub fn to_magnet_uri(torrent: &SeaDexTorrent) -> String {
    let mut uri = format!("magnet:?xt=urn:btih:{}", torrent.info_hash);
    if !torrent.release_group.is_empty() {
        uri.push_str("&dn=");
        uri.push_str(&urlencoding::encode(&torrent.release_group));
    }
    for tracker in NYAA_TRACKER_SET {
        uri.push_str("&tr=");
        uri.push_str(&urlencoding::encode(tracker));
    }
    uri
}

pub fn to_nyaa_view_url(torrent: &SeaDexTorrent) -> &str {
    &torrent.url
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_nyaa_listing_counts_as_a_nyaa_url() {
        assert!(looks_like_nyaa_url("https://nyaa.si/view/1446994"));
        for url in [
            "https://evil.example/?nyaa.si/view/1",
            "http://127.0.0.1:8080/nyaa.si/torrent/1",
            "https://nyaa.si.evil.example/view/1",
            "Chihiro",
            "/torrents.php?id=1",
        ] {
            assert!(!looks_like_nyaa_url(url), "{url}");
        }
    }

    fn torrent(
        group: &str,
        tracker: &str,
        url: &str,
        info_hash: &str,
        is_best: bool,
        dual_audio: bool,
        files: Vec<(&str, i64)>,
    ) -> SeaDexTorrent {
        SeaDexTorrent {
            release_group: group.into(),
            tracker: tracker.into(),
            url: url.into(),
            info_hash: info_hash.into(),
            is_best,
            dual_audio,
            files: files
                .into_iter()
                .map(|(n, l)| SeaDexFile {
                    name: n.into(),
                    length: l,
                })
                .collect(),
        }
    }

    fn nyaa_torrent(group: &str, hash: &str, dual_audio: bool, files: usize) -> SeaDexTorrent {
        let files = (0..files)
            .map(|i| (format!("episode_{i:02}.mkv"), 1_000_000_000_i64))
            .collect::<Vec<_>>();
        SeaDexTorrent {
            release_group: group.into(),
            tracker: "Nyaa".into(),
            url: format!("https://nyaa.si/view/{}", 1_000_000 + files.len() as u32),
            info_hash: hash.into(),
            is_best: true,
            dual_audio,
            files: files
                .into_iter()
                .map(|(n, l)| SeaDexFile { name: n, length: l })
                .collect(),
        }
    }

    // ── parse_list_response ──────────────────────────────────────────

    #[test]
    fn parse_empty_response_returns_none() {
        let body = r#"{"items":[],"page":1,"perPage":30,"totalItems":0}"#;
        let out = parse_list_response(body).unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn parse_minimal_response() {
        let body = r#"{
          "items": [{
            "alID": 9260,
            "id": "abc123",
            "notes": "some notes",
            "incomplete": false,
            "expand": {
              "trs": [{
                "releaseGroup": "MTBB",
                "tracker": "Nyaa",
                "url": "https://nyaa.si/view/1446994",
                "infoHash": "abcdef0123456789abcdef0123456789abcdef01",
                "isBest": true,
                "dualAudio": false,
                "files": [{"name": "ep01.mkv", "length": 123}]
              }]
            }
          }]
        }"#;
        let entry = parse_list_response(body).unwrap().expect("some entry");
        assert_eq!(entry.anilist_id, 9260);
        assert_eq!(entry.torrents.len(), 1);
        assert_eq!(entry.torrents[0].release_group, "MTBB");
        assert_eq!(entry.torrents[0].tracker, "Nyaa");
        assert!(entry.torrents[0].is_best);
        assert_eq!(entry.torrents[0].files.len(), 1);
    }

    #[test]
    fn parse_entry_with_no_expand_is_empty_torrents() {
        let body = r#"{
          "items": [{"alID": 1, "id": "x", "notes": "", "incomplete": false}]
        }"#;
        let entry = parse_list_response(body).unwrap().expect("some entry");
        assert!(entry.torrents.is_empty());
    }

    // ── is_unmuxed, signal 1: notes keyword ─────────────────────────

    #[test]
    fn unmuxed_notes_keyword() {
        let t = nyaa_torrent("Headpatter", "a".repeat(40).as_str(), false, 12);
        assert!(is_unmuxed(
            &t,
            "Headpatter is the unmuxed best but needs hand-muxing"
        ));
        assert!(is_unmuxed(&t, "notes mention UNMUXED in caps"));
        assert!(is_unmuxed(&t, "unmux sidecars"));
        assert!(is_unmuxed(&t, "needs mux per E.N.D notes"));
        assert!(!is_unmuxed(&t, "Headpatter's normal BD encode, MTBB subs"));
    }

    // ── is_unmuxed, signal 2: file-structure heuristic ─────────────

    #[test]
    fn unmuxed_by_audio_sidecar_pattern() {
        // JySzE Cowboy Bebop shape: 40 .mkv + 157 .mka.
        let mut files: Vec<(&str, i64)> = Vec::new();
        for i in 0..40 {
            let name = Box::leak(format!("ep_{i}.mkv").into_boxed_str());
            files.push((name, 1));
        }
        for i in 0..157 {
            let name = Box::leak(format!("ep_{i}.mka").into_boxed_str());
            files.push((name, 1));
        }
        let t = torrent(
            "JySzE",
            "Nyaa",
            "https://nyaa.si/view/1",
            "h",
            true,
            false,
            files,
        );
        assert!(is_unmuxed(&t, ""));
    }

    #[test]
    fn unmuxed_by_sub_sidecar_pattern_with_no_audio() {
        // Figmentos Kemonozume: .mp4 videos with .ass sidecars, no .mka.
        let files = vec![
            ("kemonozume_01.mp4", 1),
            ("kemonozume_01.ass", 1),
            ("kemonozume_02.mp4", 1),
            ("kemonozume_02.ass", 1),
        ];
        let t = torrent(
            "Figmentos",
            "Nyaa",
            "https://nyaa.si/view/2",
            "h",
            true,
            false,
            files,
        );
        assert!(is_unmuxed(&t, ""));
    }

    #[test]
    fn muxed_release_has_no_sidecars() {
        // MTBB Monogatari: pure .mkv, no sidecars. Not unmuxed.
        let files = vec![("mono_01.mkv", 1), ("mono_02.mkv", 1), ("mono_03.mkv", 1)];
        let t = torrent(
            "MTBB",
            "Nyaa",
            "https://nyaa.si/view/3",
            "h",
            true,
            false,
            files,
        );
        assert!(!is_unmuxed(&t, ""));
    }

    #[test]
    fn sub_sidecar_with_audio_present_is_muxed() {
        // A `.ass` beside a `.mka` is not a sub sidecar; the audio rule alone
        // flags this one.
        let files = vec![
            ("ep01.mkv", 1),
            ("ep01.mka", 1), // triggers audio sidecar rule
            ("ep01.ass", 1),
        ];
        let t = torrent(
            "X",
            "Nyaa",
            "https://nyaa.si/view/4",
            "h",
            true,
            false,
            files,
        );
        assert!(is_unmuxed(&t, ""));
    }

    #[test]
    fn zero_video_files_is_not_unmuxed() {
        let files = vec![("cover.jpg", 1), ("readme.txt", 1)];
        let t = torrent(
            "X",
            "Nyaa",
            "https://nyaa.si/view/5",
            "h",
            true,
            false,
            files,
        );
        assert!(!is_unmuxed(&t, ""));
    }

    // ── is_usable ──────────────────────────────────────────────────

    #[test]
    fn usable_rejects_non_best() {
        let mut t = nyaa_torrent("X", &"a".repeat(40), false, 1);
        t.is_best = false;
        assert!(!is_usable(&t, ""));
    }

    #[test]
    fn usable_rejects_ab_tracker() {
        let mut t = nyaa_torrent("X", &"a".repeat(40), false, 1);
        t.tracker = "AB".into();
        assert!(!is_usable(&t, ""));
    }

    #[test]
    fn usable_rejects_animetosho() {
        let mut t = nyaa_torrent("FREEPALESTINE", &"a".repeat(40), false, 1);
        t.tracker = "AnimeTosho".into();
        t.url = "https://animetosho.org/view/freepalestine.12345".into();
        assert!(!is_usable(&t, ""));
    }

    #[test]
    fn usable_rejects_chihiro_literal_url() {
        // alID=151126: the URL is not a URL at all.
        let t = torrent(
            "Chihiro",
            "Nyaa",
            "Chihiro", // literally this string
            "abcdef0123456789abcdef0123456789abcdef01",
            true,
            false,
            vec![("ep01.mkv", 1)],
        );
        assert!(!is_usable(&t, ""));
    }

    #[test]
    fn usable_rejects_redacted_infohash() {
        let t = torrent(
            "X",
            "Nyaa",
            "https://nyaa.si/view/9",
            "<redacted>",
            true,
            false,
            vec![("ep01.mkv", 1)],
        );
        assert!(!is_usable(&t, ""));
    }

    #[test]
    fn usable_rejects_unmuxed() {
        let t = nyaa_torrent("E.N.D", &"a".repeat(40), false, 1);
        assert!(!is_usable(&t, "E.N.D is the unmuxed best release"));
    }

    #[test]
    fn usable_accepts_clean_nyaa_muxed_best() {
        let t = nyaa_torrent("MTBB", &"a".repeat(40), false, 1);
        assert!(is_usable(&t, "standard notes"));
    }

    // ── pick_best ──────────────────────────────────────────────────

    #[test]
    fn pick_best_returns_none_on_empty() {
        let entry = SeaDexEntry {
            anilist_id: 1,
            pocketbase_id: "x".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![],
        };
        assert!(pick_best(&entry, true).is_none());
    }

    #[test]
    fn pick_best_returns_none_when_all_filtered() {
        let mut a = nyaa_torrent("MTBB", &"a".repeat(40), false, 1);
        a.tracker = "AB".into();
        let entry = SeaDexEntry {
            anilist_id: 1,
            pocketbase_id: "x".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![a],
        };
        assert!(pick_best(&entry, true).is_none());
    }

    #[test]
    fn pick_best_single_candidate() {
        let a = nyaa_torrent("MTBB", &"a".repeat(40), false, 12);
        let entry = SeaDexEntry {
            anilist_id: 9260,
            pocketbase_id: "x".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![a],
        };
        let pick = pick_best(&entry, true).unwrap();
        assert_eq!(pick.release_group, "MTBB");
    }

    #[test]
    fn pick_best_chainsaw_man_dual_audio_split() {
        // alID=127230: one dual-audio and one subs-only best.
        let flugel = nyaa_torrent("Flugel", &"b".repeat(40), true, 12);
        let okay = nyaa_torrent("Okay-Subs", &"a".repeat(40), false, 12);
        let entry = SeaDexEntry {
            anilist_id: 127230,
            pocketbase_id: "csm".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![flugel, okay],
        };
        let subs = pick_best(&entry, true).unwrap();
        assert_eq!(subs.release_group, "Okay-Subs");
        let dubs = pick_best(&entry, false).unwrap();
        assert_eq!(dubs.release_group, "Flugel");
    }

    #[test]
    fn pick_best_file_count_tiebreak_favors_mega_pack() {
        // A 554-file pack beats two 1-file patches.
        let mega = nyaa_torrent("JySzE-mega", &"f".repeat(40), false, 554);
        let patch1 = nyaa_torrent("JySzE-patch1", &"e".repeat(40), false, 1);
        let patch2 = nyaa_torrent("JySzE-patch2", &"d".repeat(40), false, 1);
        let entry = SeaDexEntry {
            anilist_id: 1735,
            pocketbase_id: "lotgh".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![patch1, mega, patch2],
        };
        let pick = pick_best(&entry, true).unwrap();
        assert_eq!(pick.release_group, "JySzE-mega");
    }

    #[test]
    fn pick_best_equivalent_remuxes_stable_tiebreak() {
        // Same file count: the pick must be the same on every call.
        let a = nyaa_torrent("BiRJU", &"a".repeat(40), false, 12);
        let b = nyaa_torrent("PMR", &"b".repeat(40), false, 12);
        let entry = SeaDexEntry {
            anilist_id: 103119,
            pocketbase_id: "x".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![a.clone(), b.clone()],
        };
        let p1 = pick_best(&entry, true).map(|t| t.release_group.clone());
        let p2 = pick_best(&entry, true).map(|t| t.release_group.clone());
        assert_eq!(p1, p2);
        assert!(p1.is_some());
    }

    #[test]
    fn pick_best_skips_unmuxed_best_even_if_only_candidate() {
        let mut t = nyaa_torrent("Headpatter", &"a".repeat(40), false, 12);
        t.files.push(SeaDexFile {
            name: "bonus.mka".into(),
            length: 1,
        });
        // One `.mka` against twelve videos doesn't trip the sidecar rule, so the
        // notes flag it.
        let entry = SeaDexEntry {
            anilist_id: 20910,
            pocketbase_id: "x".into(),
            notes: "Headpatter is the unmuxed best".into(),
            incomplete: false,
            torrents: vec![t],
        };
        assert!(pick_best(&entry, true).is_none());
    }

    #[test]
    fn pick_best_skips_dual_audio_filter_if_pool_is_uniform() {
        // Two subs-only releases: prefer_subs has nothing to filter.
        let a = nyaa_torrent("Group1", &"a".repeat(40), false, 12);
        let b = nyaa_torrent("Group2", &"b".repeat(40), false, 10);
        let entry = SeaDexEntry {
            anilist_id: 1,
            pocketbase_id: "x".into(),
            notes: String::new(),
            incomplete: false,
            torrents: vec![a, b],
        };
        // Wants dub, none has it: file count decides.
        let pick = pick_best(&entry, false).unwrap();
        assert_eq!(pick.release_group, "Group1"); // more files
    }

    // ── to_magnet_uri ──────────────────────────────────────────────

    #[test]
    fn magnet_contains_hash_and_trackers() {
        let t = torrent(
            "MTBB",
            "Nyaa",
            "https://nyaa.si/view/1",
            "abcdef0123456789abcdef0123456789abcdef01",
            true,
            false,
            vec![("ep01.mkv", 1)],
        );
        let uri = to_magnet_uri(&t);
        assert!(uri.starts_with("magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01"));
        assert!(uri.contains("&dn=MTBB"));
        // Every tracker should be URL-encoded and present.
        for tr in NYAA_TRACKER_SET {
            assert!(uri.contains(&urlencoding::encode(tr).into_owned()));
        }
    }

    #[test]
    fn lookups_go_to_seadex_s_own_host() {
        // `releases.moe` answers with a 301 to this host.
        assert_eq!(
            SEADEX_API,
            "https://seadex.moe/api/collections/entries/records"
        );
    }

    #[test]
    fn magnet_encodes_release_group_with_special_chars() {
        let t = torrent(
            "Yūrei",
            "Nyaa",
            "https://nyaa.si/view/1",
            "aa",
            true,
            false,
            vec![],
        );
        let uri = to_magnet_uri(&t);
        // `ū` is percent-encoded in the `dn=` param.
        assert!(uri.contains("&dn="));
        assert!(!uri.contains("ū"));
    }

    #[test]
    fn magnet_empty_group_is_omitted() {
        let t = torrent(
            "",
            "Nyaa",
            "https://nyaa.si/view/1",
            "aa",
            true,
            false,
            vec![],
        );
        let uri = to_magnet_uri(&t);
        assert!(!uri.contains("&dn="));
    }

    // ── to_nyaa_view_url ───────────────────────────────────────────

    #[test]
    fn view_url_is_passthrough() {
        let t = torrent(
            "MTBB",
            "Nyaa",
            "https://nyaa.si/view/1446994",
            "aa",
            true,
            false,
            vec![],
        );
        assert_eq!(to_nyaa_view_url(&t), "https://nyaa.si/view/1446994");
    }
}
