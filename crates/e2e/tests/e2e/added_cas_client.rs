//! The CAs added to this machine, tested with a client that verifies a server
//! behind an interceptor (`tls-testkit`). The tests of entrypoints are here too: an
//! entrypoint has the caller's environment. See also `added_cas`.

#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::added_cas::{Beside, CA_1, CA_2, builder, builder_with, failure_of, mark, target, wrap};
use hcore::hasync::Cancellable;
use hcore::process::Exit;
use heph::engine::driver::{NetworkCheck, Timeout};
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::execrunner_host::NetworkOutcome;
use heph::engine::network_check::{ConnectedFrom, NetworkAsk, NetworkChecked};
use heph::engine::request_state::RequestState;
use heph::engine::{Engine, InvokeOutcome, InvokeRequest};
use heph::pluginexec;
use hexecrunner::RunnerRef;
use hexecrunner::machine::certs::parse;
use hexecrunner::machine::settings::{CaSource, MachineConfig, Mode, Nothing};
use hexecrunner::machine::store::{OsCas, OsStore};
use hexecrunner::machine::variables::CaVars;
use hexecrunner::registry::{ExecRunner, Network, RunnerCtx};
use hmodel::htaddr::parse_addr;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    NetworkCheckRequest, ParseRequest, ParseResponse,
};
use hplugin_abi::limits::NETWORK_CHECK_STDOUT_MAX_BYTES;
use hplugin_sdk::network::run_helper;
use hproc::proc_exec::{Spec, StdioSpec};
use htestkit::{Workspace, artifact_string};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tls_testkit::Interceptor;

/// What `tls_testkit::client` prints when it connects to an interceptor.
const TRUSTED: &str = "trusted: intercepted\n";
const UNTRUSTED: &str = "untrusted: UnknownIssuer\n";

/// A variable that heph does not know.
const UNKNOWN: &str = "SOME_TOOL_CERT_FILE";

/// The limit of a check that must not reach it.
const LIMIT: Duration = Duration::from_secs(60);

/// The store of a machine where an admin added some CAs.
struct Admin(OsCas);

impl OsStore for Admin {
    fn read(&self) -> anyhow::Result<OsCas> {
        Ok(self.0.clone())
    }
}

/// The config of a heph on a machine with the added CAs `added` and one public CA,
/// [`CA_2`]. The environment of this heph is empty.
pub(super) fn machine(added: &[&str]) -> anyhow::Result<MachineConfig> {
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
    let vars = CaVars::new(["ADDED_CERT_FILE".to_string()]);
    let mut on = machine(&[CA_1])?;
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
    let on = builder_with(on, vars)?.build_beside(&ws)?;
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
    let expected: BTreeSet<&str> = ["SSL_CERT_FILE", "ADDED_CERT_FILE"].into();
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
pub(super) struct Asked {
    pub(super) times: Arc<AtomicU32>,
    pub(super) fails: bool,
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
        Ok(Network::this_machine(Vec::new()))
    }
}

/// The target `runner`, whose `runner.json` names the exec runner `runs_in`.
pub(super) fn runner_target(runs_in: &str) -> String {
    runner_with(runs_in, "{}")
}

/// Like [`runner_target`], with this `config` as JSON.
fn runner_with(runs_in: &str, config: &str) -> String {
    format!(
        "target(name = \"runner\", driver = \"bash\", out = \"runner.json\", run = '''echo '{{\"version\": 1, \"fingerprint\": \"fp\", \"runner\": \"{runs_in}\", \"config\": {config}}}' > $OUT''')\n"
    )
}

/// A `bash` target whose command fails, so what runs it fails too.
fn failing(name: &str, extra: &str) -> String {
    format!("target(name = \"{name}\", driver = \"bash\", run = \"exit 1\", {extra})\n")
}

/// A runner that does not say on which machine its commands run, like any runner
/// that keeps the default `network`.
pub(super) struct Silent;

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

