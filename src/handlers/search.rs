use askama::Template;
use axum::{
    extract::{Query, State},
    response::{Html, IntoResponse, Json, Response},
};
use serde::Deserialize;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::services::{logger, nyaa, scoring};

/// The orders the Search page offers. `Score` is Ryokan's own: Nyaa's
/// newest results, each page ranked by score. The rest are Nyaa's, sorted
/// across the whole result set before paging (`nyaa::ListingSort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSort {
    Score,
    Date,
    Seeders,
    Leechers,
    Downloads,
    Size,
}

/// One row of the default search order setting's list.
pub struct SortChoice {
    pub slug: &'static str,
    pub label: &'static str,
    pub selected: bool,
}

impl SearchSort {
    /// In the order the lists show them, the two staples first.
    pub const ALL: [SearchSort; 6] = [
        SearchSort::Score,
        SearchSort::Date,
        SearchSort::Seeders,
        SearchSort::Leechers,
        SearchSort::Downloads,
        SearchSort::Size,
    ];

    /// The name in an address and in `config.search_default_sort`.
    pub fn slug(self) -> &'static str {
        match self {
            SearchSort::Score => "score",
            SearchSort::Date => "date",
            SearchSort::Seeders => "seeders",
            SearchSort::Leechers => "leechers",
            SearchSort::Downloads => "downloads",
            SearchSort::Size => "size",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|sort| sort.slug() == slug)
    }

    pub fn label(self) -> &'static str {
        match self {
            SearchSort::Score => "Best score",
            SearchSort::Date => "Upload date",
            SearchSort::Seeders => "Seeders",
            SearchSort::Leechers => "Leechers",
            SearchSort::Downloads => "Downloads",
            SearchSort::Size => "Size",
        }
    }

    /// The list's rows, with `selected` marked.
    pub fn choices(selected: SearchSort) -> Vec<SortChoice> {
        Self::ALL
            .into_iter()
            .map(|sort| SortChoice {
                slug: sort.slug(),
                label: sort.label(),
                selected: sort == selected,
            })
            .collect()
    }

    /// The direction a newly picked order starts in: the end a release is
    /// better for (the owner's choice). Fewest leechers and smallest size
    /// come first, so those start ascending; the rest descending.
    fn first_pick_ascending(self) -> bool {
        matches!(self, SearchSort::Leechers | SearchSort::Size)
    }

    /// What Nyaa is asked for. Nyaa can't sort by score, so a score order
    /// asks for newest first and ranks the page afterwards
    /// (`SearchTemplate::results`).
    fn order(self, ascending: bool) -> nyaa::ListingOrder {
        let sort = match self {
            SearchSort::Score | SearchSort::Date => nyaa::ListingSort::Date,
            SearchSort::Seeders => nyaa::ListingSort::Seeders,
            SearchSort::Leechers => nyaa::ListingSort::Leechers,
            SearchSort::Downloads => nyaa::ListingSort::Downloads,
            SearchSort::Size => nyaa::ListingSort::Size,
        };
        nyaa::ListingOrder {
            sort,
            ascending: ascending && self != SearchSort::Score,
            by_score: self == SearchSort::Score,
        }
    }
}

/// The furthest page a link is made for. Nyaa stops at 100.
const MAX_PAGE: i32 = 100;

/// `GET /search`'s query string. Every part is optional and read
/// leniently (an odd value is the default, never a 400): these addresses
/// get bookmarked and shared.
#[derive(Deserialize, Default)]
pub struct SearchQuery {
    /// The text searched for. Absent is the empty page; present and
    /// empty is a search for everything (an uploader's latest, say).
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    category: String,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    uploader: String,
    /// A [`SearchSort`] slug. Absent is the owner's default.
    #[serde(default)]
    sort: String,
    /// `asc` for smallest or oldest first.
    #[serde(default)]
    dir: String,
    #[serde(default)]
    p: String,
}

impl SearchQuery {
    /// Built from the raw pairs, first value of each key wins, because a
    /// derived `Deserialize` answers a repeated key with a 400. Unknown
    /// keys are ignored.
    fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        let mut q = Self::default();
        let mut seen = std::collections::HashSet::new();
        for (key, value) in pairs {
            if !seen.insert(key.clone()) {
                continue;
            }
            match key.as_str() {
                "query" => q.query = Some(value),
                "category" => q.category = value,
                "filter" => q.filter = value,
                "uploader" => q.uploader = value,
                "sort" => q.sort = value,
                "dir" => q.dir = value,
                "p" => q.p = value,
                _ => {}
            }
        }
        q
    }
}

/// One search as its address states it, and what every link on the
/// results page is built from.
struct SearchRequest {
    query: String,
    category: String,
    filter: String,
    uploader: String,
    sort: SearchSort,
    ascending: bool,
    page: i32,
}

impl SearchRequest {
    /// `None` when the address asks for no search.
    fn from_query(q: SearchQuery, default_sort: SearchSort) -> Option<Self> {
        let query = q.query?.trim().to_string();
        // Nyaa's own values, or its defaults.
        let category = match q.category.as_str() {
            "1_0" | "1_2" | "1_4" => q.category,
            _ => "1_0".to_string(),
        };
        let filter = match q.filter.as_str() {
            "0" | "1" | "2" => q.filter,
            _ => "0".to_string(),
        };
        // An empty search is Nyaa's front page (newest uploads), where a
        // score ranks unrelated releases. Default it to upload date.
        let default_sort = if query.is_empty() {
            SearchSort::Date
        } else {
            default_sort
        };
        let sort = SearchSort::from_slug(&q.sort).unwrap_or(default_sort);
        Some(Self {
            query,
            category,
            filter,
            uploader: q.uploader.trim().to_string(),
            sort,
            ascending: q.dir == "asc",
            page: q.p.trim().parse::<i32>().unwrap_or(1).clamp(1, MAX_PAGE),
        })
    }

    /// The address of this search in another order or on another page.
    /// The order is always named, so a link survives a change of default.
    fn url(&self, sort: SearchSort, ascending: bool, page: i32) -> String {
        let mut url = format!(
            "/search?query={}&category={}&filter={}",
            urlencoding::encode(&self.query),
            urlencoding::encode(&self.category),
            urlencoding::encode(&self.filter),
        );
        if !self.uploader.is_empty() {
            url.push_str(&format!(
                "&uploader={}",
                urlencoding::encode(&self.uploader)
            ));
        }
        url.push_str(&format!("&sort={}", sort.slug()));
        if ascending {
            url.push_str("&dir=asc");
        }
        if page > 1 {
            url.push_str(&format!("&p={page}"));
        }
        url
    }
}

/// A sorting column heading: its link, the arrow class (empty when not
/// the order in force) and its `aria-sort`.
struct SortColumn {
    url: String,
    class: &'static str,
    aria: &'static str,
}

impl SortColumn {
    /// The column in force links to its reverse; another to itself from
    /// its better end ([`SearchSort::first_pick_ascending`]).
    fn new(req: &SearchRequest, column: SearchSort) -> Self {
        if column != req.sort {
            return Self {
                url: req.url(column, column.first_pick_ascending(), 1),
                class: "",
                aria: "none",
            };
        }
        Self {
            url: req.url(column, !req.ascending, 1),
            class: if req.ascending {
                " sort-asc"
            } else {
                " sort-desc"
            },
            aria: if req.ascending {
                "ascending"
            } else {
                "descending"
            },
        }
    }

    fn inert() -> Self {
        Self {
            url: String::new(),
            class: "",
            aria: "none",
        }
    }
}

struct SortColumns {
    score: SortColumn,
    size: SortColumn,
    date: SortColumn,
    seeders: SortColumn,
    leechers: SortColumn,
    downloads: SortColumn,
}

/// A row of the Sort menu, the headings' links for a page too narrow to
/// show them. `hint` is the active order's direction in Nyaa's words for
/// its `o=` (`Asc`, `Desc`).
struct SortLink {
    label: &'static str,
    href: String,
    active: bool,
    hint: &'static str,
    /// Best score's tooltip: it ranks one page at a time.
    title: &'static str,
}

