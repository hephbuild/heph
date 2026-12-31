//! Which descriptors a child of heph is given: 0–2, and those heph's own caller
//! passed to heph (`heph run //x -- <(cmd)`). Nothing else heph has open.
//!
//! macOS cannot open a pipe that is close-on-exec from the start: std opens it
//! and then sets the flag, in two syscalls. A child that another thread starts
//! in between is given the write end. The pipe then ends only once that other
//! child is gone too, not when the process it was made for exits. So heph waits
//! for the output of a target that has exited, and waits for ever when the other
//! child waits for something in turn. Accepted sockets have the same gap.
//!
//! The code that opens the pipe cannot close this gap: a plugin's library has
//! its own copy of this crate and of std. So the *child* closes every other
//! descriptor it was given on its way to `exec`, whoever opened it. There are
//! two ways:
//! - In a `posix_spawn` the kernel does it. `proc_exec`, which starts the
//!   targets, uses this way.
//! - [`pass_only_stdio`] is for a command std starts, a few per run. It needs a
//!   `fork`, which costs more when heph holds more memory.
//!
//! Every command heph starts goes through one of the two, except a few. Each
//! exception is listed with its reason in `tests/root/descriptors_gate.rs`,
//! which fails on a new one. A third-party library or a plugin that starts a
//! process itself is not covered.
//!
//! Linux opens each of these close-on-exec in one syscall: std its pipes
//! (`pipe2`) and sockets, the session agent the descriptors it receives
//! (`MSG_CMSG_CLOEXEC`). So [`pass_only_stdio`] does nothing there.
//! [`pass_only_stdio_detached`] acts on both systems: a child that outlives heph
//! must not get even what the caller passed to heph on purpose.

use std::process::Command;

/// Record the descriptors the caller gave this process, so that
/// [`pass_only_stdio`] keeps passing them on. Call at the top of `main`, before
/// anything is opened. A process that never does (a test, an embedder), and a
/// plugin library's own copy of this crate, passes on 0–2 only.
pub fn record_inherited() {
    #[cfg(target_os = "macos")]
    imp::record_inherited();
}

/// Have the child `cmd` starts get 0–2 and what [`record_inherited`] recorded,
/// and no other descriptor. Call it right before the spawn, and before adding a
/// `pre_exec` that lowers the open-file limit.
///
/// On macOS this is a `pre_exec`, so the spawn is a `fork` where std would have
/// used `posix_spawn`. This function calls `prime` of [`crate::fork_safety`] for
/// that. In a large build a `fork` costs heph tens of milliseconds, most of them
/// after it, in page faults. So start what runs once per target through
/// [`crate::proc_exec`].
///
/// The descriptors are marked rather than closed: std reports a failed `exec`
/// through one of them.
pub fn pass_only_stdio(cmd: &mut Command) {
    #[cfg(target_os = "macos")]
    imp::pass_only_stdio(cmd);
    #[cfg(not(target_os = "macos"))]
    let _: &mut Command = cmd;
}

#[cfg(target_os = "macos")]
pub(crate) use imp::{inherited, outlives_exec};

