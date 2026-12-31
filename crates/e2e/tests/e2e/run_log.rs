//! A run's live log (`<home>/runs/<engine-id>/<n>.log`), as the engine keeps
//! it. A driver may also return a log as an artifact at the end of the run:
//! these tests cover what that does to the live log, and that no log reaches
//! a hash. The writer, the scrubber and the life of the file have unit tests
//! in `crates/engine/src/engine/run_log.rs`.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use hcore::events::CacheOutcomeKind;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::event::BuildEventKind;
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::hartifactcontent::WalkEntryKind;
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use hplugin::driver::outputartifact::{self, OutputArtifact};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The credential that every `returns_log` target gets. The driver leaks it
/// into the log it returns.
const SECRET: &str = "returned-log-s3cr3t-value";

const RETURNED: &str = "returned log with ";

/// The bytes of the cache entry's `Log` for `addr` at its current `hashin`.
pub(crate) async fn cached_log(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Option<String>> {
    let addr = parse_addr(addr)?;
    let hashin = Arc::clone(engine)
        .meta(engine.new_state(), &addr)
        .await?
        .hashin;
    let Some(log) = engine.cached_log(&addr, &hashin)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for entry in log.walk()? {
        if let WalkEntryKind::File { mut data, .. } = entry?.kind {
            std::io::Read::read_to_end(&mut data, &mut out)?;
        }
    }
    Ok(Some(String::from_utf8(out)?))
}

/// How a `returns_log` target returns its log, from its name's prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Returns {
    /// A regular file inside the sandbox: imported.
    Inside,
    /// An inline `Content::Raw`: imported.
    Raw,
    /// A file outside the sandbox: "log unavailable".
    Outside,
    /// A symlink inside the sandbox to a file inside it: "log unavailable".
    Symlink,
    /// A file inside the sandbox nobody may read: "log unavailable".
    Unreadable,
}

impl Returns {
    const ALL: [Self; 5] = [
        Self::Inside,
        Self::Raw,
        Self::Outside,
        Self::Symlink,
        Self::Unreadable,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Inside => "inside",
            Self::Raw => "raw",
            Self::Outside => "outside",
            Self::Symlink => "symlink",
            Self::Unreadable => "unreadable",
        }
    }

    fn imported(self) -> bool {
        matches!(self, Self::Inside | Self::Raw)
    }
}

/// A driver that returns its log as an artifact at the end of the run. It
/// wraps the bash driver, which streams to the writers it gets, and then also
/// returns a log of its own.
struct ReturnsLog {
    bash: pluginexec::Driver,
    /// Where the `outside` variant's file lives.
    outside: PathBuf,
    /// `returns_log` or `silent`. The `silent` driver declares that it does
    /// not stream its log. The host's proxy declares the same for a plugin
    /// that does not read `log_capture`.
    name: &'static str,
}

/// A file named `name` under `dir` holding the returned log.
fn returned_file(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let path = dir.join(name);
    std::fs::write(&path, format!("{RETURNED}{SECRET}\n"))?;
    Ok(path)
}

fn log_artifact(content: outputartifact::Content) -> OutputArtifact {
    OutputArtifact {
        group: String::new(),
        name: "log.txt".to_string(),
        r#type: outputartifact::Type::Log,
        content,
        hashout: String::new(),
    }
}

fn file_content(path: &Path) -> anyhow::Result<outputartifact::Content> {
    Ok(outputartifact::Content::File(outputartifact::ContentFile {
        source_path: path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("not UTF-8"))?
            .to_string(),
        out_path: "log.txt".to_string(),
        x: false,
        passthrough: false,
    }))
}

impl ReturnsLog {
    /// The log this run returns, made once the run is over and while its
    /// sandbox exists.
    fn returned(&self, returns: Returns, sandbox: &Path) -> anyhow::Result<OutputArtifact> {
        let content = match returns {
            Returns::Inside => file_content(&returned_file(sandbox, "returned.log")?)?,
            Returns::Raw => outputartifact::Content::Raw(outputartifact::ContentRaw {
                data: format!("{RETURNED}{SECRET}\n").into_bytes(),
                path: "log.txt".to_string(),
                x: false,
            }),
            Returns::Outside => {
                std::fs::create_dir_all(&self.outside)?;
                file_content(&returned_file(&self.outside, "returned.log")?)?
            }
            Returns::Symlink => {
                let target = returned_file(sandbox, "returned-target.log")?;
                let link = sandbox.join("returned.log");
                std::os::unix::fs::symlink(&target, &link)?;
                file_content(&link)?
            }
            Returns::Unreadable => {
                let path = returned_file(sandbox, "returned.log")?;
                std::fs::set_permissions(
                    &path,
                    std::os::unix::fs::PermissionsExt::from_mode(0o000),
                )?;
                file_content(&path)?
            }
        };
        Ok(log_artifact(content))
    }
}

