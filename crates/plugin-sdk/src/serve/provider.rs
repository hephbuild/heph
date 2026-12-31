//! Serves heph's calls to a provider.

use super::artifact;
use super::call::{self, Stop, addr_view};
use super::components::Components;
use super::drops::Held;
use super::runtime::Component;
use crate::callback_error::callback_error;
use anyhow::Context as _;
use buffa::MessageField;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable as _;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::eresult::EResult;
use hplugin::error::CancelledError;
use hplugin::provider::{
    ConfigRequest, GetError, GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest,
    ListRequest, ListResponse, ProbeRequest, Provider, ProviderExecutor, State,
};
use plugin_abi::convert::addr::{
    addr_from_pb, addr_to_pb, matcher_to_pb, package_from_pb, package_to_pb,
};
use plugin_abi::convert::spec::{
    listed_facts_to_pb, state_from_pb, state_to_pb, target_meta_to_pb, target_spec_to_pb,
};
use plugin_abi::convert::value::state_schema_to_pb;
use plugin_abi::limits::PAGE_MAX;
use plugin_abi::protocol::ops::{executor, package_pages, provider, target_pages};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Refs};
use std::iter::Peekable;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub(super) fn name(provider: &dyn Provider) -> anyhow::Result<String> {
    let config = provider.config(ConfigRequest::new());
    Ok(config.context("a provider's `config`, for its name")?.name)
}

pub(super) fn serve(provider: Arc<dyn Provider>, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, of) = to.named("provider", || name(&*provider))?;
    let decl = decl(&*provider, &of);
    let provider = Held::new(&of, "drop", provider);
    let entry = provider::Entry::new(name, Served { provider, of });
    to.add(decl, &provider::ABILITIES, entry.serve(to.features()))
}

/// What the provider declares in the reply to `create`. A part for which the author's code fails is
/// left out.
fn decl(provider: &dyn Provider, of: &Component) -> pb::ProviderDecl {
    let schema = of.says("state_schema", || provider.state_schema());
    let schema = schema.flatten().map(|schema| state_schema_to_pb(&schema));
    let schema = schema.and_then(|schema| of.sends("state_schema", schema));
    let args = of.says("address_args", || provider.address_args());
    pb::ProviderDecl {
        state_schema: schema.into(),
        address_args: args.unwrap_or_default(),
        ..Default::default()
    }
}

struct Served {
    provider: Held<Arc<dyn Provider>>,
    of: Component,
}

// Each method hands its work to the plugin's runtime before its first `await`. Until then it runs on
// heph's thread, inside heph's `start`, where the plugin must not call heph.
impl provider::Provider for Served {
    type Abilities = ();

