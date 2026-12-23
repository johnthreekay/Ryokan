//! What the download clients have, and which of it is a grab's download.
//!
//! The import pass and the series page's poll both ask. [`Listings::take`]
//! lists the clients their grabs can be in, each once, and
//! [`Listings::find`] looks for one grab's download in those lists, and past
//! them where a list can lack a download its client still has.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use super::{retried, unlabeled};
use crate::models::download_clients;
use crate::models::grabbed_torrents::GrabbedTorrent;
use crate::services::datetime;
use crate::services::download_client::{DownloadClient, DownloadItem};
use crate::{AppState, DownloadClientPool};

/// How old a grab is before its client's list can say its download is gone:
/// a client takes a moment to list what it was just given.
const LISTED_BY_SECS: i64 = 60;

/// The list one client gave.
struct List {
    client: Arc<dyn DownloadClient>,
    /// By lowercase hash.
    items: HashMap<String, DownloadItem>,
    /// An import pass can run for minutes after it (a pack copied across
    /// filesystems, ffprobe timeouts), and "not in the list" is only as true
    /// as the list is recent.
    taken_at: Instant,
}

pub(crate) struct Listings {
    pool: Arc<DownloadClientPool>,
    /// Clients a grab names whose entry is gone from Settings. A client that
    /// is only switched off is not one: its downloads are still in it.
    deleted: HashSet<i64>,
    lists: HashMap<i64, List>,
    /// The clients that gave no list, and why.
    pub failed: Vec<(i64, String)>,
}

/// A grab's download, in the client that has it.
pub(crate) struct Download {
    pub client_id: i64,
    pub client: Arc<dyn DownloadClient>,
    pub item: DownloadItem,
    /// The client has it under a category or label that is not Ryokan's
    /// ([`unlabeled`]): imported, and left alone otherwise.
    pub elsewhere: bool,
}

pub(crate) enum Found {
    Here(Download),
    /// Not to be judged now: a client it could be in gave no list, or may
    /// not list it yet.
    Unknown,
    /// Every client it could be in says it does not have it. When their
    /// lists were taken.
    Gone(Instant),
}