#[async_trait::async_trait]
impl ManagedDriver for ReturnsLog {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: self.name.to_string(),
        })
    }
    fn streams_log(&self) -> bool {
        self.name != "silent"
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        assert!(
            req.request.log_capture,
            "the engine hands a captured run its writers"
        );
        let name = req.request.target.addr.name.to_string();
        let returns = Returns::ALL
            .into_iter()
            .find(|r| name.starts_with(r.name()))
            .ok_or_else(|| anyhow::anyhow!("no variant in {name}"))?;
        let sandbox = req.sandbox_dir.clone();
        let ran = ManagedDriver::run(&self.bash, req, ctoken).await;
        let returned = self.returned(returns, &sandbox)?;
        match ran {
            Ok(mut res) => {
                res.artifacts.push(returned);
                Ok(res)
            }
            Err(e) => Err(hplugin::error::with_failure_artifacts(e, vec![returned])),
        }
    }
}

/// A workspace whose `returns_log` and `silent` drivers are [`ReturnsLog`],
/// beside plain `bash`.
fn returns_log_workspace(outside: &Path) -> anyhow::Result<htestkit::Workspace> {
    let returns_log = |name| ReturnsLog {
        bash: pluginexec::Driver::new_bash().with_host_path(),
        outside: outside.join("logs"),
        name,
    };
    htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_managed_driver(Box::new(returns_log("returns_log")))
        .with_managed_driver(Box::new(returns_log("silent")))
        .build()
}

/// A run starts with `log_not_streamed` when its driver does not stream its
/// log and writes nothing to its writers. While it runs, a reader in another
/// engine finds it through the session. That reader gets "this target's
/// driver does not stream its log" (`LogNotStreamed`), not "no log". Once the
/// run ends, the log it returned is imported and read from the cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_driver_reads_not_streamed_until_its_log_is_imported() -> anyhow::Result<()> {
    use heph::engine::{LogNotStreamed, LogOptions, LogSource};
    use heph::tui::session::{HeaderKind, SessionHeader, SessionRunLogLocator, SessionSlot};
    let outside = tempfile::tempdir()?;
    let gate = tempfile::tempdir()?;
    let gate = gate.path().join("gate");
    let user = tempfile::tempdir()?;
    let ws = returns_log_workspace(outside.path())?;
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "raw_silent", driver = "silent", out = "o.txt",
       run = ["while [ ! -e {} ]; do sleep 0.02; done", "printf ok > o.txt"])
