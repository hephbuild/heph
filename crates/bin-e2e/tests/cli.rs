//! Process-level guarantees of the shipped binary: that it launches at all on
//! this host, and that a run's outcome reaches the shell as an exit status.
//!
//! None of this is reachable in-process — a linked test observes an
//! `anyhow::Result`, never an exit code, and it exercises the *test* build's
//! link closure rather than the artifact CI publishes.

mod common;

use common::session::{Bg, SHORT, recorded};
use common::{Dist, Workspace, describe};

/// The published artifact must launch on a stock host. This is the canary for
/// the whole class of link-time portability breakage that only shows at
/// `execve` time: the macOS `libiconv` /nix/store hard-link (dyld aborts),
/// weak-linked libfuse with no macFUSE installed, and a glibc floor raised
/// above the oldest supported distro. Every one of those passes `cargo test`
/// and fails here.
///
/// `version` is the right probe: it is the one command that runs outside a
/// workspace, so a failure is unambiguously about the binary, not the fixture.
#[test]
fn shipped_binary_launches_outside_a_workspace() {
    let dist = Dist::locate();
    let home = tempfile::tempdir().expect("home tempdir");
    let cwd = tempfile::tempdir().expect("cwd tempdir");

    let out = std::process::Command::new(dist.heph())
        .arg("version")
        .current_dir(cwd.path())
        .env("HOME", home.path())
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .output()
        .expect("spawn heph version");

    assert!(out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.trim().is_empty(),
        "version printed nothing: {}",
        describe(&out)
    );

    // `dist/heph` is always the "std" release flavour (the `e2e` script only
    // ever stages the exact `heph_<os>_<arch>` name, never a flavoured one —
    // see devenv.nix). Its `version_flavour` slot must have been patched
    // empty by `scripts/patch-slot.sh`, not left as "debug" or the
    // unpatched marker — a compile-only (in-process) test can't catch this,
    // since it never runs the patch/strip pipeline the shipped binary went
    // through. The baked-in version already carries its own build metadata (a
    // commit hash), so check for the debug flavour marker specifically —
    // `hcore::version::reported` would join it onto the existing metadata
    // with a `.`, or add a bare `+` if there wasn't any.
    let trimmed = stdout.trim();
    assert!(
        !trimmed.ends_with("+debug") && !trimmed.ends_with(".debug"),
        "std flavour must not report the debug flavour: {}",
        describe(&out)
    );

    // The version slot took as well. Same reason this test exists for the
    // flavour, and now load-bearing for the version too: it is no longer
    // compiled in, so a `patch-slot.sh` that was dropped from the pipeline, or
    // that matched nothing, yields an artifact which builds, launches and
    // prints a version — just the dev sentinel. An in-process test cannot see
    // it, because it never runs the patch/strip pipeline at all. A shipped
    // binary reporting `v0.0.0-dev` silently never self-upgrades, and makes the
    // go plugin resolve a govet target address no release publishes.
    assert!(
        !trimmed.contains(hcore_dev_version()),
        "shipped binary reports the unstamped dev version — the version slot \
         was never patched: {}",
        describe(&out)
    );
}

/// `hcore::version::DEV_VERSION`, spelled out rather than imported: `bin-e2e`
/// deliberately links no workspace crate, so that it tests the shipped
/// artifacts rather than this source tree (see `.claude/testing.md`).
fn hcore_dev_version() -> &'static str {
    "v0.0.0-dev"
}

/// A target that exits non-zero must make `heph` exit non-zero. The mapping
/// from a failed build to `ExitCode` lives in `main`, past the last function an
/// in-process test can call.
///
/// U8, F7, D7: exit 1, whatever the target's own code (3 here).
#[test]
fn target_failure_exits_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"boom\", driver = \"bash\", run = \"exit 3\", cache = False)\n",
    )
    .expect("write BUILD");

    let out = ws.run(&dist, &["run", "//pkg:boom"]).expect("run");

    assert_eq!(
        out.status.code(),
        Some(1),
        "a failing target exits 1: {}",
        describe(&out)
    );
}

