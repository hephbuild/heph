//! What the build events say of an on-demand asset download
//! ([`BuildEventKind::PluginAssetDownloadStart`] and the five beside it).
//!
//! One [`Report`] per fetch, which [`AssetFetches`](super::AssetFetches)
//! shares between everyone who waits on it. Each of them takes a [`Seat`] for
//! as long as it waits; the events go to the requests that have one:
//!
//! - A request hears of a download from the moment it begins, or from the
//!   moment it joins one under way, until the download ends or its last seat
//!   goes, whichever is first. It is told of an end exactly once.
//! - Nothing is sent before the server is asked: an asset another process put
//!   in the store meanwhile, or a file copied from beside the manifest, has no
//!   events.
//! - Every event leaves under the report's lock, so they are in order.
//!
//! Requests are held weakly: a download never keeps a request, and so its
//! event stream, open.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use hcore::events::{DownloadOutcome, PLUGIN_ASSET_PROGRESS_EVERY_MS};

use crate::engine::event::{BuildEvent, BuildEventKind, FetchScope, now_unix_ms};
use crate::engine::request_state::{RequestRegistry, RequestState, RequestStateData};

const PROGRESS_EVERY: Duration = Duration::from_millis(PLUGIN_ASSET_PROGRESS_EVERY_MS);

/// The longest text kept of a failure.
const ERROR_MAX: usize = 200;

tokio::task_local! {
    /// The target whose wait the current task polls; see [`waiting`].
    static WAITING: Who;
}

/// Who waits for a download, as its events name them.
#[derive(Clone, Default)]
pub(crate) struct Who(Vec<Party>);

#[derive(Clone)]
struct Party {
    request: Weak<RequestStateData>,
    /// The waiting target, and the credential fetch it runs for, if any.
    /// `None` for a plugin's own `ctx.asset`.
    target: Option<(String, Option<FetchScope>)>,
}

impl Who {
    /// `addr`, a target of `rs`. Nobody, when no one listens to `rs`.
    fn target(rs: &RequestState, addr: &hmodel::htaddr::Addr) -> Self {
        if !rs.has_listeners() {
            return Self::default();
        }
        Self(vec![Party {
            request: Arc::downgrade(&rs.data()),
            target: Some((addr.format(), rs.fetch_scope())),
        }])
    }

    /// The target the current task waits for, under [`waiting`].
    pub(super) fn current() -> Self {
        WAITING.try_with(Self::clone).unwrap_or_default()
    }

    /// A plugin's own `ctx.asset`: the protocol does not say which request or
    /// target the call is for, so every request the engine has now hears of
    /// the download, and no target is named.
    pub(super) fn every_request(requests: &RequestRegistry) -> Self {
        let live: Vec<Arc<RequestState>> = match requests.lock() {
            Ok(requests) => requests.values().filter_map(Weak::upgrade).collect(),
            Err(_) => return Self::default(),
        };
        Self(
            live.iter()
                .filter(|rs| rs.has_listeners())
                .map(|rs| Party {
                    request: Arc::downgrade(&rs.data()),
                    target: None,
                })
                .collect(),
        )
    }
}

/// Polls `pending` (a [`Content::pending`](hcore::hartifactcontent::Content))
/// as a wait of `rs`' target `addr`, so a download it waits for names it.
pub(crate) async fn waiting<T>(
    rs: &RequestState,
    addr: &hmodel::htaddr::Addr,
    pending: impl Future<Output = T>,
) -> T {
    WAITING.scope(Who::target(rs, addr), pending).await
}

/// One download, as its events tell it.
pub(super) struct Report {
    plugin: String,
    asset: String,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    phase: Phase,
    /// The last event about how far it is: what a request that joins now is
    /// told after the start.
    at: Option<BuildEventKind>,
    bytes: u64,
    total: Option<u64>,
    listeners: Vec<Listener>,
}

#[derive(Default, Clone, Copy)]
enum Phase {
    /// The server was not asked.
    #[default]
    Quiet,
    Running {
        id: u64,
        /// The last progress event, or the start.
        told: Instant,
    },
    Ended,
}

/// One request with a seat.
struct Listener {
    request: Weak<RequestStateData>,
    targets: Vec<Waiting>,
    /// Seats of a plugin's own.
    others: usize,
}

