//! Agent-mode exec runners, through the shipped binary.
//!
//! The tests of `crates/execrunner` cover the agent protocol: the `SCM_RIGHTS`
//! handoff, `dup2` onto the target's stdio, exit and signal fidelity, and a
//! target dying when its client disconnects. They cannot cover what happens
//! between "a `runner.json` says `session`" and "an agent is running", because
//! that path goes through the heph binary twice:
//!
//! - `SessionRunner` launches `<current_exe> __runner-agent --socket S`. In an
//!   in-process test `current_exe()` is the libtest harness, whose `main` never
//!   dispatches the subcommand, so the agent never starts.
//! - Each target is spawned as `<current_exe> __runner-exec -- <program> …`,
//!   dispatched by a raw `args_os` scan before clap. The libtest harness does
//!   not dispatch this one either.
//!
//! Without this file, that path could be broken while every other test passes.
//!
//! These tests use no devenv and no docker on purpose. The runner is under test,
//! and `/usr/bin/env` is a valid environment that adds nothing. With a nix
//! toolchain, the result would depend on the developer's machine.

mod common;

use common::{Dist, Workspace, describe};

/// A runner target emitting a `session` `runner.json` whose "environment" is a
/// passthrough.
///
/// `/usr/bin/env` runs its arguments as a command, so the agent is a direct
/// child, as under `devenv shell --`, with no devenv and no shell quoting. A
/// `sh -c 'exec "$@"'` launch would need escaped quotes. Starlark processes
/// backslash escapes inside a triple-quoted string, which silently produces
/// malformed JSON.
fn passthrough_runner(name: &str) -> String {
    format!(
        r#"
target(
    name = "{name}",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{{"version": 1,
 "fingerprint": "e2e-passthrough-v1",
 "runner": "session",
 "config": {{"launch": ["/usr/bin/env"], "launch_env": {{"PATH": "/usr/bin:/bin"}}}}}}
JSON""",
    out = "runner.json",
)
"#
    )
}

/// The whole path, once: a target names a session runner, an agent starts, the
/// target runs inside it, and its command really executes.
///
/// This fails, and the unit tests do not, when one step is broken: the
/// subcommand dispatch, the launch argv, the handshake or the descriptor
/// handoff.
///
/// The proof is a marker file at an absolute path rather than the target's
/// declared output: an output is collected into the cache and the sandbox is
/// deleted, so reading it back would test the cache. A marker tests that the
/// command ran.
#[test]
fn a_target_runs_under_a_session_runner() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = ws.root().join("marker.txt");

    let mut build = passthrough_runner("runner");
    build.push_str(&format!(
        r#"
target(
    name = "hello",
    driver = "bash",
    run = "echo ran-under-the-agent > {}",
    out = [],
    runner = "//xr:runner",
)
"#,
        marker.display()
    ));
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:hello"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    let produced = std::fs::read_to_string(&marker).unwrap_or_else(|e| {
        panic!(
            "the target never ran inside the session ({e})\n{}",
            describe(&out)
        )
    });
    assert!(
        produced.contains("ran-under-the-agent"),
        "got {produced:?}\n{}",
        describe(&out)
    );
}

/// The exit status passes from the target to the agent, the client and then heph,
/// and must arrive as the target's own. If a step dropped it, every failing
/// target would look like it passed.
#[test]
fn a_failing_target_under_a_session_runner_fails_the_build() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");

    let mut build = passthrough_runner("runner");
    build.push_str(
        r#"
target(
    name = "boom",
    driver = "bash",
    run = "exit 42",
    out = [],
    runner = "//xr:runner",
)
"#,
    );
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:boom"]).expect("run");
    assert!(
        !out.status.success(),
        "a target that exits 42 inside the session must fail the build\n{}",
        describe(&out)
    );
}

/// One session, many targets. The pool is keyed on (address, fingerprint), so
/// two targets naming one runner share an agent rather than starting two.
///
/// A third target depends on both, so one heph process builds them. Two separate
/// `heph run`s would prove nothing about sharing.
#[test]
fn two_targets_share_one_session() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");

    let mut build = passthrough_runner("runner");
    for name in ["a", "b"] {
        build.push_str(&format!(
            r#"
target(
    name = "{name}",
    driver = "bash",
    run = "echo from-{name} > {marker}",
    out = [],
    runner = "//xr:runner",
)
"#,
            marker = ws.root().join(format!("{name}.txt")).display()
        ));
    }
    build.push_str(
        r#"
target(
    name = "both",
    driver = "bash",
    run = "true",
    out = [],
    deps = ["//xr:a", "//xr:b"],
)
"#,
    );
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:both"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    for name in ["a", "b"] {
        let got = std::fs::read_to_string(ws.root().join(format!("{name}.txt")))
            .unwrap_or_else(|e| panic!("{name} never ran ({e})\n{}", describe(&out)));
        assert!(got.contains(&format!("from-{name}")), "{name} got {got:?}");
    }
}

/// The session agent must not outlive the heph process that started it.
///
/// The registry that owns the session pool is reachable from a process-global,
/// which Rust never drops, so dropping it does not kill the agent at exit. An
/// agent that outlives heph and holds heph's stdout and stderr blocks anything
/// that reads heph's output to EOF, forever and with no error.
///
/// The test asserts two things, because each can fail while the other passes:
/// the run returns at all, and no agent is left behind.
#[test]
fn a_session_agent_does_not_outlive_the_run() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = ws.root().join("ran.txt");

    let mut build = passthrough_runner("runner");
    build.push_str(&format!(
        r#"
target(
    name = "hello",
    driver = "bash",
    run = "echo ran > {}",
    out = [],
    runner = "//xr:runner",
)
"#,
        marker.display()
    ));
    ws.write("xr/BUILD", &build).expect("write BUILD");

    // Returning at all is half the assertion: `run` reads both streams to EOF,
    // which never comes while an agent holds an inherited descriptor.
    let out = ws.run(&dist, &["run", "//xr:hello"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    // The socket path carries this workspace's home, so it identifies agents
    // this test started and nobody else's.
    let home = ws.root().display().to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let ps = std::process::Command::new("ps")
            .args(["ax", "-o", "args="])
            .output()
            .expect("ps");
        let listing = String::from_utf8_lossy(&ps.stdout);
        let leaked: Vec<&str> = listing
            .lines()
            .filter(|l| l.contains("__runner-agent") && l.contains(&home))
            .collect();
        if leaked.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the session agent outlived the run — it will hold heph's descriptors \
             and hang whatever reads them:\n  {}",
            leaked.join("\n  ")
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// A target that times out under a session runner takes its whole process tree
/// with it, even when it ignores the cancel and heph exits right after.
///
/// The target behaves like a hung vitest: a parent that ignores SIGINT and
/// SIGTERM, with workers that ignore them too and never exit. The agent sends
/// SIGKILL only after its own grace. heph is done once it has reported the
/// timed-out target, so it shuts the session down inside that grace. If the agent
/// then died of the SIGTERM without killing the target, which runs in a session
/// of its own, the whole tree would keep running after the build.
#[test]
fn a_timed_out_target_under_a_session_runner_leaves_nothing_running() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let pidfile = ws.root().join("target.pid");
    let wpidfile = ws.root().join("worker.pid");

    let mut build = passthrough_runner("runner");
    build.push_str(&format!(
        r#"
target(
    name = "hang",
    driver = "bash",
    run = """/bin/sh -c 'trap "" INT TERM HUP; echo $$ > {wpid}; while :; do /bin/sleep 1; done' &
trap "" INT TERM
echo $$ > {pid}
echo started
wait""",
    out = [],
    runner = "//xr:runner",
    timeout = "2s",
)
"#,
        pid = pidfile.display(),
        wpid = wpidfile.display(),
    ));
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:hang"]).expect("run");
    assert!(!out.status.success(), "{}", describe(&out));

    let read_pid = |p: &std::path::Path| -> i32 {
        std::fs::read_to_string(p)
            .unwrap_or_else(|e| {
                panic!(
                    "{} was never written ({e})\n{}",
                    p.display(),
                    describe(&out)
                )
            })
            .trim()
            .parse()
            .expect("a pid")
    };
    let (pid, wpid) = (read_pid(&pidfile), read_pid(&wpidfile));
    // Whatever the verdict, nothing this test started outlives it. The target
    // leads its own group, which the worker is in.
    struct KillGroup(i32);
    impl Drop for KillGroup {
        fn drop(&mut self) {
            // SAFETY: plain syscall; at worst the group is already gone.
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }
    let _cleanup = KillGroup(pid);

    // Gone, or a zombie no one has reaped yet: either way, no longer running.
    let alive = |pid: i32| -> bool {
        // SAFETY: signal 0 only probes for the process's existence.
        let exists = unsafe { libc::kill(pid, 0) } == 0;
        exists
            && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z')))
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while (alive(pid) || alive(wpid)) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        !alive(pid) && !alive(wpid),
        "the timed-out target (pid {pid}, alive: {}) or its worker (pid {wpid}, alive: {}) \
         outlived the run\n{}",
        alive(pid),
        alive(wpid),
        describe(&out)
    );
}

/// A session runner whose launch script sets up an environment before handing
/// over to the agent.
///
/// `runner.json` declares nothing about the targets' environment, because in
/// agent mode that comes from the agent. `launch_env` is only what the launch
/// itself starts with. The script exports variables and extends `PATH`, then
/// `exec "$@"`s the agent. So the agent's own `environ` is the environment, as
/// with `devenv shell --` or `docker run`.
///
/// The runner target writes the script to a file. In the launch argv it would
/// need backslash escapes, which Starlark processes inside a triple-quoted
/// string, and that silently produces malformed JSON (see `passthrough_runner`).
fn env_runner(name: &str, script: &str, setup: &str) -> String {
    format!(
        r#"
target(
    name = "{name}",
    driver = "bash",
    run = """cat > {script} <<'SH'
#!/bin/sh
{setup}
exec "$@"
SH
chmod +x {script}
cat > $OUT <<'JSON'
{{"version": 1,
 "fingerprint": "e2e-env-runner-v1",
 "runner": "session",
 "config": {{"launch": ["/bin/sh", "{script}"], "launch_env": {{"PATH": "/usr/bin:/bin"}}}}}}
JSON""",
    out = "runner.json",
)
"#
    )
}

/// The environment the agent lives in reaches the target, and the target's own
/// values win where the two disagree.
///
/// The environment is `env_clear`, then the runner's environment, then the
/// target's. Without the runner's part, a target gets only what the client
/// forwards. A devenv session target then fails on `APP_CHANNEL: unbound
/// variable`, while the same target under a `wrap` runner passes.
#[test]
fn the_runners_environment_reaches_the_target_and_the_target_wins_collisions() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = ws.root().join("env.txt");
    let script = ws.root().join("launch.sh");

    let mut build = env_runner(
        "runner",
        &script.display().to_string(),
        "export XR_FROM_RUNNER=from-the-environment\nexport XR_BOTH=from-the-environment",
    );
    build.push_str(&format!(
        r#"
target(
    name = "reads_env",
    driver = "bash",
    env = {{"XR_BOTH": "from-the-target"}},
    run = "echo $XR_FROM_RUNNER-$XR_BOTH > {}",
    out = [],
    runner = "//xr:runner",
)
"#,
        marker.display()
    ));
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:reads_env"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    let got = std::fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("the target never ran ({e})\n{}", describe(&out)));
    assert_eq!(
        got.trim(),
        "from-the-environment-from-the-target",
        "the runner's environment must reach the target, and the target's own value must win\n{}",
        describe(&out)
    );
}

/// A variable exported in the shell that runs heph does not reach a target
/// under a session runner.
///
/// The launch passes its environment through to the agent, as `devenv shell
/// --` does, and the agent's environment is every target's base. A launch that
/// inherited heph's environment would leak the user's exports into every target,
/// in no cache key. Two hosts that differ only in an exported `GOFLAGS` would
/// share one artifact. See https://github.com/hephbuild/heph/issues/580.
#[test]
fn a_host_export_does_not_reach_a_session_target() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = ws.root().join("leak.txt");

    let mut build = passthrough_runner("runner");
    build.push_str(&format!(
        r#"
target(
    name = "reads_env",
    driver = "bash",
    run = "echo ${{XR_HOST_ONLY:-absent}} > {}",
    out = [],
    runner = "//xr:runner",
)
"#,
        marker.display()
    ));
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let child = ws
        .cmd(&dist, &["run", "//xr:reads_env"])
        .env("XR_HOST_ONLY", "leaked-from-the-host")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn heph");
    let out = common::wait_output(child, common::RUN_DEADLINE).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    let got = std::fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("the target never ran ({e})\n{}", describe(&out)));
    assert_eq!(
        got.trim(),
        "absent",
        "a variable exported to heph must not reach a session target\n{}",
        describe(&out)
    );
}

/// The hash that a runner target records for a variable. Recorded files hold
/// these, so a heph that computes another one refuses a correct environment.
fn recorded_hash(name: &str, value: &str) -> String {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    for field in [name, value] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    hex::encode(hash.finalize())
}

/// Write a session runner that recorded an environment, and a target
/// that writes its environment to the returned path.
fn write_checked_runner(ws: &Workspace) -> std::path::PathBuf {
    let marker = ws.root().join("env.txt");
    let script = ws.root().join("launch.sh");
    let config = serde_json::json!({
        "launch": ["sh", script],
        "launch_pass_env": ["PATH", "XR_LAUNCH_ONLY"],
        "runtime_pass_env": ["XR_RUNTIME"],
        "drop_folders": ["project"],
        "recorded_env": {"version": 1, "vars": {
            "CFLAGS": recorded_hash("CFLAGS", "-O2"),
            "PATH": recorded_hash("PATH", "/usr/bin:/bin"),
            "XR_SET": recorded_hash("XR_SET", "1"),
        }},
    });
    let build = format!(
        r#"
target(
    name = "runner",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "e2e-checked-v1", "runner": "session",
 "config": {config}}}
JSON""",
    out = "runner.json",
)
target(
    name = "dump_env",
    driver = "bash",
    run = "/usr/bin/env > {}",
    out = [],
    runner = "//xr:runner",
)
"#,
        marker.display()
    );
    ws.write("xr/BUILD", &build).expect("write BUILD");
    marker
}

