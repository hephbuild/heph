//! The CAs added to this machine, tested with a client that verifies a server
//! behind an interceptor (`tls-testkit`). The tests of entrypoints are here too: an
//! entrypoint has the caller's environment. See also `added_cas`.

#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::added_cas::{Beside, CA_1, CA_2, builder, mark, target, wrap};
use hcore::process::Exit;
use heph::engine::{Engine, InvokeOutcome, InvokeRequest};
use hexecrunner::machine::certs::parse;
use hexecrunner::machine::settings::{MachineConfig, Mode};
use hexecrunner::machine::store::{OsCas, OsStore};
use hexecrunner::machine::variables::CaVars;
use hexecrunner::registry::{ExecRunner, Network, RunnerCtx};
use hmodel::htaddr::parse_addr;
use htestkit::artifact_string;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tls_testkit::Interceptor;

/// What `tls_testkit::client` prints when it connects to an interceptor.
const TRUSTED: &str = "trusted: intercepted\n";
const UNTRUSTED: &str = "untrusted: UnknownIssuer\n";

/// A variable that heph does not know.
const UNKNOWN: &str = "SOME_TOOL_CERT_FILE";

/// The store of a machine where an admin added some CAs.
struct Admin(OsCas);

impl OsStore for Admin {
    fn read(&self) -> anyhow::Result<OsCas> {
        Ok(self.0.clone())
    }
}

/// The config of a heph on a machine with the added CAs `added` and one public CA,
/// [`CA_2`]. The environment of this heph is empty.
fn machine(added: &[&str]) -> anyhow::Result<MachineConfig> {
    let certs = |pem: &str| parse(pem.as_bytes());
    let added: Vec<_> = added.iter().map(|ca| certs(ca)).collect::<Result<_, _>>()?;
    let cas = OsCas {
        added: added.into_iter().flatten().collect(),
        public: certs(CA_2)?.into_iter().collect(),
        ..OsCas::default()
    };
    Ok(MachineConfig {
        mode: Mode::Auto,
        store: Arc::new(Admin(cas)),
        ..MachineConfig::default()
    })
}

/// The command that connects to `interceptor`, which answers as `example.com`.
fn connect(interceptor: &Interceptor) -> String {
    let client = env!("CARGO_BIN_EXE_tls-client");
    format!("'{client}' {} example.com", interceptor.addr())
}

/// Run the entrypoint `addr` with the caller's environment `env`. It writes to
/// the file that `$TO` names, which this returns.
async fn invoke(
    engine: &Arc<Engine>,
    addr: &str,
    cwd: &Path,
    env: &[(&str, &str)],
) -> anyhow::Result<String> {
    let to = cwd.join("invoked.txt");
    let mut env: Vec<(OsString, OsString)> =
        env.iter().map(|(k, v)| (k.into(), v.into())).collect();
    env.push(("PATH".into(), "/usr/bin:/bin".into()));
    env.push(("TO".into(), to.clone().into()));
    let request = InvokeRequest::new(parse_addr(addr)?, cwd, env);
    match Arc::clone(engine)
        .invoke(engine.new_state(), request)
        .await?
    {
        InvokeOutcome::Exited(exit) => assert_eq!(exit, Exit::Code(0)),
        other => panic!("{other:?}"),
    }
    Ok(std::fs::read_to_string(to)?)
}

/// What a client prints when it connects to `interceptor` with no runner, under
/// `wrap` and as an entrypoint.
async fn verdicts(
    machine: MachineConfig,
    interceptor: &Interceptor,
) -> anyhow::Result<[String; 3]> {
    let ws = builder(machine)?.build()?;
    let connect = connect(interceptor);
    let to_out = |name: &str, extra: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"{name}.txt\", run = '''{connect} > $OUT''', {extra})\n"
        )
    };
    let build = [
        wrap("runner", "{}"),
        to_out("plain", ""),
        to_out("wrapped", r#"runner = "//p:runner""#),
        format!(
            "target(name = \"tool\", driver = \"bash\", entrypoint = True, run = '''{connect} > \"$TO\"''')\n"
        ),
    ];
    ws.write_build_file("p", &build.concat());
    Ok([
        artifact_string(&*ws.run("//p:plain").await?),
        artifact_string(&*ws.run("//p:wrapped").await?),
        invoke(&ws.engine, "//p:tool", ws.dir.path(), &[]).await?,
    ])
}

