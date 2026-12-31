//! A credential can have a setting that its plugin's presenter does not list, or lists with another type.
//! Such a setting is refused before the credential is used, however the credential is declared.

use super::rewrites::{Counts, Uses};
use super::*;
use hengine::engine::engine::PluginDriver;
use hplugin_buildfile::pluginbuildfile;

/// An engine with the presenter `listens`, which lists the settings `realm`, `flag`, `number`, `texts` and
/// `one`. The workspace has the credential `//auth:made`, which the BUILD text `declared` declares, and
/// `//app:uses`, which uses it.
fn workspace(root: &Path, declared: &str) -> Arc<Engine> {
    let build = |package: &str, text: &str| {
        let dir = root.join(package);
        std::fs::create_dir_all(&dir).expect("a package");
        std::fs::write(dir.join("BUILD"), text).expect("a BUILD file");
    };
    build("auth", declared);
    build("app", r#"target(name = "uses", driver = "x.uses")"#);

    let mut engine = Engine::new(Config::for_tests(root)).expect("an engine");
    let loaded = load(&library(), &given("listens", root), Handle::current()).expect("a plugin");
    let listens = |_: &PluginInit| {
        Ok(PluginParts {
            presenters: loaded.presenters,
            ..PluginParts::default()
        })
    };
    engine.register_plugin("listens", listens).expect("listens");
    let x = |init: &PluginInit| {
        let files = pluginbuildfile::Provider::new(
            init.root.clone(),
            init.runtime.clone(),
            init.functions.clone(),
        );
        let drivers = pluginbuildfile::DriverSource::engine(init.drivers.clone());
        let driver = Uses {
            of: &["//auth:made"],
            run: Box::new(|_| async { Ok(()) }.boxed()),
        };
        Ok(PluginParts {
            provider: Some(Box::new(files.with_drivers(drivers))),
            drivers: vec![PluginDriver::Plain(Box::new(driver))],
            sources: vec![Arc::new(Counts::default())],
            ..PluginParts::default()
        })
    };
    engine.register_plugin("x", x).expect("heph's own half");
    Arc::new(engine)
}

/// Runs `//app:uses`. The error holds everything that heph reports about the failure.
async fn uses(engine: &Arc<Engine>) -> Result<(), String> {
    let addr = parse_addr("//app:uses").expect("an address");
    let state = engine.new_state();
    let all = ResultOptions::default();
    let run = engine
        .clone()
        .result_addr(state.clone(), &addr, OutputMatcher::All, &all);
    let ran = tokio::time::timeout(LONG, run).await.expect("it ends");
    ran.map(drop)
        .map_err(|why| format!("{why:#}: {:?}", state.take_failures()))
}

/// Asks heph for the declaration of `//auth:made`, without using the credential.
async fn declares(engine: &Arc<Engine>) -> Result<(), String> {
    let addr = parse_addr("//auth:made").expect("an address");
    let spec = engine.clone().get_spec(engine.new_state(), &addr).await;
    spec.map(drop).map_err(|why| format!("{why:#}"))
}

/// Whether heph accepts `setting` in an argument of a function of `heph.auth`.
async fn by_function(setting: &str) -> Result<(), String> {
    let root = hcore::fsutil::tempdir().expect("a workspace");
    let helper = format!(r#"{{"helper": {{"presenter": "listens", {setting}}}}}"#);
    let source = format!(r#"heph.auth.env("TOKEN", present = {helper})"#);
    let made =
        format!(r#"target(name = "made", driver = "auth.credential", sources = [{source}])"#);
    declares(&workspace(root.path(), &made)).await
}

/// Whether a use of the credential accepts `setting`, in a target that names the driver itself.
async fn by_target(setting: &str) -> Result<(), String> {
    let root = hcore::fsutil::tempdir().expect("a workspace");
    let source = r#"{"kind": "x.counts", "config": {"of": "lasting"}}"#;
    let present = format!(r#"{{"helper": {{"presenter": "listens", {setting}}}}}"#);
    let made = format!(
        r#"target(name = "made", driver = "auth.credential", sources = [{source}], present = {present})"#
    );
    let engine = workspace(root.path(), &made);
    let declared = declares(&engine).await;
    assert_eq!(declared, Ok(()), "{setting}: heph itself refuses it");
    uses(&engine).await
}

/// heph knows the settings from the presenter's declaration, and checks the arguments of the functions of
/// `heph.auth` against them. The error is then one of the BUILD file, and heph does not ask the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn a_function_takes_only_the_settings_that_a_presenter_lists() {
    for (setting, why) in [
        (r#""another": "x""#, "(`helper.another`: unknown field)"),
        (r#""realm": True"#, "(`helper.realm`: bool)"),
    ] {
        let said = by_function(setting).await.expect_err(setting);
        assert!(said.contains("argument `present`"), "{said}");
        assert!(said.contains(why), "{said}");
    }
}

/// heph does not check the settings of a target that names the driver itself. The SDK checks them before it
/// asks the presenter, so the author of this presenter needs no `check` for that.
#[tokio::test(flavor = "multi_thread")]
async fn a_presenter_refuses_a_setting_that_it_does_not_list() {
    for (setting, why) in [
        (
            r#""raelm": "made-up""#,
            "`helper.raelm` is not a setting of the presenter `listens` (did you mean `realm`?): \
             it takes `realm: string`, `flag: bool`, `number: int`, `texts: list[string]`, \
             `one: \"a\" | \"b\"`",
        ),
        (
            r#""one": "made-up""#,
            "`helper.one` has the wrong type for the presenter `listens`: expected \"a\" | \"b\", \
             got another string",
        ),
    ] {
        let said = by_target(setting).await.expect_err(setting);
        assert!(said.contains(why), "{said}");
        // The error names the credential, and never shows the value of the setting.
        assert!(said.contains("//auth:made"), "{said}");
        assert!(!said.contains("made-up"), "{said}");
    }
}

/// heph may ask which fields a presenter reads before it asks for the check. The author's code gets no
/// unchecked setting there either.
#[tokio::test(flavor = "multi_thread")]
async fn a_presenter_refuses_it_before_it_says_what_it_reads() {
    let root = hcore::fsutil::tempdir().expect("a workspace");
    let given = given("listens", root.path());
    let loaded = load(&library(), &given, Handle::current()).expect("a plugin");
    let [presenter] = &loaded.presenters[..] else {
        panic!("one presenter");
    };
    for (setting, why) in [
        (
            serde_json::json!({"one": "made-up"}),
            "`helper.one` has the wrong type for the presenter `listens`: expected \"a\" | \"b\", \
             got another string",
        ),
        (
            serde_json::json!({"raelm": "made-up"}),
            "`helper.raelm` is not a setting of the presenter `listens`",
        ),
    ] {
        let said = presenter.requires(&setting).await.expect_err("a refusal");
        let said = format!("{said:#}");
        assert!(said.contains(why), "{said}");
        assert!(!said.contains("made-up"), "{said}");
    }
    let reads = presenter.requires(&serde_json::json!({"one": "b"})).await;
    assert_eq!(reads.expect("its fields"), presenter.declaration().accepts);
}

/// heph's check of a function argument and the SDK's check of a target accept the same settings. A
/// presenter cannot declare a setting as required, so both accept a missing one.
#[tokio::test(flavor = "multi_thread")]
async fn a_function_and_a_target_take_the_same_settings() {
    for (setting, passes) in [
        ("", true),
        (r#""realm": """#, true),
        (r#""realm": "x", "flag": False, "number": -1"#, true),
        (r#""texts": []"#, true),
        (r#""texts": ["x", ""]"#, true),
        (r#""one": "b""#, true),
        (r#""Realm": "x""#, false),
        (r#""realm": "x", "another": None"#, false),
        (r#""realm": None"#, false),
        (r#""realm": 1"#, false),
        (r#""realm": {"x": "x"}"#, false),
        (r#""flag": 1"#, false),
        (r#""flag": "True""#, false),
        (r#""number": True"#, false),
        (r#""number": 1.0"#, false),
        (r#""texts": "x""#, false),
        (r#""texts": ["x", 1]"#, false),
        (r#""one": "c""#, false),
        (r#""one": ["a"]"#, false),
    ] {
        let (function, target) = (by_function(setting).await, by_target(setting).await);
        assert_eq!(function.is_ok(), passes, "{setting}: {function:?}");
        assert_eq!(target.is_ok(), passes, "{setting}: {target:?}");
    }
}
