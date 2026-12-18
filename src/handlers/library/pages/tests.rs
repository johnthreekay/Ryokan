use super::*;
use crate::models::series;

fn unique_media_root(suffix: &str) -> std::path::PathBuf {
    let nonce = format!(
        "ryokan_pages_test_{}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        suffix,
    );
    let root = std::env::temp_dir().join(nonce);
    std::fs::create_dir_all(&root).expect("create media root");
    root
}

fn empty_anime_detail(id: i64, title_english: &str, episodes: Option<i32>) -> anilist::AnimeDetail {
    anilist::AnimeDetail {
        is_adult: false,
        id,
        id_mal: None,
        title_romaji: title_english.to_string(),
        title_english: title_english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes,
        duration: Some(24),
        season: String::new(),
        season_year: Some(2015),
        end_year: Some(2015),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: Vec::new(),
    }
}

/// Issue #45: a BD release can partition a series into more files
/// than AniList reports (Owarimonogatari S1 — AL says 12 eps, the
/// [smol] BD has 13 files because it splits the 48-min aired ep 1
/// back into two halves). Before the fix, `build_episodes` only
/// looped 1..=ep_count, so file 13 was routed to disk by
/// auto-expand but never rendered in the UI. The fix surfaces
/// any on-disk file with ep > ep_count as its own row.
#[tokio::test]
async fn build_episodes_surfaces_on_disk_files_beyond_anilist_episode_count() {
    let db = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21320,
            mal_id: None,
            title: "Owarimonogatari",
            title_romaji: "Owarimonogatari",
            title_english: "Owarimonogatari",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2015),
            end_year: Some(2015),
        },
    )
    .await
    .expect("series upsert");

    // Write 13 synthetic episode files — ep 13 exceeds AL's count.
    let media_root = unique_media_root("surface_beyond_count");
    let series_folder = media_root.join("Owarimonogatari");
    std::fs::create_dir_all(&series_folder).expect("create series dir");
    for ep in 1..=13 {
        let fname = format!("Owarimonogatari - S01E{:02} - Episode.mkv", ep);
        std::fs::write(series_folder.join(&fname), b"x").expect("write ep file");
    }

    // AL reports 12 eps (the on-air ep 1 was a 48-min merged episode).
    let detail = empty_anime_detail(21320, "Owarimonogatari", Some(12));

    let (episodes, on_disk_count, downloaded_count, _size, _monitored) = build_episodes(
        &db,
        &detail,
        Some(series_id),
        "Owarimonogatari",
        media_root.to_str().expect("media root str"),
        false,
    )
    .await;

    // Sorted desc by number, so ep 13 is first.
    assert_eq!(
        episodes.len(),
        13,
        "expected 13 rows (1..=12 from AL count + 13 from disk overflow), got {}",
        episodes.len()
    );
    let ep13 = episodes
        .iter()
        .find(|e| e.number == 13)
        .expect("ep 13 row present");
    assert!(ep13.on_disk, "ep 13 must render as on_disk");
    assert_eq!(on_disk_count, 13, "on_disk_count must include the overflow");
    assert_eq!(downloaded_count, 13, "downloaded_count same");

    // Cleanup (best effort).
    std::fs::remove_dir_all(&media_root).ok();
}

/// Regression guard: when every on-disk file falls within AL's
/// ep_count, the surface-beyond-count pass must not duplicate rows
/// the main loop already rendered.
#[tokio::test]
async fn build_episodes_does_not_duplicate_rows_when_disk_matches_count() {
    let db = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 999,
            mal_id: None,
            title: "Test Series",
            title_romaji: "Test Series",
            title_english: "Test Series",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2020),
            end_year: Some(2020),
        },
    )
    .await
    .expect("series upsert");

    let media_root = unique_media_root("no_duplicates");
    let series_folder = media_root.join("Test Series");
    std::fs::create_dir_all(&series_folder).expect("create series dir");
    for ep in 1..=12 {
        let fname = format!("Test Series - S01E{:02} - Episode.mkv", ep);
        std::fs::write(series_folder.join(&fname), b"x").expect("write ep file");
    }

    let detail = empty_anime_detail(999, "Test Series", Some(12));

    let (episodes, _, _, _, _) = build_episodes(
        &db,
        &detail,
        Some(series_id),
        "Test Series",
        media_root.to_str().expect("media root str"),
        false,
    )
    .await;

    assert_eq!(episodes.len(), 12, "no duplicates: exactly 12 rows");

    std::fs::remove_dir_all(&media_root).ok();
}

/// Issue #45 follow-up: during the download the overflow file isn't
/// on disk yet, but auto-expand has already written a grab-tag row
/// for it. `build_episodes` must surface that tag as a row (in
/// 'grabbed' state) so the user sees the extra episode's download
/// progress immediately — not just after post-processing runs.
#[tokio::test]
async fn build_episodes_surfaces_grab_tags_beyond_ep_count_without_disk_file() {
    use crate::services::source::ClassificationResult;

    let db = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21262,
            mal_id: None,
            title: "Owarimonogatari",
            title_romaji: "Owarimonogatari",
            title_english: "Owarimonogatari",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2015),
            end_year: Some(2015),
        },
    )
    .await
    .expect("series upsert");

    // Write a grab tag for ep 13 (AL-overflow) — simulates what
    // auto_expand::expand_from_files does when it backfills a tag
    // for a parent file whose parsed ep exceeds AL's count.
    crate::models::episode_tags::record_grab(
        &db,
        series_id,
        13,
        &ClassificationResult::unknown(),
        "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
        "smol",
        0,
        true,
    )
    .await
    .expect("record_grab for ep 13");

    // Empty media root — torrent is still downloading, nothing
    // has landed in the library folder yet.
    let media_root = unique_media_root("surfaces_grab_tag_no_disk");
    let series_folder = media_root.join("Owarimonogatari");
    std::fs::create_dir_all(&series_folder).expect("create series dir");

    let detail = empty_anime_detail(21262, "Owarimonogatari", Some(12));

    let (episodes, on_disk_count, downloaded_count, _size, _monitored) = build_episodes(
        &db,
        &detail,
        Some(series_id),
        "Owarimonogatari",
        media_root.to_str().expect("media root str"),
        false,
    )
    .await;

    assert_eq!(
        episodes.len(),
        13,
        "expected 13 rows (1..=12 from AL + overflow E13 from grab tag), got {}",
        episodes.len()
    );
    let ep13 = episodes
        .iter()
        .find(|e| e.number == 13)
        .expect("ep 13 row present from grab tag");
    assert!(!ep13.on_disk, "no disk file yet, so on_disk must be false");
    assert!(!ep13.downloaded, "tag state is 'grabbed', not 'completed'");
    assert_eq!(ep13.quality_state, "grabbed");
    assert_eq!(on_disk_count, 0, "nothing on disk yet");
    assert_eq!(downloaded_count, 0, "nothing completed yet");

    std::fs::remove_dir_all(&media_root).ok();
}

// ── Pure-helper coverage ──────────────────────────────────────────
//
// The async/DB-bound `build_episodes` tests above pin the heaviest
// user-visible flows. The helpers in this section are the small
// pure functions the page renderers fan out to — they're the
// load-bearing invariants every relation card / episode list /
// size-display string passes through. None had unit tests before
// this commit.

