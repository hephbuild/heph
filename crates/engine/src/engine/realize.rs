//! Realizing (H3): running every target of a hashed closure that was keyed
//! without having run here, before what was keyed over it runs or hands out
//! files.
//!
//! A cached dependent is found without such a target ever having run on this
//! machine, and its files may only work where it has (a binary linked against
//! a `/nix/store` path). [`ResultMeta::realize`](crate::engine::meta::ResultMeta)
//! says which targets those are.
//!
//! For a `"hashin"` one nothing is compared afterwards: no key holds its
//! output. For a `"hashout"` one the key holds hashes that were only read, so
//! they are compared with the real ones (I2), each target's own (I4).
//!
//! Never while holding the write lock of the target whose closure it is (I3).

use crate::engine::execrunner_host::names_a_runner;
use crate::engine::published_hashes::in_object_order;
use crate::engine::request_state::RequestState;
use crate::engine::{Engine, OutputMatcher, ResultOptions};
use anyhow::Context as _;
use hmodel::htaddr::Addr;
use hplugin::eresult::ArtifactMeta;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::{Arc, OnceLock};

/// A target some key was made over without its having run on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrealized {
    pub addr: Addr,
    /// The output hashes that key holds, read from an object published for the
    /// target, in the object's order. `None` for a `"hashin"` target, whose
    /// output no key holds.
    pub read: Option<Arc<[ArtifactMeta]>>,
}

/// By address alone: two entries of one target are rare.
impl std::hash::Hash for Unrealized {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.addr.hash(state);
    }
}

/// What a key was made with is not what the target makes here.
///
/// A placeholder: such a dependent is to be keyed again from the real hashes,
/// never failed.
#[derive(Debug, thiserror::Error)]
#[error(
    "internal error: the output of {addr} differs from the hashes published for it, which its \
     dependents were keyed on. Run it with `--force` where the cache can be written to replace them"
)]
pub(crate) struct PublishedHashesDiffer {
    pub addr: Addr,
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
pub(crate) struct RealizeSets(OnceLock<Mutex<FxHashSet<Arc<[Unrealized]>>>>);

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
        let mut set: Vec<Unrealized> = distinct.into_iter().cloned().collect();
        // One order, whichever deps the set came from: by address, then by
        // hashes for a target whose hashes were read twice and differ.
        set.sort_by_cached_key(|t| {
            let read = t.read.iter().flat_map(|read| read.iter());
            let hashes: Vec<String> = read.map(|m| m.hashout.clone()).collect();
            (t.addr.format(), hashes)
        });
        let set: Arc<[Unrealized]> = set.into();
        let mut sets = self.0.get_or_init(Default::default).lock();
        if let Some(shared) = sets.get(&set) {
            return Arc::clone(shared);
        }
        sets.insert(Arc::clone(&set));
        set
    }
}

/// The targets a request realized, each with its real output hashes, in the
/// order of [`Unrealized::read`].
pub(crate) type Realized = FxHashMap<Addr, Arc<[ArtifactMeta]>>;

/// Whether `target` was realized and what was keyed over it holds.
fn is_settled(done: &Realized, target: &Unrealized) -> bool {
    done.get(&target.addr)
        .is_some_and(|real| target.read.as_ref().is_none_or(|read| read == real))
}

impl RequestState {
    /// Whether some target of `set` has yet to be realized by this request, or
    /// was and its hashes are not the ones `set` holds. Free for an empty set,
    /// which is every set of a workspace whose targets are all keyed on what
    /// they made here.
    pub(crate) fn unrealized(&self, set: &[Unrealized]) -> bool {
        if set.is_empty() {
            return false;
        }
        let done = self.data.realized.lock();
        set.iter().any(|target| !is_settled(&done, target))
    }
}

impl Engine {
    /// Run, or find in the local cache, every target of `set` this request has
    /// not realized yet. Each fails under its own address, so it is the one
    /// blamed. A hash-only request runs nothing: a target that is not cached
    /// is its usual `HashUnknownError`.
    ///
    /// Everything that runs a target or hands out files comes through here
    /// first. The one place read hashes meet the real ones: when they differ
    /// it is a [`PublishedHashesDiffer`].
    ///
    /// Resolved on `rs`, whose parent is the target that needs them: they are
    /// in its hashed closure, so the edges close no cycle.
    pub(crate) async fn realize(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: &[Unrealized],
    ) -> anyhow::Result<()> {
        self.realize_each(rs, set.iter()).await
    }

    /// [`realize`](Self::realize) for the targets of `set` whose hashes were
    /// read, before those hashes key something kept outside the cache.
    pub(crate) async fn realize_read(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: &[Unrealized],
    ) -> anyhow::Result<()> {
        self.realize_each(rs, set.iter().filter(|target| target.read.is_some()))
            .await
    }

    async fn realize_each(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: impl Iterator<Item = &Unrealized>,
    ) -> anyhow::Result<()> {
        let todo: Vec<&Unrealized> = {
            let done = rs.data.realized.lock();
            set.filter(|target| !is_settled(&done, target)).collect()
        };
        let opts = ResultOptions::default();
        let runs = todo.into_iter().map(|target| {
            let (engine, rs, opts) = (Arc::clone(self), Arc::clone(rs), &opts);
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
                let result = engine
                    .result_addr(Arc::clone(&rs), addr, OutputMatcher::None, opts)
                    .await?;
                let real = in_object_order(&result.artifacts_meta);
                let mut done = rs.data.realized.lock();
                done.insert(addr.clone(), real);
                // The placeholder for keying the dependent again.
                anyhow::ensure!(
                    is_settled(&done, target),
                    PublishedHashesDiffer { addr: addr.clone() }
                );
                Ok(())
            }
        });
        crate::engine::fanout::join_all_failable(runs, rs.fail_fast()).await?;
        Ok(())
    }

    /// [`refuse_unhashed_runner_env`](Self::refuse_unhashed_runner_env) for a
    /// target about to be realized, blamed on it. Its run asks too, but a
    /// local hit has none, and the entry can be older than the target's
    /// `"inputs"`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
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
}
