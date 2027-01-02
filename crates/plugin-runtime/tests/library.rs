//! These tests load a plugin from a real library and call it through heph's own `Provider` trait. The
//! plugin is `fixture/plugin.rs`.

#[path = "library/all_off.rs"]
mod all_off;
#[path = "library/asks.rs"]
mod asks;
#[path = "library/assets.rs"]
mod assets;
#[path = "library/by_hand.rs"]
mod by_hand;
#[path = "library/caches.rs"]
mod caches;
#[path = "library/declares.rs"]
mod declares;
#[path = "library/driver_checks.rs"]
mod driver_checks;
#[path = "library/drivers.rs"]
mod drivers;
#[path = "library/elsewhere.rs"]
mod elsewhere;
#[path = "library/engine.rs"]
mod engine;
#[path = "library/entered.rs"]
mod entered;
#[path = "library/features.rs"]
mod features;
#[path = "library/features_off.rs"]
mod features_off;
#[path = "library/functions.rs"]
mod functions;
#[path = "library/guests.rs"]
mod guests;
#[path = "library/hello.rs"]
mod hello;
#[path = "library/hooks.rs"]
mod hooks;
#[path = "library/hosted.rs"]
mod hosted;
#[path = "library/kept.rs"]
mod kept;
#[path = "library/laid_out.rs"]
mod laid_out;
#[path = "library/linked.rs"]
mod linked;
#[path = "library/links.rs"]
mod links;
#[path = "library/listeners.rs"]
mod listeners;
#[path = "library/log_filter.rs"]
mod log_filter;
#[path = "library/logins.rs"]
mod logins;
#[path = "library/names.rs"]
mod names;
#[path = "library/networks.rs"]
mod networks;
#[path = "library/older_heph.rs"]
mod older_heph;
#[path = "library/outputs.rs"]
mod outputs;
#[path = "library/packs.rs"]
mod packs;
#[path = "library/presenters.rs"]
mod presenters;
#[path = "library/relayed.rs"]
mod relayed;
#[path = "library/remote.rs"]
mod remote;
#[path = "library/rewrites.rs"]
mod rewrites;
#[path = "library/runners.rs"]
mod runners;
#[path = "library/runs.rs"]
mod runs;
#[path = "library/settings.rs"]
mod settings;
#[path = "library/slow.rs"]
mod slow;
#[path = "library/source_ends.rs"]
mod source_ends;
#[path = "library/sources.rs"]
mod sources;
#[path = "library/supervisor.rs"]
mod supervisor;
#[path = "library/unknown_event.rs"]
mod unknown_event;
// `library/entered.rs` includes `fixture/enters.rs`. The code that `#[derive(Spec)]` generates there
// expects both names at the root of the crate.
use hcore::htvalue;
use hplugin::htspec;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use hcore::hasync::{Cancellable as _, StdCancellationToken};
use hcore::htvalue::Value;
use hengine::engine::engine::{PluginInit, PluginParts};
use hengine::engine::{Config, Engine, OutputMatcher, ResultOptions};
use hmodel::htaddr::{Addr, parse_addr};
use hmodel::htmatcher::Matcher;
use hplugin::diagnostic::{Stage, find_diagnostic};
use hplugin::eresult::{ArtifactMeta, EResult};
use hplugin::error::{CancelledError, CycleError, Exit, ProcessFailed, is_cancelled, process_exit};
use hplugin::provider::{
    GetError, GetRequest, GetResponse, ListPackagesRequest, ListRequest, ListResponse,
    NoopExecutor, Provider as _, ProviderExecutor,
};
use hproc::process_supervisor::{SupervisorSink, init_with_sink};
use plugin_runtime::components::provider::RemoteProvider;
use plugin_runtime::load::{Load, Loaded, ProcessHold};
use plugin_runtime::logs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::runtime::Handle;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

/// The library that cargo built from `fixture/plugin.rs`, together with this test.
fn library() -> PathBuf {
    built("host_fixture")
}

/// The library of the example `name` of this crate. The example is a plugin.
fn built(name: &'static str) -> PathBuf {
    plugin_runtime::built::example("plugin-runtime", name).expect("the library")
}

/// Compiles the C code `source` into a library in `dir`. The code may call functions that are not
/// defined anywhere. A missing compiler fails the test, because a skipped test looks like a pass.
fn c_library(dir: &Path, source: &str) -> PathBuf {
    let (file, library) = (dir.join("library.c"), dir.join("library.so"));
    std::fs::write(&file, source).expect("a C file");
    let undefined: &[&str] = match cfg!(target_os = "macos") {
        true => &["-Wl,-undefined,dynamic_lookup"],
        false => &[],
    };
    let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    let mut cc = Command::new(cc);
    cc.args(["-shared", "-fPIC", "-o"]).args([&library, &file]);
    let ran = cc.args(undefined).output().expect("running cc");
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{said}");
    library
}

fn given(name: &str, home: &Path) -> Load {
    Load {
        name: name.to_owned(),
        version: None,
        manifest: None,
        options: Default::default(),
        workspace_root: "/workspace".into(),
        home: home.to_owned(),
        skip_dirs: Vec::new(),
        skip_globs: Vec::new(),
        functions: Default::default(),
        assets: None,
        switches: Default::default(),
    }
}

/// Loads the plugin directly from its library, or as a guest behind a relay (see [`relayed`]).
fn load(library: &Path, given: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    match relayed::is_on() {
        true => relayed::load(library, given, runtime),
        false => plugin_runtime::load::load(library, given, runtime),
    }
}

/// If the manifest and the hello of a library say different things, heph refuses the library before it
/// creates any part of the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_is_held_to_its_manifest() {
    use plugin_abi::protocol::{Requires, plugin_hello};

    let own = plugin_hello("fixture", &[]).expect("a hello");
    let declared = |protocol, needs: &[&str]| {
        let needs = needs.iter().map(|need| (*need).to_owned()).collect();
        let home = tempfile::tempdir().expect("a home");
        plugin_runtime::load::load_declared(
            &library(),
            &given("provider", home.path()),
            Some(&Requires { protocol, needs }),
            Handle::current(),
        )
    };
    let (min, max) = (own.min, own.max);
    declared((min, max), &[]).expect("the plugin");
    for (protocol, needs, said) in [
        (
            (min, max + 1),
            &[][..],
            format!(
                "says protocol {min} to {}, its library says {min} to {max}.",
                max + 1
            ),
        ),
        (
            (min, max),
            &["runtime_read"],
            "they differ in \"runtime_read\".".to_owned(),
        ),
    ] {
        let why = declared(protocol, needs).expect_err("another library");
        let why = why.downcast::<plugin_abi::agree::Refused>();
        let message = why.expect("typed").message;
        assert!(message.contains(&said), "{message}");
    }
}

