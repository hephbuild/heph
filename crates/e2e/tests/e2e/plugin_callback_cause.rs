//! A provider asks heph for a target and returns the error that the target ended
//! with. heph then blames the target that was stopped or that failed, and not
//! the one that needed the answer. This is the same over the plugin interface as
//! with the plugin linked in.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{buildfile_provider, drain};
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use heph::engine::event::BuildEventKind;
use heph::engine::{OutputMatcher, PluginInit, PluginParts, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::pluginexec;
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    TargetSpec,
};
use htestkit::WorkspaceBuilder;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Seam = fn(&PluginInit, PluginParts) -> anyhow::Result<PluginParts>;

const SEAMS: [(&str, Seam); 2] = [
    ("linked", |_, parts| Ok(parts)),
    ("protocol", plugin_testkit::over),
];

/// A provider of the targets of `//gen`. It knows each one only after heph has
/// built another, as Go's provider does with a package's listing.
struct Asks;

/// The target that must be built before the provider returns `//gen:<name>`.
fn asked_for(name: &str) -> Option<&'static str> {
    match name {
        "near" => Some("//app:low"),
        "far" => Some("//gen:near"),
        _ => None,
    }
}

type Listed<'a, T> =
    BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>>;

impl Provider for Asks {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "asks".to_owned(),
        })
    }

    fn list<'a>(
        &'a self,
        _: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> Listed<'a, ListResponse> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }

    fn list_packages<'a>(
        &'a self,
        _: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> Listed<'a, ListPackageResponse> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            let asked = match req.addr.package.as_str() {
                "gen" => asked_for(&req.addr.name),
                _ => None,
            };
            let asked = parse_addr(asked.ok_or(GetError::NotFound)?).map_err(GetError::Other)?;
            let built = req.executor.result(&asked).await;
            let why = format!("what {} is made of", req.addr);
            built.map_err(|e| GetError::Other(e.context(why)))?;
            let mut spec = TargetSpec::new(req.addr, "bash");
            let run = Value::String("true".to_owned());
            spec.config.insert("run".to_owned(), run);
            Ok(GetResponse::new(spec))
        })
    }

    fn probe<'a>(
        &'a self,
        _: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
    }
}

/// How a build ended.
#[derive(Debug, PartialEq)]
struct Came {
    /// Each target that ended with an error: whether it was stopped, and the
    /// target it names as its cause.
    ends: BTreeMap<String, (bool, Option<String>)>,
    /// The targets that the user sees a failure of.
    failures: Vec<String>,
}

fn came<const N: usize>(ends: [(&str, bool, Option<&str>); N], failures: &[&str]) -> Came {
    Came {
        ends: ends
            .map(|(addr, stopped, of)| (addr.to_owned(), (stopped, of.map(str::to_owned))))
            .into(),
        failures: failures.iter().map(|f| (*f).to_owned()).collect(),
    }
}

/// Builds `//app:top`, which needs `//gen:far`, over `seam`. `//app:low` makes
/// the file `ran` and then runs `low`. With `stop`, the request is cancelled
/// during that run, as by a Ctrl-C.
async fn build(seam: Seam, low: &str, stop: bool) -> anyhow::Result<Came> {
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_plugin("asks", move |init| {
            seam(init, PluginParts::default().with_provider(Box::new(Asks)))
        })
        .build()?;
    let ran: PathBuf = ws.dir.path().join("ran");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "low", driver = "bash", run = "touch {}; {low}", cache = False)
target(name = "top", driver = "bash", run = "true", deps = ["//gen:far"])
"#,
            ran.display()
        ),
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let matcher = Matcher::Addr(parse_addr("//app:top")?);
    let opts = ResultOptions::default();
    let engine = Arc::clone(&ws.engine);
    let built = engine.result(rs.clone(), &matcher, OutputMatcher::All, &opts);
    let stopping = async {
        let started = Instant::now();
        while stop && !ran.exists() {
            assert!(started.elapsed() < Duration::from_secs(60), "it never ran");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if stop {
            rs.ctoken().cancel();
        }
    };
    let (built, ()) = tokio::join!(built, stopping);
    if let Err(e) = &built {
        assert_eq!(hplugin::error::is_cancelled(e), stop, "{e:#}");
    }
    drop(built);

    let failures = rs.take_failures();
    let mut failures: Vec<_> = failures.iter().map(|f| f.culprit().to_string()).collect();
    failures.sort();
    drain(rs).await;
    let mut ends = BTreeMap::new();
    while let Ok(event) = rx.try_recv() {
        if let BuildEventKind::ResultEnd {
            addr,
            error: Some(_),
            cancelled,
            upstream_of,
            ..
        } = event.kind
        {
            ends.insert(addr.format(), (cancelled, upstream_of));
        }
    }
    Ok(Came { ends, failures })
}

/// Ctrl-C while the target that the provider asked for runs: only that target
/// ends as stopped, and there is no failure. The targets that waited for it get
/// no entry of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_names_the_target_that_a_provider_asked_for() -> anyhow::Result<()> {
    for (seam, over) in SEAMS {
        assert_eq!(
            build(over, "sleep 60", true).await?,
            came([("//app:low", true, None)], &[]),
            "{seam}"
        );
    }
    Ok(())
}

/// When the target that the provider asked for fails, it is the only failure.
/// `//app:top` names it as its cause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_is_that_of_the_target_that_a_provider_asked_for() -> anyhow::Result<()> {
    for (seam, over) in SEAMS {
        assert_eq!(
            build(over, "exit 3", false).await?,
            came(
                [
                    ("//app:low", false, None),
                    ("//app:top", false, Some("//app:low")),
                ],
                &["//app:low"]
            ),
            "{seam}"
        );
    }
    Ok(())
}
