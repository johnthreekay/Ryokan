//! iCal calendar feed (issue #115).
//!
//! `GET /api/calendar.ics` — returns an iCalendar 2.0 document
//! covering the next N days of upcoming episodes (default 30) for
//! the user's library. Subscribed by Google Calendar / Apple
//! Calendar / Thunderbird via the per-key URL surfaced in the
//! Settings → Calendar panel.
//!
//! Auth: `calendar`-scoped API key (`require_calendar_scope`
//! middleware in `handlers::scoped_auth`). Calendar subscribers
//! can't carry cookies, which is why the scoped-key system in
//! #114 had to land first.
//!
//! ## Output shape
//!
//! Hand-rolled iCalendar 2.0 text (no `ics`-crate dependency —
//! the format is small and the round-trip we care about is just
//! "RFC-5545 compatible enough for Google + Apple + Thunderbird").
//!
//! Per VEVENT, after Sonarr's feed (`CalendarFeedController`):
//! - `SUMMARY`: `<series> - <NN> - <episode title>`, the title left
//!   out when no provider has one. No season: each anime "season" is
//!   its own series in Ryokan with its own E1..EN numbering, so a
//!   hardcoded `S01` would read as wrong when the title already names
//!   the season ("Re:Zero ... 4th Season - 1x07").
//! - `DTSTART` / `DTEND`: from `airing_at` + `duration_minutes`, or
//!   the day alone (`VALUE=DATE`) with `allDayEvents`.
//! - `UID`: `ryokan-<series_id>-<episode>@ryokan.local` — stable
//!   across feed fetches so calendar clients dedupe.
//! - `STATUS`: `CONFIRMED` once the episode is downloaded, `TENTATIVE`
//!   until then, which calendar apps draw apart. (It used to go by
//!   how far off the episode was.)
//! - `DESCRIPTION`: the episode's state in words. Sonarr puts the
//!   episode's overview there; no provider Ryokan reads has one.
//! - `CATEGORIES`: the series' format (`TV`, `MOVIE`), where Sonarr
//!   has the network.
//! - `URL`: deep link back to `/series/{id}` on the request's host
//!   (best-effort; falls back to a relative URL if the host can't
//!   be resolved).
//!
//! The options are Sonarr's too (`pastDays`, `futureDays`,
//! `unmonitored`, and its `premieresOnly` and `asAllDay` under the
//! names `seriesPremieresOnly` and `allDayEvents`), read by
//! [`IcalQuery`].
//! Its `tags` has nothing to select here: Ryokan's series have none.
//!
//! ## Caching
//!
//! Server-side: the calendar reader joins against the local
//! `episode_airings` table, kept fresh by the 12h `airing_refresh`
//! supervised task — no per-request AL fetch, no in-process cache.
//! HTTP-side: `Cache-Control: private, max-age=600` + an `ETag`
//! hashed over what each event is drawn from, so calendar clients
//! honor conditional GETs for free.
//! `private`, not `public`: the feed is authorized by the key in its
//! URL, so a shared cache (a caching proxy) must not keep a copy. The
//! 304 carries the same value, since a 304's headers replace the
//! client's stored ones and the site-wide `no-store` default would
//! otherwise land there.

use askama::Template;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use axum_htmx::HxTarget;
use serde::{Deserialize, Serialize};
use time::{Date, SignedDuration};

use crate::AppState;
use crate::handlers::library::reconcile::populate_series_cover_urls;
use crate::models::config;
use crate::services::calendar::{self, DEFAULT_FORWARD_DAYS, EpisodeState, UpcomingEpisode};
use crate::services::datetime;

/// The iCal feed's `Cache-Control`, on both the 200 and the 304.
const ICAL_CACHE_CONTROL: &str = "private, max-age=600";

/// The cookie the page's script keeps the browser's distance from UTC
/// in, as minutes east (`-360` for US Central in winter). The server
/// has no other way to know where a day begins for the person looking,
/// and a day in UTC put a Saturday evening's episode under Sunday for
/// anyone west of Greenwich. It is the offset of the moment the page
/// was opened, used for every day shown: across a clock change an
/// episode that airs within an hour of midnight can sit a day off.
const TZ_COOKIE: &str = "ryokan_tz";

/// Offsets a real zone has: UTC-12:00 to UTC+14:00.
const TZ_MINUTES: std::ops::RangeInclusive<i64> = -12 * 60..=14 * 60;

/// The years a calendar page can be asked for. Airings are kept for a
/// year back and fetched three months ahead, so nothing is lost, and
/// date arithmetic at the edges of what `time::Date` holds can't panic.
const YEARS: std::ops::RangeInclusive<i32> = 1970..=2200;

const DAY: i64 = 86_400;

/// Minutes east of UTC from the page's cookie; 0 when it is missing or
/// not an offset.
fn tz_minutes(headers: &HeaderMap) -> i64 {
    crate::handlers::auth::cookie_value(headers, TZ_COOKIE)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|m| TZ_MINUTES.contains(m))
        .unwrap_or(0)
}

/// Unix seconds of a date's UTC midnight.
fn utc_midnight(d: Date) -> i64 {
    d.midnight().as_utc().unix_timestamp()
}

fn sunday_on_or_before(d: Date) -> Date {
    d - SignedDuration::days(i64::from(d.weekday().number_days_from_sunday()))
}

fn first_of_month(d: Date) -> Date {
    d.replace_day(1).expect("every month has a first day")
}

fn last_of_month(d: Date) -> Date {
    d.replace_day(d.month().length(d.year()))
        .expect("a month's length is one of its days")
}

/// What one page of the calendar shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Week,
    Month,
}

impl View {
    fn as_str(self) -> &'static str {
        match self {
            View::Week => "week",
            View::Month => "month",
        }
    }

    /// `?view=`, or the `?range=` the page took before it had views
    /// (`this_week`, `next_week`, `month`), which old bookmarks carry.
    fn from_query(view: Option<&str>, range: Option<&str>) -> Self {
        match (view, range) {
            (Some("month"), _) | (None, Some("month")) => View::Month,
            _ => View::Week,
        }
    }
}

/// How the days of a page are laid out: seven across, or one under
/// another. A page too narrow for seven columns is a list whatever
/// this says (`pages/calendar.css`); this is the list asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Layout {
    #[default]
    Grid,
    List,
}

impl Layout {
    fn as_str(self) -> &'static str {
        match self {
            Layout::Grid => "grid",
            Layout::List => "list",
        }
    }

    /// The word the View menu shows on the row in force.
    fn label(self) -> &'static str {
        match self {
            Layout::Grid => "Grid",
            Layout::List => "List",
        }
    }

    fn from_query(layout: Option<&str>) -> Self {
        match layout {
            Some("list") => Layout::List,
            _ => Layout::Grid,
        }
    }

    fn other(self) -> Self {
        match self {
            Layout::Grid => Layout::List,
            Layout::List => Layout::Grid,
        }
    }
}

/// The choices an address carries beside its days, which every link on
/// the page keeps unless it is the one that changes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Shown {
    monitored_only: bool,
    layout: Layout,
}

/// The days one page shows: whole weeks, Sunday first. A week is its
/// seven days; a month is the weeks its days fall in, so the grid is a
/// rectangle of four to six rows with the neighboring months' days at
/// its corners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    view: View,
    /// The first day of what was asked for: the week's Sunday, or the
    /// first of the month. It is the date the page's address carries.
    anchor: Date,
    /// The grid's first day (the anchor, or the Sunday before the
    /// first of the month).
    first: Date,
    weeks: u8,
}

impl Span {
    /// The page of `view` that holds `day`.
    fn holding(view: View, day: Date) -> Self {
        match view {
            View::Week => {
                let first = sunday_on_or_before(day);
                Span {
                    view,
                    anchor: first,
                    first,
                    weeks: 1,
                }
            }
            View::Month => {
                let anchor = first_of_month(day);
                let first = sunday_on_or_before(anchor);
                let days = (last_of_month(day) - first).whole_days() + 1;
                Span {
                    view,
                    anchor,
                    first,
                    weeks: u8::try_from((days + 6) / 7).unwrap_or(6),
                }
            }
        }
    }

    fn days(&self) -> i64 {
        i64::from(self.weeks) * 7
    }

    fn last(&self) -> Date {
        self.first + SignedDuration::days(self.days() - 1)
    }

    /// Whether `day` is one of the days asked for. A month's grid also
    /// draws a few days of the months beside it; those are not it.
    fn holds(&self, day: Date) -> bool {
        match self.view {
            View::Week => (self.first..=self.last()).contains(&day),
            View::Month => (day.year(), day.month()) == (self.anchor.year(), self.anchor.month()),
        }
    }

