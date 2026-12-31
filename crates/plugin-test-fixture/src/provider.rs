//! The provider, the functions and the hook.

use crate::errors;
use crate::plain::{Plain, field, object, record};
use crate::script::{Core, NoPort, Port};
use anyhow::Context as _;
use futures::future::BoxFuture;
use hcore::hartifactcontent::{Content, WalkEntryKind};
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hmodel::htaddr::{Addr, parse_addr};
use hplugin::eresult::{ArtifactMeta, EResult, MetaKind};
use hplugin::function::{
    DeclaredState, DeclaredTarget, FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef,
};
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, MetaDecl, ProbeRequest, ProbeResponse,
    Provider, ProviderExecutor, StateSchema, TargetMeta,
};
use serde_json::{Value as Json, json};
use std::io::Read as _;
use std::sync::Arc;

/// The steps for `key`. The steps of a call are a list, or a map from what the
/// call is about to a list. In a map, `*` stands for every other key.
pub fn keyed<'a>(steps: &'a Json, key: &str) -> &'a Json {
    match steps {
        Json::Object(o) => o.get(key).or_else(|| o.get("*")).unwrap_or(&Json::Null),
        other => other,
    }
}

/// An artifact's whole content: its size, its entries, and whether its bytes
/// can be streamed.
pub fn content_to_plain(c: &dyn Content) -> anyhow::Result<Json> {
    let mut entries = Vec::new();
    for e in c.walk().context("walking an artifact")? {
        let e = e.context("walking an artifact")?;
        entries.push(match e.kind {
            WalkEntryKind::File { mut data, x, size } => {
                let mut bytes = Vec::new();
                data.read_to_end(&mut bytes)
                    .context("reading an artifact")?;
                json!({"path": e.path.to_plain(), "x": x, "size": size, "data": bytes.to_plain()})
            }
            WalkEntryKind::Symlink { target } => {
                json!({"path": e.path.to_plain(), "to": target.to_plain()})
            }
        });
    }
    let mut raw = 0;
    let mut reader = c.reader().context("opening an artifact")?;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).context("streaming an artifact")? {
            0 => break,
            n => raw += n,
        }
    }
    Ok(json!({"entries": entries, "streamed": raw > 0, "byte_size": c.byte_size()}))
}

/// A build result, without its hashes, which are recorded separately.
pub fn eresult_to_plain(r: &EResult) -> anyhow::Result<Json> {
    let EResult {
        artifacts,
        support_artifacts,
        artifacts_meta,
    } = r;
    let contents = |l: &[Arc<dyn Content>]| -> anyhow::Result<Vec<Json>> {
        l.iter().map(|c| content_to_plain(&**c)).collect()
    };
    Ok(json!({
        "artifacts": contents(artifacts)?,
        "support": contents(support_artifacts)?,
        "meta": artifacts_meta.iter().map(|ArtifactMeta { hashout, group, kind, .. }| json!({
            "has_hashout": !hashout.is_empty(),
            "group": group,
            "kind": match kind {
                MetaKind::Output => "output",
                MetaKind::Support => "support",
                MetaKind::Opaque => "opaque",
            },
        })).collect::<Vec<_>>(),
    }))
}

/// The callbacks a provider call has.
struct Calls(Arc<dyn ProviderExecutor>);

#[async_trait::async_trait]
impl Port for Calls {
    async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>> {
        Some(match name {
            "note_dep" => self.note_dep(body).await,
            "result" => self.result(body).await,
            "query" => self.query(body).await,
            "states_under" => self.states(body, false).await,
            "states_at" => self.states(body, true).await,
            _ => return None,
        })
    }
}

impl Calls {
    async fn note_dep(&self, body: &Json) -> anyhow::Result<Json> {
        self.0.note_dep(&Addr::from_plain(body)?).await?;
        Ok(Json::Null)
    }

    async fn result(&self, body: &Json) -> anyhow::Result<Json> {
        eresult_to_plain(&*self.0.result(&Addr::from_plain(body)?).await?)
    }

    async fn query(&self, body: &Json) -> anyhow::Result<Json> {
        let o = object(body, "query", &["matcher", "extra_skip"])?;
        let skip: Vec<String> = field(o, "extra_skip")?;
        let found = self.0.query(&field(o, "matcher")?, &skip).await?;
        Ok(found.to_plain())
    }

    async fn states(&self, body: &Json, at: bool) -> anyhow::Result<Json> {
        let pkg = Plain::from_plain(body)?;
        let states = if at {
            self.0.states_at(&pkg).await?
        } else {
            self.0.states_under(&pkg).await?
        };
        Ok(states.to_plain())
    }
}

