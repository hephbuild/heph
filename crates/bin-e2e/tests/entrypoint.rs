#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `entrypoint = True` through the shipped binary: what only a real process can
//! show. A failing program makes heph exit 1 (130 when heph received the
//! stop), its own status on stderr, and stdin reaches the program untouched.
//!
//! Everything about the closure, caching and refusals is in-process, in
//! `crates/e2e/tests/entrypoint.rs`.

mod common;

use common::{Dist, Workspace, describe};
use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::Stdio;
use std::time::Duration;

const BUILD: &str = r#"
target(name = "code", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c", "exit \"$1\"", "sh"], args = True)
target(name = "cat", driver = "exec", entrypoint = True, run = ["/bin/cat"])
target(name = "die", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c", "ulimit -c 0; kill -s \"$1\" $$", "sh"], args = True)
"#;

fn workspace() -> anyhow::Result<Workspace> {
    let ws = Workspace::new()?;
    ws.write("app/BUILD", BUILD)?;
    Ok(ws)
}

/// Run `cmd` to completion with both streams captured, bounded by
/// [`common::RUN_DEADLINE`].
fn output(mut cmd: std::process::Command) -> anyhow::Result<std::process::Output> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    common::wait_output(child, common::RUN_DEADLINE)
}

/// `heph <args>` started by `/bin/sh -c '<setup>; exec heph …'`: a caller
/// that changed its own state (a trap, a limit) before running heph, with the
/// workspace's environment.
fn via_shell(ws: &Workspace, dist: &Dist, setup: &str, args: &[&str]) -> std::process::Command {
    let envs: Vec<_> = ws
        .cmd(dist, &[])
        .get_envs()
        .filter_map(|(k, v)| v.map(|v| (k.to_os_string(), v.to_os_string())))
        .collect();
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args(["-c", &format!("{setup}; exec \"$0\" \"$@\"")])
        .arg(dist.heph())
        .args(args)
        .current_dir(ws.root())
        .envs(envs);
    cmd
}

/// Arguments on a target whose def does not resolve report why it does not,
/// exactly as a run without arguments does: "not an entrypoint" is only ever
/// said of a target that resolved and is not one.
#[test]
fn args_on_an_unresolved_target_report_the_real_error() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    ws.write(
        "bad/BUILD",
        r#"target(name = "broken", driver = "bash", entrypoint = True, run = "true", out = "o")
"#,
    )?;
    ws.write(
        "plain/BUILD",
        r#"target(name = "built", driver = "bash", run = "true")
"#,
    )?;

    let bare = ws.run(&dist, &["run", "//bad:broken"])?;
    assert!(!bare.status.success(), "{}", describe(&bare));
    let bare_err = String::from_utf8_lossy(&bare.stderr).into_owned();
    assert!(bare_err.contains("`out`"), "{}", describe(&bare));

    let out = ws.run(&dist, &["run", "//bad:broken", "--", "a"])?;
    assert_eq!(out.status.code(), bare.status.code(), "{}", describe(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("is not one"), "{}", describe(&out));
    assert!(
        err.contains("`out`"),
        "the def's own error: {}",
        describe(&out)
    );

    let out = ws.run(&dist, &["run", "//plain:built", "--", "a"])?;
    assert!(!out.status.success(), "{}", describe(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("is not one"), "{}", describe(&out));
    Ok(())
}

/// A program that exits 0 makes heph exit 0; any other code makes it exit 1
/// (U15), and the program's own code is on stderr, never on stdout.
#[test]
fn entrypoint_tool_exit_5_exits_1() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    let out = ws.run(&dist, &["run", "//app:code", "--", "0"])?;
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    for code in [1, 2, 5, 125, 127, 130, 255] {
        let out = ws.run(&dist, &["run", "//app:code", "--", &code.to_string()])?;
        assert_eq!(
            out.status.code(),
            Some(1),
            "tool {code}\n{}",
            describe(&out)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("✗ //app:code · exit status: {code}")),
            "tool {code}: its status on stderr\n{}",
            describe(&out)
        );
        assert!(out.stdout.is_empty(), "tool {code}\n{}", describe(&out));
    }
    Ok(())
}