/// A runner on this machine that answers with the certificate [`CA_2`].
struct HasCa;

#[async_trait::async_trait]
impl ExecRunner for HasCa {
    fn name(&self) -> &str {
        "has_ca"
    }

    async fn prepare(
        &self,
        _ctx: &RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }

    async fn network(&self, _ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        Ok(Network::this_machine(CA_2.into()))
    }
}

/// `heph inspect network` lists a certificate that the bundle has because of the
/// runner's answer, which names no file.
#[tokio::test]
async fn the_report_lists_the_cas_that_a_runner_answers_with() -> anyhow::Result<()> {
    let interceptor = Interceptor::start()?;
    // CA_2 is public in `machine`, so this machine has other public CAs.
    let mut machine = machine(&[CA_1])?;
    machine.store = Arc::new(Admin(OsCas {
        added: parse(CA_1.as_bytes())?.into_iter().collect(),
        public: parse(interceptor.ca_pem().as_bytes())?
            .into_iter()
            .collect(),
        ..OsCas::default()
    }));
    let ws = builder(machine)?
        .with_exec_runner(Arc::new(HasCa))
        .build()?;
    ws.write_build_file("p", &runner_target("has_ca"));
    let rs = ws.engine.new_state();
    let runner = parse_addr("//p:runner")?;
    let report = ws.engine.network_report(Some((&rs, &runner))).await?;
    let added = report.found.expect("found").added;
    let ca = added.iter().find(|ca| ca.from == [CaSource::Runner]);
    assert_eq!(
        Some(&ca.expect("the runner's CA").cert),
        parse(CA_2.as_bytes())?.first()
    );
    assert_eq!(added.len(), 2);
    Ok(())
}