    /// The page before this one, or after it.
    fn step(&self, forward: bool) -> Self {
        let day = match (self.view, forward) {
            (View::Week, true) => self.anchor + SignedDuration::days(7),
            (View::Week, false) => self.anchor - SignedDuration::days(7),
            (View::Month, true) => last_of_month(self.anchor) + SignedDuration::days(1),
            (View::Month, false) => self.anchor - SignedDuration::days(1),
        };
        Span::holding(self.view, day)
    }

    /// The same stretch of time in the other view. A page that holds
    /// today goes to today's week or month. Otherwise a month opens at
    /// its first week, and a week opens the month most of it is in
    /// (its Wednesday's).
    fn in_view(&self, view: View, today: Date) -> Self {
        if view == self.view {
            return *self;
        }
        let day = if self.holds(today) {
            today
        } else {
            match self.view {
                View::Week => self.first + SignedDuration::days(3),
                View::Month => self.anchor,
            }
        };
        Span::holding(view, day)
    }

    /// `December 2026`, or `Dec 6 – 12, 2026` for a week.
    fn title(&self) -> String {
        match self.view {
            View::Week => datetime::day_span_label(self.first, self.last()),
            View::Month => datetime::month_label(self.anchor),
        }
    }

    /// The page's address. One that holds today carries no date, so
    /// the address means "now" and a bookmark of it stays current.
    fn url(&self, today: Date, shown: Shown) -> String {
        let mut url = format!("/calendar?view={}", self.view.as_str());
        if shown.layout == Layout::List {
            url.push_str("&layout=list");
        }
        if !self.holds(today) {
            url.push_str("&date=");
            url.push_str(&datetime::format_date(self.anchor));
        }
        if shown.monitored_only {
            url.push_str("&monitored=true");
        }
        url
    }
}

#[derive(Debug, Deserialize)]
pub struct CalendarPageQuery {
    /// `week` (the default) or `month`.
    #[serde(default)]
    pub view: Option<String>,
    /// `list` for the days one under another on a window of any
    /// width; anything else is the grid.
    #[serde(default)]
    pub layout: Option<String>,
    /// Any day of the week or month to show, as `2026-12-10`. Without
    /// it the page shows today's.
    #[serde(default)]
    pub date: Option<String>,
    /// `?monitored=true` filters to only monitored series. Default
    /// off — surfaces every airing series.
    #[serde(default)]
    pub monitored: Option<bool>,
    /// What the page took before it had views: `this_week`,
    /// `next_week` or `month`. Read so an old bookmark still opens.
    #[serde(default)]
    pub range: Option<String>,
}

#[derive(Template)]
#[template(path = "calendar.html")]
struct CalendarPageTemplate {
    page: String,
    title_language: String,
    cal: CalendarView,
    /// Always false here: the page holds the toolbar's pieces where
    /// they stand. See [`CalendarSwapTemplate`].
    oob: bool,
    /// Calendar-scoped API keys for the Subscribe section. Filtered
    /// to enabled keys with the `calendar` or `admin` scope so
    /// users only see ones that'd actually authorize the feed.
    calendar_keys: Vec<CalendarKeyOption>,
}

/// What a press on a toolbar button gets: the grid, and the toolbar's
/// pieces (the arrows and the heading, the view buttons) marked to be
/// swapped in where they stand, since their addresses and states are
/// the new page's.
#[derive(Template)]
#[template(path = "partials/calendar/swap.html")]
struct CalendarSwapTemplate {
    cal: CalendarView,
    oob: bool,
}

/// One episode on the calendar.
#[derive(Debug, Clone, Serialize)]
pub struct EpisodeView {
    pub series_id: i64,
    pub series_title: String,
    pub cover_url: String,
    pub episode: i32,
    /// Unix epoch seconds (UTC). The page's script writes the time of
    /// day from it in the browser's own format.
    pub airing_at: i64,
    /// What the episode is right now, as the last word of its class
    /// (`is-on-air`) and in words for its tooltip. See
    /// `calendar::EpisodeState`.
    pub state: &'static str,
    pub state_label: &'static str,
    /// Lowercase concatenation of every title variant (romaji +
    /// english + native + db-stored) so the page's series-name
    /// search input matches against any of them, not just the
    /// resolved `title_language` form. Server-precomputed once.
    pub search_haystack: String,
}

#[derive(Debug, Clone, Serialize)]
struct CalendarKeyOption {
    id: i64,
    name: String,
}

/// One day of the grid.
#[derive(Debug, Clone, Serialize, Default)]
pub struct DayCell {
    /// `2026-12-10`.
    pub date: String,
    /// The day of the month.
    pub day: u8,
    /// `Dec` on the first of a month, where the grid says which month
    /// begins; empty on every other day.
    pub month: String,
    /// `Thursday, Dec 10`: the day's name where the calendar is a list.
    pub name: String,
    pub is_today: bool,
    /// False for the days a month's grid shows of the months beside it.
    pub in_view: bool,
    /// Episodes airing on this day, in airing-time order.
    pub episodes: Vec<EpisodeView>,
}

/// One row of the toolbar's View menu, the library's Sort menu in
/// shape: a link to the same stretch of time in that view. The row of
/// the view in force links to its other layout instead, and says the
/// one it is in now, so picking it again turns a grid into a list and
/// a list back into a grid.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ViewLink {
    /// `week` or `month`.
    pub view: &'static str,
    pub label: &'static str,
    pub href: String,
    /// The view in force now.
    pub active: bool,
    /// `Grid` or `List` on the row in force, nothing on the other.
    pub hint: &'static str,
}

/// Everything the page's templates draw.
#[derive(Debug, Clone, Serialize, Default)]
pub struct CalendarView {
    /// `week` or `month`.
    pub view: &'static str,
    /// `December 2026`, or `Dec 6 – 12, 2026`.
    pub title: String,
    pub prev_url: String,
    pub next_url: String,
    pub today_url: String,
    /// The View menu's rows: Week and Month. See [`ViewLink`].
    pub view_links: Vec<ViewLink>,
    /// `grid` or `list`: the layout asked for.
    pub layout: &'static str,
    /// This page with Monitored only turned the other way.
    pub monitored_url: String,
    pub monitored_only: bool,
    /// The offset the days were cut at, for the script to compare with
    /// the browser's.
    pub tz_minutes: i64,
    /// Rows of seven: one for a week, four to six for a month.
    pub weeks: u8,
    pub days: Vec<DayCell>,
    /// Episodes on the days asked for.
    pub total: usize,
    /// True when the library has no series the schedule covers, which
    /// changes what an empty page says.
    pub library_is_empty: bool,
}

/// The first day of the page a request asks for: `?date=` when it is a
/// date the calendar can show, else today, and a week on for the old
/// `range=next_week`.
fn asked_day(params: &CalendarPageQuery, today: Date) -> Date {
    let day = params
        .date
        .as_deref()
        .and_then(datetime::parse_date)
        .filter(|d| YEARS.contains(&d.year()))
        .unwrap_or(today);
    let next_week = params.view.is_none()
        && params.date.is_none()
        && matches!(params.range.as_deref(), Some("next_week" | "next-week"));
    if next_week {
        day + SignedDuration::days(7)
    } else {
        day
    }
}

/// Lay `episodes` (in airing order) out on the days of `span`. A day
/// begins at midnight `tz_secs` east of UTC.
fn build_view(
    span: Span,
    today: Date,
    tz_secs: i64,
    shown: Shown,
    episodes: Vec<EpisodeView>,
) -> CalendarView {
    let start = utc_midnight(span.first) - tz_secs;
    let mut days: Vec<DayCell> = (0..span.days())
        .map(|i| {
            let date = span.first + SignedDuration::days(i);
            DayCell {
                date: datetime::format_date(date),
                day: date.day(),
                month: if date.day() == 1 {
                    datetime::month_short(date)
                } else {
                    String::new()
                },
                name: datetime::day_label(date),
                is_today: date == today,
                in_view: span.holds(date),
                episodes: Vec::new(),
            }
        })
        .collect();

    let mut total = 0;
    for ep in episodes {
        let index = (ep.airing_at - start).div_euclid(DAY);
        let Some(cell) = usize::try_from(index).ok().and_then(|i| days.get_mut(i)) else {
            continue;
        };
        if cell.in_view {
            total += 1;
        }
        cell.episodes.push(ep);
    }

    let view_links = [(View::Week, "Week"), (View::Month, "Month")]
        .into_iter()
        .map(|(view, label)| {
            let active = view == span.view;
            // The row in force leads to this page's other layout; the
            // other row to the same stretch of time, laid out as now.
            let to = if active {
                Shown {
                    layout: shown.layout.other(),
                    ..shown
                }
            } else {
                shown
            };
            ViewLink {
                view: view.as_str(),
                label,
                href: span.in_view(view, today).url(today, to),
                active,
                hint: if active { shown.layout.label() } else { "" },
            }
        })
        .collect();
    CalendarView {
        view: span.view.as_str(),
        title: span.title(),
        prev_url: span.step(false).url(today, shown),
        next_url: span.step(true).url(today, shown),
        today_url: Span::holding(span.view, today).url(today, shown),
        view_links,
        layout: shown.layout.as_str(),
        monitored_url: span.url(
            today,
            Shown {
                monitored_only: !shown.monitored_only,
                ..shown
            },
        ),
        monitored_only: shown.monitored_only,
        tz_minutes: tz_secs / 60,
        weeks: span.weeks,
        days,
        total,
        library_is_empty: false,
    }
}

