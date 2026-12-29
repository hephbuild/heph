//! A host whose guests have the provider and the functions that a plugin of this fixture has.

use super::{Last, PathBuf, PoisonError, Targets, Tells};
use super::{after_it, functions, heard, leaves_one, runs_one};
use anyhow::Context as _;
use hplugin::function::{FnArgs, FnCallContext};
use hproc::process_supervisor::tracker;
use plugin_sdk::host::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use std::path::Path;

/// A guest's file `code` says how it starts. One that has the option `file` has the hook [`Tells`] too.
pub struct Here;

impl Adapter for Here {
    fn info(&self) -> AdapterInfo {
        let kinds = [
            ComponentKind::Providers,
            ComponentKind::Functions,
            ComponentKind::Hooks,
        ];
        AdapterInfo::new("here", &kinds, "a level")
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(99) => panic!("a panic in check_requires"),
            Some(level) => {
                let why = format!("requires level {level}; this host has 1");
                Err(RequiresError::Unmet(why))
            }
            None => {
                let why = "host.requires must be a number".to_owned();
                Err(RequiresError::Misshapen(why))
            }
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let code = guest.entry(ComponentKind::Providers)?;
        let code = guest.files.read_text(code)?;
        let provider = Targets::of_a_guest();
        match code.trim().split_once(' ').unwrap_or((code.trim(), "")) {
            ("runs", _) => {}
            ("fails", _) => anyhow::bail!("no such code"),
            ("panics", _) => panic!("a panic in start"),
            // Starts a process before that, which writes to `file` as it ends.
            ("leaves", file) => {
                leaves_one(Last(file.into(), "ended"))?;
                anyhow::bail!("it has left one");
            }
            // Here, and on a thread that nothing says of whom it works for.
            ("works", _) => {
                works("start")?;
                on_a_thread(|| works("a thread"))?;
            }
            // From such a thread, and says nothing of its end.
            ("names", pid) => {
                let pid = pid.parse()?;
                on_a_thread(move || tracker().track(pid))?;
            }
            // Says in `file` that it has begun, waits until the test has made the file beside it, and
            // says what it still hears of heph. Its provider writes to a third one when it goes.
            ("waits_at", file) => {
                let file = PathBuf::from(file);
                let gone = file.with_extension("gone");
                std::fs::write(&gone, "")?;
                let lasts = provider.lasts.lock();
                let mut lasts = lasts.unwrap_or_else(PoisonError::into_inner);
                lasts.push(Last(gone, "gone"));
                after_it(&file, || {
                    let ctx = FnCallContext {
                        pkg: "a",
                        root: Path::new("/workspace"),
                    };
                    let asks = guest.functions.call("x", "whose", &ctx, FnArgs::default());
                    let asks = async { asks.await.map(|said| said.value().clone()) };
                    vec![heard(asks)]
                });
            }
            _ => anyhow::bail!("the guest's code: {code}"),
        }
        let mut made = Components::default();
        made.functions.extend(functions(&guest.functions));
        made.provider = Some(Box::new(provider));
        if let Some(file) = guest.options.get("file") {
            let file = file.as_str().context("the option `file`")?;
            made.hooks = vec![std::sync::Arc::new(Tells(Last(file.into(), "gone\n")))];
        }
        Ok(made)
    }
}

/// Logs a line and starts a process.
fn works(of: &str) -> anyhow::Result<()> {
    tracing::info!("{of} is at work");
    runs_one().map(drop)
}

fn on_a_thread(work: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> anyhow::Result<()> {
    let ended = std::thread::spawn(work).join();
    ended.map_err(|_panic| anyhow::anyhow!("the thread panicked"))?
}
