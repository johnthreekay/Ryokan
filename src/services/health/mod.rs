//! What is wrong with the setup: the list under System, Health and its
//! marks in the sidebar.
//!
//! [`watch`] looks at everything on a timer and after every change of a
//! setting ([`ask`]), and keeps the result where a page can read it
//! without a database ([`current`]). [`checks`] holds the checks. What only
//! shows while something is being done (an indexer that doesn't answer, a
//! download whose files can't be seen) is told by the code that does it
//! ([`outcomes`]).

pub mod checks;
pub mod outcomes;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::AppState;
use crate::models::config::{self, Config};
use crate::services::notifications::{self, NotificationEvent};

/// How often everything but the disks is looked at.
const EVERY: Duration = Duration::from_secs(15 * 60);

/// How often the disks are, while nothing is wrong with them: a look
/// writes a file, which wakes a drive that sleeps.
const DISKS_EVERY: Duration = Duration::from_secs(6 * 3600);

/// A disk that takes longer is a share that hangs.
const DISKS_TIMEOUT: Duration = Duration::from_secs(10);

/// A save often comes as several requests.
const SETTLE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Something a person may well have chosen. Listed, never counted or
    /// sent.
    Notice,
    /// Works in part, or will stop working.
    Warning,
    /// Downloads, imports or deletes don't work.
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Notice => "notice",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

/// Where an issue is put right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub name: String,
    pub href: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// Which check found it, as notifications name it.
    pub check: &'static str,
    /// Which of several it is about, so that a second client that is down
    /// is a second issue. Empty for a check that is about one thing.
    pub about: String,
    pub level: Level,
    pub message: String,
    pub link: Option<Link>,
    pub told_by: ToldBy,
}

/// The notification an issue goes out as. Those from before there was a
/// Health list keep their own event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToldBy {
    #[default]
    HealthIssue,
    /// `DownloadClientUnreachable`, which others send too, once an hour at
    /// most between them.
    ClientEvent {
        id: i64,
        kind: String,
        reason: String,
    },
    /// Sent where it happens.
    OwnEvent,
}

impl Issue {
    pub(super) fn new(check: &'static str, level: Level, message: impl Into<String>) -> Self {
        Self {
            check,
            about: String::new(),
            level,
            message: message.into(),
            link: None,
            told_by: ToldBy::default(),
        }
    }

    pub(super) fn about(mut self, about: impl ToString) -> Self {
        self.about = about.to_string();
        self
    }

    pub(super) fn at(mut self, name: impl Into<String>, href: impl Into<String>) -> Self {
        self.link = Some(Link {
            name: name.into(),
            href: href.into(),
        });
        self
    }

    pub(super) fn told_by(mut self, told_by: ToldBy) -> Self {
        self.told_by = told_by;
        self
    }

    fn key(&self) -> Key {
        (self.check, self.about.clone())
    }
}

