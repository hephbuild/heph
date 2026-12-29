//! A plugin out of a real library, through heph's own `Provider` trait. The plugin is
//! `fixture/plugin.rs`.

#[path = "library/all_off.rs"]
mod all_off;
#[path = "library/asks.rs"]
mod asks;
#[path = "library/assets.rs"]
mod assets;
#[path = "library/caches.rs"]
mod caches;
#[path = "library/declares.rs"]
mod declares;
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
#[path = "library/older_heph.rs"]
mod older_heph;
#[path = "library/outputs.rs"]
mod outputs;
#[path = "library/packs.rs"]
mod packs;
#[path = "library/presenters.rs"]
mod presenters;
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
#[path = "library/source_ends.rs"]
mod source_ends;
#[path = "library/sources.rs"]
mod sources;
#[path = "library/supervisor.rs"]
mod supervisor;
#[path = "library/unknown_event.rs"]
mod unknown_event;
// What `#[derive(Spec)]` writes in `fixture/enters.rs` names both at the root of the crate.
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
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;
use tokio::runtime::Handle;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

/// What cargo built of `fixture/plugin.rs`, beside this test.
fn library() -> PathBuf {
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
    let exe = std::env::current_exe().expect("this test's path");
    let name = format!("examples/{DLL_PREFIX}host_fixture{DLL_SUFFIX}");
    let mut found = exe.ancestors().map(|dir| dir.join(&name));
    let found = found.find(|library| library.exists());
    let library = found.ok_or(RUN).expect("the library is not built");
    static STALE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let changed = || changed_since(&library).expect("what the library was built from");
    let stale = STALE.get_or_init(changed).as_deref();
    assert!(
        stale.is_none(),
        "{library:?} is stale: {stale:?} has changed since; {RUN}"
    );
    library
}

/// Only this builds the library. With a test's name, `--test` or `--example`, cargo leaves the one
/// that was there, whatever has changed since; the same with `--no-run` before that helps.
const RUN: &str = "run all tests of the crate, with no name: \
                   cargo test -p plugin-runtime";

/// A file that `library` was built from and that is newer, or is no more. Cargo has the list beside
/// it, with the files of every crate of the workspace that is in it.
fn changed_since(library: &Path) -> anyhow::Result<Option<PathBuf>> {
    use anyhow::Context as _;
    let list = library.with_extension("d");
    let list = std::fs::read_to_string(&list).with_context(|| list.display().to_string())?;
    let list = list.trim_end().split_once(": ");
    let (_, sources) = list.context("cargo's list is not `library: sources`")?;
    let built = library.metadata().and_then(|library| library.modified());
    let built = built.context("when the library was built")?;
    // A space in a path has a backslash before it.
    let sources = sources.replace("\\ ", "\0");
    let mut sources = sources.split(' ').map(|path| path.replace('\0', " "));
    let changed = |path: &String| {
        let at = std::fs::metadata(path).and_then(|source| source.modified());
        at.map_or(true, |at| at > built)
    };
    Ok(sources.find(changed).map(PathBuf::from))
}

/// Else the tests that one runs by name are of the plugin as it was.
#[test]
fn a_library_older_than_a_source_is_stale() {
    let dir = tempfile::tempdir().expect("a directory");
    let [library, first, second] =
        ["libit.so", "first.rs", "a second.rs"].map(|name| dir.path().join(name));
    let at = |path: &Path, second: u64| {
        let file = std::fs::File::create(path).expect("a file");
        let time = std::time::UNIX_EPOCH + Duration::from_secs(second);
        file.set_modified(time).expect("its time");
    };
    let list = format!(
        "{}: {} {}\n",
        library.display(),
        first.display(),
        second.display().to_string().replace(' ', "\\ ")
    );
    std::fs::write(dir.path().join("libit.d"), list).expect("the list");
    let changed = || changed_since(&library).expect("a list and a library");

    at(&library, 5);
    at(&first, 4);
    at(&second, 5);
    assert_eq!(changed(), None);
    at(&second, 6);
    assert_eq!(changed(), Some(second));
    std::fs::remove_file(&first).expect("no source");
    assert_eq!(changed(), Some(first));
}

