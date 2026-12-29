//! Loading a plugin out of its library.

use crate::assets::{self, HostAssets};
use crate::call::{Caller, never_stopped, wait_for};
pub use crate::config::Load;
use crate::connection::{self, Implements, PluginConnection};
use crate::errors::HephProtocol;
use crate::function::Functions;
pub use crate::hold::ProcessHold;
use crate::hold::Processes;
use crate::kinds;
pub use crate::kinds::{Skipped, why_off};
use crate::logs::{self, EventField};
use crate::provider::RemoteProvider;
use crate::{backend, driver, function, hook, presenter, runner, source};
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
use plugin_abi::agree::{Connection, Hello, OffReason, Offer, PluginId, Refused, Switches};
use plugin_abi::convert1::diag::errors::failed_call;
use plugin_abi::feature::Feature;
use plugin_abi::link::{ConnectError, Connected, ErrorEncoder, Link, Object};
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

/// heph's root object, for one plugin. It goes when the connection is closed.
struct Root {
    plugin: String,
    processes: Arc<Processes>,
    functions: Functions,
    assets: Option<Arc<dyn HostAssets>>,
    /// Where heph reads them.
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

/// A plugin's components, by their names within the plugin, and what it says beside them.
///
/// Dropping the last component ends the plugin, once its last call has ended. Its library stays
/// loaded.
///
/// `hold` has to be kept for as long as the components are used: without it, what the plugin starts is
/// killed.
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
    /// Those that the plugin has and heph cannot use.
    pub skipped: Vec<Skipped>,
    /// The kinds that are off on this connection, and why: for the error when somebody names a
    /// component of one ([`why_off`]). The plugin may have had some and left them out.
    pub off: Vec<(&'static Feature, OffReason)>,
    /// What it and heph have between them. `None` only for one that was never connected.
    pub connection: Option<PluginConnection>,
    pub hold: ProcessHold,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Loaded")
            .field("provider", &self.provider)
            .field("skipped", &self.skipped)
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
        // It is not there, or not for this machine.
        _ => id.load_failed(&why.to_string()),
    })
}

/// heph's root object for a plugin that is only asked for its hello. It has no op.
struct Nobody;

impl Object for Nobody {}

/// What the library at `path` says that it requires, also if this heph does not have it.
///
/// The library is opened, which runs code of its, and nothing of the plugin is made. What the user
/// holds back of heph has no part in it. That it cannot be opened, or is no plugin of heph's protocol,
/// is a [`LoadError`].
pub fn required(path: &Path) -> anyhow::Result<Requires> {
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    let library = plugin_link_native::load(path)?;
    let connect = |hello: &[u8], root, error| library.connect(hello, root, error);
    required_over(&path.display().to_string(), library.link(), connect)
}

/// For tests: [`required`] of the plugin `P`, which is linked into this process.
#[cfg(feature = "test-support")]
pub fn linked_required<P: plugin_abi::link::Plugin>() -> anyhow::Result<Requires> {
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    plugin_abi::link::set_one_copy();
    let entry = plugin_abi::capi::Entry::of::<P>();
    let connect = |hello: &[u8], root, error| entry.connect(hello, root, error);
    required_over("the plugin", entry.link(), connect)
}

/// What the plugin that `connect` reaches over `link` requires. `of` is what errors call it.
fn required_over(
    of: &str,
    link: Link,
    connect: impl FnOnce(&[u8], Arc<dyn Object>, ErrorEncoder) -> Result<Connected, ConnectError>,
) -> anyhow::Result<Requires> {
    let full = heph_hello(concat!("heph ", env!("CARGO_PKG_VERSION")))?;
    let offer = Offer {
        full: &full,
        features: features::ALL,
        switches: &Switches::default(),
        over: HephProtocol::over(link),
        relay: None,
    };
    let ours = offer.hello().encode();
    let error = session::encode_error::<HephProtocol>;
    let said = match connect(&ours, Arc::new(Nobody), error) {
        Ok(connected) => Hello::decode(&connected.hello),
        // A plugin that wants another heph says who it is all the same.
        Err(ConnectError::Refused { hello }) => Hello::decode(&hello),
        Err(ConnectError::Broken(why)) => anyhow::bail!("{of}: {why}"),
    };
    let hello = said.and_then(|hello| hello.check().map(|()| hello));
    let hello = hello.with_context(|| format!("what {of} says of itself"))?;
    Ok(Requires::of(&hello))
}

