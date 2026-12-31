//! `heph log`: a target's log, by address.
//!
//! The log's bytes go to stdout as they are, and one status line for people
//! (when, from where) goes to stderr, so `| grep` sees only the log. The exit
//! code is 0 when a log was printed, whatever the target's outcome. It is 1
//! when there is none ([`NoLog`]) or the command failed.
//!
//! Without `--current` the command only reads: it opens what this
//! workspace's heph and its caches hold through [`Engine::open_log`] /
//! [`Engine::follow_log`], and never resolves the graph, hashes, locks a
//! target or starts a run. `--current` is [`Engine::meta`]: it may resolve,
//! hash and build the dependencies the input hash needs, and never runs or
//! locks the target itself.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, BufRead as _, BufReader, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap_complete::engine::ArgValueCompleter;
use hcore::hasync::StdCancellationToken;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::utils::parse_addr_arg;
use crate::engine::log_api::TAIL_MAX;
use crate::engine::request_state::RequestState;
use crate::engine::{
    Engine, FollowStep, LogFollower, LogInfo, LogNotStreamed, LogOptions, LogSource,
    LogUnavailable, NoOutputYet, OpenLog,
};
use crate::htaddr::{self, Addr};
use crate::tui::session::format::files;
use crate::tui::session::{SessionId, SessionMeta, SessionRoot, SessionRunLogLocator, SessionSlot};

#[derive(clap::Args, Clone, Debug)]
pub struct Args {
    /// Follow the run going on until it ends, or wait for one to start
    ///
    /// A run in a heph started with `HEPH_NO_SESSION=1` cannot be followed
    /// from another terminal.
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Print only the last N lines
    #[arg(short = 'n', long = "lines", value_name = "N")]
    pub lines: Option<usize>,
    /// The log of the run matching the target's current inputs
    ///
    /// Resolves the target and computes its input hash, building the
    /// dependencies that hash needs, but never runs the target itself.
    #[arg(long)]
    pub current: bool,
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    #[command(flatten)]
    pub build_flags: crate::commands::global::IgnoredBuildFlags,
}

/// What [`show`] is asked for: the flags, without the address.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub follow: bool,
    pub lines: Option<usize>,
    pub current: bool,
    /// Where the sessions are, to name a running log's command and pid on
    /// its status line. `None`: the line names the session only.
    pub sessions: Option<SessionRoot>,
}

/// What [`show`] did.
#[derive(Debug)]
pub enum Shown {
    /// A log was found and printed; what it was.
    Log(LogInfo),
    /// No log was found; the status line said why.
    Nothing,
}

/// No log was printed. The status line already said why: `main` exits 1
/// and prints nothing more.
#[derive(Debug, thiserror::Error)]
#[error("no log")]
pub struct NoLog;

/// How long a follow sleeps when nothing is new.
const IDLE: Duration = Duration::from_millis(50);

/// While `-n` catches up on a followed log, the bytes held before they are
/// trimmed to the last N lines.
const CATCH_UP_TRIM: usize = 1024 * 1024;

pub fn execute(
    args: &Args,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    let shown = bootstrap::block_on(execute_async(args.clone(), session, global.clone()))??;
    match shown {
        Shown::Log(_) => Ok(()),
        Shown::Nothing => Err(NoLog.into()),
    }
}