/// `GET /calendar` — the in-app calendar page. Cookie-auth gated
/// (sits inside the `protected_routes` group).
///
/// The address says what is shown: `view` (week or month), `layout`
/// (`list`, or the grid), `date` (any day of it; none means today's)
/// and `monitored`. The toolbar's
/// buttons are links to such addresses that swap `#calendar-grid`, and
/// a request with that target gets the grid plus the toolbar's pieces
/// out of band (`partials/calendar/swap.html`). Everything else gets
/// the whole page: a plain load, a boosted one from the sidebar, and
/// htmx's reload on Back and Forward, which is also an htmx request
/// that is not boosted.
pub async fn page(
    State(state): State<AppState>,
    HxTarget(target): HxTarget,
    headers: HeaderMap,
    Query(params): Query<CalendarPageQuery>,
) -> Html<String> {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let monitored_only = params.monitored.unwrap_or(false);

    let tz_secs = tz_minutes(&headers) * 60;
    let now = datetime::now_unix();
    let today = datetime::from_unix(now + tz_secs).map_or_else(datetime::today, |at| at.date());
    let view = View::from_query(params.view.as_deref(), params.range.as_deref());
    let span = Span::holding(view, asked_day(&params, today));

    let from = utc_midnight(span.first) - tz_secs;
    let to = from + span.days() * DAY;
    let mut episodes = calendar::fetch_upcoming(&state.db, &cfg, from, to, monitored_only, now)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|e| EpisodeView {
            series_id: e.series_id,
            series_title: e.series_title,
            cover_url: e.cover_url,
            episode: e.episode,
            airing_at: e.airing_at,
            state: e.state.slug(),
            state_label: e.state.label(),
            search_haystack: e.search_haystack,
        })
        .collect::<Vec<_>>();
    // The cached copy of each cover where there is one, as the library
    // shows it, rather than AniList's image host.
    populate_series_cover_urls(
        &state.db,
        &mut episodes,
        |e| e.series_id,
        |e, url| e.cover_url = url,
    )
    .await;

    let shown = Shown {
        monitored_only,
        layout: Layout::from_query(params.layout.as_deref()),
    };
    let mut cal = build_view(span, today, tz_secs, shown, episodes);
    cal.library_is_empty = library_has_no_positive_al_series(&state.db).await;

    if targets_grid(target.as_deref()) {
        let partial = CalendarSwapTemplate { cal, oob: true };
        return Html(partial.render().unwrap_or_default());
    }

    let calendar_keys = collect_calendar_keys(&state.db).await;
    let tmpl = CalendarPageTemplate {
        page: "calendar".to_string(),
        title_language: cfg.title_language.clone(),
        cal,
        oob: false,
        calendar_keys,
    };
    Html(tmpl.render().unwrap_or_default())
}

/// Whether a request's `HX-Target` names the grid. htmx 4 sends the
/// element's tag with its id (`div#calendar-grid`); htmx 2 sent the id
/// alone.
fn targets_grid(target: Option<&str>) -> bool {
    target.is_some_and(|t| t.rsplit('#').next() == Some("calendar-grid"))
}

async fn library_has_no_positive_al_series(db: &sqlx::SqlitePool) -> bool {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE anilist_id > 0")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    count == 0
}

/// The keys the iCal dialog may write into a feed address: enabled, with
/// the `calendar` scope, and not `admin`. The feed itself still answers
/// an admin key, but the dialog never hands one out: a feed address is
/// stored by a calendar service and passed around, and an admin key
/// also opens `POST /api/library/add`. It listed admin keys too, newest
/// first, so the address could carry one with a calendar key right
/// beside it. With no calendar key the dialog says to make one.
async fn collect_calendar_keys(db: &sqlx::SqlitePool) -> Vec<CalendarKeyOption> {
    let keys = crate::models::api_key::list(db).await.unwrap_or_default();
    keys.into_iter()
        .filter(|k| {
            k.enabled
                && k.scopes.iter().any(|s| s == "calendar")
                && !k.scopes.iter().any(|s| s == "admin")
        })
        .map(|k| CalendarKeyOption {
            id: k.id,
            name: k.name,
        })
        .collect()
}

/// Query string for the iCal endpoint. The options are the ones
/// Sonarr's feed takes. Two go by this app's own names, the owner's
/// choice (`seriesPremieresOnly`, `allDayEvents`); Sonarr's names for
/// them are read as well, so a URL written for Sonarr's feed still
/// means the same here. `days` and `monitored` are what this feed took
/// before and still does. Every field is optional.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct IcalQuery {
    /// Days before today to include. Sonarr's default, 7; at most the
    /// year of airings Ryokan keeps.
    #[serde(default, rename = "pastDays", alias = "pastdays")]
    pub past_days: Option<i64>,
    /// Days from today on to include. 30 by default (Sonarr's is 28),
    /// capped at 90, which is as far ahead as airings are fetched.
    #[serde(default, rename = "futureDays", alias = "futuredays")]
    pub future_days: Option<i64>,
    /// The older name of `futureDays`.
    #[serde(default)]
    pub days: Option<i64>,
    /// Sonarr's switch: `false` leaves out series that are not
    /// monitored. With neither this nor `monitored` the feed holds
    /// every series, as it always has here (Sonarr's own default is
    /// monitored only), so a subscription made before the option
    /// existed keeps its events.
    #[serde(default)]
    pub unmonitored: Option<bool>,
    /// `true` leaves out series that are not monitored: the older
    /// spelling of `unmonitored=false`.
    #[serde(default)]
    pub monitored: Option<bool>,
    /// Only the first episode of each series. Sonarr calls it
    /// `premieresOnly` (its premieres are a season's; here a season is
    /// a series), which is read too.
    #[serde(
        default,
        rename = "seriesPremieresOnly",
        alias = "seriesPremiersOnly",
        alias = "premieresOnly"
    )]
    pub premieres_only: Option<bool>,
    /// Events take the whole day they air on, with no time. Sonarr's
    /// `asAllDay`, which is read too.
    #[serde(
        default,
        rename = "allDayEvents",
        alias = "AllDayEvents",
        alias = "asAllDay"
    )]
    pub as_all_day: Option<bool>,
    /// Minutes east of UTC that a day begins at, for `allDayEvents` and
    /// for where "today" starts. The iCal dialog writes the browser's
    /// into the URL; without it days are UTC's, which is what Sonarr
    /// uses.
    #[serde(default)]
    pub tz: Option<i64>,
}

const DEFAULT_PAST_DAYS: i64 = 7;
const MAX_PAST_DAYS: i64 = 365;
const MAX_FUTURE_DAYS: i64 = 90;

/// What a feed request asks for, with every default and limit applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FeedOptions {
    past_days: i64,
    future_days: i64,
    monitored_only: bool,
    premieres_only: bool,
    all_day: bool,
    tz_secs: i64,
}

impl FeedOptions {
    fn from_query(q: &IcalQuery) -> Self {
        FeedOptions {
            past_days: q
                .past_days
                .unwrap_or(DEFAULT_PAST_DAYS)
                .clamp(0, MAX_PAST_DAYS),
            future_days: q
                .future_days
                .or(q.days)
                .unwrap_or(DEFAULT_FORWARD_DAYS)
                .clamp(0, MAX_FUTURE_DAYS),
            monitored_only: match q.unmonitored {
                Some(include) => !include,
                None => q.monitored.unwrap_or(false),
            },
            premieres_only: q.premieres_only.unwrap_or(false),
            all_day: q.as_all_day.unwrap_or(false),
            tz_secs: q.tz.filter(|m| TZ_MINUTES.contains(m)).unwrap_or(0) * 60,
        }
    }

    /// The feed's days as Unix seconds: from the midnight that began
    /// today, back `past_days` and on `future_days`.
    fn window(&self, now: i64) -> (i64, i64) {
        let midnight = (now + self.tz_secs).div_euclid(DAY) * DAY - self.tz_secs;
        (
            midnight - self.past_days * DAY,
            midnight + self.future_days * DAY,
        )
    }
}

