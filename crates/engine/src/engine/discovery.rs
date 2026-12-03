//! Keep-going discovery: what a selector walk could not resolve, and why.
//!
//! A selector walk ([`Engine::query`](crate::engine::Engine::query)) meets six
//! places where resolving a candidate can fail: a provider's package listing, a
//! package's probe, a provider's `list` for a package, and the spec or def of a
//! candidate the matcher cannot decide from its address — plus the spec of a
//! matched candidate in `query_spec`. Under [`Discovery::Complete`] the first
//! such failure ends the walk. Under [`Discovery::KeepGoing`] the walk records it
//! in a [`Gaps`] sink and carries on, so the command acts on everything that did
//! resolve and then reports the selection as incomplete.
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
/// plain argument with no default: a truncated set is harmless to `heph run`
/// and corrupting to `heph tool gen-gitignore`, so every caller states which it
/// is. The `Default` exists only so `ResultOptions` keeps one, and it is
/// [`Complete`](Self::Complete) — an API caller that never asked for keep-going
/// must not get a silently partial batch.
#[derive(Debug, Clone, Default)]
pub enum Discovery {
    /// Fail the walk on the first candidate that cannot be resolved. For walks
    /// whose output must be the whole set: anything that writes a file from it,
    /// and `--fail-fast`.
    #[default]
    Complete,
    /// Skip it, record it in the sink, and carry on.
    ///
    /// The sink rides in the argument rather than on the request because some
    /// commands walk on a private request that is dropped before they finish
    /// (`tool clean`, `tool scratch`): skips recorded there would vanish, and the
    /// command would exit 0 on a partial set.
    KeepGoing(Arc<Gaps>),
}

impl Discovery {
    /// [`KeepGoing`](Self::KeepGoing) into `gaps`, unless the command was asked
    /// to stop at the first failure.
    ///
    /// `--fail-fast` is decided here, at the call site, and never read from the
    /// request: `Engine::new_state()` defaults to `fail_fast = true`, so coupling
    /// the two would switch keep-going off for every command that uses it.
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

    /// What went wrong at this stage, in words a user knows — `as_str` is the
    /// machine key and stays internal vocabulary. Reads after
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

/// How many example scopes a group keeps. The smallest ones, so the report is
/// the same on every run whatever order the walk completed in.
pub const EXAMPLES_PER_GROUP: usize = 5;

/// How long one example's cause line may get before it is cut. A cause is a
/// flattened error chain, and a plugin error can carry a whole subprocess
/// stderr. The full text is in the failure boxes when a target run caused the
/// skip, in the `debug` log for every skip, and in front of the user again
/// under `--fail-fast`.
const CAUSE_MAX_CHARS: usize = 160;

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
/// exact count and the [`EXAMPLES_PER_GROUP`] smallest examples, each with the
/// failure record a box would draw for it. The dedup set is one small key per
/// skipped scope — linear in what was skipped, tens of bytes each — and no
/// error object is kept, because every Go candidate in a workspace can be
/// skipped at once: a record is built only for a skip that is kept as an
/// example.
///
/// One sink may serve several walks — `heph validate` runs three on one request
/// — and a scope skipped by more than one of them counts once.
#[derive(Debug)]
pub struct Gaps {
    selector: String,
    inner: Mutex<GapsInner>,
    /// The command matched no target at all (STAGE-04), as the command that
    /// knows says through [`note_nothing_matched`](Self::note_nothing_matched).
    nothing_matched: AtomicBool,
}

#[derive(Debug, Default)]
struct GapsInner {
    seen: FxHashSet<(Stage, String, GapScope)>,
    groups: BTreeMap<(Stage, String), Group>,
}

#[derive(Debug, Default)]
struct Group {
    count: usize,
    /// Keyed by the scope's text, which is only the order examples are
    /// kept and shown in: the smallest, whatever order the walk met them.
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

    /// The command acted on no target: the report says nothing ran, rather
    /// than that the targets that matched were still processed. Only a
    /// command that runs what it matched says this; a query's empty answer
    /// is an answer.
    pub fn note_nothing_matched(&self) {
        self.nothing_matched.store(true, Ordering::Relaxed);
    }

    pub fn selector(&self) -> &str {
        &self.selector
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().seen.is_empty()
    }

