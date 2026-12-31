//! Loading a plugin out of its library.

use crate::assets::{self, HostAssets};
use crate::call::{Caller, STILL_STARTING, Starting, never_stopped};
use crate::components::function::Functions;
use crate::components::host::{self, RemoteHost};
use crate::components::provider::RemoteProvider;
use crate::components::{backend, driver, function, hook, presenter, runner, source};
pub use crate::config::Load;
use crate::connection::{self, Implements, PluginConnection};
use crate::errors::HephProtocol;
pub use crate::hold::ProcessHold;
use crate::hold::Processes;
use crate::kinds;
pub use crate::kinds::{why_off, why_off_on};
use crate::logs::{self, EventField};
use anyhow::{Context as _, ensure};
use hdriver_support::driver_managed::ManagedDriver;
use hexecrunner::registry::ExecRunner;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::source::CredentialSource;
use hplugin::credential::{CredentialPresenter, PluginCredentialDecl};
use hplugin::diagnostic::Stage;
use hplugin::function::{NAME_RULE, PluginFnDef, component_name, is_valid_name_segment};
use hplugin::hook::Hook;
use hproc::process_supervisor;
use pb::LogLevel;
use pb::component::Kind;
use plugin_abi::agree::{Connection, Hello, OffReason, Offer, Over, PluginId, Refused, Switches};
use plugin_abi::convert::diag::errors::failed_call;
use plugin_abi::feature::{Feature, Side};
use plugin_abi::link::{ConnectError, ErrorEncoder, Link, Object};
use plugin_abi::op::ReplyIn;
use plugin_abi::protocol::ops::{self, heph, plugin};
use plugin_abi::protocol::{Requires, features, heph_hello, pb};
use plugin_abi::session::{self, Cx, Limits, Protocol as _, Remote, Session};
use plugin_link_native::NativePlugin;
pub use plugin_link_native::{LoadError, Reason};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tokio::runtime::Handle;
use tracing::Level;

/// heph's root object, for one plugin. It is dropped when the connection is closed.
struct Root {
    plugin: String,
    processes: Arc<Processes>,
    functions: Functions,
    assets: Option<Arc<dyn HostAssets>>,
    /// The runtime on which heph reads the assets.
    runtime: Handle,
}

impl Drop for Root {
    fn drop(&mut self) {
        self.processes.end();
    }
}

impl heph::Heph for Root {
    fn log(&self, event: pb::LogRequestView<'_>, _: Cx) {
        let level = match event.level.and_then(|level| level.as_known()) {
            Some(LogLevel::Off) => return,
            Some(LogLevel::Error) => Level::ERROR,
            Some(LogLevel::Warn) => Level::WARN,
            Some(LogLevel::Info) => Level::INFO,
            Some(LogLevel::Debug) => Level::DEBUG,
            Some(LogLevel::Trace | LogLevel::Unspecified) | None => Level::TRACE,
        };
        let fields = event.fields.iter().map(|field| EventField {
            name: field.name.unwrap_or_default(),
            value: field.value.unwrap_or_default(),
            rendered: field.rendered.unwrap_or_default(),
        });
        let target = event.target.unwrap_or(&self.plugin);
        logs::emit_event(level, target, event.message.unwrap_or_default(), fields);
    }