/// Loads the library at `path` as the plugin that `load` says.
///
/// A [`Refused`] in the error is the whole message for the user: it names the plugin. Of a library
/// from before heph's plugin protocol nothing is called, but for what runs when it is opened.
///
/// It waits for the plugin on this thread, which may be a worker of a runtime with several threads: the
/// others take over its work. What the plugin asks heph for meanwhile is worked on by `runtime`, so the
/// thread may not be the only one of that.
pub fn load(path: &Path, load: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    load_declared(path, load, None, runtime)
}

/// [`load`] of the library whose manifest says `declared` of it. It is refused if it says otherwise,
/// before anything of the plugin is made.
pub fn load_declared(
    path: &Path,
    load: &Load,
    declared: Option<&Requires>,
    runtime: Handle,
) -> anyhow::Result<Loaded> {
    // Before the library is opened, which runs code of its already.
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    let id = PluginId {
        library: Some(path.display().to_string()),
        ..id(load)
    };
    let library = opened(path, &id, declared)?;
    let connect = |hello: &[u8], root, error| library.connect(hello, root, error);
    over(&id, library.link(), connect, load, declared, runtime)
}

/// For tests: [`load`] of the plugin `P`, which is linked into this process.
///
/// All goes the way of a library's from the first call on: the C layer, the hellos, the converters
/// and heph's side of each component. What is not there:
/// - the file, its checksum and `dlopen`, and that it has an entry of this interface;
/// - what only the engine's `core.native` does: the manifest's `requires` and `entries`, and the
///   store's hold;
/// - statics of the plugin's own. It logs to heph's subscriber, without heph's filter for plugins and
///   without the scrubber of secrets, and heph's tracker has its processes as heph's own: they
///   outlive [`Loaded::hold`]. A test of any of these takes a library.
#[cfg(feature = "test-support")]
pub fn linked<P: plugin_abi::link::Plugin>(load: &Load, runtime: Handle) -> anyhow::Result<Loaded> {
    process_supervisor::ensure_started().context("starting the process supervisor for a plugin")?;
    plugin_abi::link::set_one_copy();
    let entry = plugin_abi::capi::Entry::of::<P>();
    let connect = |hello: &[u8], root, error| entry.connect(hello, root, error);
    over(&id(load), entry.link(), connect, load, None, runtime)
}

/// Of a plugin that is in no library.
fn id(load: &Load) -> PluginId {
    PluginId {
        name: load.name.clone(),
        version: load.version.clone(),
        manifest: load.manifest.clone(),
        library: None,
    }
}

/// The plugin that `connect` reaches over `link`, once it runs.
fn over(
    id: &PluginId,
    link: Link,
    connect: impl FnOnce(&[u8], Arc<dyn Object>, ErrorEncoder) -> Result<Connected, ConnectError>,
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
        over: HephProtocol::over(link),
        relay: None,
    };
    let config = load.to_pb(logs::plugin_log_filter());
    let config = config.with_context(|| format!("the settings of the plugin `{name}`"))?;
    let processes = Arc::new(Processes::default());
    let hold = ProcessHold::on(processes.clone());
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
        let connected = connect(hello, root, error)?;
        said = connected.hello.to_vec();
        Ok(connected)
    };
    let shaken = session::connect::<HephProtocol>(id, &offer, &limits, route, connect)?;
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
    let (open, answer) = wait_for(created).map_err(|why| {
        if why.is::<Refused>() {
            return why;
        }
        let why = failed_call(never_stopped(why), Stage::Config, name, None);
        why.context(format!("starting the plugin {name:?}"))
    })?;
    let caller = Caller {
        plugin: name.into(),
        id: Arc::new(id.clone()),
        open: Arc::new(open),
        runtime,
    };
    for (kind, said) in said_of_skipped(id, &agreement, &answer.skipped) {
        let components = listed(&answer.skipped, kind);
        tracing::warn!(components, effect = kind.effect, "{said}");
    }
    let not_implemented = connection::not_implemented(&agreement, &answer.implements);
    let connection = PluginConnection::new(&hello, &plugin, &agreement, not_implemented);
    let loaded = loaded(answer, &caller, hold).map_err(wrong)?;
    Ok(Loaded {
        connection: Some(connection),
        ..loaded
    })
}

/// The refusal for `why`, which is what is wrong with a component of the plugin. If it is a [`Refused`]
/// already, the plugin is fine, and nobody is told to correct it.
fn wrong(id: &PluginId, why: anyhow::Error) -> Refused {
    let broken = |why: anyhow::Error| id.broken(&format!("{why:#}"));
    why.downcast().unwrap_or_else(broken)
}

