use crate::engine::Engine;
use crate::engine::provider::ListPackagesRequest;
use crate::engine::request_state::RequestState;
use enclose::enclose;
use hcore::hmemoizer::unwrap_arc_err;
use hmodel::htmatcher;
use hmodel::htpkg::PkgBuf;
use rustc_hash::FxHashSet;
use std::sync::Arc;

/// The most specific `Package` or `PackagePrefix` that every match of the
/// matcher must satisfy. It narrows the `list_packages` scan. The matcher still
/// runs on each addr afterwards, so a prefix that is too broad costs only time,
/// never correctness.
///
/// For `And`, this is the longest prefix of its arms. `Or` and `Not` give the
/// empty prefix, because each arm could match a different prefix.
fn narrowing_prefix(m: &htmatcher::Matcher) -> PkgBuf {
    match m {
        htmatcher::Matcher::Package(p) | htmatcher::Matcher::PackagePrefix(p) => p.clone(),
        // An exact addr lives in exactly one package.
        htmatcher::Matcher::Addr(a) => a.package.clone(),
        htmatcher::Matcher::And(ms) => ms
            .iter()
            .map(narrowing_prefix)
            .max_by_key(|p| p.as_str().len())
            .unwrap_or_else(|| PkgBuf::from("")),
        _ => PkgBuf::from(""),
    }
}

impl Engine {
    /// Every package that can hold a match for `m`, deduped. The order does not
    /// depend on the order that a provider returned: each provider's block is
    /// sorted, then the blocks are joined in provider-registration order.
    ///
    /// # The engine guarantees the scope, not the provider
    ///
    /// [`ListPackagesRequest::prefix`] is a *hint*, and a provider may ignore
    /// it. The buildfile provider does: one shared workspace walk serves both
    /// `list_packages` and the `heph.core.packages()` builtin, which needs the
    /// whole list. So the prefix narrows the *walk* of a provider that uses it
    /// (plugin-go joins it onto the search root), and the matcher narrows the
    /// *answer* here, for every provider.
    ///
    /// The filter is here and not in each caller, because a caller that forgets
    /// it answers for the whole workspace. For example,
    /// `EngineProviderExecutor::states_under("some/dir")` would probe every
    /// package, and a probe is a Starlark evaluation of a whole package. The
    /// filter drops a package only on `MatchNo` (see
    /// [`htmatcher::Matcher::matches_pkg`]). A matcher that cannot decide from
    /// the package path alone keeps the package. So the filter can keep too many
    /// packages, which costs time, but it never loses a result.
    ///
    /// # The order must be the same on every run
    ///
    /// The order decides the order of `query`, and so of the `deps` that
    /// `pluginquery` gives to `plugingroup`. It also decides the order of
    /// `ListRequest::states`, because `EngineProviderExecutor::states_under`
    /// collects the states package by package. A provider or a driver can put
    /// such an order into a def hash. But a provider can return `HashSet`
    /// iteration order, which changes with the hash seed of each process
    /// (<https://github.com/hephbuild/heph/pull/218> fixed that in the buildfile
    /// provider). heph cannot check a third-party provider, so the engine sorts.
    ///
    /// The sort is per provider, not global. `query` walks the providers
    /// *inside* its loop over packages, so its order already depends on the
    /// registration order. That order is fixed by the workspace config: the
    /// always-on `query` and `fs`, then the `plugins:` entries as written. A
    /// global sort would mix the blocks of the providers and add no determinism.
    /// So a user who reorders `plugins:` changes the order here.
    ///
    /// There is no `debug_assert!` or `warn!` for a provider that returns an
    /// unsorted list, because such a list can be correct. `plugingo` returns a
    /// pre-order DFS. That is deterministic, but not lexicographic when one
    /// sibling name is another plus punctuation (`-` is 0x2D, `/` is 0x2F). The
    /// property to check is *determinism*, and one memoized call cannot show it.
    pub async fn packages(
        &self,
        m: &htmatcher::Matcher,
        rs: &Arc<RequestState>,
    ) -> anyhow::Result<Vec<String>> {
        let mut per_provider: Vec<Arc<Vec<String>>> = Vec::with_capacity(self.providers.len());
        for res in self.provider_packages(m, rs).await {
            per_provider.push(res?);
        }
        Ok(merge_packages(m, &per_provider))
    }
}

