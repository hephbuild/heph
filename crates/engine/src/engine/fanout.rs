use crate::engine::error::MultiError;
use std::future::Future;

/// In-flight cap for the discovery walks (`Engine::query`,
/// `EngineProviderExecutor::query`, `states_under`).
///
/// It equals the concurrency limit of [`hcore::blocking`] (`2 * cores`), because
/// the discovery work runs in those slots: a package's `list` is a Starlark
/// evaluation of the whole package, submitted there.
///
/// This cap does not limit the evaluations themselves. `PKG_EVAL_SLOTS` does:
/// it holds them at the core count, and the wait for it is in async code,
/// before the blocking queue. This cap keeps the number of live per-package
/// futures, and the memory they hold, proportional to the machine and not to
/// the package count.
///
/// **The bound is per walk, and walks nest.** `Engine::query` buffers K
/// packages. A package's `list` may call back through `ListRequest::executor`
/// into `states_under` (plugin-go does, per module root) or
/// `EngineProviderExecutor::query`, and each opens its own `buffered(K)`. The
/// number of live futures therefore multiplies by K at each level. On a 16-core
/// machine, two levels reach about 1024 concurrent probe futures, not 32.
///
/// The work does not multiply. `PKG_EVAL_SLOTS` is one global semaphore, so
/// concurrent package evaluations stay at the core count at any depth. Nesting
/// costs memory and scheduler load, not CPU oversubscription. To bound the
/// product, this would have to be a process-wide semaphore and not a cap per
/// stream.
///
/// The engine's other stream-consuming walks (`labels.rs`, `revdeps.rs`,
/// `deppath.rs`) use it too. The core count is [`hcore::sysres::host_cpus`],
/// read once per process.
pub fn discovery_concurrency() -> usize {
    hcore::sysres::host_cpus().saturating_mul(2)
}

/// `try_join_all` equivalent that honors `fail_fast`.
///
/// - `fail_fast = true`: identical to `futures::future::try_join_all`. It
///   returns the first `Err` and drops the other futures in flight.
/// - `fail_fast = false`: drives every future to completion, then fails with
///   every error, as [`collect_failable`] does. For a caller that wants to see
///   all the failures and not only the first.
///
/// This is a hot path: keep `try_join_all` in the `true` branch. A version
/// with `FuturesUnordered` was measured slower.
pub async fn join_all_failable<T, F>(
    futs: impl IntoIterator<Item = F>,
    fail_fast: bool,
) -> anyhow::Result<Vec<T>>
where
    F: Future<Output = anyhow::Result<T>>,
{
    if fail_fast {
        return futures::future::try_join_all(futs).await;
    }
    collect_failable(futures::future::join_all(futs).await, false)
}

/// [`join_all_failable`] over results that are already there. Under
/// `fail_fast` it returns the first `Err` in order. Otherwise it returns every
/// error: a single one as it is, several as a [`MultiError`].
pub fn collect_failable<T>(
    results: impl IntoIterator<Item = anyhow::Result<T>>,
    fail_fast: bool,
) -> anyhow::Result<Vec<T>> {
    if fail_fast {
        return results.into_iter().collect();
    }
    let results = results.into_iter();
    let mut ok = Vec::with_capacity(results.size_hint().0);
    let mut errs = Vec::new();
    for r in results {
        match r {
            Ok(v) => ok.push(v),
            Err(e) => errs.push(e),
        }
    }
    if errs.is_empty() {
        Ok(ok)
    } else if errs.len() == 1 {
        // A single failure is returned as it is. Wrapped, it would render as
        // "1 errors:\n  [0] …" in the middle of the chain, and every reader of
        // a `MultiError` treats one error like the bare error anyway.
        Err(errs.pop().expect("len checked"))
    } else {
        Err(MultiError(errs).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;

    fn boxed<T: Send + 'static>(r: anyhow::Result<T>) -> BoxFuture<'static, anyhow::Result<T>> {
        Box::pin(async move { r })
    }

    #[tokio::test]
    async fn fail_fast_true_short_circuits_first_err() {
        let futs: Vec<BoxFuture<'static, anyhow::Result<i32>>> = vec![
            boxed(Ok(1)),
            boxed(Err(anyhow::anyhow!("boom"))),
            boxed(Ok(3)),
        ];
        let err = join_all_failable(futs, true).await.unwrap_err();
        assert!(err.to_string().contains("boom"));
    }

    #[tokio::test]
    async fn fail_fast_false_aggregates_all_errs() {
        let futs: Vec<BoxFuture<'static, anyhow::Result<i32>>> = vec![
            boxed(Ok(1)),
            boxed(Err(anyhow::anyhow!("first"))),
            boxed(Err(anyhow::anyhow!("second"))),
        ];
        let err = join_all_failable(futs, false).await.unwrap_err();
        let multi = err
            .downcast_ref::<MultiError>()
            .expect("expected MultiError");
        assert_eq!(multi.0.len(), 2);
        let rendered = format!("{multi}");
        assert!(rendered.contains("first"), "got: {rendered}");
        assert!(rendered.contains("second"), "got: {rendered}");
    }

    /// A single failure is not wrapped in a `MultiError`. Its Display
    /// ("1 errors:") would add noise to the chain in the most common case.
    #[tokio::test]
    async fn fail_fast_false_returns_a_sole_error_unwrapped() {
        let futs: Vec<BoxFuture<'static, anyhow::Result<i32>>> =
            vec![boxed(Ok(1)), boxed(Err(anyhow::anyhow!("only")))];
        let err = join_all_failable(futs, false).await.unwrap_err();
        assert!(err.downcast_ref::<MultiError>().is_none());
        assert!(err.to_string().contains("only"));
    }

    #[tokio::test]
    async fn fail_fast_false_all_ok_returns_results() {
        let futs: Vec<BoxFuture<'static, anyhow::Result<i32>>> =
            vec![boxed(Ok(1)), boxed(Ok(2)), boxed(Ok(3))];
        let v = join_all_failable(futs, false).await.unwrap();
        assert_eq!(v, vec![1, 2, 3]);
    }
}