async fn execute_async(
    args: Args,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<Shown> {
    let addr = parse_addr_arg(&args.addr)?;
    // Lenient: a cache backend that is not available is no reason to fail,
    // because a local log can still be read.
    let (engine, _shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    // Runs going on in other hephs: found through the sessions under HOME.
    // `HEPH_NO_SESSION` turns recording off, not looking.
    let sessions = SessionRoot::for_reading(std::env::var_os("HOME").as_deref());
    let locator = sessions
        .clone()
        .map(|root| Arc::new(SessionRunLogLocator::new(root)) as _);
    let opts = LogOptions {
        locator,
        fetch_remote: true,
        ..LogOptions::default()
    };
    let req = Request {
        follow: args.follow,
        lines: args.lines,
        current: args.current,
        sessions,
    };
    // Cancelled by the first ctrl-c, as every request of the engine is.
    let rs = engine.new_state();
    // A target that does not exist gets the same error as in every `inspect`
    // command, not the message for a log that is not kept.
    crate::commands::utils::require_target(&engine, &rs, &addr).await?;
    show(&engine, &rs, &addr, req, opts, io::stdout(), io::stderr()).await
}

/// Print `addr`'s log to `out` and its status line to `err`. `rs` is the
/// request: `--current` hashes under it, and its cancellation (ctrl-c) stops
/// a follow.
pub async fn show<O, E>(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
    req: Request,
    mut opts: LogOptions,
    out: O,
    mut err: E,
) -> anyhow::Result<Shown>
where
    O: Write + Send + 'static,
    E: Write + Send + 'static,
{
    if req.current {
        let deps = Arc::clone(engine)
            .hash_dep_count(rs.clone(), addr)
            .await
            .with_context(|| format!("resolving the inputs of {addr}"))?;
        if deps > 0 {
            say(
                &mut err,
                &format!(
                    "building {deps} {} to hash {addr}",
                    plural(deps, "dependency", "dependencies")
                ),
            );
        }
        let meta = Arc::clone(engine)
            .meta(rs.clone(), addr)
            .await
            .with_context(|| format!("computing the input hash of {addr}"))?;
        opts.hashin = Some(meta.hashin);
    }
    let found = if req.follow {
        follow(engine, addr, &opts)
            .await
            .map(|f| f.map(Found::Follow))
    } else {
        engine
            .open_log(addr, &opts)
            .await
            .map(|l| l.map(Found::Open))
    };
    let found = match found {
        Ok(Some(found)) => found,
        Ok(None) => {
            let line =
                never_ran(engine, addr).unwrap_or_else(|| no_log(addr, opts.hashin.as_deref()));
            say(&mut err, &line);
            return Ok(Shown::Nothing);
        }
        Err(e) => {
            if let Some(e) = e.downcast_ref::<NoOutputYet>() {
                say(
                    &mut err,
                    &format!(
                        "error: no output yet for {addr}: running {} and nothing written; heph log -f {addr} follows it",
                        running_where(e.session.as_deref())
                    ),
                );
                return Ok(Shown::Nothing);
            }
            if let Some(e) = e.downcast_ref::<LogNotStreamed>() {
                say(&mut err, &not_streamed(addr, e.session.as_deref()));
                return Ok(Shown::Nothing);
            }
            if let Some(e) = e.downcast_ref::<LogUnavailable>() {
                if matches!(e.info.source, LogSource::FailureSlot)
                    && let Some(line) = never_ran(engine, addr)
                {
                    say(&mut err, &line);
                    return Ok(Shown::Nothing);
                }
                let status = Status::new(&e.info, req.sessions.as_ref());
                say(
                    &mut err,
                    &format!(
                        "error: log unavailable for {addr}: {} ({}); {}",
                        e.reason,
                        status.describe(hcore::events::now_unix_ms()),
                        unavailable_next_step(&e.info.source),
                    ),
                );
                return Ok(Shown::Nothing);
            }
            return Err(e.context(format!("reading the log of {addr}")));
        }
    };
    let (addr, ctoken) = (addr.clone(), rs.ctoken().clone());
    let sessions = req.sessions;
    // A follow lasts as long as the run, and stdout may block on a slow
    // reader. So it gets its own thread, not one of the engine's bounded
    // blocking jobs.
    tokio::task::spawn_blocking(move || match found {
        Found::Open(log) => {
            let info = log.info().clone();
            say(
                &mut err,
                &Status::new(&info, sessions.as_ref()).line(&addr, hcore::events::now_unix_ms()),
            );
            print_open(log, req.lines, out)
                .with_context(|| format!("printing the log of {addr}"))?;
            Ok(Shown::Log(info))
        }
        Found::Follow(f) => {
            print_followed(f, &addr, req.lines, sessions.as_ref(), &ctoken, out, err)
        }
    })
    .await
    .context("printing the log")?
}

enum Found {
    Open(OpenLog),
    Follow(LogFollower),
}

/// The follower `-f` reads: the run going on, else the newest finished log
/// read through once, else a wait for a run to start.
async fn follow(
    engine: &Arc<Engine>,
    addr: &Addr,
    opts: &LogOptions,
) -> anyhow::Result<Option<LogFollower>> {
    if let Some(f) = engine.follow_log(addr, opts, false).await? {
        return Ok(Some(f));
    }
    engine.follow_log(addr, opts, true).await
}

/// Print a whole log, or its last `lines` lines. A closed stdout ends it.
fn print_open(mut log: OpenLog, lines: Option<usize>, mut out: impl Write) -> io::Result<()> {
    let res = match lines {
        None => io::copy(&mut log.reader()?, &mut out).map(drop),
        Some(0) => Ok(()),
        Some(n) => {
            let len = log.len();
            let tail = log.tail(TAIL_MAX)?;
            match last_lines_start(&tail, n) {
                Some(start) => out.write_all(tail.get(start..).unwrap_or_default()),
                None if tail.len() as u64 >= len => out.write_all(&tail),
                // Fewer than N lines in the tail of a longer log: read it
                // through, holding only the last N lines.
                None => write_lines(&last_lines(log.reader()?, n)?, &mut out),
            }
        }
    };
    ignore_closed(res.and_then(|()| out.flush()))
}

/// Follow `f` to its end, or until `ctoken` is cancelled or stdout closes.
fn print_followed(
    mut f: LogFollower,
    addr: &Addr,
    lines: Option<usize>,
    sessions: Option<&SessionRoot>,
    ctoken: &StdCancellationToken,
    mut out: impl Write,
    mut err: impl Write,
) -> anyhow::Result<Shown> {
    let mut found = f.info();
    // Following a run that has written nothing yet.
    let started = f.started().is_some();
    match (&found, f.not_streamed(), f.started()) {
        (Some(info), _, _) => say(&mut err, &following(addr, info, sessions)),
        // A run on a driver that does not stream its log: its log comes
        // when it ends. Outranks "no output yet".
        (None, Some(not_streamed), _) => say(
            &mut err,
            &format!(
                "{addr} · running {} on a driver that does not stream its log; waiting for the run to end",
                running_where(not_streamed.session.as_deref())
            ),
        ),
        (None, None, Some(started)) => say(
            &mut err,
            &format!(
                "{addr} · running {} · no output yet · following",
                running_where(started.session.as_deref())
            ),
        ),
        (None, None, None) => say(&mut err, &format!("{addr} · waiting for a run to start")),
    }
    // With `-n`, the bytes already there are held until the follow catches up.
    // Then only their last N lines are printed.
    let mut held = lines.map(|_| Vec::new());
    // The start of the run being followed, while one is.
    let mut live = found.as_ref().and_then(run_start);
    loop {
        if ctoken.is_cancelled() {
            return Ok(match found {
                Some(info) => {
                    say(&mut err, &format!("{addr} · stopped following"));
                    Shown::Log(info)
                }
                None => {
                    say(&mut err, &format!("{addr} · stopped before a run started"));
                    Shown::Nothing
                }
            });
        }
        let step = f
            .poll()
            .with_context(|| format!("following the log of {addr}"))?;
        if found.is_none()
            && let Some(info) = f.info()
        {
            say(&mut err, &following(addr, &info, sessions));
            live = run_start(&info);
            found = Some(info);
        }
        let caught_up = !matches!(step, FollowStep::Bytes(_));
        if let (Some(n), true) = (lines, caught_up)
            && let Some(bytes) = held.take()
        {
            let start = last_lines_start(&bytes, n).unwrap_or(0);
            let tail = bytes.get(start..).unwrap_or_default();
            if closed(out.write_all(tail).and_then(|()| out.flush()))? {
                break;
            }
        }
        match step {
            FollowStep::Bytes(bytes) => match (&mut held, lines) {
                (Some(buf), Some(n)) => {
                    buf.extend_from_slice(&bytes);
                    if buf.len() > CATCH_UP_TRIM
                        && let Some(start) = last_lines_start(buf, n)
                    {
                        buf.drain(..start);
                    }
                }
                _ => {
                    if closed(out.write_all(&bytes).and_then(|()| out.flush()))? {
                        break;
                    }
                }
            },
            FollowStep::Idle => std::thread::sleep(IDLE),
            FollowStep::End => {
                if let Some(start) = live {
                    let took = since(start, hcore::events::now_unix_ms());
                    say(&mut err, &ended(addr, f.replaced_by(), &took));
                } else if found.is_none() && started {
                    say(&mut err, &format!("{addr} · the run ended with no output"));
                }
                break;
            }
        }
    }
    Ok(found.map_or(Shown::Nothing, Shown::Log))
}

/// The start time of the run whose live file `info` describes. `None` when that
/// run is over.
fn run_start(info: &LogInfo) -> Option<u64> {
    matches!(info.source, LogSource::Live { running: true, .. }).then_some(info.at_unix_ms)
}

/// The line `-f` ends a followed run with: how it ended, read from what
/// replaced its live file, and after how long.
fn ended(addr: &Addr, replaced_by: Option<&LogSource>, took: &str) -> String {
    match replaced_by {
        Some(LogSource::FailureSlot) => format!("{addr} · ✗ failed after {took}"),
        Some(LogSource::Cache { .. }) => format!("{addr} · ✓ done after {took}"),
        Some(LogSource::Live { .. }) | None => format!("{addr} · the run ended after {took}"),
    }
}

/// Where a run that has written nothing yet is going on: in `session`, or
/// in this heph (`None`).
fn running_where(session: Option<&str>) -> String {
    match session {
        Some(session) => format!("in session {session}"),
        None => "in this heph".to_owned(),
    }
}

fn following(addr: &Addr, info: &LogInfo, sessions: Option<&SessionRoot>) -> String {
    let line = Status::new(info, sessions).line(addr, hcore::events::now_unix_ms());
    if run_start(info).is_some() {
        format!("{line} · following")
    } else {
        format!("{line} · not running; showing the latest log")
    }
}

/// `start` to `now`, both in unix milliseconds, for people.
fn since(start: u64, now_ms: u64) -> String {
    hcore::units::human_duration(Duration::from_millis(now_ms.saturating_sub(start)))
}

/// A unix-millisecond time as the local date and time of day.
fn local_time(ms: u64) -> Option<String> {
    let at = chrono::DateTime::from_timestamp_millis(i64::try_from(ms).ok()?)?;
    Some(
        at.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

/// What the status line says about a log. For people; not a stable format.
struct Status<'a> {
    info: &'a LogInfo,
    /// A running log's session's command and pid, when its `meta.json` says.
    owner: Option<String>,
}

impl<'a> Status<'a> {
    fn new(info: &'a LogInfo, sessions: Option<&SessionRoot>) -> Self {
        let owner = match (&info.source, sessions) {
            (
                LogSource::Live {
                    running: true,
                    session: Some(session),
                },
                Some(root),
            ) => session_owner(root, session),
            _ => None,
        };
        Self { info, owner }
    }

    /// `{addr} · {describe}`.
    fn line(&self, addr: &Addr, now_ms: u64) -> String {
        format!("{addr} · {}", self.describe(now_ms))
    }

    /// Where the log is from, and when: how long ago, and the local time.
    fn describe(&self, now_ms: u64) -> String {
        let info = self.info;
        let age = since(info.at_unix_ms, now_ms);
        let local = local_time(info.at_unix_ms);
        let at = local
            .as_ref()
            .map_or_else(String::new, |t| format!(" ({t})"));
        match &info.source {
            LogSource::Live {
                running: true,
                session,
            } => {
                let mut s = match &local {
                    Some(t) => format!("running {age}, since {t}"),
                    None => format!("running {age}"),
                };
                if let Some(session) = session {
                    s.push_str(&format!(" in session {session}"));
                    if let Some(owner) = &self.owner {
                        s.push_str(&format!(" ({owner})"));
                    }
                }
                s
            }
            LogSource::Live { running: false, .. } => format!("ran {age} ago{at}, not cached"),
            LogSource::FailureSlot => format!("failed {age} ago{at}"),
            LogSource::Cache { remote } => format!(
                "cached · from the run that filled the {}entry, {age} ago{at}",
                if *remote { "remote " } else { "" }
            ),
        }
    }
}

/// The longest command the status line repeats, in characters.
const OWNER_COMMAND_MAX: usize = 80;

/// `heph run //p:t, pid 4242`: the command and pid `session`'s `meta.json`
/// records, `None` when it cannot be read.
fn session_owner(root: &SessionRoot, session: &str) -> Option<String> {
    let id = SessionId::parse(session).ok()?;
    let meta = std::fs::read(root.path().join(id.encode()).join(files::META)).ok()?;
    let meta = SessionMeta::decode(&meta).ok()?;
    let mut argv = meta.argv.iter();
    // The program as its name, not the path it was started by.
    let program = argv.next().map(|p| {
        std::path::Path::new(p)
            .file_name()
            .map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned())
    });
    let command = program.into_iter().chain(argv.cloned()).collect::<Vec<_>>();
    let mut command = command.join(" ");
    if command.chars().count() > OWNER_COMMAND_MAX {
        command = command.chars().take(OWNER_COMMAND_MAX - 1).collect();
        command.push('…');
    }
    Some(if command.is_empty() {
        format!("pid {}", meta.owner_pid)
    } else {
        format!("{command}, pid {}", meta.owner_pid)
    })
}

/// What to do about a log that exists but cannot be read.
fn unavailable_next_step(source: &LogSource) -> &'static str {
    match source {
        LogSource::FailureSlot => "run the target again to see its output",
        LogSource::Cache { remote: true } => {
            "check that the remote cache is reachable, then try again"
        }
        LogSource::Cache { remote: false } | LogSource::Live { .. } => {
            "a run that misses the cache records a new one"
        }
    }
}

/// What `heph log` says for a culprit that failed before its process ran. Such
/// a target never ran, and running it again produces no log either. The text
/// comes from its failure slot, or from the slot of the source file its
/// provider reported. `None` for any other target. A skipped target is one of
/// those, because it has no slot.
fn never_ran(engine: &Engine, addr: &Addr) -> Option<String> {
    let view = match crate::commands::inspect::failure::inspect_view(engine, addr) {
        Ok(view) => view?,
        Err(e) => {
            tracing::debug!(addr = %addr, error = %format!("{e:#}"), "reading the failure slot for heph log");
            return None;
        }
    };
    view.before_run().then(|| {
        format!(
            "error: {addr} failed {}; it never ran. See `heph inspect failure {addr}`",
            failed_while(view.stage, view.file.as_deref())
        )
    })
}

/// When in the build a failure of `stage` before the run happened. An
/// evaluation names the file that did not evaluate, as its provider reported
/// it, when the slot holds one.
fn failed_while(stage: hcore::diagnostic::Stage, file: Option<&str>) -> Cow<'static, str> {
    use hcore::diagnostic::Stage;
    let fixed = match (stage, file) {
        (Stage::Eval, Some(file)) => return Cow::Owned(format!("while {file} was evaluated")),
        (Stage::Eval, None) => "while its source file was evaluated",
        (Stage::Spec, _) => "while its spec was resolved",
        (Stage::Parse, _) => "while its driver parsed its definition",
        (Stage::Link, _) => "while its inputs were linked",
        (Stage::Cache, _) => "while its cache was read",
        (Stage::Config, _) => "while .hephconfig was read",
        (Stage::Cli, _) => "on the command line",
        (Stage::Run, _) => "before its process started",
    };
    Cow::Borrowed(fixed)
}

