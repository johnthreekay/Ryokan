//! Against `tests/fixtures/anibridge_seerr_seasons.json`: every record of
//! the shows below as the mappings have them, less the providers the
//! parser doesn't read.

use super::super::parse_bytes;
use super::*;

const BLEACH: i64 = 74796;
const MONOGATARI: i64 = 102261;
const MEDABOTS: i64 = 76906;
const ZEXAL: i64 = 248049;
const ONE_PIECE: i64 = 81797;
const JUJUTSU_KAISEN: i64 = 377543;
const KONO_OTO_TOMARE: i64 = 358181;

fn mappings() -> MappingCache {
    parse_bytes(include_bytes!(
        "../../../../tests/fixtures/anibridge_seerr_seasons.json"
    ))
    .unwrap()
}

/// A mappings file of these records.
fn records(json: serde_json::Value) -> MappingCache {
    parse_bytes(json.to_string().as_bytes()).unwrap()
}

/// `(AniList id, season it is filed under, episodes)`, by AniList id.
type Found = Vec<(i64, i32, AskedEpisodes)>;

fn found(data: &MappingCache, tvdb: i64, seasons: &[i32], numbers: SeasonNumbers) -> Found {
    let mut found: Found = resolve(data, tvdb, seasons, numbers)
        .entries
        .into_iter()
        .map(|e| {
            let id = e.ids.anilist_id.expect("an AniList entry");
            (id, e.season, e.episodes)
        })
        .collect();
    found.sort_by_key(|(id, ..)| *id);
    found
}

fn whole(ids: &[i64], season: i32) -> Found {
    ids.iter()
        .map(|id| (*id, season, AskedEpisodes::All))
        .collect()
}

fn part(ranges: &[(i32, Option<i32>)]) -> AskedEpisodes {
    AskedEpisodes::Part(EpisodePart::new(ranges.to_vec()))
}

#[test]
fn a_season_is_read_by_the_numbers_it_was_asked_in() {
    let data = mappings();
    let by = |tvdb, season, numbers| found(&data, tvdb, &[season], numbers);
    use SeasonNumbers::{Tmdb, Tvdb};

    // TMDB: the first series is season 1, Thousand-Year Blood War 2.
    let tybw = [116674, 159322, 169755, 185874];
    assert_eq!(by(BLEACH, 1, Tmdb), whole(&[269], 1));
    assert_eq!(by(BLEACH, 2, Tmdb), whole(&tybw, 2));
    // TVDB: the first series is seasons 1 to 16.
    assert_eq!(by(BLEACH, 2, Tvdb), vec![(269, 2, part(&[(21, Some(41))]))]);
    assert_eq!(by(BLEACH, 17, Tvdb), whole(&tybw, 17));

    // OFF & MONSTER is TMDB's season 5 and TVDB's 6. TVDB's 5 is Koyomi,
    // which TMDB has under Specials.
    assert_eq!(by(MONOGATARI, 5, Tmdb), whole(&[173533], 5));
    assert_eq!(by(MONOGATARI, 6, Tvdb), whole(&[173533], 6));
    assert_eq!(by(MONOGATARI, 5, Tvdb), whole(&[21745], 5));

    // Medabots' and ZEXAL's second series: TVDB cuts the first ones up.
    assert_eq!(by(MEDABOTS, 2, Tmdb), whole(&[4052], 2));
    assert_eq!(by(ZEXAL, 2, Tmdb), whole(&[15489], 2));
    assert_eq!(by(MEDABOTS, 2, Tvdb), vec![(1138, 2, part(&[(27, None)]))]);
    assert_eq!(
        by(ZEXAL, 2, Tvdb),
        vec![(10015, 2, part(&[(26, Some(49))]))]
    );
}