/// heph refuses a library that was built before the plugin protocol: with a manifest, without one, and
/// when heph probes it to write its manifest. heph calls none of its functions. Each of them would abort
/// this process.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_built_before_is_refused_and_not_called() {
    use plugin_abi::agree::{Reason, Refused};
    use plugin_abi::protocol::Requires;

    let dir = tempfile::tempdir().expect("a directory");
    let before = c_library(
        dir.path(),
        "#include <stdlib.h>\n\
         const char *heph_plugin_abi_semver(void) { abort(); }\n\
         void heph_plugin_set_log_sink(void) { abort(); }\n\
         void heph_plugin_set_supervisor(void) { abort(); }\n\
         void heph_plugin_create(void) { abort(); }",
    );
    let without = |name: &str| {
        let library = before.display();
        format!(
            "plugin \"{name}\" ({library}) was built before heph's plugin protocol. Install a \
             newer release of \"{name}\", or rebuild it."
        )
    };
    let requires = Requires {
        protocol: (1, 3),
        needs: Default::default(),
    };
    for (declared, reason, message) in [
        (None, Reason::BuiltBeforeProtocol, without("provider")),
        (
            Some(&requires),
            Reason::ManifestMismatch,
            "plugin \"provider\": its manifest says protocol 1 to 3, its library was built before \
             heph's plugin protocol. Use another release of \"provider\", or report this to its \
             author. If you build it yourself, rebuild and repack it."
                .to_owned(),
        ),
    ] {
        let given = given("provider", dir.path());
        let loaded =
            plugin_runtime::load::load_declared(&before, &given, declared, Handle::current());
        let why = loaded.expect_err("it is old").downcast::<Refused>();
        let why = why.expect("typed");
        assert_eq!((why.reason, why.message), (reason, message));
    }

    let home = hcore::fsutil::tempdir().expect("a directory");
    let engine = Engine::new(Config::for_tests(home.path())).expect("an engine");
    let probed = engine.probe_native_library(&before, Default::default());
    let name = before.file_stem().expect("a name").to_string_lossy();
    assert_eq!(probed.expect_err("it is old").to_string(), without(&name));
}

/// heph writes a library's manifest from what the library says here. That also works for a library that
/// needs a feature which this heph does not have. The features that a user turns off do not change it.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_says_what_it_requires() {
    use plugin_abi::protocol::plugin_hello;

    let own = plugin_hello("fixture", &[]).expect("a hello");
    let said = || {
        let requires = plugin_runtime::load::required(&library()).expect("its hello");
        requires.to_json()
    };
    let protocol = serde_json::json!([own.min, own.max]);
    assert_eq!(said(), serde_json::json!({"protocol": protocol}));
    let more = features::saying("!later.thing", said).expect("the fixture");
    assert_eq!(
        more,
        serde_json::json!({"protocol": protocol, "needs": ["later.thing"]})
    );

    // The engine's probe also gives the kinds of the plugin's components. The file name of a library
    // need not be a valid plugin name: that of a release is not, nor is one that begins with a digit.
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let engine = Engine::new(Config::for_tests(dir.path())).expect("an engine");
    for (file, kinds) in [
        ("drives", &["drivers"][..]),
        (
            "heph-X.plugin_darwin_arm64.dylib",
            &["providers", "functions"],
        ),
        ("7zip.so", &["providers", "functions"]),
    ] {
        let named = dir.path().join(file);
        std::fs::copy(library(), &named).expect("a library of its own");
        let probe = engine.probe_native_library(&named, Default::default());
        let probe = serde_json::to_value(probe.expect(file)).expect("JSON");
        assert_eq!(
            probe,
            serde_json::json!({"requires": {"protocol": protocol}, "kinds": kinds})
        );
    }
}

fn loaded(name: &str) -> anyhow::Result<Loaded> {
    let home = tempfile::tempdir()?;
    load(&library(), &given(name, home.path()), Handle::current())
}

/// A component, together with the hold that keeps its plugin's processes alive. An engine keeps both too.
struct Held<T>(T, ProcessHold);

impl<T> std::ops::Deref for Held<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

fn only(loaded: Loaded) -> Held<RemoteProvider> {
    Held(loaded.provider.expect("a provider"), loaded.hold)
}

fn provider() -> Held<RemoteProvider> {
    only(loaded("fixture").expect("a plugin"))
}

fn request(addr: &str) -> GetRequest {
    GetRequest {
        request_id: "a request".to_owned(),
        addr: parse_addr(addr).expect("an address"),
        states: Vec::new(),
        executor: Arc::new(NoopExecutor),
    }
}

async fn get(provider: &RemoteProvider, addr: &str) -> Result<GetResponse, GetError> {
    let token = StdCancellationToken::new();
    provider.get(request(addr), &token).await
}

fn says(found: &GetResponse) -> Option<&str> {
    match found.target_spec.config.get("says")? {
        Value::String(text) => Some(text),
        _ => None,
    }
}

/// heph receives the spec, and the plugin's code that wrote it ran on one of the plugin's own threads.
#[tokio::test(flavor = "multi_thread")]
async fn a_target_comes_out_of_a_library() {
    let provider = provider();
    let found = get(&provider, "//a:source").await.expect("a target");
    assert!(
        says(&found) == Some(include_str!("../fixture/plugin.rs")),
        "the library is stale"
    );
    let found = get(&provider, "//a:thread").await.expect("a target");
    assert_eq!(found.target_spec.addr.to_string(), "//a:thread");
    assert_eq!(found.target_spec.driver, "group");
    assert_eq!(says(&found), Some("heph-plugin-worker"));
    assert!(found.meta.is_none());

    let unknown = get(&provider, "//a:unknown").await;
    assert!(matches!(unknown, Err(GetError::NotFound)));
    let Err(GetError::Other(why)) = get(&provider, "//a:fails").await else {
        panic!("it fails");
    };
    let words = words_of("fixture", &why);
    assert_eq!(words, "reading the target: no such file");
}

/// The error says whether `create` failed or panicked, and why. A plugin whose components have a name or
/// a number that heph does not accept is in [`a_library_that_cannot_be_used_is_refused_in_one_sentence`].
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_does_not_start_says_why() {
    for (name, why) in [
        ("fails", "no such option"),
        ("panics", "panicked during create: a panic in create"),
    ] {
        let error = loaded(name).expect_err("no plugin");
        let error = format!("{error:#}");
        assert_eq!(error, format!("starting the plugin {name:?}: {why}"));
    }
}