"#,
            gate.display()
        ),
    );
    let slot = Arc::new(SessionSlot::new());
    let root = heph::tui::session::SessionRoot::from_env(None, Some(user.path().as_os_str()));
    let sessions = root.clone().expect("root").expect("recording on");
    slot.configure(root, vec!["heph".into()]);
    slot.set_workspace(ws.dir.path(), ws.dir.path(), &ws.engine.home);
    let opened = slot
        .open(
            SessionHeader {
                kind: HeaderKind::Build,
                label: "run".into(),
            },
            false,
        )
        .expect("a session opened");
    let located = LogOptions {
        locator: Some(Arc::new(SessionRunLogLocator::new(sessions))),
        ..LogOptions::default()
    };

    // The run's events reach its session, as `heph run`'s view hands them on.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let tap = opened.tap.clone();
    let forward = tokio::spawn(async move {
        let mut start = None;
        while let Some(ev) = rx.recv().await {
            if let BuildEventKind::ExecuteStart {
                log_not_streamed, ..
            } = &ev.kind
            {
                start = Some(*log_not_streamed);
            }
            tap.event(ev);
        }
        start
    });
    let addr = parse_addr("//app:raw_silent")?;
    let run = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        let addr = addr.clone();
        async move {
            Arc::clone(&engine)
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(drop)
        }
    });

    // Another engine on the same home, as `heph log` is.
    let reader = Engine::new(heph::engine::Config::for_tests(ws.dir.path().to_path_buf()))?;
    let reader = Arc::new(reader);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let err = loop {
        match reader.open_log(&addr, &located).await {
            Err(e) if e.is::<LogNotStreamed>() => break e,
            Ok(None) => {}
            other => panic!("before the run ends: {:?}", other.map(|l| l.is_some())),
        }
        assert!(std::time::Instant::now() < deadline, "never NotStreamed");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    let e = err
        .downcast_ref::<LogNotStreamed>()
        .expect("LogNotStreamed");
    assert_eq!(e.session, Some(opened.id.encode()));
    // The engine that runs it answers the same, in-process and with no
    // session. For its own run, "does not stream" comes before "no output yet".
    let own = ws
        .engine
        .open_log(&addr, &LogOptions::default())
        .await
        .map(|l| l.is_some())
        .expect_err("its own run, not streamed");
    assert_eq!(
        own.downcast_ref::<LogNotStreamed>()
            .map(|e| e.session.clone()),
        Some(None),
        "{own:#}"
    );
    // A follow (`heph log -f`) waits for the run instead, and says why. It
    // reads the imported log once it is stored, whether or not the follow was
    // asked to wait for a start.
    let mut follower = reader
        .follow_log(&addr, &located, false)
        .await?
        .expect("a follow waits for the run");
    assert_eq!(
        follower.not_streamed().map(|n| n.session.clone()),
        Some(Some(opened.id.encode()))
    );
    assert!(follower.info().is_none());
    assert!(
        matches!(follower.poll()?, heph::engine::FollowStep::Idle),
        "nothing to read while the run goes on"
    );
    // The record of the start names no hashin, so it does not answer a
    // request for a given hashin.
    let hashed = LogOptions {
        hashin: Some("h-other".into()),
        ..located.clone()
    };
    assert!(reader.open_log(&addr, &hashed).await?.is_none());

    std::fs::write(&gate, "")?;
    run.await??;
    assert_eq!(
        forward.await?,
        Some(true),
        "ExecuteStart{{log_not_streamed}}"
    );
    let log = reader.open_log(&addr, &located).await?.expect("the log");
    assert_eq!(log.info().source, LogSource::Cache { remote: false });
    let mut text = String::new();
    std::io::Read::read_to_string(&mut log.reader()?, &mut text)?;
    assert!(text.starts_with(RETURNED), "the imported log: {text:?}");

    // The follower started mid-run reads the same log, then ends.
    let mut followed = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        match follower.poll()? {
            heph::engine::FollowStep::Bytes(b) => followed.extend_from_slice(&b),
            heph::engine::FollowStep::Idle => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the follow never ended"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            heph::engine::FollowStep::End => break,
        }
    }
    assert_eq!(String::from_utf8_lossy(&followed), text);
    assert!(follower.not_streamed().is_none());
    slot.finish(Some(0));
    Ok(())
}

/// A follow (`heph log -f`) of a run that does not stream its log ends when
/// that run is cancelled and stores nothing, as the follow of a streamed run
/// does. Without this, it waits forever for a log that never comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_of_a_cancelled_silent_run_ends() -> anyhow::Result<()> {
    use heph::engine::{FollowStep, LogOptions};
    use heph::tui::session::{HeaderKind, SessionHeader, SessionRunLogLocator, SessionSlot};
    let outside = tempfile::tempdir()?;
    let gate = tempfile::tempdir()?;
    let gate = gate.path().join("gate");
    let user = tempfile::tempdir()?;
    let ws = returns_log_workspace(outside.path())?;
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "raw_silent", driver = "silent", out = "o.txt",
       run = ["while [ ! -e {} ]; do sleep 0.02; done", "printf ok > o.txt"])
"#,
            gate.display()
        ),
    );
    let slot = Arc::new(SessionSlot::new());
    let root = heph::tui::session::SessionRoot::from_env(None, Some(user.path().as_os_str()));
    let sessions = root.clone().expect("root").expect("recording on");
    slot.configure(root, vec!["heph".into()]);
    slot.set_workspace(ws.dir.path(), ws.dir.path(), &ws.engine.home);
    let opened = slot
        .open(
            SessionHeader {
                kind: HeaderKind::Build,
                label: "run".into(),
            },
            false,
        )
        .expect("a session opened");
    let located = LogOptions {
        locator: Some(Arc::new(SessionRunLogLocator::new(sessions))),
        ..LogOptions::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let ctoken = rs.ctoken().clone();
    let tap = opened.tap.clone();
    let forward = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            tap.event(ev);
        }
    });
    let addr = parse_addr("//app:raw_silent")?;
    let run = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        let addr = addr.clone();
        async move {
            Arc::clone(&engine)
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(drop)
        }
    });

    let reader = Arc::new(Engine::new(heph::engine::Config::for_tests(
        ws.dir.path().to_path_buf(),
    ))?);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut follower = loop {
        if let Some(f) = reader.follow_log(&addr, &located, false).await?
            && f.not_streamed().is_some()
        {
            break f;
        }
        assert!(std::time::Instant::now() < deadline, "never NotStreamed");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };

    ctoken.cancel();
    assert!(run.await?.is_err(), "the run was cancelled");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match follower.poll()? {
            FollowStep::Bytes(b) => panic!("a cancelled run stored no log: {b:?}"),
            FollowStep::Idle => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the follow of a cancelled run never ended"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            FollowStep::End => break,
        }
    }
    assert!(follower.not_streamed().is_none());
    slot.finish(Some(1));
    drop(forward);
    Ok(())
}

