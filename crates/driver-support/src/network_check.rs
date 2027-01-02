//! What a driver needs to answer
//! [`Driver::check_network`](hplugin::driver::Driver::check_network) by starting
//! heph's helper.

use crate::run_log::{RunLog, Streams};
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hexecrunner::RunnerRef;
use hplugin::driver::NetworkCheck;
use hproc::proc_exec::{self, StdioSpec};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

/// How much of the helper's standard output is kept, in bytes. A server can send
/// 64 KiB of certificates, and the report of the check has them as base64.
const STDOUT_KEPT: usize = 1024 * 1024;

/// The same for its standard error, which a person reads.
const STDERR_KEPT: usize = 4 * 1024;

/// Keeps the last bytes that are written to it.
#[derive(Debug)]
pub struct Tail {
    kept: Vec<u8>,
    max: usize,
}

impl Tail {
    pub fn new(max: usize) -> Self {
        Self {
            kept: Vec::new(),
            max,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.kept.extend_from_slice(bytes);
        // Only at twice the limit, so that short writes do not each move all of it.
        if self.kept.len() > self.max.saturating_mul(2) {
            self.cut();
        }
    }

    fn cut(&mut self) {
        let over = self.kept.len().saturating_sub(self.max);
        self.kept.drain(..over);
    }

    pub fn text(mut self) -> String {
        self.cut();
        String::from_utf8_lossy(&self.kept).trim().to_string()
    }
}

impl tokio::io::AsyncWrite for Tail {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.push(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// What the helper wrote.
#[derive(Debug)]
pub struct HelperOutput {
    pub stdout: Tail,
    pub stderr: Tail,
}

impl Default for HelperOutput {
    fn default() -> Self {
        Self {
            stdout: Tail::new(STDOUT_KEPT),
            stderr: Tail::new(STDERR_KEPT),
        }
    }
}

impl HelperOutput {
    /// The answer of a driver, from how the helper's run ended.
    pub fn answer<T>(self, ran: anyhow::Result<T>, unset_env: BTreeSet<String>) -> NetworkCheck {
        match ran {
            Ok(_) => NetworkCheck::ran(self.stdout.text(), unset_env),
            Err(e) => NetworkCheck::refused_saying(
                format!("the check did not run where the target runs: {e:#}"),
                self.stderr.text(),
            ),
        }
    }
}

/// Starts `helper` ([`NetworkCheckRequest::helper`]) in place of a target's
/// command, and waits for it. A failure is the answer `Refused`.
///
/// `runner`, `cwd` and `env` are those that the command gets in a run. Make them
/// with the same code as for a run: otherwise the check is about a connection that
/// no run makes. `unset_env` names the variables that only a run has.
///
/// [`NetworkCheckRequest::helper`]: hplugin::driver::NetworkCheckRequest::helper
pub async fn run_helper(
    runner: RunnerRef<'_>,
    helper: &[String],
    cwd: PathBuf,
    env: Vec<(OsString, OsString)>,
    unset_env: BTreeSet<String>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> NetworkCheck {
    let mut output = HelperOutput::default();
    let ran = drive(runner, helper, cwd, env, &mut output, ctoken).await;
    output.answer(ran, unset_env)
}

async fn drive(
    runner: RunnerRef<'_>,
    helper: &[String],
    cwd: PathBuf,
    env: Vec<(OsString, OsString)>,
    output: &mut HelperOutput,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let (program, args) = helper.split_first().context("the helper has no program")?;
    let spec = proc_exec::Spec {
        program: PathBuf::from(program),
        args: args.iter().map(Into::into).collect(),
        env,
        cwd,
        stdin: StdioSpec::Null,
        stdout: StdioSpec::Piped,
        stderr: StdioSpec::Piped,
        setsid: true,
        ctty: false,
    };
    let (handle, spawned_as) = hexecrunner::spawn_io(runner, spec, ctoken).await?;
    let handle = handle.with_context(|| format!("start {}", spawned_as.program.display()))?;
    let mut log = RunLog::captured(Some(&mut output.stdout), Some(&mut output.stderr));
    let status = log
        .drive(handle, Streams::BOTH, ctoken, |_, _| {})
        .await?
        .context("wait for the helper")?;
    anyhow::ensure!(status.success(), "the helper failed: {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A runner that prints without end must not fill heph's memory.
    #[tokio::test]
    async fn a_tail_keeps_only_the_last_bytes() {
        use tokio::io::AsyncWriteExt as _;
        let mut tail = Tail::new(8);
        for i in 0..1000 {
            tail.write_all(format!("{i:03}\n").as_bytes())
                .await
                .expect("write");
            assert!(tail.kept.len() <= 16, "{}", tail.kept.len());
        }
        assert_eq!(tail.text(), "998\n999");
    }
}