fn no_log(addr: &Addr, hashin: Option<&str>) -> String {
    let what = match hashin {
        None => format!("error: no log for {addr}: none is kept here, nor in a cache entry"),
        Some(h) => format!(
            "error: no log for {addr} at its current inputs ({h}): none is kept here, nor in their cache entry"
        ),
    };
    format!(
        "{what}\n  A run that was not cached keeps its log only until its heph exits, a run \
         under HEPH_NO_SESSION=1 cannot be read from another terminal, and a credential's \
         run keeps none.\n  To produce one: heph run {addr}"
    )
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

/// One status line to stderr. Best-effort: a closed stderr must not fail
/// the command, whose output is the log.
fn say(err: &mut impl Write, line: &str) {
    drop(writeln!(err, "{line}").and_then(|()| err.flush()));
}

/// Where the last `n` lines of `buf` start, `None` when it holds fewer
/// line breaks than that (all of `buf` is then at most `n` lines). A final
/// newline ends the last line rather than starting another.
fn last_lines_start(buf: &[u8], n: usize) -> Option<usize> {
    if n == 0 {
        return Some(buf.len());
    }
    let body = buf.strip_suffix(b"\n").unwrap_or(buf);
    body.iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'\n')
        .nth(n - 1)
        .map(|(i, _)| i + 1)
}

