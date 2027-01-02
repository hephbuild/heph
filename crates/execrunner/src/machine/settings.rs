//! What an engine knows about its machine's CAs, and which bundle of them a place
//! gets. heph looks for them once, when the first command is about to start.

use super::attempts::Attempts;
use super::certs::{CertSet, Sha, read_source_or_skip};
use super::handoff::Handoff;
use super::inherit::Inherited;
use super::runner_json::RunnerJsonCheck;
use super::store::{OsCas, OsStore, SystemStore};
use super::table::{MAIN_CA_VAR, SYSTEM_BUNDLES};
use super::variables::CaVars;
use super::{OwnEnv, bundle, certs};
use crate::config::RunnerConfig;
use anyhow::Context as _;
use rustls_pki_types::CertificateDer;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// Its value is `off` or `on`. Without it heph decides ([`Mode::Auto`]).
pub const MODE_ENV: &str = "HEPH_ADDED_CAS";

/// How long heph waits for the machine's store, for files that variables name, or
/// for the write of a bundle.
const LIMIT: Duration = Duration::from_secs(5);

/// When runs get the bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Only on a machine that has something to add.
    Auto,
    /// Also when heph finds nothing to add.
    On,
    /// Never, because the user asked for that.
    Off,
    /// Never, because the engine has no config for this. The user did not ask for
    /// it, so no message may say so.
    Unset,
}

impl Mode {
    /// The mode that the value of [`MODE_ENV`] asks for.
    pub fn parse(value: Option<&OsStr>) -> anyhow::Result<Self> {
        match value.map(OsStr::to_str) {
            None | Some(Some("")) => Ok(Self::Auto),
            Some(Some("on")) => Ok(Self::On),
            Some(Some("off")) => Ok(Self::Off),
            Some(_) => anyhow::bail!(
                "{MODE_ENV} is {:?}: it can be `on` or `off`, or not set",
                value.unwrap_or_default()
            ),
        }
    }
}

/// Where an engine looks for CAs. The default is [`Mode::Unset`], so that a test
/// that does not ask for CAs runs the same on every machine.
#[derive(Clone)]
pub struct MachineConfig {
    pub mode: Mode,
    pub store: Arc<dyn OsStore>,
    /// heph's own environment.
    pub env: OwnEnv,
    pub inherited: Inherited,
}

impl MachineConfig {
    /// The config for this process: its environment and this machine's store.
    pub fn of_process(inherited: Inherited) -> anyhow::Result<Self> {
        Ok(Self {
            mode: Mode::parse(std::env::var_os(MODE_ENV).as_deref())?,
            store: Arc::new(SystemStore),
            env: std::env::vars_os().collect(),
            inherited,
        })
    }
}

impl Default for MachineConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Unset,
            store: Arc::new(SystemStore),
            env: OwnEnv::new(),
            inherited: Inherited::default(),
        }
    }
}

/// Leaves out `env`, which can hold secrets.
impl std::fmt::Debug for MachineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineConfig")
            .field("mode", &self.mode)
            .field("inherited", &self.inherited)
            .finish_non_exhaustive()
    }
}

impl PartialEq for MachineConfig {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode
            && Arc::ptr_eq(&self.store, &other.store)
            && self.env == other.env
            && self.inherited == other.inherited
    }
}

/// Why there is no bundle.
#[derive(Debug, Clone, PartialEq)]
pub enum Nothing {
    /// The machine has only the public CAs.
    ToAdd,
    /// [`Mode::Off`].
    Off,
    /// [`Mode::Unset`].
    Unset,
    /// heph could not find the CAs or could not write the bundle, for this reason.
    Failed(Arc<str>),
}

/// The CAs in the file that a variable names.
#[derive(Debug, Clone)]
struct CaFile {
    variable: String,
    path: PathBuf,
    /// Whether it is a system's own bundle, which adds nothing.
    system: bool,
    cas: CertSet,
}

impl CaFile {
    /// `root` is `/` outside tests.
    fn read(root: &Path, variable: String, path: PathBuf) -> Self {
        Self {
            cas: read_source_or_skip(&variable, &path).into_iter().collect(),
            system: is_the_systems(root, &path),
            variable,
            path,
        }
    }
}

/// The CAs that a runner's environment trusts already: those in the files that it
/// names ([`Machine::of_runner`]), and those that the runner answered with
/// ([`RunnerCas::and_pem`]).
#[derive(Debug, Clone, Default)]
pub struct RunnerCas {
    pub cas: CertSet,
    files: Vec<CaFile>,
    /// Those of [`RunnerCas::and_pem`].
    answered: CertSet,
}

