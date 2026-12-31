//! A run gets only the exec runner its target declared.
//!
//! The runner a command runs inside moves the target's cache key through one
//! thing alone: the `Runner` input its driver declares. A driver that asks for
//! another runner at run builds something no key describes, so the engine
//! refuses it, for a builtin driver (`local`) and for one behind the plugin
//! interface that a library's driver crosses (`protocol`) alike.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::artifact_string;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::{Input, InputOrigin};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse, TargetAddr,
};
use plugin_testkit::Plugin;
use std::sync::Arc;
use std::time::Duration;

/// What a [`Declares`] driver does to the runner input that bash declared.
#[derive(Clone, Copy)]
enum Declared {
    /// Leaves it as it is.
    Runner,
    /// Leaves it as it is, and asks for `//p:other`.
    Other,
    /// Drops it.
    Nothing,
    /// Declares it as one of the target's `deps`.
    Dep,
    /// Leaves it out of the key.
    Unhashed,
}

/// Parses as bash, then changes the input for the target's `runner`. Its run
/// still asks for that runner, or for [`Declared::Other`]'s. That address is its
/// whole def, a `String` so that it can cross the plugin interface.
struct Declares {
    bash: heph::pluginexec::Driver,
    name: String,
    declared: Declared,
}

#[async_trait::async_trait]
impl ManagedDriver for Declares {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: self.name.clone(),
        })
    }
    fn schema(&self) -> DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let mut res = ManagedDriver::parse(&self.bash, req, ctoken).await?;
        let is_runner = |i: &Input| i.origin == InputOrigin::Runner;
        let inputs = &mut res.target_def.inputs;
        let asks = inputs.iter().find(|i| is_runner(i));
        let asks = asks.map_or_else(String::new, |i| i.r#ref.to_string());
        res.target_def.raw_def = Arc::new(asks);
        match self.declared {
            Declared::Runner => {}
            Declared::Other => res.target_def.raw_def = Arc::new("//p:other".to_string()),
            Declared::Nothing => inputs.retain(|i| !is_runner(i)),
            Declared::Dep => inputs
                .iter_mut()
                .filter(|i| is_runner(i))
                .for_each(|i| i.origin = InputOrigin::Deps),
            Declared::Unhashed => inputs
                .iter_mut()
                .filter(|i| is_runner(i))
                .for_each(|i| i.hashed = false),
        }
        Ok(res)
    }
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }
    /// Asks for the runner, and always fails: with the refusal, or with what
    /// the command saw when it ran.
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        use hproc::proc_exec::{Spec, StdioSpec};
        let runner = req.request.target.def_de::<String>();
        let runner = TargetAddr::parse(runner, &hmodel::htpkg::PkgBuf::from(""))?;
        let spec = Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo $XR_MARK".into()],
            env: Vec::new(),
            cwd: req.sandbox_pkg_dir,
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Piped,
            stderr: StdioSpec::Null,
            setsid: false,
            ctty: false,
        };
        let asked = hexecrunner::RunnerRef::target(req.request.run_id, &runner);
        let out = hexecrunner::output(asked, spec, ctoken).await?;
        let mark = String::from_utf8_lossy(&out.stdout);
        anyhow::bail!("ran under the runner {:?}", mark.trim())
    }
}

/// The ones that are refused.
const KINDS: [(&str, Declared); 4] = [
    ("other", Declared::Other),
    ("nothing", Declared::Nothing),
    ("dep", Declared::Dep),
    ("unhashed", Declared::Unhashed),
];
const SEAMS: [&str; 2] = ["local", "protocol"];

/// A workspace with bash and, for each of [`SEAMS`], a `runner_<seam>` driver
/// and a `<kind>_<seam>` one for each of [`KINDS`].
fn workspace() -> anyhow::Result<htestkit::Workspace> {
    let bash = || heph::pluginexec::Driver::new_bash().with_host_path();
    let mut ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(bash()));
    for (kind, declared) in [("runner", Declared::Runner)].into_iter().chain(KINDS) {
        for seam in SEAMS {
            let name = format!("{kind}_{seam}");
            let driver = Declares {
                bash: bash(),
                name: name.clone(),
                declared,
            };
            ws = match seam {
                "local" => ws.with_managed_driver(Box::new(driver)),
                "protocol" => {
                    // The driver has the plugin's name, so it is reached as the plugin.
                    let name: &'static str = name.leak();
                    ws.with_plugin(name, move |init| {
                        plugin_testkit::parts(name, &init.root, &init.home, move |_| {
                            Ok(Plugin::new().driver(Arc::new(driver)))
                        })
                    })
                }
                _ => anyhow::bail!("no driver is made for {seam}"),
            };
        }
    }
    ws.build()
}

