use crate::driver_managed_fuse::ManagedDriverFuse;
use crate::fuseconfig::FuseMode;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ShellFallback};
use hdriver_support::driver_managed_os::ManagedDriverOs;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Driver,
    NetworkCheck, NetworkCheckRequest, ParseRequest, ParseResponse, RunInput, RunRequest,
    RunResponse,
};
use std::path::PathBuf;
use std::sync::Arc;

// ---------------------------------------------------------------------
// Router: picks Os or Fuse per target based on FuseConfig + input walk
// ---------------------------------------------------------------------

/// The threshold of the auto mode, in total input bytes. Below it, setting up a
/// FUSE mount costs more than unpacking a copy. The value is roughly the
/// measured cost of one macFUSE mount, spread over small targets.
const AUTO_FUSE_BYTE_THRESHOLD: u64 = 1024 * 1024;

pub struct ManagedDriverBridge {
    cfg: FuseMode,
    os: ManagedDriverOs,
    fuse: Option<ManagedDriverFuse>,
}

/// What the engine gives the bridge when a `LayeredFs` is available: the home
/// dir, the shared fs, and its lower and upper sides. With this type, the FUSE
/// fields of the bridge stay private to this crate.
pub struct FuseSlot {
    pub home: PathBuf,
    pub fs: Arc<hsandboxfuse::LayeredFs>,
    pub fuse_lower: PathBuf,
    pub fuse_upper: PathBuf,
}

impl ManagedDriverBridge {
    /// Assemble a bridge from its inner driver, the shell fallback, the resolved
    /// FUSE config, and (when FUSE is available) the engine-supplied slot.
    pub fn new(
        driver: Box<dyn ManagedDriver>,
        shell_fallback: Arc<ShellFallback>,
        cfg: FuseMode,
        home: PathBuf,
        fuse: Option<FuseSlot>,
    ) -> Self {
        let driver = Arc::new(driver);
        let os = ManagedDriverOs {
            driver: driver.clone(),
            shell_fallback: shell_fallback.clone(),
            stage_dir: Some(home.join("stage")),
        };
        let fuse = fuse.map(|f| ManagedDriverFuse {
            driver: driver.clone(),
            shell_fallback: shell_fallback.clone(),
            home: f.home,
            fs: f.fs,
            fuse_lower: f.fuse_lower,
            fuse_upper: f.fuse_upper,
        });
        Self { cfg, os, fuse }
    }

    /// Test helper: build an OS-only bridge (no FUSE) without an `Engine`.
    /// Production code paths construct bridges via `Engine::new_managed_driver`.
    #[cfg(test)]
    pub(crate) fn new_os_for_test_with_shell_fallback(
        driver: Box<dyn ManagedDriver>,
        shell_fallback: Arc<ShellFallback>,
    ) -> Self {
        Self {
            cfg: FuseMode::Off,
            os: ManagedDriverOs {
                driver: Arc::new(driver),
                shell_fallback,
                stage_dir: None,
            },
            fuse: None,
        }
    }
}

#[async_trait]
impl Driver for ManagedDriverBridge {
    fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        self.os.driver.config(req)
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        self.os.driver.schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        self.os.driver.parse(req, ctoken).await
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        self.os.driver.apply_transitive(req, ctoken).await
    }

    fn supports_shell(&self) -> bool {
        self.os.driver.supports_shell()
    }

    fn arms_run_clock(&self) -> bool {
        self.os.driver.arms_run_clock()
    }

    fn gets_ca_bundle(&self) -> bool {
        self.os.driver.gets_ca_bundle()
    }

    fn forwards_transitive(&self) -> bool {
        self.os.driver.forwards_transitive()
    }

    fn streams_log(&self) -> bool {
        self.os.driver.streams_log()
    }

    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let pick = self.pick(&req)?;
        htelemetry::telemetry::record_sandbox(matches!(pick, Pick::Fuse));
        match pick {
            Pick::Os => self.os.run_inner(req, ctoken, false).await,
            Pick::Fuse => {
                let fuse = self.fuse.as_ref().expect("Pick::Fuse implies fuse is Some");
                fuse.run_inner(req, ctoken, false).await
            }
        }
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let pick = self.pick(&req)?;
        htelemetry::telemetry::record_sandbox(matches!(pick, Pick::Fuse));
        // Counted here and not where `--shell` is parsed, so that a request that
        // fails earlier is not counted.
        htelemetry::telemetry::record_shell_session();
        match pick {
            Pick::Os => self.os.run_inner(req, ctoken, true).await,
            Pick::Fuse => {
                let fuse = self.fuse.as_ref().expect("Pick::Fuse implies fuse is Some");
                fuse.run_inner(req, ctoken, true).await
            }
        }
    }

    /// Always in plain folders: there are no inputs that FUSE could serve.
    async fn check_network(
        &self,
        req: NetworkCheckRequest<'_>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        self.os.driver.check_network(req, ctoken).await
    }
}