/// The merge of [`Engine::packages`]: the blocks of the providers in
/// registration order, deduped, without the packages that `m` rejects.
///
/// It is a separate function so that a keep-going walk can merge only the
/// providers whose listing succeeded, in the same order. [`Engine::packages`]
/// itself must fail when one listing fails and never return an incomplete list,
/// because `states_under` reads it and its answer can reach a def hash.
pub(crate) fn merge_packages(
    m: &htmatcher::Matcher,
    per_provider: &[Arc<Vec<String>>],
) -> Vec<String> {
    let mut all_packages = Vec::new();
    // Two providers can list the same package. Dedup, so that callers such as
    // `query` scan it only once. The package keeps the position that the first
    // of these providers gave it.
    //
    // The walks in `provider_packages` run at the same time, and their finish
    // order must not change this merge. So the loop goes over `per_provider`,
    // which is in provider-registration order.
    let mut seen: FxHashSet<&str> = FxHashSet::default();

    // A whole-graph selector rejects nothing, so skip the check and do not
    // build a `PkgBuf` per package. `//...` is the most common selector and the
    // one with the most packages. Every other matcher costs one `PkgBuf` per
    // *unique* package (after the dedup below), and saves a probe and a `list`
    // for each package that it rejects.
    let scoped = !m.is_whole_graph();

    for pkgs in per_provider {
        for p in pkgs.iter() {
            if !seen.insert(p.as_str()) {
                continue;
            }
            if scoped && m.matches_pkg(&PkgBuf::from(p.as_str())) == htmatcher::MatchResult::MatchNo
            {
                continue;
            }
            all_packages.push(p.clone());
        }
    }

    all_packages
}

impl Engine {
    /// Each provider's package list for `m`, in provider-registration order.
    /// These are the memoized, sorted, deduped blocks that
    /// [`packages`](Self::packages) merges.
    ///
    /// Each provider has its own `Result`, so a caller that can work without one
    /// provider's packages still gets the others. The memoizer key is the
    /// provider and the narrowing prefix, so two calls in one request walk the
    /// workspace once.
    ///
    /// The blocks are not filtered by `m`. A block may hold packages that the
    /// matcher rejects, because the prefix is only a hint to the provider. Each
    /// block is sorted byte-lexicographically, so a caller can use a binary
    /// search on it.
    pub(crate) async fn provider_packages(
        &self,
        m: &htmatcher::Matcher,
        rs: &Arc<RequestState>,
    ) -> Vec<anyhow::Result<Arc<Vec<String>>>> {
        let prefix = narrowing_prefix(m);

        // The walks of the providers run at the same time. Each `list_packages`
        // is an independent workspace walk: the buildfile provider's scan for
        // BUILD files and the go provider's `collect_go_packages` cover the same
        // tree and share no state. Every `query`, `validate`, `labels` and
        // `revdeps` waits for all of them.
        //
        // `join_all`, not `try_join_all`: the walks are few (one per registered
        // provider) and already running, so an early return saves nothing.
        // `try_join_all` would return the walk that failed *first in time*, so
        // on an unreliable mount the provider that heph blames would vary.
        // `packages` takes the error with the lowest index, so it always blames
        // the failing provider that was registered first.
        futures::future::join_all(self.providers.iter().map(|provider| {
            let req = ListPackagesRequest {
                prefix: prefix.clone(),
            };
            let key = format!("{}:{}", provider.name, prefix);

            async move {
                // A package walk can reach the codegen index: open it first.
                self.open_codegen_index(rs).await?;
                rs.data
                    .mem_packages
                    .once(
                        key,
                        enclose!((provider, rs) move || async move {
                            let it = provider
                                .provider
                                .list_packages(req, rs.ctoken())
                                .await?;
                            let mut pkgs = Vec::new();
                            for res in it {
                                pkgs.push(res?.pkg.into_string());
                            }
                            // Sort the provider's block, because a provider
                            // can return any order. The docs of `packages` say
                            // why the order matters and why the sort is per
                            // provider. The sort is inside the memoizer, so it
                            // runs once per (provider, prefix) per request.
                            //
                            // The whole engine uses this package order. It must
                            // stay a byte-lexicographic `String` compare. A
                            // compare that uses the locale or folds case would
                            // make `LC_COLLATE` an undeclared input: two
                            // machines would order the same tree differently,
                            // and could not share a remote-cache entry whose
                            // key depends on the order.
                            //
                            // `dedup` costs little on a sorted list, and makes
                            // the `Arc<Vec<String>>` smaller for the rest of
                            // the request. The merge across providers still
                            // needs its own set: `Vec::dedup` only removes
                            // adjacent equals, and the blocks are memoized
                            // separately.
                            //
                            // The walks run at the same time, but each block is
                            // sorted by its own future, and the merge in
                            // `packages` uses registration order.
                            pkgs.sort_unstable();
                            pkgs.dedup();
                            Ok(Arc::new(pkgs))
                        }),
                    )
                    .await
                    .map_err(unwrap_arc_err)
            }
        }))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::provider::{
        ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
        ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse,
    };
    use futures::future::BoxFuture;
    use hcore::hasync::Cancellable;
    use hmodel::htmatcher::Matcher;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pkg(s: &str) -> PkgBuf {
        PkgBuf::from(s)
    }

    /// Fake provider: a name plus the exact package sequence it lists.
    ///
    /// `rotating` makes it rotate that sequence by one more position on every
    /// call. That is a deterministic model of a provider whose order changes
    /// between calls, such as one that returns `HashSet` iteration order.
    /// `calls` is shared with the test, so that the test can assert that the
    /// provider was asked again and the memoizer did not answer.
    struct ListsPkgs {
        name: &'static str,
        pkgs: &'static [&'static str],
        rotating: bool,
        calls: Arc<AtomicUsize>,
    }