#[test]
fn an_entry_tmdb_leaves_out_comes_with_the_season_it_is_in() {
    let data = mappings();
    let by = |tvdb, season| found(&data, tvdb, &[season], SeasonNumbers::Tmdb);
    // TMDB has the first two years as one season, and the second again as
    // season 2.
    assert_eq!(by(JUJUTSU_KAISEN, 1), whole(&[113415, 145064, 172463], 1));
    assert_eq!(by(JUJUTSU_KAISEN, 2), whole(&[145064], 2));
    // The second cour's own record names no show, its AniDB record does.
    assert_eq!(by(KONO_OTO_TOMARE, 1), whole(&[103302, 108891], 1));
    // TMDB's season begins past the first series, which it places nowhere
    // or under Specials.
    assert_eq!(by(ZEXAL, 1), whole(&[10015, 15489], 1));
    assert!(by(310311, 1).contains(&(102598, 1, AskedEpisodes::All)));
    // A second cour whose own record names no show, listed by the season's.
    let cours = records(serde_json::json!({
        "anilist:71001": {"tmdb_show:71:s1": {"1-13": "1-13"}, "tvdb_show:72:s1": {"1-13": "1-13"}},
        "anilist:71002": {},
        "tvdb_show:72:s1": {"anilist:71001": {"1-13": "1-13"}, "anilist:71002": {"14-26": "1-13"}},
    }));
    assert_eq!(
        found(&cours, 72, &[1], SeasonNumbers::Tmdb),
        whole(&[71001, 71002], 1)
    );
    // Never a MAL id by itself beside the entries.
    for tvdb in [BLEACH, MONOGATARI, JUJUTSU_KAISEN, KONO_OTO_TOMARE] {
        let entries = resolve(&data, tvdb, &[1], SeasonNumbers::Tmdb).entries;
        assert!(entries.iter().all(|e| e.ids.anilist_id.is_some()));
    }
}

/// A cour TVDB keeps inside an earlier season has a season number on TMDB
/// alone. Against `tests/fixtures/anibridge_tmdb_only_seasons.json`, real
/// records too.
#[test]
fn a_season_only_tmdb_numbers_is_its_own_entry() {
    let data = parse_bytes(include_bytes!(
        "../../../../tests/fixtures/anibridge_tmdb_only_seasons.json"
    ))
    .unwrap();
    for (show, season, entry) in [
        // The second half of Gintama's Silver Soul Arc, in TVDB's season 10.
        (79895, 11, 101925),
        // Fate/Zero and Space Dandy, one season each on TVDB.
        (275798, 2, 11741),
        (272849, 2, 20666),
    ] {
        assert_eq!(
            found(&data, show, &[season], SeasonNumbers::Tmdb),
            whole(&[entry], season),
            "{show}"
        );
    }
}

#[test]
fn a_season_of_a_long_entry_is_part_of_it() {
    let data = mappings();
    let asked = |seasons: &[i32], numbers| {
        let found = found(&data, ONE_PIECE, seasons, numbers);
        let [(21, season, episodes)] = found.as_slice() else {
            panic!("One Piece alone: {found:?}");
        };
        assert_eq!(*season, seasons[0]);
        episodes.clone()
    };
    use SeasonNumbers::{Tmdb, Tvdb};
    assert_eq!(asked(&[1], Tmdb), part(&[(1, Some(61))]));
    assert_eq!(asked(&[2], Tmdb), part(&[(62, Some(77))]));
    assert_eq!(asked(&[2], Tvdb), part(&[(9, Some(30))]));
    // Neighbors join, and the current season takes what comes later.
    assert_eq!(
        asked(&[1, 2, 22, 23], Tmdb),
        part(&[(1, Some(77)), (1089, None)])
    );
    // Episode 542 is a special on TVDB: it stays with the season around
    // it, as does the episode two seasons claim.
    assert_eq!(asked(&[15], Tvdb), part(&[(517, Some(579))]));
    assert_eq!(asked(&[8], Tvdb), part(&[(131, Some(143))]));
    assert_eq!(asked(&[9], Tvdb), part(&[(143, Some(195))]));
    let every: Vec<i32> = (1..=23).collect();
    assert_eq!(asked(&every, Tmdb), AskedEpisodes::All);
    assert_eq!(asked(&every, Tvdb), AskedEpisodes::All);
}

#[test]
fn numbers_only_the_other_site_has_are_read_as_its_own() {
    let data = mappings();
    // Bleach has two seasons on TMDB: a request for the seventeenth can
    // only come from a Seerr on TheTVDB.
    let seventeenth = resolve(&data, BLEACH, &[17], SeasonNumbers::Tmdb);
    assert_eq!(seventeenth.entries.len(), 4);
    assert_eq!(seventeenth.read_as_tvdb, [17]);
    let known = resolve(&data, BLEACH, &[1, 2, 40], SeasonNumbers::Tmdb);
    assert!(known.read_as_tvdb.is_empty());
    assert_eq!(known.unmapped, [40]);
    // And the other way around, where TVDB lacks one.
    let data = records(serde_json::json!({
        "anilist:71001": {"tmdb_show:71:s1": {"1-12": "1-12"}, "tvdb_show:72:s1": {"1-12": "1-12"}},
        "anilist:71002": {"tmdb_show:71:s2": {"1-12": "1-12"}, "tvdb_show:72:s1": {"1-12": "13-24"}},
    }));
    assert_eq!(
        found(&data, 72, &[2], SeasonNumbers::Tvdb),
        whole(&[71002], 2)
    );
}

