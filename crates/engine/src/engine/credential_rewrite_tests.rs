//! Which presented files a run rewrites before expiry, what it keeps to do
//! so, and the re-render itself. A re-render only renders, and merges every
//! merged document again from the kept sections. It writes nothing on a
//! failure or when the bytes did not change.

use super::*;
use crate::engine::credential_presenter::DUMMY_RENDERS;
use crate::engine::engine::PluginParts;
use hbuiltins::plugincredential::present::Netrc;
use hbuiltins::plugincredential::presenters::NETRC_MERGED_NAME;
use hbuiltins::plugincredential::{Helper, SourceKind};
use hplugin::driver::Deferred;
use std::os::unix::fs::MetadataExt as _;

/// The plugin the fixture helper presenter registers under.
pub(super) const FIXTURE_PLUGIN: &str = "acme";

/// A helper presenter that writes no document of its own: the author's
/// template places the callback (`${helper:command}`), as a cluster
/// config's `exec` stanza does.
#[derive(Debug)]
pub(super) struct FixtureHelper;

#[async_trait::async_trait]
impl hplugin::credential::CredentialPresenter for FixtureHelper {
    fn name(&self) -> &str {
        "helper"
    }

    fn declaration(&self) -> hplugin::credential::PresenterDecl {
        hplugin::credential::PresenterDecl {
            accepts: vec![hplugin::credential::kit::accepts(
                "token",
                &["token", "id_token", "value"],
                true,
            )],
            responds: true,
            ..hplugin::credential::PresenterDecl::default()
        }
    }

    async fn present(
        &self,
        _req: &hplugin::credential::PresentRequest,
    ) -> anyhow::Result<hplugin::credential::Rendered> {
        Ok(hplugin::credential::Rendered::default())
    }

    async fn respond(&self, req: &hplugin::credential::RespondRequest) -> anyhow::Result<Vec<u8>> {
        let token = hplugin::credential::kit::require(
            &req.material,
            &["token", "id_token", "value"],
            "token",
        )?;
        Ok(token.as_bytes().to_vec())
    }
}

/// An engine with the builtin presenters and a fixture helper presenter
/// that writes no document.
fn engine() -> (Arc<Engine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let _rt = crate::engine::test_rt_enter();
    let mut engine = Engine::new(crate::engine::Config {
        parallelism: None,
        ..crate::engine::Config::for_tests(dir.path())
    })
    .expect("engine");
    engine
        .register_plugin(FIXTURE_PLUGIN, |_| {
            Ok(PluginParts::default().with_presenters(vec![Arc::new(FixtureHelper)]))
        })
        .expect("register the fixture helper presenter");
    (Arc::new(engine), dir)
}

pub(super) fn cred(name: &str, present: Presentation) -> ResolvedCredential {
    ResolvedCredential {
        addr: Addr::new(
            hmodel::htpkg::PkgBuf::from("auth"),
            name.to_string(),
            Default::default(),
        ),
        def: CredentialDef {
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
            present: Some(present),
            ttl: None,
            persist: true,
        },
        deferred: vec![],
    }
}

pub(super) fn templated(files: &[(&str, &str)]) -> Presentation {
    Presentation {
        files: files
            .iter()
            .map(|(n, t)| (n.to_string(), Deferred::new(*t)))
            .collect(),
        ..Presentation::default()
    }
}

/// A templated file (a cluster config, say) that calls heph back through the
/// fixture helper: no material in it.
fn helper_config(extra: &[(&str, &str)]) -> Presentation {
    let mut p = templated(extra);
    p.files.insert(
        "config".to_string(),
        Deferred::new("command: ${helper:command}\nargs: ${helper:args}\n"),
    );
    p.helper = Some(Helper {
        presenter: format!("{FIXTURE_PLUGIN}.helper"),
        ..Helper::default()
    });
    p
}

fn netrc(machine: &str) -> Presentation {
    Presentation {
        netrc: Some(Netrc {
            machines: vec![machine.to_string()],
            login: Deferred::new("x"),
            password: Deferred::new("${token}"),
        }),
        ..Presentation::default()
    }
}

/// `{token}`, expiring in an hour or never.
fn material(fields: &[(&str, &str)], expiring: bool) -> Material {
    let now = unix_secs(SystemTime::now());
    Material {
        fields: fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        expires_at: expiring.then_some(now + 3600),
        ..Material::default()
    }
}

