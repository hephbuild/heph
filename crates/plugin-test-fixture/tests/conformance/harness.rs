//! One scenario: a script for the fixture, what the plugin was sent, what heph
//! got, and the recorded file that both are compared with.

use crate::link::{Assets, Link, Load, Loaded};
use crate::recordings::{Recordings, UPDATE, text};
use anyhow::Context as _;
use hplugin::function::FunctionSlot;
use plugin_test_fixture::errors;
use plugin_test_fixture::script::GONE;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// How long something that must happen may take. Nothing recorded depends on
/// it: a scenario that waits this long fails.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// How often a wait looks again.
const LOOKS_EVERY: Duration = Duration::from_millis(2);

/// The test of `scenario` over `link`, in its own process. A scenario needs this
/// if it changes the state of the process, or needs a state that no other
/// scenario needs.
pub fn alone(link: &dyn Link, scenario: &str) -> anyhow::Result<tokio::process::Command> {
    let exe = std::env::current_exe().context("this test's own path")?;
    let mut test = tokio::process::Command::new(exe);
    test.arg(format!("{}::{scenario}", link.tests()))
        .args(["--exact", "--nocapture"])
        .env(NUMBER, link.number().to_string())
        .kill_on_drop(true);
    crate::every_op::is_to_tell(&mut test);
    Ok(test)
}

/// Set in a process of [`alone`]: the one protocol number to play the scenario at.
const NUMBER: &str = "HEPH_REFLECTOR_NUMBER";

/// The protocol numbers to play `scenario` at in this process, the newest one first.
pub fn numbers(scenario: &str) -> anyhow::Result<Vec<u32>> {
    match std::env::var(NUMBER) {
        Ok(one) => Ok(vec![one.parse().context(NUMBER)?]),
        Err(_) => Ok(Recordings::here()?.numbers(scenario)),
    }
}

/// The text of a panic on heph's side.
const PANICS: &str = "heph's own side panics";

/// Set in a process [`Scenario::apart`] started: the call to make there.
const CALL: &str = "HEPH_FIXTURE_CALL";

/// The call this process was started for.
pub fn apart() -> Option<String> {
    std::env::var(CALL).ok()
}

/// Writes what heph got from the call of [`apart`] to a file, which
/// [`Scenario::apart`] reads. The error of a task that panicked has the number
/// that tokio gave the task. That number changes, so it is written as `<n>`.
pub fn tell(got: anyhow::Result<Json>) -> anyhow::Result<()> {
    let got = got.unwrap_or_else(|e| json!({"error": errors::to_plain(&e)}));
    let mut got = got.to_string();
    if let Some((before, after)) = got.split_once(": task ") {
        let after = after.trim_start_matches(|c: char| c.is_ascii_digit());
        got = format!("{before}: task <n>{after}");
    }
    std::fs::write(std::env::temp_dir().join("got"), got).context("what heph got")
}

/// What heph saw, in the order it saw it.
#[derive(Clone, Default)]
pub struct Record(Arc<Mutex<Vec<Json>>>);

impl Record {
    pub fn push(&self, line: Json) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.push(line);
    }

    /// Records the result that heph got from `what`.
    pub fn got(&self, what: &str, result: anyhow::Result<Json>) {
        self.push(match result {
            Ok(v) => json!({"of": what, "ok": v}),
            Err(e) => json!({"of": what, "err": errors::to_plain(&e)}),
        });
    }

    /// The error that `says` describes, as heph's answer to `op`. This records it
    /// with the facts it carries, because not all of them reach the plugin.
    /// With `{"panic": …}`, heph's side panics instead.
    pub fn fails(&self, op: &str, says: &Json) -> anyhow::Error {
        let panics = says.get("panic").is_some();
        if panics {
            self.push(json!({"fails": "panic", "at": op}));
        }
        assert!(!panics, "{PANICS}");
        let error = errors::from_plain(says);
        self.push(json!({"fails": errors::facts(&error), "at": op}));
        error
    }

    /// The last line, for [`tell`].
    pub fn last(&self) -> Json {
        self.since(0).pop().unwrap_or_default()
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    fn since(&self, from: usize) -> Vec<Json> {
        let lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.iter().skip(from).cloned().collect()
    }

    fn truncate(&self, to: usize) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.truncate(to);
    }
}

