//! Guest side of exec-runner forwarding: point this cdylib's copy of the
//! `execrunner` crate at the host's runner registry.
//!
//! A loaded cdylib statically links its OWN `execrunner`, whose host registry
//! `Engine::install_exec_runner_host` never touched — statics are not shared
//! across a dylib boundary. So a driver in here whose target names
//! `runner = "//tools/devenv:runner"` would fail with "no runner host is
//! installed in this component", which is the honest outcome but not a usable
//! one: it is exactly the shipped configuration for every cdylib plugin, and
//! the exec-runner seam refuses to degrade to a local spawn because that would
//! run the target outside the environment its cache key claims.
//!
//! The host hands the plugin a [`DynRunnerHost`] (via the
//! `heph_plugin_set_runner_host` symbol); [`install_runner_host`] installs a
//! `RunnerHost` that forwards every `prepare` across the seam.
//!
//! The whole `prepare` goes over, not just the resolution. Resolving means
//! *building* the runner target, and for a `session` runner it may launch the
//! environment and hold it open — so the host keeps the pool. Otherwise two
//! plugins in one build would each open their own `devenv shell` for the same
//! environment. A plugin sends a spec and gets a spec.

use hcore::hasync::Cancellable;
use hexecrunner::registry::ExecRunner as RunnerImpl;
use hexecrunner::wire::{PrepareReply, PrepareRequest, RunnerReply, RunnerRequest};
use hexecrunner::{PrepareOutcome, RunnerHost, SpecRewrite};
use hplugin::driver::TargetAddr;
use hplugin_stabby::abi::{DynRunnerHost, StableRunnerHostDyn};
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::sync::Arc;

/// Forwards `prepare` to the host across the stable ABI.
struct HostForwarder {
    host: DynRunnerHost,
}

// SAFETY: the handle is an owned `Box<dyn StableRunnerHost + Send + Sync>` on
// the host side; the `dynptr!` wrapper does not itself carry the auto traits, so
// they are asserted here exactly as the supervisor and log-sink forwarders do.
unsafe impl Send for HostForwarder {}
// SAFETY: as above.
unsafe impl Sync for HostForwarder {}

#[async_trait::async_trait]
impl RunnerHost for HostForwarder {
    /// Every request. A cdylib has exactly one upstream — the host that loaded
    /// it — so there is nothing to route between here; the routing by request
    /// id happens on the far side, against the engines that side knows about.
    ///
    /// Except the runs of the new interface, if the library is loaded over both.
    fn owns(&self, request_id: &str) -> bool {
        !crate::serve::runs::has(request_id)
    }

    /// The handle lives as long as the cdylib, which is the process. There is
    /// no teardown to observe from this side.
    fn alive(&self) -> bool {
        true
    }

    async fn prepare(
        &self,
        request_id: &str,
        addr: &TargetAddr,
        rewrite: SpecRewrite,
        tty: bool,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome> {
        // Cancellation is not forwarded: dropping this future is what the host
        // observes, and its seam wrapper aborts the spawned body on drop. A
        // second cancellation path would be a second thing to keep in sync.
        let req = PrepareRequest {
            request_id: request_id.to_string(),
            // `|group` included: the host refuses one (D3, ABI 0.26.1).
            addr: addr.to_string(),
            rewrite,
            tty,
        };
        let reply = self.host.prepare(SVec::from(req.encode().as_slice())).await;
        match PrepareReply::decode(&reply)? {
            PrepareReply::Ok {
                rewrite,
                supplies_environment,
            } => Ok(PrepareOutcome {
                rewrite,
                supplies_environment,
            }),
            // The host's wire error, decoded as any is: a cancel or a cycle
            // as itself and its chain rebuilt frame for frame. The host sends
            // no diagnostic of its own typed
            // (`convert_stabby::callback_error_bytes`): the run fails with this, and
            // the host must not read its diagnostic back as the plugin's.
            PrepareReply::Err(error) => Err(plugin_abi::convert_stabby::error_from_bytes(
                &error,
                hplugin::diagnostic::Stage::Run,
                None,
                None,
            )),
        }
    }
}

/// Install the host's runner registry as this component's runner host.
///
/// Called from the cdylib's `heph_plugin_set_runner_host` export, which the
/// host invokes right after load.
pub fn install_runner_host(host: DynRunnerHost) {
    hexecrunner::install_host(Arc::new(HostForwarder { host }));
}

/// Guest side of a plugin-**exported** exec runner: wrap a real
/// [`hexecrunner::registry::ExecRunner`] as an ABI-stable
/// [`DynRunner`](hplugin_stabby::abi::DynRunner) the host registers beside its
/// builtins.
///
/// The mirror of [`install_runner_host`]. That one lets a plugin *use* the
/// host's runners; this lets a plugin *be* one, for a lifecycle no builtin
/// expresses — a per-exec `exec` into a container carrying the target's own cwd, say.
/// When `session` fits, name it in a `runner.json` instead and inherit its
/// descriptor passing, pooling and signal fidelity.
pub fn make_dyn_runner(runner: Arc<dyn RunnerImpl>) -> hplugin_stabby::abi::DynRunner {
    hplugin_stabby::vtable::dynify(stabby::boxed::Box::new(GuestRunner { runner }))
}

/// The plugin's own runner, wrapped for the seam.
struct GuestRunner {
    runner: Arc<dyn RunnerImpl>,
}

impl hplugin_stabby::abi::StableRunner for GuestRunner {
    extern "C" fn prepare<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let runner = Arc::clone(&self.runner);
        let fut = async move {
            let reply = match run_guest_prepare(runner.as_ref(), &req).await {
                Ok(rewrite) => RunnerReply::Ok(rewrite),
                Err(e) => RunnerReply::Err(plugin_abi::convert_stabby::error_bytes(&e)),
            };
            SVec::from(reply.encode().as_slice())
        };
        hplugin_stabby::vtable::dynify(stabby::boxed::Box::new(fut))
    }