/// Compiles `source`, C, into a library in `dir`. What it calls may be nowhere. A missing compiler
/// fails the test: a skip would read as a pass.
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

fn load(library: &Path, given: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    plugin_runtime::load::load(library, given, runtime)
}

/// Its manifest says what its hello does, or it is refused before anything of the plugin is made.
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

/// It is refused with a manifest, without one, and where a manifest is written for it. None of its
/// functions is called: each would end this process.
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

/// What it says is what its manifest is written from: also of a library that needs what this heph has
/// not, and whatever the user holds back of heph.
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

    // As the engine has it, with the kinds, from a plugin that has a component of one.
    // A release's library, and one that begins with a digit, is no plugin's name.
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

/// A component as an engine has it: beside what keeps its plugin's processes.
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

/// The spec arrives, and what wrote it ran on a thread of the plugin's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_target_comes_out_of_a_library() {
    let provider = provider();
    let found = get(&provider, "//a:source").await.expect("a target");
    assert!(
        says(&found) == Some(include_str!("../fixture/plugin.rs")),
        "the library is stale; {RUN}"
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
    let texts: Vec<String> = why.chain().map(ToString::to_string).collect();
    assert_eq!(texts, ["reading the target", "no such file"]);
}

/// What stops it before heph has a component of it is the error: that `create` failed or panicked, or a
/// name or a number of components that heph does not take, whatever their kind.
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

/// Whatever the kind, the error names the plugin and the component. One that panics in its name has
/// none yet. A function's name and declaration are data, so no code of the author's runs for them. What
/// heph can do without is in `library/declares.rs`.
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

/// Typed, and with the plugin's name, version and manifest: it is the whole message.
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

/// The options with each kind of value as written, and the paths. The plugin's directory is there
/// before the plugin is, and stays as it was when it is loaded again. An empty root is odd, and not a
/// missing one.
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
        // A tag arrives as a map of one entry.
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

/// Paths cross as text.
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

/// heph, as a plugin's call sees it: says what the plugin notes, and when nobody has it any more.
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
        // Whoever has stopped listening does not mind.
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

/// Long enough for any machine. Only a failure waits for all of it.
const LONG: Duration = Duration::from_secs(30);

/// Nobody has polled the call, and the plugin is at work. It stops once the call is dropped, and
/// gives back what it had for it.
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

/// What a call has started beside itself has only the call's token to stop by. A dropped call cancels it.
/// One that has answered does not: what is still there is so on purpose.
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

/// The plugin hears of the cancel, and its own answer is what heph gets.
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

/// heph asks an error what it is, and not what it says. Where it was made, and who made it, is heph's
/// to say.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_error_keeps_its_type() {
    let provider = provider();
    let why = failure(&provider, request("//a:is_diagnosed")).await;
    let said = find_diagnostic(&why).expect("a diagnostic");
    assert_eq!(said.message, "bad name");
    assert_eq!(said.stage, Stage::Spec);
    assert_eq!(said.plugin.as_deref(), Some("fixture"));
    assert_eq!(why.to_string(), "reading the target");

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

/// A plugin that says that it was cancelled has failed, unless heph wanted it to stop: nothing would
/// report the failure otherwise, and heph would end as if its user had stopped it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_that_heph_did_not_ask_for_is_a_failure() {
    let provider = provider();
    let why = failure(&provider, request("//a:gives_up")).await;
    assert!(!is_cancelled(&why), "{why:#}");
    let texts: Vec<String> = why.chain().map(ToString::to_string).collect();
    assert_eq!(texts, ["giving up", "cancelled"]);

    let why = loaded("gives_up").expect_err("no plugin");
    assert!(!is_cancelled(&why), "{why:#}");
    let texts = format!("{why:#}");
    assert_eq!(texts, "starting the plugin \"gives_up\": cancelled");

    // It gave up by itself. That heph wants the same by then is enough.
    let token = StdCancellationToken::new();
    token.cancel();
    let why = failure_under(&provider, request("//a:gives_up"), &token).await;
    assert!(is_cancelled(&why), "{why:#}");
}

