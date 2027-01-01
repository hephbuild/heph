//! macOS kqueue backend for `process_watcher`.
//!
//! One dedicated thread owns one kqueue fd. Each registered pid is
//! added as an `EVFILT_PROC` filter with `NOTE_EXIT | EV_ONESHOT`. New
//! registrations arrive over an `mpsc` channel. The loop drains them
//! once per iteration (unconditionally, before each `kevent` call) and
//! again whenever an `EVFILT_USER` wake-up arrives. The wake-up only
//! lowers latency: a dropped user event delays a registration by at most
//! the 1s `kevent` timeout, and never loses it.
//!
//! `EV_ADD` uses `EV_RECEIPT` to detect `ESRCH` synchronously: the child
//! exited before it could be registered. In that case the thread reaps it
//! inline with `waitpid(WNOHANG)` and answers the caller immediately. If
//! `waitpid` cannot collect the child yet, it waits with the pending ones.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd};
use std::os::unix::process::ExitStatusExt as _;
use std::process::ExitStatus;
use std::sync::mpsc;

use super::Registration;

const WAKE_IDENT: libc::uintptr_t = 0;
const EVENT_BATCH: usize = 64;

/// The children nobody has collected yet, by pid.
type Pending = HashMap<i32, Waiter>;

/// Who waits for a child.
struct Waiter {
    sender: mpsc::Sender<io::Result<ExitStatus>>,
    /// The kernel has said that the child exited. It says so before `waitpid`
    /// can collect the child, and under load that gap can be long. The wait has
    /// no limit: nobody else collects the child, so its status always comes.
    exited: bool,
}

impl Waiter {
    fn new(sender: mpsc::Sender<io::Result<ExitStatus>>, exited: bool) -> Self {
        Self { sender, exited }
    }
}

pub(super) fn start(rx: mpsc::Receiver<Registration>) -> io::Result<super::WakeFn> {
    // SAFETY: kqueue() returns a new fd or -1 on error.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd that nothing else owns.
    let owned = unsafe { OwnedFd::from_raw_fd(kq) };
    let kq = owned.as_raw_fd();

    let user_ev = make_kevent(
        WAKE_IDENT,
        libc::EVFILT_USER,
        libc::EV_ADD | libc::EV_CLEAR,
        0,
        0,
    );
    submit_kevents(kq, &[user_ev])?;

    std::thread::Builder::new()
        .name("heph-child-watcher".into())
        .spawn(move || run_loop(kq, rx))?;
    // From here on the thread and the wake-up use it, until the process ends.
    let kq = owned.into_raw_fd();

    let wake: super::WakeFn = Box::new(move || {
        let trigger = make_kevent(WAKE_IDENT, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, 0);
        // A failed trigger is harmless: the loop drains the channel at its
        // next iteration, at most 1s later.
        drop(submit_kevents(kq, &[trigger]));
    });
    Ok(wake)
}

