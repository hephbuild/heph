//! A plugin written in a test, as heph has it once it is loaded: over the plugin interface that a
//! library's crosses, without a library ([`linked`] says what is missing then).
//!
//! For the plugins in heph's own tree only. It turns on `in-tree`, which makes heph's types
//! exhaustive in the whole build: a struct literal compiles in the tests that breaks an author's code
//! with the next field. The author of any other plugin uses `heph tool plugin check` and `heph run`
//! in a small workspace (`docs/PLUGINS.md`, "Authoring a native plugin").
//!
//! ```ignore
//! .with_plugin("fake", move |init| {
//!     plugin_testkit::parts("fake", &init.root, &init.home, |_| Ok(Plugin::new().source(source)))
//! })
//! ```
//!
//! All of it has to be called in a tokio runtime, where heph then works for the plugin. The thread
//! waits until `make` is done. Under a plain `#[tokio::test]` it is the only one, so a `make` that
//! calls a function (`cx.functions`) or reads an asset (`cx.assets`) waits for ever: such a test
//! needs `#[tokio::test(flavor = "multi_thread")]`. What the components ask later is no matter.

#[expect(clippy::expect_used, clippy::panic, reason = "for tests")]
pub mod same;

mod guest;
mod over;
mod release;

pub use guest::guest;
pub use over::over;
pub use plugin_runtime::components::host::RemoteHost;
pub use plugin_runtime::load::{Load, Loaded};
pub use plugin_sdk::{CreateCx, Plugin};
pub use release::release_manifest;

use anyhow::Context as _;
use hengine::engine::PluginParts;
use hengine::engine::plugin_host::linked_parts;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::CredentialPresenter;
use hplugin::credential::source::CredentialSource;
use hplugin::function::{FunctionSlot, PluginFnDef};
use plugin_runtime::load::linked;
use plugin_sdk::{Exported, Library, PluginDef};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::runtime::Handle;

type Make = Box<dyn FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send>;

/// What makes each plugin that is being loaded, by the option that names it: a [`PluginDef`] has a
/// plain function, which holds nothing.
static MADE: Mutex<BTreeMap<u64, Make>> = Mutex::new(BTreeMap::new());
const KEY: &str = "plugin-testkit";

struct Made;

impl Exported for Made {
    const DEF: PluginDef = PluginDef::new(|mut cx| {
        let key = cx.options.remove(KEY).and_then(|key| key.as_u64());
        let key = key.context("the plugin has no number")?;
        let make = MADE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        make.context("the plugin was made already")?(cx)
    });
    const SOFTWARE: &'static str = "plugin-testkit";
}

/// The plugin `name` of the workspace `root` with heph's home at `home`, without options, for
/// [`loaded_with`] and [`parts_with`].
///
/// It can call no plugin's function. One that does takes the engine's:
/// `Load { functions: init.functions.clone(), ..load("fake", &init.root, &init.home) }`.
pub fn load(name: &str, root: &Path, home: &Path) -> Load {
    Load {
        name: name.to_owned(),
        version: None,
        manifest: None,
        options: BTreeMap::new(),
        workspace_root: root.to_owned(),
        home: home.to_owned(),
        skip_dirs: Vec::new(),
        skip_globs: Vec::new(),
        functions: FunctionSlot::new(),
        assets: None,
        switches: Default::default(),
    }
}

/// `make`'s plugin, loaded. [`Loaded::hold`] says what has to be kept.
pub fn loaded(
    name: &str,
    root: &Path,
    home: &Path,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<Loaded> {
    loaded_with(load(name, root, home), make)
}

/// [`loaded`], as `load` says.
pub fn loaded_with(
    mut load: Load,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<Loaded> {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let runtime = Handle::try_current().context("a plugin is loaded in a tokio runtime")?;
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut made = MADE.lock().unwrap_or_else(PoisonError::into_inner);
    made.insert(key, Box::new(make));
    drop(made);
    load.options.insert(KEY.to_owned(), key.into());
    linked::<Library<Made>>(&load, runtime)
}

/// [`loaded`] with a home that is gone again once the plugin is made: heph makes the plugin's
/// directory in it.
fn homeless(
    name: &str,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<Loaded> {
    let home = tempfile::tempdir().context("make a home")?;
    loaded(name, Path::new("/nonexistent"), home.path(), make)
}

/// What a plugin has that keeps nothing in heph's home and reads no workspace.
#[derive(Default)]
pub struct Components {
    pub functions: Vec<PluginFnDef>,
    pub presenters: Vec<Arc<dyn CredentialPresenter>>,
    pub sources: Vec<Arc<dyn CredentialSource>>,
    pub cache_backends: Vec<Arc<dyn CacheBackendFactory>>,
}

impl Components {
    /// The plugin that has these, loaded.
    pub fn loaded(self, name: &str) -> anyhow::Result<Loaded> {
        homeless(name, move |_| {
            let Self {
                functions,
                presenters,
                sources,
                cache_backends,
            } = self;
            let plugin = functions.into_iter().fold(Plugin::new(), Plugin::function);
            let plugin = presenters.into_iter().fold(plugin, Plugin::presenter);
            let plugin = sources.into_iter().fold(plugin, Plugin::source);
            Ok(cache_backends
                .into_iter()
                .fold(plugin, Plugin::cache_backend))
        })
    }
}

/// The kind and the name of each function, presenter, source and cache backend that heph has of
/// `make`'s plugin `name`, which has to have nothing that heph leaves out.
pub fn names(
    name: &str,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<Vec<String>> {
    let loaded = homeless(name, make)?;
    anyhow::ensure!(loaded.off.is_empty(), "{loaded:?}");
    let functions = loaded.functions.iter().map(|f| ("function", &*f.name));
    let presenters = loaded.presenters.iter().map(|p| ("presenter", p.name()));
    let sources = loaded.sources.iter().map(|s| ("source", s.name()));
    let backends = loaded.cache_backends.iter().map(|b| ("backend", b.name()));
    let all = functions.chain(presenters).chain(sources).chain(backends);
    Ok(all.map(|(kind, name)| format!("{kind} {name}")).collect())
}

/// `make`'s plugin as the parts that an engine registers. They hold it.
pub fn parts(
    name: &str,
    root: &Path,
    home: &Path,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<PluginParts> {
    parts_with(load(name, root, home), make)
}

/// [`parts`], as `load` says.
pub fn parts_with(
    load: Load,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<PluginParts> {
    let name = load.name.clone();
    linked_parts(&name, loaded_with(load, make)?)
}
