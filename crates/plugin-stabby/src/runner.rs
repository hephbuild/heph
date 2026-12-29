//! Host side of a **plugin-exported** exec runner: wrap a `DynRunner` from a
//! loaded cdylib as an `ExecRunner` the registry can hold beside `local`,
//! `wrap` and `session`.
//!
//! This is the direction the seam was missing. `plugin-sdk/runnerhost` lets a
//! plugin *use* the host's runners; this lets a plugin *be* one. The registry
//! was built for it — by-name dispatch, a public `register` with a collision
//! guard, `shutdown_all` — and until now nothing could reach it, so the only
//! way a plugin could run a target elsewhere was to name a builtin in its
//! `runner.json`.
//!
//! Naming a builtin stays the right answer whenever `session` fits (the devenv
//! plugin holds a `devenv shell` open and gets descriptor passing, pooling and
//! signal fidelity for free). This is for the lifecycles it does not fit: a
//! per-exec `exec` into a container carrying the target's own cwd, which a static wrap
//! prefix cannot produce.

use crate::abi::{DynRunner, StableRunnerDyn};
use crate::seam::panic_text;
use hexecrunner::SpecRewrite;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, HostRoute, RunnerCtx};
use hexecrunner::wire::{RouteRequest, RunnerReply, RunnerRequest, decode_route};
use stabby::vec::Vec as SVec;

/// A cdylib's runner, seen by the host registry as any other `ExecRunner`.
pub struct PluginRunner {
    name: String,
    runner: DynRunner,
    /// Read once at registration: it is constant per runner, and asking across
    /// the seam on every exec would pay a call to learn something that cannot
    /// have changed.
    supplies_environment: bool,
    /// Read once at registration, for the same reason.
    pins_presented_files: bool,
}

// SAFETY: the handle is an owned `Box<dyn StableRunner + Send + Sync>` on the
// plugin side; the `dynptr!` wrapper does not carry the auto traits itself, so
// they are asserted here as they are for every other handle crossing this seam.
unsafe impl Send for PluginRunner {}
// SAFETY: as above.
unsafe impl Sync for PluginRunner {}

impl PluginRunner {
    /// Wrap a loaded plugin's runner. `name` is what a `runner.json` selects.
    pub fn new(name: String, runner: DynRunner) -> Self {
        let supplies_environment = runner.supplies_environment();
        let pins_presented_files = runner.pins_presented_files();
        Self {
            name,
            runner,
            supplies_environment,
            pins_presented_files,
        }
    }
}

#[async_trait::async_trait]
impl HostRoute for PluginRunner {
    /// Asked across the seam on every call: the answer is per run, from
    /// where the plugin's runner puts the target. An answer that cannot be
    /// read is no route. The run's cancel stops the question as it stops
    /// [`ExecRunner::prepare`]: by dropping the plugin's future, and the
    /// answer is then no route, which the engine reads as the stop.
    async fn route_to_client(&self, ctx: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute {
        let req = RouteRequest {
            addr: ctx.addr.to_string(),
            fingerprint: ctx.fingerprint.to_string(),
            config_json: ctx.config.to_string(),
            endpoint: endpoint.clone(),
        };
        let asked = self
            .runner
            .route_to_client(SVec::from(req.encode().as_slice()));
        let reply =
            match futures::future::select(std::pin::pin!(asked), ctx.ctoken.cancelled()).await {
                futures::future::Either::Left((reply, _)) => reply,
                futures::future::Either::Right(((), _)) => {
                    return ClientRoute::unreachable(format!(
                        "the run was cancelled while the exec runner `{}` was asked how its \
                         target reaches this host",
                        self.name
                    ));
                }
            };
        decode_route(&reply).unwrap_or_else(|e| {
            ClientRoute::unreachable(format!(
                "the exec runner `{}` answered in a form heph cannot read ({e:#})",
                self.name
            ))
        })
    }
}

#[async_trait::async_trait]
impl ExecRunner for PluginRunner {
    fn name(&self) -> &str {
        &self.name
    }

    fn supplies_environment(&self) -> bool {
        self.supplies_environment
    }

