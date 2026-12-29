//! How the scenarios reach the fixture plugin. A scenario sees only [`Link`]
//! and [`Loaded`], heph's own types; [`Protocol`] is the only place that names
//! the plugin interface.

use anyhow::Context as _;
use futures::future::BoxFuture;
use hdriver_support::driver_managed::ManagedDriver;
use hexecrunner::registry::ExecRunner;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::source::CredentialSource;
use hplugin::credential::{CredentialPresenter, PluginCredentialDecl};
use hplugin::function::{FunctionSlot, PluginFnDef};
use hplugin::hook::Hook;
use hplugin::provider::Provider;
use plugin_abi::agree::Switches;
use plugin_abi::protocol::heph_hello;
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::HostedEntry;
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tracing_subscriber::filter::LevelFilter;

/// What heph gives a plugin when it loads it.
pub struct Load {
    pub name: String,
    pub root: PathBuf,
    pub home: PathBuf,
    pub options: BTreeMap<String, Json>,
    pub functions: Arc<FunctionSlot>,
    /// `None` for a plugin that ships no files.
    pub assets: Option<Arc<dyn Assets>>,
}

/// heph's side of the plugin's own files.
pub trait Assets: Send + Sync {
    /// The asset `name`. Dropping the answer stops waiting for it.
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<AssetTree>>;
}

/// One asset as heph has it: a directory, or the file itself.
#[derive(Clone)]
pub struct AssetTree {
    pub root: PathBuf,
    /// Each file's path, SHA-256 (empty: the plugin works it out) and whether
    /// it is executable. A file asset has one, by the asset's name.
    pub files: Vec<(String, String, bool)>,
}

/// The plugin as the engine holds it, whatever the interface.
pub struct Loaded {
    pub provider: Option<Box<dyn Provider>>,
    pub drivers: Vec<(String, Box<dyn ManagedDriver>)>,
    pub functions: Vec<PluginFnDef>,
    pub hooks: Vec<(String, Arc<dyn Hook>)>,
    pub runners: Vec<Arc<dyn ExecRunner>>,
    pub presenters: Vec<Arc<dyn CredentialPresenter>>,
    pub credential_decl: PluginCredentialDecl,
    pub sources: Vec<Arc<dyn CredentialSource>>,
    pub cache_backends: Vec<Arc<dyn CacheBackendFactory>>,
    pub hosts: Vec<RemoteHost>,
    /// What an engine holds until it ends. Without it, heph kills what the plugin starts.
    pub _hold: Box<dyn std::any::Any + Send + Sync>,
}

/// One way to the plugin.
pub trait Link: Sync {
    /// The module `main.rs` has its tests in.
    fn tests(&self) -> &'static str;
    /// The newest protocol number that heph speaks over it.
    fn number(&self) -> u32;
    fn load(&self, load: Load) -> anyhow::Result<Loaded>;
    /// What works for a plugin while this thread waits for its start.
    fn works_on(&self) -> anyhow::Result<tokio::runtime::Handle> {
        Ok(tokio::runtime::Handle::current())
    }
    /// What heph's log shows from now on, as `HEPH_LOG` says it, and the most
    /// verbose level in it. The whole process has one, as it has all below.
    fn shows(&self, directives: &str, max: LevelFilter) {
        plugin_runtime::logs::set_plugin_log_filter(directives, Some(max));
    }
    /// heph holds `secrets`, all of one material of `credential`.
    fn holds(&self, credential: &str, secrets: &[&str]) {
        plugin_runtime::logs::add_log_redaction(credential, secrets.iter().copied());
    }
    /// heph refreshed `credential`: `new` is what it holds instead of `held`.
    fn refreshes(&self, credential: &str, held: &[&str], new: &[&str]) {
        let (held, new) = (held.iter().copied(), new.iter().copied());
        plugin_runtime::logs::rotate_log_redaction(credential, held, new);
    }
}