/// For every kind of component, the error names the plugin and the component. A component that panics in
/// `name` has no name yet, so the error gives only its kind. Functions are not here: their name and
/// declaration are data, so none of the author's code runs for them. The panics that do not stop heph
/// from loading the plugin are in `library/declares.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_as_a_component_says_what_it_is_names_it() {
    for (name, at, panic) in [
        (
            "runner_panics_in_declaration",
            "runner `runner_panics_in_declaration.it` during declaration",
            "a panic in its declaration",
        ),
        (
            "presenter_panics_in_declaration",
            "credential presenter `presenter_panics_in_declaration.it` during declaration",
            "a panic in its declaration",
        ),
        (
            "backend_panics_in_declaration",
            "cache backend `backend_panics_in_declaration.it` during declaration",
            "a panic in its declaration",
        ),
        (
            "provider_panics_in_name",
            "a provider during name",
            "a panic in its name",
        ),
        (
            "driver_panics_in_name",
            "a driver during name",
            "a panic in its name",
        ),
        (
            "hook_panics_in_name",
            "a hook during name",
            "a panic in its name",
        ),
        (
            "runner_panics_in_name",
            "a runner during name",
            "a panic in its name",
        ),
        (
            "presenter_panics_in_name",
            "a credential presenter during name",
            "a panic in its name",
        ),
        (
            "source_panics_in_name",
            "a credential source during name",
            "a panic in its name",
        ),
        (
            "backend_panics_in_name",
            "a cache backend during name",
            "a panic in its name",
        ),
    ] {
        let error = loaded(name).expect_err("no plugin");
        let texts: Vec<String> = error.chain().map(ToString::to_string).collect();
        let starting = format!("starting the plugin {name:?}");
        let panicked = format!(
            "plugin `{name}` panicked in {at}: {panic} \
             (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)"
        );
        assert_eq!(texts, [starting, panicked]);
    }
}

/// The refusal is a typed error. Its text is the whole message that the user sees, so it names the plugin
/// and its version or its manifest.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_that_cannot_be_used_is_refused_in_one_sentence() {
    let home = tempfile::tempdir().expect("heph's home");
    let mut given = given("toy", home.path());
    given.version = Some("1.4.0".to_owned());
    given.manifest = Some("m.json".to_owned());
    let text = home.path().join("text");
    std::fs::write(&text, "no library").expect("a file");
    let missing = home.path().join("missing");
    let library = library();
    let wrong = |name, what| (name, &library, "broken", format!("{what}."));
    for (name, path, reason, says) in [
        (
            "toy",
            &missing,
            "load_failed",
            "there is no such file. Build it, or correct the path.".to_owned(),
        ),
        (
            "toy",
            &text,
            "broken",
            "it is not a shared library, or it is damaged. Give the path of the library that the \
             plugin's build made."
                .to_owned(),
        ),
        wrong(
            "misnames",
            r#"the name of the provider "Targets" is not [a-z_][a-z0-9_]*"#,
        ),
        wrong(
            "names_one_twice",
            "it has two providers named `names_one_twice`",
        ),
        wrong(
            "provides_twice",
            "it has the providers `provides_twice.targets` and `provides_twice`, and a plugin has at \
             most one",
        ),
    ] {
        given.name = name.to_owned();
        let at = path.display();
        let says = match reason {
            "broken" => format!(
                "1.4.0 ({at}) is not a usable heph plugin: {says} Use another release of {name:?}, \
                 or report this to its author. If you build it yourself, correct it and rebuild it."
            ),
            _ => format!("(manifest m.json) could not be loaded: {at}: {says}"),
        };
        let says = format!("plugin {name:?} {says}");
        let why = load(path, &given, Handle::current()).expect_err("no library");
        assert_eq!(format!("{why:#}"), says);
        let refused = why.downcast_ref::<plugin_abi::agree::Refused>();
        assert_eq!(refused.expect("a refusal").reason.code(), reason);
    }
}

/// The plugin receives the paths, and the options with each kind of value as the user wrote it. The
/// plugin's directory exists before the plugin is created, and keeps its files when the plugin is loaded
/// again. An empty workspace root arrives as an empty path. It does not count as a missing one.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_is_built_from_what_heph_gives_it() {
    let home = tempfile::tempdir().expect("heph's home");
    let options = "{text: a, empty: '', yes: true, none: null, whole: -3, large: 18446744073709551615, \
                   part: 1.0, list: [1, [], {}], map: {b: {c: 2}, a: 1}, tagged: !t [x], 7: key}";
    let options: serde_yaml::Mapping = serde_yaml::from_str(options).expect("YAML");
    let mut given = given("fixture", home.path());
    for (key, value) in &options {
        let key = key.as_str().unwrap_or("numbers");
        given.options.insert(key.to_owned(), value.clone());
    }
    given.skip_dirs = vec!["/workspace/vendor".into(), "/workspace/.heph".into()];
    given.skip_globs = vec!["**/.git/**".to_owned(), "**/{a,b}".to_owned()];

    let state = home.path().join("plugin-state/fixture");
    for (kept, root) in [(false, "/workspace"), (true, "")] {
        assert_eq!(state.join("kept").exists(), kept);
        given.workspace_root = root.into();
        let provider = load(&library(), &given, Handle::current());
        let provider = only(provider.expect("a plugin"));
        std::fs::write(state.join("kept"), "").expect("the plugin's directory");
        let found = get(&provider, "//a:built_from").await.expect("a target");
        let found = says(&found).expect("its text");
        let found: serde_yaml::Value = serde_yaml::from_str(found).expect("YAML");
        // A value with a YAML tag arrives as a map with one entry.
        let mut options = given.options.clone();
        let tagged = serde_yaml::from_str("{'!t': [x]}").expect("YAML");
        options.insert("tagged".to_owned(), tagged);
        let expected = serde_yaml::to_value((
            options,
            root,
            &state,
            true,
            ["/workspace/vendor", "/workspace/.heph"],
            [".heph"],
            ["**/.git/**", "**/{a,b}"],
        ));
        assert_eq!(found, expected.expect("YAML"));
    }
}

/// The plugin protocol carries a path as text, so it cannot carry one that is not UTF-8.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_is_not_utf8_is_refused_by_its_name() {
    use std::os::unix::ffi::OsStrExt as _;
    let home = tempfile::tempdir().expect("heph's home");
    let odd = Path::new(std::ffi::OsStr::from_bytes(b"/odd\xff"));
    type Puts = fn(&mut Load, &Path);
    let places: [(Puts, &str, &str); 3] = [
        (
            |to, odd| to.workspace_root = odd.into(),
            "the workspace",
            r"/odd\xFF",
        ),
        (
            |to, odd| to.home = odd.into(),
            "the plugin's directory",
            r"/odd\xFF/plugin-state/fixture",
        ),
        (
            |to, odd| to.skip_dirs = vec!["/a".into(), odd.into()],
            "a directory left out of walks",
            r"/odd\xFF",
        ),
    ];
    for (put, what, path) in places {
        let mut given = given("fixture", home.path());
        put(&mut given, odd);
        let error = load(&library(), &given, Handle::current()).expect_err("no plugin");
        let expected = format!(
            "the settings of the plugin `fixture`: a plugin cannot be told of {what}: \
             \"{path}\" is not valid UTF-8"
        );
        assert_eq!(format!("{error:#}"), expected);
    }
}

/// heph's executor, as a plugin's call sees it. It sends the test each address that the plugin notes, and
/// `dropped` when nothing holds the executor any more.
struct Hears(Sender<String>);

impl ProviderExecutor for Hears {
    fn note_dep<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        self.0.send(addr.to_string()).expect("the test listens");
        Box::pin(async { Ok(()) })
    }

    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async { anyhow::bail!("nobody builds here") })
    }

    fn query<'a>(
        &'a self,
        _: &'a Matcher,
        _: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async { anyhow::bail!("nobody queries here") })
    }
}

