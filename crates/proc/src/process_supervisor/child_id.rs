//! Telling a child of this process apart from a later process that was given
//! its number.

/// When a process started, in the system's own units: seconds and microseconds
/// on macOS, clock ticks since boot on Linux. Only ever compared for equality.
/// Set by the fork and kept by an `exec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartTime(u64, u64);

/// A child of this process, by number and start time.
///
/// The number alone is not enough when the owner may reap the process at any
/// moment: the kernel can then give the number to a stranger or to another
/// child of this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildId {
    pid: i32,
    started: StartTime,
}

impl ChildId {
    /// The process that has the number `pid` now, even if it has exited and is
    /// not reaped yet. `None` when there is none, or its start time cannot be
    /// read.
    ///
    /// 0 and 1 are never a child: signalling them reaches the caller's own
    /// group, or init's.
    pub fn of(pid: i32) -> Option<Self> {
        if pid <= 1 {
            return None;
        }
        Some(Self {
            pid,
            started: start_time(pid)?,
        })
    }

    /// `SIGKILL` this process and the group it leads, if it is still an
    /// unreaped child of this process. Returns whether it was signalled.
    ///
    /// A process keeps its number until it is reaped, so the signal reaches
    /// only it and its group. The check that it is a child excludes a stranger
    /// with the same number, and the start time excludes another child with
    /// it. A child that has exited is signalled too, to kill what it left in
    /// its group.
    ///
    /// One race remains: the owner can reap the child between the checks and
    /// the signal, which are a few system calls apart. The signal then reaches
    /// somebody else only if the kernel gives the number out again within that
    /// time, and both kernels give out every other number first (see
    /// `super::kill_group`).
    pub fn kill(self) -> bool {
        let ours = is_unreaped_child(self.pid) && start_time(self.pid) == Some(self.started);
        if ours {
            super::kill_child(self.pid);
        }
        ours
    }
}

