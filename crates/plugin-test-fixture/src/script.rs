//! The journal, and the player of a script's steps.

use crate::HostSide;
use crate::errors;
use crate::plain::{Plain, arm, field, object};
use crate::provider::outcome_to_plain;
use crate::terminal::{after, within};
use anyhow::{Context as _, bail};
use hcore::hasync::Cancellable;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome};
use serde_json::{Value as Json, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// What every component shares. Every object that the plugin made holds it, so
/// it is dropped when the last of them is. It then writes the journal's last
/// line.
pub struct Core {
    pub script: Json,
    pub host: Arc<dyn HostSide>,
    pub root: PathBuf,
    journal: Mutex<std::fs::File>,
}

/// The `at` of the journal's last line, which says that nothing of the plugin is
/// left.
pub const GONE: &str = "gone";

/// What the journal says once a call waits for its cancellation.
pub const WAITING: &str = "waiting";

/// What the journal says once a call is at a `gate`.
pub const GATE: &str = "gate";

/// The file that shows that a log line which waited for `gate`, by `after`, is
/// written. It is there even when nothing received the line.
pub fn written(gate: &Path) -> PathBuf {
    gate.with_added_extension("written")
}

/// What the journal says of a call that was dropped before its script ended.
pub const DROPPED: &str = "dropped";

/// What the journal says of a call that is about to fail as its script says: the
/// facts that its error carries, or `"panic"`. Which of them arrive is recorded
/// on heph's side.
pub const FAILS: &str = "fails";

/// What the journal says when a log line's `watched` field is formatted.
const FORMATTED: &str = "formatted";

impl Drop for Core {
    fn drop(&mut self) {
        self.note(GONE, "req", Json::Null);
    }
}

/// One call that plays its script. If heph stops polling the call and drops it
/// before the script ends, the journal says so. A panic is not noted here,
/// because the script asked for it.
struct Playing<'a> {
    core: &'a Core,
    at: &'a str,
    ended: bool,
}

impl Drop for Playing<'_> {
    fn drop(&mut self) {
        if !self.ended && !std::thread::panicking() {
            self.core.note(self.at, DROPPED, Json::Null);
        }
    }
}

impl Core {
    pub fn new(
        script: Json,
        host: Arc<dyn HostSide>,
        root: PathBuf,
        journal: std::fs::File,
    ) -> Self {
        Self {
            script,
            host,
            root,
            journal: Mutex::new(journal),
        }
    }

    /// Appends one line to the journal. When the journal cannot be written, the
    /// recording misses lines, and the comparison of recordings reports that.
    pub fn note(&self, at: &str, what: &str, body: Json) {
        let mut line = json!({"at": at, what: body}).to_string();
        line.push('\n');
        let mut f = self.journal.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = f.write_all(line.as_bytes()) {
            tracing::error!(%error, "the fixture cannot write its journal");
        }
    }

    fn noted<T>(
        &self,
        at: &str,
        op: &str,
        r: anyhow::Result<T>,
        plain: impl Fn(&T) -> Json,
    ) -> anyhow::Result<T> {
        self.note(
            at,
            op,
            match &r {
                Ok(v) => json!({"ok": plain(v)}),
                Err(e) => json!({"err": errors::to_plain(e)}),
            },
        );
        r
    }

    /// The part of the script at `path`; `null` where it says nothing.
    pub fn at(&self, path: &[&str]) -> &Json {
        path.iter().fold(&self.script, |j, k| &j[*k])
    }

    /// Notes in the journal that the call is at the `gate` step in `body`, and
    /// returns the file that the step waits for.
    fn gate(&self, at: &str, body: &Json) -> anyhow::Result<PathBuf> {
        let gate = self.root.join(String::from_plain(body)?);
        self.note(at, GATE, body.clone());
        Ok(gate)
    }

    /// The steps every call has: `log`, `panic`, `error`, `reply` and `gate`.
    pub fn play_now(&self, at: &str, steps: &Json) -> anyhow::Result<Json> {
        for step in steps.as_array().into_iter().flatten() {
            let (name, body) = arm(step)?;
            if let Some(done) = self.basic(at, name, body)? {
                return Ok(done);
            }
        }
        Ok(Json::Null)
    }

