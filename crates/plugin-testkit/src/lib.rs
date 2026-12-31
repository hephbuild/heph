//! Loads a plugin that is written in a test. heph calls it over the plugin interface, as it calls a
//! library, but there is no library. [`linked`] says what a test does not cover without one.
//!
//! This crate is only for the plugins in heph's own tree. It turns on the feature `in-tree`, which
//! makes heph's types exhaustive in the whole build. A test can then use a struct literal that would
//! break an author's code as soon as the struct gets another field. The author of any other plugin
//! uses `heph tool plugin check` and `heph run` in a small workspace (`docs/PLUGINS.md`, "Authoring a
//! native plugin").
//!
//! ```ignore
//! .with_plugin("fake", move |init| {
//!     plugin_testkit::parts("fake", &init.root, &init.home, |_| Ok(Plugin::new().source(source)))
//! })
//! ```
//!
//! Call these functions in a tokio runtime. heph does its work for the plugin on that runtime.
//!
//! The calling thread is blocked until `make` returns. A plain `#[tokio::test]` has no other thread, so
//! a `make` that calls a function (`cx.functions`) or reads an asset (`cx.assets`) never returns. Such a
//! test needs `#[tokio::test(flavor = "multi_thread")]`. A component that asks heph for something after
//! `make` has returned does not need it.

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

/// The `make` closure of each plugin that is being loaded. The option [`KEY`] holds the number of the
/// closure. A [`PluginDef`] takes a plain function, which cannot capture the closure itself.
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

/// The [`Load`] of the plugin `name`, for [`loaded_with`] and [`parts_with`]. The workspace is `root`,
/// heph's home is `home`, and the plugin gets no options.
///
/// The plugin cannot call the functions of plugins. To let it, use the engine's functions:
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

/// Loads the plugin that `make` returns. Keep [`Loaded::hold`] for as long as the plugin's processes
/// have to live.
pub fn loaded(
    name: &str,
    root: &Path,
    home: &Path,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<Loaded> {
    loaded_with(load(name, root, home), make)
}

/// [`loaded`], with the settings in `load`.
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

/// [`loaded`] with a temporary home, which is deleted once the plugin is made. heph needs a home at
/// that time, because it creates the plugin's directory there.
fn homeless(
    name: &str,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<Loaded> {
    let home = tempfile::tempdir().context("make a home")?;
    loaded(name, Path::new("/nonexistent"), home.path(), make)
}

/// The components of a plugin that keeps nothing in heph's home and does not read the workspace.
#[derive(Default)]
pub struct Components {
    pub functions: Vec<PluginFnDef>,
    pub presenters: Vec<Arc<dyn CredentialPresenter>>,
    pub sources: Vec<Arc<dyn CredentialSource>>,
    pub cache_backends: Vec<Arc<dyn CacheBackendFactory>>,
}

impl Components {
    /// Loads a plugin with these components.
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

/// Loads the plugin that `make` returns under the name `name`. Returns the kind and the name of each
/// function, presenter, source and cache backend that heph got from it. Fails if any kind of component
/// is off on the connection.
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

/// Loads the plugin that `make` returns, and returns the parts that an engine registers. The parts keep
/// the plugin alive.
pub fn parts(
    name: &str,
    root: &Path,
    home: &Path,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<PluginParts> {
    parts_with(load(name, root, home), make)
}

/// [`parts`], with the settings in `load`.
pub fn parts_with(
    load: Load,
    make: impl FnOnce(CreateCx) -> anyhow::Result<Plugin> + Send + 'static,
) -> anyhow::Result<PluginParts> {
    let name = load.name.clone();
    linked_parts(&name, loaded_with(load, make)?)
}