pub(super) fn token(value: &str, expiring: bool) -> Material {
    material(&[("token", value)], expiring)
}

pub(super) fn held(creds: Vec<(ResolvedCredential, Material)>) -> HeldCredentials {
    HeldCredentials::for_tests(
        creds
            .into_iter()
            .map(|(rc, material)| {
                (
                    rc,
                    Acquired {
                        memory_only: false,
                        material,
                        source: "env(X)".to_string(),
                        source_index: 0,
                        acquired_at: SystemTime::now(),
                        key: "k".to_string(),
                        flight_key: "k".to_string(),
                        from_disk: false,
                        env_derived: false,
                        kept: None,
                        derived_from: Vec::new().into(),
                    },
                )
            })
            .collect(),
    )
}

/// `sandbox` as a directory no other run reuses.
fn lease(sandbox: &tempfile::TempDir) -> crate::engine::execute::SandboxLease<'_> {
    crate::engine::execute::SandboxLease::Invocation {
        dir: sandbox.path(),
    }
}

/// Present `creds` to `//pkg:consumer` in a fresh sandbox.
async fn present(
    creds: Vec<(ResolvedCredential, Material)>,
) -> (
    CredentialTeardown,
    PathBuf,
    tempfile::TempDir,
    Arc<Engine>,
    tempfile::TempDir,
) {
    let (engine, home) = engine();
    let sandbox = tempfile::tempdir().expect("sandbox");
    let rs = engine.new_state();
    let consumer = crate::engine::cache_test_support::addr("consumer");
    let (_mounts, teardown) = engine
        .present_credentials(
            &rs,
            &consumer,
            &[],
            lease(&sandbox),
            &held(creds),
            None,
            None,
        )
        .await
        .expect("present");
    let root = credential_dir(sandbox.path());
    (teardown, root, sandbox, engine, home)
}

/// The mount lets a driver ask each presenter that responds, also one that
/// renders nothing. Only a presentation that can name the helper opens a socket.
/// After the run, an ask fails.
#[tokio::test]
async fn a_mount_has_a_helper_when_its_presenter_responds() {
    let (engine, _home) = engine();
    let sandbox = tempfile::tempdir().expect("sandbox");
    let rs = engine.new_state();
    let consumer = crate::engine::cache_test_support::addr("consumer");
    let alone = || {
        let mut p = helper_config(&[]);
        p.files.clear();
        p
    };
    let present = async |present: Presentation| {
        engine
            .present_credentials(
                &rs,
                &consumer,
                &[],
                lease(&sandbox),
                &held(vec![(cred("c", present), token("s3cret-value", false))]),
                None,
                None,
            )
            .await
            .expect("present")
    };

    let (mounts, teardown) = present(alone()).await;
    assert!(mounts[0].is_only_helper(), "{mounts:?}");
    assert!(teardown.socket.is_none(), "nothing can name the socket");
    assert!(teardown.client_endpoints().is_empty());
    let helper = mounts[0].helper.as_ref().expect("a helper");
    let answer = helper.ask(None, b"").await.expect("answer");
    assert_eq!(answer, b"s3cret-value");
    teardown.close().await;
    let ended = helper.ask(None, b"").await.expect_err("the run ended");
    assert!(format!("{ended:#}").contains("has ended"), "{ended:#}");

    let (mounts, teardown) = present(helper_config(&[])).await;
    assert!(mounts[0].helper.is_some() && teardown.socket.is_some());
    teardown.close().await;

    for other in [netrc("example.com"), templated(&[("token", "${token}")])] {
        let (mounts, teardown) = present(other).await;
        assert!(mounts[0].helper.is_none() && teardown.socket.is_none());
        teardown.close().await;
    }
}

pub(super) fn file_of(root: &Path, name: &str, file: &str) -> PathBuf {
    let addr = Addr::new(
        hmodel::htpkg::PkgBuf::from("auth"),
        name.to_string(),
        Default::default(),
    );
    root.join(sanitize_addr(&addr)).join(file)
}

fn read(path: &Path) -> String {
    String::from_utf8(std::fs::read(path).expect("read")).expect("utf-8")
}

fn inode(path: &Path) -> u64 {
    std::fs::metadata(path).expect("stat").ino()
}

