//! The credential helper's host socket (D6, D26).
//!
//! A tool that takes a credential *helper* (AWS `credential_process`, Docker
//! `credHelpers`, git `credential.helper`, a kubeconfig `exec`, a GCP
//! executable-sourced account) runs `heph __auth-helper` inside the target's
//! sandbox every time it wants a credential. That helper holds no material and
//! loads no engine or plugin: it forwards the calling tool's request here, to
//! a Unix socket the run's engine frame opens for its consumer, and passes the
//! answer through byte for byte. Nothing material for a helper presentation is
//! written to disk.
//!
//! # Lifetime
//!
//! One socket per consumer run that presents at least one helper credential,
//! bound lazily by the run's [`CredentialTeardown`] and owned by it: when the
//! run's frame lets go — the run exited, was cancelled, or was abandoned on a
//! timeout — the accept task and every in-flight handler are aborted and the
//! file is unlinked. Its path is short and in this user's private directory
//! from `execrunner::session` (`sun_path` is 104 bytes on macOS, 108 on Linux;
//! the smaller is the budget everywhere, and `$TMPDIR` is never consulted).
//!
//! # Who may ask
//!
//! The peer must run as this process's uid, and must present the token one of
//! this socket's credentials was given, compared in constant time. A token
//! names one credential of one consumer: another consumer's token is unknown
//! here, since that consumer has a socket of its own.
//!
//! # What it answers with
//!
//! The current material: the credential's cache cell when it holds usable
//! material from the same source, else what was presented, else a refresh
//! from the source the host chose (one at a time per credential). A failed
//! refresh is replayed to every later call until the material store changes,
//! as `heph auth login` changes it (D37). Readers never wait on a fetch, so
//! valid material is served while another frame fetches.
//! A refresh starts from the resolution that produced the presented material
//! and walks nothing: it joins or creates the command flight on that
//! resolution's key, so one source run serves the process, and a source that
//! only a walk can run again is refused as `RefreshCannot`. The owning
//! presenter renders the answer (`respond`); request
//! matching is the presenter's.
//!
//! [`CredentialTeardown`]: crate::engine::credential::CredentialTeardown

use crate::engine::credential::{Acquired, Chain, CredentialCell, Resolution};
use anyhow::Context as _;
use hmodel::htaddr::Addr;
use hplugin::credential::{HELPER_STDIN_MAX, Material, RespondRequest};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The helper's first frame: which credential (by token), through which
/// presenter component, for which operation. Its stdin, when the presenter
/// reads one, follows only after the host asks for it.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Hello {
    token: String,
    presenter: String,
    operation: Option<String>,
}

/// The largest hello frame accepted: a token, a component name and an
/// operation.
const HELLO_MAX: u32 = 16 * 1024;
/// How long a connection may take to say who it is. A peer that connects and
/// says nothing would otherwise hold a connection slot for the run's life.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections served at once per socket, which bounds the descriptors a
/// consumer can make this process hold.
pub(crate) const MAX_CONNECTIONS: usize = 32;

/// The host's reply to a hello: go on without a body.
const NO_BODY: u8 = b'N';
/// The host's reply to a hello: send the request body.
const SEND_BODY: u8 = b'B';
/// The answer follows, to EOF: the calling tool's stdout.
const ANSWER: u8 = b'O';
/// A refusal or failure follows, to EOF: a message for the helper's stderr.
const FAILED: u8 = b'E';

/// What the socket needs from the engine. A trait so the socket can be driven
/// in a unit test without one.
#[async_trait::async_trait]
pub(crate) trait HelperHost: Send + Sync + 'static {
    /// Whether the presenter reads a request body.
    fn reads_request(&self, component: &str) -> anyhow::Result<bool>;
    /// Render the answer, through the presenter registered as `component`.
    fn respond(&self, component: &str, req: &RespondRequest) -> anyhow::Result<Vec<u8>>;
    /// Re-acquire from the one source the host chose, under the chain the
    /// presented material was acquired under, starting from `kept`: the
    /// resolution that produced it.
    async fn refresh(
        &self,
        credential: &Addr,
        source_index: usize,
        chain: &Chain,
        kept: Option<Arc<Resolution>>,
    ) -> anyhow::Result<Material>;
    /// The material store's stamp, which a remembered failed refresh is held
    /// against: a change (a sign-in) re-arms the refresh (D37).
    fn store_stamp(&self) -> Option<SystemTime>;
}