#[test]
fn a_show_that_may_be_another_on_tmdb_keeps_tvdbs_numbers() {
    // TVDB has the remake (71002) as the second season, TMDB as its own
    // show whose first season it is.
    let data = records(serde_json::json!({
        "anilist:71001": {"tvdb_show:72:s1": {"1-12": "1-12"}},
        "anilist:71002": {"tmdb_show:71:s1": {"1-12": "1-12"}, "tvdb_show:72:s2": {"1-12": "1-12"}},
        "anilist:71003": {"tmdb_show:71:s2": {"1-12": "1-12"}, "tvdb_show:72:s3": {"1-12": "1-12"}},
    }));
    assert!(data.seasons.tmdb_show.is_empty());
    for (season, id) in [(1, 71001), (2, 71002), (3, 71003)] {
        assert_eq!(
            found(&data, 72, &[season], SeasonNumbers::Tmdb),
            whole(&[id], season)
        );
    }
    // Two TMDB shows that share as much with it: neither is it.
    let data = records(serde_json::json!({
        "anilist:71001": {"tmdb_show:71:s1": {"1-12": "1-12"}, "tvdb_show:72:s1": {"1-12": "1-12"}},
        "anilist:71002": {"tmdb_show:73:s1": {"1-12": "1-12"}, "tvdb_show:72:s2": {"1-12": "1-12"}},
    }));
    assert!(data.seasons.tmdb_show.is_empty());
    // An entry that is several seasons there, on such a show: which of its
    // episodes are meant isn't known. Its Specials are.
    let data = records(serde_json::json!({
        "anilist:71001": {
            "tmdb_show:71:s1": {"1-12": "1-12"},
            "tmdb_show:73:s2": {"13-24": "1-12"},
            "tvdb_show:72:s0": {"25": "1"},
            "tvdb_show:72:s1": {"1-24": "1-24"},
        },
        "anilist:71002": {"tvdb_show:72:s0": {"1": "2"}, "tvdb_show:72:s2": {"2-13": "1-12"}},
    }));
    assert!(data.seasons.tmdb_show.is_empty());
    for (id, season, special, asked) in [
        (71001, 1, 25, AskedEpisodes::Unknown),
        (71002, 2, 1, AskedEpisodes::All),
    ] {
        let by = |season| found(&data, 72, &[season], SeasonNumbers::Tmdb);
        assert!(by(0).contains(&(id, 0, part(&[(special, Some(special))]))));
        assert_eq!(by(season), [(id, season, asked)]);
    }
}

/// The entries below as the mappings have them.
#[test]
fn a_long_entry_tmdb_is_not_known_for_is_cut_as_tvdb_cuts_it() {
    // Urusei Yatsura, one entry and four seasons on TVDB, and an entry in
    // the last two of its show's. The mappings name no TMDB show for either.
    let data = records(serde_json::json!({
        "anilist:1293": {"tvdb_show:75113:s1": {"1-54": "1-54"}, "tvdb_show:75113:s2": {"55-106": "1-52"},
            "tvdb_show:75113:s3": {"107-149": "1-43"}, "tvdb_show:75113:s4": {"150-195": "1-46"}},
        "anilist:185644": {"tvdb_show:358138:s9": {"1-8": "1-8"}, "tvdb_show:358138:s10": {"9-15": "1-7"}},
    }));
    for numbers in SeasonNumbers::ALL {
        let by = |tvdb, seasons: &[i32]| found(&data, tvdb, seasons, numbers);
        assert_eq!(by(75113, &[2]), vec![(1293, 2, part(&[(55, Some(106))]))]);
        assert_eq!(by(75113, &[3, 4]), vec![(1293, 3, part(&[(107, None)]))]);
        assert_eq!(by(75113, &[1, 2, 3, 4]), whole(&[1293], 1));
        assert_eq!(by(358138, &[10]), vec![(185644, 10, part(&[(9, None)]))]);
    }
    // Nothing says Seerr counts another way.
    let data = records(serde_json::json!({
        "anilist:71001": {"tmdb_show:71:s1": {"1-12": "1-12"}, "tvdb_show:72:s2": {"1-12": "1-12"}},
        "anilist:71002": {"tmdb_show:73:s1": {"1-12": "1-12"}, "tvdb_show:72:s1": {"1-12": "1-12"}},
    }));
    assert!(data.seasons.tmdb_show.is_empty());
    let asked = resolve(&data, 72, &[2], SeasonNumbers::Tmdb);
    assert_eq!(asked.entries.len(), 1);
    assert!(asked.read_as_tvdb.is_empty());
}