/// What the engine reports for `heph inspect network`, with and without a target.
#[tokio::test]
async fn the_report_says_what_a_target_gets_and_builds_only_its_runner() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let own = dir.path().join("runner.pem");
    std::fs::write(&own, CA_2)?;
    let build = [
        wrap(
            "own",
            &format!(r#"{{"SSL_CERT_FILE": "{}"}}"#, own.display()),
        ),
        runner_target("silent"),
        "target(name = \"wrapped\", driver = \"bash\", run = \"exit 1\", runner = \"//p:own\")\n"
            .to_string(),
        target("unanswered", r#"runner = "//p:runner""#),
    ]
    .concat();
    let interceptor = Interceptor::start()?;
    let workspace = |machine| -> anyhow::Result<_> {
        let ws = builder(machine)?
            .with_exec_runner(Arc::new(Silent))
            .build()?;
        ws.write_build_file("p", &build);
        Ok(ws)
    };
    let wrapped = parse_addr("//p:wrapped")?;
    // CA_2 is public in `machine`, so this machine has other public CAs.
    let mut on = machine(&[CA_1])?;
    on.store = Arc::new(Admin(OsCas {
        added: parse(CA_1.as_bytes())?.into_iter().collect(),
        public: parse(interceptor.ca_pem().as_bytes())?
            .into_iter()
            .collect(),
        ..OsCas::default()
    }));

    let ws = workspace(on.clone())?;
    let report = ws.engine.network_report(None).await?;
    assert_eq!(report.found.expect("found").added.len(), 1);
    assert!(matches!(report.outcome, NetworkOutcome::Bundle(_)));

    let rs = ws.engine.new_state();
    let report = ws.engine.network_report(Some((&rs, &wrapped))).await?;
    assert_eq!(report.runner, Some(parse_addr("//p:own")?));
    let added = report.found.expect("found").added;
    let of_runner = CaSource::RunnerFile {
        variable: "SSL_CERT_FILE".to_string(),
        path: own,
    };
    assert_eq!(added.len(), 2);
    assert!(added.iter().any(|ca| ca.from == [of_runner.clone()]));
    let NetworkOutcome::Bundle(bundle) = report.outcome else {
        panic!("{:?}", report.outcome);
    };
    let bundle = std::fs::read_to_string(&bundle)?;
    assert!(bundle.contains(mark(CA_1)) && bundle.contains(mark(CA_2)));

    let rs = ws.engine.new_state();
    let addr = parse_addr("//p:unanswered")?;
    let report = ws.engine.network_report(Some((&rs, &addr))).await?;
    let NetworkOutcome::RunnerUnanswered(why) = report.outcome else {
        panic!("{:?}", report.outcome);
    };
    assert_eq!(
        &*why,
        "the exec runner `silent` does not say on which machine its commands run"
    );

    let off = MachineConfig {
        mode: Mode::Off,
        ..on
    };
    for (machine, why) in [(off, Nothing::Off), (machine(&[])?, Nothing::ToAdd)] {
        let ws = workspace(machine)?;
        let rs = ws.engine.new_state();
        let report = ws.engine.network_report(Some((&rs, &wrapped))).await?;
        assert_eq!(report.found.is_some(), why == Nothing::ToAdd);
        assert!(matches!(report.outcome, NetworkOutcome::Nothing(got) if got == why));
    }
    Ok(())
}

/// Starts a check of `addr` with the shell script `script` in place of heph's
/// helper, for a caller in `cwd`.
async fn check_with(
    ws: &Workspace,
    rs: &Arc<RequestState>,
    addr: &str,
    script: &str,
    cwd: &Path,
    limit: Duration,
) -> anyhow::Result<NetworkChecked> {
    let helper = ["/bin/sh", "-c", script].map(str::to_string);
    let ask = NetworkAsk {
        host: "example.com",
        helper: &helper,
        cwd,
        limit: Timeout::new(limit)?,
    };
    ws.engine.check_network(rs, &parse_addr(addr)?, ask).await
}

async fn check(ws: &Workspace, addr: &str, script: &str) -> anyhow::Result<NetworkChecked> {
    let rs = ws.engine.new_state();
    check_with(ws, &rs, addr, script, ws.dir.path(), LIMIT).await
}

/// What the helper wrote, and the variables that it did not have.
fn ran(checked: NetworkChecked) -> (String, Vec<String>) {
    match checked.came {
        NetworkCheck::Ran { stdout, unset_env } => (stdout, unset_env),
        other => panic!("the helper did not run: {other:?}"),
    }
}

/// The variables in the output of `env`, with `<sandbox>` in place of the folder of
/// the run. No two runs have the same folder.
fn variables(printed: &str) -> BTreeMap<String, String> {
    let vars = printed.lines().filter_map(|l| l.split_once('='));
    let vars: BTreeMap<_, _> = vars.collect();
    // The command runs in `<sandbox>/ws/<package>`.
    let folder = Path::new(vars.get("PWD").expect("a folder"));
    let sandbox = folder.ancestors().nth(2);
    let sandbox = sandbox.and_then(Path::to_str).expect("a sandbox");
    // On macOS, `$PWD` has the target of the link `/var`, and heph's own paths do not.
    let sandbox = sandbox.strip_prefix("/private").unwrap_or(sandbox);
    vars.iter()
        .map(|(k, v)| (k.to_string(), v.replace(sandbox, "<sandbox>")))
        .collect()
}

/// A check in another environment than the target's says nothing about the target.
#[tokio::test]
async fn a_check_has_the_environment_of_a_real_run() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let target = |name: &str, extra: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"{name}.txt\", run = \"/usr/bin/env > $OUT\", \
             env = {{\"PLAIN\": \"plain\", \"HTTPS_PROXY\": \"http://proxy.test:3128\"}}, \
             runtime_env = {{\"RUNTIME\": \"runtime\"}}, pass_env = [\"HOME\"], \
             runtime_pass_env = [\"USER\"], {extra})\n"
        )
    };
    let build = [
        wrap("wrap", r#"{"FROM_RUNNER": "yes"}"#),
        target("alone", ""),
        target("wrapped", r#"runner = ":wrap""#),
    ];
    ws.write_build_file("p", &build.concat());
    let NetworkOutcome::Bundle(bundle) = ws.engine.network_report(None).await?.outcome else {
        panic!("no bundle");
    };

    for (name, from_runner) in [("alone", None), ("wrapped", Some("yes"))] {
        let addr = format!("//p:{name}");
        let real = variables(&artifact_string(&*ws.run(&addr).await?));
        // The target's command also starts in `bash`, which sets variables.
        let helper = "exec /bin/bash -c '/usr/bin/env; :'";
        let (printed, unset) = ran(check(&ws, &addr, helper).await?);
        assert_eq!(variables(&printed), real, "{name}");
        assert!(unset.is_empty(), "{name}: {unset:?}");

        let get = |name: &str| real.get(name).map(String::as_str);
        assert_eq!(get("FROM_RUNNER"), from_runner);
        assert_eq!(get("PLAIN"), Some("plain"));
        assert_eq!(get("RUNTIME"), Some("runtime"));
        assert_eq!(get("HTTPS_PROXY"), Some("http://proxy.test:3128"));
        assert_eq!(get("SSL_CERT_FILE"), bundle.to_str(), "{name}");
    }
    Ok(())
}

/// heph does not replace a file that the target itself names, so a check with the
/// bundle tests the wrong CAs.
#[tokio::test]
async fn a_check_gets_the_ca_file_that_the_target_names() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let own = r#"env = {"SSL_CERT_FILE": "/the/targets/own.pem"}"#;
    let build = [
        wrap("wrap", "{}"),
        failing("alone", own),
        failing("wrapped", &format!("runner = \":wrap\", {own}")),
    ];
    ws.write_build_file("p", &build.concat());
    for addr in ["//p:alone", "//p:wrapped"] {
        let (file, _) = ran(check(&ws, addr, "echo \"$SSL_CERT_FILE\"").await?);
        assert_eq!(file, "/the/targets/own.pem", "{addr}");
    }
    Ok(())
}

