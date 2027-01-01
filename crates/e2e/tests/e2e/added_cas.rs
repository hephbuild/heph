//! The CAs added to this machine, for the commands of targets
//! (`docs/EXEC_RUNNERS.md`, "The CAs added to this machine").
//!
//! These tests show that the bundle reaches a command, with no runner and under
//! `wrap`, and that no key changes. `execrunner`'s `machine` tests what is in the
//! bundle. `added_cas_client` tests a real client, and entrypoints.
//! `tests/credential.rs` tests variables that a target copies from the host.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::run_json::run_json_cancel_on_file;
use heph::{pluginbuildfile, pluginexec};
use hexecrunner::machine::settings::{MachineConfig, Mode};
use hexecrunner::machine::store::{OsCas, OsStore};
use hexecrunner::machine::variables::CaVars;
use hplugin::diagnostic::NetworkFrame;
use htestkit::{Workspace, WorkspaceBuilder, artifact_string};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Two self-signed CAs, "heph test 1" and "heph test 2".
pub(super) const CA_1: &str = "-----BEGIN CERTIFICATE-----
MIIBgTCCASigAwIBAgITPSg6NMdrap1xGdx8TA+k+UB48TAKBggqhkjOPQQDAjAW
MRQwEgYDVQQDDAtoZXBoIHRlc3QgMTAgFw0yNjEyMzExMTE0MjJaGA8yMTI2MTIw
NzExMTQyMlowFjEUMBIGA1UEAwwLaGVwaCB0ZXN0IDEwWTATBgcqhkjOPQIBBggq
hkjOPQMBBwNCAARL7tYUbBwR+waD2/w5UVvmpqciw7voQq2mJUgb7AgxvtGbh1Je
xBQD41r8gNR4uf5T7vbyPYD6lvMg05eBv+m+o1MwUTAdBgNVHQ4EFgQU+Gj/eNjE
3ipe1WomXdwS6zQZFwMwHwYDVR0jBBgwFoAU+Gj/eNjE3ipe1WomXdwS6zQZFwMw
DwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNHADBEAiAHTPjUm1lxmKr1U/Hj
VRVhzVo5W0ZKVueQlkPXTrdtAQIgEWigSyrvEeVhw9J0v8HQRRMkq5bKUbh0Wj5p
s8fnf2o=
-----END CERTIFICATE-----
";
pub(super) const CA_2: &str = "-----BEGIN CERTIFICATE-----
MIIBgzCCASmgAwIBAgIUSFVk4GUFCEoHdYkfwYYXGj7jK40wCgYIKoZIzj0EAwIw
FjEUMBIGA1UEAwwLaGVwaCB0ZXN0IDIwIBcNMjYxMjMxMTExNDIyWhgPMjEyNjEy
MDcxMTE0MjJaMBYxFDASBgNVBAMMC2hlcGggdGVzdCAyMFkwEwYHKoZIzj0CAQYI
KoZIzj0DAQcDQgAERGzOqBBsKrYjp8hb6OoKY7hpgIRvmk28fVaIa7F+5FEq1kkX
ck17AfrRB4OWqcOF48UrSyo/pRCob2i4GDSp4KNTMFEwHQYDVR0OBBYEFHzb0bAs
yNlhUFTj71uIRgggVE6rMB8GA1UdIwQYMBaAFHzb0bAsyNlhUFTj71uIRgggVE6r
MA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIgaQbAhbyTyAQW0A54
8rAyscBh1Ahkm8v7DWMCtfXe5iYCIQDQnDbP38GnLsdyq3tP9fNTYnjeA07Ur2N4
IlZ5BQjv3w==
-----END CERTIFICATE-----
";

/// The store of a machine without added CAs. It counts how often heph reads it.
#[derive(Default)]
struct Empty(AtomicU32);

impl OsStore for Empty {
    fn read(&self) -> anyhow::Result<OsCas> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(OsCas::default())
    }
}