    async fn call_function(
        &self,
        request: pb::CallFunctionRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CallFunctionReply> {
        self.functions.call(request).await
    }

    async fn asset(&self, request: pb::AssetRequest, cx: Cx) -> anyhow::Result<pb::AssetReply> {
        assets::answer(self.assets.as_ref(), &self.runtime, request, &cx).await
    }

    fn track_process(&self, request: pb::TrackProcessRequest, _: Cx) {
        let plugin = &self.plugin;
        let pid = request.pid.unwrap_or_default();
        if pid <= 1 {
            tracing::warn!(
                plugin,
                pid,
                "the plugin names a process that cannot be its own"
            );
            return;
        }
        if let Err(why) = self.processes.track(pid) {
            let error = format!("{why:#}");
            tracing::warn!(plugin, pid, %error, "a process of the plugin may outlive heph");
        }
    }

    fn untrack_process(&self, request: pb::UntrackProcessRequest, _: Cx) {
        let pid = request.pid.unwrap_or_default();
        if let Err(why) = self.processes.untrack(pid) {
            let plugin = &self.plugin;
            tracing::debug!(plugin, pid, error = %format!("{why:#}"), "untracking a process");
        }
    }
}

/// A plugin's components, by their names within the plugin, and what else the plugin declares.
///
/// Dropping the last component ends the plugin, once its last call has ended. Its library stays
/// loaded.
///
/// Keep `hold` for as long as the components are used. Without it, the processes that the plugin starts
/// are killed.
#[derive(Default)]
pub struct Loaded {
    /// `None`: a plugin does not need one. A plugin with two is refused.
    pub provider: Option<RemoteProvider>,
    pub drivers: Vec<(String, Box<dyn ManagedDriver>)>,
    pub functions: Vec<PluginFnDef>,
    pub hooks: Vec<(String, Arc<dyn Hook>)>,
    pub runners: Vec<Arc<dyn ExecRunner>>,
    pub presenters: Vec<Arc<dyn CredentialPresenter>>,
    pub credentials: PluginCredentialDecl,
    pub sources: Vec<Arc<dyn CredentialSource>>,
    pub cache_backends: Vec<Arc<dyn CacheBackendFactory>>,
    /// Each runs other plugins.
    pub hosts: Vec<RemoteHost>,
    /// The kinds that are off on this connection, and why, for the error when somebody names a component
    /// of such a kind ([`why_off`]). The plugin may have such components and leave them out.
    pub off: Vec<(&'static Feature, OffReason)>,
    /// What the plugin and heph have agreed on. `None` only for a plugin that was never connected.
    pub connection: Option<PluginConnection>,
    pub hold: ProcessHold,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Loaded")
            .field("provider", &self.provider)
            .field("off", &self.off)
            .finish_non_exhaustive()
    }
}

/// The plugin's library. A [`Refused`] says why it cannot be used.
fn opened(
    path: &Path,
    id: &PluginId,
    declared: Option<&Requires>,
) -> Result<NativePlugin, Refused> {
    plugin_link_native::load(path).map_err(|why| match &why.reason {
        Reason::BuiltBefore => id.library_built_before_protocol(declared.map(|m| m.protocol)),
        Reason::TooNew { .. } => id.later_entry(),
        Reason::NotAPlugin | Reason::NotALibrary | Reason::Program => {
            id.broken(&why.reason.to_string())
        }
        // The file is missing, or it is not for this machine.
        _ => id.load_failed(&why.to_string()),
    })
}

/// heph's root object for a plugin that is only asked for its hello. It has no op.
struct Nobody;

impl Object for Nobody {}

/// What the library at `path` says that it requires, even if this heph does not have it.
///
/// This opens the library, which runs some of its code, but creates no part of the plugin. The variables
/// with which a user turns features of heph off have no effect here. The error is a [`LoadError`] if the
/// library cannot be opened, or is no plugin of heph's protocol.
pub fn required(path: &Path) -> anyhow::Result<Requires> {
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    let library = plugin_link_native::load(path)?;
    let of = path.display();
    let full = heph_hello(concat!("heph ", env!("CARGO_PKG_VERSION")))?;
    let offer = Offer {
        full: &full,
        features: features::ALL,
        switches: &Switches::default(),
        over: HephProtocol::over(library.link()),
    };
    let ours = offer.hello().encode();
    let error = session::encode_error::<HephProtocol>;
    let said = match library.connect(&ours, Arc::new(Nobody), error) {
        Ok(connected) => Hello::decode(&connected.hello),
        // A plugin that refuses this heph still sends its hello.
        Err(ConnectError::Refused { hello }) => Hello::decode(&hello),
        Err(ConnectError::Broken(why)) => anyhow::bail!("{of}: {why}"),
    };
    let hello = said.and_then(|hello| hello.check().map(|()| hello));
    let hello = hello.with_context(|| format!("what {of} says of itself"))?;
    Ok(Requires::of(&hello))
}

/// Loads the library at `path` as the plugin that `load` describes.
///
/// A [`Refused`] in the error is the complete message for the user, and names the plugin. heph calls
/// nothing in a library that was built before heph's plugin protocol. Only the code that runs when the
/// library is opened has run then.
///
/// This waits for the plugin on the current thread. That thread may be a worker of a runtime with
/// several threads, and the other threads then take over its work. Meanwhile `runtime` does what the
/// plugin asks heph for, so the current thread must not be the only thread of `runtime`.
pub fn load(path: &Path, load: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    load_declared(path, load, None, runtime)
}

/// [`load`] for a library whose manifest says that it requires `declared`. If the library itself says
/// something else, heph refuses it before any part of the plugin is created.
pub fn load_declared(
    path: &Path,
    load: &Load,
    declared: Option<&Requires>,
    runtime: Handle,
) -> anyhow::Result<Loaded> {
    // This comes before the library is opened, because opening it already runs some of its code.
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    let id = PluginId {
        library: Some(path.display().to_string()),
        ..id(load)
    };
    let library = opened(path, &id, declared)?;
    let connect = |hello: &[u8], root, error| library.connect(hello, root, error);
    let starting = starting(load, &runtime);
    let way = Way::link(library.link(), &starting);
    over(&id, way, connect, load, declared, runtime)
}

fn starting(load: &Load, runtime: &Handle) -> Starting {
    Starting {
        plugin: load.name.clone(),
        host: None,
        after: STILL_STARTING,
        on: runtime.clone(),
    }
}

/// For tests: [`load`] of the plugin `P`, which is linked into this process.
///
/// From the first call on, everything works as for a library: the C layer, the hellos, the converters
/// and heph's side of each component. A test of any of the following needs a real library:
/// - The file, its checksum, `dlopen`, and the check that the library has an entry of this interface.
/// - What only the engine's `core.native` does: the manifest's `requires` and `entries`, and the
///   store's hold.
/// - Statics of the plugin's own. The linked plugin logs to heph's subscriber, without heph's filter for
///   plugins and without the removal of secrets. heph's tracker records its processes as heph's own, so
///   they outlive [`Loaded::hold`].
#[cfg(feature = "test-support")]
pub fn linked<P: plugin_abi::link::Plugin>(load: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    plugin_abi::link::set_one_copy();
    let entry = plugin_abi::capi::Entry::of::<P>();
    let connect = |hello: &[u8], root, error| entry.connect(hello, root, error);
    let starting = starting(load, &runtime);
    let way = Way::link(entry.link(), &starting);
    over(&id(load), way, connect, load, None, runtime)
}

/// The identity of a plugin that is not in a library.
pub(crate) fn id(load: &Load) -> PluginId {
    PluginId {
        name: load.name.clone(),
        version: load.version.clone(),
        manifest: load.manifest.clone(),
        library: None,
        host: None,
    }
}

/// How heph reaches a plugin.
pub(crate) struct Way<'a> {
    pub(crate) over: Over<'a>,
    /// For a guest, what keeps its host's processes alive.
    pub(crate) hold: Option<ProcessHold>,
    pub(crate) starting: &'a Starting,
}

