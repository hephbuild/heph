//! The names that a plugin's driver gives its deps. An approval's notice and a group's `|name` select by
//! them. A key is the same whether the driver is in a library or linked in.

use super::engine::{engine, made, provides, target};
use super::*;
use hcore::pending::Pending;
use hengine::engine::engine::PluginDriver;
use hengine::engine::{ApprovalHandler, ApprovalRequest};
use hplugin::driver::sandbox::{Env, EnvValue};
use hplugin::provider::{Approval, TargetSpec};

/// The targets `one`, `two` and `three`, with a digit each, and `more`. Each run is noted in `ran`.
fn workspace(ran: &Path, more: &[(&str, &str)]) -> Vec<TargetSpec> {
    let file = ran.to_str().expect("a path");
    let letters = [("//a:one", "1"), ("//a:two", "2"), ("//a:three", "3")];
    let letters = letters.map(|(addr, says)| target(addr, &[("says", says), ("file", file)]));
    let more = more
        .iter()
        .map(|(addr, needs)| target(addr, &[("says", ">"), ("needs", needs), ("file", file)]));
    letters.into_iter().chain(more).collect()
}

/// An empty file `ran` in `dir`.
fn noted(dir: &Path) -> PathBuf {
    let ran = dir.join("ran");
    std::fs::write(&ran, "").expect("a file");
    ran
}

/// Each name of a transparent target selects the inputs that have it. heph refuses a name that no input
/// has, and lists the names that exist. It also refuses a target that names only some of its inputs.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_plugins_group_is_selected_from_by_name() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = noted(dir.path());
    let members = "lib=//a:one data=//a:two lib=//a:three";
    let targets = workspace(
        &ran,
        &[
            ("//a:group", members),
            ("//a:group_mixed", "lib=//a:one //a:two"),
            ("//a:lib", "//a:group|lib"),
            ("//a:data", "//a:group|data"),
            ("//a:all", "//a:group"),
            ("//a:nope", "//a:group|nope"),
            ("//a:mixed", "//a:group_mixed|lib"),
        ],
    );
    let engine = engine(dir.path(), targets);
    for (addr, has) in [("//a:lib", "13"), ("//a:data", "2"), ("//a:all", "123")] {
        let made = made(engine.clone(), addr).await.expect("a build");
        // The order in which a run gets the files of its deps is not specified.
        let mut got: Vec<char> = made.chars().collect();
        got.sort_unstable();
        assert_eq!(String::from_iter(got), format!("{has}>"), "{addr}");
    }
    for (addr, says) in [
        (
            "//a:nope",
            "group //a:group declares named deps [data, lib]",
        ),
        (
            "//a:mixed",
            "mixes named and unnamed deps (//a:two is unnamed",
        ),
    ] {
        let why = made(engine.clone(), addr).await.expect_err("a refusal");
        let why = format!("{why:#}");
        assert!(why.contains(says), "{addr}: {why}");
    }
}

/// Approves everything, and records each notice: its name, and the targets whose files it shows.
#[derive(Default)]
struct Agrees(Mutex<Vec<(String, Vec<String>)>>);

#[async_trait::async_trait]
impl ApprovalHandler for Agrees {
    async fn request_approval(
        &self,
        request: ApprovalRequest,
        _: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        let shown = request.notices.into_iter().map(|notice| {
            let of = notice.sources.into_iter().map(|source| source.addr);
            (notice.name, of.collect())
        });
        self.0.lock().expect("no panic").extend(shown);
        Ok(true)
    }
}

