//! A plugin's provider, as heph's own [`Provider`], and heph's half of the [`ProviderExecutor`] that
//! it is given.

use crate::artifact::result_reply;
use crate::call::{Asked, Caller, Stops, addr_from_view, at_once, work};
use crate::load::Created;
use anyhow::{Context as _, ensure};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::Stage;
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    ProviderExecutor, State, StateSchema,
};
use plugin_abi::convert::addr::{
    addr_from_pb, addr_to_pb, check_addr, check_package, matcher_from_pb, package_from_pb,
};
use plugin_abi::convert::spec::{
    listed_facts_from_pb, state_from_pb, state_to_pb, target_meta_from_pb, target_spec_from_pb,
};
use plugin_abi::convert::value::state_schema_from_pb;
use plugin_abi::limits::PAGE_MAX;
use plugin_abi::op::Encoded;
use plugin_abi::protocol::ops::{executor, package_pages, provider, target_pages};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Pending, Refs};
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use tokio::runtime::Handle;

/// See the module's docs.
pub struct RemoteProvider {
    // Before `caller`, whose drop can close the connection.
    handle: provider::Handle,
    caller: Caller,
    name: String,
    state_schema: Option<StateSchema>,
    address_args: Vec<String>,
}

impl std::fmt::Debug for RemoteProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteProvider")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl RemoteProvider {
    pub(crate) fn new(created: Created, decl: pb::ProviderDecl) -> anyhow::Result<Self> {
        let Created {
            name,
            remote,
            caller,
        } = created;
        let handle = provider::Handle::new(remote);
        let state_schema = state_schema_of(&name, decl.state_schema.into_option())?;
        Ok(Self {
            handle,
            caller,
            name,
            state_schema,
            address_args: decl.address_args,
        })
    }

    /// Puts an object into `refs` through which the plugin can ask `inner`, for one call.
    fn executor(&self, inner: Arc<dyn ProviderExecutor>, refs: &mut Refs) -> (u32, Asked) {
        let (runtime, stops) = (self.caller.runtime.clone(), Stops::default());
        let asked = stops.begin();
        let served = Arc::new(Executor {
            inner,
            runtime,
            stops,
        });
        let line = self.caller.open.line();
        let position = refs.push(line.serve(move |arrived| executor::route(&served, arrived)));
        (position, asked)
    }

    fn start_get(
        &self,
        request: GetRequest,
    ) -> anyhow::Result<(Pending<provider::op::Get>, Asked)> {
        let states = request.states.iter().map(state_to_pb);
        let states = states.collect::<anyhow::Result<_>>()?;
        let mut refs = Refs::default();
        let (executor, asked) = self.executor(request.executor, &mut refs);
        let request = pb::GetRequest {
            executor: Some(executor),
            request_id: Some(request.request_id),
            addr: addr_to_pb(&request.addr)?.into(),
            states,
            ..Default::default()
        };
        Ok((self.handle.get(request, refs), asked))
    }

    fn start_list(
        &self,
        request: ListRequest,
    ) -> anyhow::Result<(Pending<provider::op::List>, Asked)> {
        let states = request.states.iter().map(state_to_pb);
        let states = states.collect::<anyhow::Result<_>>()?;
        let mut refs = Refs::default();
        let (executor, asked) = self.executor(request.executor, &mut refs);
        let request = pb::ListRequest {
            executor: Some(executor),
            request_id: Some(request.request_id),
            package: Some(request.package.into_string()),
            states,
            ..Default::default()
        };
        Ok((self.handle.list(request, refs), asked))
    }
}

/// The state schema that the provider `name` declares, if it declares one.
pub(crate) fn state_schema_of(
    name: &str,
    declared: Option<pb::Schema>,
) -> anyhow::Result<Option<StateSchema>> {
    let schema = declared.map(state_schema_from_pb).transpose();
    schema.with_context(|| format!("the state schema of `{name}`"))
}

fn found(reply: pb::GetReply, addr: &Addr) -> Result<GetResponse, GetError> {
    let outcome = reply.outcome.context("GetReply.outcome");
    let found = match outcome.map_err(GetError::Other)? {
        pb::get_reply::Outcome::Found(found) => *found,
        pb::get_reply::Outcome::NotFound(_) => return Err(GetError::NotFound),
    };
    let read = || {
        let spec = found.spec.into_option().context("FoundTarget.spec")?;
        anyhow::Ok(GetResponse {
            target_spec: target_spec_from_pb(spec)?,
            meta: target_meta_from_pb(found.meta.into_option(), addr)?,
        })
    };
    read().map_err(GetError::Other)
}