type Key = (&'static str, String);

/// The worst first.
static CURRENT: LazyLock<RwLock<Arc<Vec<Issue>>>> = LazyLock::new(Default::default);

pub fn current() -> Arc<Vec<Issue>> {
    CURRENT.read().unwrap().clone()
}

/// What the sidebar shows: how many warnings and errors there are, and
/// whether one is an error.
pub fn count() -> (usize, bool) {
    let issues = current();
    let counted = || issues.iter().filter(|i| i.level > Level::Notice);
    (
        counted().count(),
        counted().any(|i| i.level == Level::Error),
    )
}

static ASKED: Notify = Notify::const_new();

/// Have [`watch`] look again now: a setting was changed, or something was
/// refused.
pub fn ask() {
    ASKED.notify_one();
}

/// What one look leaves for the next.
#[derive(Default)]
pub(crate) struct Watch {
    disks: Vec<Issue>,
    disks_at: Option<Instant>,
    /// A look at the disks that did not come back. No other is started
    /// while it hangs: each would hold a thread for good.
    hanging: Option<JoinHandle<()>>,
    /// The issues a notification went out for, or an event of their own.
    told: HashMap<Key, Issue>,
}

static WATCH: LazyLock<Mutex<Watch>> = LazyLock::new(Default::default);

/// The background loop.
pub async fn watch(state: AppState) {
    let mut asked = false;
    loop {
        look(&state, asked).await;
        // A client that starts with Ryokan is let off until then.
        let pause = notifications::dc_unreachable_grace_left(&state).unwrap_or(EVERY);
        asked = tokio::select! {
            _ = tokio::time::sleep(pause) => false,
            _ = ASKED.notified() => {
                tokio::time::sleep(SETTLE).await;
                true
            }
        };
    }
}

/// Run the checks now and publish what they find. `asked`: it was asked
/// for, so the disks are looked at though it isn't their turn, and what
/// doesn't answer is listed though it may only be starting.
pub async fn look(state: &AppState, asked: bool) {
    let mut watch = WATCH.lock().await;
    if let Some(issues) = watch.look(state, asked).await {
        *CURRENT.write().unwrap() = Arc::new(issues);
    }
}

impl Watch {
    /// One look: what is wrong now, with the notifications for what is new
    /// and what is over sent. `None` when the settings can't be read, which
    /// says neither that all is fine nor that it isn't.
    pub(crate) async fn look(&mut self, state: &AppState, asked: bool) -> Option<Vec<Issue>> {
        let cfg = match config::get_config(&state.db).await {
            Ok(cfg) => cfg.unwrap_or_default(),
            Err(e) => {
                tracing::warn!("health: reading the settings failed: {e}");
                return None;
            }
        };
        let due = self.disks_at.is_none_or(|at| at.elapsed() >= DISKS_EVERY);
        if asked || due || !self.disks.is_empty() {
            self.look_at_the_disks(state, &cfg).await;
        }
        let starting = notifications::dc_unreachable_grace_left(state).is_some();
        let mut issues = checks::all(state, &cfg, starting && !asked).await;
        issues.extend(self.disks.iter().cloned());
        issues.sort_by_key(|issue| std::cmp::Reverse(issue.level));
        if !starting {
            let (new, over) = changes(&mut self.told, &issues);
            for issue in over {
                let event = NotificationEvent::HealthRestored {
                    check: issue.check.to_string(),
                    message: issue.message,
                };
                notifications::dispatch(&state.notification_providers, state.db.clone(), event);
            }
            for issue in new {
                tell(state, issue).await;
            }
        }
        Some(issues)
    }

    async fn look_at_the_disks(&mut self, state: &AppState, cfg: &Config) {
        self.disks_at = Some(Instant::now());
        if self
            .hanging
            .as_ref()
            .is_some_and(|look| !look.is_finished())
        {
            return;
        }
        let (db, cfg) = (state.db.clone(), cfg.clone());
        let found = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut look = tokio::spawn({
            let found = found.clone();
            async move { checks::disks(&db, &cfg, &found).await }
        });
        let hangs = tokio::time::timeout(DISKS_TIMEOUT, &mut look)
            .await
            .is_err();
        self.hanging = hangs.then_some(look);
        self.disks = found.lock().unwrap().clone();
    }
}

async fn tell(state: &AppState, issue: Issue) {
    match issue.told_by {
        ToldBy::HealthIssue => {
            let event = NotificationEvent::HealthIssue {
                check: issue.check.to_string(),
                level: issue.level.as_str().to_string(),
                message: issue.message,
            };
            notifications::dispatch(&state.notification_providers, state.db.clone(), event);
        }
        ToldBy::ClientEvent { id, kind, reason } => {
            notifications::emit_download_client_unreachable(state, id, &kind, &reason).await;
        }
        ToldBy::OwnEvent => {}
    }
}

/// What is new and what is over since the last look, by `told`, which is
/// brought up to date.
fn changes(told: &mut HashMap<Key, Issue>, issues: &[Issue]) -> (Vec<Issue>, Vec<Issue>) {
    let now: HashMap<Key, &Issue> = issues
        .iter()
        .filter(|issue| issue.level > Level::Notice)
        .map(|issue| (issue.key(), issue))
        .collect();
    let over = told
        .extract_if(|key, _| !now.contains_key(key))
        .map(|(_, issue)| issue)
        .collect();
    let mut new = Vec::new();
    for (key, issue) in now {
        if let Entry::Vacant(place) = told.entry(key) {
            place.insert(issue.clone());
            new.push(issue.clone());
        }
    }
    (new, over)
}