/// Without the bundle the client must refuse the certificate. So a connection that
/// failed for another reason does not pass this test.
#[tokio::test]
async fn a_client_trusts_an_interceptor_only_with_the_bundle() -> anyhow::Result<()> {
    let interceptor = Interceptor::start()?;
    let on = machine(&[interceptor.ca_pem()])?;
    let off = MachineConfig {
        mode: Mode::Off,
        ..on.clone()
    };
    assert_eq!(verdicts(off, &interceptor).await?, [UNTRUSTED; 3]);
    assert_eq!(interceptor.trusted(), 0);
    assert_eq!(verdicts(on, &interceptor).await?, [TRUSTED; 3]);
    assert_eq!(interceptor.trusted(), 3);
    Ok(())
}

/// A variable of any name gets the bundle if it has the same value as in heph's
/// environment and names a CA file. The file here has only public CAs, so without
/// this the client would refuse the server. A variable that names another kind of
/// file, or has another value, stays.
#[tokio::test]
async fn a_client_that_reads_a_variable_heph_does_not_know_connects() -> anyhow::Result<()> {
    let interceptor = Interceptor::start()?;
    let dir = tempfile::tempdir()?;
    let file = |name: &str, text: &str| -> anyhow::Result<String> {
        let path = dir.path().join(name);
        std::fs::write(&path, text)?;
        Ok(path.display().to_string())
    };
    let public = file("public.pem", CA_2)?;
    let notes = file("notes", "no certificate")?;
    let own = [
        (UNKNOWN, public.as_str()),
        ("NOTES", &notes),
        ("DECLARED", &public),
    ];
    let mut machine = machine(&[interceptor.ca_pem()])?;
    machine.env = own.iter().map(|(k, v)| (k.into(), v.into())).collect();
    let ws = builder(machine)?.build()?;
    let mine = file("mine.pem", CA_1)?;
    let connect = connect(&interceptor);
    ws.write_build_file(
        "p",
        &format!(
            "target(name = \"tool\", driver = \"bash\", entrypoint = True, env = {{\"DECLARED\": \"{mine}\"}}, run = '''(SSL_CERT_FILE=\"${UNKNOWN}\" {connect}; echo \"$NOTES|$DECLARED\") > \"$TO\"''')\n"
        ),
    );
    let got = invoke(&ws.engine, "//p:tool", ws.dir.path(), &own).await?;
    assert_eq!(got, format!("{TRUSTED}{notes}|{mine}\n"));
    Ok(())
}

#[tokio::test]
async fn an_entrypoints_environment_changes_only_in_ca_variables() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let public = dir.path().join("public.pem");
    std::fs::write(&public, CA_2)?;
    let public = public.display().to_string();
    let caller = [
        ("SSL_CERT_FILE", public.as_str()),
        (UNKNOWN, &public),
        ("HTTPS_PROXY", "http://proxy.test:3128"),
        ("EDITOR", "vi"),
        ("EMPTY", ""),
    ];
    let mut on = machine(&[CA_1])?;
    on.ca_vars = CaVars::new(["ADDED_CERT_FILE".to_string()]);
    on.env = caller.iter().map(|(k, v)| (k.into(), v.into())).collect();
    let off = MachineConfig {
        mode: Mode::Off,
        ..on.clone()
    };
    let ws = builder(off)?.build()?;
    ws.write_build_file(
        "p",
        "target(name = \"tool\", driver = \"bash\", entrypoint = True, run = '''/usr/bin/env > \"$TO\"''')\n",
    );
    let on = builder(on)?.build_beside(&ws)?;
    let mut envs = Vec::new();
    for engine in [&ws.engine, &on] {
        let got = invoke(engine, "//p:tool", ws.dir.path(), &caller).await?;
        let vars = got.lines().filter_map(|l| l.split_once('='));
        let vars: BTreeMap<_, _> = vars.map(|(k, v)| (k.to_string(), v.to_string())).collect();
        envs.push(vars);
    }
    let [off, on] = envs.try_into().expect("two");
    for (name, value) in caller {
        assert_eq!(off.get(name).map(String::as_str), Some(value), "{name}");
    }

    let is_bundle = |v: &str| v.contains("/machine/") && v.ends_with(".pem");
    let bundles = on.iter().filter(|(_, v)| is_bundle(v));
    let bundles: BTreeSet<&str> = bundles.map(|(k, _)| k.as_str()).collect();
    let expected: BTreeSet<&str> = ["SSL_CERT_FILE", "ADDED_CERT_FILE", UNKNOWN].into();
    assert_eq!(bundles, expected);

    // Each invocation has a folder of its own, which some variables name.
    let rest = |env: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        let rest = env.iter().filter(|(k, _)| !expected.contains(k.as_str()));
        rest.map(|(k, v)| {
            let v = if v.contains("/__invoke/") { "" } else { v };
            (k.clone(), v.to_string())
        })
        .collect()
    };
    assert_eq!(rest(&off), rest(&on));
    Ok(())
}