    fn pins_presented_files(&self) -> bool {
        self.pins_presented_files
    }

    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(self)
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let req = RunnerRequest {
            addr: ctx.addr.to_string(),
            fingerprint: ctx.fingerprint.to_string(),
            // Re-serialized rather than passed as a parsed value: the plugin
            // owns its own config shape, so the host has nothing to say about
            // what is inside it.
            config_json: ctx.config.to_string(),
            rewrite,
            tty: ctx.tty,
        };
        // The plugin is handed a token of its own that nothing cancels (a
        // token cannot cross the seam), so the run's cancel reaches it as the
        // drop of its future: a runner stuck on a slow environment — a container
        // engine whose daemon hangs — stops when the run does, not when it answers.
        let prepare = self.runner.prepare(SVec::from(req.encode().as_slice()));
        let reply =
            match futures::future::select(std::pin::pin!(prepare), ctx.ctoken.cancelled()).await {
                futures::future::Either::Left((reply, _)) => reply,
                futures::future::Either::Right(((), _)) => {
                    return Err(anyhow::Error::new(hplugin::error::CancelledError)
                        .context(format!("exec runner {}: preparing", ctx.addr)));
                }
            };
        match RunnerReply::decode(&reply)? {
            RunnerReply::Ok(rewrite) => Ok(rewrite),
            // The plugin's wire error, decoded as any is: its typed error as
            // itself and its own chain rebuilt frame for frame, so a failure
            // reads the same whether the runner is builtin or exported.
            RunnerReply::Err(error) => Err(plugin_abi::convert_stabby::error_from_bytes(
                &error,
                hplugin::diagnostic::Stage::Run,
                None,
                None,
            )),
        }
    }