/// Zero-init `RelatedEntry`. Tests mutate only the fields that
/// matter to the case so the assertion focus is on what's being
/// pinned, not on a wall of empty positional args.
fn default_relation() -> anilist::RelatedEntry {
    anilist::RelatedEntry {
        id: 1,
        id_mal: None,
        title_romaji: String::new(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: String::new(),
        status: String::new(),
        status_display: String::new(),
        episodes: None,
        relation_type: String::new(),
        season_year: None,
        media_type: String::new(),
    }
}

// ── format_relation_label ────────────────────────────────────────

#[test]
fn format_relation_label_known_types_get_friendly_names() {
    assert_eq!(format_relation_label("PREQUEL"), "Prequel");
    assert_eq!(format_relation_label("SEQUEL"), "Sequel");
    assert_eq!(format_relation_label("SIDE_STORY"), "Side Story");
    assert_eq!(format_relation_label("SPIN_OFF"), "Spin Off");
}

#[test]
fn format_relation_label_unknown_type_replaces_underscores() {
    // AL adds new relation_type variants periodically (most
    // recently `CONTAINS`). The fallback turns underscores into
    // spaces so the new variant renders readably without a code
    // change.
    assert_eq!(format_relation_label("BRAND_NEW_TYPE"), "BRAND NEW TYPE");
    assert_eq!(format_relation_label(""), "");
}

// ── non_empty_or ──────────────────────────────────────────────────

#[test]
fn non_empty_or_uses_value_when_non_empty() {
    assert_eq!(non_empty_or("real", "fallback"), "real");
}

#[test]
fn non_empty_or_falls_back_on_whitespace() {
    // Trim before the empty-check — `"   "` is a fallback case,
    // not a value the user intended to display.
    assert_eq!(non_empty_or("", "fallback"), "fallback");
    assert_eq!(non_empty_or("   ", "fallback"), "fallback");
    assert_eq!(non_empty_or("\t\n", "fallback"), "fallback");
}

// ── preferred_title ──────────────────────────────────────────────

#[test]
fn preferred_title_prefers_english_then_romaji_then_native() {
    // Order is fixed: english > romaji > native. A regression in
    // the priority would break every "Show: <title>" label across
    // the UI.
    assert_eq!(preferred_title("Eng", "Rom", "Nat"), "Eng");
    assert_eq!(preferred_title("", "Rom", "Nat"), "Rom");
    assert_eq!(preferred_title("", "", "Nat"), "Nat");
    assert_eq!(preferred_title("", "", ""), "");
}

// ── format_size ──────────────────────────────────────────────────

#[test]
fn format_size_zero_returns_empty_string() {
    // The "size unknown / not yet measured" sentinel renders blank
    // rather than `"0 MiB"` which would clutter every ungrabbed
    // episode row.
    assert_eq!(format_size(0), "");
}

#[test]
fn format_size_uses_mib_under_1_gib() {
    // 100 MiB → "100 MiB"; integer-rounded.
    assert_eq!(format_size(100 * 1024 * 1024), "100 MiB");
    // 500 MiB.
    assert_eq!(format_size(500 * 1024 * 1024), "500 MiB");
}

#[test]
fn format_size_uses_kib_under_1_mib() {
    // A library of `.strm` stubs, a few bytes each, read "0 MiB".
    assert_eq!(format_size(40), "1 KiB");
    assert_eq!(format_size(300 * 1024), "300 KiB");
    assert_eq!(format_size(1024 * 1024), "1 MiB");
}

#[test]
fn format_size_uses_gib_at_or_above_1_gib() {
    // Boundary: exactly 1 GiB → "1.0 GiB". One decimal precision.
    assert_eq!(format_size(1024 * 1024 * 1024), "1.0 GiB");
    // Typical BD episode (~1.5 GiB).
    assert_eq!(
        format_size((1.5_f64 * 1024.0 * 1024.0 * 1024.0) as u64),
        "1.5 GiB"
    );
    // Full season pack.
    assert_eq!(format_size(20 * 1024 * 1024 * 1024), "20.0 GiB");
}

// ── relation_identity_key ────────────────────────────────────────

#[test]
fn relation_identity_key_prefers_the_anilist_id() {
    // #292: two AniList entries can share a MAL id (Steel Ball Run's
    // 1st STAGE and 2nd - 3rd STAGE, MAL 61469). Keyed on MAL, each
    // dropped the other as a link to itself.
    assert_eq!(relation_identity_key(190327, Some(61469)), "al:190327");
    assert_ne!(
        relation_identity_key(190327, Some(61469)),
        relation_identity_key(210482, Some(61469))
    );
}

#[test]
fn relation_identity_key_uses_the_mal_id_without_an_anilist_id() {
    assert_eq!(relation_identity_key(-99, Some(99)), "mal:99");
    assert_eq!(relation_identity_key(-99, None), "provider:-99");
    assert_eq!(relation_identity_key(0, None), "provider:0");
}

#[test]
fn same_relation_entry_crosses_providers_but_not_split_siblings() {
    use crate::models::local_metadata::same_relation_entry;
    // Split siblings are different entries.
    assert!(!same_relation_entry(
        (190327, Some(61469)),
        (210482, Some(61469))
    ));
    assert!(same_relation_entry(
        (190327, Some(61469)),
        (190327, Some(61469))
    ));
    // A MAL-sourced relation is the AniList entry carrying its MAL id,
    // so a MAL relation pointing back at an AniList page is still self.
    assert!(same_relation_entry(
        (-61469, Some(61469)),
        (190327, Some(61469))
    ));
    assert!(same_relation_entry((-5, Some(5)), (-5, None)));
    assert!(!same_relation_entry((-5, Some(5)), (-6, Some(6))));
}

// ── relation_richness ────────────────────────────────────────────

#[test]
fn relation_richness_zero_for_empty_relation() {
    assert_eq!(relation_richness(&default_relation()), 0);
}

#[test]
fn relation_richness_scores_each_field() {
    // The formula awards: cover=4, format=2, status=2, episodes=1,
    // title=1. Pin each via a relation that has only that field.
    let mut cover_only = default_relation();
    cover_only.cover_url = "url".to_string();
    assert_eq!(relation_richness(&cover_only), 4);

    let mut format_only = default_relation();
    format_only.format = "TV".to_string();
    assert_eq!(relation_richness(&format_only), 2);

    let mut status_only = default_relation();
    status_only.status = "FINISHED".to_string();
    assert_eq!(relation_richness(&status_only), 2);

    let mut episodes_only = default_relation();
    episodes_only.episodes = Some(12);
    assert_eq!(relation_richness(&episodes_only), 1);

    let mut title_only = default_relation();
    title_only.title_english = "Eng".to_string();
    assert_eq!(relation_richness(&title_only), 1);
}

#[test]
fn relation_richness_treats_tba_as_missing() {
    // AL emits "TBA" for unscheduled metadata; the richness
    // function discounts it as "no signal" rather than counting
    // it as present.
    let mut tba = default_relation();
    tba.title_english = "Eng".to_string();
    tba.format = "TBA".to_string();
    tba.status = "TBA".to_string();
    // Only the title contributes (1).
    assert_eq!(relation_richness(&tba), 1);
}

#[test]
fn relation_richness_zero_episodes_does_not_count() {
    // `episodes: Some(0)` (e.g., an unscheduled cour) contributes
    // nothing — the gate is `> 0`.
    let mut zero_eps = default_relation();
    zero_eps.title_english = "Eng".to_string();
    zero_eps.episodes = Some(0);
    assert_eq!(relation_richness(&zero_eps), 1);
}

// ── merge_relation_metadata ──────────────────────────────────────

#[test]
fn merge_relation_metadata_keeps_primary_when_complete() {
    // Primary has every field — fallback's data is never read.
    let mut primary = default_relation();
    primary.title_english = "Eng".to_string();
    primary.title_romaji = "Rom".to_string();
    primary.cover_url = "url".to_string();
    primary.format = "TV".to_string();
    primary.status = "FINISHED".to_string();
    primary.episodes = Some(12);
    primary.season_year = Some(2024);
    primary.id_mal = Some(99);
    primary.media_type = "ANIME".to_string();

    let mut fallback = default_relation();
    fallback.title_english = "Other".to_string();
    fallback.format = "OVA".to_string();
    fallback.episodes = Some(1);
    fallback.id_mal = Some(1);

    let merged = merge_relation_metadata(&primary, &fallback);
    assert_eq!(merged.title_english, "Eng");
    assert_eq!(merged.format, "TV");
    assert_eq!(merged.episodes, Some(12));
    assert_eq!(merged.id_mal, Some(99));
}

#[test]
fn merge_relation_metadata_fills_empty_fields_from_fallback() {
    // Primary missing every field — every fallback value lands.
    let primary = default_relation();
    let mut fallback = default_relation();
    fallback.title_english = "Eng".to_string();
    fallback.title_romaji = "Rom".to_string();
    fallback.cover_url = "url".to_string();
    fallback.format = "TV".to_string();
    fallback.status = "FINISHED".to_string();
    fallback.episodes = Some(12);
    fallback.season_year = Some(2024);
    fallback.id_mal = Some(99);
    fallback.media_type = "ANIME".to_string();

    let merged = merge_relation_metadata(&primary, &fallback);
    assert_eq!(merged.title_english, "Eng");
    assert_eq!(merged.title_romaji, "Rom");
    assert_eq!(merged.cover_url, "url");
    assert_eq!(merged.format, "TV");
    assert_eq!(merged.status, "FINISHED");
    assert_eq!(merged.episodes, Some(12));
    assert_eq!(merged.season_year, Some(2024));
    assert_eq!(merged.id_mal, Some(99));
    assert_eq!(merged.media_type, "ANIME");
}

#[test]
fn merge_relation_metadata_treats_tba_as_replaceable() {
    // TBA is a placeholder, not data. Both the format and status
    // arms have a `|| field == "TBA"` clause so a fallback with
    // real metadata wins over a TBA primary.
    let mut primary = default_relation();
    primary.title_english = "Eng".to_string();
    primary.format = "TBA".to_string();
    primary.status = "TBA".to_string();

    let mut fallback = default_relation();
    fallback.format = "TV".to_string();
    fallback.status = "FINISHED".to_string();

    let merged = merge_relation_metadata(&primary, &fallback);
    assert_eq!(merged.format, "TV");
    assert_eq!(merged.status, "FINISHED");
}

#[test]
fn merge_relation_metadata_replaces_zero_episodes_with_fallback() {
    // `episodes == Some(0)` is treated as "unknown" for merge
    // purposes — same as `None`. A fallback with real data wins.
    let mut primary = default_relation();
    primary.title_english = "Eng".to_string();
    primary.format = "TV".to_string();
    primary.episodes = Some(0);

    let mut fallback = default_relation();
    fallback.episodes = Some(12);

    let merged = merge_relation_metadata(&primary, &fallback);
    assert_eq!(merged.episodes, Some(12));
}

// ── episode_needs_kitsu_backfill ─────────────────────────────────

#[test]
fn episode_needs_kitsu_backfill_short_series_never_backfills() {
    // 1-episode series (movies / OVAs) never trigger the Kitsu
    // round-trip, even if Jikan returned nothing — the backfill
    // overhead isn't worth it for one missing title.
    for ep_count in [0, 1] {
        assert!(!episode_needs_kitsu_backfill(ep_count, |_| false));
    }
}

#[test]
fn episode_needs_kitsu_backfill_under_tolerance_skips() {
    // 12-episode series, 5 missing — under the 10-ep tolerance.
    // Skip the backfill: Jikan/MAL is allowed to lag a handful of
    // recent episodes on a still-airing show without forcing the
    // Kitsu HTTP round-trip.
    let missing_eps: std::collections::HashSet<i32> = (1..=5).collect();
    assert!(!episode_needs_kitsu_backfill(12, |ep| {
        !missing_eps.contains(&ep)
    }));
}

#[test]
fn episode_needs_kitsu_backfill_over_tolerance_triggers() {
    // 24-episode series, 11 missing — over the 10-ep tolerance.
    // Backfill fires.
    let missing_eps: std::collections::HashSet<i32> = (1..=11).collect();
    assert!(episode_needs_kitsu_backfill(24, |ep| {
        !missing_eps.contains(&ep)
    }));
}

#[test]
fn episode_needs_kitsu_backfill_complete_jikan_skips() {
    // All titles present — no backfill needed.
    assert!(!episode_needs_kitsu_backfill(24, |_| true));
}

// ── should_persist_detail_cache (handlers/library/reconcile) ─────
//
// Tested here rather than in reconcile.rs because the helper is
// private — keeping the test next to other library-handler
// helpers means the suite has one obvious home.

#[test]
fn should_persist_detail_cache_sentinel_anilist_id_always_persists() {
    // Negative anilist_id is the Jikan-fallback sentinel
    // (-mal_id). For these rows the AL detail can never match
    // (the row has no AL identity yet); the cache write is the
    // only way the metadata-cache → relations chain ever
    // populates. Always persist.
    let detail = empty_anime_detail(123, "Show", None);
    assert!(super::super::reconcile::should_persist_detail_cache_for_test(-999, &detail));
    // Zero anilist_id (theoretically impossible after the
    // negative-ID-sentinel sweep, but defensive) also persists.
    assert!(super::super::reconcile::should_persist_detail_cache_for_test(0, &detail));
}

#[test]
fn should_persist_detail_cache_real_anilist_id_requires_match() {
    let detail = empty_anime_detail(42, "Show", None);
    // Match → persist.
    assert!(super::super::reconcile::should_persist_detail_cache_for_test(42, &detail));
    // Mismatch → don't persist (the detail is for a different AL entry).
    assert!(
        !super::super::reconcile::should_persist_detail_cache_for_test(
            42,
            &empty_anime_detail(99, "Show", None)
        )
    );
    // Detail.id = 0 → don't persist (defensive, matches the
    // `id > 0` guard the AL parse path enforces).
    assert!(
        !super::super::reconcile::should_persist_detail_cache_for_test(
            42,
            &empty_anime_detail(0, "Show", None)
        )
    );
}

// ── normalize_system_tab (handlers/system) ───────────────────────

#[test]
fn normalize_system_tab_known_tabs_pass_through() {
    for tab in ["debug", "rss", "tasks", "review"] {
        assert_eq!(
            crate::handlers::system::normalize_system_tab_for_test(Some(tab.into())),
            tab
        );
    }
}

#[test]
fn normalize_system_tab_retired_help_and_scoring_fall_back_to_the_default() {
    // The scoring reference and the help page moved to the docs site;
    // an old bookmark lands on the default tab instead of a blank one.
    let default = crate::handlers::system::normalize_system_tab_for_test(None);
    for old in ["help", "scoring"] {
        assert_eq!(
            crate::handlers::system::normalize_system_tab_for_test(Some(old.into())),
            default,
            "{old}"
        );
    }
}

#[test]
fn series_template_title_cell_is_always_clickable() {
    // Pins that the title-cell fallback (every row without a title)
    // renders as a clickable `ep-title-btn` button, never an
    // unclickable `<span class="ep-missing-text">` standalone.
    //
    // History: the original tag-overflow fix (b959c0c) widened a guard
    // to include `quality_state` and `downloaded`, but missed
    // main-loop rows where empty-title placeholder rows in
    // `series_episode_metadata` had promoted ep_count past the real
    // aired count (the One Piece 1157-1160 case — Jikan / Kitsu
    // hadn't seen the eps yet, the metadata-sync wrote
    // `source="series"` placeholders, which inflated cached_eps.len()
    // and pushed those rows into the main 1..=ep_count loop with no
    // tag, no disk file, no title → branch 3 → unclickable).
    //
    // Collapsing branches 2 and 3 makes this whole class of bug
    // impossible: every title-less row goes through the same
    // button. The grab-history modal renders fine on empty data
    // (the JS at series.js:145 covers the missing bits).
    let template = include_str!("../../../../templates/series.html");
    // Pin: the title-less span lives inside the title-cell button,
    // whose clicks the row listener in series_episode_actions.js takes.
    // The very next line after its open tag (after the comment that
    // trims the whitespace between them) being our span proves the span
    // is wrapped by a button.
    let inside_button = "<button class=\"ep-title-btn ep-title-none\">\n                            {#- -#}\n                            <span class=\"ep-missing-text\">Episode {{ ep.number }}</span>";
    assert!(
        template.contains(inside_button),
        "series.html must keep the title-less row's `<span class=\"ep-missing-text\">Episode N</span>` immediately inside an `ep-title-btn` button so the row is clickable for grab history"
    );
    // Pin: there's no second `<span class="ep-missing-text">Episode {{ ep.number }}</span>`
    // outside the button — we expect exactly one occurrence in the
    // whole template, and it's the one inside the button. A
    // standalone duplicate would be the unclickable branch we
    // removed.
    let occurrences = template
        .matches("<span class=\"ep-missing-text\">Episode {{ ep.number }}</span>")
        .count();
    assert_eq!(
        occurrences, 1,
        "series.html must contain exactly one `<span class=\"ep-missing-text\">Episode N</span>` (inside the title-cell button); a second occurrence would be the unclickable standalone branch the title-cell collapse removed"
    );
}

#[test]
fn normalize_system_tab_unknown_or_missing_defaults_to_logs() {
    // Logs is the safest landing — the user can always see what's
    // going on from the logs tab.
    assert_eq!(
        crate::handlers::system::normalize_system_tab_for_test(None),
        "logs"
    );
    assert_eq!(
        crate::handlers::system::normalize_system_tab_for_test(Some("garbage".into())),
        "logs"
    );
    assert_eq!(
        crate::handlers::system::normalize_system_tab_for_test(Some("".into())),
        "logs"
    );
}

#[test]
fn misgrabs_tab_is_recognized() {
    assert_eq!(
        crate::handlers::system::normalize_system_tab_for_test(Some("misgrabs".into())),
        "misgrabs"
    );
}

/// A season in progress whose provider has no episode list (every air
/// date blank): the airing schedule says which episodes have aired, so
/// the ones before the next slot are missing, not unaired. They all
/// read as unaired when only the series status was asked.
#[tokio::test]
async fn undated_episodes_before_the_next_airing_slot_are_missing_not_unaired() {
    let db = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");
    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 152677,
            mal_id: None,
            title: "Airing Show",
            title_romaji: "Airing Show",
            title_english: "Airing Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "RELEASING",
            episodes: Some(13),
            season_year: Some(2026),
            end_year: None,
        },
    )
    .await
    .expect("series upsert");
    // Past slots are pruned, so only episodes 7 onward have a row.
    for ep in 7..=13 {
        sqlx::query(
            "INSERT INTO episode_airings (series_id, episode, airing_at)
             VALUES (?, ?, unixepoch() + ? * 604800 + 3600)",
        )
        .bind(series_id)
        .bind(ep)
        .bind(ep - 7)
        .execute(&db)
        .await
        .expect("airing row");
    }
    let media_root = unique_media_root("undated_airing");
    std::fs::create_dir_all(&media_root).expect("media root");
    let mut detail = empty_anime_detail(152677, "Airing Show", Some(13));
    detail.status = "RELEASING".to_string();

    let unaired_of = |episodes: &[Episode]| -> Vec<i32> {
        let mut v: Vec<i32> = episodes
            .iter()
            .filter(|e| e.unaired)
            .map(|e| e.number)
            .collect();
        v.sort_unstable();
        v
    };
    let (episodes, ..) = build_episodes(
        &db,
        &detail,
        Some(series_id),
        "Airing Show",
        media_root.to_str().expect("media root str"),
        false,
    )
    .await;
    assert_eq!(unaired_of(&episodes), (7..=13).collect::<Vec<_>>());

    // An untracked series has no schedule rows: the detail's next
    // airing episode answers instead.
    detail.next_airing_episode = Some(4);
    let (episodes, ..) = build_episodes(
        &db,
        &detail,
        None,
        "",
        media_root.to_str().expect("str"),
        false,
    )
    .await;
    assert_eq!(unaired_of(&episodes), (4..=13).collect::<Vec<_>>());

    // With neither, a releasing series' undated episodes stay unaired.
    detail.next_airing_episode = None;
    let (episodes, ..) = build_episodes(
        &db,
        &detail,
        None,
        "",
        media_root.to_str().expect("str"),
        false,
    )
    .await;
    assert_eq!(unaired_of(&episodes), (1..=13).collect::<Vec<_>>());

    std::fs::remove_dir_all(&media_root).ok();
}

