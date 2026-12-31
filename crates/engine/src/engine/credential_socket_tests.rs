//! The helper socket against a fake host: who may ask, what it answers with,
//! and that it is removed when its run ends.

use super::*;
use crate::engine::credential::{Acquired, CredentialCell, Rerun};
use crate::engine::credential_flight::{FlightKind, FlightOutcome, Phase};
use crate::engine::credential_refresh::Clock;
use crate::engine::credential_store::CredentialStore;
use crate::engine::live_credential::{FakeRun, LiveRun, Refresher};
use futures::FutureExt as _;
use hbuiltins::plugincredential::{CredentialDef, SourceDecl, SourceKind};
use hplugin::credential::Material;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// Answers `answer:<token field>`.
#[derive(Default)]
struct FakeHost {
    responded: AtomicUsize,
}

/// The chosen source, as a refresh runs it again. It mints `fresh`, and can
/// wait until the test lets it finish.
#[derive(Default)]
struct Source {
    refreshes: AtomicUsize,
    /// Notified when a refresh starts.
    refreshing: tokio::sync::Notify,
    /// When set, a refresh waits for a permit.
    gate: Option<Arc<tokio::sync::Semaphore>>,
    /// What a refresh fails with, when set.
    fail: parking_lot::Mutex<Option<Failure>>,
}

/// How a [`Source`] refresh fails.
#[derive(Clone, Copy, Debug)]
enum Failure {
    /// The source failed: a lapsed sign-in.
    Source,
    /// The request was cancelled.
    Cancelled,
    /// A sign-in held the credential lock past the bound.
    Busy,
}

#[async_trait::async_trait]
impl HelperHost for FakeHost {
    fn reads_request(&self, component: &str) -> anyhow::Result<bool> {
        Ok(component == "reads")
    }

    async fn respond(&self, _component: &str, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        self.responded.fetch_add(1, Ordering::SeqCst);
        // This fake presenter's protocol has one write word, answered with
        // nothing, as a read-only helper answers a write.
        if req.operation.as_deref() == Some("store") {
            return Ok(Vec::new());
        }
        let token = req
            .material
            .fields
            .get("token")
            .cloned()
            .unwrap_or_default();
        Ok(format!("answer:{token}:{}", req.stdin).into_bytes())
    }
}

fn cred_addr() -> Addr {
    hmodel::htaddr::parse_addr("//auth:cred").expect("addr")
}

/// The source's run, as the refresher drives it.
fn run_of(source: &Arc<Source>) -> FakeRun {
    let source = Arc::clone(source);
    Arc::new(move || {
        let source = Arc::clone(&source);
        async move {
            source.refreshes.fetch_add(1, Ordering::SeqCst);
            source.refreshing.notify_one();
            if let Some(gate) = &source.gate {
                drop(gate.acquire().await?);
            }
            // Copied out: the guard is not held across the return.
            let fail = *source.fail.lock();
            let credential = cred_addr();
            match fail {
                None => Ok(Rerun::Acquired(Acquired {
                    acquired_at: SystemTime::now(),
                    ..acquired(material("fresh", None))
                })),
                // The error that a refresh's flight gives when the
                // credential's own source fails.
                Some(Failure::Source) => Err(anyhow::anyhow!("the CLI exited 1: session expired")
                    .context(crate::engine::credential::AcquireFailed {
                        addr: credential,
                        source: "exec(cli)".to_string(),
                        sign_in: false,
                        remember: true,
                    })),
                Some(Failure::Cancelled) => Err(hplugin::error::CancelledError.into()),
                Some(Failure::Busy) => Ok(Rerun::Busy),
            }
        }
        .boxed()
    })
}

