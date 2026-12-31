//! A run in the caller's terminal, or in one that heph made for it: what the run
//! gets beside its request, and the steps that use it. The fixture takes the
//! place of the program that a real driver would start there.

use crate::plain::{Plain, field, object};
use anyhow::Context as _;
use futures::channel::oneshot;
use futures::future::{Either, select};
use hplugin::driver::{
    ContinueReceiver, Disposition, Foreground, PtyStdio, RunStdio, SignalReceiver, StopSender,
    ToolExited,
};
use serde_json::{Value as Json, json};
use std::fs::File;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

/// Resolves after `time`. It uses a thread, because a plugin's future may be
/// polled where no timer runs.
pub async fn after(time: Duration) {
    let (done, wait) = oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(time);
        // Sending fails when the awaited event came first: nothing waits then.
        let _late = done.send(());
    });
    let _woken = wait.await;
}

/// What `wait` gives, up to the limit in `body`.
///
/// - `null`: no limit.
/// - `{"within_ms": n}`: for something that may never come. `None` means that it
///   did not come in that time.
/// - `{"held_ms": n}`: the call first blocks inside one poll for that long.
///   Nothing that heph does in that time can end the call.
pub async fn within<T>(
    body: &Json,
    wait: impl Future<Output = T> + Send,
) -> anyhow::Result<Option<T>> {
    let o = object(body, "a wait", &["within_ms", "held_ms"])?;
    if let Some(held) = field::<Option<u64>>(o, "held_ms")? {
        std::thread::sleep(Duration::from_millis(held));
    }
    let Some(limit) = field::<Option<u64>>(o, "within_ms")? else {
        return Ok(Some(wait.await));
    };
    futures::pin_mut!(wait);
    let limit = after(Duration::from_millis(limit));
    futures::pin_mut!(limit);
    Ok(match select(wait, limit).await {
        Either::Left((got, _)) => Some(got),
        Either::Right(((), _)) => None,
    })
}

fn foreground_to_plain(fg: &Foreground) -> Json {
    let dispositions: Vec<Json> = fg
        .dispositions
        .iter()
        .map(|(signal, d)| {
            let d = match d {
                Disposition::Default => "Default",
                Disposition::Ignore => "Ignore",
            };
            json!([signal.as_raw(), d])
        })
        .collect();
    let blocked: Vec<i32> = fg.blocked.iter().map(|s| s.as_raw()).collect();
    json!({
        "dispositions": dispositions,
        "nofile": fg.nofile,
        "blocked": blocked,
        "has_handover": fg.handover.is_some(),
        "has_on_exit": fg.on_exit.is_some(),
        "pty_offered": fg.pty_offered,
    })
}

/// Where a run's input and output go, as the run was told.
pub fn stdio_to_plain(stdio: &RunStdio) -> Json {
    match stdio {
        RunStdio::Captured => json!("Captured"),
        RunStdio::Inherit(fg) => json!({"Inherit": foreground_to_plain(fg)}),
        RunStdio::Pty(p) => json!({"Pty": {
            "foreground": foreground_to_plain(&p.foreground),
            "is_terminal": p.slave.is_terminal(),
        }}),
        _ => json!("unknown"),
    }
}

/// What a run in a terminal holds. Everything is empty for a captured run.
#[derive(Default)]
pub struct Attached {
    signals: Option<SignalReceiver>,
    on_exit: Option<ToolExited>,
    tty: Option<Arc<File>>,
    stops: Option<StopSender>,
    continues: Option<ContinueReceiver>,
}

impl Attached {
    pub fn take(stdio: &mut RunStdio) -> Self {
        let (mut fg, pty) = match std::mem::take(stdio) {
            RunStdio::Inherit(fg) => (fg, None),
            RunStdio::Pty(p) => {
                let PtyStdio {
                    foreground,
                    slave,
                    stops,
                    continues,
                    ..
                } = p;
                (foreground, Some((slave, stops, continues)))
            }
            _ => return Self::default(),
        };
        let on_exit = fg.on_exit.take();
        let mut attached = Self {
            signals: Some(fg.signals),
            on_exit,
            ..Self::default()
        };
        if let Some((slave, stops, continues)) = pty {
            attached.tty = Some(Arc::new(File::from(slave)));
            attached.stops = Some(stops);
            attached.continues = Some(continues);
        }
        attached
    }

    /// `None`: not a step of a run in a terminal.
    pub async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>> {
        Some(match name {
            "signal" => next(body, self.signals.as_mut(), |s| json!(s.as_raw())).await,
            "continue" => next(body, self.continues.as_mut(), |()| json!("continue")).await,
            "stop" => self.stop(),
            "exited" => match &self.on_exit {
                Some(hook) => {
                    hook.fire();
                    Ok(Json::Null)
                }
                None => Err(anyhow::anyhow!("the run was given no exit hook")),
            },
            "tty_size" => self.tty().and_then(|tty| {
                let size = rustix::termios::tcgetwinsize(&*tty).context("the terminal's size")?;
                Ok(json!([size.ws_row, size.ws_col]))
            }),
            "tty_write" => self.tty_write(body).await,
            "tty_read" => self.tty_read(body).await,
            "tty_close" => match self.tty.take() {
                Some(_closed) => Ok(Json::Null),
                None => Err(no_terminal()),
            },
            _ => return None,
        })
    }

    fn stop(&self) -> anyhow::Result<Json> {
        let stops = self.stops.as_ref().ok_or_else(no_terminal)?;
        stops.send(()).context("telling heph of the stop")?;
        Ok(Json::Null)
    }

    fn tty(&self) -> anyhow::Result<Arc<File>> {
        self.tty.clone().ok_or_else(no_terminal)
    }

    async fn tty_write(&self, body: &Json) -> anyhow::Result<Json> {
        let (tty, text) = (self.tty()?, Vec::<u8>::from_plain(body)?);
        blocking(move || (&*tty).write_all(&text)).await?;
        Ok(Json::Null)
    }

    /// Reads `body` bytes, or to the end of the input where it is `null`. Fewer
    /// bytes than `body` mean that the input ended.
    async fn tty_read(&self, body: &Json) -> anyhow::Result<Json> {
        let tty = self.tty()?;
        let limit = Option::<u64>::from_plain(body)?.unwrap_or(u64::MAX);
        let read = move || {
            let mut got = Vec::new();
            (&*tty).take(limit).read_to_end(&mut got).map(|_| got)
        };
        Ok(blocking(read).await?.to_plain())
    }
}

fn no_terminal() -> anyhow::Error {
    anyhow::anyhow!("the run was given no terminal")
}

/// The next thing that heph sends. `"closed"` means that heph will send no more,
/// and `"nothing"` that nothing came in the time that `body` gives.
async fn next<T: Send>(
    body: &Json,
    from: Option<&mut UnboundedReceiver<T>>,
    plain: impl Fn(T) -> Json,
) -> anyhow::Result<Json> {
    let from = from.context("the run was given nowhere to hear it from")?;
    Ok(match within(body, from.recv()).await? {
        Some(Some(got)) => plain(got),
        Some(None) => json!("closed"),
        None => json!("nothing"),
    })
}

/// Runs `work` on its own thread, because a terminal is read and written with
/// blocking calls. A real program in the terminal does the same.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (done, wait) = oneshot::channel();
    std::thread::spawn(move || drop(done.send(work())));
    let done = wait.await.context("the terminal's thread")?;
    done.context("the terminal")
}