impl Drop for Hears {
    fn drop(&mut self) {
        // The test may have dropped the receiver already.
        let _unheard = self.0.send("dropped".to_owned());
    }
}

fn heard(addr: &str) -> (GetRequest, Receiver<String>) {
    let (hears, heard) = channel();
    let executor = Arc::new(Hears(hears));
    let request = GetRequest {
        executor,
        ..request(addr)
    };
    (request, heard)
}

/// A timeout that is long enough for any machine. Only a failing test waits for all of it.
const LONG: Duration = Duration::from_secs(30);

/// The plugin starts to work on a call before anything polls it. When heph drops the call, the plugin
/// stops and releases the executor that it had for the call.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_begins_unpolled_and_ends_when_it_is_dropped() {
    let provider = provider();
    let token = StdCancellationToken::new();
    let (request, heard) = heard("//a:begins");
    let call = provider.get(request, &token);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:begun"));
    assert_eq!(heard.try_recv(), Err(TryRecvError::Empty));
    drop(call);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));
}

/// Only the token of the call can stop a task that the call has spawned. When heph drops a call, the
/// token is cancelled. When a call has answered, it is not: a task that still runs then does so on
/// purpose.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_call_leaves_behind_is_stopped_unless_it_has_answered() {
    let provider = provider();
    let token = StdCancellationToken::new();
    for (then, ends_by) in [("waits", "stopped"), ("answers", "told")] {
        let dir = tempfile::tempdir().expect("a directory");
        let file = dir.path().join("ended");
        std::fs::write(&file, "").expect("a file");
        let addr = format!("//a:leaves_a_task@file={},then={then}", file.display());
        let (request, heard) = heard(&addr);
        let call = provider.get(request, &token);
        if then == "answers" {
            call.await.expect("a target");
            std::fs::write(dir.path().join("end"), "").expect("a file");
        } else {
            assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:begun"));
            drop(call);
        }
        let ended = async {
            loop {
                let ended = std::fs::read_to_string(&file).expect("a file");
                if !ended.is_empty() {
                    return ended;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let ended = tokio::time::timeout(LONG, ended).await;
        assert_eq!(ended.as_deref(), Ok(ends_by), "{then}");
    }
}

/// The plugin sees the cancel, and heph gets the plugin's own answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_reaches_the_plugin() {
    let provider = provider();
    let token = StdCancellationToken::new();
    let (request, heard) = heard("//a:waits");
    let call = provider.get(request, &token);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:begun"));
    token.cancel();
    let Ok(Err(GetError::Other(why))) = tokio::time::timeout(LONG, call).await else {
        panic!("it stops with an error");
    };
    // heph adds nothing to the plugin's text, not even for a guest, because a stop is not a failure of
    // the plugin.
    assert_eq!(why.to_string(), "stopped, timed out: false");
}

async fn failure(provider: &RemoteProvider, request: GetRequest) -> anyhow::Error {
    failure_under(provider, request, &StdCancellationToken::new()).await
}

async fn failure_under(
    provider: &RemoteProvider,
    request: GetRequest,
    token: &StdCancellationToken,
) -> anyhow::Error {
    let why = match provider.get(request, token).await {
        Err(GetError::Other(why)) => Some(why),
        _ => None,
    };
    why.expect("it fails")
}

/// The error `text` of a failed call of the plugin `name`, without the prefix that heph adds for a guest.
/// The prefix names the guest and its host, and must be there exactly once. Without it, a test can expect
/// the same text for a guest and for a plugin that is loaded directly.
#[track_caller]
fn without_guest(name: &str, text: &str) -> String {
    match relayed::is_on() {
        true => without_name(name, "", text),
        false => text.to_owned(),
    }
}

/// Like [`without_guest`], for a text in which heph names every plugin. `loaded` is how it names a plugin
/// that is not a guest.
#[track_caller]
fn without_name(name: &str, loaded: &str, text: &str) -> String {
    let guest = format!("plugin {name:?} (on host \"passes.passes\" of plugin \"passes\"): ");
    let named = if relayed::is_on() { &guest } else { loaded };
    assert_eq!(text.matches(named).count(), 1, "{text}");
    text.replace(named, "")
}

/// [`without_guest`] for the whole chain of `why`. The prefix for a guest must be at its start.
#[track_caller]
fn words_of(name: &str, why: &anyhow::Error) -> String {
    let words = format!("{why:#}");
    let own = without_guest(name, &words);
    assert!(words.ends_with(&own), "{words}");
    own
}

/// heph recognizes an error by its type, not by its text, so the type must survive the way out of the
/// plugin. heph itself sets the stage and the plugin of a diagnostic.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_error_keeps_its_type() {
    let provider = provider();
    let why = failure(&provider, request("//a:is_diagnosed")).await;
    let said = find_diagnostic(&why).expect("a diagnostic");
    assert_eq!(said.message, "bad name");
    assert_eq!(said.stage, Stage::Spec);
    assert_eq!(said.plugin.as_deref(), Some("fixture"));
    assert!(words_of("fixture", &why).starts_with("reading the target"));

    let why = failure(&provider, request("//a:exits")).await;
    assert_eq!(process_exit(&why), Some(Exit::Code(3)));

    let why = failure(&provider, request("//a:is_in_a_cycle")).await;
    let cycle = why.downcast_ref::<CycleError>().expect("a cycle");
    let ring = parse_addr("//a:is_in_a_cycle").expect("an address");
    assert_eq!(cycle.path, [ring]);

    let token = StdCancellationToken::new();
    let (request, heard) = heard("//a:stops");
    let call = provider.get(request, &token);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:begun"));
    token.cancel();
    let Ok(Err(GetError::Other(why))) = tokio::time::timeout(LONG, call).await else {
        panic!("it stops with an error");
    };
    assert!(is_cancelled(&why), "{why:#}");
}

/// If a plugin says that it was cancelled, but heph did not ask it to stop, the call has failed.
/// Otherwise nothing would report the failure, and heph would end as if the user had stopped it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_that_heph_did_not_ask_for_is_a_failure() {
    let provider = provider();
    let why = failure(&provider, request("//a:gives_up")).await;
    assert!(!is_cancelled(&why), "{why:#}");
    assert_eq!(words_of("fixture", &why), "giving up: cancelled");

    let why = loaded("gives_up").expect_err("no plugin");
    assert!(!is_cancelled(&why), "{why:#}");
    let texts = format!("{why:#}");
    assert_eq!(texts, "starting the plugin \"gives_up\": cancelled");

    // The plugin gives up by itself here too. It counts as cancelled because heph has cancelled the
    // token by the time the answer arrives.
    let token = StdCancellationToken::new();
    token.cancel();
    let why = failure_under(&provider, request("//a:gives_up"), &token).await;
    assert!(is_cancelled(&why), "{why:#}");
}

/// heph's executor, on which every build fails with the error that the function returns.
struct Fails<F>(F);

impl<F: Fn() -> anyhow::Error + Send + Sync> ProviderExecutor for Fails<F> {
    fn note_dep<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async { Err((self.0)()) })
    }

    fn query<'a>(
        &'a self,
        _: &'a Matcher,
        _: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async { anyhow::bail!("nobody queries here") })
    }
}

