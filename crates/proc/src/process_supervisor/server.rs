use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use crate::process_supervisor::protocol::Msg;

/// Signals the sidecar ignores: everything a terminal or a process-group
/// `kill` sends that would otherwise end or stop it.
///
/// `spawn_sidecar` starts the sidecar with these blocked, and they stay blocked
/// until [`run_supervisor_main`] has ignored them. The exec and the loading of
/// the binary take long enough for the terminal's Ctrl-C to arrive first. With
/// the default disposition still in place, that Ctrl-C would kill the sidecar,
/// and a later `kill -9` of heph would leave nothing to reap the tool.
pub(super) const IGNORED_SIGNALS: [libc::c_int; 9] = [
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGHUP,
    libc::SIGTERM,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

/// Supervisor entry point. Reads `TRACK`/`UNTRACK`/`FUSEROOT` lines from
/// `ipc_fd` until EOF (parent process died) or read error, then:
///   1. SIGKILLs every tracked process group (so no surviving child holds
///      an FD into the FUSE mount).
///   2. Force-unmounts every registered sandboxfuse root.
///
/// It is synchronous and does not use tokio, so the supervisor stays small and
/// depends on nothing that could fail under memory pressure.
pub fn run_supervisor_main(ipc_fd: i32) -> ! {
    // Block SIGPIPE so a closed peer never raises a signal in the supervisor.
    // SAFETY: signal(2) at startup, before any thread exists.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    // The sidecar shares heph's process group, so every signal sent to the
    // group reaches it too: the terminal's Ctrl-C, Ctrl-\, Ctrl-Z and hangup,
    // or a `kill -<pgid>`. Its only job is to outlive heph, and it ends when
    // heph's end of the socket closes. While heph hands the terminal to an
    // entrypoint, a Ctrl-C leaves the entrypoint running. If that Ctrl-C ended
    // the sidecar and heph were then SIGKILLed, nothing would reap the tool.
    for sig in IGNORED_SIGNALS {
        // SAFETY: signal(2) at startup, before any thread exists.
        unsafe {
            libc::signal(sig, libc::SIG_IGN);
        }
    }
    // Only now unblock what `spawn_sidecar` blocked. A signal that arrived
    // during startup is pending, and ignoring a pending signal discards it
    // (POSIX `sigaction`), so it can no longer end or stop the sidecar.
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "building the set and applying it share one initialised sigset_t"
    )]
    // SAFETY: a zeroed sigset_t is valid input to sigemptyset, which fully
    // initialises it; pthread_sigmask on the only thread, with a live set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in IGNORED_SIGNALS {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }

    // SAFETY: ipc_fd was inherited from the parent across exec as the child
    // end of a socketpair created in process_supervisor::init. Ownership is
    // transferred here exactly once.
    let sock = unsafe { UnixStream::from_raw_fd(ipc_fd) };
    let reader = BufReader::new(sock);
    let mut tracked: HashSet<i32> = HashSet::new();
    let mut fuse_roots: HashSet<PathBuf> = HashSet::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        match Msg::parse(&line) {
            Ok(Msg::Track(p)) => {
                tracked.insert(p);
            }
            Ok(Msg::Untrack(p)) => {
                tracked.remove(&p);
            }
            Ok(Msg::FuseRoot(p)) => {
                fuse_roots.insert(p);
            }
            Err(_) => {
                // Ignore a malformed line. Parent and supervisor share a
                // version, so this should only happen on corruption.
            }
        }
    }

    // The parent died (EOF) or the socket failed. Kill everything tracked, with
    // both killpg and kill for each pid:
    //   - killpg only does something if `id` is a session or group leader (the
    //     child called setsid). For pluginexec's shell mode this kills the
    //     whole tree of descendants.
    //   - kill targets the pid itself, for drivers that did not call setsid
    //     (plugingo and pluginnix, which run a single process).
    // A pgid is the pid of its group's leader, and pids are unique on the
    // system, so `id` cannot be the pgid of an unrelated group.
    for id in &tracked {
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "killpg and kill are a paired best-effort reap"
        )]
        // SAFETY: SIGKILL via killpg/kill on ids we recorded; ESRCH for
        // already-dead targets is ignored.
        unsafe {
            libc::killpg(*id, libc::SIGKILL);
            libc::kill(*id, libc::SIGKILL);
        }
    }

    // Unmount the sandboxfuse mounts by force, so a crash of the parent does not
    // leave the kext stuck. This comes after the kills, so that no open fd
    // blocks the unmount. Errors are ignored: the mount may be gone already.
    for root in &fuse_roots {
        let lower = root.join("lower");
        #[cfg(target_os = "linux")]
        {
            drop(
                std::process::Command::new("fusermount3")
                    .arg("-uz")
                    .arg(&lower)
                    .output(),
            );
        }
        #[cfg(target_os = "macos")]
        {
            drop(
                std::process::Command::new("umount")
                    .arg("-f")
                    .arg(&lower)
                    .output(),
            );
        }
    }

    std::process::exit(0);
}