/// Build the target of [`write_checked_runner`] in an environment that a launch
/// script opens, with `extra` as one more variable in it.
fn run_checked(dist: &Dist, ws: &Workspace, extra: &str) -> std::process::Output {
    // The seed and the folder differ from what any other machine records.
    let launch = format!(
        r#"[ "$XR_LAUNCH_ONLY" = from-the-host ] || {{ echo "no variable of the host"; exit 1; }}
exec /usr/bin/env -i XR_SET=1 PATH=/usr/bin:/bin "CFLAGS=-O2 -frandom-seed=$$" "XR_ROOT={}" \
  "XR_LAUNCH_ONLY=$XR_LAUNCH_ONLY" {extra} "$@"
"#,
        ws.root().display()
    );
    ws.write("launch.sh", &launch).expect("write launch.sh");
    let child = ws
        .cmd(dist, &["run", "//xr:dump_env"])
        .env("XR_LAUNCH_ONLY", "from-the-host")
        .env("XR_RUNTIME", "from-the-host")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn heph");
    common::wait_output(child, common::RUN_DEADLINE).expect("run")
}

/// The agent gets variables that the runner target could not record, such as
/// `__CF_USER_TEXT_ENCODING` on macOS. They must not refuse the session, and a
/// target must not see a value that no hash covers.
#[test]
fn a_target_of_a_checked_session_gets_the_recorded_environment() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = write_checked_runner(&ws);

    let out = run_checked(&dist, &ws, "");
    assert!(out.status.success(), "{}", describe(&out));
    let env = std::fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("the target never ran ({e})\n{}", describe(&out)));
    for line in ["XR_SET=1", "CFLAGS=-O2", "XR_RUNTIME=from-the-host"] {
        assert!(env.lines().any(|l| l == line), "no {line} in\n{env}");
    }
    for name in ["XR_LAUNCH_ONLY=", "XR_ROOT=", "HEPH_RUNNER_SOCK="] {
        let leaked = env.lines().any(|l| l.starts_with(name));
        assert!(!leaked, "{name} reached the target:\n{env}");
    }
}

