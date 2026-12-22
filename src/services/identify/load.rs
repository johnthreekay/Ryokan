//! A target's franchise, read out of the metadata caches.
//!
//! The 12-hour metadata sweep walks every library series' relation graph
//! into `provider_relations_cache` (edges, both directions for the main
//! kinds) and `provider_metadata_cache` (full details with synonyms).
//! [`load_franchise`] walks those level by level from the target, one
//! query per level: chain edges (`PREQUEL` / `SEQUEL` / `PARENT`) up to
//! [`MAX_CHAIN`] entries, one hop through side stories, spin-offs,
//! alternatives and summaries, each side entry's own prequels and
//! sequels, and an alternative's alternatives of the target's name. A
//! library series of that name AniList links by no edge (the 2023 Pocket
//! Monsters to the 1997 one) comes in as an entry beside them. TVDB
//! placements come from anibridge's loaded mappings, curated offsets from
//! anime-relations. No network: an entry the caches don't hold is simply
//! not in the franchise, which can only cost a veto.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use sqlx::{Row, SqlitePool};
use tokio::sync::OnceCell;

use crate::models::local_metadata::{self, same_relation_entry};
use crate::services::anilist::{AnimeDetail, RelatedEntry, leave_out_episode_zero};
use crate::services::{anibridge, anime_relations};

use super::graph::{
    Franchise, FranchiseGraph, GraphEdge, GraphNode, NameFields, OffsetRow, Relation, TvdbRow,
    node_names,
};
use super::names::undated_title;
use super::specials::SeasonZero;

/// Entries on the main chain the walk takes at most.
pub const MAX_CHAIN: usize = 40;
/// Entries whose prequels and sequels the walk reads at most once the main
/// chain is done: the side entries and what follows from them.
const MAX_SIDE_WALK: usize = 60;

/// Loaded franchises by root and inputs, with the cache fingerprint they
/// were built from. Holds only the newest fingerprint's entries (no other
/// can be returned) and is cleared when it grows past `CACHE_CAP`.
type LoadCache = HashMap<CacheKey, (Fingerprint, Arc<Franchise>)>;
static CACHE: LazyLock<Mutex<LoadCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));
const CACHE_CAP: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    root: i64,
    offset: i32,
    alternates: Vec<String>,
    /// The detail the caller holds may be newer than the cached rows.
    detail: (String, String, usize, Option<i32>),
}

/// Row counts and newest stamps of the two cache tables, the count and
/// newest id of the library's series (a cache write and a series added or
/// removed each move one of them), and whether the mappings are in: a
/// franchise built before they are has no TVDB seasons.
type Fingerprint = (i64, String, i64, String, i64, i64, bool);

async fn fingerprint(db: &SqlitePool) -> Option<Fingerprint> {
    let row = sqlx::query(
        "SELECT \
           (SELECT COUNT(*) FROM provider_relations_cache) AS rel_count, \
           (SELECT COALESCE(MAX(cached_at), '') FROM provider_relations_cache) AS rel_at, \
           (SELECT COUNT(*) FROM provider_metadata_cache) AS meta_count, \
           (SELECT COALESCE(MAX(cached_at), '') FROM provider_metadata_cache) AS meta_at, \
           (SELECT COUNT(*) FROM series) AS series_count, \
           (SELECT COALESCE(MAX(id), 0) FROM series) AS series_newest",
    )
    .fetch_one(db)
    .await
    .ok()?;
    Some((
        row.get("rel_count"),
        row.get("rel_at"),
        row.get("meta_count"),
        row.get("meta_at"),
        row.get("series_count"),
        row.get("series_newest"),
        anibridge::tvdb_placements_if_loaded(0).await.is_some(),
    ))
}

/// The library's series by their titles, years aside ([`undated_names`]).
/// Read once for a batch of franchises, and not at all when each is cached.
#[derive(Default)]
struct Library(OnceCell<HashMap<String, Vec<GraphNode>>>);

impl Library {
    /// The library series that carry one of `detail`'s titles, itself aside
    /// (its MAL-fallback row too, when the library holds it twice).
    /// AniList need not link two shows of one name, and a release of the
    /// bare name is either's when both are in the library.
    async fn namesakes(&self, db: &SqlitePool, detail: &AnimeDetail) -> Vec<GraphNode> {
        let by_name = self.0.get_or_init(|| library_by_name(db)).await;
        let mut found: BTreeMap<i64, GraphNode> = BTreeMap::new();
        for name in undated_names(&node_from_detail(detail)) {
            for node in by_name.get(&name).into_iter().flatten() {
                found.entry(node.id).or_insert_with(|| node.clone());
            }
        }
        let own = (detail.id, detail.id_mal);
        found.retain(|_, node| !same_relation_entry((node.id, node.mal_id), own));
        found.into_values().collect()
    }
}

async fn library_by_name(db: &SqlitePool) -> HashMap<String, Vec<GraphNode>> {
    let mut by_name: HashMap<String, Vec<GraphNode>> = HashMap::new();
    let rows = sqlx::query(
        "SELECT anilist_id, mal_id, title_romaji, title_english, title_native, format, \
         episodes, season_year, end_year FROM series",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    for row in rows {
        let node = GraphNode {
            id: row.get("anilist_id"),
            mal_id: row.get("mal_id"),
            title_romaji: row.get("title_romaji"),
            title_english: row.get("title_english"),
            title_native: row.get("title_native"),
            format: row.get("format"),
            episodes: row.get("episodes"),
            season_year: row.get("season_year"),
            end_year: row.get("end_year"),
            ..GraphNode::default()
        };
        for name in undated_names(&node) {
            by_name.entry(name).or_default().push(node.clone());
        }
    }
    by_name
}

/// The franchise around `detail`, with the library row's absolute
/// `offset` (`series.cumulative_prior_episodes`, 0 when unknown) and its
/// alternate titles. Cached per process until the caches change.
pub async fn load_franchise(
    db: &SqlitePool,
    detail: &AnimeDetail,
    offset: i32,
    alternates: &[String],
) -> Arc<Franchise> {
    let print = fingerprint(db).await;
    let library = Library::default();
    load_with_print(db, detail, offset, alternates, &library, print.as_ref()).await
}

/// [`load_franchise`] for every library row the metadata cache holds a
/// detail for, keyed by series id: one query for the details and one
/// fingerprint for the lot. Rows with no cached detail are absent.
pub async fn load_franchises_for_series(
    db: &SqlitePool,
    rows: &[crate::models::series::Series],
) -> HashMap<i64, Arc<Franchise>> {
    if rows.is_empty() {
        return HashMap::new();
    }
    let details = cached_series_details(db).await;
    load_franchises_for_details(db, rows, &details).await
}

/// Every library row's cached detail (`series_metadata_cache`) by series
/// id, in one query. A read error or an unparseable blob reads as no detail.
pub async fn cached_series_details(db: &SqlitePool) -> HashMap<i64, AnimeDetail> {
    sqlx::query("SELECT series_id, detail_json FROM series_metadata_cache")
        .fetch_all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let detail =
                serde_json::from_str::<AnimeDetail>(&row.get::<String, _>("detail_json")).ok()?;
            Some((row.get::<i64, _>("series_id"), detail))
        })
        .collect()
}

