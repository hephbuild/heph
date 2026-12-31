//! Serving a plugin over heph's plugin interface ([`plugin_abi::protocol`]). The entry it exports is
//! `heph_plugin_connect`, as `heph_plugin.h` has it.
//!
//! What an author has written is behind [`export!`](crate::export): a function that builds the plugin
//! out of its configuration. Its components are the same [`Provider`]s as those of a plugin in heph
//! itself.
//!
//! heph asks from threads of its own, which are not to be kept. So every call that comes in is
//! handed to the plugin's [`runtime`] at once, before heph has its future.
//!
//! Each kind of component has a module of its own, whose `serve` adds one to `create`'s reply
//! ([`components`]).

mod artifact;
mod assets;
mod attached;
mod backend;
mod call;
mod components;
mod config;
mod connection;
mod driver;
mod drops;
mod function;
mod hook;
mod host;
mod logs;
mod presenter;
mod processes;
mod provider;
#[cfg(feature = "unstable-relay")]
pub(crate) mod relay;
mod run;
mod runner;
pub(crate) mod runs;
mod runtime;
mod source;

pub use self::assets::Assets;
use self::components::Kind;
pub use self::config::{CreateCx, Has, WalkIgnore};
use self::connection::Opened;
pub use self::run::source_map;
use crate::seam_panic;
use anyhow::Context as _;
use hdriver_support::driver_managed::ManagedDriver;
use hexecrunner::registry::ExecRunner;
use host_api::Adapter;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::source::CredentialSource;
use hplugin::credential::{CredentialPresenter, PluginCredentialDecl};
use hplugin::function::PluginFnDef;
use hplugin::hook::Hook;
use hplugin::provider::Provider;
use plugin_abi::agree::{Hello, PluginId};
use plugin_abi::feature::Feature;
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::protocol::ops::plugin;
use plugin_abi::protocol::{PluginProtocol, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Refs};
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

/// For [`export!`](crate::export) alone.
#[doc(hidden)]
pub use plugin_abi::capi;

/// Everything a plugin has. A component is reached by its name within the plugin, or as the plugin
/// itself if it has the plugin's name.
#[derive(Default)]
pub struct Plugin {
    providers: Kind<Arc<dyn Provider>>,
    drivers: Kind<Arc<dyn ManagedDriver>>,
    functions: Kind<PluginFnDef>,
    hooks: Kind<Arc<dyn Hook>>,
    runners: Kind<Arc<dyn ExecRunner>>,
    presenters: Kind<Arc<dyn CredentialPresenter>>,
    credentials: PluginCredentialDecl,
    sources: Kind<Arc<dyn CredentialSource>>,
    backends: Kind<Arc<dyn CacheBackendFactory>>,
    adapters: Kind<Arc<dyn Adapter>>,
    #[cfg(feature = "unstable-relay")]
    relays: Kind<Arc<dyn host_api::Relay>>,
}

impl Plugin {
    pub fn new() -> Self {
        Self::default()
    }

    /// The provider has the name that its own [`config`](Provider::config) says. An empty one is the
    /// plugin's own, which is what most providers have.
    ///
    /// At most one, and a plugin can do without: heph refuses a plugin that has two.
    #[must_use]
    pub fn provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.providers.add(provider, provider::serve);
        self
    }

    /// The driver has the name that its own [`config`](ManagedDriver::config) says. An empty one is the
    /// plugin's own.
    #[must_use]
    pub fn driver(mut self, driver: Arc<dyn ManagedDriver>) -> Self {
        self.drivers.add(driver, driver::serve);
        self
    }

    #[must_use]
    pub fn function(mut self, function: PluginFnDef) -> Self {
        self.functions.add(function, function::serve);
        self
    }

    #[must_use]
    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.add(hook, hook::serve);
        self
    }

    #[must_use]
    pub fn runner(mut self, runner: Arc<dyn ExecRunner>) -> Self {
        self.runners.add(runner, runner::serve);
        self
    }

    #[must_use]
    pub fn presenter(mut self, presenter: Arc<dyn CredentialPresenter>) -> Self {
        self.presenters.add(presenter, presenter::serve);
        self
    }

    /// What the plugin says about credentials beside its components. The last one counts.
    #[must_use]
    pub fn credentials(mut self, decl: PluginCredentialDecl) -> Self {
        self.credentials = decl;
        self
    }

    #[must_use]
    pub fn source(mut self, source: Arc<dyn CredentialSource>) -> Self {
        self.sources.add(source, source::serve);
        self
    }

    #[must_use]
    pub fn cache_backend(mut self, backend: Arc<dyn CacheBackendFactory>) -> Self {
        self.backends.add(backend, backend::serve);
        self
    }

    /// A host, on which other plugins run. It has the name that its own [`info`](Adapter::info) says,
    /// and a plugin can have several.
    ///
    /// A log line or a process of `start`, or of a call to a guest's component, is the guest's. A
    /// thread or a task that the host starts itself works for the host.
    #[must_use]
    pub fn adapter(mut self, adapter: Arc<dyn Adapter>) -> Self {
        self.adapters.add(adapter, host::serve);
        self
    }

    /// A host that passes messages on, to guests that speak heph's plugin protocol themselves. Else as
    /// [`adapter`](Self::adapter). Only `open` is a call here, so whatever else the relay logs or starts
    /// is the host's.
    ///
    /// Unstable: it can change in any release.
    #[cfg(feature = "unstable-relay")]
    #[must_use]
    pub fn relay(mut self, relay: Arc<dyn host_api::Relay>) -> Self {
        self.relays.add(relay, relay::serve);
        self
    }
}

