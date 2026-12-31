//! An engine builds targets with a plugin's driver, `fixture/makes.rs`.

use super::runs::{LISTENING, lines_of, until};
use super::*;
use hcore::hartifactcontent::WalkEntryKind;
use hcore::hasync::Cancellable;
use hengine::engine::engine::PluginDriver;
use hengine::engine::plugin_host::ComponentKind;
use hengine::engine::{InteractiveInner, InteractiveWrapper, TerminalUse};
use hexecrunner::registry::ExecRunner;
use hplugin::driver::sandbox::{Env, EnvValue};
use hplugin::provider::{
    ConfigRequest, ConfigResponse, ListPackageResponse, ProbeRequest, ProbeResponse, Provider,
    TargetSpec,
};
use plugin_abi::feature::Feature;
use plugin_runtime::load::why_off;
use std::io::Read as _;

/// Notified when heph asks for the target `is_broken`, which only one test does.
static ASKED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The targets of a workspace.
struct Specs(Vec<TargetSpec>);

type Listed<'a, T> =
    BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>>;

impl Provider for Specs {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = "specs".to_owned();
        Ok(ConfigResponse { name })
    }

    fn list<'a>(
        &'a self,
        _: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> Listed<'a, ListResponse> {
        async { anyhow::bail!("nobody lists them") }.boxed()
    }

    fn list_packages<'a>(
        &'a self,
        _: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> Listed<'a, ListPackageResponse> {
        async { anyhow::bail!("nobody lists them") }.boxed()
    }

    fn get<'a>(
        &'a self,
        request: GetRequest,
        token: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        // This target turns out broken only once the build is being stopped.
        if request.addr.name == "is_broken" {
            return async {
                ASKED.notify_one();
                token.cancelled().await;
                Err(GetError::Other(anyhow::anyhow!("it is broken")))
            }
            .boxed();
        }
        let found = self.0.iter().find(|spec| spec.addr == request.addr);
        let found = found.cloned().map(|target_spec| GetResponse {
            meta: super::entered::meta(&target_spec),
            target_spec,
        });
        async move { found.ok_or(GetError::NotFound) }.boxed()
    }

    fn probe<'a>(
        &'a self,
        _: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        async { Ok(ProbeResponse { states: Vec::new() }) }.boxed()
    }
}

pub(super) fn target(addr: &str, options: &[(&str, &str)]) -> TargetSpec {
    let options = options.iter();
    TargetSpec {
        addr: parse_addr(addr).expect("an address"),
        driver: "makes".to_owned(),
        config: options
            .map(|(name, text)| ((*name).to_owned(), Value::String((*text).to_owned())))
            .collect(),
        ..Default::default()
    }
}

/// The provider of these targets.
pub(super) fn provides(targets: Vec<TargetSpec>) -> PluginParts {
    PluginParts {
        provider: Some(Box::new(Specs(targets))),
        ..PluginParts::default()
    }
}

/// An engine over the workspace in `root`. It keeps what an earlier engine left in the cache there.
pub(super) fn engine(root: &Path, targets: Vec<TargetSpec>) -> Arc<Engine> {
    Arc::new(built(root, targets, &["makes"], Vec::new(), ""))
}

/// [`engine`] for targets that have an exec runner, with these plugins and with runners of heph's own.
pub(super) fn engine_with(
    root: &Path,
    targets: Vec<TargetSpec>,
    plugins: &[&str],
    own: Vec<Arc<dyn ExecRunner>>,
) -> Arc<Engine> {
    let engine = Arc::new(built(root, targets, plugins, own, ""));
    engine.install_exec_runner_host();
    engine
}

/// [`engine_with`] these plugins, in a heph that holds back the features `without`.
pub(super) fn engine_without(
    root: &Path,
    targets: Vec<TargetSpec>,
    plugins: &[&str],
    without: &str,
) -> Arc<Engine> {
    let engine = Arc::new(built(root, targets, plugins, Vec::new(), without));
    engine.install_exec_runner_host();
    engine
}

