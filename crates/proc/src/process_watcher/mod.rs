//! macOS child-exit watcher.
//!
//! One dedicated OS thread owns one `kqueue` fd, with an `EVFILT_PROC` /
//! `NOTE_EXIT` filter for each registered pid. Every second it also probes the
//! pids with `waitpid(WNOHANG)`, because the kernel can drop events under load.
//!
//! This bypasses the SIGCHLD-based reaper behind `tokio::process::Child::wait`.
//! That reaper is unreliable on macOS for session leaders, and starves when the
//! runtime is under heavy load (see the macOS waker hazard in
//! `crate::proc_exec`).
//!
//! Callers must register the pid **immediately** after `Command::spawn`,
//! before any other code can reap it. If the child has already exited when the
//! watcher's `EV_ADD` runs, the backend reaps it inline with
//! `waitpid(WNOHANG)` and resolves the receiver at once. A child that
//! `waitpid` cannot collect yet waits with the pending ones, and the backend
//! asks for it again every 2 ms.
//!
//! This module is macOS-only. Linux uses plain `tokio::process` through
//! `proc_exec::imp_linux`, because it does not have the `EVFILT_USER`
//! reliability bug that this watcher works around.

use std::io;
use std::process::ExitStatus;
use std::sync::OnceLock;
use std::sync::mpsc;

mod kqueue_macos;
use kqueue_macos as backend;

pub(crate) struct Registration {
    pub pid: i32,
    pub sender: mpsc::Sender<io::Result<ExitStatus>>,
}

type WakeFn = Box<dyn Fn() + Send + Sync + 'static>;

struct Watcher {
    tx: mpsc::Sender<Registration>,
    wake: WakeFn,
}

static WATCHER: OnceLock<Watcher> = OnceLock::new();

fn get_or_init() -> &'static Watcher {
    WATCHER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let wake = backend::start(rx).expect("start child watcher thread");
        Watcher { tx, wake }
    })
}

/// Register `pid` for exit notification. The returned receiver resolves
/// when the kernel reports the child has exited. Must be called before
/// anyone else attempts `waitpid` on `pid`.
///
/// The returned channel is a `std::sync::mpsc`: `recv` blocks on a kernel
/// condvar and does not use tokio's cross-thread waker.
pub fn register(pid: i32) -> mpsc::Receiver<io::Result<ExitStatus>> {
    let w = get_or_init();
    let (tx, rx) = mpsc::channel();
    if w.tx.send(Registration { pid, sender: tx }).is_err() {
        let (tx2, rx2) = mpsc::channel();
        drop(tx2.send(Err(io::Error::other("process watcher thread died"))));
        return rx2;
    }
    (w.wake)();
    rx
}

/// Like [`register`], but does not call `wake()`. It simulates the macOS bug
/// that drops the kqueue `EVFILT_USER` trigger. The watcher must still pick up
/// the registration, through the drain it does in every iteration (within the
/// 1s kevent timeout).
#[cfg(test)]
pub(crate) fn register_no_wake(pid: i32) -> mpsc::Receiver<io::Result<ExitStatus>> {
    let w = get_or_init();
    let (tx, rx) = mpsc::channel();
    if w.tx.send(Registration { pid, sender: tx }).is_err() {
        let (tx2, rx2) = mpsc::channel();
        drop(tx2.send(Err(io::Error::other("process watcher thread died"))));
        return rx2;
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// A dropped EVFILT_USER wake must not lose a registration, or the caller
    /// waits forever. The drain before each `kevent` call in
    /// `kqueue_macos::run_loop` picks it up within about 1s (the kevent
    /// timeout). It then arms NOTE_EXIT, or reaps the child inline if it has
    /// already exited.
    #[test]
    fn register_no_wake_still_resolves() {
        // The child runs for a while, so that the watcher can arm
        // EVFILT_PROC NOTE_EXIT after it drains the registration, instead of
        // taking the inline `ESRCH` path.
        let mut child = Command::new("sleep")
            .arg("0.3")
            .spawn()
            .expect("spawn sleep child");
        let pid = child.id() as i32;

        let rx = register_no_wake(pid);

        // The deadline must exceed the kevent timeout (1s) plus the child's
        // own sleep (300ms), with room for scheduling delays.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(status)) => {
                    assert!(
                        status.success() || status.code() == Some(0),
                        "unexpected exit: {status:?}"
                    );
                    break;
                }
                Ok(Err(e)) => panic!("watcher reported error: {e}"),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    assert!(
                        Instant::now() < deadline,
                        "watcher did not resolve dropped-trigger registration before deadline"
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("watcher sender disconnected without sending status")
                }
            }
        }

        // The watcher already reaped the child, so `try_wait` most likely
        // returns ECHILD. The call only makes sure that no `Child` handle is
        // left that tries to wait on drop.
        drop(child.try_wait());
    }
}
