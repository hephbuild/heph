//! "Did you mean" for a target not found.
//!
//! This runs on the error path only. [`Engine::load_not_found`] lists the
//! missing target's package once per request, and keeps the names. It runs when
//! the request is about to record a failure that names the target:
//! `prime_not_found` in `result.rs`, right before the classifier, or
//! [`Engine::missing_target`] for a read. When the request records the failure,
//! [`suggest`] reads the names without awaiting. A not-found that is control
//! flow (a candidate that a walk drops with `skip_unresolvable`) lists nothing.
//!
//! A suggestion never builds, never walks packages, and never comes from a list
//! that may be incomplete:
//!
//! - The listing runs with a [`ListingExecutor`], which refuses every callback,
//!   so it can never build. A provider that needs a callback to list (go reads
//!   `states_under` for its variants) fails its listing and does not return an
//!   incomplete one.
//! - A listing that failed, skipped a provider or ran past [`LISTING_TIMEOUT`]
//!   suggests nothing.
//! - The package walk (`list_packages`) is never called. Only the request's
//!   memoized walks are read.

use crate::engine::Engine;
use crate::engine::request_state::RequestState;
use futures::future::BoxFuture;
use hcore::diagnostic::{Hint, HintKind};
use hcore::failure::FailureRecord;
use hcore::hmemoizer::downcast_chain_ref;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::eresult::EResult;
use hplugin::error::TargetNotFoundError;
use hplugin::provider::{ProviderExecutor, State};
use std::sync::Arc;

/// The executor that a suggestion's listing runs with. Every callback is an
/// error, so a listing that needs one fails and suggests nothing. That includes
/// `states_under`, for which [`NoopExecutor`] returns an empty answer.
///
/// [`NoopExecutor`]: hplugin::provider::NoopExecutor
#[derive(Debug)]
struct ListingExecutor;

impl ProviderExecutor for ListingExecutor {
    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async move {
            anyhow::bail!("a suggestion's listing builds nothing: {}", addr.format())
        })
    }
    fn query<'a>(
        &'a self,
        _m: &'a Matcher,
        _extra_skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async move { anyhow::bail!("a suggestion's listing queries nothing") })
    }
    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(async move {
            anyhow::bail!(
                "a suggestion's listing reads no states (under //{})",
                prefix.as_str()
            )
        })
    }
}

/// The most target names a root not-found lists.
pub(crate) const LISTED: usize = 5;

/// How long a not-found's listing may take. After that it is abandoned and
/// suggests nothing. The records of the failed target and of every dependent
/// wait for it, so the limit is small. The `get` that just reported the target
/// missing evaluated its package. So a provider that keeps its evaluation
/// answers the listing in milliseconds, and 250 ms leaves room for a loaded
/// machine. This limit is for a provider that is slow. One that lists through a
/// callback fails at once ([`ListingExecutor`]).
pub(crate) const LISTING_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// One package's target names, sorted and deduped, as every provider listed
/// them. `None` when a provider's probe or listing failed, because the names may
/// be incomplete. Loaded at most once per package per request.
pub(crate) type ListingCell = Arc<tokio::sync::OnceCell<Option<Arc<[String]>>>>;

