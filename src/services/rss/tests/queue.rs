//! Sonarr's queue check (`judge_queued_revision`) and the history it
//! reads (`CanonicalHistory`): a `v2` posting while its `v1` is still
//! downloading is judged against the queued release, since the file
//! gate sees disk files only.

use super::super::*;
use crate::services::source::{ProperPolicy, Resolution, Source, UpgradePolicy};

fn series_named(title: &str) -> series::Series {
    series::Series {
        is_adult: false,
        id: 1,
        anilist_id: 101,
        mal_id: None,
        title: title.to_string(),
        title_romaji: title.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "RELEASING".to_string(),
        episodes: Some(12),
        season_year: None,
        end_year: None,
        folder_name: title.to_string(),
        monitor_mode: "all".to_string(),
        allow_upgrades: true,
        allow_pt_upgrades: false,
        custom_query_tokens: String::new(),
        restrict_to_uploader: String::new(),
        alternate_titles: String::new(),
        only_groups: String::new(),
        cumulative_prior_episodes: 0,
        cumulative_offset_source: String::new(),
        cumulative_offset_season: None,
        cumulative_offset_season_prior: None,
        episode_numbering: String::new(),
        monitor_mode_manual_override: false,
        user_score: None,
        added_at: String::new(),
    }
}

fn meta() -> Vec<SeriesMeta> {
    vec![SeriesMeta::from_series(&series_named("Test Series"))]
}

fn item(title: &str) -> RssItem {
    RssItem {
        usenet: None,
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: crate::services::release_title::release_fields(title).group,
        resolution: "1080".to_string(),
        is_batch: false,
        categories: Vec::new(),
        posted: None,
        size_bytes: 0,
        source: RssSource::Nyaa,
    }
}

/// The match the sweep would build for a feed item naming "Test Series".
fn found_for(title: &str) -> MatchResult {
    best_series_match(&item(title), &meta()).expect("the title names the series")
}

fn policy(propers: ProperPolicy) -> UpgradePolicy {
    UpgradePolicy {
        cutoff: source::cutoff_classification(Source::BluRay, Resolution::R1080p, false, false),
        resolution_ceiling: Resolution::R1080p,
        propers,
        format_cutoff_score: 0,
        format_increment: 1,
    }
}

#[test]
fn the_history_keeps_a_v2_apart_from_its_v1_and_still_finds_the_v1() {
    let v1_title = "[Group] Test Series - 05 (1080p)";
    let v1 = found_for(v1_title);
    let v2 = found_for("[Group] Test Series - 05v2 (1080p)");
    let mut history = CanonicalHistory::default();
    history.insert(&v1, v1_title);

    assert!(history.contains(&v1, 1), "the v1 itself is history");
    assert!(!history.contains(&v2, 2), "the v2 is a new release");
    assert_eq!(
        history.lower_revision(&v2, 2),
        Some(&HistoryRelease {
            revision: 1,
            group: "Group".to_string(),
        }),
        "the queued v1 is what the v2 is judged against"
    );
    assert_eq!(history.lower_revision(&v1, 1), None, "nothing below a v1");
    let other = found_for("[Group] Test Series - 06v2 (1080p)");
    assert_eq!(
        history.lower_revision(&other, 2),
        None,
        "another episode is another item"
    );
}

#[test]
fn insert_title_matches_the_library_the_way_the_sweep_does() {
    let mut history = CanonicalHistory::default();
    history.insert_title("[Group] Test Series - 05 (1080p)", &meta());
    history.insert_title("[Group] Some Other Show - 05 (1080p)", &meta());
    let v2 = found_for("[Group] Test Series - 05v2 (1080p)");
    assert_eq!(
        history.lower_revision(&v2, 2).map(|r| r.revision),
        Some(1),
        "a grabbed title or a queued torrent name lands under its item"
    );
    assert!(
        !history.contains(&v2, 2),
        "a title naming no series inserts nothing, and the v2 is not the v1"
    );
}

#[test]
fn a_queued_v2_keeps_its_v1_out() {
    // `- 10` is not grabbed while `- 10v2` downloads.
    let v2_title = "[Group] Test Series - 05v2 (1080p)";
    let v1 = found_for("[Group] Test Series - 05 (1080p)");
    let mut history = CanonicalHistory::default();
    history.insert(&found_for(v2_title), v2_title);
    assert_eq!(history.queued(&v1, 1).map(|r| r.revision), Some(2));
    assert!(history.contains(&v1, 1));
    assert_eq!(history.lower_revision(&v1, 1), None);
}

#[test]
fn a_release_holding_a_queued_episode_overlaps_it() {
    let single = "[Group] Test Series - 05 (1080p)";
    let mut history = CanonicalHistory::default();
    history.insert(&found_for(single), single);
    assert!(
        history.overlaps(&found_for("[Group] Test Series - 05-06 (1080p).mkv")),
        "the file holding 5 and 6 while 5 downloads"
    );
    assert!(
        !history.overlaps(&found_for(single)),
        "the same item is the revision rules' to judge, not an overlap"
    );
    assert!(!history.overlaps(&found_for("[Group] Test Series - 06 (1080p)")));

    // And the other way round: the singles while the double downloads.
    let double = "[Group] Test Series - 07-08 (1080p).mkv";
    history.insert(&found_for(double), double);
    assert!(history.overlaps(&found_for("[Group] Test Series - 08 (1080p)")));
}