impl RunnerCas {
    /// These, and the certificates in `pem`, which a runner answered with. Fails
    /// for a text that holds no certificate or is larger than a CA file may be.
    pub async fn and_pem(mut self, pem: Vec<u8>) -> anyhow::Result<Self> {
        if pem.is_empty() {
            return Ok(self);
        }
        anyhow::ensure!(
            pem.len() as u64 <= certs::MAX_SOURCE_BYTES,
            "the CA certificates are larger than {} MiB",
            certs::MAX_SOURCE_BYTES / (1024 * 1024)
        );
        let parsed = on_a_thread("read a runner's CA certificates", move || {
            Ok(certs::parse(&pem)?.into_iter().collect::<CertSet>())
        });
        let parsed = parsed
            .await
            .context("the CA certificates that the runner answered with")?;
        self.cas = self.cas.union(&parsed);
        self.answered = self.answered.union(&parsed);
        Ok(self)
    }
}

/// The CAs of this machine.
#[derive(Debug)]
struct MachineCas {
    /// Whether runs get a bundle.
    applies: bool,
    /// The public and the added CAs, without the denied ones.
    all: CertSet,
    store: OsCas,
    /// The file that heph's own environment names, if it has a CA.
    file: Option<CaFile>,
}

/// Where an added CA comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum CaSource {
    /// A [`Place`](super::store::Place) of the operating system, by its name.
    Store(String),
    /// The file that a variable of heph's own environment names.
    File { variable: String, path: PathBuf },
    /// The file that a variable of the runner names.
    RunnerFile { variable: String, path: PathBuf },
    /// The answer of the runner ([`RunnerCas::and_pem`]).
    Runner,
    /// The runner that heph itself runs in.
    OuterRunner,
}

/// A CA that is not one of the system's public ones.
#[derive(Debug, Clone, PartialEq)]
pub struct AddedCa {
    pub cert: CertificateDer<'static>,
    /// At least one.
    pub from: Vec<CaSource>,
}

impl AddedCa {
    /// The SHA-256 of the certificate, in hex.
    pub fn sha256(&self) -> String {
        certs::hex(&certs::sha256(&self.cert))
    }
}

/// What heph found, and where it looked: see [`Machine::found`].
#[derive(Debug, Clone)]
pub struct Found {
    pub added: Vec<AddedCa>,
    /// The operating system's places, whether they have an added CA or not.
    pub looked_in: Vec<String>,
}

/// Collects the sources of each CA.
#[derive(Default)]
struct Added(BTreeMap<Sha, AddedCa>);

impl Added {
    fn add(&mut self, cas: &CertSet, from: &CaSource) {
        for (sha, cert) in cas.iter() {
            let ca = self.0.entry(*sha).or_insert_with(|| AddedCa {
                cert: cert.clone(),
                from: Vec::new(),
            });
            ca.from.push(from.clone());
        }
    }
}