fn env_def() -> CredentialDef {
    CredentialDef {
        sources: vec![SourceDecl {
            kind: SourceKind::Env {
                fields: Default::default(),
                names: vec!["X".to_string()],
                yields: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        }],
        present: None,
        ttl: None,
        persist: true,
    }
}

fn material(token: &str, expires_at: Option<u64>) -> Material {
    Material {
        fields: [("token".to_string(), token.to_string())].into(),
        expires_at,
        ..Material::default()
    }
}

/// Material that lapsed an hour ago.
fn lapsed(token: &str) -> Material {
    let past = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        - 3600;
    material(token, Some(past))
}

fn acquired(material: Material) -> Acquired {
    Acquired {
        memory_only: false,
        material,
        source: "exec(test)".to_string(),
        source_index: 0,
        acquired_at: SystemTime::now() - Duration::from_secs(7200),
        key: "k".to_string(),
        flight_key: "k".to_string(),
        from_disk: false,
        env_derived: false,
        kept: None,
        derived_from: Vec::new().into(),
    }
}

/// An entry holding `held` on `cell`, whose source is never re-run here.
fn entry(component: &str, cell: Arc<CredentialCell>, held: Material) -> NewEntry {
    entry_with(
        component,
        cell,
        held,
        &Arc::default(),
        Path::new("/nonexistent/heph-socket-tests"),
    )
}

/// An entry holding `held` on `cell`, refreshed from `source`, with its
/// material store under `home`.
fn entry_with(
    component: &str,
    cell: Arc<CredentialCell>,
    held: Material,
    source: &Arc<Source>,
    home: &Path,
) -> NewEntry {
    let addr = cred_addr();
    let live = LiveCredential::with_parts(
        &addr,
        acquired(held),
        cell,
        Arc::new(Refresher::fake(env_def(), 0, run_of(source))),
        CredentialStore::new(home),
        Clock::fake(SystemTime::now()).0,
        LiveRun::detached(),
    );
    NewEntry {
        addr,
        component: component.to_string(),
        config: serde_json::Value::Null,
        live,
        nested: None,
    }
}

/// A root short enough for `sun_path`: the default temp dir on macOS is not.
fn short_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("hc")
        .tempdir_in("/tmp")
        .expect("tempdir")
}

/// The socket files in `root`'s private directory.
fn socket_files(root: &Path) -> Vec<PathBuf> {
    let dir = root.join(format!("heph-{}", rustix::process::geteuid().as_raw()));
    std::fs::read_dir(dir)
        .map(|rd| rd.map(|e| e.expect("entry").path()).collect())
        .unwrap_or_default()
}

/// The helper's side, off the runtime, as the helper process runs it.
async fn ask_off_thread(path: &Path, token: &str, presenter: &str) -> anyhow::Result<String> {
    let (path, token, presenter) = (path.to_path_buf(), token.to_string(), presenter.to_string());
    let out = tokio::task::spawn_blocking(move || {
        ask(&path, &token, &presenter, Some("get"), &b"host=h\n"[..])
    })
    .await
    .expect("join")?;
    Ok(String::from_utf8(out).expect("utf-8"))
}

/// A wrong token, another consumer's token and a foreign uid are refused, and
/// the presenter is never reached.
#[tokio::test]
async fn socket_refuses_a_wrong_token_or_uid() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let a = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind a");
    let b = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind b");
    let cell = Arc::new(CredentialCell::default());
    let token_a = a.add(entry("git", Arc::clone(&cell), material("secret-a", None)));
    let token_b = b.add(entry("git", cell, material("secret-b", None)));

    for (what, token, presenter, why) in [
        ("a wrong token", "0".repeat(token_a.len()), "git", "refused"),
        (
            "a token of another length",
            "short".to_string(),
            "git",
            "refused",
        ),
        (
            "another consumer's token",
            token_b.clone(),
            "git",
            "refused",
        ),
        (
            "its token through another presenter",
            token_a.clone(),
            "fixture.registry",
            "not `fixture.registry`",
        ),
    ] {
        let err = ask_off_thread(a.path(), &token, presenter)
            .await
            .expect_err(what);
        let msg = format!("{err:#}");
        assert!(msg.contains(why), "{what}: {msg}");
        assert!(!msg.contains("secret"), "{what}: {msg}");
        assert_eq!(host.responded.load(Ordering::SeqCst), 0, "{what}: {msg}");
    }

    // The peer's uid is checked before anything is read.
    let own = rustix::process::geteuid().as_raw();
    assert!(check_peer(Some(own.wrapping_add(1)), own).is_err());
    assert!(check_peer(None, own).is_err());
    assert!(check_peer(Some(own), own).is_ok());

    // Each socket answers its own token.
    assert_eq!(
        ask_off_thread(a.path(), &token_a, "git").await.expect("a"),
        "answer:secret-a:"
    );
    assert_eq!(
        ask_off_thread(b.path(), &token_b, "git").await.expect("b"),
        "answer:secret-b:"
    );
}