enum Pick {
    Os,
    Fuse,
}

impl ManagedDriverBridge {
    /// Picks the OS or the FUSE runner from `FuseConfig` and, in auto mode
    /// only, from a walk of the inputs. Fails when `enabled=true` but there is
    /// no FUSE mount.
    ///
    /// An entrypoint's run is always the OS copy, whatever the config. The
    /// engine creates a unique sandbox directory for each invocation, owns it
    /// through a lock file inside it, and removes it. The FUSE runner instead
    /// redirects `sandbox_dir` into its upper side and does that teardown
    /// itself. The read-only inputs of an entrypoint are linked from the stage,
    /// as those of a build are.
    fn pick(&self, req: &RunRequest<'_, '_>) -> anyhow::Result<Pick> {
        if req.target.entrypoint.is_some() {
            return Ok(Pick::Os);
        }
        let inputs: &[RunInput] = &req.inputs;
        match self.cfg {
            FuseMode::Off => Ok(Pick::Os),
            FuseMode::On => {
                if self.fuse.is_none() {
                    anyhow::bail!(
                        "fuse.enabled=true but no FUSE mount available — check support_check"
                    );
                }
                Ok(Pick::Fuse)
            }
            FuseMode::Auto => {
                if self.fuse.is_none() {
                    return Ok(Pick::Os);
                }
                let total: u64 = inputs
                    .iter()
                    .map(|i| i.artifact.content.byte_size().unwrap_or(0))
                    .sum();
                if total >= AUTO_FUSE_BYTE_THRESHOLD {
                    Ok(Pick::Fuse)
                } else {
                    Ok(Pick::Os)
                }
            }
        }
    }
}

