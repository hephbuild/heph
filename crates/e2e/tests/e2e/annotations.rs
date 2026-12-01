#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Target annotations end to end over the real engine and BUILD files: they
//! travel beside the spec, so no driver sees one and no hash moves with one
//! (I1), and they are part of spec identity (I2).

use crate::common::{Workspace, run_drain_events};
use futures::TryStreamExt as _;
use hcore::events::CacheOutcomeKind;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use heph::engine::PluginParts;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::{Discovery, Engine, EngineTargetSpec};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::pluginexec;
use heph::pluginquery::query_addr;
use hplugin::function::{DeclaredTarget, FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use std::sync::{Arc, Mutex};

/// A value no driver config, label or path in these tests contains: if it
/// appears anywhere in what a driver's `parse` receives, an annotation leaked.
const SENTINEL: &str = "annotation-sentinel-4b1d";

/// A `bash` target with `annotations` spliced in (`""` for none).
fn bash_target(name: &str, annotations: &str) -> String {
    let annotations = if annotations.is_empty() {
        String::new()
    } else {
        format!(", annotations = {annotations}")
    };
    format!(
        r#"target(name = "{name}", driver = "bash", run = "echo hi > $OUT", out = "o.txt"{annotations})
"#
    )
}

async fn spec(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Arc<EngineTargetSpec>> {
    Arc::clone(engine)
        .get_spec(engine.new_state(), &parse_addr(addr)?)
        .await
}

async fn def_hash(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Vec<u8>> {
    Ok(Arc::clone(engine)
        .get_def(engine.new_state(), &parse_addr(addr)?)
        .await?
        .target_def
        .hash
        .clone())
}

async fn hashin(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    Ok(Arc::clone(engine)
        .meta(engine.new_state(), &parse_addr(addr)?)
        .await?
        .hashin
        .clone())
}

/// Run `addr` on its own request and return its cache outcomes.
async fn run_outcomes(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Vec<CacheOutcomeKind>> {
    let (res, events) = run_drain_events(engine, &Matcher::Addr(parse_addr(addr)?)).await;
    let batch = res?;
    anyhow::ensure!(batch.errors.is_empty(), "{addr}: {:?}", batch.errors);
    Ok(outcomes(&events, addr))
}

fn outcomes(events: &[BuildEvent], want: &str) -> Vec<CacheOutcomeKind> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome { addr, outcome, .. } if addr == want => Some(*outcome),
            _ => None,
        })
        .collect()
}

/// I1: two runs that differ only in the target's annotations have the same
/// def hash and the same cache key, and the second is a cache hit. Covers
/// adding, changing and removing them, `heph.source` and an opaque key alike.
#[tokio::test]
async fn annotations_stay_off_every_hash() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let variants = [
        "",
        r#"{"team.owner": "payments"}"#,
        r#"{"team.owner": "search", "heph.source": {"action": "test", "files": ["*.go"]}}"#,
        r#"{"heph.source": [{"action": "run", "files": ["main.go"]}], "team.tier": 1}"#,
        "",
    ];

    // Precondition: `def_hash` and `hashin` discriminate. Without it the
    // equalities below would pass just as well against a constant.
    ws.write_build_file(
        "p",
        &format!(
            "{}{}",
            bash_target("t", ""),
            r#"target(name = "other", driver = "bash", run = "echo bye > $OUT", out = "o.txt")
"#
        ),
    );
    let engine = ws.reopen()?;
    assert_ne!(
        def_hash(&engine, "//p:t").await?,
        def_hash(&engine, "//p:other").await?
    );
    assert_ne!(
        hashin(&engine, "//p:t").await?,
        hashin(&engine, "//p:other").await?
    );
    drop(engine);

    let mut first: Option<(Vec<u8>, String)> = None;
    for (i, annotations) in variants.iter().enumerate() {
        ws.write_build_file("p", &bash_target("t", annotations));
        // A fresh engine per variant: a spec is memoized per engine, so the
        // rewritten BUILD file is only seen by the next invocation.
        let engine = ws.reopen()?;

        // The annotations are really there, so the equalities are not vacuous.
        let got = spec(&engine, "//p:t").await?;
        assert_eq!(
            got.annotations.is_empty(),
            annotations.is_empty(),
            "variant {i}: {annotations}"
        );

        let keys = (
            def_hash(&engine, "//p:t").await?,
            hashin(&engine, "//p:t").await?,
        );
        let outcome = run_outcomes(&engine, "//p:t").await?;
        match &first {
            None => {
                assert_eq!(outcome, [CacheOutcomeKind::Miss], "the first run builds");
                first = Some(keys);
            }
            Some(first) => {
                assert_eq!(
                    &keys.0, &first.0,
                    "variant {i}: def hash moved: {annotations}"
                );
                assert_eq!(
                    &keys.1, &first.1,
                    "variant {i}: cache key moved: {annotations}"
                );
                assert_eq!(
                    outcome,
                    [CacheOutcomeKind::LocalHit],
                    "variant {i}: an annotation edit rebuilt the target: {annotations}"
                );
            }
        }
    }
    Ok(())
}