/// The run's frame owns the socket. The file is removed when the run exits,
/// when it is cancelled (its task aborted), and when it is abandoned on a
/// timeout.
#[tokio::test]
async fn helper_socket_is_unlinked_on_exit_cancel_and_timeout() {
    let root = short_root();
    let host: Arc<dyn HelperHost> = Arc::new(FakeHost::default());

    // Exit: the frame returns.
    let exited = {
        let socket = HelperSocket::bind(root.path(), Arc::clone(&host)).expect("bind");
        assert!(socket.path().exists());
        socket.path().to_path_buf()
    };
    assert!(!exited.exists(), "{exited:?} outlived its run");

    // Cancel: the frame's task is aborted while it holds the socket.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let run = tokio::spawn({
        let (root, host) = (root.path().to_path_buf(), Arc::clone(&host));
        async move {
            let socket = HelperSocket::bind(&root, host).expect("bind");
            drop(tx.send(socket.path().to_path_buf()));
            std::future::pending::<()>().await;
            drop(socket);
        }
    });
    let cancelled = rx.await.expect("bound");
    assert!(cancelled.exists());
    run.abort();
    assert!(run.await.expect_err("aborted").is_cancelled());
    assert!(
        !cancelled.exists(),
        "{cancelled:?} outlived its cancelled run"
    );

    // Timeout: the engine stops polling the frame.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let timed_out = tokio::time::timeout(Duration::from_millis(50), {
        let (root, host) = (root.path().to_path_buf(), Arc::clone(&host));
        async move {
            let socket = HelperSocket::bind(&root, host).expect("bind");
            drop(tx.send(socket.path().to_path_buf()));
            std::future::pending::<()>().await;
            drop(socket);
        }
    })
    .await;
    assert!(timed_out.is_err());
    let abandoned = rx.await.expect("bound");
    assert!(
        !abandoned.exists(),
        "{abandoned:?} outlived its timed-out run"
    );
    assert!(socket_files(root.path()).is_empty());
}

/// A dead process that had this pid can leave a file with the same name. The
/// bind replaces it and does not fail.
#[tokio::test]
async fn a_stale_socket_file_is_replaced() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let dir = root
        .path()
        .join(format!("heph-{}", rustix::process::geteuid().as_raw()));
    std::fs::create_dir(&dir).expect("dir");
    let leftover_socket = dir.join("stale-socket.sock");
    // A listener dropped without unlinking leaves its socket file behind.
    drop(std::os::unix::net::UnixListener::bind(&leftover_socket).expect("bind stale"));
    let leftover_file = dir.join("stale-file.sock");
    std::fs::write(&leftover_file, b"x").expect("write stale");

    for stale in [leftover_socket, leftover_file] {
        assert!(stale.exists());
        let socket = HelperSocket::bind_at(stale.clone(), Arc::clone(&host) as _)
            .unwrap_or_else(|e| panic!("{stale:?}: {e:#}"));
        let token = socket.add(entry("git", Arc::default(), material("m", None)));
        assert_eq!(
            ask_off_thread(&stale, &token, "git").await.expect("served"),
            "answer:m:"
        );
    }
}

