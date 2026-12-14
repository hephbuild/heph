//! `retry_on_log` (engine-retry spec D7, I6 case b): parsed, advertised,
//! scanned over a real run's output, and marked only once the run's process
//! group is confirmed empty.

use super::*;
use hcore::htvalue::Value;
use hplugin::driver::{Foreground, RunStdio};
use hplugin::error::{RetryableKind, retryable};

/// The error of a call that must fail; `why` says what was expected.
fn failure<T>(r: anyhow::Result<T>, why: &str) -> anyhow::Error {
    match r {
        Ok(_) => panic!("expected a failure: {why}"),
        Err(e) => e,
    }
}

fn strs(vs: &[&str]) -> Value {
    Value::List(vs.iter().map(|v| Value::String((*v).to_string())).collect())
}

async fn parse_def(
    driver: &Driver,
    config: HashMap<String, Value>,
) -> anyhow::Result<hplugin::driver::targetdef::TargetDef> {
    let res = driver
        .parse(
            hplugin::driver::ParseRequest {
                request_id: "retry-on-log".to_string(),
                target_spec: Arc::new(hplugin::provider::TargetSpec {
                    addr: parse_addr("//app:flaky")?,
                    driver: "exec".to_string(),
                    config,
                    ..Default::default()
                }),
            },
            &StdCancellationToken::new(),
        )
        .await?;
    Ok(res.target_def)
}

/// An exec def running `script` under `/bin/sh`, with `retry_on_log`.
async fn sh_def(
    script: &str,
    patterns: &[&str],
) -> anyhow::Result<hplugin::driver::targetdef::TargetDef> {
    parse_def(
        &Driver::new_exec(),
        HashMap::from([
            ("run".to_string(), strs(&["/bin/sh", "-c", script])),
            ("retry_on_log".to_string(), strs(patterns)),
        ]),
    )
    .await
}

/// Run `def` in a fresh sandbox, captured unless `stdio` says otherwise.
async fn run_def(
    def: &hplugin::driver::targetdef::TargetDef,
    stdio: RunStdio,
) -> (anyhow::Result<ManagedRunResponse>, tempfile::TempDir) {
    run_def_in(def, stdio, "retry-on-log").await
}

/// [`run_def`], in request `request_id` (what a runner host owns).
async fn run_def_in(
    def: &hplugin::driver::targetdef::TargetDef,
    stdio: RunStdio,
    request_id: &str,
) -> (anyhow::Result<ManagedRunResponse>, tempfile::TempDir) {
    run_def_until(def, stdio, request_id, &StdCancellationToken::new()).await
}

/// [`run_def_in`], under `ctoken`.
async fn run_def_until(
    def: &hplugin::driver::targetdef::TargetDef,
    stdio: RunStdio,
    request_id: &str,
    ctoken: &StdCancellationToken,
) -> (anyhow::Result<ManagedRunResponse>, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("sbx");
    let ws = dir.join("ws");
    let pkg = ws.join("app");
    std::fs::create_dir_all(&pkg).expect("sandbox");
    std::fs::create_dir_all(dir.join("list")).expect("list dir");
    let request_id = request_id.to_string();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut req = RunRequest::new(&request_id, def, &dir);
    req.options.stdio = stdio;
    if matches!(req.options.stdio, RunStdio::Captured) {
        req.stdout = Some(&mut stdout);
        req.stderr = Some(&mut stderr);
    }
    let result = Driver::new_exec()
        .with_host_path()
        .run(
            ManagedRunRequest {
                request: req,
                sandbox_dir: dir.clone(),
                sandbox_ws_dir: ws,
                sandbox_pkg_dir: pkg,
                inputs: vec![],
            },
            ctoken,
        )
        .await;
    (result, root)
}