#[tokio::test]
async fn a_check_leaves_out_the_variables_that_need_a_build() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let reads = r#"env = {"PLAIN": "plain", "READ": "${read://p:dep}"},
        runtime_env = {"RUNTIME_READ": "before ${read://p:dep}"}"#;
    let build = [failing("dep", "out = \"dep.txt\""), failing("t", reads)];
    ws.write_build_file("p", &build.concat());
    let script = r#"echo "$PLAIN|${READ-unset}|${RUNTIME_READ-unset}""#;
    let (printed, unset) = ran(check(&ws, "//p:t", script).await?);
    assert_eq!(printed, "plain|unset|unset");
    assert_eq!(unset, ["READ", "RUNTIME_READ"]);
    Ok(())
}

/// The driver of a `group` starts no command.
#[tokio::test]
async fn a_check_of_a_driver_without_commands_is_left_to_heph() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    ws.write_build_file("p", "target(name = \"g\", driver = \"group\")\n");
    let started = ws.dir.path().join("started");
    let script = format!("echo > '{}'", started.display());
    let expected = NetworkChecked {
        from: ConnectedFrom::Heph,
        came: NetworkCheck::FromHeph,
    };
    assert_eq!(check(&ws, "//p:g", &script).await?, expected);
    assert!(!started.exists(), "the helper started");
    Ok(())
}

/// The driver of a loaded plugin. It parses as bash, and each run starts `script` with
/// the CAs of the run. The check of the target `large` answers with more than heph
/// accepts.
struct InPlugin {
    bash: pluginexec::Driver,
    script: String,
}

impl InPlugin {
    fn env(ca_bundle: Option<PathBuf>) -> Vec<(OsString, OsString)> {
        let ca = ca_bundle.map(|file| ("SSL_CERT_FILE".into(), file.into()));
        let path = ("PATH".into(), "/usr/bin:/bin".into());
        std::iter::once(path).chain(ca).collect()
    }
}