/// The last `n` lines of `r`, read through.
fn last_lines(r: impl io::Read, n: usize) -> io::Result<VecDeque<Vec<u8>>> {
    let mut r = BufReader::new(r);
    let mut lines = VecDeque::with_capacity(n.min(1024));
    if n == 0 {
        return Ok(lines);
    }
    loop {
        let mut line = Vec::new();
        if r.read_until(b'\n', &mut line)? == 0 {
            return Ok(lines);
        }
        if lines.len() == n {
            lines.pop_front();
        }
        lines.push_back(line);
    }
}

fn write_lines(lines: &VecDeque<Vec<u8>>, out: &mut impl Write) -> io::Result<()> {
    lines.iter().try_for_each(|l| out.write_all(l))
}

/// Whether a write failed because stdout was closed (`| head`): the reader
/// has what it wanted, which ends the command without an error.
fn closed(res: io::Result<()>) -> io::Result<bool> {
    match res {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(true),
        Err(e) => Err(e),
    }
}

fn ignore_closed(res: io::Result<()>) -> io::Result<()> {
    closed(res).map(drop)
}

/// Reads this engine's logs for the dashboard's LAST LINE column. It reads
/// local sources only (no locator by default, never a remote fetch), because
/// drawing the list must not cost a download per row. The view's own reader
/// thread calls it, never a runtime worker, so it can block on `open_log`
/// through the runtime's handle.
pub struct EngineTails {
    engine: Arc<Engine>,
    rt: tokio::runtime::Handle,
    /// The log `size` opened, kept for the `tail` that follows it.
    opened: std::sync::Mutex<Option<(String, crate::engine::log_api::OpenLog)>>,
    /// Never a remote fetch; a locator only when one is cheap per row.
    opts: LogOptions,
}

