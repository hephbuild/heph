use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hmodel::htaddr::parse_addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::sandbox::Sandbox;
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ListedFacts, ProbeRequest, ProbeResponse,
    Provider as EProvider, TargetSpec,
};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

#[derive(Default)]
pub struct Target {
    pub addr: String,
    pub driver: String,
    pub run: Option<String>,
    /// Output groups keyed by name. Empty = no outputs. Use the empty string
    /// as a key to mirror the buildfile-side default group.
    pub out: HashMap<String, Vec<String>>,
    pub codegen: Option<String>,
    pub deps: HashMap<String, Vec<String>>,
    pub labels: Vec<String>,
    /// Optional `cache` config passed through verbatim to the driver (bool
    /// shorthand or `{enabled, remote, history}` dict). `None` lets the driver
    /// default it (exec: local+remote on).
    pub cache: Option<Value>,
    /// Sandbox this target contributes to whoever depends on it — the deps/tools
    /// the engine folds into a dependent's def when transitives are applied.
    pub transitive: Sandbox,
    /// Extra config entries merged verbatim after the derived ones — for
    /// drivers whose schema the fields above don't model (e.g. `group`, whose
    /// `deps` is a flat list where this provider's `deps` field derives a
    /// per-group map).
    pub raw_config: HashMap<String, Value>,
}

pub struct Provider {
    targets: Vec<TargetSpec>,
    packages: OnceLock<Vec<PkgBuf>>,
}

impl Provider {
    pub fn new(targets: Vec<Target>) -> anyhow::Result<Self> {
        let specs = targets
            .into_iter()
            .map(|t| -> anyhow::Result<TargetSpec> {
                let mut config = HashMap::new();
                if let Some(run) = t.run {
                    config.insert("run".to_string(), Value::String(run));
                }
                if !t.out.is_empty() {
                    let map = t
                        .out
                        .into_iter()
                        .map(|(k, vs)| {
                            let list = vs.into_iter().map(Value::String).collect();
                            (k, Value::List(list))
                        })
                        .collect();
                    config.insert("out".to_string(), Value::Map(map));
                }
                if let Some(codegen) = t.codegen {
                    config.insert("codegen".to_string(), Value::String(codegen));
                }
                if let Some(cache) = t.cache {
                    config.insert("cache".to_string(), cache);
                }
                if !t.deps.is_empty() {
                    let map = t
                        .deps
                        .into_iter()
                        .map(|(k, vs)| {
                            let list = vs.into_iter().map(Value::String).collect();
                            (k, Value::List(list))
                        })
                        .collect();
                    config.insert("deps".to_string(), Value::Map(map));
                }
                config.extend(t.raw_config);
                Ok(TargetSpec {
                    addr: parse_addr(&t.addr)?,
                    driver: t.driver,
                    config,
                    labels: t.labels,
                    transitive: t.transitive,
                    ..Default::default()
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok(Self {
            targets: specs,
            packages: OnceLock::new(),
        })
    }
}

impl EProvider for Provider {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "pluginstatictarget".to_string(),
        })
    }

    /// Every arg its targets' addresses carry: each is an address this
    /// provider lists as its own.
    fn address_args(&self) -> Vec<String> {
        let mut args: Vec<String> = self
            .targets
            .iter()
            .flat_map(|t| t.addr.args.keys().cloned())
            .collect();
        args.sort_unstable();
        args.dedup();
        args
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            let items: Vec<anyhow::Result<ListResponse>> = self
                .targets
                .iter()
                .filter(|t| t.addr.package == req.package)
                // The spec is right here, so its labels and driver are known.
                // `has_codegen` is the driver's `parse` to decide: unknown.
                // `get` never answers meta, so no target is a family or
                // attached to a file: a selection need not resolve one to
                // learn it.
                .map(|t| {
                    Ok(ListResponse::with_facts(
                        t.addr.clone(),
                        ListedFacts::default()
                            .with_labels(t.labels.iter().cloned())
                            .with_driver(t.driver.as_str())
                            .with_attach_hint(std::iter::empty::<String>())
                            .with_family(false),
                    ))
                })
                .collect();
            Ok(Box::new(items.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        let pkgs = self.packages.get_or_init(|| {
            let mut seen = HashSet::new();
            self.targets
                .iter()
                .filter(|t| seen.insert(t.addr.package.clone()))
                .map(|t| t.addr.package.clone())
                .collect()
        });

        Box::pin(async move {
            let items: Vec<anyhow::Result<ListPackageResponse>> = pkgs
                .iter()
                .cloned()
                .map(|pkg| Ok(ListPackageResponse { pkg }))
                .collect();
            Ok(Box::new(items.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            for t in &self.targets {
                if t.addr == req.addr {
                    return Ok(GetResponse {
                        meta: None,
                        address_args: None,
                        target_spec: t.clone(),
                    });
                }
            }
            Err(GetError::NotFound)
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move { Ok(ProbeResponse { states: vec![] }) })
    }
}