/// Finds the CAs for one engine, and writes the bundles for its runs.
pub struct Machine {
    cfg: MachineConfig,
    /// The variables that heph sets for a command that it starts itself. In a
    /// runner's environment, they name the files of the CAs that it trusts.
    vars: CaVars,
    dir: PathBuf,
    cas: Attempts<Arc<MachineCas>>,
    /// By the CAs of the runner.
    bundles: Mutex<HashMap<Sha, Arc<Attempts<PathBuf>>>>,
    runner_json: RunnerJsonCheck,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("cfg", &self.cfg)
            .field("vars", &self.vars)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Machine {
    /// `home` is heph's home, where the bundles go.
    pub fn new(cfg: MachineConfig, vars: CaVars, home: &Path) -> Self {
        Self {
            cfg,
            vars,
            dir: home.join(bundle::MACHINE_DIR),
            cas: Attempts::default(),
            bundles: Mutex::default(),
            runner_json: RunnerJsonCheck::default(),
        }
    }

    /// Refuse the config of the runner at `addr` if it names a bundle, and warn
    /// once if it holds a proxy. The config is in the keys of the runner's
    /// targets, and both differ between machines.
    pub fn check_runner_json(&self, addr: &str, cfg: &RunnerConfig) -> anyhow::Result<()> {
        self.runner_json.check(addr, cfg)
    }

    /// The CAs that `env`, the environment of a runner, trusts already. This reads
    /// the files, so call it once for each runner.
    pub async fn of_runner(&self, mut env: Vec<(OsString, OsString)>) -> anyhow::Result<RunnerCas> {
        env.retain(|(k, v)| !v.is_empty() && self.vars.contains(k));
        if env.is_empty() {
            return Ok(RunnerCas::default());
        }
        on_a_thread("read a runner's CA files", move || {
            let files = env.into_iter().map(|(name, path)| {
                let name = name.to_string_lossy().into_owned();
                CaFile::read(Path::new("/"), name, path.into())
            });
            let files: Vec<_> = files.collect();
            let all = files.iter();
            let cas = all.fold(CertSet::default(), |all, file| all.union(&file.cas));
            Ok(RunnerCas {
                cas,
                files,
                answered: CertSet::default(),
            })
        })
        .await
    }

    /// The CAs that `heph inspect network` shows: those of this machine and those
    /// of `runner`. [`Nothing::ToAdd`] is never the error.
    pub async fn found(&self, runner: &RunnerCas) -> Result<Found, Nothing> {
        let machine = self.look().await?;
        let store = &machine.store;
        let public = store.public.without(&store.added);
        // A file that a variable names often repeats the public list.
        let new = |cas: &CertSet| cas.without(&public).without(&store.denied);
        let mut added = Added::default();
        let mut placed = CertSet::default();
        for place in &store.looked_in {
            let cas = place.added.without(&store.denied);
            added.add(&cas, &CaSource::Store(place.name.clone()));
            placed = placed.union(&cas);
        }
        let unplaced = store.added.without(&store.denied).without(&placed);
        added.add(&unplaced, &CaSource::Store("the system".to_string()));
        // A system's own bundle can differ from the public list, for example on
        // macOS. Its CAs were not added.
        for file in machine.file.iter().filter(|f| !f.system) {
            let from = CaSource::File {
                variable: file.variable.clone(),
                path: file.path.clone(),
            };
            added.add(&new(&file.cas), &from);
        }
        added.add(&new(&self.cfg.inherited.runner), &CaSource::OuterRunner);
        for file in runner.files.iter().filter(|f| !f.system) {
            let from = CaSource::RunnerFile {
                variable: file.variable.clone(),
                path: file.path.clone(),
            };
            added.add(&new(&file.cas), &from);
        }
        added.add(&new(&runner.answered), &CaSource::Runner);
        Ok(Found {
            added: added.0.into_values().collect(),
            looked_in: store.looked_in.iter().map(|p| p.name.clone()).collect(),
        })
    }

    /// heph's own environment.
    pub fn own_env(&self) -> &OwnEnv {
        &self.cfg.env
    }

    /// The store of this machine.
    pub fn store(&self) -> Arc<dyn OsStore> {
        Arc::clone(&self.cfg.store)
    }

    /// What the command that opens a session gets, whose own environment is
    /// `declared`. The bundle also has the CAs in the files that `declared` names.
    ///
    /// The bundle replaces a declared value here, unlike for a target. Otherwise
    /// the command would not have this machine's CAs. The session's targets get
    /// the declared value back.
    ///
    /// After a failure the command gets no variable, but the agent still has to
    /// answer. A later look at this machine can succeed, and the session's
    /// targets then get its CAs. `None` if there is nothing to add.
    pub(crate) async fn launch(&self, declared: &BTreeMap<OsString, OsString>) -> Option<Handoff> {
        match self.launch_bundle(declared).await {
            Ok(handoff) => Some(handoff),
            Err(Nothing::Failed(_)) => Some(Handoff {
                bundle: self.dir.parent().unwrap_or(&self.dir).to_path_buf(),
                was: Vec::new(),
            }),
            Err(Nothing::ToAdd | Nothing::Off | Nothing::Unset) => None,
        }
    }

    async fn launch_bundle(
        &self,
        declared: &BTreeMap<OsString, OsString>,
    ) -> Result<Handoff, Nothing> {
        self.check().await?;
        let own = declared.iter().map(|(k, v)| (k.clone(), v.clone()));
        let runner = self.of_runner(own.collect()).await.map_err(|e| {
            warn_no_settings(&e);
            Nothing::Failed(format!("{e:#}").into())
        })?;
        let bundle = self.bundle(&runner.cas).await?;
        let was = |name: &str| (name.into(), declared.get(OsStr::new(name)).cloned());
        Ok(Handoff {
            was: self.vars.iter().map(was).collect(),
            bundle,
        })
    }

    /// The variables that can name the bundle.
    pub fn vars(&self) -> &CaVars {
        &self.vars
    }

    /// The folder of the bundles.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether this machine has CAs for its runs. Call this before you ask a
    /// runner for its CAs, because without any the runner need not start.
    ///
    /// Only the first call takes time. To cancel this or [`bundle`](Self::bundle),
    /// drop it. No partial file stays.
    pub async fn check(&self) -> Result<(), Nothing> {
        self.cas().await.map(drop)
    }

    async fn cas(&self) -> Result<Arc<MachineCas>, Nothing> {
        let machine = self.look().await?;
        machine.applies.then_some(machine).ok_or(Nothing::ToAdd)
    }

    /// The CAs of this machine, whether there is something to add or not.
    async fn look(&self) -> Result<Arc<MachineCas>, Nothing> {
        match self.cfg.mode {
            Mode::Off => return Err(Nothing::Off),
            Mode::Unset => return Err(Nothing::Unset),
            Mode::Auto | Mode::On => {}
        }
        let found = self.cas.get(|| async {
            let cfg = self.cfg.clone();
            let found = on_a_thread("find this machine's CAs", move || {
                find(&cfg, Path::new("/")).map(Arc::new)
            });
            found.await.inspect_err(warn_no_settings)
        });
        found.await.map_err(Nothing::Failed)
    }

    /// The path of the bundle for commands on this machine, in an environment that
    /// trusts the CAs `runner`. It has the public CAs, those added to this machine,
    /// and `runner`.
    pub async fn bundle(&self, runner: &CertSet) -> Result<PathBuf, Nothing> {
        let machine = self.cas().await?;
        let (bundle, first) = {
            let mut bundles = self.bundles.lock().unwrap_or_else(PoisonError::into_inner);
            // heph sweeps the folder once, with the first bundle.
            let first = bundles.is_empty();
            (Arc::clone(bundles.entry(*runner.id()).or_default()), first)
        };
        let written = bundle.get(|| async {
            // Only the CAs that the machine itself does not have count as a runner's.
            // Nobody can add a CA that the machine denies.
            let runner = runner
                .union(&self.cfg.inherited.runner)
                .without(&machine.all)
                .without(&machine.store.denied);
            let all = machine.all.union(&runner);
            let (own, vars, dir) = (self.cfg.env.clone(), self.vars.clone(), self.dir.clone());
            let written = on_a_thread("write the CA bundle", move || {
                let path = bundle::Bundle::new(&own, vars.iter(), all, runner).write(&dir)?;
                if first {
                    bundle::sweep(&dir, SystemTime::now());
                }
                Ok(path)
            });
            written.await.inspect_err(warn_no_settings)
        });
        written.await.map_err(Nothing::Failed)
    }
}

fn warn_no_settings(e: &anyhow::Error) {
    tracing::warn!(
        error = %format!("{e:#}"),
        "targets may run without the CAs added to this machine"
    );
}

/// Run `f`, which may hang, for at most [`LIMIT`].
///
/// `f` does not run on a blocking thread of the runtime. The runtime waits for
/// those when it ends, so it would hang too.
async fn on_a_thread<T: Send + 'static>(
    what: &'static str,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("heph-machine".to_string())
        .spawn(move || {
            // This fails after a cancel or the limit, when nobody waits any more.
            _ = tx.send(f());
        })
        .with_context(|| format!("{what}: start a thread"))?;
    match tokio::time::timeout(LIMIT, rx).await {
        Ok(Ok(result)) => result.context(what),
        Ok(Err(_)) => anyhow::bail!("{what}: it panicked"),
        Err(_) => anyhow::bail!("{what}: no answer within {} seconds", LIMIT.as_secs()),
    }
}