impl EngineTails {
    pub fn new(engine: Arc<Engine>, rt: tokio::runtime::Handle) -> Self {
        Self {
            engine,
            rt,
            opened: std::sync::Mutex::new(None),
            opts: LogOptions::default(),
        }
    }

    /// Also find runs going on in another heph through `locator`, which is
    /// asked once per visible row each batch: `heph session attach` hands
    /// its session's own index (`FeedRunLogLocator`), never a scan of every
    /// session.
    pub fn with_locator(
        mut self,
        locator: Arc<dyn hcore::session_record::LiveRunLogLocator>,
    ) -> Self {
        self.opts.locator = Some(locator);
        self
    }

    fn open(&self, addr: &str) -> Option<crate::engine::log_api::OpenLog> {
        let addr = htaddr::parse_addr(addr).ok()?;
        self.rt
            .block_on(self.engine.open_log(&addr, &self.opts))
            .ok()
            .flatten()
    }
}

impl crate::tui::dashboard::LogReader for EngineTails {
    fn size(&self, addr: &str) -> Option<u64> {
        let log = self.open(addr)?;
        let len = log.len();
        *self.opened.lock().unwrap_or_else(|e| e.into_inner()) = Some((addr.to_owned(), log));
        Some(len)
    }

    fn tail(&self, addr: &str, max: usize) -> Option<Vec<u8>> {
        let kept = self.opened.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut log = match kept {
            Some((a, log)) if a == addr => log,
            _ => self.open(addr)?,
        };
        log.tail(max).ok()
    }
}