/// The inverse, so the previous test can't pass because the fixture is broken:
/// the same shape of target succeeding exits 0.
#[test]
fn succeeding_target_exits_zero() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"ok\", driver = \"bash\", run = \"echo e2e-ok\", cache = False)\n",
    )
    .expect("write BUILD");

    let out = ws.run(&dist, &["run", "//pkg:ok"]).expect("run");

    assert!(out.status.success(), "{}", describe(&out));
}

/// A BUILD file that does not parse.
const BROKEN_BUILD: &str = "target(name = \"t\", driver = \"bash\", run = \"true\")\nbroken(\n";

/// D5: `heph query <addr>` on a target whose BUILD file does not evaluate
/// fails as `run` does: one box for the file, and exit 1, never the
/// "selection incomplete" gap report. The exit code is `main`'s, past the
/// last function an in-process test can call; the culprit it records is
/// `crates/e2e`'s `query_records_the_broken_file_as_culprit`.
#[test]
fn query_on_broken_file_one_box_exits_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write("d/BUILD", BROKEN_BUILD).expect("write BUILD");

    let out = ws.run(&dist, &["query", "//d:t"]).expect("query");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(out.stdout.is_empty(), "{}", describe(&out));
    assert_eq!(
        stderr.matches("✗ ").count(),
        1,
        "one box: {}",
        describe(&out)
    );
    assert!(stderr.contains("✗ d/BUILD"), "{}", describe(&out));
    assert!(
        !stderr.contains("selection incomplete"),
        "{}",
        describe(&out)
    );
}

