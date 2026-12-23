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
use ryokan::services::media::EpisodeFile;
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

/// (how the pack's title starts, the entry it is read for, its other files).
type Pack = (&'static str, i64, &'static [(i64, usize)]);

const PACKS: &[Pack] = &[
    // The 2000 OVA (665) is season 2 of a TVDB show of its own.
    (
        "[Sergio00166] JoJo's Bizarre Adventure 001-190 (BD",
        14719,
        &[
            (20474, 24),
            (20799, 24),
            (21450, 39),
            (102883, 39),
            (131942, 12),
            (146722, 26),
        ],
    ),
    (
        "[Sergio00166] JoJo's Bizarre Adventure 001-190 (BD",
        20474,
        &[
            (14719, 26),
            (21450, 39),
            (102883, 39),
            (131942, 12),
            (146722, 26),
        ],
    ),
    // `S01E11 OVA` is past the first season's ten, and the spin-off (150075)
    // has twelve.
    (
        "[Cerberus] Kono Subarashii Sekai ni Shukufuku wo! (KonoSuba)",
        21699,
        &[(0, 1), (21202, 10)],
    ),
    // Shows of their own TVDB number, told by name.
    (
        "[neoHEVC] Show By Rock!!",
        20843,
        &[(21476, 12), (113470, 12), (113476, 12)],
    ),
    (
        "[neoHEVC] Show By Rock!!",
        113470,
        &[(20843, 12), (21476, 12), (113476, 12)],
    ),
    (
        "[Cryon] Mobile Suit Gundam - Iron-Blooded Orphans",
        21749,
        &[(21268, 25)],
    ),
    (
        "[Cryon] Mobile Suit Gundam - Iron-Blooded Orphans",
        10937,
        &[(21268, 25), (21749, 25)],
    ),
    (
        "[BlackRabbit] Dragon Ball Kai (2009) - S01",
        170083,
        &[(6033, 97), (11359, 1)],
    ),
    (
        "[Trix] Steins;Gate (Complete Series)",
        21127,
        &[(0, 4), (9253, 25)],
    ),
    // `Chihayafuru 2 - OVA` with the second season's.
    ("[FAV] Chihayafuru 1-3", 10800, &[(14397, 26), (101215, 24)]),
    ("[FAV] Chihayafuru 1-3", 14397, &[(10800, 25), (101215, 24)]),
    (
        "[Trix] Fruits Basket (2019-2022)",
        120,
        &[(105334, 25), (111762, 25), (124194, 13)],
    ),
    // Nothing in it is Kai's, its first season and its specials included.
    ("Dragon Ball Z Complete", 6033, &[(0, 156), (813, 144)]),
    // Its `Overlord S00E45` files are the series' specials.
    (
        "[Krazzen] Ple Ple Pleiades Season 4 (1-13)",
        20832,
        &[(0, 13), (151898, 13)],
    ),
    // One name throughout, which is all another entry's.
    ("[Okay-Subs] Higurashi no Naku Koro ni S2", 114446, &[]),
    // The series the pack is read for has no English title.
    (
        "[neoHEVC] That Time I Got Reincarnated as a Slime [Season 2",
        217331,
        &[],
    ),
    (
        "[neoHEVC] Re Zero - Starting Life in Another World [Season 2]",
        120700,
        &[(108632, 13), (119661, 12)],
    ),
];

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

/// Every labeled title judged, and beside it the same title tagged as a
/// first season ([`tagged_as_a_first_season`]) where Prowlarr would tag it.
fn judge_corpus() -> Vec<(Judged, Option<Judged>)> {
    let titles = labeled_titles()
        .into_iter()
        .flat_map(|(title, aid)| {
            let tagged = tagged_as_a_first_season(&title);
            std::iter::once(title).chain(tagged).map(move |t| (t, aid))
        })
        .collect();
    let mut judged = judge_titles(titles).into_iter().peekable();
    let mut corpus = Vec::new();
    while let Some(plain) = judged.next() {
        let tagged = tagged_as_a_first_season(&plain.title)
            .map(|title| judged.next_if(|j| j.title == title).expect("judged next"));
        corpus.push((plain, tagged));
    }
    corpus
}

