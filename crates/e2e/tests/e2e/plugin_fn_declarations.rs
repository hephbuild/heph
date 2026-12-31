#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! A plugin function that *declares* a target, called over the plugin
//! interface as a library's function is. Every call and its declaration are
//! encoded and decoded. The plugins here have functions only, and no provider.
//!
//! Unit tests prove each half. `plugin-sdk` proves that a declaration crosses
//! the interface into an `FnOutcome`. `plugin-buildfile` proves that the
//! declarations of an `FnOutcome` become package targets. These tests prove the
//! whole: the engine resolves and builds a target that was declared behind the
//! plugin interface.
//!
//! These tests are not in `bin-e2e`, because the declarations are part of the
//! protobuf payload of the call. `dlopen` has nothing new to reject, so a
//! separate process would prove nothing more (see `.claude/testing.md`).

use crate::common::function_parts;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::function::{
    DeclaredState, DeclaredTarget, FnArgs, FnCallContext, FnOutcome, FunctionCaller, PluginFn,
    PluginFnDef,
};
use plugin_testkit::{Load, Plugin};
use std::sync::Arc;

/// `heph.codegen.rule(name = …)`: declares a `bash` target that writes the
/// generated file, plus package state, and returns the new target's address.
struct RuleFn;

#[async_trait::async_trait]
impl PluginFn for RuleFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let name = match args.named.get("name") {
            Some(Value::String(s)) => s.clone(),
            other => anyhow::bail!("rule: `name` must be a string, got {other:?}"),
        };
        let addr = format!("//{}:{}", ctx.pkg, name);
        let mut outcome = FnOutcome::from(Value::String(addr));
        outcome
            .declare_target(DeclaredTarget {
                name,
                driver: "bash".to_string(),
                labels: vec!["codegen".to_string()],
                config: [
                    (
                        "run".to_string(),
                        Value::String("echo generated > $OUT".to_string()),
                    ),
                    ("out".to_string(), Value::String("gen.txt".to_string())),
                ]
                .into(),
                ..Default::default()
            })
            .declare_state(DeclaredState {
                provider: "codegen".to_string(),
                args: [("toolchain".to_string(), Value::String("v1".to_string()))].into(),
            });
        Ok(outcome)
    }
}

/// `heph.wrapper.rule(name = …)`: calls `heph.codegen.rule` through the
/// functions its plugin was created with, and relays what it declared.
struct WrapperFn {
    functions: Arc<dyn FunctionCaller>,
}

#[async_trait::async_trait]
impl PluginFn for WrapperFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let mut out = FnOutcome::from(Value::Null());
        let addr = out.absorb(self.functions.call("codegen", "rule", ctx, args).await?);
        out.set_value(addr);
        Ok(out)
    }
}

pub fn rule_def(func: Arc<dyn PluginFn>) -> PluginFnDef {
    PluginFnDef {
        name: "rule".to_string(),
        signature: FnSignature {
            positional: vec![],
            named: vec![Param::required("name", ParamType::String)],
            variadic: None,
            returns: ParamType::String,
        },
        doc: "Declare a generated file target.".to_string(),
        func,
    }
}

pub fn workspace(builder: htestkit::WorkspaceBuilder) -> anyhow::Result<htestkit::Workspace> {
    builder
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()
}