/// With stderr piped rather than attached to a terminal, the interactive
/// renderer must stay off. A tool that drives a viewport when its output is
/// being captured corrupts every CI log and every `heph … | tee` — and the tty
/// check that prevents it is unobservable from a linked test, which has no
/// controlling terminal either way and so passes vacuously.
#[test]
fn piped_output_stays_plain() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"ok\", driver = \"bash\", run = \"echo e2e-ok\", cache = False)\n",
    )
    .expect("write BUILD");

    let out = ws.run(&dist, &["run", "//pkg:ok"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    // The two things only the interactive backend does: ask the terminal where
    // the cursor is (to place its inline viewport) and take the cursor. The PTY
    // suite asserts both are present when a tty *is* attached.
    for (name, seq) in [
        ("cursor-position query", b"\x1b[6n".as_slice()),
        ("cursor hide", b"\x1b[?25l".as_slice()),
    ] {
        assert!(
            !contains(&out.stderr, seq) && !contains(&out.stdout, seq),
            "emitted a {name} with no tty attached: {}",
            describe(&out)
        );
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// `slow` runs until it is stopped; `bad` fails at once.
const CANCEL_BUILD: &str = r#"
target(name = "slow", driver = "bash", run = "sleep 60", cache = False)
target(name = "bad", driver = "bash", run = "exit 3", cache = False)
"#;

/// `heph run <args>` with no terminal (the line backend), stopped by `sig`
/// once `//pkg:slow` runs and, first, once each of `after` has ended: the
/// exit code and stderr.
fn stopped_run(args: &[&str], after: &[&str], sig: i32) -> (Option<i32>, String) {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", CANCEL_BUILD).expect("write BUILD");
    let mut run = Bg::spawn(&ws, &dist, &[&["run"], args].concat());
    run.wait_executing("//pkg:slow");
    for addr in after {
        common::wait_until(&format!("{addr} to end"), SHORT, || {
            recorded(&run.dir, "ResultEnd", addr)
        });
    }
    common::signal(run.pid(), sig);
    let status = run.wait();
    (status.code(), run.stderr())
}

/// A Ctrl-C (SIGINT) with no terminal is a cancel, and a cancel exits 130
/// (error-reporting I6, RUN-22), not 1.
#[test]
fn cancel_exits_130_non_tui() {
    let (code, stderr) = stopped_run(&["//pkg:slow"], &[], libc::SIGINT);
    assert_eq!(code, Some(130), "{stderr}");
}

/// A target failed, then the user stopped the rest: the stop decides the exit
/// code (I6), while the failure's box is still printed.
#[test]
fn failure_then_ctrl_c_exits_130() {
    let (code, stderr) = stopped_run(
        &["-e", "//pkg:slow || //pkg:bad"],
        &["//pkg:bad"],
        libc::SIGINT,
    );
    assert_eq!(code, Some(130), "{stderr}");
    assert!(
        stderr.contains("//pkg:bad"),
        "the failure is reported\n{stderr}"
    );
}

/// RUN-24: under `--fail-fast`, `bad`'s failure stops its sibling `slow`.
/// That stop is heph's, not the user's, so the run exits 1, never 130,
/// whether `slow` was running, queued or not yet started when `bad` failed.
/// Which one it is depends on scheduling, so the run is repeated.
#[test]
fn fail_fast_after_failure_exits_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", CANCEL_BUILD).expect("write BUILD");
    for i in 0..20 {
        let out = ws
            .run(
                &dist,
                &["run", "--fail-fast", "-e", "//pkg:slow || //pkg:bad"],
            )
            .expect("run");
        assert_eq!(out.status.code(), Some(1), "run {i}: {}", describe(&out));
    }
}

/// U6 non-TUI: with no terminal, a failure's box is printed as it happens,
/// while a sibling is still running, and the end of the run does not print
/// it again: one header, then only the totals. The sibling runs until the
/// test opens its gate, after the box is seen.
#[test]
fn non_tui_box_before_slow_sibling_not_repeated() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let gate = ws.root().join("gate-open");
    ws.write(
        "pkg/BUILD",
        &format!(
            concat!(
                "target(name = \"slow\", driver = \"bash\", cache = False,",
                // Bounded, so a test that fails before opening the gate
                // leaves no loop behind its killed heph.
                " run = \"i=0; while [ ! -e {gate} ] && [ $i -lt 1200 ]; do sleep 0.05;",
                " i=$((i+1)); done\")\n",
                "target(name = \"bad\", driver = \"bash\", run = [\"echo bad-line\", \"exit 1\"],",
                " cache = False)\n",
            ),
            gate = gate.display(),
        ),
    )
    .expect("write BUILD");
    let mut run = Bg::spawn(&ws, &dist, &["run", "-e", "//pkg:slow || //pkg:bad"]);
    let header = "✗ //pkg:bad · exit status 1";
    common::wait_until("//pkg:bad's box", SHORT, || run.stderr().contains(header));
    assert!(
        !recorded(&run.dir, "ResultEnd", "//pkg:slow"),
        "the box waited for the slow sibling\n{}",
        run.stderr()
    );
    assert!(
        run.stderr().contains("│ bad-line"),
        "the box carries the tail\n{}",
        run.stderr()
    );
    std::fs::write(&gate, b"").expect("open the gate");
    let status = run.wait();
    let stderr = run.stderr();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        recorded(&run.dir, "ResultEnd", "//pkg:slow"),
        "the sibling ran to its end\n{stderr}"
    );
    assert_eq!(
        stderr.matches(header).count(),
        1,
        "the box is printed once\n{stderr}"
    );
    assert_eq!(
        stderr.matches("│ bad-line").count(),
        1,
        "the tail is printed once\n{stderr}"
    );
    assert!(
        stderr.lines().any(|l| l == "1 failed: //pkg:bad"),
        "the end adds the totals\n{stderr}"
    );
}

/// SIGTERM is a cancel, as Ctrl-C is: heph stops the build and exits 130,
/// rather than dying of the signal.
#[test]
fn sigterm_exits_130() {
    let (code, stderr) = stopped_run(&["//pkg:slow"], &[], libc::SIGTERM);
    assert_eq!(code, Some(130), "{stderr}");
}

/// SIGHUP (the terminal went away) is a cancel too: exit 130.
#[test]
fn sighup_exits_130() {
    let (code, stderr) = stopped_run(&["//pkg:slow"], &[], libc::SIGHUP);
    assert_eq!(code, Some(130), "{stderr}");
}