/// One credential this socket answers for.
pub(crate) struct HelperEntry {
    token: String,
    addr: Addr,
    /// The presenter that answers it, which the helper must name.
    component: String,
    /// Its slice of the declaration, which it matches requests against.
    config: serde_json::Value,
    /// The source the host chose. A refresh uses it and no other.
    source_index: usize,
    cell: Arc<CredentialCell>,
    /// The chain the material was acquired under, which a refresh keys by.
    chain: Chain,
    /// The resolution that produced what was presented, which a refresh
    /// starts from.
    kept: Option<Arc<Resolution>>,
    /// What was presented, or last refreshed here.
    held: parking_lot::Mutex<(Material, SystemTime)>,
    /// One refresh at a time for this credential.
    refresh: tokio::sync::Mutex<()>,
    /// The last refresh's failure, replayed until the store changes (D37).
    failed: parking_lot::Mutex<Option<Failed>>,
}

/// A failed refresh, remembered (D37): during one expiry, every helper call
/// would otherwise re-run the source, a vendor CLI with a lapsed session.
struct Failed {
    /// The failure, as the helper was told it.
    message: String,
    /// The material store as it stood after the failure.
    store: Option<SystemTime>,
}

/// What a helper presentation registers on its consumer's socket.
pub(crate) struct NewEntry {
    pub(crate) addr: Addr,
    pub(crate) component: String,
    pub(crate) config: serde_json::Value,
    pub(crate) cell: Arc<CredentialCell>,
    /// The chain `acquired` was acquired under.
    pub(crate) chain: Chain,
    pub(crate) acquired: Acquired,
}

/// One consumer's helper socket. Dropping it aborts the accept task and every
/// handler, and unlinks the file.
pub(crate) struct HelperSocket {
    path: PathBuf,
    entries: Arc<parking_lot::RwLock<Vec<Arc<HelperEntry>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for HelperSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperSocket")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl HelperSocket {
    /// Bind a fresh socket in this user's private directory under `root`
    /// ([`hexecrunner::session::SOCKET_ROOT`] outside tests).
    pub(crate) fn bind(root: &Path, host: Arc<dyn HelperHost>) -> anyhow::Result<Self> {
        let path = hexecrunner::session::private_socket_path(root, &socket_name())
            .context("place the credential helper socket")?;
        Self::bind_at(path, host)
    }