/// Without the check, an undeclared file changes the results of targets and no
/// key.
#[test]
fn a_session_that_differs_from_the_recorded_one_runs_no_target() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = write_checked_runner(&ws);

    let out = run_checked(&dist, &ws, "XR_EXTRA=not-for-the-log");
    let text = describe(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("extra: XR_EXTRA"), "{text}");
    assert!(!text.contains("not-for-the-log"), "{text}");
    assert!(!marker.exists(), "the target ran:\n{text}");

    // The refusal is not cached.
    let out = run_checked(&dist, &ws, "");
    assert!(out.status.success(), "{}", describe(&out));
    assert!(marker.exists(), "{}", describe(&out));
}

/// A tool that exists only on the runner's `PATH` resolves inside the target.
///
/// This is why the exec driver does not inject a default `PATH` of its own, such
/// as `/usr/local/bin:/usr/bin:/bin`, under a runner. That default would be the
/// target's entire `PATH`, and nothing the runner provides would be reachable.
#[test]
fn a_tool_on_the_runners_path_resolves_in_the_target() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let marker = ws.root().join("tool.txt");
    let script = ws.root().join("launch.sh");
    let bin = ws.root().join("runner-bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    let tool = bin.join("xr-only-here");
    std::fs::write(&tool, "#!/bin/sh\necho found-on-the-runners-path\n").expect("write tool");
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");

    let mut build = env_runner(
        "runner",
        &script.display().to_string(),
        &format!("export PATH={}:$PATH", bin.display()),
    );
    build.push_str(&format!(
        r#"
target(
    name = "uses_tool",
    driver = "bash",
    run = "xr-only-here > {}",
    out = [],
    runner = "//xr:runner",
)
"#,
        marker.display()
    ));
    ws.write("xr/BUILD", &build).expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:uses_tool"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    let got = std::fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("the target never ran ({e})\n{}", describe(&out)));
    assert_eq!(
        got.trim(),
        "found-on-the-runners-path",
        "{}",
        describe(&out)
    );
}