impl<'a> Way<'a> {
    fn link(link: Link, starting: &'a Starting) -> Self {
        Self {
            over: HephProtocol::over(link),
            hold: None,
            starting,
        }
    }
}

/// Starts the plugin that `connect` reaches by `way`, and returns it once it runs.
pub(crate) fn over<C: Into<session::Connected>, E: Into<session::OpenError>>(
    id: &PluginId,
    way: Way<'_>,
    connect: impl FnOnce(&[u8], Arc<dyn Object>, ErrorEncoder) -> Result<C, E>,
    load: &Load,
    declared: Option<&Requires>,
    runtime: Handle,
) -> anyhow::Result<Loaded> {
    let name = load.name.as_str();
    let hello = heph_hello(concat!("heph ", env!("CARGO_PKG_VERSION")))?;
    let offer = Offer {
        full: &hello,
        features: features::ALL,
        switches: &load.switches,
        over: way.over,
    };
    let config = load.to_pb(logs::plugin_log_filter());
    let config = config.with_context(|| format!("the settings of the plugin `{name}`"))?;
    let processes = Arc::new(Processes::default());
    let hold = ProcessHold::on(processes.clone(), way.hold);
    let root = Arc::new(Root {
        plugin: name.to_owned(),
        processes,
        functions: Functions {
            all: load.functions.clone(),
            workspace_root: load.workspace_root.clone(),
            runtime: runtime.clone(),
        },
        assets: load.assets.clone(),
        runtime: runtime.clone(),
    });
    let route = move |arrived: session::Arrived<'_>| heph::route(&root, arrived);
    let limits = Limits::default();
    let mut said = Vec::new();
    let connect = |hello: &[u8], root: Arc<dyn Object>, error: ErrorEncoder| {
        let connected: session::Connected = connect(hello, root, error).map_err(Into::into)?.into();
        said = connected.hello.to_vec();
        Ok(connected)
    };
    let shaken = session::connect::<HephProtocol, _, session::OpenError>(
        id, &offer, &limits, route, connect,
    )?;
    let plugin = Hello::decode(&said).map_err(|why| id.broken(&why.to_string()))?;
    if let Some(declared) = declared {
        declared.check_library(id, &plugin)?;
    }
    let request = |agreed: [u8; 16]| pb::CreateRequest {
        agreed: Some(agreed.into()),
        config: config.into(),
        ..Default::default()
    };
    let agreement = shaken.agreement().clone();
    let wrong = |why| wrong(id, why);
    let answered = |reply| Ok(answered(id, &agreement, reply).map_err(wrong)?);
    let created = shaken.create::<plugin::op::Create, _>(request, answered);
    let (open, answer) = way.starting.wait_for(created).map_err(|why| {
        if why.is::<Refused>() {
            return why;
        }
        let why = failed_call(never_stopped(why), Stage::Config, name, None);
        why.context(NotCreated(name.to_owned()))
    })?;
    let caller = Caller {
        plugin: name.into(),
        id: Arc::new(id.clone()),
        open: Arc::new(open),
        runtime,
    };
    let not_implemented = connection::not_implemented(&agreement, &answer.implements);
    let on = id.host.clone();
    let connection = PluginConnection::new(&hello, &plugin, &agreement, not_implemented, on);
    let loaded = loaded(answer, &caller, hold, &load.switches).map_err(wrong)?;
    Ok(Loaded {
        connection: Some(connection),
        ..loaded
    })
}