#[tokio::test]
async fn material_without_expiry_arms_no_timer() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-value", false),
    )])
    .await;
    assert_eq!(read(&file_of(&root, "t", "token")), "s3cret-value");
    assert!(
        teardown.files().is_none(),
        "material with no expiry keeps nothing to rewrite"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_credential_without_expiry_never_renders_a_dummy() {
    DUMMY_RENDERS.with(|n| n.set(0));
    let (teardown, _root, _sandbox, _engine, _home) = present(vec![
        (
            cred("t", templated(&[("token", "${token}")])),
            token("s3cret-value", false),
        ),
        (
            cred("n", netrc("example.com")),
            token("s3cret-value", false),
        ),
    ])
    .await;
    assert!(teardown.files().is_none());
    assert_eq!(
        DUMMY_RENDERS.with(std::cell::Cell::get),
        0,
        "the expiry is checked before any dummy render"
    );

    // And one with an expiry renders exactly two per presenter call.
    let (teardown, _root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-value", true),
    )])
    .await;
    assert!(teardown.files().is_some());
    assert_eq!(DUMMY_RENDERS.with(std::cell::Cell::get), 2);
}

#[tokio::test]
async fn a_helper_config_presentation_arms_no_timer() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("k", helper_config(&[])),
        token("s3cret-value", true),
    )])
    .await;
    assert!(
        read(&file_of(&root, "k", "config")).contains("command: "),
        "the helper config is presented"
    );
    assert!(
        teardown.files().is_none(),
        "a config that calls back holds no material: nothing to rewrite"
    );
}

#[tokio::test]
async fn a_file_with_an_expiring_token_plus_a_helper_file_arms_once() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("k", helper_config(&[("token", "${token}")])),
        token("s3cret-value", true),
    )])
    .await;
    let files = teardown.files().expect("the token file qualifies");
    assert_eq!(
        files.rewritable(),
        vec![(0, "//auth:k".to_string())],
        "one credential, one entry"
    );
    assert_eq!(
        files.kept_files(),
        vec![file_of(&root, "k", "token")],
        "only the file whose bytes move with the material is rewritten, not the helper config"
    );
}

#[tokio::test]
async fn only_qualifying_credentials_retain_render_inputs() {
    let (teardown, _root, _sandbox, _engine, _home) = present(vec![
        (
            cred("exp", templated(&[("token", "${token}")])),
            token("s3cret-a", true),
        ),
        (
            cred("static", templated(&[("token", "${token}")])),
            token("s3cret-b", false),
        ),
        (cred("helper", helper_config(&[])), token("s3cret-c", true)),
    ])
    .await;
    let files = teardown.files().expect("one qualifies");
    assert_eq!(
        files.kept_credentials(),
        vec![("//auth:exp".to_string(), true, vec![])],
        "a credential that does not qualify keeps nothing"
    );

    // Sharing a merged document with a qualifying credential, a static one
    // keeps its sections of that document, and nothing else.
    let (teardown, _root, _sandbox, _engine, _home) = present(vec![
        (cred("exp", netrc("a.example")), token("s3cret-a", true)),
        (cred("static", netrc("b.example")), token("s3cret-b", false)),
        (
            cred("other", templated(&[("token", "${token}")])),
            token("s3cret-c", false),
        ),
    ])
    .await;
    let files = teardown.files().expect("one qualifies");
    assert_eq!(
        files.kept_credentials(),
        vec![
            (
                "//auth:exp".to_string(),
                true,
                vec!["auth.netrc".to_string()]
            ),
            (
                "//auth:static".to_string(),
                false,
                vec!["auth.netrc".to_string()]
            ),
        ],
    );
}

#[tokio::test]
async fn a_file_whose_render_is_unchanged_is_not_rewritten() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-old", true),
    )])
    .await;
    let files = teardown.files().expect("qualifies");
    let path = file_of(&root, "t", "token");
    let before = inode(&path);

    assert_eq!(
        files
            .rerender_blocking(0, &token("s3cret-old", true))
            .expect("rerender"),
        FilesWritten::Written {
            replaced: vec![],
            snapshot_only: vec![],
            runner_pins: false,
        },
    );
    assert_eq!(inode(&path), before, "same bytes: the file is not touched");

    assert_eq!(
        files
            .rerender_blocking(0, &token("s3cret-new", true))
            .expect("rerender"),
        FilesWritten::Written {
            replaced: vec![path.clone()],
            snapshot_only: vec![],
            runner_pins: false,
        },
    );
    assert_eq!(read(&path), "s3cret-new");
    assert_ne!(inode(&path), before, "replaced by a rename");
}