#[async_trait::async_trait]
impl ManagedDriver for InPlugin {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "in_plugin".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        ManagedDriver::schema(&self.bash)
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let mut parsed = ManagedDriver::parse(&self.bash, req, ctoken).await?;
        // The def of bash does not cross the plugin protocol.
        parsed.target_def.raw_def = Arc::new(());
        Ok(parsed)
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let spec = Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), self.script.clone().into()],
            env: Self::env(req.request.ca_bundle),
            cwd: req.sandbox_pkg_dir.clone(),
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Piped,
            stderr: StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };
        let ran = hexecrunner::output(RunnerRef::local(), spec, ctoken).await?;
        anyhow::ensure!(ran.status.success(), "{ran:?}");
        std::fs::write(req.sandbox_pkg_dir.join("out.txt"), ran.stdout)?;
        Ok(ManagedRunResponse::default())
    }

    async fn check_network(
        &self,
        req: NetworkCheckRequest<'_>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        if req.target.addr.name == "large" {
            let large = "x".repeat(NETWORK_CHECK_STDOUT_MAX_BYTES + 1);
            return Ok(NetworkCheck::ran(large, BTreeSet::new()));
        }
        let env = Self::env(req.ca_bundle);
        let runner = RunnerRef::local();
        let unset = BTreeSet::new();
        Ok(run_helper(runner, req.helper, req.sandbox_dir, env, unset, ctoken).await)
    }
}

/// A plugin gets the CA file of a check and of a run in two different messages. If one
/// of them has no file, the check says nothing about the run.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_and_a_run_in_a_loaded_plugin_trust_the_same_cas() -> anyhow::Result<()> {
    let interceptor = Interceptor::start()?;
    let script = connect(&interceptor) + r#"; echo "${SSL_CERT_FILE-none}""#;
    for (added, verdict) in [(&[interceptor.ca_pem()][..], TRUSTED), (&[][..], UNTRUSTED)] {
        let driver = InPlugin {
            bash: pluginexec::Driver::new_bash().with_host_path(),
            script: script.clone(),
        };
        let ws = builder(machine(added)?)?
            .with_plugin("in_plugin", move |init| {
                plugin_testkit::parts("in_plugin", &init.root, &init.home, move |_| {
                    Ok(plugin_testkit::Plugin::new().driver(Arc::new(driver)))
                })
            })
            .build()?;
        let target = |name: &str| {
            format!(
                "target(name = \"{name}\", driver = \"in_plugin\", out = \"out.txt\", run = \"exit 1\")\n"
            )
        };
        ws.write_build_file("p", &(target("t") + &target("large")));
        let file = match ws.engine.network_report(None).await?.outcome {
            NetworkOutcome::Bundle(bundle) => bundle.display().to_string(),
            _ => "none".to_string(),
        };
        assert_eq!(file == "none", added.is_empty(), "{file}");

        let checked = check(&ws, "//p:t", &script).await?;
        assert_eq!(checked.from, ConnectedFrom::ThisMachine);
        let (printed, _) = ran(checked);
        assert_eq!(printed, format!("{verdict}{file}"));
        let run = artifact_string(&*ws.run("//p:t").await?);
        assert_eq!(run.trim_end(), printed, "the run has other CAs");

        let NetworkCheck::Refused { reason, .. } = check(&ws, "//p:large", "exit 1").await?.came
        else {
            panic!("heph accepted an answer that is too large");
        };
        let limit = format!("at most {NETWORK_CHECK_STDOUT_MAX_BYTES} are allowed");
        assert!(reason.contains(&limit), "{reason}");
    }
    Ok(())
}