#[test]
fn a_queued_pack_with_no_range_holds_its_whole_series() {
    let pack = "[Group] Test Series (Batch) [BD 1080p]";
    let found = found_for(pack);
    assert!(found.resolved_eps.is_empty(), "the pack names no range");
    let mut history = CanonicalHistory::default();
    assert!(!history.contains(&found, 1), "nothing is queued yet");
    history.insert(&found, pack);
    assert!(
        history.contains(&found_for("[Other] Test Series (Batch) [BDRip 1080p]"), 1),
        "another group's pack of the series is the same item"
    );
    assert!(history.overlaps(&found_for("[Group] Test Series - 05 (1080p)")));
}

#[test]
fn a_show_and_its_remake_are_two_items() {
    // One name, one number: the 1994 show's episode 5 downloading is not
    // the 2026 show's.
    let name = "Magic Knight Rayearth";
    let mut original = series_named(name);
    (original.season_year, original.end_year) = (Some(1994), Some(1995));
    original.status = "FINISHED".to_string();
    original.episodes = Some(20);
    let mut remake = series_named(&format!("{name} (2026)"));
    (remake.id, remake.anilist_id) = (2, 102);
    remake.season_year = Some(2026);
    remake.episodes = None;
    let found = |title: &str, row: &series::Series| {
        best_series_match(&item(title), &[SeriesMeta::from_series(row)])
            .unwrap_or_else(|| panic!("{title}"))
    };
    let own = "[Group] Magic Knight Rayearth - 05 [DVD]";
    let old = found(own, &original);
    let new = found(
        "[SubsPlease] Magic Knight Rayearth (2026) - 05 (1080p) [D91F3830].mkv",
        &remake,
    );
    assert_eq!(old.resolved_eps, new.resolved_eps);

    assert_ne!(logical_episode_key(&old), logical_episode_key(&new));
    let mut history = CanonicalHistory::default();
    history.insert(&old, own);
    assert!(history.contains(&old, 1));
    assert!(!history.contains(&new, 1) && !history.overlaps(&new));
}

#[test]
fn a_pending_grab_is_queued_under_its_own_episode_list() {
    // A pick of two files from a pack: the title says 01-12, the grab
    // says 3 and 4.
    let grab = crate::models::grabbed_torrents::GrabbedTorrent {
        id: 1,
        hash: "a".repeat(40),
        torrent_name: "[Group] Test Series - 01-12 (1080p) [Batch]".to_string(),
        series_id: 1,
        episode_numbers: vec![3, 4],
        state: "pending".to_string(),
        grabbed_at: String::new(),
        is_batch: true,
        download_client_id: None,
        verification: None,
        misgrab_action: None,
        source_url: String::new(),
        indexer_id: None,
        respect_seed_rules: false,
    };
    let mut history = CanonicalHistory::default();
    history.insert_grab(&grab, &meta());
    assert!(history.overlaps(&found_for("[Group] Test Series - 03 (1080p)")));
    assert!(!history.overlaps(&found_for("[Group] Test Series - 05 (1080p)")));

    // With no list, what its title names.
    let mut history = CanonicalHistory::default();
    history.insert_grab(
        &crate::models::grabbed_torrents::GrabbedTorrent {
            episode_numbers: Vec::new(),
            torrent_name: "[Group] Test Series - 05 (1080p)".to_string(),
            ..grab
        },
        &meta(),
    );
    assert!(history.contains(&found_for("[Other] Test Series - 05 (1080p)"), 1));
    assert!(!history.contains(&found_for("[Other] Test Series - 06 (1080p)"), 1));
}

#[test]
fn judge_queued_revision_needs_prefer_and_upgrade_and_the_same_group() {
    let queued = HistoryRelease {
        revision: 1,
        group: "SubsPlease".to_string(),
    };
    assert_eq!(
        judge_queued_revision(
            &policy(ProperPolicy::PreferAndUpgrade),
            &queued,
            "subsplease"
        ),
        Ok(()),
        "same group, case aside, under prefer-and-upgrade"
    );
    let disabled =
        judge_queued_revision(&policy(ProperPolicy::DoNotUpgrade), &queued, "SubsPlease")
            .expect_err("prefer, do not upgrade keeps the queued v1");
    assert!(
        disabled.contains("revision upgrades are disabled"),
        "{disabled}"
    );
    let ignored = judge_queued_revision(&policy(ProperPolicy::DoNotPrefer), &queued, "SubsPlease")
        .expect_err("do not prefer keeps the queued v1 too");
    assert!(ignored.contains("already queued"), "{ignored}");
    let other_group = judge_queued_revision(
        &policy(ProperPolicy::PreferAndUpgrade),
        &queued,
        "Erai-raws",
    )
    .expect_err("another group's v2 is not a fix of the queued release");
    assert!(other_group.contains("same group"), "{other_group}");
    let unknown = judge_queued_revision(&policy(ProperPolicy::PreferAndUpgrade), &queued, "")
        .expect_err("an unknown group cannot pass the group rule");
    assert!(unknown.contains("unknown"), "{unknown}");
}
