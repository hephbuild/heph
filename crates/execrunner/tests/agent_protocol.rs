//! The agent protocol, end to end, minus the process boundary.
//!
//! In production the agent is `heph __runner-agent` and the client is
//! `heph __runner-exec`, so a fully faithful test needs the release binary and
//! belongs in `bin-e2e`. What is testable here is everything that actually
//! carries risk: the `SCM_RIGHTS` handshake, `dup2` onto the target's stdio,
//! exit-status and signal fidelity, and — the one nobody would notice
//! regressing — that a target dies when its client goes away.
//!
//! These drive the same `exec_via_agent` the real client calls. A test that
//! reimplemented the handshake would prove the test right, not the client.

#![expect(
    clippy::panic,
    clippy::let_underscore_must_use,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use execrunner::agent::{
    ExecOutcome, ExecRequest, InFlight, exec_via_agent, serve_for_test, start_via_agent,
};
use std::ffi::OsString;
use std::io::{Read as _, Seek as _};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An agent serving on a socket in a temp dir, for the life of the test.
struct Agent {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    /// This agent's own registry, so a test can run its teardown without
    /// reaching any other test's targets.
    in_flight: Arc<InFlight>,
}

impl Agent {
    fn start() -> Agent {
        let dir = tempfile::tempdir().expect("tempdir");
        // Short, because macOS caps `sun_path` at 104 bytes and a temp dir is
        // most of that already.
        let socket = dir.path().join("a.sock");
        let s = socket.clone();
        let in_flight = Arc::new(InFlight::default());
        let served = Arc::clone(&in_flight);
        std::thread::spawn(move || {
            // Runs until the test process exits.
            let _ = serve_for_test(&s, served);
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                return Agent {
                    _dir: dir,
                    socket,
                    in_flight,
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("agent did not start listening on {socket:?}");
    }
}

fn sh(script: &str) -> ExecRequest {
    ExecRequest {
        program: PathBuf::from("/bin/sh"),
        args: vec![OsString::from("-c"), OsString::from(script)],
        env: vec![(OsString::from("XR_ENV"), OsString::from("from-request"))],
        cwd: PathBuf::from("/"),
        ctty: false,
    }
}

/// stdout as a real file, so the assertion is on bytes the target wrote through
/// the descriptor the agent was handed — not on anything the protocol relayed.
fn capture() -> std::fs::File {
    tempfile::tempfile().expect("tempfile")
}

fn read_back(mut f: std::fs::File) -> String {
    f.rewind().expect("rewind");
    let mut s = String::new();
    f.read_to_string(&mut s).expect("read");
    s
}

fn run(agent: &Agent, req: &ExecRequest, out: &std::fs::File) -> ExecOutcome {
    let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
    exec_via_agent(
        &agent.socket,
        req,
        [devnull.as_fd(), out.as_fd(), out.as_fd()],
    )
    .expect("exec via agent")
}

/// The descriptors are *passed*: the target writes straight into the file the
/// caller opened, with nothing relaying the bytes.
#[test]
fn output_reaches_the_passed_descriptor() {
    let agent = Agent::start();
    let out = capture();
    let outcome = run(&agent, &sh("echo hello-from-the-target"), &out);
    assert_eq!(outcome, ExecOutcome::Exited(0));
    assert!(
        read_back(out).contains("hello-from-the-target"),
        "the target's stdout must arrive on the passed descriptor"
    );
}

/// The agent `env_clear`s and applies exactly what the client forwarded. If it
/// let a target inherit its own environment instead, the developer's ambient
/// state would reach every build unhashed, under a fingerprint-pinned key.
#[test]
fn the_target_gets_the_agents_environment_with_the_requests_on_top() {
    // The agent is the process the launch put *inside* the environment, so its
    // own `environ` is the environment — that is what agent mode is for. The
    // request is the target's own, and wins where the two disagree.
    //
    // SAFETY: set before the agent thread forks anything; this test process is
    // the only writer.
    unsafe { std::env::set_var("XR_AGENT_ONLY", "from-the-environment") };
    // SAFETY: as above. `sh()` puts `XR_ENV=from-request` in the request, so
    // this is the collision case.
    unsafe { std::env::set_var("XR_ENV", "from-the-environment") };
    let agent = Agent::start();
    let out = capture();
    let outcome = run(
        &agent,
        &sh("echo \"env=$XR_ENV agent_only=${XR_AGENT_ONLY:-absent}\""),
        &out,
    );
    assert_eq!(outcome, ExecOutcome::Exited(0));
    let got = read_back(out);
    assert!(
        got.contains("env=from-request"),
        "the target's own value must win over the environment's; got {got:?}"
    );
    assert!(
        got.contains("agent_only=from-the-environment"),
        "the environment the agent lives in must reach the target; got {got:?}"
    );
    // SAFETY: as above.
    unsafe { std::env::remove_var("XR_AGENT_ONLY") };
    // SAFETY: as above.
    unsafe { std::env::remove_var("XR_ENV") };
}

/// `PATH` is a list, so neither side simply wins: the target's entries lead and
/// the environment's follow. A target that declares a tool gets *that* one even
/// when the environment it runs in ships another by the same name.
#[test]
fn the_targets_path_entries_lead_and_the_environments_follow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let from_target = dir.path().join("target-bin");
    let from_env = dir.path().join("env-bin");
    for (d, who) in [(&from_target, "target"), (&from_env, "environment")] {
        std::fs::create_dir_all(d).expect("mkdir");
        let tool = d.join("xr-tool");
        std::fs::write(&tool, format!("#!/bin/sh\necho from-the-{who}\n")).expect("write");
        std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
    }

    // The agent's own PATH is the environment's half.
    // SAFETY: set before the agent thread forks anything; this test process is
    // the only writer.
    unsafe {
        std::env::set_var(
            "PATH",
            format!(
                "{}:{}",
                from_env.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
    };
    let agent = Agent::start();

    let out = capture();
    let mut req = sh("xr-tool");
    req.env.push((
        OsString::from("PATH"),
        OsString::from(from_target.as_os_str()),
    ));
    let outcome = run(&agent, &req, &out);
    assert_eq!(outcome, ExecOutcome::Exited(0));
    let got = read_back(out);
    assert!(
        got.contains("from-the-target"),
        "the target's own PATH entry must lead; got {got:?}"
    );
}

#[test]
fn exit_codes_round_trip() {
    let agent = Agent::start();
    for code in [0, 1, 42, 127] {
        let out = capture();
        let outcome = run(&agent, &sh(&format!("exit {code}")), &out);
        assert_eq!(outcome, ExecOutcome::Exited(code), "exit {code}");
    }
}

/// Every tracing event and span field this process records, as `name=value`:
/// the agent's logs, which a test reads back.
static CAPTURED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A subscriber recording every field of every span and event into
/// [`CAPTURED`], at every level.
struct Capture;

struct Fields<'a>(&'a mut Vec<String>);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={value:?}", field.name()));
    }
}

fn captured() -> std::sync::MutexGuard<'static, Vec<String>> {
    CAPTURED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::TRACE)
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        span.record(&mut Fields(&mut captured()));
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut Fields(&mut captured()));
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Fields(&mut captured()));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// E8, O9: a credential fetch run through the agent prints its material on
/// stdout, which the agent hands over as a descriptor and never reads, so no
/// tracing event or span, at any level, carries it: not on success, not on
/// a failing exit. The canary is assembled by the target, so the request
/// itself does not hold it.
#[test]
fn the_runner_agent_never_logs_fetch_stdout() {
    const CANARY: &str = "XR-FETCH-STDOUT-CANARY-91f3";
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(Capture).expect("the only global subscriber");
    });
    // The capture has teeth: it records what is logged.
    tracing::trace!(probe = "xr-capture-probe", "installed");
    let agent = Agent::start();
    for exit in [0, 3] {
        let out = capture();
        let outcome = run(
            &agent,
            &sh(&format!(
                "a=XR-FETCH-STDOUT; b=-CANARY-91f3; printf '{{\"t\":\"%s%s\"}}' \"$a\" \"$b\"; exit {exit}"
            )),
            &out,
        );
        assert_eq!(outcome, ExecOutcome::Exited(exit));
        assert!(read_back(out).contains(CANARY), "the target printed it");
    }
    let seen = captured();
    assert!(
        seen.iter().any(|l| l.contains("xr-capture-probe")),
        "{seen:?}"
    );
    assert!(!seen.iter().any(|l| l.contains(CANARY)), "{seen:?}");
}

