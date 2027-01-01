//! The single adopt path and the cell's refresh: single flight, failure memory
//! on the entry's own stamp, busy, the process cap, and the sources a refresh
//! cannot re-run.

use super::*;
use crate::engine::credential::{HeldCredentials, ResolvedCredential};
use crate::engine::run_log::{RunLogWriter, RunLogs, Stream};
use futures::FutureExt as _;
use hbuiltins::plugincredential::{Presentation, SourceKind};
use hdriver_support::redact::Needles;
use hplugin::driver::Deferred;
use hplugin_runtime::logs::log_redaction_holds;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

fn addr(name: &str) -> Addr {
    Addr::new(
        hmodel::htpkg::PkgBuf::from("auth"),
        name.to_string(),
        Default::default(),
    )
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `{token}`, expiring `life` seconds from now.
fn token(value: &str, life: u64) -> Material {
    Material {
        fields: [("token".to_string(), value.to_string())].into(),
        expires_at: Some(now_secs() + life),
        ..Material::default()
    }
}

fn acquired(material: Material, key: &str) -> Acquired {
    Acquired {
        memory_only: false,
        material,
        source: "env(X)".to_string(),
        source_index: 0,
        acquired_at: SystemTime::now(),
        key: key.to_string(),
        flight_key: key.to_string(),
        from_disk: false,
        env_derived: false,
        kept: None,
        derived_from: Vec::new().into(),
    }
}

fn def_of(kind: SourceKind, present: Option<Presentation>) -> CredentialDef {
    CredentialDef {
        sources: vec![SourceDecl {
            kind,
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        }],
        present,
        ttl: None,
        persist: true,
    }
}

fn env_def() -> CredentialDef {
    def_of(
        SourceKind::Env {
            fields: Default::default(),
            names: vec!["X".to_string()],
            yields: None,
        },
        None,
    )
}

/// A source run counting its calls, giving `token-<n>` for the n-th.
fn counting(calls: &Arc<AtomicUsize>, key: &str, life: u64) -> FakeRun {
    let calls = Arc::clone(calls);
    let key = key.to_string();
    Arc::new(move || {
        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
        let a = acquired(token(&format!("{key}-token-{n}"), life), &key);
        async move { Ok(Rerun::Acquired(a)) }.boxed()
    })
}

/// A source run that always fails, counting its calls. The failure is marked as
/// the command flight marks it: `//auth:c`'s own source failed, in a flight
/// that a refresh started. So the cell remembers it.
fn failing(calls: &Arc<AtomicUsize>) -> FakeRun {
    let calls = Arc::clone(calls);
    Arc::new(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        async {
            Err(
                anyhow::anyhow!("the vendor CLI says no").context(AcquireFailed {
                    addr: addr("c"),
                    source: "env(X)".to_string(),
                    sign_in: false,
                    remember: true,
                }),
            )
        }
        .boxed()
    })
}

fn clock() -> Clock {
    Clock::fake(SystemTime::now()).0
}

/// A live credential holding `held` under `key`, on its own cell.
fn live_on(
    cell: &Arc<CredentialCell>,
    run: FakeRun,
    home: &std::path::Path,
    held: Material,
    key: &str,
    live_run: LiveRun,
) -> Arc<LiveCredential> {
    LiveCredential::with_parts(
        &addr("c"),
        acquired(held, key),
        Arc::clone(cell),
        Arc::new(Refresher::fake(env_def(), 0, run)),
        CredentialStore::new(home),
        clock(),
        live_run,
    )
}

fn engine(dir: &std::path::Path) -> Arc<Engine> {
    let _rt = crate::engine::test_rt_enter();
    Arc::new(Engine::new(crate::engine::Config::for_tests(dir)).expect("engine"))
}

/// A run of `//auth:consumer` that was presented `held` as a templated file
/// (`tok` = `${token}`): its request state, its log (seeded with the held
/// token's needles), its teardown, and the index of the credential whose files
/// can be rewritten.
struct Run {
    rs: Arc<RequestState>,
    consumer: Addr,
    log: Arc<RunLog>,
    _log_guard: crate::engine::run_log::LiveGuard,
    teardown: crate::engine::credential::CredentialTeardown,
    files: Arc<RunFiles>,
    index: usize,
    _sandbox: tempfile::TempDir,
}

async fn present(engine: &Arc<Engine>, logs_dir: &std::path::Path, held: &Acquired) -> Run {
    let sandbox = tempfile::tempdir().expect("sandbox");
    let rs = engine.new_state();
    let consumer = addr("consumer");
    let present = Presentation {
        files: [("tok".to_string(), Deferred::new("${token}"))].into(),
        ..Presentation::default()
    };
    let rc = ResolvedCredential {
        addr: addr("c"),
        def: def_of(
            SourceKind::Env {
                fields: Default::default(),
                names: vec!["X".to_string()],
                yields: None,
            },
            Some(present),
        ),
        deferred: vec![],
    };
    let (_mounts, teardown) = engine
        .present_credentials(
            &rs,
            &consumer,
            &[],
            crate::engine::execute::SandboxLease::Invocation {
                dir: sandbox.path(),
            },
            &HeldCredentials::for_tests(vec![(rc, held.clone())]),
            None,
            None,
        )
        .await
        .expect("present");
    let files = Arc::clone(teardown.files().expect("the file qualifies"));
    let [(index, _)] = files.rewritable()[..] else {
        panic!("one rewritable credential");
    };
    let (log, guard) = RunLogs::new(logs_dir).create();
    log.set_needles(Needles::new(held.material.secrets()));
    Run {
        rs,
        consumer,
        log,
        _log_guard: guard,
        teardown,
        files,
        index,
        _sandbox: sandbox,
    }
}

impl Run {
    fn live_run(&self) -> LiveRun {
        LiveRun::new(
            &self.rs,
            Some(&self.consumer),
            Some(&self.log),
            Some((Arc::clone(&self.files), self.index)),
        )
    }