fn built(
    root: &Path,
    targets: Vec<TargetSpec>,
    plugins: &[&str],
    own: Vec<Arc<dyn ExecRunner>>,
    without: &str,
) -> Engine {
    let config = Config::for_tests(root);
    let [ran, heard] = ["ran", "heard"].map(|file| root.join(file));
    built_in(config, [&ran, &heard], targets, plugins, own, without)
}

/// The kind of component that `feature` is.
fn kind_of(feature: &Feature) -> ComponentKind {
    let kind = match feature.name {
        "credential_presenter" => "presenters".to_owned(),
        "credential_source" => "sources".to_owned(),
        name => format!("{name}s"),
    };
    ComponentKind::from_key(&kind).expect("a kind that the engine knows")
}

/// An engine with every component of the plugins. The option `file` of a plugin is `ran`, and `heard` for
/// the plugin `hooks`.
pub(super) fn built_in(
    config: Config,
    [ran, heard]: [&Path; 2],
    targets: Vec<TargetSpec>,
    plugins: &[&str],
    own: Vec<Arc<dyn ExecRunner>>,
    without: &str,
) -> Engine {
    let mut engine = Engine::new(config).expect("an engine");
    let specs = |_: &PluginInit| Ok(provides(targets));
    engine.register_plugin("specs", specs).expect("the targets");
    for name in plugins {
        let home = tempfile::tempdir().expect("heph's home");
        let mut given = given(name, home.path());
        given.switches = super::features::without(without).expect("switches");
        let file = if *name == "hooks" { heard } else { ran };
        let file = file.display().to_string();
        given.options.insert("file".to_owned(), file.into());
        // Every field by its name, so that a new kind of component does not compile until it is handled here.
        let Loaded {
            provider,
            drivers,
            functions,
            hooks,
            runners,
            presenters,
            credentials,
            sources,
            cache_backends,
            hosts: _,
            off,
            connection,
            hold,
        } = load(&library(), &given, Handle::current()).expect("a plugin");
        let drivers = drivers.into_iter();
        let drivers = drivers.map(|(_, driver)| PluginDriver::Managed(driver));
        // The engine has no `ComponentKind` for a plugin's hosts, so there is nothing to say of them.
        let off = off
            .into_iter()
            .filter(|(kind, _)| kind.name != plugin_abi::protocol::features::HOST.name);
        let left_out = off.map(|(kind, why)| (kind_of(kind), why_off(kind, why)));
        let parts = |_: &PluginInit| {
            Ok(PluginParts {
                provider: provider.map(|provider| Box::new(provider) as Box<dyn Provider>),
                drivers: drivers.collect(),
                functions,
                hooks: hooks.into_iter().map(|(_, hook)| hook).collect(),
                runners,
                presenters,
                credential_decl: credentials,
                sources,
                cache_backends,
                hosts: Vec::new(),
                holds: vec![Arc::new(hold)],
                left_out: left_out.collect(),
                connections: connection
                    .map(|connection| ("core.native".to_owned(), connection))
                    .into_iter()
                    .collect(),
            })
        };
        engine.register_plugin(name, parts).expect("a plugin");
    }
    let parts = |_: &PluginInit| {
        Ok(PluginParts {
            runners: own,
            ..PluginParts::default()
        })
    };
    engine.register_plugin("own", parts).expect("a plugin");
    engine
}