/// `$TMPDIR` is never used: the socket goes under [`SOCKET_ROOT`]. The longest
/// name this process can give a socket fits the smaller `sun_path` (macOS's
/// 104 bytes) for any uid. A root that would not fit is refused with an error
/// that names the limit. The path is never truncated.
///
/// [`SOCKET_ROOT`]: hexecrunner::session::SOCKET_ROOT
#[test]
fn socket_path_fits_sun_path_with_a_long_tmpdir() {
    use hexecrunner::session::{SOCKET_ROOT, SUN_PATH_MIN, private_socket_path};
    let worst_name = socket_name_for(u32::MAX, u64::MAX);
    let worst = Path::new(SOCKET_ROOT)
        .join(format!("heph-{}", u32::MAX))
        .join(&worst_name);
    assert!(
        worst.as_os_str().len() < SUN_PATH_MIN,
        "{worst:?} is {} bytes",
        worst.as_os_str().len()
    );
    let placed = private_socket_path(Path::new(SOCKET_ROOT), &worst_name).expect("placed");
    assert!(placed.as_os_str().len() <= worst.as_os_str().len());

    let root = short_root();
    let long_root = root.path().join("t".repeat(SUN_PATH_MIN));
    let err =
        HelperSocket::bind(&long_root, Arc::new(FakeHost::default())).expect_err("over sun_path");
    assert!(format!("{err:#}").contains("104"), "{err:#}");
    assert!(!long_root.exists(), "nothing is created for a refused root");
}

/// A consumer has one socket, however many credentials it presents. At most
/// [`MAX_CONNECTIONS`] connections are served at once. The next one waits for
/// a slot, and does not cost another descriptor.
#[tokio::test]
async fn socket_fds_are_bounded_by_credentialed_consumers() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let socket = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind");
    let tokens: Vec<String> = (0..3)
        .map(|i| {
            socket.add(entry(
                "git",
                Arc::default(),
                material(&format!("m{i}"), None),
            ))
        })
        .collect();
    let other = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind other");
    assert_eq!(socket_files(root.path()).len(), 2, "one file per consumer");

    // Fill every slot with a peer that connects and says nothing.
    let mut idle: Vec<std::os::unix::net::UnixStream> = (0..MAX_CONNECTIONS)
        .map(|_| std::os::unix::net::UnixStream::connect(socket.path()).expect("connect"))
        .collect();
    let path = socket.path().to_path_buf();
    let token = tokens[2].clone();
    let mut waiting = tokio::spawn(async move { ask_off_thread(&path, &token, "git").await });
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut waiting)
            .await
            .is_err(),
        "connection {} was served with every slot taken",
        MAX_CONNECTIONS + 1
    );
    // Another consumer's socket still answers.
    let token = other.add(entry("git", Arc::default(), material("o", None)));
    assert_eq!(
        ask_off_thread(other.path(), &token, "git")
            .await
            .expect("other"),
        "answer:o:"
    );

    // A slot frees, and the waiting helper is served.
    drop(idle.pop());
    let answered = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("served once a slot freed")
        .expect("join")
        .expect("answered");
    assert_eq!(answered, "answer:m2:");
}

/// A running target's helper is answered from valid material, the cell's
/// current material included, without a refresh. A running fetch cannot make
/// it wait: a fetch holds no lock on the cell, and its flights are kept apart
/// from `current`.
#[tokio::test]
async fn valid_material_is_served_while_a_fetch_runs() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let source = Arc::new(Source::default());
    let socket = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind");

    // What was presented is still valid.
    let cell = Arc::new(CredentialCell::default());
    let presented = socket.add(entry_with(
        "git",
        Arc::clone(&cell),
        material("presented", None),
        &source,
        root.path(),
    ));
    // What was presented lapsed, but another frame stored fresh material.
    let stored_cell = Arc::new(CredentialCell::default());
    stored_cell.store(acquired(material("stored", None)));
    let stored = socket.add(entry_with(
        "git",
        Arc::clone(&stored_cell),
        lapsed("old"),
        &source,
        root.path(),
    ));
    // A fetch is running on each cell, and never ends.
    for c in [&cell, &stored_cell] {
        seed_running(c, "k");
        assert_eq!(c.flights.phase(), Some(Phase::Running));
    }

    let answers = tokio::time::timeout(Duration::from_secs(5), async {
        (
            ask_off_thread(socket.path(), &presented, "git").await,
            ask_off_thread(socket.path(), &stored, "git").await,
        )
    })
    .await
    .expect("served without waiting on the fetch");
    assert_eq!(answers.0.expect("presented"), "answer:presented:");
    assert_eq!(answers.1.expect("stored"), "answer:stored:");
    assert_eq!(source.refreshes.load(Ordering::SeqCst), 0);
    for c in [&cell, &stored_cell] {
        assert_eq!(c.flights.len(), 1, "the fetch is still in the air");
    }
}