    fn scrubs(&self, value: &str) -> bool {
        self.rs.scrub_for(&[&self.consumer]).apply(value) != value
    }

    fn file(&self) -> PathBuf {
        let files = self.files.kept_files();
        let [file] = &files[..] else {
            panic!("one kept file: {files:?}");
        };
        file.clone()
    }
}

/// When the refreshed token's file is renamed into place, the token is already
/// held and in every redaction set (plugin logs, the consumer's failure scrub,
/// the run's live log). Otherwise the target could print it unscrubbed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshed_material_is_scrubbed_before_the_file_is_renamed() {
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "scrubbed-before-rename-key";
    let held = acquired(token("scrubbed-before-rename-old", 3600), key);
    let run = present(&engine, home.path(), &held).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let live = live_on(
        &cell,
        counting(&calls, key, 7200),
        home.path(),
        held.material.clone(),
        key,
        run.live_run(),
    );
    let new = format!("{key}-token-1");

    let seen = Arc::new(parking_lot::Mutex::new(None));
    {
        let (seen, rs, consumer, log, new, live) = (
            Arc::clone(&seen),
            Arc::clone(&run.rs),
            run.consumer.clone(),
            Arc::clone(&run.log),
            new.clone(),
            Arc::downgrade(&live),
        );
        run.files.set_before_rename(move |_| {
            let scrubbed = rs.scrub_for(&[&consumer]).apply(&new) != new;
            let held = live
                .upgrade()
                .is_some_and(|l| l.held().material.fields.get("token") == Some(&new));
            *seen.lock() = Some((
                log_redaction_holds(&new),
                scrubbed,
                log.needle_count(),
                held,
            ));
            Ok(())
        });
    }
    let outcome = live.refresh().await;
    assert!(
        matches!(
            outcome,
            Outcome::Refreshed {
                from: Origin::Source,
                written: Some(FilesWritten::Written { .. }),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        *seen.lock(),
        Some((true, true, 2, true)),
        "(plugin log set, failure scrub, run log needles, held) at the rename"
    );
    assert_eq!(std::fs::read_to_string(run.file()).expect("read"), new);
    drop(run.teardown);
}

/// The header values of an answer are scrubbed in every place where the material
/// is. The part after a scheme is also scrubbed by itself. The material and each
/// answer stay scrubbed until the run ends, however many answers it asks for and
/// however often the credential is refreshed.
#[tokio::test]
async fn an_answers_header_values_are_scrubbed_until_the_run_ends() {
    use hdriver_support::redact::KEPT_MATERIALS;
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "answer-redaction-key";
    let secret = "answer-redaction-token";
    let held = acquired(token(secret, 3600), key);
    let run = present(&engine, home.path(), &held).await;
    // The engine does this when it hands the material to a consumer.
    hplugin_runtime::logs::add_log_redaction(key, held.material.secrets());
    run.rs
        .add_scrub(&run.consumer, held.material.secrets().map(str::to_owned));
    let live = live_on(
        &Arc::default(),
        counting(&Arc::default(), key, 7200),
        home.path(),
        held.material.clone(),
        key,
        run.live_run(),
    );
    let signature = |i: usize| format!("answer-signature-{i:04}");
    let last = 39;
    for i in 0..=last {
        let header = format!("Scheme {}", signature(i));
        live.redact_answer([header.as_str(), "short"]);
        assert!(log_redaction_holds(&header), "{i}");
        assert!(log_redaction_holds(&signature(i)), "{i}");
        assert!(run.scrubs(&signature(i)), "{i}");
        assert!(log_redaction_holds(secret), "{i}");
        assert!(run.scrubs(secret), "{i}");
    }
    assert!(!log_redaction_holds("short"));
    // The run log's set has the material, and two values for each answer.
    assert_eq!(run.log.needle_count(), 1 + 2 * (last + 1));
    // The same answer again adds nothing.
    let held = run.rs.scrub_count(&run.consumer);
    live.redact_answer([format!("Scheme {}", signature(last)).as_str()]);
    assert_eq!(run.rs.scrub_count(&run.consumer), held);
    assert_eq!(run.log.needle_count(), 1 + 2 * (last + 1));

    // A signature that is material too: the refreshes take the material out.
    for i in 0..=KEPT_MATERIALS {
        let new = format!("answer-redaction-refresh-{i}");
        run.rs
            .rotate_scrub(&run.consumer, key, [signature(0).as_str()], [new.as_str()]);
        run.log
            .add_needles(key, [signature(0).as_str()], [new.as_str()]);
    }
    assert!(run.scrubs(&signature(0)));
    // A driver that still works after the teardown can log an answer.
    live.close();
    assert!(log_redaction_holds(&signature(0)));
    drop(live);
    assert!(!log_redaction_holds(&signature(0)));
    assert!(log_redaction_holds(secret));

    let text = format!("{} {}\n", signature(0), signature(last));
    // The log forwards the same text that it writes to its file. Read the
    // forwarded text, because the fixture has already deleted the directory.
    let mut sink = Vec::new();
    let mut writer = RunLogWriter::new(Arc::clone(&run.log), Stream::Stdout, Some(&mut sink));
    tokio::io::AsyncWriteExt::write_all(&mut writer, text.as_bytes())
        .await
        .expect("write");
    writer.finish().await;
    drop(writer);
    let logged = String::from_utf8(sink).expect("utf8");
    assert_eq!(logged, "[redacted] [redacted]\n");
    drop(run.teardown);
}

/// A signature is one of the header's `key=value` parts, and a log may show it
/// without the rest of the header. The ordinary words in the other parts must
/// stay readable.
#[tokio::test]
async fn an_answers_bare_signature_is_scrubbed_and_not_the_words_beside_it() {
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "answer-signature-key";
    let held = acquired(token("answer-signature-token", 3600), key);
    let run = present(&engine, home.path(), &held).await;
    let live = live_on(
        &Arc::default(),
        counting(&Arc::default(), key, 7200),
        home.path(),
        held.material.clone(),
        key,
        run.live_run(),
    );
    let signature = "0123456789abcdeffedcba98765432100123456789abcdeffedcba9876543210";
    let quoted = "c2lnbmVkLXdpdGgvYS1zbGFzaCs9PQ==";
    let scope = "KEYIDEXAMPLE/20130524/north-region-1/files";
    // It is as long as a secret, but it is the same in every answer.
    let names = "host;x-amz-content-sha256;x-amz-date";
    // One part is too long to be a header name, so it may be a secret.
    let list = "host;0123456789abcdeffedcba98";
    live.redact_answer([
        format!("Scheme Id={scope}, Names={names}, Signature={signature}").as_str(),
        format!("Other realm=\"files.example\",sig=\"{quoted}\",list={list}").as_str(),
    ]);
    for bare in [signature, quoted, scope, list] {
        assert!(log_redaction_holds(bare), "{bare}");
        assert!(run.scrubs(bare), "{bare}");
        assert!(
            run.scrubs(&format!("expected {bare}, got another")),
            "{bare}"
        );
    }
    for word in [
        "20130524",
        "north-region-1",
        names,
        "files.example",
        "Signature=",
    ] {
        assert!(!log_redaction_holds(word), "{word}");
        assert!(!run.scrubs(word), "{word}");
    }
    drop(run.teardown);
}

/// Run A refreshes and publishes in the cell. Run B's helper, asked next,
/// adopts the cell's material before it serves it, so the material is in the
/// failure scrub of B's consumer and in B's files. Without this, B's consumer
/// can leak a token that only run A scrubs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cell_material_served_by_another_runs_helper_is_scrubbed_for_this_consumer() {
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "cell-served-blocker-key";
    let held = acquired(token("cell-served-blocker-old", 30), key);
    let a = present(&engine, home.path(), &held).await;
    let b = present(&engine, home.path(), &held).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let refresher = Arc::new(Refresher::fake(env_def(), 0, counting(&calls, key, 7200)));
    let live = |run: &Run| {
        LiveCredential::with_parts(
            &addr("c"),
            held.clone(),
            Arc::clone(&cell),
            Arc::clone(&refresher),
            CredentialStore::new(home.path()),
            clock(),
            run.live_run(),
        )
    };
    let (live_a, live_b) = (live(&a), live(&b));
    let new = format!("{key}-token-1");

    assert!(matches!(live_a.refresh().await, Outcome::Refreshed { .. }));
    assert!(a.scrubs(&new));
    assert!(!b.scrubs(&new), "B has not adopted it yet");

    // B's helper: the held token is inside its skew margin, the cell has a
    // fresher one.
    let served = live_b.current().await.expect("served");
    assert_eq!(served.fields.get("token"), Some(&new));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no second source run");
    assert!(b.scrubs(&new), "B's consumer scrubs what B's helper served");
    assert_eq!(b.log.needle_count(), 2);
    assert_eq!(std::fs::read_to_string(b.file()).expect("read"), new);
    drop((a.teardown, b.teardown));
}