/// Piped stdin — binary, every byte value — reaches the program exactly, with
/// its EOF; heph reads none of it.
#[test]
fn entrypoint_stdin_passes_through() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    let input: Vec<u8> = (0..=255u8).cycle().take(256 * 64).collect();
    let mut child = ws
        .cmd(&dist, &["run", "//app:cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = {
        let input = input.clone();
        std::thread::spawn(move || {
            stdin.write_all(&input)?;
            drop(stdin);
            std::io::Result::Ok(())
        })
    };
    let out = common::wait_output(child, common::RUN_DEADLINE)?;
    writer
        .join()
        .map_err(|_panic| anyhow::anyhow!("the stdin writer panicked"))??;
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        out.stdout == input,
        "stdout differs from stdin ({} vs {} bytes)",
        out.stdout.len(),
        input.len()
    );
    Ok(())
}

/// An entrypoint with `approval` and no TUI: the answer is `--auto-approve` and
/// never read from stdin, which is the program's. Refused, the run leaves every
/// byte for the next reader; approved, the program gets them all. Neither puts
/// a word of the approval on stdout.
#[test]
fn approval_never_reads_the_programs_stdin() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    ws.write(
        "gated/BUILD",
        r#"target(name = "plan", driver = "bash", run = "echo the-plan > $OUT", out = "plan.txt")
target(name = "cat", driver = "bash", entrypoint = True, deps = {"plan": ":plan"},
       approval = {"required": True, "notice": ["plan"]}, run = "echo program; cat")
"#,
    )?;
    ws.write("data", "y\ny\nrest\n")?;
    let run = |args: &str| {
        output(via_shell(
            &ws,
            &dist,
            &format!(r#"exec <data; "$0" run //gated:cat {args}; echo "status=$?"; exec cat"#),
            &[],
        ))
    };
    for mode in ["--raw", "--no-tui"] {
        let refused = run(mode)?;
        assert_eq!(
            String::from_utf8_lossy(&refused.stdout),
            "status=1\ny\ny\nrest\n",
            "{mode}: {}",
            describe(&refused)
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("pass --auto-approve"),
            "{mode}: {}",
            describe(&refused)
        );

        let approved = run(&format!("{mode} --auto-approve"))?;
        assert_eq!(
            String::from_utf8_lossy(&approved.stdout),
            "program\ny\ny\nrest\nstatus=0\n",
            "{mode}: {}",
            describe(&approved)
        );
    }
    Ok(())
}

/// A descriptor above 2 the caller gave heph reaches the program, on macOS too,
/// where heph's children are given nothing else of heph's
/// (`hproc::descriptors`): `heph run //x -- <(cmd)` is one.
#[test]
fn entrypoint_gets_a_descriptor_of_the_caller() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    ws.write(
        "fd/BUILD",
        r#"target(name = "nine", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c", "cat <&9"])
"#,
    )?;
    ws.write("given", "from the caller")?;
    let out = output(via_shell(&ws, &dist, "exec 9<given", &["run", "//fd:nine"]))?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "from the caller",
        "{}",
        describe(&out)
    );
    Ok(())
}

/// A program killed by a signal heph never received — it signals itself —
/// makes heph exit 1, not die of the signal (U19), even an INT or a TERM:
/// only a stop heph receives is a cancel. heph dumps no core of its own even
/// when the caller allows one, and the signal is on stderr.
#[test]
fn entrypoint_tool_killed_by_signal_exits_1() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    for (name, number) in [
        ("INT", 2),
        ("QUIT", 3),
        ("ABRT", 6),
        ("KILL", 9),
        ("SEGV", 11),
        ("PIPE", 13),
        ("TERM", 15),
    ] {
        // heph under an unlimited core limit; the program lowers its own, so
        // only a heph core could appear.
        let out = output(via_shell(
            &ws,
            &dist,
            "ulimit -c \"$(ulimit -H -c)\"",
            &["run", "//app:die", "--", name],
        ))?;
        assert_eq!(out.status.code(), Some(1), "SIG{name}\n{}", describe(&out));
        assert!(!out.status.core_dumped(), "SIG{name}: heph dumped core");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!(
                "✗ //app:die · killed by signal {number} (SIG{name})"
            )),
            "SIG{name}: the tool's signal on stderr\n{}",
            describe(&out)
        );
    }
    Ok(())
}

