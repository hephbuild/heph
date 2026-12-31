//! Keep-going discovery: what a selector walk could not resolve, and why.
//!
//! A selector walk ([`Engine::query`](crate::engine::Engine::query)) can fail to
//! resolve a candidate in six places:
//!
//! - a provider's package listing;
//! - a package's probe;
//! - a provider's `list` for a package;
//! - the spec of a candidate the matcher cannot decide from its address;
//! - the def of such a candidate;
//! - the spec of a matched candidate, in `query_spec`.
//!
//! Under [`Discovery::Complete`] the first such failure ends the walk. Under
//! [`Discovery::KeepGoing`] the walk records it in a [`Gaps`] sink and carries on.
//! The command then acts on everything that did resolve, and reports the
//! selection as incomplete.
//!
//! Users see one noun for this, "incomplete selection". "Gap" is the code's word.

use crate::engine::request_state::RequestState;
use hcore::hmemoizer::downcast_chain_ref;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use parking_lot::Mutex;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a selector walk does with a candidate it cannot resolve.
///
/// [`Engine::query`](crate::engine::Engine::query) and `query_spec` take it as a
/// plain argument with no default, so every caller states which it is. A partial
/// set is harmless to `heph run`, but it corrupts what `heph tool gen-gitignore`
/// writes. The `Default` exists only because `ResultOptions` has one. It is
/// [`Complete`](Self::Complete): an API caller that did not ask for keep-going
/// must not get a partial batch without being told.
#[derive(Debug, Clone, Default)]
pub enum Discovery {
    /// Fail the walk on the first candidate that cannot be resolved. For walks
    /// whose output must be the whole set: anything that writes a file from it,
    /// and `--fail-fast`.
    #[default]
    Complete,
    /// Skip it, record it in the sink, and carry on.
    ///
    /// The sink is in the argument, not on the request, because some commands
    /// (`tool clean`, `tool scratch`) walk on a private request that is dropped
    /// before they finish. Skips recorded there would be lost, and the command
    /// would exit 0 on a partial set.
    KeepGoing(Arc<Gaps>),
}

impl Discovery {
    /// [`KeepGoing`](Self::KeepGoing) into `gaps`, unless the command was asked
    /// to stop at the first failure.
    ///
    /// The caller passes `--fail-fast` here. It is never read from the request:
    /// `Engine::new_state()` defaults to `fail_fast = true`, which would switch
    /// keep-going off for every command that uses it.
    pub fn keep_going_unless(fail_fast: bool, gaps: &Arc<Gaps>) -> Self {
        if fail_fast {
            Self::Complete
        } else {
            Self::KeepGoing(Arc::clone(gaps))
        }
    }

    /// The sink, under [`KeepGoing`](Self::KeepGoing).
    pub(crate) fn gaps(&self) -> Option<&Arc<Gaps>> {
        match self {
            Self::Complete => None,
            Self::KeepGoing(gaps) => Some(gaps),
        }
    }
}

/// Where in the walk a candidate could not be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// A provider's `list_packages`: every package of that provider is lost.
    Packages,
    /// A package's probe: every candidate in that package is lost.
    Probe,
    /// A provider's `list` for one package: that provider's candidates there.
    List,
    /// A candidate's spec, needed to check it against the selector or to hand
    /// it to the caller.
    Spec,
    /// A candidate's def, needed to check it against the selector.
    Def,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Packages => "packages",
            Self::Probe => "probe",
            Self::List => "list",
            Self::Spec => "spec",
            Self::Def => "def",
        }
    }

    /// What one skip at this stage is a skip *of*, for a report line.
    pub fn noun(self, count: usize) -> &'static str {
        match (self, count == 1) {
            (Self::Packages, true) => "package listing",
            (Self::Packages, false) => "package listings",
            (Self::Probe | Self::List, true) => "package",
            (Self::Probe | Self::List, false) => "packages",
            (Self::Spec | Self::Def, true) => "target",
            (Self::Spec | Self::Def, false) => "targets",
        }
    }

    /// What went wrong at this stage, in words a user knows. `as_str` is the
    /// machine key, not text for users. The phrase reads after
    /// [`noun`](Self::noun) for either count: "3 targets could not be loaded".
    pub fn phrase(self) -> &'static str {
        match self {
            Self::Packages => "failed",
            Self::Probe => "could not be read",
            Self::List => "could not be listed",
            Self::Spec => "could not be loaded",
            Self::Def => "could not be resolved",
        }
    }
}