/// The plugin asks heph for a build, the build fails, and the plugin returns that error. A cycle and a
/// cancel keep their type. Any other error becomes a diagnostic that says which call to heph failed.
#[tokio::test(flavor = "multi_thread")]
async fn hephs_error_keeps_its_type_through_a_plugin() {
    let provider = provider();
    let asks = async |fails: fn() -> anyhow::Error| {
        let request = GetRequest {
            executor: Arc::new(Fails(fails)),
            ..request("//a:asks")
        };
        failure(&provider, request).await
    };
    fn ring() -> Vec<Addr> {
        let ring = ["//a:asks", "//a:asked", "//a:asks"].map(parse_addr);
        ring.map(|addr| addr.expect("an address")).into()
    }
    let why = asks(|| anyhow::Error::new(CycleError { path: ring() }).context("building")).await;
    let cycle = why.downcast_ref::<CycleError>().expect("a cycle");
    assert_eq!(cycle.path, ring());
    assert!(find_diagnostic(&why).is_none(), "{why:#}");

    // A build that heph runs for the plugin stops when the request that called the plugin is cancelled.
    let token = StdCancellationToken::new();
    let stops = token.clone();
    let request = GetRequest {
        executor: Arc::new(Fails(move || {
            stops.cancel();
            anyhow::Error::new(CancelledError).context("building")
        })),
        ..request("//a:asks")
    };
    let why = failure_under(&provider, request, &token).await;
    assert!(is_cancelled(&why), "{why:#}");
    assert!(find_diagnostic(&why).is_none(), "{why:#}");

    let why = asks(|| ProcessFailed::new("exit status: 3", Some(Exit::Code(3))).into()).await;
    let said = find_diagnostic(&why).expect("a diagnostic");
    let blames = "plugin `fixture`: host callback `result` failed";
    assert_eq!(said.message, blames);
    assert_eq!(said.stage, Stage::Spec);
    assert_eq!(said.plugin.as_deref(), Some("fixture"));
    // An error keeps only one type. This one is a diagnostic, so the exit status is only text below it.
    let words = format!("{blames}: process exited with status 3");
    assert_eq!(words_of("fixture", &why), words);
}

/// heph's executor, which panics on every call.
struct Panics;

#[expect(clippy::panic, reason = "a panic of heph's is what it is for")]
impl ProviderExecutor for Panics {
    fn note_dep<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        panic!("a bug in heph")
    }

    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        panic!("a bug in heph")
    }

    fn query<'a>(
        &'a self,
        _: &'a Matcher,
        _: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        panic!("a bug in heph")
    }
}

/// If heph panics while it answers a plugin, the error says that heph panicked. That also holds when heph
/// answers on the plugin's own thread.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_of_hephs_says_that_it_is() {
    let provider = provider();
    for (addr, question) in [("//a:itself", "note_dep"), ("//a:asks", "result")] {
        let request = GetRequest {
            executor: Arc::new(Panics),
            ..request(addr)
        };
        let why = failure(&provider, request).await;
        let says = format!(
            "plugin `fixture`: host callback `{question}` failed: heph panicked while it worked \
             for a plugin: a bug in heph"
        );
        assert_eq!(words_of("fixture", &why), says);
    }
}

const PANIC: &str = "plugin `fixture` panicked in provider `fixture.targets` during \
                     get(//a:panics): a panic in get";

/// The error has the panic's text. The plugin still answers the next call.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_is_an_error() {
    let provider = provider();
    let Err(GetError::Other(why)) = get(&provider, "//a:panics").await else {
        panic!("it fails");
    };
    let why = words_of("fixture", &why);
    assert!(why.starts_with(PANIC), "{why}");
    get(&provider, "//a:thread").await.expect("a target");
}

/// A library has its own `std`, whose panic hook writes to the stderr of the process. The test harness
/// does not capture that, so this test runs `a_panic_is_an_error` in a separate process.
#[test]
fn a_panic_is_not_on_stderr() {
    let exe = std::env::current_exe().expect("this test's path");
    let ran = Command::new(exe)
        .args(["--exact", "a_panic_is_an_error", "--nocapture"])
        .output()
        .expect("running one test");
    let said = String::from_utf8_lossy(&ran.stderr);
    let out = String::from_utf8_lossy(&ran.stdout);
    assert!(ran.status.success(), "{out}{said}");
    assert!(out.contains("1 passed"), "{out}");
    assert!(!said.contains("a panic in get"), "{said}");
}

type List<T> = Box<dyn Iterator<Item = anyhow::Result<T>> + Send>;

async fn list(
    provider: &RemoteProvider,
    package: &str,
    executor: Arc<dyn ProviderExecutor>,
    token: &StdCancellationToken,
) -> anyhow::Result<List<ListResponse>> {
    let request = ListRequest {
        request_id: "a request".to_owned(),
        package: package.into(),
        states: Vec::new(),
        executor,
    };
    provider.list(request, token).await
}

/// The diagnostic in `why`, or the text if there is none.
fn said(why: &anyhow::Error) -> String {
    find_diagnostic(why).map_or_else(
        || format!("{why:#}"),
        |said| format!("{:?} of {:?}: {}", said.stage, said.plugin, said.message),
    )
}

/// Reads the whole list. Returns the number of items and the error, if there is one. Fails if anything
/// comes after the error.
fn drained<T>(mut list: List<T>, text: fn(&T) -> String, of: &str) -> (usize, Option<String>) {
    let mut count = 0;
    let mut error = None;
    for item in &mut list {
        assert_eq!(error, None, "nothing comes after it");
        match item {
            Ok(item) => {
                assert_eq!(text(&item), format!("{of}{count}"));
                count += 1;
            }
            Err(why) => error = Some(said(&why)),
        }
    }
    assert!(list.next().is_none());
    (count, error)
}

/// A list is complete, however many pages it has. An error or a panic of the plugin's code comes after
/// the items that were listed before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_comes_page_by_page() {
    let provider = provider();
    let token = StdCancellationToken::new();
    let (hears, _heard) = channel();
    let hears = Arc::new(Hears(hears));
    for count in [0, 1, 1023, 1024, 1025, 2048, 5000] {
        let of = format!("first_{count}");
        let (hears, heard) = channel();
        let targets = list(&provider, &of, Arc::new(Hears(hears)), &token).await;
        let targets = drained(
            targets.expect("a list"),
            |target| target.addr.to_string(),
            &format!("//{of}:"),
        );
        assert_eq!(targets, (count, None));
        // The plugin's iterator calls heph's executor after the first page, and drops it at the end.
        let noted = (count > 1025).then(|| format!("//{of}:1025"));
        let dropped = "dropped".to_owned();
        for expected in noted.into_iter().chain([dropped]) {
            assert_eq!(heard.recv_timeout(LONG), Ok(expected));
        }

        let prefix = of.as_str().into();
        let packages = provider.list_packages(ListPackagesRequest { prefix }, &token);
        let packages = drained(
            packages.await.expect("a list"),
            |package| package.pkg.as_str().to_owned(),
            &format!("{of}/"),
        );
        assert_eq!(packages, (count, None));
    }
    // heph sets the stage and the plugin of the error, whichever page the error is on.
    let fails = r#"Spec of Some("fixture"): no such number"#;
    for (count, package) in [(1, "fails_1"), (1024, "fails_1024"), (1500, "fails_1500")] {
        let targets = list(&provider, package, hears.clone(), &token).await;
        let text = |target: &ListResponse| target.addr.to_string();
        let targets = drained(targets.expect("a list"), text, &format!("//{package}:"));
        assert_eq!(targets, (count, Some(fails.to_owned())));
    }
    let Err(why) = list(&provider, "fails_0", hears.clone(), &token).await else {
        panic!("there is nothing before its error");
    };
    assert_eq!(said(&why), fails);

    // A panic loses all items of its page. Only the first page of 1024 arrives.
    let targets = list(&provider, "panics_1500", hears, &token).await;
    let text = |target: &ListResponse| target.addr.to_string();
    let (count, why) = drained(targets.expect("a list"), text, "//panics_1500:");
    assert_eq!(count, 1024);
    let why = why.expect("an error");
    let expected = "during list(panics_1500): a panic in a list";
    assert!(why.contains(expected), "{why}");
}

