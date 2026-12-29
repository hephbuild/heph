//! A run that takes longer than its target allows, through the engine: the
//! engine measures the time and says what became of the target, the plugin is
//! only told to stop.

use crate::driver::{def, with};
use crate::harness::Scenario;
use crate::link::{Link, Loaded};
use anyhow::Context as _;
use hengine::engine::engine::PluginParts;
use hengine::engine::event::BuildEventKind;
use hengine::engine::{Config, Engine, OutputMatcher, ResultOptions};
use hmodel::htaddr::parse_addr;
use plugin_reflector::errors;
use serde_json::{Value as Json, json};
use std::path::Path;
use std::sync::Arc;

/// An engine over the workspace in `root` with the fixture as its one plugin.
pub fn engine(root: &Path, loaded: Loaded) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(Config::for_tests(root))?;
    e.register_plugin("reflector", |_| {
        let parts = PluginParts {
            provider: loaded.provider,
            ..PluginParts::default()
        };
        let drivers = loaded.drivers.into_iter().map(|(_, d)| d);
        Ok(drivers.fold(parts, PluginParts::with_managed_driver))
    })?;
    Ok(Arc::new(e))
}

/// Builds `addr` in a request of its own: what heph says of the failure, how
/// many targets it counts as failed, and the typed fact that its time was up.
async fn build(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Json> {
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(events));
    let what = parse_addr(addr)?;
    let all = ResultOptions::default();
    let r = Arc::clone(engine)
        .result_addr(rs.clone(), &what, OutputMatcher::All, &all)
        .await;
    let failed: Vec<Json> = rs
        .take_failures()
        .iter()
        .map(|f| json!(f.addr.format()))
        .collect();
    let error = r.err().with_context(|| format!("{addr} must fail"))?;
    let mut ended = Vec::new();
    while let Ok(event) = seen.try_recv() {
        if let BuildEventKind::ResultEnd { timed_out, .. } = event.kind {
            ended.push(
                timed_out.map(|t| json!({"timeout_ms": t.timeout_ms, "abandoned": t.abandoned})),
            );
        }
    }
    Ok(json!({"error": errors::to_plain(&error), "failed": failed, "timed_out": ended}))
}

/// The plugin hears that the time is up, and the target has failed, even where
/// the plugin calls it a cancellation or an answer. Nothing of it is cached:
/// the next build runs it again.
pub async fn timeout(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("timeout")?;
    let told = json!({"await_cancel": null});
    let stops = json!({"error": {"frames": ["stopped"], "typed": {"cancelled": null}}});
    let targets = ["//p:stops", "//p:answers"];
    let each = |of: &dyn Fn(&str) -> Json| {
        Json::Object(targets.iter().map(|a| ((*a).to_owned(), of(a))).collect())
    };
    let cached = json!({"timeout": 1000, "cache": {"enabled": true, "history": 1,
                                                   "dependents_key": "Hashout"}});
    let spec = |a: &str| json!({"spec": {"addr": a, "driver": "reflector.d"}});
    let script = json!({
        "provider": {"get": each(&|a| json!([{"reply": spec(a)}]))},
        "drivers": {"d": {
            "parse": each(&|a| json!([{"reply": with(&def(a, &Json::Null), &cached)}])),
            "run": {"//p:stops": [told, stops], "//p:answers": [told, {"reply": {}}]},
        }},
    });
    let engine = engine(&s.path("root"), s.load(link, &script, json!({}))?)?;
    for addr in targets {
        for _ in 0..2 {
            let r = build(&engine, addr).await;
            s.got(addr, r);
        }
    }
    s.check(engine).await
}
