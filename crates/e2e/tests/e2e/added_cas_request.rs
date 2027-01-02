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
use heph::pluginexec;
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
}

#[async_trait::async_trait]
impl ManagedDriver for Reads {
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
    let reads = Reads {
        bash: pluginexec::Driver::new_bash().with_host_path(),
        seen: Arc::clone(seen),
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