/// Under `--raw` the exit is transparent: heph exits with the program's own
/// code, and dies of the signal that killed it (without a core of its own),
/// where a plain run exits 1. A TERM at heph is relayed and kills the tool,
/// so heph dies of TERM rather than exiting 130. The stderr line still names
/// the tool's status. Every signal the plain-run test covers is covered here.
#[test]
fn raw_entrypoint_exits_as_the_tool() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = workspace()?;
    for code in [0, 1, 2, 5, 125, 127, 130, 255] {
        let out = ws.run(
            &dist,
            &["run", "--raw", "//app:code", "--", &code.to_string()],
        )?;
        assert_eq!(
            out.status.code(),
            Some(code),
            "tool {code}\n{}",
            describe(&out)
        );
        if code != 0 {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(&format!("✗ //app:code · exit status: {code}")),
                "tool {code}: its status on stderr\n{}",
                describe(&out)
            );
        }
    }
    // ABRT and SEGV dump core by default: heph must not dump one of its own
    // (a macOS crash report for heph's ABRT is accepted). KILL, which no
    // disposition can change, needs no reset before the re-raise. PIPE is ignored
    // by heph from before `main`: only a reset to the default action before the
    // re-raise makes heph die of it rather than carry on and exit.
    for (name, number) in [
        ("INT", 2),
        ("QUIT", 3),
        ("ABRT", 6),
        ("KILL", 9),
        ("SEGV", 11),
        ("PIPE", 13),
        ("TERM", 15),
    ] {
        let out = output(via_shell(
            &ws,
            &dist,
            "ulimit -c \"$(ulimit -H -c)\"",
            &["run", "--raw", "//app:die", "--", name],
        ))?;
        assert_eq!(
            out.status.signal(),
            Some(number),
            "SIG{name}\n{}",
            describe(&out)
        );
        assert!(!out.status.core_dumped(), "SIG{name}: heph dumped core");
    }

    ws.write("hold/BUILD", TRAP_BUILD)?;
    let pid_file = ws.root().join("hold.pid");
    let mut child = ws
        .cmd(&dist, &["run", "--raw", "//hold:hold"])
        .env("HEPH_E2E_PID", &pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let tool = read_pid(&pid_file);
    common::signal(i32::try_from(child.id())?, SIGTERM);
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "heph outlived its TERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.signal(), Some(SIGTERM), "the tool died of the TERM");
    assert!(!common::alive(tool), "the tool is gone with heph");
    Ok(())
}

const SIGTERM: i32 = libc::SIGTERM;

/// The tool reports its SIGINT, SIGTTOU, SIGTTIN, SIGQUIT and SIGPIPE
/// dispositions. heph itself ignores TTOU/TTIN and PIPE (std, before `main`)
/// and handles INT and QUIT, so a child that merely inherited heph's state
/// would read `IGNORE IGNORE IGNORE DEFAULT IGNORE` (handlers reset to default
/// across exec, ignores do not) whatever the caller gave.
const DISPOSITIONS_BUILD: &str = r#"
target(name = "disp", driver = "exec", entrypoint = True,
       run = ["/usr/bin/perl", "-e",
              "print join(q( ), map { $SIG{$_} // q(DEFAULT) } qw(INT TTOU TTIN QUIT PIPE)), qq(\n)"])
"#;

/// The tool starts with the dispositions heph inherited, not heph's own (N4,
/// E9, R8): under a `nohup`-like caller SIGINT (and here TTOU/TTIN) stay
/// ignored, as does a SIGPIPE ignored with `trap '' PIPE` — recorded before
/// std's runtime ignores it, so X6 is no longer a limit; under a plain shell
/// every one is default, although heph ignores TTOU/TTIN and PIPE and handles
/// INT/QUIT itself.
#[test]
fn entrypoint_keeps_inherited_dispositions() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.write("app/BUILD", DISPOSITIONS_BUILD)?;

    let out = ws.run(&dist, &["run", "//app:disp"])?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "DEFAULT DEFAULT DEFAULT DEFAULT DEFAULT\n",
        "plain caller\n{}",
        describe(&out)
    );

    let out = output(via_shell(
        &ws,
        &dist,
        "trap '' INT TTOU TTIN",
        &["run", "//app:disp"],
    ))?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "IGNORE IGNORE IGNORE DEFAULT DEFAULT\n",
        "caller ignored INT, TTOU and TTIN\n{}",
        describe(&out)
    );

    let out = output(via_shell(
        &ws,
        &dist,
        "trap '' PIPE",
        &["run", "//app:disp"],
    ))?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "DEFAULT DEFAULT DEFAULT DEFAULT IGNORE\n",
        "caller ignored PIPE\n{}",
        describe(&out)
    );
    Ok(())
}

