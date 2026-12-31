//! What ending an engine does to the processes its plugins started, with a
//! real library. Two engines that load the library share one copy of its code,
//! but the library records separately what it started for each engine.
//!
//! The library is `fixture/process_plugin.rs`, an example of this crate. Cargo
//! builds it when all of the crate's tests are run, but not for
//! `--test library_end` alone. In that case, run
//! `cargo build -p engine --example process_plugin` first, and again after each
//! change to it.

mod support;

use engine::engine::config_yaml::{PluginIdentifier, PluginSpec};
use engine::engine::{Config, Engine};
use hcore::events::{BuildEvent, BuildEventKind};
use hplugin::function::{FnArgs, FnCallContext};
use std::path::Path;
use support::{Plugin, Process, socket};

/// Held by each test: on macOS, a process started while another test makes a
/// socket pair could inherit it, and then that socket never ends.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A new engine that loads `plugin`, and the process its `create` started.
fn load(plugin: &Plugin, gate: Option<i32>) -> Loaded {
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let mut engine = Engine::new(Config::for_tests(root.path())).expect("engine");
    let (process, fd) = socket();
    let options = [("process", Some(fd)), ("gate", gate)];
    let options = options
        .into_iter()
        .filter_map(|(name, fd)| Some((name, fd?.into())));
    plugin
        .register(&mut engine, "procs", &["hooks"], options)
        .expect("load the plugin");
    Loaded {
        engine,
        process: Process(process),
        _root: root,
    }
}

struct Loaded {
    engine: Engine,
    process: Process,
    _root: hcore::fsutil::TempDir,
}

/// The language server opens its next engine before it ends the current one. Each
/// engine has its own connection to the library. The library reports a process
/// over the connection of the engine that it started the process for.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_processes_end_with_the_engine_that_loaded_it() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let plugin = Plugin::new("process_plugin");
    let mut first = load(&plugin, None);
    let mut second = load(&plugin, None);

    first.engine.close().await;
    drop(first.engine);
    first.process.assert_ended();
    assert!(second.process.answers(), "it is the second engine's");

    second.engine.close().await;
    drop(second.engine);
    second.process.assert_ended();

    // The library's code is still loaded, and must work for a new engine.
    let mut third = load(&plugin, None);
    assert!(third.process.answers());
    drop(third.engine);
    third.process.assert_ended();
}

/// An engine with a host of `plugin` and a guest on that host, and the process that each started.
fn with_a_guest(plugin: &Plugin, root: &Path) -> (Engine, [Process; 2]) {
    let mut engine = Engine::new(Config::for_tests(root)).expect("engine");
    let ((by_host, host_fd), (by_guest, guest_fd)) = (socket(), socket());
    let options = [("process", host_fd.into()), ("is_a_host", true.into())];
    let host = plugin.named("procs", &["hosts"], options);
    let manifest = serde_json::json!({
        "manifest": 1,
        "name": "guest",
        "version": "test",
        "host": {"name": "procs.here", "requires": 1},
        "entries": {"functions": "note"},
        "assets": {"note": [{"local": "note"}]},
    });
    let at = plugin.dir.path().join("guest.json");
    std::fs::write(&at, manifest.to_string()).expect("the guest's manifest");
    let guest = PluginSpec {
        identifier: PluginIdentifier::Path(at.display().to_string()),
        options: [("process".to_owned(), guest_fd.into())].into(),
        checksum: None,
        remote_cache_writes: false,
    };
    let plugins = [host.expect("the host's manifest"), guest];
    engine.register_plugins(&plugins).expect("load both");
    (engine, [by_guest, by_host].map(Process))
}

/// Closing an engine ends the processes of its host and its guest, even while the engine still exists
/// and holds both. The processes of another engine keep running, and its guest answers.
#[tokio::test(flavor = "multi_thread")]
async fn two_engines_have_two_guests() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let plugin = Plugin::new("process_plugin");
    let roots = [(); 2].map(|()| hcore::fsutil::tempdir().expect("tempdir"));
    let [(first, mut of_first), (second, mut of_second)] = roots
        .each_ref()
        .map(|root| with_a_guest(&plugin, root.path()));
    assert!(of_first.iter_mut().all(Process::answers));

    first.close().await;
    of_first.iter_mut().for_each(Process::assert_ended);
    assert!(of_second.iter_mut().all(Process::answers));
    let functions = second.function_registry();
    let nothing = functions.resolve("guest", "nothing").expect("a function");
    let ctx = FnCallContext::new("a", roots[1].path());
    let called = nothing.func.call(&ctx, FnArgs::default()).await;
    called.map(drop).expect("an answer");

    second.close().await;
    of_second.iter_mut().for_each(Process::assert_ended);
    drop((first, second));
}

/// A hook handles its last events after its engine is gone, and may need the
/// processes that its plugin started to do so.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_processes_live_until_its_hook_is_done() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let plugin = Plugin::new("process_plugin");
    let (gate, fd) = socket();
    let mut loaded = load(&plugin, Some(fd));
    for hook in loaded.engine.hooks() {
        hook.on_event(&BuildEvent {
            at_unix_ms: 1,
            kind: BuildEventKind::ResultStart {
                addr: "//a:b".into(),
            },
            fetch: None,
        });
    }

    loaded.engine.close().await;
    assert!(loaded.process.answers(), "the hook was not closed");
    drop(loaded.engine);
    assert!(loaded.process.answers(), "the hook is not done");

    drop(gate);
    loaded.process.assert_ended();
}