/// The name of an object, and a check that tells whether anything still holds it.
type Lent = (String, Box<dyn Fn() -> bool + Send>);

/// A place in the journal, as the journal's length in bytes at that moment.
#[derive(Clone, Copy)]
pub struct Here(usize);

pub struct Scenario {
    name: &'static str,
    /// The protocol number of the link that the scenario loaded the plugin over.
    number: OnceLock<u32>,
    dir: hcore::fsutil::TempDir,
    /// Where the plugin finds the functions of every plugin, once a scenario seals
    /// it with a registry. The scenario holds the registry, as an engine does.
    pub functions: Arc<FunctionSlot>,
    /// What answers the plugin when it asks for its own files.
    pub assets: Option<Arc<dyn Assets>>,
    pub record: Record,
    lent: Vec<Lent>,
    /// The parts of the journal that repeat the first round.
    repeated: Vec<(Here, Here)>,
    /// See [`Scenario::may_say`].
    raced: Vec<Json>,
    /// What heph records for a round that ends before anything is sent to the
    /// plugin. [`Scenario::rounds`] ignores such a round.
    pub uncrossed: Option<Vec<Json>>,
    /// See [`Scenario::without_requests`].
    requests: bool,
}

impl Scenario {
    pub fn new(name: &'static str) -> anyhow::Result<Self> {
        let dir = hcore::fsutil::tempdir().context("tempdir")?;
        for sub in ["root", "home"] {
            std::fs::create_dir(dir.path().join(sub)).context("the scenario's directories")?;
        }
        Ok(Self {
            name,
            number: OnceLock::new(),
            dir,
            functions: FunctionSlot::new(),
            assets: None,
            record: Record::default(),
            lent: Vec::new(),
            repeated: Vec::new(),
            raced: Vec::new(),
            uncrossed: None,
            requests: true,
        })
    }

    /// A scenario whose recording leaves the requests out, because the scenario
    /// is about something else.
    pub fn without_requests(name: &'static str) -> anyhow::Result<Self> {
        let mut s = Self::new(name)?;
        s.requests = false;
        Ok(s)
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// Loads the fixture with `script` and with the plugin options in `more`. If the load fails, the
    /// plugin is gone when this returns.
    pub fn load(&self, link: &dyn Link, script: &Json, more: Json) -> anyhow::Result<Loaded> {
        let number = *self.number.get_or_init(|| link.number());
        anyhow::ensure!(number == link.number(), "a scenario is of one number");
        std::fs::write(self.path("script.json"), script.to_string()).context("the script")?;
        let mut options: BTreeMap<String, Json> = more
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, file) in [("script", "script.json"), ("journal", "journal")] {
            options.insert(key.to_owned(), json!(self.path(file)));
        }
        let before = self.alive()?;
        let loaded = link.load(Load {
            name: "fixture".to_owned(),
            root: self.path("root"),
            home: self.path("home"),
            options,
            functions: Arc::clone(&self.functions),
            assets: self.assets.clone(),
        });
        let waited = Instant::now();
        while loaded.is_err() && self.alive()? > before {
            self.patient(waited, "a plugin does not load, and part of it is alive")?;
            std::thread::sleep(LOOKS_EVERY);
        }
        loaded
    }

    /// How many plugins were created and are not gone, by the journal. The `Drop`s of a plugin's own
    /// types run on their own threads, and heph does not wait for them.
    fn alive(&self) -> anyhow::Result<usize> {
        let sent = self.sent_since(Here(0))?;
        let of = |at: &str| {
            let of = sent.iter().filter(|l| l["at"] == at);
            of.filter(|l| l.get("req").is_some()).count()
        };
        Ok(of("create").saturating_sub(of(GONE)))
    }

    pub fn got(&self, what: &str, result: anyhow::Result<Json>) {
        self.record.got(what, result);
    }