/// An approval shows the inputs by the names that the plugin's driver gives them. It shows an input without
/// a name by its option. heph refuses a name that no input has before it asks anybody.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_an_approval_shows_the_named_inputs_of_a_plugin() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = noted(dir.path());
    let needs = "plan=//a:one //a:two";
    let mut targets = workspace(&ran, &[("//a:gated", needs), ("//a:wrong", needs)]);
    for target in &mut targets {
        let notice: &[&str] = match &*target.addr.name {
            "gated" => &["plan", "deps"],
            "wrong" => &["plam"],
            _ => continue,
        };
        target.approval = Approval {
            required: true,
            notice: notice.iter().map(|name| (*name).to_owned()).collect(),
        };
    }
    let engine = engine(dir.path(), targets);
    let agrees = Arc::new(Agrees::default());
    let ask = |addr: &str| {
        let handler: Arc<dyn ApprovalHandler> = agrees.clone();
        let state = engine.new_state_full(true, None, Pending::new_counter(), 10, Some(handler));
        let addr = parse_addr(addr).expect("an address");
        let engine = engine.clone();
        async move {
            let all = ResultOptions::default();
            let result = engine.result_addr(state, &addr, OutputMatcher::All, &all);
            let result = tokio::time::timeout(LONG, result).await;
            result.expect("it does not hang").map(drop)
        }
    };
    let why = ask("//a:wrong").await.expect_err("a refusal");
    let why = format!("{why:#}");
    let says = "approval notice `plam` names no input of //a:wrong";
    assert!(why.contains(says) && why.contains("`plan`"), "{why}");
    assert_eq!(*agrees.0.lock().expect("no panic"), []);

    ask("//a:gated").await.expect("a build");
    let shows = |name: &str, of: &str| (name.to_owned(), vec![of.to_owned()]);
    let asked = agrees.0.lock().expect("no panic").clone();
    assert_eq!(asked, [shows("plan", "//a:one"), shows("deps", "//a:two")]);
}

/// An engine with the loaded driver gets cache hits on what an engine with the linked driver built, and the
/// reverse. So their keys are the same. The driver hashes the names, from the def that heph gives back to
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_named_dep_keys_as_with_the_driver_linked_in() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = noted(dir.path());
    let of = |needs: &str| {
        let mut targets = workspace(
            &ran,
            &[
                ("//a:group", "lib=//a:one data=//a:two"),
                ("//a:selects", "//a:group|lib"),
                ("//a:named", needs),
                ("//a:unnamed", "//a:one"),
            ],
        );
        // A transitive value makes heph ask the driver for the def once more.
        let env = Env {
            value: EnvValue::Literal("on".to_owned()),
            hash: true,
            append: false,
            append_prefix: String::new(),
        };
        let one = targets.iter_mut().find(|target| target.addr.name == "one");
        let one = one.expect("the target");
        one.transitive.env.insert("PASSED".to_owned(), env);
        targets
    };
    let all = ["//a:selects", "//a:named", "//a:unnamed"];
    let runs = |engine: Arc<Engine>| {
        let ran = ran.clone();
        async move {
            std::fs::write(&ran, "").expect("a file");
            for addr in all {
                assert_eq!(made(engine.clone(), addr).await.expect("a build"), ">1");
            }
            let runs = std::fs::read_to_string(&ran).expect("a file");
            let mut runs: Vec<_> = runs.split_whitespace().map(str::to_owned).collect();
            runs.sort_unstable();
            runs.join(" ")
        }
    };
    let linked = |needs: &str| {
        let mut engine = Engine::new(Config::for_tests(dir.path())).expect("an engine");
        let parts = |_: &PluginInit| {
            Ok(PluginParts {
                drivers: vec![PluginDriver::Managed(super::linked::makes())],
                ..PluginParts::default()
            })
        };
        engine.register_plugin("makes", parts).expect("the driver");
        let specs = |_: &PluginInit| Ok(provides(of(needs)));
        engine.register_plugin("specs", specs).expect("the targets");
        Arc::new(engine)
    };
    let loaded = |needs: &str| engine(dir.path(), of(needs));

    let (lib, src) = ("lib=//a:one", "src=//a:one");
    assert_eq!(runs(loaded(lib)).await, "named one selects unnamed");
    assert_eq!(runs(linked(lib)).await, "");
    // The other way round, with a name that has no cache entry yet.
    assert_eq!(runs(linked(src)).await, "named");
    assert_eq!(runs(loaded(src)).await, "");
}
