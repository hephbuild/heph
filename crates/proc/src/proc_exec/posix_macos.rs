//! Starting a child on macOS without a `fork`.
//!
//! Marking heph's descriptors in the child takes a `pre_exec`
//! (`crate::descriptors`), and so does a session of its own (`setsid`). With
//! one, std `fork`s: that copies the map of heph's whole memory and leaves its
//! pages copy-on-write, and heph's threads then fault on each page they write
//! to, again for every child. In a large build that was half of its time.
//!
//! In a `posix_spawn`, which copies nothing, the kernel does both itself
//! (`POSIX_SPAWN_CLOEXEC_DEFAULT`, `POSIX_SPAWN_SETSID`). std uses
//! `posix_spawn` where it can, but has no way to pass it these flags.

use super::{Spec, StdioSpec};
use crate::descriptors;
use crate::process_supervisor::{SpawnAttr, SpawnFileActions};
use libc::{c_char, c_int, c_short};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout};

/// `sys/spawn.h`; the `libc` crate has neither.
const POSIX_SPAWN_SETSID: c_int = 0x0400;
unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: c_int,
    ) -> c_int;
}

/// A child that runs, and heph's ends of its pipes.
pub(super) struct Started {
    pub(super) pid: libc::pid_t,
    pub(super) stdin: Option<ChildStdin>,
    pub(super) stdout: Option<ChildStdout>,
    pub(super) stderr: Option<ChildStderr>,
}

impl From<Child> for Started {
    fn from(child: Child) -> Self {
        Self {
            pid: child.id() as libc::pid_t,
            stdin: child.stdin,
            stdout: child.stdout,
            stderr: child.stderr,
        }
    }
}

/// The files `spec.program` may be, in the order to try them: itself, or its
/// name in each directory of the *child's* `PATH`. `None` when [`start`] cannot
/// do what `spec` asks for, and a `fork` has to:
/// - a controlling terminal, which only the child itself can take;
/// - a path relative to the child's directory, the program's or one in `PATH`:
///   which directory a `posix_spawn` starts from is not documented.
pub(super) fn candidates(spec: &Spec) -> Option<Vec<PathBuf>> {
    if spec.ctty {
        return None;
    }
    if spec.program.is_absolute() {
        return Some(vec![spec.program.clone()]);
    }
    let name = spec.program.as_os_str().as_bytes();
    if name.is_empty() || name.contains(&b'/') {
        return None;
    }
    // The last one counts, as in `Command::envs`.
    let (_, path) = spec.env.iter().rfind(|(var, _)| var == "PATH")?;
    std::env::split_paths(path)
        .map(|dir| dir.is_absolute().then(|| dir.join(&spec.program)))
        .collect()
}