/// The tool reports its open-file soft limit and whether SIGUSR1 is blocked.
const LIMITS_BUILD: &str = r#"
target(name = "limits", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c",
              "printf '%s ' \"$(ulimit -n)\"; exec /usr/bin/perl -MPOSIX -e '$s = POSIX::SigSet->new; sigprocmask(SIG_BLOCK, undef, $s) or die; print $s->ismember(SIGUSR1) ? qq(BLOCKED\\n) : qq(OPEN\\n)'"])
"#;

/// The tool gets the caller's open-file soft limit, not the one heph raised
/// for itself, and the caller's signal mask, which std clears in every child
/// (R8, D5).
#[test]
fn entrypoint_keeps_callers_open_file_limit_and_mask() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.write("app/BUILD", LIMITS_BUILD)?;

    // Soft only: heph raises its own soft limit towards the hard one, so the
    // tool must not just be seeing a cap.
    let out = output(via_shell(
        &ws,
        &dist,
        "ulimit -S -n 200",
        &["run", "//app:limits"],
    ))?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "200 OPEN\n",
        "a lowered limit\n{}",
        describe(&out)
    );

    let out = output(blocking_usr1(
        &ws,
        via_shell(&ws, &dist, "ulimit -S -n 300", &["run", "//app:limits"]),
    ))?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "300 BLOCKED\n",
        "a blocked signal\n{}",
        describe(&out)
    );
    Ok(())
}

/// `shell` (a [`via_shell`] command) started by perl with SIGUSR1 blocked:
/// perl blocks it, then execs the shell that lowers the limit and execs heph,
/// and the mask survives both `exec`s.
fn blocking_usr1(ws: &Workspace, shell: std::process::Command) -> std::process::Command {
    let mut blocked = std::process::Command::new("/usr/bin/perl");
    blocked
        .args([
            "-MPOSIX",
            "-e",
            "sigprocmask(SIG_BLOCK, POSIX::SigSet->new(SIGUSR1)) or die; exec @ARGV or die",
            "/bin/sh",
        ])
        .args(shell.get_args())
        .current_dir(ws.root());
    for (k, v) in shell.get_envs() {
        match v {
            Some(v) => blocked.env(k, v),
            None => blocked.env_remove(k),
        };
    }
    blocked
}

/// R8 through the self-upgrade path: a launcher heph that re-execs into the
/// workspace's pinned binary hands it the caller's open-file soft limit and
/// signal mask, not the limit it raised for itself or the mask std clears, so
/// an entrypoint the pinned heph runs still sees the caller's.
///
/// Offline: the pin names a version whose binary is already in the version
/// cache (`$HOME/.heph/versions/<tag>/heph_<os>_<arch>`, a copy of the binary
/// under test), so `ensure_binary` finds it and downloads nothing. The tool
/// printing `HEPH_SELF_UPDATED` proves the run went through `exec_into`, the
/// only place that sets it.
#[test]
fn self_upgraded_heph_keeps_callers_open_file_limit_and_mask() -> anyhow::Result<()> {
    const TAG: &str = "v99.0.0";
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.config(&format!("version: {TAG}\n{}", common::BASE_CONFIG))?;
    ws.write(
        "app/BUILD",
        r#"
target(name = "limits", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c",
              "printf 'upgraded=%s %s ' \"${HEPH_SELF_UPDATED:-no}\" \"$(ulimit -n)\"; exec /usr/bin/perl -MPOSIX -e '$s = POSIX::SigSet->new; sigprocmask(SIG_BLOCK, undef, $s) or die; print $s->ismember(SIGUSR1) ? qq(BLOCKED\\n) : qq(OPEN\\n)'"])
"#,
    )?;
    let (os, arch) = common::host_os_arch();
    let versions = ws.home().join(".heph/versions").join(TAG);
    std::fs::create_dir_all(&versions)?;
    std::fs::copy(dist.heph(), versions.join(format!("heph_{os}_{arch}")))?;

    let mut shell = via_shell(&ws, &dist, "ulimit -S -n 300", &["run", "//app:limits"]);
    shell.env_remove("HEPH_NO_SELF_UPDATE");
    let out = output(blocking_usr1(&ws, shell))?;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "upgraded=1 300 BLOCKED\n",
        "the pinned heph's tool\n{}",
        describe(&out)
    );
    Ok(())
}

