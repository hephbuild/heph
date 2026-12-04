//! `textDocument/codeLens`: the rows [`LspEngine::file_targets`] resolves for
//! an open buffer, one lens each, never blocking the loop on a cold listing.
//!
//! The rows are the resolver's, run on the buffer's text, so a lens and
//! `heph inspect file` agree on the same bytes (I8). A request waits at most
//! [`Lenses`]' `wait` for them; past it, it answers with the last rows this
//! file had (possibly none), a worker thread finishes the resolution, and the
//! server sends `workspace/codeLens/refresh` so the client asks again and
//! gets them from here.
//!
//! An answer is reused while the buffer's text is the same and nothing that
//! changes a listing was saved or created since ([`Lenses::invalidate`]). A
//! source edit changes only the text, and the engine's scan cache is keyed by
//! content, so it costs a scan and never a listing.

use hplugin::lsp::{At, FileTargetsQuery, LspEngine, Row, row_json};
use lsp_types::{CodeLens, Command, Position, Range};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The client command a lens runs: the extension runs the row's `argv` from
/// its `cwd` (`docs/LSP.md`, "Lenses").
pub(crate) const RUN_COMMAND: &str = "heph.run";

/// How long a codeLens request waits for its rows before answering with the
/// cached ones: long enough for a warm resolution (a scan), far shorter than
/// a cold listing.
pub(crate) const LENS_WAIT: Duration = Duration::from_millis(50);

/// The lens for one row: at its line (a file row at the top), titled with its
/// doc title, running [`RUN_COMMAND`] with the row as `heph/fileTargets`
/// returns it. `None`, logged, if the row does not render as JSON.
pub(crate) fn code_lens(row: &Row) -> Option<CodeLens> {
    let line = match row.at {
        At::File => 0,
        At::Line { line } | At::Symbol { line, .. } => line.saturating_sub(1),
    };
    let at = Position::new(line, 0);
    let argument = row_json(row)
        .inspect_err(|error| {
            tracing::warn!(addr = %row.addr, %error, "lsp: rendering a lens's row failed");
        })
        .ok()?;
    Some(CodeLens {
        range: Range::new(at, at),
        command: Some(Command {
            title: row.title.to_string(),
            command: RUN_COMMAND.to_string(),
            arguments: Some(vec![argument]),
        }),
        data: None,
    })
}

/// The lenses of the open files, resolved off the loop.
pub(crate) struct Lenses {
    engine: Arc<dyn LspEngine>,
    runtime: tokio::runtime::Handle,
    wait: Duration,
    /// Sends `workspace/codeLens/refresh`; a no-op for a client that does
    /// not support it.
    refresh: Arc<dyn Fn() + Send + Sync>,
    state: Arc<State>,
}

#[derive(Default)]
struct State {
    slots: Mutex<Slots>,
    /// Signalled whenever a worker stores an answer.
    landed: Condvar,
}

#[derive(Default)]
struct Slots {
    /// Bumped by [`Lenses::invalidate`]: an answer from an older generation
    /// is served while its replacement resolves, never reused.
    generation: u64,
    by_file: HashMap<String, Slot>,
}

/// One root-relative file's lenses.
#[derive(Default)]
struct Slot {
    answer: Option<Answer>,
    /// The text a worker should resolve next.
    wanted: Option<Arc<[u8]>>,
    /// The text the worker is resolving now, and the generation it started
    /// in: an invalidation while it runs makes its answer stale, so this
    /// text is resolved again.
    in_flight: Option<(Arc<[u8]>, u64)>,
    /// A worker is resolving this file.
    running: bool,
    /// A request was answered with rows that are not the current text's:
    /// refresh when they land.
    owed: bool,
}

struct Answer {
    text: Arc<[u8]>,
    generation: u64,
    rows: Arc<[Row]>,
}

impl Slot {
    fn current(&self, text: &[u8], generation: u64) -> Option<&Arc<[Row]>> {
        self.answer
            .as_ref()
            .filter(|a| a.generation == generation && *a.text == *text)
            .map(|a| &a.rows)
    }

    /// A worker is resolving `text` in `generation`: its answer will be
    /// [`Self::current`], so queueing the text again would resolve it twice.
    fn resolving(&self, text: &[u8], generation: u64) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|(t, g)| *g == generation && **t == *text)
    }
}

impl Lenses {
    pub(crate) fn new(
        engine: Arc<dyn LspEngine>,
        runtime: tokio::runtime::Handle,
        wait: Duration,
        refresh: Arc<dyn Fn() + Send + Sync>,
    ) -> Lenses {
        Lenses {
            engine,
            runtime,
            wait,
            refresh,
            state: Arc::default(),
        }
    }