/// A run streams a log, then returns a longer one, which is imported. A
/// follower sees one whole log, the streamed one or the imported one. It never
/// sees the streamed bytes followed by the rest of the imported log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follower_of_a_returned_log_import_never_sees_a_splice() -> anyhow::Result<()> {
    use heph::engine::{FollowStep, LogOptions};
    let outside = tempfile::tempdir()?;
    let gate = tempfile::tempdir()?;
    let gate = gate.path().join("gate");
    let ws = returns_log_workspace(outside.path())?;
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "raw_gated", driver = "returns_log", out = "o.txt",
       run = ["echo s", "while [ ! -e {} ]; do sleep 0.02; done", "printf ok > o.txt"])
"#,
            gate.display()
        ),
    );
    let addr = parse_addr("//app:raw_gated")?;
    let mut f = ws
        .engine
        .follow_log(&addr, &LogOptions::default(), true)
        .await?
        .expect("a follower");
    let run = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        let addr = addr.clone();
        async move {
            let rs = engine.new_state();
            Arc::clone(&engine)
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(drop)
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut got = Vec::new();
    let mut gated = false;
    loop {
        match f.poll()? {
            FollowStep::Bytes(b) => got.extend_from_slice(&b),
            FollowStep::End => break,
            FollowStep::Idle => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "stalled at {:?}",
                    String::from_utf8_lossy(&got)
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        // The streamed bytes are read. Let the run end, so that its log is
        // imported while the follower still reads.
        if !gated && got == b"s\n" {
            std::fs::write(&gate, "")?;
            gated = true;
        }
    }
    run.await??;
    let streamed = "s\n";
    let imported = format!("{RETURNED}{SECRET}\n");
    let got = String::from_utf8(got)?;
    assert!(
        got == streamed || got == imported,
        "one log whole, not a splice: {got:?}"
    );
    assert_eq!(
        cached_log(&ws.engine, "//app:raw_gated").await?.as_deref(),
        Some(imported.as_str()),
        "the returned log wins in the entry"
    );
    Ok(())
}

/// A failure slot's `log.txt`, when the slot is complete.
fn slot_log(engine: &Engine, addr: &str) -> Option<String> {
    let addr = parse_addr(addr).expect("addr");
    let slots = engine.failure_slots();
    slots.read(&addr)?;
    std::fs::read_to_string(slots.slot_dir(&addr).join("log.txt")).ok()
}

/// A driver streams a log and also returns one as an artifact at the end of
/// the run. A regular file inside the sandbox, or an inline log, is imported
/// and scrubbed. It replaces the streamed log, in the cache entry on success
/// and in the failure slot on failure. A path outside the sandbox, a symlink
/// or an unreadable file is "log unavailable": the streamed bytes are kept,
/// and nothing of the returned log is.
#[tokio::test]
async fn returned_log_imported() -> anyhow::Result<()> {
    let outside = tempfile::tempdir()?;
    let ws = returns_log_workspace(outside.path())?;
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{SECRET}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
"#
        ),
    );
    let mut build = String::new();
    for returns in Returns::ALL {
        for (suffix, exit) in [("ok", "0"), ("fail", "3")] {
            build.push_str(&format!(
                r#"target(name = "{name}_{suffix}", driver = "returns_log", out = "o.txt",
       credentials = ["//auth:t"],
       run = ["echo \"streamed-out $TOKEN\"", "echo streamed-err >&2",
              "printf ok > o.txt", "exit {exit}"])
"#,
                name = returns.name(),
            ));
        }
    }
    ws.write_build_file("app", &build);

    for returns in Returns::ALL {
        if returns == Returns::Unreadable && running_privileged() {
            // An unreadable file is readable to a privileged user.
            continue;
        }
        let ok = format!("//app:{}_ok", returns.name());
        ws.run(&ok).await?;
        let log = cached_log(&ws.engine, &ok)
            .await?
            .unwrap_or_else(|| panic!("{ok}: the entry keeps a log"));
        let fail = format!("//app:{}_fail", returns.name());
        assert!(ws.run(&fail).await.is_err(), "{fail} exits 3");
        let failed =
            slot_log(&ws.engine, &fail).unwrap_or_else(|| panic!("{fail}: the slot keeps a log"));
        for (addr, log) in [(&ok, &log), (&fail, &failed)] {
            assert!(!log.contains(SECRET), "{addr}: scrubbed: {log:?}");
            if returns.imported() {
                assert_eq!(
                    log,
                    &format!("{RETURNED}[redacted]\n"),
                    "{addr}: the returned log wins over the streamed bytes"
                );
            } else {
                assert!(
                    log.contains("streamed-out [redacted]") && log.contains("streamed-err"),
                    "{addr}: the streamed bytes are kept: {log:?}"
                );
                assert!(
                    !log.contains(RETURNED),
                    "{addr}: nothing of a refused log is imported: {log:?}"
                );
            }
        }
    }
    Ok(())
}