/// A tool that logs every TERM and USR1 it receives and exits 4 once told to.
const TRAP_BUILD: &str = r#"
target(name = "trap", driver = "bash", entrypoint = True, run = """
trap 'echo term >> "$HEPH_E2E_LOG"' TERM
trap 'echo usr1 >> "$HEPH_E2E_LOG"' USR1
echo ready >> "$HEPH_E2E_LOG"
while [ ! -e "$HEPH_E2E_STOP" ]; do sleep 0.05; done
exit 4
""")
target(name = "hold", driver = "bash", entrypoint = True, run = """
echo $$ > "$HEPH_E2E_PID"
exec sleep 30
""")
"#;

/// The tool's pid, once it has written it to `path`.
fn read_pid(path: &std::path::Path) -> i32 {
    common::wait_until("the tool to write its pid", Duration::from_secs(60), || {
        std::fs::read_to_string(path).is_ok_and(|s| s.ends_with('\n'))
    });
    std::fs::read_to_string(path)
        .expect("pid file")
        .trim()
        .parse()
        .expect("a pid")
}

/// SIGTERM and SIGUSR1 sent to heph's pid reach the tool exactly once each
/// — they are not the terminal's, so only the relay delivers them (E17) — and
/// heph does not die of them. The TERM it received is a cancel: the tool
/// then exits 4, and heph exits 130.
#[test]
fn entrypoint_signal_to_heph_is_forwarded() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.write("app/BUILD", TRAP_BUILD)?;
    let log = ws.root().join("signals.log");
    let stop = ws.root().join("stop");
    let lines = || std::fs::read_to_string(&log).unwrap_or_default();

    let child = ws
        .cmd(&dist, &["run", "//app:trap"])
        .env("HEPH_E2E_LOG", &log)
        .env("HEPH_E2E_STOP", &stop)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let heph = i32::try_from(child.id())?;
    common::wait_until("the tool to set its traps", Duration::from_secs(60), || {
        lines() == "ready\n"
    });
    common::signal(heph, SIGTERM);
    common::wait_until("TERM to reach the tool", Duration::from_secs(10), || {
        lines() == "ready\nterm\n"
    });
    common::signal(heph, libc::SIGUSR1);
    common::wait_until("USR1 to reach the tool", Duration::from_secs(10), || {
        lines() == "ready\nterm\nusr1\n"
    });
    // Long enough for a second, duplicate delivery to have landed.
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&stop, b"")?;
    let out = common::wait_output(child, common::RUN_DEADLINE)?;
    assert_eq!(out.status.code(), Some(130), "{}", describe(&out));
    assert_eq!(lines(), "ready\nterm\nusr1\n", "each delivered once");
    assert!(
        out.stdout.is_empty(),
        "heph wrote to stdout: {}",
        describe(&out)
    );
    Ok(())
}

/// A stop heph receives while the tool runs is a cancel, exit 130 (U15), even
/// when the same signal killed the tool: `timeout`'s shape, one TERM at heph
/// that the tool does not trap, leaves no tool running and exits 130. A
/// signal that is no stop (USR1) leaves the tool's failure an exit 1.
#[test]
fn entrypoint_cancel_exits_130() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.write("app/BUILD", TRAP_BUILD)?;

    let pid_file = ws.root().join("hold.pid");
    let mut child = ws
        .cmd(&dist, &["run", "//app:hold"])
        .env("HEPH_E2E_PID", &pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let tool = read_pid(&pid_file);
    common::signal(i32::try_from(child.id())?, SIGTERM);
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "heph outlived its TERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(130), "a TERM at heph is a cancel");
    assert!(!common::alive(tool), "the tool is gone with heph");

    let log = ws.root().join("signals.log");
    let stop = ws.root().join("stop");
    let lines = || std::fs::read_to_string(&log).unwrap_or_default();
    let child = ws
        .cmd(&dist, &["run", "//app:trap"])
        .env("HEPH_E2E_LOG", &log)
        .env("HEPH_E2E_STOP", &stop)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    common::wait_until("the tool to set its traps", Duration::from_secs(60), || {
        lines() == "ready\n"
    });
    common::signal(i32::try_from(child.id())?, libc::SIGUSR1);
    common::wait_until("USR1 to reach the tool", Duration::from_secs(10), || {
        lines() == "ready\nusr1\n"
    });
    std::fs::write(&stop, b"")?;
    let out = common::wait_output(child, common::RUN_DEADLINE)?;
    assert_eq!(
        out.status.code(),
        Some(1),
        "USR1 is no cancel\n{}",
        describe(&out)
    );
    Ok(())
}