    extern "C" fn supplies_environment(&self) -> bool {
        self.runner.supplies_environment()
    }

    extern "C" fn pins_presented_files(&self) -> bool {
        self.runner.pins_presented_files()
    }

    /// A question this side cannot read is answered "no route": the host
    /// never reads an endpoint or a config it sent wrong as reachable.
    extern "C" fn route_to_client<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let runner = Arc::clone(&self.runner);
        let fut = async move {
            let route = run_guest_route(runner.as_ref(), &req)
                .await
                .unwrap_or_else(|e| {
                    hexecrunner::client::ClientRoute::unreachable(format!(
                        "the exec runner `{}` could not read the question ({e:#})",
                        runner.name()
                    ))
                });
            SVec::from(hexecrunner::wire::encode_route(&route).as_slice())
        };
        hplugin_stabby::vtable::dynify(stabby::boxed::Box::new(fut))
    }

    extern "C" fn shutdown(&self) {
        self.runner.shutdown();
    }
}

/// Decode, run the plugin's runner, hand back its rewrite.
///
/// The cancellation token is this side's own: a cdylib runs in the host
/// process, so the host dropping the returned future is what stops the work,
/// and `RunnerCtx` still needs *a* token to hand the implementation.
async fn run_guest_prepare(
    runner: &dyn RunnerImpl,
    req: &[u8],
) -> anyhow::Result<hexecrunner::SpecRewrite> {
    let req = RunnerRequest::decode(req)?;
    let config: serde_json::Value = serde_json::from_str(&req.config_json)
        .map_err(|e| anyhow::anyhow!("exec runner {}: parse config: {e}", req.addr))?;
    let ctoken = hcore::hasync::StdCancellationToken::new();
    let ctx = hexecrunner::registry::RunnerCtx {
        addr: &req.addr,
        fingerprint: &req.fingerprint,
        config: &config,
        visible_dirs: &[],
        request_id: None,
        ctoken: &ctoken,
        tty: req.tty,
    };
    runner.prepare(&ctx, req.rewrite).await
}

/// Decode a `route_to_client` question and ask the plugin's runner.
async fn run_guest_route(
    runner: &dyn RunnerImpl,
    req: &[u8],
) -> anyhow::Result<hexecrunner::client::ClientRoute> {
    let req = hexecrunner::wire::RouteRequest::decode(req)?;
    let config: serde_json::Value = serde_json::from_str(&req.config_json)
        .map_err(|e| anyhow::anyhow!("exec runner {}: parse config: {e}", req.addr))?;
    let ctoken = hcore::hasync::StdCancellationToken::new();
    let ctx = hexecrunner::registry::RunnerCtx {
        addr: &req.addr,
        fingerprint: &req.fingerprint,
        config: &config,
        visible_dirs: &[],
        request_id: None,
        ctoken: &ctoken,
        tty: false,
    };
    Ok(runner.route_to_client(&ctx, &req.endpoint).await)
}

