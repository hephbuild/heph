//! [`PluginCtx`]: a cdylib plugin's way back into its host, from the registry
//! handle its `heph_plugin_create` receives.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hplugin::function::FunctionCaller;
use hplugin_stabby::abi::{AssetTree, DynFunctionRegistry, StableFunctionRegistryDyn as _};

use crate::files::PluginTree;

/// This plugin instance's handle on its host: its own files
/// ([`asset`](Self::asset)) and the engine's functions
/// ([`functions`](Self::functions)). Cheap to clone; per instance, never a
/// process-global (a second engine in the process gets its own).
///
/// ```ignore
/// #[stabby::export]
/// pub extern "C" fn heph_plugin_create(
///     cfg: stabby::vec::Vec<u8>,
///     functions: DynFunctionRegistry,
/// ) -> PluginComponents {
///     let ctx = plugin_sdk::stabby::PluginCtx::new(functions);
///     plugin_sdk::stabby::create_entry(&cfg, |cfg| build(cfg, ctx))
/// }
/// ```
#[derive(Clone)]
pub struct PluginCtx {
    reg: Arc<DynFunctionRegistry>,
}

impl std::fmt::Debug for PluginCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginCtx").finish_non_exhaustive()
    }
}

/// Names each `asset` call for `cancel_asset`: unique in the process, so
/// among the plugin's calls in flight.
static NEXT_CANCEL_KEY: AtomicU64 = AtomicU64::new(1);

/// Cancels the `asset` call `key` unless it finished: the caller dropped its
/// future while the call was blocked in the host.
struct CancelOnDrop {
    reg: Option<Arc<DynFunctionRegistry>>,
    key: u64,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(reg) = self.reg.take() {
            reg.cancel_asset(self.key);
        }
    }
}

impl PluginCtx {
    pub fn new(reg: DynFunctionRegistry) -> Self {
        Self { reg: Arc::new(reg) }
    }

    /// The engine's functions, through this handle: what
    /// [`guest_functions`](crate::stabby::guest_functions) returns.
    pub fn functions(&self) -> Arc<dyn FunctionCaller> {
        crate::old_serve::guest_functions_shared(Arc::clone(&self.reg))
    }

    /// The plugin's asset `name` with verified reads, fetched if it is a lazy
    /// one: at most once per engine for a name, shared by concurrent callers,
    /// a failed fetch not kept (the next call retries). A start-up asset
    /// answers with no fetch.
    ///
    /// The host call blocks, so it is made on this plugin's blocking pool.
    /// Dropping the future cancels it: the host stops waiting for this
    /// caller, and a shared fetch goes on while another caller waits on it.
    /// The host lets go of the call asynchronously, a moment after the drop,
    /// so a call made straight after it can still join a fetch only this
    /// caller was waiting on. [`asset_cancellable`](Self::asset_cancellable)
    /// stops on a token and returns only once the host has let go.
    ///
    /// What the plugin then owes the cache is in [`crate::files`] (I7, I22).
    pub async fn asset(&self, name: &str) -> anyhow::Result<PluginTree> {
        let (mut cancel, call) = self.start_asset(name);
        let tree = call
            .await
            .with_context(|| format!("reading asset {name:?}: the host call did not return"))?;
        // Answered: there is nothing left to cancel.
        cancel.reg = None;
        tree_from_stable(name, tree)
    }

    /// [`asset`](Self::asset), stopping when `ctoken` is cancelled: the call
    /// then fails with [`hplugin::error::CancelledError`].
    ///
    /// On the token it cancels the host call and waits for the host call to
    /// return, which the host does promptly once it has stopped waiting for
    /// this caller. So when this returns `Cancelled`, the host has let go of
    /// the call: a following call never joins a fetch this caller abandoned.
    /// Once the token has fired this returns `Cancelled`, even when the
    /// host's answer arrives while it waits for the host to let go.
    pub async fn asset_cancellable(
        &self,
        name: &str,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PluginTree> {
        if ctoken.is_cancelled() {
            return Err(anyhow::Error::new(hplugin::error::CancelledError));
        }
        let (mut cancel, mut call) = self.start_asset(name);
        let cancelled = std::pin::pin!(ctoken.cancelled());
        match futures::future::select(&mut call, cancelled).await {
            futures::future::Either::Left((got, _)) => {
                cancel.reg = None;
                let tree = got.with_context(|| {
                    format!("reading asset {name:?}: the host call did not return")
                })?;
                tree_from_stable(name, tree)
            }
            futures::future::Either::Right(((), _)) => {
                if let Some(reg) = cancel.reg.take() {
                    reg.cancel_asset(cancel.key);
                }
                // The host's answer, or its failure, no longer matters: what
                // this waits for is the host letting go of the call.
                drop(call.await);
                Err(anyhow::Error::new(hplugin::error::CancelledError))
            }
        }
    }

    /// Starts one `asset` host call on this plugin's blocking pool: the
    /// guard that cancels it if dropped before it is disarmed, and the handle
    /// that yields the host's answer.
    fn start_asset(&self, name: &str) -> (CancelOnDrop, tokio::task::JoinHandle<AssetTree>) {
        let key = NEXT_CANCEL_KEY.fetch_add(1, Ordering::Relaxed);
        let cancel = CancelOnDrop {
            reg: Some(Arc::clone(&self.reg)),
            key,
        };
        let reg = Arc::clone(&self.reg);
        let owned = name.to_owned();
        let call = crate::old_serve::cdylib_runtime_handle()
            .spawn_blocking(move || reg.asset(owned.as_str().into(), key));
        (cancel, call)
    }
}

/// The host's answer as a [`PluginTree`], or its error, typed (a cancel
/// stays a [`hplugin::error::CancelledError`]).
fn tree_from_stable(name: &str, tree: AssetTree) -> anyhow::Result<PluginTree> {
    if !tree.error.is_empty() {
        return Err(plugin_abi::convert_stabby::error_from_bytes(
            &tree.error,
            hplugin::diagnostic::Stage::Run,
            None,
            None,
        ));
    }
    PluginTree::new(
        name.to_owned(),
        std::path::PathBuf::from(tree.root.as_str()),
        tree.files.iter().map(|f| {
            (
                f.relpath.as_str().to_owned(),
                f.sha256.as_str().to_owned(),
                f.executable,
            )
        }),
    )
}