/// heph's own failure after the target resolved exits 1 with its box (U15):
/// a program that does not exist (an error from the driver's run that carries
/// no exit status), a dependency that fails to build, an argument the target
/// does not take. Before resolution it is 1 too, as for any command.
#[test]
fn error_frame_without_exit_exits_1_with_box() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.write(
        "app/BUILD",
        r#"
target(name = "missing", driver = "exec", entrypoint = True, run = ["heph-e2e-no-such-program"])
target(name = "boom", driver = "bash", run = "echo e2e-dep-broke; exit 1", out = "x")
target(name = "broken", driver = "exec", entrypoint = True, deps = {"b": ":boom"}, run = ["/bin/true"])
target(name = "noargs", driver = "exec", entrypoint = True, run = ["/bin/true"])
"#,
    )?;
    for (args, says) in [
        (&["run", "//app:missing"][..], "heph-e2e-no-such-program"),
        (&["run", "//app:broken"][..], "//app:boom"),
        (
            &["run", "//app:noargs", "--", "x"][..],
            "takes no arguments",
        ),
        (&["run", "//app:nosuch"][..], "nosuch"),
    ] {
        let out = ws.run(&dist, args)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}\n{}", describe(&out));
        // A failure is reported once: live as `✗ <addr>` when its block
        // printed as it failed, otherwise as heph's own `error:` line.
        assert!(
            stderr.contains("error: ") || stderr.contains('✗'),
            "{args:?}: no failure report\n{}",
            describe(&out)
        );
        assert!(
            stderr.contains(says),
            "{args:?}: {says:?}\n{}",
            describe(&out)
        );
        assert!(
            out.stdout.is_empty(),
            "{args:?}: stdout\n{}",
            describe(&out)
        );
    }
    Ok(())
}

/// heph SIGKILLed while its tool runs: the supervisor reaps the tool, and the
/// sandbox the dead invocation left is swept by the next invocation of the
/// target (E20, R23).
#[test]
fn sigkilled_heph_tool_reaped_and_sandbox_swept() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.write(
        "app/BUILD",
        r#"
target(name = "hold", driver = "bash", entrypoint = True, args = True, run = """
[ "${1:-}" = quick ] && exit 0
echo $$ > "$HEPH_E2E_PID"
exec sleep 30
""")
"#,
    )?;
    let sandboxes = || -> Vec<std::path::PathBuf> {
        std::fs::read_dir(ws.root().join(".heph/sandbox/app/__invoke/hold"))
            .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    let pid_file = ws.root().join("hold.pid");
    let log_file = ws.root().join("heph.log");
    let mut child = ws
        .cmd(&dist, &["run", "//app:hold"])
        .env("HEPH_E2E_PID", &pid_file)
        .env("HEPH_LOG", "info,execrunner=debug")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log_file)?)
        .spawn()?;
    let tool = read_pid(&pid_file);
    // The pid file only proves the tool started. A SIGKILL between its spawn
    // and `register_child` orphans it: an accepted race, documented at the top
    // of `process_supervisor/mod.rs`, and not what this test is about. So kill
    // heph only once its log says the tool is tracked.
    let tracked = format!("pid={tool} tracked=true");
    common::wait_until(
        "heph to track the tool with the supervisor",
        Duration::from_secs(20),
        || {
            std::fs::read_to_string(&log_file)
                .is_ok_and(|log| log.lines().any(|line| line.ends_with(&tracked)))
        },
    );
    let left = sandboxes();
    assert_eq!(left.len(), 1, "one live invocation: {left:?}");
    common::signal(i32::try_from(child.id())?, libc::SIGKILL);
    child.wait()?;
    common::wait_until(
        "the supervisor to reap the tool",
        Duration::from_secs(20),
        || !common::alive(tool),
    );
    assert!(
        left[0].exists(),
        "a SIGKILLed heph cannot clean up after itself"
    );

    let out = ws.run(&dist, &["run", "//app:hold", "--", "quick"])?;
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        !left[0].exists(),
        "swept by the next invocation: {:?}",
        sandboxes()
    );
    Ok(())
}

