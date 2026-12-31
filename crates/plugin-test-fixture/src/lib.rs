//! The fixture plugin. Data drives it, and it reports everything it receives.
//!
//! Two of the plugin's options drive it. `script` is the path of a JSON file
//! that says, for every component and call, what to answer, fail with, log or
//! call back into heph. `journal` is the path of a file to which it appends one
//! JSON line for each request it receives and for each callback's outcome.
//! [`plain`] defines the form of the data, and [`script`] defines the steps.
//!
//! Every type here comes from `hplugin`. The shared library in
//! `crates/plugin-test-fixture-cdylib` puts them behind an interface, so this
//! crate does not depend on the interface that it is tested over.
//!
//! The scenarios are in `tests/conformance`.

#![expect(
    clippy::indexing_slicing,
    reason = "a JSON value indexed by a key that is not there reads as null, which is what an \
              unscripted call means"
)]

pub mod cost;
pub mod credentials;
pub mod errors;
pub mod exec;
pub mod hosts;
mod logs;
pub mod plain;
pub mod provider;
pub mod script;
pub mod shape;
pub mod terminal;

use anyhow::Context as _;
use hcore::hasync::Cancellable;
pub use hplugin::function::FunctionCaller;
use plain::Plain;
use script::Core;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// One of the plugin's own assets, a file or a tree, with its whole content.
pub struct Asset {
    pub root: PathBuf,
    pub is_file: bool,
    pub files: Vec<AssetFile>,
}

/// One file of an [`Asset`]: what the plugin is told about it, and what it reads.
pub struct AssetFile {
    pub path: String,
    /// Its SHA-256, and whether it is executable.
    pub digest: anyhow::Result<(String, bool)>,
    pub content: anyhow::Result<Vec<u8>>,
}

impl Asset {
    fn to_plain(&self) -> Json {
        let files = self.files.iter().map(|f| {
            let AssetFile {
                path,
                digest,
                content,
            } = f;
            let err = |e| json!({"err": errors::to_plain(e)});
            json!({
                "path": path,
                "digest": digest.as_ref().map_or_else(err, Plain::to_plain),
                "content": content.as_ref().map_or_else(err, Plain::to_plain),
            })
        });
        json!({
            "root": self.root.to_plain(),
            "is_file": self.is_file,
            "files": plain::summed(files.collect()),
        })
    }
}

/// What a plugin reaches through its create context, the same over every
/// interface.
#[async_trait::async_trait]
pub trait HostSide: Send + Sync {
    fn functions(&self) -> Arc<dyn FunctionCaller>;
    async fn asset(
        &self,
        name: &str,
        ctoken: Option<&(dyn Cancellable + Send + Sync)>,
    ) -> anyhow::Result<Asset>;
}

/// What the create call was given.
pub struct Created {
    pub name: String,
    pub root: PathBuf,
    /// `None` over an interface that does not say it.
    pub home: Option<PathBuf>,
    pub options: BTreeMap<String, Json>,
}

/// The parts of the plugin a script asks for.
#[derive(Default)]
pub struct Fixture {
    pub provider: Option<Arc<dyn hplugin::provider::Provider>>,
    pub drivers: Vec<Box<dyn hdriver_support::driver_managed::ManagedDriver>>,
    pub functions: Vec<hplugin::function::PluginFnDef>,
    pub hooks: Vec<Arc<dyn hplugin::hook::Hook>>,
    pub runners: Vec<Arc<dyn hexecrunner::registry::ExecRunner>>,
    pub presenters: Vec<Arc<dyn hplugin::credential::CredentialPresenter>>,
    pub credential_decl: hplugin::credential::PluginCredentialDecl,
    pub sources: Vec<Arc<dyn hplugin::credential::source::CredentialSource>>,
    pub backends: Vec<Arc<dyn hplugin::cache_backend::CacheBackendFactory>>,
    pub hosts: Vec<Arc<dyn host_api::Adapter>>,
}

/// The components under `kind`, by name.
fn names<'a>(script: &'a Json, kind: &str) -> impl Iterator<Item = String> + use<'a> {
    script[kind]
        .as_object()
        .into_iter()
        .flat_map(|o| o.keys().cloned())
}

/// Builds what the script asks for.
pub fn create(created: Created, host: Arc<dyn HostSide>) -> anyhow::Result<Fixture> {
    let Created {
        name,
        root,
        home,
        mut options,
    } = created;
    let mut file = |key: &str| {
        options
            .remove(key)
            .and_then(|v| v.as_str().map(PathBuf::from))
            .with_context(|| format!("the fixture needs its `{key}` option, a path"))
    };
    let (script, journal) = (file("script")?, file("journal")?);
    let text = std::fs::read(&script).with_context(|| format!("reading {}", script.display()))?;
    let script: Json = serde_json::from_slice(&text).context("reading the script")?;
    if script["cost"] == true {
        return cost::components();
    }
    let journal = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&journal)
        .with_context(|| format!("opening {}", journal.display()))?;
    let core = Arc::new(Core::new(script, host, root.clone(), journal));
    core.note(
        "create",
        "req",
        json!({"name": name, "root": root.to_plain(), "home": home.to_plain(), "options": options}),
    );
    // A create call cannot await, so its callbacks into heph block this thread.
    let steps = core.at(&["create"]);
    futures::executor::block_on(core.play("create", steps, &mut script::NoPort, None))?;
    let s = &core.script;
    Ok(Fixture {
        provider: s["provider"]
            .is_object()
            .then(|| Arc::new(provider::Provides(Arc::clone(&core), name)) as _),
        drivers: names(s, "drivers")
            .map(|n| Box::new(exec::Drives(Arc::clone(&core), n)) as _)
            .collect(),
        functions: names(s, "functions")
            .map(|n| provider::function(&core, n))
            .collect::<anyhow::Result<_>>()?,
        hooks: names(s, "hooks")
            .map(|n| Arc::new(provider::Hooks(Arc::clone(&core), n)) as _)
            .collect(),
        runners: names(s, "runners")
            .map(|n| Arc::new(exec::Runs(Arc::clone(&core), n)) as _)
            .collect(),
        presenters: names(s, "presenters")
            .map(|n| Arc::new(credentials::Presents(Arc::clone(&core), n)) as _)
            .collect(),
        credential_decl: Plain::from_plain(&s["credential_decl"])?,
        sources: names(s, "sources")
            .map(|n| Arc::new(credentials::Sources(Arc::clone(&core), n)) as _)
            .collect(),
        backends: names(s, "backends")
            .map(|n| Arc::new(credentials::Backends(Arc::clone(&core), n)) as _)
            .collect(),
        hosts: names(s, "hosts")
            .map(|n| Arc::new(hosts::Hosts(Arc::clone(&core), n)) as _)
            .collect(),
    })
}