/// A known limitation: a run without log capture (an invocation's,
/// `log: None`) keeps the needles it was spawned with. A refreshed token that
/// the target prints to the terminal is not scrubbed there. The run's failure
/// scrub still gets the refreshed token, and the file is rewritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_without_log_capture_still_updates_the_failure_scrub() {
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "no-log-capture-key";
    let held = acquired(token("no-log-capture-old", 3600), key);
    let run = present(&engine, home.path(), &held).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    // This run gives the live credential no log. The test uses the run's own
    // log to stand for what the terminal scrubs with.
    let uncaptured = LiveRun::new(
        &run.rs,
        Some(&run.consumer),
        None,
        Some((Arc::clone(&run.files), run.index)),
    );
    let live = live_on(
        &cell,
        counting(&calls, key, 7200),
        home.path(),
        held.material.clone(),
        key,
        uncaptured,
    );
    let new = format!("{key}-token-1");
    assert!(!run.scrubs(&new), "the fixture has teeth");

    let outcome = live.refresh().await;
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert!(run.scrubs(&new), "the failure scrub learned the new token");
    assert!(log_redaction_holds(&new), "and the plugin log set");
    assert_eq!(
        run.log.needle_count(),
        1,
        "no log capture: the spawn-time needles stay as they were"
    );
    assert_eq!(std::fs::read_to_string(run.file()).expect("read"), new);
    drop(run.teardown);
}

/// The material of a refresh that finishes after teardown is held, and scrubbed
/// from plugin logs only. No file comes back, and the run's own redaction sets
/// do not change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_finishing_after_teardown_publishes_no_file_event_or_scrub() {
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "after-teardown-key";
    let held = acquired(token("after-teardown-old", 3600), key);
    let run = present(&engine, home.path(), &held).await;
    let file = run.file();
    let gate = Arc::new(tokio::sync::Notify::new());
    let fake: FakeRun = {
        let gate = Arc::clone(&gate);
        let key = key.to_string();
        Arc::new(move || {
            let gate = Arc::clone(&gate);
            let a = acquired(token(&format!("{key}-token-1"), 7200), &key);
            async move {
                gate.notified().await;
                Ok(Rerun::Acquired(a))
            }
            .boxed()
        })
    };
    let cell = Arc::new(CredentialCell::default());
    let live = live_on(
        &cell,
        fake,
        home.path(),
        held.material.clone(),
        key,
        run.live_run(),
    );
    let refreshing = tokio::spawn({
        let live = Arc::clone(&live);
        async move { live.refresh().await }
    });
    tokio::task::yield_now().await;
    let Run {
        teardown,
        rs,
        consumer,
        log,
        ..
    } = run;
    teardown.close().await;
    assert!(!file.exists());
    gate.notify_one();
    let outcome = refreshing.await.expect("join");
    let new = format!("{key}-token-1");
    assert!(
        matches!(outcome, Outcome::Refreshed { written: None, .. }),
        "{outcome:?}"
    );
    assert!(!file.exists() && !file.parent().is_some_and(Path::exists));
    assert_eq!(rs.scrub_for(&[&consumer]).apply(&new), new, "no scrub");
    assert_eq!(log.needle_count(), 1, "no needle");
    assert!(log_redaction_holds(&new), "plugin logs, always");
    assert_eq!(live.held().material.fields.get("token"), Some(&new));
}