/// [`load_franchises_for_series`] over details the caller already read
/// ([`cached_series_details`]).
pub async fn load_franchises_for_details(
    db: &SqlitePool,
    rows: &[crate::models::series::Series],
    details: &HashMap<i64, AnimeDetail>,
) -> HashMap<i64, Arc<Franchise>> {
    let mut out = HashMap::new();
    if rows.is_empty() {
        return out;
    }
    let print = fingerprint(db).await;
    let library = Library::default();
    for row in rows {
        let Some(detail) = details.get(&row.id) else {
            continue;
        };
        let franchise = load_with_print(
            db,
            detail,
            row.cumulative_prior_episodes,
            &row.alternate_title_list(),
            &library,
            print.as_ref(),
        )
        .await;
        out.insert(row.id, franchise);
    }
    out
}

async fn load_with_print(
    db: &SqlitePool,
    detail: &AnimeDetail,
    offset: i32,
    alternates: &[String],
    library: &Library,
    print: Option<&Fingerprint>,
) -> Arc<Franchise> {
    let key = CacheKey {
        root: detail.id,
        offset,
        alternates: alternates.to_vec(),
        detail: (
            detail.title_romaji.clone(),
            detail.title_english.clone(),
            detail.synonyms.len(),
            detail.episodes,
        ),
    };
    if let Some(print) = print
        && let Some(franchise) = cached(&CACHE.lock().unwrap(), &key, print)
    {
        return franchise;
    }
    let namesakes = library.namesakes(db, detail).await;
    let mut graph = load_graph(db, detail, offset, namesakes).await;
    // No edge cached (a series added before its first metadata sweep): the
    // detail's own relations are better than none.
    if graph.edges.is_empty() {
        let loaded = std::mem::replace(&mut graph, own_graph(detail));
        for node in loaded.nodes {
            let id = (node.id, node.mal_id);
            let known = |n: &GraphNode| same_relation_entry((n.id, n.mal_id), id);
            if !graph.nodes.iter().any(known) {
                graph.nodes.push(node);
            }
        }
    }
    let mut franchise = graph
        .build(detail.id, alternates)
        .unwrap_or_else(|| Franchise::from_detail(detail, alternates));
    franchise.season_zero = SeasonZero::of(&franchise).await;
    let franchise = Arc::new(franchise);
    if let Some(print) = print {
        store(&mut CACHE.lock().unwrap(), key, print, franchise.clone());
    }
    franchise
}

/// [`load_franchise`] with every entry the detail's own relations list. The
/// caches can lack one, such as a sequel found through a neighbor's relations.
pub async fn load_listed_franchise(
    db: &SqlitePool,
    detail: &AnimeDetail,
    offset: i32,
    alternates: &[String],
) -> Arc<Franchise> {
    let franchise = load_franchise(db, detail, offset, alternates).await;
    let missing: Vec<&RelatedEntry> = listed_entries(detail)
        .filter(|rel| {
            !franchise
                .entries()
                .iter()
                .any(|e| same_relation_entry((e.id, e.mal_id), (rel.id, rel.id_mal)))
        })
        .collect();
    if missing.is_empty() {
        return franchise;
    }
    let namesakes = Library::default().namesakes(db, detail).await;
    let listed = load_graph_with(db, detail, offset, namesakes, &missing)
        .await
        .build(detail.id, alternates);
    match listed {
        Some(mut listed) => {
            listed.season_zero = SeasonZero::of(&listed).await;
            Arc::new(listed)
        }
        None => franchise,
    }
}

/// The franchise cached for `key`, when it was built from `print`.
fn cached(cache: &LoadCache, key: &CacheKey, print: &Fingerprint) -> Option<Arc<Franchise>> {
    cache
        .get(key)
        .filter(|(cached_print, _)| cached_print == print)
        .map(|(_, franchise)| franchise.clone())
}

/// Cache a franchise built from `print`, first dropping the entries built
/// from any other fingerprint: [`cached`] can never return them again.
fn store(cache: &mut LoadCache, key: CacheKey, print: &Fingerprint, franchise: Arc<Franchise>) {
    cache.retain(|_, (p, _)| p == print);
    if cache.len() >= CACHE_CAP {
        cache.clear();
    }
    cache.insert(key, (print.clone(), franchise));
}

/// The franchise's entries, other than its target, that are library
/// series: by AniList id, or for a MAL-fallback row (`anilist_id =
/// -mal_id`) by the entry's MAL id. A tie with one of these is the
/// ambiguity Sonarr rejects (two library series fitting one release).
/// Not one that has nothing out yet: no release is its.
pub async fn tracked_entries(db: &SqlitePool, franchise: &Franchise) -> HashSet<i64> {
    let rows: HashMap<i64, (i64, String)> =
        sqlx::query_as::<_, (i64, i64, String)>("SELECT anilist_id, id, status FROM series")
            .fetch_all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(entry, id, status)| (entry, (id, status)))
            .collect();
    let target = franchise.target().id;
    let mut tracked = HashSet::new();
    for entry in franchise.entries().iter().filter(|e| e.id != target) {
        let row = rows.get(&entry.id).or_else(|| rows.get(&-entry.mal_id?));
        if let Some((id, status)) = row
            && local_metadata::out_before_start(db, *id, status).await != Some(0)
        {
            tracked.insert(entry.id);
        }
    }
    tracked
}