/// heph has the first page, and the next one never comes. While heph waits for it, heph's only thread
/// must stay free for other work. Here that work is the cancel that ends the list.
#[test]
fn a_page_that_never_comes_blocks_nobody_and_ends_with_the_request() {
    let work = async || {
        let (provider, token) = (provider(), StdCancellationToken::new());
        let (hears, heard) = channel();
        let lists = async {
            let hears = Arc::new(Hears(hears));
            let targets = list(&provider, "endless_1024", hears, &token).await?;
            targets.collect::<anyhow::Result<Vec<_>>>()
        };
        let cancels = async {
            let noted = loop {
                match heard.try_recv() {
                    Err(TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(2)).await,
                    noted => break noted,
                }
            };
            assert_eq!(noted.as_deref(), Ok("//endless_1024:1025"));
            token.cancel();
        };
        let (listed, ()) = futures::join!(lists, cancels);
        let why = listed.map(drop).expect_err("it has no end");
        assert!(is_cancelled(&why), "{why:#}");
        assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));
    };
    let (done, ended) = channel();
    let _lost_if_it_hangs = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.expect("a runtime").block_on(work());
        done.send(())
    });
    let ended = ended.recv_timeout(LONG);
    assert_eq!(ended, Ok(()), "it panicked, or heph blocks its thread");
}

/// The answer of `call`. In round 0 its token is cancelled before the call. In each later round another
/// thread cancels the token, 10 µs later than in the round before. So the rounds together cancel before
/// the plugin has the call, while the call arrives, and after that.
async fn cancelled_in<T>(round: u64, call: impl AsyncFnOnce(&StdCancellationToken) -> T) -> T {
    let token = StdCancellationToken::new();
    let other = token.clone();
    let (begins, begun) = channel();
    let stops = std::thread::spawn(move || {
        begun.recv().expect("the call begins");
        let since = std::time::Instant::now();
        while since.elapsed() < Duration::from_micros(10 * round) {
            std::hint::spin_loop();
        }
        other.cancel();
    });
    begins.send(()).expect("the thread listens");
    if round == 0 {
        token.cancelled().await;
    }
    let answer = tokio::time::timeout(LONG, call(&token)).await;
    stops.join().expect("the other thread");
    assert!(
        answer.is_ok(),
        "round {round}: the plugin never hears of it"
    );
    answer.expect("in time")
}

const ROUNDS: std::ops::Range<u64> = 0..100;

/// A cancel that comes before the plugin has the call must reach the plugin. Otherwise the call never
/// ends. `a_cancel_reaches_a_driver` tests this for a driver's calls, and
/// `a_run_that_is_cancelled_early_ends` for a run.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_or_while_a_call_begins_is_not_lost() {
    let provider = provider();
    for round in ROUNDS {
        let (request, _heard) = heard("//a:stops");
        let why = cancelled_in(round, async |token| {
            failure_under(&provider, request, token).await
        });
        let why = why.await;
        assert!(is_cancelled(&why), "get, round {round}: {why:#}");

        // If the cancel is lost, the list answers with its first page after about a second.
        let targets = cancelled_in(round, async |token| {
            list(&provider, "endless_0", Arc::new(NoopExecutor), token).await
        });
        let why = targets.await.map(drop).expect_err("no page");
        assert!(is_cancelled(&why), "list, round {round}: {why:#}");

        let packages = cancelled_in(round, async |token| {
            let prefix = "endless_0".into();
            let request = ListPackagesRequest { prefix };
            provider.list_packages(request, token).await.map(drop)
        });
        let why = packages.await.expect_err("no page");
        assert!(is_cancelled(&why), "list_packages, round {round}: {why:#}");
    }
}

/// When heph drops a list before its end, the plugin drops it too, even while it is making a page.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_list_ends_in_the_plugin() {
    let provider = provider();
    let token = StdCancellationToken::new();
    let (hears, heard) = channel();
    let mut targets = Box::pin(list(
        &provider,
        "endless_1024",
        Arc::new(Hears(hears)),
        &token,
    ));
    // Wait until the plugin is making the second page.
    let noted = loop {
        assert!((&mut targets).now_or_never().is_none(), "it has no end");
        match heard.try_recv() {
            Err(TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(2)).await,
            noted => break noted,
        }
    };
    assert_eq!(noted.as_deref(), Ok("//endless_1024:1025"));
    drop(targets);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));

    let (hears, heard) = channel();
    let mut targets = Box::pin(list(&provider, "endless_0", Arc::new(Hears(hears)), &token));
    // The first page of this list takes about a second.
    assert!((&mut targets).now_or_never().is_none());
    drop(targets);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));
}

/// When heph drops its last handle of a plugin, everything that the plugin made is dropped: a call that
/// is still running, and the provider itself. The library stays loaded, but nothing in it runs.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_of_a_dropped_plugin_runs() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "").expect("a file");
        file
    };
    let read = |file: &Path| std::fs::read_to_string(file).expect("a file");
    let (ticks, stays) = (file("ticks"), file("stays"));
    let at = |name: &str, file: &Path| {
        let mut request = request(name);
        let args = [("file".to_owned(), file.display().to_string())];
        let (package, name) = (request.addr.package.clone(), request.addr.name.clone());
        request.addr = Addr::new(package, name, args.into());
        request
    };
    let provider = provider();
    let token = StdCancellationToken::new();
    let staying = provider.get(at("//a:stays", &stays), &token).await;
    staying.expect("a target");
    let call = provider.get(at("//a:ticks", &ticks), &token);
    let until = async |done: &dyn Fn() -> bool| {
        let waits = async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(LONG, waits).await.expect("in time");
    };
    until(&|| read(&ticks).len() > 3).await;
    assert_eq!(read(&stays), "");
    drop(call);
    drop(provider);
    until(&|| read(&ticks).ends_with("end")).await;
    until(&|| read(&stays) == "gone").await;
    let ended = read(&ticks);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(read(&ticks), ended, "it writes no more");
}