#[tokio::test]
async fn retry_on_log_match_marks_the_failure() -> anyhow::Result<()> {
    let def = sh_def(
        "echo start; echo 'read: Connection reset by peer' >&2; exit 3",
        &["TOOMANYREQUESTS", "(?i)connection reset by peer"],
    )
    .await?;
    let (result, _root) = run_def(&def, RunStdio::Captured).await;
    let err = failure(result, "exit 3 fails");
    let mark = retryable(&err).expect("marked retryable");
    assert_eq!(mark.kind, RetryableKind::LogMatch);
    assert_eq!(
        mark.detail, "(?i)connection reset by peer",
        "names the pattern"
    );
    assert!(
        hcore::hmemoizer::downcast_chain_ref::<hplugin::error::ProcessFailed>(&err).is_some(),
        "still the process's failure: {err:#}"
    );
    Ok(())
}

#[tokio::test]
async fn retry_on_log_no_match_is_final() -> anyhow::Result<()> {
    let def = sh_def("echo 'compile error'; exit 1", &["connection reset"]).await?;
    let (result, _root) = run_def(&def, RunStdio::Captured).await;
    let err = failure(result, "exit 1 fails");
    assert!(retryable(&err).is_none(), "no line matched: {err:#}");
    Ok(())
}

#[tokio::test]
async fn retry_on_log_exit_zero_is_never_marked() -> anyhow::Result<()> {
    let def = sh_def("echo 'connection reset'; exit 0", &["connection reset"]).await?;
    let (result, _root) = run_def(&def, RunStdio::Captured).await;
    result.expect("a passing run passes, whatever it printed");
    Ok(())
}

#[tokio::test]
async fn retry_on_log_invalid_regex_is_a_parse_error() {
    let err = failure(
        sh_def("true", &["ok", "(unclosed"]).await,
        "invalid pattern",
    );
    let msg = format!("{err:#}");
    assert!(msg.contains("retry_on_log[1]"), "{msg}");
    assert!(msg.contains("//app:flaky"), "names the target: {msg}");
}

#[tokio::test]
async fn retry_on_log_refuses_a_newline() {
    for p in ["a\nb", r"a\nb"] {
        let err = failure(sh_def("true", &[p]).await, p);
        assert!(format!("{err:#}").contains("newline"), "{p:?}: {err:#}");
    }
}

/// With patterns, both drivers advertise the engine's defaults, one `Arc`
/// for every def (D1); without, nothing. Off the def hash either way (I1).
#[tokio::test]
async fn retry_on_log_advertises_the_exec_default() -> anyhow::Result<()> {
    let with = sh_def("true", &["x"]).await?;
    let again = sh_def("true", &["y"]).await?;
    let bash = parse_def(
        &Driver::new_bash(),
        HashMap::from([
            ("run".to_string(), Value::String("true".to_string())),
            ("retry_on_log".to_string(), strs(&["x"])),
        ]),
    )
    .await?;
    let without = parse_def(
        &Driver::new_exec(),
        HashMap::from([("run".to_string(), strs(&["/bin/sh", "-c", "true"]))]),
    )
    .await?;

    let advertised = with.retry.as_ref().expect("advertised");
    assert_eq!(**advertised, hplugin::provider::RetrySpec::on());
    assert!(Arc::ptr_eq(
        advertised,
        again.retry.as_ref().expect("again")
    ));
    assert!(Arc::ptr_eq(advertised, bash.retry.as_ref().expect("bash")));
    assert!(without.retry.is_none(), "nothing without patterns");
    assert_eq!(with.hash, without.hash, "retry_on_log is not hashed");
    assert_eq!(with.hash, again.hash);
    Ok(())
}

/// Refused at parse where the config shows there is no tee (an entrypoint),
/// and failing the run before it starts otherwise.
#[tokio::test]
async fn retry_on_log_without_a_tee_fails_loudly() -> anyhow::Result<()> {
    let parsed = parse_def(
        &Driver::new_exec(),
        HashMap::from([
            ("run".to_string(), strs(&["/bin/sh", "-c", "true"])),
            ("entrypoint".to_string(), Value::Bool(true)),
            ("retry_on_log".to_string(), strs(&["x"])),
        ]),
    )
    .await;
    let err = failure(parsed, "refused on an entrypoint");
    assert!(format!("{err:#}").contains("retry_on_log"), "{err:#}");

    let def = sh_def("echo ran; exit 1", &["ran"]).await?;
    let (_tx, rx) = hplugin::driver::signal_channel();
    let (result, _root) = run_def(&def, RunStdio::Inherit(Foreground::new(rx, vec![]))).await;
    let err = failure(result, "an uncaptured run with patterns is refused");
    assert!(
        format!("{err:#}").contains("not captured"),
        "says why: {err:#}"
    );
    Ok(())
}