/// A wrap runner that puts `XR_MARK=<mark>` into what it runs. `deps` is
/// built first.
fn runner(name: &str, mark: &str, deps: &str) -> String {
    format!(
        r#"
target(
    name = "{name}",
    driver = "bash",
    deps = [{deps}],
    run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-{mark}", "runner": "wrap", "config": {{"env": {{"XR_MARK": "{mark}"}}}}}}
JSON""",
    out = "runner.json",
)
"#
    )
}

fn consumer(name: &str, driver: &str, runner: &str) -> String {
    format!(
        r#"
target(
    name = "{name}",
    driver = "{driver}",
    run = "echo \"$XR_MARK\" > $OUT",
    out = "result.txt",
    runner = "{runner}",
)
"#
    )
}

/// The failure of `addr`, or, when it ran or hung, what it did instead.
async fn outcome(ws: &htestkit::Workspace, addr: &str) -> String {
    match tokio::time::timeout(Duration::from_secs(20), ws.run(addr)).await {
        Err(_elapsed) => format!("{addr} hung"),
        Ok(Ok(res)) => format!("{addr} ran, and wrote {:?}", artifact_string(&res)),
        Ok(Err(e)) => format!("{e:#}"),
    }
}

/// Fail with every outcome that lacks one of the texts wanted of it.
fn assert_all(outcomes: Vec<(String, Vec<String>)>) {
    let wrong: Vec<String> = outcomes
        .into_iter()
        .filter(|(got, want)| !want.iter().all(|w| got.contains(w)))
        .map(|(got, want)| format!("want {want:?} in:\n  {got}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The runner a target declares is what the same driver's command runs in.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_runner_is_run_in() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = runner("r", "one", "");
    for seam in SEAMS {
        let name = format!("runner_{seam}");
        build.push_str(&consumer(&name, &name, "//p:r"));
    }
    ws.write_build_file("p", &build);

    let mut outcomes = Vec::new();
    for seam in SEAMS {
        outcomes.push((
            outcome(&ws, &format!("//p:runner_{seam}")).await,
            vec!["ran under the runner \"one\"".to_string()],
        ));
    }
    assert_all(outcomes);
    Ok(())
}

/// A runner the target does not declare as its runner, or declares outside its
/// key, is refused: an edit to it would leave the target's old output cached.
/// The error names the target, the driver, the runner and the runners the
/// target has.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_outside_the_key_is_refused() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = runner("r", "one", "") + &runner("other", "two", "");
    for (kind, _) in KINDS {
        for seam in SEAMS {
            let name = format!("{kind}_{seam}");
            build.push_str(&consumer(&name, &name, "//p:r"));
        }
    }
    ws.write_build_file("p", &build);

    let mut outcomes = Vec::new();
    for (kind, _) in KINDS {
        for seam in SEAMS {
            let name = format!("{kind}_{seam}");
            let asked = |runner: &str| match seam {
                // Refused where the plugin interface ends in heph, which names an input.
                "protocol" => format!(
                    "//p:{name}: driver `{name}` asked to run in the runner input \"{runner}\""
                ),
                _ => format!("//p:{name}: driver \"{name}\" asked to run in the runner {runner}"),
            };
            let want = match (kind, seam) {
                ("other", "protocol") => vec![
                    asked("//p:other"),
                    "and its runner inputs are ".to_string(),
                    " (//p:r).".to_string(),
                ],
                ("other", _) => vec![asked("//p:other"), "it declares //p:r.".to_string()],
                // Refused before it can ask: the plugin interface has no unhashed runner.
                ("unhashed", "protocol") => vec![
                    format!("//p:{name}: {name} parse: "),
                    "the input //p:r: Input.role is RUNNER, which has `hashed` true".to_string(),
                ],
                ("unhashed", _) => {
                    vec![asked("//p:r"), "it declares //p:r (not hashed)".to_string()]
                }
                _ => vec![asked("//p:r"), "it declares no runner".to_string()],
            };
            outcomes.push((outcome(&ws, &format!("//p:{name}")).await, want));
        }
    }
    assert_all(outcomes);
    Ok(())
}

/// An undeclared runner that is built from the target asking for it would wait
/// on that target for ever: no edge records that the target waits on it.
#[tokio::test(flavor = "multi_thread")]
async fn an_undeclared_runner_built_from_its_consumer_is_refused() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut outcomes = Vec::new();
    for seam in SEAMS {
        let name = format!("nothing_{seam}");
        let mut build = runner("r", "one", &format!("\"//{seam}:c\""));
        build.push_str(&consumer("c", &name, &format!("//{seam}:r")));
        ws.write_build_file(seam, &build);
        outcomes.push((
            outcome(&ws, &format!("//{seam}:c")).await,
            vec!["it declares no runner".to_string()],
        ));
    }
    assert_all(outcomes);
    Ok(())
}

/// A declared runner may be a group: the target's input is the group, and the
/// member's output is what its key covers.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_reached_through_a_group_works() -> anyhow::Result<()> {
    let ws = crate::common::Workspace::new();
    for mark in ["one", "two"] {
        let mut build = runner("r", mark, "");
        build.push_str("target(name = \"g\", driver = \"group\", deps = [\"//p:r\"])\n");
        build.push_str(&consumer("c", "bash", "//p:g"));
        ws.write_build_file("p", &build);
        let engine = ws.reopen()?;
        let out = crate::common::run_drain(&engine, "//p:c").await;
        assert_eq!(out.trim(), mark);
    }
    Ok(())
}

/// A sign-in command belongs to no target's run, and still gets the runner its
/// credential's source names.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_command_runs_under_its_sources_runner() -> anyhow::Result<()> {
    let ws = crate::common::Workspace::new();
    let seen = htestkit::root(&ws).join("seen");
    let mut build = runner("r", "one", "");
    build.push_str(&format!(
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "exit 1"], runner = "//p:r",
                                 login = [["/bin/sh", "-c", "echo $XR_MARK > '{}'"]],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
        seen.display(),
    ));
    ws.write_build_file("p", &build);

    let addr = heph::htaddr::parse_addr("//p:c")?;
    let rs = ws.engine.new_state();
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(&rs), &addr)
        .await?;
    let def = heph::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.first().expect("one source");
    let argv = heph::engine::credential::source_login(source)
        .first()
        .expect("one login")
        .clone();
    let login = ws.engine.run_login(&rs, &addr, source, &argv);
    let status = tokio::time::timeout(Duration::from_secs(60), login).await??;
    assert!(status.success(), "{status}");
    assert_eq!(std::fs::read_to_string(&seen)?.trim(), "one");
    crate::common::drain(rs).await;
    Ok(())
}