/// A failed flight records its failure before it leaves the map, and a
/// refresh's flight reads the memory before its source runs.
///
/// The flight here has no waiter that records the failure after it. That is
/// the state when all its waiters detached, or between the removal of its map
/// entry and its waiters' `finish`. A refresh that found no flight and creates
/// the next one runs no source. A refresh that arrives later reads the memory.
#[tokio::test]
async fn a_failed_flight_is_remembered_before_it_leaves_the_map() {
    let home = tempfile::tempdir().expect("home");
    let key = "flight-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let store = Arc::new(CredentialStore::new(home.path()));
    let c = addr("c");
    let flight = || {
        crate::engine::credential::fake_flight(
            &cell,
            key,
            &c,
            &store,
            None,
            StoreHit::FresherThan(None),
            failing(&calls),
        )
    };
    let first = flight().await;
    assert!(first.is_err(), "the source failed");
    assert_eq!(cell.flights.len(), 0, "the flight left the map");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A refresh that missed the flight and creates the next one.
    let second = flight().await.expect_err("the remembered failure");
    assert!(
        crate::engine::credential::remembered_failure(&second, &addr("c")),
        "{second:#}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no second source run");

    // A refresh arriving after it.
    let live = live_on(
        &cell,
        failing(&calls),
        home.path(),
        token("old", 3600),
        key,
        LiveRun::detached(),
    );
    let again = live.refresh().await;
    assert!(
        matches!(
            again,
            Outcome::Failed {
                reason: FailReason::StoreStampUnchanged,
                ..
            }
        ),
        "{again:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no source run");
}

/// A flight can finish between a holder's own check of the cell and its join.
/// That holder then creates the next flight, which answers from what the first
/// published in the cell before it left the map. The source does not run a
/// second time. The command flight checks the cell again under the lock, and
/// the fake does the same.
#[tokio::test]
async fn a_flight_after_a_finished_one_answers_from_the_cell() {
    let home = tempfile::tempdir().expect("home");
    let key = "flight-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let store = Arc::new(CredentialStore::new(home.path()));
    let c = addr("c");
    let fake: FakeRun = {
        let calls = Arc::clone(&calls);
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let a = acquired(token("new", 7200), "flight-key");
            async move { Ok(Rerun::Acquired(a)) }.boxed()
        })
    };
    let held = token("old", 3600).expires_at;
    let flight = || {
        crate::engine::credential::fake_flight(
            &cell,
            key,
            &c,
            &store,
            None,
            StoreHit::FresherThan(held),
            Arc::clone(&fake),
        )
    };
    let first = flight().await.expect("the first run");
    assert!(matches!(first, Rerun::Acquired(_)), "{first:?}");
    assert_eq!(cell.flights.len(), 0, "the flight left the map");

    let second = flight().await.expect("the cell's material");
    let Rerun::Acquired(a) = second else {
        panic!("{second:?}");
    };
    assert_eq!(
        a.material.fields.get("token").map(String::as_str),
        Some("new")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no second source run");
}