/// The context in front of the error with which the creation of the plugin failed.
#[derive(Debug)]
pub(crate) struct NotCreated(pub(crate) String);

impl std::fmt::Display for NotCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "starting the plugin {:?}", self.0)
    }
}

/// The refusal for `why`, which is what is wrong with a component of the plugin.
fn wrong(id: &PluginId, why: anyhow::Error) -> Refused {
    id.broken(&format!("{why:#}"))
}

/// What a plugin's `create` answered, after heph has checked it.
#[derive(Default)]
struct Answer {
    components: Vec<(String, Remote, Kind)>,
    implements: Vec<Implements>,
    credentials: Option<pb::CredentialDecl>,
    off: Vec<(&'static Feature, OffReason)>,
}

/// An error here refuses the plugin, see [`wrong`].
fn answered(
    id: &PluginId,
    agreement: &Connection,
    (reply, mut refs): ReplyIn<plugin::op::Create, Session>,
) -> anyhow::Result<Answer> {
    let mut answer = Answer {
        credentials: reply.credentials.into_option(),
        off: kinds::off(agreement),
        ..Answer::default()
    };
    let mut names = Names {
        plugin: &id.name,
        taken: HashSet::new(),
        provider: None,
    };
    for component in reply.components {
        let name = component.name.unwrap_or_default();
        // A plugin that is newer than this heph leaves out the kinds that this heph does not know. So a
        // component without a kind is an error.
        let kind = component.kind.context("a component has no kind")?;
        let (word, feature, abilities) = known(&kind);
        ensure!(
            agreement.usable(Side::Plugin, feature.name),
            "it has the {word} {name:?}, and said that it has no such thing"
        );
        names.add(word, &name)?;
        let remote = refs.take(component.object)?;
        let remote = remote.component(abilities, &component.implements)?;
        answer.implements.push(Implements {
            component: component_name(&id.name, &name),
            abilities,
            implements: component.implements,
        });
        answer.components.push((name, remote, kind));
    }
    Ok(answer)
}

/// The names of a plugin's components, each with the word for its kind.
struct Names<'a> {
    plugin: &'a str,
    taken: HashSet<(&'static str, String)>,
    /// The one provider that a plugin may have.
    provider: Option<String>,
}

impl Names<'_> {
    /// Refuses a component that users could not reach or could not tell from another, and a second
    /// provider. An empty `name` means that the component has no name.
    fn add(&mut self, kind: &'static str, name: &str) -> anyhow::Result<()> {
        let nameless = name.is_empty() && [FUNCTION, HOST].contains(&kind);
        ensure!(!nameless, "a {kind} has no name");
        ensure!(
            name.is_empty() || is_valid_name_segment(name),
            "the name of the {kind} {name:?} is not {NAME_RULE}"
        );
        let full = component_name(self.plugin, name);
        if let Some((kind, full)) = self.taken.replace((kind, full.clone())) {
            anyhow::bail!("it has two {kind}s named `{full}`");
        }
        if kind == PROVIDER
            && let Some(first) = self.provider.replace(full.clone())
        {
            anyhow::bail!(
                "it has the providers `{first}` and `{full}`, and a plugin has at most one"
            );
        }
        Ok(())
    }
}

