//! A plugin's driver up to the run, through heph's own `ManagedDriver` trait. The driver is
//! `fixture/driver.rs`.

use super::*;
use hbuiltins::pluginstatictarget::{self, Target};
use hcore::diagnostic::Span;
use hcore::htvalue::signature::ParamType;
use hdriver_support::driver_managed::ManagedDriver;
use hengine::engine::engine::PluginDriver;
use hplugin::driver::sandbox::{Dep, Env, EnvValue, Sandbox, Tool};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{ApplyTransitiveRequest, ConfigRequest, ParseRequest, TargetAddr};
use hplugin::provider::{SpecSource, TargetSpec};
use serde_json::{Value as Json, json};

fn driver() -> Box<dyn ManagedDriver> {
    let mut loaded = loaded("drives").expect("a plugin");
    let (name, driver) = loaded.drivers.pop().expect("one driver");
    assert_eq!(name, "reads");
    driver
}

fn spec(addr: &str) -> TargetSpec {
    TargetSpec {
        addr: parse_addr(addr).expect("an address"),
        driver: "reads".to_owned(),
        config: Default::default(),
        labels: Vec::new(),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

async fn parse(
    driver: &dyn ManagedDriver,
    spec: TargetSpec,
    token: &StdCancellationToken,
) -> anyhow::Result<TargetDef> {
    let request = ParseRequest {
        request_id: "a request".to_owned(),
        target_spec: Arc::new(spec),
    };
    Ok(driver.parse(request, token).await?.target_def)
}

fn def(addr: &str, own: Json) -> TargetDef {
    TargetDef {
        addr: parse_addr(addr).expect("an address"),
        raw_def: Arc::new(own),
        ..Default::default()
    }
}

async fn apply(
    driver: &dyn ManagedDriver,
    target_def: TargetDef,
    sandbox: Sandbox,
    token: &StdCancellationToken,
) -> anyhow::Result<TargetDef> {
    let request = ApplyTransitiveRequest {
        request_id: "a request".to_owned(),
        target_def,
        sandbox,
    };
    Ok(driver.apply_transitive(request, token).await?.target_def)
}

/// What heph asks a driver before a run.
#[derive(Clone, Copy, Debug)]
enum Op {
    Parse,
    ApplyTransitive,
}

const OPS: [Op; 2] = [Op::Parse, Op::ApplyTransitive];

impl Op {
    fn stage(self) -> Stage {
        match self {
            Self::Parse => Stage::Parse,
            Self::ApplyTransitive => Stage::Link,
        }
    }

    /// Asks about `//a:{name}`, which writes what it does into `file`.
    async fn ask(
        self,
        driver: &dyn ManagedDriver,
        name: &str,
        file: &Path,
        token: &StdCancellationToken,
    ) -> anyhow::Result<TargetDef> {
        let addr = format!("//a:{name}");
        let file = file.display().to_string();
        match self {
            Self::Parse => {
                let mut spec = spec(&addr);
                spec.config.insert("file".to_owned(), Value::String(file));
                parse(driver, spec, token).await
            }
            Self::ApplyTransitive => {
                let def = def(&addr, json!({"file": file}));
                apply(driver, def, Sandbox::default(), token).await
            }
        }
    }

    /// The error of a call that nothing cancels.
    async fn failure(self, driver: &dyn ManagedDriver, name: &str) -> anyhow::Error {
        let token = StdCancellationToken::new();
        let asked = self.ask(driver, name, Path::new("unused"), &token);
        let answer = tokio::time::timeout(LONG, asked).await;
        answer.expect("it answers").err().expect("it fails")
    }
}

/// An empty file, which is deleted with the returned directory.
fn empty_file() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    std::fs::write(&file, "").expect("a file");
    (dir, file)
}

/// Waits until `file` ends with `text`.
pub(super) async fn until(file: &Path, text: &str) {
    let waits = async {
        while !std::fs::read_to_string(file)
            .expect("a file")
            .ends_with(text)
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(LONG, waits).await.expect(text);
}

/// heph can downcast a driver's error to its type. heph itself adds the stage and the plugin's name.
#[tokio::test(flavor = "multi_thread")]
async fn a_drivers_failure_keeps_its_type() {
    let driver = driver();
    for op in OPS {
        let why = op.failure(&*driver, "fails").await;
        let words = words_of("drives", &why);
        assert_eq!(words, "reading the options: no such option");

        let why = op.failure(&*driver, "is_diagnosed").await;
        let said = find_diagnostic(&why).expect("a diagnostic");
        assert_eq!(said.message, "bad option");
        assert_eq!(said.stage, op.stage());
        assert_eq!(said.plugin.as_deref(), Some("drives"));
        let words = words_of("drives", &why);
        assert!(words.starts_with("reading the options: "), "{words}");

        let why = op.failure(&*driver, "exits").await;
        assert_eq!(process_exit(&why), Some(Exit::Code(3)), "{op:?}");

        let why = op.failure(&*driver, "is_in_a_cycle").await;
        let cycle = why.downcast_ref::<CycleError>().expect("a cycle");
        let ring = parse_addr("//a:is_in_a_cycle").expect("an address");
        assert_eq!(cycle.path, [ring]);
    }
}

/// heph takes no def with a path out of the workspace, or with two meanings. The error names the plugin,
/// the driver, the call and the field.
#[tokio::test(flavor = "multi_thread")]
async fn a_def_that_heph_does_not_take_is_refused() {
    let driver = driver();
    let path = r#"is "../a", and it is relative and stays in the workspace"#;
    let group = "and a group has at most 128 bytes and no zero byte";
    let long = "g".repeat(129);
    let refused = [
        (
            "output_escapes",
            format!("outputs[0]: Output.paths[0]: Path.file_path {path}"),
        ),
        (
            "output_group_is_a_path",
            r#"outputs[0]: Output.group is "a/b", and a group that heph collects has no `/`"#
                .to_owned(),
        ),
        (
            "output_group_is_there_twice",
            r#"outputs has "g" twice"#.to_owned(),
        ),
        (
            "failure_escapes",
            format!("failure_outputs[0]: FailureOutput.paths[0]: PathContent.file_path {path}"),
        ),
        (
            "failure_group_is_a_path",
            r#"failure_outputs[1]: FailureOutput.group is "a/b", and a group of what a failure keeps has no `/`"#
                .to_owned(),
        ),
        (
            "failure_group_has_a_zero_byte",
            format!(r#"failure_outputs[0]: FailureOutput.group is "a\0", {group}"#),
        ),
        (
            "failure_group_is_too_long",
            format!("failure_outputs[0]: FailureOutput.group is {long:?}, {group}"),
        ),
        (
            "failure_group_is_there_twice",
            r#"failure_outputs has "" twice"#.to_owned(),
        ),
    ];
    for (op, asked) in OPS.into_iter().zip(["parse", "apply_transitive"]) {
        for (name, why) in &refused {
            let said = op.failure(&*driver, name).await;
            let expected = format!(
                "driver `reads` answered `{asked}` with what heph does not take: the def of \
                 //a:{name}: TargetDef.{why}"
            );
            let said = format!("{said:#}");
            assert_eq!(without_name("drives", "plugin `drives`: ", &said), expected);
        }
        let said = op.failure(&*driver, "is_another_target").await;
        let expected = format!(
            "driver `reads` answered `{asked}` with what heph does not take: TargetDef.addr is \
             //a:another, and heph asked for //a:is_another_target"
        );
        let said = format!("{said:#}");
        assert_eq!(without_name("drives", "plugin `drives`: ", &said), expected);
        let token = StdCancellationToken::new();
        let taken = op.ask(&*driver, "groups_are_fine", Path::new("unused"), &token);
        let taken = taken.await.expect("a def");
        assert_eq!((taken.outputs.len(), taken.failure_outputs.len()), (2, 3));
    }
}

/// The engine sees which runner target a plugin's def runs in, and what that target is keyed on. It refuses
/// a runner that is keyed on its inputs before anything runs, also when the runner is behind a group.
#[tokio::test(flavor = "multi_thread")]
async fn hashin_runner_is_refused() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let mut engine = Engine::new(Config::for_tests(dir.path())).expect("an engine");
    let target = |name: &str| Target {
        addr: format!("//a:{name}"),
        driver: "drives.reads".to_owned(),
        ..Default::default()
    };
    let members = Value::List(vec![Value::String("//a:environment".to_owned())]);
    let group = Target {
        driver: "group".to_owned(),
        raw_config: [("deps".to_owned(), members)].into(),
        ..target("environments")
    };
    let targets = ["runs_in_it", "runs_in_a_group", "environment"].map(target);
    let targets = targets.into_iter().chain([group]).collect();
    let targets = pluginstatictarget::Provider::new(targets).expect("targets");
    let driver = driver();
    let parts = |_: &PluginInit| {
        Ok(PluginParts {
            provider: Some(Box::new(targets)),
            drivers: vec![PluginDriver::Managed(driver)],
            ..PluginParts::default()
        })
    };
    engine.register_plugin("drives", parts).expect("a plugin");
    let engine = Arc::new(engine);
    for (name, runner) in [
        ("runs_in_it", r#""//a:environment" has"#),
        (
            "runs_in_a_group",
            r#""//a:environments" is a group of "//a:environment", which has"#,
        ),
    ] {
        let what = parse_addr(&format!("//a:{name}")).expect("an address");
        let all = ResultOptions::default();
        let state = engine.new_state();
        let result = engine
            .clone()
            .result_addr(state, &what, OutputMatcher::All, &all);
        let result = tokio::time::timeout(LONG, result).await;
        let why = result.expect("it does not hang").err().expect("a refusal");
        let says = format!(r#"//a:{name}: runner {runner} `cache.key_on = "inputs"`"#);
        assert!(format!("{why:#}").contains(&says), "{why:#}");
    }
}

/// When heph cancels a call.
#[derive(Clone, Copy, Debug)]
enum When {
    Before,
    /// From another task, which yields this many times first. The call may then be before the plugin, on
    /// its way there, or in it.
    During(u32),
    /// Once the driver waits for the cancel.
    Waiting,
}

/// Whenever heph cancels a call, the driver hears of the cancel, and whether a timeout caused it. heph gets
/// the driver's own answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_reaches_a_driver() {
    let driver = driver();
    let whens = [0, 1, 10, 100, 1000].map(When::During);
    let whens = [When::Before, When::Waiting].into_iter().chain(whens);
    for (when, op, timed_out) in whens.flat_map(|when| {
        OPS.into_iter()
            .flat_map(move |op| [(when, op, false), (when, op, true)])
    }) {
        let (_dir, file) = empty_file();
        let token = StdCancellationToken::new();
        let stop = move |token: &StdCancellationToken| match timed_out {
            true => token.cancel_timed_out(),
            false => token.cancel(),
        };
        let asked = op.ask(&*driver, "stops", &file, &token);
        let answer = async {
            match when {
                When::Before => {
                    stop(&token);
                    asked.await
                }
                When::During(turns) => {
                    let other = token.clone();
                    let stops = tokio::spawn(async move {
                        for _ in 0..turns {
                            tokio::task::yield_now().await;
                        }
                        stop(&other);
                    });
                    let answer = asked.await;
                    stops.await.expect("it is cancelled");
                    answer
                }
                When::Waiting => {
                    let told = async {
                        until(&file, "begun").await;
                        stop(&token);
                    };
                    futures::join!(asked, told).0
                }
            }
        };
        let answer = tokio::time::timeout(LONG, answer).await;
        let answer = answer.unwrap_or_else(|_| panic!("{op:?} never hears of it: {when:?}"));
        let why = answer.err().expect("it stops with an error");
        assert!(is_cancelled(&why), "{op:?} {when:?}: {why:#}");
        assert_eq!(why.to_string(), format!("timed out: {timed_out}"));
    }
}

/// When heph drops a call, the driver's future for it is dropped in the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_ends_in_the_driver() {
    let driver = driver();
    let token = StdCancellationToken::new();
    for op in OPS {
        let (_dir, file) = empty_file();
        let call = op.ask(&*driver, "ticks", &file, &token);
        let begun = until(&file, "begun");
        tokio::select! {
            _ = call => panic!("{op:?} never ends"),
            () = begun => {}
        }
        until(&file, "begun dropped").await;
    }
}

/// When heph drops a call, the call's token is cancelled, so that tasks which the call has spawned hear of
/// it. The call itself does not go on: it ends at its next await, even if it awaits this same token.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_is_not_told_so_itself() {
    let driver = driver();
    let token = StdCancellationToken::new();
    let does = [
        (
            "looks_at_its_token",
            "begun, sees it, dropped, and what is beside it is told",
        ),
        ("blocks_on_its_token", "begun, told, dropped"),
    ];
    for (op, (name, all)) in OPS.into_iter().flat_map(|op| does.map(|does| (op, does))) {
        let (_dir, file) = empty_file();
        let call = op.ask(&*driver, name, &file, &token);
        tokio::select! {
            _ = call => panic!("{op:?}: {name} never ends"),
            () = until(&file, "begun") => {}
        }
        until(&file, all).await;
    }
}

/// The error has the panic's text, and names the plugin and the driver. The next call works.
#[tokio::test(flavor = "multi_thread")]
async fn a_drivers_panic_is_an_error() {
    let driver = driver();
    let token = StdCancellationToken::new();
    for (op, during) in OPS.into_iter().zip(["parse", "apply_transitive"]) {
        let why = op.failure(&*driver, "panics").await;
        let why = words_of("drives", &why);
        let says = format!(
            "plugin `drives` panicked in driver `drives.reads` during {during}(//a:panics): \
             a panic in a driver"
        );
        assert!(why.starts_with(&says), "{why}");
        let next = op.ask(&*driver, "t", Path::new("unused"), &token).await;
        next.expect("a def");
    }
}

/// A def reaches the driver as the driver wrote it, with what the target's dependencies pass on. What
/// the driver leaves alone comes back as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_def_takes_what_dependencies_pass_on() {
    let driver = driver();
    let of = |addr: &str| TargetAddr {
        r#ref: parse_addr(addr).expect("an address"),
        ..Default::default()
    };
    let mut handed = Sandbox::default();
    handed.push_tool(Tool {
        r#ref: of("//a:tool"),
        group: "g".to_owned(),
        hash: true,
        id: "i".to_owned(),
    });
    handed.push_dep(Dep {
        r#ref: of("//a:dep"),
        ..Default::default()
    });
    let passed = Env {
        value: EnvValue::Pass,
        hash: true,
        append: false,
        append_prefix: String::new(),
    };
    handed.env.insert("HOME".to_owned(), passed);
    let (tools, deps) = (json!(handed.parts().tools), json!(handed.parts().deps));

    let before = TargetDef {
        labels: vec!["l".to_owned()],
        hash: vec![0, 255],
        ..def("//a:t", json!({"kept": 1}))
    };
    let token = StdCancellationToken::new();
    let after = apply(&*driver, before, handed, &token)
        .await
        .expect("a def");
    assert_eq!(after.addr.to_string(), "//a:t");
    assert_eq!(
        (after.labels, after.hash),
        (vec!["l".to_owned()], vec![0, 255])
    );
    let saw = serde_json::to_value(&*after.raw_def).expect("JSON");
    let expected = json!({
        "request": "a request", "thread": "heph-plugin-worker", "tools": tools, "deps": deps,
        "env": ["HOME"], "own": {"kept": 1},
    });
    assert_eq!(saw, expected);
}

