#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hengine::engine::{Config, Engine};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionCaller, FunctionRegistry, PluginFn, PluginFnDef,
};
use plugin_testkit::{CreateCx, Load, Plugin, load, loaded_with, parts, parts_with};
use std::path::Path;
use std::sync::Arc;

/// The function `says`. It returns this text, or the result of `says` of the plugin with this name.
enum Says {
    This(String),
    As(&'static str, Arc<dyn FunctionCaller>),
}

#[async_trait::async_trait]
impl PluginFn for Says {
    async fn call(&self, cx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        match self {
            Self::This(text) => Ok(Value::String(text.clone()).into()),
            Self::As(plugin, functions) => functions.call(plugin, "says", cx, args).await,
        }
    }
}

fn says(says: Says) -> anyhow::Result<Plugin> {
    Ok(Plugin::new().function(PluginFnDef {
        name: "says".to_owned(),
        signature: FnSignature {
            positional: Vec::new(),
            named: Vec::new(),
            variadic: None,
            returns: ParamType::String,
        },
        doc: String::new(),
        func: Arc::new(says),
    }))
}

/// What the plugin got when it was created, as text.
fn told(state: &str, cx: &CreateCx) -> String {
    let options: Vec<_> = cx.options.keys().collect();
    let (name, root) = (&cx.name, cx.workspace_root.display());
    format!("{state}: {name} in {root} with {options:?}")
}

async fn said(functions: &FunctionRegistry, by: &str) -> anyhow::Result<Value> {
    let root = Path::new("/");
    let says = &functions.resolve(by, "says")?.func;
    let cx = FnCallContext { pkg: "", root };
    let said = says.call(&cx, FnArgs::default()).await?;
    Ok(said.value().clone())
}

/// The runtime has one thread here, as in most tests.
#[tokio::test]
async fn an_engine_has_each_test_plugin_with_its_state() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut engine = Engine::new(Config::for_tests(dir.path()))?;
    for (name, state) in [("one", "first"), ("two", "second")] {
        engine.register_plugin(name, |init| {
            let parts = parts(name, &init.root, &init.home, move |cx| {
                says(Says::This(told(state, &cx)))
            })?;
            // Without this hold, heph would kill the processes that the plugin has started.
            assert_eq!(parts.holds.len(), 1);
            Ok(parts)
        })?;
    }
    engine.register_plugin("asks", |init| {
        let load = Load {
            functions: init.functions.clone(),
            ..load("asks", &init.root, &init.home)
        };
        parts_with(load, |cx| says(Says::As("two", cx.functions)))
    })?;
    let functions = engine.function_registry();
    let root = dir.path().display();
    let one = Value::String(format!("first: one in {root} with []"));
    let two = Value::String(format!("second: two in {root} with []"));
    assert_eq!(said(&functions, "one").await?, one);
    assert_eq!(said(&functions, "two").await?, two);
    assert_eq!(said(&functions, "asks").await?, two);
    Ok(())
}

#[tokio::test]
async fn options_are_the_tests_and_a_plugin_that_fails_says_why() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut load = load("toy", Path::new("/"), dir.path());
    load.options.insert("it".to_owned(), "its".into());
    let make = |cx: CreateCx| anyhow::bail!(told("broken", &cx));
    let why = loaded_with(load, make).expect_err("a refusal");
    let why = format!("{why:#}");
    let end = "broken: toy in / with [\"it\"]";
    assert!(why.contains(end), "{why}");
    Ok(())
}