/// Start `spec` as the first of its [`candidates`] that can be. As with
/// `std::process::Command`, `SIGPIPE` is as it is by default.
pub(super) fn start(spec: Spec, candidates: &[PathBuf]) -> io::Result<Started> {
    let looked_up = !spec.program.is_absolute();
    let argv = std::iter::once(spec.program.as_os_str()).chain(spec.args.iter().map(|a| &**a));
    let argv: Vec<CString> = argv.map(c_string).collect::<io::Result<_>>()?;
    // Each variable once, with its last value, as in `Command::envs`.
    let env: BTreeMap<_, _> = spec.env.into_iter().collect();
    let env = env.into_iter().map(|(mut var, value)| {
        var.push("=");
        var.push(value);
        c_string(&var)
    });
    let env: Vec<CString> = env.collect::<io::Result<_>>()?;
    let cwd = c_string(spec.cwd.as_os_str())?;

    let mut actions = SpawnFileActions::new().map_err(io::Error::other)?;
    // The child's ends, open until it has them.
    let mut theirs = Vec::with_capacity(3);
    let stdin = stdio(&mut actions, spec.stdin, 0, &mut theirs)?;
    let stdout = stdio(&mut actions, spec.stdout, 1, &mut theirs)?;
    let stderr = stdio(&mut actions, spec.stderr, 2, &mut theirs)?;
    for &fd in descriptors::inherited() {
        inherit(&mut actions, fd)?;
    }
    // SAFETY: `actions` is initialised; `cwd` is NUL-terminated, and copied.
    check(unsafe { libc::posix_spawn_file_actions_addchdir_np(&mut actions.0, cwd.as_ptr()) })?;

    let mut attr = SpawnAttr::new().map_err(io::Error::other)?;
    let mut flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETSIGDEF;
    if spec.setsid {
        flags |= POSIX_SPAWN_SETSID;
    }
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "the calls share the same initialised objects"
    )]
    // SAFETY: `attr` is initialised, and `sigemptyset` initialises the zeroed
    // set before it is read.
    unsafe {
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGPIPE);
        check(libc::posix_spawnattr_setsigdefault(&mut attr.0, &signals))?;
        check(libc::posix_spawnattr_setflags(
            &mut attr.0,
            flags as c_short,
        ))?;
    }

    let (argv, envp) = (pointers(&argv), pointers(&env));
    let mut failed = libc::ENOENT;
    for candidate in candidates {
        let program = c_string(candidate.as_os_str())?;
        let mut pid = 0;
        // `p` for what `execvp` does and std relies on: a script without a `#!`
        // line is run by `sh`. An absolute path is not looked up.
        // SAFETY: `actions` and `attr` are initialised, `argv` and `envp` end in
        // a null, and the strings they and `program` point to outlive the call.
        let rc = unsafe {
            libc::posix_spawnp(
                &mut pid,
                program.as_ptr(),
                &actions.0,
                &attr.0,
                argv.as_ptr(),
                envp.as_ptr(),
            )
        };
        match rc {
            0 => {
                return Ok(Started {
                    pid,
                    stdin: stdin.map(ChildStdin::from),
                    stdout: stdout.map(ChildStdout::from),
                    stderr: stderr.map(ChildStderr::from),
                });
            }
            // As `execvp`: look on, and remember one that may not be run.
            libc::EACCES if looked_up => failed = rc,
            libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::ENAMETOOLONG if looked_up => {}
            _ => return Err(io::Error::from_raw_os_error(rc)),
        }
    }
    Err(io::Error::from_raw_os_error(failed))
}

/// Have the child's descriptor `target` be `spec`. Returns heph's end of a pipe.
fn stdio(
    actions: &mut SpawnFileActions,
    spec: StdioSpec,
    target: c_int,
    theirs: &mut Vec<OwnedFd>,
) -> io::Result<Option<OwnedFd>> {
    let (end, ours) = match spec {
        StdioSpec::Null => {
            let null = std::fs::File::options()
                .read(target == 0)
                .write(target != 0)
                .open("/dev/null")?;
            (null.into(), None)
        }
        StdioSpec::Inherit => return inherit(actions, target).map(|()| None),
        StdioSpec::Fd(fd) => (fd, None),
        StdioSpec::Piped => {
            let (read, write) = io::pipe()?;
            if target == 0 {
                (read.into(), Some(write.into()))
            } else {
                (write.into(), Some(read.into()))
            }
        }
    };
    // The child's 0–2 are set one by one, so an `end` that is one of them could
    // be overwritten before its turn. A clone is above them.
    let end = if end.as_raw_fd() > 2 {
        end
    } else {
        end.try_clone()?
    };
    // SAFETY: `actions` is initialised, and `end` stays open until the spawn.
    check(unsafe {
        libc::posix_spawn_file_actions_adddup2(&mut actions.0, end.as_raw_fd(), target)
    })?;
    theirs.push(end);
    Ok(ours)
}