#[tokio::test]
async fn a_declaration_from_behind_the_plugin_abi_becomes_a_package_target() -> anyhow::Result<()> {
    // A function-only plugin: no provider, one function, behind the interface.
    let ws = workspace(
        htestkit::WorkspaceBuilder::new()?.with_plugin("codegen", |init| {
            function_parts(init, vec![rule_def(Arc::new(RuleFn))])
        }),
    )?;

    // The BUILD file writes no `target()`: the plugin declares it.
    ws.write_build_file("p", r#"gen = heph.codegen.rule(name = "gen")"#);

    // It resolves as a target of the package, with the driver and the labels
    // that the plugin declared.
    let spec = ws.get_spec("//p:gen").await?;
    assert_eq!(spec.driver, "bash");
    assert_eq!(spec.labels, vec!["codegen".to_string()]);

    // It also builds, although the plugin has no provider and no driver.
    let result = ws.run("//p:gen").await?;
    assert_eq!(htestkit::artifact_string(&result).trim(), "generated");
    Ok(())
}

/// The function-only plugin `wrapper` calls the function-only plugin `codegen`
/// by `(plugin, fn)`, through the functions it was created with. That call goes
/// back over the interface. The target that `codegen` declares becomes a target
/// of the calling package, because `wrapper` absorbs the outcome.
#[tokio::test]
async fn declarations_absorbed_across_a_plugin_hop() -> anyhow::Result<()> {
    let ws = workspace(
        htestkit::WorkspaceBuilder::new()?
            .with_plugin("codegen", |init| {
                function_parts(init, vec![rule_def(Arc::new(RuleFn))])
            })
            .with_plugin("wrapper", |init| {
                let load = Load {
                    functions: Arc::clone(&init.functions),
                    ..plugin_testkit::load("wrapper", &init.root, &init.home)
                };
                plugin_testkit::parts_with(load, |cx| {
                    let functions = cx.functions;
                    Ok(Plugin::new().function(rule_def(Arc::new(WrapperFn { functions }))))
                })
            }),
    )?;

    ws.write_build_file("p", r#"gen = heph.wrapper.rule(name = "gen")"#);

    let spec = ws.get_spec("//p:gen").await?;
    assert_eq!(
        spec.driver, "bash",
        "codegen's declaration crossed two hops"
    );
    assert_eq!(spec.labels, vec!["codegen".to_string()]);
    let result = ws.run("//p:gen").await?;
    assert_eq!(htestkit::artifact_string(&result).trim(), "generated");
    Ok(())
}

/// `heph.heavy.rule(name = …)`: declares a `bash` target whose config carries
/// `resources`, the second place a declaration is written (after `target()`).
struct HeavyFn {
    resources: Value,
}

#[async_trait::async_trait]
impl PluginFn for HeavyFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let Some(Value::String(name)) = args.named.get("name").cloned() else {
            anyhow::bail!("rule: `name` must be a string");
        };
        let addr = format!("//{}:{}", ctx.pkg, name);
        let mut outcome = FnOutcome::from(Value::String(addr));
        outcome.declare_target(DeclaredTarget {
            name,
            driver: "bash".to_string(),
            config: [
                (
                    "run".to_string(),
                    Value::String("echo heavy > $OUT".to_string()),
                ),
                ("out".to_string(), Value::String("heavy.txt".to_string())),
                ("resources".to_string(), self.resources.clone()),
            ]
            .into(),
            ..Default::default()
        });
        Ok(outcome)
    }
}

fn heavy_workspace(resources: Value) -> anyhow::Result<htestkit::Workspace> {
    let ws = workspace(
        htestkit::WorkspaceBuilder::new()?.with_plugin("heavy", move |init| {
            function_parts(init, vec![rule_def(Arc::new(HeavyFn { resources }))])
        }),
    )?;
    ws.write_build_file("p", r#"heavy = heph.heavy.rule(name = "heavy")"#);
    Ok(ws)
}

/// A declaration's `resources` crosses the plugin interface with the rest of
/// its config and reaches the def, as those of `target()` do. The target
/// builds.
#[tokio::test]
async fn declared_target_carries_resources() -> anyhow::Result<()> {
    let ws = heavy_workspace(Value::Map(
        [
            ("cpu".to_string(), Value::Int(2)),
            ("memory".to_string(), Value::String("1G".to_string())),
        ]
        .into(),
    ))?;
    let rs = ws.engine.new_state();
    let def = Arc::clone(&ws.engine)
        .get_def(rs, &heph::htaddr::parse_addr("//p:heavy")?)
        .await?;
    assert_eq!(def.target_def.demand.declared("cpu"), Some(2_000_000));
    assert_eq!(def.target_def.demand.declared("memory"), Some(1 << 30));
    let result = ws.run("//p:heavy").await?;
    assert_eq!(htestkit::artifact_string(&result).trim(), "heavy");
    Ok(())
}

/// A pool name the SDK helper refuses fails the declared target's def, naming
/// the target and the bad name, as it does for `target()`.
#[tokio::test]
async fn declared_target_with_a_bad_pool_name_is_refused() -> anyhow::Result<()> {
    let ws = heavy_workspace(Value::Map(
        [("Docker-Pool".to_string(), Value::Int(1))].into(),
    ))?;
    let rs = ws.engine.new_state();
    let err = Arc::clone(&ws.engine)
        .get_def(rs, &heph::htaddr::parse_addr("//p:heavy")?)
        .await
        .err()
        .expect("a bad pool name is refused");
    let err = format!("{err:#}");
    assert!(err.contains("//p:heavy"), "names the target: {err}");
    assert!(
        err.contains(r#""Docker-Pool" is not a valid pool name"#),
        "names the pool: {err}"
    );
    Ok(())
}