    /// The rows of `file` (root-relative) for the buffer `text`: this text's
    /// when they resolve within the wait, else the last ones the file had.
    pub(crate) fn rows(&self, file: &str, text: Arc<[u8]>) -> Arc<[Row]> {
        let deadline = Instant::now() + self.wait;
        let mut slots = self.slots();
        let generation = slots.generation;
        let slot = slots.by_file.entry(file.to_string()).or_default();
        if let Some(rows) = slot.current(&text, generation) {
            return Arc::clone(rows);
        }
        if slot.resolving(&text, generation) {
            // Its answer will be current: anything still queued is an older
            // text, which no request wants now.
            slot.wanted = None;
        } else if slot.wanted.as_deref() != Some(&*text) {
            slot.wanted = Some(Arc::clone(&text));
        }
        if !slot.running {
            slot.running = true;
            self.spawn(file.to_string());
        }
        loop {
            let generation = slots.generation;
            let slot = slots.by_file.entry(file.to_string()).or_default();
            if let Some(rows) = slot.current(&text, generation) {
                return Arc::clone(rows);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                slot.owed = true;
                return slot
                    .answer
                    .as_ref()
                    .map_or_else(|| Arc::from([]), |a| Arc::clone(&a.rows));
            }
            slots = self
                .state
                .landed
                .wait_timeout(slots, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Something that can change a listing changed: every file's rows
    /// resolve again in the background, and the client is told to ask again
    /// once they land.
    pub(crate) fn invalidate(&self) {
        let mut slots = self.slots();
        slots.generation += 1;
        let mut start = Vec::new();
        for (file, slot) in &mut slots.by_file {
            // The newest text this file was asked about: one still waiting,
            // else the one resolving now, else the last answered.
            if slot.wanted.is_none() {
                slot.wanted = slot
                    .in_flight
                    .as_ref()
                    .map(|(t, _)| Arc::clone(t))
                    .or_else(|| slot.answer.as_ref().map(|a| Arc::clone(&a.text)));
            }
            if slot.wanted.is_some() {
                slot.owed = true;
                if !slot.running {
                    slot.running = true;
                    start.push(file.clone());
                }
            }
        }
        drop(slots);
        for file in start {
            self.spawn(file);
        }
    }

    /// `file` was closed: its rows are no longer worth keeping.
    pub(crate) fn forget(&self, file: &str) {
        let mut slots = self.slots();
        if slots.by_file.get(file).is_some_and(|s| !s.running) {
            slots.by_file.remove(file);
        }
    }

    fn slots(&self) -> MutexGuard<'_, Slots> {
        // A panic while held leaves at worst a stale answer.
        self.state
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Resolve `file`'s wanted text until none is left, storing each answer,
    /// then refresh if a request was answered without it.
    fn spawn(&self, file: String) {
        let engine = Arc::clone(&self.engine);
        let runtime = self.runtime.clone();
        let refresh = Arc::clone(&self.refresh);
        let state = Arc::clone(&self.state);
        std::thread::spawn(move || {
            fn lock(state: &State) -> MutexGuard<'_, Slots> {
                state
                    .slots
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }
            loop {
                let (text, generation) = {
                    let mut slots = lock(&state);
                    let generation = slots.generation;
                    let slot = slots.by_file.entry(file.clone()).or_default();
                    slot.in_flight = slot.wanted.take().map(|t| (t, generation));
                    match &slot.in_flight {
                        Some((text, _)) => (Arc::clone(text), generation),
                        None => {
                            slot.running = false;
                            let owed = std::mem::take(&mut slot.owed);
                            drop(slots);
                            if owed {
                                refresh();
                            }
                            return;
                        }
                    }
                };
                let rows: Arc<[Row]> = {
                    let _rt = runtime.enter();
                    match engine.file_targets(FileTargetsQuery {
                        file: file.clone(),
                        text: Some(Arc::clone(&text)),
                        line: None,
                        explain: false,
                    }) {
                        Ok(found) => found.rows.into(),
                        Err(error) => {
                            tracing::warn!(file, %error, "lsp: resolving a file's lenses failed");
                            Arc::from([])
                        }
                    }
                };
                let mut slots = lock(&state);
                let slot = slots.by_file.entry(file.clone()).or_default();
                slot.in_flight = None;
                slot.answer = Some(Answer {
                    text,
                    generation,
                    rows,
                });
                drop(slots);
                state.landed.notify_all();
            }
        });
    }
}