/// heph, whose every build fails so.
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

/// The plugin asks, heph fails, and the plugin passes that on: a cycle and a cancel are still what
/// they were, and anything else says whose failure it is.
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

    // heph's work for the plugin stops with the request that heph asked the plugin in.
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
    // An error has one type. The exit is words under the diagnostic.
    let texts: Vec<String> = why.chain().map(ToString::to_string).collect();
    assert_eq!(texts, [blames, "process exited with status 3"]);
}

/// heph, which panics whatever it is asked.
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

/// A panic of heph's says that it is heph's, also where heph answers on the plugin's own thread.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_of_hephs_says_that_it_is() {
    let provider = provider();
    for (addr, question) in [("//a:itself", "note_dep"), ("//a:asks", "result")] {
        let request = GetRequest {
            executor: Arc::new(Panics),
            ..request(addr)
        };
        let why = failure(&provider, request).await;
        let texts: Vec<String> = why.chain().map(ToString::to_string).collect();
        let blames = format!("plugin `fixture`: host callback `{question}` failed");
        let panicked = "heph panicked while it worked for a plugin: a bug in heph";
        assert_eq!(texts, [blames.as_str(), panicked]);
    }
}

const PANIC: &str = "plugin `fixture` panicked in provider `fixture.targets` during \
                     get(//a:panics): a panic in get";

/// The error has the panic's text. The next call is answered as ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_is_an_error() {
    let provider = provider();
    let Err(GetError::Other(why)) = get(&provider, "//a:panics").await else {
        panic!("it fails");
    };
    let why = why.to_string();
    assert!(why.starts_with(PANIC), "{why}");
    get(&provider, "//a:thread").await.expect("a target");
}

/// The panic hook of a library's own `std` writes to the process's stderr, which no test harness
/// catches. So the test above runs in a process of its own here.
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

/// How many items come before the error, if one does, and that nothing comes after it.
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

/// A list is whole whatever the number of its pages, and an author's error or panic comes behind the
/// items before it.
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
        // The author's iterator asked heph, after the first page, and gives heph back at its end.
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
    // heph says the stage and the plugin, on each page.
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

    // A page with a panic in it is lost.
    let targets = list(&provider, "panics_1500", hears, &token).await;
    let text = |target: &ListResponse| target.addr.to_string();
    let (count, why) = drained(targets.expect("a list"), text, "//panics_1500:");
    assert_eq!(count, 1024);
    let why = why.expect("an error");
    let expected = "during list(panics_1500): a panic in a list";
    assert!(why.contains(expected), "{why}");
}

/// heph has the first page, and the next one doesn't come. heph's only thread has other work meanwhile,
/// here the cancel that ends the list.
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

/// The answer of `call`, whose token is cancelled before it in round 0. In each later round a thread
/// cancels it, 10 µs later than in the one before: before the plugin has the call, while it arrives, or
/// after.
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

/// A cancel that comes before the plugin has the call isn't lost: the call would never end. The same for
/// a driver's calls is `a_cancel_reaches_a_driver`, and for a run `a_run_that_is_cancelled_early_ends`.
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

        // A list that hears nothing of it answers its first page after a second.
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

/// Whoever stops in the middle of a list leaves nothing in the plugin, also while it lists.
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
    // Until the plugin is at the second page.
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
    // Its first page takes a second.
    assert!((&mut targets).now_or_never().is_none());
    drop(targets);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));
}

/// With the last of heph's handles goes everything that the plugin made: a call that was under way,
/// and the provider itself. Its library stays, and nothing in it runs.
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

/// heph's own subscriber, which shows whatever arrives.
struct Shown;

type Line = (Level, String, String);

static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());

