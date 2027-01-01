//! Starting a child on macOS without a `fork`.
//!
//! Two things need a `pre_exec` with std: marking heph's descriptors in the
//! child (`crate::descriptors`), and giving the child its own session
//! (`setsid`). With a `pre_exec`, std `fork`s. A `fork` copies the map of
//! heph's whole memory and leaves its pages copy-on-write. heph's threads then
//! fault on each page they write to, again for every child. That can take half
//! of the time of a large build.
//!
//! A `posix_spawn` copies nothing, and the kernel does both things itself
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
use std::sync::Once;

/// `sys/syslimits.h`: `posix_spawn` takes no descriptor from this number on,
/// even where the process may open that many.
const OPEN_MAX: c_int = 10240;

/// `sys/spawn.h`; the `libc` crate has neither, nor `OPEN_MAX`.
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
/// do what `spec` asks for, and a `fork` is needed:
/// - The child gets a controlling terminal, which only the child itself can
///   take.
/// - The program, or a directory in `PATH`, is relative to the child's
///   directory. As std notes, a `posix_spawn` that also changes directory can
///   start such a program and still return `ENOENT`. That leaves a child that
///   nobody tracks.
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

/// Start `spec` as the first of its [`candidates`] that can be started. Uses a
/// `fork` when the child needs a descriptor that `posix_spawn` refuses.
pub(super) fn start(spec: Spec, candidates: &[PathBuf]) -> io::Result<Started> {
    static SAID: Once = Once::new();
    start_below(OPEN_MAX, &SAID, spec, candidates)
}

/// [`start`], where `posix_spawn` is given only descriptors below `max`, and
/// `said` is whether the user knows that a `fork` was needed.
fn start_below(
    max: c_int,
    said: &Once,
    mut spec: Spec,
    candidates: &[PathBuf],
) -> io::Result<Started> {
    let stdin = open(&mut spec.stdin, 0)?;
    let stdout = open(&mut spec.stdout, 1)?;
    let stderr = open(&mut spec.stderr, 2)?;
    // Only now are the numbers known.
    let refused = [&spec.stdin, &spec.stdout, &spec.stderr]
        .iter()
        .any(|stdio| matches!(stdio, StdioSpec::Fd(fd) if fd.as_raw_fd() >= max))
        || descriptors::inherited().iter().any(|&fd| fd >= max);
    let pid = if refused {
        said.call_once(|| {
            tracing::warn!(
                limit = max,
                "heph has too many files open for macOS's fast way to start a program: \
                 the build stays correct, but can take up to about twice as long"
            );
        });
        super::build_command(spec)?.0.spawn()?.id() as libc::pid_t
    } else {
        posix_spawn(spec, candidates)?
    };
    Ok(Started {
        pid,
        stdin: stdin.map(ChildStdin::from),
        stdout: stdout.map(ChildStdout::from),
        stderr: stderr.map(ChildStderr::from),
    })
}

/// [`start`], once each stdio is an `Fd` above 2 or `Inherit`. As with
/// `std::process::Command`, the child gets the default action for `SIGPIPE`.
fn posix_spawn(spec: Spec, candidates: &[PathBuf]) -> io::Result<libc::pid_t> {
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
    for (stdio, target) in [(&spec.stdin, 0), (&spec.stdout, 1), (&spec.stderr, 2)] {
        let StdioSpec::Fd(end) = stdio else {
            inherit(&mut actions, target)?;
            continue;
        };
        // SAFETY: `actions` is initialised, and `spec` keeps `end` open until
        // the child has it.
        check(unsafe {
            libc::posix_spawn_file_actions_adddup2(&mut actions.0, end.as_raw_fd(), target)
        })?;
    }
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
        // Check first: a `posix_spawn` that fails has still made a process, and
        // copied every descriptor of heph for it.
        if looked_up && candidate.metadata().is_err() {
            continue;
        }
        let program = c_string(candidate.as_os_str())?;
        let mut pid = 0;
        // `posix_spawnp`, because like `execvp` it runs a script without a `#!`
        // line with `sh`, which std relies on. It does not look up an absolute
        // path.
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
            0 => return Ok(pid),
            // As `execvp` does: try the next one, and remember that one exists
            // but may not be run.
            libc::EACCES if looked_up => failed = rc,
            libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::ENAMETOOLONG if looked_up => {}
            _ => return Err(io::Error::from_raw_os_error(rc)),
        }
    }
    // If the child's directory is the cause, return that error instead.
    spec.cwd.join(".").metadata()?;
    Err(io::Error::from_raw_os_error(failed))
}