/// A target killed by a signal must be reported as signalled, not as an exit
/// code that merely encodes one — heph's `ExitStatus` distinguishes them and so
/// does every consumer of it.
#[test]
fn a_signalled_target_is_reported_as_signalled() {
    let agent = Agent::start();
    let out = capture();
    let outcome = run(&agent, &sh("kill -TERM $$"), &out);
    assert_eq!(outcome, ExecOutcome::Signaled(libc::SIGTERM));
}

#[test]
fn the_requests_cwd_is_honoured() {
    let agent = Agent::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let out = capture();
    let mut req = sh("pwd");
    req.cwd = dir.path().to_path_buf();
    let outcome = run(&agent, &req, &out);
    assert_eq!(outcome, ExecOutcome::Exited(0));
    // macOS resolves /var → /private/var, so compare the final component.
    let want = dir
        .path()
        .file_name()
        .expect("name")
        .to_string_lossy()
        .to_string();
    assert!(read_back(out).contains(&want));
}

/// A program that does not exist must fail the request rather than hanging or
/// reporting success.
#[test]
fn a_missing_program_fails_the_request() {
    let agent = Agent::start();
    let out = capture();
    let mut req = sh("true");
    req.program = PathBuf::from("/definitely/not/here/xr9f2c");
    let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
    let outcome = exec_via_agent(
        &agent.socket,
        &req,
        [devnull.as_fd(), out.as_fd(), out.as_fd()],
    )
    .expect("protocol must still complete");
    match outcome {
        ExecOutcome::Failed(msg) => assert!(msg.contains("xr9f2c"), "{msg}"),
        other => panic!("expected a Failed outcome, got {other:?}"),
    }
}