/// A plugin skips the same paths in its walks as heph does: those that the engine always skips, and those
/// that the user has in `fs.skip`.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_plugin_is_told_the_engines_skips() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let mut config = Config::for_tests(dir.path());
    config.fs_skip = ["vendor", "**/node_modules/**", "./gen/*.go"]
        .map(str::to_owned)
        .into();
    let engine = Engine::new(config).expect("an engine");
    let given = Load {
        skip_dirs: engine.skip_dirs(),
        skip_globs: engine.skip_globs(),
        ..given("fixture", dir.path())
    };
    let provider = load(&library(), &given, Handle::current()).expect("a plugin");
    let found = get(&only(provider), "//a:built_from").await;
    let found = found.expect("a target");
    let found: serde_yaml::Value =
        serde_yaml::from_str(says(&found).expect("its text")).expect("YAML");
    let yaml = |value: &[String]| serde_yaml::to_value(value).expect("YAML");

    let vendor = dir.path().join("vendor").display().to_string();
    let dirs = found[4].as_sequence().expect("a list");
    assert!(dirs.contains(&vendor.into()), "{dirs:?}");
    let globs = ["**/.git/**", "**/node_modules/**", "gen/*.go"].map(str::to_owned);
    assert_eq!(found[6], yaml(&globs));
}

/// The text of all files that `addr` outputs.
pub(super) async fn made(engine: Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = parse_addr(addr).expect("an address");
    let state = engine.new_state();
    let all = ResultOptions::default();
    let result = engine.result_addr(state, &addr, OutputMatcher::All, &all);
    let result = tokio::time::timeout(LONG, result).await;
    let result = result.expect("it does not hang")?;
    let mut text = String::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            if let WalkEntryKind::File { mut data, .. } = entry?.kind {
                data.read_to_string(&mut text)?;
            }
        }
    }
    Ok(text)
}

/// The plugin sends no hash with an output. A dependent runs again when that output has changed. It does
/// not when the dep ran again and made the same output.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_an_output_without_a_hash_decides_a_dependents_key() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    let file = ran.to_str().expect("a path");
    for (says, keyed_by, runs, makes) in [
        ("x", "1", "dep user ", "user: x"),
        ("x", "1", "", "user: x"),
        ("x", "2", "dep ", "user: x"),
        ("y", "2", "dep user ", "user: y"),
    ] {
        std::fs::write(&ran, "").expect("a file");
        let dep = [("says", says), ("keyed_by", keyed_by), ("file", file)];
        let user = [("says", "user: "), ("needs", "//a:dep"), ("file", file)];
        let targets = vec![target("//a:dep", &dep), target("//a:user", &user)];
        let made = made(engine(dir.path(), targets), "//a:user").await;
        let at = format!("{says} {keyed_by}");
        assert_eq!(made.expect("a build"), makes, "{at}");
        let ran = std::fs::read_to_string(&ran).expect("a file");
        assert_eq!(ran, runs, "{at}");
    }
}

/// Two paths in a plugin's archive that differ only in case are one file on a Mac, and the target fails
/// there. On Linux they are two files.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_an_archive_with_two_names_of_one_file_is_refused() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let packs = |at| {
        let packs = [("says", "x "), ("at", at), ("file", file)];
        made(engine(dir.path(), vec![target("//a:t", &packs)]), "//a:t")
    };
    for (at, both) in [
        ("a/A.h a/b a/a.h", "a/A.h and a/a.h"),
        ("a/D/x a/d/y", "a/D and a/d"),
    ] {
        let made = packs(at).await;
        if !hcore::case_clash::refused_here() {
            // Both arrive, as two paths of the output.
            let made = made.expect("two files on Linux");
            assert_eq!(
                made.matches("x a/").count(),
                at.split(' ').count(),
                "{made}"
            );
            continue;
        }
        let why = made.expect_err("a refusal");
        let says = format!("the unnamed output group holds {both}, which are one name");
        assert!(format!("{why:#}").contains(&says), "{why:#}");
    }
    let made = packs("a/D/x a/D/y").await.expect("two files everywhere");
    assert_eq!(made, "x a/D/x;x a/D/y;");
}