/// Open what the child gets as its descriptor `target`. Afterwards `stdio` is an
/// `Fd` above 2, or still `Inherit`. Returns heph's end of a pipe.
fn open(stdio: &mut StdioSpec, target: c_int) -> io::Result<Option<OwnedFd>> {
    let (end, ours) = match std::mem::replace(stdio, StdioSpec::Inherit) {
        StdioSpec::Null => {
            let null = std::fs::File::options()
                .read(target == 0)
                .write(target != 0)
                .open("/dev/null")?;
            (null.into(), None)
        }
        StdioSpec::Inherit => return Ok(None),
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
    *stdio = StdioSpec::Fd(if end.as_raw_fd() > 2 {
        end
    } else {
        end.try_clone()?
    });
    Ok(ours)
}

/// Pass `fd` on under its own number, if a `fork` and `exec` would pass it on.
fn inherit(actions: &mut SpawnFileActions, fd: c_int) -> io::Result<()> {
    if !descriptors::outlives_exec(fd) {
        return Ok(());
    }
    // SAFETY: `actions` is initialised.
    check(unsafe { posix_spawn_file_actions_addinherit_np(&mut actions.0, fd) })
}

/// The `posix_spawn` functions return their error and do not set `errno`.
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

/// `strings` as a C list, which ends in a null. Valid for as long as `strings`
/// is.
fn pointers(strings: &[CString]) -> Vec<*mut c_char> {
    let pointers = strings.iter().map(|s| s.as_ptr().cast_mut());
    pointers.chain([std::ptr::null_mut()]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Read as _, Write as _};
    use std::os::fd::FromRawFd as _;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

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

    /// Start what `spec` makes both ways, and assert that the outcome is the
    /// same. Returns it: what the child wrote and its status, or the errno.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "the error is an outcome the test compares"
    )]
    fn both_ways(case: &str, spec: impl Fn() -> Spec) -> Result<(String, c_int), Option<c_int>> {
        let paths = candidates(&spec()).expect("a case that takes no fork");
        // Don't warn from here: `tracing` turns a warning off for the whole
        // process when a thread without a subscriber is the first to reach it.
        let said = Once::new();
        said.call_once(|| {});
        let ours = start_below(high(), &said, spec(), &paths).map(|child| seen(child, "input"));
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

    /// A child cannot tell which way it was started, and a start that fails gives
    /// the same error. Only a damaged executable differs: `posix_spawn` refuses
    /// it, while a forked child starts and is killed.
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

        // A child inherits the signals that the thread that starts it blocks. It
        // does not inherit that this process ignores `SIGPIPE`.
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
        let unsearchable = at("unsearchable");
        std::fs::create_dir(&unsearchable).expect("mkdir");
        // Readable, or the `TempDir` could not be removed.
        std::fs::set_permissions(&unsearchable, PermissionsExt::from_mode(0o600)).expect("chmod");
        for bad in [
            &missing,
            &locked,
            &at("tool"),
            &looping,
            &long,
            &unsearchable,
        ] {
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

        for (cwd, errno) in [
            (&missing, libc::ENOENT),
            (&at("tool"), libc::ENOTDIR),
            (&looping, libc::ELOOP),
            (&long, libc::ENAMETOOLONG),
            (&unsearchable, libc::EACCES),
        ] {
            for program in ["/bin/sh", "sh"] {
                let in_cwd = || Spec {
                    cwd: cwd.clone(),
                    ..spec(program, &["-c", "true"])
                };
                let case = format!("{program} in {cwd:?}");
                assert_eq!(both_ways(&case, in_cwd), fails(errno));
            }
        }
        let nul = || spec("/bin/sh", &["nul\0byte"]);
        assert_eq!(both_ways("a nul byte", nul), Err(None));
    }

    /// These tests treat a descriptor from this number on as refused. It is
    /// [`OPEN_MAX`], or a low number where a process cannot have one that high
    /// (CI's macOS machines), so that the `fork` is tested there too.
    fn high() -> c_int {
        let mut most: c_int = 0;
        let mut size = std::mem::size_of_val(&most);
        // SAFETY: the name is NUL-terminated, and `most` is `size` bytes long.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&raw mut most).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        let possible = most > OPEN_MAX && nofile().rlim_max > OPEN_MAX as libc::rlim_t;
        if possible { OPEN_MAX } else { 1_000 }
    }

    fn nofile() -> libc::rlimit {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is valid for the call.
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        limit
    }

    /// A clone of `file` with a number from [`high`] on, as in a heph that holds
    /// very many descriptors. Raises this process's soft limit if needed and
    /// leaves it raised. No other test depends on that limit.
    fn numbered_high(file: &std::fs::File, command: c_int) -> OwnedFd {
        let high = high();
        let mut limit = nofile();
        // Room for the clones that other threads make meanwhile.
        let enough = limit
            .rlim_max
            .min(libc::rlim_t::from(high.unsigned_abs()) + 200);
        if limit.rlim_cur < enough {
            limit.rlim_cur = enough;
            // SAFETY: `limit` is valid for the call.
            let raised = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
            assert_eq!(raised, 0, "{}", io::Error::last_os_error());
        }
        #[expect(clippy::multiple_unsafe_ops_per_block, reason = "one descriptor")]
        // SAFETY: the clone is nobody else's, so it is this function's to give
        // away.
        unsafe {
            let fd = libc::fcntl(file.as_raw_fd(), command, high);
            assert!(fd >= high, "{}", io::Error::last_os_error());
            OwnedFd::from_raw_fd(fd)
        }
    }

    /// Apple's `posix_spawn` takes no descriptor from 10,240 on, whatever the
    /// limit is, and heph holds one for each cached artifact in use.
    #[test]
    fn a_child_is_given_a_descriptor_with_a_high_number() {
        let log = tempfile::tempfile().expect("tempfile");
        let run = || Spec {
            stdin: StdioSpec::Piped,
            stderr: StdioSpec::Fd(numbered_high(&log, libc::F_DUPFD_CLOEXEC)),
            ..spec("sh", &["-c", "cat; echo log >&2; ls /dev/fd | wc -l"])
        };
        let (text, status) = both_ways("a high stderr", run).expect("started");
        assert!(text.starts_with("input"), "{text}");
        assert_eq!(status, 0);
        assert_eq!(log.metadata().expect("metadata").len(), 8, "log, twice");
    }

    const CLOSED: &str = "HEPH_PROC_CLOSED_STDIO";

    /// With 0 and 2 closed in this process, new pipes take these numbers, and
    /// an inherited one is closed in the child too. The test runs in a process
    /// of its own, because all threads of a process share these numbers.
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
            // Not both ways: std loses a pipe when the child's end is already 0.
            let child = start(piped(), &["/bin/sh".into()]).expect("started");
            assert!(seen(child, "input").0.starts_with("inputout\n"));

            // What heph's caller passed, as `heph run //t 20000>log`.
            let null = std::fs::File::open("/dev/null").expect("open");
            let passed = numbered_high(&null, libc::F_DUPFD);
            descriptors::record_inherited();
            let look = format!("test -e /dev/fd/{} && echo passed", passed.as_raw_fd());
            let look = ["-c", &look];
            let run = both_ways("a high one inherited", || spec("/bin/sh", &look));
            assert_eq!(run, Ok(("passed\n".to_string(), 0)));
            return;
        }
        let name = "proc_exec::posix_macos::tests::a_child_is_started_with_stdio_closed";
        let mut again = std::process::Command::new(std::env::current_exe().expect("current_exe"));
        again.args(["--exact", name, "--test-threads=1"]);
        let out = again.env(CLOSED, "1").output().expect("re-exec");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// A child does not get what another thread has open without close-on-exec,
    /// as a library may open it. It does not get what other spawns are in the
    /// middle of opening either.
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
        /// Counts per thread, because other tests fork too. The handler runs on
        /// the thread that forks.
        static FORKS: Cell<usize> = const { Cell::new(0) };
    }

    /// Starting a child must not copy heph's memory. Counts the forks of `spawn`
    /// itself, so it also fails when a spec is needlessly left to the `fork`.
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
        let null = std::fs::File::open("/dev/null").expect("open");
        let given = || StdioSpec::Fd(numbered_high(&null, libc::F_DUPFD_CLOEXEC));
        let (log, said) = (Log::default(), Once::new());
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone());
        let _logged = hcore::blocking::set_default(&subscriber.finish().into());
        let forks_with = |stdin| {
            let before = FORKS.get();
            let spec = Spec {
                stdin,
                ..spec("/usr/bin/true", &[])
            };
            start_below(high(), &said, spec, &["/usr/bin/true".into()]).expect("start");
            FORKS.get() - before
        };
        let warnings = || {
            let log = log.0.lock().expect("log");
            String::from_utf8_lossy(&log).matches("WARN").count()
        };
        assert_eq!((forks_with(StdioSpec::Null), warnings()), (0, 0));
        for _ in 0..2 {
            assert_eq!(forks_with(given()), 1, "a descriptor posix_spawn refuses");
        }
        assert_eq!(warnings(), 1, "the user learns once why the build is slow");
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let log = self.0.lock();
            log.unwrap_or_else(std::sync::PoisonError::into_inner)
                .write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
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
