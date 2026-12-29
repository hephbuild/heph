//! A run in its caller's place, as the author's driver sees it: heph's own types, whose other ends are
//! here and pass everything on.

use anyhow::Context as _;
use hplugin::driver::{
    ContinueSender, PtyStdio, RunOptions, RunStdio, SignalSender, StopReceiver, ToolExited,
    continue_channel, signal_channel, stop_channel,
};
use plugin_abi::convert1::run::attached::{
    Caller, Event, NextInput, Options, Stdio, event_to_pb, next_input_from_pb,
};
use plugin_abi::protocol::ops::run;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

/// Sends `event` at once: a one-way op, so whoever says it may hold a thread.
pub(super) fn tell(ours: &run::Handle, event: Event) {
    if let Err(why) = ours.event(event_to_pb(event)) {
        tracing::debug!(error = %why, ?event, "an event of a run did not reach heph");
    }
}

/// What passes between heph and the driver while the run lasts.
pub(super) struct Relay {
    ours: Arc<run::Handle>,
    signals: SignalSender,
    /// Only for a run on a terminal, whose program can stop itself.
    pauses: Option<Pauses>,
}

struct Pauses {
    stops: StopReceiver,
    continues: ContinueSender,
}

/// The run's options, and the relay of a run that has not its output captured.
///
/// It opens the terminal: heph keeps its own end open until the first that it hears of the run, which is
/// not before this has returned.
pub(super) fn attach(
    options: Options,
    ours: &Arc<run::Handle>,
) -> anyhow::Result<(RunOptions, Option<Relay>)> {
    let Options {
        cwd,
        base_env,
        args,
        stdio,
    } = options;
    let mut to = RunOptions::default();
    to.cwd = cwd;
    to.base_env = base_env;
    to.args = args;
    let (signals, pauses) = match stdio {
        Stdio::Captured => return Ok((to, None)),
        Stdio::Inherited(caller) => {
            let (foreground, signals) = foreground(caller, ours);
            to.stdio = RunStdio::Inherit(foreground);
            (signals, None)
        }
        Stdio::Terminal { path, caller } => {
            let slave = hproc::pty::open_terminal(&path)
                .with_context(|| format!("opening the run's terminal {}", path.display()))?;
            let (foreground, signals) = foreground(caller, ours);
            let (stopped, stops) = stop_channel();
            let (continues, resumed) = continue_channel();
            to.stdio = RunStdio::Pty(PtyStdio::new(foreground, slave, stopped, resumed));
            (signals, Some(Pauses { stops, continues }))
        }
    };
    let relay = Relay {
        ours: ours.clone(),
        signals,
        pauses,
    };
    Ok((to, Some(relay)))
}

/// The driver may keep the exit hook for longer than the run.
fn foreground(
    caller: Caller,
    ours: &Arc<run::Handle>,
) -> (hplugin::driver::Foreground, SignalSender) {
    let (signals, relayed) = signal_channel();
    let ours = Arc::downgrade(ours);
    let exited = ToolExited::new(move || {
        if let Some(ours) = ours.upgrade() {
            tell(&ours, Event::Exited);
        }
    });
    (caller.foreground(relayed).with_on_exit(exited), signals)
}

impl Relay {
    /// Waits for `run`, and passes on what comes meanwhile. It is one future with the run, so nothing of
    /// it is left once the run ends or is dropped.
    pub(super) async fn beside<T>(self, run: impl Future<Output = T>) -> T {
        let Self {
            ours,
            signals,
            pauses,
        } = self;
        let (mut stops, continues) = match pauses {
            Some(Pauses { stops, continues }) => (Some(stops), Some(continues)),
            None => (None, None),
        };
        let done = tokio::select! {
            biased;
            done = run => done,
            never = tell_stops(&ours, &mut stops) => match never {},
            never = pass_on(&ours, &signals, continues.as_ref()) => match never {},
        };
        // The run may have ended together with its program's last stop.
        while let Some(Ok(())) = stops.as_mut().map(StopReceiver::try_recv) {
            tell(&ours, Event::Stopped);
        }
        done
    }
}

/// Tells heph of each stop of the program, as long as the run lasts.
async fn tell_stops(ours: &run::Handle, stops: &mut Option<StopReceiver>) -> Infallible {
    if let Some(stops) = stops {
        while let Some(()) = stops.recv().await {
            tell(ours, Event::Stopped);
        }
    }
    std::future::pending().await
}

/// Passes on what heph has for the program, as long as the run lasts.
async fn pass_on(
    ours: &run::Handle,
    signals: &SignalSender,
    continues: Option<&ContinueSender>,
) -> Infallible {
    loop {
        let next = ours.next_input(Default::default()).await;
        match next.and_then(next_input_from_pb) {
            // The driver may have dropped its end of either: its process is gone.
            Ok(NextInput::Signal(signal)) => {
                let _relayed = signals.send(signal);
            }
            Ok(NextInput::Continue) => {
                let _relayed = continues.map(|continues| continues.send(()));
            }
            // heph sends such a run no input.
            Ok(NextInput::Stdin(_) | NextInput::StdinEnd) => {}
            Err(why) => {
                tracing::debug!(error = %why, "heph's signals no longer reach the run");
                break;
            }
        }
    }
    std::future::pending().await
}
