//! Realizing (H3): running every target of a hashed closure whose dependents
//! are keyed on its `hashin`, before what was keyed over it runs or hands out
//! files.
//!
//! A cached dependent is found without such a target ever having run on this
//! machine, and its files may only work where it has (a binary linked against
//! a `/nix/store` path). [`ResultMeta::realize`](crate::engine::meta::ResultMeta)
//! says which targets those are. Nothing is compared afterwards: no key here
//! holds their output.
//!
//! Never while holding the write lock of the target whose closure it is (I3).

use crate::engine::request_state::RequestState;
use crate::engine::{Engine, OutputMatcher, ResultOptions};
use hmodel::htaddr::Addr;
use std::sync::Arc;

impl RequestState {
    /// Whether some target of `set` has yet to be realized by this request.
    /// Free for an empty set, which is every set of a workspace with no
    /// `"hashin"` target.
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
    /// is its usual `HashUnknownError`.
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
                // The one place that says why it runs: what needs it can be
                // far above it, over targets that were all cached.
                tracing::debug!(
                    addr = %addr,
                    needed_by = rs.parent().map(tracing::field::display),
                    "resolving a target that dependents were keyed on without running it, \
                     before its files are used"
                );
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use anyhow::Context as _;
    use enclose::enclose;
    use hbuiltins::pluginstatictarget;
    use hcore::fsutil::TempDir;
    use hcore::htvalue::Value;
    use std::collections::HashMap;
    use std::time::Duration;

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
            let target =
                |name: &str, run: String, cache: (&str, Value)| pluginstatictarget::Target {
                    addr: format!("//pkg:{name}"),
                    driver: "bash".to_string(),
                    run: Some(run),
                    out: HashMap::from([(String::new(), vec!["o.txt".to_string()])]),
                    cache: Some(Value::Map(HashMap::from([(cache.0.to_string(), cache.1)]))),
                    ..Default::default()
                };
            let hp = target(
                "hp",
                format!(
                    "touch {dir}/started; while [ ! -e {dir}/go ]; do sleep 0.05; done; echo hp > $OUT"
                ),
                ("remote", Value::String("hashin".to_string())),
            );
            let mut consumer = target(
                "c",
                "echo c > $OUT".to_string(),
                ("enabled", Value::Bool(consumer_cached)),
            );
            consumer.raw_config = HashMap::from([(
                "hash_deps".to_string(),
                Value::List(vec![Value::String("//pkg:hp".to_string())]),
            )]);
            let mut engine = Engine::new(Config::for_tests(home.path()))?;
            engine.register_managed_driver(|_| {
                Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
            })?;
            let provider = pluginstatictarget::Provider::new(vec![hp, consumer])?;
            engine.register_provider(move |_| Box::new(provider))?;
            Ok(Self {
                engine: Arc::new(engine),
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

    /// I3: the consumer's write lock is free while the "hashin" target it was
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