/// The walk [`load_graph`] makes, fed one level of relation edges at a
/// time. First the main chain (prequels and sequels either way, parents
/// upward) up to [`MAX_CHAIN`] entries, with one hop from it through side
/// edges. Then each side entry's own prequels and sequels: a remake's
/// second season (`Rurouni Kenshin: Meiji Kenkaku Romantan - Kyoto
/// Douran`) says the original's name as the remake does, and missing here
/// its releases would tie between the two. A side entry's side edges are
/// not walked, but for the alternatives of an alternative that carry the
/// target's name: AniList links the tellings of `Gegege no Kitarou` to the
/// 1968 one only, so the 1985 one reaches the 2018 one through it.
/// [`FranchiseGraph::around`] runs the same walk over a graph in memory.
pub(super) struct Walk {
    nodes: BTreeMap<i64, GraphNode>,
    edges: Vec<GraphEdge>,
    chain: HashSet<i64>,
    /// The target's titles, years aside ([`undated_names`]).
    names: HashSet<String>,
    /// Entries off the chain, in the order found.
    side: Vec<i64>,
    /// The ones of `side` that are alternatives of a chain entry.
    alternatives: HashSet<i64>,
    /// How many of `side` have been handed out by [`Walk::level`].
    side_walked: usize,
    walked: HashSet<i64>,
    level: Vec<i64>,
}

impl Walk {
    pub(super) fn new(root: GraphNode) -> Self {
        let id = root.id;
        Walk {
            names: undated_names(&root),
            nodes: BTreeMap::from([(id, root)]),
            edges: Vec::new(),
            chain: HashSet::from([id]),
            side: Vec::new(),
            alternatives: HashSet::new(),
            side_walked: 0,
            walked: HashSet::new(),
            level: vec![id],
        }
    }

    /// The entries whose edges the next [`Walk::step`] wants; empty when
    /// the walk is done.
    pub(super) fn level(&mut self) -> &[i64] {
        let walked = &mut self.walked;
        self.level.retain(|id| walked.insert(*id));
        if self.level.is_empty() {
            // The chain is known: what is left of `side` is off it.
            let end = self.side.len().min(MAX_SIDE_WALK);
            self.level = self.side[self.side_walked.min(end)..end]
                .iter()
                .copied()
                .filter(|id| !self.chain.contains(id) && walked.insert(*id))
                .collect();
            self.side_walked = end;
        }
        &self.level
    }

    /// One level's edges (every edge touching an entry of [`Walk::level`]),
    /// each with the node on its `to` side when the source knows it.
    pub(super) fn step<'a>(
        &mut self,
        edges: impl IntoIterator<Item = (&'a GraphEdge, Option<GraphNode>)>,
    ) {
        let level = std::mem::take(&mut self.level);
        let mut next: Vec<i64> = Vec::new();
        for (edge, to_node) in edges {
            let relation = Relation::parse(&edge.relation);
            if !(relation.is_chain() || relation.is_side()) {
                continue;
            }
            // The neighbor on the far side of this edge from the level.
            let (near, far) = if level.contains(&edge.from) {
                (edge.from, edge.to)
            } else {
                (edge.to, edge.from)
            };
            let on_chain = self.chain.contains(&near);
            let namesake = || {
                relation == Relation::Alternative
                    && self.alternatives.contains(&near)
                    && to_node
                        .as_ref()
                        .filter(|_| far == edge.to)
                        .is_some_and(|node| !undated_names(node).is_disjoint(&self.names))
            };
            if !on_chain && !matches!(relation, Relation::Prequel | Relation::Sequel) && !namesake()
            {
                continue;
            }
            self.edges.push(edge.clone());
            let node = match to_node {
                Some(node) if far == edge.to => node,
                _ => GraphNode {
                    id: far,
                    ..GraphNode::default()
                },
            };
            self.nodes.entry(far).or_insert(node);
            // `far`'s parent is `near`: a child, a side entry.
            let child = relation == Relation::Parent && far == edge.from;
            if on_chain && relation.is_chain() && !child {
                if self.chain.len() < MAX_CHAIN && self.chain.insert(far) {
                    next.push(far);
                }
            } else if !self.chain.contains(&far) && !self.side.contains(&far) {
                self.side.push(far);
                if on_chain && relation == Relation::Alternative {
                    self.alternatives.insert(far);
                }
            }
        }
        self.level = next;
    }

    pub(super) fn finish(self) -> (BTreeMap<i64, GraphNode>, Vec<GraphEdge>) {
        (self.nodes, self.edges)
    }
}

/// The entry's titles as [`undated_title`] compares them.
fn undated_names(node: &GraphNode) -> HashSet<String> {
    [&node.title_romaji, &node.title_english, &node.title_native]
        .into_iter()
        .map(|title| undated_title(title))
        .filter(|name| !name.is_empty())
        .collect()
}

impl FranchiseGraph {
    /// The part of this graph [`load_graph`] would walk from `root` had the
    /// caches held exactly this graph, for cutting one franchise out of many
    /// (the corpus tests). `None` when `root` is not a node. For many roots,
    /// [`FranchiseGraph::index`] once, then [`GraphIndex::around`].
    pub fn around(&self, root: i64) -> Option<FranchiseGraph> {
        self.index().around(root)
    }

    pub fn index(&self) -> GraphIndex<'_> {
        let mut touching: HashMap<i64, Vec<usize>> = HashMap::new();
        for (i, edge) in self.edges.iter().enumerate() {
            touching.entry(edge.from).or_default().push(i);
            if edge.to != edge.from {
                touching.entry(edge.to).or_default().push(i);
            }
        }
        GraphIndex {
            graph: self,
            by_id: self.nodes.iter().map(|n| (n.id, n)).collect(),
            touching,
            names: Mutex::new(HashMap::new()),
        }
    }
}

/// A [`FranchiseGraph`] indexed by entry, for cutting many franchises out
/// of one graph.
pub struct GraphIndex<'a> {
    graph: &'a FranchiseGraph,
    by_id: HashMap<i64, &'a GraphNode>,
    touching: HashMap<i64, Vec<usize>>,
    /// Each entry's names, read once for every franchise built here.
    names: Mutex<HashMap<i64, NameFields>>,
}