/// Started with SIGHUP ignored, as `nohup` starts it, heph leaves it ignored:
/// a HUP mid-build changes nothing, and the run finishes and exits 0, not
/// 130. TERM is still a cancel then (heph only keeps the ignore it was given).
#[test]
fn sighup_ignored_when_inherited_ignored() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"nap\", driver = \"bash\", run = \"sleep 3\", cache = False)\n",
    )
    .expect("write BUILD");
    let mut run = spawn_hup_ignored(&ws, &dist, "//pkg:nap");
    run.wait_executing("//pkg:nap");
    common::signal(run.pid(), libc::SIGHUP);
    let status = run.wait();
    assert_eq!(status.code(), Some(0), "{}", run.stderr());
}

/// Under an inherited SIGHUP ignore (`nohup`), SIGTERM is still a cancel:
/// the HUP sent first changes nothing, the TERM after it stops the build
/// and exits 130.
#[test]
fn sigterm_cancels_when_sighup_inherited_ignored() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", CANCEL_BUILD).expect("write BUILD");
    let mut run = spawn_hup_ignored(&ws, &dist, "//pkg:slow");
    run.wait_executing("//pkg:slow");
    common::signal(run.pid(), libc::SIGHUP);
    common::signal(run.pid(), libc::SIGTERM);
    let status = run.wait();
    assert_eq!(status.code(), Some(130), "{}", run.stderr());
}

/// `heph log -f` is not a build: TERM is not routed through the shutdown
/// trigger there, since a cancel would not end a follow, so it keeps dying of
/// the signal (D7). The follower is stopped only once it has printed the
/// live run's first line, so it is inside the follow and not still starting.
/// A change that arms the cancel for it makes this exit instead, and red.
#[test]
fn log_follow_dies_of_sigterm() {
    use std::io::Read as _;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::Stdio;

    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"talk\", driver = \"bash\", run = \"echo started; sleep 60\", cache = False)\n",
    )
    .expect("write BUILD");
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:talk"]);
    run.wait_executing("//pkg:talk");

    let mut follower = ws
        .cmd(&dist, &["log", "-f", "//pkg:talk"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn heph log -f");
    let mut stdout = follower.stdout.take().expect("heph log -f stdout");
    // Read on a helper thread, so a follower that prints nothing fails the
    // test at the deadline instead of blocking it.
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            seen.extend_from_slice(buf.get(..n).unwrap_or_default());
            if seen.starts_with(b"started\n") {
                // The test may have stopped waiting; keep draining anyway.
                if tx.send(()).is_err() {
                    continue;
                }
            }
        }
    });
    let printed = rx.recv_timeout(SHORT);
    if printed.is_err() {
        drop(follower.kill());
    }
    assert!(
        printed.is_ok(),
        "heph log -f printed no `started` line\n{}",
        run.stderr()
    );

    let pid = i32::try_from(follower.id()).expect("pid fits");
    common::signal(pid, libc::SIGTERM);
    let mut status = None;
    common::wait_until("heph log -f to exit on TERM", SHORT, || {
        status = follower.try_wait().expect("wait on heph log -f");
        status.is_some()
    });
    let status = status.expect("exited");
    reader.join().expect("reader");
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");

    common::signal(run.pid(), libc::SIGTERM);
    let status = run.wait();
    assert_eq!(status.code(), Some(130), "{}", run.stderr());
}

/// `abc` exists; the tests below misspell it `abd`.
const NEAR_MISS_BUILD: &str = "target(name = \"abc\", driver = \"bash\", run = \"true\")\n";

/// A workspace whose `pkg` holds `NEAR_MISS_BUILD`.
fn near_miss_ws() -> Workspace {
    let ws = Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", NEAR_MISS_BUILD).expect("write BUILD");
    ws
}

/// D7, GRAPH-12: `heph query` of an exact address that names no target is
/// an error, exit 1, with the did-you-mean, not an empty answer that exits 0.
#[test]
fn query_missing_exact_addr_exits_1_with_suggestion() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    let out = ws.run(&dist, &["query", "//pkg:abd"]).expect("query");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(out.stdout.is_empty(), "{}", describe(&out));
    assert!(
        stderr.contains("error: no target `abd` in package //pkg")
            && stderr.contains("did you mean `//pkg:abc`?"),
        "{}",
        describe(&out)
    );
}