/// Two hephs with different CAs run at once in one workspace, and each target gets
/// the CAs of its heph. After a CA is removed, a later heph does not give it.
#[tokio::test]
async fn each_heph_gives_its_own_cas_and_a_removed_one_is_gone() -> anyhow::Result<()> {
    let ws = builder(MachineConfig::default())?.build()?;
    // Two targets, because two hephs take turns to run the same one.
    ws.write_build_file(
        "p",
        &(target("a", "cache = False") + &target("b", "cache = False")),
    );
    let beside = |machine: MachineConfig| -> anyhow::Result<Beside> {
        let engine = builder(machine)?.build_beside(&ws)?;
        Ok(Beside { engine })
    };
    let interceptor = Interceptor::start()?;
    let other = interceptor.ca_pem();
    let (one, two) = (
        beside(machine(&[CA_1])?)?,
        beside(machine(&[CA_1, other])?)?,
    );
    let (one, two) = tokio::try_join!(one.show("//p:a"), two.show("//p:b"))?;
    let has = |text: &str| [CA_1, other, CA_2].map(|ca| text.contains(mark(ca)));
    assert_eq!(has(&one), [true, false, true], "{one}");
    assert_eq!(has(&two), [true, true, true], "{two}");

    let removed = beside(machine(&[other])?)?.show("//p:b").await?;
    assert_eq!(has(&removed), [false, true, true], "{removed}");
    let none = beside(machine(&[])?)?.show("//p:b").await?;
    assert_eq!(none, "at none\n");
    Ok(())
}

/// `on` is for a system that writes added CAs into its own bundle, where heph
/// cannot tell them from the public ones.
#[tokio::test]
async fn on_gives_the_bundle_with_nothing_to_add() -> anyhow::Result<()> {
    let ws = builder(MachineConfig {
        mode: Mode::On,
        ..machine(&[])?
    })?
    .build()?;
    ws.write_build_file("p", &target("a", ""));
    let got = artifact_string(&*ws.run("//p:a").await?);
    assert!(
        got.contains("/machine/") && got.contains(mark(CA_2)),
        "{got}"
    );
    Ok(())
}

