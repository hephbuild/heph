//! What ending an engine does to the processes its plugins started, with a
//! real library: two engines that load it share one copy of its code, and so
//! one record of what it started.
//!
//! The library is `fixture/process_plugin.rs`, an example of this crate. Cargo
//! builds it when all of the crate's tests are run, but not for
//! `--test library_end` alone: `cargo build -p engine --example process_plugin`
//! first, and after a change to it.

mod support;

use engine::engine::{Config, Engine};
use hcore::events::{BuildEvent, BuildEventKind};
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

/// The language server's case: it opens its next engine before it ends the one
/// that runs. The library keeps the first engine's supervisor handle, so what
/// it starts for the second is reported through the first one's.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_processes_end_with_the_last_engine_that_loaded_it() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let plugin = Plugin::new("process_plugin");
    let mut first = load(&plugin, None);
    let mut second = load(&plugin, None);

    first.engine.close().await;
    drop(first.engine);
    assert!(second.process.answers(), "it is the second engine's");
    assert!(first.process.answers(), "nobody knows that it is not");

    second.engine.close().await;
    drop(second.engine);
    first.process.assert_ended();
    second.process.assert_ended();

    // The code is still loaded, and starts over with the next engine.
    let mut third = load(&plugin, None);
    assert!(third.process.answers());
    drop(third.engine);
    third.process.assert_ended();
}

/// A hook handles its last events after its engine is gone, and may need what
/// its plugin started for that.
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