/// The same under `--json`: `[]` on stdout, since nothing matched, and
/// exit 1.
#[test]
fn query_json_missing_prints_empty_list_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    let out = ws
        .run(&dist, &["query", "--json", "//pkg:abd"])
        .expect("query");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(&out)));
    assert!(rows.is_empty(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("error: no target `abd`"),
        "{}",
        describe(&out)
    );
}

/// `inspect revdeps` of a target that does not exist fails up front
/// instead of listing no referrers, exit 0.
#[test]
fn inspect_revdeps_missing_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    let out = ws
        .run(&dist, &["inspect", "revdeps", "//pkg:abd"])
        .expect("inspect revdeps");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(out.stdout.is_empty(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("did you mean `//pkg:abc`?"),
        "{}",
        describe(&out)
    );
}

/// An address that a composite `-e` names fails `run` and `query` when it
/// names no target; it used to be dropped, and the rest ran, exit 0. One
/// under a `!` excludes nothing and is not an error.
#[test]
fn unmatched_e_term_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    for cmd in ["run", "query"] {
        let out = ws
            .run(&dist, &[cmd, "-e", "//pkg:abc || //pkg:abd"])
            .expect(cmd);
        assert_eq!(out.status.code(), Some(1), "{cmd}: {}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("error: no target `abd` in package //pkg"),
            "{cmd}: {}",
            describe(&out)
        );
        // `--json`: `[]`, a whole list, since nothing matched.
        let out = ws
            .run(&dist, &[cmd, "--json", "-e", "//pkg:abc || //pkg:abd"])
            .expect(cmd);
        assert_eq!(out.status.code(), Some(1), "{cmd}: {}", describe(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            "[]",
            "{cmd}: {}",
            describe(&out)
        );
    }
    let out = ws
        .run(&dist, &["run", "-e", "//pkg:abc && !//pkg:abd"])
        .expect("run");
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
}

/// U15, D7: a plugin that does not load fails the command, exit 1, naming
/// it; never a workspace with that plugin's targets silently missing.
#[test]
fn plugin_load_failure_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    ws.config(&format!(
        "{}  - path: ./nope-plugin.json\n",
        common::BASE_CONFIG
    ))
    .expect("config");
    let out = ws.run(&dist, &["run", "//pkg:abc"]).expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nope-plugin.json"),
        "{}",
        describe(&out)
    );
}

/// Clap's own usage errors keep their 2: the one code D7 does not flatten.
#[test]
fn clap_usage_error_exits_2() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    let out = ws
        .run(&dist, &["run", "--no-such-flag", "//pkg:abc"])
        .expect("run");
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
}