/// **The one that matters.** heph killing the client does not kill the target —
/// different session, different process tree. The agent watches for the
/// client's socket closing and escalates; if it does not, a cancelled build
/// leaves compilers running inside a sandbox the cleaner is deleting.
///
/// Asserts the process is *gone*, not that a call returned.
/// **A forwarded signal reaches the target, and does not end the session.**
///
/// The target lives in the agent's session, so the kernel can never deliver it
/// a terminal signal — the controlling terminal belongs to the client's
/// session, and a process group does not span sessions. Ctrl+C lands on the
/// client, which relays the number here.
///
/// Before this, the client simply died of it, which the agent reads as "the
/// client is gone" and escalates to `SIGKILL`. Under `--shell` that meant a
/// Ctrl+C at an interactive prompt tore down the whole session instead of
/// interrupting the command running inside it.
///
/// The target traps `INT` and exits 42, so the assertion distinguishes "the
/// signal arrived and the target decided what to do" from "something killed
/// it" — a killed target reports `Signaled`, not `Exited(42)`.
///
/// It loops on the builtin `:`, not on a command. bash drops a `SIGINT` that
/// arrives just as a command it waits for ends (10 of 20,000), and the loop
/// then never ends.
#[test]
fn a_signal_from_the_client_reaches_the_target() {
    let agent = Agent::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("pid");
    let out = capture();

    let req = sh(&format!(
        "trap 'exit 42' INT; echo $$ > {}; while :; do :; done",
        pidfile.display()
    ));

    let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
    let mut conn = start_via_agent(
        &agent.socket,
        &req,
        [devnull.as_fd(), out.as_fd(), out.as_fd()],
    )
    .expect("handshake");

    wait_for_pid(&pidfile).expect("the target should have started");

    // One byte, the signal number — what the client's handler writes.
    use std::io::Write as _;
    conn.write_all(&[libc::SIGINT as u8])
        .expect("forward SIGINT");

    let outcome = await_reply(conn);
    assert!(
        matches!(outcome, ExecOutcome::Exited(42)),
        "the target must have handled the forwarded SIGINT itself; got {outcome:?}. \
         A `Signaled` outcome means it was killed rather than interrupted."
    );
}

#[test]
fn a_target_dies_when_its_client_disconnects() {
    let agent = Agent::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("pid");
    let out = capture();

    // Records its pid, then outlives any plausible test run. If cancellation
    // never reaches it, it is still alive at the assertion below.
    let req = sh(&format!("echo $$ > {}; sleep 300", pidfile.display()));

    let pid = {
        let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
        // Dropping this socket at the end of the scope is the whole test: it is
        // exactly what the agent sees when heph SIGKILLs the client.
        let _conn = start_via_agent(
            &agent.socket,
            &req,
            [devnull.as_fd(), out.as_fd(), out.as_fd()],
        )
        .expect("handshake");

        wait_for_pid(&pidfile).expect("the target should have started")
    };

    assert!(
        wait_until_gone(pid, Duration::from_secs(30)),
        "the target (pid {pid}) survived its client disconnecting; a cancelled \
         build would leave it writing into a sandbox being deleted"
    );
}