/// On a Mac, an output that differs from an input only in case would be the same file, so heph does not run
/// the target. On Linux the target writes a second file.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_an_output_that_is_an_input_is_refused_on_a_mac() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    let file = ran.to_str().expect("a path");
    let on_a_mac = hcore::case_clash::refused_here();
    for (at, refused) in [("a/readme", on_a_mac), ("a/README.txt", false)] {
        std::fs::write(&ran, "").expect("a file");
        let dep = [("says", "x"), ("at", "a/README"), ("file", file)];
        let user = [
            ("says", "u"),
            ("needs", "//a:dep"),
            ("at", at),
            ("file", file),
        ];
        let targets = vec![target("//a:dep", &dep), target("//a:user", &user)];
        let made = made(engine(dir.path(), targets), "//a:user").await;
        let ran = std::fs::read_to_string(&ran).expect("a file");
        assert_eq!(ran.contains("user"), !refused, "{at}: {ran}");
        let says = made.err().map(|err| format!("{err:#}"));
        assert_eq!(says.is_some(), refused, "{at}: {says:?}");
        let want = "holds a/README of //a:dep, an input, and a/readme of its outputs";
        assert!(says.is_none_or(|says| says.contains(want)), "{at}");
    }
}

/// A driver with no option that takes a reference would read the reference as plain text or as nothing, and
/// run with that. heph refuses the target instead, before anything runs.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_reference_is_for_a_driver_that_takes_one() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let dep = target("//a:dep", &[("says", "from dep"), ("file", file)]);
    let user = target(
        "//a:user",
        &[("says", "is ${read://a:dep}"), ("file", file)],
    );
    let engine = engine(dir.path(), vec![dep, user]);
    let why = made(engine, "//a:user").await.expect_err("a refusal");
    let says = "//a:user: `is ${read://a:dep}` is a deferred value, and the `makes` driver does not \
                accept one. Either the field is not deferrable, or this plugin was built before \
                deferred values existed";
    assert!(format!("{why:#}").contains(says), "{why:#}");
    assert_eq!(std::fs::read_to_string(&ran).expect("a file"), "");
}

/// A driver whose option takes references gets the value that a reference stands for, in a map as well. An
/// option of the same driver that takes none refuses a reference itself.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_an_option_that_takes_a_reference_gets_its_value() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let text = |text: &str| Value::String(text.to_owned());
    let takes = |addr: &str, options: Vec<(&str, Value)>| TargetSpec {
        driver: "makes.takes".to_owned(),
        config: options
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
        ..target(addr, &[])
    };
    let vars = [("x", "${read://a:dep}"), ("y", "as it is")];
    let vars = vars.map(|(name, value)| (name.to_owned(), text(value)));
    let others = [
        ("${secret://k}", "${secret://x}<${read://a:dep}>"),
        ("${", "$$"),
    ];
    let others = others.map(|(name, value)| (name.to_owned(), text(value)));
    let targets = vec![
        target("//a:dep", &[("says", "from dep"), ("file", file)]),
        takes("//a:role", vec![("role", text("<${read://a:dep}>"))]),
        takes("//a:vars", vec![("vars", Value::Map(vars.into()))]),
        takes("//a:plain", vec![("plain", text("${read://a:dep}"))]),
        // References that heph does not know stay as text, in every place that an option has for them.
        takes(
            "//a:text",
            vec![
                ("plain", text("${secret://p}")),
                ("role", text("${A:-${secret://x}} ${v//a/b}")),
                ("vars", Value::Map(others.into())),
            ],
        ),
    ];
    let engine = engine(dir.path(), targets);
    for (addr, makes) in [
        ("//a:role", " <from dep>"),
        ("//a:vars", "  x=from dep y=as it is"),
        (
            "//a:text",
            "${secret://p} ${A:-${secret://x}} ${v//a/b} ${=$$ ${secret://k}=${secret://x}<from dep>",
        ),
    ] {
        let made = made(engine.clone(), addr).await;
        assert_eq!(made.expect("a build"), makes, "{addr}");
    }
    let why = made(engine, "//a:plain").await.expect_err("a refusal");
    let why = format!("{why:#}");
    assert!(why.contains("a deferred value reference"), "{why}");
    assert!(why.contains("plain"), "{why}");
}

