//! Realizing (H3): running every target of a hashed closure that was keyed
//! without having run here, before what was keyed over it runs or hands out
//! files.
//!
//! A cached dependent is found without such a target ever having run on this
//! machine, and its files may only work where it has (a binary linked against
//! a `/nix/store` path). [`ResultMeta::realize`](crate::engine::meta::ResultMeta)
//! says which targets those are.
//!
//! For a `cache.key_on = "inputs"` one nothing is compared afterwards: no key
//! holds its output. For a `cache.remote = "hashout"` one the key holds hashes
//! that were only read, so they are compared with the real ones (I2), each
//! target's own (I4).
//!
//! Never while holding the write lock of the target whose closure it is (I3).

use crate::engine::driver::TargetAddr;
use crate::engine::execrunner_host::names_a_runner;
use crate::engine::meta::matcher_for;
use crate::engine::published_hashes::in_object_order;
use crate::engine::request_state::RequestState;
use crate::engine::{Engine, OutputMatcher, ResultOptions};
use anyhow::Context as _;
use hmodel::htaddr::Addr;
use hplugin::driver::targetdef::UnrunKey;
use hplugin::eresult::ArtifactMeta;
use parking_lot::Mutex;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::hash::BuildHasher as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// A target some key was made over without its having run on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrealized {
    pub addr: Addr,
    /// The target's own key then: what has to have run is the target under
    /// this one.
    pub hashin: Arc<str>,
    /// The output hashes the key made over it holds, read from the object
    /// published under `hashin`, in the object's order. `None` for a
    /// `cache.key_on = "inputs"` target, whose output no key holds.
    pub read: Option<Arc<[ArtifactMeta]>>,
}

/// By address alone: two entries of one target are rare.
impl std::hash::Hash for Unrealized {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.addr.hash(state);
    }
}

/// What realizing a set says of the key made with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a key made with hashes that differ must be made again"]
pub(crate) enum Settled {
    /// Every target of the set ran here, under the key it has in the set, and
    /// made what the key holds.
    Held,
    /// Some target makes something else here. The request moved past the
    /// generation the key was made at: asked again, the key is made with the
    /// real hashes.
    Differs,
}

/// The distinct [`ResultMeta::realize`](crate::engine::meta::ResultMeta) sets
/// of a request, equal ones being one allocation. Allocated by the first
/// target keyed without having run: until then every question costs one atomic
/// load, and no set is ever made.
///
/// Which target adds what is not here but in the
/// [`DepKey`](crate::engine::meta::DepKey) its dependents read their entries
/// from, so a set always belongs to the hashes beside it.
#[derive(Default)]
pub(crate) struct RealizeSets(OnceLock<Mutex<SetsByHash>>);

/// Each set under the sum of its targets' hashes, which no order changes.
type SetsByHash = FxHashMap<u64, Vec<Arc<[Unrealized]>>>;

impl RealizeSets {
    /// Whether every target keyed so far in this request, and everything below
    /// it, had run on this machine.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.get().is_none()
    }

    /// The set of a target whose hashed deps add `deps`.
    pub(crate) fn of_deps<'a>(
        &self,
        deps: impl Iterator<Item = &'a Arc<[Unrealized]>>,
    ) -> Arc<[Unrealized]> {
        let mut seen = FxHashSet::default();
        let below: Vec<&Arc<[Unrealized]>> = deps
            .filter(|set| !set.is_empty() && seen.insert(Arc::as_ptr(set)))
            .collect();
        // A chain of targets over one set shares it rather than copying it.
        match &*below {
            [] => Arc::default(),
            [one] => Arc::clone(one),
            _ => self.share(below.iter().flat_map(|set| set.iter())),
        }
    }

    /// `set` and `own`, what a target whose set is `set` adds when it was
    /// itself keyed without having run.
    pub(crate) fn with(&self, set: &[Unrealized], own: Unrealized) -> Arc<[Unrealized]> {
        self.share(std::iter::once(&own).chain(set))
    }

    /// The one allocation holding exactly `targets`.
    fn share<'a>(&self, targets: impl Iterator<Item = &'a Unrealized>) -> Arc<[Unrealized]> {
        let distinct: FxHashSet<&Unrealized> = targets.collect();
        let hash = distinct.iter().fold(0u64, |sum, target| {
            sum.wrapping_add(FxBuildHasher.hash_one(target))
        });
        let known = |sets: &SetsByHash| {
            let equal = |set: &&Arc<[Unrealized]>| {
                set.len() == distinct.len() && set.iter().all(|target| distinct.contains(target))
            };
            sets.get(&hash)?.iter().find(equal).cloned()
        };
        let sets = self.0.get_or_init(Default::default);
        // Most dependents of the same targets come after the first: they pay
        // for no copy and no order.
        if let Some(shared) = known(&sets.lock()) {
            return shared;
        }
        let mut set: Vec<Unrealized> = distinct.iter().copied().cloned().collect();
        // One order, whichever deps the set came from: by address, then by
        // key and hashes for a target that had two or was read twice.
        set.sort_by_cached_key(|t| {
            let read = t.read.iter().flat_map(|read| read.iter());
            let hashes: Vec<String> = read.map(|m| m.hashout.clone()).collect();
            (t.addr.format(), Arc::clone(&t.hashin), hashes)
        });
        let set: Arc<[Unrealized]> = set.into();
        let mut sets = sets.lock();
        // Another dependent may have made it meanwhile.
        if let Some(shared) = known(&sets) {
            return shared;
        }
        sets.entry(hash).or_default().push(Arc::clone(&set));
        set
    }
}

/// The targets a request realized, and the `"hashout"` ones it keyed a
/// dependent on after finding or running them here, each pinned to what it
/// made. Two rules make a pin say something of a key:
///
/// - *A pin is of the generation current when it is made.* Pins are added, and
///   the generation moves ([`RequestState::outdate`]), only under the lock
///   around this. A target resolved while the generation moved is resolved
///   again, so its key and its hashes are of one generation, and a key asked
///   for at a later one sees every pin of those before.
/// - *A pin speaks of one key of its target.* It answers nothing for a
///   dependent keyed on another one: a target pinned at one generation can
///   have another key at the next, which nothing ran under yet, and a key
///   being made while the generation moves can hold either.
#[derive(Default)]
pub(crate) struct Realized {
    /// From the first pin of a target on, no key of the request is made with
    /// read hashes of it.
    real: FxHashMap<Addr, Real>,
    /// Those said to make something else than what is published for them.
    warned: FxHashSet<Addr>,
    /// Those said to run because no published hashes could be used.
    unpublished: FxHashSet<Addr>,
}

/// What a target made here.
struct Real {
    /// The key it made it under.
    hashin: Arc<str>,
    /// In the order of [`Unrealized::read`].
    hashes: Arc<[ArtifactMeta]>,
}

impl Realized {
    pub(crate) fn contains(&self, addr: &Addr) -> bool {
        self.real.contains_key(addr)
    }

    /// What is known of a key made with `target`: `None` until it is realized
    /// under the key it had.
    fn check(&self, target: &Unrealized) -> Option<Settled> {
        let real = self.real.get(&target.addr)?;
        if real.hashin != target.hashin {
            return None;
        }
        Some(match &target.read {
            Some(read) if *read != real.hashes => Settled::Differs,
            _ => Settled::Held,
        })
    }
}

impl RequestState {
    /// Which generation of keys this request is at: 0 until hashes that were
    /// only read turn out to differ from the real ones, then one more each
    /// time a key made at the current one does ([`outdate`](Self::outdate)).
    /// Keys and results are memoized per generation, lookups and runs per
    /// `(address, hashin)`.
    pub(crate) fn generation(&self) -> u64 {
        self.data.generation.load(Ordering::Acquire)
    }