/// Pass `fd` on under its own number, if it is one a `fork` and `exec` would.
fn inherit(actions: &mut SpawnFileActions, fd: c_int) -> io::Result<()> {
    if !descriptors::outlives_exec(fd) {
        return Ok(());
    }
    // SAFETY: `actions` is initialised.
    check(unsafe { posix_spawn_file_actions_addinherit_np(&mut actions.0, fd) })
}

/// The `posix_spawn` functions return their error, and leave `errno` alone.
fn check(rc: c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

fn c_string(s: &OsStr) -> io::Result<CString> {
    Ok(CString::new(s.as_bytes())?)
}

/// As C takes a list: ended by a null. Valid for as long as `strings` is.
fn pointers(strings: &[CString]) -> Vec<*mut c_char> {
    let pointers = strings.iter().map(|s| s.as_ptr().cast_mut());
    pointers.chain([std::ptr::null_mut()]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn spec(program: impl Into<PathBuf>, args: &[&str]) -> Spec {
        Spec {
            program: program.into(),
            args: args.iter().map(Into::into).collect(),
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cwd: "/".into(),
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Piped,
            stderr: StdioSpec::Null,
            setsid: true,
            ctty: false,
        }
    }

    /// What a child given `input` wrote, and its wait status.
    fn seen(mut child: Started, input: &str) -> (String, c_int) {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes()).expect("write");
        }
        let mut text = String::new();
        let mut stdout = child.stdout.take().expect("piped");
        stdout.read_to_string(&mut text).expect("read");
        let mut status = 0;
        // SAFETY: a child of this process that nobody else waits for.
        let reaped = unsafe { libc::waitpid(child.pid, &mut status, 0) };
        assert_eq!(reaped, child.pid);
        (text.replace(&child.pid.to_string(), "PID"), status)
    }

    /// Start what `spec` makes both ways, and hold what comes of it to be the
    /// same. Returns that: what the child wrote and its status, or the errno.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "the error is an outcome the test compares"
    )]
    fn both_ways(case: &str, spec: impl Fn() -> Spec) -> Result<(String, c_int), Option<c_int>> {
        let paths = candidates(&spec()).expect("a case that takes no fork");
        let ours = start(spec(), &paths).map(|child| seen(child, "input"));
        let ours = ours.map_err(|e| (e.kind(), e.raw_os_error()));
        let std = super::super::build_command(spec()).and_then(|(mut cmd, _)| cmd.spawn());
        let std = std.map(|child| seen(child.into(), "input"));
        let std = std.map_err(|e| (e.kind(), e.raw_os_error()));
        assert_eq!(ours, std, "{case}: left is posix_spawn, right std");
        ours.map_err(|(_, errno)| errno)
    }

    /// A script without a `#!` line.
    fn script(path: &Path, mode: u32) {
        std::fs::write(path, "echo \"ran $0\" \"$@\"").expect("write");
        std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).expect("chmod");
    }

    /// A child cannot tell which way it was started, and a start that fails says
    /// the same.
    #[test]
    fn a_child_is_started_as_std_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir = dir.path().canonicalize().expect("canonicalize");
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).expect("mkdir");
        script(&dir.join("tool"), 0o755);
        script(&locked.join("tool"), 0o644);
        let at = |path: &str| dir.join(path);
        let on_path = |dirs: &[&Path]| {
            let mut spec = spec("tool", &["x"]);
            spec.env = vec![("PATH".into(), std::env::join_paths(dirs).expect("join"))];
            spec
        };

        let log = std::fs::File::create(at("log")).expect("create");
        let look = "pwd; env | sort | grep -v ^_=; printf '%s|' \"$@\"; \
                    ps -o pgid= -p $$; ls /dev/fd | wc -l; echo log >&2; cat; exit 3";
        for setsid in [true, false] {
            let run = both_ways("everything a child can see", || Spec {
                env: vec![
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    ("TWICE".into(), "first".into()),
                    ("É".into(), "a b=c".into()),
                    ("TWICE".into(), "last".into()),
                ],
                cwd: dir.clone(),
                stdin: StdioSpec::Piped,
                stderr: StdioSpec::Fd(log.try_clone().expect("clone").into()),
                setsid,
                ..spec("/bin/sh", &["-c", look, "sh", "", "a b", "é\n"])
            });
            let (text, status) = run.expect("started");
            assert!(text.contains("|a b|é\n|"), "{text}");
            assert!(text.ends_with("input"), "{text}");
            assert_eq!(text.contains("PID"), setsid, "a group of its own: {text}");
            assert_eq!(libc::WEXITSTATUS(status), 3);
        }

        let log = std::fs::read_to_string(at("log")).expect("read");
        assert_eq!(log, "log\n".repeat(4));

        // A child takes on what the thread that starts it blocks, and not that
        // this process ignores `SIGPIPE`.
        #[expect(clippy::multiple_unsafe_ops_per_block, reason = "one signal set")]
        // SAFETY: `sigemptyset` initialises the set. The thread is this test's.
        unsafe {
            let mut signals: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut signals);
            libc::sigaddset(&mut signals, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        }
        let look = ["-c", "kill -USR1 $$; echo on; kill -PIPE $$"];
        let killed = both_ways("signals", || spec("/bin/sh", &look));
        assert_eq!(killed, Ok(("on\n".to_string(), libc::SIGPIPE)));

        let ran = Ok((format!("ran {} x\n", at("tool").display()), 0));
        let fails = |errno| Err(Some(errno));
        for (path, expected) in [
            ("tool", &ran),
            ("missing", &fails(libc::ENOENT)),
            ("tool/below-a-file", &fails(libc::ENOTDIR)),
            ("locked/tool", &fails(libc::EACCES)),
            ("locked", &fails(libc::EACCES)),
        ] {
            assert_eq!(&both_ways(path, || spec(at(path), &["x"])), expected);
        }

        let (missing, looping, long) = (at("missing"), at("loop"), at(&"x".repeat(300)));
        std::os::unix::fs::symlink("loop", &looping).expect("symlink");
        for bad in [&missing, &locked, &at("tool"), &looping, &long] {
            let path = |dirs: &[&Path]| both_ways(&format!("PATH={dirs:?}"), || on_path(dirs));
            let errno = if *bad == locked {
                libc::EACCES
            } else {
                libc::ENOENT
            };
            assert_eq!(path(&[bad]), fails(errno));
            assert_eq!(path(&[bad, &missing]), fails(errno));
            assert_eq!(path(&[bad, &dir]), ran);
        }

        let no_cwd = || Spec {
            cwd: missing.clone(),
            ..spec("/bin/sh", &["-c", "true"])
        };
        assert_eq!(both_ways("no such cwd", no_cwd), fails(libc::ENOENT));
        let nul = || spec("/bin/sh", &["nul\0byte"]);
        assert_eq!(both_ways("a nul byte", nul), Err(None));
    }

    const CLOSED: &str = "HEPH_PROC_CLOSED_STDIO";

    /// With 0 and 2 closed in this process, new pipes take these numbers, and
    /// an inherited one is closed in the child too. In a process of its own,
    /// since the numbers are the whole process's.
    #[test]
    fn a_child_is_started_with_stdio_closed() {
        if std::env::var_os(CLOSED).is_some() {
            let look = "cat; echo out; echo err >&2; ls /dev/fd | wc -l";
            let look = ["-c", look];
            let inherit = || Spec {
                stdin: StdioSpec::Inherit,
                stderr: StdioSpec::Inherit,
                ..spec("/bin/sh", &look)
            };
            let piped = || Spec {
                stdin: StdioSpec::Piped,
                stderr: StdioSpec::Null,
                ..spec("/bin/sh", &look)
            };
            for fd in [0, 2] {
                // SAFETY: nothing else runs in this process.
                unsafe { libc::close(fd) };
            }
            both_ways("0 and 2 inherited", inherit).expect("started");
            // Not both ways: std loses a pipe whose child's end is 0 already.
            let child = start(piped(), &["/bin/sh".into()]).expect("started");
            assert!(seen(child, "input").0.starts_with("inputout\n"));
            return;
        }
        let name = "proc_exec::posix_macos::tests::a_child_is_started_with_stdio_closed";
        let mut again = std::process::Command::new(std::env::current_exe().expect("current_exe"));
        again.args(["--exact", name, "--test-threads=1"]);
        let out = again.env(CLOSED, "1").output().expect("re-exec");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// What another thread has open, without close-on-exec, as a library may
    /// open it, and what other spawns are in the middle of opening, never shows
    /// up in a child.
    #[test]
    fn a_child_is_given_no_other_descriptor() {
        let list = || {
            let spec = spec("ls", &["/dev/fd"]);
            let paths = candidates(&spec).expect("no fork");
            seen(start(spec, &paths).expect("start"), "").0
        };
        // 0–2, and what `ls` itself opens.
        let alone = list();

        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let mut fds = [0; 2];
                    // SAFETY: `pipe` fills the two numbers, which are this
                    // thread's to close.
                    #[expect(clippy::multiple_unsafe_ops_per_block, reason = "one pipe")]
                    unsafe {
                        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
                        std::thread::yield_now();
                        assert_eq!(fds.map(|fd| libc::close(fd)), [0, 0]);
                    }
                }
            });
            let spawns = || (0..100).filter(|_| list() != alone).count();
            let spawners: Vec<_> = (0..4).map(|_| s.spawn(spawns)).collect();
            let leaks: Vec<_> = spawners.into_iter().map(|t| t.join()).collect();
            done.store(true, Ordering::Relaxed);
            let leaks: usize = leaks.into_iter().map(|n| n.expect("spawner")).sum();
            assert_eq!(
                leaks, 0,
                "children of 400 that were given a stranger's pipe"
            );
        });
    }

    thread_local! {
        /// Of this thread, on which the handler runs: other tests fork too.
        static FORKS: Cell<usize> = const { Cell::new(0) };
    }

    /// The reason for all of this: heph's memory is not copied. Counts what
    /// `spawn` itself does, so it also fails when a spec takes the other way.
    #[test]
    fn a_child_is_started_without_a_fork() {
        extern "C" fn count() {
            FORKS.set(FORKS.get() + 1);
        }
        // SAFETY: the handler only touches a thread-local without a destructor.
        assert_eq!(unsafe { libc::pthread_atfork(Some(count), None, None) }, 0);
        let forks = |program: &str, setsid: bool| {
            let before = FORKS.get();
            let spec = Spec {
                setsid,
                cwd: "/usr/bin".into(),
                ..spec(program, &[])
            };
            drop(super::super::spawn(spec).expect("spawn"));
            FORKS.get() - before
        };
        for setsid in [true, false] {
            assert_eq!(forks("/usr/bin/true", setsid), 0);
            assert_eq!(forks("true", setsid), 0, "looked up in PATH");
        }
        assert_eq!(forks("./true", false), 1, "left to std: the count counts");
    }

    /// What a `posix_spawn` cannot do, or only in a way nobody documents.
    #[test]
    fn the_rest_is_left_to_a_fork() {
        let ctty = Spec {
            ctty: true,
            ..spec("/bin/sh", &[])
        };
        assert_eq!(candidates(&ctty), None);
        for (program, path) in [
            ("./tool", Some("/bin")),
            ("", Some("/bin")),
            ("tool", Some("/bin:")),
            ("tool", Some("bin:/bin")),
            ("tool", None),
        ] {
            let env = path.map(|p| ("PATH".into(), p.into()));
            let spec = Spec {
                env: env.into_iter().collect(),
                ..spec(program, &[])
            };
            assert_eq!(candidates(&spec), None, "{program:?} with PATH={path:?}");
        }
    }
}