/// The helper connects from the runner. It accepts the CAs of this machine and those
/// of the runner, for a target in the runner and for the runner itself.
#[tokio::test]
async fn a_check_starts_through_the_runner_with_the_added_cas() -> anyhow::Result<()> {
    let interceptor = Interceptor::start()?;
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let own = ws.dir.path().join("runner.pem");
    std::fs::write(&own, interceptor.ca_pem())?;
    // Only a command that the prefix starts has `THROUGH`.
    let config = format!(
        r#"{{"prefix": ["/usr/bin/env", "THROUGH=prefix"], "env": {{"SSL_CERT_FILE": "{}"}}}}"#,
        own.display()
    );
    let build = runner_with("wrap", &config) + &failing("t", r#"runner = ":runner""#);
    ws.write_build_file("p", &build);
    let script = format!(
        r#"echo "$THROUGH"; {}; cat "$SSL_CERT_FILE""#,
        connect(&interceptor)
    );
    for addr in ["//p:t", "//p:runner"] {
        let checked = check(&ws, addr, &script).await?;
        let runner = ConnectedFrom::Runner(parse_addr("//p:runner")?);
        assert_eq!(checked.from, runner, "{addr}");
        let (printed, unset) = ran(checked);
        let accepted = format!("prefix\n{TRUSTED}");
        assert!(printed.starts_with(&accepted), "{addr}: {printed}");
        assert!(printed.contains(mark(CA_1)), "{addr}: {printed}");
        assert!(unset.is_empty(), "{addr}: {unset:?}");
    }
    Ok(())
}

/// What the runner wrote is often the only explanation.
#[tokio::test]
async fn a_check_says_what_a_runner_wrote_that_cannot_start_the_helper() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let config = r#"{"prefix": ["/bin/sh", "-c", "echo no such machine >&2; exit 5"]}"#;
    let build = runner_with("wrap", config) + &failing("t", r#"runner = ":runner""#);
    ws.write_build_file("p", &build);
    for addr in ["//p:t", "//p:runner"] {
        let NetworkChecked { from, came } = check(&ws, addr, "true").await?;
        assert_eq!(from, ConnectedFrom::Runner(parse_addr("//p:runner")?));
        let NetworkCheck::Refused { reason, said } = came else {
            panic!("{addr}: {came:?}");
        };
        assert_eq!(said, "no such machine", "{addr}");
        let why = "the check did not run where the target runs: ";
        assert!(reason.starts_with(why), "{addr}: {reason}");
        assert!(!reason.contains(&said), "{addr}: {reason}");
    }
    Ok(())
}

/// Such a runner can be another machine, where the helper does not exist.
#[tokio::test]
async fn a_check_does_not_start_in_a_runner_that_does_not_say_its_network() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?
        .with_exec_runner(Arc::new(Silent))
        .build()?;
    let build = runner_target("silent") + &failing("t", r#"runner = ":runner""#);
    ws.write_build_file("p", &build);
    let started = ws.dir.path().join("started");
    let script = format!("echo > '{}'", started.display());
    let expected = NetworkChecked {
        from: ConnectedFrom::Runner(parse_addr("//p:runner")?),
        came: NetworkCheck::refused(
            "the exec runner `silent` does not say on which machine its commands run",
        ),
    };
    for addr in ["//p:t", "//p:runner"] {
        assert_eq!(check(&ws, addr, &script).await?, expected, "{addr}");
        assert!(!started.exists(), "{addr}: the helper started");
    }
    Ok(())
}

/// Each target leaves a file behind when it runs, and only the runner may run.
#[tokio::test]
async fn a_check_builds_only_the_runner_and_keeps_no_folder() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let marks = tempfile::tempdir()?;
    let marks = marks.path();
    let target = |name: &str, writes: &str, extra: &str| {
        let mark = marks.join(name);
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"{name}.json\", \
             run = '''echo > '{}'; echo '{writes}' > $OUT; chmod +x $OUT''', {extra})\n",
            mark.display()
        )
    };
    let build = [
        target(
            "runner",
            r#"{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {"env": {"PATH": "/usr/bin:/bin"}}}"#,
            "",
        ),
        target("dep", "read", ""),
        target("tool", "", ""),
        target(
            "t",
            "",
            r#"runner = ":runner", deps = [":dep"], tools = [":tool"], env = {"READ": "${read://p:dep}"}"#,
        ),
    ];
    ws.write_build_file("p", &build.concat());
    let left = || -> anyhow::Result<BTreeSet<String>> {
        let names = std::fs::read_dir(marks)?;
        let names = names.map(|e| Ok(e?.file_name().to_string_lossy().into_owned()));
        names.collect()
    };

    let (folder, _) = ran(check(&ws, "//p:t", "pwd").await?);
    assert_eq!(left()?, ["runner".to_string()].into());
    // A runner sees heph's home and not always the system's temporary folder.
    let home = ws.engine.home.canonicalize()?;
    assert!(Path::new(&folder).starts_with(home), "{folder}");
    assert!(!Path::new(&folder).exists(), "{folder} stays");

    // A real run leaves the files, so their absence above means something.
    ws.run("//p:t").await?;
    let all = ["dep", "runner", "t", "tool"].map(str::to_string);
    assert_eq!(left()?, all.into());
    Ok(())
}