/// How many example scopes a group keeps. It keeps the smallest ones, so the
/// report is the same on every run, whatever order the walk completed in.
pub const EXAMPLES_PER_GROUP: usize = 5;

/// What one skip lost: a provider's whole package listing, one package, or
/// one target.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GapScope {
    /// A provider's `list_packages` ([`Stage::Packages`]).
    Listing,
    /// A package's probe or `list` ([`Stage::Probe`], [`Stage::List`]).
    Package(PkgBuf),
    /// A candidate's spec or def ([`Stage::Spec`], [`Stage::Def`]).
    Target(Addr),
}

impl std::fmt::Display for GapScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Listing => f.write_str("all packages"),
            Self::Package(pkg) => write!(f, "//{pkg}"),
            Self::Target(addr) => f.write_str(&addr.format()),
        }
    }
}

/// Everything a keep-going walk skipped, aggregated as it is recorded.
///
/// What it renders is bounded: one group per (stage, provider) holding an
/// exact count and the [`EXAMPLES_PER_GROUP`] smallest examples. Each example
/// has the failure record that a failure box would draw for it.
///
/// Every candidate in a workspace can be skipped at once, so a skip must cost
/// little memory. The dedup set holds one key of tens of bytes per skipped
/// scope. No error object is kept, and a record is built only for a skip that is
/// kept as an example.
///
/// One sink may serve several walks: `heph validate` runs three on one request.
/// A scope skipped by more than one of them counts once.
///
/// A [`retaining`](Self::retaining) sink also keeps every skip's error, for
/// a walk that must fail on any skip and report each one.
#[derive(Debug)]
pub struct Gaps {
    selector: String,
    inner: Mutex<GapsInner>,
    /// The command matched no target at all. The command sets it through
    /// [`note_nothing_matched`](Self::note_nothing_matched).
    nothing_matched: AtomicBool,
}

#[derive(Debug, Default)]
struct GapsInner {
    seen: FxHashSet<(Stage, String, GapScope)>,
    groups: BTreeMap<(Stage, String), Group>,
    /// Every skip's error, keyed as the groups and examples are: `Some`
    /// only for a [`retaining`](Gaps::retaining) sink.
    errors: Option<BTreeMap<(Stage, String, String), anyhow::Error>>,
}

#[derive(Debug, Default)]
struct Group {
    count: usize,
    /// Keyed by the scope's text. The key only sets which examples are kept
    /// (the smallest) and the order they are shown in, whatever order the walk
    /// met them in.
    examples: BTreeMap<String, GapExample>,
}

impl Group {
    /// Whether a scope written `key` is among the examples this group keeps.
    fn keeps(&self, key: &str) -> bool {
        self.examples.len() < EXAMPLES_PER_GROUP
            || self
                .examples
                .last_key_value()
                .is_some_and(|(largest, _)| key < largest.as_str())
    }
}