    /// `Some` when the step ends the script with a reply. `Err` for the error
    /// that the script asked for, and for an unknown step.
    fn basic(&self, at: &str, name: &str, body: &Json) -> anyhow::Result<Option<Json>> {
        match name {
            "reply" => return Ok(Some(body.clone())),
            "error" => {
                let error = errors::from_plain(body);
                self.note(at, FAILS, json!(errors::facts(&error)));
                return Err(error);
            }
            // An error that the journal does not note. It is for two calls that
            // fail at the same time, whose lines would have no fixed order.
            "error_unsaid" => return Err(errors::from_plain(body)),
            "panic" => {
                self.note(at, FAILS, json!("panic"));
                panics(&String::from_plain(body)?)
            }
            "log" => {
                let formatted = |text: &str| self.note(at, FORMATTED, json!(text));
                crate::logs::log(body, |gate| self.root.join(gate), &formatted)?;
            }
            // A call that cannot await blocks its thread.
            "gate" => {
                let gate = self.gate(at, body)?;
                while !gate.exists() {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            other => bail!("{at}: the script has no step {other:?} here"),
        }
        Ok(None)
    }

    /// Plays `steps` and returns their `reply`, or `null` without one.
    ///
    /// The outcome of a callback goes to the journal, and its error does not end
    /// the script. A later `fail_with_last` step returns the last such error
    /// itself. `gate` waits until a file of that name is in the workspace's
    /// root. A test uses it to stop a call at a chosen step.
    pub async fn play(
        &self,
        at: &str,
        steps: &Json,
        port: &mut dyn Port,
        ctoken: Option<&(dyn Cancellable + Send + Sync)>,
    ) -> anyhow::Result<Json> {
        let mut playing = Playing {
            core: self,
            at,
            ended: false,
        };
        let reply = self.steps(at, steps, port, ctoken).await;
        playing.ended = true;
        reply
    }

    /// [`Self::play`], without the journal's line for a dropped call.
    async fn steps(
        &self,
        at: &str,
        steps: &Json,
        port: &mut dyn Port,
        ctoken: Option<&(dyn Cancellable + Send + Sync)>,
    ) -> anyhow::Result<Json> {
        let mut last = None;
        for step in steps.as_array().into_iter().flatten() {
            let (name, body) = arm(step)?;
            let outcome = match name {
                "fail_with_last" => {
                    return Err(last.unwrap_or_else(|| anyhow::anyhow!("nothing failed before")));
                }
                "await_cancel" => {
                    let c = ctoken.context("this call has no cancellation token")?;
                    self.note(at, WAITING, Json::Null);
                    let cancelled = within(body, c.cancelled()).await?;
                    let how = cancelled.map(|()| json!({"timed_out": c.timed_out()}));
                    self.note(at, "cancelled", how.unwrap_or_else(|| json!("never")));
                    continue;
                }
                "gate" => {
                    let gate = self.gate(at, body)?;
                    while !gate.exists() {
                        after(Duration::from_millis(2)).await;
                    }
                    continue;
                }
                "call_function" => {
                    let got = self.call_function(body).await;
                    self.noted(at, name, got, outcome_to_plain).map(|_| ())
                }
                "asset" => {
                    let name = String::from_plain(body)?;
                    let got = self.host.asset(&name, ctoken).await;
                    self.noted(at, "asset", got, crate::Asset::to_plain)
                        .map(|_| ())
                }
                _ => match port.step(name, body).await {
                    None => match self.basic(at, name, body)? {
                        Some(done) => return Ok(done),
                        None => continue,
                    },
                    Some(r) => self.noted(at, name, r, Json::clone).map(|_| ()),
                },
            };
            if let Err(e) = outcome {
                last = Some(e);
            }
        }
        Ok(Json::Null)
    }

    /// Calls a function of any plugin through heph. Without a `root` in the
    /// step, it is the root of the workspace.
    pub(crate) async fn call_function(&self, body: &Json) -> anyhow::Result<FnOutcome> {
        let o = object(
            body,
            "call_function",
            &["plugin", "name", "pkg", "root", "positional", "named"],
        )?;
        let args = FnArgs {
            positional: field(o, "positional")?,
            named: field(o, "named")?,
        };
        let (plugin, name, pkg): (String, String, String) =
            (field(o, "plugin")?, field(o, "name")?, field(o, "pkg")?);
        let root: Option<PathBuf> = field(o, "root")?;
        let ctx = FnCallContext {
            pkg: &pkg,
            root: root.as_ref().unwrap_or(&self.root),
        };
        self.host.functions().call(&plugin, &name, &ctx, args).await
    }
}

#[expect(
    clippy::panic,
    reason = "a plugin that panics is what the script asks for"
)]
fn panics(text: &str) -> ! {
    panic!("{text}")
}

/// The callbacks that one kind of call has beside those that every call has.
#[async_trait::async_trait]
pub trait Port: Send {
    /// `None`: not a step of this port.
    async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>>;
}

/// A call with no callbacks of its own.
pub struct NoPort;

#[async_trait::async_trait]
impl Port for NoPort {
    async fn step(&mut self, _name: &str, _body: &Json) -> Option<anyhow::Result<Json>> {
        None
    }
}