/// The driver says for each target whether an unknown reference is a mistake. If it is, heph refuses the
/// target each time, before anything runs, its deps included. Otherwise heph leaves the text as it is.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_driver_says_whether_an_unknown_reference_is_a_mistake() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let of = |addr: &str, says: &str| {
        target(
            addr,
            &[("says", says), ("needs", "//a:dep"), ("file", file)],
        )
    };
    // The dep passes a variable on, so heph also asks the driver to apply that to the def.
    let mut dep = target("//a:dep", &[("says", "dep"), ("file", file)]);
    let env = Env {
        value: EnvValue::Literal("on".to_owned()),
        hash: true,
        append: false,
        append_prefix: String::new(),
    };
    dep.transitive.env.insert("PASSED".to_owned(), env);
    let targets = vec![
        dep,
        of("//a:strict_bad", "${raed://a:dep}"),
        of("//a:strict_fine", "${v//a/b} ${v:-http://x} "),
        of("//a:lax", "${raed://a:dep} "),
    ];
    let engine = engine(dir.path(), targets);
    let strict = parse_addr("//a:strict_bad").expect("an address");
    let state = engine.new_state();
    for _ in 0..2 {
        let def = Arc::clone(&engine).get_def(Arc::clone(&state), &strict);
        let why = format!("{:#}", def.await.err().expect("a refusal"));
        let says = "//a:strict_bad: `says` has `${raed://a:dep}`, which is no reference that heph \
                    knows";
        assert!(why.contains(says), "{why}");
    }
    made(engine.clone(), "//a:strict_bad")
        .await
        .expect_err("a refusal");
    assert_eq!(std::fs::read_to_string(&ran).expect("a file"), "");
    for (addr, makes, strict) in [
        ("//a:strict_fine", "${v//a/b} ${v:-http://x} dep", true),
        ("//a:lax", "${raed://a:dep} dep", false),
    ] {
        let parsed = parse_addr(addr).expect("an address");
        let def = Arc::clone(&engine).get_def(engine.new_state(), &parsed);
        let def = def.await.expect("a def");
        assert_eq!(def.target_def.strict_references, strict, "{addr}");
        let made = made(engine.clone(), addr).await;
        assert_eq!(made.expect("a build"), makes, "{addr}");
    }
}

/// heph links a whole directory of an input, until another input has files in the same directory. Each
/// input then lists its own files, whichever was there first.
#[tokio::test(flavor = "multi_thread")]
async fn split_tree_is_listed() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let first = "1 a/d/one;1 a/d/two;";
    let second = "2 a/d/three;";
    for (needs, makes) in [
        ("//a:first", format!("user: {first}")),
        ("//a:first //a:second", format!("user: {first}{second}")),
        ("//a:second //a:first", format!("user: {second}{first}")),
    ] {
        let of_first = [("says", "1 "), ("at", "a/d/one a/d/two"), ("file", file)];
        let of_second = [("says", "2 "), ("at", "a/d/three"), ("file", file)];
        let user = [("says", "user: "), ("needs", needs), ("file", file)];
        let targets = vec![
            target("//a:first", &of_first),
            target("//a:second", &of_second),
            target("//a:user", &user),
        ];
        let made = made(engine(dir.path(), targets), "//a:user").await;
        assert_eq!(made.expect("a build"), makes, "{needs}");
    }
}

/// What is left of the run of a target that does not pass. Each target writes a log, and a report that its
/// def declares as a failure output.
#[derive(Debug, PartialEq)]
struct Left {
    /// The error is heph's cancel: the command ends as if its user had stopped it.
    cancelled: bool,
    /// `Some` if the run timed out: whether heph had to abandon it.
    timed_out: Option<bool>,
    /// The code that the failure's record says its process ended with.
    exit: Option<i32>,
    /// How many targets are reported as failed.
    failed: usize,
    /// The log in the target's failure slot, and the other files that the slot keeps. `None`: there is no
    /// slot.
    slot: Option<(String, Vec<PathBuf>)>,
}

