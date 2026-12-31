//! What the agent of a session does to the environment that the launch command
//! opened, before a target runs in it.
//!
//! The runner target can record the hash of each variable. The agent then
//! compares them with what it got, because the launch runs on the real machine
//! and can read files that the runner target never declared. Without the
//! comparison, targets run in an environment that their cache keys do not
//! describe.
//!
//! heph and the agent talk through files beside the agent's socket. heph writes
//! a [`Plan`], and the agent writes why it refuses the environment. Only the
//! user can read them, because a plan has values of variables.

use crate::agent::SOCK_ENV;
use crate::normalize::{Config, Difference, EnvHashes, Folder, Normalizer};
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A folder whose path differs per machine, user or checkout.
///
/// A `runner.json` is in cache keys, so it holds only which folder it means.
/// Each machine fills in its own path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum DropFolder {
    /// `project`: the workspace root and the folder that the launch runs in.
    Project,
    /// `heph`: heph's home, which also holds the sandboxes.
    HephHome,
    /// `home`: the user's home folder.
    Home,
    /// `temp`: the folder for temporary files.
    Temp,
    /// `$NAME`: the folder that this variable of the opened environment names.
    /// An environment tool can make such a folder for each project.
    ValueOf(String),
}

impl TryFrom<String> for DropFolder {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Ok(match text.as_str() {
            "project" => Self::Project,
            "heph" => Self::HephHome,
            "home" => Self::Home,
            "temp" => Self::Temp,
            other => match other.strip_prefix('$') {
                Some(name) if !name.is_empty() => Self::ValueOf(name.to_string()),
                _ => {
                    return Err(format!(
                        "unknown folder {other:?} in `drop_folders`: expected `project`, \
                         `heph`, `home`, `temp` or `$NAME`"
                    ));
                }
            },
        })
    }
}

impl From<DropFolder> for String {
    fn from(folder: DropFolder) -> Self {
        match folder {
            DropFolder::Project => "project".to_string(),
            DropFolder::HephHome => "heph".to_string(),
            DropFolder::Home => "home".to_string(),
            DropFolder::Temp => "temp".to_string(),
            DropFolder::ValueOf(name) => format!("${name}"),
        }
    }
}

/// The hash of each variable of the environment that the runner target recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedEnv {
    /// The [`RULE_VERSION`](crate::normalize::RULE_VERSION) of the hashes.
    pub version: u32,
    pub vars: BTreeMap<String, String>,
}

impl RecordedEnv {
    /// Fails if a name is not UTF-8, because JSON cannot hold it.
    pub fn new(hashes: &EnvHashes) -> anyhow::Result<Self> {
        let vars = hashes.vars.iter().map(|(name, hash)| {
            let text = name
                .to_str()
                .with_context(|| format!("the name of the variable {name:?} is not UTF-8"))?;
            Ok((text.to_string(), hash.clone()))
        });
        Ok(Self {
            version: hashes.version,
            vars: vars.collect::<anyhow::Result<_>>()?,
        })
    }

    fn hashes(&self) -> EnvHashes {
        let vars = self.vars.iter();
        EnvHashes {
            version: self.version,
            vars: vars.map(|(k, v)| (k.into(), v.clone())).collect(),
        }
    }
}

/// How the agent checks the environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Check {
    pub(crate) recorded: RecordedEnv,
    pub(crate) drop: BTreeSet<String>,
    /// Names whose exact value is compared, and given to targets.
    pub(crate) exact: BTreeSet<String>,
    /// Names of CA variables. They are not compared, because a CA of this machine
    /// must not decide whether a session opens. A value that the environment sets
    /// stays.
    pub(crate) ca_vars: BTreeSet<String>,
    /// Paths on this machine.
    pub(crate) folders: Vec<OsString>,
    /// Variables of the opened environment that each name one more folder.
    pub(crate) folders_of: Vec<String>,
}