/// Whether this process reads files whatever their mode (root).
fn running_privileged() -> bool {
    let probe = tempfile::NamedTempFile::new().expect("probe");
    std::fs::set_permissions(
        probe.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .expect("chmod");
    std::fs::File::open(probe.path()).is_ok()
}

/// The `bash`-only engine over `root`.
fn engine(root: &Path) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(heph::engine::Config::for_tests(root.to_path_buf()))?;
    let r = root.to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    Ok(Arc::new(e))
}

async fn result(
    engine: &Arc<Engine>,
    addr: &str,
    opts: &ResultOptions,
) -> anyhow::Result<Arc<hplugin::eresult::EResult>> {
    Arc::clone(engine)
        .result_addr(
            engine.new_state(),
            &parse_addr(addr)?,
            OutputMatcher::All,
            opts,
        )
        .await
}

/// [`result`] in a request with an event stream, and every event of it,
/// through its end: the stream closes when the request's data drops.
async fn result_with_events(
    engine: &Arc<Engine>,
    addr: &str,
) -> anyhow::Result<Vec<BuildEventKind>> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    Arc::clone(engine)
        .result_addr(
            rs,
            &parse_addr(addr)?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    let mut out = Vec::new();
    let collect = async {
        while let Some(ev) = rx.recv().await {
            out.push(ev.kind);
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), collect)
        .await
        .map_err(|_elapsed| anyhow::anyhow!("the request's stream never ended"))?;
    Ok(out)
}

fn pool_usage(events: &[BuildEventKind]) -> Vec<&BuildEventKind> {
    events
        .iter()
        .filter(|e| matches!(e, BuildEventKind::PoolUsage { .. }))
        .collect()
}

/// Every `*.log` under `<home>/runs/`.
fn live_files(engine: &Engine) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(dirs) = std::fs::read_dir(engine.home.join("runs")) else {
        return out;
    };
    for dir in dirs.flatten() {
        for f in std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            if f.path().extension().is_some_and(|e| e == "log") {
                out.push(f.path());
            }
        }
    }
    out
}

/// A log is only for diagnosis and reaches no hash. Two forced runs whose
/// logs differ give the same output hash, and a dependent stays a cache hit.
/// Nothing the target sees (env, argv, its tree) names `runs/`. A warm build
/// where every target is a hit creates no live file.
#[tokio::test]
async fn log_never_reaches_hashin() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(
        ws.path().join("p").join("BUILD"),
        r#"
target(name = "t", driver = "bash", out = "t.txt",
       run = ["echo \"noise $RANDOM$RANDOM $$\"", "echo \"noise $RANDOM\" >&2",
              "{ env; echo \"argv: $0 $*\"; find .. ../.. 2>/dev/null; } > t.txt"])
target(name = "d", driver = "bash", out = "d.txt", deps = [":t"],
       run = "cat $SRC > d.txt")
"#,
    )?;
    let engine = engine(ws.path())?;
    let forced = ResultOptions {
        force: true,
        ..Default::default()
    };

    // A result holds a read lock on its entry: read what is needed and drop
    // it before the next forced run of the same target.
    let hashouts = |r: Arc<hplugin::eresult::EResult>| -> Vec<String> {
        r.artifacts_meta.iter().map(|m| m.hashout.clone()).collect()
    };
    let first = hashouts(result(&engine, "//p:t", &forced).await?);
    let first_log = cached_log(&engine, "//p:t").await?.expect("first log");
    drop(result(&engine, "//p:d", &ResultOptions::default()).await?);
    let second_res = result(&engine, "//p:t", &forced).await?;
    let seen = htestkit::artifact_string(&second_res);
    let second = hashouts(second_res);
    let second_log = cached_log(&engine, "//p:t").await?.expect("second log");
    assert_ne!(first_log, second_log, "the two runs' logs differ");
    assert_eq!(first, second, "a log never reaches an output hash");

    // What the target saw names no live log.
    let runs = engine.home.join("runs");
    assert!(
        !seen.contains(&*runs.to_string_lossy()) && !seen.contains("/runs/"),
        "a runs/ path reached the target: {seen}"
    );
    assert!(
        !seen.lines().any(|l| l.ends_with(".log")),
        "a log file in the target's tree: {seen}"
    );

    // The dependent is a hit after the second run.
    let (res, events) = crate::common::run_drain_events(
        &engine,
        &heph::htmatcher::Matcher::Addr(parse_addr("//p:d")?),
    )
    .await;
    assert!(res?.errors.is_empty());
    let outcome: Vec<CacheOutcomeKind> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome { addr, outcome, .. } if addr == "//p:d" => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcome, [CacheOutcomeKind::LocalHit], "{outcome:?}");

    // A warm, all-hit build on a fresh engine writes no live file and makes
    // no runs/ directory of its own.
    let before = runs_entries(&engine);
    let warm = self::engine(ws.path())?;
    result(&warm, "//p:d", &ResultOptions::default()).await?;
    result(&warm, "//p:t", &ResultOptions::default()).await?;
    assert_eq!(
        runs_entries(&warm),
        before,
        "an all-hit build touched runs/"
    );
    assert!(live_files(&warm).is_empty(), "{:?}", live_files(&warm));
    Ok(())
}