async fn left(name: &str) -> Left {
    left_by("makes", name).await
}

async fn left_by(driver: &str, name: &str) -> Left {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let options = [("says", "x"), ("file", ran.to_str().expect("a path"))];
    let mut spec = target(&format!("//a:{name}"), &options);
    spec.driver = driver.to_owned();
    let addr = spec.addr.clone();
    let mut engine = engine(dir.path(), vec![spec]);
    if name == "holds_on" {
        let engine = Arc::get_mut(&mut engine).expect("nobody else has it");
        engine.set_timeout_grace(Duration::from_millis(50));
    }
    let state = engine.new_state();
    let all = ResultOptions::default();
    let result = engine
        .clone()
        .result_addr(state.clone(), &addr, OutputMatcher::All, &all);
    let stop = async {
        if name == "stops" {
            until(&ran, "stops ").await;
            state.ctoken().cancel();
        }
    };
    let ends = futures::future::join(result, stop);
    let ends = tokio::time::timeout(LONG, ends).await;
    let (result, ()) = ends.expect("it does not hang");
    let why = result.map(drop).expect_err("a failure");
    let cached = engine.output_listing(&addr, None).expect("a listing");
    assert_eq!(cached, None, "{name}: nothing of it is cached");

    let kept = engine.failure_outputs(&addr).expect("a listing");
    let slot = kept.map(|kept| {
        let slots = std::fs::read_dir(dir.path().join(".heph/failures"));
        let mut slots = slots.expect("the slots").map(|slot| {
            let log = slot.expect("a slot").path().join("log.txt");
            std::fs::read_to_string(log).unwrap_or_default()
        });
        let log = slots.find(|log| !log.is_empty()).unwrap_or_default();
        let kept = kept.kept.into_iter().map(|file| file.path);
        (log, kept.collect())
    });
    let failures = state.failures();
    let record = failures.first().map(|failed| &failed.record);
    Left {
        cancelled: is_cancelled(&why),
        timed_out: record.and_then(|record| Some(record.timed_out.as_ref()?.abandoned)),
        exit: record.and_then(|record| record.exit.as_ref()?.code),
        failed: failures.len(),
        slot,
    }
}

/// heph keeps the report only if the target's own process failed, or if heph's timeout ended the run. A
/// plugin that gives up by itself has failed, even if it calls that a cancel.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_failed_run_leaves_what_its_end_allows() {
    let failed = |exit, kept: &[&str]| Left {
        cancelled: false,
        timed_out: None,
        exit,
        failed: 1,
        slot: Some((
            "the log".to_owned(),
            kept.iter().map(PathBuf::from).collect(),
        )),
    };
    assert_eq!(left("exits").await, failed(Some(3), &["a/report"]));
    assert_eq!(left("asks_another").await, failed(None, &[]));
    assert_eq!(left("gives_up").await, failed(None, &[]));
    // The first driver is timed over its whole run, the second from the start of its process.
    for driver in ["makes", "makes.clocked"] {
        let timed_out = Left {
            timed_out: Some(false),
            ..failed(None, &["a/report"])
        };
        assert_eq!(left_by(driver, "times_out").await, timed_out, "{driver}");
    }
}

/// A formatter that found something exits with 1. heph copies its fixes over the sources although the target
/// fails. After an exit code of 128 or more heph copies nothing, since a file may be half written.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_failed_runs_fixes_go_over_the_sources() {
    for (code, source) in [(1, "fixed"), (137, "as it was")] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let [ran, src] = ["ran", "a/src"].map(|file| dir.path().join(file));
        std::fs::write(&ran, "").expect("a file");
        std::fs::create_dir(dir.path().join("a")).expect("a directory");
        std::fs::write(&src, "as it was").expect("a file");
        let file = ran.to_str().expect("a path");
        let options = [
            ("says", &*code.to_string()),
            ("at", "a/src"),
            ("file", file),
        ];
        let engine = engine(dir.path(), vec![target("//a:fixes", &options)]);
        let why = made(engine, "//a:fixes").await.expect_err("a failure");
        assert_eq!(process_exit(&why), Some(Exit::Code(code)), "{why:#}");
        let left = std::fs::read_to_string(&src).expect("a file");
        assert_eq!(left, source, "after {code}: {why:#}");
    }
}