    /// Record one skipped scope — a provider's listing, a package or an addr
    /// — at `stage`, met on `rs`.
    ///
    /// `provider` may be empty when the failure carries no provider (the
    /// report then names only the stage).
    ///
    /// The count is exact; a skip kept as an example gets the record a box
    /// would draw for it ([`gap_record`](crate::engine::result::gap_record)),
    /// built outside the lock: compacting reads the chain and the request's
    /// scrubs and suggestions, and every walk of the request records here.
    pub fn record(
        &self,
        rs: &RequestState,
        stage: Stage,
        provider: &str,
        scope: GapScope,
        err: &anyhow::Error,
    ) {
        let key = scope.to_string();
        {
            let mut inner = self.inner.lock();
            if !inner
                .seen
                .insert((stage, provider.to_owned(), scope.clone()))
            {
                return;
            }
            // The full error, once per skip: a skip past the examples has no
            // record, so this is where the rest lives. Formatted only when
            // debug is on.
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
                return;
            }
        }
        let (record, own) = match &scope {
            GapScope::Target(addr) => crate::engine::result::gap_record(rs, Some(addr), err),
            GapScope::Listing | GapScope::Package(_) => {
                crate::engine::result::gap_record(rs, None, err)
            }
        };
        let cause = cause_line(err, &key);
        let mut inner = self.inner.lock();
        // Withdrawn while the record was built: nothing to keep.
        if !inner
            .seen
            .contains(&(stage, provider.to_owned(), scope.clone()))
        {
            return;
        }
        let Some(group) = inner.groups.get_mut(&(stage, provider.to_owned())) else {
            return;
        };
        // Smaller scopes may have filled the examples meanwhile.
        if !group.keeps(&key) {
            return;
        }
        group.examples.insert(
            key,
            GapExample {
                scope,
                record,
                own,
                cause,
            },
        );
        if group.examples.len() > EXAMPLES_PER_GROUP {
            group.examples.pop_last();
        }
    }

    /// Withdraw every skip of `scope` at `stage`, whichever provider recorded
    /// it: the scope turned out to be accounted for. A keep-going run whose
    /// selection names only addresses blames the source file a named package
    /// could not be probed through (U2), and every target the selection could
    /// have found there then has its record.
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

    /// A kept example as [`record`](Self::record) would keep it, from a
    /// record built elsewhere: a test's way to put a report in front of a
    /// renderer without a request.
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
            let cause = record.diagnostic.message.clone();
            group.examples.insert(
                key,
                GapExample {
                    scope,
                    record,
                    own,
                    cause,
                },
            );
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
                            cause: e.cause.clone(),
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

/// One skipped scope a report shows, with why: the record a failure box
/// would draw for the error that skipped it, blamed, compacted and scrubbed
/// as a box's is, so a renderer draws it with the box's own rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapExample {
    pub scope: GapScope,
    pub record: hcore::failure::FailureRecord,
    /// The failure is the skipped scope's own: the record blames the skipped
    /// target itself, or, for a package or a listing, no target and no file.
    /// When it is not, a renderer names the culprit the record blames.
    pub own: bool,
    pub cause: String,
}

/// One line of cause for a report: the error chain after the last frame that
/// names `scope` (those only restate the report's first column), as its first
/// non-blank line, cut at [`CAUSE_MAX_CHARS`].
fn cause_line(err: &anyhow::Error, scope: &str) -> String {
    // Split the flattened text rather than walking `chain()`: an error that
    // went through a memoizer cell comes back as one frame already flattened
    // with `{:#}`, so its frames are only recoverable from the `: ` separators.
    let joined = format!("{err:#}");
    let segments: Vec<&str> = joined.split(": ").collect();
    // Through the last frame naming the scope — but never the final frame,
    // which is the root cause however it reads. `get_def: //p:b: resolving
    // target `//p:b`: go list: exit status 1` keeps `go list: exit status 1`.
    let last = segments.len().saturating_sub(1);
    let start = segments
        .iter()
        .take(last)
        .rposition(|s| names(s, scope))
        .map_or(0, |i| i + 1);
    let rest = segments.get(start..).unwrap_or_default().join(": ");
    // Plugin errors carry subprocess output; keep its bytes off the terminal.
    let line: String = rest
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    // Cut from the front: a chain reads outermost context first, so the root
    // cause — the part worth a line — is at the end.
    let chars = line.chars().count();
    if chars <= CAUSE_MAX_CHARS {
        return line;
    }
    let tail: String = line.chars().skip(chars - CAUSE_MAX_CHARS).collect();
    format!("…{tail}")
}

/// Whether `frame` names `scope` as a whole token: not `//p:ab` for `//p:a`,
/// and not `//a/b` for `//a`, so a frame naming something longer — a
/// dependency, a path under the package — is kept as part of the cause.
fn names(frame: &str, scope: &str) -> bool {
    let continues = |c: char| c.is_alphanumeric() || "_-./@=,:".contains(c);
    frame.match_indices(scope).any(|(i, _)| {
        // `match_indices` yields char boundaries, so both `get`s succeed.
        let before = frame.get(..i).and_then(|s| s.chars().next_back());
        let after = frame.get(i + scope.len()..).and_then(|s| s.chars().next());
        !before.is_some_and(continues) && !after.is_some_and(continues)
    })
}