/// Released plugins write the proxy into `runner.json`, so this cannot be an error.
/// heph warns once, and leaves out the value, which can hold a password.
#[tokio::test]
async fn a_runner_that_records_a_proxy_runs_with_a_warning() -> anyhow::Result<()> {
    const PROXY: &str = "http://me:s3cret@proxy.test:3128";
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let run = r#"runner = "//p:runner", cache = False, run = '''echo "$HTTPS_PROXY" > $OUT'''"#;
    let show = |name: &str| {
        format!("target(name = \"{name}\", driver = \"bash\", out = \"{name}.txt\", {run})\n")
    };
    let runner = wrap("runner", &format!(r#"{{"HTTPS_PROXY": "{PROXY}"}}"#));
    ws.write_build_file("p", &(runner + &show("a") + &show("b")));
    let (got, log) = super::cache_credential::capture_warnings(async {
        let a = artifact_string(&*ws.run("//p:a").await?);
        let b = artifact_string(&*ws.run("//p:b").await?);
        anyhow::Ok([a, b])
    })
    .await;
    assert_eq!(got?, [format!("{PROXY}\n"), format!("{PROXY}\n")]);
    assert_eq!(log.matches("holds a proxy").count(), 1, "{log}");
    assert!(
        log.contains("//p:runner") && log.contains("config.env.HTTPS_PROXY"),
        "{log}"
    );
    assert!(
        !log.contains("s3cret") && !log.contains("proxy.test"),
        "{log}"
    );
    Ok(())
}

/// A runner that counts how often heph asks for its network. It answers that its
/// targets are on this machine, or fails if `fails` is set.
struct Asked {
    times: Arc<AtomicU32>,
    fails: bool,
}

#[async_trait::async_trait]
impl ExecRunner for Asked {
    fn name(&self) -> &str {
        "asked"
    }

    async fn prepare(
        &self,
        _ctx: &RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }

    async fn network(&self, _ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        self.times.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        anyhow::ensure!(!self.fails, "no answer");
        Ok(Network::ThisMachine { env: Vec::new() })
    }
}

/// The target `runner`, whose `runner.json` names the exec runner `runs_in`.
fn runner_target(runs_in: &str) -> String {
    format!(
        "target(name = \"runner\", driver = \"bash\", out = \"runner.json\", run = '''echo '{{\"version\": 1, \"fingerprint\": \"fp\", \"runner\": \"{runs_in}\", \"config\": {{}}}}' > $OUT''')\n"
    )
}

/// A runner that does not say whose network its targets are on, like any runner
/// that keeps the default `network`.
struct Silent;

#[async_trait::async_trait]
impl ExecRunner for Silent {
    fn name(&self) -> &str {
        "silent"
    }

    async fn prepare(
        &self,
        _ctx: &RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }
}

/// Such a runner can be a container, which does not see the bundle's file. A
/// variable that names a missing file breaks every download there.
#[tokio::test]
async fn a_runner_that_does_not_say_its_network_gives_its_targets_nothing() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?
        .with_exec_runner(Arc::new(Silent))
        .build()?;
    let build = [
        runner_target("silent"),
        target("silent", r#"runner = "//p:runner""#),
        target("plain", ""),
    ];
    ws.write_build_file("p", &build.concat());
    assert_eq!(artifact_string(&*ws.run("//p:silent").await?), "at none\n");
    let plain = artifact_string(&*ws.run("//p:plain").await?);
    assert!(plain.contains(mark(CA_1)), "{plain}");
    Ok(())
}

/// The store of a machine whose settings cannot be read.
struct Broken;

impl OsStore for Broken {
    fn read(&self) -> anyhow::Result<OsCas> {
        anyhow::bail!("the store is broken")
    }
}

#[tokio::test]
async fn a_target_runs_without_the_bundle_if_the_store_fails() -> anyhow::Result<()> {
    let machine = MachineConfig {
        store: Arc::new(Broken),
        ..machine(&[])?
    };
    let ws = builder(machine)?.build()?;
    ws.write_build_file("p", &target("a", ""));
    assert_eq!(artifact_string(&*ws.run("//p:a").await?), "at none\n");
    Ok(())
}

/// heph asks a runner once for its network, however many targets the runner has.
/// If the runner fails to answer, heph asks at most once more, and the targets run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runner_is_asked_once_for_all_its_targets() -> anyhow::Result<()> {
    for fails in [false, true] {
        let times = Arc::new(AtomicU32::new(0));
        let asked = Asked {
            times: Arc::clone(&times),
            fails,
        };
        let ws = builder(machine(&[CA_1])?)?
            .with_exec_runner(Arc::new(asked))
            .build()?;
        let names: Vec<String> = (0..40).map(|i| format!("t{i}")).collect();
        let targets = names.iter().map(|n| target(n, r#"runner = "//r:runner""#));
        ws.write_build_file("p", &targets.collect::<String>());
        ws.write_build_file("r", &runner_target("asked"));
        let addrs: Vec<String> = names.iter().map(|n| format!("//p:{n}")).collect();
        let all = futures::future::try_join_all(addrs.iter().map(|a| ws.run(a))).await?;
        for got in all {
            let got = artifact_string(&got);
            assert_eq!(got.contains(mark(CA_1)), !fails, "{got}");
            assert_eq!(got == "at none\n", fails, "{got}");
        }
        let times = times.load(Ordering::SeqCst);
        assert!(times == 1 || (fails && times == 2), "asked {times} times");
    }
    Ok(())
}