/// An entrypoint whose dependency builds until `go` exists (or two minutes
/// pass), and a tool that marks that it ran and lives a second — long enough
/// for a signal queued before it existed to reach it.
struct SlowDep {
    ws: Workspace,
    started: std::path::PathBuf,
    go: std::path::PathBuf,
    ran: std::path::PathBuf,
}

impl SlowDep {
    fn new() -> anyhow::Result<Self> {
        let ws = Workspace::new()?;
        let started = ws.root().join("dep-started");
        let go = ws.root().join("go");
        let ran = ws.root().join("tool-ran");
        ws.write(
            "app/BUILD",
            &format!(
                r#"
target(name = "slow", driver = "bash", out = "x", cache = False, run = """
printf x > {started}
i=0
while [ ! -e {go} ] && [ $i -lt 2400 ]; do sleep 0.05; i=$((i+1)); done
printf x > x
""")
target(name = "tool", driver = "exec", entrypoint = True, deps = {{"s": ":slow"}},
       run = ["/bin/sh", "-c", "touch {ran}; sleep 1"])
"#,
                started = started.display(),
                go = go.display(),
                ran = ran.display(),
            ),
        )?;
        Ok(Self {
            ws,
            started,
            go,
            ran,
        })
    }

    /// `heph run //app:tool`, once its dependency is building.
    fn start(&self, dist: &Dist) -> anyhow::Result<std::process::Child> {
        let child = self
            .ws
            .cmd(dist, &["run", "//app:tool"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        common::wait_until("the dependency to start", Duration::from_secs(60), || {
            self.started.exists()
        });
        Ok(child)
    }

    /// The invocation sandboxes on disk.
    fn sandboxes(&self) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(self.ws.root().join(".heph/sandbox/app/__invoke/tool"))
            .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default()
    }
}

/// Ctrl-C (SIGINT at heph) while the entrypoint's dependency is still
/// building is an ordinary cancel: the tool never starts, and the run exits
/// 130 (R9, R23).
#[test]
fn ctrl_c_during_dep_build_cancels() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let slow = SlowDep::new()?;
    let child = slow.start(&dist)?;
    common::signal(i32::try_from(child.id())?, libc::SIGINT);
    let out = common::wait_output(child, Duration::from_secs(60))?;
    assert_eq!(out.status.code(), Some(130), "{}", describe(&out));
    assert!(!slow.ran.exists(), "the tool ran after a cancel");
    assert!(slow.sandboxes().is_empty(), "{:?}", slow.sandboxes());
    Ok(())
}

/// Before the tool exists heph is an ordinary run (N4a: the relay starts at
/// the spawn): a TERM or HUP while a dependency builds cancels it at once, as
/// on any run, exiting 130 (error-reporting I6), rather than waiting in the
/// relay for a tool that is never spawned. Nothing ran and no invocation
/// sandbox is left.
#[test]
fn term_or_hup_during_dep_build_cancels_heph() -> anyhow::Result<()> {
    let dist = Dist::locate();
    for (name, sig) in [("TERM", libc::SIGTERM), ("HUP", libc::SIGHUP)] {
        let slow = SlowDep::new()?;
        let child = slow.start(&dist)?;
        common::signal(i32::try_from(child.id())?, sig);
        let out = common::wait_output(child, Duration::from_secs(20))
            .map_err(|e| anyhow::anyhow!("SIG{name} did not end heph promptly: {e:#}"))?;
        assert_eq!(
            out.status.code(),
            Some(130),
            "SIG{name}: a cancel\n{}",
            describe(&out)
        );
        assert!(!slow.ran.exists(), "SIG{name}: the tool ran");
        assert!(
            slow.sandboxes().is_empty(),
            "SIG{name}: {:?}",
            slow.sandboxes()
        );
    }
    Ok(())
}