#[cfg(test)]
mod tests {
    use super::{RunnerImpl, make_dyn_runner};
    use hexecrunner::SpecRewrite;
    use hexecrunner::client::{ClientEndpoint, ClientRoute};
    use hexecrunner::registry::{HostRoute, RunnerCtx};
    use hplugin_stabby::runner::PluginRunner;
    use std::sync::Arc;

    /// A runner that only says whether it pins presented files.
    struct Pins(bool);

    #[async_trait::async_trait]
    impl RunnerImpl for Pins {
        fn name(&self) -> &str {
            "pins"
        }
        async fn prepare(
            &self,
            _ctx: &RunnerCtx<'_>,
            rewrite: SpecRewrite,
        ) -> anyhow::Result<SpecRewrite> {
            Ok(rewrite)
        }
        fn pins_presented_files(&self) -> bool {
            self.0
        }
    }

    /// R-E3: what a plugin's runner says about pinning presented files is
    /// what the host's `PluginRunner` reports once it crossed the seam,
    /// either way.
    #[test]
    fn a_plugin_runners_pin_answer_reaches_the_host() {
        for pins in [false, true] {
            let host = PluginRunner::new("pins".into(), make_dyn_runner(Arc::new(Pins(pins))));
            assert_eq!(
                hexecrunner::registry::ExecRunner::pins_presented_files(&host),
                pins
            );
        }
    }

    /// A runner that reaches a loopback endpoint only when its config says
    /// `"host": true`, and never a socket.
    struct ByConfig;

    #[async_trait::async_trait]
    impl RunnerImpl for ByConfig {
        fn name(&self) -> &str {
            "by_config"
        }
        async fn prepare(
            &self,
            _ctx: &RunnerCtx<'_>,
            rewrite: SpecRewrite,
        ) -> anyhow::Result<SpecRewrite> {
            Ok(rewrite)
        }
        fn host_route(&self) -> Option<&dyn HostRoute> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl HostRoute for ByConfig {
        async fn route_to_client(
            &self,
            ctx: &RunnerCtx<'_>,
            endpoint: &ClientEndpoint,
        ) -> ClientRoute {
            match endpoint {
                ClientEndpoint::Loopback(_) if ctx.config["host"] == true => ClientRoute::Direct,
                other => ClientRoute::unreachable(format!("not {other} from {}", ctx.addr)),
            }
        }
    }

    /// A plugin's runner answers from the config and endpoint the host
    /// asked about, through both halves of the seam; one that does not
    /// answer at all (the trait's default) is no route, naming itself.
    #[test]
    fn a_plugin_runners_route_reaches_the_host() {
        let loopback = ClientEndpoint::Loopback("127.0.0.1:9".parse().expect("addr"));
        let socket = ClientEndpoint::HelperSocket {
            path: "/run/c.sock".into(),
            command: "/opt/heph".into(),
        };
        let ask = |runner: Arc<dyn RunnerImpl>, config: serde_json::Value, e: &ClientEndpoint| {
            let host = PluginRunner::new(runner.name().into(), make_dyn_runner(runner));
            let ctoken = hcore::hasync::StdCancellationToken::new();
            let ctx = RunnerCtx {
                addr: "//r:r",
                fingerprint: "f",
                config: &config,
                visible_dirs: &[],
                request_id: None,
                ctoken: &ctoken,
                tty: false,
            };
            let host: &dyn hexecrunner::registry::ExecRunner = &host;
            futures::executor::block_on(host.route_to_client(&ctx, e))
        };
        let host = serde_json::json!({"host": true});
        assert_eq!(
            ask(Arc::new(ByConfig), host.clone(), &loopback),
            ClientRoute::Direct
        );
        assert_eq!(
            ask(Arc::new(ByConfig), serde_json::json!({}), &loopback),
            ClientRoute::unreachable(format!("not {loopback} from //r:r"))
        );
        assert_eq!(
            ask(Arc::new(ByConfig), host.clone(), &socket),
            ClientRoute::unreachable(format!("not {socket} from //r:r"))
        );
        match ask(Arc::new(Pins(false)), host, &loopback) {
            ClientRoute::Unreachable { reason } => assert!(reason.contains("`pins`"), "{reason}"),
            other => panic!("a runner that does not answer fails closed: {other:?}"),
        }
    }
}