/// The config of a heph whose `SSL_CERT_FILE` names `ca`.
fn machine(store: &Arc<Empty>, ca: &Path) -> MachineConfig {
    MachineConfig {
        mode: Mode::Auto,
        store: Arc::clone(store) as _,
        env: [("SSL_CERT_FILE".into(), ca.into())].into(),
        ..MachineConfig::default()
    }
}

pub(super) fn builder(machine: MachineConfig) -> anyhow::Result<WorkspaceBuilder> {
    builder_with(machine, CaVars::default())
}

/// [`builder`], where the config names the variables `vars`.
pub(super) fn builder_with(
    machine: MachineConfig,
    vars: CaVars,
) -> anyhow::Result<WorkspaceBuilder> {
    let bash = pluginexec::Driver::new_bash().with_host_path();
    Ok(WorkspaceBuilder::new()?
        .with_machine(machine)
        .with_ca_vars(vars.clone())
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(bash.with_ca_variables(vars))))
}

/// A folder outside the workspace with the two CAs.
fn cas() -> anyhow::Result<(tempfile::TempDir, PathBuf, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let (one, two) = (dir.path().join("1.pem"), dir.path().join("2.pem"));
    std::fs::write(&one, CA_1)?;
    std::fs::write(&two, CA_2)?;
    Ok((dir, one, two))
}

/// The second line of the PEM. A bundle with this line has the CA.
pub(super) fn mark(ca: &str) -> &str {
    ca.lines().nth(1).expect("a line")
}

/// A `bash` target that writes down the variable and the file it names.
const SHOW: &str = r#"echo "at ${SSL_CERT_FILE:-none}" > $OUT; [ -z "${SSL_CERT_FILE:-}" ] || cat "$SSL_CERT_FILE" >> $OUT"#;

pub(super) fn target(name: &str, extra: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"{name}.txt\", run = '''{SHOW}''', {extra})\n"
    )
}

/// A `wrap` runner target with this `env`, as JSON.
pub(super) fn wrap(name: &str, env: &str) -> String {
    let json = format!(
        r#"{{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {{"env": {env}}}}}"#
    );
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"runner.json\", run = '''cat > $OUT <<'JSON'\n{json}\nJSON''')\n"
    )
}

async fn show(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    Ok(artifact_string(&*ws.run(addr).await?))
}

#[tokio::test]
async fn a_target_gets_the_bundle_and_heph_looks_once() -> anyhow::Result<()> {
    let (_dir, one, _) = cas()?;
    let store = Arc::new(Empty::default());
    let ws = builder(machine(&store, &one))?.build()?;
    ws.write_build_file("p", &(target("a", "") + &target("b", "")));

    ws.get_spec("//p:a").await?;
    assert_eq!(store.0.load(Ordering::SeqCst), 0, "a query looked for CAs");
    for addr in ["//p:a", "//p:b"] {
        let got = show(&ws, addr).await?;
        assert!(
            got.contains("/machine/") && got.contains(mark(CA_1)),
            "{got}"
        );
    }
    assert_eq!(store.0.load(Ordering::SeqCst), 1);
    Ok(())
}

/// A variable in the config names the bundle too, but not for a target that
/// declares `SSL_CERT_FILE`.
#[tokio::test]
async fn a_configured_variable_reaches_a_target() -> anyhow::Result<()> {
    let (_dir, one, _) = cas()?;
    let vars = CaVars::new(["TOOL_CERT_FILE".to_string()]);
    let ws = builder_with(machine(&Arc::default(), &one), vars)?.build()?;
    let names = |name: &str, extra: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"{name}.txt\", run = '''echo \"${{SSL_CERT_FILE:-none}}|${{TOOL_CERT_FILE:-none}}\" > $OUT''', {extra})\n"
        )
    };
    let declares = names("declares", r#"env = {"SSL_CERT_FILE": "/mine.pem"}"#);
    ws.write_build_file("p", &(names("plain", "") + &declares));

    let plain = show(&ws, "//p:plain").await?;
    let (main, tool) = plain.trim_end().split_once('|').expect("two values");
    assert!(main.contains("/machine/"), "{plain}");
    assert_eq!(main, tool);
    assert_eq!(show(&ws, "//p:declares").await?, "/mine.pem|none\n");
    Ok(())
}

