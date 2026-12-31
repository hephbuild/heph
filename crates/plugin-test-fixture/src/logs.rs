//! The `log` step: one line of the plugin's own log.

use crate::plain::{field, object};
use crate::script::written;
use anyhow::{Context as _, bail};
use serde_json::Value as Json;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
use tracing::Level;

/// What the step says. The names of a line's fields are constants in `tracing`,
/// so a line can have only the fields here. A field that the script leaves out
/// is not in the line.
struct Line {
    level: String,
    message: String,
    /// One of the names in [`Line::write`]. Without it, the fixture's own target.
    target: Option<String>,
    text: Option<String>,
    shown: Option<String>,
    debug: Option<String>,
    number: Option<u64>,
    /// A field that adds a line to the journal each time it is formatted.
    watched: Option<String>,
    /// The text of a field of the span the line is in.
    span: Option<String>,
}

const LINE: &[&str] = &[
    "level", "message", "target", "text", "shown", "debug", "number", "watched", "span", "crate",
    "thread", "after",
];

struct Watched<'a>(&'a str, &'a (dyn Fn(&str) + Sync));

impl fmt::Debug for Watched<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (self.1)(self.0);
        f.write_str(self.0)
    }
}

/// Writes the line. A macro, because `tracing` needs the target and the level to
/// be constants.
macro_rules! event {
    ($line:ident, $formatted:ident, $target:expr) => {
        event!($line, $formatted, $target;
            "error" ERROR, "warn" WARN, "info" INFO, "debug" DEBUG, "trace" TRACE)
    };
    ($line:ident, $formatted:ident, $target:expr; $($name:literal $level:ident),*) => {
        match $line.level.as_str() {
            $($name => tracing::event!(
                target: $target,
                Level::$level,
                text = $line.text.as_deref(),
                shown = $line.shown.as_ref().map(display),
                debug = $line.debug.as_ref().map(debug),
                number = $line.number,
                watched = $line.watched.as_ref().map(|w| debug(Watched(w, $formatted))),
                "{}",
                $line.message,
            ),)*
            other => bail!("no log level {other:?}"),
        }
    };
}

impl Line {
    fn write(&self, formatted: &(dyn Fn(&str) + Sync)) -> anyhow::Result<()> {
        let span = self
            .span
            .as_deref()
            .map(|text| tracing::error_span!("around", in_span = text));
        let _inside = span.as_ref().map(tracing::Span::enter);
        match self.target.as_deref() {
            None => event!(self, formatted, module_path!()),
            Some("elsewhere") => event!(self, formatted, "fixture::elsewhere"),
            Some("deeper") => event!(self, formatted, "fixture::elsewhere::deeper"),
            Some("made_up") => event!(self, formatted, "fixture::made-up-target"),
            Some(other) => bail!("no log target {other:?}"),
        }
        Ok(())
    }

    /// Writes the line as a dependency does that logs through the `log` crate.
    /// Its target can be any text.
    fn write_with_log(&self) -> anyhow::Result<()> {
        let level: log::Level = self.level.parse().ok().context("no such log level")?;
        let target = self.target.as_deref().unwrap_or(module_path!());
        log::log!(target: target, level, "{}", self.message);
        Ok(())
    }
}

/// Plays the step.
///
/// - `crate`: `"log"` writes the line through that crate.
/// - `thread`: a separate thread writes the line, and the step waits for it.
/// - `after`: the name of a gate. A separate thread writes the line once the gate
///   is open, even when the call or the plugin has ended, and then makes the file
///   [`written`]. The step does not wait.
pub fn log(
    body: &Json,
    gate: impl Fn(&str) -> PathBuf,
    formatted: &(dyn Fn(&str) + Sync),
) -> anyhow::Result<()> {
    let o = object(body, "log", LINE)?;
    let line = Line {
        level: field(o, "level")?,
        message: field(o, "message")?,
        target: field(o, "target")?,
        text: field(o, "text")?,
        shown: field(o, "shown")?,
        debug: field(o, "debug")?,
        number: field(o, "number")?,
        watched: field(o, "watched")?,
        span: field(o, "span")?,
    };
    if let Some(name) = field::<Option<String>>(o, "after")? {
        let gate = gate(&name);
        std::thread::spawn(move || {
            while !gate.exists() {
                std::thread::sleep(Duration::from_millis(2));
            }
            line.write(&|_| {})?;
            std::fs::write(written(&gate), "").context("saying that the line is written")
        });
        return Ok(());
    }
    if field(o, "thread")? {
        let written = std::thread::scope(|s| s.spawn(|| line.write(formatted)).join());
        return written.ok().context("the line's thread panicked")?;
    }
    match field::<Option<String>>(o, "crate")?.as_deref() {
        None => line.write(formatted),
        Some("log") => line.write_with_log(),
        Some(other) => bail!("no crate {other:?} to log with"),
    }
}
