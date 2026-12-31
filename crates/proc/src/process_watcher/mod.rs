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
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock, PoisonError};

mod kqueue_macos;
use kqueue_macos as backend;

pub(crate) struct Registration {
    pub pid: i32,
    pub sender: mpsc::Sender<io::Result<ExitStatus>>,
}

type WakeFn = Box<dyn Fn() + Send + Sync + 'static>;

/// The watcher thread, which runs.
pub(crate) struct Watcher {
    tx: mpsc::Sender<Registration>,
    wake: WakeFn,
}

/// The watcher of this process. Call this before you start a program: nobody
/// can collect the program if the thread does not start. A failed start is
/// tried again by the next call.
pub(crate) fn start() -> io::Result<&'static Watcher> {
    static WATCHER: OnceLock<Watcher> = OnceLock::new();
    start_by(&WATCHER, backend::start)
}

/// [`start`], where `thread` starts the thread and `watcher` keeps the result.
fn start_by(
    watcher: &OnceLock<Watcher>,
    thread: impl FnOnce(mpsc::Receiver<Registration>) -> io::Result<WakeFn>,
) -> io::Result<&Watcher> {
    static STARTING: Mutex<()> = Mutex::new(());
    if let Some(running) = watcher.get() {
        return Ok(running);
    }
    let _one_at_a_time = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(running) = watcher.get() {
        return Ok(running);
    }
    let (tx, rx) = mpsc::channel();
    let wake = thread(rx).map_err(|e| {
        let what = format!("starting the thread that waits for programs to end: {e}");
        io::Error::new(e.kind(), what)
    })?;
    Ok(watcher.get_or_init(|| Watcher { tx, wake }))
}

impl Watcher {
    /// Register `pid` for exit notification. The returned receiver resolves
    /// when the kernel reports the child has exited. Must be called before
    /// anyone else attempts `waitpid` on `pid`.
    ///
    /// The returned channel is a `std::sync::mpsc`: `recv` blocks on a kernel
    /// condvar and does not use tokio's cross-thread waker.
    pub(crate) fn register(&self, pid: i32) -> mpsc::Receiver<io::Result<ExitStatus>> {
        let rx = self.register_no_wake(pid);
        (self.wake)();
        rx
    }

    /// Like [`Self::register`], but does not call `wake()`. A test uses it to
    /// simulate the macOS bug that drops the kqueue `EVFILT_USER` trigger. The
    /// watcher must still pick up the registration, through the drain it does
    /// in every iteration (within the 1s kevent timeout).
    fn register_no_wake(&self, pid: i32) -> mpsc::Receiver<io::Result<ExitStatus>> {
        let (tx, rx) = mpsc::channel();
        if let Err(mpsc::SendError(refused)) = self.tx.send(Registration { pid, sender: tx }) {
            let died = io::Error::other("process watcher thread died");
            drop(refused.sender.send(Err(died)));
        }
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// At the limit of threads the watcher cannot start. That must be an error
    /// and not a panic, and it must not fail every later program too.
    #[test]
    fn a_watcher_that_did_not_start_is_started_by_the_next_call() {
        let watcher = OnceLock::new();
        let refused = start_by(&watcher, |_| {
            Err(io::Error::from_raw_os_error(libc::EAGAIN))
        });
        let error = refused.err().expect("no thread");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        let error = error.to_string();
        assert!(
            error.contains("thread that waits for programs to end")
                && error.contains("Resource temporarily unavailable"),
            "{error}"
        );

        let running = start_by(&watcher, backend::start).expect("start");
        let mut child = Command::new("true").spawn().expect("spawn");
        let status = running.register(child.id() as i32).recv();
        assert!(status.expect("told").expect("its status").success());
        drop(child.try_wait());

        start_by(&watcher, |_| panic!("it runs already")).expect("the same one");
    }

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

        let rx = start().expect("start").register_no_wake(pid);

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