/// The target gets its CA file or its proxy from a credential. A check does not sign
/// in, so it must say that it does not have the variable.
#[tokio::test]
async fn a_check_names_the_variables_of_a_credential_and_does_not_sign_in() -> anyhow::Result<()> {
    for name in ["SSL_CERT_FILE", "HTTPS_PROXY"] {
        let ws = builder(machine(&[CA_1])?)?.build()?;
        let signed_in = ws.dir.path().join("signed-in");
        let build = r#"
target(name = "c", driver = "auth.credential", ttl = "10m",
       sources = [heph.auth.exec(["sh", "-c", "echo > 'SIGNED_IN'; printf '{\"value\":\"secret\"}'"],
                                 fields = {"value": "value"})],
       present = {"env": {"NAME": "${value}"}})
target(name = "t", driver = "bash", credentials = [":c"], run = '[ "$NAME" = secret ]')
"#;
        let build = build.replace("SIGNED_IN", &signed_in.display().to_string());
        ws.write_build_file("p", &build.replace("NAME", name));

        let script = format!("echo \"${name}\"");
        let (printed, unset) = ran(check(&ws, "//p:t", &script).await?);
        assert_eq!(unset, [name]);
        assert!(!printed.contains("secret"), "{name}: {printed}");
        assert!(!signed_in.exists(), "{name}: the check signed in");

        // The target does sign in, so the file shows whether anything did.
        ws.run("//p:t").await?;
        assert!(signed_in.exists(), "{name}");
    }
    Ok(())
}

/// The helper exits 0. If the target got a cache entry from it, the target would
/// not fail again.
#[tokio::test]
async fn a_check_leaves_the_failure_of_the_target_and_caches_nothing() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    ws.write_build_file(
        "p",
        "target(name = \"t\", driver = \"bash\", run = \"exit 3\")\n",
    );
    let addr = parse_addr("//p:t")?;
    let before = failure_of(&ws.engine, "//p:t").await?;
    ran(check(&ws, "//p:t", "true").await?);
    ws.engine.failure_slots().writes_drained().await;
    let view = heph::commands::inspect::failure::inspect_view(&ws.engine, &addr)?;
    let after = serde_json::to_value(view.expect("a recorded failure"))?;
    assert_eq!(after, before);
    failure_of(&ws.engine, "//p:t").await?;
    Ok(())
}

