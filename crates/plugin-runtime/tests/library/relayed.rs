//! The same library as a guest. A relay from another library, `fixture/passes.rs`, passes on the messages
//! between heph and the guest.

use super::*;
use hmodel::plugin_path::PluginPath;
use plugin_abi::agree::Switches;
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::HostedEntry;
use plugin_runtime::parts::ComponentKind;
use serde_json::{Value as Json, json};
use std::cell::RefCell;
use std::sync::LazyLock;
use tokio::runtime::{Runtime, RuntimeFlavor};

/// When this variable is set, the tests' own `load` runs every plugin on a relay.
const RELAYED: &str = "HEPH_LIBRARY_RELAYED";

/// Whether plugins are loaded with [`load`] at this moment.
pub(super) fn is_on() -> bool {
    std::env::var_os(RELAYED).is_some() || GIVEN.with_borrow(Option::is_some)
}

thread_local! {
    /// The host that [`through`] sets, and the `requires` that it is told for each plugin.
    static GIVEN: RefCell<Option<(Arc<RemoteHost>, Json)>> = const { RefCell::new(None) };
    /// What [`features::saying`] has said to the library on this thread. The relay connects to its
    /// guests on another thread, and says it there.
    pub(super) static SAYS: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The plugin's files, plus its library as one more file, which its host reads.
struct WithLibrary(PathBuf, Option<Arc<dyn HostAssets>>);

const LIBRARY: &str = "the_library";

impl HostAssets for WithLibrary {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        if name != LIBRARY {
            let why = "this plugin has no files but its library";
            return match &self.1 {
                Some(own) => own.asset(name),
                None => Box::pin(async move { anyhow::bail!(why) }),
            };
        }
        let tree = HostAssetTree {
            root: self.0.clone(),
            is_file: true,
            files: vec![HostAssetFile {
                relpath: LIBRARY.to_owned(),
                sha256: String::new(),
                executable: false,
            }],
        };
        Box::pin(async move { Ok(tree) })
    }
}

/// The library `library`, known as `given`, as heph gives it to a host.
fn of(library: &Path, given: &Load) -> Load {
    let assets = WithLibrary(library.to_owned(), given.assets.clone());
    Load {
        assets: Some(Arc::new(assets)),
        ..given.clone()
    }
}

/// The host `name` of the plugin of `fixture/passes.rs`, and the rest of that plugin.
pub(super) fn relay(name: &str, runtime: &Handle) -> (RemoteHost, Loaded) {
    relay_by(name, &Switches::default(), runtime)
}

/// [`relay`], in a heph with `switches`.
pub(super) fn relay_by(name: &str, switches: &Switches, runtime: &Handle) -> (RemoteHost, Loaded) {
    let home = tempfile::tempdir().expect("a home");
    let mut passes = given("passes", home.path());
    passes.switches = switches.clone();
    let passes = plugin_runtime::load::load(&built("relay_fixture"), &passes, runtime.clone());
    let mut passes = passes.expect("the relay");
    let mut hosts = passes.hosts.drain(..);
    let host = hosts.find(|host| host.name() == name).expect("the host");
    drop(hosts);
    (host, passes)
}

/// Runs `library` on `host`, which is told `requires`.
pub(super) fn on(
    host: &RemoteHost,
    library: &Path,
    given: &Load,
    requires: &Json,
    runtime: Handle,
) -> anyhow::Result<Loaded> {
    let path = PluginPath::parse(LIBRARY).map_err(|why| anyhow::anyhow!("{why}"))?;
    let kind = ComponentKind::Providers;
    let entries = [HostedEntry { kind, path }];
    host.guest(&of(library, given), requires, &entries, runtime)
}

/// `f`, with every plugin that it loads on this thread running on `host`, which is told `requires`.
pub(super) fn through<T>(host: &Arc<RemoteHost>, requires: &Json, f: impl FnOnce() -> T) -> T {
    GIVEN.set(Some((host.clone(), requires.clone())));
    let done = f();
    GIVEN.set(None);
    done
}

/// Loads `library` on the host of [`through`], or else on a relay that only this plugin has.
pub(super) fn load(library: &Path, given: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    if let Some((host, requires)) = GIVEN.with_borrow(Clone::clone) {
        return on(&host, library, given, &requires, runtime);
    }
    let requires = json!({"says": SAYS.with_borrow(Clone::clone)});
    let loads = |runtime: Handle| {
        let (host, _own) = relay("passes", &runtime);
        on(&host, library, given, &requires, runtime)
    };
    if runtime.runtime_flavor() != RuntimeFlavor::CurrentThread {
        return loads(runtime);
    }
    // heph reads a guest's files on the runtime. `runtime` has only this thread, which waits for them, so
    // the load needs another runtime.
    static ANOTHER: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect("a runtime"));
    std::thread::scope(|scope| {
        let loaded = scope.spawn(|| loads(ANOTHER.handle().clone())).join();
        loaded.expect("no panic")
    })
}

/// The tests that prove nothing about a guest: the start of their names, and the reason.
const NOT_RELAYED: &[(&str, &str)] = &[
    ("relayed::", "they have relays anyway"),
    ("guests::", "they have relays anyway"),
    ("by_hand::", "heph opens the library by hand"),
    ("hello::", "heph opens the library by hand"),
    ("older_heph::", "an older heph has no hosts"),
    ("packs::", "packing asks the library itself"),
    (
        "caches::a_plugin_of_backends_does_not_start_the_wide_runtime",
        "the relay starts one of its own, and heph's log does not tell the two apart",
    ),
    ("a_library_", "the file, its manifest and who says no to it"),
    (
        "assets::a_plugin_without_a_manifest_has_no_files",
        "a guest has files, or its host could not read it",
    ),
];

/// Runs the tests of this binary once more, with every plugin that they load on the relay. They all run in
/// one new process, as `cargo test` runs them, and not in one process each.
///
/// To run one of them alone: `HEPH_LIBRARY_RELAYED=1 cargo test -p plugin-runtime --test library <name>`.
#[test]
fn a_relayed_plugin_does_what_a_loaded_one_does() {
    let exe = std::env::current_exe().expect("this binary");
    let list = |of: &[&str]| -> Vec<String> {
        let listed = Command::new(&exe).arg("--list").args(of).output();
        let listed = String::from_utf8(listed.expect("a list").stdout).expect("names");
        let names = listed.lines().filter_map(|it| it.strip_suffix(": test"));
        names.map(ToOwned::to_owned).collect()
    };
    let mut all = list(&[]);
    // Ignored tests are left out: another test runs those.
    let ignored = list(&["--ignored"]);
    all.retain(|test| !ignored.contains(test));
    for (name, _) in NOT_RELAYED {
        let one = all.iter().any(|it| it.starts_with(name));
        assert!(one, "{name} is excepted, and there is no such test");
    }
    let skipped = |test: &&String| NOT_RELAYED.iter().any(|(name, _)| test.starts_with(name));
    let skipped: Vec<_> = all.iter().filter(skipped).collect();

    let mut again = Command::new(&exe);
    again
        .env(RELAYED, "1")
        .args(["--exact", "--test-threads=8"]);
    for name in &skipped {
        again.args(["--skip", name]);
    }
    let ran = again.output().expect("the tests");
    let said = String::from_utf8_lossy(&ran.stdout);
    let errors = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{said}\n{errors}");
    // Checks the count, because a run that skipped a test also exits with success.
    let passed = format!(" {} passed; 0 failed;", all.len() - skipped.len());
    assert!(said.contains(&passed), "not{passed} {said}");
    println!("{passed} {} not relayed", skipped.len());
}
