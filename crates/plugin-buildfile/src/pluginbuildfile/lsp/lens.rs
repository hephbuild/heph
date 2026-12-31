//! `textDocument/codeLens`: the rows [`LspEngine::file_targets`] resolves for
//! an open buffer, one lens each, never blocking the loop on a cold listing.
//!
//! The rows are the resolver's, run on the buffer's text, so a lens and
//! `heph inspect file` agree on the same bytes. A request waits at most
//! [`Lenses`]' `wait` for them. After that it answers with the last rows this
//! file had (possibly none), and a worker thread finishes the resolution. The
//! server then sends `workspace/codeLens/refresh`, so the client asks again
//! and gets the new rows.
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
    runtime: tokio::runtime::Handle,
    wait: Duration,
    /// Sends `workspace/codeLens/refresh`; a no-op for a client that does
    /// not support it.
    refresh: Arc<dyn Fn() + Send + Sync>,
    state: Arc<State>,
}

struct State {
    /// By root-relative file.
    slots: Mutex<HashMap<String, Slot>>,
    /// Signalled whenever a worker stores an answer.
    landed: Condvar,
    /// The engine a resolution starts on. Read under the slots lock with
    /// the slot's generation, and replaced under it with every generation
    /// bumped ([`Lenses::set_engine`]): an answer from the engine it
    /// replaced is never current.
    engine: Mutex<Arc<dyn LspEngine>>,
}

/// What a batch of file changes can have changed: the targets of every file,
/// or of the files under the directories a file changed in.
///
/// It follows the engine. A change drops the package of the changed file's
/// directory ([`LspEngine::invalidate_changed`]). A file's owners are the
/// packages of its directory and of its ancestors, so only the rows of the
/// files under that directory can change.
#[derive(Debug, Default)]
pub(crate) struct Scope {
    all: bool,
    dirs: Vec<String>,
}

impl Scope {
    /// Every file's targets: a `.star` or config file changed.
    pub(crate) fn everything(&mut self) {
        self.all = true;
    }

    /// `rel` (root-relative) was created, deleted or saved.
    pub(crate) fn changed(&mut self, rel: &str) {
        let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
        if !self.dirs.iter().any(|d| d == dir) {
            self.dirs.push(dir.to_string());
        }
    }

    fn is_empty(&self) -> bool {
        !self.all && self.dirs.is_empty()
    }

    fn affects(&self, file: &str) -> bool {
        self.all || self.dirs.iter().any(|dir| within(file, dir))
    }
}