/// The `RunLog` records an engine announced.
#[derive(Debug, Default)]
struct Announced(std::sync::Mutex<Vec<hcore::session_record::RunLogRecord>>);

impl hcore::session_record::RunLogAnnouncer for Announced {
    fn run_log_created(&self, record: hcore::session_record::RunLogRecord) {
        self.0.lock().expect("announced").push(record);
    }
}

/// The `bash`-only engine over `root`, announcing its live logs to `to`.
fn announcing_engine(root: &Path, to: &Arc<Announced>) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(heph::engine::Config::for_tests(root.to_path_buf()))?;
    e.set_run_log_announcer(Arc::clone(to) as _);
    let r = root.to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    Ok(Arc::new(e))
}

/// A cold run announces its live log once (addr, hashin, the file relative
/// to the home). A warm build where every target is a hit writes no live
/// file, announces no `RunLog` record, and sends no `PoolUsage` and no
/// `ResultOutputs`.
#[tokio::test]
async fn warm_build_pays_nothing_for_logs() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(
        ws.path().join("p").join("BUILD"),
        r#"target(name = "t", driver = "bash", out = "t.txt", run = ["echo hi", "printf t > t.txt"])"#,
    )?;
    let cold_seen = Arc::new(Announced::default());
    let cold = announcing_engine(ws.path(), &cold_seen)?;
    let cold_events = result_with_events(&cold, "//p:t").await?;
    // The run was admitted, so the stream reports the pool's use. This shows
    // that the stream can carry the event that the warm build must not send.
    assert!(
        !pool_usage(&cold_events).is_empty(),
        "a cold build reported no PoolUsage"
    );
    let hashin = Arc::clone(&cold)
        .meta(cold.new_state(), &parse_addr("//p:t")?)
        .await?
        .hashin;
    let records = cold_seen.0.lock().expect("announced").clone();
    assert_eq!(records.len(), 1, "{records:?}");
    let rec = records.first().expect("one record");
    assert_eq!(
        (rec.addr.as_str(), rec.hashin.as_str()),
        ("//p:t", &*hashin)
    );
    assert!(rec.relative_file().is_some(), "{rec:?}");
    drop(cold);

    let warm_seen = Arc::new(Announced::default());
    let warm = announcing_engine(ws.path(), &warm_seen)?;
    // The warm engine's start sweep runs on the blocking pool, and nothing
    // awaits it. It removes the cold engine's directory if that outlived the
    // drop, because a task of the cold build still held the engine. Let the
    // sweep finish first, so the listing below shows only what the build does.
    warm.run_logs_start_sweep().await;
    let before = runs_entries(&warm);
    let warm_events = result_with_events(&warm, "//p:t").await?;
    assert!(
        warm_seen.0.lock().expect("announced").is_empty(),
        "a hit announced a RunLog record"
    );
    assert!(live_files(&warm).is_empty(), "{:?}", live_files(&warm));
    // No entry appeared. One may still disappear: a task of the cold build that
    // held the engine past `drop(cold)` removes its directory when it ends.
    let after = runs_entries(&warm);
    assert!(
        after.is_subset(&before),
        "an all-hit build touched runs/: {before:?} -> {after:?}"
    );
    // It admitted nothing, so it reports no pool use either.
    assert!(
        pool_usage(&warm_events).is_empty(),
        "{:?}",
        pool_usage(&warm_events)
    );
    // It does not report the outputs of a hit either: a viewer reads those on
    // demand. The cold run sent one such event, so the stream can carry it.
    let result_outputs = |events: &[BuildEventKind]| {
        events
            .iter()
            .filter(|e| matches!(e, BuildEventKind::ResultOutputs { .. }))
            .count()
    };
    assert_eq!(result_outputs(&cold_events), 1, "{cold_events:?}");
    assert_eq!(result_outputs(&warm_events), 0, "{warm_events:?}");
    Ok(())
}