/// A SIGQUIT sent to look at a slow dependency build is heph's diagnostic
/// dump, as on any run — it is not queued for the tool, which would then die
/// of it the moment it starts.
#[test]
fn quit_during_dep_build_does_not_reach_the_tool() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let slow = SlowDep::new()?;
    let child = slow.start(&dist)?;
    common::signal(i32::try_from(child.id())?, libc::SIGQUIT);
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&slow.go, b"")?;
    let out = common::wait_output(child, common::RUN_DEADLINE)?;
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert!(slow.ran.exists(), "the tool never ran\n{}", describe(&out));
    Ok(())
}

/// An S3 endpoint that accepts every connection and never answers: an upload
/// to it stalls until heph gives up or is told to stop.
struct StallingRemote {
    port: u16,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl StallingRemote {
    fn start() -> anyhow::Result<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&connections);
        std::thread::spawn(move || {
            // Held, never read from or written to, for the test's life.
            let mut open = Vec::new();
            for stream in listener.incoming().flatten() {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                open.push(stream);
            }
        });
        Ok(Self { port, connections })
    }

    fn connections(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// R27: once the tool has exited, signals are heph's again. With the dep's
/// upload stalled on an unresponsive remote, heph is still finishing after
/// the tool exits; a Ctrl-C (SIGINT at heph) or a TERM then cancels the
/// upload, and heph exits promptly, printing no cancellation of its own. The
/// stop is no cancel of the run: the tool's exit 3 makes it exit 1, not 130.
#[test]
fn signal_after_the_tool_exits_cancels_the_uploads() -> anyhow::Result<()> {
    let dist = Dist::locate();
    for (name, sig) in [("INT", libc::SIGINT), ("TERM", SIGTERM)] {
        let remote = StallingRemote::start()?;
        let ws = Workspace::new()?;
        // `s3://` is served by the `aws` cdylib's backend, so the workspace
        // configures it, as a real one must; a cache that writes names a
        // credential, as it must.
        ws.config(&format!(
            "{}{}caches:\n  stall:\n    uri: s3://bucket/p\n    endpoint: http://127.0.0.1:{}\n    \
             region: us-east-1\n    read: false\n    write: true\n    credential: //auth:cache\n",
            common::BASE_CONFIG,
            dist.plugin_entry(ws.root(), "aws")?,
            remote.port
        ))?;
        ws.write(
            "auth/BUILD",
            r#"
target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "printf '{\"access_key_id\":\"AKIDSTALL\",\"secret_access_key\":\"s\"}'"],
           fields = {"access_key_id": "access_key_id", "secret_access_key": "secret_access_key"},
       )],
       present = {"env": {"K": "${access_key_id}"}})
"#,
        )?;
        ws.write(
            "app/BUILD",
            r#"
target(name = "dep", driver = "bash", run = "printf d > $OUT", out = "d")
target(name = "tool", driver = "bash", entrypoint = True, deps = {"d": ":dep"},
       run = "touch \"$HEPH_E2E_RAN\"; exit 3")
"#,
        )?;
        let ran = ws.root().join("ran");
        let mut child = ws
            .cmd(&dist, &["run", "//app:tool"])
            .env("HEPH_E2E_RAN", &ran)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        common::wait_until("the tool to run", Duration::from_secs(120), || ran.exists());
        common::wait_until(
            "the dep's upload to reach the remote",
            Duration::from_secs(60),
            || remote.connections() > 0,
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            child.try_wait()?.is_none(),
            "SIG{name}: heph must still be waiting on the stalled upload"
        );
        common::signal(i32::try_from(child.id())?, sig);
        let out = common::wait_output(child, Duration::from_secs(20))
            .map_err(|e| anyhow::anyhow!("SIG{name} did not end the upload wait: {e:#}"))?;
        assert_eq!(
            out.status.code(),
            Some(1),
            "SIG{name}: the tool's failure, not a cancel\n{}",
            describe(&out)
        );
        let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
        for heph_said in ["ctrl-c", "aborting"] {
            assert!(
                !stderr.contains(heph_said),
                "SIG{name}: heph reacted as to a cancel ({heph_said:?})\n{}",
                describe(&out)
            );
        }
    }
    Ok(())
}