/// heph's own subscriber. It records every event in [`LINES`] and [`FIELDS`].
struct Shown;

type Line = (Level, String, String);

static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());

/// All fields of all events, from heph and from plugins. [`LINES`] leaves out the fields of an event,
/// other than its message, unless the event is from one of heph's own `plugin_*` crates.
static FIELDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl<S: Subscriber> Layer<S> for Shown {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        struct Message(String, String);
        impl Visit for Message {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.record_str(field, &format!("{value:?}"));
            }

            fn record_str(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "message" => self.0 = value.to_owned(),
                    name => self.1.push_str(&format!(" {name}={value}")),
                }
            }
        }
        event.record(&mut |field: &Field, value: &dyn std::fmt::Debug| {
            let field = format!("{field}={value:?}");
            FIELDS.lock().expect("the fields").push(field);
        });
        let mut message = Message(String::new(), String::new());
        event.record(&mut message);
        let (level, target) = (*event.metadata().level(), event.metadata().target());
        // The message of a plugin's event already has its fields as text. An event of heph's own
        // `plugin_*` crates has them apart from the message.
        let text = match target.starts_with("plugin_") {
            true => message.0 + &message.1,
            false => message.0,
        };
        let line = (level, target.to_owned(), text);
        LINES.lock().expect("the lines").push(line);
    }
}

/// Sets heph's log filter and its subscriber, once per process. heph gives the filter to every plugin
/// that it loads after this.
fn listen() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let filter = "info,host_fixture=debug,plugin_sdk=trace,plugin_abi=trace,quiet=warn,\
                      prefix::long=debug,prefix=warn";
        logs::set_plugin_log_filter(filter, None);
        let shown = tracing_subscriber::registry().with(Shown);
        tracing::subscriber::set_global_default(shown).expect("the only subscriber");
    });
}

fn lines(of: &str) -> Vec<Line> {
    let lines = LINES.lock().expect("the lines");
    let of = lines.iter().filter(|(_, target, _)| target == of);
    of.cloned().collect()
}

/// The tests put this in every part of a credential's question or answer that may hold a secret.
const SECRET: &str = "made-up-secret";

/// Fails if `text` has [`SECRET`] in it, as text or as the list of its byte values.
#[track_caller]
fn hides(text: &str) {
    assert!(!text.contains(SECRET), "{text}");
    let bytes = format!("{:?}", SECRET.as_bytes());
    assert!(!text.contains(bytes.trim_matches(['[', ']'])), "{text}");
}

/// Fails if an error shows [`SECRET`], in any of the formats that can print it.
#[track_caller]
fn error_hides(why: &anyhow::Error) {
    hides(&format!("{why:#}\n{why:?}\n{why:#?}"));
    if let Some(said) = find_diagnostic(why) {
        hides(&format!("{said:?}"));
    }
}

/// Fails if a log line recorded so far has [`SECRET`] in it.
#[track_caller]
fn log_hides() {
    let lines = LINES.lock().expect("the lines");
    let shown: Vec<&str> = lines.iter().map(|(_, _, line)| &**line).collect();
    let shown = shown.join("\n");
    drop(lines);
    hides(&shown);
}

/// A plugin's events arrive with their own target and level, and with their fields and those of their
/// spans. heph removes a secret even when its line break arrives escaped. The plugin does not send what
/// heph's filter leaves out.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_plugin_logs_reaches_heph() {
    listen();
    logs::add_log_redaction("a credential", ["a secret\nof two lines"]);
    get(&provider(), "//a:logs").await.expect("a target");
    let shown = lines("host_fixture");
    let (_, _, line) = shown
        .iter()
        .find(|(level, _, line)| *level == Level::DEBUG && line.starts_with("with fields"))
        .expect("the line");
    let (key, rest) = line.split_once(" n=").expect("the fields in their order");
    assert_eq!(rest, r#"3 fetch.url="a url""#);
    assert!(key.starts_with("with fields key="), "{key}");
    assert!(!key.contains("secret") && !key.contains("two"), "{key}");
    let warning = (
        Level::WARN,
        "quiet".to_owned(),
        r#"a warning fetch.url="a url""#.to_owned(),
    );
    assert_eq!(lines("quiet"), [warning]);
}

/// A plugin that is loaded before heph has a filter sends every line. tokio then has a span around each
/// task, and the fields of that span must not be in the plugin's lines. If other tests run in the same
/// process, heph may already have a filter, and then this test does not cover that case.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_has_no_span_of_the_runtime() {
    let before = provider();
    listen();
    get(&before, "//a:says_one_line").await.expect("a target");
    let line = (Level::INFO, "one_line".to_owned(), "a line n=1".to_owned());
    assert_eq!(lines("one_line"), [line]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_create_that_fails_logs_reaches_heph() {
    listen();
    loaded("fails").expect_err("no plugin");
    let line = r#"it is about to fail tried="all""#.to_owned();
    let line = (Level::ERROR, "host_fixture".to_owned(), line);
    let shown = lines("host_fixture");
    assert!(shown.contains(&line), "{shown:?}");
}

/// heph's process supervisor. It records each `track` and `untrack` in [`SUPERVISED`].
#[derive(Debug)]
struct Supervisor;

static SUPERVISED: Mutex<Vec<(&str, i32)>> = Mutex::new(Vec::new());

fn supervise(what: &'static str, pid: i32) {
    SUPERVISED.lock().expect("the calls").push((what, pid));
}

impl SupervisorSink for Supervisor {
    fn track(&self, pid: i32) -> anyhow::Result<()> {
        supervise("track", pid);
        Ok(())
    }

    fn untrack(&self, pid: i32) -> anyhow::Result<()> {
        supervise("untrack", pid);
        Ok(())
    }

    fn register_fuse_root(&self, _: &Path) -> anyhow::Result<()> {
        anyhow::bail!("no op for it")
    }
}

/// heph's supervisor tracks each process of a plugin until the process ends. When heph drops the plugin,
/// it kills the process that is left. Dropping another plugin of the same library does not kill it.
#[tokio::test(flavor = "multi_thread")]
async fn the_processes_of_a_plugin_are_tracked_and_end_with_it() {
    init_with_sink(Box::new(Supervisor));
    let (first, second) = (provider(), provider());

    let ran = pid(&get(&first, "//a:runs").await.expect("a target"));
    assert_eq!(supervised(ran), ["track", "untrack"]);

    let dir = tempfile::tempdir().expect("a directory");
    let left = Left::by(&first, "leaves", &dir.path().join("process")).await;
    drop(second);
    left.lives().await;
    drop(first);
    left.ends().await;
}

/// The calls that heph's supervisor got for the process `pid`, in order.
fn supervised(pid: i32) -> Vec<&'static str> {
    let calls = SUPERVISED.lock().expect("the calls");
    let of = calls.iter().filter(|(_, of)| *of == pid);
    of.map(|(what, _)| *what).collect()
}

fn pid(found: &GetResponse) -> i32 {
    says(found).expect("a pid").parse().expect("a pid")
}

