use super::super::*;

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
        resolution: crate::services::release_title::release_fields(title).resolution,
        is_batch: crate::services::release_title::parse(title).is_batch(),
        categories: Vec::new(),
        posted: None,
        size_bytes: 0,
        source: RssSource::Nyaa,
    }
}

#[test]
fn season_digit_is_not_parsed_as_absolute_episode() {
    // "Season 3 (" is a season, not episode 3.
    let parsed = parse_release(&item(
        "[Kaizoku] Jujutsu Kaisen Season 3 (WEB 1080p HEVC EAC-3) | The Culling Game Part 1",
    ));
    assert_eq!(parsed.season_hint, Some(3), "season_hint should be 3");
    assert!(
        parsed.title.release_episodes().is_empty(),
        "no episodes expected, got {:?}",
        parsed.title.release_episodes()
    );
}

#[test]
fn hyphen_space_episode_parses() {
    let parsed = parse_release(&item("[SubsPlease] Kimiai - 01 (1080p) [410EF7F3].mkv"));
    assert!(parsed.title.release_episodes().contains(&1));
    assert_eq!(parsed.parse_mode, "absolute_dash");
}

#[test]
fn s3_prefix_does_not_leak_season_digit_to_episode() {
    // "[Group] Series S3 - 05 (1080p)" is season 3 episode 5, the
    // claim bound to the season.
    let parsed = parse_release(&item("[Group] Cool Anime S3 - 05 (1080p)"));
    assert_eq!(parsed.season_hint, Some(3));
    assert!(parsed.season_bound);
    assert_eq!(
        parsed
            .title
            .release_episodes()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![5]
    );
}

#[test]
fn nrd_season_marker_is_not_an_episode() {
    // "3rd Season" does not leak its "3" as an episode.
    let parsed = parse_release(&item("[Group] Series 3rd Season (WEB 1080p)"));
    assert_eq!(parsed.season_hint, Some(3));
    assert!(parsed.title.release_episodes().is_empty());
}

#[test]
fn cour_marker_is_not_an_episode() {
    // "Cour 2" does not leak "2" as an episode.
    let parsed = parse_release(&item("[Group] Series Cour 2 (WEB 1080p)"));
    assert!(parsed.title.release_episodes().is_empty());
}

#[test]
fn a_number_in_the_series_name_is_not_an_episode() {
    // `Kaiju No. 8 - 10` is episode 10, not 8-10.
    let parsed = parse_release(&item("[Group] Kaiju No. 8 - 10 (1080p) [ABCD1234].mkv"));
    assert_eq!(
        parsed
            .title
            .release_episodes()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![10]
    );
}
