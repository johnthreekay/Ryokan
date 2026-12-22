//! `services::identify` over the AnimeTosho corpus
//! (`tests/fixtures/animetosho-corpus/`), whose titles AnimeTosho labels
//! with an AniDB anime.
//!
//! `franchises.json.gz` beside the corpus holds what the tests need with
//! no network: `labels`, each corpus AniDB anime as the set of AniList
//! entries anibridge pairs it with (AniDB and AniList split shows
//! differently, so a label is a set), and `graph`, one AniList graph
//! holding every labeled entry's franchise the way the metadata sweep
//! would cache it. `GraphIndex::around` cuts one entry's franchise out of
//! it with the walk `identify::load_graph` makes. Both are vendored by the
//! ignored `vendor_corpus_franchises`.
//!
//! `identify_over_the_corpus_holds_its_numbers` judges every labeled
//! title as each entry the title names would (its label's entries, and
//! the main-chain relatives of their franchises) and holds the totals as
//! floors and ceilings, with a snapshot of every missed, wrong and tied
//! title. The labels are AniDB's grain, not AniList's (`Chitose-kun wa
//! Ramune Bin no Naka - 14` is labeled the first cour; anibridge has no
//! AniList entry for the second in that AniDB anime) and AnimeTosho's
//! matching is sometimes wrong, so the numbers are a baseline to move
//! from, not a score. `probe` (ignored, `ID_PROBE='<id>|<title>'`) prints
//! one entry's franchise and its verdict on one title.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Read};
use std::path::PathBuf;

use ryokan::services::identify::{self, Franchise, FranchiseGraph, GraphIndex, Verdict};
use ryokan::services::{auto_search, release_title};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[path = "common/anilist_graph.rs"]
mod fetch;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Vendored {
    /// AniDB anime id → AniList entries, ascending.
    labels: BTreeMap<i64, Vec<i64>>,
    graph: FranchiseGraph,
}

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/animetosho-corpus")
}