    impl ListsPkgs {
        fn new(name: &'static str, pkgs: &'static [&'static str]) -> Self {
            Self {
                name,
                pkgs,
                rotating: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn rotating(
            name: &'static str,
            pkgs: &'static [&'static str],
            calls: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                name,
                pkgs,
                rotating: true,
                calls,
            }
        }

        fn listing(&self) -> Vec<&'static str> {
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            let mut v = self.pkgs.to_vec();
            if self.rotating && !v.is_empty() {
                let by = n % v.len();
                v.rotate_left(by);
            }
            v
        }
    }

    impl crate::engine::provider::Provider for ListsPkgs {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: self.name.to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                    >)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            let listing = self.listing();
            Box::pin(async move {
                let items: Vec<anyhow::Result<ListPackageResponse>> = listing
                    .into_iter()
                    .map(|p| {
                        Ok(ListPackageResponse {
                            pkg: PkgBuf::from(p),
                        })
                    })
                    .collect();
                Ok(Box::new(items.into_iter())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                    >)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            let pkg = req.package.clone();
            Box::pin(async move {
                Ok(ProbeResponse {
                    states: vec![crate::engine::provider::State {
                        package: pkg,
                        provider: "dp".to_string(),
                        state: Default::default(),
                    }],
                })
            })
        }
    }

    #[tokio::test]
    async fn packages_dedups_within_and_across_providers() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        // Each provider lists `foo` twice; two providers list it again.
        engine.register_provider(move |_| Box::new(ListsPkgs::new("p1", &["foo", "foo"])))?;
        engine.register_provider(move |_| Box::new(ListsPkgs::new("p2", &["foo", "foo"])))?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let pkgs: Vec<String> = engine
            .packages(&Matcher::PackagePrefix(pkg("")), &rs)
            .await?;