impl Provider for RemoteProvider {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = self.name.clone();
        Ok(ConfigResponse { name })
    }

    /// The call is sent to the plugin before this returns, and not at the first poll.
    fn get<'a>(
        &'a self,
        request: GetRequest,
        token: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        let addr = request.addr.clone();
        let pending = self.start_get(request);
        Box::pin(async move {
            let (pending, asked) = pending.map_err(GetError::Other)?;
            let (asked, about) = (Some(&asked), Some(&addr));
            let answered = self
                .caller
                .answered_asking(pending, token, asked, Stage::Spec, about);
            found(answered.await.map_err(GetError::Other)?, &addr)
        })
    }

    fn probe<'a>(
        &'a self,
        request: ProbeRequest,
        token: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        let pending = self.handle.probe(pb::ProviderProbeRequest {
            request_id: Some(request.request_id),
            package: Some(request.package.as_str().to_owned()),
            ..Default::default()
        });
        Box::pin(async move {
            let answered = self.caller.answered(pending, token, Stage::Spec, None);
            let states = answered.await?.states.into_iter();
            let states = states.map(|state| {
                let state = state_from_pb(state)?;
                check_package(&state.package, "State.package")?;
                Ok(state)
            });
            let states = states.collect::<anyhow::Result<_>>()?;
            Ok(ProbeResponse { states })
        })
    }

    fn list<'a>(
        &'a self,
        request: ListRequest,
        token: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        let pending = self.start_list(request);
        Box::pin(async move {
            let (pending, asked) = pending?;
            let answered =
                self.caller
                    .answered_asking(pending, token, Some(&asked), Stage::Spec, None);
            let (reply, mut refs) = answered.await?;
            let mut drivers = Drivers::default();
            let mut listed = Listed::new(drivers.targets(reply.targets)?);
            if reply.pages.is_some() {
                let pages = target_pages::Handle::new(refs.take(reply.pages)?);
                let next = || {
                    let (pending, asked) = (pages.next(Default::default()), Some(&asked));
                    self.caller
                        .answered_asking(pending, token, asked, Stage::Spec, None)
                };
                let page = |reply: pb::TargetPagesNextReply| {
                    let last = reply.last.context("TargetPagesNextReply.last")?;
                    Ok((drivers.targets(reply.targets)?, last))
                };
                listed.rest(next, page).await;
            }
            Ok(Box::new(listed.items()) as Box<_>)
        })
    }

    fn list_packages<'a>(
        &'a self,
        request: ListPackagesRequest,
        token: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        let pending = self.handle.list_packages(pb::ListPackagesRequest {
            prefix: Some(request.prefix.into_string()),
            ..Default::default()
        });
        Box::pin(async move {
            let answered = self.caller.answered(pending, token, Stage::Spec, None);
            let (reply, mut refs) = answered.await?;
            let mut listed = Listed::new(packages(reply.packages)?);
            if reply.pages.is_some() {
                let pages = package_pages::Handle::new(refs.take(reply.pages)?);
                let next = || {
                    let pending = pages.next(Default::default());
                    self.caller.answered(pending, token, Stage::Spec, None)
                };
                let page = |reply: pb::PackagePagesNextReply| {
                    let last = reply.last.context("PackagePagesNextReply.last")?;
                    Ok((packages(reply.packages)?, last))
                };
                listed.rest(next, page).await;
            }
            Ok(Box::new(listed.items()) as Box<_>)
        })
    }

    fn state_schema(&self) -> Option<StateSchema> {
        self.state_schema.clone()
    }

    fn address_args(&self) -> Vec<String> {
        self.address_args.clone()
    }
}

/// What a plugin lists, page by page. An error ends the list.
///
/// heph reads every page before it hands out the iterator, because an iterator could only wait for a
/// page by blocking its thread. This costs no extra memory: the engine collects each whole list before
/// it looks at any of it.
struct Listed<T> {
    pages: Vec<Vec<T>>,
    error: Option<anyhow::Error>,
}

impl<T> Listed<T> {
    fn new(first: Vec<T>) -> Self {
        Self {
            pages: vec![first],
            error: None,
        }
    }

    /// Asks for the `next` reply until `page` says that one is the last.
    async fn rest<R, F: Future<Output = anyhow::Result<R>>>(
        &mut self,
        next: impl Fn() -> F,
        mut page: impl FnMut(R) -> anyhow::Result<(Vec<T>, bool)>,
    ) {
        loop {
            match next().await.and_then(&mut page) {
                Ok((page, last)) => {
                    self.pages.push(page);
                    if last {
                        return;
                    }
                }
                Err(why) => {
                    self.error = Some(why);
                    return;
                }
            }
        }
    }

