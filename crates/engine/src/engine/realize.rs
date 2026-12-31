//! Realizing a target: some targets have dependents that are keyed on their
//! `hashin`. The engine runs every such target of a hashed closure before
//! what was keyed over it runs or hands out files.
//!
//! A cached dependent can be found when such a target never ran on this
//! machine. The files of the dependent may only work where it has run, such as
//! a binary linked against a `/nix/store` path.
//! [`ResultMeta::realize`](crate::engine::meta::ResultMeta) says which targets
//! those are. Nothing is compared afterwards: no key here holds their output.
//!
//! Never realize while holding the gateway of the target whose closure it is,
//! or a read lock of its revision.

use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::DependentsKey;
use crate::engine::execrunner_host::names_a_runner;
use crate::engine::expand::ExpandedInputs;
use crate::engine::meta::matcher_for;
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::{EResult, Engine, OutputMatcher, ResultOptions};
use anyhow::Context as _;
use hmodel::htaddr::Addr;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::{Arc, OnceLock};

/// What each target of a request adds to the
/// [`ResultMeta::realize`](crate::engine::meta::ResultMeta) of whatever is
/// keyed over it. Allocated by the first `"inputs"` target keyed (one with
/// `cache.key_on = "inputs"`): until then every question costs one atomic load.
///
/// No `"inputs"` target of a closure can be missed. `Engine::inner_meta` is
/// the one place a key is made. It records what the target adds before it
/// returns, so before that target's `mem_meta` cell completes.
///
/// It asks [`of_inputs`](Self::of_inputs) once it holds the key of every hashed
/// input. Each of those keys was read from the input's own `mem_meta` cell on
/// this same request data (`dep_key`, directly or through `result_addr`). So
/// each input's record happened before the question, and by induction on the
/// graph it holds everything below that input. A target with no record
/// therefore adds nothing.
#[derive(Default)]
pub(crate) struct RealizeSets(OnceLock<Mutex<Sets>>);

#[derive(Default)]
struct Sets {
    /// Never an empty set: such a target has no entry.
    added: FxHashMap<AddrKey, Arc<[Addr]>>,
    /// Every distinct set, so equal ones are one allocation.
    distinct: FxHashSet<Arc<[Addr]>>,
}

impl RealizeSets {
    /// Whether, among the targets this request has keyed so far, none is an
    /// `"inputs"` target or was keyed over one.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.get().is_none()
    }

    /// The set of a target with these expanded inputs. Every hashed input must
    /// already have its key.
    pub(crate) fn of_inputs(&self, inputs: &ExpandedInputs) -> Arc<[Addr]> {
        let Some(sets) = self.0.get() else {
            return Arc::default();
        };
        let mut below: Vec<Arc<[Addr]>> = Vec::new();
        {
            let sets = sets.lock();
            let mut seen = FxHashSet::default();
            for (_, def) in inputs.with_defs().filter(|(input, _)| input.hashed) {
                let dep = &*def.target_def;
                let set = sets.added.get(&AddrKey(dep.addr.clone()));
                debug_assert!(
                    set.is_some() || dep.dependents_key() == DependentsKey::Hashout,
                    "{} was keyed without a record of it",
                    dep.addr,
                );
                if let Some(set) = set
                    && seen.insert(Arc::as_ptr(set))
                {
                    below.push(Arc::clone(set));
                }
            }
        }
        // A chain of targets over one set shares it rather than copying it.
        match &*below {
            [] => Arc::default(),
            [one] => Arc::clone(one),
            _ => Self::share(sets, below.iter().flat_map(|set| set.iter())),
        }
    }

    /// `addr`, whose set is `realize`, adds that set to its dependents'.
    pub(crate) fn record(&self, addr: &Addr, realize: &Arc<[Addr]>) {
        if !realize.is_empty() {
            self.add(addr, Arc::clone(realize));
        }
    }

    /// `addr` is an `"inputs"` target whose set is `realize`: it adds itself
    /// too.
    pub(crate) fn record_hashin(&self, addr: &Addr, realize: &[Addr]) {
        let sets = self.0.get_or_init(Default::default);
        let set = Self::share(sets, std::iter::once(addr).chain(realize));
        self.add(addr, set);
    }

    fn add(&self, addr: &Addr, set: Arc<[Addr]>) {
        let sets = self.0.get_or_init(Default::default);
        sets.lock().added.insert(AddrKey(addr.clone()), set);
    }

    /// The one allocation holding exactly the targets of `addrs`.
    fn share<'a>(sets: &Mutex<Sets>, addrs: impl Iterator<Item = &'a Addr>) -> Arc<[Addr]> {
        let distinct: FxHashSet<AddrKey> = addrs.map(|a| AddrKey(a.clone())).collect();
        let mut set: Vec<Addr> = distinct.into_iter().map(|AddrKey(a)| a).collect();
        // One order, whichever inputs the set came from.
        set.sort_by_cached_key(Addr::format);
        let set: Arc<[Addr]> = set.into();
        let mut sets = sets.lock();
        if let Some(shared) = sets.distinct.get(&set) {
            return Arc::clone(shared);
        }
        sets.distinct.insert(Arc::clone(&set));
        set
    }
}