        // The always-on built-in `fs` provider also advertises its `@heph/fs`
        // package. It comes first because it is registered before `p1` and `p2`.
        // `foo` appears once, although the providers list it four times.
        assert_eq!(pkgs, vec!["@heph/fs".to_string(), "foo".to_string()]);
        Ok(())
    }

    fn engine_with_builtins(root: &tempfile::TempDir) -> anyhow::Result<Engine> {
        Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })
    }

    /// The engine sorts each provider's block, so the output does not depend on
    /// the order that the provider returned. heph cannot make a third-party
    /// provider return a stable order, and [`Engine::packages`] says what
    /// depends on it.
    #[tokio::test]
    async fn packages_sorts_each_providers_listing() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine_with_builtins(&root)?;
        // Sorted in reverse, so that only the engine's sort can pass the test.
        engine.register_provider(move |_| {
            Box::new(ListsPkgs::new("p1", &["zeta", "mid", "alpha"]))
        })?;
        engine.register_provider(move |_| Box::new(ListsPkgs::new("p2", &["mid", "beta"])))?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let pkgs: Vec<String> = engine
            .packages(&Matcher::PackagePrefix(pkg("")), &rs)
            .await?;

        // First `@heph/fs`, from the always-on built-in provider, which is
        // registered first. Then p1's block, sorted. Then p2's only new package.
        // `beta` comes *after* `zeta`, because the result is not one global
        // sort. A global sort would mix the blocks of the providers and add no
        // determinism.
        assert_eq!(pkgs, vec!["@heph/fs", "alpha", "mid", "zeta", "beta"]);
        Ok(())
    }

    /// Two engines whose providers list the same packages in different orders
    /// must return the same list.
    #[tokio::test]
    async fn packages_order_is_independent_of_how_a_provider_lists() -> anyhow::Result<()> {
        async fn run(
            p1: &'static [&'static str],
            p2: &'static [&'static str],
        ) -> anyhow::Result<Vec<String>> {
            let root = tempfile::tempdir()?;
            let mut engine = engine_with_builtins(&root)?;
            engine.register_provider(move |_| Box::new(ListsPkgs::new("p1", p1)))?;
            engine.register_provider(move |_| Box::new(ListsPkgs::new("p2", p2)))?;
            let engine = Arc::new(engine);
            let rs = engine.new_state();
            engine.packages(&Matcher::PackagePrefix(pkg("")), &rs).await
        }

        let expected = vec!["@heph/fs", "alpha", "delta", "mid", "zeta", "beta"];

        // Reverse-sorted.
        assert_eq!(
            run(&["zeta", "mid", "delta", "alpha"], &["mid", "beta"]).await?,
            expected
        );
        // Shuffled, and `p2` lists the shared package last.
        assert_eq!(
            run(&["mid", "alpha", "zeta", "delta"], &["beta", "mid"]).await?,
            expected
        );
        // Already sorted: the result is the same.
        assert_eq!(
            run(&["alpha", "delta", "mid", "zeta"], &["beta", "mid"]).await?,
            expected
        );
        Ok(())
    }

    /// A provider whose order changes between calls must not change the engine's
    /// output. A provider that returns `HashSet` iteration order does this: the
    /// same tree lists differently on every run
    /// (<https://github.com/hephbuild/heph/pull/218>).
    ///
    /// Each iteration has a new `RequestState`, because the memoizer is per
    /// request. So the provider is asked again and returns another order. The
    /// test asserts the call count. If `mem_packages` were per engine, the loop
    /// would make one call, and the test would check no more than the one above.
    #[tokio::test]
    async fn packages_is_stable_across_requests_when_a_provider_reorders() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine_with_builtins(&root)?;
        let calls = Arc::new(AtomicUsize::new(0));
        engine.register_provider(enclose!((calls) move |_| {
            Box::new(ListsPkgs::rotating("p1", &["zeta", "mid", "alpha", "delta"], calls))
        }))?;
        let engine = Arc::new(engine);

        for _ in 0..5 {
            let rs = engine.new_state();
            let pkgs: Vec<String> = engine
                .packages(&Matcher::PackagePrefix(pkg("")), &rs)
                .await?;
            assert_eq!(pkgs, vec!["@heph/fs", "alpha", "delta", "mid", "zeta"]);
        }
        assert_eq!(
            calls.load(Ordering::Relaxed),
            5,
            "provider was not re-asked"
        );
        Ok(())
    }

    /// A provider whose `list_packages` is a slow workspace walk. It records how
    /// many walks run at once, so that a test can distinguish parallel walks from
    /// a serial loop without the wall-clock time alone.
    struct SlowWalk {
        name: &'static str,
        pkgs: &'static [&'static str],
        delay: std::time::Duration,
        inflight: Arc<std::sync::atomic::AtomicUsize>,
        peak: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::engine::provider::Provider for SlowWalk {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: self.name.to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                    >)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            use std::sync::atomic::Ordering::SeqCst;
            let items: Vec<anyhow::Result<ListPackageResponse>> = self
                .pkgs
                .iter()
                .map(|p| {
                    Ok(ListPackageResponse {
                        pkg: PkgBuf::from(*p),
                    })
                })
                .collect();
            let (delay, inflight, peak) = (
                self.delay,
                Arc::clone(&self.inflight),
                Arc::clone(&self.peak),
            );
            Box::pin(async move {
                let now = inflight.fetch_add(1, SeqCst) + 1;
                peak.fetch_max(now, SeqCst);
                tokio::time::sleep(delay).await;
                inflight.fetch_sub(1, SeqCst);
                Ok(Box::new(items.into_iter())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                    >)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            let pkg = req.package.clone();
            let name = self.name.to_string();
            Box::pin(async move {
                Ok(ProbeResponse {
                    states: vec![crate::engine::provider::State {
                        package: pkg,
                        provider: name,
                        state: Default::default(),
                    }],
                })
            })
        }
    }

    /// The workspace walks of the providers run at the same time. In a serial
    /// loop, their times would add up.
    ///
    /// The test asserts how many walks ran at once, and not only the wall-clock
    /// time: a serial loop never runs two at once, on any machine.
    ///
    /// The blocks are unsorted, so this also checks the order. Each provider's
    /// block must be sorted, and the merge must stay in registration order and
    /// not become one global sort.
    #[tokio::test]
    async fn packages_overlaps_the_provider_walks() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let root = tempfile::tempdir()?;
        let inflight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let delay = std::time::Duration::from_millis(120);

        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        for (name, pkgs) in [
            ("w1", &["zeta", "alpha"][..]),
            ("w2", &["mid"][..]),
            ("w3", &["beta"][..]),
        ] {
            engine.register_provider(enclose!((inflight, peak) move |_| Box::new(SlowWalk {
                name,
                pkgs,
                delay,
                inflight: Arc::clone(&inflight),
                peak: Arc::clone(&peak),
            })))?;
        }
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let start = std::time::Instant::now();
        let pkgs: Vec<String> = engine
            .packages(&Matcher::PackagePrefix(pkg("")), &rs)
            .await?;
        let elapsed = start.elapsed();

        assert_eq!(
            peak.load(SeqCst),
            3,
            "all three walks must be in flight at once; serial discovery peaks at 1"
        );
        assert!(
            elapsed < delay * 3,
            "three overlapped {delay:?} walks must beat three serial ones, took {elapsed:?}"
        );
        // Each block is sorted: `alpha` before `zeta`, whichever walk finished
        // first. The blocks are joined in registration order: `mid` and `beta`
        // come *after* `zeta`, so this is not one global sort.
        assert_eq!(pkgs, vec!["@heph/fs", "alpha", "zeta", "mid", "beta"]);
        Ok(())
    }

    /// The *matcher* limits the listing, even when the provider ignores
    /// `ListPackagesRequest::prefix`. `ListsPkgs` ignores it, as the buildfile
    /// provider does.
    ///
    /// Without this, a caller that does not filter answers for the whole
    /// workspace: `states_under("foo")` evaluates every package in the tree, and
    /// `heph inspect packages //foo/...` prints all of them.
    #[tokio::test]
    async fn packages_scopes_the_listing_to_the_matcher() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine_with_builtins(&root)?;
        engine.register_provider(move |_| {
            Box::new(ListsPkgs::new(
                "p1",
                &["bar", "foo", "foo/deep", "foobar", "unrelated"],
            ))
        })?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let pkgs: Vec<String> = engine
            .packages(&Matcher::PackagePrefix(pkg("foo")), &rs)
            .await?;

        // `foobar` is not under `foo`: the prefix is a package prefix, not a
        // string prefix. The built-in `fs` provider's `@heph/fs` is not under
        // `foo` either.
        assert_eq!(pkgs, vec!["foo".to_string(), "foo/deep".to_string()]);
        Ok(())
    }

    /// This is the matcher of `heph run <label> //some/dir/...`. The label arm
    /// cannot reject a package from its path, but it must not *widen* the scan
    /// either: in an `And`, the package arm still decides.
    #[tokio::test]
    async fn packages_scope_survives_an_unprunable_and_arm() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine_with_builtins(&root)?;
        engine.register_provider(move |_| {
            Box::new(ListsPkgs::new(
                "p1",
                &["bar", "foo", "foo/deep", "unrelated"],
            ))
        })?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let m = Matcher::And(vec![
            Matcher::Label("lint".to_string()),
            Matcher::PackagePrefix(pkg("foo")),
        ]);
        let pkgs: Vec<String> = engine.packages(&m, &rs).await?;

        assert_eq!(pkgs, vec!["foo".to_string(), "foo/deep".to_string()]);
        Ok(())
    }

    /// A matcher that cannot decide from the package path keeps the package. An
    /// extra package costs time, but a dropped one would lose results.
    #[tokio::test]
    async fn packages_keeps_everything_for_an_unprunable_matcher() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine_with_builtins(&root)?;
        engine.register_provider(move |_| Box::new(ListsPkgs::new("p1", &["bar", "foo"])))?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let pkgs: Vec<String> = engine
            .packages(&Matcher::Label("lint".to_string()), &rs)
            .await?;

        assert_eq!(pkgs, vec!["@heph/fs", "bar", "foo"]);
        Ok(())
    }

    #[test]
    fn package_returns_pkg() {
        assert_eq!(
            narrowing_prefix(&Matcher::Package(pkg("foo/bar"))),
            pkg("foo/bar")
        );
    }

    #[test]
    fn package_prefix_returns_pkg() {
        assert_eq!(
            narrowing_prefix(&Matcher::PackagePrefix(pkg("foo"))),
            pkg("foo")
        );
    }

    #[test]
    fn addr_returns_its_package() {
        let a = hmodel::htaddr::Addr::new(pkg("foo/bar"), "baz".to_string(), Default::default());
        assert_eq!(narrowing_prefix(&Matcher::Addr(a)), pkg("foo/bar"));
    }

    #[test]
    fn label_returns_empty() {
        assert_eq!(narrowing_prefix(&Matcher::Label("l".into())), pkg(""));
    }

    #[test]
    fn and_picks_package_arm() {
        let m = Matcher::And(vec![
            Matcher::Package(pkg("foo/bar")),
            Matcher::Label("go_test_data".into()),
        ]);
        assert_eq!(narrowing_prefix(&m), pkg("foo/bar"));
    }

    #[test]
    fn and_picks_longest_prefix_arm() {
        let m = Matcher::And(vec![
            Matcher::PackagePrefix(pkg("foo")),
            Matcher::PackagePrefix(pkg("foo/bar")),
            Matcher::Label("l".into()),
        ]);
        assert_eq!(narrowing_prefix(&m), pkg("foo/bar"));
    }

    #[test]
    fn and_with_no_pkg_arms_returns_empty() {
        let m = Matcher::And(vec![Matcher::Label("a".into()), Matcher::Label("b".into())]);
        assert_eq!(narrowing_prefix(&m), pkg(""));
    }

    #[test]
    fn or_returns_empty() {
        // Each arm of an `Or` could match a different prefix.
        let m = Matcher::Or(vec![
            Matcher::Package(pkg("foo")),
            Matcher::Package(pkg("bar")),
        ]);
        assert_eq!(narrowing_prefix(&m), pkg(""));
    }

    #[test]
    fn not_returns_empty() {
        let m = Matcher::Not(Box::new(Matcher::Package(pkg("foo"))));
        assert_eq!(narrowing_prefix(&m), pkg(""));
    }

    #[test]
    fn nested_and_descends() {
        let m = Matcher::And(vec![
            Matcher::Label("l".into()),
            Matcher::And(vec![
                Matcher::Label("m".into()),
                Matcher::Package(pkg("deep/inner")),
            ]),
        ]);
        assert_eq!(narrowing_prefix(&m), pkg("deep/inner"));
    }
}