/// The fixture's shared library, opened by the loader of a heph that speaks up
/// to `number`. It writes the recordings.
pub struct Protocol {
    pub number: u32,
}

/// The newest protocol number there is.
pub fn newest() -> anyhow::Result<u32> {
    Ok(heph_hello("the conformance suite")?.max)
}

/// The fixture's shared library, which cargo built as a dev-dependency before
/// this test. Cargo tells nobody where. Each set of features has a unit
/// directory of its own, and the newest need not be this test's: cargo leaves
/// one alone that is still fresh. So this goes by cargo's own records. A
/// unit's has the fingerprint of each of its dependencies, and each unit has
/// its own beside it.
fn library() -> anyhow::Result<PathBuf> {
    const CRATE: &str = "plugin_test_fixture_cdylib";
    let name = format!(
        "{}{CRATE}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    // `build/<package>/<unit>/out/<file>`, this test and the library alike, and
    // the records in `fingerprint/` beside `out/`.
    let exe = std::env::current_exe().context("this test's own path")?;
    let above = |n| exe.ancestors().nth(n);
    let (unit, packages) = above(2)
        .zip(above(4))
        .context("this test is not in cargo's build directory")?;
    let record = concat!("test-integration-test-", env!("CARGO_CRATE_NAME"), ".json");
    let record = unit.join("fingerprint").join(record);
    let wanted = fingerprint_of(CRATE, &record)
        .with_context(|| format!("cargo's record of this test, {}", record.display()))?;

    let units = packages.join("plugin-test-fixture-cdylib");
    for unit in std::fs::read_dir(&units).with_context(|| format!("listing {}", units.display()))? {
        let unit = unit.context("a unit of the library")?.path();
        let own = std::fs::read_to_string(unit.join(format!("fingerprint/lib-{CRATE}")));
        let library = unit.join("out").join(&name);
        if own.is_ok_and(|own| own.trim() == wanted) && library.exists() {
            return Ok(library);
        }
    }
    let units = units.display();
    anyhow::bail!(
        "no {name} under {units} has the fingerprint {wanted}, which this test was built with"
    )
}

/// The fingerprint that the unit with this `record` was built with of its
/// dependency `name`, as cargo writes it beside that one.
fn fingerprint_of(name: &str, record: &Path) -> anyhow::Result<String> {
    let record: Json = serde_json::from_slice(&std::fs::read(record)?)?;
    // Each is `[package, name, public, fingerprint]`.
    let deps = record.get("deps").and_then(Json::as_array);
    let mut deps = deps.context("it has no `deps`")?.iter();
    let dep = deps.find(|dep| dep.get(1).is_some_and(|it| it == name));
    let found = dep.and_then(|dep| dep.get(3)).and_then(Json::as_u64);
    let found = found.with_context(|| format!("it has no fingerprint of `{name}`"))?;
    // Beside the unit it is in hex, the lowest byte first.
    Ok(format!("{:016x}", found.swap_bytes()))
}

/// The library that the link named `link` opens in this process. A library has
/// one log subscriber and one process tracker, the first that is set, so no two
/// links may share one: the first to ask gets the library itself, and any other
/// a copy of its own, which the system loads as another library.
pub fn library_of(link: &'static str) -> anyhow::Result<PathBuf> {
    static FIRST: OnceLock<&str> = OnceLock::new();
    static COPIES: Mutex<()> = Mutex::new(());
    let library = library()?;
    if *FIRST.get_or_init(|| link) == link {
        return Ok(library);
    }
    let _one = COPIES.lock().unwrap_or_else(PoisonError::into_inner);
    let is = |at: &Path| anyhow::Ok(at.metadata().and_then(|m| Ok((m.len(), m.modified()?)))?);
    let original = is(&library).context("the library")?;
    let copies = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fixture");
    let copy = copies.join(link);
    if is(&copy).is_ok_and(|copy| copy == original) {
        return Ok(copy);
    }
    // Another process may have the old one open, or make the same copy.
    let new = copies.join(format!("{link}.{}", std::process::id()));
    let made = std::fs::create_dir_all(&copies)
        .and_then(|()| std::fs::copy(&library, &new))
        .and_then(|_| std::fs::File::open(&new)?.set_modified(original.1))
        .and_then(|()| std::fs::rename(&new, &copy));
    made.with_context(|| format!("copying the library to {}", copy.display()))?;
    Ok(copy)
}

fn yaml(options: BTreeMap<String, Json>) -> anyhow::Result<hplugin::config::Options> {
    let options = options.into_iter();
    let options = options.map(|(k, v)| Ok((k, serde_yaml::to_value(v)?)));
    options.collect()
}

impl Link for Protocol {
    fn tests(&self) -> &'static str {
        "protocol"
    }

    fn number(&self) -> u32 {
        self.number
    }

    fn load(&self, load: Load) -> anyhow::Result<Loaded> {
        let runtime = tokio::runtime::Handle::current();
        self.load_from(&library_of(self.tests())?, load, runtime)
    }
}