/// A target that starts a `&` job, which a non-interactive `sh` starts with
/// SIGINT ignored. The job writes its own pid only once it runs with the
/// signal already ignored, and holds none of the target's output, so neither
/// the SIGINT nor a closing pipe can end it: only a SIGKILL to the group.
fn target_with_a_sigint_ignoring_grandchild(dir: &Path) -> (ExecRequest, PathBuf, PathBuf) {
    let pidfile = dir.join("pid");
    let gpidfile = dir.join("gpid");
    let req = sh(&format!(
        "/bin/sh -c 'echo $$ > {gpid}; exec sleep 300' >/dev/null 2>&1 </dev/null & \
         echo $$ > {pid}; wait",
        gpid = gpidfile.display(),
        pid = pidfile.display(),
    ));
    (req, pidfile, gpidfile)
}

/// A relayed Ctrl+C ends the target, and with it everything left in the
/// target's group — as it does for a target heph runs itself. The grandchild
/// ignores the SIGINT, so only the agent's SIGKILL to the group once the
/// target is reaped can end it.
#[test]
fn a_relayed_signal_kills_what_is_left_of_the_targets_group() {
    let agent = Agent::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let (req, pidfile, gpidfile) = target_with_a_sigint_ignoring_grandchild(dir.path());
    let out = capture();

    let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
    let mut conn = start_via_agent(
        &agent.socket,
        &req,
        [devnull.as_fd(), out.as_fd(), out.as_fd()],
    )
    .expect("handshake");
    wait_for_pid(&pidfile).expect("the target should have started");
    let gpid = wait_for_pid(&gpidfile).expect("the grandchild should have started");

    use std::io::Write as _;
    conn.write_all(&[libc::SIGINT as u8])
        .expect("forward SIGINT");
    // How the shell reports dying of it (an exit code or the signal) is the
    // shell's business; only what it leaves behind is the agent's.
    let outcome = await_reply(conn);
    assert_ne!(
        outcome,
        ExecOutcome::Exited(0),
        "the target must have been interrupted"
    );

    assert!(
        wait_until_dead(gpid, Duration::from_secs(10)),
        "the grandchild (pid {gpid}) outlived its interrupted target"
    );
}

/// The client going away ends the target and everything left in its group,
/// even when the target itself dies of the SIGINT within the grace and so is
/// never SIGKILLed.
#[test]
fn a_disconnect_kills_what_is_left_of_the_targets_group() {
    let agent = Agent::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let (req, pidfile, gpidfile) = target_with_a_sigint_ignoring_grandchild(dir.path());
    let out = capture();

    let (pid, gpid) = {
        let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
        let _conn = start_via_agent(
            &agent.socket,
            &req,
            [devnull.as_fd(), out.as_fd(), out.as_fd()],
        )
        .expect("handshake");
        let pid = wait_for_pid(&pidfile).expect("the target should have started");
        let gpid = wait_for_pid(&gpidfile).expect("the grandchild should have started");
        (pid, gpid)
    };

    assert!(
        wait_until_dead(pid, Duration::from_secs(30)),
        "the target (pid {pid}) survived its client disconnecting"
    );
    assert!(
        wait_until_dead(gpid, Duration::from_secs(10)),
        "the grandchild (pid {gpid}) outlived its cancelled target"
    );
}

/// The agent's teardown — what it runs when heph is gone — kills every target
/// still in flight, and everything in each target's group.
///
/// Each target runs in a session of its own, so the agent's `killpg` on its own
/// group never reached one. A target that timed out under a session runner
/// whose heph exited inside the agent's cancel grace (or a heph hard-killed
/// mid-run) was left running with its workers, reparented to init.
///
/// The client stays connected throughout: what is under test is the agent's
/// own way out, not the per-target cancel a disconnect starts — which would
/// end the target on its own after the grace and make the test pass either way.
#[test]
fn the_agents_teardown_kills_every_target_in_flight() {
    let agent = Agent::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let (req, pidfile, gpidfile) = target_with_a_sigint_ignoring_grandchild(dir.path());
    let out = capture();

    let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
    let conn = start_via_agent(
        &agent.socket,
        &req,
        [devnull.as_fd(), out.as_fd(), out.as_fd()],
    )
    .expect("handshake");
    let pid = wait_for_pid(&pidfile).expect("the target should have started");
    let gpid = wait_for_pid(&gpidfile).expect("the grandchild should have started");

    agent.in_flight.kill_all();

    assert!(
        wait_until_dead(pid, Duration::from_secs(10)),
        "the target (pid {pid}) outlived the agent's teardown"
    );
    assert!(
        wait_until_dead(gpid, Duration::from_secs(10)),
        "the grandchild (pid {gpid}) outlived the agent's teardown"
    );
    // A client still listening hears how its target ended.
    assert_eq!(await_reply(conn), ExecOutcome::Signaled(libc::SIGKILL));
}