/// I2 at the BUILD-file layer: one address declared twice, differing only in
/// its annotations, is a diverging duplicate naming the key; declared twice
/// identically it collapses to one spec that keeps them.
#[tokio::test]
async fn annotations_are_spec_identity() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            "{}{}",
            bash_target("t", r#"{"team.owner": "payments"}"#),
            bash_target("t", r#"{"team.owner": "search"}"#),
        ),
    );
    let err = match spec(&ws.reopen()?, "//p:t").await {
        Ok(_) => anyhow::bail!("a duplicate differing in annotations must not resolve"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("declared twice"), "{err}");
    assert!(err.contains("annotations.team.owner"), "{err}");

    ws.write_build_file(
        "p",
        &format!(
            "{}{}",
            bash_target("t", r#"{"team.owner": "payments"}"#),
            bash_target("t", ""),
        ),
    );
    let err = match spec(&ws.reopen()?, "//p:t").await {
        Ok(_) => anyhow::bail!("a duplicate with and without annotations must not resolve"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("annotations.team.owner"), "{err}");

    ws.write_build_file(
        "p",
        &format!(
            "{}{}",
            bash_target("t", r#"{"team.owner": "payments"}"#),
            bash_target("t", r#"{"team.owner": "payments"}"#),
        ),
    );
    let got = spec(&ws.reopen()?, "//p:t").await?;
    assert_eq!(
        got.annotations.get("team.owner"),
        Some(&Value::String("payments".to_string()))
    );
    Ok(())
}

/// `bash`, recording every spec its `parse` receives, serialized whole.
struct RecordingBash {
    inner: pluginexec::Driver,
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for RecordingBash {
    fn config(
        &self,
        req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        heph::engine::driver_managed::ManagedDriver::config(&self.inner, req)
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        heph::engine::driver_managed::ManagedDriver::schema(&self.inner)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        let wire = serde_json::to_string(req.target_spec.as_ref())?;
        self.seen.lock().expect("recorder lock").push(wire);
        heph::engine::driver_managed::ManagedDriver::parse(&self.inner, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        heph::engine::driver_managed::ManagedDriver::apply_transitive(&self.inner, req, ctoken)
            .await
    }
    async fn run<'a, 'io>(
        &self,
        req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        heph::engine::driver_managed::ManagedDriver::run(&self.inner, req, ctoken).await
    }
}

/// `heph.annotating.rule(name = …)`: declares a `bash` target carrying
/// annotations, from behind the plugin ABI.
struct DeclaresAnnotated;

#[async_trait::async_trait]
impl PluginFn for DeclaresAnnotated {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let Some(Value::String(name)) = args.named.get("name").cloned() else {
            anyhow::bail!("rule: `name` must be a string");
        };
        let mut out = FnOutcome::from(Value::String(format!("//{}:{name}", ctx.pkg)));
        out.declare_target(DeclaredTarget {
            name,
            driver: "bash".to_string(),
            config: [
                (
                    "run".to_string(),
                    Value::String("echo hi > $OUT".to_string()),
                ),
                ("out".to_string(), Value::String("o.txt".to_string())),
            ]
            .into(),
            annotations: [(
                "team.owner".to_string(),
                Value::String(SENTINEL.to_string()),
            )]
            .into(),
            ..Default::default()
        });
        Ok(out)
    }
}

/// I1, in process: a driver's `ParseRequest` carries nothing of a target's
/// annotations, for a `target()` in a BUILD file and for a target a plugin
/// function declared from behind the ABI — while the engine's spec does carry
/// them, so the absence is not vacuous.
#[tokio::test]
async fn annotations_never_reach_parse_request() -> anyhow::Result<()> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rule = PluginFnDef {
        name: "rule".to_string(),
        signature: FnSignature {
            positional: vec![],
            named: vec![Param::required("name", ParamType::String)],
            variadic: None,
            returns: ParamType::String,
        },
        doc: "Declare an annotated target.".to_string(),
        func: Arc::new(DeclaresAnnotated) as Arc<dyn PluginFn>,
    };
    let (named, handle) = hplugin_sdk::stabby::make_plugin_functions("annotating", vec![rule])?;
    let functions = hplugin_stabby::load_stable::decode_functions(
        "annotating",
        named.into_iter().collect(),
        handle,
    )?;
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("annotating", move |_| {
            Ok(PluginParts::default().with_functions(functions))
        })
        .with_managed_driver(Box::new(RecordingBash {
            inner: pluginexec::Driver::new_bash().with_host_path(),
            seen: Arc::clone(&seen),
        }))
        .build()?;
    ws.write_build_file(
        "p",
        &format!(
            "{}{}",
            bash_target(
                "built",
                &format!(
                    r#"{{"team.owner": "{SENTINEL}", "heph.source": {{"action": "test", "files": ["{SENTINEL}.go"]}}}}"#
                ),
            ),
            r#"heph.annotating.rule(name = "declared")
"#
        ),
    );

    for addr in ["//p:built", "//p:declared"] {
        let got = ws.get_spec(addr).await?;
        assert_eq!(
            got.annotations.get("team.owner"),
            Some(&Value::String(SENTINEL.to_string())),
            "{addr}: the engine's spec carries the annotations"
        );
        let before = seen.lock().expect("recorder lock").len();
        Arc::clone(&ws.engine)
            .get_def(ws.engine.new_state(), &parse_addr(addr)?)
            .await?;
        let seen = seen.lock().expect("recorder lock");
        let parsed = seen.get(before..).unwrap_or_default();
        assert_eq!(parsed.len(), 1, "{addr}: parsed once");
        for wire in parsed {
            assert!(
                wire.contains("echo hi"),
                "{addr}: the recorder sees the spec: {wire}"
            );
            assert!(
                !wire.contains(SENTINEL) && !wire.contains("annotations"),
                "{addr}: an annotation reached the driver: {wire}"
            );
        }
    }
    Ok(())
}

/// D19: a `//@heph/query` dep may not select by annotations, at any depth, so
/// no target's deps depend on another's annotations. The top-level query
/// (`heph query -e`) still selects by them.
#[tokio::test]
async fn annotation_refused_in_query_target() -> anyhow::Result<()> {
    const REFUSED: &str = "`annotation()` is not allowed in a query target's expr";
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            "{}{}{}{}",
            bash_target("src", r#"{"heph.source": {"action": "run", "files": ["*.sh"]}}"#),
            bash_target("owned", r#"{"team.owner": "payments"}"#),
            bash_target("bare", ""),
            r#"target(name = "consumer", driver = "bash", run = "cat $SRC > $OUT", out = "c.txt", deps = ["//@heph/query:q@expr=annotation(heph.source)"])
"#,
        ),
    );

    let mut found: Vec<String> = Arc::clone(&ws.engine)
        .query(
            ws.engine.new_state(),
            &Matcher::Annotation("heph.source".to_string()),
            Discovery::Complete,
        )
        .map_ok(|a| a.format())
        .try_collect()
        .await?;
    found.sort();
    assert_eq!(found, vec!["//p:src"], "the top-level query selects by key");

    // The query target itself, nested under `&&` and `!`.
    let nested = query_addr("//p/... && !annotation(heph.source)", "", &[]);
    let err = Arc::clone(&ws.engine)
        .get_spec(ws.engine.new_state(), &nested)
        .await
        .map(|_| ())
        .expect_err("a nested annotation() must be refused");
    assert!(format!("{err:#}").contains(REFUSED), "{err:#}");
    // The same expr without annotation() resolves.
    Arc::clone(&ws.engine)
        .get_spec(
            ws.engine.new_state(),
            &query_addr("//p/... && !label(x)", "", &[]),
        )
        .await?;

    // A BUILD target depending on one.
    let (res, _) = run_drain_events(&ws.engine, &Matcher::Addr(parse_addr("//p:consumer")?)).await;
    let errors = match res {
        Ok(batch) => batch
            .errors
            .iter()
            .map(|(_, e)| format!("{e:#}"))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => format!("{e:#}"),
    };
    assert!(errors.contains(REFUSED), "{errors}");
    Ok(())
}
