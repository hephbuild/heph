//! A plugin's functions, and those of others that it calls.

use super::asks::{Never, is_given_up};
use super::*;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hplugin::function::{
    DeclaredState, DeclaredTarget, FnArgs, FnCallContext, FnOutcome, FunctionRegistry,
    FunctionSlot, PluginFn, PluginFnDef,
};
use std::sync::{OnceLock, Weak};

/// heph's functions, of the plugin `x`.
enum Hephs {
    /// Declares a target and a state.
    Declares,
    /// Says that it was called.
    Begun(Sender<PathBuf>),
    /// Never answers.
    Never(Never),
    Says(&'static str),
    /// Calls the plugin's `relays`, which calls this function again, without end.
    Circles(Arc<OnceLock<Weak<FunctionRegistry>>>),
    /// Fails with this text.
    Fails(&'static str),
}

#[async_trait::async_trait]
impl PluginFn for Hephs {
    async fn call(&self, ctx: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        let mut outcome = FnOutcome::from(Value::String(ctx.pkg.to_owned()));
        match self {
            Self::Declares => {
                outcome.declare_target(DeclaredTarget {
                    name: "declared".to_owned(),
                    ..Default::default()
                });
                outcome.declare_state(DeclaredState {
                    provider: "stated".to_owned(),
                    ..Default::default()
                });
            }
            Self::Begun(begun) => begun.send(ctx.root.to_owned())?,
            Self::Never(never) => return never.answers().await,
            Self::Says(says) => return Ok(Value::String((*says).to_owned()).into()),
            Self::Circles(all) => {
                let all = all.get().and_then(Weak::upgrade).expect("the functions");
                return call(&all, "relays", &["x", "begun"]).await;
            }
            Self::Fails(says) => anyhow::bail!("no access with {says}"),
        }
        Ok(outcome)
    }
}

/// The registry with heph's functions under `x` and the plugin's under `fixture`.
fn every_function(begun: Sender<PathBuf>) -> Arc<FunctionRegistry> {
    every_function_and(Hephs::Begun(begun))
}

/// [`every_function`], with `begun` as the function `x.begun`.
fn every_function_and(begun: Hephs) -> Arc<FunctionRegistry> {
    let home = tempfile::tempdir().expect("heph's home");
    let slot = FunctionSlot::new();
    let given = Load {
        functions: slot.clone(),
        ..given("fixture", home.path())
    };
    let loaded = load(&library(), &given, Handle::current()).expect("a plugin");
    let hephs = [("declares", Hephs::Declares), ("begun", begun)];
    let hephs = hephs.map(|(name, func)| PluginFnDef {
        name: name.to_owned(),
        signature: FnSignature {
            positional: Vec::new(),
            named: Vec::new(),
            variadic: None,
            returns: ParamType::String,
        },
        doc: String::new(),
        func: Arc::new(func),
    });
    let mut all = FunctionRegistry::default();
    all.insert("x", hephs.into()).expect("heph's functions");
    let own = all.insert("fixture", loaded.functions);
    own.expect("the plugin's functions");
    let all = Arc::new(all);
    assert!(slot.seal(&all));
    all
}

async fn call(all: &FunctionRegistry, name: &str, args: &[&str]) -> anyhow::Result<FnOutcome> {
    let func = all.resolve("fixture", name)?.func.clone();
    call_func(&*func, args).await
}

async fn call_func(func: &dyn PluginFn, args: &[&str]) -> anyhow::Result<FnOutcome> {
    let ctx = FnCallContext {
        pkg: "a/b",
        root: Path::new("/workspace"),
    };
    let args = args.iter().map(|&arg| Value::String(arg.to_owned()));
    let args = FnArgs {
        positional: args.collect(),
        ..Default::default()
    };
    let done = tokio::time::timeout(LONG, func.call(&ctx, args)).await;
    done.expect("it ends")
}

/// The outcome of the outermost of three calls has what the innermost one declared.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_called_function_declares_is_passed_on() {
    let all = every_function(channel().0);
    let outcome = call(&all, "relays", &["x", "declares"]).await;
    let outcome = outcome.expect("an outcome");
    assert_eq!(outcome.value(), &Value::String("a/b".to_owned()));
    let names = outcome.targets().iter().map(|target| &*target.name);
    assert_eq!(names.collect::<Vec<_>>(), ["declared"]);
    let states = outcome.states().iter().map(|state| &*state.provider);
    assert_eq!(states.collect::<Vec<_>>(), ["stated"]);
    // A caller that takes only the value gets an error, because the declarations would be lost.
    outcome
        .into_value_only()
        .expect_err("it declared something");
}

/// When functions of two plugins call each other without end, the call fails with an error that names one
/// of them. heph sees this although each call runs in its own task.
#[tokio::test(flavor = "multi_thread")]
async fn endless_calls_end_in_an_error() {
    let cell = Arc::new(OnceLock::new());
    let all = every_function_and(Hephs::Circles(cell.clone()));
    cell.set(Arc::downgrade(&all)).expect("set once");
    let why = call(&all, "relays", &["x", "begun"]).await;
    let why = format!("{:#}", why.expect_err("refused"));
    let said = "heph.x.begun: plugin functions call each other without end";
    assert!(why.contains(said), "{why}");
}

/// A large whole number of a BUILD file goes to the plugin as an argument, comes back as the result, and
/// is the same in the target that is declared with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_whole_number_crosses_the_link_and_comes_back() {
    let root = hcore::fsutil::tempdir().expect("a workspace");
    let package = root.path().join("p");
    std::fs::create_dir(&package).expect("a package");
    let build = r#"target(
    name = "t",
    driver = "d",
    int = heph.fixture.echoes(9007199254740993),
    least = heph.fixture.echoes(-9223372036854775808),
    uint = heph.fixture.echoes(18446744073709551615),
)"#;
    std::fs::write(package.join("BUILD"), build).expect("a BUILD file");

    let mut engine = Engine::new(Config::for_tests(root.path())).expect("an engine");
    let loaded = load(
        &library(),
        &given("fixture", root.path()),
        Handle::current(),
    )
    .expect("a plugin");
    let fixture = |_: &PluginInit| {
        Ok(PluginParts {
            functions: loaded.functions,
            ..PluginParts::default()
        })
    };
    engine.register_plugin("fixture", fixture).expect("fixture");
    let files = |init: &PluginInit| {
        let files = hplugin_buildfile::pluginbuildfile::Provider::new(
            init.root.clone(),
            init.runtime.clone(),
            init.functions.clone(),
        );
        Ok(PluginParts {
            provider: Some(Box::new(files)),
            ..PluginParts::default()
        })
    };
    engine.register_plugin("files", files).expect("files");

    let engine = Arc::new(engine);
    let addr = parse_addr("//p:t").expect("an address");
    let spec = engine.clone().get_spec(engine.new_state(), &addr).await;
    let spec = spec.expect("a target");
    for (name, want) in [
        ("int", Value::Int(9_007_199_254_740_993)),
        ("least", Value::Int(i64::MIN)),
        ("uint", Value::Uint(u64::MAX)),
    ] {
        assert_eq!(spec.config.get(name), Some(&want), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_functions_failure_says_whose_it_is() {
    let all = every_function(channel().0);
    let why = call(&all, "fails", &[]).await.expect_err("it fails");
    let said = find_diagnostic(&why).expect("a diagnostic");
    assert_eq!(said.message, "bad argument");
    assert_eq!(said.stage, Stage::Eval);
    assert_eq!(said.plugin.as_deref(), Some("fixture"));

    let why = call(&all, "panics", &[]).await.expect_err("it panics");
    let why = format!("{why:#}");
    assert!(why.contains("a panic in a function"), "{why}");
    assert!(why.contains("fixture.panics"), "{why}");

    // The failure of another plugin's function, called by this plugin's function.
    let why = call(&all, "relays", &["x", "nothing"]).await;
    let why = format!("{:#}", why.expect_err("there is none"));
    assert!(why.contains("`x.nothing`"), "{why}");
    assert!(why.contains("available: begun, declares"), "{why}");
}

/// The plugin puts the error that it got into its own error, so its own error shows what it heard.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_does_not_hear_a_secret_in_the_error_of_a_function() {
    const SECRET: &str = "function-secret-0123456789";
    logs::add_log_redaction("functions", [SECRET]);
    let all = every_function_and(Hephs::Fails(SECRET));
    let why = call(&all, "relays", &["x", "begun"]).await;
    let why = format!("{:#}", why.expect_err("it fails"));
    assert!(!why.contains(SECRET), "{why}");
    assert!(why.ends_with("no access with [redacted]"), "{why}");
}

/// Two engines of one process load the same library. Once an engine is gone, the calls of its plugin fail,
/// and do not reach the functions of the other engine.
#[tokio::test(flavor = "multi_thread")]
async fn each_plugin_calls_the_functions_of_its_own_heph() {
    let hephs = ["one", "other"].map(|says| every_function_and(Hephs::Says(says)));
    let relays = hephs.each_ref().map(|all| {
        let relays = all.resolve("fixture", "relays");
        relays.expect("the plugin's function").func.clone()
    });
    let args = ["x", "begun"];
    for (relays, says) in relays.iter().zip(["one", "other"]) {
        let outcome = call_func(&**relays, &args).await.expect("an outcome");
        assert_eq!(outcome.value(), &Value::String(says.to_owned()));
    }
    let [one, other] = hephs;
    drop(one);
    let why = call_func(&*relays[0], &args).await.expect_err("no engine");
    let why = format!("{why:#}");
    assert!(
        why.contains("calling `heph.x.begun` from a plugin"),
        "{why}"
    );
    assert!(why.contains("is gone"), "{why}");
    let outcome = call_func(&*relays[1], &args).await.expect("an outcome");
    assert_eq!(outcome.value(), &Value::String("other".to_owned()));
    drop(other);
}

/// The registry holds the functions of the plugins, and so keeps an engine's plugins. If a call held the
/// registry, a call that never ends would keep all plugins.
#[tokio::test(flavor = "multi_thread")]
async fn a_function_at_work_does_not_keep_its_engine() {
    let (begun, heard) = channel();
    let all = every_function_and(Hephs::Never(Never(begun)));
    let relays = all.resolve("fixture", "relays").expect("a function");
    let relays = relays.func.clone();
    let calls = tokio::spawn(async move { call_func(&*relays, &["x", "begun"]).await });
    assert_eq!(heard.recv_timeout(LONG), Ok("begun"));
    assert_eq!(Arc::strong_count(&all), 1);
    calls.abort();
}

/// When a plugin's function drops its call of one of heph's functions, that function stops in heph.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_a_function_drops_ends_in_heph() {
    let (begun, heard) = channel();
    let all = every_function_and(Hephs::Never(Never(begun)));
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().to_str().expect("its path");
    let outcome = is_given_up(dir.path(), &heard, call(&all, "gives_up", &[path])).await;
    let outcome = outcome.expect("an outcome");
    assert_eq!(outcome.value(), &Value::String("gave up".to_owned()));
}

/// When heph drops the call, the plugin's function stops, and its values are dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_of_a_function_ends_it() {
    let (begun, begins) = channel();
    let all = every_function(begun);
    let file = tempfile::NamedTempFile::new().expect("a file");
    let path = file.path().to_str().expect("its path").to_owned();
    let calls = all.clone();
    let task = tokio::spawn(async move { call(&calls, "waits", &[&path]).await });
    let root = begins.recv_timeout(LONG).expect("it begins");
    assert_eq!(root, Path::new("/workspace"));
    task.abort();
    let written = || std::fs::read_to_string(file.path()).expect("the file");
    let ends = async {
        while written() != "end" {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(LONG, ends).await.expect("it ends");
}