/// Whether the file at `path`, with links followed, is a system's own bundle.
fn is_the_systems(root: &Path, path: &Path) -> bool {
    path.canonicalize().is_ok_and(|path| {
        SYSTEM_BUNDLES
            .iter()
            .any(|f| root.join(f).canonicalize().is_ok_and(|f| f == path))
    })
}

/// The CAs of this machine. `root` is `/` outside tests.
fn find(cfg: &MachineConfig, root: &Path) -> anyhow::Result<MachineCas> {
    let store = cfg.store.read().context("read the system's CA store")?;

    let named = cfg.env.get(OsStr::new(MAIN_CA_VAR));
    let named = named.filter(|v| !v.is_empty()).map(PathBuf::from);
    let file = named.map(|path| CaFile::read(root, MAIN_CA_VAR.to_string(), path));
    let file = file.filter(|f| !f.cas.is_empty());
    let applies = cfg.mode == Mode::On
        || !store.added.is_empty()
        || !cfg.inherited.runner.is_empty()
        || file.as_ref().is_some_and(|f| !f.system);
    // The bundle replaces a tool's list, so it needs the public CAs. They come from
    // the system, or from the file of `MAIN_CA_VAR`, which is a whole list.
    anyhow::ensure!(
        !applies || !store.public.is_empty() || file.is_some(),
        "found CAs added to this machine, but not the public ones. Without those, a tool would \
         trust no public server"
    );
    let of_the_file = file.as_ref().map(|f| f.cas.clone()).unwrap_or_default();
    let all = store.public.union(&store.added).union(&of_the_file);
    let all = all.without(&store.denied);
    Ok(MachineCas {
        applies,
        all,
        store,
        file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::certs::read_source;
    use crate::machine::certs::tests::{der, pem};
    use crate::machine::store::Place;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn certificates_that_a_runner_answers_with_are_among_its_cas() {
        let key = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        let text = format!("{key}{}{}", pem(&der(1)), pem(&der(2)));
        let cas = RunnerCas::default().and_pem(text.into_bytes()).await;
        let cas = cas.expect("two certificates").cas;
        assert!(cas == [der(1), der(2)].into_iter().collect::<CertSet>());

        let none = RunnerCas::default().and_pem(Vec::new()).await;
        assert!(none.expect("no certificate").cas == CertSet::default());
        let large = vec![b'\n'; certs::MAX_SOURCE_BYTES as usize + 1];
        for (hostile, says) in [
            (large, "larger than 8 MiB"),
            (b"PATH=/x".to_vec(), "there is no certificate in it"),
        ] {
            let got = RunnerCas::default().and_pem(hostile).await;
            let e = format!("{:#}", got.map(drop).expect_err("refused"));
            assert!(e.contains(says), "{e}");
        }
    }

    const SSL: &str = "SSL_CERT_FILE";
    /// A variable that the config adds.
    const ADDED: &str = "ADDED_CERT_FILE";
    /// A variable that heph does not know.
    const UNKNOWN: &str = "SOME_TOOL_CERT_FILE";

    #[derive(Default)]
    struct Fake {
        cas: OsCas,
        reads: AtomicU32,
        fails: bool,
        hangs: bool,
    }

    impl OsStore for Fake {
        fn read(&self) -> anyhow::Result<OsCas> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!self.fails, "the store is broken");
            if self.hangs {
                std::thread::park();
            }
            Ok(self.cas.clone())
        }
    }

    fn set(certs: &[u8]) -> CertSet {
        certs.iter().map(|n| der(*n)).collect()
    }

    /// A store with the public CA 100.
    fn store(added: &[u8], denied: &[u8]) -> Fake {
        Fake {
            cas: OsCas {
                added: set(added),
                public: set(&[100]),
                denied: set(denied),
                looked_in: vec![Place {
                    name: "a folder".to_string(),
                    added: set(added),
                }],
            },
            ..Fake::default()
        }
    }

    struct World {
        home: tempfile::TempDir,
        machine: Machine,
    }

    /// heph on a machine with `store`, with the environment `own` and a config that
    /// adds [`ADDED`].
    fn world(store: Fake, own: &[(&str, &Path)]) -> World {
        world_of(MachineConfig {
            mode: Mode::Auto,
            store: Arc::new(store),
            env: own.iter().map(|(k, v)| (k.into(), v.into())).collect(),
            inherited: Inherited::default(),
        })
    }

    fn world_of(cfg: MachineConfig) -> World {
        let home = tempfile::tempdir().expect("tempdir");
        let machine = Machine::new(cfg, CaVars::new([ADDED.to_string()]), home.path());
        World { home, machine }
    }

    fn read(bundle: &Path) -> CertSet {
        let certs = read_source(bundle).expect("read the bundle");
        certs.into_iter().collect()
    }

    impl World {
        /// The CAs in the bundle for a runner with the CAs `runner`.
        async fn certs(&self, runner: &[u8]) -> CertSet {
            read(&self.machine.bundle(&set(runner)).await.expect("a bundle"))
        }

        fn no_folder(&self) {
            assert!(!self.home.path().join("machine").exists());
        }
    }

    /// A folder with the files `files`.
    fn files(files: &[(&str, String)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).expect("write");
        }
        dir
    }

    #[tokio::test]
    async fn a_bundle_has_the_public_the_added_and_the_runners_cas() {
        let dir = files(&[
            ("host.pem", pem(&der(7))),
            ("runner.pem", pem(&der(5))),
            ("added.pem", pem(&der(6))),
            ("other.pem", pem(&der(8))),
        ]);
        let path = |f: &str| dir.path().join(f);
        let world = world(store(&[1], &[]), &[(SSL, &path("host.pem"))]);
        assert_eq!(world.certs(&[]).await, set(&[1, 7, 100]));

        let os = |k: &str, v: &Path| (OsString::from(k), OsString::from(v));
        let runner = world.machine.of_runner(vec![
            os(SSL, &path("runner.pem")),
            os(ADDED, &path("added.pem")),
            os(UNKNOWN, &path("other.pem")),
            os("EMPTY", Path::new("")),
        ]);
        let runner = runner.await.expect("runner");
        assert_eq!(runner.cas, set(&[5, 6]));
        let bundle = world.machine.bundle(&runner.cas).await.expect("a bundle");
        assert_eq!(read(&bundle), set(&[1, 5, 6, 7, 100]));
    }

    /// Each added CA, by its number, with its sources.
    fn sources(found: Found) -> Vec<(CertificateDer<'static>, Vec<CaSource>)> {
        found.added.into_iter().map(|a| (a.cert, a.from)).collect()
    }

    #[tokio::test]
    async fn every_added_ca_is_found_with_all_its_sources() {
        let dir = files(&[
            ("host.pem", [1, 2, 9, 100].map(|n| pem(&der(n))).concat()),
            ("runner.pem", [3, 100].map(|n| pem(&der(n))).concat()),
        ]);
        let host = dir.path().join("host.pem");
        let runner = dir.path().join("runner.pem");
        let world = world(store(&[1], &[9]), &[(SSL, &host)]);
        let of_runner = world
            .machine
            .of_runner(vec![(SSL.into(), runner.clone().into())]);
        let of_runner = of_runner.await.expect("read the runner's files");
        // The public CA 100 and the denied CA 9 are not added, also in an answer.
        let answer = [3, 4, 9, 100].map(|n| pem(&der(n))).concat();
        let of_runner = of_runner.and_pem(answer.into_bytes()).await;
        let of_runner = of_runner.expect("read the runner's answer");
        let found = world.machine.found(&of_runner).await.expect("found");
        assert_eq!(found.looked_in, ["a folder"]);

        let folder = CaSource::Store("a folder".to_string());
        let variable = SSL.to_string();
        let file = CaSource::File {
            variable: variable.clone(),
            path: host,
        };
        let runners = CaSource::RunnerFile {
            variable,
            path: runner,
        };
        let mut want = vec![
            (der(1), vec![folder, file.clone()]),
            (der(2), vec![file]),
            (der(3), vec![runners, CaSource::Runner]),
            (der(4), vec![CaSource::Runner]),
        ];
        let mut got = sources(found);
        got.sort_by(|a, b| a.0.cmp(&b.0));
        want.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, want);
    }

    /// Without this, a variable that names the system's own bundle lists public CAs
    /// as added.
    #[tokio::test]
    async fn the_cas_of_the_systems_own_bundle_are_not_added() {
        let mut systems = SYSTEM_BUNDLES.iter().map(|f| Path::new("/").join(f));
        let Some(system) = systems.find(|f| f.is_file()) else {
            eprintln!("skipped: this machine has none of {SYSTEM_BUNDLES:?}");
            return;
        };
        let world = world(store(&[], &[]), &[(SSL, &system)]);
        let found = world.machine.found(&RunnerCas::default()).await;
        assert_eq!(sources(found.expect("found")), []);
    }

    #[tokio::test]
    async fn without_an_added_ca_the_places_are_still_known() {
        let world = world(store(&[], &[]), &[]);
        assert_eq!(world.machine.check().await, Err(Nothing::ToAdd));
        let found = world.machine.found(&RunnerCas::default()).await;
        let found = found.expect("found");
        assert!(found.added.is_empty());
        assert_eq!(found.looked_in, ["a folder"]);
    }

    #[tokio::test]
    async fn only_the_main_variable_names_cas_of_this_machine() {
        let dir = files(&[("corp.pem", pem(&der(7)))]);
        let corp = dir.path().join("corp.pem");
        let own = [(ADDED, corp.as_path()), (UNKNOWN, &corp)];
        let got = world(store(&[], &[]), &own).machine.check().await;
        assert_eq!(got, Err(Nothing::ToAdd));
        let got = world(store(&[1], &[]), &own).certs(&[]).await;
        assert_eq!(got, set(&[1, 100]));
    }

    #[tokio::test]
    async fn a_launch_gets_the_bundle_even_where_it_names_a_file() {
        let dir = files(&[("runner.pem", pem(&der(5)))]);
        let runner = dir.path().join("runner.pem").display().to_string();
        let world = world(store(&[1], &[]), &[]);
        let declared = BTreeMap::from([
            ("PATH".into(), "/bin".into()),
            (SSL.into(), runner.clone().into()),
        ]);
        let got = world.machine.launch(&declared).await.expect("a handoff");
        let was: [(OsString, Option<OsString>); 2] =
            [(SSL.into(), Some(runner.into())), (ADDED.into(), None)];
        assert_eq!(got.was, was);
        assert_eq!(read(&got.bundle), set(&[1, 5, 100]));
    }

    #[tokio::test]
    async fn a_launch_with_nothing_to_add_gets_nothing() {
        let dir = files(&[("runner.pem", pem(&der(5)))]);
        let runner = dir.path().join("runner.pem");
        let declared = BTreeMap::from([(SSL.into(), runner.into())]);
        let world = world(store(&[], &[]), &[]);
        assert_eq!(world.machine.launch(&declared).await, None);
    }

    /// Without a handoff the agent says nothing about its CAs, and no target of the
    /// session gets this machine's CAs, also after a later look succeeded.
    #[tokio::test]
    async fn a_launch_after_a_failure_still_asks_the_agent() {
        let mut broken = store(&[1], &[]);
        broken.fails = true;
        let world = world(broken, &[]);
        let got = world.machine.launch(&BTreeMap::new()).await;
        let expected = Handoff {
            bundle: world.home.path().to_path_buf(),
            was: Vec::new(),
        };
        assert_eq!(got, Some(expected));
    }

    #[tokio::test]
    async fn the_first_bundle_sweeps_the_folder() {
        let world = world(store(&[1], &[]), &[]);
        std::fs::create_dir(world.machine.dir()).expect("mkdir");
        let old = world.machine.dir().join(format!("{}.pem", "0".repeat(64)));
        std::fs::File::create(&old)
            .and_then(|f| f.set_modified(SystemTime::UNIX_EPOCH))
            .expect("write");
        world.certs(&[]).await;
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn a_ca_that_the_machine_denies_is_never_in_the_bundle() {
        let dir = files(&[("corp.pem", pem(&der(2)) + &pem(&der(3)))]);
        let corp = dir.path().join("corp.pem");
        let world = world(store(&[], &[3]), &[(SSL, &corp)]);
        assert_eq!(world.certs(&[]).await, set(&[2, 100]));
        assert_eq!(world.certs(&[3, 4]).await, set(&[2, 4, 100]));
    }

    #[tokio::test]
    async fn nothing_to_add_gives_no_bundle() {
        let dir = files(&[]);
        let missing = dir.path().join("missing.pem");
        let proxy = ("HTTPS_PROXY", Path::new("http://localhost:3128"));
        for own in [
            (SSL, Path::new("")),
            (SSL, Path::new("corp.pem")),
            (SSL, &missing),
            (SSL, dir.path()),
            proxy,
        ] {
            let world = world(store(&[], &[]), &[own]);
            let got = world.machine.bundle(&set(&[5])).await;
            assert_eq!(got, Err(Nothing::ToAdd), "{own:?}");
            world.no_folder();
        }
    }

    #[test]
    fn the_systems_own_bundle_adds_nothing_and_a_near_miss_does() {
        let root = tempfile::tempdir().expect("tempdir");
        let put = |file: &str| {
            let path = root.path().join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, pem(&der(9))).expect("write");
            path
        };
        let look = |added: &[u8], path: &Path| {
            let cfg = MachineConfig {
                mode: Mode::Auto,
                store: Arc::new(store(added, &[])),
                env: OwnEnv::from([(SSL.into(), path.into())]),
                ..MachineConfig::default()
            };
            let machine = find(&cfg, root.path()).expect("find");
            machine.applies.then_some(machine.all)
        };
        let system = put("etc/ssl/cert.pem");
        let suse = put("etc/ssl/ca-bundle.pem");
        let linked = root.path().join("linked.pem");
        std::os::unix::fs::symlink(&system, &linked).expect("link");
        for path in [&system, &suse, &linked] {
            assert_eq!(look(&[], path), None, "{path:?}");
            // If there is something else to add, the bundle has this file's CAs too.
            assert_eq!(look(&[1], path), Some(set(&[1, 9, 100])));
        }
        for near in [
            "etc/ssl/cert.pem.bak",
            "etc/ssl/certs/ca-certificates.crt2",
            "home/etc/ssl/cert.pem",
        ] {
            assert_eq!(look(&[], &put(near)), Some(set(&[9, 100])), "{near}");
        }
    }

    #[tokio::test]
    async fn a_list_without_the_public_cas_replaces_nothing() {
        let dir = files(&[("corp.pem", pem(&der(7)))]);
        let corp = dir.path().join("corp.pem");
        let look = async |own: &[(&str, &Path)]| {
            let mut only_added = store(&[1], &[]);
            only_added.cas.public = CertSet::default();
            world(only_added, own).machine.check().await
        };
        let got = look(&[]).await;
        assert!(matches!(got, Err(Nothing::Failed(_))), "{got:?}");
        assert_eq!(look(&[(SSL, &corp)]).await, Ok(()));
    }

    #[tokio::test]
    async fn the_mode_decides_before_the_store_does() {
        let mut cfg = MachineConfig {
            mode: Mode::On,
            store: Arc::new(store(&[], &[])),
            ..MachineConfig::default()
        };
        assert_eq!(world_of(cfg.clone()).certs(&[]).await, set(&[100]));

        let unread = Arc::new(store(&[1], &[]));
        cfg.store = unread.clone();
        for (mode, why) in [(Mode::Off, Nothing::Off), (Mode::Unset, Nothing::Unset)] {
            cfg.mode = mode;
            let got = world_of(cfg.clone()).machine.check().await;
            assert_eq!(got, Err(why), "{mode:?}");
        }
        assert_eq!(unread.reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_mode_with_a_typo_is_an_error() {
        let mode = |v: &str| Mode::parse(Some(OsStr::new(v)));
        assert_eq!(Mode::parse(None).expect("unset"), Mode::Auto);
        assert_eq!(mode("on").expect("on"), Mode::On);
        assert_eq!(mode("off").expect("off"), Mode::Off);
        for typo in ["of", "OFF", "0", "true"] {
            assert!(mode(typo).is_err(), "{typo}");
        }
    }

    #[tokio::test]
    async fn a_home_that_cannot_be_written_gives_a_reason() {
        let world = world(store(&[1], &[]), &[]);
        std::fs::write(world.home.path().join("machine"), "in the way").expect("write");
        let Err(Nothing::Failed(why)) = world.machine.bundle(&CertSet::default()).await else {
            panic!("a bundle");
        };
        assert!(why.contains("write the CA bundle"), "{why}");
    }

    #[tokio::test]
    async fn a_failure_is_tried_once_more_and_never_again() {
        let broken = Arc::new(Fake {
            fails: true,
            ..Fake::default()
        });
        let world = world_of(MachineConfig {
            mode: Mode::Auto,
            store: broken.clone(),
            ..MachineConfig::default()
        });
        for _ in 0..5 {
            assert!(matches!(
                world.machine.check().await,
                Err(Nothing::Failed(_))
            ));
        }
        assert_eq!(broken.reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_store_that_hangs_holds_nobody_who_was_cancelled() {
        let hangs = Fake {
            hangs: true,
            ..Fake::default()
        };
        let world = world(hangs, &[]);
        tokio::time::timeout(Duration::from_millis(50), world.machine.check())
            .await
            .expect_err("it hangs");
        world.no_folder();
    }

    /// The CAs of a runner are in no other bundle. Its targets share one bundle.
    #[tokio::test]
    async fn each_runner_has_its_own_bundle() {
        let world = world(store(&[1], &[]), &[]);
        let one = world.machine.bundle(&set(&[5])).await.expect("a bundle");
        assert_eq!(read(&one), set(&[1, 5, 100]));
        assert_eq!(world.certs(&[6]).await, set(&[1, 6, 100]));

        // heph checks the file once, not once per target, so it does not see that
        // the file is gone.
        std::fs::remove_file(&one).expect("remove");
        assert_eq!(world.machine.bundle(&set(&[5])).await, Ok(one.clone()));
        assert!(!one.exists());
    }

    /// Without this, heph inside a target would lose the CAs of the outer runner.
    #[tokio::test]
    async fn an_inherited_runner_ca_is_in_the_bundle() {
        let mut cfg = MachineConfig {
            mode: Mode::Auto,
            store: Arc::new(store(&[], &[])),
            ..MachineConfig::default()
        };
        cfg.inherited.runner = set(&[5]);
        assert_eq!(world_of(cfg).certs(&[]).await, set(&[5, 100]));
    }
}