impl RequestState {
    /// Whether some target of `set` has yet to be realized by this request.
    /// Free for an empty set, which is every set of a workspace with no
    /// `"inputs"` target.
    pub(crate) fn unrealized(&self, set: &[Addr]) -> bool {
        if set.is_empty() {
            return false;
        }
        let done = self.data.realized.lock();
        set.iter().any(|addr| !done.contains(addr))
    }
}

impl Engine {
    /// Run, or find in the local cache, every target of `set` this request has
    /// not realized yet. Each fails under its own address, so it is the one
    /// blamed. A hash-only request runs nothing: a target that is not cached
    /// fails with the usual `HashUnknownError`.
    ///
    /// Resolved on `rs`, whose parent is the target that needs them: they are
    /// in its hashed closure, so the edges close no cycle.
    pub(crate) async fn realize(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: &[Addr],
    ) -> anyhow::Result<()> {
        let todo: Vec<&Addr> = {
            let done = rs.data.realized.lock();
            set.iter().filter(|addr| !done.contains(*addr)).collect()
        };
        let opts = ResultOptions::default();
        let runs = todo.into_iter().map(|addr| {
            let (engine, rs, opts) = (Arc::clone(self), Arc::clone(rs), &opts);
            async move {
                // The one place that says why it runs. The target that needs it
                // can be far above it, over targets that were all cached.
                tracing::debug!(
                    addr = %addr,
                    needed_by = rs.parent().map(tracing::field::display),
                    "resolving a target that dependents were keyed on without running it, \
                     before its files are used"
                );
                engine.refuse_realizing(&rs, addr).await?;
                engine
                    .result_addr(Arc::clone(&rs), addr, OutputMatcher::None, opts)
                    .await?;
                rs.data.realized.lock().insert(addr.clone());
                anyhow::Ok(())
            }
        });
        crate::engine::fanout::join_all_failable(runs, rs.fail_fast()).await?;
        Ok(())
    }

    /// [`result_for`](Self::result_for) `r`, once every target it was keyed
    /// over without running has run here. It is for a caller that uses what it
    /// is handed even when that is support files alone.
    /// [`result_addr`](Self::result_addr) realizes the set of a target that
    /// hands out outputs. It treats a read that finds no output as a request
    /// for hashes, and realizes nothing for it.
    ///
    /// `r` can be a group, whose result merges the results of its members. So
    /// outputs in it do not say that a member with support files alone was
    /// realized.
    pub(crate) async fn result_realized(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        r: &TargetAddr,
    ) -> anyhow::Result<Arc<EResult>> {
        let opts = ResultOptions::default();
        let result = Arc::clone(self)
            .result_for(Arc::clone(rs), r, &opts)
            .await?;
        if rs.data.realize_sets.is_empty() || result.support_artifacts.is_empty() {
            return Ok(result);
        }
        let set = self.staged_realize_set(rs, r).await?;
        if !rs.unrealized(&set) {
            return Ok(result);
        }
        // Hold no read lock of it while other targets build. If a `clean` or a
        // GC removes its entry meanwhile, the second read fails with
        // `RevisionChangedError`. That is rare, and the next run works.
        drop(result);
        self.realize(rs, &set).await?;
        Arc::clone(self).result_for(Arc::clone(rs), r, &opts).await
    }

    /// The targets to realize before what `r` stages is used. A group is read
    /// through the members `r` selects, never through its own key. That key
    /// needs the key of every member, so a member that `r` leaves out could
    /// fail it.
    async fn staged_realize_set(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        r: &TargetAddr,
    ) -> anyhow::Result<Vec<Addr>> {
        let mut set = Vec::new();
        let mut todo = vec![r.clone()];
        while let Some(r) = todo.pop() {
            let def = Arc::clone(self)
                .get_def_no_track(Arc::clone(rs), &r.r#ref)
                .await?;
            if !def.target_def.transparent {
                let meta = Arc::clone(self).meta(Arc::clone(rs), &r.r#ref).await?;
                set.extend_from_slice(&meta.realize);
                continue;
            }
            // The members were read already, so the selection holds.
            let members = crate::engine::group_select::select(&def.target_def, &matcher_for(&r))
                .map_err(|_refused| anyhow::anyhow!("select the members of {r}"))?;
            todo.extend(members.iter().map(|m| m.r#ref.clone()));
        }
        Ok(set)
    }

    /// [`refuse_unhashed_runner_env`](Self::refuse_unhashed_runner_env) for a
    /// target about to be realized, blamed on it. A run of the target makes the
    /// same check, but a local hit does not run it, and the cache entry can be
    /// older than the target's `"inputs"` setting.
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
        // The same edge that `result_addr` is about to commit, then the same
        // state.
        rs.track_build(addr).map_err(anyhow::Error::new)?;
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

    /// What dependents read of an "inputs" target is made once per request: its
    /// entries, and the sets they inherit. Equal sets are one allocation. A
    /// target that is over no "inputs" target records nothing.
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

        let names = |set: &[Addr]| set.iter().map(Addr::format).collect::<Vec<_>>();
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

    /// A cached target of support files alone, asked for with no output,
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
        // Drops the files of `name`'s entry, and with `whole` its manifest too.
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

        // A provider reads what it asked for, even support files alone.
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

    /// The consumer's locks are free while the "inputs" target it was keyed
    /// over runs for it. That holds when the consumer is about to run on a
    /// miss, and when it runs whatever the cache holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn realizing_leaves_the_consumers_locks_free() -> anyhow::Result<()> {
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