/// A late-night episode airs on the UTC day before its date in Japan.
/// The schedule has its exact time, so once that has passed the episode
/// is missing, not unaired; and an evening episode dated today is still
/// unaired until its slot comes.
#[tokio::test]
async fn an_airing_slot_decides_before_the_provider_date() {
    let db = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");
    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 152678,
            mal_id: None,
            title: "Late Show",
            title_romaji: "Late Show",
            title_english: "Late Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "RELEASING",
            episodes: Some(4),
            season_year: Some(2026),
            end_year: None,
        },
    )
    .await
    .expect("series upsert");
    // Episode 2 aired an hour ago and is dated tomorrow. Episode 3 is
    // dated today and airs in two hours.
    for (ep, days, offset) in [
        (1, -7, -608_400_i64),
        (2, 1, -3_600),
        (3, 0, 7_200),
        (4, 7, 612_000),
    ] {
        sqlx::query(
            "INSERT INTO series_episode_metadata (series_id, episode_number, title, aired, source)
             VALUES (?, ?, 'e', date('now', ? || ' days'), 'jikan')",
        )
        .bind(series_id)
        .bind(ep)
        .bind(days)
        .execute(&db)
        .await
        .expect("episode row");
        sqlx::query(
            "INSERT INTO episode_airings (series_id, episode, airing_at)
             VALUES (?, ?, unixepoch() + ?)",
        )
        .bind(series_id)
        .bind(ep)
        .bind(offset)
        .execute(&db)
        .await
        .expect("airing row");
    }
    let media_root = unique_media_root("slot_before_date");
    std::fs::create_dir_all(&media_root).expect("media root");
    let mut detail = empty_anime_detail(152678, "Late Show", Some(4));
    detail.status = "RELEASING".to_string();
    let (episodes, ..) = build_episodes(
        &db,
        &detail,
        Some(series_id),
        "Late Show",
        media_root.to_str().expect("media root str"),
        false,
    )
    .await;
    let mut unaired: Vec<i32> = episodes
        .iter()
        .filter(|e| e.unaired)
        .map(|e| e.number)
        .collect();
    unaired.sort_unstable();
    assert_eq!(unaired, [3, 4]);
    std::fs::remove_dir_all(&media_root).ok();
}

