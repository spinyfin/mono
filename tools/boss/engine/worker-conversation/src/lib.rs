//! A worker run's conversation, read from the agent host's journal, in the
//! coordinator chat's item vocabulary.
//!
//! The journal is the only source, so a restarted engine or a late viewer
//! rebuilds the same items with the same ids. Nothing here touches the worker:
//! a slow or absent viewer costs it nothing.

mod feed;
mod rate_limit;
mod sanitize;
mod tail;
mod translate;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use boss_protocol::WorkerConversationView;
use boss_transcript_tail::raw::{self, Cursor};

use crate::feed::Feed;

/// Ticks between lookups of a watched run's status.
const LOOKUP_EVERY: u32 = 5;

/// Longest credential file read.
const CREDENTIAL_BYTES: usize = 64 << 10;

/// The credential in `path`, a file a run was launched with, for
/// [`RunInfo::secrets`]. The file sits where the worker can reach it, so it is
/// read like the journal: no links, and a bounded amount.
pub fn read_launch_credential(path: &Path) -> Option<String> {
    let chunk = raw::read_contained_sync(path, path.parent(), &Cursor::default(), CREDENTIAL_BYTES).ok()?;
    let text = String::from_utf8(chunk.data).ok()?;
    Some(text.trim().to_owned()).filter(|credential| !credential.is_empty())
}

/// What the engine knows about a run.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RunInfo {
    /// The agent host's ACP journal.
    pub journal: PathBuf,
    /// The sidecar of Bedrock responses, when the driver records one.
    pub throttle_events: Option<PathBuf>,
    /// Directory the journal must resolve inside, when the driver has one.
    pub root: Option<PathBuf>,
    /// The execution status shown with the conversation.
    pub status: String,
    /// Whether the worker may still be running.
    pub live: bool,
    /// Credentials the worker was launched with, to redact.
    #[builder(default)]
    pub secrets: Vec<String>,
}

/// Looks runs up. Called on a blocking thread.
pub trait RunSource: Send + Sync + 'static {
    /// The error says why the run has no conversation to show.
    fn lookup(&self, run_id: &str) -> Result<RunInfo, String>;
}

/// Where live updates go.
pub trait ViewSink: Send + Sync + 'static {
    /// Whether anyone still wants `run_id`'s updates.
    fn watched(&self, run_id: &str) -> impl Future<Output = bool> + Send;
    /// Must not wait for a slow viewer.
    fn publish(&self, run_id: &str, view: WorkerConversationView) -> impl Future<Output = ()> + Send;
}

/// Bounds on memory, message size and update delay.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Items held per watched run.
    pub window_items: usize,
    pub page_items: usize,
    pub max_page_items: usize,
    /// A page or update stops growing once it passes this.
    pub page_bytes: usize,
    pub poll: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            window_items: 2_000,
            page_items: 200,
            max_page_items: 500,
            page_bytes: 1 << 20,
            poll: Duration::from_millis(400),
        }
    }
}

type SharedFeed = Arc<Mutex<Option<Feed>>>;

/// Serves pages of any run's conversation and follows the watched ones.
pub struct ConversationHub<S> {
    source: Arc<S>,
    limits: Limits,
    /// One reading per watched run, shared by its pages and its updates so
    /// that no change falls between them.
    watched: Mutex<HashMap<String, SharedFeed>>,
}

impl<S: RunSource> ConversationHub<S> {
    pub fn new(source: S, limits: Limits) -> Self {
        Self {
            source: Arc::new(source),
            limits,
            watched: Mutex::default(),
        }
    }

    /// A page of `run_id`'s history, the newest when `before_seq` is `None`.
    pub async fn page(&self, run_id: &str, before_seq: Option<u64>, limit: Option<u32>) -> WorkerConversationView {
        let limit = limit
            .map_or(self.limits.page_items, |limit| limit as usize)
            .clamp(1, self.limits.max_page_items);
        let shared = lock(&self.watched).get(run_id).cloned();
        let (source, limits, run_id) = (self.source.clone(), self.limits, run_id.to_owned());
        let read = move || {
            let mut info = source.lookup(&run_id)?;
            let live = info.live;
            if let Some(shared) = shared {
                let mut slot = lock(&shared);
                let feed = slot.get_or_insert_with(|| Feed::new(info.clone(), limits, None));
                feed.set_info(info.clone());
                // Including the credentials this reading has seen before.
                info = feed.info().clone();
                feed.refresh().map_err(unreadable)?;
                if before_seq.is_none() || !feed.dropped_older() {
                    return finish(feed, before_seq, limit, live);
                }
            }
            let mut feed = Feed::new(info, limits, before_seq);
            feed.refresh().map_err(unreadable)?;
            finish(&feed, before_seq, limit, live)
        };
        match tokio::task::spawn_blocking(read).await {
            Ok(Ok(view)) => view,
            Ok(Err(reason)) => unavailable(reason),
            Err(err) => unavailable(format!("reading the conversation failed: {err}")),
        }
    }

    /// Pushes `run_id`'s changes to `sink` while it is watched. Call after the
    /// viewer has subscribed; calls for a run already followed do nothing.
    pub fn follow<V: ViewSink>(self: &Arc<Self>, run_id: &str, sink: V) {
        let mut watched = lock(&self.watched);
        if watched.contains_key(run_id) {
            return;
        }
        let shared = SharedFeed::default();
        watched.insert(run_id.to_owned(), shared.clone());
        drop(watched);
        tokio::spawn(self.clone().forward(run_id.to_owned(), shared, sink));
    }

    async fn forward<V: ViewSink>(self: Arc<Self>, run_id: String, shared: SharedFeed, sink: V) {
        let mut tick = 0u32;
        loop {
            if !sink.watched(&run_id).await {
                lock(&self.watched).remove(&run_id);
                // A viewer that arrived during the removal gets a new task.
                if !sink.watched(&run_id).await {
                    return;
                }
                let mut watched = lock(&self.watched);
                if watched.contains_key(&run_id) {
                    return;
                }
                watched.insert(run_id.clone(), shared.clone());
            }
            let (source, limits, id, shared) = (self.source.clone(), self.limits, run_id.clone(), shared.clone());
            let look_up = tick.is_multiple_of(LOOKUP_EVERY);
            tick = tick.wrapping_add(1);
            let read = move || {
                let mut slot = lock(&shared);
                if look_up || slot.is_none() {
                    let info = source.lookup(&id).ok()?;
                    match slot.as_mut() {
                        Some(feed) => feed.set_info(info),
                        None => *slot = Some(Feed::new(info, limits, None)),
                    }
                }
                let feed = slot.as_mut()?;
                // An unreadable journal is reported by the next page request.
                feed.refresh().ok()?;
                Some(feed.updates())
            };
            if let Ok(Some(views)) = tokio::task::spawn_blocking(read).await {
                for view in views {
                    sink.publish(&run_id, view).await;
                }
            }
            tokio::time::sleep(limits.poll).await;
        }
    }
}

fn finish(feed: &Feed, before_seq: Option<u64>, limit: usize, live: bool) -> Result<WorkerConversationView, String> {
    if !live && feed.is_empty() {
        return Err("this run's conversation journal is no longer available".to_owned());
    }
    Ok(feed.page(before_seq, limit))
}

fn unreadable(err: std::io::Error) -> String {
    format!("the conversation journal could not be read: {err}")
}

/// A view that says why there is nothing to show.
pub fn unavailable(reason: impl Into<String>) -> WorkerConversationView {
    WorkerConversationView {
        unavailable: Some(reason.into()),
        ..Default::default()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