/// One line for each kind of which a component is left out, however many components it has.
fn said_of_skipped(
    id: &PluginId,
    agreement: &Connection,
    skipped: &[Skipped],
) -> Vec<(&'static Feature, String)> {
    // Only a host in between can lack a kind that both sides have.
    let host = agreement.host().unwrap_or_default();
    let is_skipped = |kind: &&Feature| skipped.iter().any(|skipped| skipped.kind == *kind);
    let kinds = features::ALL.iter().copied().filter(is_skipped);
    kinds
        .map(|kind| (kind, id.kind_skipped(kind.name, host)))
        .collect()
}

/// The names of the components of `kind`, of which one may be empty.
fn listed(skipped: &[Skipped], kind: &Feature) -> String {
    let of_it = skipped.iter().filter(|skipped| skipped.kind == kind);
    let names = of_it.map(|skipped| match skipped.name.as_str() {
        "" => "unnamed",
        name => name,
    });
    names.collect::<Vec<_>>().join(", ")
}

/// What a plugin's `create` answered, once it has been judged.
#[derive(Default)]
struct Answer {
    components: Vec<(String, Remote, Kind)>,
    implements: Vec<Implements>,
    credentials: Option<pb::CredentialDecl>,
    skipped: Vec<Skipped>,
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
        // A plugin that is newer than this heph has left out what no heph had before.
        let kind = component.kind.context("a component has no kind")?;
        let (word, feature, abilities) = known(&kind);
        if !kinds::used(agreement, id, feature, word, &name)? {
            let kind = feature;
            answer.skipped.push(Skipped { name, kind });
            continue;
        }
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
    /// Refuses what users could not reach, or not tell from another, and a second provider. An empty
    /// `name` is none.
    fn add(&mut self, kind: &'static str, name: &str) -> anyhow::Result<()> {
        ensure!(kind != FUNCTION || !name.is_empty(), "a {kind} has no name");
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

/// The one kind whose components always have a name.
const FUNCTION: &str = "function";
/// The one kind of which a plugin has at most one component.
const PROVIDER: &str = "provider";

/// What a kind of component is: what errors call one, the feature that it is, and the abilities that
/// one can have.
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
    }
}

/// A component of a running plugin. Each kind makes heph's own type of it, out of this and of what the
/// plugin declares about it.
pub(crate) struct Created {
    /// Its name within the plugin.
    pub(crate) name: String,
    /// For the generated `Handle` of its kind.
    // Before `caller`, whose drop can close the connection.
    pub(crate) remote: Remote,
    pub(crate) caller: Caller,
}