impl SortLink {
    fn new(req: &SearchRequest, sort: SearchSort) -> Self {
        let column = SortColumn::new(req, sort);
        let active = sort == req.sort;
        Self {
            label: sort.label(),
            href: column.url,
            active,
            hint: match (active, req.ascending) {
                (false, _) => "",
                (true, true) => "Asc",
                (true, false) => "Desc",
            },
            title: if sort == SearchSort::Score {
                "Ranks each page of Nyaa's newest results by score"
            } else {
                ""
            },
        }
    }
}

/// One entry of the page links: a page, or the gap between two runs.
struct PageLink {
    number: i32,
    url: String,
    current: bool,
    gap: bool,
}

struct Pager {
    prev: Option<String>,
    next: Option<String>,
    links: Vec<PageLink>,
}

impl Pager {
    /// The links under a results page, or `None` when the search fits on
    /// one. The numbers match Nyaa's own page links:
    ///
    /// - a search with a total: the first two pages, the last two, and
    ///   five around this one (the first or last five at either end), with
    ///   a gap wherever a page is left out, even one;
    /// - a listing with no total (Nyaa's front page): the first two, then
    ///   from six before this page to five after it, and no last page.
    fn new(req: &SearchRequest, has_next: bool, total: Option<i32>) -> Option<Self> {
        let page = req.page;
        let last = total
            .filter(|t| *t > 0)
            .map(|t| ((t + nyaa::PAGE_SIZE - 1) / nyaa::PAGE_SIZE).min(MAX_PAGE));
        let has_next = match last {
            Some(last) => page < last,
            None => has_next && page < MAX_PAGE,
        };
        if page == 1 && !has_next {
            return None;
        }
        let mut numbers: Vec<i32> = match last {
            Some(last) => {
                let start = (page - 2).clamp(1, (last - 4).max(1));
                [1, 2, last - 1, last]
                    .into_iter()
                    .chain(start..=start + 4)
                    .filter(|n| (1..=last).contains(n))
                    .collect()
            }
            None => {
                let end = if has_next {
                    (page + 5).min(MAX_PAGE)
                } else {
                    page
                };
                [1, 2]
                    .into_iter()
                    .chain(page - 6..=end)
                    .filter(|n| (1..=end).contains(n))
                    .collect()
            }
        };
        numbers.sort_unstable();
        numbers.dedup();

        let at = |n: i32| req.url(req.sort, req.ascending, n);
        let mut links = Vec::with_capacity(numbers.len() + 2);
        let mut before = 0;
        for n in numbers {
            if n - before > 1 {
                links.push(PageLink {
                    number: 0,
                    url: String::new(),
                    current: false,
                    gap: true,
                });
            }
            links.push(PageLink {
                number: n,
                url: at(n),
                current: n == page,
                gap: false,
            });
            before = n;
        }
        Some(Self {
            prev: (page > 1).then(|| at(page - 1)),
            next: has_next.then(|| at(page + 1)),
            links,
        })
    }
}

/// The tag a result's row carries when the library has a grab for it. A
/// `pending` one also shows its Grab button as Cancel (`search.js`), as
/// right after a grab.
struct GrabMark {
    /// `grabbed_torrents.state`: `pending`, `imported` or `failed`.
    state: &'static str,
    label: &'static str,
    class: &'static str,
}

impl GrabMark {
    fn for_state(state: &str) -> Option<Self> {
        match state {
            "pending" => Some(Self {
                state: "pending",
                label: "GRABBED",
                class: "tag-yours",
            }),
            "imported" => Some(Self {
                state: "imported",
                label: "IMPORTED",
                class: "tag-yours",
            }),
            "failed" => Some(Self {
                state: "failed",
                label: "BLOCKLISTED",
                class: "tag-blocklisted",
            }),
            _ => None,
        }
    }
}