impl std::fmt::Debug for Plugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No names: the author's code says them, and may panic as it does.
        f.debug_struct("Plugin")
            .field("providers", &self.providers.built.len())
            .field("drivers", &self.drivers.built.len())
            .finish_non_exhaustive()
    }
}

/// The name of the plugin that the code running here works for.
pub(crate) fn plugin_name() -> Option<String> {
    let connection = connection::current()?;
    connection.name.get().map(|name| (**name).to_owned())
}

/// What builds a library's own plugin.
type Build = fn(CreateCx) -> anyhow::Result<Plugin>;
/// What builds a guest's: it has the guest's files.
type Starts = Arc<dyn Fn(CreateCx) -> anyhow::Result<Plugin> + Send + Sync>;
type Says = fn(&mut Hello);

/// A plugin as its library exports it.
#[derive(Debug, Clone, Copy)]
pub struct PluginDef {
    build: Build,
    needs: &'static [Need],
    says: Says,
}

/// One of the things in [`heph`]. It shows nothing of the protocol, whose numbers an author never
/// deals with.
#[derive(Debug, Clone, Copy)]
pub struct Need(&'static Feature);

impl Need {
    /// As heph's messages have it.
    pub const fn name(self) -> &'static str {
        self.0.name
    }
}

impl PluginDef {
    /// `build` may wait: it has a thread of its own. An error or a panic of it is why the plugin does
    /// not load.
    pub const fn new(build: Build) -> Self {
        Self {
            build,
            needs: &[],
            says: |_| {},
        }
    }

    /// What of [`heph`] the plugin cannot do without. A heph that does not have it, or cannot give it
    /// over the way that it reaches the plugin, refuses the plugin and says why.
    ///
    /// A plugin that would make something else without it needs it: heph's cache cannot tell the two
    /// apart.
    ///
    /// ```ignore
    /// plugin_sdk::export!(PluginDef::new(build).needs(&[heph::PLUGIN_ASSETS]));
    /// ```
    #[must_use]
    pub const fn needs(mut self, needs: &'static [Need]) -> Self {
        self.needs = needs;
        self
    }

    /// For heph's own tests: changes what the plugin says of itself, so that it is one that was built
    /// with less, or later. It runs on the thread that loads the plugin, once for each hello. heph
    /// judges a plugin by what it says, so a plugin harms only itself with it. A real plugin does not
    /// have it: what it says is the same at every load of one build.
    #[doc(hidden)]
    #[must_use]
    pub const fn says(mut self, says: Says) -> Self {
        self.says = says;
        self
    }
}

/// What heph has for plugins, for [`PluginDef::needs`] and [`CreateCx::heph`].
pub mod heph {
    use super::Need;
    use plugin_abi::protocol::features;

    /// The files that the plugin's manifest lists.
    pub const PLUGIN_ASSETS: Need = Need(&features::PLUGIN_ASSETS);
    /// Another target's output as a file.
    pub const ARTIFACT_LOCAL_PATH: Need = Need(&features::ARTIFACT_LOCAL_PATH);
    /// Runs in the place of the caller, with its terminal.
    pub const RUN_ATTACHED: Need = Need(&features::RUN_ATTACHED);
    /// Which run wrote a failed target's log.
    pub const FAILURE_LOG_ID: Need = Need(&features::FAILURE_LOG_ID);
}

/// What [`export!`](crate::export) makes of a library.
#[doc(hidden)]
pub trait Exported: 'static {
    const DEF: PluginDef;
    /// The crate and its version, for messages.
    const SOFTWARE: &'static str;
}

/// The plugin's side of the C layer.
#[doc(hidden)]
#[derive(Debug)]
pub struct Library<E>(PhantomData<E>);

fn hello<E: Exported>() -> Hello {
    let mut hello = hello_of(E::SOFTWARE, E::DEF.needs);
    (E::DEF.says)(&mut hello);
    hello
}

fn hello_of(software: &str, needs: &[Need]) -> Hello {
    let needs: Vec<&Feature> = needs.iter().map(|need| need.0).collect();
    #[expect(
        clippy::expect_used,
        reason = "the ledger is compiled in, and a test reads it; `heph` has no feature of a plugin's"
    )]
    plugin_hello(software, &needs).expect("the hello of this build")
}