/// A process that a target of the fixture started and left running. The fixture writes `ended` to `file`
/// when the process has ended.
struct Left {
    pid: i32,
    file: PathBuf,
}

impl Left {
    async fn by(provider: &RemoteProvider, target: &str, file: &Path) -> Self {
        std::fs::write(file, "").expect("a file");
        let mut request = request("//a:a");
        let args = [("file".to_owned(), file.display().to_string())];
        request.addr = Addr::new("a".into(), target.to_owned(), args.into());
        let token = StdCancellationToken::new();
        let found = provider.get(request, &token).await.expect("a target");
        Self {
            pid: pid(&found),
            file: file.to_owned(),
        }
    }

    fn read(&self) -> String {
        std::fs::read_to_string(&self.file).expect("a file")
    }

    async fn lives(&self) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(self.read(), "");
        assert_eq!(supervised(self.pid), ["track"]);
    }

    /// Waits until the process ends. The supervisor must hear of the end once, even if several plugins
    /// tracked the process.
    async fn ends(&self) {
        let ends = async {
            while self.read() != "ended" {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(LONG, ends).await.expect("it ends");
        assert_eq!(supervised(self.pid), ["track", "untrack"]);
    }
}

/// A process that the plugin starts from its own thread may serve every engine that has the library
/// loaded, for example a server that they share. So the process ends with the last plugin of the library,
/// even if that plugin was loaded after the process started. The language server has two engines for a
/// while when it opens its engine again.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_of_no_call_ends_with_the_last_plugin_of_its_library() {
    init_with_sink(Box::new(Supervisor));
    let dir = tempfile::tempdir().expect("a directory");
    // This test needs its own copy of the library. Otherwise a plugin of another test could be the last
    // one of the library.
    let own = dir.path().join("own.so");
    std::fs::copy(library(), &own).expect("a library of its own");
    let provider = || {
        let given = given("fixture", dir.path());
        only(load(&own, &given, Handle::current()).expect("a plugin"))
    };
    for (case, second_is_later, first_ends_first) in [
        ("both there, the first ends", false, true),
        ("both there, the second ends", false, false),
        ("one comes later, the first ends", true, true),
        ("one comes later, that one ends", true, false),
    ] {
        eprintln!("{case}");
        let first = provider();
        let early = (!second_is_later).then(&provider);
        let left = Left::by(&first, "leaves_from_a_thread", &dir.path().join(case)).await;
        let second = early.unwrap_or_else(&provider);
        let (ends, stays) = match first_ends_first {
            true => (first, second),
            false => (second, first),
        };
        drop(ends);
        left.lives().await;
        drop(stays);
        left.ends().await;
    }
}

/// Here the provider outlives the holds. It stands for anything that keeps the plugin for longer than its
/// engine, such as a runner's shutdown that never returns. If a process starts after the last hold is
/// dropped, heph kills it immediately, because nothing later would end it.
#[tokio::test(flavor = "multi_thread")]
async fn the_processes_of_a_plugin_end_with_the_last_hold_on_them() {
    init_with_sink(Box::new(Supervisor));
    let Held(provider, hold) = provider();
    let dir = tempfile::tempdir().expect("a directory");
    let leave = async |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "").expect("a file");
        let mut request = request("//a:a");
        let args = [("file".to_owned(), file.display().to_string())];
        request.addr = Addr::new("a".into(), "leaves".to_owned(), args.into());
        let token = StdCancellationToken::new();
        provider.get(request, &token).await.expect("a target");
        file
    };
    let read = |file: &Path| std::fs::read_to_string(file).expect("a file");
    let ended = async |file: &Path| {
        let ends = async {
            while read(file) != "ended" {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(LONG, ends).await.expect("it ends");
    };

    let first = leave("first").await;
    let other = hold.clone();
    drop(hold);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(read(&first), "", "a hook has the other hold");
    drop(other);
    ended(&first).await;
    let late = leave("late").await;
    ended(&late).await;
}

/// When heph drops a plugin, a pid that the plugin reported may belong to another process. So heph kills
/// only a process that is still its own child. Here the pid is that of a grandchild, which leads a process
/// group as a plugin's process does.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_is_not_hephs_child_outlives_the_plugin_that_named_it() {
    init_with_sink(Box::new(Supervisor));
    // Without `<&3`, a `cat` started with `&` could read from /dev/null instead of the pipe.
    let script = "exec 3<&0; set -m; cat <&3 & echo $!; wait";
    let mut shell = Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("a shell");
    let mut stdin = shell.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(shell.stdout.take().expect("stdout"));
    let mut read = || {
        let mut line = String::new();
        stdout.read_line(&mut line).expect("a line");
        line.trim().to_owned()
    };
    let named = read();

    let provider = provider();
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("process");
    std::fs::write(&file, "").expect("a file");
    for (name, arg, value) in [
        ("names", "pid", named),
        ("leaves", "file", file.display().to_string()),
    ] {
        let mut request = request("//a:a");
        let args = [(arg.to_owned(), value)];
        request.addr = Addr::new("a".into(), name.to_owned(), args.into());
        let token = StdCancellationToken::new();
        provider.get(request, &token).await.expect("a target");
    }
    drop(provider);
    // When the process of `leaves` has ended, heph has killed the plugin's processes.
    let ends = async {
        while std::fs::read_to_string(&file).expect("a file") != "ended" {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(LONG, ends).await.expect("it ends");
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The write fails if heph killed the `cat`. The assertion below reports that.
    drop(stdin.write_all(b"ping\n"));
    assert_eq!(read(), "ping");
    drop(stdin);
    shell.wait().expect("the shell ends");
}

/// A target that needs itself, directly or through another target, fails with an error that shows the
/// cycle. Each step of the cycle goes through the library and from there into the engine.
#[tokio::test(flavor = "multi_thread")]
async fn a_ring_of_targets_is_a_cycle() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let mut engine = Engine::new(Config::for_tests(dir.path())).expect("an engine");
    let Held(provider, _hold) = provider();
    let parts = |_: &PluginInit| {
        Ok(PluginParts {
            provider: Some(Box::new(provider)),
            ..PluginParts::default()
        })
    };
    engine.register_plugin("fixture", parts).expect("a plugin");
    let engine = Arc::new(engine);
    for (addr, ring) in [
        ("//a:one", "//a:one → //a:two → //a:one"),
        ("//a:itself", "//a:itself → //a:itself"),
    ] {
        let what = parse_addr(addr).expect("an address");
        let all = ResultOptions::default();
        let state = engine.new_state();
        let result = engine
            .clone()
            .result_addr(state.clone(), &what, OutputMatcher::All, &all);
        let result = tokio::time::timeout(LONG, result).await;
        result.expect("it does not hang").err().expect("a cycle");
        let failures = state.take_failures();
        let said = failures.iter().flat_map(|failure| {
            let record = &failure.record;
            std::iter::once(&record.diagnostic.message).chain(&record.causes)
        });
        let said: Vec<&String> = said.collect();
        assert!(said.iter().any(|text| text.contains(ring)), "{said:?}");
    }
}