fn run_loop(kq: i32, rx: mpsc::Receiver<Registration>) {
    let mut pending = Pending::new();
    // SAFETY: kevent is plain-data; zero-init is a valid representation.
    let mut events: [libc::kevent; EVENT_BATCH] = unsafe { std::mem::zeroed() };

    loop {
        // Drain the registrations in every iteration, whatever woke the loop.
        // macOS sometimes drops the EVFILT_USER trigger of `wake()` under
        // load. Without this drain, that registration would stay in the
        // channel with no NOTE_EXIT filter, and `Handle::wait` would block
        // forever. The 1s `kevent` timeout limits the delay.
        drain_registrations(kq, &rx, &mut pending);

        let timeout = poll_after(&pending);
        // SAFETY: kq is a live fd we own; events buffer is owned and sized
        // to EVENT_BATCH; timeout points to a valid stack-local timespec.
        let n = unsafe {
            libc::kevent(
                kq,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                EVENT_BATCH as i32,
                &timeout,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            tracing::error!(error = %err, "process_watcher: kevent failed; thread exiting");
            return;
        }
        let count = usize::try_from(n).unwrap_or(0).min(EVENT_BATCH);
        for ev in events.iter().take(count) {
            if ev.filter == libc::EVFILT_USER {
                // Registers a new pid without waiting for the next iteration.
                // Draining twice is harmless.
                drain_registrations(kq, &rx, &mut pending);
            } else if ev.filter == libc::EVFILT_PROC {
                note_exit(&mut pending, ev.ident as i32);
            }
        }
        poll_pending(&mut pending);
    }
}

/// The kernel has said that the child `pid` exited.
fn note_exit(pending: &mut Pending, pid: i32) {
    if let Some(waiter) = pending.get_mut(&pid) {
        waiter.exited = true;
    }
}

/// The child `pid` exited before the kernel could be asked to watch it.
fn exited_before_watch(
    pending: &mut Pending,
    pid: i32,
    sender: mpsc::Sender<io::Result<ExitStatus>>,
) {
    match collect(pid) {
        Some(result) => drop(sender.send(result)),
        None => drop(pending.insert(pid, Waiter::new(sender, true))),
    }
}

/// How long to wait for events before the next [`poll_pending`].
///
/// Normally one second. macOS can drop `EVFILT_PROC NOTE_EXIT` events without
/// an error when many processes are spawned at once (see `crate::proc_exec`),
/// and only the poll finds those children. The wait is 2 ms while a child has
/// exited but is not collected, because no event says when `waitpid` can.
fn poll_after(pending: &Pending) -> libc::timespec {
    let leaving = pending.values().any(|waiter| waiter.exited);
    libc::timespec {
        tv_sec: if leaving { 0 } else { 1 },
        tv_nsec: if leaving { 2_000_000 } else { 0 },
    }
}

/// Probes every pending pid with `waitpid(WNOHANG)` and resolves those that
/// can be collected. This catches the exits whose `NOTE_EXIT` event the
/// kernel dropped under load.
fn poll_pending(pending: &mut Pending) {
    pending.retain(|&pid, waiter| {
        let Some(result) = collect(pid) else {
            return true;
        };
        if !waiter.exited {
            tracing::debug!(
                pid,
                "process_watcher: backstop poll caught exited pid (kqueue dropped NOTE_EXIT)"
            );
        }
        drop(waiter.sender.send(result));
        false
    });
}

fn drain_registrations(kq: i32, rx: &mpsc::Receiver<Registration>, pending: &mut Pending) {
    while let Ok(reg) = rx.try_recv() {
        // pid is a positive i32 from a freshly-spawned child; treat as
        // unsigned for the kevent ident field.
        let ident = u32::try_from(reg.pid).unwrap_or(0) as libc::uintptr_t;
        let ev = make_kevent(
            ident,
            libc::EVFILT_PROC,
            libc::EV_ADD | libc::EV_ONESHOT | libc::EV_RECEIPT,
            libc::NOTE_EXIT,
            0,
        );
        // SAFETY: kevent is plain-data; zero-init is valid.
        let mut out: [libc::kevent; 1] = unsafe { std::mem::zeroed() };
        // SAFETY: kq live; `ev` lives for the duration of the call;
        // `out` is owned and sized.
        let r = unsafe { libc::kevent(kq, &ev, 1, out.as_mut_ptr(), 1, std::ptr::null()) };
        if r < 0 {
            drop(reg.sender.send(Err(io::Error::last_os_error())));
            continue;
        }
        // EV_RECEIPT guarantees exactly one event back with EV_ERROR set;
        // data is the errno (0 on success).
        let recv = &out[0];
        if recv.flags & libc::EV_ERROR != 0 {
            let errno = recv.data as i32;
            if errno == 0 {
                pending.insert(reg.pid, Waiter::new(reg.sender, false));
            } else if errno == libc::ESRCH {
                exited_before_watch(pending, reg.pid, reg.sender);
            } else {
                drop(reg.sender.send(Err(io::Error::from_raw_os_error(errno))));
            }
        } else {
            pending.insert(reg.pid, Waiter::new(reg.sender, false));
        }
    }
}

/// Collects the child `pid`. The answer is `None` while `waitpid` has no
/// status for it: the child still runs, or it cannot be collected yet.
fn collect(pid: i32) -> Option<io::Result<ExitStatus>> {
    let mut status: libc::c_int = 0;
    // SAFETY: WNOHANG waitpid is non-blocking; pid is one we registered.
    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    if r == 0 {
        return None;
    }
    if r > 0 {
        return Some(Ok(ExitStatus::from_raw(status)));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ECHILD) {
        // The status is lost. Report an error instead of inventing a success.
        return Some(Err(io::Error::other(format!(
            "process_watcher: ECHILD reaping pid {pid}; status lost (no other reaper expected)"
        ))));
    }
    Some(Err(err))
}

fn make_kevent(
    ident: libc::uintptr_t,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: libc::intptr_t,
) -> libc::kevent {
    libc::kevent {
        ident,
        filter,
        flags,
        fflags,
        data,
        udata: std::ptr::null_mut(),
    }
}

fn submit_kevents(kq: i32, evs: &[libc::kevent]) -> io::Result<()> {
    let len: i32 = i32::try_from(evs.len())
        .map_err(|e| io::Error::other(format!("kevent batch too large: {e}")))?;
    // SAFETY: kq live; evs slice owned and sized; len matches.
    let r = unsafe {
        libc::kevent(
            kq,
            evs.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The kernel says that a child exited before `waitpid` can collect it. A
    /// child that still runs stands in for one in that gap: `waitpid` answers
    /// the same for both. Giving up on it fails a target that succeeded.
    #[test]
    fn a_child_that_cannot_be_collected_yet_is_collected_later() {
        let child = std::process::Command::new("sleep").arg("60").spawn();
        let pid = child.expect("spawn").id() as i32;
        let (sender, status) = mpsc::channel();
        let mut pending = Pending::from([(pid, Waiter::new(sender, true))]);

        let gap = Instant::now() + Duration::from_millis(300);
        while Instant::now() < gap {
            poll_pending(&mut pending);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            matches!(status.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "nothing is known about the child yet"
        );
        assert_eq!(poll_after(&pending).tv_sec, 0, "it is asked again soon");

        // SAFETY: a child of this test that nobody has collected.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        let killed = Instant::now();
        while !pending.is_empty() {
            assert!(killed.elapsed() < Duration::from_secs(10), "not collected");
            poll_pending(&mut pending);
            std::thread::sleep(Duration::from_millis(2));
        }
        let status = status.recv().expect("told").expect("its status");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert_eq!(poll_after(&pending).tv_sec, 1);
    }

    /// A child that runs until the test ends.
    struct Running(std::process::Child);

    impl Running {
        fn start() -> Self {
            let child = std::process::Command::new("sleep").arg("60").spawn();
            Self(child.expect("spawn"))
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }

    /// The seconds and nanoseconds until the children are asked again.
    fn asked_again_after(pending: &Pending) -> (libc::time_t, libc::c_long) {
        let timeout = poll_after(pending);
        (timeout.tv_sec, timeout.tv_nsec)
    }

    /// The kernel sends one event per child. If that event does not shorten the
    /// wait, every child in the gap costs a whole second.
    #[test]
    fn a_child_the_kernel_says_has_exited_is_asked_again_soon() {
        let child = Running::start();
        let (sender, _status) = mpsc::channel();
        let mut pending = Pending::from([(child.pid(), Waiter::new(sender, false))]);
        assert_eq!(asked_again_after(&pending), (1, 0));

        note_exit(&mut pending, child.pid());
        assert_eq!(asked_again_after(&pending), (0, 2_000_000));
    }

    /// The kernel refuses to watch a child that has exited, also while
    /// `waitpid` cannot collect it. No event ever comes for such a child.
    #[test]
    fn a_child_that_exited_before_the_watch_waits_with_the_pending_ones() {
        let child = Running::start();
        let (sender, status) = mpsc::channel();
        let mut pending = Pending::new();

        exited_before_watch(&mut pending, child.pid(), sender);
        assert!(
            matches!(status.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "nothing is known about the child yet"
        );
        assert!(pending.contains_key(&child.pid()));
        assert_eq!(asked_again_after(&pending), (0, 2_000_000));
    }
}