#[tokio::test]
async fn presenter_render_failure_keeps_the_old_file() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("n", netrc("a.example")),
        token("s3cret-old", true),
    )])
    .await;
    let files = teardown.files().expect("qualifies");
    let own = file_of(&root, "n", hbuiltins::plugincredential::present::NETRC_FILE);
    let merged = root.join(NETRC_MERGED_NAME);
    let (own_before, merged_before) = (read(&own), read(&merged));

    // A password netrc cannot hold: the netrc presenter refuses it.
    let err = files
        .rerender_blocking(0, &token("two words", true))
        .expect_err("the presenter fails");
    let failed = hcore::hmemoizer::find::<RenderFailed>(&err).expect("typed");
    assert_eq!(failed.presenter, "auth.netrc");
    assert_eq!(failed.credential, "//auth:n");
    assert_eq!(read(&own), own_before);
    assert_eq!(read(&merged), merged_before);
    assert!(!format!("{err:#}").contains("two words"), "{err:#}");

    // The failure leaves nothing half-kept: the next good token writes both.
    files
        .rerender_blocking(0, &token("s3cret-new", true))
        .expect("rerender");
    assert!(read(&own).contains("s3cret-new"));
    assert!(read(&merged).contains("s3cret-new"));
}

/// All of one presentation's files are rendered before any is written. When
/// a file fails to render, the error names it and the others keep their old
/// bytes.
#[tokio::test]
async fn a_second_file_failing_names_it_and_keeps_the_first() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("a", "${token}"), ("b", "${extra}")])),
        material(&[("token", "s3cret-a"), ("extra", "s3cret-b")], true),
    )])
    .await;
    let files = teardown.files().expect("qualifies");
    let (a, b) = (file_of(&root, "t", "a"), file_of(&root, "t", "b"));
    let inode_a = inode(&a);

    let err = files
        .rerender_blocking(0, &token("s3cret-new", true))
        .expect_err("`b` no longer renders");
    assert!(format!("{err:#}").contains("presented file `b`"), "{err:#}");
    assert!(hcore::hmemoizer::find::<RenderFailed>(&err).is_some());
    assert_eq!(read(&a), "s3cret-a");
    assert_eq!(inode(&a), inode_a, "the first file is not touched");
    assert_eq!(read(&b), "s3cret-b");
}

#[tokio::test]
async fn a_kind_mismatch_on_refresh_is_failed() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-old", true),
    )])
    .await;
    let files = teardown.files().expect("qualifies");
    let keypair = material(&[("key_id", "KEYEXAMPLE"), ("secret_key", "s3cret")], true);
    let err = files
        .rerender_blocking(0, &keypair)
        .expect_err("keypair material has no `token`");
    assert!(
        hcore::hmemoizer::find::<RenderFailed>(&err).is_some(),
        "{err:#}"
    );
    assert_eq!(read(&file_of(&root, "t", "token")), "s3cret-old");
}

/// Two credentials of one consumer that refresh at once each merge again from
/// the other's kept sections. The sections are compared again under one mutex
/// before the write, so neither loses the other's netrc machine. A static
/// credential's machine stays too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_credentials_of_one_consumer_refreshing_together_keep_both_netrc_sections() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![
        (cred("a", netrc("a.example")), token("s3cret-a-old", true)),
        (cred("b", netrc("b.example")), token("s3cret-b-old", true)),
        (cred("c", netrc("c.example")), token("s3cret-c", false)),
    ])
    .await;
    let files = Arc::clone(teardown.files().expect("qualifies"));
    let merged = root.join(NETRC_MERGED_NAME);
    let index = |name: &str| {
        files
            .rewritable()
            .into_iter()
            .find(|(_, c)| c == name)
            .map(|(i, _)| i)
            .expect("rewritable")
    };
    let (a, b) = (index("//auth:a"), index("//auth:b"));

    for round in 0..20 {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let spawn = |i: usize, value: String| {
            let (files, barrier) = (Arc::clone(&files), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                files.rerender_blocking(i, &token(&value, true))
            })
        };
        let ta = spawn(a, format!("s3cret-a-{round}"));
        let tb = spawn(b, format!("s3cret-b-{round}"));
        ta.join().expect("join").expect("rewrite a");
        tb.join().expect("join").expect("rewrite b");
        let doc = read(&merged);
        assert_eq!(
            doc,
            format!(
                "machine a.example login x password s3cret-a-{round}\n\
                 machine b.example login x password s3cret-b-{round}\n\
                 machine c.example login x password s3cret-c\n"
            ),
        );
    }
    assert!(
        read(&file_of(
            &root,
            "a",
            hbuiltins::plugincredential::present::NETRC_FILE
        ))
        .contains("s3cret-a-19")
    );
}