/// What the agent does to its environment. It holds values of this machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Plan {
    /// The host's variables that only the launch command gets.
    pub(crate) launch_only: Vec<(OsString, OsString)>,
    /// The CA bundle that heph gave the launch command.
    pub(crate) given_ca: Option<OsString>,
    /// Names that can differ between two runs, so no hash covers them.
    pub(crate) unkeyed: BTreeSet<String>,
    /// The host's values of `unkeyed`, for the names that the environment does not
    /// set.
    pub(crate) fill: Vec<(OsString, OsString)>,
    pub(crate) check: Option<Check>,
}

type Env = BTreeMap<OsString, OsString>;

impl Plan {
    /// The environment that targets get, or why no target may run in `opened`.
    fn apply(self, mut opened: Env) -> anyhow::Result<Env> {
        // The environment can set a variable to the value that the host has too.
        // The recorded names tell the two cases apart.
        for (name, value) in &self.launch_only {
            let recorded = self
                .check
                .as_ref()
                .zip(name.to_str())
                .is_some_and(|(check, name)| check.recorded.vars.contains_key(name));
            if !recorded && opened.get(name) == Some(value) {
                opened.remove(name);
            }
        }
        // The environment can copy the bundle's path to a variable that heph does not
        // know. Without a bundle, the copy is empty, unset or another path. So it
        // counts as unset, and its recorded hash says nothing. A value that only
        // contains the path is not ignored, because the rest of it can matter.
        let mut copies = BTreeSet::new();
        if let Some(bundle) = &self.given_ca {
            opened.retain(|name, value| {
                let is_copy = value == bundle;
                if is_copy {
                    copies.insert(name.clone());
                }
                !is_copy
            });
        }
        let fill: Vec<_> = self
            .fill
            .into_iter()
            .filter(|(name, _)| !opened.contains_key(name))
            .collect();

        let mut env = match self.check {
            Some(check) => check.apply(&self.unkeyed, &copies, opened)?,
            None => opened,
        };
        env.extend(fill);
        Ok(env)
    }
}

impl Check {
    /// `copies` are the variables that named the bundle of heph.
    fn apply(
        self,
        unkeyed: &BTreeSet<String>,
        copies: &BTreeSet<OsString>,
        opened: Env,
    ) -> anyhow::Result<Env> {
        let named = self
            .folders_of
            .iter()
            .filter_map(|n| opened.get(OsStr::new(n)));
        let folders = self.folders.iter().chain(named).map(|path| Folder {
            label: "dropped",
            path: path.into(),
        });
        let mut drop: BTreeSet<OsString> = self.drop.iter().map(OsString::from).collect();
        // The agent's own control value, which the recorded environment lacks.
        drop.insert(SOCK_ENV.into());
        let cas: BTreeSet<OsString> = self.ca_vars.iter().map(OsString::from).collect();
        // A kept name wins over a dropped one.
        let kept_cas = cas.difference(&drop).cloned();
        let keep = unkeyed.iter().map(OsString::from).chain(kept_cas).collect();
        let rule = Normalizer::new(Config {
            drop,
            keep,
            exact: self.exact.iter().map(OsString::from).collect(),
            folders: folders.collect(),
        });
        let now = rule.normalize(opened);
        let mut recorded = self.recorded.hashes();
        recorded
            .vars
            .retain(|name, _| !cas.contains(name) && !copies.contains(name));
        let difference = recorded.compare(&now.hashes)?;
        anyhow::ensure!(difference.is_empty(), "{}", describe(&difference));
        Ok(now.env)
    }
}

/// Names only: a value can be a secret.
fn describe(difference: &Difference) -> String {
    let mut text = "the environment that the session opened differs from the one that the runner \
                    target recorded, so no target runs in it."
        .to_string();
    for (what, names) in [
        ("extra", &difference.extra),
        ("missing", &difference.missing),
        ("changed", &difference.changed),
    ] {
        if !names.is_empty() {
            let names: Vec<_> = names
                .iter()
                .map(|name| name.to_string_lossy().escape_debug().to_string())
                .collect();
            text.push_str(&format!("\n  {what}: {}", names.join(", ")));
        }
    }
    text.push_str(
        "\nThe likely cause is a file that changes the environment but that the runner target \
         does not declare. Declare it as an input of the runner target, or remove it.\nIf a \
         variable may differ between runs, add its name to `runtime_pass_env`. Targets then get \
         its value, but no cache key has it.",
    );
    text
}