/// Reads a target's log and what it produced, for the target screen of the
/// dashboard in `heph run`. The log comes through the engine's log API. The
/// log of a remote hit is fetched when the Log tab first shows it. It runs on
/// the screen's own thread ([`crate::tui::dashboard::feed`]), so it can block
/// on the runtime there.
#[derive(Clone)]
pub struct EngineTargetReader {
    engine: Arc<Engine>,
    rt: tokio::runtime::Handle,
    /// Runs going on in other hephs, found through the sessions under HOME.
    locator: Option<Arc<dyn hcore::session_record::LiveRunLogLocator>>,
}

impl EngineTargetReader {
    pub fn new(engine: Arc<Engine>, rt: tokio::runtime::Handle) -> Self {
        let locator = SessionRoot::for_reading(std::env::var_os("HOME").as_deref())
            .map(|root| Arc::new(SessionRunLogLocator::new(root)) as _);
        Self::with_locator(engine, rt, locator)
    }

    /// A reader that finds other hephs' runs through `locator` rather than
    /// the sessions under HOME.
    pub fn with_locator(
        engine: Arc<Engine>,
        rt: tokio::runtime::Handle,
        locator: Option<Arc<dyn hcore::session_record::LiveRunLogLocator>>,
    ) -> Self {
        Self {
            engine,
            rt,
            locator,
        }
    }

    fn opts(&self) -> LogOptions {
        LogOptions {
            locator: self.locator.clone(),
            fetch_remote: true,
            ..LogOptions::default()
        }
    }

    /// The Log tab following `addr`'s run; `otherwise` says what it shows
    /// when there is nothing to follow (`None`) or following failed.
    fn follow(
        &self,
        addr: &Addr,
        opts: &LogOptions,
        otherwise: impl FnOnce(Option<anyhow::Error>) -> crate::tui::dashboard::LogOpened,
    ) -> crate::tui::dashboard::LogOpened {
        match self.rt.block_on(self.engine.follow_log(addr, opts, false)) {
            Ok(Some(f)) => crate::tui::dashboard::LogOpened::Follow {
                feed: Box::new(EngineFeed(f)),
                about: "live".into(),
            },
            Ok(None) => otherwise(None),
            Err(e) => otherwise(Some(e)),
        }
    }
}