/// A rewrite whose write failed keeps the old bytes as what is on disk, so
/// the next rewrite with the same material writes the file.
#[tokio::test]
async fn a_failed_write_is_retried_by_the_next_rewrite() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-old", true),
    )])
    .await;
    let files = teardown.files().expect("qualifies");
    let path = file_of(&root, "t", "token");
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    files.set_before_rename({
        let fail = Arc::clone(&fail);
        move |_| {
            if fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::from_raw_os_error(libc::EACCES));
            }
            Ok(())
        }
    });
    files
        .rerender_blocking(0, &token("s3cret-new", true))
        .expect_err("the rename fails");
    assert_eq!(read(&path), "s3cret-old");
    files
        .rerender_blocking(0, &token("s3cret-new", true))
        .expect("rewrite");
    assert_eq!(read(&path), "s3cret-new");
}

/// The new sections of a merged document are kept before its write fails. The
/// next rewrite of any credential in the document then writes it, even when
/// the sections of that credential did not change.
#[tokio::test]
async fn a_merged_document_whose_write_failed_is_written_by_the_next_rewrite() {
    for (next, value) in [("//auth:a", "s3cret-a-new"), ("//auth:b", "s3cret-b")] {
        let (teardown, root, _sandbox, _engine, _home) = present(vec![
            (cred("a", netrc("a.example")), token("s3cret-a-old", true)),
            (cred("b", netrc("b.example")), token("s3cret-b", true)),
        ])
        .await;
        let files = teardown.files().expect("qualifies");
        let merged = root.join(NETRC_MERGED_NAME);
        let index = |name: &str| {
            files
                .rewritable()
                .into_iter()
                .find_map(|(i, c)| (c == name).then_some(i))
                .expect("rewritable")
        };
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        files.set_before_rename({
            let merged = merged.clone();
            move |path| {
                if path == merged && fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(std::io::Error::from_raw_os_error(libc::EACCES));
                }
                Ok(())
            }
        });
        files
            .rerender_blocking(index("//auth:a"), &token("s3cret-a-new", true))
            .expect_err("the rename fails");
        assert!(read(&merged).contains("s3cret-a-old"));

        let written = files
            .rerender_blocking(index(next), &token(value, true))
            .expect("rewrite");
        assert_eq!(
            read(&merged),
            "machine a.example login x password s3cret-a-new\n\
             machine b.example login x password s3cret-b\n",
            "after a rewrite of {next}"
        );
        assert_eq!(
            written,
            FilesWritten::Written {
                replaced: vec![merged],
                snapshot_only: vec![],
                runner_pins: false,
            },
        );
    }
}

/// Teardown closes the files: a rewrite after it writes nothing.
#[tokio::test]
async fn a_rerender_after_teardown_writes_nothing() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-old", true),
    )])
    .await;
    let files = Arc::clone(teardown.files().expect("qualifies"));
    teardown.close().await;
    assert_eq!(
        files
            .rerender(0, token("s3cret-new", true))
            .await
            .expect("rerender"),
        FilesWritten::Closed
    );
    assert!(!root.exists());
}