/// The two kinds whose components always have a name.
const FUNCTION: &str = "function";
const HOST: &str = "host";
/// The one kind of which a plugin has at most one component.
const PROVIDER: &str = "provider";

/// A kind of component: its name in errors, its feature, and the abilities that a component of the kind
/// can have.
type Known = (&'static str, &'static Feature, &'static [&'static Feature]);

fn known(kind: &Kind) -> Known {
    use features as f;
    match kind {
        Kind::Provider(_) => (PROVIDER, &f::PROVIDER, &ops::provider::ABILITIES),
        Kind::Driver(_) => ("driver", &f::DRIVER, &ops::driver::ABILITIES),
        Kind::Function(_) => (FUNCTION, &f::FUNCTION, &ops::function::ABILITIES),
        Kind::Hook(_) => ("hook", &f::HOOK, &ops::hook::ABILITIES),
        Kind::Runner(_) => ("runner", &f::RUNNER, &ops::runner::ABILITIES),
        Kind::Presenter(_) => {
            let feature = &f::CREDENTIAL_PRESENTER;
            ("credential presenter", feature, &ops::presenter::ABILITIES)
        }
        Kind::Source(_) => {
            let feature = &f::CREDENTIAL_SOURCE;
            ("credential source", feature, &ops::source::ABILITIES)
        }
        Kind::Backend(_) => ("cache backend", &f::CACHE_BACKEND, &ops::backend::ABILITIES),
        Kind::Host(_) => (HOST, &f::HOST, &ops::host::ABILITIES),
    }
}

/// A component of a running plugin. The code of each kind makes heph's own type from this and from what
/// the plugin declares about the component.
pub(crate) struct Created {
    /// Its name within the plugin.
    pub(crate) name: String,
    /// For the generated `Handle` of its kind.
    // Before `caller`, whose drop can close the connection.
    pub(crate) remote: Remote,
    pub(crate) caller: Caller,
}