fn vendored() -> Vendored {
    let path = corpus_dir().join("franchises.json.gz");
    let file =
        std::fs::File::open(&path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .expect("read franchises");
    serde_json::from_str(&text).expect("franchises JSON")
}

/// Every corpus title that carries an AniDB anime, with that anime.
fn labeled_titles() -> Vec<(String, i64)> {
    let path = corpus_dir().join("titles.jsonl.gz");
    let file =
        std::fs::File::open(&path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    std::io::BufReader::new(flate2::read::GzDecoder::new(file))
        .lines()
        .filter_map(|line| {
            let row: Value = serde_json::from_str(&line.expect("read line")).expect("JSON line");
            Some((
                row["title"].as_str()?.to_string(),
                row["anidb_aid"].as_i64()?,
            ))
        })
        .collect()
}

#[test]
fn vendored_franchises_are_well_formed() {
    let vendored = vendored();
    let titles = labeled_titles();
    let aids: BTreeSet<i64> = titles.iter().map(|(_, aid)| *aid).collect();
    // Every labeled anime anibridge maps, and nothing else.
    for aid in vendored.labels.keys() {
        assert!(
            aids.contains(aid),
            "label for AniDB {aid}, not in the corpus"
        );
    }
    let nodes: BTreeSet<i64> = vendored.graph.nodes.iter().map(|n| n.id).collect();
    let mut missing: Vec<i64> = Vec::new();
    for (aid, entries) in &vendored.labels {
        assert!(!entries.is_empty(), "AniDB {aid}: empty label");
        assert!(
            entries.windows(2).all(|w| w[0] < w[1]),
            "AniDB {aid}: unsorted"
        );
        missing.extend(entries.iter().filter(|id| !nodes.contains(id)).copied());
    }
    missing.sort_unstable();
    missing.dedup();
    for edge in &vendored.graph.edges {
        assert!(
            nodes.contains(&edge.from) && nodes.contains(&edge.to),
            "edge {edge:?} leaves the graph"
        );
    }
    // AniList no longer serves a handful of the entries anibridge names.
    assert!(
        missing.len() <= 20,
        "{} labeled entries missing: {missing:?}",
        missing.len()
    );
    let labeled = titles
        .iter()
        .filter(|(_, aid)| vendored.labels.contains_key(aid))
        .count();
    assert!(labeled >= 24_000, "{labeled} labeled titles");
}

/// What `identify` made of one labeled title, judged as each entry would
/// were it the library series: the label's entries, then the relatives
/// on their main chains. Only entries the title names are judged, since
/// the automatic gate requires a verbatim name before `identify` runs.
struct Judged {
    title: String,
    label: Vec<i64>,
    own: Vec<(i64, Verdict)>,
    relatives: Vec<(i64, Verdict)>,
}

impl Judged {
    /// A label entry the title names, and every one of them vetoes it
    /// for an entry outside the label. (A veto for another label entry is
    /// right: `Jujutsu Kaisen - 55` is the third season's, which the
    /// AniDB anime covers too.)
    fn missed(&self) -> bool {
        !self.own.is_empty()
            && self.own.iter().all(|(_, v)| match v {
                Verdict::Rival(r) => r.entry.is_none_or(|entry| !self.label.contains(&entry)),
                _ => false,
            })
    }

    /// A label entry takes the title as its own.
    fn recognized(&self) -> bool {
        self.own.iter().any(|(_, v)| *v == Verdict::Target)
    }

    /// A relative the title names takes it as its own: a wrong-entry
    /// accept.
    fn wrong_target(&self) -> bool {
        self.relatives.iter().any(|(_, v)| *v == Verdict::Target)
    }

    /// A relative the title names ties over it (accepted at a small
    /// score cost).
    fn wrong_tie(&self) -> bool {
        self.relatives
            .iter()
            .any(|(_, v)| matches!(v, Verdict::Ambiguous { .. }))
    }

    /// Every relative the title names vetoes it: the name gate alone
    /// would have taken it for the wrong entry.
    fn blocked(&self) -> bool {
        !self.relatives.is_empty() && self.relatives.iter().all(|(_, v)| v.is_veto())
    }
}

fn short(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Target => "target".to_string(),
        Verdict::Rival(r) => match r.entry {
            Some(entry) => format!("rival {entry} ({})", r.tier.as_str()),
            None if r.tier == identify::Tier::Structure => "rival by year".to_string(),
            None => "rival by name".to_string(),
        },
        Verdict::Spans => "spans".to_string(),
        Verdict::Ambiguous { entry, .. } => format!("tie {entry}"),
        Verdict::Neither => "neither".to_string(),
    }
}

/// `work` on every item, on every core: each thread takes the next item
/// off a shared queue (a few franchises hold most of the work) and keeps
/// its own index of `graph` and its own `state`. Results in `items`' order.
fn in_parallel<T: Send, R: Send, S: Default>(
    graph: &FranchiseGraph,
    items: Vec<T>,
    work: impl Fn(&GraphIndex<'_>, &mut S, T) -> R + Sync,
) -> Vec<R> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let items: Vec<Mutex<Option<T>>> = items.into_iter().map(|t| Mutex::new(Some(t))).collect();
    let results: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let index = graph.index();
                let mut state = S::default();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(slot) = items.get(i) else {
                        break;
                    };
                    let item = slot.lock().unwrap().take().expect("taken once");
                    *results[i].lock().unwrap() = Some(work(&index, &mut state, item));
                }
            });
        }
    });
    results
        .into_iter()
        .map(|r| r.into_inner().unwrap().expect("every item worked"))
        .collect()
}

/// One labeled anime: its label, the main-chain relatives of its label
/// entries, and the smallest id among them (the anime of one franchise
/// sort together).
struct Group {
    key: i64,
    label: Vec<i64>,
    relatives: Vec<i64>,
    titles: Vec<String>,
}