/// Closing a run's credentials while a rewrite holds its files' mutex (it is
/// writing) blocks no runtime worker. On a one-worker runtime this task keeps
/// running while the close waits, and the rewrite is written before the
/// removal. A close that blocks the worker makes this test hang.
#[tokio::test(flavor = "current_thread")]
async fn closing_during_a_rewrite_blocks_no_worker() {
    let (teardown, root, _sandbox, _engine, _home) = present(vec![(
        cred("t", templated(&[("token", "${token}")])),
        token("s3cret-old", true),
    )])
    .await;
    let files = Arc::clone(teardown.files().expect("qualifies"));
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = parking_lot::Mutex::new(release_rx);
    files.set_before_rename(move |_| {
        reached_tx.send(()).expect("the test waits for the rename");
        release_rx
            .lock()
            .recv()
            .expect("the test releases the rename");
        Ok(())
    });
    let write = tokio::spawn({
        let files = Arc::clone(&files);
        async move { files.rerender(0, token("s3cret-new", true)).await }
    });
    hcore::blocking::run(move || reached_rx.recv())
        .await
        .expect("the rewrite reached its rename");
    // What the refresh timer asks on a worker: answered while the rewrite
    // holds the files' mutex.
    assert!(!files.is_closed(), "not closed yet");

    let closing = tokio::spawn(teardown.close());
    // The only worker: this returns only if the close left it free.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!closing.is_finished(), "the close waits for the rewrite");
    assert!(root.exists(), "nothing is removed under a rewrite");

    release_tx.send(()).expect("release");
    closing.await.expect("close");
    assert!(
        matches!(
            write.await.expect("join").expect("rerender"),
            FilesWritten::Written { .. }
        ),
        "the rewrite in progress lands whole"
    );
    assert!(!root.exists(), "then the directory goes");
}

/// Closing a run stops its refresh timer first. `stopped` is reported while
/// the run's credential files are still there, and nothing is reported after
/// it. A rewrite that holds the files' mutex keeps the removal waiting, so
/// the test sees the order without a race.
#[tokio::test(flavor = "current_thread")]
async fn closing_reports_stopped_before_the_files_go() {
    use hcore::events::{BuildEventKind, RefreshOutcome};
    let (engine, _home) = engine();
    let sandbox = tempfile::tempdir().expect("sandbox");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let consumer = crate::engine::cache_test_support::addr("consumer");
    let (_mounts, teardown) = engine
        .present_credentials(
            &rs,
            &consumer,
            &[],
            lease(&sandbox),
            &held(vec![(
                cred("t", templated(&[("token", "${token}")])),
                token("s3cret-old", true),
            )]),
            None,
            None,
        )
        .await
        .expect("present");
    assert!(teardown.is_armed(), "an expiring file arms the timer");
    let root = credential_dir(sandbox.path());
    let files = Arc::clone(teardown.files().expect("qualifies"));
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = parking_lot::Mutex::new(release_rx);
    files.set_before_rename(move |_| {
        reached_tx.send(()).expect("the test waits for the rename");
        release_rx
            .lock()
            .recv()
            .expect("the test releases the rename");
        Ok(())
    });
    let write = tokio::spawn({
        let files = Arc::clone(&files);
        async move { files.rerender(0, token("s3cret-new", true)).await }
    });
    hcore::blocking::run(move || reached_rx.recv())
        .await
        .expect("the rewrite reached its rename");

    let closing = tokio::spawn(teardown.close());
    let stopped = loop {
        let e = rx.recv().await.expect("the run reports `stopped`");
        if let BuildEventKind::CredentialRefresh(d) = e.kind
            && matches!(d.outcome, RefreshOutcome::Stopped { .. })
        {
            break d;
        }
    };
    assert!(root.exists(), "`stopped` comes while the files are there");
    assert!(!closing.is_finished(), "the removal waits for the rewrite");
    assert_eq!(stopped.consumer, consumer.to_string());

    release_tx.send(()).expect("release");
    closing.await.expect("close");
    drop(write.await.expect("join").expect("rerender"));
    assert!(!root.exists(), "then the directory goes");
    while let Ok(e) = rx.try_recv() {
        assert!(
            !matches!(e.kind, BuildEventKind::CredentialRefresh(_)),
            "nothing is reported after `stopped`: {e:?}"
        );
    }
}

/// A presentation setting `env` (and `files`, when given), each a template.
fn with_env(env: &[(&str, &str)], files: &[(&str, &str)]) -> Presentation {
    Presentation {
        env: env
            .iter()
            .map(|(n, t)| (n.to_string(), Deferred::new(*t)))
            .collect(),
        ..templated(files)
    }
}

/// `{token}`, expiring `secs` from now.
fn token_for(value: &str, secs: u64) -> Material {
    Material {
        expires_at: Some(unix_secs(SystemTime::now()) + secs),
        ..token(value, false)
    }
}