/// All fields of all events, whoever they are of. A line above has those of heph's own only.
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
        // A plugin's line is all text. One of heph's own has its fields.
        let text = match target.starts_with("plugin_") {
            true => message.0 + &message.1,
            false => message.0,
        };
        let line = (level, target.to_owned(), text);
        LINES.lock().expect("the lines").push(line);
    }
}

/// Every plugin that is loaded from now on is asked for this much.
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

/// In every part of a credential's question or answer that may have a secret.
const SECRET: &str = "made-up-secret";

/// [`SECRET`] is not in `text`, also not as the numbers of its bytes.
#[track_caller]
fn hides(text: &str) {
    assert!(!text.contains(SECRET), "{text}");
    let bytes = format!("{:?}", SECRET.as_bytes());
    assert!(!text.contains(bytes.trim_matches(['[', ']'])), "{text}");
}

/// Nor is it in an error, however it is shown.
#[track_caller]
fn error_hides(why: &anyhow::Error) {
    hides(&format!("{why:#}\n{why:?}\n{why:#?}"));
    if let Some(said) = find_diagnostic(why) {
        hides(&format!("{said:?}"));
    }
}

/// Nor in a line of any log that came until now.
#[track_caller]
fn log_hides() {
    let lines = LINES.lock().expect("the lines");
    let shown: Vec<&str> = lines.iter().map(|(_, _, line)| &**line).collect();
    let shown = shown.join("\n");
    drop(lines);
    hides(&shown);
}

/// They arrive under their own target and level, with their fields and the spans'. heph finds a
/// secret also where its line break is escaped in the end. What its filter leaves out is not sent.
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

/// A plugin that is loaded before heph has a filter sends every line, and tokio has a span around
/// each task then. Its fields are not in the plugin's lines. Among the other tests, in one process,
/// there may be a filter already.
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

/// What heph's supervisor hears.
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

/// heph's supervisor has each of them until it ends, and heph ends the one that is left when the
/// plugin goes. Another plugin of the same library, loaded later, has nothing to do with it.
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

/// What heph's supervisor heard of a process.
fn supervised(pid: i32) -> Vec<&'static str> {
    let calls = SUPERVISED.lock().expect("the calls");
    let of = calls.iter().filter(|(_, of)| *of == pid);
    of.map(|(what, _)| *what).collect()
}

fn pid(found: &GetResponse) -> i32 {
    says(found).expect("a pid").parse().expect("a pid")
}

/// A process that a target of the fixture started and left, and the file that says when it has ended.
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

    /// The supervisor hears of it once, whoever else was told.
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

/// What the plugin starts from a thread of its own may be for any engine that has the library, as a
/// server that all of them share is: it ends with the last, whichever that is, also with one that came
/// after it. The language server has two for a while when it opens its engine again.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_of_no_call_ends_with_the_last_plugin_of_its_library() {
    init_with_sink(Box::new(Supervisor));
    let dir = tempfile::tempdir().expect("a directory");
    // The plugins of other tests are none of this library's.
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

/// The provider stands for whatever keeps the plugin for longer than its engine, such as a runner's
/// shutdown that never returns. A process that comes after the end has no later one to go with.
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

/// A number that a plugin named may belong to another process when the plugin goes. heph only ends what
/// is still a child of its own: here it is a grandchild, which leads a group as a plugin's process does.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_is_not_hephs_child_outlives_the_plugin_that_named_it() {
    init_with_sink(Box::new(Supervisor));
    // `&` would give the `cat` /dev/null to read.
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
    // By then heph has ended the plugin's processes.
    let ends = async {
        while std::fs::read_to_string(&file).expect("a file") != "ended" {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(LONG, ends).await.expect("it ends");
    tokio::time::sleep(Duration::from_millis(50)).await;

    // It fails if nobody is left to read it.
    drop(stdin.write_all(b"ping\n"));
    assert_eq!(read(), "ping");
    drop(stdin);
    shell.wait().expect("the shell ends");
}

/// A target that needs itself, by way of another one or directly, fails with the ring. Each step of
/// it goes through the library, and into the engine from there.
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
