//! What an engine knows about its machine's CAs, and which of them a command gets.
//! heph looks for them once, when the first command is about to start.

use super::attempts::Attempts;
use super::certs::{CertSet, NamedFile, Sha, read_named, read_source_or_skip};
use super::handoff::Handoff;
use super::inherit::Inherited;
use super::runner_json::RunnerJsonCheck;
use super::store::{OsCas, OsStore, SystemStore};
use super::table::{MAIN_CA_VAR, SYSTEM_BUNDLES};
use super::variables::CaVars;
use super::{OwnEnv, bundle};
use crate::config::RunnerConfig;
use anyhow::Context as _;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// Its value is `off` or `on`. Without it heph decides ([`Mode::Auto`]).
pub const MODE_ENV: &str = "HEPH_ADDED_CAS";

/// How long heph waits for the machine's store, for files that variables name, or
/// for the write of a bundle.
const LIMIT: Duration = Duration::from_secs(5);

/// When commands get the bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Only on a machine that has something to add.
    Auto,
    /// Also when heph finds nothing to add.
    On,
    Off,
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

/// Where an engine looks for CAs. The default is off, so that a test that does not
/// ask for them runs the same on every machine.
#[derive(Clone)]
pub struct MachineConfig {
    pub mode: Mode,
    pub store: Arc<dyn OsStore>,
    /// The variables that commands get.
    pub ca_vars: CaVars,
    /// heph's own environment.
    pub env: OwnEnv,
    pub inherited: Inherited,
}

impl MachineConfig {
    /// The config for this process: its environment and this machine's store.
    pub fn of_process(ca_vars: CaVars, inherited: Inherited) -> anyhow::Result<Self> {
        Ok(Self {
            mode: Mode::parse(std::env::var_os(MODE_ENV).as_deref())?,
            store: Arc::new(SystemStore),
            ca_vars,
            env: std::env::vars_os().collect(),
            inherited,
        })
    }
}

impl Default for MachineConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            store: Arc::new(SystemStore),
            ca_vars: CaVars::default(),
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
            .field("ca_vars", &self.ca_vars)
            .field("inherited", &self.inherited)
            .finish_non_exhaustive()
    }
}

impl PartialEq for MachineConfig {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode
            && Arc::ptr_eq(&self.store, &other.store)
            && self.ca_vars == other.ca_vars
            && self.env == other.env
            && self.inherited == other.inherited
    }
}

/// Why a command does not get the bundle.
#[derive(Debug, Clone, PartialEq)]
pub enum Nothing {
    /// The machine has only the public CAs.
    ToAdd,
    Off,
    /// heph could not find the CAs or could not write the bundle, for this reason.
    Failed(Arc<str>),
}

/// What a command got.
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    pub bundle: PathBuf,
    /// The [`CaVars`] whose value the target or a credential decided.
    pub overridden: Vec<String>,
}

/// The CAs of a machine that has some to add.
#[derive(Debug, Clone)]
struct MachineCas {
    /// The public and the added CAs, without the denied ones.
    all: CertSet,
    denied: CertSet,
}

/// The variables of a command that have the same value as in heph's environment
/// and name CAs, with the CAs in their files.
type Copied = BTreeMap<String, CertSet>;

/// Which bundle a command gets: by its runner's CAs and the names in [`Copied`].
/// The names are enough, because heph's own values are the same for the whole
/// process.
type BundleKey = (Sha, Vec<String>);

/// Finds the CAs for one engine, and gives them to its commands.
pub struct Machine {
    cfg: MachineConfig,
    dir: PathBuf,
    /// `None` when there is nothing to add.
    cas: Attempts<Option<Machine>>,
    bundles: Mutex<HashMap<BundleKey, Arc<Attempts<PathBuf>>>>,
    /// The files that heph's own variables name. heph reads each one once.
    files: Mutex<HashMap<OsString, Arc<Attempts<NamedFile>>>>,
    runner_json: RunnerJsonCheck,
}