/// Whether `pid` is a child of this process that nobody has waited for, running
/// or exited. Asks without reaping it (`WNOWAIT`), so its owner still can.
fn is_unreaped_child(pid: i32) -> bool {
    let Ok(id) = libc::id_t::try_from(pid) else {
        return false;
    };
    loop {
        // SAFETY: a zeroed `siginfo_t` is a valid out-parameter.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a valid idtype/id pair and a live, writable `siginfo_t`.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // 0 whether it runs or has exited; `ECHILD` when it is not a child of
        // this process.
        if rc == 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

#[cfg(target_os = "macos")]
fn start_time(pid: i32) -> Option<StartTime> {
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `proc_bsdinfo` is plain integers and bytes, for which zero is a
    // valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // The 1 also finds a process that has exited and is not reaped yet.
    // SAFETY: the buffer is a `proc_bsdinfo` of exactly the size passed.
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, (&raw mut info).cast(), size) };
    (got == size).then_some(StartTime(info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(target_os = "linux")]
fn start_time(pid: i32) -> Option<StartTime> {
    // Read as bytes: the process chooses the name in it, which need not be
    // UTF-8.
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    start_ticks(&stat)
}

/// Field 22, `starttime`, of a Linux `/proc/<pid>/stat`.
#[cfg(any(target_os = "linux", test))]
fn start_ticks(stat: &[u8]) -> Option<StartTime> {
    // The second field is the process's name in parentheses, and may hold
    // spaces and parentheses itself: count from the last one. The third field
    // is the first after it.
    let name_end = stat.iter().rposition(|b| *b == b')')?;
    let ticks = stat
        .get(name_end + 1..)?
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .nth(22 - 3)?;
    let ticks = std::str::from_utf8(ticks).ok()?.parse().ok()?;
    Some(StartTime(ticks, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    /// A shell leading a group of its own, with a `cat` in it that answers what
    /// is written to it. Killed and reaped when dropped.
    struct Group {
        shell: Child,
        /// The `cat`'s number: this process's grandchild.
        cat: i32,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    impl Group {
        fn start() -> Self {
            let mut shell = Command::new("/bin/sh")
                // `&` would give the `cat` /dev/null to read.
                .args(["-c", "exec 3<&0; cat <&3 & echo $!; wait"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .expect("start a shell");
            let stdin = shell.stdin.take().expect("stdin");
            let mut stdout = BufReader::new(shell.stdout.take().expect("stdout"));
            let mut line = String::new();
            stdout.read_line(&mut line).expect("read the cat's pid");
            Self {
                shell,
                cat: line.trim().parse().expect("a pid"),
                stdin,
                stdout,
            }
        }

        fn leader(&self) -> i32 {
            i32::try_from(self.shell.id()).expect("pid")
        }

        /// Whether the `cat` is alive and answers.
        fn answers(&mut self) -> bool {
            let mut line = String::new();
            self.stdin.write_all(b"ping\n").is_ok()
                && self.stdout.read_line(&mut line).is_ok()
                && line == "ping\n"
        }

        /// Returns once nobody in the group is left to hold its output.
        fn wait_gone(&mut self) {
            let mut rest = Vec::new();
            self.stdout.read_to_end(&mut rest).expect("read to the end");
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            // SAFETY: a group this test started. Its leader may be reaped; the
            // `cat` in it is alive then, which keeps the number.
            unsafe { libc::killpg(self.leader(), libc::SIGKILL) };
            drop(self.shell.wait());
        }
    }

    #[test]
    fn a_child_is_killed_with_its_whole_group() {
        let mut group = Group::start();
        assert!(ChildId::of(group.leader()).expect("a child").kill());
        let status = group.shell.wait().expect("still ours to wait for");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        group.wait_gone();
    }

    /// A child that has exited and was not reaped still has its number, so what
    /// it left running in its group is killed.
    #[test]
    fn what_an_unreaped_child_left_behind_is_killed() {
        let mut group = Group::start();
        let id = ChildId::of(group.leader()).expect("a child");
        // SAFETY: the shell alone, which this test started and has not reaped.
        unsafe { libc::kill(group.leader(), libc::SIGKILL) };
        // Exited, and left unreaped.
        // SAFETY: a zeroed `siginfo_t` is a valid out-parameter.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a valid idtype/id pair and a live, writable `siginfo_t`.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                group.shell.id(),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(rc, 0);
        assert!(group.answers());
        assert_eq!(ChildId::of(group.leader()), Some(id), "the same process");
        assert!(id.kill());
        group.wait_gone();
    }

    /// A number that was given out again belongs to another process, which must
    /// not be signalled.
    #[test]
    fn nobody_else_with_its_number_is_signalled() {
        let mut group = Group::start();

        // A stranger: only the check that it is a child of this process
        // excludes it.
        let stranger = ChildId::of(group.cat).expect("a live process");
        assert!(!stranger.kill());

        // Another child of ours, started at another time.
        let leader = ChildId::of(group.leader()).expect("a child");
        let earlier = ChildId {
            started: StartTime(leader.started.0 - 1, leader.started.1),
            ..leader
        };
        assert!(!earlier.kill());

        assert!(group.answers());
    }

    #[test]
    fn a_reaped_child_is_not_signalled() {
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("start cat");
        let pid = i32::try_from(child.id()).expect("pid");
        let id = ChildId::of(pid).expect("a child");
        child.wait().expect("wait");
        assert!(!id.kill());
        assert_eq!(ChildId::of(pid), None);
    }

    #[test]
    fn numbers_that_name_no_child_are_none() {
        for pid in [i32::MIN, -1, 0, 1, i32::MAX] {
            assert_eq!(ChildId::of(pid), None, "{pid}");
        }
    }

    #[test]
    fn linux_start_ticks_are_read_past_any_name() {
        // Fields 3 to 24 of a real line; `starttime` is 8915.
        let rest = "S 1 77 77 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 8915 1000 25";
        for name in ["sh", "a b", ") S 1 2 (", "(sd-pam)", "x\ny", ""] {
            let line = format!("77 ({name}) {rest}\n");
            assert_eq!(
                start_ticks(line.as_bytes()),
                Some(StartTime(8915, 0)),
                "{name:?}"
            );
        }
        // A name need not be valid UTF-8.
        let mut line = b"77 (\xff\xfe) ".to_vec();
        line.extend_from_slice(rest.as_bytes());
        assert_eq!(start_ticks(&line), Some(StartTime(8915, 0)));
        for bad in ["", "77", "77 (sh", "77 (sh)", "77 (sh) S 1 77"] {
            assert_eq!(start_ticks(bad.as_bytes()), None, "{bad:?}");
        }
    }
}