/// What a list yields for each item of the reply:
///
/// - `{"error": …}`: that error.
/// - `{"many": {"prefix": "//p:t", "count": n}}`: `n` items.
/// - `{"pause": milliseconds}`: nothing, after that time.
/// - Anything else: `f` of the item.
fn items<T: Send + 'static>(
    core: Arc<Core>,
    reply: &Json,
    f: fn(&Json) -> anyhow::Result<T>,
) -> Box<dyn Iterator<Item = anyhow::Result<T>> + Send> {
    let list = reply.as_array().cloned().unwrap_or_default();
    Box::new(
        list.into_iter()
            .flat_map(move |j| -> Box<dyn Iterator<Item = _> + Send> {
                // The list holds the core. When heph never releases a list, the
                // journal has no last line that says so.
                let _held = &core;
                if let Some(e) = j.get("error") {
                    return Box::new(std::iter::once(Err(errors::from_plain(e))));
                }
                if let Some(ms) = j.get("pause").and_then(Json::as_u64) {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                    return Box::new(std::iter::empty());
                }
                let Some(many) = j.get("many") else {
                    return Box::new(std::iter::once(f(&j)));
                };
                let prefix = many["prefix"].as_str().unwrap_or_default().to_owned();
                let count = many["count"].as_u64().unwrap_or_default();
                Box::new((0..count).map(move |i| f(&json!(format!("{prefix}{i}")))))
            }),
    )
}

fn listed(j: &Json) -> anyhow::Result<ListResponse> {
    if let Some(addr) = j.as_str() {
        return Ok(ListResponse::addr_only(parse_addr(addr)?));
    }
    let o = object(j, "a listed target", &["addr", "facts"])?;
    Ok(ListResponse::with_facts(
        field(o, "addr")?,
        field(o, "facts")?,
    ))
}

/// A target's metadata, built and checked from its declaration as a real
/// provider does.
fn meta(j: &Json) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    if j.is_null() {
        return Ok(None);
    }
    let checked = hattach::TargetMeta::check(&MetaDecl::from_plain(j)?)?;
    Ok(checked.meta.map(Arc::new))
}

pub struct Provides(pub Arc<Core>, pub String);

impl Provides {
    async fn got(
        &self,
        req: GetRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Option<GetResponse>> {
        let GetRequest {
            request_id,
            addr,
            states,
            executor,
        } = req;
        let at = "provider.get";
        let key = addr.format();
        self.0.note(
            at,
            "req",
            json!({"has_request_id": !request_id.is_empty(), "addr": key, "states": states.to_plain()}),
        );
        let steps = keyed(self.0.at(&["provider", "get"]), &key);
        let reply = self
            .0
            .play(at, steps, &mut Calls(executor), Some(ctoken))
            .await?;
        if reply.is_null() {
            return Ok(None);
        }
        let o = object(&reply, "get's reply", &["spec", "meta"])?;
        let meta = meta(o.get("meta").unwrap_or(&Json::Null))?;
        Ok(Some(GetResponse::with_meta(field(o, "spec")?, meta)))
    }
}

type Listing<T> = anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>;

impl Provider for Provides {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: self.1.clone(),
        })
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listing<ListResponse>> {
        Box::pin(async move {
            let ListRequest {
                request_id,
                package,
                states,
                executor,
            } = req;
            let at = "provider.list";
            self.0.note(
                at,
                "req",
                json!({
                    "has_request_id": !request_id.is_empty(),
                    "package": package.to_plain(),
                    "states": states.to_plain(),
                }),
            );
            let steps = keyed(self.0.at(&["provider", "list"]), package.as_str());
            let reply = self
                .0
                .play(at, steps, &mut Calls(executor), Some(ctoken))
                .await?;
            Ok(items(Arc::clone(&self.0), &reply, listed))
        })
    }

    fn list_packages<'a>(
        &'a self,
        req: ListPackagesRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listing<ListPackageResponse>> {
        Box::pin(async move {
            let ListPackagesRequest { prefix } = req;
            let at = "provider.list_packages";
            self.0.note(at, "req", json!({"prefix": prefix.to_plain()}));
            let steps = keyed(self.0.at(&["provider", "list_packages"]), prefix.as_str());
            let reply = self.0.play(at, steps, &mut NoPort, Some(ctoken)).await?;
            Ok(items(Arc::clone(&self.0), &reply, |j| {
                Ok(ListPackageResponse {
                    pkg: Plain::from_plain(j)?,
                })
            }))
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            match self.got(req, ctoken).await {
                Ok(Some(r)) => Ok(r),
                Ok(None) => Err(GetError::NotFound),
                Err(e) => Err(GetError::Other(e)),
            }
        })
    }

    fn probe<'a>(
        &'a self,
        req: ProbeRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move {
            let ProbeRequest {
                request_id,
                package,
            } = req;
            let at = "provider.probe";
            self.0.note(
                at,
                "req",
                json!({"has_request_id": !request_id.is_empty(), "package": package.to_plain()}),
            );
            let steps = keyed(self.0.at(&["provider", "probe"]), package.as_str());
            let reply = self.0.play(at, steps, &mut NoPort, Some(ctoken)).await?;
            Ok(ProbeResponse {
                states: Plain::from_plain(&reply)?,
            })
        })
    }

    fn state_schema(&self) -> Option<StateSchema> {
        Plain::from_plain(self.0.at(&["provider", "state_schema"])).unwrap_or_default()
    }

    fn address_args(&self) -> Vec<String> {
        Plain::from_plain(self.0.at(&["provider", "address_args"])).unwrap_or_default()
    }
}