impl GraphIndex<'_> {
    /// `around(root)`, built with `root` as the target. The same as
    /// `around(root)?.build(root, &[])`, with each entry's names read
    /// once however many franchises it is in.
    pub fn franchise(&self, root: i64) -> Option<Franchise> {
        let graph = self.around(root)?;
        let mut names = self.names.lock().unwrap();
        graph.build_with_names(root, &[], &mut |node| {
            names
                .entry(node.id)
                .or_insert_with(|| node_names(node, &[]))
                .clone()
        })
    }

    /// [`FranchiseGraph::around`].
    pub fn around(&self, root: i64) -> Option<FranchiseGraph> {
        let mut walk = Walk::new((*self.by_id.get(&root)?).clone());
        loop {
            let level = walk.level();
            if level.is_empty() {
                break;
            }
            let mut found: Vec<usize> = level
                .iter()
                .filter_map(|id| self.touching.get(id))
                .flatten()
                .copied()
                .collect();
            found.sort_unstable();
            found.dedup();
            let edges: Vec<(&GraphEdge, Option<GraphNode>)> = found
                .into_iter()
                .map(|i| {
                    let edge = &self.graph.edges[i];
                    (edge, self.by_id.get(&edge.to).map(|n| (*n).clone()))
                })
                .collect();
            walk.step(edges);
        }
        let (mut nodes, mut edges) = walk.finish();
        for node in nodes.values_mut() {
            if let Some(full) = self.by_id.get(&node.id) {
                *node = (*full).clone();
            }
        }
        edges.retain(|e| nodes.contains_key(&e.from) && nodes.contains_key(&e.to));
        edges.sort_by(|a, b| (a.from, a.to, &a.relation).cmp(&(b.from, b.to, &b.relation)));
        edges.dedup();
        Some(FranchiseGraph {
            tvdb: self
                .graph
                .tvdb
                .iter()
                .filter(|r| nodes.contains_key(&r.id))
                .cloned()
                .collect(),
            offsets: self
                .graph
                .offsets
                .iter()
                .filter(|r| nodes.contains_key(&r.id))
                .cloned()
                .collect(),
            nodes: nodes.into_values().collect(),
            edges,
        })
    }
}

/// The graph [`load_franchise`] builds from. `namesakes` are entries that
/// belong in it whether the walk reaches them or not.
pub async fn load_graph(
    db: &SqlitePool,
    detail: &AnimeDetail,
    offset: i32,
    namesakes: Vec<GraphNode>,
) -> FranchiseGraph {
    load_graph_with(db, detail, offset, namesakes, &[]).await
}

/// [`load_graph`] with these relations of the detail beside the cached ones.
async fn load_graph_with(
    db: &SqlitePool,
    detail: &AnimeDetail,
    offset: i32,
    namesakes: Vec<GraphNode>,
    relations: &[&RelatedEntry],
) -> FranchiseGraph {
    let mut walk = Walk::new(node_from_detail(detail));
    loop {
        let level = walk.level().to_vec();
        if level.is_empty() {
            break;
        }
        let rows = relation_rows(db, &level).await;
        let edges: Vec<(GraphEdge, GraphNode)> = rows
            .iter()
            .map(|row| {
                (
                    GraphEdge {
                        from: row.from,
                        to: row.to,
                        relation: row.relation.clone(),
                    },
                    node_from_row(row),
                )
            })
            .collect();
        walk.step(edges.iter().map(|(edge, node)| (edge, Some(node.clone()))));
    }
    let (mut nodes, mut edges) = walk.finish();
    for node in namesakes {
        nodes.entry(node.id).or_insert(node);
    }
    for rel in relations {
        nodes
            .entry(rel.id)
            .or_insert_with(|| node_from_related(rel));
        edges.push(edge_to(detail, rel));
    }

    // Full details (synonyms, end year) where the sweep cached them.
    let ids: Vec<i64> = nodes
        .keys()
        .copied()
        .filter(|id| *id != detail.id)
        .collect();
    for cached in metadata_rows(db, &ids).await {
        if let Some(node) = nodes.get_mut(&cached.id) {
            *node = node_from_detail(&cached);
        }
    }
    // A count cached before the mappings were loaded.
    let with_zero = anibridge::counted_with_zero().await;
    for node in nodes.values_mut() {
        let counted = node.episodes;
        leave_out_episode_zero(node.id, &mut node.episodes, &with_zero);
        node.counted_with_zero = with_zero
            .get(&node.id)
            .copied()
            .filter(|n| counted == Some(*n) || node.episodes == Some(n - 1));
    }
    merge_cross_provider(&mut nodes, &mut edges);
    edges.retain(|e| nodes.contains_key(&e.from) && nodes.contains_key(&e.to));
    edges.sort_by(|a, b| (a.from, a.to, &a.relation).cmp(&(b.from, b.to, &b.relation)));
    edges.dedup();

    let mut tvdb = Vec::new();
    let mut offsets = Vec::new();
    for node in nodes.values() {
        if node.id > 0 {
            for p in anibridge::tvdb_placements(node.id).await {
                tvdb.push(TvdbRow {
                    id: node.id,
                    tvdb_id: p.tvdb_id,
                    season: p.season,
                    episode_offset: p.episode_offset,
                });
            }
        }
        let curated = anime_relations::offset_for(node.id, node.mal_id).map(|o| o.episodes);
        // The library row's stored offset is the same decision
        // (`anime_relations::cumulative_prior_episodes`) for the target.
        let stored = (node.id == detail.id && offset > 0).then_some(offset);
        if let Some(episodes) = curated.or(stored) {
            offsets.push(OffsetRow {
                id: node.id,
                episodes,
            });
        }
    }
    FranchiseGraph {
        nodes: nodes.into_values().collect(),
        edges,
        tvdb,
        offsets,
    }
}

impl Franchise {
    /// A franchise from a detail's own relation list, for callers with no
    /// database: no synonyms for the relatives, no TVDB rows, no walk past
    /// one hop.
    pub fn from_detail(detail: &AnimeDetail, alternates: &[String]) -> Franchise {
        own_graph(detail)
            .build(detail.id, alternates)
            .expect("the target is the first node")
    }
}

