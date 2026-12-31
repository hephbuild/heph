//! [`linked`] loads a plugin that is linked into this process. The plugin and heph talk over the same
//! interface as for a plugin in a library.
//!
//! This test is a separate binary, because a process has only one log subscriber and one process tracker.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod old_sources;

use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hproc::process_supervisor::tracker;
use plugin_runtime::load::{Load, linked};
use plugin_sdk::{CreateCx, Exported, Library, Plugin, PluginDef};
use std::io::{Read as _, Seek as _};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;

struct Toy;

impl Exported for Toy {
    const DEF: PluginDef = PluginDef::new(build);
    const SOFTWARE: &'static str = "toy 1.2.3";
}

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    anyhow::ensure!(!cx.options.contains_key("broken"), "the option is broken");
    Ok(Plugin::new().function(PluginFnDef {
        name: "says".to_owned(),
        signature: FnSignature {
            positional: Vec::new(),
            named: Vec::new(),
            variadic: Some(Param::required("rest", ParamType::String)),
            returns: ParamType::String,
        },
        doc: "What it does.".to_owned(),
        func: Arc::new(Says(cx.state_dir.display().to_string())),
    }))
}

/// Logs, reports a process, and answers with the plugin's directory.
struct Says(String);

#[async_trait::async_trait]
impl PluginFn for Says {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        tracing::warn!("a line of the plugin's");
        // This test starts no supervisor, so heph's own tracker returns an error.
        let told = tracker().track(4_000_000);
        anyhow::ensure!(told.is_err(), "the tracker is not heph's own");
        Ok(FnOutcome::from(Value::String(self.0.clone())))
    }
}

fn load(home: &Path) -> Load {
    Load {
        name: "toy".to_owned(),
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

/// A plugin in a library installs its own log subscriber and process tracker. A linked plugin must not,
/// because they would take the place of heph's. What they send to heph would then come back to them, and
/// the call would never end.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_linked_plugin_says_does_not_come_back_to_it() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let loaded = linked::<Library<Toy>>(&load(home.path()), Handle::current())?;

    // heph can still set the global subscriber, although a plugin already runs.
    let mut log = tempfile::tempfile()?;
    let to = Mutex::new(log.try_clone()?);
    let heph = tracing_subscriber::fmt().with_writer(to).with_ansi(false);
    tracing::subscriber::set_global_default(heph.finish())?;

    let [says] = loaded.functions.as_slice() else {
        anyhow::bail!("not one function: {loaded:?}");
    };
    assert_eq!((says.name.as_str(), &*says.doc), ("says", "What it does."));
    let root = Path::new("/workspace");
    let cx = FnCallContext { pkg: "", root };
    let call = says.func.call(&cx, FnArgs::default());
    let answer = tokio::time::timeout(Duration::from_secs(20), call).await??;
    let state = home.path().join("plugin-state/toy").display().to_string();
    assert_eq!(answer.value(), &Value::String(state));

    let mut text = String::new();
    log.rewind()?;
    log.read_to_string(&mut text)?;
    assert_eq!(text.matches("a line of the plugin's").count(), 1, "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_linked_plugin_that_does_not_start_says_why() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut load = load(home.path());
    load.options.insert("broken".to_owned(), true.into());
    let why = linked::<Library<Toy>>(&load, Handle::current()).expect_err("a refusal");
    let why = format!("{why:#}");
    assert!(why.starts_with("starting the plugin \"toy\""), "{why}");
    assert!(why.contains("the option is broken"), "{why}");
    Ok(())
}