/// Have the child `cmd` starts get 0–2 only, on both systems: for one that
/// outlives heph. What heph's caller passed is a pipe that caller may be reading
/// to its end (`x=$(heph run //t 3>&1)`), so a child that keeps it makes the
/// caller wait for that child too. Call it as [`pass_only_stdio`].
pub fn pass_only_stdio_detached(cmd: &mut Command) {
    #[cfg(target_os = "macos")]
    imp::pass_only(cmd, &[]);
    #[cfg(not(target_os = "macos"))]
    {
        use std::os::unix::process::CommandExt as _;

        // Listed here, since the forked child may not allocate. What is not
        // close-on-exec was there when heph started, so the list is complete.
        let open: Vec<libc::c_int> = std::fs::read_dir("/proc/self/fd")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .filter(|&fd| fd > 2)
            .collect();
        let mark = move || {
            for &fd in &open {
                // SAFETY: async-signal-safe, on a descriptor number of this
                // child's own table. It can only fail on one not open.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            Ok(())
        };
        // SAFETY: the closure runs between fork and exec, allocates nothing and
        // makes only `fcntl` calls.
        unsafe { cmd.pre_exec(mark) };
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use libc::{PROC_PIDLISTFDS, c_int, proc_fdinfo};
    use std::os::fd::RawFd;
    use std::process::Command;
    use std::sync::OnceLock;

    static INHERITED: OnceLock<Vec<RawFd>> = OnceLock::new();

    /// Room for the descriptors other threads open between the count, taken in
    /// the parent, and the `fork`.
    const SLACK: usize = 256;

    pub(super) fn record_inherited() {
        INHERITED.get_or_init(|| {
            let mut buf = buffer();
            let mut found = Vec::new();
            each_open(&mut buf, |fd| {
                if outlives_exec(fd) {
                    found.push(fd);
                }
            });
            found
        });
    }

    /// Whether `fd` is open, and not close-on-exec.
    pub(crate) fn outlives_exec(fd: RawFd) -> bool {
        // SAFETY: only reads the flags of a descriptor number.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        flags >= 0 && flags & libc::FD_CLOEXEC == 0
    }

    pub(super) fn pass_only_stdio(cmd: &mut Command) {
        pass_only(cmd, inherited());
    }

    /// What [`record_inherited`] recorded.
    pub(crate) fn inherited() -> &'static [RawFd] {
        INHERITED.get().map_or(&[], Vec::as_slice)
    }

    /// 0–2 and `keep`.
    pub(super) fn pass_only(cmd: &mut Command, keep: &'static [RawFd]) {
        use std::os::unix::process::CommandExt as _;

        crate::fork_safety::prime();
        // Allocated here: the closure runs in the forked child, which must not.
        let mut buf = buffer();
        let mark = move || {
            each_open(&mut buf, |fd| {
                if !keep.contains(&fd) {
                    // SAFETY: async-signal-safe, on a descriptor number of this
                    // child's own table. It can only fail on one not open.
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                }
            });
            Ok(())
        };
        // SAFETY: the closure runs between fork and exec. It allocates nothing,
        // takes no lock, and makes only plain syscalls (`proc_info`, `fcntl`,
        // `getdtablesize`).
        unsafe { cmd.pre_exec(mark) };
    }

    /// A buffer for [`each_open`], sized for what is open now.
    fn buffer() -> Vec<proc_fdinfo> {
        let empty = proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        let me = std::process::id() as c_int;
        // SAFETY: a null buffer only asks for the size the list needs.
        let bytes = unsafe { libc::proc_pidinfo(me, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        let open = usize::try_from(bytes).unwrap_or(0) / size_of::<proc_fdinfo>();
        vec![empty; open + SLACK]
    }

    /// Call `f` with each open descriptor above 2. Async-signal-safe if `f` is.
    fn each_open(buf: &mut [proc_fdinfo], mut f: impl FnMut(RawFd)) {
        let size = c_int::try_from(size_of_val(buf)).unwrap_or(c_int::MAX);
        // The forked child's own pid when called there: a plain `getpid`.
        let me = std::process::id() as c_int;
        // SAFETY: `buf` is live and writable for `size` bytes.
        let bytes =
            unsafe { libc::proc_pidinfo(me, PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), size) };
        let listed = usize::try_from(bytes).unwrap_or(0) / size_of::<proc_fdinfo>();
        if listed == 0 || listed >= buf.len() {
            // Unreadable, or cut short: try every number there can be. Slow (up
            // to `kern.maxfilesperproc` of them), and complete.
            // SAFETY: a plain syscall without arguments.
            (3..unsafe { libc::getdtablesize() }).for_each(f);
            return;
        }
        buf.iter()
            .take(listed)
            .map(|info| info.proc_fd)
            .filter(|&fd| fd > 2)
            .for_each(&mut f);
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::descriptors::testing::HalfOpenPipe;
        use std::os::fd::AsRawFd as _;

        /// A list that did not fit is not treated as complete.
        #[test]
        fn a_list_cut_short_still_reaches_every_descriptor() {
            let pipe = HalfOpenPipe::open();
            let mut buf = buffer();
            buf.truncate(1);
            let mut seen = false;
            each_open(&mut buf, |fd| seen |= fd == pipe.write_end().as_raw_fd());
            assert!(seen);
        }
    }
}

/// For the tests of every crate that starts a process.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use std::io::{PipeReader, PipeWriter};
    use std::os::fd::AsRawFd as _;
    use std::time::Duration;

    /// A pipe in the state another thread's pipe has between std's two syscalls:
    /// open, and not close-on-exec yet. A child started while it exists hits the
    /// race every time. Without it, 1% of children do when 16 threads spawn at
    /// once.
    #[derive(Debug)]
    pub struct HalfOpenPipe {
        read: PipeReader,
        write: PipeWriter,
    }

    impl HalfOpenPipe {
        #[expect(clippy::expect_used, reason = "a test helper")]
        pub fn open() -> Self {
            let (read, write) = std::io::pipe().expect("pipe");
            // SAFETY: clears the flags of a descriptor this function owns.
            let rc = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, 0) };
            assert_eq!(rc, 0, "clear close-on-exec");
            Self { read, write }
        }

        pub fn write_end(&self) -> &PipeWriter {
            &self.write
        }

        /// Close this process's write end, and return whether the pipe then ends.
        /// It must when no child was given it.
        pub fn ends_once_closed(self) -> bool {
            let Self { read, write } = self;
            drop(write);
            let mut poll = libc::pollfd {
                fd: read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Long enough for a child of another test, between its own fork and
            // exec, to let go of it.
            let ms = Duration::from_secs(3).as_millis() as libc::c_int;
            // SAFETY: one live `pollfd`.
            unsafe { libc::poll(&mut poll, 1, ms) == 1 && poll.revents & libc::POLLHUP != 0 }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::testing::HalfOpenPipe;
    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    const CHILD: &str = "HEPH_PROC_INHERITED_CHILD";

    /// What the caller of heph passed to heph reaches heph's children, as it
    /// does on Linux: `heph run //x -- <(cmd)` names one in its arguments. The
    /// test runs in its own process, since the record is made once per process.
    #[test]
    fn a_descriptor_of_the_caller_is_passed_on() {
        let (read, mut write) = std::io::pipe().expect("pipe");
        write.write_all(b"from the caller").expect("write");
        drop(write);
        let from = read.as_raw_fd();
        let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
        cmd.args([
            "--exact",
            "descriptors::tests::passes_on_fd_9_child",
            "--nocapture",
        ])
        .env(CHILD, "1");
        let give = move || {
            // `dup2` clears close-on-exec on the copy, and does nothing at all
            // when the pipe is 9 already.
            let rc = if from == 9 {
                // SAFETY: async-signal-safe, on this child's own descriptor.
                unsafe { libc::fcntl(9, libc::F_SETFD, 0) }
            } else {
                // SAFETY: as above; both numbers are this child's own.
                unsafe { libc::dup2(from, 9) }
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: the closure makes one async-signal-safe call.
        unsafe { cmd.pre_exec(give) };
        let out = cmd.output().expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Only does anything in the re-executed binary (see above).
    #[test]
    fn passes_on_fd_9_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        record_inherited();
        let pipe = HalfOpenPipe::open();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat <&9; exec sleep 30 <&- >&- 2>&-"])
            .stdout(Stdio::piped());
        pass_only_stdio(&mut cmd);
        let mut child = cmd.spawn().expect("spawn");
        let mut got = String::new();
        let mut stdout = child.stdout.take().expect("piped");
        std::io::Read::read_to_string(&mut stdout, &mut got).expect("read");
        let ended = pipe.ends_once_closed();
        child.kill().expect("kill");
        child.wait().expect("wait");
        assert_eq!(got, "from the caller");
        assert!(ended, "the pipe opened after the record was passed on too");
    }

    const STRANGER: &str = "HEPH_PROC_STRANGER";

    /// `Command::spawn` returns once its own pipe, the one that reports a failed
    /// `exec`, has ended. Nothing bounds that read. Without this crate's marking,
    /// a child that another thread forks before std marks the pipe holds the
    /// spawn up for as long as that child runs.
    ///
    /// Here the process being spawned keeps its end of that pipe, as if it were
    /// not marked yet, and starts the other child itself, the way heph does.
    #[test]
    fn a_spawn_does_not_wait_for_another_child() {
        let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
        cmd.args(["--exact", "descriptors::tests::starts_a_child_and_exits"])
            .env(STRANGER, "1")
            .stdout(Stdio::null());
        let unmark = || {
            // SAFETY: async-signal-safe, on numbers of this child's own table;
            // it can only fail on one not open.
            (3..256).for_each(|fd| unsafe {
                libc::fcntl(fd, libc::F_SETFD, 0);
            });
            Ok(())
        };
        // SAFETY: the closure makes async-signal-safe calls only.
        unsafe { cmd.pre_exec(unmark) };
        let started = std::time::Instant::now();
        let mut child = cmd.spawn().expect("re-exec the test binary");
        let took = started.elapsed();
        assert!(child.wait().expect("wait").success());
        assert!(
            took < std::time::Duration::from_secs(10),
            "the spawn returned after {took:?}, when a stranger's child had ended"
        );
    }

    /// Only does anything in the re-executed binary (see above).
    #[test]
    #[expect(
        clippy::zombie_processes,
        reason = "outliving this process is what the test is about"
    )]
    fn starts_a_child_and_exits() {
        if std::env::var_os(STRANGER).is_none() {
            return;
        }
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("20");
        pass_only_stdio(&mut cmd);
        cmd.spawn().expect("spawn");
    }

    /// A failed `exec` is still the spawn's error: std reports it through a
    /// descriptor that is open in the child until then.
    #[test]
    fn a_missing_program_is_still_not_found() {
        let mut cmd = Command::new("/no/such/program");
        pass_only_stdio(&mut cmd);
        let err = cmd.spawn().expect_err("no such program");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
