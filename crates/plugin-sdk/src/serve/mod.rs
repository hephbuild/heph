//! Serves a plugin over heph's plugin interface ([`plugin_abi::protocol`]). The library exports the
//! entry point `heph_plugin_connect`, which `heph_plugin.h` declares.
//!
//! An author gives [`export!`](crate::export) a function that builds the plugin from its
//! configuration. The components implement the same traits, such as [`Provider`], as those of a
//! plugin that is built into heph.
//!
//! heph calls from its own threads, which a call must not block. So each call hands its work to the
//! plugin's [`runtime`] at once, before heph gets the future of the call.
//!
//! Each kind of component has its own module. The `serve` function of the module adds a component to
//! the reply to `create` ([`components`]).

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

/// Only [`export!`](crate::export) may use this.
#[doc(hidden)]
pub use plugin_abi::capi;

/// Everything a plugin has. A user reaches a component by its name within the plugin. A component that
/// has the plugin's own name is reached by the name of the plugin alone.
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

    /// Adds the provider. Its name comes from its [`config`](Provider::config). An empty name stands
    /// for the plugin's own name, which most providers use.
    ///
    /// A plugin has at most one provider: heph refuses a plugin that has two.
    #[must_use]
    pub fn provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.providers.add(provider, provider::serve);
        self
    }

    /// Adds a driver. Its name comes from its [`config`](ManagedDriver::config). An empty name stands
    /// for the plugin's own name.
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

    /// Sets what the plugin declares about credentials, apart from its components. A second call
    /// replaces the first.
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

    /// Adds a host, which runs other plugins, its guests. Its name comes from its
    /// [`info`](Adapter::info). A plugin can have several hosts.
    ///
    /// A log line or a process belongs to the guest if it comes from `start` or from a call to a
    /// component of the guest. It belongs to the host if it comes from a thread or a task that the
    /// host started itself.
    #[must_use]
    pub fn adapter(mut self, adapter: Arc<dyn Adapter>) -> Self {
        self.adapters.add(adapter, host::serve);
        self
    }

    /// Adds a host that passes messages on to guests that speak heph's plugin protocol themselves.
    /// Otherwise it is like [`adapter`](Self::adapter). The only call for a guest that this library
    /// handles is `open`. So everything else that the relay logs or starts belongs to the host.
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
        // Leaves out the names, because they come from the author's code, which may panic.
        f.debug_struct("Plugin")
            .field("providers", &self.providers.built.len())
            .field("drivers", &self.drivers.built.len())
            .finish_non_exhaustive()
    }
}

/// The name of the plugin that the calling code works for.
pub(crate) fn plugin_name() -> Option<String> {
    let connection = connection::current()?;
    connection.name.get().map(|name| (**name).to_owned())
}

/// Builds the library's own plugin.
type Build = fn(CreateCx) -> anyhow::Result<Plugin>;
/// Builds the plugin of a guest. It holds the guest's files.
type Starts = Arc<dyn Fn(CreateCx) -> anyhow::Result<Plugin> + Send + Sync>;
type Says = fn(&mut Hello);

/// A plugin as its library exports it.
#[derive(Debug, Clone, Copy)]
pub struct PluginDef {
    build: Build,
    needs: &'static [Need],
    says: Says,
}

/// One of the features in [`heph`]. It hides the protocol and its numbers, which an author does not
/// need to know.
#[derive(Debug, Clone, Copy)]
pub struct Need(&'static Feature);

impl Need {
    /// The name that heph's messages use for the feature.
    pub const fn name(self) -> &'static str {
        self.0.name
    }
}

impl PluginDef {
    /// `build` may wait, because it runs on a thread of its own. If it fails or panics, the plugin does
    /// not load, and heph reports that error.
    pub const fn new(build: Build) -> Self {
        Self {
            build,
            needs: &[],
            says: |_| {},
        }
    }