/// With `--shell` on a plugin's target, the user gets heph's own shell in the target's sandbox, with its
/// deps there. heph does not ask the plugin's driver, which has no shell, to run anything.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_shell_on_a_plugins_target_is_hephs_own() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let dep = target("//a:dep", &[("says", "from dep"), ("file", file)]);
    let user = target("//a:user", &[("needs", "//a:dep"), ("file", file)]);
    let addr = user.addr.clone();
    let engine = engine(dir.path(), vec![dep, user]);

    let shown = Arc::new(Mutex::new(Vec::new()));
    let terminal: InteractiveWrapper = Arc::new({
        let shown = Arc::clone(&shown);
        move |run: InteractiveInner| {
            let shown = Arc::clone(&shown);
            async move {
                let mut typed: &[u8] = b"cat \"$WORKSPACE_ROOT/a/dep\"\nexit 3\n";
                let (mut out, mut err) = (Vec::new(), Vec::new());
                let ended = run(Some(&mut typed), Some(&mut out), Some(&mut err), None).await;
                *shown.lock().expect("a lock") = out;
                ended.map(|_| TerminalUse::default())
            }
            .boxed()
        }
    });
    let options = ResultOptions {
        shell: true,
        interactive: Some(terminal),
        ..ResultOptions::default()
    };
    let state = engine.new_state();
    let result = engine.result_addr(state, &addr, OutputMatcher::All, &options);
    let result = tokio::time::timeout(LONG, result).await;
    let why = result.expect("it does not hang").map(drop);
    let why = why.expect_err("the shell's exit");
    assert_eq!(process_exit(&why), Some(Exit::Code(3)), "{why:#}");
    let shown = String::from_utf8_lossy(&shown.lock().expect("a lock")).into_owned();
    assert!(shown.contains("from dep"), "{shown}");
    let ran = std::fs::read_to_string(&ran).expect("a file");
    assert_eq!(ran, "dep ", "only its dep has run");
}

/// A timeout is a failure of the target, even if the run does not stop when heph asks it to. heph then reads
/// no file of the run, because the run could still be writing.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_run_that_heph_abandons_has_timed_out() {
    let abandoned = Left {
        cancelled: false,
        timed_out: Some(true),
        exit: None,
        failed: 1,
        slot: Some((String::new(), Vec::new())),
    };
    assert_eq!(left_by("makes.clocked", "holds_on").await, abandoned);
}

/// If a driver says when its process starts and ends, the time before and after does not count. If the
/// driver never says that the process starts, the run has no timeout.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_only_what_is_on_the_clock_is_timed() {
    for name in ["is_slow_around", "never_starts"] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let ran = dir.path().join("ran");
        std::fs::write(&ran, "").expect("a file");
        let options = [("says", "x"), ("file", ran.to_str().expect("a path"))];
        let addr = format!("//a:{name}");
        let mut spec = target(&addr, &options);
        spec.driver = "makes.clocked".to_owned();
        let made = made(engine(dir.path(), vec![spec]), &addr).await;
        assert_eq!(made.expect("a build"), "x", "{name}");
    }
}