/// Every labeled title judged. Franchises are built once per entry and
/// kept while the titles of one franchise run.
fn judge_corpus() -> Vec<Judged> {
    let vendored = vendored();
    // Each entry's titles as the gate compares them.
    let names: HashMap<i64, Vec<String>> = vendored
        .graph
        .nodes
        .iter()
        .map(|n| {
            let mut forms: Vec<String> = [&n.title_romaji, &n.title_english]
                .into_iter()
                .chain(&n.synonyms)
                .map(|t| auto_search::normalize_title(t))
                .filter(|t| t.chars().filter(|c| c.is_alphanumeric()).count() >= 3)
                .collect();
            forms.sort();
            forms.dedup();
            (n.id, forms)
        })
        .collect();
    let mut by_aid: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for (title, aid) in labeled_titles() {
        if vendored.labels.contains_key(&aid) {
            by_aid.entry(aid).or_default().push(title);
        }
    }
    let mut groups = in_parallel(
        &vendored.graph,
        by_aid.into_iter().collect(),
        |index, _: &mut (), (aid, titles): (i64, Vec<String>)| {
            let label = vendored.labels[&aid].clone();
            let mut chain: BTreeSet<i64> = BTreeSet::new();
            for id in &label {
                if let Some(franchise) = index.franchise(*id) {
                    chain.extend(
                        franchise
                            .entries()
                            .iter()
                            .filter(|e| e.on_chain)
                            .map(|e| e.id),
                    );
                }
            }
            Group {
                key: chain.first().copied().unwrap_or(label[0]),
                relatives: chain.into_iter().filter(|id| !label.contains(id)).collect(),
                label,
                titles,
            }
        },
    );
    groups.sort_by(|a, b| (a.key, &a.label).cmp(&(b.key, &b.label)));
    // The long-runners (Detective Conan, Pokémon, One Piece) have
    // hundreds of titles and franchises of a hundred entries: split
    // every anime's titles so the threads share them.
    let groups: Vec<Group> = groups
        .into_iter()
        .flat_map(|group| {
            group
                .titles
                .chunks(16)
                .map(|titles| Group {
                    key: group.key,
                    label: group.label.clone(),
                    relatives: group.relatives.clone(),
                    titles: titles.to_vec(),
                })
                .collect::<Vec<_>>()
        })
        .collect();

    let judged: Vec<Vec<Judged>> = in_parallel(
        &vendored.graph,
        groups,
        |index, cache: &mut (Option<i64>, HashMap<i64, Option<Franchise>>), group: Group| {
            if cache.0 != Some(group.key) {
                cache.1.clear();
                cache.0 = Some(group.key);
            }
            let franchises = &mut cache.1;
            for id in group.label.iter().chain(&group.relatives) {
                franchises
                    .entry(*id)
                    .or_insert_with(|| index.franchise(*id));
            }
            let judge = |ids: &[i64], normalized: &str, prepared: &identify::PreparedTitle| {
                ids.iter()
                    .filter(|id| {
                        names.get(id).is_some_and(|forms| {
                            forms.iter().any(|f| normalized.contains(f.as_str()))
                        })
                    })
                    .filter_map(|id| {
                        let franchise = franchises.get(id)?.as_ref()?;
                        Some((*id, identify::identify_prepared(franchise, prepared)))
                    })
                    .collect::<Vec<_>>()
            };
            group
                .titles
                .into_iter()
                .map(|title| {
                    let prepared = identify::PreparedTitle::of(&release_title::parse(&title));
                    let normalized = auto_search::normalize_title(&title);
                    Judged {
                        own: judge(&group.label, &normalized, &prepared),
                        relatives: judge(&group.relatives, &normalized, &prepared),
                        label: group.label.clone(),
                        title,
                    }
                })
                .collect()
        },
    );
    judged.into_iter().flatten().collect()
}