    /// A key made at `generation` holds hashes that differ from real ones
    /// pinned since: keys asked for from now on are made again. Nothing when
    /// the request is past that generation already, so the dependents that find
    /// one difference move it once.
    ///
    /// `_pins` is this request's, and so held locked: no pin is made while the
    /// generation moves ([`Realized`]).
    fn outdate(&self, _pins: &Realized, generation: u64) {
        // `Release` pairs with the load above, which holds no lock: who reads
        // the new generation sees the pins.
        let _past: Result<u64, u64> = self.data.generation.compare_exchange(
            generation,
            generation + 1,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }

    /// Pin `addr`, resolved at `generation` under `hashin`, to the hashes it
    /// was found or run with, before a dependent is keyed on them. `false` when
    /// the generation moved meanwhile: it is to be resolved again.
    pub(crate) fn pin(
        &self,
        addr: &Addr,
        hashin: &str,
        hashes: &[ArtifactMeta],
        generation: u64,
    ) -> bool {
        let mut done = self.data.realized.lock();
        if self.generation() != generation {
            return false;
        }
        // Once per key, however many dependents ask.
        if done.real.get(addr).is_none_or(|r| &*r.hashin != hashin) {
            let real = Real {
                hashin: hashin.into(),
                hashes: in_object_order(hashes),
            };
            done.real.insert(addr.clone(), real);
        }
        true
    }

    /// Whether this is the first time the request finds no published hashes for
    /// `addr`: they are looked up once per generation, and said to be missing
    /// once.
    pub(crate) fn first_unpublished(&self, addr: &Addr) -> bool {
        self.data.realized.lock().unpublished.insert(addr.clone())
    }

    /// Whether a key made at `generation` with `set` is already known to be
    /// wrong. The request is then past that generation.
    pub(crate) fn is_outdated(&self, set: &[Unrealized], generation: u64) -> bool {
        if set.is_empty() {
            return false;
        }
        let done = self.data.realized.lock();
        let differs = set.iter().any(|t| done.check(t) == Some(Settled::Differs));
        if differs {
            self.outdate(&done, generation);
        }
        differs
    }

    /// Whether some target of `set` has yet to be realized by this request
    /// under the key it has there, or was and its hashes are not the ones `set`
    /// holds. Free for an empty set, which is every set of a workspace whose
    /// targets are all keyed on what they made here.
    pub(crate) fn unrealized(&self, set: &[Unrealized]) -> bool {
        if set.is_empty() {
            return false;
        }
        let done = self.data.realized.lock();
        set.iter().any(|t| done.check(t) != Some(Settled::Held))
    }
}

impl Engine {
    /// Run, or find in the cache, every target of `set` this request has not
    /// realized yet. A remote hit does for a `cache.key_on = "inputs"` target
    /// that shares its files: it says they work on any machine. Each fails under its own address, so it is the one
    /// blamed. A hash-only request runs nothing: a target that is not cached
    /// is its usual `HashUnknownError`.
    ///
    /// Everything that runs a target or hands out files comes through here
    /// first. The one place read hashes meet the real ones. A difference never
    /// fails the build: the key made with `set`, at `generation`, is to be
    /// made again ([`Settled::Differs`]). A hash-only request answers it with
    /// `HashUnknownError`: it settles nothing.
    ///
    /// Resolved on `rs`, whose parent is the target that needs them: they are
    /// in its hashed closure, so the edges close no cycle.
    pub(crate) async fn realize(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: &[Unrealized],
        generation: u64,
    ) -> anyhow::Result<Settled> {
        self.realize_each(rs, set.iter(), generation).await
    }

    /// [`result_for`](Self::result_for) `r`, once every target its key was made
    /// without running has run here and that key stands: for a caller that uses
    /// what it is handed even when that is support files alone.
    /// [`result_addr`](Self::result_addr) realizes the set of a target that
    /// hands out outputs, but takes a read that finds none for a request for
    /// hashes.
    ///
    /// `r` can be a group, whose result merges its members': outputs in it do
    /// not say that a member with support files alone was realized, so what was
    /// handed out is never looked at to skip this.
    ///
    /// No read of it is held while others build. If a `clean` or a GC removes
    /// its entry meanwhile, the second read fails with `RevisionChangedError`:
    /// rare, and the next run works.
    pub(crate) async fn result_settled(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        r: &TargetAddr,
    ) -> anyhow::Result<Arc<crate::engine::result::EResult>> {
        let opts = ResultOptions::default();
        loop {
            let generation = rs.generation();
            let result = Arc::clone(self).result_for(Arc::clone(rs), r, &opts);
            let result = result.await?;
            if rs.data.realize_sets.is_empty() {
                return Ok(result);
            }
            let set = self.staged_realize_set(rs, r).await?;
            // Otherwise the set may be of newer keys than the result.
            let same_keys = rs.generation() == generation;
            if same_keys && !rs.unrealized(&set) {
                return Ok(result);
            }
            drop(result);
            if same_keys {
                // Read again either way: under the same keys or others.
                let (Settled::Held | Settled::Differs) = self.realize(rs, &set, generation).await?;
            }
        }
    }

