//! Runs in the caller's terminal, and runs on a terminal that heph made: what
//! passes between heph and the program during the run, and what is closed after it.
//!
//! The test plays heph and the person at the terminal. The fixture plays the
//! program. Each waits for the other, so the recording always has the same
//! order. The way a terminal reports that its other end is gone differs per
//! system. The recording has only that it reports it, not how.

use crate::driver::{def, of};
use crate::harness::{PATIENCE, Scenario};
use crate::link::Link;
use crate::run::request;
use anyhow::Context as _;
use hcore::hasync::StdCancellationToken;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{
    ContinueSender, Disposition, Foreground, Handover, PtyStdio, RunOptions, RunStdio, Signal,
    SignalSender, StopReceiver, ToolExited, continue_channel, signal_channel, stop_channel,
};
use hproc::pty::{AsyncPty, open_pty, set_winsize};
use plugin_test_fixture::exec::run_response_to_plain;
use plugin_test_fixture::plain::Plain;
use rustix::termios::{
    LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcsetattr,
};
use serde_json::{Value as Json, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Signals that have the same number on every system that heph runs on.
const INT: Signal = Signal::from_raw(2);
const TERM: Signal = Signal::from_raw(15);
const WINCH: Signal = Signal::from_raw(28);

/// Ctrl-D.
const END: u8 = 4;

/// heph's side of one run in a terminal.
pub struct Caller {
    /// Cancels the run.
    pub token: StdCancellationToken,
    signals: Option<SignalSender>,
    exited: Arc<AtomicBool>,
    tty: Option<Tty>,
}

/// heph's side of a terminal that heph made.
struct Tty {
    master: AsyncPty,
    stops: StopReceiver,
    continues: Option<ContinueSender>,
}

impl Caller {
    fn foreground(s: &mut Scenario) -> (Self, Foreground) {
        let (signals, relayed) = signal_channel();
        let exited = Arc::new(AtomicBool::new(false));
        s.lend("a run's exit hook", &exited);
        let hook = ToolExited::new({
            let exited = Arc::clone(&exited);
            move || exited.store(true, Ordering::SeqCst)
        });
        let caller = Self {
            token: StdCancellationToken::new(),
            signals: Some(signals),
            exited,
            tty: None,
        };
        (
            caller,
            Foreground::new(relayed, Vec::new()).with_on_exit(hook),
        )
    }

    /// For a run in the caller's own terminal.
    pub fn inherit(s: &mut Scenario) -> (Self, Foreground) {
        Self::foreground(s)
    }

    /// For a run on a terminal that heph made. `set` changes the terminal's settings.
    pub fn pty(
        s: &mut Scenario,
        set: impl FnOnce(&mut Termios),
    ) -> anyhow::Result<(Self, PtyStdio)> {
        let (mut caller, foreground) = Self::foreground(s);
        let (master, slave) = open_pty().context("a terminal")?;
        let mut termios = tcgetattr(&slave).context("the terminal's settings")?;
        set(&mut termios);
        tcsetattr(&slave, OptionalActions::Now, &termios).context("setting the terminal")?;
        let (stopped, stops) = stop_channel();
        let (continues, resumed) = continue_channel();
        caller.tty = Some(Tty {
            master: AsyncPty::new(master).context("heph's side of the terminal")?,
            stops,
            continues: Some(continues),
        });
        Ok((caller, PtyStdio::new(foreground, slave, stopped, resumed)))
    }

    fn tty(&mut self) -> anyhow::Result<&mut Tty> {
        self.tty.as_mut().context("this run has no terminal")
    }

    pub fn signal(&self, signal: Signal) -> anyhow::Result<()> {
        let signals = self.signals.as_ref().context("the signals are closed")?;
        signals.send(signal).context("the run takes no signals")
    }

    /// Reads `n` bytes of what the program wrote.
    async fn read(&mut self, n: usize) -> anyhow::Result<Json> {
        let mut got = vec![0; n];
        let master = &mut self.tty()?.master;
        master.read_exact(&mut got).await.context("reading")?;
        Ok(got.to_plain())
    }

    async fn types(&mut self, text: &[u8]) -> anyhow::Result<()> {
        let master = &mut self.tty()?.master;
        master.write_all(text).await.context("typing")
    }

    /// Waits until the program stops itself, then lets it continue.
    async fn stop_and_go(&mut self) -> anyhow::Result<()> {
        let tty = self.tty()?;
        tty.stops.recv().await.context("no stop will come")?;
        let continues = tty.continues.as_ref().context("already closed")?;
        continues.send(()).context("the run takes no continue")
    }

    /// Reads until the terminal ends. That happens when nothing holds the
    /// program's side of it open.
    async fn ends(&mut self) -> anyhow::Result<()> {
        let mut rest = Vec::new();
        let master = &mut self.tty()?.master;
        master.read_to_end(&mut rest).await.context("reading")?;
        Ok(())
    }

    /// Waits until everything on the run's side is closed.
    pub async fn closed(mut self) -> anyhow::Result<()> {
        if self.tty.is_some() {
            self.ends().await?;
            let stops = &mut self.tty()?.stops;
            while stops.recv().await.is_some() {}
        }
        if let Some(signals) = &self.signals {
            signals.closed().await;
        }
        Ok(())
    }
}

pub fn raw(termios: &mut Termios) {
    termios.make_raw();
}

/// Removes the run's options from the error of a run whose def has no
/// entrypoint. The error prints them in Rust's `Debug` format, with memory
/// addresses and descriptor numbers that change with each run.
fn without_options(e: anyhow::Error) -> anyhow::Error {
    let text = e.to_string();
    match (text.split_once("(RunOptions {"), text.rsplit_once("}); ")) {
        (Some((before, _)), Some((_, after))) => anyhow::anyhow!("{before}(<options>); {after}"),
        _ => e,
    }
}

/// Runs the target of `def` in a terminal while heph does `meanwhile`. Records
/// the result, and whether heph knew at that moment that the program had exited.
/// Fails if part of the run's side is still open afterwards.
///
/// The run also gets streams and is told to log to them, although a run in a
/// terminal never uses them. Returns what was written to them.
pub async fn run_in(
    s: &Scenario,
    d: &dyn ManagedDriver,
    def: &Json,
    (mut caller, stdio): (Caller, RunStdio),
    more: impl FnOnce(&mut ManagedRunRequest<'_, '_>),
    meanwhile: impl AsyncFnOnce(&mut Caller) -> anyhow::Result<()>,
) -> anyhow::Result<[Vec<u8>; 2]> {
    let (id, target) = ("r".to_owned(), TargetDef::from_plain(def)?);
    let what = target.addr.format();
    let (mut out, mut err, mut typed) = (Vec::new(), Vec::new(), &b"typed"[..]);
    let mut req = request(s, &id, &target)?;
    req.request.stdin = Some(&mut typed);
    req.request.stdout = Some(&mut out);
    req.request.stderr = Some(&mut err);
    req.request.log_capture = true;
    req.request.options = RunOptions::default().with_stdio(stdio);
    more(&mut req);
    let exited = Arc::clone(&caller.exited);
    let token = caller.token.clone();
    let run = async {
        let r = d.run(req, &token).await;
        (r, exited.load(Ordering::SeqCst))
    };
    let both = futures::future::join(run, meanwhile(&mut caller));
    let ((r, exited), done) = tokio::time::timeout(PATIENCE, both)
        .await
        .with_context(|| format!("{what} and heph wait for each other"))?;
    done.with_context(|| format!("what heph does during {what}"))?;
    let r = r.map(|r| run_response_to_plain(&r));
    s.got(&what, r.map_err(without_options));
    s.got(&format!("{what} exited"), Ok(json!(exited)));
    tokio::time::timeout(PATIENCE, caller.closed())
        .await
        .with_context(|| format!("{what} is over, and part of its terminal is open"))??;
    Ok([out, err])
}

pub fn in_terminal() -> Json {
    json!({"entrypoint": {"workdir": "Caller", "offers_pty": true}})
}

/// A run on a terminal that heph made: everything the run is given, what each
/// side reads from the other, signals, stop and continue, and the end of the
/// input.
pub async fn run_terminal(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("run_terminal")?;
    let raw_file = json!({"name": "o", "type": "Output",
                          "content": {"Raw": {"data": "o", "path": "o"}}});
    let limit = json!({"within_ms": 300});
    let long = json!({"repeat": "0123456789abcdef", "times": 20_000});
    let script = json!({"drivers": {"d": {"run": {
        "//p:all": [
            {"tty_size": null}, {"tty_write": "hello\n"}, {"tty_read": 5},
            {"signal": null}, {"tty_size": null}, {"signal": null},
            {"stop": null}, {"continue": null}, {"stop": null}, {"continue": null},
            {"stdout": "lost"}, {"stderr": "lost"}, {"stdin": null},
            {"exited": null}, {"exited": null}, {"reply": {"artifacts": [raw_file]}},
        ],
        "//p:long": [{"tty_write": long}, {"signal": null}, {"reply": {}}],
        "//p:closes": [{"tty_close": null}, {"signal": null}, {"reply": {}}],
        "//p:end_of_input": [{"tty_read": null}, {"exited": null}, {"reply": {}}],
        "//p:heph_is_silent": [{"signal": limit}, {"continue": limit}, {"reply": {}}],
        "//p:fails": [{"exited": null}, {"error": {"frames": ["x"], "typed": {"exit": 3}}}],
        "//p:keeps_all": [{"reply": {}}],
    }}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    let def = |addr| def(addr, &in_terminal());
    let nothing = |_: &mut ManagedRunRequest<'_, '_>| {};

    let (caller, mut stdio) = Caller::pty(&mut s, raw)?;
    set_winsize(&caller.tty.as_ref().context("a terminal")?.master, (24, 80))?;
    stdio.foreground.dispositions = vec![(INT, Disposition::Ignore), (TERM, Disposition::Default)];
    stdio.foreground = stdio
        .foreground
        .with_nofile(Some(256))
        .with_blocked(vec![TERM, WINCH])
        .with_handover(Handover::new(|| {}))
        .with_pty_offered(true);
    let all =
        json!({"entrypoint": {"workdir": "Caller", "accepts_args": true, "offers_pty": true}});
    let written = run_in(
        &s,
        d,
        &crate::driver::def("//p:all", &all),
        (caller, RunStdio::Pty(stdio)),
        |r| {
            let options = std::mem::take(&mut r.request.options);
            r.request.options = options
                .with_cwd("/w")
                .with_base_env(vec![("A".into(), "é".into())])
                .with_args(vec!["-x".into()]);
        },
        async |caller| {
            let read = caller.read(6).await?;
            s.got("read from the terminal", Ok(read));
            caller.types(b"typed").await?;
            set_winsize(&caller.tty()?.master, (50, 132))?;
            caller.signal(WINCH)?;
            caller.signal(INT)?;
            for _ in 0..2 {
                caller.stop_and_go().await?;
            }
            Ok(())
        },
    )
    .await?;
    s.got("the writers", Ok(json!(written.map(|w| w.to_plain()))));

    let (caller, stdio) = Caller::pty(&mut s, raw)?;
    run_in(
        &s,
        d,
        &def("//p:long"),
        (caller, RunStdio::Pty(stdio)),
        nothing,
        async |caller| {
            let read = caller.read(320_000).await?;
            s.got("read from the terminal", Ok(read));
            caller.signal(TERM)
        },
    )
    .await?;

    // The program closes its terminal but still runs.
    let (caller, stdio) = Caller::pty(&mut s, raw)?;
    run_in(
        &s,
        d,
        &def("//p:closes"),
        (caller, RunStdio::Pty(stdio)),
        nothing,
        async |caller| {
            caller.ends().await?;
            caller.signal(TERM)
        },
    )
    .await?;

    let by_line = |t: &mut Termios| {
        t.local_modes.insert(LocalModes::ICANON);
        t.local_modes.remove(LocalModes::ECHO);
        t.special_codes[SpecialCodeIndex::VEOF] = END;
    };
    let (caller, stdio) = Caller::pty(&mut s, by_line)?;
    run_in(
        &s,
        d,
        &def("//p:end_of_input"),
        (caller, RunStdio::Pty(stdio)),
        nothing,
        async |caller| {
            caller
                .types(&[b"one\ntwo\n".as_slice(), &[END]].concat())
                .await
        },
    )
    .await?;

    // heph closes the channels for signals and continues. That must not cancel the run.
    let (mut caller, stdio) = Caller::pty(&mut s, raw)?;
    caller.signals = None;
    caller.tty()?.continues = None;
    let silent = def("//p:heph_is_silent");
    run_in(
        &s,
        d,
        &silent,
        (caller, RunStdio::Pty(stdio)),
        nothing,
        async |_| Ok(()),
    )
    .await?;

    for addr in ["//p:fails", "//p:keeps_all"] {
        let (caller, stdio) = Caller::pty(&mut s, raw)?;
        run_in(
            &s,
            d,
            &def(addr),
            (caller, RunStdio::Pty(stdio)),
            nothing,
            async |_| Ok(()),
        )
        .await?;
    }
    s.check(loaded).await
}

/// A run that inherits heph's own input and output, and each kind of run in a
/// terminal that heph refuses to send to the plugin.
pub async fn run_inherit(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("run_inherit")?;
    let script = json!({"drivers": {"d": {"run": {"//p:inherits": [
        {"signal": null}, {"signal": null}, {"tty_size": null}, {"stop": null},
        {"continue": null}, {"stdout": "lost"}, {"exited": null}, {"reply": {}},
    ]}}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    let nothing = |_: &mut ManagedRunRequest<'_, '_>| {};
    let idle = async |_: &mut Caller| Ok(());
    let entry = |pty: bool| json!({"entrypoint": {"workdir": "Caller", "offers_pty": pty}});

    let (caller, foreground) = Caller::inherit(&mut s);
    let mut foreground = foreground.with_nofile(Some(0));
    foreground.dispositions = vec![(INT, Disposition::Default)];
    // heph sends these before the program starts. They wait for it.
    caller.signal(INT)?;
    caller.signal(TERM)?;
    let stdio = RunStdio::Inherit(foreground);
    run_in(
        &s,
        d,
        &def("//p:inherits", &entry(false)),
        (caller, stdio),
        nothing,
        idle,
    )
    .await?;

    for (addr, more) in [
        ("//p:not_offered", entry(false)),
        ("//p:no_entrypoint", Json::Null),
    ] {
        let (caller, stdio) = Caller::pty(&mut s, raw)?;
        run_in(
            &s,
            d,
            &def(addr, &more),
            (caller, RunStdio::Pty(stdio)),
            nothing,
            idle,
        )
        .await?;
    }
    let (caller, foreground) = Caller::inherit(&mut s);
    let stdio = RunStdio::Inherit(foreground);
    run_in(
        &s,
        d,
        &def("//p:inherits_no_entrypoint", &Json::Null),
        (caller, stdio),
        nothing,
        idle,
    )
    .await?;
    s.check(loaded).await
}