fn verdicts(v: &[(i64, Verdict)]) -> String {
    v.iter()
        .map(|(id, v)| format!("{id}: {}", short(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The corpus through `identify`, held to its numbers. A change that
/// improves one tightens the limit; a deliberate trade loosens it with
/// the reason in the commit. The snapshot lists every missed, wrong and
/// tied title, so a moved number shows which titles moved.
#[test]
fn identify_over_the_corpus_holds_its_numbers() {
    const RECOGNIZED_MIN: usize = 16_099;
    const MISSED_MAX: usize = 1_250;
    const BLOCKED_MIN: usize = 6_568;
    const WRONG_TARGET_MAX: usize = 1_181;
    const WRONG_TIE_MAX: usize = 301;

    let judged = judge_corpus();
    let count = |f: fn(&Judged) -> bool| judged.iter().filter(|j| f(j)).count();
    let (recognized, missed, blocked, wrong_target, wrong_tie) = (
        count(Judged::recognized),
        count(Judged::missed),
        count(Judged::blocked),
        count(Judged::wrong_target),
        count(Judged::wrong_tie),
    );
    eprintln!(
        "{} titles, {} naming a label entry: recognized {recognized}, missed {missed}; \
         naming a relative: blocked {blocked}, a relative's target {wrong_target}, tie {wrong_tie} \
         (accepted for a relative either way: {})",
        judged.len(),
        count(|j| !j.own.is_empty()),
        count(|j| j.wrong_target() || j.wrong_tie()),
    );

    let mut groups: BTreeMap<String, (usize, &str)> = BTreeMap::new();
    for j in &judged {
        for (kind, hit) in [
            ("missed", j.missed()),
            ("wrong", j.wrong_target()),
            ("tie", j.wrong_tie()),
        ] {
            if hit {
                let key = format!(
                    "{kind} {:?} [{}] relatives [{}]",
                    j.label,
                    verdicts(&j.own),
                    verdicts(&j.relatives)
                );
                groups.entry(key).or_insert((0, &j.title)).0 += 1;
            }
        }
    }
    let lines: Vec<String> = groups
        .iter()
        .map(|(key, (n, title))| format!("{key} x{n}\n    {title}"))
        .collect();
    insta::assert_snapshot!("identify_corpus", lines.join("\n"));

    let mut failures = Vec::new();
    for (name, value, limit, floor) in [
        ("recognized", recognized, RECOGNIZED_MIN, true),
        ("missed", missed, MISSED_MAX, false),
        ("blocked", blocked, BLOCKED_MIN, true),
        ("a relative's target", wrong_target, WRONG_TARGET_MAX, false),
        ("a relative's tie", wrong_tie, WRONG_TIE_MAX, false),
    ] {
        if floor && value < limit {
            failures.push(format!("{name}: {value}, floor {limit}"));
        }
        if !floor && value > limit {
            failures.push(format!("{name}: {value}, ceiling {limit}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The 1997 Pocket Monsters series as AniList has it: the 2023 one is in
/// no reach of its franchise walk, and only the year in the title tells
/// the two apart. (Titles from Nyaa, December 2026.)
#[test]
fn a_later_show_of_the_name_is_told_by_its_year_alone() {
    let graph = vendored().graph;
    // What the caches hold after an add: the relations of the series and
    // of its sequel, and no further.
    let mut fresh = graph.clone();
    fresh.edges.retain(|e| [527, 1564].contains(&e.from));
    let fresh = fresh.around(527).unwrap().build(527, &[]).unwrap();
    // After every sweep: the whole chain, where an 11-episode entry of
    // 2023 may be the one named.
    let index = graph.index();
    let whole = index.franchise(527).unwrap();
    let later = index.franchise(158871).expect("the 2023 series");
    assert!(whole.entry(158870).is_some() && whole.entry(158871).is_none());
    for title in [
        "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
        "[Some-Stuffs] Pocket Monsters (2023) 157 (1080p) v2 [CE2064AE]",
        "[Some-Stuffs] Pocket Monsters (2023) 162 (1080p HEVC 10-bit) [9F1F267C]",
        "[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)",
        "[Some-Stuffs] Pocket Monsters (2023) 001-136 (1080p) [Batch]",
        "[Some-Stuffs] Pocket Monsters (2023) 137-150 (1080p) [Mini-Batch]",
    ] {
        match identify::identify(&fresh, title) {
            Verdict::Rival(r) => {
                assert_eq!(
                    (r.entry, r.title.as_str()),
                    (None, "Pocket Monsters (2023)")
                );
            }
            other => panic!("{title}: {other:?}"),
        }
        let verdict = identify::identify(&whole, title);
        assert!(verdict.is_veto(), "{title}: {verdict:?}");
        let parsed = release_title::parse(title);
        assert!(identify::is_target_by_year(&later, &parsed), "{title}");
    }
    let own = "[SOSSubs] Pocket Monsters (Pokemon) - Full Original Series";
    for franchise in [&fresh, &whole] {
        assert_eq!(identify::identify(franchise, own), Verdict::Target);
    }
}

/// SOSSubs titles its packs of three series alike: the name they share, an
/// alternate name in brackets, then the words that say which series it is.
/// (Titles from Nyaa, December 2026.)
#[test]
fn a_pack_is_the_series_named_after_the_bracketed_name() {
    let graph = vendored().graph;
    let index = graph.index();
    let original = index.franchise(527).expect("the 1997 series");
    for (title, series) in [
        (
            "[SOSSubs] Pocket Monsters (Pokemon) - Full Diamond & Pearl (Eps 1-193 + Movies 10-23 + Specials and Bonus Content) ENG SOFTSUB",
            1565,
        ),
        (
            "[SOSSubs] Pocket Monsters (Pokemon) - Full Advanced Generation Series (Eps 1-192 + Movies 6-9 + Specials and Bonus Content) SOFTSUB",
            1564,
        ),
    ] {
        match identify::identify(&original, title) {
            Verdict::Rival(r) => assert_eq!(r.entry, Some(series), "{title}"),
            other => panic!("{title}: {other:?}"),
        }
    }
    let advanced = index.franchise(1564).expect("Advanced Generation");
    assert_eq!(
        identify::identify(
            &advanced,
            "[SOSSubs] Pocket Monsters (Pokemon) - Full Advanced Generation Series (Eps 1-192 + Movies 6-9 + Specials and Bonus Content) SOFTSUB",
        ),
        Verdict::Target
    );
    // The 1997 series' own packs, under words that name no other entry.
    for title in [
        "[SOSSubs] Pocket Monsters (Pokemon) - Full Original Series (Eps 1-279 + Movies 1-5, 20-22 + Specials and Bonus Content) SOFTSUB",
        "[SOSSubs] Pocket Monsters (Pokemon) - Indigo League (Eps 01-82 + Movie 01, 20 & 21) HARDSUB",
        "[SOSSubs] Pocket Monsters (Pokemon) - Orange League (Eps 083 - 118 + Ep 61, Movie 02, Mystery Dungeon 1-3, & Specials)  [UPDATED]",
    ] {
        let verdict = identify::identify(&original, title);
        assert!(
            matches!(verdict, Verdict::Target | Verdict::Spans),
            "{title}: {verdict:?}"
        );
    }
}

/// The 2023 series is linked to no older one, so the packs above have no
/// entry of its franchise to be. Its title carries a year because the bare
/// name is another show's, and the words they go on with are in none of its
/// names. (Titles from Nyaa, December 2026.)
#[test]
fn an_older_series_pack_is_not_the_show_titled_with_a_year() {
    let graph = vendored().graph;
    let index = graph.index();
    let horizons = index.franchise(158871).expect("the 2023 series");
    assert!(horizons.entry(527).is_none() && horizons.entry(1565).is_none());
    for title in [
        "[SOSSubs] Pocket Monsters (Pokemon) - Full Diamond & Pearl (Eps 1-193 + Movies 10-23 + Specials and Bonus Content) ENG SOFTSUB",
        "[SOSSubs] Pocket Monsters (Pokemon) - Full Advanced Generation Series (Eps 1-192 + Movies 6-9 + Specials and Bonus Content) SOFTSUB",
        "[SOSSubs] Pocket Monsters (Pokemon) - Full Original Series (Eps 1-279 + Movies 1-5, 20-22 + Specials and Bonus Content) SOFTSUB",
        "[SOSSubs] Pocket Monsters (Pokemon) - Indigo League (Eps 01-82 + Movie 01, 20 & 21) HARDSUB",
        "[SOSSubs] Pocket Monsters (Pokemon) - Orange League (Eps 083 - 118 + Ep 61, Movie 02, Mystery Dungeon 1-3, & Specials)  [UPDATED]",
    ] {
        match identify::identify(&horizons, title) {
            Verdict::Rival(r) => assert_eq!(r.entry, None, "{title}"),
            other => panic!("{title}: {other:?}"),
        }
        // The 2019 series, whose franchise holds them all, and the same
        // just added, with nothing but itself known.
        let journeys = index.franchise(112153).expect("the 2019 series");
        assert!(identify::identify(&journeys, title).is_veto(), "{title}");
        let mut alone = graph.clone();
        alone.nodes.retain(|n| n.id == 112153);
        alone.edges.clear();
        let alone = alone.build(112153, &[]).unwrap();
        assert!(identify::identify(&alone, title).is_veto(), "{title}");
    }
    // Its own releases, with the year groups write and without.
    for title in [
        "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
        "[Some-Stuffs] Pocket Monsters (2023) 137-150 (1080p) [Mini-Batch]",
        "[NanakoRaws] Pocket Monsters (2023) - 056 (1080p).mkv (include JPsub)",
        "[Group] Pocket Monsters - 161 (1080p)",
    ] {
        let verdict = identify::identify(&horizons, title);
        assert!(!verdict.is_veto(), "{title}: {verdict:?}");
    }
}

/// The remakes AniList links to the original only through another telling
/// of it: Berserk (2016) follows the films, and the 2012 JoJo series is
/// the prequel of the Stardust Crusaders one. Titles from Nyaa, each with
/// the year it was posted.
#[test]
fn a_remake_past_another_telling_is_told_by_the_year_of_the_post() {
    let graph = vendored().graph;
    let index = graph.index();
    let later = |id: i64, title: &str, posted: i32| {
        let franchise = index.franchise(id).expect("an entry of the graph");
        let parsed = release_title::parse(title);
        let verdict = identify::identify_parsed(&franchise, &parsed);
        assert!(!verdict.is_veto(), "{title}: {verdict:?}");
        identify::later_namesake(&franchise, &parsed, Some(posted)).map(|tie| tie.entry)
    };
    for (title, posted) in [
        ("[HorribleSubs] Berserk - 05 [1080p].mkv", 2016),
        ("Berserk - 05 (1280x720 HEVC2 AAC).mkv", 2016),
        ("[TW] Berserk - 05 [720p]", 2016),
        ("Berserk 01-12 (1280x720 HEVC2 AAC) (Batch)", 2016),
        ("[HorribleSubs] Berserk - 13 [720p].mkv", 2017),
        ("[HorribleSubs] Berserk - 24 [720p].mkv", 2017),
        (
            "[Erai-raws] Berserk - 05 [1080p][Multiple Subtitle][10B2A837].mkv",
            2017,
        ),
    ] {
        assert_eq!(later(33, title, posted), Some(21560), "{title}");
    }
    for (title, posted) in [
        ("[DeadFish] Berserk - Batch [BD][720p][MP4][AAC]", 2013),
        (
            "Kenpuu Denki Berserk [BD JP, 1080p, x264 10-bit, AAC] [DEXA]",
            2018,
        ),
        (
            "[BNDR] Berserk (1997) (Kenpuu Denki Berserk) [Bluray] [Dual Audio] [1080p] [x265] [AAC]",
            2019,
        ),
        (
            "[SAD] Berserk (1997) [BD 1080p AVC] [Dual Audio AAC] | Kenpuu Denki Berserk",
            2022,
        ),
        (
            "[Erai-raws] Kenpuu Denki Berserk - 01 ~ 25 [1080p NF WEB-DL AVC AAC][MultiSub] [BATCH]",
            2025,
        ),
    ] {
        assert_eq!(later(33, title, posted), None, "{title}");
    }
    // The 1993 OVA.
    for title in [
        "[DeadFish] JoJo no Kimyou na Bouken - 05 [720p][AAC].mp4",
        "[Commie] JoJo's Bizarre Adventure - 05 [DBE36A0F].mkv",
        "[MMM] Jojo's Bizarre Adventure 05",
    ] {
        assert_eq!(later(666, title, 2012), Some(14719), "{title}");
        assert_eq!(later(666, title, 2011), None, "{title}");
    }
    // Not when the title says it is the OVA.
    let own = "[Group] JoJo's Bizarre Adventure OVA 01-06 [DVD]";
    assert_eq!(later(666, own, 2018), None);
    // The third season of the 2024 Ranma has no episode count yet, and
    // claims no pack of the 1989 series' 18 for that.
    assert_eq!(later(210, "[Group] Ranma 1/2 01-18 [DVD]", 2026), None);
}

/// A pack that lists a film behind its seasons, with the film's year.
/// (Title from Nyaa, December 2026.)
#[test]
fn a_films_year_does_not_date_the_seasons_before_it() {
    let graph = vendored().graph;
    let index = graph.index();
    let pack = "[TheFantastics] Psycho-Pass - S01 & S02 + Film 2015 VOSTFR (Bluray x264 10bits 1080p DTS / FLAC)";
    for id in [13601, 20513] {
        let franchise = index.franchise(id).unwrap();
        assert_eq!(identify::identify(&franchise, pack), Verdict::Spans, "{id}");
    }
}

/// Vendors `franchises.json.gz`: loads anibridge's mappings (cached under
/// `ID_CACHE`, default `target/identify-cache`), labels every corpus AniDB
/// anime with its AniList entries, then fetches from AniList, level by
/// level for all of them at once, every entry each one's franchise walk
/// reaches on the chain, until no walk wants more. About ten minutes at
/// one request per 2.5 s; run it with `cargo test --release`:
/// `cargo test --release --features test-support --test identify_corpora -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "fixture tool: fetches anibridge and AniList; ID_CACHE"]
async fn vendor_corpus_franchises() {
    let cache = std::env::var("ID_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/identify-cache")
        });
    std::fs::create_dir_all(&cache).expect("cache dir");
    // SAFETY: set before anything reads the environment on other threads.
    unsafe { std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", &cache) };
    assert!(
        ryokan::services::anibridge::ensure_loaded().await,
        "anibridge mappings did not load"
    );

    let aids: BTreeSet<i64> = labeled_titles().into_iter().map(|(_, aid)| aid).collect();
    let mut labels = BTreeMap::new();
    for aid in aids {
        let entries = ryokan::services::anibridge::anilist_ids_for_anidb(aid).await;
        if !entries.is_empty() {
            labels.insert(aid, entries);
        }
    }
    let roots: BTreeSet<i64> = labels.values().flatten().copied().collect();
    println!(
        "{} labeled anime, {} AniList entries",
        labels.len(),
        roots.len()
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("client");
    let mut collector = fetch::Collector::default();
    let mut pending: Vec<i64> = roots.iter().copied().collect();
    while !pending.is_empty() {
        collector.fetch(&client, &pending).await;
        let graph = collector.snapshot();
        let index = graph.index();
        let mut wanted = BTreeSet::new();
        for root in &roots {
            let Some(franchise) = index.franchise(*root) else {
                continue;
            };
            wanted.extend(
                franchise
                    .entries()
                    .iter()
                    .filter(|e| e.on_chain && !collector.is_fetched(e.id))
                    .map(|e| e.id),
            );
        }
        pending = wanted.into_iter().collect();
        println!(
            "{} requests, {} entries; {} more to fetch",
            collector.requests(),
            graph.nodes.len(),
            pending.len()
        );
    }
    let vendored = Vendored {
        labels,
        graph: collector.finish().await,
    };
    let path = corpus_dir().join("franchises.json.gz");
    let file = std::fs::File::create(&path).expect("create franchises");
    let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::best());
    serde_json::to_writer(&mut gz, &vendored).expect("write franchises");
    gz.finish().expect("finish gzip");
    println!(
        "{}: {} entries, {} edges",
        path.display(),
        vendored.graph.nodes.len(),
        vendored.graph.edges.len()
    );
}

#[test]
#[ignore = "probe: ID_PROBE='<anilist id>|<title>'"]
fn probe() {
    let probe = std::env::var("ID_PROBE").expect("ID_PROBE");
    let (id, title) = probe.split_once('|').expect("id|title");
    let id: i64 = id.parse().expect("id");
    let vendored = vendored();
    let index = vendored.graph.index();
    let franchise = index.franchise(id).expect("entry");
    for e in franchise.entries() {
        eprintln!(
            "  {} {:?} {} {:?} chain={}",
            e.id, e.title, e.format, e.episodes, e.on_chain
        );
    }
    eprintln!("{:?}", identify::identify(&franchise, title));
}

/// A year of the run beside a series' own name leaves the title that
/// series': the name of the one that began in it differs by a lone letter,
/// a cour or a word the title doesn't write, or it is another season than
/// the title states.
#[test]
fn a_year_of_the_run_stays_with_the_series_the_title_names() {
    let graph = vendored().graph;
    let index = graph.index();
    let verdict = |id, title| identify::identify(&index.franchise(id).unwrap(), title);
    let mut wrong = Vec::new();
    for (own, later, title) in [
        (740, 532, "[Group] Sailor Moon R (1994) - 36 [480p]"),
        (740, 532, "[Group] Sailor Moon R Season 2 (1994) [480p]"),
        (
            740,
            532,
            "[Group] Pretty Guardian Sailor Moon R (1994) [480p]",
        ),
        (98, 99, "[Group] My-HiME (2005) - 25 [480p]"),
        (98, 99, "[Group] My-HiME Season 1 (2005) [480p]"),
        (223, 813, "[Group] Dragon Ball (1989) - 150 [480p]"),
        (223, 813, "[Group] Dragon Ball Season 5 (1989) [480p]"),
        (223, 813, "[Group] ドラゴンボール (1989) - 150 [480p]"),
        (3579, 4486, "[Group] Getter Robo (1975) - 38 [480p]"),
        (
            20605,
            20850,
            "[Group] Tokyo Ghoul (2015) (Season 1) [BDRip 1080p]",
        ),
        (
            180082,
            198727,
            "[Group] Chitose Is in the Ramune Bottle (2026) - S01E11 [1080p]",
        ),
        (
            99733,
            101594,
            "[Group] Cardfight!! Vanguard G Z (2018) - 14 [1080p]",
        ),
        (
            99733,
            101594,
            "[Group] Cardfight!! Vanguard G Z S04 (2018) - 14 [1080p]",
        ),
    ] {
        if verdict(own, title).is_veto() {
            wrong.push(format!("{title} for {own}: {:?}", verdict(own, title)));
        }
        // Two later ones alone take their predecessor's: `NameForm` drops
        // the `G` and the `Z`, and the `√A`.
        if ![101594, 20850].contains(&later) && verdict(later, title) == Verdict::Target {
            wrong.push(format!("{title} is taken for {later}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