/// Start a command flight on `key` in `cell` whose source never ends.
fn seed_running(cell: &CredentialCell, key: &str) {
    let _ = cell
        .flights
        .join_or_create(key, FlightKind::Command, |seed| {
            seed.phase.set(Phase::Running);
            futures::future::pending::<FlightOutcome>().boxed().shared()
        });
}

/// The presenter that reads a request gets the calling tool's stdin.
#[tokio::test]
async fn the_request_body_reaches_the_presenter() {
    let root = short_root();
    let socket = HelperSocket::bind(root.path(), Arc::new(FakeHost::default())).expect("bind");
    let token = socket.add(entry("reads", Arc::default(), material("m", None)));
    assert_eq!(
        ask_off_thread(socket.path(), &token, "reads")
            .await
            .expect("served"),
        "answer:m:host=h\n"
    );
}

/// The presenter answers a write operation. The socket forwards it with its
/// body like any other, and passes the presenter's empty answer through.
#[tokio::test]
async fn a_write_operation_is_forwarded_to_the_presenter() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let socket = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind");
    let token = socket.add(entry("reads", Arc::default(), material("m", None)));
    let path = socket.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        ask(&path, &token, "reads", Some("store"), &b"host=h\n"[..])
    })
    .await
    .expect("join")
    .expect("answered");
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(host.responded.load(Ordering::SeqCst), 1);
}

/// Lapsed material is refreshed once, from the chosen source, and the refresh
/// serves later requests.
#[tokio::test]
async fn lapsed_material_is_refreshed_once() {
    let root = short_root();
    let source = Arc::new(Source::default());
    let socket = HelperSocket::bind(root.path(), Arc::new(FakeHost::default())).expect("bind");
    let token = socket.add(entry_with(
        "git",
        Arc::default(),
        lapsed("old"),
        &source,
        root.path(),
    ));
    for _ in 0..2 {
        assert_eq!(
            ask_off_thread(socket.path(), &token, "git")
                .await
                .expect("served"),
            "answer:fresh:"
        );
    }
    assert_eq!(source.refreshes.load(Ordering::SeqCst), 1);
}