/// "Results 76 to 150 of 1,000", or as much as is known. One of several
/// pages with no total says "Results 76 to 150": "75 results" would read
/// as the whole search.
fn range_label(page: i32, count: usize, total: Option<i32>, has_next: bool) -> String {
    let digits = scoring::group_digits;
    let count = count as i32;
    let first = (page - 1) * nyaa::PAGE_SIZE + 1;
    let last = first + count - 1;
    match total {
        Some(total) if total >= last && total > count => format!(
            "Results {} to {} of {}",
            digits(first),
            digits(last),
            digits(total)
        ),
        _ if count > 0 && (page > 1 || has_next) => {
            format!("Results {} to {}", digits(first), digits(last))
        }
        _ if count == 1 => "1 result".to_string(),
        _ => format!("{} results", digits(count)),
    }
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchTemplate {
    page: String,
    results: Vec<nyaa::SearchResult>,
    query: String,
    searched: bool,
    /// `batches_only` (default) or `never`: whether search.js's Grab
    /// button opens the file picker.
    grab_preview_mode: String,
    title_language: String,
    /// Why Nyaa did not answer, shown instead of "No results". Empty
    /// otherwise.
    search_error: String,
    /// The search's own category, filter and uploader, rendered back into
    /// the form.
    category: String,
    filter: String,
    uploader: String,
    /// The Sort menu's rows, the order in force marked.
    sort_links: Vec<SortLink>,
    /// The order in force, for the form's hidden fields so a new search
    /// keeps it. Empty before any search.
    sort_slug: &'static str,
    ascending: bool,
    columns: SortColumns,
    /// "Results 76 to 150 of 1,000".
    range: String,
    pager: Option<Pager>,
    /// The page asked for, and the first page's address when this is a
    /// later one (empty on the first). An empty later page (a stale
    /// bookmark) links back, since it has no page links of its own.
    result_page: i32,
    first_page_url: String,
    /// The results the library has already taken, by info hash in
    /// lower case (`grabbed_torrents::states_for_hashes`).
    grab_marks: std::collections::HashMap<String, GrabMark>,
}

impl SearchTemplate {
    /// The mark for a result's row and card, when it has one.
    fn grab_mark(&self, result: &nyaa::SearchResult) -> Option<&GrabMark> {
        if result.info_hash.is_empty() {
            return None;
        }
        self.grab_marks.get(&result.info_hash.to_ascii_lowercase())
    }

    /// The page before any search.
    fn blank(grab_preview_mode: String, title_language: String) -> Self {
        Self {
            page: "search".to_string(),
            results: Vec::new(),
            query: String::new(),
            searched: false,
            grab_preview_mode,
            title_language,
            search_error: String::new(),
            category: String::new(),
            filter: String::new(),
            uploader: String::new(),
            sort_links: Vec::new(),
            sort_slug: "",
            ascending: false,
            columns: SortColumns {
                score: SortColumn::inert(),
                size: SortColumn::inert(),
                date: SortColumn::inert(),
                seeders: SortColumn::inert(),
                leechers: SortColumn::inert(),
                downloads: SortColumn::inert(),
            },
            range: String::new(),
            pager: None,
            result_page: 1,
            first_page_url: String::new(),
            grab_marks: std::collections::HashMap::new(),
        }
    }

    /// A results page for `req`, from what Nyaa answered.
    fn results(
        req: &SearchRequest,
        outcome: Result<nyaa::SearchResponse, String>,
        grab_states: std::collections::HashMap<String, String>,
        grab_preview_mode: String,
        title_language: String,
    ) -> Self {
        let (mut response, search_error) = match outcome {
            Ok(response) => (response, String::new()),
            Err(error) => (
                nyaa::SearchResponse {
                    results: Vec::new(),
                    page: req.page,
                    has_next: false,
                    total: None,
                },
                error,
            ),
        };
        // Ranked by the score shown, Custom Formats included.
        if req.sort == SearchSort::Score {
            if req.ascending {
                response.results.sort_by_key(|r| r.score);
            } else {
                response.results.sort_by_key(|r| std::cmp::Reverse(r.score));
            }
        }
        Self {
            page: "search".to_string(),
            grab_marks: grab_states
                .into_iter()
                .filter_map(|(hash, state)| Some((hash, GrabMark::for_state(&state)?)))
                .collect(),
            range: range_label(
                req.page,
                response.results.len(),
                response.total,
                response.has_next,
            ),
            pager: Pager::new(req, response.has_next, response.total),
            result_page: req.page,
            first_page_url: if req.page > 1 {
                req.url(req.sort, req.ascending, 1)
            } else {
                String::new()
            },
            results: response.results,
            query: req.query.clone(),
            searched: true,
            grab_preview_mode,
            title_language,
            search_error,
            category: req.category.clone(),
            filter: req.filter.clone(),
            uploader: req.uploader.clone(),
            sort_links: SearchSort::ALL
                .into_iter()
                .map(|sort| SortLink::new(req, sort))
                .collect(),
            sort_slug: req.sort.slug(),
            ascending: req.ascending,
            columns: SortColumns {
                score: SortColumn::new(req, SearchSort::Score),
                size: SortColumn::new(req, SearchSort::Size),
                date: SortColumn::new(req, SearchSort::Date),
                seeders: SortColumn::new(req, SearchSort::Seeders),
                leechers: SortColumn::new(req, SearchSort::Leechers),
                downloads: SortColumn::new(req, SearchSort::Downloads),
            },
        }
    }
}

async fn load_grab_preview_mode(state: &AppState) -> String {
    crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.grab_preview_mode)
        .unwrap_or_else(|| "batches_only".to_string())
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct PageQuery {
    query: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    uploader: String,
    #[serde(default = "default_page")]
    p: i32,
}

fn default_page() -> i32 {
    1
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct GrabForm {
    url: String,
    /// The release title, for linking the grab to a library series (and
    /// auto-expand for a batch). Absent: the grab is sent and not recorded.
    #[serde(default)]
    title: Option<String>,
    /// The info hash when known: keys the client add.
    #[serde(default)]
    info_hash: Option<String>,
    /// Whether the search UI flagged the release as a batch. Gates
    /// auto-expand.
    #[serde(default)]
    is_batch: Option<bool>,
    /// The indexer that found the release (`SearchResult.indexer_id`), for
    /// its client pin. `None` is Nyaa, which routes through the Nyaa pin.
    #[serde(default)]
    indexer_id: Option<i64>,
    /// When the release was posted, as the listing gives it (`2026-11-30
    /// 12:34`). It can tell which episode a season number means.
    #[serde(default)]
    posted: Option<String>,
}

/// The search options, with the scoring preferences from config.
async fn build_opts(
    state: &AppState,
    query: String,
    category: String,
    filter: String,
    uploader: String,
) -> nyaa::SearchOptions {
    let config = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten();

    let preferred_groups = config
        .as_ref()
        .map(|c| {
            c.preferred_groups
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let preferred_res = config
        .as_ref()
        .map(|c| c.preferred_resolution.clone())
        .unwrap_or_else(|| "1080".to_string());

    let prefer_subs = config.as_ref().map(|c| c.prefer_subs).unwrap_or(true);
    let prefer_revisions = config
        .as_ref()
        .map(|c| {
            crate::services::source::ProperPolicy::from_str(&c.proper_policy).prefers_revisions()
        })
        .unwrap_or(true);

    nyaa::SearchOptions {
        query,
        category: if category.is_empty() {
            "1_0".to_string()
        } else {
            category
        },
        filter: if filter.is_empty() {
            "0".to_string()
        } else {
            filter
        },
        // Nyaa's `?u=`. The form calls it `uploader` because browsers
        // autofill any `name="user"` input with saved logins.
        user: uploader,
        preferred_groups,
        preferred_resolution: preferred_res,
        prefer_subs,
        prefer_revisions,
    }
}

/// `GET /search`: the page, and with a `query` in the address the results
/// of that search. Everything a results page shows is in its address, so
/// refresh, Back and links work. With no order named, the owner's default
/// applies (`config::get_search_default_sort`).
pub async fn search_page(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Html<String> {
    let query = SearchQuery::from_pairs(pairs);
    let (grab_preview_mode, title_language, default_sort) = tokio::join!(
        load_grab_preview_mode(&state),
        crate::models::config::get_title_language(&state.db),
        crate::models::config::get_search_default_sort(&state.db),
    );
    let default_sort = SearchSort::from_slug(&default_sort).unwrap_or(SearchSort::Score);
    let Some(req) = SearchRequest::from_query(query, default_sort) else {
        return Html(
            SearchTemplate::blank(grab_preview_mode, title_language)
                .render()
                .unwrap_or_default(),
        );
    };

    let opts = build_opts(
        &state,
        req.query.clone(),
        req.category.clone(),
        req.filter.clone(),
        req.uploader.clone(),
    )
    .await;

    // A person waits on this page: it goes out during a Nyaa cooldown.
    let outcome = match nyaa::search_ordered(
        &opts,
        req.page,
        req.sort.order(req.ascending),
        nyaa::Asked::by_person(),
    )
    .await
    {
        Ok(mut response) => {
            logger::debug(
                &state.db,
                LogCategory::Search,
                &format!(
                    "Search: '{}' by {}, page {}: {} results",
                    req.query,
                    req.sort.slug(),
                    req.page,
                    response.results.len()
                ),
                "",
            )
            .await;
            // Add Custom Format deltas to the score breakdown. SeaDex specs
            // never fire here (no series, empty hash set): deliberate, this
            // is a generic search, not a per-series grab path.
            let cfs = state.custom_formats.read().await.clone();
            scoring::apply_cf_breakdown(
                &mut response.results,
                &cfs,
                &std::collections::HashSet::new(),
            );
            Ok(response)
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::Nyaa,
                &format!("Search failed: '{}'", req.query),
                &e,
            )
            .await;
            Err(e)
        }
    };

    // Which of these the library already has a grab for.
    let grab_states = match &outcome {
        Ok(response) => {
            let hashes: Vec<String> = response
                .results
                .iter()
                .map(|r| r.info_hash.clone())
                .collect();
            crate::models::grabbed_torrents::states_for_hashes(&state.db, &hashes).await
        }
        Err(_) => std::collections::HashMap::new(),
    };

    Html(
        SearchTemplate::results(
            &req,
            outcome,
            grab_states,
            grab_preview_mode,
            title_language,
        )
        .render()
        .unwrap_or_default(),
    )
}

#[utoipa::path(
    get,
    path = "/api/search/page",
    tag = "Search",
    summary = "Search Nyaa torrents",
    description = "Search Nyaa.si for anime torrents with pagination and filtering options. Besides the login session, this endpoint takes a key from Settings → API Keys with the `search` or `admin` scope, in the `X-Api-Key` header or as `?apikey=`. A search made with a key is refused while Nyaa is limiting requests.",
    params(PageQuery),
    responses(
        (status = 200, description = "Paginated search results", body = nyaa::SearchResponse),
        (status = 401, description = "The API key is unknown or disabled"),
        (status = 403, description = "The API key lacks the `search` scope"),
        (status = 502, description = "Nyaa did not answer the search"),
    ),
)]
pub async fn search_page_api(
    State(state): State<AppState>,
    by_key: Option<axum::Extension<super::scoped_auth::AskedByKey>>,
    Query(params): Query<PageQuery>,
) -> Result<Json<nyaa::SearchResponse>, (axum::http::StatusCode, String)> {
    let opts = build_opts(
        &state,
        params.query,
        params.category,
        params.filter,
        params.uploader,
    )
    .await;

    // A person waits on the page and goes out during a Nyaa cooldown. A
    // script may be a loop, and has to wait it out.
    let asked = match by_key {
        Some(_) => nyaa::Asked::Automatically,
        None => nyaa::Asked::by_person(),
    };
    // Nyaa's failure, not Ryokan's: 502, like the other upstream errors.
    let mut response = nyaa::search(&opts, params.p, asked)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;

    // Same scoring as `search_page`.
    let cfs = state.custom_formats.read().await.clone();
    scoring::apply_cf_breakdown(
        &mut response.results,
        &cfs,
        &std::collections::HashSet::new(),
    );

    Ok(Json(response))
}

#[utoipa::path(
    post,
    path = "/api/grab",
    tag = "Search",
    summary = "Grab a torrent",
    description = "Send a torrent URL to qBittorrent for download.",
    request_body = GrabForm,
    responses(
        (status = 200, description = "Torrent added", body = serde_json::Value),
        (status = 400, description = "qBittorrent not configured"),
        (status = 500, description = "Failed to add the torrent, or the database did not take the grab"),
    ),
)]
pub async fn grab_release(
    State(state): State<AppState>,
    Json(form): Json<GrabForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    super::grab::outlive_request(send_release(state, form)).await
}

