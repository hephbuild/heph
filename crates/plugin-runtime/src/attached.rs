//! heph's end of a run in its caller's place: the process has heph's own streams, or a terminal that
//! heph opened, and signals reach it through heph.

use crate::run::OVER;
use anyhow::Context as _;
use hplugin::driver::{
    ContinueReceiver, RunOptions, RunStdio, SignalReceiver, StopSender, ToolExited,
};
use hproc::pty::terminal_path;
use plugin_abi::convert::run::attached::{Event, NextInput, Options};
use plugin_abi::convert::runner::drop_unnameable;
use std::os::fd::OwnedFd;
use tokio::sync::{mpsc, oneshot};

/// Somebody in the plugin who waits for the next input.
pub(crate) type Ask = oneshot::Sender<anyhow::Result<NextInput>>;

/// What the caller has for the process.
pub(crate) struct Relay {
    signals: SignalReceiver,
    continues: Option<ContinueReceiver>,
}

/// What a run's own future hears from the plugin.
pub(crate) enum Heard {
    /// Only that the plugin is there: it asked for input.
    Asked,
    Event(Event),
}

/// What the caller wants to hear of the process. All empty for a run that is captured.
#[derive(Default)]
pub(crate) struct Listener {
    on_exit: Option<ToolExited>,
    stops: Option<StopSender>,
    /// The process's end of its terminal. heph holds it until the plugin has opened the terminal: a
    /// terminal that nobody has open is gone, and another could get its name. heph then drops it,
    /// because it would never see the terminal close while it holds this end.
    slave: Option<OwnedFd>,
}

/// Takes the streams out of `options`. Returns what the plugin is told of them, and the two ends that
/// heph keeps. A captured run has no relay.
pub(crate) fn attach(
    options: &mut RunOptions,
) -> anyhow::Result<(Option<Options>, Option<Relay>, Listener)> {
    let terminal = match &options.stdio {
        RunStdio::Pty(pty) => {
            Some(terminal_path(&pty.slave).context("asking for the path of the run's terminal")?)
        }
        _ => None,
    };
    if let Some(env) = &mut options.base_env {
        drop_unnameable(env);
    }
    let data = Options::of(options, terminal.as_deref())?;
    let (foreground, continues, stops, slave) = match std::mem::take(&mut options.stdio) {
        RunStdio::Inherit(foreground) => (foreground, None, None, None),
        RunStdio::Pty(pty) => (
            pty.foreground,
            Some(pty.continues),
            Some(pty.stops),
            Some(pty.slave),
        ),
        // `Options::of` accepts only one other kind, a captured run.
        _ => return Ok((data, None, Listener::default())),
    };
    let relay = Relay {
        signals: foreground.signals,
        continues,
    };
    let listener = Listener {
        on_exit: foreground.on_exit,
        stops,
        slave,
    };
    Ok((data, Some(relay), listener))
}

impl Listener {
    pub(crate) fn hears(&mut self, heard: Heard) {
        // The plugin opens the terminal before it asks or tells anything.
        self.slave = None;
        let Heard::Event(event) = heard else {
            return;
        };
        match event {
            Event::Exited => {
                // Whoever has the terminal back would suspend heph for a process that is gone.
                self.stops = None;
                if let Some(hook) = self.on_exit.take() {
                    hook.fire();
                }
            }
            Event::Stopped => {
                if let Some(stops) = &self.stops {
                    // The caller may have gone; then nobody gives the terminal back.
                    let _told = stops.send(());
                }
            }
            // The run's own clock hears of these.
            Event::ClockStarted | Event::ClockStopped => {}
        }
    }
}

impl Relay {
    /// Answers each ask with the next signal or continue, for as long as the run lasts. A signal or
    /// continue that comes before anybody asks is kept.
    pub(crate) async fn feed(
        mut self,
        asked: &mut mpsc::Receiver<Ask>,
    ) -> std::convert::Infallible {
        let mut left = None;
        while let Some(tell) = asked.recv().await {
            let next = match left.take() {
                Some(next) => next,
                None => self.next().await,
            };
            if let Err(Ok(next)) = tell.send(Ok(next)) {
                // Whoever asked has gone, so the next one to ask gets it.
                left = Some(next);
            }
        }
        std::future::pending().await
    }

    /// Waits forever once the caller has nothing more, because that does not end the run.
    async fn next(&mut self) -> NextInput {
        let Self { signals, continues } = self;
        let resumed = async {
            match continues {
                Some(continues) => continues.recv().await,
                None => None,
            }
        };
        tokio::select! {
            Some(signal) = signals.recv() => NextInput::Signal(signal),
            Some(()) = resumed => NextInput::Continue,
            else => std::future::pending().await,
        }
    }
}

/// Waits until whoever asked with `asks` is told.
pub(crate) async fn ask(asks: &mpsc::Sender<Ask>) -> anyhow::Result<NextInput> {
    let (tell, told) = oneshot::channel();
    asks.send(tell).await.ok().context(OVER)?;
    told.await.context(OVER)?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin that does not use the SDK may report the exit several times, and may report a stop after
    /// it. If heph passed that stop on, whoever has the terminal back would suspend heph for a program
    /// that is gone.
    #[test]
    fn the_end_of_the_process_is_told_once_and_nothing_after_it() {
        let (exits, exited) = std::sync::mpsc::channel();
        let (stops, mut stopped) = mpsc::unbounded_channel();
        let mut listener = Listener {
            on_exit: Some(ToolExited::new(move || {
                exits.send(()).expect("the test is there")
            })),
            stops: Some(stops),
            slave: None,
        };
        let mut told = |heard: Vec<Heard>| {
            heard.into_iter().for_each(|heard| listener.hears(heard));
            let stops = std::iter::from_fn(|| stopped.try_recv().ok());
            (exited.try_iter().count(), stops.count())
        };
        let event = Heard::Event;
        let before = vec![
            Heard::Asked,
            event(Event::ClockStarted),
            event(Event::Stopped),
            event(Event::Stopped),
            event(Event::ClockStopped),
        ];
        assert_eq!(told(before), (0, 2), "it runs");
        let ends = vec![event(Event::Exited), event(Event::Exited)];
        assert_eq!(told(ends), (1, 0), "it has ended");
        let after = vec![event(Event::Stopped), event(Event::Exited)];
        assert_eq!(told(after), (0, 0), "it is gone");
    }
}