    /// Makes `call` of this scenario in its own process, because the call may end
    /// heph. The process plays the same scenario: there, [`apart`] returns the
    /// call, and [`tell`] reports what heph got. This records that result, or the
    /// signal that ended the process, and whether heph's side of the call
    /// panicked.
    pub async fn apart(&self, link: &dyn Link, call: &str) -> anyhow::Result<()> {
        let home = self.path(&format!("{call} apart"));
        std::fs::create_dir(&home).context("the process's directory")?;
        let mut test = alone(link, self.name)?;
        test.env(CALL, call).env("TMPDIR", &home);
        let ended = tokio::time::timeout(PATIENCE, test.output())
            .await
            .with_context(|| format!("{call} never ends"))??;
        let said = String::from_utf8_lossy(&ended.stderr);
        if said.contains(PANICS) {
            self.record.push(json!({"fails": "panic", "at": call}));
        }
        let got = match std::fs::read(home.join("got")) {
            Ok(got) => json!({"heph_got": serde_json::from_slice::<Json>(&got)?}),
            Err(_) => {
                let signal = ended.status.signal();
                let signal = signal.with_context(|| {
                    format!("{call} fails, and heph goes on to its end: {said}")
                })?;
                json!({"heph_is_killed_by_signal": signal})
            }
        };
        self.got(call, Ok(got));
        Ok(())
    }