fn loaded(
    answer: Answer,
    caller: &Caller,
    hold: ProcessHold,
    switches: &Switches,
) -> anyhow::Result<Loaded> {
    let mut loaded = Loaded {
        off: answer.off,
        hold,
        ..Loaded::default()
    };
    if let Some(decl) = answer.credentials {
        loaded.credentials = presenter::declared(decl)?;
    }
    for (name, remote, kind) in answer.components {
        let created = Created {
            name: name.clone(),
            remote,
            caller: caller.clone(),
        };
        match kind {
            // This overwrites nothing, because `Names` has refused a second provider.
            Kind::Provider(decl) => {
                loaded.provider = Some(RemoteProvider::new(created, *decl)?);
            }
            Kind::Driver(decl) => {
                let driver = driver::remote(created, *decl)?;
                loaded.drivers.push((name, driver));
            }
            Kind::Function(decl) => loaded.functions.push(function::remote(created, *decl)?),
            Kind::Hook(decl) => {
                let hook = hook::remote(created, *decl, loaded.hold.clone())?;
                loaded.hooks.push((name, hook));
            }
            Kind::Runner(decl) => loaded.runners.push(runner::remote(created, *decl)?),
            Kind::Presenter(decl) => loaded.presenters.push(presenter::remote(created, *decl)?),
            Kind::Source(decl) => loaded.sources.push(source::remote(created, *decl)?),
            Kind::Backend(decl) => loaded.cache_backends.push(backend::remote(created, *decl)?),
            Kind::Host(decl) => {
                let host = host::remote(created, *decl, &loaded.hold, switches.clone())?;
                loaded.hosts.push(host);
            }
        }
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::provider;
    use plugin_abi::protocol::plugin_hello;
    use plugin_abi::session::Refs;

    fn component(name: &str, kind: Option<Kind>) -> pb::Component {
        pb::Component {
            name: Some(name.to_owned()),
            kind,
            ..Default::default()
        }
    }

    /// The agreement with a plugin that has every kind except those in `without`.
    fn agreement(without: &[&str]) -> Connection {
        let heph = heph_hello("heph").expect("heph's hello");
        let mut plugin = plugin_hello("toy", &[]).expect("the plugin's hello");
        plugin.provides.retain(|name| !without.contains(&&**name));
        let offer = Offer {
            full: &heph,
            features: features::ALL,
            switches: &Switches::default(),
            over: HephProtocol::over(Link::C { layer: 1 }),
        };
        offer.settle(&plugin).expect("a connection")
    }

    fn toy() -> PluginId {
        PluginId {
            name: "toy".to_owned(),
            ..PluginId::default()
        }
    }

    fn answer(agreement: &Connection, components: &[pb::Component]) -> anyhow::Result<Answer> {
        let reply = pb::CreateReply {
            components: components.to_vec(),
            ..Default::default()
        };
        answered(&toy(), agreement, (reply, Refs::default()))
    }

    /// One of each kind.
    fn kinds() -> [Kind; 9] {
        [
            pb::ProviderDecl::default().into(),
            pb::DriverDecl::default().into(),
            pb::FunctionDecl::default().into(),
            pb::HookDecl::default().into(),
            pb::RunnerDecl::default().into(),
            pb::PresenterDecl::default().into(),
            pb::SourceDecl::default().into(),
            pb::BackendDecl::default().into(),
            pb::HostDecl::default().into(),
        ]
    }

    /// The components here have no object, so the error is that heph asks for one. heph checks the name
    /// before that.
    #[test]
    fn a_component_of_a_kind_that_is_on_is_used() {
        let all = agreement(&[]);
        for kind in kinds() {
            let misnamed = |name| {
                let why = answer(&all, &[component(name, Some(kind.clone()))]).err();
                let why = why.expect("it has no object").to_string();
                why.contains("name of the")
            };
            assert!(misnamed("Known"), "{kind:?}");
            assert!(!misnamed("known"), "{kind:?}");
        }
        assert_eq!(kinds::off(&all), []);
    }

    /// An SDK that follows the protocol never sends such a component. If heph dropped it silently, nobody
    /// would notice that the plugin's SDK breaks the protocol.
    #[test]
    fn a_component_of_a_kind_that_heph_cannot_read_refuses_the_plugin() {
        let refused = |agreement: &Connection, component| {
            let refused = answer(agreement, &[component]).err();
            refused.expect("a refusal").to_string()
        };
        let all = agreement(&[]);
        assert_eq!(
            refused(&all, component("later", None)),
            "a component has no kind"
        );
        // The plugin's hello says that it has no component of the kind.
        for kind in kinds() {
            let (word, feature, _) = known(&kind);
            let without = agreement(&[feature.name]);
            assert_eq!(
                refused(&without, component("it", Some(kind))),
                format!("it has the {word} \"it\", and said that it has no such thing")
            );
            assert_eq!(kinds::off(&without), [(feature, OffReason::LeftOut)]);
        }
    }

    /// Only a plugin made without heph's SDK sends such a declaration. If heph used a default for it, the
    /// error would appear in some BUILD file instead: an unknown option, or a function that takes no
    /// arguments.
    #[test]
    fn a_declaration_that_cannot_be_read_refuses_the_plugin() {
        let nameless = || {
            let fields = vec![pb::SchemaField::default()];
            Some(pb::Schema {
                fields,
                ..Default::default()
            })
        };
        let no_name = "Schema.fields[0]: SchemaField.name is missing";
        for (read, of, says) in [
            (
                driver::schema_of("it", None).err(),
                "the schema of the driver `it`",
                "DriverDecl.schema",
            ),
            (
                driver::schema_of("it", nameless()).err(),
                "the schema of the driver `it`",
                no_name,
            ),
            (
                provider::state_schema_of("it", nameless()).err(),
                "the state schema of `it`",
                no_name,
            ),
            (
                function::declared("it", pb::FunctionDecl::default()).err(),
                "the function `it`",
                "FunctionDecl.signature is missing",
            ),
        ] {
            let why = wrong(&toy(), read.expect(of));
            assert_eq!(why.reason.code(), "broken", "{why}");
            let why = why.to_string();
            assert!(why.starts_with("plugin \"toy\""), "{why}");
            assert!(why.contains(&format!("{of}: {says}")), "{why}");
        }
        // A provider may leave out its state schema.
        let none = provider::state_schema_of("it", None);
        assert!(none.expect("no schema").is_none());
    }

    #[test]
    fn components_are_named_by_the_rule_and_each_otherwise() {
        let add = |kinds: &[(&'static str, &str)]| {
            let mut names = Names {
                plugin: "toy",
                taken: HashSet::new(),
                provider: None,
            };
            let mut kinds = kinds.iter();
            let added = kinds.try_for_each(|(kind, name)| names.add(kind, name));
            added.map_err(|why| why.to_string())
        };
        for odd in ["Go", "a.b", "a-b", "1a", " ", "é", "a\n"] {
            let why = format!("the name of the driver {odd:?} is not [a-z_][a-z0-9_]*");
            assert_eq!(add(&[("driver", odd)]), Err(why));
        }
        // Two components of different kinds may have the same name.
        let fine = [
            ("driver", "a"),
            ("driver", "_1"),
            ("driver", ""),
            ("hook", "a"),
            ("hook", ""),
            (PROVIDER, "a"),
            (FUNCTION, "a"),
            (FUNCTION, "toy"),
        ];
        assert_eq!(add(&fine), Ok(()));
        let nameless = Err("a function has no name".to_owned());
        assert_eq!(add(&[(FUNCTION, "")]), nameless);
        for (one, other, full) in [("a", "a", "toy.a"), ("", "", "toy"), ("toy", "", "toy")] {
            let why = format!("it has two hooks named `{full}`");
            assert_eq!(add(&[("hook", one), ("hook", other)]), Err(why));
        }
    }
}