/// D7: a build flag on `log` or `version` is accepted for one release, with a
/// warning naming it, and does nothing: the exit code stays the command's 0,
/// and `-j 4 --resource cpu=8`, an error on `run`, is not checked. Refusing
/// it would be clap's 2.
#[test]
fn log_with_build_flag_warns_and_exits_0() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    // Cached, so `log` has a log to print and exits 0.
    ws.write(
        "pkg/BUILD",
        "target(name = \"ok\", driver = \"bash\", out = \"o.txt\", run = \"echo e2e-ok; printf x > o.txt\")\n",
    )
    .expect("write BUILD");
    let built = ws.run(&dist, &["run", "//pkg:ok"]).expect("run");
    assert!(built.status.success(), "{}", describe(&built));

    for argv in [
        &[
            "log",
            "//pkg:ok",
            "--fail-fast",
            "-j",
            "4",
            "--resource",
            "cpu=8",
            "--resource",
            "mem=1",
        ][..],
        &["--fail-fast", "log", "//pkg:ok"],
        &["version", "--keep-failed-sandboxes", "--fail-fast"],
        &["version", "--json", "--fail-fast"],
    ] {
        let out = ws.run(&dist, argv).expect("run");
        assert_eq!(out.status.code(), Some(0), "{argv:?}: {}", describe(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let command = if argv.contains(&"log") {
            "log"
        } else {
            "version"
        };
        let told = format!(
            "`--fail-fast` has no effect on `heph {command}` and will be refused in a future release"
        );
        assert_eq!(
            stderr.matches(&told).count(),
            1,
            "{argv:?} names the ignored flag and command, once: {}",
            describe(&out)
        );
        assert!(
            stderr.matches("`--resource`").count() <= 1,
            "{argv:?}: a repeated flag is warned about once: {}",
            describe(&out)
        );
        if argv.contains(&"--json") {
            // The warning is stderr's: stdout stays one JSON document.
            serde_json::from_slice::<serde_json::Value>(&out.stdout)
                .unwrap_or_else(|e| panic!("{argv:?}: {e}: {}", describe(&out)));
        }
    }
    let log = ws.run(&dist, &["log", "//pkg:ok"]).expect("run");
    assert!(
        !String::from_utf8_lossy(&log.stderr).contains("will be refused"),
        "no flag, no warning: {}",
        describe(&log)
    );
}

/// U8, F7: a BUILD file that does not evaluate fails the run, exit 1.
#[test]
fn eval_error_exits_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write("d/BUILD", BROKEN_BUILD).expect("write BUILD");
    let out = ws.run(&dist, &["run", "//d:t"]).expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
}

/// U8, F7: `heph run` of a target that does not exist, exit 1.
#[test]
fn not_found_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    let out = ws.run(&dist, &["run", "//pkg:abd"]).expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
}

/// U8, F7: a `.hephconfig` that does not parse, exit 1 (not clap's 2).
#[test]
fn bad_config_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    ws.config("pluginz: []\n").expect("config");
    let out = ws.run(&dist, &["run", "//pkg:abc"]).expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("pluginz"),
        "{}",
        describe(&out)
    );
}

/// U8, F7: a command that needs a workspace, run outside one, exit 1.
#[test]
fn no_workspace_exits_1() {
    let dist = Dist::locate();
    let ws = near_miss_ws();
    let outside = tempfile::tempdir().expect("tempdir");
    let child = ws
        .cmd(&dist, &["run", "//pkg:abc"])
        .current_dir(outside.path())
        .env("HEPH_CWD", outside.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn heph");
    let out = common::wait_output(child, common::RUN_DEADLINE).expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
}

/// U19: a builtin utility is the tool a target's script runs, not heph, so
/// its own exit code reaches the shell, through both entry points: `false`
/// exits 1, and a program `env` cannot find exits 127. A name that is no
/// utility is 127 under `__coreutils` (the shell's "not found"), and heph's
/// own error, 1, under `tool coreutils run`.
#[test]
fn coreutils_applet_keeps_its_exit_code() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    for (args, code) in [
        (&["__coreutils", "false"][..], 1),
        (&["__coreutils", "env", "/nonexistent/prog"], 127),
        (&["__coreutils", "nosuch"], 127),
        (&["tool", "coreutils", "run", "false"], 1),
        (
            &["tool", "coreutils", "run", "env", "/nonexistent/prog"],
            127,
        ),
        (&["tool", "coreutils", "run", "nosuch"], 1),
    ] {
        let out = ws.run(&dist, args).expect("run");
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?}: {}",
            describe(&out)
        );
    }
}

/// `heph run <addr>` started with SIGHUP ignored, as `nohup` starts it.
fn spawn_hup_ignored(ws: &Workspace, dist: &Dist, addr: &str) -> Bg {
    use std::os::unix::process::CommandExt as _;

    Bg::spawn_with(ws, dist, &["run", addr], |cmd| {
        let ignore_hup = || {
            // SAFETY: setting a signal's disposition to `SIG_IGN`.
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
            Ok(())
        };
        // SAFETY: the closure only calls `signal(2)`, which is
        // async-signal-safe, between fork and exec.
        unsafe { cmd.pre_exec(ignore_hup) };
    })
}