    /// Bind at `path`, replacing whatever stale file is there: the directory
    /// is this user's and private, so a file at a name this process is about
    /// to use is left from a process that died with the same pid.
    fn bind_at(path: PathBuf, host: Arc<dyn HelperHost>) -> anyhow::Result<Self> {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_dir() => std::fs::remove_file(&path)
                .with_context(|| format!("remove the stale socket file {}", path.display()))?,
            _ => {}
        }
        let listener = tokio::net::UnixListener::bind(&path)
            .with_context(|| format!("bind the credential helper socket {}", path.display()))?;
        let entries = Arc::new(parking_lot::RwLock::new(Vec::new()));
        let uid = rustix::process::geteuid().as_raw();
        let task = tokio::spawn(serve(listener, Arc::clone(&entries), host, uid));
        Ok(Self {
            path,
            entries,
            task,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Answer for one more credential; returns the token its helper argv
    /// carries.
    pub(crate) fn add(&self, new: NewEntry) -> String {
        let token = new_token();
        self.entries.write().push(Arc::new(HelperEntry {
            token: token.clone(),
            addr: new.addr,
            component: new.component,
            config: new.config,
            source_index: new.acquired.source_index,
            cell: new.cell,
            chain: new.chain,
            kept: new.acquired.kept,
            held: parking_lot::Mutex::new((new.acquired.material, new.acquired.acquired_at)),
            refresh: tokio::sync::Mutex::new(()),
            failed: parking_lot::Mutex::new(None),
        }));
        token
    }
}

impl Drop for HelperSocket {
    fn drop(&mut self) {
        self.task.abort();
        drop(std::fs::remove_file(&self.path));
    }
}

/// Short and unique in this process: `sun_path` is the budget.
fn socket_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    socket_name_for(std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

fn socket_name_for(pid: u32, seq: u64) -> String {
    format!("cred-{pid}-{seq}.sock")
}

/// 244 random bits, hex.
fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Byte equality whose time does not depend on where the inputs differ.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Refuse a peer that does not run as this process's uid, or whose uid the
/// kernel did not report.
fn check_peer(peer_uid: Option<u32>, own_uid: u32) -> Result<(), &'static str> {
    if peer_uid == Some(own_uid) {
        Ok(())
    } else {
        Err("refused: the calling process does not run as this user")
    }
}

/// The credential `token` names. Every entry's token is compared, whichever
/// matches, so the time taken says nothing about which one or how close.
fn find_token<'a>(
    token: &str,
    entries: &'a [Arc<HelperEntry>],
) -> Result<&'a Arc<HelperEntry>, &'static str> {
    let mut found = None;
    for e in entries {
        if constant_time_eq(e.token.as_bytes(), token.as_bytes()) {
            found = Some(e);
        }
    }
    found.ok_or("refused: the token names no credential of this target")
}

async fn serve(
    listener: tokio::net::UnixListener,
    entries: Arc<parking_lot::RwLock<Vec<Arc<HelperEntry>>>>,
    host: Arc<dyn HelperHost>,
    uid: u32,
) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    // Owned here, so aborting this task aborts every handler with it.
    let mut handlers = tokio::task::JoinSet::new();
    loop {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        while handlers.try_join_next().is_some() {}
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Out of descriptors, most likely: back off rather than spin.
                tracing::debug!(error = %e, "credential helper socket: accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let (entries, host) = (Arc::clone(&entries), Arc::clone(&host));
        handlers.spawn(async move {
            handle(stream, &entries, host.as_ref(), uid).await;
            drop(slot);
        });
    }
}

async fn handle(
    mut stream: tokio::net::UnixStream,
    entries: &parking_lot::RwLock<Vec<Arc<HelperEntry>>>,
    host: &dyn HelperHost,
    uid: u32,
) {
    let reply = match answer(&mut stream, entries, host, uid).await {
        Ok(out) => (ANSWER, out),
        Err(e) => (FAILED, format!("{e:#}").into_bytes()),
    };
    let mut frame = Vec::with_capacity(1 + reply.1.len());
    frame.push(reply.0);
    frame.extend_from_slice(&reply.1);
    if let Err(e) = async {
        stream.write_all(&frame).await?;
        stream.shutdown().await
    }
    .await
    {
        tracing::debug!(error = %e, "credential helper socket: write the answer");
    }
}

async fn answer(
    stream: &mut tokio::net::UnixStream,
    entries: &parking_lot::RwLock<Vec<Arc<HelperEntry>>>,
    host: &dyn HelperHost,
    uid: u32,
) -> anyhow::Result<Vec<u8>> {
    // The uid before anything is read: another user's process is refused
    // without being heard.
    check_peer(stream.peer_cred().ok().map(|c| c.uid()), uid).map_err(anyhow::Error::msg)?;
    let hello = tokio::time::timeout(HELLO_TIMEOUT, read_hello(stream))
        .await
        .map_err(|_elapsed| anyhow::anyhow!("the helper sent no request"))??;
    let entry = {
        let entries = entries.read();
        Arc::clone(find_token(&hello.token, &entries).map_err(anyhow::Error::msg)?)
    };
    if entry.component != hello.presenter {
        anyhow::bail!(
            "credential {} is presented through the `{}` helper, not `{}`",
            entry.addr,
            entry.component,
            hello.presenter
        );
    }
    let reads = host.reads_request(&entry.component)?;
    stream
        .write_all(&[if reads { SEND_BODY } else { NO_BODY }])
        .await
        .context("ask the helper for its request")?;
    let stdin = if reads {
        let body = read_frame(stream, max_body())
            .await
            .context("read the calling tool's request")?;
        hplugin::credential::read_request(body.as_slice())?
    } else {
        String::new()
    };
    let material = current_material(&entry, host).await?;
    host.respond(
        &entry.component,
        &RespondRequest {
            operation: hello.operation,
            stdin,
            material,
            config: Some(entry.config.clone()),
        },
    )
}

/// One byte over the presenter's bound, so the host's check sees an
/// oversized request as oversized rather than as one cut to size.
fn max_body() -> u32 {
    u32::try_from(HELPER_STDIN_MAX + 1).unwrap_or(u32::MAX)
}

async fn read_hello(stream: &mut tokio::net::UnixStream) -> anyhow::Result<Hello> {
    let raw = read_frame(stream, HELLO_MAX)
        .await
        .context("read the helper's request")?;
    serde_json::from_slice(&raw).context("parse the helper's request")
}

async fn read_frame(stream: &mut tokio::net::UnixStream, max: u32) -> anyhow::Result<Vec<u8>> {
    let len = stream.read_u32().await?;
    if len > max {
        anyhow::bail!("a {len}-byte frame is over the {max}-byte bound");
    }
    let mut buf = vec![0; len as usize];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

/// The material to answer with: the cell's, when it is usable and from the
/// source the host chose; else what this socket holds; else the last
/// refresh's failure, while the store is unchanged; else a refresh, one at a
/// time. Reading never waits on a fetch. The refresh holds `entry.refresh`
/// while it waits on the command flight of this entry's credential, which
/// waits only on the flights of the credentials *its* source needs: the
/// waits follow the resolution DAG down, and a loop is refused before any
/// resolution exists, so they cannot close a cycle.
///
/// A failed refresh is remembered (D37) only when the command flight marked
/// it as this credential's own source failing in a flight a refresh started
/// (I-W6, [`remembered_failure`]). A cancel (D30), a refresh that left at
/// D33's bound (`Busy`: a sign-in that finishes writes the store anyway), a
/// first fetch it joined, a nested credential's failure, `InputsLapsed`,
/// `NestedNotMaterial` and `RunnerNotResolved` do not say the source fails.
///
/// [`remembered_failure`]: crate::engine::credential::remembered_failure
async fn current_material(entry: &HelperEntry, host: &dyn HelperHost) -> anyhow::Result<Material> {
    let usable = || {
        let now = SystemTime::now();
        if let Some(a) = entry.cell.usable_from(now, entry.source_index) {
            return Some(a.material);
        }
        let held = entry.held.lock();
        held.0.usable_at(now, held.1).then(|| held.0.clone())
    };
    if let Some(m) = usable() {
        return Ok(m);
    }
    replay_failure(entry, host)?;
    let _one = entry.refresh.lock().await;
    if let Some(m) = usable() {
        return Ok(m);
    }
    replay_failure(entry, host)?;
    let at = SystemTime::now();
    match host
        .refresh(
            &entry.addr,
            entry.source_index,
            &entry.chain,
            entry.kept.clone(),
        )
        .await
    {
        Ok(fresh) => {
            *entry.held.lock() = (fresh.clone(), at);
            Ok(fresh)
        }
        Err(e) => {
            if crate::engine::credential::remembered_failure(&e, &entry.addr) {
                // The stamp after the failure: the failed refresh itself may
                // have removed the lapsed entry.
                let store = host.store_stamp();
                *entry.failed.lock() = Some(Failed {
                    message: format!("{e:#}"),
                    store,
                });
            }
            Err(e)
        }
    }
}

/// Fail with the remembered refresh failure while the store is as it was
/// after it; forget it once the store changed.
fn replay_failure(entry: &HelperEntry, host: &dyn HelperHost) -> anyhow::Result<()> {
    let mut failed = entry.failed.lock();
    let Some(f) = failed.as_ref() else {
        return Ok(());
    };
    if f.store != host.store_stamp() {
        *failed = None;
        return Ok(());
    }
    anyhow::bail!(
        "{} (a refresh failed here before, and is not re-run until the credential store \
         changes: run `heph auth login {}`)",
        f.message,
        entry.addr
    )
}

/// The helper's side: ask the socket and return the calling tool's stdout.
///
/// Synchronous and std-only, since the helper is a short callback process that
/// must not start a runtime. `stdin` is read only when the presenter asks for
/// a body, bounded one byte over [`HELPER_STDIN_MAX`] so the host can refuse an
/// oversized one as such.
pub fn ask(
    socket: &Path,
    token: &str,
    presenter: &str,
    operation: Option<&str>,
    stdin: impl std::io::Read,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut stream = std::os::unix::net::UnixStream::connect(socket).with_context(|| {
        format!(
            "reach the credential helper socket {} — it answers only while the target it was \
             given to runs, so this target has finished, was cancelled or timed out",
            socket.display()
        )
    })?;
    let hello = serde_json::to_vec(&Hello {
        token: token.to_string(),
        presenter: presenter.to_string(),
        operation: operation.map(str::to_string),
    })
    .context("encode the helper request")?;
    write_frame(&mut stream, &hello)?;
    let closed = || {
        anyhow::anyhow!(
            "the credential helper socket {} closed without answering — its target ended",
            socket.display()
        )
    };
    let mut status = [0u8; 1];
    stream.read_exact(&mut status).map_err(|_e| closed())?;
    match status[0] {
        SEND_BODY => {
            let mut body = Vec::new();
            let limit = u64::try_from(HELPER_STDIN_MAX).unwrap_or(u64::MAX) + 1;
            stdin
                .take(limit)
                .read_to_end(&mut body)
                .context("read the calling tool's request from stdin")?;
            write_frame(&mut stream, &body)?;
            stream.read_exact(&mut status).map_err(|_e| closed())?;
        }
        NO_BODY => stream.read_exact(&mut status).map_err(|_e| closed())?,
        _ => {}
    }
    let mut rest = Vec::new();
    stream
        .read_to_end(&mut rest)
        .context("read the host's answer")?;
    match status[0] {
        ANSWER => Ok(rest),
        FAILED => anyhow::bail!("{}", String::from_utf8_lossy(&rest)),
        other => anyhow::bail!("the credential helper socket answered an unknown status {other}"),
    }
}

fn write_frame(stream: &mut std::os::unix::net::UnixStream, body: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let len = u32::try_from(body.len()).context("a helper request over 4 GiB")?;
    stream
        .write_all(&len.to_be_bytes())
        .and_then(|()| stream.write_all(body))
        .context("send the request to the credential helper socket")
}

#[cfg(test)]
#[path = "credential_socket_tests.rs"]
mod tests;