/// The names under `<home>/runs/`.
fn runs_entries(engine: &Engine) -> std::collections::BTreeSet<std::ffi::OsString> {
    std::fs::read_dir(engine.home.join("runs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name())
        .collect()
}

/// The `ResultEnd` of a failing captured run says how its process exited and
/// carries the last lines of its log. The line backend prints those as the
/// target fails. The run streams into the engine's live log, so the tail comes
/// from the failure slot's copy, not from anything the driver returned.
///
/// The tail is 1000 lines by default: of a 1500-line log, lines 501 to 1500,
/// numbered from 501. Nothing about the run went to a terminal, so it is not
/// marked streamed.
///
/// stdout and stderr are two pipes that are read independently, so the target
/// pauses before its stderr line. Without the pause, the stderr line can be
/// read before the last stdout lines and land anywhere in the tail.
#[tokio::test]
async fn tail_is_last_1000_of_1500_lines() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(
        ws.path().join("p").join("BUILD"),
        r#"target(name = "f", driver = "bash", out = "f.txt", run = "for i in $(seq 1 1499); do echo line $i; done; sleep 0.5; echo to-stderr >&2; exit 3")"#,
    )?;
    let engine = engine(ws.path())?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let res = Arc::clone(&engine)
        .result_addr(
            rs,
            &parse_addr("//p:f")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(res.is_err(), "the target fails");
    drop(res);
    let mut ends = Vec::new();
    let collect = async {
        while let Some(ev) = rx.recv().await {
            if let BuildEventKind::ResultEnd {
                addr,
                exit_status,
                log_tail,
                failure,
                ..
            } = ev.kind
                && addr == parse_addr("//p:f").expect("addr")
            {
                assert!(log_tail.is_none(), "the end names the log, never its text");
                ends.push((exit_status, failure.and_then(|f| f.log)));
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), collect)
        .await
        .map_err(|_elapsed| anyhow::anyhow!("the request's stream never ended"))?;
    let [(exit_status, log)] = ends.as_slice() else {
        panic!("one ResultEnd for //p:f, got {}", ends.len());
    };
    assert_eq!(exit_status.as_deref(), Some("exit status: 3"));
    let log = log.as_ref().expect("the record names the log");
    let tail = hcore::failure_log::read_tail(
        log,
        Engine::DEFAULT_LOG_TAIL_LINES,
        hcore::failure_log::TAIL_MAX_BYTES,
    )
    .expect("the log's tail, from the slot");
    let lines: Vec<&str> = tail.text.lines().collect();
    assert_eq!(
        lines.len(),
        Engine::DEFAULT_LOG_TAIL_LINES,
        "bounded to the request's tail size: {lines:?}"
    );
    assert_eq!(lines.len(), 1000);
    assert_eq!(lines.last(), Some(&"to-stderr"));
    assert_eq!(lines.first(), Some(&"line 501"));
    assert_eq!(tail.start_line, 501);
    Ok(())
}

/// A run that writes no byte creates no live file, and no `Log` reaches its
/// cache entry.
#[tokio::test]
async fn a_quiet_run_creates_no_live_file() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(
        ws.path().join("p").join("BUILD"),
        r#"target(name = "q", driver = "bash", out = "q.txt", run = "printf q > q.txt")"#,
    )?;
    let engine = engine(ws.path())?;
    result(&engine, "//p:q", &ResultOptions::default()).await?;
    assert!(
        !engine.home.join("runs").exists(),
        "a quiet run made no runs/ directory"
    );
    assert_eq!(cached_log(&engine, "//p:q").await?, None);
    Ok(())
}

/// Older than a sweep's ten-minute grace for `.new-` and tomb directories.
const STALE: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// Writes what a dead heph leaves in `runs/`. A sweep removes all of it: a
/// directory whose lock nobody holds, one with no lock file (an interrupted
/// removal), a stale `.new-` and a stale tomb. Also writes a fresh `.new-`,
/// which stands for an engine that is creating its directory. A sweep keeps it.
fn seed_dead(runs: &Path) -> anyhow::Result<()> {
    for (name, lock) in [("released", true), ("lockless", false)] {
        let d = runs.join(name);
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join("0.log"), "dead")?;
        if lock {
            std::fs::File::create(d.join("lock"))?;
        }
    }
    for name in [".new-stale-1", ".tomb-stale-1"] {
        let d = runs.join(name);
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join("0.log"), "dead")?;
        std::fs::File::open(&d)?.set_modified(std::time::SystemTime::now() - STALE)?;
    }
    std::fs::create_dir_all(runs.join(".new-fresh-2"))?;
    Ok(())
}