/// Two targets in flight at once must each get their own descriptors. If the
/// agent let one request's stdio leak into the next fork, heph's reader would
/// never see EOF on the first — the stray-descendant hang `setsid` exists to
/// prevent, reintroduced through another door.
#[test]
fn concurrent_targets_do_not_share_descriptors() {
    let agent = Agent::start();
    let a = capture();
    let b = capture();

    let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
    let ca = start_via_agent(
        &agent.socket,
        &sh("sleep 0.2; echo AAA"),
        [devnull.as_fd(), a.as_fd(), a.as_fd()],
    )
    .expect("handshake a");
    let cb = start_via_agent(
        &agent.socket,
        &sh("echo BBB"),
        [devnull.as_fd(), b.as_fd(), b.as_fd()],
    )
    .expect("handshake b");

    // Drain both replies so neither is cancelled by our own disconnect.
    let (ra, rb) = (await_reply(ca), await_reply(cb));
    assert_eq!(ra, ExecOutcome::Exited(0));
    assert_eq!(rb, ExecOutcome::Exited(0));

    let (sa, sb) = (read_back(a), read_back(b));
    assert!(sa.contains("AAA") && !sa.contains("BBB"), "a got {sa:?}");
    assert!(sb.contains("BBB") && !sb.contains("AAA"), "b got {sb:?}");
}

fn await_reply(mut conn: std::os::unix::net::UnixStream) -> ExecOutcome {
    let mut len = [0u8; 4];
    conn.read_exact(&mut len).expect("reply length");
    let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
    conn.read_exact(&mut body).expect("reply body");
    ExecOutcome::decode(&body[..]).expect("decode reply")
}

/// Read a pid a target wrote, waiting for the file to appear.
fn wait_for_pid(path: &Path) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(s) = std::fs::read_to_string(path)
            && let Ok(pid) = s.trim().parse::<i32>()
        {
            return Some(pid);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Whether `pid` is gone, polled to a deadline.
fn wait_until_gone(pid: i32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        // SAFETY: signal 0 only probes for the process's existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Whether `pid` is gone or a zombie, polled to a deadline. A killed orphan
/// is reaped by whichever ancestor adopted it, which this process does not
/// control; a zombie is as dead as it gets.
fn wait_until_dead(pid: i32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        // SAFETY: signal 0 only probes for the process's existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        if std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z')))
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A session whose launch command dies must fail immediately, not wait out the
/// handshake window.
///
/// Found by an example: a container image that cannot execute the agent left
/// `docker run` exiting on the spot, and the build then sat for the full
/// handshake timeout — minutes of looking hung with nothing reporting why. The
/// launch here exits before the agent it was asked to run ever starts.
///
/// `/bin/sh -c 'exit 1'` rather than `/bin/false`: `/bin/sh` is the one binary
/// this repo's suites treat as present everywhere (see `proc_exec`'s own
/// tests), and `/bin/false` is genuinely absent on some of the hosts here.
#[test]
fn a_session_whose_launch_dies_fails_fast() {
    use execrunner::registry::{RunnerCtx, RunnerRegistry};
    use execrunner::session::SessionRunner;
    use hcore::hasync::StdCancellationToken;

    // Under `/tmp`, because macOS caps `sun_path` at 104 bytes and a `$TMPDIR`
    // is most of that already.
    let dir = tempfile::Builder::new()
        .prefix("hs")
        .tempdir_in("/tmp")
        .expect("tempdir");
    let mut reg = RunnerRegistry::default();
    reg.register(Arc::new(SessionRunner::with_socket_root(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
    )))
    .expect("register");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");

    let started = Instant::now();
    let err = rt.block_on(async {
        let ctoken = StdCancellationToken::new();
        let config = serde_json::json!({ "launch": ["/bin/sh", "-c", "exit 1"] });
        let ctx = RunnerCtx {
            addr: "//x:runner",
            fingerprint: "fp",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        let runner = reg.get("session").expect("session runner").clone();
        runner
            .prepare(
                &ctx,
                execrunner::SpecRewrite {
                    program: PathBuf::from("/bin/echo"),
                    args: vec![],
                    env: vec![],
                    cwd: PathBuf::from("/"),
                },
            )
            .await
            .expect_err("a launch that exits must not be waited on")
    });

    let msg = format!("{err:#}");
    assert!(msg.contains("exited before it started listening"), "{msg}");
    assert!(msg.contains("/bin/sh"), "must name the launch: {msg}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "must fail fast, took {:?}",
        started.elapsed()
    );
}