// ── The library grid ──

async fn library_page(state: &crate::AppState, sort: Option<&str>) -> String {
    index(
        State(state.clone()),
        Query(LibraryIndexQuery {
            sort: sort.map(str::to_string),
            ..Default::default()
        }),
    )
    .await
    .0
}

/// The card lost its tag row in the redesign, the user's own score
/// with it, while the Sort menu kept "My score": the grid could be
/// put in an order no card explained.
#[tokio::test]
async fn cards_show_the_user_s_score_only_while_sorted_by_it() {
    let db = crate::test_support::in_memory_pool().await;
    crate::models::external_accounts::link(
        &db,
        crate::models::external_accounts::LinkRequest {
            provider: crate::models::external_accounts::PROVIDER_ANILIST.to_string(),
            provider_user_id: "1".to_string(),
            username: "u".to_string(),
            access_token: "tok".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .unwrap();
    let rated = crate::test_support::seed_series(&db, 1, "Rated").await;
    crate::test_support::seed_series(&db, 2, "Unrated").await;
    sqlx::query("UPDATE series SET user_score = 8 WHERE id = ?")
        .bind(rated)
        .execute(&db)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db, None);

    let by_score = library_page(&state, Some("score")).await;
    assert!(by_score.contains("library-grid-scores"), "{by_score}");
    assert_eq!(
        by_score.matches("tag-user-score").count(),
        1,
        "the rated series shows its score, the unrated one nothing"
    );
    assert!(by_score.contains("You: 8"), "{by_score}");

    for sort in [None, Some("title_asc")] {
        let page = library_page(&state, sort).await;
        assert!(!page.contains("library-grid-scores"), "{sort:?}");
        assert!(!page.contains("tag-user-score"), "{sort:?}");
    }
}

/// A grab ahead of the first air date has no "N of M aired" to give;
/// the rewritten label said "0 of 0 aired episodes on disk".
#[tokio::test]
async fn a_download_before_anything_has_aired_is_just_downloading() {
    let db = crate::test_support::in_memory_pool().await;
    let id = crate::test_support::seed_series(&db, 1, "Not Out Yet").await;
    crate::models::episode_tags::record_grab(
        &db,
        id,
        1,
        &crate::services::source::ClassificationResult::unknown(),
        "[Group] Not Out Yet - 01",
        "Group",
        0,
        false,
    )
    .await
    .unwrap();
    let state = crate::test_support::build_test_app_state(db, None);
    let page = library_page(&state, None).await;
    assert!(page.contains(r#"title="Downloading""#), "{page}");
    assert!(!page.contains("0 of 0"), "{page}");
}

async fn library_filtered(state: &crate::AppState, filter: &str) -> String {
    index(
        State(state.clone()),
        Query(LibraryIndexQuery {
            filter: Some(filter.to_string()),
            ..Default::default()
        }),
    )
    .await
    .0
}

/// A series row with an episode count and a status, and which of its
/// episodes are monitored.
async fn seed_counted(
    db: &sqlx::SqlitePool,
    anilist_id: i64,
    title: &str,
    episodes: Option<i32>,
    status: &str,
    monitored: &[i32],
) -> i64 {
    let id = crate::test_support::seed_series(db, anilist_id, title).await;
    sqlx::query("UPDATE series SET episodes = ?, status = ?, monitor_mode = 'future' WHERE id = ?")
        .bind(episodes)
        .bind(status)
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    let states: Vec<_> = (1..=episodes.unwrap_or(0))
        .map(|n| crate::models::monitoring::EpisodeMonitorState {
            episode_number: n,
            monitored: monitored.contains(&n),
        })
        .collect();
    crate::models::monitoring::replace_series_states(db, id, &states)
        .await
        .unwrap();
    id
}

/// What "missing" means on a card, and what the Filter menu's Missing
/// episodes keeps. Two things were wrong: a series with a download in
/// flight dropped out of the filter (it went by the bar's color, and
/// purple outranks red), and a series whose missing episodes nobody had
/// asked for (everything before the join point under `future`) was red
/// and listed, while the Wanted page had nothing for it.
#[tokio::test]
async fn missing_goes_by_monitored_episodes_whatever_the_bar_shows() {
    let db = crate::test_support::in_memory_pool().await;
    // Five aired, none here. Episodes 4 and 5 are wanted; 5 is
    // downloading, so the bar is purple, and 4 is still missing.
    let downloading = seed_counted(&db, 1, "Downloading One", Some(5), "FINISHED", &[4, 5]).await;
    crate::models::episode_tags::record_grab(
        &db,
        downloading,
        5,
        &crate::services::source::ClassificationResult::unknown(),
        "[Group] Downloading One - 05",
        "Group",
        0,
        false,
    )
    .await
    .unwrap();
    // Five aired, none here, none wanted.
    seed_counted(&db, 2, "Nobody Asked", Some(5), "FINISHED", &[]).await;
    // Five aired, none here, all wanted.
    seed_counted(
        &db,
        3,
        "Plainly Missing",
        Some(5),
        "FINISHED",
        &[1, 2, 3, 4, 5],
    )
    .await;
    let state = crate::test_support::build_test_app_state(db, None);

    let all = library_filtered(&state, "").await;
    assert!(all.contains("card-progress-downloading"), "{all}");
    assert!(
        all.contains("Missing episodes, not monitored: 0 of 5"),
        "aired episodes nobody asked for are orange, not red: {all}"
    );
    assert!(all.contains("Missing episodes, monitored: 0 of 5"), "{all}");

    let missing = library_filtered(&state, "missing").await;
    assert!(
        missing.contains("Downloading One"),
        "one episode in flight does not hide the one still missing: {missing}"
    );
    assert!(missing.contains("Plainly Missing"), "{missing}");
    assert!(
        !missing.contains("Nobody Asked"),
        "nothing wanted is missing here, as on the Wanted page: {missing}"
    );
}

/// A card counts against every episode of an ended series, dated in the
/// cached episode list or not. MAL lists Suzumiya Haruhi no Yuuutsu
/// (2009) as 14 episodes and AniList as 28, so 14 rows had dates: with
/// all 28 here the card read "28 of 14", and with none here only 14
/// counted as missing. A series still airing keeps going by its dates.
#[tokio::test]
async fn an_ended_series_card_counts_every_episode_dated_or_not() {
    let db = crate::test_support::in_memory_pool().await;
    let everything: Vec<i32> = (1..=28).collect();
    let complete = seed_counted(&db, 1, "All Here", Some(28), "FINISHED", &[]).await;
    let absent = seed_counted(&db, 2, "None Here", Some(28), "FINISHED", &everything).await;
    let airing = seed_counted(&db, 3, "Still Airing", Some(28), "RELEASING", &[]).await;
    for id in [complete, absent, airing] {
        for ep in 1..=28 {
            sqlx::query(
                "INSERT INTO series_episode_metadata (series_id, episode_number, aired, source)
                 VALUES (?, ?, ?, 'jikan')",
            )
            .bind(id)
            .bind(ep)
            .bind(if ep <= 14 { "2009-05-22" } else { "" })
            .execute(&db)
            .await
            .unwrap();
        }
    }
    for (id, last) in [(complete, 28), (airing, 14)] {
        for ep in 1..=last {
            crate::models::episode_tags::record_grab(
                &db,
                id,
                ep,
                &crate::services::source::ClassificationResult::unknown(),
                "[Group] Show",
                "Group",
                0,
                false,
            )
            .await
            .unwrap();
        }
        let here: Vec<i32> = (1..=last).collect();
        crate::models::episode_tags::mark_completed(&db, id, &here)
            .await
            .unwrap();
    }
    let state = crate::test_support::build_test_app_state(db, None);
    let page = library_filtered(&state, "").await;
    assert!(page.contains("Ended: all 28 episodes downloaded"), "{page}");
    assert!(
        page.contains("Missing episodes, monitored: 0 of 28 aired episodes downloaded"),
        "{page}"
    );
    assert!(
        page.contains("Continuing: all 14 aired episodes downloaded"),
        "{page}"
    );
}

/// f25: a file numbered past the series' count (a bundled `S01E13` OVA)
/// counted as one of its twelve, so eleven episodes and the extra read
/// as complete.
#[tokio::test]
async fn a_card_counts_the_series_own_episodes_only() {
    let db = crate::test_support::in_memory_pool().await;
    let root = tempfile::tempdir().unwrap();
    crate::models::config::save_config(
        &db,
        &crate::models::config::Config {
            media_root: root.path().to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = seed_counted(&db, 1, "Extra Show", Some(12), "FINISHED", &[]).await;
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
    let folder = root.path().join(folder);
    std::fs::create_dir_all(&folder).unwrap();
    for ep in (1..=11).chain([13]) {
        std::fs::write(folder.join(format!("Extra Show - S01E{ep:02}.mkv")), b"x").unwrap();
    }
    let state = crate::test_support::build_test_app_state(db, None);
    let page = library_filtered(&state, "").await;
    assert!(page.contains("11 of 12 aired episodes"), "{page}");
}

/// A sequel kept under its own season, by the page and by its card: its
/// `S02Exx` files are its episodes. One whose season nothing gives keeps
/// reading as missing on the page, and its card does not say that
/// anything wanted is: Wanted lists nothing for it.
#[tokio::test]
async fn a_sequel_s_own_season_files_are_its_episodes_on_the_page_and_the_card() {
    let db = crate::test_support::in_memory_pool().await;
    let root = tempfile::tempdir().unwrap();
    crate::models::config::save_config(
        &db,
        &crate::models::config::Config {
            media_root: root.path().to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut on_disk = Vec::new();
    for (anilist_id, title) in [(71, "Kept Show Season 2"), (72, "Kept Show: Farmland")] {
        let id = seed_counted(&db, anilist_id, title, Some(3), "FINISHED", &[1, 2, 3]).await;
        let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
        let season = root.path().join(&folder).join("Season 02");
        std::fs::create_dir_all(&season).unwrap();
        for ep in 1..=3 {
            std::fs::write(season.join(format!("Kept Show - S02E{ep:02}.mkv")), b"x").unwrap();
        }
        let detail = empty_anime_detail(anilist_id, title, Some(3));
        let (episodes, count, _, _, _) = build_episodes(
            &db,
            &detail,
            Some(id),
            &folder,
            root.path().to_str().unwrap(),
            false,
        )
        .await;
        assert_eq!(episodes.len(), 3, "{title}: no second row for a file");
        on_disk.push(count);
    }
    assert_eq!(on_disk, [3, 0]);

    let state = crate::test_support::build_test_app_state(db, None);
    let page = library_filtered(&state, "").await;
    assert!(page.contains("Ended: all 3 episodes downloaded"), "{page}");
    assert!(
        page.contains("Missing episodes, not monitored: 0 of 3 aired episodes"),
        "{page}"
    );
    assert!(!page.contains("Missing episodes, monitored"), "{page}");
}

/// A finished series no provider has given an episode count for has
/// nothing to count against. The bar said "Ended: all 0 episodes
/// downloaded", in green, with nothing on disk.
#[tokio::test]
async fn a_finished_series_with_no_episode_count_is_not_called_complete() {
    let db = crate::test_support::in_memory_pool().await;
    seed_counted(&db, 1, "Count Unknown", None, "FINISHED", &[]).await;
    let state = crate::test_support::build_test_app_state(db, None);
    let page = library_filtered(&state, "").await;
    assert!(page.contains("No episode count known yet"), "{page}");
    assert!(!page.contains("all 0 episodes"), "{page}");
    assert!(!page.contains("card-progress-ended"), "{page}");
}

// ── One title, in the saved language ──

/// The text of every element opened by `open`, up to the next `close`,
/// whitespace trimmed.
fn texts_after<'a>(page: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    page.match_indices(open)
        .map(|(at, _)| {
            let rest = &page[at + open.len()..];
            rest[..rest.find(close).expect("closed")].trim()
        })
        .collect()
}

/// A title is drawn once, in the saved `title_language`, on an episode
/// row and a library card. They used to carry all three languages, one
/// span each, and CSS hid two: 1,180 triplets on One Piece's page.
#[tokio::test]
async fn episode_rows_and_cards_carry_one_title_in_the_saved_language() {
    let db = crate::test_support::in_memory_pool().await;
    let anilist_id: i64 = 4242;
    let series_id = crate::test_support::seed_series(&db, anilist_id, "Stored Title").await;
    sqlx::query(
        "UPDATE series SET title_english = 'English Name', title_romaji = 'Romaji Name', \
         title_native = 'Native Name' WHERE id = ?",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();
    let detail = empty_anime_detail(anilist_id, "English Name", Some(2));
    crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    // Episode 1 has a title in each language; episode 2 has none but
    // the stored one, which every language falls back to.
    let episode = |n: i32, english: &str, romaji: &str, native: &str| {
        crate::models::local_metadata::CachedEpisodeMetadata {
            episode_number: n,
            title: format!("Stored {n}"),
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: native.to_string(),
            aired: String::new(),
            source: "jikan".to_string(),
        }
    };
    crate::models::local_metadata::replace_episode_metadata(
        &db,
        series_id,
        &[
            episode(1, "Ep English", "Ep Romaji", "Ep Native"),
            episode(2, "", "", ""),
        ],
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);

    for (lang, want_ep, want) in [
        ("english", "Ep English", "English Name"),
        ("romaji", "Ep Romaji", "Romaji Name"),
        ("native", "Ep Native", "Native Name"),
    ] {
        sqlx::query("UPDATE config SET title_language = ?")
            .bind(lang)
            .execute(&db)
            .await
            .unwrap();

        let page = series_detail(
            State(state.clone()),
            Path(series_id),
            Query(super::super::SeriesIdKind::default()),
        )
        .await
        .0;
        let rows = texts_after(&page, "<button class=\"ep-title-btn\">", "</button>");
        // Newest episode first, as the table lists them.
        assert_eq!(rows, vec!["Stored 2", want_ep], "{lang}: episode rows");

        let library = library_page(&state, None).await;
        // The tooltip is the title the card shows, in that language
        // too. It was the stored title whatever the setting said.
        let cards = texts_after(
            &library,
            &format!("<p class=\"series-title\" title=\"{want}\">"),
            "</p>",
        );
        assert_eq!(cards, vec![want], "{lang}: library card");
        assert!(
            !library.contains("title=\"Stored Title\""),
            "{lang}: tooltip"
        );
        assert!(!library.contains("title-option"), "{lang}: library page");
    }
}

/// An episode row draws its icons (bookmark, status, the three actions)
/// as CSS masks, so it holds no `<svg>`: five inline icons a row were
/// half the elements of One Piece's 1,180-row page.
#[tokio::test]
async fn episode_rows_hold_no_svg() {
    let db = crate::test_support::in_memory_pool().await;
    let anilist_id: i64 = 4343;
    let series_id = crate::test_support::seed_series(&db, anilist_id, "Icon Title").await;
    let detail = empty_anime_detail(anilist_id, "Icon Title", Some(3));
    crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    sqlx::query("INSERT INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);

    let page = series_detail(
        State(state),
        Path(series_id),
        Query(super::super::SeriesIdKind::default()),
    )
    .await
    .0;
    let start = page.find("<tbody").expect("the episode table");
    let rows = &page[start..start + page[start..].find("</tbody>").expect("closed")];
    assert_eq!(rows.matches("<tr ").count(), 3, "one row an episode");
    for hook in [
        "class=\"ep-mon-btn",
        "ep-status-icon ep-",
        "btn-episode-search",
        "btn-episode-isearch",
        "btn-episode-override",
    ] {
        assert_eq!(rows.matches(hook).count(), 3, "{hook} on every row");
    }
    assert!(!rows.contains("<svg"), "an episode row holds no inline SVG");
    assert!(
        !rows.contains("style=\"margin-right") && !rows.contains("style=\"text-align"),
        "the row's spacing is in pages/series.css"
    );
}

/// The episode rows carry no whitespace between their tags: the
/// template's indentation, repeated over One Piece's 1,180 rows, was a
/// third of the page and some 25,000 text nodes. The space that shows
/// before a review label stays; the three action buttons are spaced by
/// their margin (pages/series.css), with no space between them. A
/// synopsis surely longer than its four lines draws its More button
/// shown.
#[tokio::test]
async fn episode_rows_hold_no_whitespace_between_tags() {
    let db = crate::test_support::in_memory_pool().await;
    let anilist_id: i64 = 4444;
    let series_id = crate::test_support::seed_series(&db, anilist_id, "Lean Title").await;
    let mut detail = empty_anime_detail(anilist_id, "Lean Title", Some(3));
    detail.description = format!("<p>{}</p>", "A long synopsis. ".repeat(50));
    crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    let episode = |n: i32, title: &str| crate::models::local_metadata::CachedEpisodeMetadata {
        episode_number: n,
        title: title.to_string(),
        title_romaji: String::new(),
        title_english: title.to_string(),
        title_native: String::new(),
        aired: String::new(),
        source: "jikan".to_string(),
    };
    // Episode 3 has no title, so its row takes the fallback branch;
    // episode 2 is downloading (the progress bar) and episode 1's grab
    // failed with a tag to review (two labels, a space between them)
    // and a classification (the override button's prefill).
    crate::models::local_metadata::replace_episode_metadata(
        &db,
        series_id,
        &[episode(1, "First Title"), episode(2, "Second Title")],
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state, needs_review, source, resolution, is_remux) \
         VALUES (?, 1, 'BD 1080p', 'failed', 1, 'BluRay', '1080p', 1), (?, 2, 'WEB 1080p', 'grabbed', 0, '', '', 0)",
    )
    .bind(series_id)
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);

    let page = series_detail(
        State(state),
        Path(series_id),
        Query(super::super::SeriesIdKind::default()),
    )
    .await
    .0;
    let start = page.find("<tbody").expect("the episode table");
    let rows = &page[start..start + page[start..].find("</tbody>").expect("closed")];
    assert_eq!(rows.matches("<tr ").count(), 3, "one row an episode");
    assert_eq!(
        rows.matches("class=\"ep-mon-btn").count(),
        3,
        "the bookmark"
    );

    let gaps = regex_lite::Regex::new(r">\s+<").unwrap();
    let gaps: Vec<&str> = gaps.find_iter(rows).map(|m| m.as_str()).collect();
    assert!(
        gaps.iter().all(|gap| *gap == "> <"),
        "whitespace between tags: {gaps:?}"
    );
    assert_eq!(
        rows.matches("</button><button class=\"icon-btn").count(),
        6,
        "no space between a row's three action buttons"
    );
    assert!(
        rows.contains("BD 1080p ✗</span> <span class=\"tag tag-needs-review\""),
        "one space between a row's two labels"
    );
    assert_eq!(gaps.len(), 1, "no other space between tags");
    assert!(rows.contains("<button class=\"ep-title-btn\">First Title</button>"));
    assert!(
        rows.contains(
            "btn-episode-override\" data-class=\"BluRay|1080p|true|false|\" title=\"Override tag\""
        ),
        "a classified episode's override button carries its prefill: {rows}"
    );
    assert_eq!(
        rows.matches("data-class=").count(),
        1,
        "an unclassified one none"
    );
    assert!(rows.contains("<span class=\"ep-missing-text\">Episode 3</span>"));
    assert!(rows.contains(
        "data-original-html=\"<span class='tag tag-quality-grabbed'>WEB 1080p</span>\"><div class=\"dl-progress-wrap\">"
    ));
    assert!(
        page.contains("aria-expanded=\"false\">More</button>"),
        "the More button of a long synopsis is drawn shown"
    );
}

/// An episode row carries no attribute a script or the browser can do
/// without: the bookmark has no hx-* attributes (one listener in
/// series_episode_actions.js posts its clicks; htmx set up each of One
/// Piece's 1,180 bookmarks on its own), no button has an onclick (one
/// listener takes the row's clicks), the status cell draws its icon
/// with no span inside, no button has `type` (the table is in no form)
/// or an `aria-label` that repeats its title, and the title button
/// keeps no copy of the file's name, size or presence (the dialog
/// reads the row's cells). The title is the button's own
/// text, a cell with no tag says Missing or Unaired in its own text,
/// and a row with no file has an empty File name cell. The two search
/// buttons are named by their titles, which name the episode; the
/// script keeps the auto search's as its label before a search
/// rewrites the title (tests/browser/series-rows.spec.js).
#[tokio::test]
async fn episode_rows_carry_no_redundant_attributes_or_elements() {
    let db = crate::test_support::in_memory_pool().await;
    let anilist_id: i64 = 4545;
    let series_id = crate::test_support::seed_series(&db, anilist_id, "Light Rows").await;
    let mut detail = empty_anime_detail(anilist_id, "Light Rows", Some(3));
    detail.status = "RELEASING".to_string();
    crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    // Episodes 1 and 2 aired and have titles; episode 3 has neither, so
    // on a series still airing it reads Unaired.
    let episode = |n: i32| crate::models::local_metadata::CachedEpisodeMetadata {
        episode_number: n,
        title: format!("Title {n}"),
        title_romaji: String::new(),
        title_english: format!("Title {n}"),
        title_native: String::new(),
        aired: "2020-01-01".to_string(),
        source: "jikan".to_string(),
    };
    crate::models::local_metadata::replace_episode_metadata(
        &db,
        series_id,
        &[episode(1), episode(2)],
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);

    let page = series_detail(
        State(state),
        Path(series_id),
        Query(super::super::SeriesIdKind::default()),
    )
    .await
    .0;
    let start = page.find("<tbody").expect("the episode table");
    let rows = &page[start..start + page[start..].find("</tbody>").expect("closed")];
    assert_eq!(
        rows.matches("class=\"ep-mon-btn").count(),
        3,
        "the bookmark"
    );
    for gone in [
        "hx-",
        "onclick",
        "<span class=\"ep-status-icon",
        "data-class",
        "type=\"button\"",
        "data-filename",
        "data-size",
        "data-on-disk",
        "aria-label=\"Auto search",
        "aria-label=\"Interactive search",
        "ep-title-name",
        "ep-missing-label",
        "ep-unaired-label",
        "ep-file-name",
        "title=\"\"",
    ] {
        assert!(!rows.contains(gone), "{gone} in the rows: {rows}");
    }
    assert!(rows.contains("aria-label=\"Monitor episode 2\" title=\""));
    assert!(rows.contains(
        "<button class=\"icon-btn btn-episode-search\" title=\"Auto search episode 2\"></button>"
    ));
    assert!(rows.contains(
        "<button class=\"icon-btn btn-episode-isearch\" title=\"Interactive search episode 2\"></button>"
    ));
    assert!(rows.contains("<button class=\"ep-title-btn\">Title 2</button>"));
    assert!(
        rows.contains(
            "<td class=\"ep-col-status ep-status-icon ep-missing\" title=\"Missing\"></td>"
        )
    );
    assert!(
        rows.contains(
            "<td class=\"ep-col-status ep-status-icon ep-unaired\" title=\"Unaired\"></td>"
        )
    );
    assert!(rows.contains("<td class=\"ep-col-file\"></td>"));
    assert!(rows.contains("<td class=\"ep-col-quality ep-q-missing\">Missing</td>"));
    assert!(rows.contains("<td class=\"ep-col-quality ep-q-unaired\">Unaired</td>"));
    assert!(rows.contains("<span class=\"ep-missing-text\">Episode 3</span>"));
}

fn disk_file(name: &str, first: i32, last: i32, season: Option<i32>) -> media::EpisodeFile {
    media::EpisodeFile {
        filename: name.to_string(),
        episode_number: first,
        episode_last: last,
        season_number: season,
        quality: String::new(),
        size_bytes: 1,
        size_display: String::new(),
        modified_secs: None,
        is_special: false,
    }
}

/// The episode table's disk lookup is built once, and answers exactly
/// what the per-episode scan did: the first own-season file in scan
/// order that holds the episode.
#[test]
fn disk_lookup_keeps_the_first_holder_in_scan_order() {
    let files = vec![
        // Another season's episode 1 is never the series' episode 1.
        disk_file("S02E01.mkv", 1, 1, Some(2)),
        disk_file("E01 first.mkv", 1, 1, None),
        disk_file("S01E01 second.mkv", 1, 1, Some(1)),
        // One file holding two episodes fills both rows.
        disk_file("S01E03-E04.mkv", 3, 4, Some(1)),
        // A later single file for an episode the multi already holds
        // loses to it; one placed before a multi wins.
        disk_file("E04 single.mkv", 4, 4, None),
        disk_file("E06 single.mkv", 6, 6, None),
        disk_file("E05-E06.mkv", 5, 6, None),
        // Past the episode count: not a row of this loop.
        disk_file("E13.mkv", 13, 13, None),
    ];
    let ep_count = 12;
    let files: Vec<_> = crate::services::own_season::OwnSeason::first()
        .read(files, i64::from(ep_count))
        .shown()
        .cloned()
        .collect();
    let lookup = disk_files_by_episode(&files, ep_count);
    let name = |ep: i32| lookup.get(&ep).map(|f| f.filename.as_str());
    assert_eq!(name(1), Some("E01 first.mkv"));
    assert_eq!(name(2), None);
    assert_eq!(name(3), Some("S01E03-E04.mkv"));
    assert_eq!(name(4), Some("S01E03-E04.mkv"));
    assert_eq!(name(5), Some("E05-E06.mkv"));
    assert_eq!(name(6), Some("E06 single.mkv"));
    assert_eq!(name(13), None);

    // The per-episode scan it replaces, for every episode.
    for ep in 1..=ep_count {
        let scanned = files.iter().find(|f| {
            if let Some(s) = f.season_number {
                s == 1 && f.holds(ep)
            } else {
                f.holds(ep)
            }
        });
        assert_eq!(
            lookup.get(&ep).map(|f| f.filename.as_str()),
            scanned.map(|f| f.filename.as_str()),
            "episode {ep}"
        );
    }
}

/// The card's link id and cover as the page resolved them one card at
/// a time before the batched reads, kept here as the reference.
async fn relation_card_one_by_one(
    db: &SqlitePool,
    db_id: Option<i64>,
    rel: &anilist::RelatedEntry,
) -> (i64, bool, String) {
    let (rel_id, rel_mal) = (rel.id, rel.id_mal);
    let mut card = None;
    if rel_id > 0
        && let Ok(Some(row)) = series::get_by_anilist_id(db, rel_id).await
    {
        card = Some(row.id);
    }
    if card.is_none()
        && let Some(mid) = rel_mal
        && let Ok(Some(row)) = series::get_by_mal_id_for_entry(db, rel_id, mid).await
    {
        card = Some(row.id);
    }
    if card.is_none()
        && rel_id < 0
        && let Ok(Some(row)) = series::get_by_anilist_id(db, rel_id).await
    {
        card = Some(row.id);
    }
    let cover = if let Some(series_id) = db_id {
        artwork::first_cached_url(
            db,
            &[
                artwork::series_relation_cover_key(series_id, rel_id, rel_mal),
                format!("series-{}-relation-{}-cover", series_id, rel_id),
                artwork::provider_cover_key(rel_id, rel_mal),
                format!("provider-{}-cover", rel_id),
            ],
            &rel.cover_url,
        )
        .await
    } else if rel_id != 0 || rel_mal.is_some() {
        artwork::first_cached_url(
            db,
            &[
                artwork::provider_cover_key(rel_id, rel_mal),
                format!("provider-{}-cover", rel_id),
            ],
            &rel.cover_url,
        )
        .await
    } else {
        rel.cover_url.clone()
    };
    match card {
        Some(id) => (id, true, cover),
        None => (rel_id, false, cover),
    }
}

/// Relation cards come out of two batched reads the same as they did
/// from a lookup per card: link ids (by AniList id, by a MAL-fallback
/// row's MAL id, never by a split sibling's), covers in key order, and
/// the order of the cards.
#[tokio::test]
async fn relation_cards_from_batched_reads_match_the_per_card_lookups() {
    use crate::models::artwork_cache;

    let db = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let add = |anilist_id: i64, mal_id: Option<i64>, title: &'static str| {
        let db = db.clone();
        async move {
            series::upsert(
                &db,
                series::SeriesCore {
                    anilist_id,
                    mal_id,
                    title,
                    title_romaji: title,
                    title_english: title,
                    title_native: "",
                    cover_url: "",
                    format: "TV",
                    status: "FINISHED",
                    episodes: Some(12),
                    season_year: Some(2015),
                    end_year: Some(2015),
                },
            )
            .await
            .expect("series upsert")
            .0
        }
    };
    let page_id = add(100, Some(1000), "Page").await;
    let tracked_al = add(101, None, "Tracked by AniList").await;
    let mal_fallback = add(-2002, Some(2002), "MAL fallback row").await;
    let split_sibling = add(104, Some(3003), "Split sibling").await;
    let mal_target = add(105, Some(4004), "AniList row of a MAL entry").await;

    artwork_cache::upsert_blob(&db, "h", "/data/x.jpg", "image/jpeg", 1)
        .await
        .unwrap();
    let cache = |key: String, last_write: i64| {
        let db = db.clone();
        async move {
            artwork_cache::upsert_ref(
                &db,
                artwork_cache::RefUpsert {
                    cache_key: &key,
                    parent_kind: "series",
                    parent_id: None,
                    image_kind: "cover",
                    source_url: "https://example/cover.jpg",
                    blob_hash: "h",
                    last_write,
                    etag: "",
                    last_modified: "",
                    unasked_secs: 0,
                },
            )
            .await
            .unwrap();
        }
    };
    cache(artwork::series_relation_cover_key(page_id, 101, None), 1).await;
    // Two keys for one card: the earlier key in the list wins.
    cache(format!("series-{page_id}-relation-106-cover"), 2).await;
    cache(artwork::provider_cover_key(106, None), 3).await;
    cache("provider-102-cover".to_string(), 4).await;

    let rel =
        |id: i64, mal: Option<i64>, kind: &str, title: &str, media: &str| anilist::RelatedEntry {
            id,
            id_mal: mal,
            title_english: title.to_string(),
            cover_url: format!("https://source/{title}.jpg"),
            relation_type: kind.to_string(),
            media_type: media.to_string(),
            ..default_relation()
        };
    let mut detail = empty_anime_detail(100, "Page", Some(12));
    detail.id_mal = Some(1000);
    detail.relations = vec![
        rel(106, None, "SEQUEL", "Not in library", "ANIME"),
        rel(101, None, "PREQUEL", "Tracked", "ANIME"),
        rel(102, Some(2002), "SIDE_STORY", "Via MAL row", "ANIME"),
        rel(103, Some(3003), "SEQUEL", "Split part", "ANIME"),
        rel(-4004, Some(4004), "SPIN_OFF", "MAL sourced", "MUSIC"),
        rel(107, None, "ADAPTATION", "Manga", "MANGA"),
        rel(108, None, "SEQUEL", "Another sequel", "ANIME"),
    ];

    for db_id in [Some(page_id), None] {
        let groups = build_relation_groups(&db, db_id, &detail).await;
        let shown: Vec<(String, Vec<String>)> = groups
            .iter()
            .map(|g| {
                (
                    g.relation_type.clone(),
                    g.entries.iter().map(|c| c.title.clone()).collect(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            vec![
                ("PREQUEL".to_string(), vec!["Tracked".to_string()]),
                (
                    "SEQUEL".to_string(),
                    vec![
                        "Another sequel".to_string(),
                        "Not in library".to_string(),
                        "Split part".to_string(),
                    ]
                ),
                ("SIDE_STORY".to_string(), vec!["Via MAL row".to_string()]),
                ("SPIN_OFF".to_string(), vec!["MAL sourced".to_string()]),
            ],
            "db_id {db_id:?}"
        );
        for card in groups.iter().flat_map(|g| &g.entries) {
            let source = detail
                .relations
                .iter()
                .find(|r| r.title_english == card.title)
                .expect("card from a relation");
            assert_eq!(
                (card.id, card.tracked, card.cover_url.clone()),
                relation_card_one_by_one(&db, db_id, source).await,
                "{} with db_id {db_id:?}",
                card.title
            );
        }
        let card = |title: &str| {
            groups
                .iter()
                .flat_map(|g| &g.entries)
                .find(|c| c.title == title)
                .expect("card")
                .clone()
        };
        assert_eq!(
            (card("Tracked").id, card("Tracked").tracked),
            (tracked_al, true)
        );
        assert_eq!(card("Via MAL row").id, mal_fallback);
        assert!(card("Via MAL row").tracked);
        assert_eq!(
            (card("Split part").id, card("Split part").tracked),
            (103, false),
            "a split sibling ({split_sibling}) is not this entry"
        );
        assert_eq!(card("MAL sourced").id, mal_target);
        assert_eq!(
            card("Another sequel").cover_url,
            "https://source/Another sequel.jpg"
        );
        if db_id.is_some() {
            assert!(card("Not in library").cover_url.ends_with("?v=2"));
            assert!(card("Tracked").cover_url.ends_with("?v=1"));
        } else {
            assert!(card("Not in library").cover_url.ends_with("?v=3"));
        }
        assert!(card("Via MAL row").cover_url.ends_with("?v=4"));
    }
}

/// A JPEG-looking body unique to this test run, and the blob file it
/// is cached in.
fn on_view_jpeg(tag: &str) -> (Vec<u8>, std::path::PathBuf) {
    use sha2::Digest;
    let mut bytes = b"\xFF\xD8\xFF\xE0".to_vec();
    bytes.extend_from_slice(format!("pages-on-view-{tag}-{}", std::process::id()).as_bytes());
    let blob = artwork::media_cache_dir()
        .join("blobs")
        .join(format!("{}.jpg", hex::encode(sha2::Sha256::digest(&bytes))));
    (bytes, blob)
}

/// The series page of provider entry `id`, which is outside the library.
async fn view_outside_entry(state: &AppState, id: i64) -> String {
    series_detail(
        State(state.clone()),
        Path(id),
        Query(super::super::SeriesIdKind {
            by: Some("anilist".to_string()),
        }),
    )
    .await
    .0
}

/// An entry outside the library gets its own cover and banner cached
/// when its page is viewed, no longer by every metadata refresh whose
/// relation tree holds it: the first view shows the source URLs, the
/// next the cached copies, and a view inside the images' unasked time
/// asks the host nothing.
#[tokio::test]
async fn an_entry_outside_the_library_serves_cached_art_from_its_second_view() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    const ID: i64 = 9_900_002;
    let db = crate::test_support::in_memory_pool().await;
    let server = MockServer::start().await;
    let (bytes, blob) = on_view_jpeg("second-view");
    // The cover and the banner, once each.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .expect(2)
        .mount(&server)
        .await;
    let mut detail = empty_anime_detail(ID, "Outside", Some(1));
    detail.cover_url = format!("{}/cover.jpg", server.uri());
    detail.banner_url = format!("{}/banner.jpg", server.uri());
    crate::models::metadata_cache::upsert_provider(&db, ID, None, &detail)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);

    let first = view_outside_entry(&state, ID).await;
    assert!(first.contains(&format!("<img src=\"{}\"", detail.cover_url)));
    assert!(first.contains(&format!("<img src=\"{}\"", detail.banner_url)));
    artwork::on_view_settled(ID).await;

    let second = view_outside_entry(&state, ID).await;
    artwork::on_view_settled(ID).await;
    server.verify().await;
    let _ = std::fs::remove_file(blob);
    for key in [
        artwork::provider_cover_key(ID, None),
        artwork::provider_banner_key(ID, None),
    ] {
        assert!(
            second.contains(&format!("<img src=\"/media/art/{key}?v=")),
            "second view serves {key} from the cache"
        );
    }
}

/// A cached image is not the end of it: AniList replaces a teaser cover
/// or banner under a new URL, the metadata refresh writes that URL, and
/// the next view of the page fetches it instead of serving the old copy
/// until the age cleanup drops it.
#[tokio::test]
async fn a_view_fetches_an_outside_entry_s_art_again_once_its_url_changed() {
    use crate::models::artwork_cache;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    const ID: i64 = 9_900_003;
    let db = crate::test_support::in_memory_pool().await;
    let server = MockServer::start().await;
    let (old, old_blob) = on_view_jpeg("url-changed-old");
    let (new, new_blob) = on_view_jpeg("url-changed-new");
    // The unchanged cover is fetched once over three views.
    for (route, body) in [
        ("/cover.jpg", old.clone()),
        ("/teaser.jpg", old),
        ("/key-visual.jpg", new),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(1)
            .mount(&server)
            .await;
    }
    let mut detail = empty_anime_detail(ID, "Announced", Some(1));
    detail.cover_url = format!("{}/cover.jpg", server.uri());
    detail.banner_url = format!("{}/teaser.jpg", server.uri());
    crate::models::metadata_cache::upsert_provider(&db, ID, None, &detail)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    view_outside_entry(&state, ID).await;
    artwork::on_view_settled(ID).await;

    detail.banner_url = format!("{}/key-visual.jpg", server.uri());
    crate::models::metadata_cache::upsert_provider(&db, ID, None, &detail)
        .await
        .unwrap();
    view_outside_entry(&state, ID).await;
    artwork::on_view_settled(ID).await;
    let banner = artwork_cache::get_ref_state(&db, &artwork::provider_banner_key(ID, None))
        .await
        .unwrap()
        .expect("the banner is cached");
    let third = view_outside_entry(&state, ID).await;
    artwork::on_view_settled(ID).await;
    server.verify().await;
    let _ = std::fs::remove_file(old_blob);
    let _ = std::fs::remove_file(new_blob);

    assert_eq!(
        banner.source_url, detail.banner_url,
        "the new URL is cached"
    );
    assert!(third.contains(&format!(
        "<img src=\"/media/art/{}?v={}\"",
        artwork::provider_banner_key(ID, None),
        banner.last_write
    )));
}

/// f24: the cards show the title in the chosen language, and Sort >
/// Title ordered them by the English title whatever that was, so with
/// romaji titles the grid read as shuffled.
#[tokio::test]
async fn title_sort_orders_by_the_title_the_cards_show() {
    let db = crate::test_support::in_memory_pool().await;
    // Romaji order: Aaa Second, Zzz First. English order: the reverse.
    let mut ids = Vec::new();
    for (anilist_id, romaji, english) in [(41, "Zzz First", "Alpha"), (42, "Aaa Second", "Omega")] {
        let (id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id,
                mal_id: None,
                title: romaji,
                title_romaji: romaji,
                title_english: english,
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2020),
                end_year: Some(2020),
            },
        )
        .await
        .expect("series upsert");
        ids.push(id);
    }
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    // 41 is "Zzz First" / "Alpha", 42 is "Aaa Second" / "Omega".
    let order = |page: &str| {
        let first = page
            .find(&format!("id=\"series-{}\"", ids[0]))
            .expect("first card");
        let second = page
            .find(&format!("id=\"series-{}\"", ids[1]))
            .expect("second card");
        if first < second { [41, 42] } else { [42, 41] }
    };

    for (language, expected) in [("romaji", [42, 41]), ("english", [41, 42])] {
        let cfg = config::Config {
            title_language: language.to_string(),
            ..Default::default()
        };
        config::save_config(&db, &cfg).await.expect("save config");
        let page = library_page(&state, Some("title_asc")).await;
        assert_eq!(order(&page), expected, "{language}, A to Z");
        let page = library_page(&state, Some("title_desc")).await;
        let mut reversed = expected;
        reversed.reverse();
        assert_eq!(order(&page), reversed, "{language}, Z to A");
    }
}

/// f24: a pinned tag is what the user says the file is. The row went
/// on showing the quality read from the file's name, beside an override
/// button that was red and a dialog that said otherwise.
#[tokio::test]
async fn a_pinned_tag_is_the_label_of_a_file_whose_name_says_otherwise() {
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 43, "Pinned Show").await;
    let media_root = unique_media_root("pinned_label");
    let folder = media_root.join("Pinned Show").join("Season 01");
    std::fs::create_dir_all(&folder).expect("create series dir");
    for ep in 1..=2 {
        let name = format!("Pinned Show - S01E{ep:02} [WEB 1080p].mkv");
        std::fs::write(folder.join(name), b"x").expect("write ep file");
    }
    crate::models::episode_tags::set_manual_override(
        &db, series_id, 1, "Web", "720p", false, false, "",
    )
    .await
    .expect("pin episode 1");
    // Episode 2 has a classifier's tag that is not a pin: the name's
    // reading stays, since nothing says the tag is still this file's.
    sqlx::query(
        "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state)
         VALUES (?, 2, 'WEB-480p', 'completed')",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .expect("seed tag");

    let detail = empty_anime_detail(43, "Pinned Show", Some(2));
    let (episodes, ..) = build_episodes(
        &db,
        &detail,
        Some(series_id),
        "Pinned Show",
        media_root.to_str().expect("media root str"),
        false,
    )
    .await;
    let quality = |n: i32| {
        episodes
            .iter()
            .find(|e| e.number == n)
            .map(|e| (e.quality.clone(), e.on_disk))
            .expect("episode row")
    };
    assert_eq!(quality(1), ("WEB-720p".to_string(), true));
    assert_eq!(quality(2), ("WEB-1080p".to_string(), true));
}

/// f24: a link to a series that was removed (another tab's grid, a
/// bookmark) carries its old library id. Read as an AniList id it
/// opened whatever anime has that number, or the library series whose
/// AniList id it is. Every link the app writes carries a library id, or
/// an AniList id with `?by=anilist`.
#[tokio::test]
async fn a_bare_id_that_is_no_library_series_is_not_found() {
    let db = crate::test_support::in_memory_pool().await;
    // A library series whose AniList id is 54, and the cached entry of
    // AniList 55, which is not in the library.
    let kept = crate::test_support::seed_series(&db, 54, "Kept Show").await;
    assert_ne!(kept, 54);
    crate::models::metadata_cache::upsert_provider(
        &db,
        55,
        None,
        &empty_anime_detail(55, "Outside Show", Some(12)),
    )
    .await
    .expect("provider cache");
    let state = crate::test_support::build_test_app_state(db, None);
    let open = |id: i64, by: Option<&str>| {
        let state = state.clone();
        let by = by.map(str::to_string);
        async move {
            series_detail(
                State(state),
                Path(id),
                Query(super::super::SeriesIdKind { by }),
            )
            .await
            .0
        }
    };

    for stale in [54, 55] {
        let page = open(stale, None).await;
        assert!(page.contains("Series Not Found"), "/series/{stale}: {page}");
        assert!(!page.contains("Kept Show"), "/series/{stale}");
        assert!(!page.contains("Outside Show"), "/series/{stale}");
    }
    // The library id, and an AniList id that says it is one, still open.
    assert!(open(kept, None).await.contains("Kept Show"));
    assert!(open(55, Some("anilist")).await.contains("Outside Show"));
    assert!(open(54, Some("anilist")).await.contains("Kept Show"));
}