record!(DeclaredTarget {
    name,
    driver,
    labels,
    transitive,
    approval,
    config,
    doc,
    params,
    attach,
    endpoints
});
record!(DeclaredState { provider, args });

/// A function's outcome as recorded; a script writes its `reply` the same way.
pub fn outcome_to_plain(o: &FnOutcome) -> Json {
    json!({
        "value": o.value().to_plain(),
        "targets": DeclaredTarget::list_to_plain(o.targets()),
        "states": DeclaredState::list_to_plain(o.states()),
    })
}

/// The reverse of [`outcome_to_plain`]. A field that is left out is null or empty.
pub fn outcome_from_plain(j: &Json) -> anyhow::Result<FnOutcome> {
    let o = object(j, "a function's reply", &["value", "targets", "states"])?;
    Ok(FnOutcome::from_parts(
        field::<Value>(o, "value")?,
        field(o, "targets")?,
        field(o, "states")?,
    ))
}

struct Function(Arc<Core>, String);

#[async_trait::async_trait]
impl PluginFn for Function {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let FnCallContext { pkg, root } = ctx;
        let FnArgs { positional, named } = args;
        let at = format!("function.call {}", self.1);
        self.0.note(
            &at,
            "req",
            json!({
                "pkg": pkg,
                "root": root.to_path_buf().to_plain(),
                "positional": positional.to_plain(),
                "named": named.to_plain(),
            }),
        );
        let steps = self.0.at(&["functions", &self.1, "call"]);
        let mut port = Absorbs(&self.0, Value::Null().into());
        let reply = self.0.play(&at, steps, &mut port, None).await?;
        let mut all = port.1;
        let value = all.absorb(outcome_from_plain(&reply)?);
        let (_, targets, states) = all.into_parts();
        Ok(FnOutcome::from_parts(value, targets, states))
    }
}

/// The callback that a function has beside those that every call has. `absorb` is
/// a `call_function` whose declarations become the function's own. They come
/// before the declarations of its reply.
struct Absorbs<'a>(&'a Core, FnOutcome);

#[async_trait::async_trait]
impl Port for Absorbs<'_> {
    async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>> {
        if name != "absorb" {
            return None;
        }
        let inner = self.0.call_function(body).await;
        Some(inner.map(|inner| {
            let said = outcome_to_plain(&inner);
            self.1.absorb(inner);
            said
        }))
    }
}

pub fn function(core: &Arc<Core>, name: String) -> anyhow::Result<PluginFnDef> {
    let decl = core.at(&["functions", &name]);
    Ok(PluginFnDef {
        signature: Plain::from_plain(&decl["signature"]).context("the function's signature")?,
        doc: String::from_plain(&decl["doc"])?,
        func: Arc::new(Function(Arc::clone(core), name.clone())),
        name,
    })
}

pub struct Hooks(pub Arc<Core>, pub String);

impl Hooks {
    /// Plays the steps that the script has for `path`. No call of a hook can
    /// answer or fail, so an error that the script asks for goes to the journal.
    fn play(&self, at: &str, path: &[&str]) {
        let steps = path
            .iter()
            .fold(self.0.at(&["hooks", &self.1]), |j, k| &j[*k]);
        if let Err(e) = self.0.play_now(at, steps) {
            self.0.note(at, "err", crate::errors::to_plain(&e));
        }
    }
}

impl hplugin::hook::Hook for Hooks {
    fn name(&self) -> String {
        self.1.clone()
    }

    fn on_event(&self, ev: &hcore::events::BuildEvent) {
        let at = format!("hook.events {}", self.1);
        let ev = serde_json::to_value(ev).unwrap_or_else(|e| json!(e.to_string()));
        let kind = ev["kind"]["type"].as_str().unwrap_or_default().to_owned();
        self.0.note(&at, "req", ev);
        self.play(&at, &["on_event", &kind]);
    }

    fn on_close(&self) {
        let at = format!("hook.close {}", self.1);
        self.0.note(&at, "req", Json::Null);
        self.play(&at, &["on_close"]);
    }

    fn drain(&self) -> BoxFuture<'_, ()> {
        let at = format!("hook.close {}", self.1);
        Box::pin(async move { self.0.note(&at, "drained", Json::Null) })
    }
}