/// `file` is under `dir` (both root-relative, `""` the root): a path prefix
/// up to a `/`, so `go/pa` holds `go/pa/x` and not `go/pay/x`.
fn within(file: &str, dir: &str) -> bool {
    dir.is_empty() || file.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// One root-relative file's lenses.
#[derive(Default)]
struct Slot {
    /// Bumped by [`Lenses::invalidate`] when its scope holds this file: an
    /// answer from an older generation is served while its replacement
    /// resolves, never reused.
    generation: u64,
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
    /// The file was closed while a worker resolved it: the worker drops the
    /// slot once it has nothing left to resolve, unless the file is asked
    /// about again first. Without this flag the slot outlives the file, and
    /// every invalidation resolves a buffer nobody has open.
    closed: bool,
}

struct Answer {
    text: Arc<[u8]>,
    generation: u64,
    rows: Arc<[Row]>,
}

/// The same text: the same allocation (the server hands every request for an
/// unchanged buffer the document's own), else the same bytes.
fn same(a: &Arc<[u8]>, b: &Arc<[u8]>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

impl Slot {
    fn current(&self, text: &Arc<[u8]>) -> Option<&Arc<[Row]>> {
        self.answer
            .as_ref()
            .filter(|a| a.generation == self.generation && same(&a.text, text))
            .map(|a| &a.rows)
    }

    /// A worker is resolving `text` in this generation: its answer will be
    /// [`Self::current`], so queueing the text again would resolve it twice.
    fn resolving(&self, text: &Arc<[u8]>) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|(t, g)| *g == self.generation && same(t, text))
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
            runtime,
            wait,
            refresh,
            state: Arc::new(State {
                slots: Mutex::default(),
                landed: Condvar::new(),
                engine: Mutex::new(engine),
            }),
        }
    }

    /// Replace the engine, which the server rebuilt. Every open file's rows
    /// resolve again on the new one, and an answer a worker is computing on
    /// the old one is stale when it lands.
    pub(crate) fn set_engine(&self, engine: Arc<dyn LspEngine>) {
        {
            // Under the slots lock: a worker reads the engine and its
            // slot's generation together.
            let _slots = self.slots();
            *lock_engine(&self.state) = engine;
        }
        let mut scope = Scope::default();
        scope.everything();
        self.invalidate(&scope);
    }

    /// The rows of `file` (root-relative) for the buffer `text`: this text's
    /// when they resolve within the wait, else the last ones the file had.
    pub(crate) fn rows(&self, file: &str, text: Arc<[u8]>) -> Arc<[Row]> {
        let deadline = Instant::now() + self.wait;
        let start = {
            let mut slots = self.slots();
            let slot = slots.entry(file.to_string()).or_default();
            // Asked about again: open, whatever a close said meanwhile.
            slot.closed = false;
            if let Some(rows) = slot.current(&text) {
                return Arc::clone(rows);
            }
            if slot.resolving(&text) {
                // Its answer will be current: anything still queued is an
                // older text, which no request wants now.
                slot.wanted = None;
            } else if !slot.wanted.as_ref().is_some_and(|w| same(w, &text)) {
                slot.wanted = Some(Arc::clone(&text));
            }
            !std::mem::replace(&mut slot.running, true)
        };
        // Outside the lock: a worker that cannot start releases the slot
        // as it is dropped, which takes the lock.
        if start {
            self.spawn(file.to_string());
        }
        let mut slots = self.slots();
        loop {
            let slot = slots.entry(file.to_string()).or_default();
            if let Some(rows) = slot.current(&text) {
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

    /// Something that can change a listing changed: the rows of every open
    /// file `scope` holds resolve again in the background, and the client
    /// is told to ask again once they land. A file outside it keeps its
    /// answer, and costs no resolution and no refresh.
    pub(crate) fn invalidate(&self, scope: &Scope) {
        if scope.is_empty() {
            return;
        }
        let mut slots = self.slots();
        let mut start = Vec::new();
        for (file, slot) in slots.iter_mut() {
            if slot.closed || !scope.affects(file) {
                continue;
            }
            slot.generation += 1;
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

    /// `file` was closed: its rows are no longer worth keeping. A slot a
    /// worker is resolving is the worker's to drop when it is done.
    pub(crate) fn forget(&self, file: &str) {
        let mut slots = self.slots();
        match slots.get_mut(file) {
            Some(slot) if slot.running => {
                slot.closed = true;
                slot.wanted = None;
                slot.owed = false;
            }
            Some(_) => {
                slots.remove(file);
            }
            None => {}
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<String, Slot>> {
        lock(&self.state)
    }

    /// Start a worker on `file`, whose slot the caller marked running. If
    /// the thread cannot start, std drops the closure, and with it the
    /// [`Worker`], which releases the slot: the next request retries.
    fn spawn(&self, file: String) {
        let worker = Worker {
            state: Arc::clone(&self.state),
            file,
            refresh: Arc::clone(&self.refresh),
            finished: false,
        };
        let runtime = self.runtime.clone();
        let spawned = std::thread::Builder::new()
            .name("heph-lsp-lens".to_string())
            .spawn(move || worker.run(&runtime));
        if let Err(error) = spawned {
            tracing::warn!(%error, "lsp: starting a lens worker failed");
        }
    }
}

fn lock(state: &State) -> MutexGuard<'_, HashMap<String, Slot>> {
    // A panic while held leaves at worst a stale answer.
    state
        .slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_engine(state: &State) -> MutexGuard<'_, Arc<dyn LspEngine>> {
    // Held only to clone or replace the handle: never poisoned mid-write.
    state
        .engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One worker's claim on its file's slot, which is `running` while it lives.
///
/// A worker can be dropped before it finished: its resolution panicked, or
/// its thread never started. The drop then releases the slot, and answers the
/// text it was resolving with no rows, as a failed resolution does. Without
/// this the slot stays running forever and the file never gets a lens again.
///
/// The drop also sends the refresh a request is owed, as a finished run does.
/// The client asks again and gets the stored answer. That request also
/// resolves a newer text left queued, which would otherwise wait for the next
/// edit.
struct Worker {
    state: Arc<State>,
    file: String,
    refresh: Arc<dyn Fn() + Send + Sync>,
    finished: bool,
}

impl Worker {
    /// Resolve the file's wanted text until none is left, storing each
    /// answer, then refresh if a request was answered without it.
    fn run(mut self, runtime: &tokio::runtime::Handle) {
        loop {
            let (text, generation, engine) = {
                let mut slots = lock(&self.state);
                let engine = Arc::clone(&*lock_engine(&self.state));
                // Only this worker removes a running slot.
                let Some(slot) = slots.get_mut(&self.file) else {
                    self.finished = true;
                    return;
                };
                let generation = slot.generation;
                slot.in_flight = slot.wanted.take().map(|t| (t, generation));
                match &slot.in_flight {
                    Some((text, _)) => (Arc::clone(text), generation, engine),
                    None => {
                        slot.running = false;
                        let owed = std::mem::take(&mut slot.owed);
                        if slot.closed {
                            slots.remove(&self.file);
                        }
                        self.finished = true;
                        drop(slots);
                        if owed {
                            (self.refresh)();
                        }
                        return;
                    }
                }
            };
            let rows: Arc<[Row]> = {
                let _rt = runtime.enter();
                match engine.file_targets(FileTargetsQuery {
                    file: self.file.clone(),
                    text: Some(Arc::clone(&text)),
                    line: None,
                    explain: false,
                }) {
                    Ok(found) => found.rows.into(),
                    Err(error) => {
                        tracing::warn!(file = self.file, %error, "lsp: resolving a file's lenses failed");
                        Arc::from([])
                    }
                }
            };
            let mut slots = lock(&self.state);
            if let Some(slot) = slots.get_mut(&self.file) {
                slot.in_flight = None;
                slot.answer = Some(Answer {
                    text,
                    generation,
                    rows,
                });
            }
            drop(slots);
            self.state.landed.notify_all();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        tracing::warn!(
            file = self.file,
            "lsp: a lens worker stopped before finishing: its resolution panicked, or its thread never started"
        );
        let mut slots = lock(&self.state);
        let mut owed = false;
        if let Some(slot) = slots.get_mut(&self.file) {
            slot.running = false;
            owed = std::mem::take(&mut slot.owed);
            if let Some((text, generation)) = slot.in_flight.take() {
                slot.answer = Some(Answer {
                    text,
                    generation,
                    rows: Arc::from([]),
                });
            }
            if slot.closed {
                slots.remove(&self.file);
            }
        }
        drop(slots);
        self.state.landed.notify_all();
        if owed {
            (self.refresh)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Lenses, Scope, within};
    use hplugin::config::Options;
    use hplugin::driver::DriverSchema;
    use hplugin::function::FunctionRegistry;
    use hplugin::lsp::{At, FileTargetsAnswer, FileTargetsError, FileTargetsQuery, LspEngine, Row};
    use hplugin::provider::StateSchema;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    const FILE: &str = "go/pay/charge_test.go";

    /// An engine whose `file_targets` counts its calls, blocks while gated
    /// and answers one row.
    #[derive(Default)]
    struct Fake {
        root: PathBuf,
        calls: AtomicUsize,
        /// Closed while `true`.
        gated: Mutex<bool>,
        opened: Condvar,
        /// `file_targets` panics while set.
        panics: AtomicBool,
        /// Refreshes the lenses sent the client.
        refreshes: AtomicUsize,
    }

    impl Fake {
        fn gate(&self) {
            *self.gated.lock().expect("gate") = true;
        }

        fn release(&self) {
            *self.gated.lock().expect("gate") = false;
            self.opened.notify_all();
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl LspEngine for Fake {
        fn root(&self) -> &Path {
            &self.root
        }
        fn function_registry(&self) -> Arc<FunctionRegistry> {
            Arc::default()
        }
        fn driver_schema(&self, _name: &str) -> Option<DriverSchema> {
            None
        }
        fn driver_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn provider_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn provider_state_schema(&self, _name: &str) -> Option<StateSchema> {
            None
        }
        fn provider_options(&self, _name: &str) -> Options {
            Options::default()
        }
        fn list_packages(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn list_targets(&self, _package: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        #[expect(
            clippy::panic_in_result_fn,
            reason = "`panics` stands in for a resolver that panics"
        )]
        fn file_targets(
            &self,
            query: FileTargetsQuery,
        ) -> Result<FileTargetsAnswer, FileTargetsError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut gated = self.gated.lock().expect("gate");
            while *gated {
                gated = self.opened.wait(gated).expect("gate");
            }
            drop(gated);
            // After the gate, so a test can panic a resolution mid-run.
            assert!(
                !self.panics.load(Ordering::SeqCst),
                "the resolver panicked (on purpose)"
            );
            let row = Row {
                addr: hmodel::htaddr::parse_addr("//go/pay:test").expect("addr"),
                title: Arc::from("Run test"),
                doc: Arc::from(""),
                at: At::File,
                argv: vec!["heph".to_string(), "run".to_string()],
                cwd: self.root.clone(),
                entrypoint: true,
                cached: false,
                endpoints: Vec::new(),
            };
            Ok(FileTargetsAnswer {
                rows: vec![row],
                json: serde_json::json!({"file": query.file}),
            })
        }
    }

    /// Lenses over a fresh [`Fake`] that wait `wait` for their rows.
    fn lenses(wait: Duration) -> (Lenses, Arc<Fake>, tokio::runtime::Runtime) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let engine = Arc::new(Fake::default());
        let counted = Arc::clone(&engine);
        let lenses = Lenses::new(
            Arc::clone(&engine) as Arc<dyn LspEngine>,
            rt.handle().clone(),
            wait,
            Arc::new(move || {
                counted.refreshes.fetch_add(1, Ordering::SeqCst);
            }),
        );
        (lenses, engine, rt)
    }

    fn text(s: &str) -> Arc<[u8]> {
        Arc::from(s.as_bytes())
    }

    /// Whether `cond` holds within 10s.
    fn eventually(cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    fn slots(lenses: &Lenses) -> usize {
        lenses.slots().len()
    }

    fn everything() -> Scope {
        let mut scope = Scope::default();
        scope.everything();
        scope
    }

    /// `within` is a path prefix up to a `/`, never a string prefix.
    #[test]
    fn within_is_a_path_prefix() {
        for (file, dir, want) in [
            ("go/pay/x_test.go", "go/pay", true),
            ("go/pay/sub/y_test.go", "go/pay", true),
            ("go/pay/x_test.go", "go", true),
            ("go/pay/x_test.go", "", true),
            ("x_test.go", "", true),
            ("go/pay/x_test.go", "go/pa", false),
            ("go/pay/x_test.go", "go/pay/sub", false),
            ("go/payments/x_test.go", "go/pay", false),
            ("go/pay", "go/pay", false),
            ("x_test.go", "go", false),
            ("docs/x.md", "go", false),
            ("gö/päy/x_test.go", "gö/päy", true),
            ("gö/päy/x_test.go", "gö/pä", false),
        ] {
            assert_eq!(within(file, dir), want, "within({file:?}, {dir:?})");
        }
    }

    /// A scope holds the files under the directory each change was in.
    #[test]
    fn a_scope_holds_the_files_under_the_changed_directories() {
        let mut scope = Scope::default();
        assert!(scope.is_empty());
        scope.changed("go/pay/sub/y_test.go");
        scope.changed("docs/x_test.go");
        scope.changed("docs/z_test.go");
        assert_eq!(scope.dirs, ["go/pay/sub", "docs"], "deduplicated");
        assert!(!scope.affects(FILE));
        assert!(scope.affects("go/pay/sub/a_test.go"));
        scope.changed("BUILD");
        assert!(scope.affects(FILE), "the root package owns every file");
        assert!(everything().affects("any/where.go"));
    }

    /// A file closed while its worker resolves is dropped once the worker
    /// is done, so no later invalidation resolves a buffer nobody has open;
    /// asked about again before then, it stays.
    #[test]
    fn closed_mid_resolution_is_dropped_by_its_worker() {
        let (lenses, engine, _rt) = lenses(Duration::from_millis(10));
        engine.gate();
        assert!(
            lenses.rows(FILE, text("one")).is_empty(),
            "the wait ran out"
        );
        assert!(eventually(|| engine.calls() == 1));
        lenses.forget(FILE);
        assert_eq!(slots(&lenses), 1, "the worker still owns it");
        engine.release();
        assert!(
            eventually(|| slots(&lenses) == 0),
            "the closed file's slot outlived its worker"
        );
        lenses.invalidate(&everything());
        assert_eq!(slots(&lenses), 0);
        assert_eq!(engine.calls(), 1, "a closed file was resolved again");

        // Closed, then opened again before the worker is done: kept.
        engine.gate();
        assert!(lenses.rows(FILE, text("two")).is_empty());
        assert!(eventually(|| engine.calls() == 2));
        lenses.forget(FILE);
        assert!(lenses.rows(FILE, text("two")).is_empty(), "still in flight");
        engine.release();
        assert!(eventually(|| lenses.rows(FILE, text("two")).len() == 1));
        assert_eq!(slots(&lenses), 1);
    }

    /// Edits typed while a resolution runs are coalesced: the worker resolves
    /// the one it started with, then only the newest text, never each edit.
    #[test]
    fn rapid_edits_resolve_twice() {
        let (lenses, engine, _rt) = lenses(Duration::from_millis(1));
        engine.gate();
        assert!(lenses.rows(FILE, text("edit 0")).is_empty());
        assert!(eventually(|| engine.calls() == 1), "the worker started");
        for i in 1..10 {
            assert!(lenses.rows(FILE, text(&format!("edit {i}"))).is_empty());
        }
        engine.release();
        assert!(eventually(|| lenses.rows(FILE, text("edit 9")).len() == 1));
        assert_eq!(engine.calls(), 2);
    }

    /// A resolution that panics releases its slot: the waiting request is
    /// woken with no rows (as for a failed resolution, not resolved again
    /// for the same text), and the next text gets a worker and its rows.
    #[test]
    fn a_panicking_resolution_releases_its_slot() {
        let wait = Duration::from_secs(5);
        let (lenses, engine, _rt) = lenses(wait);
        engine.panics.store(true, Ordering::SeqCst);
        let started = Instant::now();
        assert!(lenses.rows(FILE, text("one")).is_empty());
        assert!(
            started.elapsed() < wait,
            "the request waited out the whole wait"
        );
        engine.panics.store(false, Ordering::SeqCst);
        assert!(lenses.rows(FILE, text("one")).is_empty());
        assert_eq!(engine.calls(), 1, "the text that panicked ran again");
        assert_eq!(
            lenses.rows(FILE, text("two")).len(),
            1,
            "the slot stayed running"
        );
    }

    /// A request answered before its rows landed is owed a refresh, and a
    /// worker that panics mid-run still sends it: the client asks again and
    /// gets the stored answer, instead of keeping the stale rows until the
    /// next edit.
    #[test]
    fn a_panicking_resolution_still_sends_the_owed_refresh() {
        let (lenses, engine, _rt) = lenses(Duration::from_millis(10));
        engine.gate();
        assert!(
            lenses.rows(FILE, text("one")).is_empty(),
            "the wait ran out"
        );
        assert!(eventually(|| engine.calls() == 1), "the worker started");
        engine.panics.store(true, Ordering::SeqCst);
        engine.release();
        assert!(
            eventually(|| engine.refreshes.load(Ordering::SeqCst) == 1),
            "the owed refresh was never sent"
        );
        engine.panics.store(false, Ordering::SeqCst);
        assert!(
            lenses.rows(FILE, text("one")).is_empty(),
            "the panicked text's stored answer"
        );
        assert_eq!(engine.calls(), 1, "the text that panicked ran again");
        assert_eq!(engine.refreshes.load(Ordering::SeqCst), 1);
    }
}