    /// The targets to realize before what `r` stages is used. A group is read
    /// through the members `r` selects, never through its own key: that needs
    /// every member's, so one `r` leaves out could fail it.
    async fn staged_realize_set(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        r: &TargetAddr,
    ) -> anyhow::Result<Arc<[Unrealized]>> {
        let mut sets = Vec::new();
        let mut todo = vec![r.clone()];
        while let Some(r) = todo.pop() {
            let def = Arc::clone(self)
                .get_def_no_track(Arc::clone(rs), &r.r#ref)
                .await?;
            if !def.target_def.transparent {
                let meta = Arc::clone(self).meta(Arc::clone(rs), &r.r#ref).await?;
                sets.push(meta.realize);
                continue;
            }
            // The members were read already, so the selection holds.
            let members = crate::engine::group_select::select(&def.target_def, &matcher_for(&r))
                .map_err(|_refused| anyhow::anyhow!("select the members of {r}"))?;
            todo.extend(members.iter().map(|m| m.r#ref.clone()));
        }
        // The very set of a target that is no group.
        Ok(rs.data.realize_sets.of_deps(sets.iter()))
    }

    /// [`realize`](Self::realize) for the targets of `set` whose hashes were
    /// read, before those hashes key something kept outside the cache.
    pub(crate) async fn realize_read(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: &[Unrealized],
        generation: u64,
    ) -> anyhow::Result<Settled> {
        let read = set.iter().filter(|target| target.read.is_some());
        self.realize_each(rs, read, generation).await
    }

    async fn realize_each(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: impl Iterator<Item = &Unrealized>,
        generation: u64,
    ) -> anyhow::Result<Settled> {
        let mut todo: Vec<&Unrealized> = Vec::new();
        let known = {
            let done = rs.data.realized.lock();
            let mut known = Settled::Held;
            for target in set {
                match done.check(target) {
                    None => todo.push(target),
                    Some(Settled::Held) => {}
                    Some(Settled::Differs) => known = Settled::Differs,
                }
            }
            known
        };
        // The key is wrong whatever the rest makes, and the next one may not
        // even rest on it.
        if known == Settled::Differs {
            return self.differs(rs, generation);
        }
        let opts = ResultOptions::default();
        let differs = AtomicBool::new(false);
        let runs = todo.into_iter().map(|target| {
            let (engine, rs, opts, differs) = (Arc::clone(self), Arc::clone(rs), &opts, &differs);
            let addr = &target.addr;
            async move {
                // The one place that says why it runs: what needs it can be
                // far above it, over targets that were all cached.
                tracing::debug!(
                    addr = %addr,
                    needed_by = rs.parent().map(tracing::field::display),
                    "resolving a target that dependents were keyed on without running it, \
                     before its files are used"
                );
                engine.refuse_realizing(&rs, addr).await?;
                // Until the generation stands still over it. It ends, as the
                // generation moves at most once per target ever read.
                loop {
                    let current = rs.generation();
                    let result = Arc::clone(&engine)
                        .result_addr(Arc::clone(&rs), addr, OutputMatcher::None, opts)
                        .await?;
                    // Memoized: the result was just found under it, or the
                    // generation moved.
                    let meta = Arc::clone(&engine).meta(Arc::clone(&rs), addr).await?;
                    let hashes = in_object_order(&result.artifacts_meta);
                    let mut done = rs.data.realized.lock();
                    if rs.generation() != current {
                        continue;
                    }
                    let real = Real {
                        hashin: meta.hashin.into(),
                        hashes: Arc::clone(&hashes),
                    };
                    done.real.insert(addr.clone(), real);
                    let settled = done.check(target);
                    // Not when it has another key by now, over a target below
                    // it that differs: what was published under the one it had
                    // was then not shown wrong.
                    if settled == Some(Settled::Differs)
                        && let Some(read) = &target.read
                        && !rs.hash_only()
                        && done.warned.insert(addr.clone())
                    {
                        warn_published_differ(addr, read, &hashes);
                    }
                    // That other key is reason enough to make the dependent's
                    // again.
                    if settled != Some(Settled::Held) {
                        differs.store(true, Ordering::Relaxed);
                    }
                    return Ok(());
                }
            }
        });
        let ran = crate::engine::fanout::join_all_failable(runs, rs.fail_fast()).await;
        // A target that failed is no answer for a key that is wrong anyway:
        // the next one may not rest on it, and fails with it again if it does.
        // Under `--fail-fast` the failure ends the request.
        if differs.load(Ordering::Relaxed) && (ran.is_ok() || !rs.fail_fast()) {
            return self.differs(rs, generation);
        }
        ran?;
        Ok(Settled::Held)
    }

    /// The backstop of H3, for a run that has what it stages: `hashin`, which
    /// it is stored under, is still the key of `addr`. Each staged dep was held
    /// to the entries it has now, not to the ones `hashin` was made with, and
    /// a dep keyed on its own key to no content at all. Asks nothing in a
    /// request where every target was keyed on what it made here.
    pub(crate) async fn check_runs_under_its_key(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<()> {
        if rs.data.realize_sets.is_empty() {
            return Ok(());
        }
        // Memoized, unless the generation moved since.
        let now = Arc::clone(self)
            .meta(Arc::clone(rs), addr)
            .await
            .with_context(|| format!("{addr}: key it again before it runs"))?
            .hashin;
        anyhow::ensure!(
            now == hashin,
            "{addr}: about to run under the cache key {hashin}, but what it reads makes its key \
             {now}. This is a heph bug; please report it with the output of \
             `heph inspect hashin {addr}`",
        );
        Ok(())
    }

    /// A key made at `generation` is wrong. The target asking, whose key it
    /// is, is what a hash-only request says it does not know.
    fn differs(&self, rs: &RequestState, generation: u64) -> anyhow::Result<Settled> {
        if rs.hash_only()
            && let Some(addr) = rs.parent()
        {
            return Err(crate::engine::error::HashUnknownError { addr: addr.clone() }.into());
        }
        rs.outdate(&rs.data.realized.lock(), generation);
        Ok(Settled::Differs)
    }

    /// [`refuse_unhashed_runner_env`](Self::refuse_unhashed_runner_env) for a
    /// target about to be realized, blamed on it. Its run asks too, but a
    /// cache hit has none, and the entry can be older than the target's mode.
    async fn refuse_realizing(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<()> {
        // Memoized: the target was keyed.
        let def = Arc::clone(self)
            .get_def_no_track(Arc::clone(rs), addr)
            .await
            .with_context(|| format!("{addr}: read its definition"))?;
        if !names_a_runner(&def.target_def) {
            return Ok(());
        }
        // The edge `result_addr` is about to commit, then its state.
        rs.track_dep(addr).map_err(anyhow::Error::new)?;
        let own = rs.for_build(addr.clone(), self.has_credentialed_cache());
        match self.refuse_unhashed_runner_env(&own, &def.target_def).await {
            Ok(()) => Ok(()),
            Err(e) => Err(self.fail_unscoped(&own, addr, e, false).await),
        }
    }
}

/// `addr` made `real` here, not the `read` hashes published for the same key.
fn warn_published_differ(addr: &Addr, read: &[ArtifactMeta], real: &[ArtifactMeta]) {
    let changed: Vec<String> = crate::engine::key_record::changed_groups(read, real)
        .iter()
        .map(|(group, kind)| format!("{}|{group}", kind.name()))
        .collect();
    tracing::warn!(
        addr = %addr,
        changed = %changed.join(", "),
        "its output here differs from the output hashes published for it. The build goes on: its \
         dependents are looked up again under the output made here. If the published hashes are \
         stale, run `heph run --force {addr}` where the remote cache can be written. If this \
         machine differs from the others (another version of a tool, say), align it. If the \
         output always varies, set {} on the target",
        UnrunKey::PublishedHashout.way_out()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::request_state::AddrKey;
    use enclose::enclose;
    use hbuiltins::pluginstatictarget;
    use hcore::fsutil::TempDir;
    use hcore::htvalue::Value;
    use std::collections::HashMap;
    use std::time::Duration;

    /// `//pkg:<name>`, whose key holds `hash_deps`.
    fn target(
        name: &str,
        run: String,
        cache: (&str, Value),
        hash_deps: &[&str],
    ) -> pluginstatictarget::Target {
        let deps = hash_deps.iter().map(|d| Value::String((*d).to_string()));
        pluginstatictarget::Target {
            addr: format!("//pkg:{name}"),
            driver: "bash".to_string(),
            run: Some(run),
            out: HashMap::from([(String::new(), vec!["o.txt".to_string()])]),
            cache: Some(Value::Map(HashMap::from([(cache.0.to_string(), cache.1)]))),
            raw_config: HashMap::from([("hash_deps".to_string(), Value::List(deps.collect()))]),
            ..Default::default()
        }
    }

    fn hashin() -> (&'static str, Value) {
        ("key_on", Value::String("inputs".to_string()))
    }

    fn engine(
        home: &TempDir,
        targets: Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<Arc<Engine>> {
        let mut engine = Engine::new(Config::for_tests(home.path()))?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok(Arc::new(engine))
    }

    /// One allocation per set, whatever order its targets come in; and two sets
    /// over the same addresses, which hash alike, stay two when a key differs.
    #[test]
    fn equal_sets_are_one_and_like_ones_are_not() -> anyhow::Result<()> {
        let of = |name: &str, hashin: &str| -> anyhow::Result<Unrealized> {
            Ok(Unrealized {
                addr: hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?,
                hashin: hashin.into(),
                read: None,
            })
        };
        let (a, b, moved) = (of("a", "1")?, of("b", "1")?, of("b", "2")?);
        let sets = RealizeSets::default();
        let ab = sets.share([&a, &b].into_iter());
        assert!(Arc::ptr_eq(&ab, &sets.share([&b, &a, &b].into_iter())));
        assert_eq!(&*ab, [a.clone(), b.clone()]);
        let other = sets.share([&a, &moved].into_iter());
        assert_eq!(&*other, [a.clone(), moved.clone()]);
        assert_eq!(&*sets.share([&a].into_iter()), std::slice::from_ref(&a));
        // `b` twice, under two keys: neither set above holds both.
        assert_eq!(sets.share([&moved, &b, &a].into_iter()).len(), 3);
        assert!(Arc::ptr_eq(&ab, &sets.share([&a, &b].into_iter())));
        Ok(())
    }

    /// What dependents read of an "inputs" target is made once per request:
    /// its entries, and the sets they inherit, equal ones being one
    /// allocation. A target over none of them records nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn dependents_share_what_they_are_keyed_on() -> anyhow::Result<()> {
        let home = hcore::fsutil::tempdir()?;
        let plain = |name, deps: &[&str]| {
            let run = format!("echo {name} > $OUT");
            target(name, run, ("enabled", Value::Bool(true)), deps)
        };
        let pinned = |name, deps: &[&str]| {
            let run = format!("echo {name} > $OUT");
            target(name, run, hashin(), deps)
        };
        let engine = engine(
            &home,
            vec![
                pinned("hp", &[]),
                pinned("hp2", &[]),
                pinned("over_hp", &["//pkg:hp"]),
                plain("a", &["//pkg:hp", "//pkg:hp2"]),
                plain("b", &["//pkg:hp2", "//pkg:hp"]),
                plain("top", &["//pkg:a", "//pkg:b"]),
                plain("above", &["//pkg:over_hp"]),
                plain("none", &[]),
                plain("over_none", &["//pkg:none"]),
            ],
        )?;
        let rs = engine.new_state();
        let meta = |name: &str| {
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"));
            enclose!((engine, rs) async move { engine.meta(rs, &addr?).await })
        };

        assert!(meta("over_none").await?.realize.is_empty());
        assert!(rs.data.realize_sets.is_empty(), "a plain target recorded");

        let names = |set: &[Unrealized]| set.iter().map(|t| t.addr.format()).collect::<Vec<_>>();
        let top = meta("top").await?.realize;
        assert_eq!(names(&top), ["//pkg:hp", "//pkg:hp2"]);
        for name in ["a", "b"] {
            assert!(Arc::ptr_eq(&top, &meta(name).await?.realize), "{name}");
        }
        // Itself, and what is below it.
        let above = meta("above").await?.realize;
        assert_eq!(names(&above), ["//pkg:hp", "//pkg:over_hp"]);
        assert_eq!(names(&meta("over_hp").await?.realize), ["//pkg:hp"]);

        let hp = hmodel::htaddr::parse_addr("//pkg:hp")?;
        let def = Arc::clone(&engine).get_def(rs.clone(), &hp).await?;
        let key = || Arc::clone(&engine).dep_key(rs.clone(), &def.target_def);
        let (first, second) = (key().await?.entries, key().await?.entries);
        assert!(Arc::ptr_eq(&first, &second), "the entries were made twice");
        Ok(())
    }

    /// H3: a cached target of support files alone, asked for with no output,
    /// realizes nothing until its bytes turn out to be gone. It is then built
    /// again, and what it was keyed over runs first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_whose_support_file_is_gone_realizes_then_rebuilds() -> anyhow::Result<()> {
        let (store, home) = (hcore::fsutil::tempdir()?, hcore::fsutil::tempdir()?);
        let path = store.path().join("path");
        let at = path.display();
        let hp = target("hp", format!("touch {at}; echo hp > $OUT"), hashin(), &[]);
        let mut support = target(
            "s",
            format!("test -e {at} || exit 7; echo s > s.txt"),
            ("enabled", Value::Bool(true)),
            &["//pkg:hp"],
        );
        support.out = HashMap::new();
        let files = Value::List(vec![Value::String("s.txt".to_string())]);
        support
            .raw_config
            .insert("support_files".to_string(), files);
        let engine = engine(&home, vec![hp, support])?;
        let resolve = |name: &str| {
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"));
            enclose!((engine) async move {
                let (addr, rs, opts) = (addr?, engine.new_state(), ResultOptions::default());
                let run = engine.result_addr(rs, &addr, OutputMatcher::None, &opts);
                run.await.map(drop)
            })
        };
        // Drops the files of `name`'s entry, and with `whole` the entry.
        let lose = |name: &str, whole: bool| {
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"));
            enclose!((engine) async move {
                let (addr, rs) = (addr?, engine.new_state());
                let hashin = Arc::clone(&engine).meta(rs.clone(), &addr).await?.hashin;
                let manifest = engine
                    .read_manifest_blocking(rs.ctoken(), &addr, &hashin)
                    .await?
                    .context("no entry")?;
                let mut names: Vec<_> = manifest.artifacts.iter().map(|a| a.name.as_str()).collect();
                if whole {
                    names.push(crate::engine::local_cache::MANIFEST_V3);
                }
                engine.local_cache.delete_all(&addr, &hashin, &names)
            })
        };

        resolve("s").await?;
        lose("hp", true).await?;
        std::fs::remove_file(&path)?;
        resolve("s").await?;
        assert!(!path.exists(), "a hit that hands out no file ran `hp`");

        lose("s", false).await?;
        resolve("s").await?;
        assert!(path.exists(), "`s` was built without `hp`");

        // A provider reads what it asked for, support files alone included.
        lose("hp", true).await?;
        std::fs::remove_file(&path)?;
        let asked = crate::engine::result::EngineProviderExecutor::new(
            Arc::downgrade(&engine),
            engine.new_state(),
        );
        let s = hmodel::htaddr::parse_addr("//pkg:s")?;
        let read = hplugin::provider::ProviderExecutor::result(&asked, &s).await?;
        assert_eq!(read.support_artifacts.len(), 1);
        assert!(path.exists(), "`s` was handed out without `hp`");
        Ok(())
    }

    /// `//pkg:c`, whose key holds `//pkg:hp` (`hash_deps`, so its run stages
    /// nothing of it), on an engine of its own. A run of `hp` says it started,
    /// then waits for [`Gated::release`].
    struct Gated {
        engine: Arc<Engine>,
        store: TempDir,
        _home: TempDir,
    }

    impl Gated {
        fn new(consumer_cached: bool) -> anyhow::Result<Self> {
            let (store, home) = (hcore::fsutil::tempdir()?, hcore::fsutil::tempdir()?);
            let dir = store.path().display();
            let hp = target(
                "hp",
                format!(
                    "touch {dir}/started; while [ ! -e {dir}/go ]; do sleep 0.05; done; echo hp > $OUT"
                ),
                hashin(),
                &[],
            );
            let consumer = target(
                "c",
                "echo c > $OUT".to_string(),
                ("enabled", Value::Bool(consumer_cached)),
                &["//pkg:hp"],
            );
            Ok(Self {
                engine: engine(&home, vec![hp, consumer])?,
                store,
                _home: home,
            })
        }

        async fn started(&self) -> anyhow::Result<()> {
            let started = self.store.path().join("started");
            tokio::time::timeout(Duration::from_secs(30), async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("`hp` never ran")
        }

        fn release(&self) -> anyhow::Result<()> {
            std::fs::write(self.store.path().join("go"), b"").context("releasing `hp`")
        }
    }

    /// I3: the consumer's write lock is free while the "inputs" target it was
    /// keyed over runs for it, whether the consumer is about to run on a miss
    /// or runs whatever the cache holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn realizing_leaves_the_consumers_write_lock_free() -> anyhow::Result<()> {
        for (case, cached, force) in [
            ("miss", true, false),
            ("forced", true, true),
            ("uncached", false, false),
        ] {
            let gated = Gated::new(cached)?;
            let engine = &gated.engine;
            let addr = hmodel::htaddr::parse_addr("//pkg:c")?;
            let meta = Arc::clone(engine).meta(engine.new_state(), &addr).await?;
            let opts = ResultOptions {
                force,
                ..Default::default()
            };
            let run = tokio::spawn(enclose!((engine, addr) async move {
                let rs = engine.new_state();
                let res = engine.result_addr(rs, &addr, OutputMatcher::None, &opts).await;
                res.map(drop)
            }));
            let started = gated.started().await;
            let free = engine.result_lock().try_write(&addr, &meta.hashin);
            // Before any assertion, or a failure leaves `hp` waiting.
            gated.release()?;
            started.context(case)?;
            assert!(free?.is_some(), "{case}: the consumer's lock was held");
            tokio::time::timeout(Duration::from_secs(60), run)
                .await
                .context(case)???;
        }
        Ok(())
    }

    /// Targets over `"hashout"` ones, each writing what the file of its name
    /// in `dir` holds, once it is there. A test makes one process or machine after another out
    /// of it: what is published, what is cached and what a run makes now are
    /// set apart. A run adds the target's name to `dir/runs`.
    struct Published {
        engine: Arc<Engine>,
        dir: TempDir,
        home: TempDir,
    }

    impl Published {
        /// `a` and `e` publish their hashes, and `b`, over `a`. `h`, over `a`
        /// too, is an `"inputs"` one, `g` is copied into the tree and `i` writes
        /// a file of it in place. `all` is a group of `b`. The rest are `consumers`, cached or not, each
        /// over its deps.
        fn new(consumers: &[(&str, bool, &[&str])]) -> anyhow::Result<Self> {
            let (dir, home) = (hcore::fsutil::tempdir()?, hcore::fsutil::tempdir()?);
            let run = |name: &str| {
                let dir = dir.path().display();
                format!(
                    "echo {name} >> {dir}/runs; while [ ! -e {dir}/{name} ]; do sleep 0.05; done; \
                     cat {dir}/{name} > $OUT"
                )
            };
            let hashout = || ("remote", Value::String("hashout".to_string()));
            let cached = ("enabled", Value::Bool(true));
            let mut generated = target("g", run("g"), cached, &["//pkg:a"]);
            generated.codegen = Some("copy".to_string());
            let mut rewritten = target("i", run("i"), ("enabled", Value::Bool(true)), &["//pkg:a"]);
            rewritten.codegen = Some("in_place".to_string());
            rewritten.out = HashMap::from([(String::new(), vec!["i.txt".to_string()])]);
            let mut targets = vec![
                generated,
                rewritten,
                target("a", run("a"), hashout(), &[]),
                target("e", run("e"), hashout(), &[]),
                target("b", run("b"), hashout(), &["//pkg:a"]),
                target("h", run("h"), hashin(), &["//pkg:a"]),
                pluginstatictarget::Target {
                    addr: "//pkg:all".to_string(),
                    driver: hbuiltins::plugingroup::DRIVER_NAME.to_string(),
                    raw_config: HashMap::from([(
                        "deps".to_string(),
                        Value::List(vec![Value::String("//pkg:b".to_string())]),
                    )]),
                    ..Default::default()
                },
            ];
            for (name, cached, deps) in consumers {
                let cache = ("enabled", Value::Bool(*cached));
                targets.push(target(name, run(name), cache, deps));
                std::fs::write(dir.path().join(name), name)?;
            }
            Ok(Self {
                engine: engine(&home, targets)?,
                dir,
                home,
            })
        }

        /// What a run of `name` makes from now on.
        fn makes(&self, name: &str, value: &str) -> anyhow::Result<()> {
            std::fs::write(self.dir.path().join(name), value).context("setting a value")
        }

        fn runs(&self, name: &str) -> usize {
            let runs = std::fs::read_to_string(self.dir.path().join("runs")).unwrap_or_default();
            runs.lines().filter(|ran| *ran == name).count()
        }

        async fn resolve(&self, rs: &Arc<RequestState>, name: &str) -> anyhow::Result<()> {
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?;
            let opts = ResultOptions::default();
            let run = Arc::clone(&self.engine).result_addr(
                Arc::clone(rs),
                &addr,
                OutputMatcher::None,
                &opts,
            );
            let run = tokio::time::timeout(Duration::from_secs(60), run);
            run.await
                .with_context(|| format!("{name} hangs"))?
                .map(drop)
        }

        /// `name` resolved by a request of its own, which has ended with what
        /// it left behind: it removes a target's earlier revision once it is
        /// over, and with it what a test published there meanwhile.
        async fn alone(&self, name: &str) -> anyhow::Result<()> {
            let rs = self.engine.new_state();
            let left = rs.bg_pending();
            let res = self.resolve(&rs, name).await;
            drop(rs);
            tokio::time::timeout(Duration::from_secs(30), async {
                while left.load(std::sync::atomic::Ordering::Acquire) > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("the request leaves work behind")?;
            res
        }

        async fn meta(
            &self,
            rs: &Arc<RequestState>,
            name: &str,
        ) -> anyhow::Result<crate::engine::meta::ResultMeta> {
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?;
            Arc::clone(&self.engine).meta(Arc::clone(rs), &addr).await
        }

        /// The local entry of `name` under the key it has now is gone, and
        /// what was published for it stays.
        async fn forget(&self, name: &str) -> anyhow::Result<()> {
            self.lose(name, true).await
        }

        /// The files of that entry are gone, and with `whole` the entry.
        async fn lose(&self, name: &str, whole: bool) -> anyhow::Result<()> {
            let rs = self.engine.new_state();
            let hashin = self.meta(&rs, name).await?.hashin;
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?;
            let manifest = self
                .engine
                .read_manifest_blocking(rs.ctoken(), &addr, &hashin)
                .await?
                .context("no entry")?;
            let mut names: Vec<_> = manifest.artifacts.iter().map(|a| a.name.as_str()).collect();
            if whole {
                names.push(crate::engine::local_cache::MANIFEST_V3);
            }
            self.engine.local_cache.delete_all(&addr, &hashin, &names)
        }

        /// `value` is published for `name`, whose key has only real hashes in
        /// it, and no local entry has it. A run makes `now`.
        async fn publish(&self, name: &str, value: &str, now: &str) -> anyhow::Result<()> {
            self.makes(name, value)?;
            self.alone(name).await?;
            self.forget(name).await?;
            self.makes(name, now)
        }

        /// The published object of `name` under the key it has now, and that key.
        async fn object(&self, name: &str) -> anyhow::Result<(String, Vec<u8>)> {
            let hashin = self.meta(&self.engine.new_state(), name).await?.hashin;
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?;
            let object = crate::engine::published_hashes::HASHES_V1;
            let mut read = self.engine.local_cache.reader(&addr, &hashin, object)?;
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut read.reader, &mut bytes)?;
            Ok((hashin, bytes))
        }

        fn put_object(&self, name: &str, object: &(String, Vec<u8>)) -> anyhow::Result<()> {
            let (hashin, bytes) = object;
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?;
            let object = crate::engine::published_hashes::HASHES_V1;
            let mut write = self.engine.local_cache.writer(&addr, hashin, object)?;
            std::io::Write::write_all(&mut write, bytes)?;
            write.commit().context("commit")
        }

        /// The revision of `name` under `hashin`, held as by a process that
        /// writes it: nobody reads it until this is dropped. The target's
        /// other revisions are free.
        async fn hold(
            &self,
            name: &str,
            hashin: &str,
        ) -> anyhow::Result<crate::engine::result_lock::RevisionWriteGuard> {
            let addr = hmodel::htaddr::parse_addr(&format!("//pkg:{name}"))?;
            let (rs, lock) = (self.engine.new_state(), self.engine.result_lock());
            let target = lock.lock_target(&addr, rs.ctoken()).await?;
            lock.try_write_revision(&target, &addr, hashin)?
                .context("the revision is in use")
        }
    }

    /// `b` is published over the `a` that is published and over the one a run
    /// makes, "one" each time, and makes "two" now. A request that keyed `c1`
    /// and `b` over the first, where `b` is cached; asking for `x` shows it
    /// that `a` differs. `c2` is not keyed yet.
    async fn published_alike() -> anyhow::Result<(Published, Arc<RequestState>)> {
        let p = Published::new(&[
            ("x", false, &["//pkg:a"]),
            ("c1", true, &["//pkg:b"]),
            ("c2", true, &["//pkg:b"]),
        ])?;
        p.makes("a", "new")?;
        p.publish("b", "one", "one").await?;
        let over_new = p.object("b").await?;
        p.forget("a").await?;
        p.makes("a", "old")?;
        p.publish("b", "one", "one").await?;
        p.forget("a").await?;
        p.makes("a", "new")?;

        let rs = p.engine.new_state();
        let read = p.meta(&rs, "c1").await?.realize;
        assert_eq!(read.len(), 2, "want `a` and `b` read: {read:?}");
        p.meta(&rs, "b").await?;
        // Another process builds `b` where `a` is as published.
        p.makes("a", "old")?;
        p.alone("b").await?;
        p.forget("a").await?;
        p.makes("a", "new")?;
        p.makes("b", "two")?;
        // Gone with the revision, which only the last one of is kept.
        p.put_object("b", &over_new)?;
        Ok((p, rs))
    }

    /// `c2`, which `rs` keyed under `unconfirmed`, ran once, and under another
    /// key: `b` does not make what was published for it.
    async fn assert_c2_keyed_again(p: &Published, unconfirmed: &str) -> anyhow::Result<()> {
        let confirmed = p.meta(&p.engine.new_state(), "c2").await?.hashin;
        assert_ne!(unconfirmed, confirmed, "`b` makes what was published");
        p.alone("c2").await?;
        assert_eq!(p.runs("c2"), 1, "it was stored under a key never confirmed");
        Ok(())
    }

    /// I2: what was found of `b` before the generation moved is not pinned
    /// after. It says nothing of the key `b` has then, which `c2` was keyed on
    /// reading, with equal hashes, before the pin could stop it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_result_found_before_the_generation_moved_is_not_pinned() -> anyhow::Result<()> {
        let (p, rs) = published_alike().await?;
        let b = hmodel::htaddr::parse_addr("//pkg:b")?;
        let set = p.meta(&rs, "c1").await?.realize;
        let set: Vec<_> = set.iter().filter(|t| t.addr == b).cloned().collect();
        let held = p.hold("b", &p.meta(&rs, "b").await?.hashin).await?;

        let c1 = rs.with_parent(hmodel::htaddr::parse_addr("//pkg:c1")?);
        let mut pin = Box::pin(p.engine.realize(&c1, &set, rs.generation()));
        let waits = tokio::time::timeout(Duration::from_millis(300), &mut pin).await;
        assert!(waits.is_err(), "`b` is held");
        drop(held);
        // Found, by the cell's own task. `pin` learns of it when next polled.
        let cell = (AddrKey(b), OutputMatcher::None, false, rs.generation());
        tokio::time::timeout(Duration::from_secs(30), async {
            while rs.data.mem_result.peek(&cell).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("`b` was not looked up under the first key")?;

        p.resolve(&rs, "x").await?;
        assert_eq!(rs.generation(), 1);
        let c2 = p.meta(&rs, "c2").await?;
        assert_eq!(c2.realize.len(), 1, "want `b` read again");
        assert_eq!(pin.await?, Settled::Differs);
        p.resolve(&rs, "c2").await?;
        assert_c2_keyed_again(&p, &c2.hashin).await
    }

    /// H3: what has to have run is a target under the key a dependent holds.
    /// `h` is cached under the key it has over `a`'s published hashes and is
    /// realized under it, before those turn out wrong and give it another.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hashin_target_runs_under_the_key_it_gets() -> anyhow::Result<()> {
        let p = Published::new(&[("m", true, &["//pkg:h"])])?;
        p.makes("h", "h")?;
        p.makes("a", "old")?;
        p.alone("h").await?;
        p.forget("a").await?;
        // `a` runs until its value is there: `h` is realized first.
        std::fs::remove_file(p.dir.path().join("a"))?;
        let rs = p.engine.new_state();
        let differs = async {
            while p.runs("a") < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            p.makes("a", "new")
        };
        let (m, differs) = tokio::join!(p.resolve(&rs, "m"), differs);
        differs?;
        m?;
        assert_eq!((p.runs("a"), p.runs("h"), p.runs("m")), (2, 2, 1));
        Ok(())
    }

    /// I2: what a target makes counts for the key it was made under. `b` is
    /// found under the key it has over `a`'s published hashes, and that is
    /// still going on when the request learns those are wrong and reads what
    /// is published for `b` under its real key: equal, though `b` makes
    /// something else there now. `c2`, keyed on that, must not run on it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_result_under_an_earlier_key_confirms_no_later_one() -> anyhow::Result<()> {
        let (p, rs) = published_alike().await?;
        let held = p.hold("b", &p.meta(&rs, "b").await?.hashin).await?;
        let c1 = async {
            let res = p.resolve(&rs, "c1").await;
            res.context("c1")
        };
        let c2 = async {
            // `c1` waits for `b`, whose key over the old `a` it asked for.
            tokio::time::sleep(Duration::from_millis(300)).await;
            p.resolve(&rs, "x").await?;
            let meta = p.meta(&rs, "c2").await?;
            assert!(!meta.realize.is_empty(), "want `b` read again");
            drop(held);
            tokio::time::sleep(Duration::from_millis(200)).await;
            p.resolve(&rs, "c2").await.context("c2")?;
            anyhow::Ok(meta.hashin)
        };
        let (c1, unconfirmed) = tokio::join!(c1, c2);
        c1?;
        assert_c2_keyed_again(&p, &unconfirmed?).await
    }

    /// One cache outcome per target, also when its lookup under a wrong key
    /// ends after the one under the right key.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_hit_under_an_earlier_key_is_no_outcome() -> anyhow::Result<()> {
        use crate::engine::event::BuildEventKind as K;
        let p = Published::new(&[("x", false, &["//pkg:a"]), ("m", true, &["//pkg:a"])])?;
        p.makes("a", "old")?;
        p.alone("m").await?;
        p.forget("a").await?;
        p.makes("a", "new")?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = p.engine.new_state_with_events(true, Some(tx));
        let held = p.hold("m", &p.meta(&rs, "m").await?.hashin).await?;
        let late = p.resolve(&rs, "m");
        let first = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            p.resolve(&rs, "x").await?;
            p.resolve(&rs, "m").await?;
            drop(held);
            anyhow::Ok(())
        };
        let (late, first) = tokio::join!(late, first);
        late?;
        first?;
        assert_eq!(p.runs("m"), 2);
        let mut seen = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event.kind {
                K::CacheOutcome { addr, outcome, .. } if addr == "//pkg:m" => {
                    seen.push(format!("{outcome:?}"));
                }
                K::CacheHitRebuilt { addr, .. } if addr == "//pkg:m" => {
                    seen.push("Rebuilt".to_owned());
                }
                _ => {}
            }
        }
        assert_eq!(seen, ["Miss"]);
        Ok(())
    }

    /// Nor does such a late hit write its files over those of the right key.
    /// Stopped twice: its key is known to be wrong by then, and the target's
    /// files are at the turn of another.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_hit_under_an_earlier_key_writes_nothing_back() -> anyhow::Result<()> {
        let p = Published::new(&[("x", false, &["//pkg:a"])])?;
        p.makes("a", "old")?;
        p.makes("g", "over old")?;
        p.alone("g").await?;
        p.forget("a").await?;
        p.makes("a", "new")?;
        p.makes("g", "over new")?;

        let rs = p.engine.new_state();
        let held = p.hold("g", &p.meta(&rs, "g").await?.hashin).await?;
        let late = p.resolve(&rs, "g");
        let first = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            p.resolve(&rs, "x").await?;
            p.resolve(&rs, "g").await?;
            drop(held);
            anyhow::Ok(())
        };
        let (late, first) = tokio::join!(late, first);
        late?;
        first?;
        assert_eq!(p.runs("g"), 2);
        let written = std::fs::read_to_string(p.home.path().join("pkg/o.txt"))?;
        assert_eq!(written, "over new");
        Ok(())
    }

    /// A tree that holds the files of a key by then known to be wrong is not
    /// up to date: an `in_place` target writes those of the right one, and a
    /// frozen run says that they differ.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_hit_under_an_earlier_key_settles_no_tree() -> anyhow::Result<()> {
        for frozen in [false, true] {
            let p = Published::new(&[("x", false, &["//pkg:a"])])?;
            p.makes("a", "old")?;
            p.makes("i", "over old")?;
            p.alone("i").await?;
            p.forget("a").await?;
            p.makes("a", "new")?;
            p.makes("i", "over new")?;

            let rs = p.engine.new_state();
            let held = p.hold("i", &p.meta(&rs, "i").await?.hashin).await?;
            let addr = hmodel::htaddr::parse_addr("//pkg:i")?;
            let x = hmodel::htaddr::parse_addr("//pkg:x")?;
            let opts = ResultOptions {
                frozen,
                ..Default::default()
            };
            let resolve = |addr| {
                let (engine, rs) = (Arc::clone(&p.engine), Arc::clone(&rs));
                engine.result_addr(rs, addr, OutputMatcher::None, &opts)
            };
            let late = resolve(&addr);
            let first = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                // As one command does: a request is frozen or not as a whole.
                resolve(&x).await?;
                drop(held);
                anyhow::Ok(())
            };
            let both = async { tokio::join!(late, first) };
            let (late, first) = tokio::time::timeout(Duration::from_secs(60), both).await?;
            first?;
            assert_eq!(late.is_err(), frozen, "frozen={frozen}");
            assert_eq!(p.runs("i"), 2, "frozen={frozen}");
            let written = std::fs::read_to_string(p.home.path().join("pkg/i.txt"))?;
            let want = if frozen { "over old" } else { "over new" };
            assert_eq!(written, want, "frozen={frozen}");
        }
        Ok(())
    }

