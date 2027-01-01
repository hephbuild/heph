//! What a driver finds in `RunRequest::ca_bundle`. The tests of `added_cas` see
//! only what the `bash` driver does with it.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::added_cas::{CA_1, builder, mark, wrap};
use super::added_cas_client::{Silent, machine, runner_target};
use hcore::hasync::Cancellable;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::execrunner_host::NetworkOutcome;
use heph::pluginexec;
use hexecrunner::machine::settings::Nothing;
use hmodel::htaddr::parse_addr;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use htestkit::Workspace;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tls_testkit::Interceptor;

/// The text of the bundle in each run's request, by target name.
type Seen = Arc<Mutex<BTreeMap<String, Option<String>>>>;

/// The `bash` driver under the name `reads`, which also records the bundle.
struct Reads {
    bash: pluginexec::Driver,
    seen: Seen,
    /// False for a driver that the bundle cannot reach.
    gets_ca_bundle: bool,
}

#[async_trait::async_trait]
impl ManagedDriver for Reads {
    fn gets_ca_bundle(&self) -> bool {
        self.gets_ca_bundle
    }
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "reads".to_string(),
        })
    }
    fn schema(&self) -> DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: ParseRequest,
        stop: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        ManagedDriver::parse(&self.bash, req, stop).await
    }
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        stop: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, stop).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        stop: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let bundle = req.request.ca_bundle.as_deref();
        let text = bundle.map(std::fs::read_to_string).transpose()?;
        let name = req.request.target.addr.name.to_string();
        self.seen.lock().expect("seen").insert(name, text);
        ManagedDriver::run(&self.bash, req, stop).await
    }
}

/// A workspace on a machine with the added CAs `cas`.
fn workspace(cas: &[&str], seen: &Seen) -> anyhow::Result<Workspace> {
    workspace_with(cas, seen, true)
}

fn workspace_with(cas: &[&str], seen: &Seen, gets_ca_bundle: bool) -> anyhow::Result<Workspace> {
    let reads = Reads {
        bash: pluginexec::Driver::new_bash().with_host_path(),
        seen: Arc::clone(seen),
        gets_ca_bundle,
    };
    builder(machine(cas)?)?
        .with_managed_driver(Box::new(reads))
        .with_exec_runner(Arc::new(Silent))
        .build()
}

fn target(name: &str, extra: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"reads\", out = \"{name}.txt\", run = \"echo > $OUT\", {extra})\n"
    )
}

#[tokio::test]
async fn a_run_request_has_the_bundle_of_its_target() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("runner.pem");
    let interceptor = Interceptor::start()?;
    let runners_ca = interceptor.ca_pem();
    std::fs::write(&file, runners_ca)?;
    let seen = Seen::default();
    let ws = workspace(&[CA_1], &seen)?;
    let env = format!(r#"{{"SSL_CERT_FILE": "{}"}}"#, file.display());
    ws.write_build_file(
        "p",
        &[
            wrap("wrapper", &env),
            runner_target("silent"),
            target("local", ""),
            target("wrapped", r#"runner = "//p:wrapper""#),
            target("unknown", r#"runner = "//p:runner""#),
        ]
        .concat(),
    );
    for addr in ["//p:local", "//p:wrapped", "//p:unknown"] {
        ws.run(addr).await?;
    }

    let seen = seen.lock().expect("seen");
    let has = |name: &str| {
        let text = seen.get(name).expect("the target ran").as_deref();
        text.map(|text| (text.contains(mark(CA_1)), text.contains(mark(runners_ca))))
    };
    assert_eq!(has("local"), Some((true, false)));
    assert_eq!(has("wrapped"), Some((true, true)), "the runner's own CA");
    assert_eq!(has("unknown"), None);
    Ok(())
}

/// Without this, the report says that an old plugin's target gets the bundle, and hides
/// the reason of a certificate error.
#[tokio::test]
async fn the_report_says_that_a_driver_cannot_receive_the_bundle() -> anyhow::Result<()> {
    let seen = Seen::default();
    let build = [
        // Its output makes it a runner, and its driver cannot receive the bundle.
        r#"target(name = "wrapper", driver = "reads", out = "runner.json", run = '''echo '{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {}}' > $OUT''')"#,
        "\n",
        &runner_target("silent"),
        r#"
target(name = "plain", driver = "reads", run = "exit 3")
target(name = "wrapped", driver = "reads", run = "exit 3", runner = "//p:wrapper")
target(name = "unknown", driver = "reads", run = "exit 3", runner = "//p:runner")
target(name = "bash", driver = "bash", run = "exit 3")
"#,
    ]
    .concat();
    let ws = workspace_with(&[CA_1], &seen, false)?;
    ws.write_build_file("p", &build);
    for (addr, state) in [
        ("//p:plain", "plugin_cannot_receive"),
        ("//p:wrapped", "plugin_cannot_receive"),
        ("//p:unknown", "runner_unanswered"),
        ("//p:bash", "given"),
    ] {
        let rs = ws.engine.new_state();
        let target = parse_addr(addr)?;
        let report = ws.engine.network_report(Some((&rs, &target))).await?;
        let same = match report.outcome {
            NetworkOutcome::PluginCannotReceive => state == "plugin_cannot_receive",
            NetworkOutcome::RunnerUnanswered(None) => state == "runner_unanswered",
            NetworkOutcome::Bundle(_) => state == "given",
            _ => false,
        };
        assert!(same, "{addr}: {:?}", report.outcome);
    }
    assert!(ws.run("//p:plain").await.is_err(), "the target exits 3");
    assert_eq!(seen.lock().expect("seen").get("plain"), Some(&None));

    // The report on a runner is about the targets in it, whose drivers can differ.
    let rs = ws.engine.new_state();
    let runner = parse_addr("//p:wrapper")?;
    let report = ws.engine.network_report(Some((&rs, &runner))).await?;
    assert!(
        matches!(report.outcome, NetworkOutcome::Bundle(_)),
        "{:?}",
        report.outcome
    );

    // On a machine with nothing to add, the plugin makes no difference.
    let ws = workspace_with(&[], &seen, false)?;
    ws.write_build_file("p", &build);
    let rs = ws.engine.new_state();
    let plain = parse_addr("//p:plain")?;
    let report = ws.engine.network_report(Some((&rs, &plain))).await?;
    assert!(
        matches!(report.outcome, NetworkOutcome::Nothing(Nothing::ToAdd)),
        "{:?}",
        report.outcome
    );
    Ok(())
}

#[tokio::test]
async fn a_run_request_has_no_bundle_on_a_machine_without_added_cas() -> anyhow::Result<()> {
    let seen = Seen::default();
    let ws = workspace(&[], &seen)?;
    ws.write_build_file("p", &target("local", ""));
    ws.run("//p:local").await?;
    let seen = seen.lock().expect("seen");
    assert_eq!(seen.get("local"), Some(&None));
    Ok(())
}