/// The graph of [`Franchise::from_detail`].
fn own_graph(detail: &AnimeDetail) -> FranchiseGraph {
    let mut nodes = vec![node_from_detail(detail)];
    let mut edges = Vec::new();
    for rel in listed_entries(detail) {
        if !nodes.iter().any(|n| n.id == rel.id) {
            nodes.push(node_from_related(rel));
        }
        edges.push(edge_to(detail, rel));
    }
    let offsets = anime_relations::offset_for(detail.id, detail.id_mal)
        .map(|o| OffsetRow {
            id: detail.id,
            episodes: o.episodes,
        })
        .into_iter()
        .collect();
    FranchiseGraph {
        nodes,
        edges,
        tvdb: Vec::new(),
        offsets,
    }
}

/// The other entries of its franchise that a detail's relations list.
fn listed_entries(detail: &AnimeDetail) -> impl Iterator<Item = &RelatedEntry> {
    detail.relations.iter().filter(|rel| {
        let relation = Relation::parse(&rel.relation_type);
        rel.media_type == "ANIME"
            && !same_relation_entry((rel.id, rel.id_mal), (detail.id, detail.id_mal))
            && (relation.is_chain() || relation.is_side())
    })
}

fn edge_to(detail: &AnimeDetail, rel: &RelatedEntry) -> GraphEdge {
    GraphEdge {
        from: detail.id,
        to: rel.id,
        relation: rel.relation_type.clone(),
    }
}

/// Entries a MAL-sourced walk reached as `-mal_id` that the graph also
/// holds under their AniList id are one entry: keep the AniList node and
/// point the edges at it.
fn merge_cross_provider(nodes: &mut BTreeMap<i64, GraphNode>, edges: &mut [GraphEdge]) {
    let mut alias: HashMap<i64, i64> = HashMap::new();
    for (&id, node) in nodes.iter().filter(|(id, _)| **id < 0) {
        let mal = node.mal_id.or(Some(-id));
        if let Some(positive) = nodes
            .values()
            .find(|n| n.id > 0 && same_relation_entry((n.id, n.mal_id), (id, mal)))
        {
            alias.insert(id, positive.id);
        }
    }
    for id in alias.keys() {
        nodes.remove(id);
    }
    for edge in edges.iter_mut() {
        edge.from = *alias.get(&edge.from).unwrap_or(&edge.from);
        edge.to = *alias.get(&edge.to).unwrap_or(&edge.to);
    }
}

struct RelationRow {
    from: i64,
    to: i64,
    to_mal: Option<i64>,
    relation: String,
    title_romaji: String,
    title_english: String,
    title_native: String,
    format: String,
    episodes: Option<i32>,
    season_year: Option<i32>,
}

async fn relation_rows(db: &SqlitePool, ids: &[i64]) -> Vec<RelationRow> {
    let mut out = Vec::new();
    for chunk in ids.chunks(200) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT provider_id, related_provider_id, related_mal_id, relation_type, \
             title_romaji, title_english, title_native, format, episodes, season_year \
             FROM provider_relations_cache \
             WHERE media_type IN ('ANIME', '') \
               AND (provider_id IN ({marks}) OR related_provider_id IN ({marks}))"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for id in chunk.iter().chain(chunk.iter()) {
            query = query.bind(id);
        }
        let Ok(rows) = query.fetch_all(db).await else {
            continue;
        };
        out.extend(rows.into_iter().map(|row| RelationRow {
            from: row.get("provider_id"),
            to: row.get("related_provider_id"),
            to_mal: row.get("related_mal_id"),
            relation: row.get("relation_type"),
            title_romaji: row.get("title_romaji"),
            title_english: row.get("title_english"),
            title_native: row.get("title_native"),
            format: row.get("format"),
            episodes: row.get("episodes"),
            season_year: row.get("season_year"),
        }));
    }
    out
}

async fn metadata_rows(db: &SqlitePool, ids: &[i64]) -> Vec<AnimeDetail> {
    let mut out = Vec::new();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT detail_json FROM provider_metadata_cache WHERE provider_id IN ({marks})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for id in chunk {
            query = query.bind(id);
        }
        let Ok(rows) = query.fetch_all(db).await else {
            continue;
        };
        out.extend(rows.into_iter().filter_map(|row| {
            serde_json::from_str::<AnimeDetail>(&row.get::<String, _>("detail_json")).ok()
        }));
    }
    out
}

fn node_from_detail(detail: &AnimeDetail) -> GraphNode {
    GraphNode {
        id: detail.id,
        mal_id: detail.id_mal,
        title_romaji: detail.title_romaji.clone(),
        title_english: detail.title_english.clone(),
        title_native: detail.title_native.clone(),
        synonyms: detail.synonyms.clone(),
        format: detail.format.clone(),
        episodes: detail.episodes,
        season_year: detail.season_year,
        end_year: detail.end_year,
        counted_with_zero: None,
    }
}

fn node_from_related(rel: &RelatedEntry) -> GraphNode {
    GraphNode {
        id: rel.id,
        mal_id: rel.id_mal,
        title_romaji: rel.title_romaji.clone(),
        title_english: rel.title_english.clone(),
        title_native: rel.title_native.clone(),
        synonyms: Vec::new(),
        format: rel.format.clone(),
        episodes: rel.episodes,
        season_year: rel.season_year,
        end_year: None,
        counted_with_zero: None,
    }
}