/// This driver keeps the trait's defaults, as most drivers do. The user then sees the log of its targets
/// as they run.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_that_says_nothing_streams_its_log() {
    let loaded = loaded("makes").expect("a plugin");
    let mut drivers = loaded.drivers.iter();
    let (_, takes) = drivers.find(|(name, _)| name == "takes").expect("a driver");
    assert!(takes.streams_log());
    assert!(!takes.arms_run_clock());
    assert!(!takes.forwards_transitive());
}

/// heph gets what the plugin says of the driver, and the def that the driver makes of a spec. The driver
/// runs on one of the plugin's own threads, and does not hear where the target was declared.
#[tokio::test(flavor = "multi_thread")]
async fn a_def_comes_out_of_a_library() {
    let driver = driver();
    assert_eq!(
        driver.config(ConfigRequest {}).expect("its name").name,
        "reads"
    );
    // Otherwise heph would ask the driver for the `--shell` of its targets, which it cannot run.
    assert!(!driver.supports_shell());
    assert!(!driver.streams_log());
    assert!(driver.arms_run_clock());
    assert!(driver.forwards_transitive());
    let schema = driver.schema();
    let [file] = &*schema.fields else {
        panic!("one option");
    };
    assert_eq!(
        (&*file.name, file.required, file.deferred),
        ("file", false, true)
    );
    assert_eq!(file.ty, ParamType::String);

    let call = Span {
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 9,
    };
    let source = SpecSource::checked("a/BUILD".into(), call).expect("a source");
    let declared = TargetSpec {
        source: Some(source),
        ..spec("//a:t")
    };
    let token = StdCancellationToken::new();
    let def = parse(&*driver, declared, &token).await.expect("a def");
    assert_eq!(def.addr.to_string(), "//a:t");
    let saw = serde_json::to_value(&*def.raw_def).expect("JSON");
    let expected: Json = json!({
        "request": "a request", "thread": "heph-plugin-worker", "declared_at": false,
    });
    assert_eq!(saw, expected);
}