impl Engine {
    /// List `pkg` for a not-found's suggestions, once per request
    /// ([`ListingCell`]). Call it on the error path only. In every caller, `get`
    /// just reported a target in `pkg` missing, so the package is already
    /// probed, and the caller is about to record the failure.
    ///
    /// A package with more targets than
    /// [`CANDIDATES_CAP`](hcore::suggest::CANDIDATES_CAP) keeps no names,
    /// because nothing is suggested from them. So its listing is never copied
    /// or sorted. A listing that takes longer than [`LISTING_TIMEOUT`] is
    /// dropped, and the package has no names for the rest of the request.
    pub(crate) async fn load_not_found(self: &Arc<Self>, rs: &Arc<RequestState>, pkg: &PkgBuf) {
        let cell = rs.not_found_cell(pkg);
        cell.get_or_init(|| async {
            let refusing: Arc<dyn ProviderExecutor> = Arc::new(ListingExecutor);
            let listing = Arc::clone(self).scan_package(rs, &refusing, pkg.clone(), true);
            let Ok(scan) = tokio::time::timeout(LISTING_TIMEOUT, listing).await else {
                tracing::debug!(
                    package = %pkg,
                    timeout_ms = LISTING_TIMEOUT.as_millis(),
                    "a not-found's listing timed out; no suggestion"
                );
                return None;
            };
            let scan = scan.ok().filter(super::query::PackageScan::complete)?;
            if scan.candidates.len() > hcore::suggest::CANDIDATES_CAP {
                return None;
            }
            let mut names: Vec<String> = scan
                .candidates
                .into_iter()
                .map(|c| c.addr.name.clone())
                .collect();
            names.sort_unstable();
            names.dedup();
            Some(names.into())
        })
        .await;
    }
}

/// `rec`, the record of `e` against `culprit`, with suggestions when `e` is a
/// target not found. The missing target is `culprit` itself (the root), or a
/// dependency that `culprit` declared
/// ([`MissingDep`](hplugin::error::MissingDep)).
///
/// - If its package listed targets, the suggestions are the nearest names as
///   full addrs. For the root they also hold the package's targets (at most
///   [`LISTED`]).
/// - If it listed none, and the request's memoized package walks prove that the
///   package does not exist, the suggestions are the nearest packages, with the
///   same target name (`//lib:a` for `//libb:a`). For the root the message is
///   "no package //libb".
/// - Otherwise, or when the record already has its own hints, `rec` does not
///   change.
pub(crate) fn suggest(
    rs: &RequestState,
    rec: FailureRecord,
    culprit: &Addr,
    e: &anyhow::Error,
    scrub: &crate::engine::failure_record::Scrub,
) -> FailureRecord {
    let Some(missing) = downcast_chain_ref::<TargetNotFoundError>(e).map(|nf| &nf.addr) else {
        return rec;
    };
    let root = missing == culprit;
    let declared = rec
        .missing_dep
        .as_ref()
        .is_some_and(|m| m.dep == missing.format());
    if !(root || declared) || !rec.diagnostic.hints.is_empty() {
        return rec;
    }
    let Some((message, hints)) = suggestions(rs, missing, root) else {
        return rec;
    };
    crate::engine::failure_record::suggested(rec, scrub, message, hints)
}

/// An exact address that was given to a read (`inspect`, `log`, `query`) and
/// that names no target. Every command reports it in this one shape. The message
/// is the headline, `no target `nope` in package //pkg` (or `no package
/// //libb`). The hints are the ones that a root not-found gets.
#[derive(Debug, Clone)]
pub struct MissingTarget {
    pub addr: Addr,
    pub message: String,
    pub hints: Vec<Hint>,
}

impl std::fmt::Display for MissingTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MissingTarget {}

