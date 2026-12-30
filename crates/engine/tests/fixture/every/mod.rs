//! One component of each kind, for `protocol_library`: in the library `every_kind.rs`, and linked into
//! a test.
//!
//! Options, each optional:
//! - `ran`: the file in which each run is noted, by its target's name;
//! - `process`: as in `process.rs`. The library's plugin then has nothing but its function;
//! - `only`: the one kind of component that the plugin has, as a manifest has it. `credentials`: it has
//!   no component;
//! - `twice`: it has a second provider.

use anyhow::Context as _;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use hcore::hartifactcontent::WalkEntryKind;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hdriver_support::driver_managed::{
    ManagedDriver, ManagedRunRequest, ManagedRunResponse, content_hashout,
};
use hexecrunner::SpecRewrite;
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use hmodel::htaddr::parse_addr;
use hmodel::htpkg::PkgBuf;
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackendFactory, OpenRequest, Opened,
};
use hplugin::config::Options;
use hplugin::credential::source::{
    Acquired, CredentialSource, MaterialKindDecl, ProbeOutcome, SourceContext, Yield,
};
use hplugin::credential::{
    CiDetector, CredentialPresenter, EnvName, PluginCredentialDecl, PresentRequest, PresenterDecl,
    Rendered,
};
use hplugin::driver::outputartifact::{Content, ContentRaw, OutputArtifact, Type};
use hplugin::driver::targetdef::{
    CacheConfig, DependentsKey, Input, InputMode, InputOrigin, Output, TargetDef, path,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, DriverField, DriverSchema, ParseRequest,
    ParseResponse, TargetAddr,
};
use hplugin::error::{CancelledError, Exit, ProcessFailed};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::hook::Hook;
use hplugin::provider::{
    GetError, GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest,
    ListResponse, ProbeRequest, ProbeResponse, Provider, TargetSpec,
};
use hplugin::{driver, provider};
use plugin_sdk::PluginTree;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::sync::Arc;

#[path = "../process.rs"]
mod process;

/// The asset that the plugin reads when it is made. Its text is in every target.
pub(crate) const NOTE: &str = "note";

/// Not in the order of their names.
pub(crate) const DRIVERS: [&str; 3] = ["makes", "also_makes", "tells"];

/// What the library hands to heph.
pub(crate) struct Every {
    pub(crate) credentials: PluginCredentialDecl,
    pub(crate) function: PluginFnDef,
    /// Every other component, but for the drivers.
    pub(crate) it: Arc<It>,
    only: Option<String>,
}

impl Every {
    /// Whether the plugin is to have its components of `kind`.
    pub(crate) fn has(&self, kind: &str) -> bool {
        self.only.as_deref().is_none_or(|only| only == kind)
    }
}

pub(crate) struct It {
    pub(crate) plugin: String,
    pub(crate) note: String,
    pub(crate) ran: Option<String>,
}

pub(crate) fn every(plugin: &str, options: &Options, note: &PluginTree) -> anyhow::Result<Every> {
    if let Some(socket) = process::socket(options, "process")? {
        process::start_cat(socket)?;
    }
    let text = |name: &str| Some(options.get(name)?.as_str()?.to_owned());
    let it = It {
        plugin: plugin.to_owned(),
        note: String::from_utf8(note.read(note.files().next().context("no file")?)?)?,
        ran: text("ran"),
    };
    Ok(Every {
        credentials: PluginCredentialDecl {
            ci_detectors: vec![CiDetector::new("ci", "EVERY_CI")],
            ..Default::default()
        },
        function: PluginFnDef {
            name: "says".to_owned(),
            signature: FnSignature {
                positional: vec![Param::required("what", ParamType::String)],
                named: Vec::new(),
                variadic: None,
                returns: ParamType::String,
            },
            doc: String::new(),
            func: Arc::new(Says),
        },
        it: Arc::new(it),
        only: text("only"),
    })
}

/// `it`, whatever it is given but for `fails`.
struct Says;

#[async_trait::async_trait]
impl PluginFn for Says {
    async fn call(&self, _: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let what = args.positional.first();
        anyhow::ensure!(
            !matches!(what, Some(Value::String(what)) if what == "fails"),
            "nothing to say"
        );
        Ok(Value::String("it".to_owned()).into())
    }
}

type Listed<'a, T> =
    BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>>;

/// The names of the targets of its provider.
const TARGETS: &[&str] = &["dep", "user", "waits"];

/// `//<plugin>:user`, which needs `//<plugin>:dep`, and `//<plugin>:waits`, which runs until heph stops it.
impl Provider for It {
    fn config(&self, _: provider::ConfigRequest) -> anyhow::Result<provider::ConfigResponse> {
        // Without a name of its own, it is `<plugin>` to its users and not `<plugin>.<name>`.
        let name = String::new();
        Ok(provider::ConfigResponse { name })
    }