async fn send_release(
    state: AppState,
    form: GrabForm,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    // A supplied hash has to be a real one (qBittorrent reads `all` as
    // every torrent); see `download_client::normalize_info_hash`.
    let form_hash = match form.info_hash.as_deref().unwrap_or("").trim() {
        "" => String::new(),
        raw => crate::services::download_client::normalize_info_hash(raw).ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "info_hash must be a 40- or 64-character hex info-hash".to_string(),
        ))?,
    };
    let info_hash = if !form_hash.is_empty() {
        form_hash
    } else {
        crate::services::nyaa::extract_hash(&form.url)
    };
    // The client downloading it already, else the indexer's pin, else (no
    // `indexer_id` means Nyaa) the Nyaa pin, else the default.
    let (client, dispatch_client_id) = state
        .client_for_pick(&info_hash, form.indexer_id)
        .await
        .map_err(|why| (axum::http::StatusCode::BAD_REQUEST, why))?;
    // Not `AheadGrab`, deliberately: the series is only resolved below,
    // which can add one to the library, and that must not happen for a
    // release the client then refuses.
    let (_outcome, canonical_id) = client
        .add_torrent_returning_id(&form.url, &info_hash)
        .await
        .map_err(|e| {
            let db = state.db.clone();
            let err_msg = e.clone();
            tokio::spawn(async move {
                logger::error(
                    &db,
                    LogCategory::DownloadClient,
                    "Manual grab failed",
                    &err_msg,
                )
                .await;
            });
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e)
        })?;

    logger::info(
        &state.db,
        LogCategory::Grab,
        "Manual grab sent to download client",
        &form.url,
    )
    .await;

    // Link to a library series (possibly auto-adding it) before
    // answering, so the toast can name the series.
    //
    // Record the client's returned id (BT: the info hash; SAB: the
    // nzo_id), never the pre-add hash, or a SAB grab never imports.
    let title = form.title.clone().unwrap_or_default();
    let is_batch = form.is_batch.unwrap_or(false);
    let posted = form
        .posted
        .as_deref()
        .and_then(|day| crate::services::datetime::parse_date(day.get(..10)?));
    let hash = canonical_id.clone();
    // Not an OK: the download runs with nothing to import it. Sent again, the
    // release is found in the client and only recorded.
    let not_saved = |e: String| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "The download started, but Ryokan could not save the grab. Grab it again. ({e})"
            ),
        )
    };
    let mut link_outcome: Option<crate::services::library_link::LibraryLinkOutcome> = None;
    if !title.is_empty() && !hash.is_empty() {
        let being_added =
            crate::services::library_link::wait_for_named_adds(&state.db, &title).await;
        let outcome = crate::services::library_link::resolve_or_add_series_for_grab(
            &state,
            &title,
            is_batch,
            crate::services::library_link::ReleaseFiles::InClient {
                client: &*client,
                hash: &hash,
            },
        )
        .await;

        // Only the three linked outcomes record a grab. The rest are
        // logged.
        match &outcome {
            crate::services::library_link::LibraryLinkOutcome::LinkedExisting {
                series,
                episode_numbers,
            }
            | crate::services::library_link::LibraryLinkOutcome::LinkedByAnilist {
                series,
                episode_numbers,
            }
            | crate::services::library_link::LibraryLinkOutcome::AutoAdded {
                series,
                episode_numbers,
            } => {
                let was_added = matches!(
                    &outcome,
                    crate::services::library_link::LibraryLinkOutcome::AutoAdded { .. }
                );
                let being_added = being_added.contains(&series.id);
                let read_later = being_added
                    && !crate::services::grab_commit::is_its_one_episode(series, episode_numbers);
                let mut episode_numbers = episode_numbers.clone();
                if read_later {
                    episode_numbers.clear();
                } else if episode_numbers.is_empty() && !is_batch {
                    episode_numbers = crate::services::grab_commit::episodes_by_day(
                        &state.db, series, &title, posted,
                    )
                    .await;
                }
                let episode_numbers = &episode_numbers[..];
                let grab_id = crate::models::grabbed_torrents::record_grab(
                    &state.db,
                    &hash,
                    &title,
                    series.id,
                    episode_numbers,
                    is_batch,
                )
                .await
                .map_err(|e| not_saved(e.to_string()))?;
                // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                if let Some(gid) = grab_id {
                    let _ =
                        crate::models::grabbed_torrents::set_source_url(&state.db, gid, &form.url)
                            .await;
                    if let Some(day) = posted {
                        let _ =
                            crate::models::grabbed_torrents::set_posted(&state.db, gid, day).await;
                    }
                }
                if let Some(gid) = grab_id {
                    let _ = crate::models::grabbed_torrents::set_download_client(
                        &state.db,
                        gid,
                        Some(dispatch_client_id),
                    )
                    .await;
                    // No indexer and no score on this path.
                    crate::services::notifications::emit_grabbed(
                        &state,
                        series.id,
                        episode_numbers.first().copied().unwrap_or(0),
                        &title,
                        None,
                        None,
                        Some(client.sonarr_impl_name().to_string()),
                    )
                    .await;
                }

                // Tag rows now, so the series page shows the episodes as
                // grabbed before post-processing.
                let classification = crate::services::source::classify_release(
                    &state.db,
                    &title,
                    None,
                    Some(crate::services::source::NyaaContext {
                        info_hash: &hash,
                        view_url: "",
                        is_batch,
                    }),
                    Some(crate::services::source::SeriesContext {
                        status: &series.status,
                        season_year: series.season_year,
                        end_year: series.end_year,
                    }),
                )
                .await;
                for ep in episode_numbers {
                    let _ = crate::models::episode_tags::record_grab(
                        &state.db,
                        series.id,
                        *ep,
                        &classification,
                        &title,
                        "",
                        0,
                        is_batch,
                    )
                    .await;
                }
                if read_later && let Some(grab_id) = grab_id {
                    let grab = crate::services::library_add::HeldGrab {
                        grab_id,
                        picked: None,
                        joined: false,
                        tags: crate::services::auto_expand::AutoExpandGrabContext {
                            classification: classification.clone(),
                            release_group: String::new(),
                            size_bytes: 0,
                        },
                    };
                    crate::services::library_add::read_episodes_when_known(
                        &state.db, series.id, grab,
                    )
                    .await;
                }

                let action = if was_added {
                    "auto-added series and linked"
                } else {
                    "linked to series"
                };
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab {}: {} ({} ep{})",
                        action,
                        series.title,
                        episode_numbers.len(),
                        if episode_numbers.len() == 1 { "" } else { "s" }
                    ),
                    &title,
                )
                .await;

                // A batch gets auto-expand once the client lists its files
                // (up to 180 s, hence the spawn). Not for a MAL-only series
                // (negative id): there is no AniList graph to walk. A usenet
                // job is routed at import only
                // (`auto_expand_library_from_pack`), and so is a pack of a
                // series whose place in its franchise is not known yet.
                if is_batch
                    && client.protocol() != "usenet"
                    && series.anilist_id > 0
                    && !being_added
                    && let Some(grab_id) = grab_id
                {
                    let db_expand = state.db.clone();
                    let client_expand = client.clone();
                    let hash_expand = hash.clone();
                    let title_expand = title.clone();
                    let series_id_expand = series.id;
                    let provider_id_expand = series.anilist_id;
                    let ep_list_expand = episode_numbers.to_vec();
                    let classification_expand = classification.clone();
                    tokio::spawn(async move {
                        let detail = match crate::models::metadata_cache::get_by_provider_id(
                            &db_expand,
                            provider_id_expand,
                        )
                        .await
                        {
                            Ok(Some(row)) => row.detail,
                            _ => return,
                        };
                        let files = match crate::services::download_client::wait_for_files(
                            &*client_expand,
                            &hash_expand,
                            std::time::Duration::from_secs(180),
                        )
                        .await
                        {
                            Ok(files) => files,
                            Err(_) => return,
                        };
                        let filenames: Vec<String> = files.into_iter().map(|f| f.name).collect();
                        let ctx = crate::services::auto_expand::AutoExpandGrabContext {
                            classification: classification_expand,
                            release_group: String::new(),
                            size_bytes: 0,
                        };
                        crate::services::auto_expand::expand_from_files(
                            &db_expand,
                            &filenames,
                            &detail,
                            series_id_expand,
                            &ep_list_expand,
                            grab_id,
                            &title_expand,
                            &ctx,
                        )
                        .await;
                    });
                }
            }
            crate::services::library_link::LibraryLinkOutcome::AmbiguousMatch {
                parsed_title,
                al_title,
            } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not linked: AL match for \"{}\" was ambiguous (\"{}\")",
                        parsed_title, al_title
                    ),
                    &title,
                )
                .await;
            }
            crate::services::library_link::LibraryLinkOutcome::AutoAddDisabled {
                al_title, ..
            } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not auto-added (toggle off): AL match \"{}\"",
                        al_title
                    ),
                    &title,
                )
                .await;
            }
            crate::services::library_link::LibraryLinkOutcome::DetailFetchFailed {
                al_title,
                ..
            } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not linked: AL detail fetch failed for matched series \"{}\"",
                        al_title
                    ),
                    &title,
                )
                .await;
            }
            crate::services::library_link::LibraryLinkOutcome::SeriesNotSaved { error } => {
                return Err(not_saved(error.clone()));
            }
            // The resolver has logged these with the reason.
            crate::services::library_link::LibraryLinkOutcome::HoldsMore { .. }
            | crate::services::library_link::LibraryLinkOutcome::SearchFailed { .. } => {}
            crate::services::library_link::LibraryLinkOutcome::NoMatch { parsed_title } => {
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Manual grab not linked: no library or AL match (parsed=\"{}\")",
                        parsed_title.as_deref().unwrap_or("")
                    ),
                    &title,
                )
                .await;
            }
        }

        link_outcome = Some(outcome);
    }

    // A new `LibraryLinkOutcome::tag()` string needs a case in
    // `static/js/search.js`, or the toast falls back to "Sent".
    let link_status = link_outcome
        .as_ref()
        .map(|o| o.tag())
        .unwrap_or("not_attempted");
    // The title in the current language preference, not `series.title`,
    // which keeps the language active when the series was added. The
    // resolver already picked `al_title` by the current preference.
    let title_pref = crate::services::library_link::title_language(&state.db).await;
    let series_title: Option<String> = match &link_outcome {
        Some(crate::services::library_link::LibraryLinkOutcome::LinkedExisting {
            series, ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::LinkedByAnilist {
            series, ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::AutoAdded { series, .. }) => {
            let picked = crate::services::library_link::pick_title(
                &title_pref,
                &series.title_english,
                &series.title_romaji,
                &series.title_native,
            );
            // Empty only when all three titles are.
            Some(if picked.is_empty() {
                series.title.clone()
            } else {
                picked.to_string()
            })
        }
        Some(crate::services::library_link::LibraryLinkOutcome::AmbiguousMatch {
            al_title,
            ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::HoldsMore { al_title })
        | Some(crate::services::library_link::LibraryLinkOutcome::AutoAddDisabled {
            al_title,
            ..
        })
        | Some(crate::services::library_link::LibraryLinkOutcome::DetailFetchFailed {
            al_title,
            ..
        }) => Some(al_title.clone()),
        Some(
            crate::services::library_link::LibraryLinkOutcome::SeriesNotSaved { .. }
            | crate::services::library_link::LibraryLinkOutcome::SearchFailed { .. }
            | crate::services::library_link::LibraryLinkOutcome::NoMatch { .. },
        )
        | None => None,
    };
    let detail = match &link_outcome {
        Some(crate::services::library_link::LibraryLinkOutcome::AmbiguousMatch {
            al_title,
            ..
        }) => Some(format!(
            "The closest match, \"{al_title}\", may be a different series"
        )),
        Some(crate::services::library_link::LibraryLinkOutcome::AutoAddDisabled {
            al_title,
            ..
        }) => Some(format!("AL match \"{}\"; auto-add toggle is off", al_title)),
        Some(crate::services::library_link::LibraryLinkOutcome::DetailFetchFailed {
            al_title,
            ..
        }) => Some(format!(
            "Matched AL \"{}\" but detail fetch failed; will retry on next sync",
            al_title
        )),
        Some(crate::services::library_link::LibraryLinkOutcome::NoMatch { parsed_title }) => {
            Some(format!(
                "No library or AL match (parsed=\"{}\")",
                parsed_title.as_deref().unwrap_or("")
            ))
        }
        _ => None,
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "link_status": link_status,
        "series_title": series_title,
        "detail": detail,
        // The client's id (BT: info hash; SAB: nzo_id), which the Grab
        // button's Cancel deletes by. The pre-add hash means nothing to
        // SAB.
        "hash": canonical_id,
    })))
}