/// I6 case (b): a failed exit about to be marked first kills what the run
/// left in its group, here a background job still holding the output pipe,
/// so the post-wait drain times out too and the unterminated last line is
/// matched on what was received.
#[tokio::test]
async fn failed_exit_kills_the_group() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let pidfile = root.path().join("bg.pid");
    let script = format!(
        "sleep 60 & echo $! > '{}'; printf 'upstream said: 503'; exit 7",
        pidfile.display()
    );
    let def = sh_def(&script, &["503$"]).await?;
    let (result, _sbx) = run_def(&def, RunStdio::Captured).await;
    let err = failure(result, "exit 7 fails");
    let mark = retryable(&err).expect("matched after the drain timed out");
    assert_eq!(mark.detail, "503$");

    let pid: i32 = std::fs::read_to_string(&pidfile)?.trim().parse()?;
    assert!(
        !hproc::pid_alive(pid),
        "the background job is gone before the failure is reported"
    );
    Ok(())
}

/// A runner host that leaves the spec as it is, owning one request. With
/// `agent_socket` it also says the spawn is an agent client (the session
/// runner's `SOCK_ENV`), so the spawn is armed with a report file.
struct PassThrough {
    request_id: &'static str,
    agent_socket: Option<PathBuf>,
}

#[async_trait::async_trait]
impl hexecrunner::RunnerHost for PassThrough {
    fn owns(&self, request_id: &str) -> bool {
        request_id == self.request_id
    }
    fn alive(&self) -> bool {
        true
    }
    async fn prepare(
        &self,
        _request_id: &str,
        _addr: &hmodel::htaddr::Addr,
        mut rewrite: hexecrunner::SpecRewrite,
        _tty: bool,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hexecrunner::PrepareOutcome> {
        if let Some(socket) = &self.agent_socket {
            rewrite.env.push((
                hexecrunner::agent::SOCK_ENV.into(),
                socket.clone().into_os_string(),
            ));
        }
        Ok(hexecrunner::PrepareOutcome {
            rewrite,
            supplies_environment: false,
        })
    }
}

/// `script` under a runner, with `retry_on_log` matching `flaky`, in request
/// `request_id` owned by a [`PassThrough`].
async fn run_under_runner(
    script: &str,
    request_id: &'static str,
    agent_socket: Option<PathBuf>,
) -> anyhow::Error {
    hexecrunner::install_host(Arc::new(PassThrough {
        request_id,
        agent_socket,
    }));
    let def = parse_def(
        &Driver::new_exec(),
        HashMap::from([
            ("run".to_string(), strs(&["/bin/sh", "-c", script])),
            ("retry_on_log".to_string(), strs(&["flaky"])),
            (
                "runner".to_string(),
                Value::String("//tools:runner".to_string()),
            ),
        ]),
    )
    .await
    .expect("parse");
    let (result, _root) = run_def_in(&def, RunStdio::Captured, request_id).await;
    failure(result, "exit 3 fails")
}

/// I6 case b: under a runner that reports nothing, a matching failure is not
/// marked retryable but `StillRunning`, naming the pattern.
#[tokio::test]
async fn retry_on_log_under_a_runner_without_confirmation_is_still_running() {
    let err = run_under_runner("echo flaky; exit 3", "retry-on-log-runner", None).await;
    assert!(retryable(&err).is_none(), "{err:#}");
    let mark = hplugin::error::still_running(&err).expect("marked still running");
    assert!(mark.detail.contains("`flaky`"), "{}", mark.detail);
    // The remedy is exec's to give; the engine's hint only quotes it.
    assert!(
        mark.detail
            .ends_with("use a session runner, which does, or drop the runner"),
        "{}",
        mark.detail
    );

    // An agent runner that wrote nothing: not confirmed either.
    let sock = tempfile::tempdir().expect("tempdir");
    let err = run_under_runner(
        "echo flaky; exit 3",
        "retry-on-log-agent-silent",
        Some(sock.path().join("a.sock")),
    )
    .await;
    assert!(retryable(&err).is_none(), "{err:#}");
    assert!(hplugin::error::still_running(&err).is_some(), "{err:#}");
}

/// Under an agent runner that reports the group confirmed empty, a matching
/// failure is retryable. The script stands in for the agent: it writes the
/// verdict where the report variable says.
#[tokio::test]
async fn retry_on_log_under_an_agent_that_confirms_is_retryable() {
    let sock = tempfile::tempdir().expect("tempdir");
    let err = run_under_runner(
        &format!(
            "echo flaky; printf 'group-empty\\n' > \"${}\"; exit 3",
            hexecrunner::agent::REPORT_ENV
        ),
        "retry-on-log-agent-confirms",
        Some(sock.path().join("a.sock")),
    )
    .await;
    let mark = retryable(&err).expect("marked retryable");
    assert_eq!(mark.kind, RetryableKind::LogMatch);
    assert!(hplugin::error::still_running(&err).is_none(), "{err:#}");
}

/// An agent runner whose report file could not be created says so, rather
/// than reading as a runner that reports nothing.
#[tokio::test]
async fn retry_on_log_under_an_unreported_agent_says_why() {
    let sock = tempfile::tempdir().expect("tempdir");
    let err = run_under_runner(
        "echo flaky; exit 3",
        "retry-on-log-agent-unreported",
        Some(sock.path().join("missing").join("a.sock")),
    )
    .await;
    assert!(retryable(&err).is_none(), "{err:#}");
    let mark = hplugin::error::still_running(&err).expect("marked still running");
    assert!(
        mark.detail.contains("could not create the file"),
        "{}",
        mark.detail
    );
}

/// What a stopped run ran under.
enum Under {
    Nothing,
    /// A runner that reports nothing.
    Runner,
    /// An agent runner, its socket here.
    Agent(PathBuf),
}

/// `script` (no `retry_on_log`), stopped once it has created `started`, as
/// the engine's timeout stops a run (I6 case a): its error.
async fn stopped_run(
    script: &str,
    request_id: &'static str,
    under: Under,
    started: &std::path::Path,
) -> anyhow::Error {
    stopped_run_by(script, request_id, under, started, true).await
}

/// [`stopped_run`], stopped as timed out or, with `timed_out` false, as a
/// user's Ctrl-C or `--fail-fast` stops it.
async fn stopped_run_by(
    script: &str,
    request_id: &'static str,
    under: Under,
    started: &std::path::Path,
    timed_out: bool,
) -> anyhow::Error {
    let mut config = HashMap::from([("run".to_string(), strs(&["/bin/sh", "-c", script]))]);
    let agent_socket = match under {
        Under::Nothing => None,
        Under::Runner => Some(None),
        Under::Agent(socket) => Some(Some(socket)),
    };
    if let Some(agent_socket) = agent_socket {
        hexecrunner::install_host(Arc::new(PassThrough {
            request_id,
            agent_socket,
        }));
        config.insert(
            "runner".to_string(),
            Value::String("//tools:runner".to_string()),
        );
    }
    let def = parse_def(&Driver::new_exec(), config).await.expect("parse");
    let ctoken = StdCancellationToken::new();
    let started = started.to_path_buf();
    let stopper = tokio::spawn(enclose!((ctoken) async move {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if timed_out {
            ctoken.cancel_timed_out();
        } else {
            ctoken.cancel();
        }
    }));
    let (result, _root) = run_def_until(&def, RunStdio::Captured, request_id, &ctoken).await;
    stopper.abort();
    let err = failure(result, "a stopped run fails");
    assert_eq!(hcore::hmemoizer::chain_message(&err), "cancelled");
    err
}

/// I6 case a with no runner: a stopped run's group is killed and confirmed
/// gone, a background job that ignored the SIGINT included, so the engine
/// may retry it if it timed out. No mark.
#[tokio::test]
async fn a_stopped_run_confirms_its_group_gone() {
    let root = tempfile::tempdir().expect("tempdir");
    let (bg, started) = (root.path().join("bg"), root.path().join("started"));
    let err = stopped_run(
        &format!(
            "sleep 300 & echo $! > '{}'; : > '{}'; wait",
            bg.display(),
            started.display()
        ),
        "stopped-local",
        Under::Nothing,
        &started,
    )
    .await;
    assert!(hplugin::error::still_running(&err).is_none(), "{err:#}");
    let pid: i32 = std::fs::read_to_string(&bg)
        .expect("bg pid")
        .trim()
        .parse()
        .expect("pid");
    assert!(
        !hproc::pid_alive(pid),
        "the background job is gone before the failure is reported"
    );
}

/// I6 case a under a runner that reports nothing: killing what this driver
/// spawned does not reach a target that lives elsewhere, so a stopped run is
/// `StillRunning`, and a timeout is not retried.
#[tokio::test]
async fn a_stopped_run_under_a_runner_is_still_running() {
    let root = tempfile::tempdir().expect("tempdir");
    let started = root.path().join("started");
    let err = stopped_run(
        &format!(": > '{}'; sleep 300", started.display()),
        "stopped-runner",
        Under::Runner,
        &started,
    )
    .await;
    let mark = hplugin::error::still_running(&err).expect("marked still running");
    assert!(
        mark.detail
            .starts_with("the run was stopped, but the runner does not report"),
        "{}",
        mark.detail
    );
}

/// I6 case a under an agent runner: confirmed only by the agent's report.
/// The script stands in for the agent, writing the verdict where the report
/// variable says; an agent that writes nothing leaves it `StillRunning`.
#[tokio::test]
async fn a_stopped_run_under_an_agent_is_confirmed_by_its_report() {
    let root = tempfile::tempdir().expect("tempdir");
    let started = root.path().join("started");
    let err = stopped_run(
        &format!(
            "printf 'group-empty\\n' > \"${}\"; : > '{}'; sleep 300",
            hexecrunner::agent::REPORT_ENV,
            started.display()
        ),
        "stopped-agent-confirms",
        Under::Agent(root.path().join("a.sock")),
        &started,
    )
    .await;
    assert!(hplugin::error::still_running(&err).is_none(), "{err:#}");

    let silent = root.path().join("silent-started");
    let err = stopped_run(
        &format!(": > '{}'; sleep 300", silent.display()),
        "stopped-agent-silent",
        Under::Agent(root.path().join("b.sock")),
        &silent,
    )
    .await;
    let mark = hplugin::error::still_running(&err).expect("marked still running");
    assert!(
        mark.detail.contains("agent did not confirm"),
        "{}",
        mark.detail
    );
}

/// A user's stop (Ctrl-C, `--fail-fast`) is never retried, so it does not
/// wait for the agent's report: a silent agent, which a timeout waits on for
/// the whole report window and then marks `StillRunning`, leaves a plain stop
/// unmarked and prompt.
#[tokio::test]
async fn a_plain_stop_under_an_agent_does_not_wait_for_its_report() {
    let root = tempfile::tempdir().expect("tempdir");
    let started = root.path().join("started");
    let began = std::time::Instant::now();
    let err = stopped_run_by(
        &format!(": > '{}'; sleep 300", started.display()),
        "stopped-agent-plain",
        Under::Agent(root.path().join("a.sock")),
        &started,
        false,
    )
    .await;
    assert!(hplugin::error::still_running(&err).is_none(), "{err:#}");
    let report_window = proc_exec::CANCEL_GRACE + LEFTOVER_KILL_WITHIN + AGENT_REPORT_SLACK;
    assert!(
        began.elapsed() < report_window,
        "a plain stop took {:?}, the agent's whole report window is {report_window:?}",
        began.elapsed()
    );
}