/// Run by hand, `__runner-exec` must explain itself rather than panicking or
/// hanging on a socket nobody is listening to. It appears in every `ps` output
/// of every agent build, so someone will paste it into a shell.
#[test]
fn the_client_subcommand_run_by_hand_explains_itself() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");

    let out = ws
        .run(&dist, &["__runner-exec", "--", "/bin/echo", "hi"])
        .expect("run");
    assert!(!out.status.success(), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("HEPH_RUNNER_SOCK"),
        "must name the missing variable\n{}",
        describe(&out)
    );
    assert!(
        stderr.contains("internal subcommand"),
        "must say it is not meant to be run by hand\n{}",
        describe(&out)
    );
}

/// A runner naming an implementation nobody registered must fail before the
/// target runs, and say which names exist. `crates/e2e` tests this against the
/// engine. This test repeats it because the binary assembles a different
/// registry, which includes what the loaded plugins contribute.
#[test]
fn an_unknown_runner_name_fails_the_build_by_name() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");

    ws.write(
        "xr/BUILD",
        r#"
target(
    name = "runner",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{"version": 1, "fingerprint": "fp", "runner": "nope", "config": {}}
JSON""",
    out = "runner.json",
)
target(
    name = "hello",
    driver = "bash",
    run = "echo hi > $OUT",
    out = "out.txt",
    runner = "//xr:runner",
)
"#,
    )
    .expect("write BUILD");

    let out = ws.run(&dist, &["run", "//xr:hello"]).expect("run");
    assert!(!out.status.success(), "{}", describe(&out));
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        all.contains("nope"),
        "must name the unknown runner\n{}",
        describe(&out)
    );
    assert!(
        all.contains("session") && all.contains("wrap"),
        "must list the registered runners\n{}",
        describe(&out)
    );
}