/// One waiting target of a [`Listener`].
struct Waiting {
    target: (String, Option<FetchScope>),
    seats: usize,
    /// The download that its `PluginAssetWaitStart` named, once sent. A
    /// `PluginAssetWaitEnd` must follow.
    told: Option<u64>,
}

/// The requests an event went to. Drop it only after the report's lock is
/// released: dropping the last hold on a request closes its hooks.
type Told = Vec<Arc<RequestStateData>>;

impl Listener {
    fn send(&self, told: &mut Told, fetch: Option<FetchScope>, kind: BuildEventKind) {
        if let Some(request) = self.request.upgrade() {
            request.dispatch(BuildEvent {
                at_unix_ms: now_unix_ms(),
                kind,
                fetch,
            });
            told.push(request);
        }
    }

    /// Tells the request of every waiting target it does not know of.
    fn send_waits(&mut self, told: &mut Told, id: u64) {
        let mut targets = std::mem::take(&mut self.targets);
        for waiting in targets.iter_mut().filter(|w| w.told.is_none()) {
            waiting.told = Some(id);
            let (addr, fetch) = waiting.target.clone();
            let kind = BuildEventKind::PluginAssetWaitStart { addr, id };
            self.send(told, fetch, kind);
        }
        self.targets = targets;
    }
}

impl State {
    fn tell(&self, kind: &BuildEventKind) -> Told {
        let mut told = Told::new();
        for listener in &self.listeners {
            listener.send(&mut told, None, kind.clone());
        }
        told
    }

    fn progress(&self, id: u64) -> BuildEventKind {
        BuildEventKind::PluginAssetDownloadProgress {
            id,
            bytes: self.bytes,
            total_bytes: self.total,
        }
    }
}