/// A failed refresh is remembered on the cell until the entry's own stamp
/// moves. After a sign-in writes the entry, the next refresh runs the source.
#[tokio::test]
async fn a_failed_refresh_ahead_is_remembered_until_the_entry_changes() {
    let home = tempfile::tempdir().expect("home");
    let key = "remembered-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let held = token("remembered-old", 3600);
    let held_expires_at = held.expires_at;
    let live = live_on(
        &cell,
        failing(&calls),
        home.path(),
        held.clone(),
        key,
        LiveRun::detached(),
    );
    let first = live.refresh().await;
    assert!(
        matches!(&first, Outcome::Failed { reason: FailReason::SourceExit { code: None }, message, .. } if message.contains("says no")),
        "{first:?}"
    );
    // Another run on the same cell gets the failure too, with no source run.
    let other = live_on(
        &cell,
        failing(&calls),
        home.path(),
        held,
        key,
        LiveRun::detached(),
    );
    for l in [&live, &other] {
        let again = l.refresh().await;
        assert!(
            matches!(
                again,
                Outcome::Failed {
                    reason: FailReason::StoreStampUnchanged,
                    ..
                }
            ),
            "{again:?}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A sign-in writes the entry. It expires exactly when the held material
    // does, so the refresh does not adopt it as fresher and runs the source. A
    // second `token(.., 3600)` could be made in the next second, expire 1s
    // later, and be adopted instead.
    let signed_in = Material {
        expires_at: held_expires_at,
        ..token("signed-in", 0)
    };
    let store = CredentialStore::new(home.path());
    store
        .put(
            key,
            "//auth:c",
            "env(X)",
            &[],
            &signed_in,
            SystemTime::now(),
        )
        .expect("put");
    let rearmed = live.refresh().await;
    assert!(
        matches!(
            rearmed,
            Outcome::Failed {
                reason: FailReason::SourceExit { code: None },
                ..
            }
        ),
        "{rearmed:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Two refreshes of one cell. One fails while the other is between reading the
/// memory and joining. The failure is the other's answer, and no second source
/// run starts.
///
/// `entry` says whether the store holds an entry. Without one, there is no
/// stamp to read. With one, the failing refresh drops it as lapsed, so the
/// other has read a stamp that the failure is not remembered against.
async fn a_failure_recorded_since_a_refresh_began_is_its_answer(entry: bool) {
    let home = tempfile::tempdir().expect("home");
    let key = "interleaved-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let store = CredentialStore::new(home.path());
    if entry {
        let lapsed = Material {
            expires_at: Some(now_secs() - 3600),
            ..token("interleaved-lapsed", 0)
        };
        store
            .put(
                key,
                "//auth:c",
                "env(X)",
                &[],
                &lapsed,
                SystemTime::now() - Duration::from_secs(7200),
            )
            .expect("put");
    }
    // The second refresh notes the memory and reads the stamp.
    let seen = cell.live.seen();
    let stamp = store.entry_stamp(key);
    assert_eq!(stamp.is_some(), entry);
    // Then the first fails, and drops the lapsed entry as it reads it.
    let live = live_on(
        &cell,
        failing(&calls),
        home.path(),
        token("interleaved-old", 3600),
        key,
        LiveRun::detached(),
    );
    let first = live.refresh().await;
    assert!(
        matches!(
            first,
            Outcome::Failed {
                reason: FailReason::SourceExit { code: None },
                ..
            }
        ),
        "{first:?}"
    );
    assert_eq!(store.entry_stamp(key), None, "the lapsed entry is dropped");
    // The second then reads the memory. The failure is its answer, so it
    // creates no flight and runs no source.
    let joined = cell.live.join(key, seen, stamp);
    assert!(
        joined.is_some_and(|m| m.contains("says no")),
        "the failure is the answer"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_failure_recorded_since_a_refresh_began_is_its_answer_without_an_entry() {
    a_failure_recorded_since_a_refresh_began_is_its_answer(false).await;
}

#[tokio::test]
async fn a_failure_recorded_since_a_refresh_began_is_its_answer_over_a_dropped_entry() {
    a_failure_recorded_since_a_refresh_began_is_its_answer(true).await;
}

/// A remembered failure is held against the credential's own entry, not against
/// the whole store.
#[tokio::test]
async fn an_unrelated_credential_write_does_not_rearm_a_failed_refresh() {
    let home = tempfile::tempdir().expect("home");
    let key = "unrelated-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let live = live_on(
        &cell,
        failing(&calls),
        home.path(),
        token("unrelated-old", 3600),
        key,
        LiveRun::detached(),
    );
    live.refresh().await;
    CredentialStore::new(home.path())
        .put(
            "another-key",
            "//auth:other",
            "env(Y)",
            &[],
            &token("y", 3600),
            SystemTime::now(),
        )
        .expect("put");
    let again = live.refresh().await;
    assert!(matches!(
        again,
        Outcome::Failed {
            reason: FailReason::StoreStampUnchanged,
            ..
        }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// A credential lock held past the bound is `busy`. It is not remembered, so
/// the next attempt runs the source.
#[tokio::test]
async fn a_busy_credential_lock_is_retried_and_not_remembered() {
    let home = tempfile::tempdir().expect("home");
    let key = "busy-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let fake: FakeRun = {
        let calls = Arc::clone(&calls);
        Arc::new(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let a = acquired(token("busy-new", 7200), "busy-key");
            async move {
                if n == 0 {
                    Err(CredentialLockBusy {
                        addr: addr("c"),
                        waited: LAPSE_LOCK_WAIT,
                    }
                    .into())
                } else {
                    Ok(Rerun::Acquired(a))
                }
            }
            .boxed()
        })
    };
    let cell = Arc::new(CredentialCell::default());
    let live = live_on(
        &cell,
        fake,
        home.path(),
        token("busy-old", 3600),
        key,
        LiveRun::detached(),
    );
    assert!(matches!(live.refresh().await, Outcome::Busy));
    assert!(matches!(live.refresh().await, Outcome::Refreshed { .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// However many credentials lapse together, at most
/// [`REFRESH_CLI_MAX`] source runs are in flight in the process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_cli_runs_never_exceed_the_process_cap() {
    let home = tempfile::tempdir().expect("home");
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for i in 0..(REFRESH_CLI_MAX * 3) {
        let key = format!("cap-key-{i}");
        let fake: FakeRun = {
            let (running, peak, key) = (Arc::clone(&running), Arc::clone(&peak), key.clone());
            Arc::new(move || {
                let (running, peak) = (Arc::clone(&running), Arc::clone(&peak));
                let a = acquired(token("cap-new", 7200), &key);
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(Rerun::Acquired(a))
                }
                .boxed()
            })
        };
        let cell = Arc::new(CredentialCell::default());
        let live = live_on(
            &cell,
            fake,
            home.path(),
            token("cap-old", 3600),
            &key,
            LiveRun::detached(),
        );
        tasks.push(tokio::spawn(async move { live.refresh().await }));
    }
    for t in tasks {
        let outcome = t.await.expect("join");
        assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    }
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= REFRESH_CLI_MAX, "{peak} source runs at once");
}

/// Holders of one cell whose material lapses together share one source run, and
/// each adopts its result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holders_of_one_cell_share_one_source_run() {
    let home = tempfile::tempdir().expect("home");
    let key = "shared-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let fake: FakeRun = {
        let (calls, gate) = (Arc::clone(&calls), Arc::clone(&gate));
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let gate = Arc::clone(&gate);
            let a = acquired(token("shared-new", 7200), "shared-key");
            async move {
                drop(gate.acquire().await);
                Ok(Rerun::Acquired(a))
            }
            .boxed()
        })
    };
    let cell = Arc::new(CredentialCell::default());
    // The test needs its own permits. Every other test in the binary shares
    // the process's, and their flights may hold them all.
    let mut refresher = Refresher::fake(env_def(), 0, fake);
    refresher.permits = Some(Arc::new(tokio::sync::Semaphore::new(REFRESH_CLI_MAX)));
    let refresher = Arc::new(refresher);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let live = LiveCredential::with_parts(
                &addr("c"),
                acquired(token("shared-old", 3600), key),
                Arc::clone(&cell),
                Arc::clone(&refresher),
                CredentialStore::new(home.path()),
                clock(),
                LiveRun::detached(),
            );
            tokio::spawn(async move { (live.refresh().await, live) })
        })
        .collect();
    // The source is blocked until every holder waits on a flight. A holder
    // that arrives after the run finished answers from the cell, and would
    // pass without sharing the run.
    tokio::time::timeout(Duration::from_secs(30), async {
        while cell.flights.waiters() < 8 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("every holder waits on a flight");
    assert_eq!(cell.flights.len(), 1, "on one flight");
    gate.add_permits(8);
    for t in tasks {
        let (outcome, live) = t.await.expect("join");
        assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
        assert_eq!(
            live.held().material.fields.get("token").map(String::as_str),
            Some("shared-new")
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// When the only waiter stops, the source's run is killed and nothing is
/// remembered. When one waiter stops while another waits, the run continues.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sole_waiter_stopping_drops_the_run_and_a_shared_one_survives() {
    let home = tempfile::tempdir().expect("home");
    let key = "stop-key";
    let started = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    struct OnDrop(Arc<AtomicUsize>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let fake: FakeRun = {
        let (started, dropped, gate) = (
            Arc::clone(&started),
            Arc::clone(&dropped),
            Arc::clone(&gate),
        );
        Arc::new(move || {
            started.fetch_add(1, Ordering::SeqCst);
            let guard = OnDrop(Arc::clone(&dropped));
            let gate = Arc::clone(&gate);
            let a = acquired(token("stop-new", 7200), "stop-key");
            async move {
                gate.notified().await;
                drop(guard);
                Ok(Rerun::Acquired(a))
            }
            .boxed()
        })
    };
    let cell = Arc::new(CredentialCell::default());
    let refresher = Arc::new(Refresher::fake(env_def(), 0, fake));
    let live = || {
        LiveCredential::with_parts(
            &addr("c"),
            acquired(token("stop-old", 3600), key),
            Arc::clone(&cell),
            Arc::clone(&refresher),
            CredentialStore::new(home.path()),
            clock(),
            LiveRun::detached(),
        )
    };
    let wait = |l: Arc<LiveCredential>| tokio::spawn(async move { l.refresh().await });

    // The only waiter stops: the run is dropped and nothing is remembered.
    let sole = wait(live());
    while started.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    sole.abort();
    drop(sole.await);
    // The flight is its own task. The last waiter cancels its token on
    // leaving, and the run is dropped in that task, so the test waits for it.
    tokio::time::timeout(Duration::from_secs(10), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the source's run dropped");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(
        cell.live.remembered(key, None).is_none(),
        "nothing remembered"
    );

    // One of two waiters stops: the other still gets the run's material.
    let (one, two) = (wait(live()), wait(live()));
    while started.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    one.abort();
    drop(one.await);
    assert_eq!(dropped.load(Ordering::SeqCst), 1, "still running");
    gate.notify_one();
    let outcome = two.await.expect("join");
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert_eq!(started.load(Ordering::SeqCst), 2);
}

/// Refreshes a hold while the store holds a fresher valid entry under the same
/// key. The credential's `persist` is `!memory_only`. Returns what the refresh
/// answered, how many times the source ran, and what the cell published.
async fn refresh_over_a_fresher_entry(
    memory_only: bool,
    tag: &str,
) -> (Outcome, usize, Option<Acquired>) {
    let home = tempfile::tempdir().expect("home");
    let key = format!("{tag}-key");
    let calls = Arc::new(AtomicUsize::new(0));
    CredentialStore::new(home.path())
        .put(
            &key,
            "//auth:c",
            "env(X)",
            &[],
            &token(&format!("{tag}-new"), 7200),
            SystemTime::now(),
        )
        .expect("put");
    let mut def = env_def();
    def.persist = !memory_only;
    let refresher = Refresher::fake(def, 0, counting(&calls, &key, 7200));
    assert_eq!(refresher.memory_only, memory_only);
    let mut held = acquired(token(&format!("{tag}-old"), 3600), &key);
    held.memory_only = memory_only;
    let cell = Arc::new(CredentialCell::default());
    let live = LiveCredential::with_parts(
        &addr("c"),
        held,
        Arc::clone(&cell),
        Arc::new(refresher),
        CredentialStore::new(home.path()),
        clock(),
        LiveRun::detached(),
    );
    let outcome = live.refresh().await;
    (outcome, calls.load(Ordering::SeqCst), cell.current())
}

/// A store entry that another process refreshed, and that is not yet due for a
/// refresh itself, is adopted with no source run, `from: store`.
#[tokio::test]
async fn a_fresher_store_entry_is_adopted_without_a_source_run() {
    let (outcome, calls, published) = refresh_over_a_fresher_entry(false, "store-hit").await;
    assert!(
        matches!(
            outcome,
            Outcome::Refreshed {
                from: Origin::Store,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(calls, 0);
    assert!(log_redaction_holds("store-hit-new"));
    assert!(published.is_some_and(|a| a.from_disk), "published");
}

/// With `persist = False`, a refresh during a run never reads the store.
/// `persist` is not part of the key, so an entry written before the credential
/// turned it off can be under the same key. The source runs, and its material
/// is published, not the entry's.
#[tokio::test]
async fn a_memory_only_refresh_runs_its_source_over_a_fresher_store_entry() {
    let (outcome, calls, published) = refresh_over_a_fresher_entry(true, "memory-only").await;
    assert!(
        matches!(
            outcome,
            Outcome::Refreshed {
                from: Origin::Source,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(calls, 1, "the source ran");
    let published = published.expect("published");
    assert!(!published.from_disk, "not the store's entry");
    assert_eq!(
        published.material.fields.get("token").map(String::as_str),
        Some("memory-only-key-token-1")
    );
}

/// When the source gives material that expires no later than what is held, the
/// outcome is `still_current` and nothing is adopted.
#[tokio::test]
async fn a_token_that_did_not_move_is_still_current() {
    let home = tempfile::tempdir().expect("home");
    let key = "still-current-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let live = live_on(
        &cell,
        counting(&calls, key, 60),
        home.path(),
        token("still-current-old", 3600),
        key,
        LiveRun::detached(),
    );
    assert!(matches!(live.refresh().await, Outcome::StillCurrent));
    assert_eq!(
        live.held().material.fields.get("token").map(String::as_str),
        Some("still-current-old")
    );
}

/// A source that is a target, or that runs in a runner target, reports
/// `cannot_refresh{target_source}` and runs nothing.
#[tokio::test]
async fn a_target_source_reports_cannot_refresh() {
    let home = tempfile::tempdir().expect("home");
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let def = def_of(
        SourceKind::Target {
            addr: "//tok:gen".to_string(),
        },
        None,
    );
    let live = LiveCredential::with_parts(
        &addr("c"),
        // It expires at once, so it is not usable and `current` refreshes.
        acquired(token("target-old", 0), "target-key"),
        cell,
        Arc::new(Refresher::fake(
            def,
            0,
            counting(&calls, "target-key", 7200),
        )),
        CredentialStore::new(home.path()),
        clock(),
        LiveRun::detached(),
    );
    let outcome = live.refresh().await;
    assert!(
        matches!(outcome, Outcome::CannotRefresh(CannotRefresh::TargetSource)),
        "{outcome:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let err = live.current().await.expect_err("nothing usable");
    assert!(
        hcore::hmemoizer::find::<RefreshCannot>(&err)
            .is_some_and(|c| c.why == CannotRefresh::TargetSource),
        "{err:#}"
    );
}

/// A credential that a credential command named is acquired under its parent's
/// chain, whose keys are part of its cell and its store key. Its live hold is
/// on that cell, and its refresher re-runs under the same keys, without the
/// rest of the walk. So a refresh reads and writes the entry of the first
/// fetch, not the consumer-level one.
#[tokio::test]
async fn a_nested_helper_presentation_refreshes_under_its_chain_keys() {
    let dir = tempfile::tempdir().expect("dir");
    let engine = engine(dir.path());
    let c = addr("c");
    let nested = Chain::for_consumer(&addr("consumer")).with_key("parent-key".to_string());
    let live = LiveCredential::new(
        &engine,
        &c,
        &env_def(),
        acquired(token("nested", 3600), "nested-key"),
        &nested,
        clock(),
        LiveRun::detached(),
    );
    let keys = ["parent-key".to_string()];
    assert!(Arc::ptr_eq(
        &live.cell,
        &engine.credential_cache.cell(&c.format(), &keys)
    ));
    assert!(!Arc::ptr_eq(
        &live.cell,
        &engine.credential_cache.cell(&c.format(), &[])
    ));

    // A target's own presentation of the same credential uses the
    // consumer-level cell, which is refreshed under no parent keys.
    let direct = LiveCredential::new(
        &engine,
        &c,
        &env_def(),
        acquired(token("direct", 3600), "direct-key"),
        &Chain::for_consumer(&addr("consumer")),
        clock(),
        LiveRun::detached(),
    );
    assert!(Arc::ptr_eq(
        &direct.cell,
        &engine.credential_cache.cell(&c.format(), &[])
    ));
}

/// A rename that fails (a full disk, a permission) is `write_failed`, not
/// `render_failed`. The new material is held and the old file stays. The next
/// refresh writes the held material's files again without running the source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_write_is_write_failed_and_rewritten_without_the_source() {
    let home = tempfile::tempdir().expect("home");
    let engine = engine(home.path());
    let key = "write-failed-key";
    let held = acquired(token("write-failed-old", 3600), key);
    let run = present(&engine, home.path(), &held).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(CredentialCell::default());
    let live = live_on(
        &cell,
        counting(&calls, key, 7200),
        home.path(),
        held.material.clone(),
        key,
        run.live_run(),
    );
    let new = format!("{key}-token-1");
    let refused = Arc::new(AtomicBool::new(true));
    {
        let refused = Arc::clone(&refused);
        run.files.set_before_rename(move |_| {
            if refused.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        });
    }
    let read = || std::fs::read_to_string(run.file()).expect("read");

    let failed = live.refresh().await;
    assert!(
        matches!(
            &failed,
            Outcome::Failed {
                reason: FailReason::WriteFailed,
                ..
            }
        ),
        "{failed:?}"
    );
    assert_eq!(live.held().material.fields.get("token"), Some(&new));
    assert_eq!(read(), "write-failed-old", "the old file stays");

    refused.store(false, Ordering::SeqCst);
    let rewritten = live.refresh().await;
    assert!(
        matches!(
            &rewritten,
            Outcome::Refreshed {
                written: Some(FilesWritten::Written { .. }),
                ..
            }
        ),
        "{rewritten:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no source run to rewrite");
    assert_eq!(read(), new);
    drop(run.teardown);
}

/// Holders of one cell under different keys (different sources of the chain) do
/// not share a refresh in flight, because its material is not theirs. They do
/// not share a remembered failure either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holders_under_another_key_share_the_cell_not_its_refresh() {
    let home = tempfile::tempdir().expect("home");
    let holder = |cell: &Arc<CredentialCell>, run: FakeRun, key: &str| {
        live_on(
            cell,
            run,
            home.path(),
            token(&format!("{key}-old"), 3600),
            key,
            LiveRun::detached(),
        )
    };
    let held = |live: &LiveCredential| live.held().material.fields.get("token").cloned();

    // In flight: key a's source blocks until the test releases it. Meanwhile
    // key b's refresh runs its own source.
    let (a_calls, b_calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let gated: FakeRun = {
        let (calls, gate) = (Arc::clone(&a_calls), Arc::clone(&gate));
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let gate = Arc::clone(&gate);
            let a = acquired(token("key-a-new", 7200), "key-a");
            async move {
                drop(gate.acquire().await);
                Ok(Rerun::Acquired(a))
            }
            .boxed()
        })
    };
    let cell = Arc::new(CredentialCell::default());
    let a = holder(&cell, gated, "key-a");
    let b = holder(&cell, counting(&b_calls, "key-b", 7200), "key-b");
    let a_refresh = tokio::spawn({
        let a = Arc::clone(&a);
        async move { a.refresh().await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let b_outcome = tokio::time::timeout(Duration::from_secs(10), b.refresh()).await;
    gate.add_permits(1);
    let b_outcome = b_outcome.expect("key b did not wait on key a's refresh");
    assert!(
        matches!(b_outcome, Outcome::Refreshed { .. }),
        "{b_outcome:?}"
    );
    assert_eq!(held(&b).as_deref(), Some("key-b-token-1"));
    let a_outcome = a_refresh.await.expect("join");
    assert!(
        matches!(a_outcome, Outcome::Refreshed { .. }),
        "{a_outcome:?}"
    );
    assert_eq!(held(&a).as_deref(), Some("key-a-new"));
    assert_eq!(
        (
            a_calls.load(Ordering::SeqCst),
            b_calls.load(Ordering::SeqCst)
        ),
        (1, 1)
    );

    // Remembered: key a's failure does not stop key b's source.
    let (failed_calls, b_calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let cell = Arc::new(CredentialCell::default());
    let a = holder(&cell, failing(&failed_calls), "key-a");
    let b = holder(&cell, counting(&b_calls, "key-b", 7200), "key-b");
    let a_outcome = a.refresh().await;
    assert!(matches!(a_outcome, Outcome::Failed { .. }), "{a_outcome:?}");
    let b_outcome = b.refresh().await;
    assert!(
        matches!(b_outcome, Outcome::Refreshed { .. }),
        "{b_outcome:?}"
    );
    assert_eq!(b_calls.load(Ordering::SeqCst), 1);
    // Key a's own failure is still remembered for key a.
    let again = a.refresh().await;
    assert!(
        matches!(
            again,
            Outcome::Failed {
                reason: FailReason::StoreStampUnchanged,
                ..
            }
        ),
        "{again:?}"
    );
    assert_eq!(failed_calls.load(Ordering::SeqCst), 1);
}

/// A failure's reason comes from its types. A source's own failure (an
/// [`AcquireFailed`]) is `source_exit`, and a command's exit keeps its code.
/// Anything untyped (the store refuses the write, a declaration does not
/// resolve, the kind check fails) is `other`, never a source's exit.
#[test]
fn a_failure_is_typed_from_its_errors_never_guessed() {
    let c = addr("c");
    let acquire_failed = || AcquireFailed {
        addr: addr("c"),
        source: "http(https://vendor.example)".to_string(),
        sign_in: false,
        remember: false,
    };
    let rows: Vec<(anyhow::Error, FailReason)> = vec![
        (
            anyhow::anyhow!("connection refused").context(acquire_failed()),
            FailReason::SourceExit { code: None },
        ),
        (
            anyhow::Error::new(CommandFailedError {
                program: "vendor".to_string(),
                exit: CommandExit::Code(3),
                stderr: crate::engine::credential::StderrTail {
                    text: String::new(),
                    omitted: 0,
                },
            })
            .context(acquire_failed()),
            FailReason::SourceExit { code: Some(3) },
        ),
        (
            anyhow::anyhow!("no space left on device")
                .context("writing credential //auth:c's store entry"),
            FailReason::Other,
        ),
        (
            anyhow::anyhow!("no such package").context("resolving credential //auth:c"),
            FailReason::Other,
        ),
    ];
    for (e, want) in rows {
        assert_eq!(fail_reason(&c, &e), want, "{e:#}");
    }
}

/// A consumer's first fetch takes a remembered refresh failure as its answer
/// only when its type says that the credential's own source failed, and only
/// while the entry's stamp is the one it was remembered against. The fetch
/// walks the chain again when a credential the source needed failed, when the
/// declaration failed, or when the refresh itself raised the failure (no
/// error).
#[test]
fn a_first_fetch_reuses_only_its_own_sources_failure() {
    let c = addr("c");
    let stamp = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(7));
    let own = || {
        anyhow::anyhow!("exit 3").context(AcquireFailed {
            addr: addr("c"),
            source: "exec(sh)".to_string(),
            sign_in: true,
            remember: true,
        })
    };
    let failed = |e: Option<anyhow::Error>| Fetched::Failed {
        reason: FailReason::Other,
        message: "failed".to_string(),
        error: e.map(Arc::new),
    };
    let rows: Vec<(&str, Fetched, bool)> = vec![
        ("own source", failed(Some(own())), true),
        (
            "a credential the source needs",
            failed(Some(
                anyhow::anyhow!("exit 3")
                    .context(AcquireFailed {
                        addr: addr("root"),
                        source: "exec(sh)".to_string(),
                        sign_in: false,
                        remember: false,
                    })
                    .context("//auth:c source exec(sh) needs //auth:root"),
            )),
            false,
        ),
        ("raised by the refresh", failed(None), false),
    ];
    for (name, fetched, reused) in rows {
        let live = CellLive::default();
        live.finish(&c, "k", &fetched, stamp);
        let seen = live.seen_source_failure(&c, "k");
        assert_eq!(seen.is_some(), reused, "{name}");
        let Some(seen) = seen else { continue };
        let e = live
            .source_failure(&c, "k", seen, stamp)
            .expect("reused while the stamp stands");
        assert!(
            hcore::hmemoizer::downcast_chain_ref::<AcquireFailed>(&e).is_some_and(|a| a.sign_in),
            "{name}: typed"
        );
        assert!(live.seen_source_failure(&c, "other").is_none(), "{name}");
        assert!(
            live.seen_source_failure(&addr("d"), "k").is_none(),
            "{name}: another credential's"
        );
        // The entry was written since: forgotten.
        let moved = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(8));
        assert!(
            live.source_failure(&c, "k", seen, moved).is_none(),
            "{name}"
        );
        assert!(live.seen_source_failure(&c, "k").is_none(), "{name}");
    }
}