/// The target `alone`, and `wrapped` in `runner`, whose prefix runs the shell script
/// `script` in place of its command.
fn with_a_runner_that_runs(script: &str) -> String {
    let config = format!(r#"{{"prefix": ["/bin/sh", "-c", "{script}"]}}"#);
    [
        runner_with("wrap", &config),
        failing("alone", ""),
        failing("wrapped", r#"runner = ":runner""#),
    ]
    .concat()
}

/// Without a limit, `heph inspect network --check` waits forever for a helper that
/// hangs, and for a runner that never starts the helper.
#[tokio::test]
async fn the_limit_ends_a_check_that_hangs() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let hangs = "echo waiting >&2; exec sleep 600";
    ws.write_build_file("p", &with_a_runner_that_runs(hangs));
    for addr in ["//p:alone", "//p:wrapped", "//p:runner"] {
        let began = Instant::now();
        let rs = ws.engine.new_state();
        let limit = Duration::from_secs(2);
        let checked = check_with(&ws, &rs, addr, hangs, ws.dir.path(), limit).await?;
        let expected = NetworkCheck::Refused {
            reason: "the check did not end within 2s where the target runs".to_string(),
            said: "waiting".to_string(),
        };
        assert_eq!(checked.came, expected, "{addr}");
        assert!(began.elapsed() < LIMIT, "{addr}");
    }
    Ok(())
}

/// A check that a person stopped has no answer about the network.
#[tokio::test]
async fn a_cancel_ends_a_check_that_hangs() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let started = ws.dir.path().join("started");
    let hangs = format!("echo > {}; exec sleep 600", started.display());
    ws.write_build_file("p", &with_a_runner_that_runs(&hangs));
    for addr in ["//p:alone", "//p:wrapped", "//p:runner"] {
        let began = Instant::now();
        let rs = ws.engine.new_state();
        let cancel = async {
            while !started.exists() && began.elapsed() < LIMIT {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            rs.ctoken().cancel();
        };
        let check = check_with(&ws, &rs, addr, &hangs, ws.dir.path(), LIMIT);
        let (checked, ()) = tokio::join!(check, cancel);
        let why = checked.expect_err("a cancelled check has no answer");
        assert!(hplugin::error::is_cancelled(&why), "{addr}: {why:#}");
        assert!(began.elapsed() < LIMIT, "{addr}");
        std::fs::remove_file(&started)?;
    }
    Ok(())
}

/// An entrypoint runs on the environment of its caller, and in the folder that it
/// declares.
#[tokio::test]
async fn a_check_of_an_entrypoint_runs_as_its_caller_does() -> anyhow::Result<()> {
    let mut machine = machine(&[CA_1])?;
    machine
        .env
        .insert("CALLER".into(), "from the caller".into());
    let ws = builder(machine)?.build()?;
    let entrypoint = |name: &str, extra: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", entrypoint = True, run = \"exit 1\", {extra})\n"
        )
    };
    let build = entrypoint("caller", "")
        + &entrypoint("root", r#"workdir = "tree_root""#)
        + &entrypoint("package", r#"workdir = "tree_package""#);
    ws.write_build_file("p", &build);
    let root = ws.dir.path().canonicalize()?;
    let elsewhere = tempfile::tempdir()?;
    let cwd = elsewhere.path().canonicalize()?;
    let script = r#"pwd -P; echo "$CALLER|$(cd "$HEPH_ROOT" && pwd -P)""#;
    for (name, runs_in) in [
        ("caller", &cwd),
        ("root", &root),
        ("package", &root.join("p")),
    ] {
        let rs = ws.engine.new_state();
        let addr = format!("//p:{name}");
        let checked = check_with(&ws, &rs, &addr, script, &cwd, LIMIT).await?;
        let expected = NetworkChecked {
            from: ConnectedFrom::ThisMachine,
            came: NetworkCheck::Ran {
                stdout: format!("{}\nfrom the caller|{}", runs_in.display(), root.display()),
                unset_env: Vec::new(),
            },
        };
        assert_eq!(checked, expected, "{name}");
    }
    Ok(())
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
pub(super) struct Broken;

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