/// An error from the log API, as the Log tab says it.
fn log_error(e: &anyhow::Error) -> crate::tui::dashboard::LogOpened {
    use crate::tui::dashboard::LogOpened;
    if let Some(e) = e.downcast_ref::<LogUnavailable>() {
        LogOpened::Unavailable(e.to_string())
    } else if e.downcast_ref::<LogNotStreamed>().is_some() {
        LogOpened::Nothing(NOT_STREAMED.to_owned())
    } else {
        LogOpened::Unavailable(format!("log unavailable: {e:#}"))
    }
}

/// What the Log tab says of a run on a driver that returns its log when the
/// run ends instead of streaming it, and the next step. The tab asks again
/// when the row's state changes, so the log shows there once the run ends.
const NOT_STREAMED: &str = "this target's driver does not stream its log; it shows here once the run ends, or `heph log -f` waits for it";

/// What `heph log` says of the same, with the next step: `-f` waits for the
/// run and prints its log, where a plain `heph log` exits 1 at once.
fn not_streamed(addr: &Addr, session: Option<&str>) -> String {
    format!(
        "error: no live log for {addr}: it is running {} on a driver that does not stream its log; run `heph log {addr}` again once the run ends, or `heph log -f {addr}` to wait for it",
        running_where(session)
    )
}

/// Where a finished log was read from, in the Log tab's words.
fn about(source: &LogSource) -> &'static str {
    match source {
        LogSource::Live { running: true, .. } => "live",
        LogSource::Live { running: false, .. } => "kept from the run",
        LogSource::FailureSlot => "from the failure slot",
        LogSource::Cache { remote: false } => "from the cache",
        LogSource::Cache { remote: true } => "from the remote cache",
    }
}

/// A run's log followed for the Log tab.
struct EngineFeed(LogFollower);

impl crate::tui::dashboard::LogFeed for EngineFeed {
    fn poll(&mut self) -> crate::tui::dashboard::FeedStep {
        use crate::tui::dashboard::FeedStep;
        match self.0.poll() {
            Ok(FollowStep::Bytes(b)) => FeedStep::Bytes(b),
            Ok(FollowStep::Idle) => FeedStep::Idle,
            Ok(FollowStep::End) => FeedStep::End,
            Err(e) => FeedStep::Failed(format!("following the log failed: {e:#}")),
        }
    }
}

fn listed_file(f: crate::engine::ListedFile) -> crate::tui::dashboard::OutputFile {
    use crate::engine::ListedKind;
    use crate::tui::dashboard::FileKind;
    crate::tui::dashboard::OutputFile {
        path: f.path.to_string_lossy().into_owned(),
        kind: match f.kind {
            ListedKind::File => FileKind::File,
            ListedKind::Symlink(to) => FileKind::Symlink(to.to_string_lossy().into_owned()),
            ListedKind::Dir => FileKind::Dir,
        },
        size: f.size,
    }
}

impl crate::tui::dashboard::TargetReader for EngineTargetReader {
    fn open_log(&self, addr: &str) -> crate::tui::dashboard::LogOpened {
        use crate::tui::dashboard::LogOpened;
        let addr = match htaddr::parse_addr(addr) {
            Ok(a) => a,
            Err(e) => return LogOpened::Unavailable(format!("log unavailable: {e:#}")),
        };
        let opts = self.opts();
        let mut log = match self.rt.block_on(self.engine.open_log(&addr, &opts)) {
            Ok(Some(log)) => log,
            Ok(None) => return LogOpened::Nothing("no log yet: the target has not run".into()),
            // The target is running and has written nothing. The follow waits
            // for the first byte, and until then the pane says "no output yet".
            Err(e) if e.is::<NoOutputYet>() => {
                return self.follow(&addr, &opts, |_| {
                    LogOpened::Nothing("running · no output yet".into())
                });
            }
            Err(e) => return log_error(&e),
        };
        if matches!(log.info().source, LogSource::Live { running: true, .. }) {
            // The run is going on. Follow it from its first byte, and then
            // into what replaces its live file when it ends.
            drop(log);
            return self.follow(&addr, &opts, |e| match e {
                Some(e) => log_error(&e),
                None => LogOpened::Nothing("no log yet: the target has not run".into()),
            });
        }
        let about = about(&log.info().source).to_owned();
        let len = log.len();
        match log.tail(TAIL_MAX) {
            Ok(bytes) => LogOpened::Tail { bytes, len, about },
            Err(e) => LogOpened::Unavailable(format!("log unavailable: reading it failed: {e}")),
        }
    }