impl Engine {
    /// Resolves `addr`, for a read that names one exact target. `Some` when no
    /// provider has it, with the suggestions that a root not-found gets. `None`
    /// when it resolved or failed in another way: the command's own path
    /// reports that failure, from the same memoized spec. This lists `addr`'s
    /// package with [`Engine::load_not_found`], only when `addr` is missing.
    pub async fn missing_target(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> Option<MissingTarget> {
        let err = Arc::clone(self)
            .get_spec(Arc::clone(rs), addr)
            .await
            .err()?;
        let nf = downcast_chain_ref::<TargetNotFoundError>(&err)?;
        if nf.addr.package != addr.package || nf.addr.name != addr.name {
            return None;
        }
        self.load_not_found(rs, &addr.package).await;
        let (message, hints) = suggestions(rs, addr, true).unwrap_or_default();
        let message = message.unwrap_or_else(|| {
            format!(
                "no target `{}` in package //{}",
                hcore::diagnostic::escape_control(&addr.name),
                addr.package.as_str()
            )
        });
        Some(MissingTarget {
            addr: addr.clone(),
            message,
            hints,
        })
    }
}

/// The suggestions for `missing`, from the listing of its package: an optional
/// message (for the root, "no package //libb") and the hints. `None` when the
/// package was not listed, or when its listing may be incomplete.
fn suggestions(
    rs: &RequestState,
    missing: &Addr,
    root: bool,
) -> Option<(Option<String>, Vec<Hint>)> {
    let names = rs.not_found_listing(&missing.package).flatten()?;
    let (message, hints) = if names.is_empty() {
        let packages = absent_packages(rs, &missing.package)?;
        let near = hcore::suggest::suggestions(
            missing.package.as_str(),
            packages.iter().map(String::as_str),
        );
        let addrs: Vec<String> = near
            .names
            .iter()
            .map(|p| in_package(missing, PkgBuf::from(*p)))
            .collect();
        let message = root.then(|| format!("no package //{}", missing.package.as_str()));
        (message, hints_of(&near, &addrs))
    } else {
        let others = || {
            names
                .iter()
                .map(String::as_str)
                .filter(|n| *n != missing.name)
        };
        let near = hcore::suggest::suggestions(&missing.name, others());
        let addrs: Vec<String> = near
            .names
            .iter()
            .map(|n| {
                Addr::new(
                    missing.package.clone(),
                    (*n).to_owned(),
                    missing.args.clone(),
                )
                .format()
            })
            .collect();
        let mut hints = hints_of(&near, &addrs);
        if root && others().next().is_some() {
            let pkg = missing.package.as_str();
            let mut text = format!(
                "targets in //{pkg}: {}",
                hcore::suggest::listed(others(), LISTED)
            );
            // When names are left out, the text says which command lists all.
            if others().nth(LISTED).is_some() {
                text.push_str(&format!("; `heph query all //{pkg}` lists them all"));
            }
            hints.push(Hint::new(HintKind::ValidValues, text));
        }
        (None, hints)
    };
    if message.is_none() && hints.is_empty() {
        return None;
    }
    Some((message, hints))
}

/// `near`'s hints, each name shown as its `addrs` entry.
fn hints_of(near: &hcore::suggest::Suggestions<'_>, addrs: &[String]) -> Vec<Hint> {
    if near.over_cap.is_some() {
        return near.hints();
    }
    let addrs: Vec<&str> = addrs.iter().map(String::as_str).collect();
    hcore::suggest::did_you_mean(&addrs)
}

/// `missing`'s target name and args in package `pkg`, formatted.
fn in_package(missing: &Addr, pkg: PkgBuf) -> String {
    Addr::new(pkg, missing.name.clone(), missing.args.clone()).format()
}

/// The packages that the request's memoized walks hold, when they prove that
/// `pkg` does not exist: every provider has a walk under `pkg` or one of its
/// ancestors, and none holds `pkg`. `None` when any provider has no such
/// walk, its walk failed, or one holds `pkg` (a package with no targets).
/// This reads memoized walks only and never starts one, so a suggestion never
/// costs a package walk.
fn absent_packages(rs: &RequestState, pkg: &PkgBuf) -> Option<Vec<String>> {
    let engine = rs.data.engine.upgrade()?;
    let mut all: Vec<String> = Vec::new();
    for provider in &engine.providers {
        let walk = pkg.parent_packages().find_map(|prefix| {
            rs.data
                .mem_packages
                .peek(format!("{}:{}", provider.name, prefix.as_str()).as_str())
        })?;
        let walk = walk.ok()?;
        if walk
            .binary_search_by(|p| p.as_str().cmp(pkg.as_str()))
            .is_ok()
        {
            return None;
        }
        all.extend(walk.iter().cloned());
    }
    all.sort_unstable();
    all.dedup();
    Some(all)
}