    async fn get(
        &self,
        request: pb::GetRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<pb::GetReply> {
        let addr = request.addr.into_option().context("GetRequest.addr")?;
        let addr = addr_from_pb(addr).context("GetRequest.addr")?;
        let executor = executor::Handle::new(refs.take(request.executor)?);
        let provider = self.provider.clone();
        let key = addr.clone();
        let plugin = self.of.plugin.clone();
        let body = |stop: Stop| async move {
            // The block keeps these locals out of the future. Otherwise the future would have room for
            // each of them while it waits.
            let request = {
                let id = request.request_id.unwrap_or_default();
                let mut get = GetRequest::new(id, addr, Arc::new(Executor(executor, plugin)));
                get.states = states_from_pb(request.states)?;
                get
            };
            let outcome = match provider.get(request, &stop).await {
                Ok(found) => found_to_pb(found)?.into(),
                Err(GetError::NotFound) => pb::get_reply::NotFound::default().into(),
                Err(why) => {
                    return Err(match why {
                        GetError::Other(why) => why,
                        why => anyhow::anyhow!("{why:?}"),
                    });
                }
            };
            Ok(pb::GetReply {
                outcome: Some(outcome),
                ..Default::default()
            })
        };
        call::spawn(&self.of, "get", key, cx, body).await
    }

    async fn probe(
        &self,
        request: pb::ProviderProbeRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::ProviderProbeReply> {
        let package = request.package.context("ProviderProbeRequest.package")?;
        let package = package_from_pb(package, "ProviderProbeRequest.package")?;
        let provider = self.provider.clone();
        let key = package.clone();
        let body = |stop: Stop| async move {
            let request = ProbeRequest::new(request.request_id.unwrap_or_default(), package);
            let found = provider.probe(request, &stop).await?;
            let states = found.states.iter().map(state_to_pb);
            Ok(pb::ProviderProbeReply {
                states: states.collect::<anyhow::Result<_>>()?,
                ..Default::default()
            })
        };
        call::spawn(&self.of, "probe", key, cx, body).await
    }

    async fn list(
        &self,
        request: pb::ListRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<(pb::ListReply, Refs)> {
        let package = request.package.context("ListRequest.package")?;
        let package = package_from_pb(package, "ListRequest.package")?;
        let executor = executor::Handle::new(refs.take(request.executor)?);
        let (provider, of) = (self.provider.clone(), self.of.clone());
        let key = package.to_string();
        let plugin = self.of.plugin.clone();
        let line = cx.line().clone();
        let body = |stop: Stop| async move {
            // In a block for the same reason as in `get`.
            let request = {
                let id = request.request_id.unwrap_or_default();
                // The author's iterator may keep the executor for as long as it needs it.
                let mut list = ListRequest::new(id, package, Arc::new(Executor(executor, plugin)));
                list.states = states_from_pb(request.states)?;
                list
            };
            let targets = provider.list(request, &stop).await?;
            page(items(&of, "list", targets, listed_to_pb), &stop)
        };
        let (targets, rest) = call::spawn(&self.of, "list", key.clone(), cx, body).await?;
        let mut refs = Refs::default();
        let pages = rest.map(|rest| {
            let pages = Arc::new(Pages::new(&self.of, key, rest));
            refs.push(line.serve(move |arrived| target_pages::route(&pages, arrived)))
        });
        let reply = pb::ListReply {
            targets,
            pages,
            ..Default::default()
        };
        Ok((reply, refs))
    }

    async fn list_packages(
        &self,
        request: pb::ListPackagesRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::ListPackagesReply, Refs)> {
        let prefix = request.prefix.unwrap_or_default();
        let prefix = package_from_pb(prefix, "ListPackagesRequest.prefix")?;
        let (provider, of) = (self.provider.clone(), self.of.clone());
        let key = prefix.to_string();
        let line = cx.line().clone();
        let body = |stop: Stop| async move {
            let request = ListPackagesRequest::new(prefix);
            let packages = provider.list_packages(request, &stop).await?;
            let packages = items(&of, "list_packages", packages, listed_package_to_pb);
            page(packages, &stop)
        };
        let listed = call::spawn(&self.of, "list_packages", key.clone(), cx, body);
        let (packages, rest) = listed.await?;
        let mut refs = Refs::default();
        let pages = rest.map(|rest| {
            let pages = Arc::new(Pages::new(&self.of, key, rest));
            refs.push(line.serve(move |arrived| package_pages::route(&pages, arrived)))
        });
        let reply = pb::ListPackagesReply {
            packages,
            pages,
            ..Default::default()
        };
        Ok((reply, refs))
    }
}

/// The items of a list that are not sent yet, in the form in which they are sent.
type Items<P> = Held<Peekable<Box<dyn Iterator<Item = anyhow::Result<P>> + Send>>>;

/// Converts the listed items. An item that cannot be sent becomes an error at its place in the list,
/// like an error of the author's iterator.
fn items<T: 'static, P: Send + 'static>(
    of: &Component,
    op: &'static str,
    listed: Box<dyn Iterator<Item = anyhow::Result<T>> + Send>,
    to_pb: fn(T) -> anyhow::Result<P>,
) -> Items<P> {
    let items: Box<dyn Iterator<Item = _> + Send> = Box::new(listed.map(move |i| to_pb(i?)));
    Held::new(of, op, items.peekable())
}

/// The next page, and the rest of the list if there is any. An error ends the list. The items before
/// the error are sent first, and the error takes the place of the page after them.
///
/// `stop` belongs to the call that wants the page, and is checked between items. The author's iterator
/// does not get it, and cannot be aborted because it never awaits.
fn page<P: Send + 'static>(
    mut items: Items<P>,
    stop: &Stop,
) -> anyhow::Result<(Vec<P>, Option<Items<P>>)> {
    // The author's iterator may wait for a file or a process.
    tokio::task::block_in_place(|| {
        let mut page = Vec::new();
        loop {
            if stop.is_cancelled() {
                return Err(CancelledError.into());
            }
            match items.peek() {
                None => {
                    items.drop_here();
                    return Ok((page, None));
                }
                Some(Err(_)) if !page.is_empty() => return Ok((page, Some(items))),
                Some(_) if page.len() == PAGE_MAX => return Ok((page, Some(items))),
                Some(_) => {}
            }
            if let Some(item) = items.next() {
                page.push(item?);
            }
        }
    })
}

/// The rest of a list, page by page.
struct Pages<P: Send + 'static> {
    of: Component,
    /// The package that is listed.
    key: String,
    /// `None` while the next page is made, after the last page, and after a failure.
    rest: Mutex<Option<Items<P>>>,
}

impl<P: Send + 'static> Pages<P> {
    fn new(of: &Component, key: String, rest: Items<P>) -> Self {
        Self {
            of: of.clone(),
            key,
            rest: Mutex::new(Some(rest)),
        }
    }