#[test]
fn the_specials_of_a_series_are_the_episodes_numbered_there() {
    use AskedEpisodes::{All, Unknown};
    let data = mappings();
    for numbers in SeasonNumbers::ALL {
        let of = |show, id| {
            let listed = lookup_show(&data.tvdb_to_anime, show, Some(0));
            let found = resolve(&data, show, &[0], numbers).entries;
            assert_eq!(found.len(), listed.len());
            assert!(found.iter().all(|e| e.season == 0));
            let entry = found.into_iter().find(|e| e.ids.anilist_id == Some(id));
            entry.expect("listed under the Specials").episodes
        };
        // One Piece lists one episode of the series among its Specials.
        assert_eq!(of(ONE_PIECE, 21), part(&[(542, Some(542))]));
        assert_eq!(of(ONE_PIECE, 466), All);
        // The second Monogatari series lists its three recaps.
        let recaps = [(6, Some(6)), (11, Some(11)), (16, Some(16))];
        assert_eq!(of(MONOGATARI, 17074), part(&recaps));
        assert_eq!(of(MONOGATARI, 21520), All);
    }

    let data = records(serde_json::json!({
        // Every episode, also numbered as a season on the other site.
        "anilist:71001": {"tmdb_show:71:s0": {"1-3": "1-3"}, "tvdb_show:72:s1": {"1-3": "1-3"}},
        // An episode 0.
        "anilist:71002": {"tvdb_show:72:s0": {"1": "4"}, "tvdb_show:72:s2": {"2-13": "1-12"}},
        // Listed there, and its own record says otherwise.
        "anilist:71003": {"tvdb_show:72:s3": {"1-12": "1-12"}},
        "tvdb_show:72:s0": {"anilist:71001": {}, "anilist:71002": {}, "anilist:71003": {}},
    }));
    assert_eq!(
        found(&data, 72, &[0], SeasonNumbers::Tvdb),
        [
            (71001, 0, All),
            (71002, 0, part(&[(1, Some(1))])),
            (71003, 0, Unknown)
        ]
    );
    // The season it opens is still the whole entry.
    assert_eq!(
        found(&data, 72, &[2], SeasonNumbers::Tvdb),
        whole(&[71002], 2)
    );
}

/// AniList counts Mushoku Tensei II's episode 0, and Ryokan numbers the
/// entry from the episode after it: the special is no episode 1.
#[test]
fn an_episode_zero_left_out_of_the_entry_is_not_its_first_episode() {
    let data = records(serde_json::json!({
        "anilist:141534": {"tvdb_show:371310:s0": {"1": "1"}},
        "anilist:146065": {
            "tmdb_show:94664:s0": {"1": "2"}, "tmdb_show:94664:s2": {"2-13": "1-12"},
            "tvdb_show:371310:s0": {"1": "2"}, "tvdb_show:371310:s2": {"2-13": "1-12"}
        },
        "anilist:166873": {
            "tmdb_show:94664:s2": {"1-12": "13-24"}, "tvdb_show:371310:s2": {"1-12": "13-24"}
        },
        "tvdb_show:371310:s0": {"anilist:141534": {"1": "1"}, "anilist:146065": {"2": "1"}},
        "tvdb_show:371310:s2": {"anilist:146065": {"1-12": "2-13"}, "anilist:166873": {"13-24": "1-12"}},
    }));
    for numbers in SeasonNumbers::ALL {
        assert_eq!(
            found(&data, 371310, &[2], numbers),
            whole(&[146065, 166873], 2)
        );
        assert_eq!(found(&data, 371310, &[0], numbers), whole(&[141534], 0));
    }

    // A special of the entry's own is still asked for, one number lower.
    let data = records(serde_json::json!({
        "anilist:71001": {"tvdb_show:72:s0": {"1": "1", "14": "5"}, "tvdb_show:72:s1": {"2-13": "1-12"}},
        "anilist:71002": {"tvdb_show:72:s1": {"1-12": "13-24"}},
    }));
    assert_eq!(
        found(&data, 72, &[0], SeasonNumbers::Tvdb),
        [(71001, 0, part(&[(13, Some(13))]))]
    );
}