fn node_from_row(row: &RelationRow) -> GraphNode {
    GraphNode {
        id: row.to,
        mal_id: row.to_mal,
        title_romaji: row.title_romaji.clone(),
        title_english: row.title_english.clone(),
        title_native: row.title_native.clone(),
        synonyms: Vec::new(),
        format: row.format.clone(),
        episodes: row.episodes,
        season_year: row.season_year,
        end_year: None,
        counted_with_zero: None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::graph::Field;
    use super::*;
    use crate::models::{local_metadata, metadata_cache};

    async fn test_pool() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("migrate");
        db
    }

    /// `(id, relation, format, episodes)`.
    type Rel<'a> = (i64, &'a str, &'a str, i32);

    fn detail(
        id: i64,
        romaji: &str,
        format: &str,
        episodes: i32,
        synonyms: &[&str],
        relations: &[Rel<'_>],
    ) -> AnimeDetail {
        let relations: Vec<serde_json::Value> = relations
            .iter()
            .map(|(rid, rel, format, episodes)| {
                serde_json::json!({
                    "id": rid, "id_mal": null, "title_romaji": format!("R{rid}"),
                    "title_english": "", "title_native": "", "cover_url": "",
                    "format": format, "status": "FINISHED", "status_display": "",
                    "episodes": episodes, "relation_type": rel, "season_year": null,
                    "media_type": "ANIME"
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id, "id_mal": null, "title_romaji": romaji,
            "title_english": "", "title_native": "", "cover_url": "", "banner_url": "",
            "format": format, "status": "FINISHED", "status_display": "",
            "episodes": episodes, "duration": null, "season": "", "season_year": null,
            "end_year": null, "description": "", "genres": [], "average_score": null,
            "average_score_display": null, "score_is_ten_point": false, "score_class": "",
            "next_airing_episode": null, "next_airing_at": null, "synonyms": synonyms,
            "streaming_episodes": [], "relations": relations
        }))
        .unwrap()
    }

    async fn cache(db: &SqlitePool, d: &AnimeDetail) {
        local_metadata::replace_relations_for_provider(db, d.id, d)
            .await
            .unwrap();
        metadata_cache::upsert_provider(db, d.id, d.id_mal, d)
            .await
            .unwrap();
    }

    /// An entry only the detail lists joins the cached franchise, which keeps
    /// what the caches know of the others.
    #[tokio::test]
    async fn an_entry_only_the_detail_lists_joins_the_cached_ones() {
        let db = test_pool().await;
        let ova = (2, "SEQUEL", "OVA", 1);
        cache(&db, &detail(1, "Show", "TV", 12, &[], &[ova])).await;
        cache(&db, &detail(2, "Show OVA", "OVA", 1, &["Show Extra"], &[])).await;
        let ids = |franchise: &Franchise| {
            let mut ids: Vec<i64> = franchise.entries().iter().map(|e| e.id).collect();
            ids.sort_unstable();
            ids
        };
        let listed = detail(
            1,
            "Show",
            "TV",
            12,
            &[],
            &[ova, (3, "SEQUEL", "TV", 12), (4, "CHARACTER", "ONA", 2)],
        );
        assert_eq!(ids(&*load_franchise(&db, &listed, 0, &[]).await), [1, 2]);
        let franchise = load_listed_franchise(&db, &listed, 0, &[]).await;
        assert_eq!(ids(&franchise), [1, 2, 3]);
        assert!(
            franchise.entry(2).unwrap().names.has(Field::Synonyms),
            "the cached entry lost its names"
        );
    }

    /// A search for the season before an announced sequel must not lose
    /// its releases to a tie with it.
    #[tokio::test]
    async fn an_entry_with_nothing_out_is_not_a_tracked_tie() {
        let db = test_pool().await;
        let graph = FranchiseGraph {
            nodes: [1, 2, 3, 4]
                .map(|id| GraphNode {
                    id,
                    mal_id: Some(id * 10),
                    title_romaji: format!("Show {id}"),
                    format: "TV".to_string(),
                    ..GraphNode::default()
                })
                .to_vec(),
            ..FranchiseGraph::default()
        };
        let franchise = graph.build(1, &[]).unwrap();
        // 3 is a MAL-fallback row, and 4 is not in the library.
        for (entry, status) in [(1, "FINISHED"), (2, "NOT_YET_RELEASED"), (-30, "RELEASING")] {
            sqlx::query(
                "INSERT INTO series (anilist_id, title, title_romaji, folder_name, status) \
                 VALUES (?1, 't', 't', 'f' || ?1, ?2)",
            )
            .bind(entry)
            .bind(status)
            .execute(&db)
            .await
            .unwrap();
        }
        assert_eq!(tracked_entries(&db, &franchise).await, HashSet::from([3]));
        sqlx::query("UPDATE series SET status = 'RELEASING'")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            tracked_entries(&db, &franchise).await,
            HashSet::from([2, 3])
        );
    }

    /// A library that cached AniList's 13 reads `S2 - 13` right before its
    /// next refresh too.
    #[tokio::test]
    async fn a_count_cached_with_its_episode_zero_is_read_without_it() {
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_mappings_for_tests(
            &serde_json::json!({
                "anilist:146065": {"tvdb_show:371310:s2": {"2-13": "1-12"}},
                "anilist:166873": {"tvdb_show:371310:s2": {"1-12": "13-24"}}
            })
            .to_string(),
        )
        .await;
        let db = test_pool().await;
        let season = detail(
            146065,
            "Mushoku Tensei II",
            "TV",
            13,
            &["Mushoku Tensei S2"],
            &[(166873, "SEQUEL", "TV", 12)],
        );
        let part_2 = detail(
            166873,
            "Mushoku Tensei II Part 2",
            "TV",
            12,
            &["Mushoku Tensei S2 Part 2"],
            &[(146065, "PREQUEL", "TV", 13)],
        );
        cache(&db, &season).await;
        cache(&db, &part_2).await;
        let franchise = load_graph(&db, &season, 0, Vec::new())
            .await
            .build(146065, &[])
            .unwrap();
        anibridge::clear_cache_for_tests().await;
        assert_eq!(franchise.target().episodes, Some(12));
        let verdict = crate::services::identify::identify(
            &franchise,
            "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
        );
        assert!(
            matches!(&verdict, crate::services::identify::Verdict::Rival(r) if r.entry == Some(166873)),
            "{verdict:?}"
        );
    }

    #[tokio::test]
    async fn the_walk_follows_the_chain_both_ways_and_the_side_entries_own_seasons() {
        let db = test_pool().await;
        let s1 = detail(1, "Show", "TV", 12, &[], &[(2, "SEQUEL", "TV", 12)]);
        let s2 = detail(
            2,
            "Show 2nd Season",
            "TV",
            12,
            &["Show S2"],
            &[(3, "SEQUEL", "TV", 12), (10, "SIDE_STORY", "OVA", 2)],
        );
        let s3 = detail(3, "Show 3rd Season", "TV", 12, &[], &[]);
        // Off a side story, its sequels are read and its side entries not.
        let ova = detail(
            10,
            "Show OVA",
            "OVA",
            2,
            &[],
            &[(11, "SPIN_OFF", "TV", 12), (12, "SEQUEL", "OVA", 2)],
        );
        let ova_2 = detail(12, "Show OVA 2", "OVA", 2, &[], &[(13, "SEQUEL", "OVA", 2)]);
        for d in [&s1, &s2, &s3, &ova, &ova_2] {
            cache(&db, d).await;
        }
        // From the third season, the prequels come through the reverse
        // edges the cache writes.
        let graph = load_graph(&db, &s3, 0, Vec::new()).await;
        let mut ids: Vec<i64> = graph.nodes.iter().map(|n| n.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 10, 12, 13]);
        let s2_node = graph.nodes.iter().find(|n| n.id == 2).unwrap();
        assert_eq!(s2_node.synonyms, ["Show S2"], "full details from the cache");
        let franchise = graph.build(3, &[]).unwrap();
        assert_eq!(franchise.entry(3).unwrap().frames.absolute, 24);
        assert!(franchise.entry(1).unwrap().on_chain);
        for side in [10, 12, 13] {
            assert!(!franchise.entry(side).unwrap().on_chain, "{side}");
        }
    }

    /// The tellings of one story are linked to the first only: the later one
    /// is read past it by its name, and what else the first is an
    /// alternative of is not.
    #[tokio::test]
    async fn the_walk_reaches_a_namesake_past_the_alternative_between() {
        let db = test_pool().await;
        let details = [
            detail(
                1,
                "Show (1968)",
                "TV",
                65,
                &[],
                &[
                    (2, "ALTERNATIVE", "TV", 108),
                    (3, "ALTERNATIVE", "TV", 97),
                    (5, "ALTERNATIVE", "TV", 12),
                    (6, "SIDE_STORY", "TV", 12),
                ],
            ),
            detail(2, "Show (1985)", "TV", 108, &[], &[]),
            detail(
                3,
                "Show (2018)",
                "TV",
                97,
                &[],
                &[(4, "SEQUEL", "TV", 12), (7, "ALTERNATIVE", "TV", 12)],
            ),
            detail(4, "Show (2018) 2nd Season", "TV", 12, &[], &[]),
            detail(5, "Other Telling", "TV", 12, &[], &[]),
            detail(6, "Show (2003)", "TV", 12, &[], &[]),
            detail(7, "Show (2024)", "TV", 12, &[], &[]),
        ];
        for d in &details {
            cache(&db, d).await;
        }
        // The rows the cache holds name each related entry as its detail does.
        for d in &details {
            sqlx::query(
                "UPDATE provider_relations_cache SET title_romaji = ? WHERE related_provider_id = ?",
            )
            .bind(&d.title_romaji)
            .bind(d.id)
            .execute(&db)
            .await
            .unwrap();
        }
        let graph = load_graph(&db, &details[1], 0, Vec::new()).await;
        let mut ids: Vec<i64> = graph.nodes.iter().map(|n| n.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 4]);
        let franchise = graph.build(2, &[]).unwrap();
        assert!(!franchise.entry(3).unwrap().on_chain);
    }

    /// AniList links the 2023 Pocket Monsters to nothing the walk takes. With
    /// a row of its name in the library it is an entry all the same, and one
    /// added after the franchise was cached is not missed.
    #[tokio::test]
    async fn a_library_series_of_the_same_name_is_an_entry_with_no_edge() {
        let db = test_pool().await;
        let s1 = detail(1, "Show", "TV", 276, &[], &[(2, "SEQUEL", "TV", 12)]);
        let ids = |franchise: &Arc<Franchise>| -> Vec<i64> {
            let mut ids: Vec<i64> = franchise.entries().iter().map(|e| e.id).collect();
            ids.sort_unstable();
            ids
        };
        let add = async |id: i64, title: &str| {
            sqlx::query(
                "INSERT INTO series (anilist_id, title, title_romaji, folder_name, format, \
                 season_year) VALUES (?1, ?2, ?2, ?2, 'TV', 2023)",
            )
            .bind(id)
            .bind(title)
            .execute(&db)
            .await
            .unwrap();
        };
        add(1, "Show").await;
        add(8, "Show Time (2023)").await;
        // Before the first sweep the relations are the detail's own.
        assert_eq!(ids(&load_franchise(&db, &s1, 0, &[]).await), [1, 2]);
        add(9, "Show (2023)").await;
        let franchise = load_franchise(&db, &s1, 0, &[]).await;
        assert_eq!(ids(&franchise), [1, 2, 9]);
        assert!(!franchise.entry(9).unwrap().on_chain);
        cache(&db, &s1).await;
        assert_eq!(ids(&load_franchise(&db, &s1, 0, &[]).await), [1, 2, 9]);
        // One anime under both its ids is no namesake of itself.
        let mut twin = detail(-90, "Show (2023)", "TV", 12, &[], &[]);
        twin.id_mal = Some(90);
        sqlx::query("UPDATE series SET mal_id = 90 WHERE anilist_id = 9")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(ids(&load_franchise(&db, &twin, 0, &[]).await), [-90, 1]);
    }

    /// An entry the chain reaches after a side edge did is walked as the
    /// chain's, its side entries included.
    #[tokio::test]
    async fn an_entry_reached_both_ways_is_the_chains() {
        let db = test_pool().await;
        let s1 = detail(
            1,
            "Show",
            "TV",
            12,
            &[],
            &[(3, "ALTERNATIVE", "TV", 12), (2, "SEQUEL", "TV", 12)],
        );
        let s2 = detail(2, "Show 2", "TV", 12, &[], &[(3, "SEQUEL", "TV", 12)]);
        let s3 = detail(3, "Show 3", "TV", 12, &[], &[(4, "SIDE_STORY", "OVA", 1)]);
        for d in [&s1, &s2, &s3] {
            cache(&db, d).await;
        }
        let graph = load_graph(&db, &s1, 0, Vec::new()).await;
        let mut ids: Vec<i64> = graph.nodes.iter().map(|n| n.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 4]);
        assert!(graph.build(1, &[]).unwrap().entry(3).unwrap().on_chain);
    }

    #[test]
    fn around_cuts_one_franchise_out_of_many() {
        let node = |id: i64, title: &str, format: &str| GraphNode {
            id,
            title_romaji: title.to_string(),
            format: format.to_string(),
            episodes: Some(12),
            ..GraphNode::default()
        };
        let edge = |from: i64, to: i64, relation: &str| GraphEdge {
            from,
            to,
            relation: relation.to_string(),
        };
        let graph = FranchiseGraph {
            nodes: vec![
                node(1, "Show", "TV"),
                node(2, "Show 2nd Season", "TV"),
                node(3, "Show 3rd Season", "TV"),
                node(10, "Show OVA", "OVA"),
                node(11, "Show Spin-off", "TV"),
                node(12, "Show OVA 2", "OVA"),
                node(20, "Other", "TV"),
                node(21, "Other 2nd Season", "TV"),
            ],
            edges: vec![
                edge(1, 2, "SEQUEL"),
                edge(2, 3, "SEQUEL"),
                edge(2, 10, "SIDE_STORY"),
                // Of a side story's own relations, only the chain's.
                edge(10, 11, "SPIN_OFF"),
                edge(12, 10, "PREQUEL"),
                edge(20, 21, "SEQUEL"),
            ],
            tvdb: vec![
                TvdbRow {
                    id: 3,
                    tvdb_id: 1,
                    season: 3,
                    episode_offset: Some(0),
                },
                TvdbRow {
                    id: 21,
                    tvdb_id: 2,
                    season: 2,
                    episode_offset: Some(0),
                },
            ],
            offsets: Vec::new(),
        };
        let cut = graph.around(3).unwrap();
        let ids: Vec<i64> = cut.nodes.iter().map(|n| n.id).collect();
        assert_eq!(ids, [1, 2, 3, 10, 12]);
        assert_eq!(cut.edges.len(), 4);
        assert_eq!(cut.tvdb.len(), 1);
        assert_eq!(cut.nodes[3].title_romaji, "Show OVA", "full node kept");
        let franchise = cut.build(3, &[]).unwrap();
        assert_eq!(franchise.entry(3).unwrap().frames.absolute, 24);
        assert!(graph.around(99).is_none());
        // From the other franchise, nothing of the first.
        let other: Vec<i64> = graph
            .around(21)
            .unwrap()
            .nodes
            .iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(other, [20, 21]);
    }

    #[tokio::test]
    async fn a_loaded_franchise_vetoes_like_a_built_one() {
        let db = test_pool().await;
        let s1 = detail(
            1,
            "Jujutsu Kaisen",
            "TV",
            24,
            &[],
            &[(2, "SEQUEL", "TV", 12)],
        );
        let s3 = detail(
            2,
            "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
            "TV",
            12,
            &[],
            &[],
        );
        cache(&db, &s1).await;
        cache(&db, &s3).await;
        let franchise = load_franchise(&db, &s1, 0, &[]).await;
        let verdict = super::super::identify(
            &franchise,
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08 [1080p CR WEB-DL AVC AAC][MultiSub][96DFDC37]",
        );
        assert!(verdict.is_veto(), "{verdict:?}");
        // A change to the caches rebuilds. (A hit under the same
        // fingerprint is `a_new_fingerprint_drops_the_entries_of_the_old_one`'s
        // to check: `CACHE` is process-wide, so under plain `cargo test`
        // another test's store could drop this entry in between.)
        let s4 = detail(3, "Jujutsu Kaisen 4th Season", "TV", 12, &[], &[]);
        cache(&db, &s4).await;
        let after = load_franchise(&db, &s1, 0, &[]).await;
        assert!(!Arc::ptr_eq(&franchise, &after));
    }

    #[test]
    fn a_new_fingerprint_drops_the_entries_of_the_old_one() {
        let key = |root: i64| CacheKey {
            root,
            offset: 0,
            alternates: Vec::new(),
            detail: (format!("Show {root}"), String::new(), 0, Some(12)),
        };
        let franchise = |root: i64| {
            Arc::new(Franchise::from_detail(
                &detail(root, &format!("Show {root}"), "TV", 12, &[], &[]),
                &[],
            ))
        };
        let a: Fingerprint = (1, "a".into(), 1, "a".into(), 1, 1, true);
        let b: Fingerprint = (2, "b".into(), 2, "b".into(), 1, 1, true);
        let mut cache = LoadCache::new();
        store(&mut cache, key(1), &a, franchise(1));
        store(&mut cache, key(2), &a, franchise(2));
        assert_eq!(cache.len(), 2);
        assert!(cached(&cache, &key(1), &a).is_some());
        let built = franchise(3);
        store(&mut cache, key(3), &b, built.clone());
        assert_eq!(cache.len(), 1, "only the new fingerprint's entry is left");
        assert!(cached(&cache, &key(1), &a).is_none());
        let hit = cached(&cache, &key(3), &b).expect("a hit under the same fingerprint");
        assert!(Arc::ptr_eq(&hit, &built));
        assert!(cached(&cache, &key(3), &a).is_none());
    }

    #[tokio::test]
    async fn a_mal_sourced_entry_merges_into_its_anilist_twin() {
        let db = test_pool().await;
        let mut s1 = detail(1, "Show", "TV", 12, &[], &[(2, "SEQUEL", "TV", 12)]);
        s1.id_mal = Some(100);
        let mut s2 = detail(2, "Show 2nd Season", "TV", 12, &[], &[]);
        s2.id_mal = Some(200);
        cache(&db, &s1).await;
        cache(&db, &s2).await;
        // A Jikan-sourced detail of the second season points back at the
        // first by its MAL sentinel.
        let mut mal_s2 = detail(-200, "Show 2nd Season", "TV", 12, &[], &[]);
        mal_s2.id_mal = Some(200);
        sqlx::query(
            "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, related_mal_id, relation_type, format, media_type) \
             VALUES (-200, 1, 100, 'PREQUEL', 'TV', 'ANIME'), (1, -200, 200, 'SEQUEL', 'TV', 'ANIME')",
        )
        .execute(&db)
        .await
        .unwrap();
        let graph = load_graph(&db, &s1, 0, Vec::new()).await;
        let mut ids: Vec<i64> = graph.nodes.iter().map(|n| n.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert!(graph.edges.iter().all(|e| e.from > 0 && e.to > 0));
    }

    #[test]
    fn from_detail_builds_one_hop_without_a_database() {
        let s2 = detail(
            2,
            "Show 2nd Season",
            "TV",
            12,
            &[],
            &[(1, "PREQUEL", "TV", 12), (5, "CHARACTER", "TV", 3)],
        );
        let franchise = Franchise::from_detail(&s2, &[]);
        let mut ids: Vec<i64> = franchise.entries().iter().map(|e| e.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert_eq!(franchise.target().id, 2);
        assert_eq!(franchise.entry(2).unwrap().frames.absolute, 12);
    }
}