    fn list<'a>(
        &'a self,
        request: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> Listed<'a, ListResponse> {
        let here = request.package.as_str() == self.plugin;
        let names = if here { TARGETS } else { &[] };
        let listed = names.iter().map(|name| {
            let addr = parse_addr(&format!("//{}:{name}", self.plugin))?;
            Ok(ListResponse::addr_only(addr))
        });
        let listed: Vec<_> = listed.collect();
        async { Ok(Box::new(listed.into_iter()) as _) }.boxed()
    }

    fn list_packages<'a>(
        &'a self,
        request: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> Listed<'a, ListPackageResponse> {
        let asked = ["", &self.plugin].contains(&request.prefix.as_str());
        let pkg = asked.then(|| Ok(ListPackageResponse::new(PkgBuf::from(&*self.plugin))));
        async { Ok(Box::new(pkg.into_iter()) as _) }.boxed()
    }

    fn get<'a>(
        &'a self,
        request: GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        let plugin = &self.plugin;
        let needs = match &*request.addr.name {
            _ if request.addr.package.as_str() != plugin => None,
            "dep" => Some(String::new()),
            "waits" => Some(String::new()),
            "user" => Some(format!("//{plugin}:dep")),
            _ => None,
        };
        let found = needs.map(|needs| GetResponse {
            target_spec: TargetSpec {
                addr: request.addr,
                driver: format!("{plugin}.makes"),
                // A value of each type that could cross the two interfaces in two ways.
                config: [
                    ("needs", Value::String(needs)),
                    ("note", Value::String(self.note.clone())),
                    ("text", Value::String("é\n\"".to_owned())),
                    ("bool", Value::Bool(true)),
                    ("float", Value::Float(1.0)),
                    ("int", Value::Int(1)),
                    ("negative", Value::Int(-1)),
                    ("uint", Value::Uint(1)),
                    ("null", Value::Null()),
                    ("list", Value::List(vec![Value::Int(2), Value::Null()])),
                    (
                        "map",
                        Value::Map([("k".to_owned(), Value::Float(0.1))].into()),
                    ),
                ]
                .map(|(name, value)| (name.to_owned(), value))
                .into(),
                labels: vec!["b".to_owned(), "a".to_owned()],
                ..Default::default()
            },
            meta: None,
        });
        async move { found.ok_or(GetError::NotFound) }.boxed()
    }

    fn probe<'a>(
        &'a self,
        _: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        async { Ok(ProbeResponse { states: Vec::new() }) }.boxed()
    }
}