/// Twelve shows with an entry whose episode 0 AniList counts and MAL lists
/// by itself. Against `tests/fixtures/anibridge_episode_zero.json`, every
/// record of them.
#[test]
fn a_request_for_the_specials_takes_an_episode_zero_and_never_its_season() {
    use AskedEpisodes::{All, Unknown};
    let data = parse_bytes(include_bytes!(
        "../../../../tests/fixtures/anibridge_episode_zero.json"
    ))
    .unwrap();
    for numbers in SeasonNumbers::ALL {
        // A MAL-only entry as `-mal_id`. No record numbers its episodes.
        let specials = |tvdb| {
            let mut found: Vec<(i64, AskedEpisodes)> = resolve(&data, tvdb, &[0], numbers)
                .entries
                .into_iter()
                .map(|e| {
                    let id = e.ids.anilist_id.or(e.ids.mal_id.map(|mal| -mal));
                    (id.unwrap(), e.episodes)
                })
                .collect();
            found.sort_by_key(|(id, _)| *id);
            found
        };
        // Another entry follows in the season, so the episode 0 is left out
        // of this one and is MAL's alone.
        for (tvdb, season, entry, expected) in [
            // Mushoku Tensei II.
            (371310, 2, 146065, vec![(-55818, Unknown), (141534, All)]),
            // Fate/stay night: Unlimited Blade Works.
            (278626, 1, 19603, vec![(-27821, Unknown), (21318, All)]),
            // Tales of Zestiria the X.
            (311014, 1, 21221, vec![(-33558, Unknown), (20730, All)]),
            // Dies irae.
            (
                321690,
                1,
                21555,
                vec![(-37148, Unknown), (-36524, Unknown), (101084, All)],
            ),
        ] {
            assert_eq!(specials(tvdb), expected, "TVDB {tvdb}");
            let in_season = resolve(&data, tvdb, &[season], numbers).entries;
            assert!(in_season.iter().all(|e| e.ids.anilist_id.is_some()));
            let asked = in_season
                .iter()
                .find(|e| e.ids.anilist_id == Some(entry))
                .map(|e| &e.episodes);
            assert_eq!(asked, Some(&All), "TVDB {tvdb} season {season}");
        }
        // Elsewhere it is the entry's episode 1, asked for alone.
        let first = || part(&[(1, Some(1))]);
        for (tvdb, entry, mal, episodes) in [
            // TMDB has episode 9 under the Specials, not the episode 0.
            (79459, 1167, 22031, part(&[(1, Some(1)), (9, Some(9))])),
            (117801, 9656, 10152, first()),
            (254653, 97767, 37719, first()),
            (71863, 134623, 50094, first()),
            (428539, 157693, 53934, first()),
            (432505, 162796, 59162, first()),
            (418123, 177697, 58920, first()),
            (465214, 195153, 62359, first()),
        ] {
            let found = specials(tvdb);
            assert!(found.contains(&(entry, episodes)), "TVDB {tvdb}: {found:?}");
            let twice = found.iter().any(|(id, _)| *id == -mal);
            assert!(!twice, "TVDB {tvdb} lists MAL {mal} beside {entry}");
        }
    }
}

#[test]
fn ranges_are_read_as_the_mappings_write_them() {
    assert_eq!(parse_own_range("1-61"), Some((1, Some(61))));
    assert_eq!(parse_own_range("5"), Some((5, Some(5))));
    assert_eq!(parse_own_range("1156-"), Some((1156, None)));
    for bad in ["", "-", "x", "5-3", "0-3", "1-2000000000", "2000000000-"] {
        assert_eq!(parse_own_range(bad), None, "{bad:?}");
    }
    assert_eq!(leading_number("1-26|2"), Some(1));
    assert_eq!(leading_number("7,12-13"), Some(7));
    assert_eq!(leading_number(""), None);
}