impl<E: Exported> link::Plugin for Library<E> {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> link::Answer {
        let id = PluginId {
            name: E::SOFTWARE.to_owned(),
            ..PluginId::default()
        };
        let root = Arc::new(Root {
            of: Of::Library(E::DEF.build),
            opened: OnceLock::new(),
        });
        let route = move |arrived: session::Arrived<'_>| plugin::route(&root, arrived);
        let limits = Limits::default();
        session::accept::<PluginProtocol>(&hello::<E>(), &id, &limits, theirs, functions, route)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&hello::<E>(), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}

/// The plugin's root object: for one connection, or for one guest of a host of the library's.
struct Root {
    of: Of,
    /// From `create` on. heph drops the root when it closes the connection, or ends the guest.
    opened: OnceLock<Opened>,
}

/// Which plugin a [`Root`] is.
#[derive(Clone)]
enum Of {
    /// The library's own.
    Library(Build),
    /// A guest. What is there once for the whole library is not its to change: which log lines are
    /// sent, and who has the processes that no call says anything of.
    Guest(Starts),
}

impl Root {
    fn guest(starts: Starts) -> Self {
        Self {
            of: Of::Guest(starts),
            opened: OnceLock::new(),
        }
    }
}

impl plugin::Plugin for Root {
    async fn create(
        &self,
        request: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        // First, so that heph hears why it fails, if it does. heph sends one `create` only.
        let opened = self.opened.get_or_init(|| match self.of {
            Of::Library(_) => Opened::new(&cx),
            Of::Guest(_) => Opened::guest(&cx),
        });
        let connection = opened.0.clone();
        let config = request.config.into_option();
        let config = config.context("CreateRequest.config")?;
        // Its host has done all of this for a guest.
        if let Of::Library(_) = self.of {
            logs::install();
            processes::install();
            processes::share(&connection);
            runs::install();
            if let Some(filter) = config.log_filter.as_option() {
                logs::set_filter(filter)?;
            }
        }
        let of = self.of.clone();
        let functions = Arc::new(function::Functions(connection.clone()));
        let heph = Has::new(cx.terms().features.clone());
        let create = CreateCx::from_pb(config, functions, Assets(connection.clone()), heph)?;
        let (name, root) = (create.name.clone(), create.workspace_root.clone());
        connection.name.get_or_init(|| name.clone());
        let to = connection.clone();
        let reply = move || {
            let built = seam_panic::catch(|| match of {
                Of::Library(build) => build(create),
                Of::Guest(starts) => starts(create),
            });
            let built =
                built.map_err(|panic| anyhow::anyhow!("panicked during create: {panic}"))?;
            // Here too: the author's code says what the components are, and drops those that heph
            // cannot use.
            components::reply(&name, &root, built?, &to, &cx)
        };
        runtime::blocking(connection, reply).await?
    }

    fn set_log_filter(&self, request: pb::SetLogFilterRequest, _: Cx) {
        if let Of::Guest(_) = self.of {
            return;
        }
        if let Err(why) = logs::set_filter(&request.filter) {
            tracing::warn!(error = %format!("{why:#}"), "heph's new log filter is not used");
        }
    }
}

/// Exports a [`PluginDef`](crate::PluginDef) as the plugin that this library is. Once per
/// library.
///
/// ```ignore
/// fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
///     Ok(Plugin::new().provider(Arc::new(Targets)))
/// }
/// plugin_sdk::export!(PluginDef::new(build));
/// ```
///
/// `build` runs on a thread of its own and may wait there. There is no runtime inside it:
/// `tokio::runtime::Handle::current()` panics, and what needs one is made in a component's first
/// call.
#[macro_export]
macro_rules! export {
    ($def:expr) => {
        #[doc(hidden)]
        #[derive(Debug)]
        pub enum HephPlugin {}

        impl $crate::Exported for HephPlugin {
            const DEF: $crate::PluginDef = $def;
            const SOFTWARE: &'static str =
                concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));
        }

        /// # Safety
        /// As `heph_plugin.h` has it for `heph_plugin_connect`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn heph_plugin_connect(
            hello: *const $crate::capi::raw::HephMsg,
            host: $crate::capi::raw::HephPort,
            reply: *mut $crate::capi::raw::HephMsg,
            plugin: *mut $crate::capi::raw::HephPort,
        ) -> i32 {
            // SAFETY: the same contract, passed on.
            unsafe {
                $crate::capi::accept::<$crate::Library<HephPlugin>>(hello, host, reply, plugin)
            }
        }

        /// No heph with this interface reads it. One from before asks every plugin for its ABI
        /// version before anything else, and to all of them this one is too new: they refuse the
        /// plugin and say why. So it is the same for ever.
        #[unsafe(no_mangle)]
        pub extern "C" fn heph_plugin_abi_semver() -> *const ::std::ffi::c_char {
            c"1.0.0".as_ptr()
        }
    };
}