/// An output is the plugin's name and the target's, and then what its deps have. That of the driver
/// `tells` is a line for each input instead, sorted: the target that it is of, and the hash of its
/// content that the run is told, or `none`. Its key has every value of the config and the labels, as
/// they arrived.
///
/// The target `fails` makes nothing, and `exits` fails as one whose process exits with 3.
///
/// `needs` and `unhashed` are addresses with a space between them. The inputs of both have one id. With
/// `key_on` a target says what `cache.key_on` says in a BUILD file.
pub(crate) struct Makes(pub(crate) &'static str, pub(crate) Arc<It>);

const FIELDS: [&str; 13] = [
    "needs", "unhashed", "key_on", "note", "text", "bool", "float", "int", "negative", "uint",
    "null", "list", "map",
];

#[async_trait::async_trait]
impl ManagedDriver for Makes {
    fn config(&self, _: driver::ConfigRequest) -> anyhow::Result<driver::ConfigResponse> {
        let name = self.0.to_owned();
        Ok(driver::ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        let field = |name: &str| DriverField {
            name: name.to_owned(),
            ty: ParamType::String,
            doc: String::new(),
            required: false,
            deferred: false,
        };
        DriverSchema {
            fields: FIELDS.map(field).to_vec(),
            accepts_deferred: false,
        }
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = request.target_spec;
        let config: BTreeMap<_, _> = spec.config.iter().collect();
        let text = |name| match spec.config.get(name) {
            Some(Value::String(text)) => text.as_str(),
            _ => "",
        };
        let mut inputs = Vec::new();
        for (name, hashed, origin) in [
            ("needs", true, InputOrigin::Deps),
            ("unhashed", false, InputOrigin::RuntimeDeps),
        ] {
            for needs in text(name).split_whitespace() {
                inputs.push(Input {
                    r#ref: TargetAddr::parse(needs, &PkgBuf::from(""))?,
                    mode: InputMode::Standard,
                    origin_id: "dep".to_owned(),
                    annotations: Default::default(),
                    hashed,
                    runtime: true,
                    origin,
                    dep_name: String::new(),
                });
            }
        }
        let dependents_key = match text("key_on") {
            "" | "output" => DependentsKey::Hashout,
            "inputs" => DependentsKey::Hashin,
            other => anyhow::bail!("`key_on` is no {other:?}"),
        };
        let target_def = TargetDef {
            // On a host, the note is the guest's code.
            hash: format!("{config:?} {:?} {:?}", spec.labels, self.1.note).into_bytes(),
            raw_def: Arc::new(serde_json::json!({})),
            inputs,
            outputs: vec![Output {
                group: String::new(),
                paths: vec![path::Path {
                    content: path::Content::FilePath(made(&spec.addr)),
                    codegen_tree: Default::default(),
                    collect: false,
                }],
            }],
            cache: CacheConfig {
                enabled: true,
                remote_enabled: false,
                history: 1,
                max_age_local: None,
                dependents_key,
            },
            addr: spec.addr.clone(),
            ..Default::default()
        };
        Ok(ParseResponse { target_def })
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let target_def = request.target_def;
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let addr = &request.request.target.addr;
        let ran = self.1.ran.as_ref().context("no file for the runs")?;
        let ran = std::fs::File::options().append(true).create(true).open(ran);
        let mut ran = ran?;
        write!(ran, "{} ", addr.name)?;
        if &*addr.name == "waits" {
            ctoken.cancelled().await;
            write!(ran, "stopped ")?;
            return Err(CancelledError.into());
        }
        anyhow::ensure!(&*addr.name != "fails", "nothing to make it of");
        if &*addr.name == "exits" {
            let exit = Some(Exit::Code(3));
            let status = "exit status: 3".to_owned();
            return Err(ProcessFailed { status, exit }.into());
        }

        let text = if self.0 == "tells" {
            let told = request.inputs.iter().map(|input| {
                let hash = input.input.hashout()?;
                let hash = hash.as_deref().unwrap_or("none");
                Ok(format!("{} {hash}\n", input.input.source_addr))
            });
            let mut told: Vec<_> = told.collect::<anyhow::Result<_>>()?;
            told.sort();
            told.concat()
        } else {
            let mut text = format!("{addr};");
            for input in &request.inputs {
                for entry in input.input.artifact.content.walk()? {
                    if let WalkEntryKind::File { mut data, .. } = entry?.kind {
                        data.read_to_string(&mut text)?;
                    }
                }
            }
            text
        };
        let content = Content::Raw(ContentRaw {
            data: text.into_bytes(),
            path: made(addr),
            x: false,
        });
        Ok(ManagedRunResponse {
            artifacts: vec![OutputArtifact {
                group: String::new(),
                name: "made".to_owned(),
                r#type: Type::Output,
                // heph does this for a library's driver, and not for one that is linked in.
                hashout: content_hashout(&content)?,
                content,
            }],
            host_paths: Vec::new(),
        })
    }
}

/// The one file of a target's output.
fn made(addr: &hmodel::htaddr::Addr) -> String {
    format!("{}/{}", addr.package, addr.name)
}

impl Hook for It {
    fn name(&self) -> String {
        "it".to_owned()
    }
    fn on_event(&self, _: &hcore::events::BuildEvent) {}
    fn on_close(&self) {}
}

/// It leaves a command as it is.
#[async_trait::async_trait]
impl ExecRunner for It {
    /// heph has one space for the names of all plugins' runners.
    fn name(&self) -> &str {
        &self.plugin
    }

    async fn prepare(
        &self,
        _: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        Ok(rewrite)
    }
}

#[async_trait::async_trait]
impl CredentialPresenter for It {
    fn name(&self) -> &str {
        "shows"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: vec![EnvName::Exact(format!("{}_TOKEN", self.plugin))],
            ..Default::default()
        }
    }

    async fn present(&self, _: &PresentRequest) -> anyhow::Result<Rendered> {
        anyhow::bail!("nobody has a credential")
    }
}

#[async_trait::async_trait]
impl CredentialSource for It {
    fn name(&self) -> &str {
        "obtains"
    }

    async fn yields(&self, _: &serde_json::Value, _: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        Ok(Yield::Deferred)
    }

    async fn probe(
        &self,
        _: &dyn SourceContext,
        _: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        Ok(ProbeOutcome::Applies)
    }

    async fn acquire(
        &self,
        _: &dyn SourceContext,
        _: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        anyhow::bail!("nobody wants a credential")
    }
}

#[async_trait::async_trait]
impl CacheBackendFactory for It {
    fn name(&self) -> &str {
        "stores"
    }

    /// heph takes each scheme from one plugin only.
    fn declaration(&self) -> BackendDecl {
        BackendDecl {
            schemes: vec![self.plugin.replace('_', "")],
            accepts: Vec::new(),
            env_namespace: String::new(),
            kind_label: "toy".to_owned(),
            https_hosts: Vec::new(),
        }
    }

    async fn open(&self, _: Arc<dyn BackendContext>, _: OpenRequest) -> anyhow::Result<Opened> {
        anyhow::bail!("nobody has a cache there")
    }
}