/// The CAs that a runner's environment names ([`Machine::of_runner`]).
#[derive(Clone, Default)]
pub struct RunnerCas {
    /// The CAs in the files that its [`CaVars`] name.
    cas: CertSet,
    /// Its other variables that have the same value as in heph's environment.
    copied: Vec<(OsString, OsString)>,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("cfg", &self.cfg)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Machine {
    /// `home` is heph's home, where the bundles go.
    pub fn new(cfg: MachineConfig, home: &Path) -> Self {
        Self {
            cfg,
            dir: home.join(bundle::MACHINE_DIR),
            cas: Attempts::default(),
            bundles: Mutex::default(),
            files: Mutex::default(),
            runner_json: RunnerJsonCheck::default(),
        }
    }

    /// Refuse the config of the runner at `addr` if it names a bundle, and warn
    /// once if it holds a proxy. The config is in the keys of the runner's
    /// targets, and both differ between machines.
    pub fn check_runner_json(&self, addr: &str, cfg: &RunnerConfig) -> anyhow::Result<()> {
        self.runner_json.check(addr, cfg)
    }

    /// The CAs that `env` names, which a runner adds to the environment of its
    /// targets. This reads the files, so call it once for each runner.
    pub async fn of_runner(&self, env: Vec<(OsString, OsString)>) -> anyhow::Result<RunnerCas> {
        let (known, mut copied): (Vec<_>, Vec<_>) = env
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .partition(|(k, _)| self.cfg.ca_vars.contains(k));
        copied.retain(|(k, v)| self.cfg.env.get(k) == Some(v) && Path::new(v).is_absolute());
        if known.is_empty() {
            return Ok(RunnerCas {
                cas: CertSet::default(),
                copied,
            });
        }
        let cas = on_a_thread("read a runner's CA files", move || {
            let files = known.iter();
            Ok(files
                .flat_map(|(k, v)| read_source_or_skip(&k.to_string_lossy(), Path::new(v)))
                .collect())
        });
        let cas = cas.await?;
        Ok(RunnerCas { cas, copied })
    }

    /// [`apply`](Self::apply) for a command under a runner with the CAs `runner`.
    ///
    /// Some tools prefer a variable that only the runner sets over those that
    /// heph sets. If the runner copied it from heph's environment and the target
    /// does not set it, the target gets it too, with the bundle as its value.
    pub async fn apply_under(
        &self,
        env: &mut Vec<(OsString, OsString)>,
        runner: &RunnerCas,
        stays: &BTreeSet<String>,
    ) -> Result<Applied, Nothing> {
        let of_the_target = env.len();
        for (name, value) in &runner.copied {
            if !env.iter().any(|(k, _)| k == name) {
                env.push((name.clone(), value.clone()));
            }
        }
        let applied = self.apply(env, &runner.cas, stays).await;
        // Take out the copied variables that do not name the bundle now. The
        // runner sets those itself.
        let bundle = applied.as_ref().ok().map(|a| a.bundle.as_os_str());
        let mut at = 0;
        env.retain(|(_, value)| {
            at += 1;
            at <= of_the_target || Some(value.as_os_str()) == bundle
        });
        applied
    }

    /// The bundle for the command that opens a session, whose own environment is
    /// `declared`. The bundle also has the CAs in the files that `declared` names.
    ///
    /// The bundle replaces a declared value here, unlike for a target. Otherwise
    /// the command would not have this machine's CAs. The session's targets get
    /// the declared value back.
    ///
    /// After a failure the command gets no variable, but the agent still has to
    /// answer. A later look at this machine can succeed, and the session's
    /// targets then get its CAs. `None` if there is nothing to add.
    pub(crate) async fn launch(&self, declared: &BTreeMap<String, String>) -> Option<Handoff> {
        match self.launch_bundle(declared).await {
            Ok(handoff) => Some(handoff),
            Err(Nothing::Failed(_)) => Some(Handoff {
                bundle: self.dir.parent().unwrap_or(&self.dir).to_path_buf(),
                was: Vec::new(),
            }),
            Err(Nothing::ToAdd | Nothing::Off) => None,
        }
    }

    async fn launch_bundle(&self, declared: &BTreeMap<String, String>) -> Result<Handoff, Nothing> {
        self.check().await?;
        let own = declared.iter().map(|(k, v)| (k.into(), v.into()));
        let runner = self.of_runner(own.clone().collect()).await.map_err(|e| {
            warn_no_settings(&e);
            Nothing::Failed(format!("{e:#}").into())
        })?;
        let mut env: Vec<(OsString, OsString)> = own
            .filter(|(k, _): &(OsString, _)| !self.cfg.ca_vars.contains(k))
            .collect();
        let applied = self.apply(&mut env, &runner.cas, &BTreeSet::new()).await?;
        let given = env.into_iter().filter(|(_, v)| *v == applied.bundle);
        let was = given.map(|(name, _)| {
            let was = name.to_str().and_then(|name| declared.get(name));
            (name, was.map(OsString::from))
        });
        Ok(Handoff {
            was: was.collect(),
            bundle: applied.bundle,
        })
    }

    /// The folder of the bundles.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether this machine has CAs for its commands. Call this before you ask a
    /// runner for its CAs, because without any the runner need not start.
    ///
    /// Only the first call takes time. To cancel this or [`apply`](Self::apply),
    /// drop it. No partial file stays.
    pub async fn check(&self) -> Result<(), Nothing> {
        self.cas().await.map(drop)
    }

    /// Point the CA variables of a command at the bundle. On an error `env` stays
    /// as it is.
    ///
    /// `env` is the target's environment before its runner adds anything, so the
    /// bundle replaces the runner's own values. `runner` has the CAs that only
    /// this runner trusts. `stays` names the variables that the target or a
    /// credential sets.
    ///
    /// - The value of a variable in `stays` stays, also if heph has the same one.
    /// - Any other variable with the same value as in heph's environment is a copy
    ///   of it. If it names a list of CAs, it gets the bundle, and the bundle gets
    ///   those CAs. If heph cannot read its file, or finds no CA in it, the
    ///   variable keeps its value and does not count as the target's own.
    /// - Any other value is the target's own and stays. A target that declares
    ///   [`MAIN_CA_VAR`] has chosen its list, so heph adds no variable.
    pub async fn apply(
        &self,
        env: &mut Vec<(OsString, OsString)>,
        runner: &CertSet,
        stays: &BTreeSet<String>,
    ) -> Result<Applied, Nothing> {
        let machine = self.cas().await?;
        let (copied, without_cas) = self.copied(env, stays).await;
        let bundle = self.bundle(&machine, runner, &copied).await?;

        let ca_vars = &self.cfg.ca_vars;
        let overridden: Vec<String> = ca_vars
            .iter()
            .filter(|name| !copied.contains_key(*name) && !without_cas.contains(*name))
            .filter(|name| env.iter().any(|(k, _)| k == name))
            .map(str::to_string)
            .collect();
        for (_, value) in env
            .iter_mut()
            .filter(|(k, _)| k.to_str().is_some_and(|k| copied.contains_key(k)))
        {
            *value = bundle.clone().into_os_string();
        }
        let chose_its_list = overridden.iter().any(|name| name == MAIN_CA_VAR);
        for name in ca_vars.iter().filter(|_| !chose_its_list) {
            if !env.iter().any(|(k, _)| k == name) {
                env.push((name.into(), bundle.clone().into_os_string()));
            }
        }
        Ok(Applied { bundle, overridden })
    }

    async fn cas(&self) -> Result<Machine, Nothing> {
        if self.cfg.mode == Mode::Off {
            return Err(Nothing::Off);
        }
        let found = self.cas.get(|| async {
            let cfg = self.cfg.clone();
            let found = on_a_thread("find this machine's CAs", move || {
                find(&cfg, Path::new("/"))
            });
            found.await.inspect_err(warn_no_settings)
        });
        match found.await {
            Ok(Some(machine)) => Ok(machine),
            Ok(None) => Err(Nothing::ToAdd),
            Err(why) => Err(Nothing::Failed(why)),
        }
    }

    /// The variables of `env` that name a list of CAs, have the same value as in
    /// heph's environment, and are not in `stays`.
    ///
    /// The second result names the copies that give no CAs: heph could not read
    /// the file, or one of the [`CaVars`] names a file without any.
    async fn copied(
        &self,
        env: &[(OsString, OsString)],
        stays: &BTreeSet<String>,
    ) -> (Copied, BTreeSet<String>) {
        let same = env
            .iter()
            .filter(|(k, v)| self.cfg.env.get(k) == Some(v) && Path::new(v).is_absolute())
            .filter_map(|(k, v)| Some((k.to_str()?, v)))
            .filter(|(k, _)| bundle::is_plain_name(k) && !stays.contains(*k));
        // Together, so that files on a disk that hangs cost one limit and not one
        // limit each.
        let read: Vec<_> = same
            .map(|(name, value)| async move { (name, self.named_file(value).await) })
            .collect();
        let (mut copied, mut without_cas) = (Copied::new(), BTreeSet::new());
        for (name, file) in futures::future::join_all(read).await {
            let Ok(file) = file else {
                without_cas.insert(name.to_string());
                continue;
            };
            // The name of a known variable says that its file lists CAs.
            let known = self.cfg.ca_vars.contains(name);
            if file.is_ca_list || (known && !file.certs.is_empty()) {
                copied.insert(name.to_string(), file.certs);
            } else if known {
                without_cas.insert(name.to_string());
            }
        }
        (copied, without_cas)
    }

    /// What is in the file at `path`, which a variable of heph's own names.
    async fn named_file(&self, path: &OsStr) -> Result<NamedFile, Arc<str>> {
        let file = {
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            match files.get(path) {
                Some(file) => Arc::clone(file),
                None => Arc::clone(files.entry(path.to_owned()).or_default()),
            }
        };
        let read = file.get(|| async {
            let path = PathBuf::from(path);
            let read = on_a_thread("read a file that a variable names", move || {
                read_named(&path).with_context(|| format!("read {}", path.display()))
            });
            read.await.inspect_err(warn_no_settings)
        });
        read.await
    }

    /// The path of the bundle for a command that has the variables `copied`, under
    /// a runner with the CAs `runner`.
    async fn bundle(
        &self,
        machine: &Machine,
        runner: &CertSet,
        copied: &Copied,
    ) -> Result<PathBuf, Nothing> {
        let key = (*runner.id(), copied.keys().cloned().collect());
        let (bundle, first) = {
            let mut bundles = self.bundles.lock().unwrap_or_else(PoisonError::into_inner);
            // heph sweeps the folder once, with the first bundle.
            let first = bundles.is_empty();
            (Arc::clone(bundles.entry(key).or_default()), first)
        };
        let written = bundle.get(|| async {
            let machine = machine.clone();
            // Only the CAs that the machine itself does not have count as a runner's.
            // Nobody can add a CA that the machine denies.
            let runner = runner
                .union(&self.cfg.inherited.runner)
                .without(&machine.all)
                .without(&machine.denied);
            let (own, dir) = (self.cfg.env.clone(), self.dir.clone());
            let (ca_vars, copied) = (self.cfg.ca_vars.clone(), copied.clone());
            let written = on_a_thread("write the CA bundle", move || {
                let all = copied
                    .values()
                    .fold(machine.all.union(&runner), |all, file| all.union(file))
                    .without(&machine.denied);
                let names = ca_vars.iter().chain(copied.keys().map(String::as_str));
                let path = bundle::Bundle::new(&own, names, all, runner).write(&dir)?;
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

/// The CAs of this machine, or `None` when they are only the public ones.
/// `root` is `/` outside tests.
fn find(cfg: &MachineConfig, root: &Path) -> anyhow::Result<Option<Machine>> {
    let OsCas {
        added,
        public,
        denied,
    } = cfg.store.read().context("read the system's CA store")?;

    let mut something =
        cfg.mode == Mode::On || !added.is_empty() || !cfg.inherited.runner.is_empty();
    // The bundle replaces a tool's list, so it needs the public CAs. They come from
    // the system, or from the file of `MAIN_CA_VAR`, which is a whole list. The file
    // of another variable can hold only the CAs that a tool adds to its list.
    let mut complete = !public.is_empty();
    let mut files: HashMap<&OsStr, CertSet> = HashMap::new();
    for name in cfg.ca_vars.iter() {
        let value = cfg.env.get(OsStr::new(name));
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            continue;
        };
        let path = Path::new(value);
        let certs = files
            .entry(value)
            .or_insert_with(|| read_source_or_skip(name, path).into_iter().collect());
        if certs.is_empty() {
            continue;
        }
        complete |= name == MAIN_CA_VAR;
        something |= !is_the_systems(root, path);
    }
    if !something {
        return Ok(None);
    }
    anyhow::ensure!(
        complete,
        "found CAs added to this machine, but not the public ones. Without those, a tool would \
         trust no public server"
    );
    let all = files
        .values()
        .fold(public.union(&added), |all, file| all.union(file))
        .without(&denied);
    Ok(Some(Machine { all, denied }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::certs::read_source;
    use crate::machine::certs::tests::{der, leaf, pem};
    use std::sync::atomic::{AtomicU32, Ordering};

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
        let cfg = MachineConfig {
            mode: Mode::Auto,
            store: Arc::new(store),
            ca_vars: CaVars::new([ADDED.to_string()]),
            env: own.iter().map(|(k, v)| (k.into(), v.into())).collect(),
            inherited: Inherited::default(),
        };
        world_of(cfg)
    }

    fn world_of(cfg: MachineConfig) -> World {
        let home = tempfile::tempdir().expect("tempdir");
        let machine = Machine::new(cfg, home.path());
        World { home, machine }
    }

    struct Got {
        env: BTreeMap<String, String>,
        bundle: String,
        certs: CertSet,
        overridden: Vec<String>,
    }

    impl World {
        async fn run(&self, env: &[(&str, &str)], runner: &[u8], stays: &[&str]) -> Got {
            let mut env = env.iter().map(|(k, v)| (k.into(), v.into())).collect();
            let stays = stays.iter().map(|p| p.to_string()).collect();
            let applied = self.machine.apply(&mut env, &set(runner), &stays).await;
            let applied = applied.expect("applied");
            let count = env.len();
            let env: BTreeMap<_, _> = env
                .into_iter()
                .map(|(k, v)| (k.into_string().expect("k"), v.into_string().expect("v")))
                .collect();
            assert_eq!(env.len(), count, "a variable is set twice");
            let certs = read_source(&applied.bundle).expect("read the bundle");
            Got {
                env,
                certs: certs.into_iter().collect(),
                bundle: applied.bundle.to_str().expect("utf-8").to_string(),
                overridden: applied.overridden,
            }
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
    async fn a_plain_target_gets_every_variable_and_keeps_the_rest() {
        let got = world(store(&[1], &[]), &[])
            .run(&[("PATH", "/bin")], &[], &[])
            .await;
        assert_eq!(got.certs, set(&[1, 100]));
        let (bundle, path) = (got.bundle, "/bin".to_string());
        let expected = [(SSL, bundle.clone()), (ADDED, bundle), ("PATH", path)];
        let expected = expected.map(|(k, v)| (k.to_string(), v));
        assert_eq!(got.env, expected.into());
        assert!(got.overridden.is_empty());
    }

    #[tokio::test]
    async fn without_config_a_target_gets_one_variable() {
        let cfg = MachineConfig {
            mode: Mode::Auto,
            store: Arc::new(store(&[1], &[])),
            ..MachineConfig::default()
        };
        let got = world_of(cfg).run(&[], &[], &[]).await;
        assert_eq!(got.env, [(SSL.to_string(), got.bundle)].into());
    }

    #[tokio::test]
    async fn a_target_that_declares_its_list_gets_no_other() {
        let got = world(store(&[1], &[]), &[])
            .run(&[(SSL, "/mine")], &[], &[])
            .await;
        assert_eq!(got.overridden, [SSL]);
        assert_eq!(got.env, [(SSL.to_string(), "/mine".to_string())].into());
    }

    /// The bundle has the runner's CAs. A variable that the runner copied from
    /// heph names the bundle, and the target gets no other variable of the runner.
    #[tokio::test]
    async fn a_runners_cas_join_and_the_rest_stays_its_own() {
        let dir = files(&[
            ("host.pem", pem(&der(7))),
            ("runner.pem", pem(&der(5))),
            ("notes", "no certificate".to_string()),
        ]);
        let path = |f: &str| dir.path().join(f);
        let world = world(
            store(&[1], &[]),
            &[(UNKNOWN, &path("host.pem")), ("NOTES", &path("notes"))],
        );
        let os = |k: &str, v: &Path| (OsString::from(k), OsString::from(v));
        let runner = world.machine.of_runner(vec![
            os(SSL, &path("runner.pem")),
            os(UNKNOWN, &path("host.pem")),
            os("NOTES", &path("notes")),
            os("ITS_OWN", &path("runner.pem")),
        ]);
        let runner = runner.await.expect("runner");
        let none = BTreeSet::new();

        let mut env = vec![os("A", Path::new("1"))];
        let got = world.machine.apply_under(&mut env, &runner, &none).await;
        let bundle = got.expect("applied").bundle;
        let names: BTreeSet<_> = env.iter().filter_map(|(k, _)| k.to_str()).collect();
        assert_eq!(names, ["A", SSL, ADDED, UNKNOWN].into());
        assert!(env.iter().all(|(k, v)| k == "A" || v == bundle.as_os_str()));
        let certs: CertSet = read_source(&bundle).expect("read").into_iter().collect();
        assert_eq!(certs, set(&[1, 5, 7, 100]));

        // The target's own value stays. Another runner does not get these CAs.
        let mut env = vec![os(UNKNOWN, Path::new("/mine"))];
        let another = RunnerCas::default();
        let got = world.machine.apply_under(&mut env, &another, &none).await;
        let other = got.expect("applied").bundle;
        assert_eq!(env.first(), Some(&os(UNKNOWN, Path::new("/mine"))));
        let certs: CertSet = read_source(&other).expect("read").into_iter().collect();
        assert!(!certs.iter().any(|c| set(&[5]).contains(c.0)));
    }

    #[tokio::test]
    async fn a_launch_gets_the_bundle_even_where_it_names_a_file() {
        let dir = files(&[("host.pem", pem(&der(7))), ("runner.pem", pem(&der(5)))]);
        let text = |f: &str| dir.path().join(f).to_str().expect("utf-8").to_string();
        let world = world(store(&[1], &[]), &[(UNKNOWN, &dir.path().join("host.pem"))]);
        let declared = BTreeMap::from([
            ("PATH".to_string(), "/bin".to_string()),
            (SSL.to_string(), text("runner.pem")),
            (UNKNOWN.to_string(), text("host.pem")),
        ]);
        let got = world.machine.launch(&declared).await.expect("a handoff");
        let was: BTreeMap<_, _> = got.was.into_iter().collect();
        let expected: BTreeMap<OsString, Option<OsString>> = BTreeMap::from([
            (SSL.into(), Some(text("runner.pem").into())),
            (ADDED.into(), None),
            (UNKNOWN.into(), Some(text("host.pem").into())),
        ]);
        assert_eq!(was, expected);
        let certs: CertSet = read_source(&got.bundle)
            .expect("read")
            .into_iter()
            .collect();
        assert_eq!(certs, set(&[1, 5, 7, 100]));
    }

    #[tokio::test]
    async fn a_launch_with_nothing_to_add_gets_nothing() {
        let dir = files(&[("runner.pem", pem(&der(5)))]);
        let runner = dir.path().join("runner.pem").display().to_string();
        let declared = BTreeMap::from([(SSL.to_string(), runner)]);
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
    async fn a_failure_leaves_nothing_of_the_runner_behind() {
        let dir = files(&[("host.pem", pem(&der(7)))]);
        let host = dir.path().join("host.pem");
        let mut broken = store(&[1], &[]);
        broken.fails = true;
        let world = world(broken, &[(UNKNOWN, &host)]);
        let copied = vec![(OsString::from(UNKNOWN), host.into_os_string())];
        let runner = world.machine.of_runner(copied).await.expect("runner");
        let (mut env, none) = (Vec::new(), BTreeSet::new());
        let got = world.machine.apply_under(&mut env, &runner, &none).await;
        assert!(matches!(got, Err(Nothing::Failed(_))));
        assert!(env.is_empty(), "{env:?}");
    }

    #[tokio::test]
    async fn a_target_that_declares_one_tools_list_gets_the_others() {
        let got = world(store(&[1], &[]), &[])
            .run(&[(ADDED, "/mine")], &[], &[])
            .await;
        assert_eq!(got.overridden, [ADDED]);
        assert_eq!(got.env[ADDED], "/mine");
        assert_eq!(got.env[SSL], got.bundle);
    }

    #[tokio::test]
    async fn a_copy_of_hephs_own_value_gets_the_bundle_whatever_its_name() {
        let dir = files(&[
            ("public.pem", pem(&der(7))),
            ("client.pem", pem(&leaf(8))),
            ("notes", "no certificate".to_string()),
        ]);
        let path = |f: &str| dir.path().join(f);
        let text = |f: &str| path(f).to_str().expect("utf-8").to_string();
        let world = world(
            store(&[1], &[]),
            &[
                (UNKNOWN, &path("public.pem")),
                ("CLIENT", &path("client.pem")),
                ("NOTES", &path("notes")),
                (ADDED, &path("public.pem")),
            ],
        );
        let (public, client, notes) = (text("public.pem"), text("client.pem"), text("notes"));

        let env = [
            (UNKNOWN, public.as_str()),
            ("CLIENT", &client),
            ("NOTES", &notes),
        ];
        let got = world.run(&env, &[], &[]).await;
        assert_eq!(got.env[UNKNOWN], got.bundle);
        assert_eq!((&got.env["CLIENT"], &got.env["NOTES"]), (&client, &notes));
        assert_eq!(got.certs, set(&[1, 7, 100]));

        // heph has no variable `MINE`, so this is the target's own value.
        let got = world.run(&[("MINE", &public)], &[], &[]).await;
        assert_eq!(got.env["MINE"], public);

        // A value that the target or a credential sets stays too.
        let env = [(ADDED, public.as_str())];
        let got = world.run(&env, &[], &[ADDED]).await;
        assert_eq!(got.env[ADDED], public);
        assert_eq!(got.overridden, [ADDED]);
        let got = world.run(&env, &[], &[]).await;
        assert_eq!(got.env[ADDED], got.bundle);
        assert!(got.overridden.is_empty());
    }

    #[tokio::test]
    async fn the_first_bundle_sweeps_the_folder() {
        let world = world(store(&[1], &[]), &[]);
        std::fs::create_dir(world.machine.dir()).expect("mkdir");
        let old = world.machine.dir().join(format!("{}.pem", "0".repeat(64)));
        std::fs::File::create(&old)
            .and_then(|f| f.set_modified(SystemTime::UNIX_EPOCH))
            .expect("write");
        world.run(&[], &[], &[]).await;
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn a_copied_file_is_read_once() {
        let dir = files(&[("ca.pem", pem(&der(7)))]);
        let ca = dir.path().join("ca.pem");
        let world = world(store(&[1], &[]), &[(UNKNOWN, &ca)]);
        let env = [(UNKNOWN, ca.to_str().expect("utf-8"))];
        let first = world.run(&env, &[], &[]).await;
        std::fs::remove_file(&ca).expect("remove");
        assert_eq!(world.run(&env, &[], &[]).await.bundle, first.bundle);
    }

    /// The host can have a variable that names a deleted file. Tools with their own
    /// variable must still work.
    #[tokio::test]
    async fn a_copied_variable_whose_file_is_missing_is_not_the_targets_own() {
        let dir = files(&[]);
        let gone = dir.path().join("gone.pem");
        let env = [(SSL, gone.to_str().expect("utf-8"))];
        let world = world(store(&[1], &[]), &[(SSL, &gone)]);
        let got = world.run(&env, &[], &[]).await;
        assert_eq!(got.env[SSL], env[0].1);
        assert_eq!(got.env[ADDED], got.bundle);
        assert!(got.overridden.is_empty(), "{:?}", got.overridden);
    }

    /// One failed read must not decide for the whole process that a variable names
    /// no CAs. Its target must not look like one that declares its own list.
    #[tokio::test]
    async fn a_copied_file_that_cannot_be_read_is_tried_once_more() {
        let dir = files(&[]);
        let path = |f: &str| dir.path().join(f);
        // A link to itself gives an I/O error that is not "no such file".
        for f in ["later.pem", "never.pem"] {
            std::os::unix::fs::symlink(path(f), path(f)).expect("symlink");
        }
        let (later, never) = (path("later.pem"), path("never.pem"));
        let world = world(store(&[1], &[]), &[(SSL, &later), (UNKNOWN, &never)]);
        let text = |p: &Path| p.to_str().expect("utf-8").to_string();
        let (later_text, never_text) = (text(&later), text(&never));
        let env = [(SSL, later_text.as_str()), (UNKNOWN, &never_text)];

        let got = world.run(&env, &[], &[]).await;
        assert_eq!(
            (&got.env[SSL], &got.env[UNKNOWN]),
            (&later_text, &never_text)
        );
        assert!(got.overridden.is_empty(), "{:?}", got.overridden);
        assert_eq!(got.env[ADDED], got.bundle);

        std::fs::remove_file(&later).expect("remove");
        std::fs::write(&later, pem(&der(7))).expect("write");
        let got = world.run(&env, &[], &[]).await;
        assert_eq!(got.env[SSL], got.bundle);
        assert_eq!(got.env[UNKNOWN], never_text);
        assert_eq!(got.certs, set(&[1, 7, 100]));

        // After the second failure heph does not read the file again.
        std::fs::remove_file(&never).expect("remove");
        std::fs::write(&never, pem(&der(8))).expect("write");
        assert_eq!(world.run(&env, &[], &[]).await.env[UNKNOWN], never_text);
    }

    #[tokio::test]
    async fn a_ca_that_the_machine_denies_is_never_in_the_bundle() {
        let dir = files(&[("corp.pem", pem(&der(2)) + &pem(&der(3)))]);
        let corp = dir.path().join("corp.pem");
        let own = [(ADDED, corp.as_path()), (UNKNOWN, &corp)];
        let world = world(store(&[], &[3]), &own);
        let env = [(UNKNOWN, corp.to_str().expect("utf-8"))];
        assert_eq!(world.run(&[], &[], &[]).await.certs, set(&[2, 100]));
        assert_eq!(world.run(&env, &[3, 4], &[]).await.certs, set(&[2, 4, 100]));
    }

    #[tokio::test]
    async fn nothing_to_add_changes_nothing() {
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
            let mut env = vec![(OsString::from(own.0), OsString::from(own.1))];
            let before = env.clone();
            let got = world
                .machine
                .apply(&mut env, &set(&[5]), &BTreeSet::new())
                .await;
            assert_eq!(got, Err(Nothing::ToAdd), "{own:?}");
            assert_eq!(env, before);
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
            find(&cfg, root.path()).expect("find").map(|m| m.all)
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
        // A tool can read `ADDED` as CAs to add, so its file may not be a whole list.
        for own in [&[][..], &[(ADDED, corp.as_path())]] {
            let got = look(own).await;
            assert!(matches!(got, Err(Nothing::Failed(_))), "{own:?}: {got:?}");
        }
        assert_eq!(look(&[(SSL, &corp)]).await, Ok(()));
    }

    #[tokio::test]
    async fn the_mode_decides_before_the_store_does() {
        let mut cfg = MachineConfig {
            mode: Mode::On,
            store: Arc::new(store(&[], &[])),
            ..MachineConfig::default()
        };
        let got = world_of(cfg.clone()).run(&[], &[], &[]).await;
        assert_eq!(got.certs, set(&[100]));

        let unread = Arc::new(store(&[1], &[]));
        cfg.store = unread.clone();
        cfg.mode = Mode::Off;
        assert_eq!(world_of(cfg).machine.check().await, Err(Nothing::Off));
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
    async fn a_home_that_cannot_be_written_gives_a_reason_and_no_variable() {
        let world = world(store(&[1], &[]), &[]);
        std::fs::write(world.home.path().join("machine"), "in the way").expect("write");
        let mut env = Vec::new();
        let got = world
            .machine
            .apply(&mut env, &CertSet::default(), &BTreeSet::new())
            .await;
        let Err(Nothing::Failed(why)) = got else {
            panic!("applied");
        };
        assert!(why.contains("write the CA bundle"), "{why}");
        assert_eq!(env, []);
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
        let one = world.run(&[], &[5], &[]).await;
        assert_eq!(one.certs, set(&[1, 5, 100]));
        assert_eq!(world.run(&[], &[6], &[]).await.certs, set(&[1, 6, 100]));

        // heph checks the file once, not once per target, so it does not see that
        // the file is gone.
        std::fs::remove_file(&one.bundle).expect("remove");
        let mut env = Vec::new();
        let again = world
            .machine
            .apply(&mut env, &set(&[5]), &BTreeSet::new())
            .await;
        assert_eq!(again.expect("applied").bundle, Path::new(&one.bundle));
        assert!(!Path::new(&one.bundle).exists());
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
        let got = world_of(cfg).run(&[], &[], &[]).await;
        assert_eq!(got.certs, set(&[5, 100]));
    }
}