/// `GET /api/calendar.ics`. Wired in `main.rs` behind the
/// `require_calendar_scope` middleware so only `calendar`-scoped
/// API keys reach it.
#[utoipa::path(
    get,
    path = "/api/calendar.ics",
    tag = "Calendar",
    summary = "iCal feed of the airing schedule",
    description = "Airing schedule for library series as an iCalendar file, with the options of Sonarr's calendar feed. Requires an API key with the calendar scope, via X-Api-Key header or ?apikey= query, since calendar apps cannot carry cookies.",
    params(IcalQuery),
    responses(
        (status = 200, description = "text/calendar feed"),
        (status = 401, description = "Missing or invalid API key"),
        (status = 503, description = "Config not yet available"),
    ),
)]
pub async fn ical_feed(
    State(state): State<AppState>,
    Query(params): Query<IcalQuery>,
    headers: HeaderMap,
) -> Response {
    let cfg = match config::get_config(&state.db).await {
        Ok(Some(c)) => c,
        Ok(None) | Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "5")],
                "Ryokan config not yet available",
            )
                .into_response();
        }
    };

    let options = FeedOptions::from_query(&params);
    let now = datetime::now_unix();
    let (from, to) = options.window(now);

    let mut episodes = match calendar::fetch_upcoming(
        &state.db,
        &cfg,
        from,
        to,
        options.monitored_only,
        now,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            // 503 + Retry-After so calendar clients back off (they
            // rage-poll on 401 less than on 5xx). The auth
            // middleware already gated; anything bubbling out here
            // is the database's.
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "60")],
                format!("Calendar fetch failed: {e}"),
            )
                .into_response();
        }
    };
    if options.premieres_only {
        episodes.retain(|e| e.episode == 1);
    }

    let host_and_scheme = extract_host_and_scheme(&headers);
    let body = render_ical(&episodes, &options, host_and_scheme.as_ref(), now);
    let etag = etag_for(&episodes);

    // Conditional GET — if the client sent the same etag they're
    // already showing, return 304 with empty body.
    if let Some(if_none_match) = headers.get(header::IF_NONE_MATCH)
        && let Ok(s) = if_none_match.to_str()
        && if_none_match_names(s, etag.as_str())
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag.as_str()),
                (header::CACHE_CONTROL, ICAL_CACHE_CONTROL),
            ],
        )
            .into_response();
    }

    let mut response_headers = vec![
        (
            header::CONTENT_TYPE,
            "text/calendar; charset=utf-8".to_string(),
        ),
        (header::CACHE_CONTROL, ICAL_CACHE_CONTROL.to_string()),
        (header::ETAG, etag),
    ];
    // `Content-Disposition` so a direct browser hit downloads as
    // ryokan.ics rather than rendering inline as text/plain. Some
    // calendar apps (Apple Calendar, Outlook) want the file path
    // to end in `.ics` for their auto-import handlers.
    response_headers.push((
        HeaderName::from_static("content-disposition"),
        "inline; filename=\"ryokan.ics\"".to_string(),
    ));

    let header_pairs: Vec<(HeaderName, String)> = response_headers;
    let mut builder = Response::builder().status(StatusCode::OK);
    for (name, value) in header_pairs {
        builder = builder.header(name, value);
    }
    builder.body(body.into()).unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build response",
        )
            .into_response()
    })
}

/// Best-effort extraction of the request's external host so the
/// iCal `URL` field can deep-link back to the series page. Returns
/// `(host, scheme)` when resolvable, or `None` when nothing is
/// trustworthy enough to emit (in which case the URL field falls
/// back to a relative path).
///
/// `X-Forwarded-Host` and `X-Forwarded-Proto` are honored only
/// when `RYOKAN_TRUSTED_PROXY` is set, matching the auth path's
/// header-trust contract: trusting them by default would let any
/// HTTP client write whatever they want into iCal events. With
/// the flag off we use the request's `Host` header (browsers /
/// HTTP clients always set this, and an attacker can't usefully
/// spoof it for someone else's calendar feed) and default the
/// scheme to `http`.
fn extract_host_and_scheme(headers: &HeaderMap) -> Option<(String, &'static str)> {
    host_and_scheme(headers, *crate::handlers::auth::TRUST_PROXY_HEADERS)
}

/// Whether an `If-None-Match` value names `etag`. The header is a list
/// (RFC 9110), `*` matches anything, and the comparison is the weak
/// one: a proxy that compressed the feed hands the validator back as
/// `W/"..."`. Compared as one exact string, any of those cost a full
/// download of an unchanged feed.
fn if_none_match_names(value: &str, etag: &str) -> bool {
    value.split(',').map(str::trim).any(|candidate| {
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
    })
}

/// [`extract_host_and_scheme`] with the proxy trust passed in.
fn host_and_scheme(headers: &HeaderMap, trust: bool) -> Option<(String, &'static str)> {
    let host = if trust {
        headers
            .get("x-forwarded-host")
            .or_else(|| headers.get(header::HOST))
    } else {
        headers.get(header::HOST)
    }
    .and_then(|h| h.to_str().ok())
    // A chain of proxies sends a list. The first entry is the address
    // the user asked for, as for the scheme below.
    .and_then(|h| h.split(',').next())
    .map(str::trim)
    .filter(|h| !h.is_empty())?
    .to_string();
    let scheme = if trust {
        match headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or(s).trim().to_ascii_lowercase())
        {
            Some(ref s) if s == "https" => "https",
            _ => "http",
        }
    } else {
        "http"
    };
    Some((host, scheme))
}

/// What an event is called: `<series> - 07 - <episode title>`, Sonarr's
/// shape less the season, the title left out when there is none.
fn event_summary(ep: &UpcomingEpisode) -> String {
    if ep.episode_title.is_empty() {
        format!("{} - {:02}", ep.series_title, ep.episode)
    } else {
        format!(
            "{} - {:02} - {}",
            ep.series_title, ep.episode, ep.episode_title
        )
    }
}