impl Gaps {
    /// A sink for a walk over `selector`, the user's own spelling of what they
    /// asked for (the report quotes it back).
    pub fn new(selector: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            selector: selector.into(),
            inner: Mutex::new(GapsInner::default()),
            nothing_matched: AtomicBool::new(false),
        })
    }

    /// A sink that also keeps every skip's error, however many: for a walk
    /// whose caller fails on any skip and reports each one
    /// ([`take_errors`](Self::take_errors)). It reports nothing itself, so
    /// it has no selector.
    pub fn retaining() -> Arc<Self> {
        Arc::new(Self {
            selector: String::new(),
            inner: Mutex::new(GapsInner {
                errors: Some(BTreeMap::new()),
                ..GapsInner::default()
            }),
            nothing_matched: AtomicBool::new(false),
        })
    }

    /// Takes out of the sink the errors that a [`retaining`](Self::retaining)
    /// sink kept, one per skipped scope. They are in (stage, provider, scope)
    /// order, whatever order the walk met them in. Empty for any other sink.
    pub fn take_errors(&self) -> Vec<anyhow::Error> {
        self.inner
            .lock()
            .errors
            .as_mut()
            .map(|errors| std::mem::take(errors).into_values().collect())
            .unwrap_or_default()
    }

    /// Notes that the command acted on no target. The report then says that
    /// nothing ran, not that the targets that matched were still processed.
    /// Only a command that runs what it matched calls this: for a query, an
    /// empty answer is a valid answer.
    pub fn note_nothing_matched(&self) {
        self.nothing_matched.store(true, Ordering::Relaxed);
    }

    pub fn selector(&self) -> &str {
        &self.selector
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().seen.is_empty()
    }

    /// Record one skipped scope (a provider's listing, a package or an addr)
    /// at `stage`, met on `rs`.
    ///
    /// `provider` may be empty when the failure carries no provider (the
    /// report then names only the stage).
    ///
    /// The count is exact. A skip kept as an example gets the record a failure
    /// box would draw for it ([`gap_record`](crate::engine::result::gap_record)).
    /// The record is built outside the lock: compacting reads the chain and the
    /// request's scrubs and suggestions, and every walk of the request records
    /// here. A [`retaining`](Self::retaining) sink keeps `err` too; any other
    /// drops it.
    pub fn record(
        &self,
        rs: &RequestState,
        stage: Stage,
        provider: &str,
        scope: GapScope,
        err: anyhow::Error,
    ) {
        let key = scope.to_string();
        {
            let mut guard = self.inner.lock();
            let inner = &mut *guard;
            if !inner
                .seen
                .insert((stage, provider.to_owned(), scope.clone()))
            {
                return;
            }
            // The full error, once per skip: a skip that is not kept as an
            // example has no record, so its error is only here. Formatted only
            // when debug is on.
            tracing::debug!(
                stage = stage.as_str(),
                provider,
                scope = key,
                error = %format!("{err:#}"),
                "selection incomplete: skipped"
            );
            let group = inner
                .groups
                .entry((stage, provider.to_owned()))
                .or_default();
            group.count += 1;
            if !group.keeps(&key) {
                if let Some(errors) = &mut inner.errors {
                    errors.insert((stage, provider.to_owned(), key), err);
                }
                return;
            }
        }
        let (record, own) = match &scope {
            GapScope::Target(addr) => crate::engine::result::gap_record(rs, Some(addr), &err),
            GapScope::Listing | GapScope::Package(_) => {
                crate::engine::result::gap_record(rs, None, &err)
            }
        };
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        // Withdrawn while the record was built: nothing to keep.
        if !inner
            .seen
            .contains(&(stage, provider.to_owned(), scope.clone()))
        {
            return;
        }
        if let Some(errors) = &mut inner.errors {
            errors.insert((stage, provider.to_owned(), key.clone()), err);
        }
        let Some(group) = inner.groups.get_mut(&(stage, provider.to_owned())) else {
            return;
        };
        // Smaller scopes may have filled the examples meanwhile.
        if !group.keeps(&key) {
            return;
        }
        group
            .examples
            .insert(key, GapExample { scope, record, own });
        if group.examples.len() > EXAMPLES_PER_GROUP {
            group.examples.pop_last();
        }
    }

    /// Withdraw every skip of `scope` at `stage`, whichever provider recorded
    /// it, because another record already reports the scope. This happens in a
    /// keep-going run whose selection names only addresses, when a source file
    /// makes the probe of a named package fail. The run blames that file, so
    /// every target the selection could have found there has its record.
    pub fn withdraw(&self, stage: Stage, scope: &GapScope) {
        let mut inner = self.inner.lock();
        let gone: Vec<(Stage, String, GapScope)> = inner
            .seen
            .iter()
            .filter(|(s, _, sc)| *s == stage && sc == scope)
            .cloned()
            .collect();
        for key in gone {
            inner.seen.remove(&key);
            let (stage, provider, scope) = key;
            if let Some(errors) = &mut inner.errors {
                errors.remove(&(stage, provider.clone(), scope.to_string()));
            }
            let group_key = (stage, provider);
            if let Some(group) = inner.groups.get_mut(&group_key) {
                group.count = group.count.saturating_sub(1);
                group.examples.remove(&scope.to_string());
                if group.count == 0 {
                    inner.groups.remove(&group_key);
                }
            }
        }
    }

    /// Keeps an example as [`record`](Self::record) would, from a record built
    /// elsewhere. It lets a test give a renderer a report without a request.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_example(
        &self,
        stage: Stage,
        provider: &str,
        scope: GapScope,
        record: hcore::failure::FailureRecord,
        own: bool,
    ) {
        let mut inner = self.inner.lock();
        if !inner
            .seen
            .insert((stage, provider.to_owned(), scope.clone()))
        {
            return;
        }
        let group = inner
            .groups
            .entry((stage, provider.to_owned()))
            .or_default();
        group.count += 1;
        let key = scope.to_string();
        if group.keeps(&key) {
            group
                .examples
                .insert(key, GapExample { scope, record, own });
            if group.examples.len() > EXAMPLES_PER_GROUP {
                group.examples.pop_last();
            }
        }
    }

    /// A snapshot of what was skipped, groups in (stage, provider) order.
    pub fn report(&self) -> GapReport {
        let inner = self.inner.lock();
        GapReport {
            selector: self.selector.clone(),
            nothing_matched: self.nothing_matched.load(Ordering::Relaxed),
            skipped: inner.seen.len(),
            groups: inner
                .groups
                .iter()
                .map(|((stage, provider), group)| GapGroup {
                    stage: *stage,
                    provider: provider.clone(),
                    count: group.count,
                    examples: group.examples.values().cloned().collect(),
                })
                .collect(),
        }
    }
}