/// Present `creds` to `//pkg:consumer` with the target's `timeout`, and
/// return the `snapshot_only` events it emitted. The timer of a qualifying
/// file emits other events, which are left out.
async fn snapshot_events(
    creds: Vec<(ResolvedCredential, Material)>,
    timeout: Option<std::time::Duration>,
) -> Vec<hcore::events::CredentialRefreshData> {
    let (engine, _home) = engine();
    let sandbox = tempfile::tempdir().expect("sandbox");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let consumer = crate::engine::cache_test_support::addr("consumer");
    let (_mounts, _teardown) = engine
        .present_credentials(
            &rs,
            &consumer,
            &[],
            lease(&sandbox),
            &held(creds),
            None,
            timeout,
        )
        .await
        .expect("present");
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let hcore::events::BuildEventKind::CredentialRefresh(d) = e.kind
            && matches!(
                d.outcome,
                hcore::events::RefreshOutcome::SnapshotOnly { .. }
            )
        {
            out.push(*d);
        }
    }
    out
}

/// An env-only presentation of expiring material keeps nothing and renders no
/// dummy. There is no file or section to compare, and the material outlives
/// the snapshot window.
#[tokio::test(flavor = "current_thread")]
async fn an_env_only_expiring_credential_renders_no_dummy() {
    DUMMY_RENDERS.with(|n| n.set(0));
    let (teardown, _root, _sandbox, _engine, _home) = present(vec![(
        cred("e", with_env(&[("TOKEN", "${token}")], &[])),
        token("s3cret-value", true),
    )])
    .await;
    assert!(teardown.files().is_none());
    assert_eq!(DUMMY_RENDERS.with(std::cell::Cell::get), 0);
}

/// Each credential whose environment holds expiring material emits one
/// `snapshot_only{env}`, however many of its variables hold it. The event has
/// `via: env` and carries no material.
#[tokio::test]
async fn snapshot_only_warns_once_per_credential() {
    let events = snapshot_events(
        vec![
            (
                cred(
                    "a",
                    with_env(&[("TOKEN", "${token}"), ("AUTH", "Bearer ${token}")], &[]),
                ),
                token_for("s3cret-value-a", 300),
            ),
            (
                cred("b", with_env(&[("B_TOKEN", "${token}")], &[])),
                token_for("s3cret-value-b", 300),
            ),
        ],
        None,
    )
    .await;
    let mut credentials: Vec<&str> = events.iter().map(|e| e.credential.as_str()).collect();
    credentials.sort_unstable();
    assert_eq!(credentials, ["//auth:a", "//auth:b"], "{events:?}");
    for e in &events {
        assert_eq!(
            e.outcome,
            hcore::events::RefreshOutcome::SnapshotOnly {
                reason: hcore::events::SnapshotOnlyReason::Env
            }
        );
        assert_eq!(e.via, hcore::events::RefreshVia::Env);
        let json = serde_json::to_string(e).expect("serialize");
        assert!(!json.contains("s3cret"), "material in an event: {json}");
    }
}

/// No event is emitted when the material outlives `max(15 min, timeout)`, or
/// when no variable's value changes with the material. A literal is no
/// snapshot, even when it contains the secret's text.
#[tokio::test]
async fn snapshot_only_is_silent_for_long_lived_env_material() {
    let env = || cred("e", with_env(&[("TOKEN", "${token}")], &[]));
    // 20 minutes left: outside the 15 minute floor.
    assert!(
        snapshot_events(vec![(env(), token_for("s3cret-value", 1200))], None)
            .await
            .is_empty()
    );
    // The same, with a 30 minute timeout: inside the window.
    assert_eq!(
        snapshot_events(
            vec![(env(), token_for("s3cret-value", 1200))],
            Some(std::time::Duration::from_secs(1800)),
        )
        .await
        .len(),
        1
    );
    // A timeout under the floor keeps the floor.
    assert!(
        snapshot_events(
            vec![(env(), token_for("s3cret-value", 1200))],
            Some(std::time::Duration::from_secs(60)),
        )
        .await
        .is_empty()
    );
    // Expiring in 5 minutes, but the environment holds no material: the
    // token is a file, and `REGION` a literal that happens to contain it.
    assert!(
        snapshot_events(
            vec![(
                cred(
                    "e",
                    with_env(&[("REGION", "eu-west-1")], &[("token", "${token}")]),
                ),
                token_for("west-1", 300),
            )],
            None,
        )
        .await
        .is_empty()
    );
}