fn loaded(answer: Answer, caller: &Caller, hold: ProcessHold) -> anyhow::Result<Loaded> {
    let mut loaded = Loaded {
        skipped: answer.skipped,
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
            // The only one: `Names` has refused a second.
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
        }
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider;
    use plugin_abi::agree::{Hello, Over, Relay, Switches};
    use plugin_abi::link::Link;
    use plugin_abi::protocol::plugin_hello;
    use plugin_abi::session::Refs;

    fn component(name: &str, kind: Option<Kind>) -> pb::Component {
        pb::Component {
            name: Some(name.to_owned()),
            kind,
            ..Default::default()
        }
    }

    /// Of a plugin that has all kinds but those `without`, behind a host that carries those that
    /// `carries`. `None`: there is no host.
    fn agreement(without: &[&str], carries: Option<&dyn Fn(&Feature) -> bool>) -> Connection {
        let heph = heph_hello("heph").expect("heph's hello");
        let mut plugin = plugin_hello("toy", &[]).expect("the plugin's hello");
        let settle = |relay, plugin: &Hello| {
            let offer = Offer {
                full: &heph,
                features: features::ALL,
                switches: &Switches::default(),
                over: Over::new(Link::Pipe, |_, _| true),
                relay,
            };
            offer.settle(plugin).expect("a connection")
        };
        let own = settle(None, &plugin);
        plugin.provides.retain(|name| !without.contains(&&**name));
        let Some(carries) = carries else {
            return settle(None, &plugin);
        };
        let carried = features::ALL.iter().filter(|f| carries(f));
        let relay = Relay {
            name: "a.host",
            carries: &carried.map(|f| f.name.to_owned()).collect(),
            own: &own,
        };
        settle(Some(relay), &plugin)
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
    fn kinds() -> [Kind; 8] {
        [
            pb::ProviderDecl::default().into(),
            pb::DriverDecl::default().into(),
            pb::FunctionDecl::default().into(),
            pb::HookDecl::default().into(),
            pb::RunnerDecl::default().into(),
            pb::PresenterDecl::default().into(),
            pb::SourceDecl::default().into(),
            pb::BackendDecl::default().into(),
        ]
    }

    /// These have no object, and heph asks for it. The name is looked at before that.
    #[test]
    fn a_component_of_a_kind_that_is_on_is_used() {
        let all = agreement(&[], None);
        for kind in kinds() {
            let misnamed = |name| {
                let why = answer(&all, &[component(name, Some(kind.clone()))]).err();
                let why = why.expect("it is skipped").to_string();
                why.contains("name of the")
            };
            assert!(misnamed("Known"), "{kind:?}");
            assert!(!misnamed("known"), "{kind:?}");
        }
        assert_eq!(kinds::off(&all), []);
    }

    /// No kit that keeps to the protocol sends one, and a component that is lost with no word would hide
    /// that this one does not.
    #[test]
    fn a_component_of_a_kind_that_heph_cannot_read_refuses_the_plugin() {
        let refused = |agreement: &Connection, component| {
            let refused = answer(agreement, &[component]).err();
            refused.expect("a refusal").to_string()
        };
        let all = agreement(&[], None);
        assert_eq!(
            refused(&all, component("later", None)),
            "a component has no kind"
        );
        // It has said that it has none.
        for kind in kinds() {
            let (word, feature, _) = known(&kind);
            let without = agreement(&[feature.name], None);
            assert_eq!(
                refused(&without, component("it", Some(kind))),
                format!("it has the {word} \"it\", and said that it has no such thing")
            );
            assert_eq!(kinds::off(&without), [(feature, OffReason::LeftOut)]);
        }
    }

    /// Only a plugin made without heph's SDK sends one. Were a default read for it, the error would be
    /// in some BUILD file: an option that nobody knows, or a function that takes nothing.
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
        // A provider need not say.
        let none = provider::state_schema_of("it", None);
        assert!(none.expect("no schema").is_none());
    }

    /// What a host does not carry is no fault of the plugin's, which cannot know it. It does without all
    /// kinds but a provider, whose loss nobody would see.
    #[test]
    fn a_kind_that_the_host_does_not_carry_is_left_out() {
        for kind in kinds() {
            let (_, feature, _) = known(&kind);
            let behind = agreement(&[], Some(&|f| f.name != feature.name));
            // Of a name that would be refused, were it used.
            let answered = answer(&behind, &[component("No Name", Some(kind))]);
            if feature.name == "provider" {
                // Said for the host, with no word of correcting the plugin.
                let why = wrong(&toy(), answered.err().expect("a refusal"));
                assert_eq!(why.reason.code(), "host_lacks_feature");
                assert_eq!(
                    why.to_string(),
                    "plugin \"toy\" needs \"provider\", which host \"a.host\" does not carry."
                );
                continue;
            }
            let answered = answered.expect("an answer");
            let name = "No Name".to_owned();
            let kind = feature;
            assert_eq!(answered.skipped, [Skipped { name, kind }]);
            assert_eq!(answered.off, [(feature, OffReason::Host)]);
            assert!(answered.components.is_empty());
            // However many the plugin has of it, that is said once.
            let two = [answered.skipped.clone(), answered.skipped].concat();
            let said = format!(
                "plugin \"toy\": host \"a.host\" does not carry \"{}\", so heph does without what \
                 this plugin has of that kind.",
                feature.name
            );
            assert_eq!(said_of_skipped(&toy(), &behind, &two), [(feature, said)]);
        }
    }

    #[test]
    fn what_is_left_out_is_listed_by_its_kind() {
        let (hook, driver) = (&features::HOOK, &features::DRIVER);
        let odd = [
            ("later", hook),
            ("a", driver),
            ("", hook),
            ("No Name", hook),
        ];
        let odd = odd.map(|(name, kind)| Skipped {
            name: name.to_owned(),
            kind,
        });
        assert_eq!(listed(&odd, hook), "later, unnamed, No Name");
        assert_eq!(listed(&odd, driver), "a");
        assert_eq!(listed(&odd, &features::RUNNER), "");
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
        // Of two kinds, one name may be the same.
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