/// The files beside a socket. A drop deletes those that are still there.
pub(crate) struct Files {
    plan: PathBuf,
    refusal: PathBuf,
    /// Empty. The agent writes it once its environment is the one of the plan.
    applied: PathBuf,
}

/// The extensions of the files that heph and the agent put beside a socket.
const EXTENSIONS: [&str; 6] = [
    "plan",
    "refusal",
    "refusal-partial",
    "applied",
    "env",
    "cas",
];

/// Delete the files in `dir`, the folder of the sockets, that a heph left which no
/// longer runs. They can hold values of variables.
///
/// The number of the process is in the name: `<digest>-<pid>-<random>`. A heph in
/// another container can share `dir`, and its number means nothing here. So a file
/// must also be older than `age`.
pub(crate) fn delete_files_of_the_dead(dir: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let is_old = |entry: &std::fs::DirEntry| {
        let modified = entry.metadata().and_then(|meta| meta.modified()).ok();
        // A time in the future is an error, and does not count as old.
        let elapsed = modified.and_then(|time| time.elapsed().ok());
        elapsed.is_some_and(|elapsed| elapsed > age)
    };
    for entry in entries.flatten() {
        if pid_in(Path::new(&entry.file_name())).is_some_and(is_dead) && is_old(&entry) {
            // Another heph can delete it at the same time.
            _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The process that made the file `name`, if a session did.
fn pid_in(name: &Path) -> Option<i32> {
    let extension = name.extension()?.to_str()?;
    let mut parts = name.file_stem()?.to_str()?.split('-');
    let (digest, pid, random) = (parts.next()?, parts.next()?, parts.next()?);
    let is_hex = |part: &str| part.len() == 16 && part.bytes().all(|b| b.is_ascii_hexdigit());
    let is_ours = EXTENSIONS.contains(&extension)
        && is_hex(digest)
        && is_hex(random)
        && parts.next().is_none();
    pid.parse().ok().filter(|_| is_ours)
}

/// An error other than "no such process" means that the process may run.
fn is_dead(pid: i32) -> bool {
    use rustix::process::{Pid, test_kill_process};
    // `kill` treats zero and a negative number as a group.
    let pid = Some(pid).filter(|pid| *pid > 0).and_then(Pid::from_raw);
    pid.is_some_and(|pid| test_kill_process(pid) == Err(rustix::io::Errno::SRCH))
}

impl Files {
    pub(crate) fn beside(socket: &Path) -> Self {
        Self {
            plan: socket.with_extension("plan"),
            refusal: socket.with_extension("refusal"),
            applied: socket.with_extension("applied"),
        }
    }

    pub(crate) fn hand_over(&self, plan: &Plan) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(plan).context("encode the plan for the session agent")?;
        write(&self.plan, &bytes)
    }

    /// Whether the agent did what the plan says. A missing plan does not show it,
    /// because something else can delete the file.
    pub(crate) fn was_applied(&self) -> bool {
        self.applied.exists()
    }

    /// Why the agent refused the environment, if it did.
    pub(crate) fn refusal(&self) -> Option<String> {
        let bytes = std::fs::read(&self.refusal).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// heph may read the file at any time, so it must appear complete.
    fn refuse(&self, why: &str) -> anyhow::Result<()> {
        let partial = self.partial_refusal();
        write(&partial, why.as_bytes())?;
        std::fs::rename(&partial, &self.refusal)
            .with_context(|| format!("write {:?}", self.refusal))
    }

    fn partial_refusal(&self) -> PathBuf {
        self.refusal.with_extension("refusal-partial")
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        // Usually the files are not there, so an error is normal.
        _ = std::fs::remove_file(&self.plan);
        _ = std::fs::remove_file(&self.refusal);
        _ = std::fs::remove_file(self.partial_refusal());
        _ = std::fs::remove_file(&self.applied);
    }
}

fn write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .with_context(|| format!("write {path:?}"))
}

/// Turn the agent's environment into the one that targets get. The agent calls
/// this before it opens `socket`, if heph said that it wrote a plan. A missing
/// plan is an error.
///
/// On an error the agent must not serve. heph finds the reason in a file,
/// because the launch command can hide the agent's output and its exit.
///
/// # Safety
///
/// No other thread may exist: this changes the process's environment.
pub(crate) unsafe fn take_over(socket: &Path) -> anyhow::Result<()> {
    // heph deletes the files, once it has read them.
    let files = std::mem::ManuallyDrop::new(Files::beside(socket));
    let opened: Env = std::env::vars_os().collect();
    let env = read_plan(&files.plan).and_then(|plan| plan.apply(opened.clone()));
    let env = match env {
        Ok(env) => env,
        Err(e) => {
            files.refuse(&format!("{e:#}"))?;
            return Err(e);
        }
    };
    for name in opened.keys().filter(|name| !env.contains_key(*name)) {
        // SAFETY: the caller guarantees that no other thread exists.
        unsafe { std::env::remove_var(name) };
    }
    for (name, value) in env.iter().filter(|(k, v)| opened.get(*k) != Some(*v)) {
        // SAFETY: as above.
        unsafe { std::env::set_var(name, value) };
    }
    write(&files.applied, b"")
}

/// Read the plan and delete it, whatever it holds.
fn read_plan(path: &Path) -> anyhow::Result<Plan> {
    anyhow::ensure!(
        path.exists(),
        "the session cannot check its environment, so no target runs in it: the file {path:?}, \
         which heph wrote for this, is gone. Run the command again"
    );
    let bytes = std::fs::read(path).with_context(|| format!("read {path:?}"));
    std::fs::remove_file(path).with_context(|| format!("delete {path:?}"))?;
    serde_json::from_slice(&bytes?).context("decode heph's plan for the session")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    fn env(vars: &[(&str, &str)]) -> Env {
        vars.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn pairs(vars: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        env(vars).into_iter().collect()
    }

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// A check against `vars` as another machine recorded them.
    fn recorded(vars: &[(&str, &str)]) -> Check {
        let hashes = Normalizer::new(Config::default())
            .normalize(env(vars))
            .hashes;
        Check {
            recorded: RecordedEnv::new(&hashes).expect("utf-8"),
            drop: BTreeSet::new(),
            exact: BTreeSet::new(),
            ca_vars: BTreeSet::new(),
            folders: Vec::new(),
            folders_of: Vec::new(),
        }
    }

    fn checked(vars: &[(&str, &str)]) -> Plan {
        Plan {
            check: Some(recorded(vars)),
            ..Plan::default()
        }
    }

    #[test]
    fn an_unchanged_environment_is_accepted() {
        let vars = [("A", "1"), ("PATH", "/nix/store/x/bin")];
        // The system and heph add these to the agent by themselves.
        let opened = env(&[
            ("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0"),
            (SOCK_ENV, "/tmp/x.sock"),
            ("SHELL", "/bin/zsh"),
            vars[0],
            vars[1],
        ]);
        assert_eq!(checked(&vars).apply(opened).expect("accepted"), env(&vars));
    }

    #[test]
    fn a_difference_names_each_variable_and_no_value() {
        let vars = [("A", "1"), ("B", "2")];
        for (opened, line) in [
            (vec![vars[0], vars[1], ("EXTRA", "s3cret")], "extra: EXTRA"),
            (vec![vars[0]], "missing: B"),
            (vec![vars[0], ("B", "s3cret")], "changed: B"),
        ] {
            let err = checked(&vars).apply(env(&opened)).expect_err(line);
            let err = err.to_string();
            let listed: Vec<_> = err.lines().filter(|l| l.starts_with("  ")).collect();
            assert_eq!(listed, [format!("  {line}")], "{err}");
            assert!(!err.contains("s3cret"), "{err}");
            assert!(err.contains("`runtime_pass_env`"), "{err}");
        }
    }

    #[test]
    fn another_version_of_the_rule_is_refused() {
        let mut plan = checked(&[]);
        plan.check.as_mut().expect("check").recorded.version += 1;
        let err = plan.apply(Env::new()).expect_err("refused").to_string();
        assert!(err.contains("version"), "{err}");
    }

    #[test]
    fn a_checked_target_gets_the_normalized_environment() {
        let mut plan = checked(&[("CFLAGS", "-O2"), ("PATH", "/nix/store/x/bin")]);
        let check = plan.check.as_mut().expect("check");
        check.drop = names(&["SHLVL"]);
        check.folders = vec!["/Users/al/project".into()];
        check.folders_of = vec!["STATE".to_string()];
        let opened = env(&[
            ("CFLAGS", "-O2 -frandom-seed=abc123"),
            ("PATH", "/Users/al/project/bin:/nix/store/x/bin"),
            ("ROOT", "/Users/al/project"),
            ("STATE", "/run/tool-1a2b"),
            ("SOCKET", "/run/tool-1a2b/s"),
            ("SHLVL", "2"),
        ]);
        let got = plan.apply(opened).expect("accepted");
        assert_eq!(got, env(&[("CFLAGS", "-O2"), ("PATH", "/nix/store/x/bin")]));
    }

    #[test]
    fn a_target_gets_no_launch_only_variable() {
        let launch_only = pairs(&[("USER", "al"), ("LANG", "C"), ("PATH", "/host/bin")]);
        let opened = env(&[("USER", "al"), ("LANG", "C"), ("PATH", "/env/bin")]);
        let mut plan = checked(&[("LANG", "C"), ("PATH", "/env/bin")]);
        plan.launch_only = launch_only.clone();
        let got = plan.apply(opened.clone()).expect("accepted");
        assert_eq!(got, env(&[("LANG", "C"), ("PATH", "/env/bin")]));

        let plan = Plan {
            launch_only,
            ..Plan::default()
        };
        let got = plan.apply(opened).expect("no check");
        assert_eq!(got, env(&[("PATH", "/env/bin")]), "without recorded names");
    }

    /// Its value is in the key. Without the comparison, a file that the runner
    /// target does not declare changes it under the same key.
    #[test]
    fn a_declared_variable_that_names_a_folder_reaches_targets_and_is_compared() {
        let plan = || {
            let mut plan = checked(&[("A", "1"), ("GOPATH", "/home/al/go")]);
            let check = plan.check.as_mut().expect("check");
            check.exact = names(&["GOPATH"]);
            check.folders = vec!["/home/al".into()];
            plan
        };
        let opened = env(&[("A", "1"), ("GOPATH", "/home/al/go")]);
        assert_eq!(plan().apply(opened.clone()).expect("accepted"), opened);

        let changed = env(&[("A", "1"), ("GOPATH", "/home/al/other")]);
        let err = plan().apply(changed).expect_err("refused").to_string();
        assert!(err.contains("\n  changed: GOPATH\n"), "{err}");
    }

    #[test]
    fn an_unkeyed_variable_reaches_targets_and_is_not_compared() {
        for (opened, value) in [
            (vec![("A", "1")], "host"),
            (vec![("A", "1"), ("PGHOST", "/project/db")], "/project/db"),
        ] {
            let mut plan = checked(&[("A", "1")]);
            plan.check.as_mut().expect("check").folders = vec!["/project".into()];
            plan.unkeyed = names(&["PGHOST"]);
            plan.fill = pairs(&[("PGHOST", "host")]);
            let got = plan.apply(env(&opened)).expect("accepted");
            assert_eq!(got, env(&[("A", "1"), ("PGHOST", value)]));
        }
    }

    /// What a shell opens whose setup uses the CA file that it gets.
    fn shell_with(ca: Option<&str>) -> Env {
        env(&[
            ("A", "1"),
            ("OWN_CA", "/nix/store/own.pem"),
            ("SSL_CERT_FILE", ca.unwrap_or("/nix/store/default.pem")),
            ("COPY_OF_CA", ca.unwrap_or_default()),
        ])
    }

    /// A plan for a session whose environment was recorded without a CA.
    fn plan_with(ca: Option<&str>) -> Plan {
        let rule = Normalizer::new(Config::default());
        let hashes = rule.normalize(shell_with(None)).hashes;
        let mut plan = checked(&[]);
        let check = plan.check.as_mut().expect("check");
        check.recorded = RecordedEnv::new(&hashes).expect("utf-8");
        check.ca_vars = names(&["SSL_CERT_FILE", "OWN_CA"]);
        check.folders = vec!["/home/al/.heph".into()];
        plan.given_ca = ca.map(OsString::from);
        plan
    }

    /// Without this, a machine with an added CA refuses an environment that was
    /// recorded on a machine without one.
    #[test]
    fn a_session_opens_with_any_ca_and_with_none() {
        let own = [("A", "1"), ("OWN_CA", "/nix/store/own.pem")];
        for ca in [
            None,
            Some("/home/al/.heph/machine/one.pem"),
            Some("/home/al/.heph/machine/two.pem"),
        ] {
            let got = plan_with(ca).apply(shell_with(ca)).expect("accepted");
            let expected = match ca {
                None => shell_with(None),
                Some(_) => env(&own),
            };
            assert_eq!(got, expected, "{ca:?}");
        }
    }

    /// Ignoring the whole variable would hide the change to the rest of it.
    #[test]
    fn a_value_that_only_contains_the_ca_path_is_still_compared() {
        let ca = "/home/al/.heph/machine/one.pem";
        let mut opened = shell_with(Some(ca));
        opened.insert("COPY_OF_CA".into(), format!("-x --cacert {ca}").into());
        let err = plan_with(Some(ca)).apply(opened).expect_err("refused");
        assert!(err.to_string().contains("\n  missing: COPY_OF_CA\n"));
    }

    #[test]
    fn a_ca_variable_on_the_drop_list_does_not_reach_targets() {
        let mut plan = plan_with(None);
        plan.check.as_mut().expect("check").drop = names(&["SSL_CERT_FILE"]);
        let got = plan.apply(shell_with(None)).expect("accepted");
        assert!(!got.contains_key(OsStr::new("SSL_CERT_FILE")), "{got:?}");
    }

    #[test]
    fn a_plan_is_private_and_exact_and_goes_away() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = Files::beside(&dir.path().join("x.sock"));
        let raw = OsString::from_vec(vec![b'/', 0xff, b'=', b'\n']);
        let plan = Plan {
            fill: vec![("A".into(), raw)],
            ..Plan::default()
        };
        files.hand_over(&plan).expect("hand over");
        let mode = std::fs::metadata(&files.plan).expect("stat").permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        assert_eq!(read_plan(&files.plan).expect("read").fill, plan.fill);
        assert!(!files.plan.exists());

        files.refuse("why").expect("refuse");
        assert_eq!(files.refusal().as_deref(), Some("why"));
        drop(files);
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 0);
    }

    #[test]
    fn an_agent_refuses_to_run_without_its_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("x.sock");
        // SAFETY: without a plan, this fails before it changes the environment.
        let taken = unsafe { take_over(&socket) };
        taken.expect_err("refused");
        let files = Files::beside(&socket);
        let why = files.refusal().expect("a reason");
        assert!(why.contains("x.plan\", which heph wrote"), "{why}");
        assert!(!files.was_applied());
    }

    #[test]
    fn a_folder_is_written_as_a_label() {
        let text = r#"["project","heph","home","temp","$STATE"]"#;
        let folders: Vec<DropFolder> = serde_json::from_str(text).expect("parse");
        assert_eq!(serde_json::to_string(&folders).expect("json"), text);
        for wrong in [r#""/Users/al""#, r#""$""#, r#""""#] {
            serde_json::from_str::<DropFolder>(wrong).expect_err(wrong);
        }
    }
}