/// The CAs and the names of their variables reach no cache key: without CAs, with
/// one, with another one and with a configured name, the keys are equal. A cache
/// hit shows this, because each engine returns what the first one wrote.
#[tokio::test]
async fn no_setting_reaches_a_key() -> anyhow::Result<()> {
    let (_dir, one, two) = cas()?;
    let store = Arc::new(Empty::default());
    let ws = builder(MachineConfig::default())?.build()?;
    ws.write_build_file(
        "p",
        &[
            wrap("runner", "{}"),
            target("plain", ""),
            target("wrapped", r#"runner = "//p:runner""#),
            target("inputs", r#"cache = {"remote": False, "key_on": "inputs"}"#),
            // This runs again if the key of `inputs` changes.
            target("dependent", r#"deps = ["//p:inputs"]"#),
        ]
        .concat(),
    );
    const ADDRS: [&str; 4] = ["//p:plain", "//p:wrapped", "//p:inputs", "//p:dependent"];
    for addr in ADDRS {
        assert_eq!(show(&ws, addr).await?, "at none\n", "{addr}");
    }
    let named = CaVars::new(["TOOL_CERT_FILE".to_string()]);
    for (ca, vars) in [
        (&one, CaVars::default()),
        (&two, CaVars::default()),
        (&one, named),
    ] {
        let engine = builder_with(machine(&store, ca), vars)?.build_beside(&ws)?;
        let ws = Beside { engine };
        for addr in ADDRS {
            assert_eq!(ws.show(addr).await?, "at none\n", "{addr}: not a cache hit");
        }
    }
    assert_eq!(
        store.0.load(Ordering::SeqCst),
        0,
        "heph looked for CAs though everything is cached"
    );
    Ok(())
}

/// Another heph in the same workspace.
pub(super) struct Beside {
    pub(super) engine: Arc<heph::engine::Engine>,
}

impl Beside {
    pub(super) async fn show(&self, addr: &str) -> anyhow::Result<String> {
        let rs = self.engine.new_state();
        let addr = hmodel::htaddr::parse_addr(addr)?;
        let result = Arc::clone(&self.engine)
            .result_addr(
                rs,
                &addr,
                heph::engine::OutputMatcher::All,
                &Default::default(),
            )
            .await?;
        Ok(artifact_string(&result))
    }
}

/// The bundle has the runner's own CA. Under another runner it does not.
#[tokio::test]
async fn a_wrap_runners_ca_joins_for_its_targets_only() -> anyhow::Result<()> {
    let (_dir, one, two) = cas()?;
    let ws = builder(machine(&Arc::default(), &one))?.build()?;
    let env = format!(r#"{{"SSL_CERT_FILE": "{}"}}"#, two.display());
    ws.write_build_file("r", &wrap("with", &env));
    ws.write_build_file("s", &wrap("without", "{}"));
    ws.write_build_file(
        "p",
        &(target("a", r#"runner = "//r:with""#) + &target("b", r#"runner = "//s:without""#)),
    );
    let with = show(&ws, "//p:a").await?;
    assert!(
        with.contains(mark(CA_1)) && with.contains(mark(CA_2)),
        "{with}"
    );
    let without = show(&ws, "//p:b").await?;
    assert!(
        without.contains(mark(CA_1)) && !without.contains(mark(CA_2)),
        "{without}"
    );
    Ok(())
}

/// heph waits 5 seconds for the store. A cancelled run must not wait that long.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_cancelled_while_heph_looks_stops_at_once() -> anyhow::Result<()> {
    #[derive(Default)]
    struct Hangs(tokio::sync::Notify);
    impl OsStore for Hangs {
        fn read(&self) -> anyhow::Result<OsCas> {
            self.0.notify_one();
            loop {
                std::thread::park();
            }
        }
    }
    let store = Arc::new(Hangs::default());
    let ws = builder(MachineConfig {
        mode: Mode::Auto,
        store: Arc::clone(&store) as _,
        ..MachineConfig::default()
    })?
    .build()?;
    ws.write_build_file("p", &target("a", ""));

    let rs = ws.engine.new_state();
    let addr = hmodel::htaddr::parse_addr("//p:a")?;
    let all = heph::engine::OutputMatcher::All;
    let options = Default::default();
    let run = Arc::clone(&ws.engine).result_addr(Arc::clone(&rs), &addr, all, &options);
    let cancel = async {
        store.0.notified().await;
        rs.ctoken().cancel();
        std::time::Instant::now()
    };
    let (run, cancelled) = tokio::join!(run, cancel);
    assert!(run.is_err());
    let took = cancelled.elapsed();
    assert!(took < std::time::Duration::from_secs(3), "{took:?}");
    Ok(())
}

/// The failure of `addr`, as `heph inspect failure --json` has it.
async fn failure_of(
    engine: &Arc<heph::engine::Engine>,
    addr: &str,
) -> anyhow::Result<serde_json::Value> {
    let beside = Beside {
        engine: Arc::clone(engine),
    };
    anyhow::ensure!(beside.show(addr).await.is_err(), "{addr} did not fail");
    engine.failure_slots().writes_drained().await;
    let addr = hmodel::htaddr::parse_addr(addr)?;
    let view = heph::commands::inspect::failure::inspect_view(engine, &addr)?;
    Ok(serde_json::to_value(view.expect("a recorded failure"))?)
}

/// The `network` of the failure of `addr`.
pub(super) async fn failed_with(
    engine: &Arc<heph::engine::Engine>,
    addr: &str,
) -> anyhow::Result<serde_json::Value> {
    let network = failure_of(engine, addr).await?.get("network").cloned();
    network.ok_or_else(|| anyhow::anyhow!("no key `network`"))
}

/// A failure is not cached, so a cache hit cannot show that its key stays the
/// same. This compares the keys that the failures record.
#[tokio::test]
async fn no_setting_reaches_the_key_of_a_failure() -> anyhow::Result<()> {
    let (_dir, one, two) = cas()?;
    let ws = builder(MachineConfig::default())?.build()?;
    let build = [
        wrap("runner", "{}"),
        r#"
target(name = "plain", driver = "bash", run = "exit 3")
target(name = "wrapped", driver = "bash", run = "exit 3", runner = "//p:runner")
"#
        .to_string(),
    ];
    ws.write_build_file("p", &build.concat());
    let off = MachineConfig {
        mode: Mode::Off,
        ..machine(&Arc::default(), &one)
    };
    let settings = [
        (off, "off"),
        (machine(&Arc::default(), &one), "given"),
        (machine(&Arc::default(), &two), "given"),
    ];
    for addr in ["//p:plain", "//p:wrapped"] {
        let unset = failure_of(&ws.engine, addr).await?;
        assert!(unset["hashin"].is_string(), "{addr}: {unset:#}");
        for (cfg, state) in &settings {
            let engine = builder(cfg.clone())?.build_beside(&ws)?;
            let failure = failure_of(&engine, addr).await?;
            assert_eq!(failure["network"]["state"], *state, "{addr}");
            assert_eq!(failure["hashin"], unset["hashin"], "{addr}: {state}");
        }
    }
    Ok(())
}

/// A user who stops a run must not read that the network is a possible reason. The
/// command has the bundle when the run stops, so heph knows what it got.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_run_does_not_say_what_the_command_got() -> anyhow::Result<()> {
    let (dir, one, _) = cas()?;
    let started = dir.path().join("started");
    let ws = builder(machine(&Arc::default(), &one))?.build()?;
    ws.write_build_file(
        "p",
        &format!(
            "target(name = \"t\", driver = \"bash\", run = '''[ -n \"$SSL_CERT_FILE\" ] && : > {}; sleep 60''')\n",
            started.display()
        ),
    );
    let addr = hmodel::htaddr::parse_addr("//p:t")?;
    let matcher = heph::htmatcher::Matcher::Addr(addr.clone());
    let run = run_json_cancel_on_file(&ws.engine, &matcher, &["--json"], &started);
    let run = tokio::time::timeout(std::time::Duration::from_secs(30), run).await?;
    let err = run.res.as_ref().expect_err("cancelled");
    assert!(hplugin::error::is_cancelled(err), "{err:#}");
    let frames = hcore::hmemoizer::frames(err);
    let network = frames.iter().find_map(|f| f.downcast_ref::<NetworkFrame>());
    assert!(network.is_none(), "{network:?}");
    let entry = run.entry("//p:t");
    assert_eq!(entry["outcome"], "cancelled", "{entry:#}");
    assert!(entry["network"].is_null(), "{entry:#}");
    ws.engine.failure_slots().writes_drained().await;
    let view = heph::commands::inspect::failure::inspect_view(&ws.engine, &addr)?;
    assert!(view.is_none(), "{view:?}");
    Ok(())
}

/// A failure records what heph gave its run. An engine that nobody configured for
/// this records nothing, because its user turned nothing off.
#[tokio::test]
async fn a_failure_records_what_the_run_was_given() -> anyhow::Result<()> {
    struct Broken;
    impl OsStore for Broken {
        fn read(&self) -> anyhow::Result<OsCas> {
            anyhow::bail!("no store")
        }
    }
    let (_dir, one, _) = cas()?;
    let with = |mode, store| MachineConfig {
        mode,
        store,
        ..MachineConfig::default()
    };
    let empty = || Arc::new(Empty::default()) as Arc<dyn OsStore>;
    let state = |state: &str| serde_json::json!({"state": state});

    let ws = builder(MachineConfig::default())?.build()?;
    ws.write_build_file(
        "p",
        "target(name = \"t\", driver = \"bash\", run = \"exit 3\")\n",
    );
    assert!(failed_with(&ws.engine, "//p:t").await?.is_null());
    for (cfg, expected) in [
        (machine(&Arc::default(), &one), "given"),
        (with(Mode::Auto, empty()), "nothing_to_add"),
        (with(Mode::Off, empty()), "off"),
        (with(Mode::Auto, Arc::new(Broken)), "discovery_failed"),
    ] {
        let engine = builder(cfg)?.build_beside(&ws)?;
        assert_eq!(failed_with(&engine, "//p:t").await?, state(expected));
    }
    Ok(())
}

/// Without this, a runner target that writes its environment into `runner.json`
/// puts the bundle's path into the key of every target of the runner.
#[tokio::test]
async fn a_runner_that_records_the_bundle_is_refused() -> anyhow::Result<()> {
    let (_dir, one, _) = cas()?;
    let ws = builder(machine(&Arc::default(), &one))?.build()?;
    ws.write_build_file(
        "p",
        &format!(
            "target(name = \"runner\", driver = \"bash\", out = \"runner.json\", run = '''{}''')\n{}",
            r#"cat > $OUT <<JSON
{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {"env": {"SSL_CERT_FILE": "$SSL_CERT_FILE"}}}
JSON"#,
            target("a", r#"runner = "//p:runner""#),
        ),
    );
    let err = ws.run("//p:a").await.err().expect("refused");
    let err = format!("{err:#}");
    assert!(
        err.contains("runner //p:runner: ") && err.contains("`config.env.SSL_CERT_FILE`"),
        "{err}"
    );
    Ok(())
}