    fn rest(&self) -> MutexGuard<'_, Option<Items<P>>> {
        self.rest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next page, and whether it is the last.
    async fn next(&self, op: &'static str, cx: Cx) -> anyhow::Result<(Vec<P>, bool)> {
        let rest = self.rest().take();
        let rest = rest.context("the list has ended, or its next page is asked for already")?;
        let body = |stop: Stop| async move { page(rest, &stop) };
        let (page, rest) = call::spawn(&self.of, op, &self.key, cx, body).await?;
        let last = rest.is_none();
        *self.rest() = rest;
        Ok((page, last))
    }
}

impl target_pages::TargetPages for Pages<pb::ListedTarget> {
    async fn next(
        &self,
        _: pb::TargetPagesNextRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::TargetPagesNextReply> {
        let (targets, last) = Pages::next(self, "list", cx).await?;
        Ok(pb::TargetPagesNextReply {
            targets,
            last: Some(last),
            ..Default::default()
        })
    }
}

/// The items are the names of packages.
impl package_pages::PackagePages for Pages<String> {
    async fn next(
        &self,
        _: pb::PackagePagesNextRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::PackagePagesNextReply> {
        let (packages, last) = Pages::next(self, "list_packages", cx).await?;
        Ok(pb::PackagePagesNextReply {
            packages,
            last: Some(last),
            ..Default::default()
        })
    }
}

fn listed_package_to_pb(listed: ListPackageResponse) -> anyhow::Result<String> {
    package_to_pb(&listed.pkg, "packages")
}

fn listed_to_pb(listed: ListResponse) -> anyhow::Result<pb::ListedTarget> {
    Ok(pb::ListedTarget {
        addr: addr_to_pb(&listed.addr)?.into(),
        facts: listed_facts_to_pb(&listed.facts).into(),
        ..Default::default()
    })
}

fn found_to_pb(found: GetResponse) -> anyhow::Result<pb::FoundTarget> {
    let meta = found.meta.as_deref().map(target_meta_to_pb);
    Ok(pb::FoundTarget {
        spec: target_spec_to_pb(&found.target_spec)?.into(),
        meta: MessageField::from(meta),
        ..Default::default()
    })
}

fn states_from_pb(states: Vec<pb::State>) -> anyhow::Result<Vec<State>> {
    states.into_iter().map(state_from_pb).collect()
}

/// heph's executor for one call, and the name of the plugin that uses it.
struct Executor(executor::Handle, Arc<str>);

impl Executor {
    /// Every error from heph goes through this before the plugin's code gets it.
    fn failed(&self, callback: &str, why: anyhow::Error) -> anyhow::Error {
        callback_error(callback, Some(&self.1), why)
    }
}

impl ProviderExecutor for Executor {
    fn note_dep<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let noted = self.0.note_dep(pb::NoteDepRequestView {
                addr: addr_view(addr).into(),
                ..Default::default()
            });
            noted.map_err(|why| self.failed("note_dep", why))?;
            Ok(())
        })
    }

    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async move {
            let result = self.0.result(pb::ResultRequestView {
                addr: addr_view(addr).into(),
                ..Default::default()
            });
            let result = result.await.map_err(|why| self.failed("result", why));
            let (reply, refs) = result?;
            Ok(Arc::new(artifact::result(reply.view(), refs, &self.1)?))
        })
    }

    fn query<'a>(
        &'a self,
        matcher: &'a Matcher,
        extra_skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async move {
            // A matcher that cannot be sent fails in the same way as one that heph refuses.
            let matcher = matcher_to_pb(matcher).map_err(|why| self.failed("query", why))?;
            let found = self.0.query(pb::QueryRequest {
                matcher: matcher.into(),
                extra_skip: extra_skip.to_vec(),
                ..Default::default()
            });
            let found = found.await.map_err(|why| self.failed("query", why))?;
            found.addrs.into_iter().map(addr_from_pb).collect()
        })
    }

    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(async move {
            let package = package(prefix);
            if package.is_none() {
                return Ok(Vec::new());
            }
            let found = self.0.states_under(pb::StatesUnderRequest {
                package,
                ..Default::default()
            });
            let found = found
                .await
                .map_err(|why| self.failed("states_under", why))?;
            states_from_pb(found.states)
        })
    }

    fn states_at<'a>(&'a self, pkg: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(async move {
            let package = package(pkg);
            if package.is_none() {
                return Ok(Vec::new());
            }
            let found = self.0.states_at(pb::StatesAtRequest {
                package,
                ..Default::default()
            });
            let found = found.await.map_err(|why| self.failed("states_at", why))?;
            states_from_pb(found.states)
        })
    }
}

/// `None` for a text that cannot be the path of a package, such as `/a` or `a/../b`. This is not an
/// error: the text may come from a user, and the right answer is that nothing is declared there.
fn package(path: &PkgBuf) -> Option<String> {
    if path.as_str().contains('\0') {
        return None;
    }
    let path = package_from_pb(path.to_string(), "package").ok()?;
    Some(path.to_string())
}