    fn items(self) -> impl Iterator<Item = anyhow::Result<T>> {
        let items = self.pages.into_iter().flatten().map(Ok);
        items.chain(self.error.map(Err))
    }
}

fn check_page(items: usize) -> anyhow::Result<()> {
    ensure!(
        items <= PAGE_MAX,
        "a page of a plugin's list has {items} entries, and may have {PAGE_MAX}"
    );
    Ok(())
}

fn packages(page: Vec<String>) -> anyhow::Result<Vec<ListPackageResponse>> {
    check_page(page.len())?;
    let packages = page.into_iter().map(|package| {
        let pkg = package_from_pb(package, "packages")?;
        check_package(&pkg, "packages")?;
        Ok(ListPackageResponse { pkg })
    });
    packages.collect()
}

/// The driver names seen in one list, so that the list stores each name once.
#[derive(Default)]
struct Drivers(HashSet<Arc<str>>);

impl Drivers {
    fn targets(&mut self, page: Vec<pb::ListedTarget>) -> anyhow::Result<Vec<ListResponse>> {
        check_page(page.len())?;
        let targets = page.into_iter().map(|listed| {
            let addr = listed.addr.into_option().context("ListedTarget.addr")?;
            let addr = addr_from_pb(addr).context("ListedTarget.addr")?;
            check_addr(&addr).context("ListedTarget.addr")?;
            let facts = listed.facts.into_option();
            let facts = listed_facts_from_pb(facts, |driver| self.named(driver));
            let facts = facts.with_context(|| format!("what the plugin says of {addr}"))?;
            Ok(ListResponse::with_facts(addr, facts))
        });
        targets.collect()
    }

    fn named(&mut self, driver: String) -> Arc<str> {
        if let Some(known) = self.0.get(&*driver) {
            return known.clone();
        }
        let driver: Arc<str> = driver.into();
        self.0.insert(driver.clone());
        driver
    }
}

/// What a provider may ask heph, for one call.
struct Executor {
    inner: Arc<dyn ProviderExecutor>,
    runtime: Handle,
    stops: Stops,
}

fn states_to_pb(states: &[State]) -> anyhow::Result<Vec<pb::State>> {
    states.iter().map(state_to_pb).collect()
}

impl executor::Executor for Executor {
    fn note_dep(
        &self,
        request: pb::NoteDepRequestView<'_>,
        cx: Cx,
    ) -> anyhow::Result<Encoded<pb::NoteDepReply>> {
        let addr = addr_from_view(&request.addr)?;
        // This runs on one of the plugin's threads, which must not wait here. The engine answers from
        // memory.
        let noted = at_once(|| self.inner.note_dep(&addr).now_or_never())?;
        let noted =
            noted.with_context(|| format!("heph cannot say at once whether {addr} is a cycle"))?;
        self.stops.told(noted, &cx)?;
        Encoded::of(pb::NoteDepReplyView::default(), cx.terms())
    }

    fn result(
        self: Arc<Self>,
        request: pb::ResultRequestView<'_>,
        cx: Cx,
    ) -> impl Future<Output = anyhow::Result<(Encoded<pb::ResultReply>, Refs)>> + Send + 'static
    {
        let addr = addr_from_view(&request.addr);
        let (inner, stops) = (self.inner.clone(), self.stops.clone());
        work(&self.runtime, async move {
            let result = inner.result(&addr?).await;
            let result = stops.told(result, &cx)?;
            result_reply(&result, &stops, &cx)
        })
    }

    async fn query(&self, request: pb::QueryRequest, cx: Cx) -> anyhow::Result<pb::QueryReply> {
        let inner = self.inner.clone();
        let query = async move {
            let matcher = request.matcher.into_option();
            let matcher = matcher_from_pb(matcher.context("QueryRequest.matcher is missing")?)?;
            let found = inner.query(&matcher, &request.extra_skip).await?;
            let addrs = found.iter().map(addr_to_pb);
            Ok(pb::QueryReply {
                addrs: addrs.collect::<anyhow::Result<_>>()?,
                ..Default::default()
            })
        };
        self.stops.told(work(&self.runtime, query).await, &cx)
    }