    /// Declares the features of [`heph`] that the plugin requires. heph refuses the plugin and says why
    /// if it does not have one of them, or cannot offer it over its link to the plugin.
    ///
    /// A plugin must require a feature if its output would be different without it. heph's cache cannot
    /// tell the two outputs apart.
    ///
    /// ```ignore
    /// plugin_sdk::export!(PluginDef::new(build).needs(&[heph::PLUGIN_ASSETS]));
    /// ```
    #[must_use]
    pub const fn needs(mut self, needs: &'static [Need]) -> Self {
        self.needs = needs;
        self
    }

    /// Only for heph's own tests. It changes what the plugin says about itself in its hello, so that it
    /// looks like a plugin that was built with fewer features, or later. It runs on the thread that
    /// loads the plugin, once for each hello. heph judges a plugin by its hello, so a plugin that uses
    /// this harms only itself. A real plugin does not use it: one build must send the same hello at
    /// every load.
    #[doc(hidden)]
    #[must_use]
    pub const fn says(mut self, says: Says) -> Self {
        self.says = says;
        self
    }
}

/// The features that heph offers to plugins, for [`PluginDef::needs`] and [`CreateCx::heph`].
pub mod heph {
    use super::Need;
    use plugin_abi::protocol::features;

    /// The files that the plugin's manifest lists.
    pub const PLUGIN_ASSETS: Need = Need(&features::PLUGIN_ASSETS);
    /// Another target's output as a file.
    pub const ARTIFACT_LOCAL_PATH: Need = Need(&features::ARTIFACT_LOCAL_PATH);
    /// Runs in the place of the caller, with the caller's terminal.
    pub const RUN_ATTACHED: Need = Need(&features::RUN_ATTACHED);
    /// The id of the run that wrote the log of a failed target.
    pub const FAILURE_LOG_ID: Need = Need(&features::FAILURE_LOG_ID);
    /// A `runner.json` can have a `failure_hint`, and its `session` config can have
    /// `recorded_env` and the fields that go with it. heph compares that record with
    /// the environment that a session opens. An older heph refuses such a file.
    pub const RUNNER_JSON_RECORDED_ENV: Need = Need(&features::RUNNER_JSON_RECORDED_ENV);
}

/// [`export!`](crate::export) implements this for the plugin of a library.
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

/// The root object of a plugin. There is one for each connection, and one for each guest of a host in
/// this library.
struct Root {
    of: Of,
    /// `create` sets it. heph drops the root when it closes the connection or ends the guest.
    opened: OnceLock<Opened>,
}

/// Which plugin a [`Root`] is.
#[derive(Clone)]
enum Of {
    /// The library's own plugin.
    Library(Build),
    /// A guest. It must not change what exists once for the whole library: the log filter, and the
    /// owner of the processes that no call is known for.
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
        // Open the connection first. If a later step fails, its log lines then still reach heph. heph
        // sends only one `create`.
        let opened = self.opened.get_or_init(|| match self.of {
            Of::Library(_) => Opened::new(&cx),
            Of::Guest(_) => Opened::guest(&cx),
        });
        let connection = opened.0.clone();
        let config = request.config.into_option();
        let config = config.context("CreateRequest.config")?;
        // For a guest, the `create` of its host has already done this.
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
            // This also runs on the thread that may wait. It calls the author's code for the
            // declaration of each component, and drops the components that heph cannot use.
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

/// Exports a [`PluginDef`](crate::PluginDef) as the plugin of this library. Use it once per library.
///
/// ```ignore
/// fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
///     Ok(Plugin::new().provider(Arc::new(Targets)))
/// }
/// plugin_sdk::export!(PluginDef::new(build));
/// ```
///
/// `build` runs on a thread of its own and may wait there. It has no tokio runtime:
/// `tokio::runtime::Handle::current()` panics. Create what needs a runtime in the first call to a
/// component.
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
        /// The caller keeps the contract that `heph_plugin.h` states for `heph_plugin_connect`.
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

        /// A heph that has this interface does not read it. An older heph first asks every plugin for
        /// its ABI version. This version is too new for all of them, so they refuse the plugin and say
        /// why. It must never change.
        #[unsafe(no_mangle)]
        pub extern "C" fn heph_plugin_abi_semver() -> *const ::std::ffi::c_char {
            c"1.0.0".as_ptr()
        }
    };
}