#[cfg(test)]
mod shell_fallback_tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
    use hplugin::driver::targetdef::TargetDef;
    use hplugin::provider::TargetSpec;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(super) struct NoShellDriver;

    #[async_trait]
    impl ManagedDriver for NoShellDriver {
        fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "noshell".to_string(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _: ParseRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            unimplemented!("parse not exercised by shell fallback test")
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            Ok(ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            _: ManagedRunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ManagedRunResponse> {
            unimplemented!("run not exercised by shell fallback test")
        }
        // supports_shell and run_shell keep their defaults: the bridge must
        // never call this driver's run_shell.
    }

    struct RecordingShellDriver {
        parse_called: Arc<AtomicBool>,
        run_shell_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ManagedDriver for RecordingShellDriver {
        fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "recording".to_string(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _: ParseRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            self.parse_called.store(true, Ordering::SeqCst);
            Ok(ParseResponse {
                target_def: TargetDef {
                    raw_def: Arc::new("recorded-shell-def".to_string()),
                    ..Default::default()
                },
            })
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            Ok(ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            _: ManagedRunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ManagedRunResponse> {
            unimplemented!()
        }
        fn supports_shell(&self) -> bool {
            true
        }
        async fn run_shell<'a, 'io>(
            &self,
            _: ManagedRunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ManagedRunResponse> {
            self.run_shell_called.store(true, Ordering::SeqCst);
            Ok(ManagedRunResponse::default())
        }
    }

    #[tokio::test]
    async fn run_shell_dispatches_to_fallback_when_driver_does_not_support() -> anyhow::Result<()> {
        let parse_called = Arc::new(AtomicBool::new(false));
        let run_shell_called = Arc::new(AtomicBool::new(false));
        let mut config: std::collections::HashMap<String, hcore::htvalue::Value> =
            std::collections::HashMap::new();
        config.insert("run".to_string(), hcore::htvalue::Value::List(vec![]));
        let fallback = Arc::new(ShellFallback {
            driver: Arc::new(RecordingShellDriver {
                parse_called: parse_called.clone(),
                run_shell_called: run_shell_called.clone(),
            }),
            spec_template: Arc::new(TargetSpec {
                addr: Default::default(),
                driver: "exec".to_string(),
                config,
                ..Default::default()
            }),
        });
        let bridge = ManagedDriverBridge::new_os_for_test_with_shell_fallback(
            Box::new(NoShellDriver),
            fallback,
        );

        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&sandbox)?;

        let target_def = TargetDef::default();
        let request_id = "shell-fallback-test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, sandbox.clone());
        req.tree_root_path = tmp.path().to_path_buf();

        bridge.run_shell(req, &ctoken).await?;

        assert!(
            parse_called.load(Ordering::SeqCst),
            "fallback driver's parse must be called",
        );
        assert!(
            run_shell_called.load(Ordering::SeqCst),
            "fallback driver's run_shell must be called",
        );
        Ok(())
    }
}

#[cfg(test)]
mod pick_tests {
    use super::*;
    use hplugin::driver::targetdef::{Entrypoint, TargetDef, Workdir};

    /// An entrypoint's run never goes through FUSE, even with `fuse.enabled`
    /// forced on: the engine creates and removes the sandbox of each
    /// invocation. A build with the same config still asks for FUSE.
    #[test]
    fn entrypoint_always_picks_the_os_runner() {
        let fallback = Arc::new(ShellFallback {
            driver: Arc::new(shell_fallback_tests::NoShellDriver),
            spec_template: Arc::new(hplugin::provider::TargetSpec::default()),
        });
        let bridge = ManagedDriverBridge::new(
            Box::new(shell_fallback_tests::NoShellDriver),
            fallback,
            FuseMode::On,
            PathBuf::from("/nonexistent-home"),
            None,
        );
        let id = "pick".to_string();
        let build = TargetDef::default();
        let req = RunRequest::new(&id, &build, "/nonexistent-sandbox");
        assert!(
            bridge.pick(&req).is_err(),
            "a build with fuse forced on and no mount is refused"
        );
        let entrypoint = TargetDef {
            entrypoint: Some(Entrypoint::new(false, Workdir::Caller)),
            ..Default::default()
        };
        let req = RunRequest::new(&id, &entrypoint, "/nonexistent-sandbox");
        assert!(matches!(bridge.pick(&req), Ok(Pick::Os)));
    }
}

#[cfg(test)]
mod forwards_tests {
    use super::*;
    use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
    use shell_fallback_tests::NoShellDriver;

    /// A managed driver that does not stream its log, and forwards its deps'
    /// `transitive`. The rest is the same as `NoShellDriver`.
    struct Silent;

    #[async_trait]
    impl ManagedDriver for Silent {
        fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            NoShellDriver.config(req)
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            NoShellDriver.schema()
        }
        async fn parse(
            &self,
            req: ParseRequest,
            ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            NoShellDriver.parse(req, ctoken).await
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            NoShellDriver.apply_transitive(req, ctoken).await
        }
        async fn run<'a, 'io>(
            &self,
            req: ManagedRunRequest<'a, 'io>,
            ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ManagedRunResponse> {
            NoShellDriver.run(req, ctoken).await
        }
        fn streams_log(&self) -> bool {
            false
        }
        fn forwards_transitive(&self) -> bool {
            true
        }
    }

    fn bridge(driver: Box<dyn ManagedDriver>) -> ManagedDriverBridge {
        let fallback = Arc::new(ShellFallback {
            driver: Arc::new(NoShellDriver),
            spec_template: Arc::new(hplugin::provider::TargetSpec::default()),
        });
        ManagedDriverBridge::new_os_for_test_with_shell_fallback(driver, fallback)
    }

    /// The bridge gives its managed driver's answer to `streams_log`, because
    /// the engine asks the bridge, never the managed driver.
    #[test]
    fn the_bridge_forwards_streams_log() {
        assert!(!bridge(Box::new(Silent)).streams_log());
        assert!(bridge(Box::new(NoShellDriver)).streams_log());
    }

    /// The same holds for `forwards_transitive`.
    #[test]
    fn the_bridge_forwards_forwards_transitive() {
        assert!(bridge(Box::new(Silent)).forwards_transitive());
        assert!(!bridge(Box::new(NoShellDriver)).forwards_transitive());
    }
}
