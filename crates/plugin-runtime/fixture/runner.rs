//! An exec runner that does what the `config` of its `runner.json` says.

use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hexecrunner::SpecRewrite;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, HostRoute, Network, RunnerCtx};
use hplugin::error::CancelledError;
use hproc::process_supervisor::tracker;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// `config.do` says how it prepares, `config.route` how it answers about a route, `config.network` how it
/// answers about its machine, and `config.says` is the file that it writes to.
#[derive(Default)]
pub(crate) struct Elsewhere {
    kept: Mutex<HashMap<Environment, Kept>>,
    dies_at_the_end: AtomicBool,
}

type Environment = (String, String, Vec<PathBuf>);

/// A process that stays for the calls after the one that started it.
struct Kept {
    pid: i32,
    child: Arc<Mutex<Child>>,
    /// Ends when the process is gone and `says` has it.
    seen_off: JoinHandle<anyhow::Result<()>>,
}

/// One line at a time, whoever writes.
fn say(file: &str, line: &str) -> anyhow::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file)?;
    Ok(file.write_all(format!("{line}\n").as_bytes())?)
}

struct SaysAtTheEnd(String);

impl Drop for SaysAtTheEnd {
    fn drop(&mut self) {
        let _nobody_to_tell = say(&self.0, "dropped");
    }
}

/// As long as nobody wants `stop`, the token of the call that starts it.
fn start(says: String, stop: Arc<dyn Cancellable + Send + Sync>) -> anyhow::Result<Kept> {
    let child = Command::new("/bin/sleep")
        .arg("98765")
        .process_group(0)
        .spawn()?;
    let pid = i32::try_from(child.id())?;
    tracker().track(pid)?;
    say(&says, &format!("started {pid}"))?;
    let child = Arc::new(Mutex::new(child));
    let watched = child.clone();
    let seen_off = std::thread::spawn(move || {
        loop {
            let mut child = watched.lock().unwrap_or_else(PoisonError::into_inner);
            if child.try_wait()?.is_some() {
                break;
            }
            if stop.is_cancelled() {
                child.kill()?;
            }
            drop(child);
            std::thread::sleep(Duration::from_millis(2));
        }
        say(&says, &format!("ended {pid}"))
    });
    Ok(Kept {
        pid,
        child,
        seen_off,
    })
}

#[async_trait::async_trait]
impl ExecRunner for Elsewhere {
    fn name(&self) -> &str {
        "elsewhere"
    }

    fn supplies_environment(&self) -> bool {
        true
    }

    fn pins_presented_files(&self) -> bool {
        false
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        mut command: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let config = |key: &str| ctx.config[key].as_str().unwrap_or_default().to_owned();
        let mut mark = ctx.fingerprint.to_owned();
        if let Some(path) = ctx.config["path"].as_str() {
            command.env.retain(|(name, _)| name != "PATH");
            command.env.push(("PATH".into(), path.into()));
        }
        match &*config("do") {
            "wraps" => {}
            "starts" => {
                let key = (
                    ctx.addr.to_owned(),
                    ctx.fingerprint.to_owned(),
                    ctx.visible_dirs.to_vec(),
                );
                let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
                if !kept.contains_key(&key) {
                    let started = start(config("says"), ctx.ctoken.clone_arc())?;
                    kept.insert(key.clone(), started);
                }
                mark = kept.get(&key).context("just started")?.pid.to_string();
            }
            // Never answers, and has nobody but the token to end what it started.
            "is_slow" => {
                start(config("says"), ctx.ctoken.clone_arc())?;
                std::future::pending::<()>().await;
            }
            "dies_at_the_end" => self.dies_at_the_end.store(true, Ordering::Release),
            "waits" => {
                say(&config("says"), "waits")?;
                ctx.ctoken.cancelled().await;
                say(&config("says"), "stopped")?;
                return Err(CancelledError.into());
            }
            "ignores" => {
                let _last = SaysAtTheEnd(config("says"));
                say(&config("says"), "waits")?;
                std::future::pending::<()>().await;
            }
            "panics" => panic!("a panic in prepare"),
            "empties" => command.program = PathBuf::new(),
            other => anyhow::bail!("no such way: {other:?}"),
        }
        let asked = format!(
            "ASKED={} {:?} {} {:?}",
            ctx.addr, ctx.request_id, ctx.tty, ctx.visible_dirs
        );
        let program = std::mem::replace(&mut command.program, "/usr/bin/env".into());
        let args = std::mem::take(&mut command.args);
        let first = [
            OsString::from(asked),
            OsString::from(format!("MARK={mark}")),
            program.into_os_string(),
        ];
        command.args = first.into_iter().chain(args).collect();
        if config("do") == "empties" {
            command.program = PathBuf::new();
        }
        Ok(command)
    }

    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(self)
    }

    async fn start(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
        let says = ctx.config["says"].as_str().unwrap_or_default();
        match ctx.config["start"].as_str() {
            Some("waits") => {
                say(says, "waits")?;
                ctx.ctoken.cancelled().await;
                say(says, "stopped")?;
                Err(CancelledError.into())
            }
            Some(why) => anyhow::bail!("{why}"),
            None => Ok(()),
        }
    }

    async fn network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        let says = ctx.config["says"].as_str().unwrap_or_default();
        Ok(match ctx.config["network"].as_str().unwrap_or_default() {
            "this" => {
                let cas = ctx.config["cas"].as_str().unwrap_or_default();
                Network::this_machine(cas.into())
            }
            "other" => Network::OtherMachine,
            "waits" => {
                say(says, "waits")?;
                ctx.ctoken.cancelled().await;
                say(says, "stopped")?;
                return Err(CancelledError.into());
            }
            "ignores" => {
                let _last = SaysAtTheEnd(says.to_owned());
                say(says, "waits")?;
                std::future::pending().await
            }
            "panics" => panic!("a panic in network"),
            reason => Network::unknown(reason),
        })
    }

    fn shutdown(&self) {
        assert!(
            !self.dies_at_the_end.load(Ordering::Acquire),
            "a panic in shutdown"
        );
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, kept) in kept.drain() {
            let child = kept.child.lock().unwrap_or_else(PoisonError::into_inner);
            let _it_may_be_gone = { child }.kill();
            let _seen = kept.seen_off.join();
            let _tracked = tracker().untrack(kept.pid);
        }
    }
}

#[async_trait::async_trait]
impl HostRoute for Elsewhere {
    async fn route_to_client(&self, ctx: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute {
        let says = ctx.config["says"].as_str().unwrap_or_default();
        match ctx.config["route"].as_str() {
            Some("direct") => ClientRoute::Direct,
            Some("waits") => {
                let _nobody_to_tell = say(says, "waits");
                ctx.ctoken.cancelled().await;
                let _nobody_to_tell = say(says, "stopped");
                ClientRoute::unreachable("it was stopped")
            }
            Some("ignores") => {
                let _last = SaysAtTheEnd(says.to_owned());
                let _nobody_to_tell = say(says, "waits");
                std::future::pending().await
            }
            Some("panics") => panic!("a panic in route_to_client"),
            Some(reason) => ClientRoute::unreachable(reason),
            None => ClientRoute::unreachable(format!("{} asks for {endpoint}", ctx.addr)),
        }
    }
}