/// The first failure ends the build: heph cancels the run beside it and drops it at once. The program of
/// the dropped run is told to stop, and no process of it is left.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_failure_stops_the_program_beside_it() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let mut program = lines_of(dir.path().join("program"));
    let script = |name: &str, text: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, format!("cd \"${{0%/*}}\"\n{text}")).expect("a file");
        let [file, ran] = [&file, &ran].map(|file| file.to_str().expect("a path"));
        target(&format!("//a:{name}"), &[("says", file), ("file", ran)])
    };
    // The script ends by itself when the test's directory is deleted.
    let beside = format!(
        "exec 9>program; trap 'sleep 0.3; echo told >&9; exit 4' INT; echo begun >&9; : >begun\n\
         while [ -e begun ]; do {LISTENING}; done; echo by itself >&9\n"
    );
    let fails = "until [ -e begun ]; do sleep 0.01; done; exit 3\n";
    let needs = "//a:script_beside //a:script_that_fails";
    let targets = vec![
        script("script_beside", &beside),
        script("script_that_fails", fails),
        target("//a:user", &[("says", "user: "), ("needs", needs)]),
    ];
    // Kept until the program is gone. When the plugin goes, heph at once kills what is left of its
    // processes.
    let engine = engine(dir.path(), targets);
    let made = made(engine.clone(), "//a:user").await;
    let why = made.expect_err("a failure");
    assert_eq!(process_exit(&why), Some(Exit::Code(3)), "{why:#}");
    for says in [Some("begun"), Some("told"), None] {
        let said = tokio::time::timeout(LONG, program.recv()).await;
        let said = said.unwrap_or_else(|_| panic!("it lives on, and does not say {says:?}"));
        assert_eq!(said.as_deref(), says);
    }
}

/// A stop by the user is no failure of the target, so heph reports nothing and keeps nothing.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_cancelled_run_leaves_nothing() {
    let nothing = Left {
        cancelled: true,
        timed_out: None,
        exit: None,
        failed: 0,
        slot: None,
    };
    assert_eq!(left("stops").await, nothing);
}

/// A build is stopped while a target waits for its dep. The end event of the target names the dep, so a hook
/// can tell the two apart. This holds if the dep's run was stopped, and if the dep turns out broken then.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_hook_hears_what_a_target_was_stopped_for() {
    for (dep, of) in [("stops", "//a:stops"), ("is_broken", "//a:is_broken")] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let [ran, heard] = ["ran", "heard"].map(|file| dir.path().join(file));
        for file in [&ran, &heard] {
            std::fs::write(file, "").expect("a file");
        }
        let file_of = ran.to_str().expect("a path");
        let needs = format!("//a:{dep}");
        let user = target("//a:user", &[("needs", &needs), ("file", file_of)]);
        let targets = vec![
            target("//a:stops", &[("says", "x"), ("file", file_of)]),
            user,
        ];
        let engine = engine_with(dir.path(), targets, &["makes", "hooks"], Vec::new());
        let state = engine.new_state();
        let addr = parse_addr("//a:user").expect("an address");
        let all = ResultOptions::default();
        let result = engine.result_addr(state.clone(), &addr, OutputMatcher::All, &all);
        let stop = async {
            if dep == "stops" {
                until(&ran, "stops ").await;
            } else {
                ASKED.notified().await;
            }
            state.ctoken().cancel();
        };
        let ends = futures::future::join(result, stop);
        let (result, ()) = tokio::time::timeout(LONG, ends).await.expect("an end");
        result.map(drop).expect_err("it was stopped");
        // The hook writes its last line as it is dropped.
        drop(state);
        let text = || std::fs::read_to_string(&heard).expect("a file");
        let gone = async {
            while !text().ends_with("gone\n") {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let gone = tokio::time::timeout(LONG, gone).await;
        assert!(gone.is_ok(), "{}", text());
        let text = text();
        let stopped = text.lines().filter(|line| line.starts_with("stopped"));
        // The rest of the line is the whole event.
        let stopped = stopped.filter_map(|line| Some(line.split_once(": ")?.0));
        let expected = [
            format!("stopped {needs} for itself"),
            format!("stopped //a:user for {of}"),
        ];
        assert_eq!(stopped.collect::<Vec<_>>(), expected);
    }
}