    fn shutdown(&self) {
        // Teardown, with nowhere to report to — but a panic crossing the seam is
        // a non-unwinding abort, so it is caught here rather than taking the
        // process down while it is already on its way out.
        let name = &self.name;
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.runner.shutdown()))
        {
            tracing::error!(
                runner = %name,
                panic = %panic_text(payload.as_ref()),
                "plugin exec runner panicked during shutdown"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PluginRunner;
    use crate::abi::StableRunner;
    use crate::vtable::dynify;
    use hexecrunner::SpecRewrite;
    use hexecrunner::client::{ClientEndpoint, ClientRoute};
    use hexecrunner::registry::{ExecRunner, HostRoute, RunnerCtx};
    use hexecrunner::wire::{RouteRequest, RunnerReply, encode_route};
    use stabby::future::DynFutureUnsync as DynFuture;
    use stabby::vec::Vec as SVec;

    /// A plugin runner that answers every `prepare` with `reply`.
    struct Replies(RunnerReply);

    impl StableRunner for Replies {
        extern "C" fn prepare<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let bytes = SVec::from(self.0.encode().as_slice());
            dynify(stabby::boxed::Box::new(async move { bytes }))
        }
        extern "C" fn supplies_environment(&self) -> bool {
            false
        }
        extern "C" fn pins_presented_files(&self) -> bool {
            true
        }
        extern "C" fn route_to_client<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let bytes = SVec::from(encode_route(&ClientRoute::Direct).as_slice());
            dynify(stabby::boxed::Box::new(async move { bytes }))
        }
        extern "C" fn shutdown(&self) {}
    }

    /// A plugin runner that only says whether it pins presented files.
    struct Pins(bool);

    impl StableRunner for Pins {
        extern "C" fn prepare<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let bytes = SVec::from(RunnerReply::Ok(rewrite()).encode().as_slice());
            dynify(stabby::boxed::Box::new(async move { bytes }))
        }
        extern "C" fn supplies_environment(&self) -> bool {
            false
        }
        extern "C" fn pins_presented_files(&self) -> bool {
            self.0
        }
        extern "C" fn route_to_client<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let bytes = SVec::from(encode_route(&ClientRoute::Direct).as_slice());
            dynify(stabby::boxed::Box::new(async move { bytes }))
        }
        extern "C" fn shutdown(&self) {}
    }

    /// A plugin runner that answers every `route_to_client` with `reply`'s
    /// bytes, and keeps the question it was asked.
    struct Routes {
        reply: Vec<u8>,
        asked: std::sync::Mutex<Option<RouteRequest>>,
    }

    impl StableRunner for Routes {
        extern "C" fn prepare<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let bytes = SVec::from(RunnerReply::Ok(rewrite()).encode().as_slice());
            dynify(stabby::boxed::Box::new(async move { bytes }))
        }
        extern "C" fn supplies_environment(&self) -> bool {
            true
        }
        extern "C" fn pins_presented_files(&self) -> bool {
            true
        }
        extern "C" fn route_to_client<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            if let Ok(mut asked) = self.asked.lock() {
                *asked = RouteRequest::decode(&req).ok();
            }
            let bytes = SVec::from(self.reply.as_slice());
            dynify(stabby::boxed::Box::new(async move { bytes }))
        }
        extern "C" fn shutdown(&self) {}
    }

    /// R-E3: a cdylib runner's answer reaches the host registry as it gave
    /// it, either way: the host never assumes one for it.
    #[test]
    fn a_plugin_runners_pin_answer_crosses_as_given() {
        for pins in [false, true] {
            let runner = PluginRunner::new("r".into(), dynify(stabby::boxed::Box::new(Pins(pins))));
            assert_eq!(runner.pins_presented_files(), pins);
        }
    }

    /// A plugin runner is asked the question as the host has it — its
    /// address, fingerprint, config and the endpoint — and its answer reaches
    /// the registry as it gave it, either way. An answer the host cannot read
    /// is no route, naming the runner: a plugin never reads as reachable by
    /// accident.
    #[test]
    fn a_plugin_runners_route_answer_crosses_the_seam() {
        let endpoint = ClientEndpoint::Loopback("127.0.0.1:4242".parse().expect("addr"));
        let config = serde_json::json!({"image": "x"});
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx {
            addr: "//tools:runner",
            fingerprint: "f",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        let unreachable = ClientRoute::unreachable("its own network");
        for (reply, want) in [
            (
                encode_route(&ClientRoute::Direct),
                Some(ClientRoute::Direct),
            ),
            (encode_route(&unreachable), Some(unreachable.clone())),
            (vec![9], None),
            (Vec::new(), None),
        ] {
            let routes = Routes {
                reply,
                asked: std::sync::Mutex::new(None),
            };
            let runner = PluginRunner::new("r".into(), dynify(stabby::boxed::Box::new(routes)));
            let got = futures::executor::block_on(runner.route_to_client(&ctx, &endpoint));
            match want {
                Some(want) => assert_eq!(got, want),
                None => match got {
                    ClientRoute::Unreachable { reason } => {
                        assert!(reason.contains("`r`"), "{reason}");
                    }
                    other => panic!("an unreadable answer is no route: {other:?}"),
                },
            }
        }
    }

    /// The question a plugin runner is handed is the host's, field for field.
    #[test]
    fn a_plugin_runner_is_asked_the_hosts_question() {
        let routes = std::sync::Arc::new(Routes {
            reply: encode_route(&ClientRoute::Direct),
            asked: std::sync::Mutex::new(None),
        });
        struct Shared(std::sync::Arc<Routes>);
        impl StableRunner for Shared {
            extern "C" fn prepare<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
                self.0.prepare(req)
            }
            extern "C" fn supplies_environment(&self) -> bool {
                true
            }
            extern "C" fn pins_presented_files(&self) -> bool {
                true
            }
            extern "C" fn route_to_client<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
                self.0.route_to_client(req)
            }
            extern "C" fn shutdown(&self) {}
        }
        let runner = PluginRunner::new(
            "r".into(),
            dynify(stabby::boxed::Box::new(Shared(std::sync::Arc::clone(
                &routes,
            )))),
        );
        let endpoint = ClientEndpoint::HelperSocket {
            path: "/run/heph/c.sock".into(),
            command: "/opt/heph".into(),
        };
        let config = serde_json::json!({"image": "x"});
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx {
            addr: "//tools:runner",
            fingerprint: "f",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        let got = futures::executor::block_on(runner.route_to_client(&ctx, &endpoint));
        assert_eq!(got, ClientRoute::Direct);
        let asked = routes.asked.lock().expect("lock").clone().expect("asked");
        assert_eq!(
            asked,
            RouteRequest {
                addr: "//tools:runner".to_string(),
                fingerprint: "f".to_string(),
                config_json: config.to_string(),
                endpoint,
            }
        );
    }

    fn rewrite() -> SpecRewrite {
        SpecRewrite {
            program: "/bin/true".into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: "/".into(),
        }
    }

    fn prepare(reply: RunnerReply) -> anyhow::Result<SpecRewrite> {
        let runner = PluginRunner::new("r".into(), dynify(stabby::boxed::Box::new(Replies(reply))));
        let config = serde_json::Value::Null;
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx {
            addr: "//tools:runner",
            fingerprint: "f",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        futures::executor::block_on(runner.prepare(&ctx, rewrite()))
    }

    /// A plugin runner's error comes back as its wire error's frames, one
    /// context each (the empty one included), not one joined text; a cancel
    /// as a cancel; its rewrite, whole.
    #[test]
    fn a_plugin_runners_reply_crosses_frame_for_frame() {
        let sent = anyhow::anyhow!("io: refused")
            .context("")
            .context("a: b")
            .context("outer");
        let texts = |e: &anyhow::Error| -> Vec<String> {
            hcore::hmemoizer::frames(e)
                .iter()
                .map(|f| f.error().to_string())
                .collect()
        };
        let err = prepare(RunnerReply::Err(plugin_abi::convert_stabby::error_bytes(
            &sent,
        )))
        .expect_err("the runner failed");
        assert_eq!(texts(&err), ["outer", "a: b", "", "io: refused"]);

        let cancelled = anyhow::Error::new(hplugin::error::CancelledError).context("pulling x");
        let err = prepare(RunnerReply::Err(plugin_abi::convert_stabby::error_bytes(
            &cancelled,
        )))
        .expect_err("the runner was cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");

        assert_eq!(
            prepare(RunnerReply::Ok(rewrite())).expect("the runner answered"),
            rewrite()
        );
    }

    /// An error reply with no bytes decodes as an empty wire error: still a
    /// failure, never a success, and it says that nothing was said. Bytes
    /// that do not decode are a failure too.
    #[test]
    fn an_error_reply_with_no_frame_is_an_unspecified_error() {
        let err = prepare(RunnerReply::Err(vec![])).expect_err("an Err is a failure");
        assert_eq!(
            err.to_string(),
            plugin_abi::convert_stabby::UNSPECIFIED_ERROR
        );

        prepare(RunnerReply::Err(vec![0xff])).expect_err("garbage is a failure");
    }

    /// A plugin runner that never answers, and says when its future is
    /// dropped.
    struct Hangs(std::sync::Arc<std::sync::atomic::AtomicBool>);

    /// Sets the flag when the future holding it is dropped.
    struct OnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl StableRunner for Hangs {
        extern "C" fn prepare<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let held = OnDrop(self.0.clone());
            dynify(stabby::boxed::Box::new(async move {
                let _held = held;
                futures::future::pending::<SVec<u8>>().await
            }))
        }
        extern "C" fn supplies_environment(&self) -> bool {
            false
        }
        extern "C" fn pins_presented_files(&self) -> bool {
            false
        }
        extern "C" fn route_to_client<'a>(&'a self, _req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            let held = OnDrop(self.0.clone());
            dynify(stabby::boxed::Box::new(async move {
                let _held = held;
                futures::future::pending::<SVec<u8>>().await
            }))
        }
        extern "C" fn shutdown(&self) {}
    }

    /// The run's cancel stops the route question as it stops `prepare`: the
    /// plugin's future is dropped (a container engine probe whose daemon hangs is
    /// killed with it) and the answer is no route, which the engine reads as
    /// the stop because its token is cancelled.
    #[test]
    fn a_cancelled_run_drops_the_plugin_runners_route_question() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = PluginRunner::new(
            "r".into(),
            dynify(stabby::boxed::Box::new(Hangs(dropped.clone()))),
        );
        let config = serde_json::Value::Null;
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx {
            addr: "//tools:runner",
            fingerprint: "f",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        let endpoint = ClientEndpoint::Loopback("127.0.0.1:4242".parse().expect("addr"));
        let mut asked = std::pin::pin!(runner.route_to_client(&ctx, &endpoint));
        assert!(
            futures::executor::block_on(futures::future::poll_immediate(asked.as_mut())).is_none()
        );
        ctoken.cancel();
        match futures::executor::block_on(asked) {
            ClientRoute::Unreachable { reason } => assert!(reason.contains("`r`"), "{reason}"),
            other => panic!("a cancelled question is no route: {other:?}"),
        }
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The run's cancel reaches a plugin runner as the drop of its future —
    /// the plugin's own token is never cancelled — and `prepare` reads as a
    /// cancellation, not a failure.
    #[test]
    fn a_cancelled_run_drops_the_plugin_runners_prepare() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = PluginRunner::new(
            "r".into(),
            dynify(stabby::boxed::Box::new(Hangs(dropped.clone()))),
        );
        let config = serde_json::Value::Null;
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx {
            addr: "//tools:runner",
            fingerprint: "f",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        let run = runner.prepare(&ctx, rewrite());
        // Polled once while live, so the plugin's future exists and is
        // pending before the cancel lands.
        let mut run = std::pin::pin!(run);
        assert!(
            futures::executor::block_on(futures::future::poll_immediate(run.as_mut())).is_none()
        );
        ctoken.cancel();
        let err = futures::executor::block_on(run).expect_err("a cancelled prepare cannot succeed");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