    /// D8: the files in the tree are those of the last key a target gets. A
    /// write-back under an earlier one that is under way is waited for, and one
    /// that has not started by then never does.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_earlier_write_back_never_lands_on_a_later_one() -> anyhow::Result<()> {
        use crate::engine::result::codegen_turn;
        let p = Published::new(&[])?;
        let rs = p.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;
        let cell = |turn| (AddrKey(addr.clone()), turn);
        let writes = &rs.data.mem_codegen_tree;

        assert_eq!(codegen_turn(&rs, &addr, "a", 0).await, Some(0));
        let (go, gate) = tokio::sync::oneshot::channel::<()>();
        let first = writes.once(cell(0), || async move {
            gate.await.context("the gate is gone")?;
            Ok(())
        });
        let second = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut turn = Box::pin(codegen_turn(&rs, &addr, "b", 1));
            let waits = tokio::time::timeout(Duration::from_millis(200), &mut turn).await;
            go.send(()).ok().context("nobody writes")?;
            assert!(waits.is_err(), "it does not wait for the first");
            anyhow::Ok(turn.await)
        };
        let (first, second) = tokio::join!(first, second);
        first.map_err(hcore::hmemoizer::unwrap_arc_err)?;
        assert_eq!(second?, Some(1));

        // The key of an earlier generation, late; then the same key, but the
        // target got back to it. "b" is not written yet.
        assert_eq!(codegen_turn(&rs, &addr, "a", 0).await, None);
        assert_eq!(codegen_turn(&rs, &addr, "a", 2).await, Some(2));
        let late = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let write = enclose!((late) move || async move {
            late.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        writes
            .once(cell(1), write)
            .await
            .map_err(hcore::hmemoizer::unwrap_arc_err)?;
        assert!(!late.load(std::sync::atomic::Ordering::SeqCst));

        // One turn while the key stays, whatever the generation.
        assert_eq!(codegen_turn(&rs, &addr, "a", 3).await, Some(2));
        assert_eq!(codegen_turn(&rs, &addr, "a", 0).await, Some(2));
        Ok(())
    }

    /// What a `${runtime_read://…}` of `r` gives a consumer.
    async fn runtime_read(p: &Published, r: &str) -> anyhow::Result<String> {
        use crate::engine::deferred::{DeferredRef, Producer, RUNTIME_READ};
        let consumer = hmodel::htaddr::parse_addr("//pkg:reader")?;
        let addr = hplugin::driver::TargetAddr::parse(r, &consumer.package)?;
        let refs = [DeferredRef {
            raw: format!("${{runtime_read:{r}}}"),
            producers: vec![Producer {
                kind: RUNTIME_READ,
                addr: addr.clone(),
            }],
            runtime: Vec::new(),
            path: "run".to_string(),
        }];
        let rs = p.engine.new_state().with_parent(consumer.clone());
        let read = p.engine.deferred_values(&rs, &refs, &consumer);
        let mut values = tokio::time::timeout(Duration::from_secs(60), read)
            .await
            .with_context(|| format!("reading {r} hangs"))??;
        let value = values.remove(&addr.to_string());
        Ok(value.context("no value")?.trim().to_string())
    }

    /// A value read is kept on the engine, past the request that read it, so
    /// never under a key made from hashes that turned out wrong: `b` has that
    /// very key in a later request, where `a` does make what is published.
    /// Through a group, whose reads are kept under its members' keys, too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_value_is_not_kept_under_a_key_that_did_not_stand() -> anyhow::Result<()> {
        for producer in ["//pkg:b", "//pkg:all"] {
            let p = Published::new(&[])?;
            p.publish("a", "old", "new").await?;
            p.makes("b", "over new")?;
            assert_eq!(
                runtime_read(&p, producer).await?,
                "over new",
                "{producer}: the first request"
            );
            p.forget("a").await?;
            // Its real hashes, so the later request reads no other.
            p.makes("a", "old")?;
            p.alone("a").await?;
            p.makes("b", "over old")?;
            assert_eq!(
                runtime_read(&p, producer).await?,
                "over old",
                "{producer}: the later request"
            );
        }
        Ok(())
    }

    /// Nor is a kept value handed out on a key nobody checked: `b` was read
    /// under the key it has over what is published for `a`, which makes
    /// something else by now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_kept_value_is_not_served_on_a_key_only_read() -> anyhow::Result<()> {
        for producer in ["//pkg:b", "//pkg:all"] {
            let p = Published::new(&[])?;
            p.makes("a", "old")?;
            p.makes("b", "over old")?;
            assert_eq!(runtime_read(&p, producer).await?, "over old", "{producer}");
            p.forget("a").await?;
            p.makes("a", "new")?;
            p.makes("b", "over new")?;
            assert_eq!(runtime_read(&p, producer).await?, "over new", "{producer}");
        }
        Ok(())
    }

    /// A run handed a key that did not stand fails before its command starts:
    /// what it stages by then is what the key it has now holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_under_a_key_that_did_not_stand_is_refused() -> anyhow::Result<()> {
        let p = Published::new(&[("c", true, &["//pkg:a"])])?;
        p.publish("a", "old", "new").await?;
        let addr = hmodel::htaddr::parse_addr("//pkg:c")?;
        let rs = p.engine.new_state().with_parent(addr.clone());
        let stale = p.meta(&rs, "c").await?;
        let settled = p.engine.realize(&rs, &stale.realize, stale.generation);
        assert_eq!(settled.await?, Settled::Differs);
        let current = p.meta(&rs, "c").await?;
        assert_ne!(stale.hashin, current.hashin);

        let engine = &p.engine;
        let spec = Arc::clone(engine).get_spec_no_track(rs.clone(), &addr);
        let spec = spec.await?;
        let def = Arc::clone(engine).get_def_no_track(rs.clone(), &addr);
        let def = Arc::clone(&def.await?.target_def);
        let def = Arc::new(Arc::clone(engine).link(rs.clone(), def).await?);
        let run = |hashin: String| {
            enclose!((engine, rs, addr, spec, def) async move {
                let flags = crate::engine::execute::ExecuteFlags::default();
                let run = engine.execute(rs, &addr, &spec.spec, &def, &hashin, None, flags);
                run.await.map(drop)
            })
        };
        let refused = run(stale.hashin).await.expect_err("it ran under it");
        assert!(format!("{refused:#}").contains("heph bug"), "{refused:#}");
        assert_eq!(p.runs("c"), 0, "its command started");
        run(current.hashin).await?;
        assert_eq!(p.runs("c"), 1);
        Ok(())
    }

    /// Keep-going: a target that fails does not hide that another one of the
    /// set differs. The key is wrong either way, and the next may not rest on
    /// what failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_hides_no_difference() -> anyhow::Result<()> {
        let p = Published::new(&[("c", true, &["//pkg:a", "//pkg:e"])])?;
        p.publish("a", "old", "new").await?;
        p.publish("e", "one", "one").await?;
        // What `e` prints is a directory now, so its run fails.
        std::fs::remove_file(p.dir.path().join("e"))?;
        std::fs::create_dir(p.dir.path().join("e"))?;
        let c = hmodel::htaddr::parse_addr("//pkg:c")?;

        let rs = p.engine.new_state_with_fail_fast(false).with_parent(c);
        let key = p.meta(&rs, "c").await?;
        assert_eq!(key.realize.len(), 2, "want both read: {:?}", key.realize);
        let settled = p.engine.realize(&rs, &key.realize, key.generation).await?;
        assert_eq!((settled, rs.generation()), (Settled::Differs, 1));
        assert_eq!(p.runs("e"), 2, "it did not run again, so it did not fail");
        // The next key rests on it still, so `c` fails with it.
        assert!(p.resolve(&rs, "c").await.is_err());
        assert_eq!((p.runs("a"), p.runs("c")), (2, 0));
        Ok(())
    }

    /// A cycle met by a query's look at the target exists for that look only:
    /// asked outside it, what is published for the target is still read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_looks_cycle_is_not_kept_as_nothing_published() -> anyhow::Result<()> {
        let p = Published::new(&[])?;
        p.publish("a", "old", "new").await?;
        let a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let rs = p.engine.new_state();
        let look = rs.speculative();
        let cell = (AddrKey(a.clone()), rs.generation());
        let cycle = look.memoized(&rs.data.mem_meta, cell, || {
            enclose!((a) move || async move {
                Err(hplugin::error::CycleError::through(a).into())
            })
        });
        assert!(cycle.await.is_err());
        assert!(p.engine.published_key(&look, &a).await?.is_none());
        assert!(p.engine.published_key(&rs, &a).await?.is_some());
        Ok(())
    }

    /// I4: two dependents of one target, keyed on hashes read at different
    /// times that differ. Each is held to its own: one is keyed again, and
    /// both run once, under the key they have ever after.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_dependent_checks_the_hashes_it_read() -> anyhow::Result<()> {
        let p = Published::new(&[
            ("x", false, &["//pkg:e"]),
            ("m1", true, &["//pkg:a"]),
            ("m2", true, &["//pkg:a"]),
        ])?;
        p.publish("a", "real", "real").await?;
        let real = p.object("a").await?;
        p.publish("a", "old", "real").await?;
        p.publish("e", "old", "new").await?;

        let rs = p.engine.new_state();
        let first = p.meta(&rs, "m1").await?.realize;
        // The request moves on for another target, and `a` is published anew.
        p.meta(&rs, "x").await?;
        p.resolve(&rs, "x").await?;
        p.put_object("a", &real)?;
        let second = p.meta(&rs, "m2").await?.realize;
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_ne!(first, second);
        let before = p.runs("a");
        let (m1, m2) = tokio::join!(p.resolve(&rs, "m1"), p.resolve(&rs, "m2"));
        m1?;
        m2?;
        assert_eq!(p.runs("a"), before + 1);
        for name in ["m1", "m2"] {
            p.alone(name).await?;
            assert_eq!(p.runs(name), 1, "{name}");
        }
        Ok(())
    }

    /// I3: a target whose real hashes this request has is not read again, even
    /// if its entry is gone and what is published is still wrong, or keying a
    /// dependent again would never end.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_realized_target_is_not_read_again() -> anyhow::Result<()> {
        let p = Published::new(&[
            ("x", false, &["//pkg:a"]),
            ("y", false, &["//pkg:e"]),
            ("m", true, &["//pkg:a"]),
        ])?;
        p.publish("a", "old", "new").await?;
        p.publish("e", "old", "new").await?;
        let old = p.object("a").await?;
        let rs = p.engine.new_state();
        p.resolve(&rs, "x").await?;
        // On to a generation nothing asked for what is published for `a` at:
        // `x`, keyed again, found it cached.
        p.resolve(&rs, "y").await?;
        assert_eq!(rs.generation(), 2);
        p.forget("a").await?;
        p.put_object("a", &old)?;
        assert!(p.meta(&rs, "m").await?.realize.is_empty(), "read again");
        p.resolve(&rs, "m").await?;
        assert_eq!((p.runs("a"), p.runs("m")), (2, 1));
        Ok(())
    }

    /// Nor is one whose real hashes came from its local entry. `m` was keyed on
    /// them, and waits to run while the generation moves for `e` and another
    /// process cleans the entry of `a`: what is published for `a`, which is
    /// something else, does not change the key. The generation moves after `a`
    /// was found, or while it is looked up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_target_found_here_is_not_read_later() -> anyhow::Result<()> {
        for during in [false, true] {
            let p = Published::new(&[("x", false, &["//pkg:e"]), ("m", true, &["//pkg:a"])])?;
            p.publish("a", "published", "here").await?;
            let published = p.object("a").await?;
            p.alone("a").await?;
            p.put_object("a", &published)?;
            p.publish("e", "old", "new").await?;

            let key = p.meta(&p.engine.new_state(), "m").await?;
            assert!(key.realize.is_empty(), "want `a` found here");
            let a = p.meta(&p.engine.new_state(), "a").await?.hashin;
            let held = p.hold("m", &key.hashin).await?;
            let looked_up = match during {
                true => Some(p.hold("a", &a).await?),
                false => None,
            };
            let rs = p.engine.new_state();
            let run = p.resolve(&rs, "m");
            let others = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                p.resolve(&rs, "x").await?;
                assert_eq!(rs.generation(), 1);
                drop(looked_up);
                tokio::time::sleep(Duration::from_millis(200)).await;
                p.forget("a").await?;
                p.put_object("a", &published)?;
                drop(held);
                anyhow::Ok(())
            };
            let (run, others) = tokio::join!(run, others);
            others?;
            run.with_context(|| format!("during: {during}"))?;
            assert_eq!(p.meta(&rs, "m").await?.hashin, key.hashin);
            assert_eq!((p.runs("m"), rs.generation()), (1, 1), "during: {during}");
        }
        Ok(())
    }

    /// I3 with a difference: the key a dependent had is not locked while what
    /// it was keyed over runs. The dependent then runs once, under the key it
    /// gets, and nothing is stored under the one it had.
    #[tokio::test(flavor = "multi_thread")]
    async fn settling_leaves_the_dependents_write_lock_free() -> anyhow::Result<()> {
        for (case, cached, force, files) in [
            ("miss", true, false, false),
            ("forced", true, true, false),
            ("uncached", false, false, false),
            ("hit", true, false, true),
            ("hit whose files are gone", true, false, true),
        ] {
            let p = Published::new(&[("m", cached, &["//pkg:a"])])?;
            p.makes("a", "old")?;
            p.alone(if files { "m" } else { "a" }).await?;
            if case == "hit whose files are gone" {
                p.lose("m", false).await?;
            }
            let before = p.runs("m");
            p.forget("a").await?;
            // `a` blocks until its value is there.
            let (value, ran) = (p.dir.path().join("a"), p.runs("a"));
            std::fs::remove_file(&value)?;

            let addr = hmodel::htaddr::parse_addr("//pkg:m")?;
            let hashin = p.meta(&p.engine.new_state(), "m").await?.hashin;
            let opts = ResultOptions {
                force,
                ..Default::default()
            };
            let outputs = if files {
                OutputMatcher::All
            } else {
                OutputMatcher::None
            };
            let engine = Arc::clone(&p.engine);
            let run = tokio::spawn(enclose!((addr) async move {
                let rs = engine.new_state();
                engine.result_addr(rs, &addr, outputs, &opts).await.map(drop)
            }));
            let started = tokio::time::timeout(Duration::from_secs(30), async {
                while p.runs("a") == ran {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let free = p.engine.result_lock().try_write(&addr, &hashin);
            let free = free.map(|guard| guard.is_some());
            tokio::task::spawn_blocking(move || std::fs::write(value, "new")).await??;
            started.context(case)?;
            assert!(free?, "{case}: the dependent's lock was held");
            tokio::time::timeout(Duration::from_secs(60), run)
                .await
                .context(case)???;
            assert_eq!(p.runs("a"), ran + 1, "{case}");
            assert_eq!(p.runs("m"), before + 1, "{case}");
            let rs = p.engine.new_state();
            let now = p.meta(&rs, "m").await?.hashin;
            assert_ne!(now, hashin, "{case}");
            for (key, want) in [(&now, cached), (&hashin, false)] {
                // What it was found under stays until it is trimmed.
                if files && *key == hashin {
                    continue;
                }
                let entry = p.engine.read_manifest_blocking(rs.ctoken(), &addr, key);
                assert_eq!(entry.await?.is_some(), want, "{case}: under {key}");
            }
        }
        Ok(())
    }
}