    /// Notes that the plugin is given `object`. [`Self::check`] fails if anything
    /// still holds it once the plugin is closed.
    pub fn lend<T: ?Sized + Send + Sync + 'static>(&mut self, what: &str, object: &Arc<T>) {
        let weak = Arc::downgrade(object);
        let held = Box::new(move || weak.strong_count() > 0);
        self.lent.push((what.to_owned(), held));
    }

    /// Where the journal is now, for [`Self::sent_since`].
    pub fn here(&self) -> anyhow::Result<Here> {
        let len = self.path("journal").metadata().context("the journal")?;
        Ok(Here(usize::try_from(len.len()).context("its length")?))
    }

    /// The journal from `here` on.
    fn sent_since(&self, Here(from): Here) -> anyhow::Result<Vec<Json>> {
        let journal = std::fs::read_to_string(self.path("journal")).unwrap_or_default();
        // The plugin writes a line in one call, but this can read half a line.
        journal
            .get(from..)
            .context("the journal is shorter than it was")?
            .split_inclusive('\n')
            .filter(|l| l.ends_with('\n'))
            .map(|l| serde_json::from_str(l).context("reading the journal"))
            .collect()
    }

    /// Waits until the plugin says `what` in its journal, after `from`:
    /// `script::WAITING`, `GATE` or `DROPPED`, or a step's name.
    pub async fn says(&self, what: &str, from: Here) -> anyhow::Result<()> {
        let missing = format!("the plugin never says {what:?}");
        self.until(&missing, || {
            let sent = self.sent_since(from)?;
            Ok(sent.iter().any(|l| l.get(what).is_some()))
        })
        .await
    }

    /// Waits until the plugin has a line of the call `at` in its journal, after
    /// `from`.
    pub async fn says_at(&self, at: &str, from: Here) -> anyhow::Result<()> {
        let missing = format!("the plugin says nothing at {at:?}");
        self.until(&missing, || {
            Ok(self.sent_since(from)?.iter().any(|l| l["at"] == at))
        })
        .await
    }

    /// Waits until heph has recorded `text` at `place`, a JSON pointer:
    /// `/log/message` for a log line.
    pub async fn seen(&self, place: &str, text: &str) -> anyhow::Result<()> {
        let missing = format!("heph never has {text:?} at {place}");
        self.until(&missing, || {
            let mut lines = self.record.since(0).into_iter();
            Ok(lines.any(|l| l.pointer(place) == Some(&json!(text))))
        })
        .await
    }

    /// Lets every call at the `gate` of this name go on.
    pub fn open(&self, gate: &str) -> anyhow::Result<()> {
        std::fs::write(self.path("root").join(gate), "").context("opening a gate")
    }

    /// Waits until the plugin has written the line that waited for the open
    /// `gate`. If heph receives that line at all, it has it by then.
    pub async fn written(&self, gate: &str) -> anyhow::Result<()> {
        let written = plugin_test_fixture::script::written(&self.path("root").join(gate));
        let missing = format!("the plugin never writes its line after {gate:?}");
        self.until(&missing, || Ok(written.exists())).await
    }

    /// Closes a `gate` for later calls.
    pub fn shut(&self, gate: &str) -> anyhow::Result<()> {
        match std::fs::remove_file(self.path("root").join(gate)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("shutting a gate"),
            _ => Ok(()),
        }
    }

    /// Plays `round` once for each of `rounds`, which differ only in when
    /// things happen. Fails unless each round leaves the same lines as the first
    /// one, and records those lines once. Every call that a round makes must end
    /// before the round does.
    pub async fn rounds<R: Copy + std::fmt::Debug>(
        &mut self,
        rounds: &[R],
        round: impl AsyncFn(&Self, R) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut first = None;
        for &r in rounds {
            let (from, got_from) = (self.here()?, self.record.len());
            round(self, r).await.with_context(|| format!("{r:?}"))?;
            let left = (self.sent_since(from)?, self.record.since(got_from));
            if left.0.is_empty() && self.uncrossed.as_ref() == Some(&left.1) {
                self.record.truncate(got_from);
                continue;
            }
            let Some(first) = &first else {
                first = Some(left);
                continue;
            };
            anyhow::ensure!(
                *first == left,
                "{}: {r:?} differs from {:?}.\n--- first ---\n{first:#?}\n--- now ---\n{left:#?}",
                self.name,
                rounds.first(),
            );
            self.record.truncate(got_from);
            self.repeated.push((from, self.here()?));
        }
        Ok(())
    }

    /// Allows `line` in the plugin's journal, but does not require it: a race
    /// inside the interface decides whether the plugin writes it. The recording
    /// says once that the plugin may write the line, and leaves the line itself
    /// out.
    pub fn may_say(&mut self, line: Json) {
        if !self.raced.contains(&line) {
            self.record.push(json!({"plugin_may_say": line}));
            self.raced.push(line);
        }
    }

    /// The whole journal, without the rounds that repeat another, and without
    /// the lines of [`Self::may_say`].
    fn sent(&self) -> anyhow::Result<Vec<Json>> {
        let mut sent = Vec::new();
        let mut from = Here(0);
        for &(repeats, ends) in &self.repeated {
            let after = self.sent_since(repeats)?.len();
            let mut lines = self.sent_since(from)?;
            lines.truncate(lines.len().saturating_sub(after));
            sent.append(&mut lines);
            from = ends;
        }
        sent.append(&mut self.sent_since(from)?);
        sent.retain(|line| !self.raced.contains(line));
        Ok(sent)
    }

    /// Waits for `done`, up to [`PATIENCE`].
    async fn until(
        &self,
        what: &str,
        mut done: impl FnMut() -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        let waited = Instant::now();
        while !done()? {
            self.patient(waited, what)?;
            tokio::time::sleep(LOOKS_EVERY).await;
        }
        Ok(())
    }

    /// Fails with `what` if `waited` is [`PATIENCE`] or more ago.
    fn patient(&self, waited: Instant, what: &str) -> anyhow::Result<()> {
        anyhow::ensure!(waited.elapsed() < PATIENCE, "{}: {what}", self.name);
        Ok(())
    }

    /// Closes the plugin and compares both sides with the scenario's [`Recordings`]
    /// at this number. The path of the scenario's directory is written as `<dir>`.
    /// Fails if either side still holds an object of the other side. `loaded` is
    /// what holds the plugin: a [`Loaded`], or an engine that was given one.
    pub async fn check<T>(mut self, loaded: T) -> anyhow::Result<()> {
        drop((loaded, self.assets.take()));
        self.until("the plugin is closed, and part of it is alive", || {
            let ended = self.alive()? == 0;
            Ok(ended && self.sent()?.last().is_some_and(|l| l["at"] == GONE))
        })
        .await?;
        for (what, held) in &self.lent {
            let what = format!("the plugin is closed, and {what} is still held");
            self.until(&what, || Ok(!held())).await?;
        }
        let got =
            std::mem::take(&mut *self.record.0.lock().unwrap_or_else(PoisonError::into_inner));
        let mut sent = self.sent()?;
        if !self.requests {
            sent.retain(|line| line.get("req").is_none());
        }
        let mut now = text(&json!({"sent": sent, "got": got}));
        let real = self.dir.path().canonicalize().context("canonicalize")?;
        for dir in [real.as_path(), self.dir.path()] {
            now = now.replace(&*dir.to_string_lossy(), "<dir>");
        }
        let number = *self.number.get().context("nothing was loaded")?;
        let update = std::env::var_os(UPDATE).is_some();
        Recordings::here()?.hold(self.name, number, &now, update)
    }
}