    async fn states_under(
        &self,
        request: pb::StatesUnderRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::StatesUnderReply> {
        let inner = self.inner.clone();
        let states = async move {
            let package = request.package.unwrap_or_default();
            let package = package_from_pb(package, "StatesUnderRequest.package")?;
            Ok(pb::StatesUnderReply {
                states: states_to_pb(&inner.states_under(&package).await?)?,
                ..Default::default()
            })
        };
        self.stops.told(work(&self.runtime, states).await, &cx)
    }

    async fn states_at(
        &self,
        request: pb::StatesAtRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::StatesAtReply> {
        let inner = self.inner.clone();
        let states = async move {
            let package = request
                .package
                .context("StatesAtRequest.package is missing")?;
            let package = package_from_pb(package, "StatesAtRequest.package")?;
            Ok(pb::StatesAtReply {
                states: states_to_pb(&inner.states_at(&package).await?)?,
                ..Default::default()
            })
        };
        self.stops.told(work(&self.runtime, states).await, &cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin may send an empty page at any position, and heph goes on until the last page.
    #[test]
    fn an_empty_page_is_not_the_end() {
        for pages in [
            vec![vec![], vec![], vec![1, 2]],
            vec![vec![1], vec![], vec![2], vec![]],
        ] {
            let expected: Vec<i32> = pages.concat();
            let mut pages = pages.into_iter();
            let mut listed = Listed::new(pages.next().expect("a first page"));
            let page = |()| {
                let page = pages.next().context("asked after the last page")?;
                Ok((page, pages.len() == 0))
            };
            let rest = listed.rest(|| std::future::ready(Ok(())), page);
            rest.now_or_never().expect("nothing to wait for");
            let listed: Vec<i32> = listed.items().map(Result::unwrap).collect();
            assert_eq!(listed, expected);
        }
    }

    /// If another failure counted as "not found", heph would go on to the next provider, or say that
    /// there is no such target.
    #[test]
    fn only_a_provider_that_says_not_found_has_not_found_it() {
        let addr = hmodel::htaddr::parse_addr("//a:b").expect("an address");
        use pb::get_reply::Outcome;
        let get = |outcome: Option<Outcome>| {
            let reply = pb::GetReply {
                outcome,
                ..Default::default()
            };
            match found(reply, &addr).map(|_| ()) {
                Err(GetError::Other(why)) => Some(format!("{why:#}")),
                Err(GetError::NotFound) => None,
                Ok(()) => panic!("a target"),
            }
        };
        assert_eq!(get(Some(Outcome::NotFound(Default::default()))), None);
        assert_eq!(get(None).as_deref(), Some("GetReply.outcome"));
        let empty = get(Some(Outcome::Found(Default::default())));
        assert_eq!(empty.as_deref(), Some("FoundTarget.spec"));
    }

    /// A list can have a million targets and only a few drivers, and heph keeps the list in memory.
    #[test]
    fn one_driver_name_is_one_text_in_a_list() {
        let page = |drivers: &[&str]| {
            let targets = drivers.iter().map(|driver| pb::ListedTarget {
                addr: pb::Addr {
                    package: Some("a".to_owned()),
                    name: Some("b".to_owned()),
                    ..Default::default()
                }
                .into(),
                facts: pb::ListedFacts {
                    driver: Some((*driver).to_owned()),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            });
            targets.collect::<Vec<_>>()
        };
        let mut drivers = Drivers::default();
        let mut listed = Vec::new();
        for page in [page(&["exec", "go", "exec"]), page(&["go", "exec"])] {
            listed.extend(drivers.targets(page).expect("a page"));
        }
        let names: Vec<&str> = listed
            .iter()
            .map(|target| target.facts.driver().expect("its driver"))
            .collect();
        assert_eq!(names, ["exec", "go", "exec", "go", "exec"]);
        let at: HashSet<_> = names.iter().map(|name| name.as_ptr()).collect();
        assert_eq!(at.len(), 2, "each name is there once");
    }

    /// If heph skipped such a target, it would be missing from a query without any message.
    #[test]
    fn a_listed_target_without_an_address_fails_the_page() {
        let good = pb::ListedTarget {
            addr: pb::Addr {
                package: Some("a".to_owned()),
                name: Some("b".to_owned()),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let listed = |page| Drivers::default().targets(page).map(|page| page.len());
        assert_eq!(listed(vec![good.clone()]).expect("a page"), 1);
        let why = listed(vec![good, pb::ListedTarget::default()]).expect_err("no address");
        assert_eq!(format!("{why:#}"), "ListedTarget.addr");
    }

    #[test]
    fn a_page_that_is_too_long_is_refused() {
        let listed = |count| packages(vec!["a".to_owned(); count]).map(|page| page.len());
        assert_eq!(listed(PAGE_MAX).expect("a page"), 1024);
        let why = listed(PAGE_MAX + 1).expect_err("too long").to_string();
        assert_eq!(
            why,
            "a page of a plugin's list has 1025 entries, and may have 1024"
        );
    }
}