/// After one failed refresh, 100 concurrent and 100 serial helper calls during
/// the same expiry do not run the source again. Each fails fast, and names the
/// credential and the sign-in. Once a sign-in changes the store, the next call
/// refreshes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_refresh_is_not_rerun_per_call() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let source = Arc::new(Source {
        fail: parking_lot::Mutex::new(Some(Failure::Source)),
        ..Source::default()
    });
    let socket = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind");
    let token = socket.add(entry_with(
        "git",
        Arc::default(),
        lapsed("old"),
        &source,
        root.path(),
    ));
    let check = |err: anyhow::Error| {
        let msg = format!("{err:#}");
        assert!(msg.contains("//auth:cred"), "names the credential: {msg}");
        assert!(msg.contains("session expired"), "says why: {msg}");
    };

    let path = socket.path().to_path_buf();
    let calls: Vec<_> = (0..100)
        .map(|_| {
            let (path, token) = (path.clone(), token.clone());
            tokio::spawn(async move { ask_off_thread(&path, &token, "git").await })
        })
        .collect();
    for call in calls {
        check(
            tokio::time::timeout(Duration::from_secs(30), call)
                .await
                .expect("answered")
                .expect("join")
                .expect_err("the refresh failed"),
        );
    }
    assert_eq!(
        source.refreshes.load(Ordering::SeqCst),
        1,
        "concurrent calls"
    );

    for _ in 0..100 {
        let err = ask_off_thread(&path, &token, "git")
            .await
            .expect_err("remembered");
        assert!(
            format!("{err:#}").contains("heph auth login //auth:cred"),
            "the remedy: {err:#}"
        );
        check(err);
    }
    assert_eq!(source.refreshes.load(Ordering::SeqCst), 1, "serial calls");
    assert_eq!(host.responded.load(Ordering::SeqCst), 0);

    // A sign-in writes the entry, so the next call refreshes and is served.
    // The entry's material has already lapsed, so the refresh does not adopt
    // it from the store.
    *source.fail.lock() = None;
    sign_in(root.path());
    assert_eq!(
        ask_off_thread(&path, &token, "git").await.expect("served"),
        "answer:fresh:"
    );
    assert_eq!(source.refreshes.load(Ordering::SeqCst), 2);
}

/// Write the entry's store file (moving its stamp) with lapsed material,
/// which a refresh does not adopt.
fn sign_in(home: &Path) {
    CredentialStore::new(home)
        .put(
            "k",
            "//auth:cred",
            "exec(test)",
            &[],
            &lapsed("signed-in"),
            SystemTime::now() - Duration::from_secs(7200),
        )
        .expect("put");
}

/// When the store changes after a remembered failure, the source runs once
/// more. If it fails again, that failure is remembered too.
#[tokio::test]
async fn a_store_change_rearms_a_remembered_failure() {
    let root = short_root();
    let source = Arc::new(Source {
        fail: parking_lot::Mutex::new(Some(Failure::Source)),
        ..Source::default()
    });
    let socket = HelperSocket::bind(root.path(), Arc::new(FakeHost::default())).expect("bind");
    let token = socket.add(entry_with(
        "git",
        Arc::default(),
        lapsed("old"),
        &source,
        root.path(),
    ));
    // Each sign-in moves the entry's stamp and runs the source once more.
    // The store drops the lapsed entry when the refresh reads it, so the
    // failure that follows is remembered with the stamp of a missing entry.
    for (step, (signs_in, refreshes)) in [(false, 1), (false, 1), (true, 2), (false, 2), (true, 3)]
        .into_iter()
        .enumerate()
    {
        if signs_in {
            sign_in(root.path());
        }
        ask_off_thread(socket.path(), &token, "git")
            .await
            .expect_err("the source fails");
        assert_eq!(
            source.refreshes.load(Ordering::SeqCst),
            refreshes,
            "step {step}"
        );
    }
}

/// A cancelled refresh, or a sign-in that holds the credential lock, does not
/// mean that the source failed. Neither is remembered, and the next call
/// refreshes.
#[tokio::test]
async fn a_cancelled_or_busy_refresh_is_not_remembered() {
    for failure in [Failure::Cancelled, Failure::Busy] {
        let root = short_root();
        let source = Arc::new(Source {
            fail: parking_lot::Mutex::new(Some(failure)),
            ..Source::default()
        });
        let socket = HelperSocket::bind(root.path(), Arc::new(FakeHost::default())).expect("bind");
        let token = socket.add(entry_with(
            "git",
            Arc::default(),
            lapsed("old"),
            &source,
            root.path(),
        ));
        for _ in 0..2 {
            let err = ask_off_thread(socket.path(), &token, "git")
                .await
                .expect_err("the refresh failed");
            assert!(
                !format!("{err:#}").contains("heph auth login"),
                "{failure:?} replayed: {err:#}"
            );
        }
        assert_eq!(source.refreshes.load(Ordering::SeqCst), 2, "{failure:?}");
    }
}