/// What [`Gaps`] held when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapReport {
    pub selector: String,
    /// The command matched no target, so nothing ran
    /// ([`Gaps::note_nothing_matched`]).
    pub nothing_matched: bool,
    /// Exact number of distinct skipped scopes, across every group.
    pub skipped: usize,
    pub groups: Vec<GapGroup>,
}

impl GapReport {
    /// The report as the one `SelectionIncomplete` event a command emits.
    pub fn to_event(&self) -> crate::engine::event::BuildEventKind {
        use hcore::events::{SelectionGap, SelectionGapExample};
        crate::engine::event::BuildEventKind::SelectionIncomplete {
            skipped: self.skipped,
            groups: self
                .groups
                .iter()
                .map(|g| SelectionGap {
                    stage: g.stage.as_str().to_string(),
                    provider: g.provider.clone(),
                    count: g.count,
                    examples: g
                        .examples
                        .iter()
                        .map(|e| SelectionGapExample {
                            scope: e.scope.to_string(),
                            cause: e.record.diagnostic.message.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapGroup {
    pub stage: Stage,
    /// Empty when the failure did not say which provider it came from.
    pub provider: String,
    /// Exact number of distinct scopes skipped in this group.
    pub count: usize,
    /// At most [`EXAMPLES_PER_GROUP`], the smallest scopes, sorted.
    pub examples: Vec<GapExample>,
}

/// One skipped scope that a report shows, with the reason. The record is the one
/// a failure box would draw for the error that skipped it. It is blamed,
/// compacted and scrubbed in the same way, so a renderer draws it with the rows
/// of a box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapExample {
    pub scope: GapScope,
    pub record: hcore::failure::FailureRecord,
    /// The failure is the skipped scope's own: the record blames the skipped
    /// target itself, or, for a package or a listing, no target and no file.
    /// When it is not, a renderer names the culprit the record blames.
    pub own: bool,
}

/// True when `err` is the walk being cancelled rather than a candidate failing.
///
/// Checks the request token first, then the error with
/// [`is_cancelled`](crate::engine::error::is_cancelled), which needs every member
/// to be a cancel. A cancellation is never a gap: it ends the walk.
pub(crate) fn is_cancellation(rs: &RequestState, err: &anyhow::Error) -> bool {
    rs.ctoken().is_cancelled() || crate::engine::error::is_cancelled(err)
}

/// Which provider a failure came from, carried as typed context so a keep-going
/// walk can group its skips by provider.
///
/// A plugin flattens a host error to a string at the cdylib boundary, so the
/// failing *target* behind a provider's error cannot be found here. The engine
/// always knows which provider's `get` or `probe` it was calling, and records it
/// with this type.
#[derive(Debug)]
pub struct InProvider {
    pub provider: String,
    /// The frame's message, e.g. ``resolving target `//a:b` ``.
    pub what: String,
    /// The target a `get` was resolving, which `what` names; `None` for a
    /// package probe. A failure record of that target drops the frame, because
    /// its header names the address already.
    pub target: Option<Addr>,
}

impl std::fmt::Display for InProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.what)
    }
}

impl std::error::Error for InProvider {}

/// Context: a package walk was scanning `package` when a file failed to
/// evaluate. The broken file may be in another package: the provider can read a
/// file from anywhere for this one (e.g. one a BUILD file loads, or a parent
/// package's). The record of a failed selection uses `package` to find the
/// requested target that led to the file, so nothing guesses it from the file's
/// directory.
///
/// It only carries data along the chain, like
/// [`FileEvalFailed`](crate::engine::error::FileEvalFailed): its `Display` is
/// empty and it is [`nest`](hcore::hmemoizer::nest)ed, so the text of the error
/// does not change.
#[derive(Debug)]
pub(crate) struct WalkedPackage {
    pub package: PkgBuf,
}

impl std::fmt::Display for WalkedPackage {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for WalkedPackage {}

/// `e`, from scanning `package`, carrying [`WalkedPackage`] when a file
/// failed to evaluate under it; any other error unchanged.
pub(crate) fn walked_package(e: anyhow::Error, package: &PkgBuf) -> anyhow::Error {
    if downcast_chain_ref::<crate::engine::error::FileEvalFailed>(&e).is_none() {
        return e;
    }
    hcore::hmemoizer::nest(e.context(WalkedPackage {
        package: package.clone(),
    }))
}

/// The provider an error names through [`InProvider`], or `""`.
pub(crate) fn provider_of(err: &anyhow::Error) -> &str {
    downcast_chain_ref::<InProvider>(err).map_or("", |p| p.provider.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(msg: &str) -> anyhow::Error {
        anyhow::anyhow!("{msg}")
    }

    fn target(s: &str) -> GapScope {
        GapScope::Target(hmodel::htaddr::parse_addr(s).expect("addr"))
    }

    fn pkg(s: &str) -> GapScope {
        GapScope::Package(PkgBuf::from(s))
    }

    fn rec(msg: &str) -> hcore::failure::FailureRecord {
        hcore::failure::FailureRecord::new(hcore::diagnostic::Diagnostic::new(
            hcore::diagnostic::Stage::Eval,
            msg,
        ))
    }

    fn skip(gaps: &Gaps, stage: Stage, provider: &str, scope: GapScope) {
        gaps.record_example(stage, provider, scope, rec("boom"), true);
    }

    #[test]
    fn a_scope_counts_once_whichever_walk_records_it() {
        let gaps = Gaps::new("//...");
        for _ in 0..3 {
            skip(&gaps, Stage::Spec, "go", target("//a:x"));
        }
        skip(&gaps, Stage::Spec, "go", target("//a:y"));
        let report = gaps.report();
        assert_eq!(report.skipped, 2);
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].count, 2);
    }

    /// A withdrawn scope is removed from the count and the examples. Its group is
    /// removed once it is empty. Other stages of the same scope stay.
    #[test]
    fn withdraw_removes_one_scope_at_one_stage() {
        let gaps = Gaps::new("//d:t1 + //d:t2");
        skip(&gaps, Stage::Probe, "buildfile", pkg("d"));
        skip(&gaps, Stage::Probe, "buildfile", pkg("e"));
        skip(&gaps, Stage::List, "buildfile", pkg("d"));
        gaps.withdraw(Stage::Probe, &pkg("d"));
        let report = gaps.report();
        assert_eq!(report.skipped, 2);
        let probe = &report.groups[0];
        assert_eq!((probe.stage, probe.count), (Stage::Probe, 1));
        assert_eq!(probe.examples[0].scope, pkg("e"));
        gaps.withdraw(Stage::Probe, &pkg("e"));
        gaps.withdraw(Stage::List, &pkg("d"));
        assert!(gaps.is_empty());
        assert!(gaps.report().groups.is_empty());
    }

    #[test]
    fn examples_are_the_smallest_whatever_the_insert_order() {
        let forward = Gaps::new("//...");
        let backward = Gaps::new("//...");
        let scopes: Vec<GapScope> = (0..20).map(|i| target(&format!("//p:t{i:02}"))).collect();
        for s in &scopes {
            skip(&forward, Stage::Spec, "go", s.clone());
        }
        for s in scopes.iter().rev() {
            skip(&backward, Stage::Spec, "go", s.clone());
        }
        let (f, b) = (forward.report(), backward.report());
        assert_eq!(f, b);
        let kept: Vec<String> = f.groups[0]
            .examples
            .iter()
            .map(|e| e.scope.to_string())
            .collect();
        assert_eq!(
            kept,
            ["//p:t00", "//p:t01", "//p:t02", "//p:t03", "//p:t04"]
        );
        assert_eq!(f.groups[0].count, 20);
    }

    #[test]
    fn fail_fast_turns_keep_going_off_at_the_call_site() {
        let gaps = Gaps::new("//...");
        assert!(matches!(
            Discovery::keep_going_unless(true, &gaps),
            Discovery::Complete
        ));
        assert!(matches!(
            Discovery::keep_going_unless(false, &gaps),
            Discovery::KeepGoing(_)
        ));
    }

    #[test]
    fn the_provider_rides_through_context() {
        let e = err("go list: exit status 1").context(InProvider {
            provider: "go".into(),
            what: "resolving target `//a:b`".into(),
            target: None,
        });
        assert_eq!(provider_of(&e), "go");
        assert_eq!(e.to_string(), "resolving target `//a:b`");
        assert_eq!(provider_of(&err("bare")), "");
    }
}