impl Protocol {
    /// [`Link::load`] of the fixture's library at `library`, for a heph that works on `runtime`.
    pub fn load_from(
        &self,
        library: &Path,
        load: Load,
        runtime: tokio::runtime::Handle,
    ) -> anyhow::Result<Loaded> {
        let load = given(load, self.number)?;
        loaded(plugin_runtime::load::load(library, &load, runtime)?)
    }
}

/// [`Link::load`] of a plugin that runs on `host`.
pub fn guest(
    link: &dyn Link,
    host: &RemoteHost,
    load: Load,
    requires: &Json,
    entries: &[HostedEntry],
) -> anyhow::Result<Loaded> {
    let load = given(load, link.number())?;
    loaded(host.guest(&load, requires, entries, link.works_on()?)?)
}

/// What a heph that speaks up to `number` gives.
fn given(load: Load, number: u32) -> anyhow::Result<plugin_runtime::load::Load> {
    let Load {
        name,
        root,
        home,
        options,
        functions,
        assets,
    } = load;
    let full = heph_hello("the conformance suite")?;
    let held = (number != full.max).then(|| number.to_string());
    Ok(plugin_runtime::load::Load {
        assets: assets.map(|a| Arc::new(OfScenario(a)) as _),
        name,
        version: None,
        manifest: None,
        options: yaml(options)?,
        workspace_root: root,
        home,
        skip_dirs: Vec::new(),
        skip_globs: Vec::new(),
        functions,
        switches: Switches::parse(held.as_deref().map(OsStr::new), None, &full)?,
    })
}

fn loaded(c: plugin_runtime::load::Loaded) -> anyhow::Result<Loaded> {
    anyhow::ensure!(c.off.is_empty(), "no kind is off for the fixture: {c:?}");
    Ok(Loaded {
        provider: c.provider.map(|p| Box::new(p) as _),
        drivers: c.drivers,
        functions: c.functions,
        hooks: c.hooks,
        runners: c.runners,
        presenters: c.presenters,
        credential_decl: c.credentials,
        sources: c.sources,
        cache_backends: c.cache_backends,
        hosts: c.hosts,
        _hold: Box::new(c.hold),
    })
}

/// The scenario's [`Assets`] as heph has them.
struct OfScenario(Arc<dyn Assets>);

impl HostAssets for OfScenario {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let answer = self.0.asset(name);
        Box::pin(async move {
            let AssetTree { root, files } = answer.await?;
            let files = files
                .into_iter()
                .map(|(relpath, sha256, executable)| HostAssetFile {
                    relpath,
                    sha256,
                    executable,
                });
            Ok(HostAssetTree {
                is_file: root.is_file(),
                root,
                files: files.collect(),
            })
        })
    }
}