/// Hand-rolled iCalendar 2.0 text. RFC 5545 compatible enough for
/// Google Calendar / Apple Calendar / Thunderbird auto-subscribe;
/// not a complete implementation (no recurring events, no VTIMEZONE,
/// no per-event TIMEZONE — every DTSTART is plain UTC `Z`-suffixed,
/// or a bare date for an all-day event).
fn render_ical(
    episodes: &[UpcomingEpisode],
    options: &FeedOptions,
    host_and_scheme: Option<&(String, &'static str)>,
    now_unix: i64,
) -> String {
    // CRLF line endings per RFC 5545 §3.1. Some clients are lax
    // about LF, but Apple Calendar specifically rejects mixed.
    let mut out = String::with_capacity(256 + episodes.len() * 256);
    out.push_str("BEGIN:VCALENDAR\r\n");
    out.push_str("VERSION:2.0\r\n");
    out.push_str("PRODID:-//Ryokan//Calendar 1.0//EN\r\n");
    out.push_str("CALSCALE:GREGORIAN\r\n");
    out.push_str("METHOD:PUBLISH\r\n");
    // The calendar's name twice, as Sonarr writes it: RFC 7986's
    // property, and the older one most apps still read.
    out.push_str("NAME:Ryokan\r\n");
    out.push_str("X-WR-CALNAME:Ryokan\r\n");

    for ep in episodes {
        let uid = format!("ryokan-{}-{}@ryokan.local", ep.series_id, ep.episode);
        // Sonarr's rule: an episode that has its file is confirmed,
        // every other one tentative.
        let status = if ep.state == EpisodeState::Downloaded {
            "CONFIRMED"
        } else {
            "TENTATIVE"
        };
        let url = match host_and_scheme {
            Some((h, scheme)) => format!("{}://{}/series/{}", scheme, h, ep.series_id),
            None => format!("/series/{}", ep.series_id),
        };

        out.push_str("BEGIN:VEVENT\r\n");
        // DTSTAMP is required per RFC 5545; use now as the
        // server-side stamp. Some validators reject events
        // without it. Every content line below routes through
        // `push_folded_line` so a long title (the SUMMARY/UID
        // most likely to overflow) gets the §3.1 75-octet fold.
        push_folded_line(&mut out, &format!("DTSTAMP:{}", format_ical_utc(now_unix)));
        push_folded_line(&mut out, &format!("UID:{}", escape_ical_text(&uid)));
        if options.all_day {
            // The day it airs on where the subscriber is. The end is
            // the day after: a date range's end is not part of it.
            let day = datetime::from_unix(ep.airing_at + options.tz_secs)
                .map_or(time::Date::MIN, |at| at.date());
            let next = day.next_day().unwrap_or(day);
            push_folded_line(
                &mut out,
                &format!("DTSTART;VALUE=DATE:{}", datetime::ical_date(day)),
            );
            push_folded_line(
                &mut out,
                &format!("DTEND;VALUE=DATE:{}", datetime::ical_date(next)),
            );
        } else {
            let duration_secs = i64::from(ep.duration_minutes.max(1)) * 60;
            push_folded_line(
                &mut out,
                &format!("DTSTART:{}", format_ical_utc(ep.airing_at)),
            );
            push_folded_line(
                &mut out,
                &format!("DTEND:{}", format_ical_utc(ep.airing_at + duration_secs)),
            );
        }
        push_folded_line(
            &mut out,
            &format!("SUMMARY:{}", escape_ical_text(&event_summary(ep))),
        );
        push_folded_line(
            &mut out,
            &format!("DESCRIPTION:{}", escape_ical_text(ep.state.label())),
        );
        if !ep.format.is_empty() {
            push_folded_line(
                &mut out,
                &format!("CATEGORIES:{}", escape_ical_text(&ep.format)),
            );
        }
        push_folded_line(&mut out, &format!("URL:{}", escape_ical_text(&url)));
        push_folded_line(&mut out, &format!("STATUS:{}", status));
        out.push_str("END:VEVENT\r\n");
    }

    out.push_str("END:VCALENDAR\r\n");
    out
}

/// Format a Unix epoch seconds value as an RFC 5545 UTC timestamp:
/// `YYYYMMDDTHHMMSSZ`. The `Z` suffix marks UTC; without it the
/// time gets interpreted as floating local time and shows up
/// shifted in subscribers' calendars.
fn format_ical_utc(unix_secs: i64) -> String {
    datetime::ical_utc(unix_secs).unwrap_or_else(|| "19700101T000000Z".to_string())
}

/// Escape per RFC 5545 §3.3.11. Backslash, comma, semicolon get
/// escaped; literal newlines become `\n`. Carriage returns are
/// dropped (they'd be re-introduced by the line wrapper).
fn escape_ical_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ',' => out.push_str("\\,"),
            ';' => out.push_str("\\;"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Build an ETag by hashing what every event is drawn from: which
/// episode, when, its state and its names. The same events hash the
/// same way, and anything that changes the text (an episode moved, one
/// downloaded, a title arriving) changes the digest. The request's own
/// options need no part in it: they are in the URL, and an ETag belongs
/// to one URL.
fn etag_for(episodes: &[UpcomingEpisode]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    episodes.len().hash(&mut hasher);
    for e in episodes {
        e.series_id.hash(&mut hasher);
        e.episode.hash(&mut hasher);
        e.airing_at.hash(&mut hasher);
        e.duration_minutes.hash(&mut hasher);
        e.state.hash(&mut hasher);
        e.series_title.hash(&mut hasher);
        e.episode_title.hash(&mut hasher);
        e.format.hash(&mut hasher);
    }
    format!("\"{:x}\"", hasher.finish())
}

/// Fold a content line per RFC 5545 §3.1: lines longer than 75
/// octets are split with CRLF followed by a single space, which
/// the parser folds back together. Splits respect UTF-8 char
/// boundaries — the 75-octet limit is byte-based, but cutting
/// mid-codepoint would corrupt non-ASCII titles.
///
/// Emits a trailing `\r\n` so callers can write a complete content
/// line in one push.
fn push_folded_line(out: &mut String, line: &str) {
    const MAX: usize = 75;
    let bytes = line.as_bytes();
    if bytes.len() <= MAX {
        out.push_str(line);
        out.push_str("\r\n");
        return;
    }
    let mut start = 0;
    let mut first = true;
    while start < bytes.len() {
        let budget = if first { MAX } else { MAX - 1 }; // continuation lines start with a space
        let mut end = (start + budget).min(bytes.len());
        // Walk back to the nearest UTF-8 char boundary.
        while end < bytes.len() && !line.is_char_boundary(end) {
            end -= 1;
        }
        if !first {
            out.push(' ');
        }
        out.push_str(&line[start..end]);
        out.push_str("\r\n");
        start = end;
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn key_named(db: &sqlx::SqlitePool, name: &str, scopes: &[&str]) {
        let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
        crate::models::api_key::create(db, name, &scopes)
            .await
            .expect("create key");
    }

    /// o18: the dialog listed `admin` keys beside `calendar` ones,
    /// newest first, and wrote the first into the feed's address. A
    /// feed address is kept by a calendar service and passed around,
    /// and an admin key in it also adds series.
    #[tokio::test]
    async fn the_ical_dialog_offers_calendar_keys_and_never_an_admin_key() {
        let db = crate::test_support::in_memory_pool().await;
        key_named(&db, "Feed", &["calendar"]).await;
        key_named(&db, "Everything", &["admin"]).await;
        key_named(&db, "Both", &["calendar", "admin"]).await;
        key_named(&db, "Reader", &["library:read"]).await;
        let offered: Vec<String> = collect_calendar_keys(&db)
            .await
            .into_iter()
            .map(|k| k.name)
            .collect();
        assert_eq!(offered, vec!["Feed"]);
    }

    /// With no calendar key the dialog says to make one; an admin key
    /// does not stand in.
    #[tokio::test]
    async fn an_admin_key_alone_is_not_offered_for_the_feed() {
        let db = crate::test_support::in_memory_pool().await;
        key_named(&db, "Everything", &["admin"]).await;
        assert!(collect_calendar_keys(&db).await.is_empty());
    }

    use time::macros::date;

    /// `If-None-Match` is a list, and a validator may come back weak:
    /// a proxy that compressed the feed marks it `W/`, and a client
    /// that kept several copies sends them all.
    #[test]
    fn if_none_match_is_read_as_a_list_of_validators() {
        let etag = "\"a44c\"";
        assert!(if_none_match_names("\"a44c\"", etag));
        assert!(if_none_match_names("\"a44c\", \"x\"", etag));
        assert!(if_none_match_names("\"x\" ,  \"a44c\"", etag));
        assert!(if_none_match_names("W/\"a44c\"", etag));
        assert!(if_none_match_names("*", etag));
        assert!(!if_none_match_names("\"x\", \"y\"", etag));
        assert!(!if_none_match_names("", etag));
        assert!(!if_none_match_names("a44c", etag));
    }

    /// A chain of proxies sends `X-Forwarded-Host` as a list, the
    /// address the user typed first. The whole list went into every
    /// event's link.
    #[test]
    fn the_events_link_takes_the_first_forwarded_host() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "internal:8978".parse().unwrap());
        headers.insert(
            "x-forwarded-host",
            "ryokan.example.com, internal:8978".parse().unwrap(),
        );
        headers.insert("x-forwarded-proto", "https, http".parse().unwrap());
        assert_eq!(
            host_and_scheme(&headers, true),
            Some(("ryokan.example.com".to_string(), "https"))
        );
        // Without proxy trust the forwarded headers are not read.
        assert_eq!(
            host_and_scheme(&headers, false),
            Some(("internal:8978".to_string(), "http"))
        );
    }

    fn ep(
        series_id: i64,
        anilist_id: i32,
        episode: i32,
        airing_at: i64,
        monitored: bool,
    ) -> UpcomingEpisode {
        UpcomingEpisode {
            series_id,
            anilist_id,
            series_title: "Test Series".to_string(),
            episode,
            episode_title: String::new(),
            airing_at,
            duration_minutes: 24,
            monitored,
            state: EpisodeState::Unaired,
            format: "TV".to_string(),
            cover_url: String::new(),
            search_haystack: "test series".to_string(),
        }
    }

    /// The feed as a bare URL asks for it.
    fn plain() -> FeedOptions {
        FeedOptions::from_query(&IcalQuery::default())
    }

    #[test]
    fn empty_calendar_renders_valid_skeleton() {
        let body = render_ical(&[], &plain(), None, 0);
        assert!(body.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(body.contains("VERSION:2.0\r\n"));
        assert!(body.contains("PRODID:-//Ryokan//Calendar 1.0//EN\r\n"));
        // The calendar's name under both of its properties, as Sonarr
        // writes its own.
        assert!(body.contains("NAME:Ryokan\r\n"));
        assert!(body.contains("X-WR-CALNAME:Ryokan\r\n"));
        assert!(body.ends_with("END:VCALENDAR\r\n"));
        assert!(!body.contains("BEGIN:VEVENT"));
    }

    #[test]
    fn vevent_carries_uid_times_summary_and_url() {
        let now = 1_700_000_000_i64; // 2023-11-14 22:13:20 UTC
        let host = ("ryokan.example:8978".to_string(), "http");
        let body = render_ical(
            &[ep(42, 100, 7, now + 3 * 86400, true)],
            &plain(),
            Some(&host),
            now,
        );
        assert!(body.contains("UID:ryokan-42-7@ryokan.local\r\n"));
        // The UTC airing time, and 24 minutes on.
        assert!(body.contains("DTSTART:20231117T221320Z\r\n"));
        assert!(body.contains("DTEND:20231117T223720Z\r\n"));
        // `<series> - <NN>`: Sonarr's shape less the season, since each
        // anime "season" is its own series here. No title, no third part.
        assert!(body.contains("SUMMARY:Test Series - 07\r\n"));
        // URL uses the host header.
        assert!(body.contains("URL:http://ryokan.example:8978/series/42\r\n"));
        // The state in words, and the format where Sonarr has the network.
        assert!(body.contains("DESCRIPTION:Unaired\r\n"));
        assert!(body.contains("CATEGORIES:TV\r\n"));
    }

    #[test]
    fn the_summary_ends_on_the_episodes_title_when_there_is_one() {
        let mut titled = ep(1, 1, 3, 1_700_000_000, true);
        titled.episode_title = "The Girl, the Sea; and More".to_string();
        assert_eq!(
            event_summary(&titled),
            "Test Series - 03 - The Girl, the Sea; and More"
        );
        let body = render_ical(&[titled], &plain(), None, 0);
        // Commas and semicolons are escaped on the wire.
        assert!(body.contains("SUMMARY:Test Series - 03 - The Girl\\, the Sea\\; and More\r\n"));
        // No separator a calendar app would show as a stray mark.
        assert!(!body.contains('\u{00B7}'));
    }

    #[test]
    fn vevent_url_picks_https_when_scheme_is_passed() {
        let now = 1_700_000_000_i64;
        let host = ("ryokan.example".to_string(), "https");
        let body = render_ical(&[ep(7, 1, 1, now + 3600, true)], &plain(), Some(&host), now);
        assert!(body.contains("URL:https://ryokan.example/series/7\r\n"));
    }

    #[test]
    fn an_event_is_confirmed_once_the_episode_is_downloaded() {
        let now = 1_700_000_000_i64;
        // Sonarr's rule: confirmed with a file, tentative without,
        // however near or far the episode is.
        for (state, status) in [
            (EpisodeState::Downloaded, "STATUS:CONFIRMED\r\n"),
            (EpisodeState::Downloading, "STATUS:TENTATIVE\r\n"),
            (EpisodeState::Missing, "STATUS:TENTATIVE\r\n"),
            (EpisodeState::OnAir, "STATUS:TENTATIVE\r\n"),
            (EpisodeState::Unaired, "STATUS:TENTATIVE\r\n"),
            (EpisodeState::Unmonitored, "STATUS:TENTATIVE\r\n"),
        ] {
            let mut e = ep(1, 1, 1, now + 3600, true);
            e.state = state;
            let body = render_ical(&[e], &plain(), None, now);
            assert!(body.contains(status), "{state:?}");
            assert!(body.contains(&format!("DESCRIPTION:{}\r\n", state.label())));
        }
    }

    #[test]
    fn an_all_day_event_is_the_day_it_airs_on_for_the_subscriber() {
        // 2026-12-13 00:30 UTC: Sunday in UTC, still Saturday evening
        // six hours west.
        let airing = utc_midnight(date!(2026 - 12 - 13)) + 30 * 60;
        let all_day = |tz: Option<i64>| {
            let options = FeedOptions::from_query(&IcalQuery {
                as_all_day: Some(true),
                tz,
                ..Default::default()
            });
            render_ical(&[ep(1, 1, 1, airing, true)], &options, None, airing)
        };
        let utc = all_day(None);
        assert!(utc.contains("DTSTART;VALUE=DATE:20261213\r\n"));
        // The end of a date range is the day after its last day.
        assert!(utc.contains("DTEND;VALUE=DATE:20261214\r\n"));
        assert!(!utc.contains("DTSTART:2026"));
        let chicago = all_day(Some(-360));
        assert!(chicago.contains("DTSTART;VALUE=DATE:20261212\r\n"));
        assert!(chicago.contains("DTEND;VALUE=DATE:20261213\r\n"));
    }

    #[test]
    fn the_feeds_options_go_by_this_apps_names_and_by_sonarrs() {
        // A bare URL: a week back and thirty days on, every series,
        // every episode, timed events, UTC days.
        assert_eq!(
            plain(),
            FeedOptions {
                past_days: 7,
                future_days: 30,
                monitored_only: false,
                premieres_only: false,
                all_day: false,
                tz_secs: 0,
            }
        );
        let q = |query: &str| {
            let uri: axum::http::Uri = format!("/api/calendar.ics?{query}").parse().unwrap();
            FeedOptions::from_query(&Query::<IcalQuery>::try_from_uri(&uri).unwrap().0)
        };
        // The names this app's own dialog writes.
        let own = q("seriesPremieresOnly=true&allDayEvents=true&tz=-360&apikey=k");
        assert!(own.premieres_only);
        assert!(own.all_day);
        assert_eq!(own.tz_secs, -360 * 60);
        assert!(!q("seriesPremieresOnly=false").premieres_only);
        assert!(!q("allDayEvents=false").all_day);
        // The same two as they were first asked for, letter for letter.
        assert!(q("seriesPremiersOnly=true").premieres_only);
        assert!(q("AllDayEvents=true").all_day);
        // Sonarr's names, as its own dialog writes them.
        let sonarr = q(
            "unmonitored=true&premieresOnly=true&asAllDay=true&pastDays=14&futureDays=60&apikey=k",
        );
        assert!(!sonarr.monitored_only);
        assert!(sonarr.premieres_only);
        assert!(sonarr.all_day);
        assert_eq!((sonarr.past_days, sonarr.future_days), (14, 60));
        // Its switch turned off, and this feed's own spelling of that.
        assert!(q("unmonitored=false").monitored_only);
        assert!(q("monitored=true").monitored_only);
        assert!(!q("monitored=false").monitored_only);
        // Named both ways, Sonarr's wins.
        assert!(!q("unmonitored=true&monitored=true").monitored_only);
        // `days` is the older name of futureDays, which wins when both come.
        assert_eq!(q("days=45").future_days, 45);
        assert_eq!(q("days=45&futureDays=10").future_days, 10);
        // Limits: a year back (what is kept), ninety days on (what is
        // fetched), and never a negative count.
        assert_eq!(q("pastDays=100000").past_days, 365);
        assert_eq!(q("futureDays=100000").future_days, 90);
        assert_eq!(
            q("pastDays=-3&futureDays=-3"),
            FeedOptions {
                past_days: 0,
                future_days: 0,
                ..plain()
            }
        );
        // An offset no zone has is UTC.
        assert_eq!(q("tz=-360").tz_secs, -360 * 60);
        assert_eq!(q("tz=5000").tz_secs, 0);
    }

    #[test]
    fn the_feeds_days_run_from_the_midnight_that_began_today() {
        // 2026-12-10 15:00 UTC.
        let now = utc_midnight(date!(2026 - 12 - 10)) + 15 * 3600;
        let options = plain();
        assert_eq!(
            options.window(now),
            (
                utc_midnight(date!(2026 - 12 - 03)),
                utc_midnight(date!(2027 - 01 - 09))
            )
        );
        // Nine hours east it is already the 11th, and the day began at
        // 15:00 UTC on the 10th.
        let tokyo = FeedOptions {
            tz_secs: 9 * 3600,
            past_days: 0,
            future_days: 1,
            ..options
        };
        let midnight = utc_midnight(date!(2026 - 12 - 11)) - 9 * 3600;
        assert_eq!(tokyo.window(now), (midnight, midnight + 86_400));
    }

    #[test]
    fn etag_is_stable_for_same_events() {
        let now = 1_700_000_000_i64;
        let evs = vec![
            ep(1, 1, 1, now + 86400, true),
            ep(2, 2, 1, now + 2 * 86400, false),
        ];
        let a = etag_for(&evs);
        let b = etag_for(&evs);
        assert_eq!(a, b);
    }

    #[test]
    fn etag_changes_with_anything_an_event_shows() {
        let now = 1_700_000_000_i64;
        let base = ep(1, 1, 1, now + 86400, true);
        let tag = |e: &UpcomingEpisode| etag_for(std::slice::from_ref(e));
        let moved = ep(1, 1, 1, now + 2 * 86400, true);
        assert_ne!(tag(&base), tag(&moved));
        // The episode arrived: its event goes from tentative to
        // confirmed, so a client holding the old feed has to refetch.
        let mut downloaded = base.clone();
        downloaded.state = EpisodeState::Downloaded;
        assert_ne!(tag(&base), tag(&downloaded));
        let mut titled = base.clone();
        titled.episode_title = "A Title".to_string();
        assert_ne!(tag(&base), tag(&titled));
    }

    #[test]
    fn description_text_escape_handles_special_chars() {
        let escaped = escape_ical_text("a, b; c\\d\nE");
        assert_eq!(escaped, "a\\, b\\; c\\\\d\\nE");
    }

    #[test]
    fn url_falls_back_to_relative_when_no_host() {
        let now = 1_700_000_000_i64;
        let body = render_ical(&[ep(99, 1, 1, now + 3600, true)], &plain(), None, now);
        assert!(body.contains("URL:/series/99\r\n"));
    }

    fn view_of(span: Span, today: Date, tz_secs: i64, airings: &[i64]) -> CalendarView {
        let episodes = airings
            .iter()
            .enumerate()
            .map(|(i, at)| ev(1, i as i32 + 1, *at))
            .collect();
        build_view(span, today, tz_secs, Shown::default(), episodes)
    }

    fn ev(series_id: i64, episode: i32, airing_at: i64) -> EpisodeView {
        EpisodeView {
            series_id,
            series_title: format!("Series {series_id}"),
            cover_url: String::new(),
            episode,
            airing_at,
            state: EpisodeState::Unaired.slug(),
            state_label: EpisodeState::Unaired.label(),
            search_haystack: format!("series {series_id}"),
        }
    }

    fn at(day: Date, hour: i64, minute: i64) -> i64 {
        utc_midnight(day) + hour * 3600 + minute * 60
    }

    #[test]
    fn a_month_is_the_whole_weeks_its_days_fall_in() {
        // May 2026: the 1st is a Friday and the 31st a Sunday, so the
        // grid runs Sunday April 26 to Saturday June 6, six weeks.
        let may = Span::holding(View::Month, date!(2026 - 05 - 15));
        assert_eq!(may.anchor, date!(2026 - 05 - 01));
        assert_eq!(may.first, date!(2026 - 04 - 26));
        assert_eq!(may.last(), date!(2026 - 06 - 06));
        assert_eq!(may.weeks, 6);

        // February 2026 starts on a Sunday and has 28 days: four rows
        // and no day of another month.
        let feb = Span::holding(View::Month, date!(2026 - 02 - 28));
        assert_eq!(
            (feb.first, feb.last()),
            (date!(2026 - 02 - 01), date!(2026 - 02 - 28))
        );
        assert_eq!(feb.weeks, 4);

        // December reaches into the next year.
        let dec = Span::holding(View::Month, date!(2026 - 12 - 10));
        assert_eq!(
            (dec.first, dec.last()),
            (date!(2026 - 11 - 29), date!(2027 - 01 - 02))
        );
        assert_eq!(dec.weeks, 5);
    }

    #[test]
    fn a_week_is_sunday_to_saturday() {
        let week = Span::holding(View::Week, date!(2026 - 12 - 10));
        assert_eq!(
            (week.first, week.last()),
            (date!(2026 - 12 - 06), date!(2026 - 12 - 12))
        );
        assert_eq!(week.weeks, 1);
        // A Sunday is the first day of its own week.
        assert_eq!(
            Span::holding(View::Week, date!(2026 - 12 - 06)).first,
            date!(2026 - 12 - 06)
        );
    }

    #[test]
    fn back_and_forward_move_one_page() {
        let week = Span::holding(View::Week, date!(2026 - 12 - 30));
        assert_eq!(week.step(true).first, date!(2027 - 01 - 03));
        assert_eq!(week.step(false).first, date!(2026 - 12 - 20));

        let jan = Span::holding(View::Month, date!(2027 - 01 - 31));
        assert_eq!(jan.step(false).anchor, date!(2026 - 12 - 01));
        assert_eq!(jan.step(true).anchor, date!(2027 - 02 - 01));
        // From a 31-day month into a shorter one and back.
        assert_eq!(jan.step(true).step(false), jan);
    }

    #[test]
    fn the_heading_names_the_days_shown() {
        assert_eq!(
            Span::holding(View::Month, date!(2026 - 12 - 10)).title(),
            "December 2026"
        );
        assert_eq!(
            Span::holding(View::Week, date!(2026 - 12 - 10)).title(),
            "Dec 6 \u{2013} 12, 2026"
        );
        assert_eq!(
            Span::holding(View::Week, date!(2026 - 12 - 30)).title(),
            "Dec 27, 2026 \u{2013} Jan 2, 2027"
        );
    }

    #[test]
    fn an_address_carries_a_date_only_away_from_today() {
        let today = date!(2026 - 12 - 10);
        let plain = Shown::default();
        let monitored = Shown {
            monitored_only: true,
            ..plain
        };
        let week = Span::holding(View::Week, today);
        assert_eq!(week.url(today, plain), "/calendar?view=week");
        assert_eq!(
            week.url(today, monitored),
            "/calendar?view=week&monitored=true"
        );
        assert_eq!(
            week.step(true).url(today, plain),
            "/calendar?view=week&date=2026-12-13"
        );
        // Back again is today's week, so the date goes.
        assert_eq!(
            week.step(true).step(false).url(today, plain),
            "/calendar?view=week"
        );

        let month = Span::holding(View::Month, today);
        assert_eq!(month.url(today, plain), "/calendar?view=month");
        assert_eq!(
            month.step(false).url(today, monitored),
            "/calendar?view=month&date=2026-11-01&monitored=true"
        );
    }

    #[test]
    fn the_other_view_shows_the_same_stretch_of_time() {
        let today = date!(2026 - 12 - 10);
        // A page that holds today opens today's week or month.
        let dec = Span::holding(View::Month, today);
        assert_eq!(dec.in_view(View::Week, today).first, date!(2026 - 12 - 06));
        let this_week = Span::holding(View::Week, today);
        assert_eq!(
            this_week.in_view(View::Month, today).anchor,
            date!(2026 - 12 - 01)
        );

        // Another month opens at its first week.
        let feb = Span::holding(View::Month, date!(2027 - 02 - 14));
        assert_eq!(feb.in_view(View::Week, today).first, date!(2027 - 01 - 31));
        // A week across two months opens the one most of it is in:
        // Jan 31 to Feb 6 is February's.
        let across = Span::holding(View::Week, date!(2027 - 01 - 31));
        assert_eq!(
            across.in_view(View::Month, today).anchor,
            date!(2027 - 02 - 01)
        );
        // The same view is the same page.
        assert_eq!(feb.in_view(View::Month, today), feb);
    }

    #[test]
    fn old_range_addresses_still_open() {
        let today = date!(2026 - 12 - 10);
        let q = |view: Option<&str>, date: Option<&str>, range: Option<&str>| CalendarPageQuery {
            view: view.map(str::to_string),
            layout: None,
            date: date.map(str::to_string),
            monitored: None,
            range: range.map(str::to_string),
        };
        assert_eq!(View::from_query(None, None), View::Week);
        assert_eq!(View::from_query(None, Some("this_week")), View::Week);
        assert_eq!(View::from_query(None, Some("month")), View::Month);
        assert_eq!(
            View::from_query(Some("month"), Some("this_week")),
            View::Month
        );
        assert_eq!(View::from_query(Some("week"), Some("month")), View::Week);
        assert_eq!(View::from_query(Some("fortnight"), None), View::Week);

        assert_eq!(asked_day(&q(None, None, None), today), today);
        assert_eq!(
            asked_day(&q(None, None, Some("next_week")), today),
            date!(2026 - 12 - 17)
        );
        assert_eq!(
            asked_day(
                &q(Some("week"), Some("2027-03-04"), Some("next_week")),
                today
            ),
            date!(2027 - 03 - 04)
        );
        // Not a date, or one no calendar page holds: today.
        assert_eq!(asked_day(&q(None, Some("soon"), None), today), today);
        assert_eq!(asked_day(&q(None, Some("9999-12-31"), None), today), today);
        assert_eq!(asked_day(&q(None, Some("0001-01-01"), None), today), today);
    }

    #[test]
    fn episodes_land_on_the_day_they_air() {
        let today = date!(2026 - 05 - 12);
        let span = Span::holding(View::Month, today);
        let cal = view_of(
            span,
            today,
            0,
            &[
                at(date!(2026 - 05 - 12), 10, 0),
                at(date!(2026 - 05 - 12), 14, 0),
                at(date!(2026 - 05 - 15), 12, 0),
                // In the grid's corner, a day of April's.
                at(date!(2026 - 04 - 27), 12, 0),
                // Outside the grid altogether.
                at(date!(2026 - 07 - 01), 12, 0),
            ],
        );
        assert_eq!(cal.weeks, 6);
        assert_eq!(cal.days.len(), 42);
        let day = |d: &str| cal.days.iter().find(|c| c.date == d).unwrap();
        assert_eq!(day("2026-05-12").episodes.len(), 2);
        assert!(day("2026-05-12").is_today);
        assert_eq!(day("2026-05-15").episodes.len(), 1);
        assert_eq!(day("2026-04-27").episodes.len(), 1);
        assert!(!day("2026-04-27").in_view);
        // The count is of the month's own days.
        assert_eq!(cal.total, 3);
        assert_eq!(cal.days.iter().filter(|c| c.is_today).count(), 1);
        // The first of a month says which month begins.
        assert_eq!(day("2026-05-01").month, "May");
        assert_eq!(day("2026-06-01").month, "Jun");
        assert_eq!(day("2026-05-12").month, "");
        assert_eq!(day("2026-05-12").name, "Tuesday, May 12");
    }

    #[test]
    fn a_day_begins_at_the_browsers_midnight() {
        // 00:30 UTC on Sunday the 13th is 6:30 on Saturday evening six
        // hours west, and 9:30 on Sunday morning in Tokyo.
        let airing = at(date!(2026 - 12 - 13), 0, 30);
        let today = date!(2026 - 12 - 10);
        let span = Span::holding(View::Week, today);
        let day_with_it = |tz_secs: i64| {
            view_of(span, today, tz_secs, &[airing])
                .days
                .into_iter()
                .find(|c| !c.episodes.is_empty())
                .map(|c| c.date)
        };
        assert_eq!(day_with_it(-6 * 3600).as_deref(), Some("2026-12-12"));
        // In UTC and in Tokyo it is next week's Sunday, not on this page.
        assert_eq!(day_with_it(0), None);
        assert_eq!(day_with_it(9 * 3600), None);
        let next = span.step(true);
        assert_eq!(
            view_of(next, today, 9 * 3600, &[airing]).days[0]
                .episodes
                .len(),
            1
        );
    }

    #[test]
    fn the_offset_cookie_is_read_and_bounded() {
        let with = |cookie: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, cookie.parse().unwrap());
            tz_minutes(&headers)
        };
        assert_eq!(tz_minutes(&HeaderMap::new()), 0);
        assert_eq!(with("session=abc; ryokan_tz=-360"), -360);
        assert_eq!(with("ryokan_tz=540; session=abc"), 540);
        assert_eq!(with("ryokan_tz=840"), 840);
        // Not an offset any zone has, or not a number: UTC.
        assert_eq!(with("ryokan_tz=841"), 0);
        assert_eq!(with("ryokan_tz=-100000"), 0);
        assert_eq!(with("ryokan_tz=east"), 0);
        assert_eq!(with("session=abc"), 0);
    }

    #[test]
    fn only_a_request_for_the_grid_gets_the_grid_alone() {
        assert!(targets_grid(Some("div#calendar-grid")));
        assert!(targets_grid(Some("calendar-grid")));
        // A boosted link or Back and Forward target the body, and a
        // plain load has no such header: the whole page.
        assert!(!targets_grid(Some("body")));
        assert!(!targets_grid(Some("div#calendar-grid-other")));
        assert!(!targets_grid(Some("div#other")));
        assert!(!targets_grid(None));
    }

    #[test]
    fn the_toolbars_addresses_keep_the_other_choices() {
        let today = date!(2026 - 12 - 10);
        let span = Span::holding(View::Month, date!(2027 - 01 - 15));
        let shown = Shown {
            monitored_only: true,
            layout: Layout::Grid,
        };
        let cal = build_view(span, today, 0, shown, Vec::new());
        assert_eq!(cal.view, "month");
        assert_eq!(cal.layout, "grid");
        assert_eq!(cal.title, "January 2027");
        assert_eq!(cal.prev_url, "/calendar?view=month&monitored=true");
        assert_eq!(
            cal.next_url,
            "/calendar?view=month&date=2027-02-01&monitored=true"
        );
        assert_eq!(cal.today_url, "/calendar?view=month&monitored=true");
        assert_eq!(cal.monitored_url, "/calendar?view=month&date=2027-01-01");
        assert!(cal.monitored_only);

        // A list keeps being a list on every link but the one that
        // ends it.
        let listed = build_view(
            span,
            today,
            0,
            Shown {
                layout: Layout::List,
                ..shown
            },
            Vec::new(),
        );
        assert_eq!(listed.layout, "list");
        assert_eq!(
            listed.next_url,
            "/calendar?view=month&layout=list&date=2027-02-01&monitored=true"
        );
        assert_eq!(
            listed.today_url,
            "/calendar?view=month&layout=list&monitored=true"
        );
        assert_eq!(
            listed.monitored_url,
            "/calendar?view=month&layout=list&date=2027-01-01"
        );
    }

    #[test]
    fn the_view_in_force_picked_again_turns_a_grid_into_a_list() {
        let today = date!(2026 - 12 - 10);
        let span = Span::holding(View::Month, date!(2027 - 01 - 15));
        let rows = |layout| {
            build_view(
                span,
                today,
                0,
                Shown {
                    monitored_only: false,
                    layout,
                },
                Vec::new(),
            )
            .view_links
        };
        let grid = rows(Layout::Grid);
        assert_eq!(
            grid.iter().map(|l| l.label).collect::<Vec<_>>(),
            vec!["Week", "Month"]
        );
        // Month is in force and says how it is laid out; picking it
        // again is the list of the same month.
        assert_eq!((grid[1].active, grid[1].hint), (true, "Grid"));
        assert_eq!(
            grid[1].href,
            "/calendar?view=month&layout=list&date=2027-01-01"
        );
        // Week is the same stretch of time, laid out as now.
        assert_eq!((grid[0].active, grid[0].hint), (false, ""));
        assert_eq!(grid[0].href, "/calendar?view=week&date=2026-12-27");

        // From the list, the same pick is the grid again, and the
        // other view stays a list.
        let list = rows(Layout::List);
        assert_eq!((list[1].active, list[1].hint), (true, "List"));
        assert_eq!(list[1].href, "/calendar?view=month&date=2027-01-01");
        assert_eq!(
            list[0].href,
            "/calendar?view=week&layout=list&date=2026-12-27"
        );

        assert_eq!(Layout::from_query(Some("list")), Layout::List);
        assert_eq!(Layout::from_query(Some("grid")), Layout::Grid);
        assert_eq!(Layout::from_query(Some("columns")), Layout::Grid);
        assert_eq!(Layout::from_query(None), Layout::Grid);
    }

    /// A cover in the art cache is served from it, on the page and on
    /// the grid the toolbar swaps in; a series with no cached cover
    /// keeps its source URL.
    #[tokio::test]
    async fn covers_come_from_the_art_cache_when_it_has_them() {
        use crate::models::artwork_cache;
        use crate::models::episode_airings::{self, EpisodeAiring};
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let cached = seed_series(&db, 1, "Cached").await;
        let uncached = seed_series(&db, 2, "Uncached").await;
        let now = datetime::now_unix();
        for id in [cached, uncached] {
            sqlx::query("UPDATE series SET cover_url = ? WHERE id = ?")
                .bind(format!("https://s4.anilist.co/cover-{id}.png"))
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            let airing = EpisodeAiring {
                series_id: id,
                episode: 1,
                airing_at: now,
                duration_minutes: 24,
            };
            episode_airings::upsert_for_series(&db, id, &[airing])
                .await
                .unwrap();
        }
        artwork_cache::upsert_blob(&db, "h", "/data/x.jpg", "image/jpeg", 1)
            .await
            .unwrap();
        artwork_cache::upsert_ref(
            &db,
            artwork_cache::RefUpsert {
                cache_key: &format!("series-{cached}-cover"),
                parent_kind: "series",
                parent_id: Some(cached),
                image_kind: "cover",
                source_url: &format!("https://s4.anilist.co/cover-{cached}.png"),
                blob_hash: "h",
                last_write: 7,
                etag: "",
                last_modified: "",
                unasked_secs: 0,
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let query = || CalendarPageQuery {
            view: None,
            layout: None,
            date: None,
            monitored: None,
            range: None,
        };
        for target in [None, Some("div#calendar-grid".to_string())] {
            let html = page(
                State(state.clone()),
                HxTarget(target.clone()),
                HeaderMap::new(),
                Query(query()),
            )
            .await
            .0;
            assert!(
                html.contains(&format!("src=\"/media/art/series-{cached}-cover?v=7\"")),
                "{target:?}: {html}"
            );
            assert!(
                html.contains(&format!(
                    "src=\"https://s4.anilist.co/cover-{uncached}.png\""
                )),
                "{target:?}: {html}"
            );
            assert!(
                !html.contains(&format!("cover-{cached}.png")),
                "{target:?}: {html}"
            );
        }
    }
}