    fn outputs(&self, addr: &str, failed: bool) -> crate::tui::dashboard::OutputsFound {
        use crate::tui::dashboard::{OutputGroup, OutputsFound};
        let addr = match htaddr::parse_addr(addr) {
            Ok(a) => a,
            Err(e) => return OutputsFound::Unavailable(format!("{e:#}")),
        };
        if failed {
            return match self.engine.failure_outputs(&addr) {
                Ok(Some(f)) => OutputsFound::Failure {
                    kept: f.kept.into_iter().map(listed_file).collect(),
                    fixes: f.fixes,
                },
                Ok(None) => OutputsFound::Nothing,
                Err(e) => OutputsFound::Unavailable(format!("outputs unavailable: {e:#}")),
            };
        }
        match self.engine.output_listing(&addr, None) {
            Ok(Some(l)) => OutputsFound::Listing(
                l.groups
                    .into_iter()
                    .map(|g| OutputGroup {
                        name: g.group,
                        size: g.size,
                        hash: g.hash,
                        files: g.files.into_iter().map(listed_file).collect(),
                        unavailable: g.unavailable,
                    })
                    .collect(),
            ),
            Ok(None) => OutputsFound::Nothing,
            Err(e) => OutputsFound::Unavailable(format!("outputs unavailable: {e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LogSource, ended, last_lines, last_lines_start};
    use crate::htaddr::parse_addr;

    /// The Log tab says a run on a driver that does not stream its log is
    /// "this target's driver does not stream its log", not "log
    /// unavailable".
    #[test]
    fn the_log_tab_says_a_driver_does_not_stream_its_log() {
        use crate::tui::dashboard::LogOpened;
        let nothing = |e: anyhow::Error| match super::log_error(&e) {
            LogOpened::Nothing(why) => why,
            _ => panic!("not Nothing for {e:#}"),
        };
        let why = nothing(
            super::LogNotStreamed {
                session: Some("s".into()),
            }
            .into(),
        );
        assert!(
            why.starts_with("this target's driver does not stream its log"),
            "{why}"
        );
        assert!(why.contains("`heph log -f`"), "names the next step: {why}");
    }

    /// A plain `heph log` of a run on a driver that does not stream its log
    /// keeps its stable prefix and names both next steps, with the addr.
    #[test]
    fn not_streamed_names_the_next_step() {
        let addr = parse_addr("//app:img").expect("addr");
        let msg = super::not_streamed(&addr, Some("s1"));
        assert!(
            msg.starts_with("error: no live log for //app:img: "),
            "{msg}"
        );
        assert!(msg.contains("session s1"), "{msg}");
        assert!(
            msg.contains("`heph log //app:img` again once the run ends"),
            "{msg}"
        );
        assert!(msg.contains("`heph log -f //app:img` to wait"), "{msg}");
    }

    /// How `-f` says a run ended, from what replaced its live file.
    #[test]
    fn ended_reads_the_outcome_from_the_replacement() {
        let addr = parse_addr("//p:t").expect("addr");
        let cases = [
            (Some(LogSource::FailureSlot), "//p:t · ✗ failed after 3s"),
            (
                Some(LogSource::Cache { remote: false }),
                "//p:t · ✓ done after 3s",
            ),
            (None, "//p:t · the run ended after 3s"),
        ];
        for (source, want) in cases {
            assert_eq!(ended(&addr, source.as_ref(), "3s"), want);
        }
    }

    fn tail(buf: &[u8], n: usize) -> &[u8] {
        buf.get(last_lines_start(buf, n).unwrap_or(0)..)
            .unwrap_or_default()
    }

    #[test]
    fn last_lines_counts_a_final_newline_as_an_end() {
        assert_eq!(tail(b"a\nb\nc\nd\n", 3), b"b\nc\nd\n");
        assert_eq!(tail(b"a\nb\nc\nd", 3), b"b\nc\nd", "no trailing newline");
        assert_eq!(tail(b"a\nb\n", 3), b"a\nb\n", "N over the log");
        assert_eq!(last_lines_start(b"a\nb\n", 3), None);
        assert_eq!(tail(b"a\nb\n", 0), b"");
        assert_eq!(tail(b"", 2), b"");
        assert_eq!(tail(b"\n\n\n", 2), b"\n\n", "blank lines are lines");
    }

    #[test]
    fn last_lines_reads_through_keeping_n() {
        let got = last_lines(&b"1\n2\n3\n4"[..], 2).expect("read");
        assert_eq!(got, [b"3\n".to_vec(), b"4".to_vec()]);
    }
}