impl Listings {
    /// Ask the clients `grabs` can be in, all at once. One that takes longer
    /// than `limit` gave no list.
    pub async fn take<'a>(
        state: &AppState,
        grabs: impl Iterator<Item = &'a GrabbedTorrent> + Clone,
        limit: Option<Duration>,
    ) -> Self {
        let pool = state.download_clients.read().await.clone();
        let named: BTreeSet<i64> = grabs
            .clone()
            .filter_map(|grab| grab.download_client_id)
            .collect();
        let mut deleted = HashSet::new();
        for id in named {
            if !pool.clients.contains_key(&id)
                && matches!(download_clients::get_by_id(&state.db, id).await, Ok(None))
            {
                deleted.insert(id);
            }
        }
        let mut listings = Self {
            pool,
            deleted,
            lists: HashMap::new(),
            failed: Vec::new(),
        };
        let asked: BTreeSet<i64> = grabs.flat_map(|grab| listings.could_be_in(grab)).collect();
        let answers = futures_util::future::join_all(asked.into_iter().filter_map(|id| {
            let client = listings.pool.clients.get(&id)?.clone();
            Some(async move {
                let list = client.list_scoped();
                let answer = match limit {
                    Some(limit) => tokio::time::timeout(limit, list)
                        .await
                        .unwrap_or_else(|_| Err("no answer in time".to_string())),
                    None => list.await,
                };
                (id, client, answer, Instant::now())
            })
        }))
        .await;
        for (id, client, answer, taken_at) in answers {
            match answer {
                Ok(items) => {
                    let items = items
                        .into_iter()
                        .map(|item| (item.hash.to_lowercase(), item))
                        .collect();
                    let list = List {
                        client,
                        items,
                        taken_at,
                    };
                    listings.lists.insert(id, list);
                }
                Err(e) => listings.failed.push((id, e)),
            }
        }
        listings
    }

    /// No client gave a list, so nothing can be said about any grab.
    pub fn is_empty(&self) -> bool {
        self.lists.is_empty()
    }

    /// The clients a grab can be in: the one it was sent to. One sent to no
    /// client Ryokan knows any more can be in any of its kind, as a client
    /// that was deleted and added again still has its downloads.
    fn could_be_in(&self, grab: &GrabbedTorrent) -> Vec<i64> {
        match grab.download_client_id {
            Some(id) if !self.sent_to_a_deleted_client(grab) => vec![id],
            _ => self.pool.could_hold(&grab.hash),
        }
    }

    /// The lists of every client the grab can be in. `None` when one is
    /// missing, or no client could have it: then a download that is not
    /// listed may still be there.
    fn all_lists(&self, grab: &GrabbedTorrent) -> Option<Vec<(i64, &List)>> {
        let ids = self.could_be_in(grab);
        let lists: Option<Vec<_>> = ids
            .into_iter()
            .map(|id| Some((id, self.lists.get(&id)?)))
            .collect();
        lists.filter(|lists| !lists.is_empty())
    }

    /// Whether the client the grab was sent to is gone from Settings.
    pub fn sent_to_a_deleted_client(&self, grab: &GrabbedTorrent) -> bool {
        grab.download_client_id
            .is_some_and(|id| self.deleted.contains(&id))
    }

    /// The listed item with the grab's hash. Its own client's word alone:
    /// [`Self::find`] also asks after one that is not listed.
    pub fn listed(&self, grab: &GrabbedTorrent) -> Option<Download> {
        let (client_id, list, item) = self.listed_in(grab)?;
        Some(Download {
            client_id,
            client: list.client.clone(),
            item: item.clone(),
            elsewhere: false,
        })
    }

    fn listed_in(&self, grab: &GrabbedTorrent) -> Option<(i64, &List, &DownloadItem)> {
        if grab.hash.is_empty() {
            return None;
        }
        let hash = grab.hash.to_lowercase();
        self.could_be_in(grab).into_iter().find_map(|id| {
            let list = self.lists.get(&id)?;
            Some((id, list, list.items.get(&hash)?))
        })
    }

    /// All that is listed where a grab with no hash can be, and whether only
    /// torrent clients listed it. `None` as for [`Self::find`]'s `Unknown`.
    pub fn candidates(&self, grab: &GrabbedTorrent) -> Option<(Vec<&DownloadItem>, bool)> {
        let lists = self.all_lists(grab)?;
        let torrents_only = lists
            .iter()
            .all(|(_, list)| list.client.protocol() == "torrent");
        let items = lists.iter().flat_map(|(_, list)| list.items.values());
        Some((items.collect(), torrents_only))
    }

    /// The grab's download. What the client's own list says of it is noted on
    /// the row: that it had Ryokan's label then, or that it runs under a new
    /// id, which the next look finds it by.
    ///
    /// The minute a grab is given to show up counts to when the list was
    /// taken, not to now: a slow pass would otherwise take a fresh grab for a
    /// removed one, since its row is written before the client is asked.
    pub async fn find(&self, db: &SqlitePool, grab: &GrabbedTorrent) -> Found {
        if let Some((_, list, _)) = self.listed_in(grab)
            && let Some(download) = self.listed(grab)
        {
            unlabeled::listed(db, grab, list.taken_at).await;
            return Found::Here(download);
        }
        let Some(lists) = self.all_lists(grab) else {
            return Found::Unknown;
        };
        let items = lists.iter().flat_map(|(_, list)| list.items.values());
        if retried::follow(db, grab, items).await {
            return Found::Unknown;
        }
        let Some(taken_at) = lists.iter().map(|(_, list)| list.taken_at).min() else {
            return Found::Unknown;
        };
        let age_when_listed = datetime::sqlite_age_secs(&grab.grabbed_at)
            .map(|age| age - taken_at.elapsed().as_secs() as i64);
        if age_when_listed.is_none_or(|age| age <= LISTED_BY_SECS) {
            return Found::Unknown;
        }
        let clients: Vec<_> = lists
            .iter()
            .map(|(id, list)| (*id, list.client.clone()))
            .collect();
        match unlabeled::ask(db, &clients, grab).await {
            unlabeled::Missing::Wait => Found::Unknown,
            unlabeled::Missing::Gone => Found::Gone(taken_at),
            unlabeled::Missing::Elsewhere(client_id, item) => {
                match self.pool.clients.get(&client_id) {
                    Some(client) => Found::Here(Download {
                        client_id,
                        client: client.clone(),
                        item: *item,
                        elsewhere: true,
                    }),
                    None => Found::Unknown,
                }
            }
        }
    }
}