/// Titles judged, each with its AniDB anime. Franchises are built once per
/// entry and kept while the titles of one franchise run.
fn judge_titles(labeled: Vec<(String, i64)>) -> Vec<Judged> {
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
    for (title, aid) in labeled {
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

/// The two checks over the whole corpus, which is judged once for both: it
/// is most of what either costs.
#[test]
fn identify_over_the_corpus_holds_its_numbers() {
    let corpus = judge_corpus();
    a_first_season_tag_hands_the_corpus_to_no_other_entry(&corpus);
    let plain: Vec<Judged> = corpus.into_iter().map(|(plain, _)| plain).collect();
    the_corpus_holds_its_numbers(&plain);
}

/// The corpus through `identify`, held to its numbers. A change that
/// improves one tightens the limit; a deliberate trade loosens it with
/// the reason in the commit. The snapshot lists every missed, wrong and
/// tied title, so a moved number shows which titles moved.
fn the_corpus_holds_its_numbers(judged: &[Judged]) {
    const RECOGNIZED_MIN: usize = 16_100;
    const MISSED_MAX: usize = 1_260;
    const BLOCKED_MIN: usize = 6_626;
    const WRONG_TARGET_MAX: usize = 1_170;
    const WRONG_TIE_MAX: usize = 270;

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
    for j in judged {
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

/// The files of real packs that are not the series the pack was taken for,
/// counted by the entry their names give them to (0 where that is not known).
#[test]
fn a_packs_files_go_to_the_entries_their_names_say() {
    let vendored = vendored();
    let index = vendored.graph.index();
    let mut packs: HashMap<String, Vec<String>> = HashMap::new();
    let lists = std::fs::File::open(corpus_dir().join("file-lists.jsonl.gz")).unwrap();
    for line in std::io::BufReader::new(flate2::read::GzDecoder::new(lists)).lines() {
        let row: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let files = row["files"].as_array().unwrap();
        packs.insert(
            row["title"].as_str().unwrap().to_string(),
            files
                .iter()
                .map(|f| f[0].as_str().unwrap().to_string())
                .collect(),
        );
    }
    let mut wrong = Vec::new();
    for (starts, target, expected) in PACKS {
        let named: Vec<&Vec<String>> = packs
            .iter()
            .filter(|(title, _)| title.starts_with(starts))
            .map(|(_, files)| files)
            .collect();
        let [files] = named[..] else {
            panic!("{} packs are {starts}", named.len());
        };
        let franchise = index.franchise(*target).unwrap();
        let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
        for owner in identify::files_of_other_entries(&franchise, files, starts, Some(0)).files {
            match owner {
                Some(identify::FileOwner::Entry(e)) => *counts.entry(e.id).or_default() += 1,
                Some(identify::FileOwner::Unclear) => *counts.entry(0).or_default() += 1,
                None => {}
            }
        }
        if counts != expected.iter().copied().collect() {
            wrong.push(format!("{starts} for {target}: {counts:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The names the corpus' own files and titles go by, asked about as files
/// in the folder of each entry they are labeled with
/// (`identify::another_series_by_name`, behind `own_season`). A hit takes
/// the file off that entry's page. The snapshot lists every one: each is
/// the other entry's name, where AniDB's grain (one anime for several
/// AniList entries) or a wrong label put it with this one. It names the
/// numbers that stay this entry's all the same (`OtherSeries::has`), were
/// there any.
#[test]
fn a_file_s_own_name_is_not_another_series_name() {
    let vendored = vendored();
    // Each name with the numbers it came with.
    type Names = BTreeMap<String, BTreeSet<i32>>;
    let mut by_aid: BTreeMap<i64, Names> = BTreeMap::new();
    let mut add = |aid: i64, file: &str| {
        let parsed = release_title::parse(file);
        if let Some(name) = parsed.name_zones().names.first()
            && parsed.seasons.numbers.iter().all(|season| *season == 1)
            && vendored.labels.contains_key(&aid)
        {
            let numbers = by_aid
                .entry(aid)
                .or_default()
                .entry(name.clone())
                .or_default();
            numbers.extend(parsed.episodes.as_ref().map(|claim| claim.first));
        }
    };
    for (title, aid) in labeled_titles() {
        add(aid, &title);
    }
    let packs = std::fs::File::open(corpus_dir().join("file-lists.jsonl.gz")).expect("file lists");
    for line in std::io::BufReader::new(flate2::read::GzDecoder::new(packs)).lines() {
        let row: Value = serde_json::from_str(&line.expect("read line")).expect("JSON line");
        let Some(aid) = row["anidb_aid"].as_i64() else {
            continue;
        };
        for file in row["files"].as_array().into_iter().flatten() {
            let path = file[0].as_str().unwrap_or_default();
            let name = path.rsplit('/').next().unwrap_or(path);
            if name.ends_with(".mkv") || name.ends_with(".mp4") || name.ends_with(".avi") {
                add(aid, name);
            }
        }
    }
    let asked: usize = by_aid.values().map(BTreeMap::len).sum();
    assert!(asked >= 7_600, "{asked} names");

    let mut hits: Vec<String> = in_parallel(
        &vendored.graph,
        by_aid.into_iter().collect(),
        |index, _: &mut (), (aid, names): (i64, Names)| {
            let mut hits = Vec::new();
            for id in &vendored.labels[&aid] {
                let Some(franchise) = index.franchise(*id) else {
                    continue;
                };
                for (name, numbers) in &names {
                    if let Some(other) = identify::another_series_by_name(&franchise, name) {
                        let Verdict::Rival(rival) = identify::identify(&franchise, name) else {
                            unreachable!("only a rival's name is another's");
                        };
                        let own = &franchise.target().title;
                        let mut hit = format!("{id} {own}\n    {name}\n    {}", rival.title);
                        let kept: Vec<i32> =
                            numbers.iter().copied().filter(|n| !other.has(*n)).collect();
                        if !kept.is_empty() {
                            hit.push_str(&format!("\n    not {kept:?}"));
                        }
                        hits.push(hit);
                    }
                }
            }
            hits
        },
    )
    .into_iter()
    .flatten()
    .collect();
    hits.sort();
    insta::assert_snapshot!("another_series_names", hits.join("\n"));
}

/// A long series' files named after an arc that another entry retells: the
/// number says whose they are. Bleach's sequel is in several parts, and a
/// number past the first part's count is still the sequel's.
#[test]
fn a_number_only_the_series_reaches_is_no_retelling_s() {
    let graph = vendored().graph;
    let index = graph.index();
    for (target, name, number, theirs) in [
        (21, "One Piece - Fish-Man Island", 523, false),
        (21, "One Piece - Fish-Man Island", 5, true),
        (11061, "Hunter x Hunter - Greed Island", 60, false),
        (11061, "Hunter x Hunter - Greed Island", 5, true),
        (11061, "Hunter x Hunter - Yorknew City", 45, false),
        (11061, "Hunter x Hunter - Yorknew City", 5, true),
        (269, "Bleach - Sennen Kessen-hen", 5, true),
        (269, "Bleach - Sennen Kessen-hen", 20, true),
        (269, "Bleach - Sennen Kessen-hen", 30, true),
        // No entry of them reaches it, and the series doesn't either.
        (
            20799,
            "JoJo no Kimyou na Bouken - Diamond wa Kudakenai",
            500,
            true,
        ),
    ] {
        let franchise = index.franchise(target).expect("a franchise");
        let other = identify::another_series_by_name(&franchise, name)
            .unwrap_or_else(|| panic!("{name} says no other series"));
        assert_eq!(other.has(number), theirs, "{name} - {number}: {other:?}");
    }
}

/// The corpus' own episode files asked about in the folder of each entry
/// they are labeled with, and in another show's (`identify::SeriesWords`,
/// behind `own_season`). An own file it finds no word of stays when the
/// series is removed, and another show's that shares a word can go with it.
#[test]
fn a_file_s_name_has_a_word_of_its_own_series_and_none_of_another() {
    let vendored = vendored();
    let mut by_aid: BTreeMap<i64, BTreeMap<String, String>> = BTreeMap::new();
    let packs = std::fs::File::open(corpus_dir().join("file-lists.jsonl.gz")).expect("file lists");
    for line in std::io::BufReader::new(flate2::read::GzDecoder::new(packs)).lines() {
        let row: Value = serde_json::from_str(&line.expect("read line")).expect("JSON line");
        let Some(aid) = row["anidb_aid"].as_i64() else {
            continue;
        };
        if !vendored.labels.contains_key(&aid) {
            continue;
        }
        for file in row["files"].as_array().into_iter().flatten() {
            let path = file[0].as_str().unwrap_or_default();
            let name = path.rsplit('/').next().unwrap_or(path);
            if name.ends_with(".mkv")
                && let Some(show) = release_title::parse(name).name_zones().names.first()
                && let Some(file) = EpisodeFile::at(name)
                && !identify::is_titled_by_its_episode(show, name, file.episode_number)
            {
                // One file for each name of the show.
                let names = by_aid.entry(aid).or_default();
                names
                    .entry(show.clone())
                    .or_insert_with(|| name.to_string());
            }
        }
    }
    let shows: Vec<(i64, Vec<String>)> = by_aid
        .into_iter()
        .map(|(aid, names)| (aid, names.into_values().collect()))
        .collect();
    let asked = in_parallel(
        &vendored.graph,
        (0..shows.len()).collect(),
        |index, _: &mut (), at: usize| {
            let (aid, own) = &shows[at];
            let entry = vendored.labels[aid]
                .iter()
                .find_map(|id| index.franchise(*id));
            let franchise = entry?;
            let words = identify::SeriesWords::of(Some(&franchise), &[]);
            let says_nothing =
                |file: &String| words.say_nothing_of(&release_title::parse(file).name_zones());
            let unknown: Vec<String> = own.iter().filter(|f| says_nothing(f)).cloned().collect();
            // Shows spread over the corpus, relatives aside.
            let others: Vec<&String> = (1..=5)
                .map(|step| &shows[(at + step * 97) % shows.len()])
                .filter(|(aid, _)| {
                    let labels = &vendored.labels[aid];
                    !labels.iter().any(|id| franchise.entry(*id).is_some())
                })
                .filter_map(|(_, files)| files.first())
                .collect();
            let shared = others.iter().filter(|f| !says_nothing(f)).count();
            Some((own.len(), unknown, others.len(), shared))
        },
    );
    let (mut own, mut unknown, mut others, mut shared) = (0, Vec::new(), 0, 0);
    for (names, missed, strangers, taken) in asked.into_iter().flatten() {
        own += names;
        unknown.extend(missed);
        others += strangers;
        shared += taken;
    }
    let numbers = format!(
        "own {own}, unknown {}, others {others}, shared {shared}\n{}",
        unknown.len(),
        unknown.join("\n")
    );
    assert!(own >= 1_600 && others >= 5_000, "{numbers}");
    assert!(unknown.len() <= 14, "{numbers}");
    assert!(shared * 100 <= others * 3, "{numbers}");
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

/// AniList titles the 2019 and the 2023 series with their years, and
/// neither is in reach of the other's franchise walk. (Titles from Nyaa,
/// December 2026.)
#[test]
fn a_series_titled_with_a_year_is_told_from_the_one_of_another_year() {
    let graph = vendored().graph;
    let index = graph.index();
    let of_2019 = index.franchise(112153).expect("the 2019 series");
    let of_2023 = index.franchise(158871).expect("the 2023 series");
    assert!(of_2019.entry(158871).is_none() && of_2023.entry(112153).is_none());
    for (title, own, other) in [
        (
            "[Pokefans] Pocket Monsters (2019) 01-40",
            &of_2019,
            &of_2023,
        ),
        (
            "[Pokefans] Pocket Monsters (2019) 41-80",
            &of_2019,
            &of_2023,
        ),
        (
            "[Some-Stuffs] Pocket Monsters (2019) (1080p) 001-070 [Mini-Batch] (PM19 | PM2019 | Pokemon 2019 | Pokémon Journeys The Series)",
            &of_2019,
            &of_2023,
        ),
        (
            "[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)",
            &of_2023,
            &of_2019,
        ),
        (
            "[Some-Stuffs] Pocket Monsters (2023) 137-150 (1080p) [Mini-Batch]",
            &of_2023,
            &of_2019,
        ),
    ] {
        let parsed = release_title::parse(title);
        assert!(identify::is_target_by_year(own, &parsed), "{title}");
        let verdict = identify::identify_parsed(other, &parsed);
        assert!(verdict.is_veto(), "{title}: {verdict:?}");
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

/// The years of a pack say what it can't hold, wherever the title writes them
/// and whatever show it is. (Titles from Nyaa.)
#[test]
fn a_pack_over_before_the_series_began_is_not_the_series() {
    const MONSTER: &str = "[V2] [JAP-ENG] Monster [2004-2005] COMPLETE (Series+Manga+OSTs+Extras) DVDRip x265 AC-3 DD 2.0 Kira [SEV]";
    const MONSTER_TOO: &str = "[Anime Time] Monster (2004 - 2005) Complete [Dual Audio] [DVD][480p][HEVC 10bit x265][AAC][Eng Sub] [Batch]";
    // The season numbers are the group's own: TVDB's eighth is of 2018.
    const FAIRY_TAIL: &str = "[Judas] Fairy Tail (2009-2014) (Seasons 1-8 + OVAs) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)";
    const FAIRY_TAIL_TOO: &str = "[Deadmau- RAWS] フェアリーテイル / Fairy Tail (2009-2016) [S01-02 + 9 OVAs] [Ep 01-277 of 277] (BDRip 1080p X264 TrueHD) [International Release]";
    const FAIRY_TAIL_ALL: &str = "[Deadmau- RAWS] フェアリーテイル / Fairy Tail (2009-2019) [S01-03 + 9 OVAs] [Ep 01-328 of 328] (BDRip 1080p X264 TrueHD) (Batch) [International Release]";
    const CATS_EYE: &str = "【BDMV】[キャッツ♥アイ] (CAT'S EYE) CAT'S♥EYE: Season 1 + 2 (1983-1984) (Discotek Media, US)";
    const POKEMON_FILMS: &str =
        "[YYDM-11FANS][Pocket_Monsters_Movies][BDRIP][1998-2014][1080P][X264-10bit_AACx2][MP4]";
    const GINTAMA: &str =
        "[Yousei-raws] Gintama S1- S4 銀魂 (2006-2010)  [DVDrip 760x576 x264 FLAC] + Subs";
    // Its episodes go on to 316, the last of 2016, whatever its years say.
    const GINTAMA_ALL: &str = "[AnimeRG] Gintama EP 001-316 (2006-2013) Gin Tama [BD-RIP] [WEB-RIP] [720p] [x265] [pseudo]";
    const LOG_HORIZON: &str = "[EMBER] Log Horizon (2013-2021) (Season 1+2+3) [BDRip] [1080p Dual Audio HEVC 10 bits DD] (Batch)";

    let graph = vendored().graph;
    let index = graph.index();
    let judge = |id: i64, title: &str| {
        let franchise = index.franchise(id).expect("an entry of the graph");
        identify::identify(&franchise, title)
    };
    for (id, title) in [
        // "Golden Kamuy 2nd Season OVA", which has "Monster" as a synonym.
        (124756, MONSTER),
        (124756, MONSTER_TOO),
        (99749, FAIRY_TAIL),
        (99749, FAIRY_TAIL_TOO),
        (139095, FAIRY_TAIL_TOO),
        (139095, FAIRY_TAIL_ALL),
        (184718, CATS_EYE),
        (158871, POKEMON_FILMS),
        (97889, GINTAMA),
        (97889, GINTAMA_ALL),
    ] {
        let verdict = judge(id, title);
        assert!(verdict.is_veto(), "{id}: {title}: {verdict:?}");
    }
    for (id, title) in [
        (19, MONSTER),
        (19, MONSTER_TOO),
        (6702, FAIRY_TAIL),
        (20626, FAIRY_TAIL),
        (6702, FAIRY_TAIL_ALL),
        (99749, FAIRY_TAIL_ALL),
        (2043, CATS_EYE),
        (918, GINTAMA),
        (20996, GINTAMA_ALL),
        (17265, LOG_HORIZON),
    ] {
        let verdict = judge(id, title);
        assert!(
            matches!(verdict, Verdict::Target | Verdict::Spans),
            "{id}: {title}: {verdict:?}"
        );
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
    // Saying it is the OVA is not enough: the 2012 series has no word of its
    // own that the title leaves out, and a remake can have an OVA as well.
    let own = "[Group] JoJo's Bizarre Adventure OVA 01-06 [DVD]";
    assert_eq!(later(666, own, 2018), Some(14719));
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

/// Prowlarr's and Jackett's Nyaa ("Improve Sonarr compatibility") write
/// ` S01 ` after the name of a title they read no season or episode in,
/// a sequel's too. These are Prowlarr's answers for Railgun, word for
/// word: a sequel's pack is the sequel's, and the first season keeps its
/// own.
#[test]
fn a_sequels_pack_tagged_as_a_first_season_stays_the_sequels() {
    const RAILGUN: i64 = 6213;
    const RAILGUN_S: i64 = 16049;
    const RAILGUN_T: i64 = 104462;
    let vendored = vendored();
    let index = vendored.graph.index();
    let mut wrong = Vec::new();
    for (entry, titles) in [
        (
            RAILGUN,
            &[
                "[Exiled-Destiny] A Certain Scientific Railgun S01 [Dual Audio]",
                "[Nep_Blanc] A Certain Scientific Railgun S01  - Toaru Kagaku no Railgun [1080p] [x265] [10Bit] [Dual Audio] [Subbed] V2",
                "[Sav1or] Toaru Kagaku no Railgun S01 (A Certain Scientific Railgun) Complete + OVAs [1080p][AV1][OPUS][Dual Audio]",
                "[WZF]Toaru_Kagaku_no_Railgun_-_01~24 S01 [HD][X264-AAC][848x480][Sub_Esp][MP4]",
            ][..],
        ),
        (
            RAILGUN_S,
            &[
                "[MK] A Certain Scientific Railgun S S01 [BD 1080p][Hi10][Dual Audio]",
                "[Exiled-Destiny] A Certain Scientific Railgun S S01 [Dual Audio]",
                "[Nep_Blanc] A Certain Scientific Railgun S S01  - Toaru Kagaku no Railgun S [1080p] [x265] [10Bit] [Dual Audio] [Subbed]",
                "[UQW] Toaru Kagaku no Railgun S S01 [BDRip 1080p AVC-YUV420P10 FLAC]",
                "[WZF]Toaru_Kagaku_no_Railgun_S_-_01~11 S01 [HD][X264-AAC][1280X720][Sub_Esp][MP4]",
            ],
        ),
        (
            RAILGUN_T,
            &[
                "[GJM] To Aru Kagaku no Railgun T S01 (A Certain Scientific Railgun T) (inofficial batch)",
                "[UQW] Toaru Kagaku no Railgun T S01 [BDRip 1080p AVC-YUV420P10 FLAC]",
                "[Almighty] Toaru Kagaku no Railgun T v2 S01 [BD 1920x1080 x264 FLAC][Multiple Subs]",
                "[D3] A Certain Scientific Railgun T S01  - MMR V (BD RMX 1080p FLAC)",
                "[Erai-raws] Toaru Kagaku no Railgun T S01  - 01 ~ 25 [480p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
                "[EA]Toaru_Kagaku_no_Railgun_T_01-25_End_ S01 [1920x1080][Hi10p]",
                "[EA]Toaru_Kagaku_no_Railgun_T_24_ S01 [1920x1080][Hi10p][373BAEBF].mkv",
                "[Misaka-Fans] Toaru Kagaku no Railgun T Vol.8 BDRip S01 [x265 Ma10p FLAC AAC]",
                "[Airota&VCB-Studio&LoliHouse] Toaru Kagaku no Railgun T / とある科学の超電磁砲 S01 [レールガン]T 10-bit 1080p HEVC BDRip [Fin]",
            ],
        ),
    ] {
        for title in titles {
            for target in [RAILGUN, entry] {
                let franchise = index.franchise(target).expect("vendored");
                let verdict = identify::identify(&franchise, title);
                let right = if target == entry {
                    verdict == Verdict::Target
                } else {
                    matches!(&verdict, Verdict::Rival(r) if r.entry == Some(entry))
                };
                if !right {
                    wrong.push(format!("for {target}: {title}\n    {verdict:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A number between the name and an added `S01` hides neither the marks
/// before it nor, where it ends a show's own name, the show.
#[test]
fn a_number_before_a_first_season_tag_hides_no_name() {
    let vendored = vendored();
    let index = vendored.graph.index();
    let mut wrong = Vec::new();
    let mut check = |target: i64, title: &str, named: Option<i64>| {
        let verdict = identify::identify(&index.franchise(target).expect("vendored"), title);
        let right = match named {
            Some(_) => matches!(&verdict, Verdict::Rival(r) if r.entry == named),
            None => !verdict.is_veto(),
        };
        if !right {
            wrong.push(format!("for {target}: {title}\n    {verdict:?}"));
        }
    };
    // An earlier entry, the title, and the entry it names.
    for (target, title, named) in [
        (21455, "[Nii-sama] New Game!! 09 S01 [720p]", 98292),
        (21455, "[Nii-sama] New Game!! 10 S01 [720p]", 98292),
        (21455, "[Nii-sama] New Game!! 11 S01 [720p]", 98292),
        (21455, "[Nii-sama] New Game!! 12 S01 [720p]", 98292),
        (5680, "[Group] K-ON!! 12 S01 [720p]", 7791),
        (6956, "[Group] WORKING!!! 12 S01 [720p]", 20819),
        (
            6956,
            "[WZF]Working!!!_-_Capitulo_08~10 S01 [HD][X264-AAC][1280x720][Sub_Esp]",
            20819,
        ),
        (
            6956,
            "[WZF]Working!!!_-_Capitulo_11~13[HD][X264-AAC][1280x720][Sub_Esp]",
            20819,
        ),
        (6956, "[Group] WORKING!!! - Capítulo 12 S01 [720p]", 20819),
        (100977, "[Group] Cells at Work!! 12 S01 [720p]", 108631),
        (552, "[Group] Digimon Adventure 02 S01 [720p]", 1313),
        (3974, "[Group] Tetsuwan Birdy DECODE:02 S01 [720p]", 5074),
        (
            2089,
            "[Exiled-Destiny] Super Dimension Century Orguss 02 S01 [Dual Audio]",
            2090,
        ),
    ] {
        check(target, title, Some(named));
    }
    for (target, title) in [
        (21455, "[Group] New Game! 12 S01 [720p]"),
        (5680, "[Group] K-ON! 12 S01 [720p]"),
        (1313, "[Group] Digimon Adventure 02 S01 [720p]"),
        (5074, "[Group] Tetsuwan Birdy DECODE:02 S01 [720p]"),
        (
            2090,
            "[Exiled-Destiny] Super Dimension Century Orguss 02 S01 [Dual Audio]",
        ),
        (
            6956,
            "[WZF]WORKING!!_-_Capitulos_02~04 S01 [HD][X264-AAC][1280x720][Sub_Esp]",
        ),
        // Of the first series, or the first season.
        (552, "[Group] Digimon Adventure S01 [720p]"),
        (552, "[Group] Digimon Adventure 05 S01 [720p]"),
        (21507, "[Group] Mob Psycho 100 S01 [720p]"),
        (116589, "[Enhc] 86 S01  - Eighty Six [1080p] [60fps]"),
        (10611, "[Group] R-15 S01 [720p]"),
        (4690, "[Group] Cyborg 009 S01 [720p]"),
    ] {
        check(target, title, None);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A first-season tag says nothing between a series and a namesake with a
/// first season of its own, and a film the title lists beside the season
/// does not make the pack the film's.
#[test]
fn a_first_season_tag_picks_no_namesake_and_no_listed_film() {
    let vendored = vendored();
    let index = vendored.graph.index();
    let mut wrong = Vec::new();
    let mut check = |target: i64, title: &str, right: fn(&Verdict) -> bool| {
        let verdict = identify::identify(&index.franchise(target).expect("vendored"), title);
        if !right(&verdict) {
            wrong.push(format!("for {target}: {title}\n    {verdict:?}"));
        }
    };
    let tie = |v: &Verdict| matches!(v, Verdict::Ambiguous { .. });
    let own = |v: &Verdict| *v == Verdict::Target;
    // The 1996 series and the 2023 one, whose release this is.
    let kenshin = "Rurouni Kenshin S01 1080p CR WEB-DL AAC2.0 H 264-VARYG (Rurouni Kenshin: Meiji Kenkaku Romantan, Dual-Audio, Multi-Subs)";
    // The 1992 OVA and the 2015 series, "Ushio to Tora (TV)" to AniList.
    let ushio = "[HorribleRips] Ushio to Tora S1 [1080p]";
    for (title, entries) in [(kenshin, [45, 142877]), (ushio, [842, 21038])] {
        for entry in entries {
            check(entry, title, tie);
        }
    }
    // A second cour is in its series' season: the name decides.
    let cour = "[Group] Vanitas no Carte S01 [BD 1080p]";
    check(131646, cour, own);
    check(135136, cour, Verdict::is_veto);
    // So does a sequel AniList dates, with no season 1 of its own.
    let stars = "[Gecko] Hetalia World Stars - S01 + ExtraS S00E01-S00E03/13-15 (ヘタリア World★Stars; Hetalia World★Stars) [CTHP.WEB-DL 1080P AVC, AAC, D-SUB][BATCH]";
    check(125351, stars, own);
    check(216645, stars, Verdict::is_veto);
    for title in [
        "[Anime Chap] Cowboy Bebop (Complete Anime Collection) - Season 1, Specials & Movie [BD 1080p] [Dual Audio] - {Batch}",
        "Cowboy Bebop S01 1080p Hi10p BluRay FLAC5.1 x264 [CTR] (English Dubbed Dual Audio) (Includes the Movie - Knockin' on Heaven's Door)",
    ] {
        check(1, title, own);
    }
    // A part: the second cour's, and not the first's for having its name.
    let part = "[LostYears] The Case Study of Vanitas - Season 01 Part 02 (S01 P2) (WEB 1080p x264 AAC E-AC3) [Dual-Audio] (Vanitas no Karte \\ Carte)";
    check(131646, part, Verdict::is_veto);
    // A volume number leaves the two alike.
    let volume = "Spy x Family Vol 5 (BDRip 1280x720 H264 AAC)";
    check(140960, volume, tie);
    // The later one of the two leaves it.
    check(142838, volume, Verdict::is_veto);
    let volume = "[SallySubs] Bungou Stray Dogs - Vol.01 [BD 1080p FLAC]";
    check(21311, volume, |v| !v.is_veto());
    check(21679, volume, Verdict::is_veto);
    // Both parts. The one it numbers has it.
    check(
        108465,
        "BD Mushoku Tensei: Isekai Ittara Honki Dasu / Mushoku Tensei: Jobless Reincarnation Season 1 + Season 1 part 2 + Special 1080p OPUS / ACC",
        Verdict::is_veto,
    );
    // The year says which of two, though both ran in it.
    let dated = "[ZG] Doraemon S01 (2005) 041 (720p)";
    check(8687, dated, own);
    check(2471, dated, Verdict::is_veto);
    let older = "[izzybell] Urusei Yatsura S01 (1981) COMPLETE (001-195 + SP1 + OVAs) [1080p] [BDrip] [x265] [FLAC]";
    check(143277, older, Verdict::is_veto);
    // Two entries of one name, "Gintama. (2017)".
    let shared = "[ReinForce] Gintama. 2017 Vol 3 (BDRip 1920x1080 x264 FLAC)";
    check(97889, shared, |v| !v.is_veto());
    // A volume range before the tag: the 2017 season's, not the first's.
    let volumes = "[ReinForce] Gintama. 2017 Vol 1~2 S01 (BDRip 1920x1080 x264 FLAC)";
    check(918, volumes, Verdict::is_veto);
    // Listed by its subtitle, the film is named as well as the series.
    let listed = "[Breeze] No Game No Life S1+Specials+Zero Movie [1080p BD AV1][Dual Audio]";
    check(19815, listed, |v| !v.is_veto());
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The number of a film or special in the name is read past that tag as it
/// is without it: Evangelion's `1.0` is the first Rebuild film and not the
/// 1995 series, and `Burn the Witch 0.8` the special and not the show.
#[test]
fn a_part_number_before_a_first_season_tag_names_the_part() {
    let vendored = vendored();
    let index = vendored.graph.index();
    let mut wrong = Vec::new();
    for (title, show, part) in [
        (
            "[Beatrice-Raws] Evangelion 1.0 S01 (1.11) You Are (Not) Alone [BDRip 3840x2160 HEVC TrueHD]",
            30,
            2759,
        ),
        (
            "[Beatrice-Raws] Evangelion 2.0 S01 (2.22) You Can (Not) Advance [BDRip 3840x2160 HEVC TrueHD]",
            30,
            3784,
        ),
        (
            "[Erai-raws] Burn the Witch 0.8 S01  - Special [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            116673,
            169362,
        ),
    ] {
        for (target, vetoed) in [(show, true), (part, false)] {
            let franchise = index.franchise(target).expect("vendored");
            let verdict = identify::identify(&franchise, title);
            if verdict.is_veto() != vetoed {
                wrong.push(format!("for {target}: {title}\n    {verdict:?}"));
            }
        }
    }
    // A number of the show's own name leaves it the show's.
    let magnitude = index.franchise(6211).expect("vendored");
    let title = "[Exiled-Destiny] Tokyo Magnitude 8.0 S01 [Dual Audio]";
    assert_eq!(identify::identify(&magnitude, title), Verdict::Target);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The title as Prowlarr's Nyaa rewrites one it reads no season in, or
/// `None` for one it leaves alone.
fn tagged_as_a_first_season(title: &str) -> Option<String> {
    use regex_lite::Regex;
    use std::sync::LazyLock;
    static LEFT_ALONE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)S\d|\b(Seasons?|EP?|Episodes?) ?\d|\d(st|nd|rd|th)[ _]Season|- ?\d+([-v]\d+)? [\[(]|(^|[^a-z0-9])(Movies?|OVA|OAV)([^a-z0-9]|$)",
        )
        .expect("regex")
    });
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\[.+?\].+?)\s*((?:\[|\(| - ).+)$").expect("regex"));
    if LEFT_ALONE.is_match(title) {
        return None;
    }
    let parts = NAME.captures(title)?;
    Some(format!("{} S01 {}", &parts[1], &parts[2]))
}

/// The corpus with that tag written in: a title the plain name keeps from
/// another entry is still kept from it. The ceiling is the titles whose
/// name is the franchise's alone once tagged (`Golgo 13 S01  - The
/// Professional`, the film) or a namesake's as well (`You're Under Arrest
/// S01`, the OVA and the series), and two of `Lupin III S01  - Part IV`,
/// whose part is a season to no parser rule.
fn a_first_season_tag_hands_the_corpus_to_no_other_entry(corpus: &[(Judged, Option<Judged>)]) {
    const HANDED_OVER_MAX: usize = 8;
    // Tagged, `Doraemon S01 (2005) 041` is this one's by its year. Plain, it
    // is read as the 1979 series', "Doraemon" in English.
    const DORAEMON_2005: i64 = 8687;
    let pairs = || corpus.iter().filter_map(|(p, t)| Some((p, t.as_ref()?)));
    let mut handed_over = Vec::new();
    for (plain, tagged) in pairs() {
        for (id, _) in plain.relatives.iter().filter(|(_, v)| v.is_veto()) {
            if let Some((_, v)) = tagged.relatives.iter().find(|(i, _)| i == id)
                && !v.is_veto()
                && *id != DORAEMON_2005
            {
                handed_over.push(format!("{id}: {}  {}", short(v), tagged.title));
            }
        }
    }
    eprintln!(
        "{} titles tagged, {} handed over",
        pairs().count(),
        handed_over.len()
    );
    assert!(
        handed_over.len() <= HANDED_OVER_MAX,
        "{} handed over, ceiling {HANDED_OVER_MAX}\n{}",
        handed_over.len(),
        handed_over.join("\n")
    );
}

/// A folder inside a series' folder that goes by one of the series' own
/// titles holds the series' files, whatever other entry the title would be
/// taken for as a release's: `Hunter x Hunter (2011)`, `Steins;Gate 0`,
/// `Ranma 1/2 (2024)`, `PSYCHO-PASS 3: First Inspector`.
#[test]
fn a_series_own_title_as_a_folder_is_never_another_entry_s() {
    let vendored = vendored();
    let labeled: BTreeSet<i64> = vendored.labels.values().flatten().copied().collect();
    let titles: Vec<(i64, String)> = vendored
        .graph
        .nodes
        .iter()
        .filter(|n| labeled.contains(&n.id) && matches!(n.format.as_str(), "TV" | "ONA"))
        .flat_map(|n| [&n.title_romaji, &n.title_english].map(|t| (n.id, t.replace('/', "_"))))
        .filter(|(_, title)| !title.is_empty())
        .collect();
    assert!(titles.len() >= 4_900, "{} titles", titles.len());
    let wrong: Vec<String> = in_parallel(
        &vendored.graph,
        titles,
        |index, _: &mut (), (id, title): (i64, String)| {
            let franchise = index.franchise(id)?;
            (identify::folder_is_another_entrys(&franchise, &title) == Some(true))
                .then(|| format!("{id}: {title}"))
        },
    )
    .into_iter()
    .flatten()
    .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Folders of real packs, asked about in the folder of the series they
/// hold and in a relative's.
#[test]
fn a_folder_in_a_series_folder_is_told_by_the_name_it_goes_by() {
    const K_ON: i64 = 5680;
    const K_ON_2: i64 = 7791;
    const STEINS_GATE: i64 = 9253;
    const STEINS_GATE_0: i64 = 21127;
    const CHIHAYAFURU: i64 = 10800;
    const CHIHAYAFURU_2: i64 = 14397;
    const NARUTO: i64 = 20;
    const CYBORG_1968: i64 = 8394;
    const CYBORG_1979: i64 = 4690;
    const RANMA_1989: i64 = 210;
    const RANMA_2024: i64 = 178533;
    let vendored = vendored();
    let index = vendored.graph.index();
    let mut wrong = Vec::new();
    for (series, folder, want) in [
        (K_ON, "K-On!!", Some(true)),
        (K_ON, "K-On!", Some(false)),
        (K_ON, "K-On", Some(false)),
        (K_ON_2, "K-On!!", Some(false)),
        (K_ON, "BD", None),
        // The number is the name's own.
        (STEINS_GATE, "Steins;Gate 0", Some(true)),
        (STEINS_GATE_0, "Steins;Gate 0", Some(false)),
        (
            STEINS_GATE_0,
            "[Trix] Steins;Gate (Complete Series)",
            Some(false),
        ),
        (
            CHIHAYAFURU,
            "[DB] Chihayafuru 2+OVA [Dual Audio 10bit BD1080p][HEVC-x265]",
            Some(true),
        ),
        (
            CHIHAYAFURU_2,
            "[DB] Chihayafuru 2+OVA [Dual Audio 10bit BD1080p][HEVC-x265]",
            Some(false),
        ),
        // A box's number is not: the third film is a `Naruto 3` too.
        (
            NARUTO,
            "[uP] Naruto - Set.3 (BDRip 1080p x264 AC3 Multi)",
            Some(false),
        ),
        (
            NARUTO,
            "Naruto - Box 05 Remaster (BDRip 1080p x264 AC3 Multi) - Ryūjin 竜神",
            Some(false),
        ),
        // One name, and a year that tells the shows apart.
        (CYBORG_1968, "Cyborg 009 (1979) TV 01-35 [ARR]", Some(true)),
        (CYBORG_1979, "Cyborg 009 (1979) TV 01-35 [ARR]", Some(false)),
        (CYBORG_1968, "Cyborg 009", Some(false)),
        (RANMA_1989, "Ranma 1_2 (2024)", Some(true)),
        (RANMA_2024, "Ranma 1_2 (2024)", Some(false)),
        (RANMA_1989, "Ranma 1_2", Some(false)),
    ] {
        let franchise = index.franchise(series).unwrap();
        let read = identify::folder_is_another_entrys(&franchise, folder);
        if read != want {
            wrong.push(format!("{series}: {folder}: {read:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// AniList links the tellings of Gegege no Kitarou to the 1968 one only, so
/// the 2018 one is an alternative of an alternative of the ones between. The
/// pack is a real one of 2020 (Nyaa) and writes no year.
#[test]
fn a_telling_linked_only_through_the_first_is_told_by_the_year_of_the_post() {
    let graph = vendored().graph;
    let index = graph.index();
    let pack = "[AT] Gegege no Kitarou 01 ~ 97 [720p] (Legendado)";
    let later = |id: i64, title: &str, posted: Option<i32>| {
        let franchise = index.franchise(id).expect("an entry of the graph");
        let parsed = release_title::parse(title);
        identify::later_namesake(&franchise, &parsed, posted).map(|tie| tie.entry)
    };
    // The 1985, 1996 and 2007 series, each with 97 episodes or more, and the
    // next one of the name, which the pack could be as well.
    for (id, next, before) in [(7307, 7619, 1995), (7619, 2165, 2006), (2165, 100978, 2017)] {
        assert_eq!(later(id, pack, Some(2020)), Some(next), "{id}");
        assert_eq!(later(id, pack, None), Some(next), "{id}");
        assert_eq!(later(id, pack, Some(before)), None, "{id}");
        let dated = pack.replace("Kitarou", "Kitarou (2018)");
        let franchise = index.franchise(id).unwrap();
        let verdict = identify::identify(&franchise, &dated);
        assert!(
            matches!(&verdict, Verdict::Rival(r) if r.entry == Some(100978)),
            "{id}: {verdict:?}"
        );
    }
    assert_eq!(later(100978, pack, None), None);
}

/// A pack whose range no single entry holds is refused for an entry it
/// does not run through, though their numbers overlap. (Titles from Nyaa.)
#[test]
fn a_pack_is_refused_for_an_entry_it_has_no_episode_of() {
    let graph = vendored().graph;
    let index = graph.index();
    // (title, the entry it starts with, the entries it runs through, others)
    for (title, start, inside, outside) in [
        (
            "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders (1-48) [720p] (Unofficial Batch)",
            20474,
            &[20474, 20799][..],
            // The 1993 and 2000 OVAs, and the 2012 series.
            &[666, 665, 14719][..],
        ),
        (
            "[Sergio00166] JoJo's Bizarre Adventure 001-190 (BD 1080p AV1 OPUS) [Dual Audio] [Multi Subs]",
            14719,
            &[14719, 20474, 20799][..],
            &[666, 665][..],
        ),
        (
            "Shingeki no Kyojin (The Final Season) 60-87 (1920x1080 HEVC2 AAC) (Batch)",
            110277,
            &[110277, 131681][..],
            &[16498][..],
        ),
        (
            "[SubsPlease] Enen no Shouboutai S3 (01-25) (1080p) [Batch]",
            149118,
            &[149118, 179062][..],
            &[105310][..],
        ),
        (
            "[UTW]_Fate_stay_night_Unlimited_Blade_Works_-_00-12_[BD][h264-1080p][FLAC]",
            19603,
            // Alone: the episode 0 is in no entry's count.
            &[19603][..],
            // The 2006 series and the film of the same name.
            &[356, 6922][..],
        ),
        (
            "[iiPython] Black Lagoon 01-29 + Specials [1080p BD Dual-Audio Multi-Sub OPUS AV1 v2]",
            889,
            &[889, 1519][..],
            &[][..],
        ),
        (
            "[SubsPlease] 86 - Eighty Six (01-23) (1080p) [Batch]",
            116589,
            &[116589, 131586][..],
            &[][..],
        ),
    ] {
        for &id in inside {
            let franchise = index.franchise(id).expect("an entry of the graph");
            let verdict = identify::identify(&franchise, title);
            let holds = if inside.len() == 1 {
                Verdict::Target
            } else {
                Verdict::Spans
            };
            assert_eq!(verdict, holds, "{id}: {title}");
        }
        for &id in outside {
            let franchise = index.franchise(id).expect("an entry of the graph");
            match identify::identify(&franchise, title) {
                Verdict::Rival(r) => assert_eq!(r.entry, Some(start), "{id}: {title}"),
                other => panic!("{id}: {title}: {other:?}"),
            }
        }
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