/// When the run ends while a helper waits on a refresh, the helper fails with
/// the reason. Without this, the calling tool would get an empty answer.
#[tokio::test]
async fn a_helper_whose_socket_closes_mid_request_fails_loudly() {
    let root = short_root();
    let host = Arc::new(FakeHost::default());
    let source = Arc::new(Source {
        gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
        ..Source::default()
    });
    let socket = HelperSocket::bind(root.path(), Arc::clone(&host) as _).expect("bind");
    let new = entry_with("git", Arc::default(), lapsed("old"), &source, root.path());
    let live = Arc::clone(&new.live);
    let token = socket.add(new);
    let path = socket.path().to_path_buf();
    let waiting = tokio::spawn(async move { ask_off_thread(&path, &token, "git").await });
    source.refreshing.notified().await;

    assert!(!live.is_closed());
    drop(socket);
    assert!(
        live.is_closed(),
        "dropping the socket closes its live holds"
    );
    let err = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the helper returns once its socket closes")
        .expect("join")
        .expect_err("nothing to answer with");
    assert!(
        format!("{err:#}").contains("closed without answering"),
        "{err:#}"
    );
    assert_eq!(host.responded.load(Ordering::SeqCst), 0);
}

/// Answers with the token once the test opens it.
struct GatedHost {
    entered: tokio::sync::Semaphore,
    open: tokio::sync::Semaphore,
    ended: Arc<AtomicUsize>,
}

impl GatedHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: tokio::sync::Semaphore::new(0),
            open: tokio::sync::Semaphore::new(0),
            ended: Arc::default(),
        })
    }
}

#[async_trait::async_trait]
impl HelperHost for GatedHost {
    fn reads_request(&self, _: &str) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn respond(&self, _: &str, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        struct End(Arc<AtomicUsize>);
        impl Drop for End {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _end = End(Arc::clone(&self.ended));
        self.entered.add_permits(1);
        self.open.acquire().await.expect("the gate lives").forget();
        Ok(format!("{:?}", req.material.fields.values()).into_bytes())
    }
}

/// A run that ends while the presenter answers is sent no material. If its
/// live hold closed, the helper gets the reason instead. If the socket was
/// dropped, the call ends with the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_ends_while_the_presenter_answers_sends_no_material() {
    let root = short_root();
    let host = GatedHost::new();
    let socket =
        HelperSocket::bind(root.path(), Arc::clone(&host) as Arc<dyn HelperHost>).expect("bind");
    let entry = entry("p", Arc::default(), material("s3cret", None));
    let live = Arc::clone(&entry.live);
    let token = socket.add(entry);
    let path = socket.path().to_path_buf();

    let asking = || {
        let (path, token) = (path.clone(), token.clone());
        tokio::spawn(async move { ask_off_thread(&path, &token, "p").await })
    };
    let first = asking();
    host.entered.acquire().await.expect("entered").forget();
    let second = asking();
    host.entered.acquire().await.expect("entered").forget();

    live.close();
    host.open.add_permits(1);
    // Either of the two: one has entered before it is in line at the gate.
    let answered = futures::future::select(first, second);
    let (closed, other) = tokio::time::timeout(Duration::from_secs(5), answered)
        .await
        .expect("the one let through is answered")
        .factor_first();
    let closed = closed.expect("join").expect_err("the run ended");
    let msg = format!("{closed:#}");
    assert!(
        msg.contains("the run it was presented to has ended"),
        "{msg}"
    );
    assert!(!msg.contains("s3cret"), "{msg}");

    drop(socket);
    let err = tokio::time::timeout(Duration::from_secs(5), other)
        .await
        .expect("the helper returns once its socket closes")
        .expect("join")
        .expect_err("nothing to answer with");
    assert!(
        format!("{err:#}").contains("closed without answering"),
        "{err:#}"
    );
    assert_eq!(host.ended.load(Ordering::SeqCst), 2, "both calls ended");
}