impl Report {
    pub(super) fn new(plugin: &str, asset: &str) -> Self {
        Self {
            plugin: plugin.to_owned(),
            asset: asset.to_owned(),
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(&self, id: u64) -> BuildEventKind {
        BuildEventKind::PluginAssetDownloadStart {
            id,
            plugin: self.plugin.clone(),
            asset: self.asset.clone(),
        }
    }

    /// Counts `who` as waiting until the seat drops.
    pub(super) fn seat(self: &Arc<Self>, who: Who) -> Seat {
        let mut told = Told::new();
        let mut state = self.lock();
        let (phase, at) = (state.phase, state.at.clone());
        for party in &who.0 {
            let known = |l: &Listener| l.request.ptr_eq(&party.request);
            let i = match state.listeners.iter().position(known) {
                Some(i) => i,
                None => {
                    let listener = Listener {
                        request: Weak::clone(&party.request),
                        targets: Vec::new(),
                        others: 0,
                    };
                    if let Phase::Running { id, .. } = phase {
                        listener.send(&mut told, None, self.start(id));
                        if let Some(at) = &at {
                            listener.send(&mut told, None, at.clone());
                        }
                    }
                    state.listeners.push(listener);
                    state.listeners.len() - 1
                }
            };
            let Some(listener) = state.listeners.get_mut(i) else {
                continue;
            };
            let Some(target) = &party.target else {
                listener.others += 1;
                continue;
            };
            let known = |w: &&mut Waiting| w.target.0 == target.0;
            match listener.targets.iter_mut().find(known) {
                Some(waiting) => waiting.seats += 1,
                None => listener.targets.push(Waiting {
                    target: target.clone(),
                    seats: 1,
                    told: None,
                }),
            }
            if let Phase::Running { id, .. } = phase {
                listener.send_waits(&mut told, id);
            }
        }
        drop(state);
        Seat {
            report: Arc::clone(self),
            who,
        }
    }

    /// The download ended with `got`, or was never one.
    pub(super) fn end<T>(&self, got: &anyhow::Result<T>) {
        let mut state = self.lock();
        let Phase::Running { id, .. } = state.phase else {
            return;
        };
        let (outcome, error) = match got {
            Ok(_) => (DownloadOutcome::Done, None),
            Err(err) if hplugin::error::is_cancelled(err) => (DownloadOutcome::Cancelled, None),
            Err(err) => (DownloadOutcome::Failed, Some(words(err))),
        };
        state.phase = Phase::Ended;
        let told = state.tell(&BuildEventKind::PluginAssetDownloadEnd {
            id,
            outcome,
            bytes: state.bytes,
            error,
        });
        drop(state);
        drop(told);
    }

    /// `bytes` more at `now`: whether, and what, to say of it.
    fn wrote_at(&self, bytes: u64, now: Instant) {
        let mut state = self.lock();
        state.bytes += bytes;
        let Phase::Running { id, told } = state.phase else {
            return;
        };
        if now.saturating_duration_since(told) < PROGRESS_EVERY {
            return;
        }
        state.phase = Phase::Running { id, told: now };
        let kind = state.progress(id);
        let told = state.tell(&kind);
        state.at = Some(kind);
        drop(state);
        drop(told);
    }
}

/// `err` in a few words that hold no url: the request's own failure, or the
/// innermost cause, whose text is the store's or the system's.
fn words(err: &anyhow::Error) -> String {
    hfetch::failure_words(err).unwrap_or_else(|| {
        let cause = err.root_cause().to_string();
        cause.chars().take(ERROR_MAX).collect()
    })
}

impl hplugin_store::Watch for Report {
    fn trying(&self) {
        static IDS: AtomicU64 = AtomicU64::new(1);
        let mut state = self.lock();
        state.bytes = 0;
        state.total = None;
        let now = Instant::now();
        let mut told;
        match state.phase {
            Phase::Quiet => {
                let id = IDS.fetch_add(1, Ordering::Relaxed);
                state.phase = Phase::Running { id, told: now };
                told = state.tell(&self.start(id));
                for listener in &mut state.listeners {
                    listener.send_waits(&mut told, id);
                }
            }
            Phase::Running { id, .. } => {
                state.phase = Phase::Running { id, told: now };
                let kind = state.progress(id);
                told = state.tell(&kind);
                state.at = Some(kind);
            }
            Phase::Ended => return,
        }
        drop(state);
        drop(told);
    }

    fn total(&self, bytes: u64) {
        self.lock().total = Some(bytes);
    }

    fn wrote(&self, bytes: u64) {
        self.wrote_at(bytes, Instant::now());
    }

    fn retrying(&self, attempt: usize, wait: Duration, err: &anyhow::Error) {
        let mut state = self.lock();
        let Phase::Running { id, .. } = state.phase else {
            return;
        };
        let kind = BuildEventKind::PluginAssetDownloadRetry {
            id,
            attempt: u32::try_from(attempt).unwrap_or(u32::MAX),
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            reason: words(err),
        };
        let told = state.tell(&kind);
        state.at = Some(kind);
        drop(state);
        drop(told);
    }
}

/// One wait on a download, for as long as it lives.
pub(super) struct Seat {
    report: Arc<Report>,
    who: Who,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut told = Told::new();
        let mut state = self.report.lock();
        let (phase, bytes) = (state.phase, state.bytes);
        for party in &self.who.0 {
            let known = |l: &Listener| l.request.ptr_eq(&party.request);
            let Some(i) = state.listeners.iter().position(known) else {
                continue;
            };
            let Some(listener) = state.listeners.get_mut(i) else {
                continue;
            };
            match &party.target {
                None => listener.others = listener.others.saturating_sub(1),
                Some(target) => {
                    let known = |w: &&mut Waiting| w.target.0 == target.0;
                    let Some(waiting) = listener.targets.iter_mut().find(known) else {
                        continue;
                    };
                    waiting.seats = waiting.seats.saturating_sub(1);
                    if waiting.seats == 0 {
                        let id = waiting.told;
                        listener.targets.retain(|w| w.seats > 0);
                        if let Some(id) = id {
                            let (addr, fetch) = target.clone();
                            let kind = BuildEventKind::PluginAssetWaitEnd { addr, id };
                            listener.send(&mut told, fetch, kind);
                        }
                    }
                }
            }
            if listener.others == 0 && listener.targets.is_empty() {
                let listener = state.listeners.remove(i);
                if let Phase::Running { id, .. } = phase {
                    listener.send(
                        &mut told,
                        None,
                        BuildEventKind::PluginAssetDownloadEnd {
                            id,
                            outcome: DownloadOutcome::Cancelled,
                            bytes,
                            error: None,
                        },
                    );
                }
            }
        }
        drop(state);
        drop(told);
    }
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
