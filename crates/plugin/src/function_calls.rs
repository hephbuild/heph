//! Calls between plugins' functions, limited in depth. Two functions that call
//! each other would otherwise overflow the stack, which ends the process, or
//! never end.

use crate::function::{FnArgs, FnCallContext, FnOutcome, PluginFn};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll};

/// How many calls deep one function may be inside others on one stack: each
/// level is polled by the one above. This is far more than any real chain
/// needs, and far less than a thread's stack holds.
const MAX_DEPTH: usize = 64;

/// How many calls between plugins one package's evaluation may have open.
/// This limit ends a chain whose levels each run as a task of their own (a
/// plugin library's functions do), where no stack shows how deep it is. The
/// evaluation itself makes one call at a time, so only a chain, or one
/// function that makes that many calls at once, reaches the limit.
const MAX_OPEN: usize = 256;

thread_local! {
    /// The calls being polled on this thread, outermost first.
    static STACK: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The calls between plugins that have not ended, by root and package.
static OPEN: LazyLock<Mutex<HashMap<(PathBuf, String), usize>>> = LazyLock::new(Default::default);

/// Calls `heph.<plugin>.<name>` for a plugin's function, not for a BUILD file.
/// When the calls nest without end, it refuses the call and names it.
pub async fn call_between(
    plugin: &str,
    name: &str,
    func: &dyn PluginFn,
    ctx: &FnCallContext<'_>,
    args: FnArgs,
) -> anyhow::Result<FnOutcome> {
    let display = format!("heph.{plugin}.{name}");
    let above = STACK.with_borrow(|s| {
        // The last ones are enough to show the circle.
        (s.len() >= MAX_DEPTH).then(|| s.iter().rev().take(4).rev().cloned().collect::<Vec<_>>())
    });
    if let Some(mut chain) = above {
        chain.push(display.clone());
        anyhow::bail!(
            "{display}: plugin functions call each other without end: stopped {MAX_DEPTH} calls \
             deep (… -> {})",
            chain.join(" -> ")
        );
    }
    let Some(_open) = Open::enter(ctx.root, ctx.pkg) else {
        anyhow::bail!(
            "{display}: plugin functions call each other without end: {MAX_OPEN} calls are open \
             for package //{}",
            ctx.pkg
        );
    };
    OnStack {
        display,
        call: func.call(ctx, args),
    }
    .await
}

/// A call that is on [`STACK`] while it is polled.
struct OnStack<F> {
    display: String,
    call: F,
}

impl<F: Future + Unpin> Future for OnStack<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        /// Takes the call off [`STACK`] again, also when it panics.
        struct Off;
        impl Drop for Off {
            fn drop(&mut self) {
                STACK.with_borrow_mut(|s| s.pop());
            }
        }
        STACK.with_borrow_mut(|s| s.push(self.display.clone()));
        let _off = Off;
        Pin::new(&mut self.call).poll(cx)
    }
}

/// One of the [`OPEN`] calls, until dropped.
struct Open((PathBuf, String));

impl Open {
    /// `None` when the package has [`MAX_OPEN`] already.
    fn enter(root: &Path, pkg: &str) -> Option<Open> {
        let key = (root.to_path_buf(), pkg.to_owned());
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let n = open.entry(key.clone()).or_default();
        if *n >= MAX_OPEN {
            return None;
        }
        *n += 1;
        Some(Open(key))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = open.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::{FunctionCaller, FunctionRegistry, FunctionSlot, PluginFnDef};
    use hcore::htvalue::Value;
    use hcore::htvalue::signature::{FnSignature, ParamType};
    use std::sync::Arc;

    /// Calls the function `to`, in a task of its own if `spawned`.
    struct Calls {
        slot: Arc<FunctionSlot>,
        to: Option<(&'static str, &'static str)>,
        spawned: bool,
    }

    #[async_trait::async_trait]
    impl PluginFn for Calls {
        async fn call(&self, ctx: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
            let Some((plugin, name)) = self.to else {
                return Ok(Value::Null().into());
            };
            if !self.spawned {
                return self.slot.call(plugin, name, ctx, FnArgs::default()).await;
            }
            let (slot, pkg, root) = (
                Arc::clone(&self.slot),
                ctx.pkg.to_owned(),
                ctx.root.to_path_buf(),
            );
            tokio::spawn(async move {
                let ctx = FnCallContext {
                    pkg: &pkg,
                    root: &root,
                };
                slot.call(plugin, name, &ctx, FnArgs::default()).await
            })
            .await?
        }
    }

    /// The outcome of `heph.a.f`, among functions that each call the next.
    async fn call_a(
        pkg: &str,
        spawned: bool,
        fns: &[(&str, Option<(&'static str, &'static str)>)],
    ) -> anyhow::Result<FnOutcome> {
        let slot = FunctionSlot::new();
        let mut registry = FunctionRegistry::default();
        for (at, to) in fns {
            let (plugin, name) = at.split_once('.').expect("plugin.fn");
            let def = PluginFnDef {
                name: name.to_owned(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::Any,
                },
                doc: String::new(),
                func: Arc::new(Calls {
                    slot: Arc::clone(&slot),
                    to: *to,
                    spawned,
                }),
            };
            registry.insert(plugin, vec![def]).expect("insert");
        }
        let registry = Arc::new(registry);
        slot.seal(&registry);
        let ctx = FnCallContext {
            pkg,
            root: Path::new("/ws"),
        };
        slot.call("a", "f", &ctx, FnArgs::default()).await
    }

    /// `heph.a.f` -> `heph.b.g` -> `heph.a.f` ends in an error that names
    /// them, on one stack and across tasks, and leaves nothing open: the
    /// package's next call is made.
    #[tokio::test]
    async fn endless_calls_end_in_an_error() {
        let circle = [("a.f", Some(("b", "g"))), ("b.g", Some(("a", "f")))];
        let err = call_a("one", false, &circle).await.expect_err("refused");
        let err = format!("{err:#}");
        assert!(
            err.starts_with("heph.a.f: plugin functions call each other without end: stopped 64 calls deep (… -> "),
            "{err}"
        );
        assert!(err.ends_with("heph.a.f -> heph.b.g -> heph.a.f)"), "{err}");

        let err = call_a("two", true, &circle).await.expect_err("refused");
        let err = format!("{err:#}");
        assert!(
            err.contains("heph.a.f: plugin functions call each other"),
            "{err}"
        );
        assert!(
            err.contains("256 calls are open for package //two"),
            "{err}"
        );

        let itself = [("a.f", Some(("a", "f")))];
        let err = call_a("one", false, &itself).await.expect_err("refused");
        assert!(
            format!("{err:#}").contains("heph.a.f -> heph.a.f"),
            "{err:#}"
        );

        for (pkg, spawned) in [("one", false), ("two", true)] {
            let ends = [("a.f", Some(("b", "g"))), ("b.g", None)];
            let ended = call_a(pkg, spawned, &ends).await;
            assert!(ended.is_ok(), "a chain that ends: {ended:?}");
        }
    }
}