/// Set on `/api/torrents` when some, but not all, download clients
/// failed to list: the percent-encoded notice the Downloads page shows
/// above the rows that did load.
pub const QUEUE_WARNING_HEADER: &str = "x-ryokan-queue-warning";

#[utoipa::path(
    get,
    path = "/api/torrents",
    tag = "Downloads",
    summary = "List active torrents",
    description = "Returns the queue of every configured download client. When one client fails and another answers, the list holds what answered and the `X-Ryokan-Queue-Warning` response header carries a percent-encoded notice naming the client that failed. When no client answers the response is 502 with that notice as its body: an empty list would read as an empty queue.",
    responses(
        (status = 200, description = "Torrent list", body = Vec<crate::services::download_client::DownloadItem>),
        (status = 400, description = "Download client not configured"),
        (status = 502, description = "No download client could be reached"),
    ),
)]
pub async fn get_torrents(State(state): State<AppState>) -> Response {
    // The queue tab's own loader, so the page and its poll agree.
    let loaded = crate::handlers::downloads::load_queue(&state).await;
    if loaded.nothing_loaded {
        let status = if state.download_clients.read().await.clients.is_empty() {
            axum::http::StatusCode::BAD_REQUEST
        } else {
            axum::http::StatusCode::BAD_GATEWAY
        };
        return (status, loaded.error).into_response();
    }
    let mut response = Json(loaded.items).into_response();
    if !loaded.error.is_empty()
        && let Ok(value) = axum::http::HeaderValue::from_str(&urlencoding::encode(&loaded.error))
    {
        response.headers_mut().insert(QUEUE_WARNING_HEADER, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[tokio::test]
    async fn a_grab_with_an_info_hash_that_is_not_a_hash_is_refused() {
        // qBittorrent reads `all` as every torrent; it must never reach
        // a client or be stored. Refused before any client is resolved,
        // so the fixture needs none.
        let state = build_test_app_state(in_memory_pool().await, None);
        for bad in ["all".to_string(), "a|b".to_string(), "a".repeat(41)] {
            let res = grab_release(
                State(state.clone()),
                Json(GrabForm {
                    url: "https://nyaa.si/download/1.torrent".into(),
                    title: None,
                    info_hash: Some(bad.clone()),
                    is_batch: None,
                    indexer_id: None,
                    posted: None,
                }),
            )
            .await;
            match res {
                Err((code, msg)) => {
                    assert_eq!(code, axum::http::StatusCode::BAD_REQUEST, "{bad}");
                    assert!(msg.contains("info_hash"), "{bad}: {msg}");
                }
                Ok(_) => panic!("{bad} was accepted"),
            }
        }
    }
}

#[cfg(test)]
mod page_tests {
    //! The results page, built from an address and an answer of Nyaa's
    //! with no request made.
    use super::*;
    use crate::services::scoring::ScoreComponent;

    fn result(title: &str, score: i32) -> nyaa::SearchResult {
        nyaa::SearchResult {
            usenet: None,
            match_provenance: None,
            title: title.to_string(),
            link: "https://nyaa.si/view/1".to_string(),
            magnet: "magnet:?xt=urn:btih:abc".to_string(),
            torrent: String::new(),
            size: "1.4 GiB".to_string(),
            size_bytes: 1_503_238_553,
            seeders: 12,
            leechers: 3,
            downloads: 40,
            group: "SubsPlease".to_string(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: false,
            score,
            info_hash: "abc".to_string(),
            score_breakdown: vec![ScoreComponent {
                label: "Seeders".to_string(),
                delta: 12,
                detail: None,
            }],
            upload_date: "2026-11-30 12:34".to_string(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    fn request(pairs: &[(&str, &str)]) -> SearchRequest {
        let mut q = SearchQuery {
            query: Some("frieren".to_string()),
            ..SearchQuery::default()
        };
        for (key, value) in pairs {
            let value = value.to_string();
            match *key {
                "category" => q.category = value,
                "filter" => q.filter = value,
                "uploader" => q.uploader = value,
                "sort" => q.sort = value,
                "dir" => q.dir = value,
                "p" => q.p = value,
                other => panic!("no such part: {other}"),
            }
        }
        SearchRequest::from_query(q, SearchSort::Score).expect("a search")
    }

    fn page(
        req: &SearchRequest,
        results: Vec<nyaa::SearchResult>,
        has_next: bool,
        total: Option<i32>,
    ) -> String {
        SearchTemplate::results(
            req,
            Ok(nyaa::SearchResponse {
                results,
                page: req.page,
                has_next,
                total,
            }),
            std::collections::HashMap::new(),
            "batches_only".to_string(),
            "english".to_string(),
        )
        .render()
        .expect("search page renders")
    }

    #[test]
    fn an_address_with_no_query_is_the_empty_page_and_an_empty_query_is_a_search() {
        assert!(SearchRequest::from_query(SearchQuery::default(), SearchSort::Score).is_none());
        let everything = SearchRequest::from_query(
            SearchQuery {
                query: Some("  ".to_string()),
                ..SearchQuery::default()
            },
            SearchSort::Score,
        )
        .expect("an empty query still searches");
        assert_eq!(everything.query, "");
    }

    #[test]
    fn the_order_is_the_address_s_or_else_the_owner_s_default() {
        let q = |sort: &str| SearchQuery {
            query: Some("x".to_string()),
            sort: sort.to_string(),
            ..SearchQuery::default()
        };
        let read = |sort: &str, default| SearchRequest::from_query(q(sort), default).unwrap().sort;
        assert_eq!(read("", SearchSort::Score), SearchSort::Score);
        assert_eq!(read("", SearchSort::Date), SearchSort::Date);
        assert_eq!(read("seeders", SearchSort::Date), SearchSort::Seeders);
        // An order nobody offers is the default, not an error.
        assert_eq!(read("comments", SearchSort::Date), SearchSort::Date);
    }

    #[test]
    fn odd_values_read_as_defaults() {
        let req = request(&[
            ("category", "9_9&u=someone"),
            ("filter", "7"),
            ("p", "-3"),
            ("dir", "sideways"),
        ]);
        assert_eq!(req.category, "1_0");
        assert_eq!(req.filter, "0");
        assert_eq!(req.page, 1);
        assert!(!req.ascending);
        assert_eq!(request(&[("p", "5000")]).page, MAX_PAGE);
        // Every order runs both ways, the score included.
        assert!(request(&[("sort", "score"), ("dir", "asc")]).ascending);
        assert!(request(&[("sort", "size"), ("dir", "asc")]).ascending);
    }

    #[test]
    fn each_order_asks_nyaa_for_its_own_column() {
        let order = |sort: SearchSort, ascending| sort.order(ascending);
        assert_eq!(
            order(SearchSort::Score, false),
            nyaa::ListingOrder::BEST_SCORE
        );
        // A score's direction is the page's to apply: Nyaa is asked for
        // its newest results either way.
        assert_eq!(
            order(SearchSort::Score, true),
            nyaa::ListingOrder::BEST_SCORE
        );
        let date = order(SearchSort::Date, false);
        assert_eq!(date.sort, nyaa::ListingSort::Date);
        assert!(!date.by_score, "Upload date keeps Nyaa's order");
        let seeders = order(SearchSort::Seeders, true);
        assert_eq!(seeders.sort, nyaa::ListingSort::Seeders);
        assert!(seeders.ascending && !seeders.by_score);
        // Every order has a slug that reads back.
        for sort in SearchSort::ALL {
            assert_eq!(SearchSort::from_slug(sort.slug()), Some(sort));
        }
    }

    #[test]
    fn an_address_names_the_search_the_order_and_the_page() {
        let req = request(&[("uploader", "Subs Please"), ("category", "1_2")]);
        assert_eq!(
            req.url(SearchSort::Seeders, false, 1),
            "/search?query=frieren&category=1_2&filter=0&uploader=Subs%20Please&sort=seeders"
        );
        assert_eq!(
            req.url(SearchSort::Size, true, 3),
            "/search?query=frieren&category=1_2&filter=0&uploader=Subs%20Please&sort=size&dir=asc&p=3"
        );
        // No uploader when there is none; a score has a direction too.
        assert_eq!(
            request(&[]).url(SearchSort::Score, true, 2),
            "/search?query=frieren&category=1_0&filter=0&sort=score&dir=asc&p=2"
        );
        assert_eq!(
            request(&[]).url(SearchSort::Score, false, 1),
            "/search?query=frieren&category=1_0&filter=0&sort=score"
        );
    }

    #[test]
    fn the_results_page_keeps_the_search_s_category_filter_and_uploader() {
        let req = request(&[
            ("category", "1_2"),
            ("filter", "2"),
            ("uploader", "Subs\"Please"),
        ]);
        let html = page(&req, Vec::new(), false, None);
        assert!(html.contains(r#"<option value="1_2" selected>"#), "{html}");
        assert!(html.contains(r#"<option value="2" selected>"#), "{html}");
        assert!(!html.contains(r#"<option value="1_0" selected>"#), "{html}");
        // Escaped: an uploader name is typed text.
        assert!(html.contains(r#"value="Subs&#34;Please""#), "{html}");
        // The form is a GET, so the address states the search.
        assert!(
            html.contains(r#"<form method="get" action="/search""#),
            "{html}"
        );
    }

    #[test]
    fn best_score_ranks_the_page_and_the_other_orders_keep_nyaa_s() {
        let rows = || vec![result("low", 10), result("high", 90), result("mid", 50)];
        let order_of = |html: &str| {
            let at = |name: &str| html.find(&format!("data-name=\"{name}\"")).expect(name);
            let mut names = vec!["low", "high", "mid"];
            names.sort_by_key(|n| at(n));
            names
        };
        let by_score = page(&request(&[("sort", "score")]), rows(), false, None);
        assert_eq!(order_of(&by_score), ["high", "mid", "low"]);
        let worst_first = page(
            &request(&[("sort", "score"), ("dir", "asc")]),
            rows(),
            false,
            None,
        );
        assert_eq!(order_of(&worst_first), ["low", "mid", "high"]);
        let by_date = page(&request(&[("sort", "date")]), rows(), false, None);
        assert_eq!(order_of(&by_date), ["low", "high", "mid"]);
    }

    #[test]
    fn the_sort_menu_marks_the_order_in_force_and_a_second_pick_turns_it() {
        let html = page(
            &request(&[("sort", "seeders")]),
            vec![result("a", 1)],
            false,
            None,
        )
        .replace("&#38;", "&amp;");
        let base = "/search?query=frieren&amp;category=1_0&amp;filter=0";
        // The order in force: marked, says which way it runs, and a
        // pick of it turns it around.
        assert!(
            html.contains(&format!(
                r#"<a class="dropdown-item active" href="{base}&amp;sort=seeders&amp;dir=asc" aria-current="true">Seeders<span class="dropdown-item-hint">Desc</span></a>"#
            )),
            "{html}"
        );
        // Another order starts at its better end: the newest upload,
        // the best score and the most downloads first (descending)...
        assert!(
            html.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=date">Upload date</a>"#
            )),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=downloads">Downloads</a>"#
            )),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=score" title="Ranks each page of Nyaa's newest results by score">Best score</a>"#
            )) || html.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=score" title="Ranks each page of Nyaa&#39;s newest results by score">Best score</a>"#
            )),
            "{html}"
        );
        // ...and the fewest leechers and the smallest size first
        // (ascending).
        assert!(
            html.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=leechers&amp;dir=asc">Leechers</a>"#
            )),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=size&amp;dir=asc">Size</a>"#
            )),
            "{html}"
        );
        // From another order, seeders start with the most.
        let from_date = page(
            &request(&[("sort", "date")]),
            vec![result("a", 1)],
            false,
            None,
        )
        .replace("&#38;", "&amp;");
        assert!(
            from_date.contains(&format!(
                r#"<a class="dropdown-item" href="{base}&amp;sort=seeders">Seeders</a>"#
            )),
            "{from_date}"
        );
        // Ascending, it says so and a pick goes back.
        let ascending = page(
            &request(&[("sort", "seeders"), ("dir", "asc")]),
            vec![result("a", 1)],
            false,
            None,
        )
        .replace("&#38;", "&amp;");
        assert!(
            ascending.contains(&format!(
                r#"href="{base}&amp;sort=seeders" aria-current="true">Seeders<span class="dropdown-item-hint">Asc</span>"#
            )),
            "{ascending}"
        );
        // A new search keeps the order: it is in the form.
        assert!(
            ascending.contains(
                r#"<input type="hidden" name="sort" value="seeders"><input type="hidden" name="dir" value="asc">"#
            ),
            "{ascending}"
        );
        assert!(
            html.contains(r#"<input type="hidden" name="sort" value="seeders">"#)
                && !html.contains(r#"name="dir""#),
            "{html}"
        );
    }

    #[test]
    fn a_column_heading_sorts_by_its_column_and_a_second_click_flips_it() {
        let html = page(
            &request(&[("sort", "seeders")]),
            vec![result("a", 1)],
            false,
            None,
        )
        .replace("&#38;", "&amp;");
        let base = "/search?query=frieren&amp;category=1_0&amp;filter=0";
        // The column in force: its arrow, and a link that flips it.
        assert!(
            html.contains(&format!(
                r#"class="col-seed sortable sort-desc" aria-sort="descending"><a href="{base}&amp;sort=seeders&amp;dir=asc""#
            )),
            "{html}"
        );
        // Another column: no arrow, and a first click starts at its
        // better end: the smallest size, the newest date.
        assert!(
            html.contains(&format!(
                r#"class="col-size sortable" aria-sort="none"><a href="{base}&amp;sort=size&amp;dir=asc""#
            )),
            "{html}"
        );
        assert!(
            html.contains(&format!(
                r#"class="col-date sortable" aria-sort="none"><a href="{base}&amp;sort=date"><"#
            )),
            "{html}"
        );
        // The score is a heading like the rest, and turns around too.
        let by_score = page(
            &request(&[("sort", "score")]),
            vec![result("a", 1)],
            false,
            None,
        )
        .replace("&#38;", "&amp;");
        assert!(
            by_score.contains(&format!(
                r#"class="col-score sortable sort-desc" aria-sort="descending"><a href="{base}&amp;sort=score&amp;dir=asc""#
            )),
            "{by_score}"
        );
        // The name is not a thing Nyaa sorts by.
        assert!(html.contains(r#"<th class="col-name">Name</th>"#), "{html}");
    }

    #[test]
    fn the_range_line_says_which_results_these_are() {
        assert_eq!(
            range_label(1, 75, Some(1000), true),
            "Results 1 to 75 of 1,000"
        );
        assert_eq!(
            range_label(2, 75, Some(1000), true),
            "Results 76 to 150 of 1,000"
        );
        assert_eq!(
            range_label(14, 25, Some(1000), false),
            "Results 976 to 1,000 of 1,000"
        );
        // The whole search on one page: no "of".
        assert_eq!(range_label(1, 12, Some(12), false), "12 results");
        assert_eq!(range_label(1, 1, None, false), "1 result");
        // No total on Nyaa's page (its front page gives none): a page
        // with more after it does not pass itself off as the lot.
        assert_eq!(range_label(1, 75, None, true), "Results 1 to 75");
        assert_eq!(range_label(3, 75, None, false), "Results 151 to 225");
        assert_eq!(range_label(1, 40, None, false), "40 results");
    }

    fn pager_numbers(pager: &Pager) -> String {
        pager
            .links
            .iter()
            .map(|l| {
                if l.gap {
                    "..".to_string()
                } else if l.current {
                    format!("[{}]", l.number)
                } else {
                    l.number.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn page_links_are_the_ones_nyaa_shows() {
        let at = |p: &str, has_next, total| {
            Pager::new(&request(&[("p", p)]), has_next, total).map(|p| pager_numbers(&p))
        };
        // A search of 1,000 results, 14 pages. Each line is what
        // nyaa.si shows on that page of the same search.
        let search = |p: &str| at(p, true, Some(1000)).expect("a pager");
        assert_eq!(search("1"), "[1] 2 3 4 5 .. 13 14");
        assert_eq!(search("2"), "1 [2] 3 4 5 .. 13 14");
        assert_eq!(search("4"), "1 2 3 [4] 5 6 .. 13 14");
        // A gap of one page is still a gap.
        assert_eq!(search("6"), "1 2 .. 4 5 [6] 7 8 .. 13 14");
        assert_eq!(search("7"), "1 2 .. 5 6 [7] 8 9 .. 13 14");
        assert_eq!(search("9"), "1 2 .. 7 8 [9] 10 11 .. 13 14");
        assert_eq!(search("11"), "1 2 .. 9 10 [11] 12 13 14");
        assert_eq!(search("14"), "1 2 .. 10 11 12 13 [14]");
        // A short search: every page.
        assert_eq!(at("2", true, Some(200)).as_deref(), Some("1 [2] 3"));
        // One page of results: nothing to link.
        assert_eq!(at("1", false, Some(40)), None);
        assert_eq!(at("1", false, None), None);
        // No total (Nyaa's front page): the first two, six before this
        // page and five after it, as on nyaa.si.
        let listing = |p: &str| at(p, true, None).expect("a pager");
        assert_eq!(listing("1"), "[1] 2 3 4 5 6");
        assert_eq!(listing("2"), "1 [2] 3 4 5 6 7");
        assert_eq!(listing("5"), "1 2 3 4 [5] 6 7 8 9 10");
        assert_eq!(listing("12"), "1 2 .. 6 7 8 9 10 11 [12] 13 14 15 16 17");
        assert_eq!(
            listing("50"),
            "1 2 .. 44 45 46 47 48 49 [50] 51 52 53 54 55"
        );
        // Nyaa stops at page 100.
        assert_eq!(listing("100"), "1 2 .. 94 95 96 97 98 99 [100]");
        assert_eq!(listing("97"), "1 2 .. 91 92 93 94 95 96 [97] 98 99 100");
        // The last page of a listing with no total: nothing after it.
        assert_eq!(at("3", false, None).as_deref(), Some("1 2 [3]"));
    }

    #[test]
    fn previous_and_next_keep_the_order_and_stop_at_the_ends() {
        let req = request(&[("sort", "size"), ("dir", "asc"), ("p", "2")]);
        let pager = Pager::new(&req, true, Some(1000)).expect("a pager");
        assert_eq!(
            pager.prev.as_deref(),
            Some("/search?query=frieren&category=1_0&filter=0&sort=size&dir=asc")
        );
        assert_eq!(
            pager.next.as_deref(),
            Some("/search?query=frieren&category=1_0&filter=0&sort=size&dir=asc&p=3")
        );
        let last = Pager::new(&request(&[("p", "14")]), true, Some(1000)).expect("a pager");
        assert!(
            last.next.is_none(),
            "the total outranks the page's own Next link"
        );
        let first = Pager::new(&request(&[]), true, Some(1000)).expect("a pager");
        assert!(first.prev.is_none());
    }

    #[test]
    fn a_row_and_its_card_carry_what_the_grab_and_the_stylesheet_read() {
        let html = page(
            &request(&[]),
            vec![
                result("[Group] Show - 01", 72),
                result("[Group] Show - 02", 72),
            ],
            false,
            None,
        );
        assert_eq!(html.matches("<tr class=").count(), 2);
        assert_eq!(html.matches("class=\"result-card ").count(), 2);
        // What the Grab button reads off its row.
        for attr in [
            "data-score=\"72\"",
            "data-seeders=\"12\"",
            "data-info-hash=\"abc\"",
        ] {
            assert!(html.contains(attr), "row lacks {attr}");
        }
        // The date alone in the cell, the full time on hover.
        assert!(html.contains("title=\"2026-11-30 12:34 UTC\">2026-11-30<"));
        // The score with its breakdown, and the batch tag.
        assert!(html.contains("score-badge score-high"));
        assert!(html.contains("sc-delta-pos"));
        assert!(html.contains("tag-batch"));
        // A Grab button carrying the magnet, in the row and in the card.
        assert_eq!(
            html.matches("data-grab-url=\"magnet:?xt=urn:btih:abc\"")
                .count(),
            4
        );
    }

    #[test]
    fn a_search_for_nothing_is_the_newest_uploads_whatever_the_default() {
        let empty = |sort: &str, default| {
            SearchRequest::from_query(
                SearchQuery {
                    query: Some(String::new()),
                    sort: sort.to_string(),
                    ..SearchQuery::default()
                },
                default,
            )
            .unwrap()
            .sort
        };
        // Nyaa's front page: by upload date, not ranked by score.
        assert_eq!(empty("", SearchSort::Score), SearchSort::Date);
        assert_eq!(empty("", SearchSort::Seeders), SearchSort::Date);
        // An order named in the address still wins.
        assert_eq!(empty("seeders", SearchSort::Score), SearchSort::Seeders);
        assert_eq!(empty("score", SearchSort::Date), SearchSort::Score);
    }

    #[test]
    fn a_result_shows_its_group_resolution_and_source_as_plain_tags() {
        let mut bd = result("[Group] Show (BD 1080p)", 50);
        bd.source = "BluRay".to_string();
        let html = page(&request(&[]), vec![bd], false, None);
        for tag in ["SubsPlease", "1080p", "BD"] {
            assert!(
                html.contains(&format!("<span class=\"tag tag-res\">{tag}</span>")),
                "no plain {tag} tag: {html}"
            );
        }
        // The group has no color of its own.
        assert!(!html.contains("tag-group\""), "{html}");
    }

    #[test]
    fn the_source_tag_names_a_remux_and_a_disc_image() {
        let tag = |source: &str, remux, bdmv| {
            let mut r = result("x", 1);
            r.source = source.to_string();
            r.is_remux = remux;
            r.is_bdmv = bdmv;
            r.source_tag()
        };
        assert_eq!(tag("BluRay", false, false), "BD");
        assert_eq!(tag("BluRay", true, false), "BD Remux");
        assert_eq!(tag("BluRay", false, true), "BDMV");
        assert_eq!(tag("Web", false, false), "WEB");
        assert_eq!(tag("", false, false), "");
    }

    #[test]
    fn a_release_the_library_already_took_says_so_on_its_row_and_card() {
        let mut taken = result("taken", 50);
        taken.info_hash = "ABCDEF".to_string();
        let mut fresh = result("fresh", 40);
        fresh.info_hash = "123456".to_string();
        let req = request(&[]);
        let render = |state: &str| {
            SearchTemplate::results(
                &req,
                Ok(nyaa::SearchResponse {
                    results: vec![taken.clone(), fresh.clone()],
                    page: 1,
                    has_next: false,
                    total: None,
                }),
                // Keyed in lower case, as `states_for_hashes` answers.
                std::collections::HashMap::from([("abcdef".to_string(), state.to_string())]),
                "batches_only".to_string(),
                "english".to_string(),
            )
            .render()
            .expect("search page renders")
        };
        // On its way: the tag, and the state search.js turns into Cancel.
        let pending = render("pending");
        assert_eq!(pending.matches("data-grab-state=\"pending\"").count(), 2);
        assert_eq!(pending.matches("data-grab-mark>GRABBED</span>").count(), 2);
        assert!(pending.contains("class=\"tag tag-yours\""), "{pending}");
        // In the library, and on the blocklist.
        assert_eq!(
            render("imported")
                .matches("data-grab-mark>IMPORTED</span>")
                .count(),
            2
        );
        let blocked = render("failed");
        assert_eq!(
            blocked.matches("data-grab-mark>BLOCKLISTED</span>").count(),
            2
        );
        assert!(blocked.contains("tag-blocklisted"), "{blocked}");
        // A state the page has no word for marks nothing.
        assert!(!render("removed").contains("data-grab-mark"));
    }

    #[test]
    fn a_release_title_is_escaped_and_a_script_link_is_dropped() {
        let mut bad = result("<img src=x onerror=alert(1)>", 1);
        bad.link = "javascript:alert(1)".to_string();
        let html = page(&request(&[]), vec![bad], false, None);
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("&#60;img") || html.contains("&lt;img"));
        assert!(!html.contains("javascript:"));
    }

    #[test]
    fn a_search_nyaa_did_not_answer_says_so_and_offers_no_pages() {
        let req = request(&[("p", "2")]);
        let html = SearchTemplate::results(
            &req,
            Err("Nyaa request failed: HTTP 429".to_string()),
            std::collections::HashMap::new(),
            "batches_only".to_string(),
            "english".to_string(),
        )
        .render()
        .expect("search page renders");
        assert!(html.contains("Nyaa could not be searched"), "{html}");
        assert!(!html.contains("results-table"), "{html}");
    }

    /// An address is never a 400, a repeated key included. Read through
    /// the handler's own extractor.
    #[test]
    fn a_repeated_key_is_read_once_and_never_refused() {
        let uri: axum::http::Uri = "/search?query=a&query=b&p=2&p=9&junk=1&sort=size"
            .parse()
            .unwrap();
        let Query(pairs) =
            Query::<Vec<(String, String)>>::try_from_uri(&uri).expect("pairs always read");
        let q = SearchQuery::from_pairs(pairs);
        assert_eq!(q.query.as_deref(), Some("a"));
        assert_eq!(q.p, "2");
        assert_eq!(q.sort, "size");
        let req = SearchRequest::from_query(q, SearchSort::Score).expect("a search");
        assert_eq!((req.page, req.sort), (2, SearchSort::Size));

        // No query at all is still the blank page, not a search.
        let uri: axum::http::Uri = "/search?p=3".parse().unwrap();
        let Query(pairs) = Query::<Vec<(String, String)>>::try_from_uri(&uri).unwrap();
        assert!(
            SearchRequest::from_query(SearchQuery::from_pairs(pairs), SearchSort::Score).is_none()
        );
    }

    /// A page past the last one says which page it is and links to the
    /// first. An empty first page keeps the "No results" wording.
    #[test]
    fn a_page_past_the_end_links_back_to_the_first() {
        let req = request(&[("p", "40"), ("sort", "size")]);
        let html = page(&req, Vec::new(), false, None);
        assert!(html.contains("Nothing on page 40"), "{html}");
        // The address as the page escapes it into the attribute.
        let (before, _) = html
            .split_once(r#"">Back to the first page</a>"#)
            .expect("the link back");
        let href = before.rsplit_once(r#"<a href=""#).expect("its href").1;
        assert_eq!(
            href.replace("&#38;", "&").replace("&amp;", "&"),
            req.url(req.sort, req.ascending, 1)
        );
        assert!(!html.contains("Try a shorter query"), "{html}");

        let first = request(&[]);
        let html = page(&first, Vec::new(), false, None);
        assert!(html.contains("No results for"), "{html}");
        assert!(!html.contains("Back to the first page"), "{html}");
    }
}