fn names<'a>(
    it: impl IntoIterator<Item = &'a str>,
) -> std::collections::BTreeSet<std::ffi::OsString> {
    it.into_iter().map(std::ffi::OsString::from).collect()
}

/// gc, clean and an engine's start sweep remove a `runs/<id>/` whose own lock
/// is free, as a killed heph leaves it, with the `cache = false` live files in
/// it. They keep it while the lock is held, and that includes a live engine's
/// own directory. An engine removes its own directory when it drops.
///
/// This also covers `HEPH_NO_SESSION=1`, without `set_var`. These engines
/// announce their live files to no session, and neither does a heph under
/// `HEPH_NO_SESSION` (its slot records nothing). The lock belongs to the
/// engine, not to the session: `RunLogs` makes it with `runs/<id>/` at the
/// first byte. So such a heph still holds the lock of its directory, and no
/// sweep removes its live files.
#[tokio::test]
async fn runs_dir_gc_respects_its_lock() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(
        ws.path().join("p").join("BUILD"),
        r#"target(name = "t", driver = "bash", cache = False, out = "t.txt",
       run = "echo live; printf t > t.txt")"#,
    )?;
    let first = engine(ws.path())?;
    assert_eq!(
        first.run_logs_start_sweep().await,
        0,
        "nothing to sweep yet"
    );
    let runs = first.home.join("runs");

    // Another heph, alive: its directory's lock is held.
    let held = runs.join("held");
    std::fs::create_dir_all(&held)?;
    std::fs::write(held.join("0.log"), "alive")?;
    let held_lock = std::fs::File::create(held.join("lock"))?;
    held_lock.try_lock()?;
    seed_dead(&runs)?;

    // A second engine's start sweep.
    let second = engine(ws.path())?;
    assert_eq!(second.run_logs_start_sweep().await, 4);
    assert_eq!(runs_entries(&second), names(["held", ".new-fresh-2"]));

    // A cache = false success keeps its live file in the engine's own
    // directory, held for the engine's life.
    drop(result(&second, "//p:t", &ResultOptions::default()).await?);
    let own: Vec<_> = runs_entries(&second)
        .into_iter()
        .filter(|n| n != "held" && n != ".new-fresh-2")
        .collect();
    let [own] = own.as_slice() else {
        panic!("one directory of the second engine's own: {own:?}");
    };
    let own_dir = runs.join(own);
    let retained: Vec<_> = live_files(&second)
        .into_iter()
        .filter(|f| f.starts_with(&own_dir))
        .collect();
    assert_eq!(retained.len(), 1, "the retained live file: {retained:?}");
    let alive = |at: &str| {
        let mut want = names(["held", ".new-fresh-2"]);
        want.insert(own.clone());
        assert_eq!(runs_entries(&second), want, "after {at}");
    };

    seed_dead(&runs)?;
    let gc = Arc::clone(&second).gc_all(second.new_state()).await?;
    assert_eq!(gc.run_log_dirs_removed, 4, "{gc:?}");
    alive("gc");

    seed_dead(&runs)?;
    let cleaned = Arc::clone(&second)
        .clean(
            second.new_state(),
            &heph::htmatcher::Matcher::Addr(parse_addr("//p:t")?),
            heph::engine::Discovery::Complete,
        )
        .await?;
    assert_eq!(cleaned.run_log_dirs_removed, 4, "{cleaned:?}");
    alive("clean");

    seed_dead(&runs)?;
    let third = engine(ws.path())?;
    assert_eq!(third.run_logs_start_sweep().await, 4);
    alive("a third engine's start sweep");

    // Once its lock is free, the next sweep removes the other heph's directory.
    drop(held_lock);
    let gc = Arc::clone(&third).gc_all(third.new_state()).await?;
    assert_eq!(gc.run_log_dirs_removed, 1, "{gc:?}");
    assert!(!held.exists());
    assert!(own_dir.exists(), "the second engine is alive");

    // The second engine's own drop removes its directory.
    let second = Arc::try_unwrap(second)
        .map_err(|_shared| anyhow::anyhow!("the second engine is still shared"))?;
    drop(second);
    assert!(!own_dir.exists(), "an engine removes its own directory");
    assert_eq!(runs_entries(&third), names([".new-fresh-2"]));
    Ok(())
}