/// True when `err` is the walk being cancelled rather than a candidate failing.
///
/// The request token first, then the one cancel rule
/// ([`is_cancelled`](crate::engine::error::is_cancelled): every member a
/// cancel). A cancellation is never a gap — it ends the walk.
pub(crate) fn is_cancellation(rs: &RequestState, err: &anyhow::Error) -> bool {
    rs.ctoken().is_cancelled() || crate::engine::error::is_cancelled(err)
}

/// Which provider a failure came from, carried as typed context so a keep-going
/// walk can group its skips by provider.
///
/// A plugin flattens a host error to a string at the cdylib boundary, so the
/// failing *target* behind a provider's error is not recoverable here — but the
/// engine always knows which provider's `get` or `probe` it was calling, and
/// says so with this.
#[derive(Debug)]
pub struct InProvider {
    pub provider: String,
    /// The frame's message, e.g. ``resolving target `//a:b` ``.
    pub what: String,
    /// The target a `get` was resolving, which `what` names; `None` for a
    /// package probe. A failure record of that target drops the frame: its
    /// header names the address already (STAGE-01).
    pub target: Option<Addr>,
}

impl std::fmt::Display for InProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.what)
    }
}

impl std::error::Error for InProvider {}

/// Context: a package walk was scanning `package` when a file failed to
/// evaluate. Not necessarily the broken file's package: a file the provider
/// read for it (e.g. one a BUILD file loads, or a parent package's) can live
/// anywhere. What a failed
/// selection's record is entered through (a requested target of this
/// package), so the walk need not guess it from the file's directory.
///
/// Data riding the chain, like [`FileEvalFailed`](crate::engine::error::FileEvalFailed):
/// its `Display` is empty and it is [`nest`](hcore::hmemoizer::nest)ed, so
/// the error reads as before.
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

    /// A withdrawn scope leaves the count, the examples and, once its group
    /// is empty, the group; other stages of the same scope stay.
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
    fn the_cause_drops_frames_that_restate_the_scope_and_is_cut() {
        let e = err(&format!("{} the root cause", "x".repeat(400)))
            .context("evaluating BUILD")
            .context("resolving target `//a:b`");
        let line = cause_line(&e, "//a:b");
        assert!(line.ends_with("the root cause"), "{line}");
        assert_eq!(line.chars().count(), CAUSE_MAX_CHARS + 1);
        assert!(line.starts_with('…'));
        assert!(!line.contains("//a:b"), "{line}");

        let multi = err("first line\nsecond line");
        assert_eq!(cause_line(&multi, "//a:b"), "first line");
    }

    /// Only the frame naming the scope itself is dropped: a dependency whose
    /// `get_def` wraps with an unquoted addr ahead of the provider's frame,
    /// and the error comes back through a memoizer cell flattened to one frame.
    #[test]
    fn the_cause_skips_every_frame_naming_the_scope() {
        let e = err("go list: exit status 1")
            .context("resolving target `//p:b`")
            .context("get_def: //p:b");
        // A second waiter on the cell keeps the `Arc` shared, which is when
        // the memoizer hands back its flattening wrapper.
        let arc = Arc::new(e);
        let _other_waiter = Arc::clone(&arc);
        let shared = hcore::hmemoizer::unwrap_arc_err(arc);
        assert_eq!(cause_line(&shared, "//p:b"), "go list: exit status 1");
    }

    /// A package scope keeps a frame naming a path under it, and the root
    /// package keeps a frame naming any package.
    #[test]
    fn the_cause_keeps_frames_naming_something_under_the_scope() {
        let e = err("Parse error")
            .context("evaluating `//a/b/BUILD`")
            .context("probing package `//a`");
        assert_eq!(
            cause_line(&e, "//a"),
            "evaluating `//a/b/BUILD`: Parse error"
        );
        let root = err("Parse error")
            .context("evaluating `//a/BUILD`")
            .context("probing package `//`");
        assert_eq!(
            cause_line(&root, "//"),
            "evaluating `//a/BUILD`: Parse error"
        );
    }

    /// The final frame is the root cause even when it names the scope.
    #[test]
    fn the_cause_never_drops_the_last_frame() {
        let e = err("target //p:b not found");
        assert_eq!(cause_line(&e, "//p:b"), "target //p:b not found");
    }

    /// Only the frame naming the scope itself is dropped: a dependency whose
    /// name starts with the scope's is the cause, not a restatement.
    #[test]
    fn the_cause_keeps_a_frame_naming_a_longer_addr() {
        let e = err("exit status 1")
            .context("building `//p:ab`")
            .context("resolving target `//p:a`");
        assert_eq!(cause_line(&e, "//p:a"), "building `//p:ab`: exit status 1");
    }

    #[test]
    fn the_cause_carries_no_control_bytes() {
        let e = err("\u{1b}[31mred\u{1b}[0m failure");
        assert_eq!(cause_line(&e, "//p:a"), "[31mred[0m failure");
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
