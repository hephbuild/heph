//! `devenv_runner`: a target that describes a [devenv](https://devenv.sh)
//! environment, so other targets can run inside it.
//!
//! The only output is a `runner.json`. Targets name this target with
//! `runner = "//tools/devenv:runner"`, or a whole workspace does it once with
//! the `exec`/`bash` driver's `runner:` option.
//!
//! # The plugin has no runner code
//!
//! Both modes reuse a builtin runner:
//!
//! - `wrap` captures the environment once, when the runner target is built, and
//!   writes it as a literal env map. Targets then spawn locally with that
//!   environment. No target starts a `devenv` process or evaluates a shell.
//! - `session` writes a `launch` argv. The builtin `session` runner holds one
//!   `devenv shell` open for the whole build and runs targets inside it over the
//!   agent protocol.
//!
//! This driver contributes the *fingerprint* (see
//! [`fingerprint`](self#fingerprinting)).
//!
//! # Which mode
//!
//! Most workspaces want `wrap`. It is faster, it needs no agent, and its
//! fingerprint is the strongest available because it *is* the environment.
//! `session` is for an environment that is more than a set of variables: shell
//! activation with side effects, services devenv starts, state under `.devenv/`.
//! There, a target must be a child process of the shell.
//!
//! # Fingerprinting
//!
//! A consumer's cache key comes from this target's *hashout*, the bytes of the
//! `runner.json`. If those bytes did not move when the environment did, every
//! consumer would keep serving artifacts built in the old one. So both modes
//! resolve the environment and fold a digest of it into the file. A hash of
//! `devenv.nix` is not enough: it is Nix source and can `import ./nix/rust.nix`
//! or read `devenv.local.nix`, which the declared inputs do not see.
//!
//! `session` also folds in the content of the declared files. Its `enterShell`
//! can write a file or set a umask, which changes no variable. A target in
//! `wrap` gets only the variables, so there such an effect does not count.
//!
//! The file must also hold nothing that differs per machine, user or folder.
//! Otherwise every consumer on another machine always misses. So `devenv shell`
//! runs with `--clean`, which lets only [`TargetSpec::pass_env`] and the CA
//! variables into the shell. The rule in [`hexecrunner::normalize`] then drops
//! what names a folder of this machine.
//!
//! The CAs of the machine are no input. Where there are any, `devenv` runs twice:
//! first with them, to download, and then without them, to record
//! (see [`capture_env`](Driver::capture_env)).
//!
//! A heph without the feature `runner_json.recorded_env` cannot read such a file.
//! Under it, the plugin writes what [`older_heph`] says.
//!
//! # Keeping what `runner.json` names alive
//!
//! A `wrap` runner's `runner.json` names this host's nix store paths, and it is
//! cached. devenv's own root, `.devenv/gc/shell`, does not keep them: it is in
//! the runner target's sandbox and dangles once the sandbox is deleted. Without
//! another root, any `nix-collect-garbage` can delete those paths. Consumers
//! then fail with exit 127 while the cache keeps serving the `runner.json`.
//!
//! So each run roots **one** store path whose closure covers every store path
//! `runner.json` names, and declares that one path in `host_paths`. The root is
//! `<state_dir>/gcroots/<addr hash>`, in the plugin's own directory. The engine
//! checks the path on every local hit and re-runs the runner when it is gone.
//! [`root_store_paths`](Driver::root_store_paths) says which path it is, and why
//! none of devenv's own outputs would do.
//!
//! None of it reaches a hash: the root, its store path and the `nix` that made
//! it are outside the def hash, and `runner.json` does not change.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::{RunLog, exit_failure, output_logging_stderr};
use hexecrunner::normalize::Folder;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{CacheConfig, Input, InputMode, InputOrigin, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, HostPath,
    ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::htspec::{FromSpecValue, Spec};
use hproc::proc_exec;
use recorded::Recorded;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::hash::Hash as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

mod older_heph;
mod recorded;

/// The exit code of devenv for arguments that it does not accept.
const USAGE_ERROR: i32 = 2;

/// Where a run opens the environment.
struct Place<'a> {
    /// The devenv root in the sandbox.
    root: &'a Path,
    /// The folder in the sandbox that holds the declared files.
    declared: &'a Path,
    /// The folders of this machine, user or checkout that heph need not tell.
    folders: Vec<Folder>,
}

/// Bump it when what this driver writes changes shape, to re-derive every runner
/// it produced. Before 5, a `runner.json` holds values of the machine and the
/// user, and its fingerprint misses changes of `env.*` and `enterShell`. The older
/// versions are at [`older_heph::FORMAT_VERSION`].
const FORMAT_VERSION: u32 = 5;

/// What heph shows on a target whose command failed in this runner. It is in
/// `runner.json`, and so in the key of every target that uses the runner. A new
/// text therefore needs a new [`FORMAT_VERSION`]. heph refuses more than 256 bytes.
///
/// It must not name the runner: a renamed runner would then move those keys.
const FAILURE_HINT: &str = "for a missing variable, name it in the runner's runtime_pass_env (in \
                            no cache key) or pass_env (its value is in the cache key of each \
                            target), or set it in env of devenv.nix. For a missing tool, add it \
                            to packages in devenv.nix.";

/// The file a runner target must produce.
const OUT_FILE: &str = "runner.json";

/// The variables that tell devenv, nix and curl which CAs to trust.
///
/// Their values differ between machines, so they are in no key. Only the run that
/// fills the store gets them (see [`Driver::capture_env`]). Under an older heph, a
/// variable that `pass_env` names is hashed and recorded.
///
/// The names are in the `launch` of a session's `runner.json`, so a change to this
/// list moves keys.
const CA_VARS: &[&str] = &[
    "NIX_SSL_CERT_FILE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
];

/// The variables of [`CA_VARS`] that name the CA bundle of a run. Nix reads the
/// second one only if the first one is not set.
const CA_BUNDLE_VARS: &[&str] = &["NIX_SSL_CERT_FILE", "SSL_CERT_FILE"];

/// Why the recorded run can fail after the run with the CAs passed.
const RECORDED_RUN_WHY: &str = "The same command passed just before with the CAs of this machine. \
                                This run, which heph records, has no CA settings on purpose, so \
                                that the result is the same on each machine. A download in \
                                `enterShell` must not need the added CAs, or must be skipped when \
                                the first run has already made it.";

/// Host variables `devenv` itself needs to resolve an environment: to find the
/// nix store and channels, and to route through a corporate proxy.
///
/// These are the default `launch_pass_env`. Their values are hashed at parse, so
/// a switch of nixpkgs channel re-derives the runner. `runner.json` has only the
/// names. Under a heph without the feature `runner_json.recorded_env` they are the
/// default `pass_env`.
///
/// The names in [`CA_VARS`] are not here. An older heph's keys have the values.
const DEFAULT_LAUNCH_PASS_ENV: &[&str] = &[
    "HOME",
    "USER",
    "PATH",
    "NIX_PATH",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
];

/// Variables dropped from the *captured* environment.
///
/// Everything here varies per invocation or per directory, and the runner's
/// output is a cache key. If one of these stays in, the hashout moves on every
/// build and every consumer in the workspace always misses. No error points at
/// the cause.
///
/// The `DEVENV_*` entries are also wrong to pass on. They point at the runner
/// target's **sandbox**, which is deleted as soon as the target is cached, so a
/// consumer would get paths that do not exist. `DEVENV_PROFILE` is not in this
/// list on purpose: it is a stable, content-addressed store path.
///
/// A denylist is sound here only because the *input* environment is a strict
/// allowlist. With the input pinned, what devenv adds is a function of the
/// declared inputs plus these few volatile variables.
///
/// An older heph's keys depend on this list, so it never changes. A new name goes
/// into the list in [`recorded`].
const DEVENV_VOLATILE: &[&str] = &[
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "TMPDIR",
    "TMP",
    "TEMP",
    // Per-invocation or per-directory devenv bookkeeping.
    "DEVENV_CMDLINE",
    "DEVENV_DOTFILE",
    "DEVENV_ROOT",
    "DEVENV_RUNTIME",
    "DEVENV_STATE",
    "DEVENV_TASK_FILE",
];

/// The nix store, where every path a run roots lives.
const NIX_STORE_DIR: &str = "/nix/store";

/// The gcroots inside the plugin's own directory.
const GCROOTS_SUBDIR: &str = "gcroots";

/// The name of the store path a run roots.
const ROOT_NAME: &str = "heph-devenv-env";

/// Why a run that names store paths must root them, for the errors rooting
/// returns after their cause.
const ROOT_WHY: &str = "The root keeps `nix-collect-garbage` from deleting the store paths \
                        runner.json names while the runner stays cached.";

/// The expression file the root is built from, in the runner's sandbox.
const ROOT_EXPR_FILE: &str = "heph-devenv-env.nix";

/// The alphabet of a store path's hash part: nix's base32, which has no `e`,
/// `o`, `t` or `u`. A dev environment's output placeholders
/// (`/nix/store/eeee…-name`) are not drawn from it, so they never match.
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// The length of a store path's hash part.
const STORE_HASH_LEN: usize = 32;

/// Whether nix allows `b` in a store path's name.
fn is_store_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
}

/// Every store path `text` names under `store_dir`, as its top-level
/// `<store_dir>/<hash>-<name>`, each once.
///
/// A store path ends where its name does, and the name runs as far as the bytes
/// nix allows in one. A path followed by a byte nix also allows in a name is
/// therefore read too long: `-fmacro-prefix-map=<path>=<other>` reads as
/// `<path>=`, and a path that ends a sentence as `<path>.`.
/// [`resolve_store_paths`] trims it against the store.
fn store_path_tokens<'a>(text: &'a str, store_dir: &str) -> BTreeSet<&'a str> {
    let prefix = format!("{store_dir}/");
    let bytes = text.as_bytes();
    text.match_indices(prefix.as_str())
        .filter_map(|(start, _)| {
            let hash_start = start + prefix.len();
            let name_start = hash_start + STORE_HASH_LEN + 1;
            let hash = bytes.get(hash_start..hash_start + STORE_HASH_LEN)?;
            if !hash.iter().all(|b| NIX32.contains(b)) || bytes.get(name_start - 1) != Some(&b'-') {
                return None;
            }
            let name_len = bytes
                .get(name_start..)?
                .iter()
                .take_while(|b| is_store_name_byte(**b))
                .count();
            if name_len == 0 {
                return None;
            }
            text.get(start..name_start + name_len)
        })
        .collect()
}

/// The store paths among `tokens` that exist, each trimmed to the path it names.
///
/// A token that does not exist is retried one byte shorter at a time, down to a
/// one-byte name. This undoes the over-long read of [`store_path_tokens`],
/// whatever name byte followed the path (`=`, `.`, `-`, `+`, `_`, `?`). The
/// longest prefix that exists is the path: its hash part covers its name, so no
/// other store path shares that hash. A path that exists costs one `stat`; only
/// a miss walks back through the name.
///
/// One that still does not exist is left out: a path that is not in the store
/// cannot go missing from it, and nix refuses to root it.
///
/// Known limit: a `nix-collect-garbage` between devenv's capture and this check
/// can delete a path the capture named. It is then left out like a path that was
/// never built, and the root does not cover it. The engine trusts the declared
/// paths, so the cached entry stays a hit and a consumer that runs the missing
/// path fails. Nothing here can tell the two cases apart or bring the path back.
/// To fail the run instead would fail every runner whose environment names an
/// unbuilt path. A warning in the log names the path, so a consumer's later
/// failure can be traced to it. Re-running the runner rebuilds the path.
fn resolve_store_paths(tokens: Vec<String>, store_dir_len: usize) -> BTreeSet<String> {
    // `<store_dir>/<hash>-` and one byte of name.
    let min_len = store_dir_len + 1 + STORE_HASH_LEN + 2;
    tokens
        .into_iter()
        .filter_map(|mut token| {
            let found = (min_len..=token.len()).rev().find(|&end| {
                token
                    .get(..end)
                    .is_some_and(|path| std::fs::symlink_metadata(path).is_ok())
            });
            match found {
                Some(end) => {
                    token.truncate(end);
                    Some(token)
                }
                None => {
                    tracing::warn!(
                        path = %token,
                        "devenv_runner: runner.json names a store path that is not in the store, \
                         so it is not rooted. It was never built, or a garbage collection took it \
                         after devenv captured the environment; a target that uses it will fail \
                         until the runner re-runs"
                    );
                    None
                }
            }
        })
        .collect()
}

/// The nix expression for the root: a store path whose references, and so
/// whose closure, are `paths`.
///
/// `builtins.toFile` records a reference for every store path in its text's
/// context, and `builtins.storePath` puts a path in that context. The paths are
/// embedded literally: [`store_path_tokens`] admits only nix32 and the bytes
/// nix allows in a name, none of which a nix string escapes.
fn root_expr(paths: &BTreeSet<String>) -> String {
    let mut expr = format!(
        "builtins.toFile \"{ROOT_NAME}\" (builtins.concatStringsSep \"\\n\" (map builtins.storePath [\n"
    );
    for path in paths {
        expr.push_str("  \"");
        expr.push_str(path);
        expr.push_str("\"\n");
    }
    expr.push_str("]))\n");
    expr
}

#[derive(Spec)]
pub(crate) struct TargetSpec {
    /// `wrap` (default) captures the environment and runs targets locally in it.
    /// `session` holds one `devenv shell` open and runs targets inside it.
    pub mode: Mode,
    /// Directory containing `devenv.nix`, relative to this package. Defaults to
    /// the package directory.
    pub root: String,
    /// devenv profile to enter, if any.
    pub profile: String,
    /// The environment's own files (`devenv.nix`, `devenv.lock`, `devenv.yaml`,
    /// anything they import), as target addresses, typically a `glob`.
    ///
    /// These make the runner rebuild when the environment's definition changes.
    /// In `session`, any change to their content also rebuilds the targets that
    /// use the runner. In `wrap`, only a change to the environment does.
    pub deps: Vec<String>,
    /// Host variables that only the `devenv` command gets. The shell and the
    /// targets do not get them, and their values are in no target's cache key.
    /// Defaults to the set devenv needs to reach the nix store and the network. Your
    /// list replaces the default, so repeat the names that devenv needs, such as
    /// `PATH` and `HOME`.
    ///
    /// A variable that names CAs, such as `SSL_CERT_FILE`, need not be in the list:
    /// devenv gets it anyway, and its value is in no key.
    pub launch_pass_env: Vec<String>,
    /// Host variables that the shell and the targets get. Their values are in the
    /// cache key of each target that uses the runner. Empty by default.
    ///
    /// A variable that names CAs, such as `SSL_CERT_FILE`, is different: its value is
    /// in no key, as if it were in `runtime_pass_env`.
    pub pass_env: Vec<String>,
    /// Host variables that the targets get, but not the shell. Their values are in
    /// no cache key, also when `devenv.nix` sets one. In `session` the value from
    /// `devenv.nix` wins. In `wrap` the targets always get the host's.
    pub runtime_pass_env: Vec<String>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    pub resources: hplugin::driver::Resources,
}

/// What `run` needs, and what the def hash is taken over.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DevenvDef {
    pub mode: Mode,
    pub root: String,
    pub profile: String,
    /// Snapshotted at parse and hashed, which keeps the capture a pure function
    /// of declared inputs.
    pub pass_env: BTreeMap<String, String>,
    /// The names of `pass_env`, also those that the host does not set, but without
    /// those of [`CA_VARS`]. The arguments of devenv have them all, so that they
    /// are the same everywhere.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub shell_names: BTreeSet<String>,
    /// The host's value of each name in `launch_pass_env`, if it has one. The
    /// runner is cached only on this machine, so its own hash may have them. A name
    /// of [`CA_VARS`] never has its value here, because a CA may be in no key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub launch_pass_env: BTreeMap<String, Option<String>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub runtime_pass_env: BTreeSet<String>,
}

/// The file that a command with the environment `env` runs for `bin`, with its links
/// followed. Each version of a tool from nix has a path of its own. Reads the disk,
/// so it blocks.
fn resolved_bin(bin: &str, env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let path = env.iter().find(|(name, _)| name == "PATH");
    // The folder that heph happens to run in does not count.
    let found = which::which_in(bin, path.map(|(_, value)| value), "/").ok()?;
    found.canonicalize().ok()
}

impl DevenvDef {
    /// The host's variables that the devenv command gets. `pass_env` wins.
    fn launch_env(&self) -> Vec<(OsString, OsString)> {
        let launch = self.launch_pass_env.iter();
        let launch = launch.filter(|(name, _)| !self.pass_env.contains_key(*name));
        let launch = launch.filter_map(|(name, value)| Some((name, value.as_ref()?)));
        launch
            .chain(&self.pass_env)
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    /// The environment of a command that the driver starts: the host's variables
    /// of the def, and `cas`.
    fn child_env(&self, cas: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
        let mut env = self.launch_env();
        env.extend(cas.iter().cloned());
        env
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    /// The default, for an absent `mode` and for `""`.
    #[default]
    Wrap,
    Session,
}

/// Decoded by hand rather than `#[derive(SpecEnum)]`: `""` is accepted as the
/// default, and an unknown mode is told what each one does. The schema comes
/// from the same table as the parse.
impl FromSpecValue for Mode {
    fn from_spec_value(v: &hcore::htvalue::Value) -> anyhow::Result<Self> {
        Self::parse(&String::from_spec_value(v)?)
    }

    /// What [`Mode::parse`] takes: every mode, and `""`.
    fn spec_param_type() -> ParamType {
        ParamType::one_of(Self::ALL.iter().map(|m| m.as_str()).chain([""]))
    }
}

impl Mode {
    /// Every mode; [`parse`](Self::parse) matches against their
    /// [`as_str`](Self::as_str) spellings.
    const ALL: [Self; 2] = [Self::Wrap, Self::Session];

    fn parse(raw: &str) -> anyhow::Result<Self> {
        // `""` is the default, as an absent `mode` is.
        if raw.is_empty() {
            return Ok(Self::Wrap);
        }
        Self::ALL
            .into_iter()
            .find(|m| m.as_str() == raw)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "devenv_runner: unknown mode {raw:?}; expected \"wrap\" (capture the \
                     environment, run targets locally in it) or \"session\" (hold one `devenv \
                     shell` open and run targets inside it)"
                )
            })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Wrap => "wrap",
            Self::Session => "session",
        }
    }
}

/// Every driver the devenv plugin exports, each under the local name its
/// `config()` reports. The cdylib exports exactly this list, and in-process
/// tests that stand the plugin up take it from here rather than from a copy.
///
/// The gcroots are in `state_dir`, the plugin's own directory. The plugin of an
/// older heph made them in `<home>/devenv-runner`. Those are left as they are:
/// they still keep what a cached `runner.json` names, and only the user deletes
/// them.
///
/// `has_recorded_env` says whether this heph has the feature `runner_json.recorded_env`.
pub fn managed_drivers(
    opts: &hplugin::config::Options,
    state_dir: &Path,
    has_recorded_env: bool,
) -> anyhow::Result<Vec<Box<dyn ManagedDriver>>> {
    let mut driver = Driver::from_options(opts, state_dir)?;
    driver.has_recorded_env = has_recorded_env;
    Ok(vec![Box::new(driver)])
}

#[derive(Debug)]
pub struct Driver {
    /// The `devenv` binary. From the driver's `bin:` option so a workspace can
    /// pin it; `devenv` off `PATH` otherwise.
    devenv_bin: String,
    /// Whether this heph has the feature `runner_json.recorded_env`. Only this decides between
    /// the current format and [`older_heph`].
    has_recorded_env: bool,
    /// What a test has instead of heph's own environment.
    host_env: Option<BTreeMap<String, OsString>>,
    /// The user's home folder and the one for temporary files.
    home: Option<PathBuf>,
    temp: PathBuf,
    /// The `nix` that roots the environment, found on the `PATH` that `devenv` is
    /// found on. Never hashed: it decides what is kept alive, not what
    /// `runner.json` says.
    nix_bin: String,
    /// `<state_dir>/gcroots`. One root per runner address.
    gcroots_dir: PathBuf,
    /// The store `runner.json` is scanned for; [`NIX_STORE_DIR`] outside tests.
    store_dir: String,
}

impl Driver {
    /// A driver keeping its gcroots in `state_dir`, the plugin's own directory. It
    /// needs a heph that has the feature `runner_json.recorded_env`.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            devenv_bin: "devenv".to_string(),
            has_recorded_env: true,
            host_env: None,
            home: std::env::home_dir(),
            temp: std::env::temp_dir(),
            nix_bin: "nix".to_string(),
            gcroots_dir: state_dir.join(GCROOTS_SUBDIR),
            store_dir: NIX_STORE_DIR.to_string(),
        }
    }

    pub fn from_options(opts: &hplugin::config::Options, state_dir: &Path) -> anyhow::Result<Self> {
        let mut driver = Self::new(state_dir);
        hplugin::config::deny_unknown("devenv_runner driver", opts, &["bin"])?;
        let bin: Option<String> = hplugin::config::decode_opt(opts, "devenv_runner driver", "bin")?;
        if let Some(bin) = bin.filter(|b| !b.is_empty()) {
            driver.devenv_bin = bin;
        }
        Ok(driver)
    }

    /// The variable `name` of heph's own environment.
    fn host_var(&self, name: &str) -> Option<OsString> {
        match &self.host_env {
            Some(env) => env.get(name).cloned(),
            None => std::env::var_os(name),
        }
    }

    /// The CA variables for the commands that may download: those of the run's
    /// bundle, or else the host's own. A variable that `pass_env` passes keeps
    /// its value.
    ///
    /// Read at run and never at parse, because nothing of it may be in the def.
    fn ca_settings(&self, def: &DevenvDef, ca_bundle: Option<&Path>) -> Vec<(OsString, OsString)> {
        let names = match ca_bundle {
            Some(_) => CA_BUNDLE_VARS,
            None => CA_VARS,
        };
        names
            .iter()
            .filter(|name| !def.pass_env.contains_key(**name))
            .filter_map(|name| {
                let value = match ca_bundle {
                    Some(bundle) => bundle.as_os_str().to_owned(),
                    None => self.host_var(name)?,
                };
                Some((OsString::from(name), value))
            })
            .collect()
    }
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "runner".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        TargetSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = TargetSpec::from(&req.target_spec.config)?;
        let pkg = req.target_spec.addr.package.clone();
        check_root(&spec.root)?;

        // Snapshotted here, not read in `run`: these are *inputs*, and hashing
        // them is what makes a changed `NIX_PATH` re-derive the environment
        // instead of serving one captured against the old channel.
        let def = self.def(&spec)?;

        let mut h = Xxh3::new();
        h.update(b"devenv_runner");
        let version = match self.has_recorded_env {
            true => FORMAT_VERSION,
            false => older_heph::FORMAT_VERSION,
        };
        h.update(&version.to_le_bytes());
        h.update(format!("{:?}", def.mode).as_bytes());
        // `Hash` puts a boundary after each string, `update` does not.
        def.root.hash(&mut h);
        def.profile.hash(&mut h);
        self.devenv_bin.hash(&mut h);
        def.pass_env.hash(&mut h);
        if self.has_recorded_env {
            def.shell_names.hash(&mut h);
            def.launch_pass_env.hash(&mut h);
            def.runtime_pass_env.hash(&mut h);
            // Another devenv can open another environment, which a session refuses.
            // The runner is cached only on this machine, so its own hash may have a
            // path of it. `runner.json` may not.
            let (bin, env) = (self.devenv_bin.clone(), def.launch_env());
            let path = hcore::blocking::run(move || resolved_bin(&bin, &env)).await;
            if let Some(path) = path {
                path.hash(&mut h);
            }
        }
        let hash = format!("{:x}", h.digest()).into_bytes();

        let inputs = spec
            .deps
            .iter()
            .map(|d| {
                Ok(Input {
                    dep_name: String::new(),
                    r#ref: TargetAddr::parse(d, &pkg)?,
                    mode: InputMode::Standard,
                    origin: InputOrigin::Deps,
                    // A set: devenv reads each file at its own path in the
                    // sandbox, and two deps staging one path are refused.
                    origin_id: "deps".to_string(),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let out_path = hmodel::htpkg::join_rel_checked(pkg.as_str(), OUT_FILE)
            .with_context(|| format!("resolving {OUT_FILE} in package {pkg}"))?;

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutPath {
                        content: Content::FilePath(out_path),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                // Cached locally, never remotely. A `wrap` environment names nix
                // store paths, which another machine may not have.
                cache: CacheConfig::on(false),
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<DevenvDef>().clone();
        // Under `log_capture` the request's writers are the run's log. An older
        // host gets no log from this driver.
        let mut log = req
            .request
            .log_capture
            .then(|| RunLog::from_request(&mut req.request, "log.txt"));

        // The devenv root, inside the sandbox: the declared deps were
        // materialized here, so this is the copy whose content the build
        // depends on.
        let root = if def.root.is_empty() {
            req.sandbox_pkg_dir.clone()
        } else {
            req.sandbox_pkg_dir.join(&def.root)
        };

        let package = req.request.target.addr.package.as_str();
        let cwd = launch_cwd(package, &def.root);
        let project = req.request.tree_root_path.join(package).join(&def.root);
        let folders = [
            ("project", Some(root.clone())),
            ("project", Some(project)),
            ("workspace", Some(req.sandbox_ws_dir.clone())),
            ("workspace", Some(req.request.tree_root_path.clone())),
            ("sandbox", Some(req.sandbox_dir.clone())),
            ("home", self.home.clone()),
            ("temp", Some(self.temp.clone())),
        ];
        let cas = self.ca_settings(&def, req.request.ca_bundle.as_deref());
        let place = Place {
            root: &root,
            declared: &req.sandbox_ws_dir,
            folders: folders
                .into_iter()
                .filter_map(|(label, path)| Some(Folder { label, path: path? }))
                .collect(),
        };
        let (fingerprint, config) = self
            .environment(place, &def, cwd, &cas, log.as_mut(), ctoken)
            .await
            .with_context(|| {
                format!(
                    "resolving the devenv environment in {root:?}. Both runner modes need it: \
                     `wrap` uses it directly, and `session` needs its digest as the fingerprint \
                     every consumer's cache key rests on."
                )
            })?;

        let mut doc = serde_json::json!({
            "version": 1,
            "fingerprint": fingerprint,
            "runner": match def.mode { Mode::Wrap => "wrap", Mode::Session => "session" },
            "config": config,
        });
        // An older heph refuses a file with a field that it does not know.
        if self.has_recorded_env {
            doc.as_object_mut()
                .context("runner.json is an object")?
                .insert("failure_hint".to_string(), FAILURE_HINT.into());
        }

        let bytes = serde_json::to_vec_pretty(&doc).context("encoding runner.json")?;

        // Rooted before the file is written, so a run that cannot keep what the
        // file names alive leaves no file behind.
        let host_paths = self
            .root_store_paths(
                &bytes,
                def.child_env(&cas),
                &req.request.target.addr.hash_str(),
                &req.sandbox_dir,
                log.as_mut(),
                ctoken,
            )
            .await
            .context("rooting the runner's store paths failed")?;

        let out = req.sandbox_pkg_dir.join(OUT_FILE);
        tokio::fs::write(&out, &bytes)
            .await
            .with_context(|| format!("write {out:?}"))?;

        Ok(ManagedRunResponse {
            host_paths,
            artifacts: vec![],
        })
    }
}

impl Driver {
    /// What the options say, with the host's values of the variables they name.
    fn def(&self, spec: &TargetSpec) -> anyhow::Result<DevenvDef> {
        let host = |name: &String| self.host_var(name)?.into_string().ok();
        let or_default = |names: &[String]| match names {
            [] => DEFAULT_LAUNCH_PASS_ENV
                .iter()
                .map(ToString::to_string)
                .collect(),
            names => names.to_vec(),
        };
        let snapshot = |names: Vec<String>| {
            let set = names.into_iter().filter_map(|n| host(&n).map(|v| (n, v)));
            set.collect::<BTreeMap<_, _>>()
        };
        let is_ca = |name: &String| CA_VARS.contains(&name.as_str());
        let mut def = DevenvDef {
            mode: spec.mode,
            root: spec.root.clone(),
            profile: spec.profile.clone(),
            pass_env: BTreeMap::new(),
            shell_names: BTreeSet::new(),
            launch_pass_env: BTreeMap::new(),
            runtime_pass_env: BTreeSet::new(),
        };
        if !self.has_recorded_env {
            older_heph::check_options(spec)?;
            def.pass_env = snapshot(or_default(&spec.pass_env));
            return Ok(def);
        }

        for name in &spec.pass_env {
            // devenv takes the names as one list with commas.
            anyhow::ensure!(
                !name.is_empty() && !name.contains([',', '=']),
                "devenv_runner: {name:?} in `pass_env` is not the name of a variable"
            );
            anyhow::ensure!(
                !spec.runtime_pass_env.contains(name),
                "devenv_runner: {name:?} is in `pass_env` and in `runtime_pass_env`. The first \
                 puts its value in cache keys and the second keeps it out. Keep only one."
            );
        }
        for (option, names) in [
            ("pass_env", &spec.pass_env),
            ("runtime_pass_env", &spec.runtime_pass_env),
        ] {
            for name in names {
                anyhow::ensure!(
                    recorded::never_passed().all(|never| never != name),
                    "devenv_runner: {name:?} in `{option}` has no effect. The variable differs per \
                     run, project or machine, so targets never get it from the runner. Remove it."
                );
            }
        }
        // No key may have a CA, so targets get these from the host when they run.
        let (cas, shell): (BTreeSet<String>, BTreeSet<String>) =
            spec.pass_env.iter().cloned().partition(is_ca);
        def.shell_names = shell;
        for name in &def.shell_names {
            // Left out, it would be missing in targets with no sign of it. The value
            // can be a secret, so the error does not show it.
            anyhow::ensure!(
                self.host_var(name)
                    .is_none_or(|value| value.to_str().is_some()),
                "devenv_runner: the value of {name:?}, which is in `pass_env`, is not UTF-8, so \
                 runner.json cannot hold it"
            );
        }
        def.pass_env = snapshot(def.shell_names.iter().cloned().collect());
        let launch = or_default(&spec.launch_pass_env).into_iter();
        // The def is in the runner's own key, which may have no CA. The run reads
        // these variables again.
        let launch = launch.map(|name| (host(&name).filter(|_| !is_ca(&name)), name));
        def.launch_pass_env = launch.map(|(value, name)| (name, value)).collect();
        def.runtime_pass_env = spec.runtime_pass_env.iter().cloned().chain(cas).collect();
        Ok(def)
    }

    /// The arguments of devenv that enter the environment. A command follows them.
    fn shell_args(&self, def: &DevenvDef) -> Vec<String> {
        let mut args = Vec::new();
        if !def.profile.is_empty() {
            args.extend(["--profile".to_string(), def.profile.clone()]);
        }
        args.push("shell".to_string());
        if self.has_recorded_env {
            let more = def.shell_names.iter().map(String::as_str);
            let names: Vec<&str> = CA_VARS.iter().copied().chain(more).collect();
            args.extend(["--clean".to_string(), names.join(",")]);
        }
        args.push("--".to_string());
        args
    }

    /// The fingerprint of the environment, and the runner-specific half of
    /// `runner.json`.
    ///
    /// The session is launched as the capture is, or the agent would refuse it.
    async fn environment(
        &self,
        place: Place<'_>,
        def: &DevenvDef,
        cwd: String,
        cas: &[(OsString, OsString)],
        log: Option<&mut RunLog<'_>>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<(String, serde_json::Value)> {
        let mut launch = vec![self.devenv_bin.clone()];
        launch.extend(self.shell_args(def));
        if !self.has_recorded_env {
            let env0 = self.capture_env(place.root, def, cas, log, ctoken);
            let captured = older_heph::parse_env0(&env0.await?);
            let config = older_heph::config(def, &launch, &cwd, &captured);
            return Ok((older_heph::fingerprint_of(&captured), config));
        }

        // Before the capture, because `enterShell` can write files.
        let files = match def.mode {
            Mode::Wrap => None,
            Mode::Session => {
                let dir = place.declared.to_owned();
                let hash = hcore::blocking::run(move || recorded::hash_files(&dir)).await;
                Some(hash.context("hashing the declared files")?)
            }
        };
        let env0 = self.capture_env(place.root, def, cas, log, ctoken);
        let capture = recorded::Capture {
            env0: recorded::printed_env(&env0.await?)?.to_vec(),
            folders: place.folders,
            files,
        };
        let def = def.clone();
        let (recorded, config) = hcore::blocking::run(move || {
            let recorded = Recorded::new(&def, capture);
            let config = recorded.config(&def, launch, cwd);
            (recorded, config)
        })
        .await;
        for warning in &recorded.warnings {
            tracing::warn!("{warning}");
        }
        Ok((recorded.fingerprint, config?))
    }

    /// Whether this devenv is too old to have the option `--clean`.
    ///
    /// devenv exits with 2 for an argument that it does not know, also before
    /// `--help`.
    async fn lacks_clean(
        &self,
        root: &Path,
        env: Vec<(OsString, OsString)>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> bool {
        let spec = proc_exec::Spec {
            program: PathBuf::from(&self.devenv_bin),
            args: ["shell", "--clean", "HOME", "--help"]
                .map(OsString::from)
                .into(),
            env,
            cwd: root.to_path_buf(),
            stdin: proc_exec::StdioSpec::Null,
            stdout: proc_exec::StdioSpec::Piped,
            stderr: proc_exec::StdioSpec::Piped,
            setsid: true,
            ctty: false,
        };
        let out = output_logging_stderr(None, spec, ctoken).await;
        out.is_ok_and(|out| out.status.code() == Some(USAGE_ERROR))
    }

    /// What the devenv shell prints of its environment, as `runner.json` records it.
    ///
    /// With `cas`, devenv runs twice. The first run has them, so nix can download
    /// on a network that intercepts TLS, and its stdout is thrown away. The second
    /// run has none of them and finds everything in the store. Only its stdout is
    /// recorded: neither the CAs nor whether there are any reach `runner.json`.
    async fn capture_env(
        &self,
        root: &Path,
        def: &DevenvDef,
        cas: &[(OsString, OsString)],
        mut log: Option<&mut RunLog<'_>>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Vec<u8>> {
        if cas.is_empty() {
            return self.shell_env(root, def, cas, log, ctoken).await;
        }
        self.shell_env(root, def, cas, log.as_deref_mut(), ctoken)
            .await?;
        self.shell_env(root, def, &[], log, ctoken)
            .await
            .map_err(|e| {
                if ctoken.is_cancelled() {
                    e
                } else {
                    e.context(RECORDED_RUN_WHY)
                }
            })
    }

    /// Print the environment of the devenv shell, which gets `cas` beside the
    /// host's variables of the def.
    ///
    /// `env -0`, not `env`: a value may contain a newline, and a capture split by
    /// line would hand targets a truncated variable.
    ///
    /// Under `log_capture` (`log` is `Some`) devenv's stderr, the output of
    /// building the shell, reaches the run's log as it is written. A failure is
    /// then the exit status with no log path. An older host keeps no log. The
    /// stdout is the environment, which can hold any `pass_env` value, so it
    /// never goes to the log on either host.
    async fn shell_env(
        &self,
        root: &Path,
        def: &DevenvDef,
        cas: &[(OsString, OsString)],
        log: Option<&mut RunLog<'_>>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Vec<u8>> {
        let print_env: &[&str] = match self.has_recorded_env {
            true => &recorded::PRINT_ENV,
            false => &["env", "-0"],
        };
        let args = self.shell_args(def).into_iter().map(OsString::from);
        let spec = proc_exec::Spec {
            program: PathBuf::from(&self.devenv_bin),
            args: args.chain(print_env.iter().map(OsString::from)).collect(),
            // Without `cas`, only the hashed snapshot. This makes the capture
            // reproducible: the shell that ran the build does not reach it.
            env: def.child_env(cas),
            cwd: root.to_path_buf(),
            stdin: proc_exec::StdioSpec::Null,
            stdout: proc_exec::StdioSpec::Piped,
            stderr: proc_exec::StdioSpec::Piped,
            setsid: true,
            ctty: false,
        };

        let captured = log.is_some();
        let out = output_logging_stderr(log, spec, ctoken)
            .await
            .with_context(|| format!("run `{} shell -- env -0`", self.devenv_bin))?;
        if !out.status.success() {
            let failure = exit_failure(
                &out,
                captured,
                format!("`{} shell` failed in {root:?}", self.devenv_bin),
            );
            let too_old = self.has_recorded_env
                && out.status.code() == Some(USAGE_ERROR)
                && self.lacks_clean(root, def.child_env(cas), ctoken).await;
            return Err(match too_old {
                true => failure.context(format!(
                    "`{} shell` does not have the option `--clean`, which keeps the variables of \
                     this machine out of the environment. Use a newer devenv: 2.4 has it",
                    self.devenv_bin
                )),
                false => failure,
            });
        }
        Ok(out.stdout)
    }

    /// Root one store path whose closure covers every store path `doc` (the
    /// `runner.json` bytes) names, and return it to be declared.
    ///
    /// # Which path
    ///
    /// A path this run builds itself: `builtins.toFile` over
    /// `builtins.storePath` of every store path `doc` names, so its references
    /// are exactly those paths and its closure covers them. `nix build
    /// --out-link` writes and roots it in one step, so a garbage collection
    /// never finds it without a root.
    ///
    /// None of devenv's own outputs covers what a captured environment names
    /// (measured on devenv 2.4):
    ///
    /// - `DEVENV_PROFILE` is the `packages` buildEnv. Its closure misses what
    ///   the shell sets outside `packages`: `stdenv`, a `RUST_SRC_PATH`, the
    ///   `-env` JSON.
    /// - `.devenv/gc/shell` (the `mkShell` output, devenv's own root) misses the
    ///   `-env` JSON that `out` names.
    /// - The `-env` JSON misses the `PATH` entries devenv's wrapper prepends for
    ///   its own closure (`devenv`, `cachix`, `nixd`).
    /// - None covers a store path that reaches the capture through `pass_env`,
    ///   such as a `PATH` inherited from an outer nix shell.
    ///
    /// Each is also a devenv implementation detail that differs between versions.
    /// The root depends only on what `runner.json` says.
    ///
    /// # What is scanned
    ///
    /// The output, not the capture. A `session` runner's file names its launch
    /// argv and the real tree, not the environment, so it roots only a `bin:`
    /// that is a store path. A file that names no store path roots nothing,
    /// declares nothing, and runs no `nix`.
    async fn root_store_paths(
        &self,
        doc: &[u8],
        env: Vec<(OsString, OsString)>,
        addr_hash: &str,
        sandbox_dir: &Path,
        log: Option<&mut RunLog<'_>>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Vec<HostPath>> {
        let text = std::str::from_utf8(doc).context("runner.json is not UTF-8")?;
        let tokens: Vec<String> = store_path_tokens(text, &self.store_dir)
            .into_iter()
            .map(str::to_owned)
            .collect();
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let store_dir_len = self.store_dir.len();
        let paths = hcore::blocking::run(move || resolve_store_paths(tokens, store_dir_len)).await;
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        tokio::fs::create_dir_all(&self.gcroots_dir)
            .await
            .with_context(|| format!("create gcroots dir {:?}", self.gcroots_dir))?;
        // One root per address: a run replaces the root its last run made, and
        // an entry whose path a GC then takes re-runs on its next hit.
        let gcroot = self.gcroots_dir.join(addr_hash);
        // `nix build --out-link` replaces a link into the store in place
        // (`LocalFSStore::addPermRoot`), so the last run's root holds until
        // the new one is written, and a failed build leaves it in place. If it
        // were removed first, nothing would be rooted for a while. Nix refuses
        // anything else at that path, such as a file or a link out of the
        // store. heph never writes those there; only they are cleared.
        let replaceable = match tokio::fs::read_link(&gcroot).await {
            Ok(target) => target.starts_with(&self.store_dir),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if !replaceable {
            tokio::fs::remove_file(&gcroot)
                .await
                .with_context(|| format!("remove {gcroot:?}, which is not a gcroot"))?;
        }

        // A file, not `--expr`: an environment can name hundreds of paths, and
        // Linux caps one argv string at 128 KiB.
        let expr_file = sandbox_dir.join(ROOT_EXPR_FILE);
        tokio::fs::write(&expr_file, root_expr(&paths))
            .await
            .with_context(|| format!("write {expr_file:?}"))?;

        let spec = proc_exec::Spec {
            program: PathBuf::from(&self.nix_bin),
            args: vec![
                OsString::from("--extra-experimental-features"),
                OsString::from("nix-command"),
                OsString::from("build"),
                // `builtins.storePath` is refused under pure evaluation.
                OsString::from("--impure"),
                OsString::from("--file"),
                expr_file.into_os_string(),
                OsString::from("--out-link"),
                gcroot.clone().into_os_string(),
                OsString::from("--print-out-paths"),
            ],
            // The hashed snapshot devenv ran under, so `nix` is found on the same
            // PATH and talks to the same store. The CAs too, because
            // `builtins.storePath` downloads a path that the store does not
            // hold as valid. They do not change what this command returns.
            env,
            cwd: sandbox_dir.to_path_buf(),
            stdin: proc_exec::StdioSpec::Null,
            stdout: proc_exec::StdioSpec::Piped,
            stderr: proc_exec::StdioSpec::Piped,
            setsid: true,
            ctty: false,
        };
        let captured = log.is_some();
        let out = output_logging_stderr(log, spec, ctoken)
            .await
            .with_context(|| format!("run `{} build` to root the environment", self.nix_bin))
            .map_err(|e| {
                let missing = e.chain().any(|c| {
                    c.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                });
                if missing {
                    let option = match self.has_recorded_env {
                        true => "launch_pass_env",
                        false => "pass_env",
                    };
                    e.context(format!(
                        "`{}` was not found on the runner's `{option}` PATH. A runner whose \
                         output names nix store paths needs it to root them: add the directory \
                         holding `nix` to the PATH its `{option}` passes, as `{}` is found \
                         there. {ROOT_WHY}",
                        self.nix_bin, self.devenv_bin
                    ))
                } else {
                    e
                }
            })?;
        if !out.status.success() {
            return Err(if captured {
                exit_failure(
                    &out,
                    true,
                    format!(
                        "`{} build` failed rooting {} store paths; its output is in the log. \
                         {ROOT_WHY}",
                        self.nix_bin,
                        paths.len()
                    ),
                )
            } else {
                // The cause first, then why the run needed it.
                let stderr = String::from_utf8_lossy(&out.stderr);
                let cause = match stderr.trim_end() {
                    "" => format!("`{} build` exited with {}", self.nix_bin, out.status),
                    stderr => stderr.to_owned(),
                };
                anyhow::anyhow!("{cause}\n{ROOT_WHY}")
            });
        }

        let printed = std::str::from_utf8(&out.stdout).context("nix build stdout is not UTF-8")?;
        let mut lines = printed.lines().filter(|l| !l.is_empty());
        let (Some(root), None) = (lines.next(), lines.next()) else {
            anyhow::bail!("nix build printed {printed:?}, expected exactly one store path");
        };
        anyhow::ensure!(
            root.strip_prefix(&self.store_dir)
                .is_some_and(|rest| rest.starts_with('/')),
            "nix build printed {root:?}, which is not under {}",
            self.store_dir
        );
        tracing::debug!(
            root,
            gcroot = %gcroot.display(),
            paths = paths.len(),
            "devenv_runner: rooted the store paths runner.json names"
        );
        Ok(vec![HostPath::new(root)?])
    }
}

/// The devenv root in the *real* tree, relative to the workspace's root: the
/// `cwd` of a session's launch.
///
/// A session outlives the runner target's sandbox, which is deleted as soon as
/// the target is cached, so the launch points at the workspace.
///
/// The path is relative because the bytes of `runner.json` are in the key of
/// every target that runs there. The session runner joins it to the workspace it
/// runs in. The workspace's root itself is `.`, since a session without a `cwd`
/// starts in `/`.
fn launch_cwd(package: &str, root: &str) -> String {
    match (package, root) {
        ("", "") => ".".to_owned(),
        (one, "") | ("", one) => one.to_owned(),
        (package, root) => format!("{package}/{root}"),
    }
}

/// Reject a `root` that would escape the sandbox.
///
/// `run` resolves the devenv root as `sandbox_pkg_dir.join(root)`, and
/// `PathBuf::join` *discards the base* when it gets an absolute path. So
/// `root = "/etc"` would evaluate a devenv outside the sandbox, and `..` would
/// climb out of it. Both would make the capture depend on files the target never
/// declared. The check is at parse so that the error names the field.
fn check_root(root: &str) -> anyhow::Result<()> {
    let path = std::path::Path::new(root);
    if path.is_absolute() {
        anyhow::bail!(
            "devenv_runner: `root` must be relative to the package, got the absolute path \
             {root:?}. An absolute root would evaluate a devenv outside the sandbox, against \
             files this target never declared."
        );
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        anyhow::bail!(
            "devenv_runner: `root` must stay inside the package, got {root:?}. A `..` component \
             climbs out of the sandbox, against files this target never declared."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::older_heph::{DEVENV_PROFILE, fingerprint_of, normalize_value, parse_env0};
    use super::*;

    #[test]
    fn modes_parse_with_wrap_as_the_default() {
        assert_eq!(Mode::parse("").expect("default"), Mode::Wrap);
        assert_eq!(Mode::parse("wrap").expect("wrap"), Mode::Wrap);
        assert_eq!(Mode::parse("session").expect("session"), Mode::Session);
    }

    /// The schema lists exactly what `Mode::parse` takes, `""` included, so the
    /// LSP never flags a valid mode. An absent `mode` is the default.
    #[test]
    fn mode_schema_is_the_literals_parse_takes() {
        let absent = TargetSpec::from(&Default::default()).expect("absent mode");
        assert_eq!(absent.mode, Mode::Wrap);
        let schema = TargetSpec::schema();
        let ty = &schema
            .fields
            .iter()
            .find(|f| f.name == "mode")
            .expect("mode field")
            .ty;
        assert_eq!(ty.literals(), vec!["wrap", "session", ""]);
        for l in ty.literals() {
            Mode::parse(l).unwrap_or_else(|e| panic!("schema lists {l:?}: {e:#}"));
        }
        assert!(!ty.matches(&hcore::htvalue::Value::String("agent".to_string())));
        Mode::parse("agent").expect_err("near-miss refused");
    }

    fn def(mode: Mode) -> DevenvDef {
        DevenvDef {
            mode,
            root: String::new(),
            profile: String::new(),
            pass_env: BTreeMap::new(),
            shell_names: BTreeSet::new(),
            launch_pass_env: BTreeMap::new(),
            runtime_pass_env: BTreeSet::new(),
        }
    }

    fn captured() -> BTreeMap<String, String> {
        BTreeMap::from([("APP_CHANNEL".to_string(), "stable".to_string())])
    }

    /// Each mode carries the environment the way that mode can use it.
    ///
    /// `wrap` spawns targets here, so the environment has to be data. `session`
    /// puts an agent inside the environment, so the agent's own `environ` is the
    /// environment, and a declared copy could differ from it. In both modes the
    /// consumer's cache key rests on the fingerprint of the same capture.
    ///
    /// What `session` does carry is the launch's own environment: the
    /// `pass_env` snapshot the capture ran under, never the captured result.
    #[test]
    fn wrap_carries_the_environment_and_session_carries_the_way_in() {
        let mut d = Driver::new(Path::new("/home"));
        d.has_recorded_env = false;
        let config = |def: &DevenvDef| {
            let mut launch = vec![d.devenv_bin.clone()];
            launch.extend(d.shell_args(def));
            older_heph::config(def, &launch, &launch_cwd("pkg", ""), &captured())
        };

        let wrap = config(&def(Mode::Wrap));
        assert_eq!(wrap["env"]["APP_CHANNEL"], "stable");

        let mut session_def = def(Mode::Session);
        session_def.pass_env = BTreeMap::from([("PATH".to_string(), "/host/bin".to_string())]);
        let session = config(&session_def);
        assert_eq!(session["cwd"], "pkg");
        assert_eq!(
            session["launch"],
            serde_json::json!(["devenv", "shell", "--"])
        );
        assert_eq!(
            session["launch_env"],
            serde_json::json!({"PATH": "/host/bin"}),
            "the launch runs under the capture's input snapshot, not the captured environment"
        );
    }

    #[test]
    fn an_unknown_mode_explains_both_options() {
        let err = Mode::parse("agent").expect_err("must reject");
        let msg = format!("{err:#}");
        assert!(msg.contains("wrap"), "{msg}");
        assert!(msg.contains("session"), "{msg}");
    }

    /// `env -0`, because a value may contain a newline and a capture split by
    /// line would hand the target half of it.
    #[test]
    fn env0_survives_a_newline_in_a_value() {
        let raw = b"A=1\nstill-a\0B=2\0";
        let env = parse_env0(raw);
        assert_eq!(env.get("A").map(String::as_str), Some("1\nstill-a"));
        assert_eq!(env.get("B").map(String::as_str), Some("2"));
    }

    /// Per-process noise must not reach the capture: it would move the runner's
    /// hashout on every invocation, and every consumer would always miss, with
    /// no error.
    #[test]
    fn per_process_noise_is_dropped() {
        let raw = b"PWD=/a\0SHLVL=3\0_=/usr/bin/env\0OLDPWD=/b\0KEEP=yes\0";
        let env = parse_env0(raw);
        assert_eq!(env.keys().collect::<Vec<_>>(), vec!["KEEP"]);
    }

    /// The parts of a real devenv capture that are not deterministic. Any one of
    /// them makes every consumer in the workspace always miss, with no error.
    #[test]
    fn the_volatile_parts_of_a_real_capture_are_dropped() {
        let raw = b"DEVENV_ROOT=/tmp/a\0DEVENV_DOTFILE=/tmp/a/.devenv\0DEVENV_STATE=/tmp/a/.devenv/state\0DEVENV_RUNTIME=/tmp/devenv-c555f66\0DEVENV_TASK_FILE=/nix/store/zzz-tasks.json\0DEVENV_CMDLINE=shell -- env -0\0DEVENV_PROFILE=/nix/store/qb2i0-devenv-profile\0KEEP=yes\0";
        let env = parse_env0(raw);
        assert_eq!(
            env.keys().collect::<Vec<_>>(),
            vec!["DEVENV_PROFILE", "KEEP"],
            "only the content-addressed profile and real variables survive"
        );
    }

    /// `-frandom-seed` is *inside* `NIX_CFLAGS_COMPILE`, so no filter on names can
    /// see it. If it stays in, two evaluations of an identical environment
    /// differ.
    #[test]
    fn the_random_seed_is_stripped_from_inside_a_value() {
        let a = normalize_value("-frandom-seed=35f61pidv5 -isystem /nix/store/x/include");
        let b = normalize_value("-frandom-seed=wqqzvajh47 -isystem /nix/store/x/include");
        assert_eq!(a, b);
        assert_eq!(a, "-isystem /nix/store/x/include");
    }

    #[test]
    fn a_value_without_a_seed_is_untouched() {
        let v = "-isystem  /nix/store/x/include";
        assert_eq!(normalize_value(v), v);
    }

    /// The profile is a content-addressed store path, so it is the same on every
    /// machine and in every directory for a given environment. A digest of the
    /// whole environment is not, however carefully filtered.
    #[test]
    fn the_fingerprint_prefers_the_profile_store_path() {
        let env = BTreeMap::from([
            (
                DEVENV_PROFILE.to_string(),
                "/nix/store/qb2i0ily2jm27sv7qckfs8sjsylnrp5n-devenv-profile".to_string(),
            ),
            ("PATH".to_string(), "/whatever".to_string()),
        ]);
        assert_eq!(
            fingerprint_of(&env),
            "devenv:qb2i0ily2jm27sv7qckfs8sjsylnrp5n-devenv-profile"
        );

        // And it tracks the profile rather than the rest of the environment.
        let mut other = env.clone();
        other.insert("PATH".to_string(), "/different".to_string());
        assert_eq!(fingerprint_of(&env), fingerprint_of(&other));
    }

    #[test]
    fn an_empty_capture_still_fingerprints() {
        assert!(fingerprint_of(&BTreeMap::new()).starts_with("devenv:"));
    }

    /// The fingerprint must move when the environment does: a consumer's cache key
    /// rests on it.
    #[test]
    fn the_fingerprint_tracks_the_environment() {
        let a = BTreeMap::from([("PATH".to_string(), "/nix/store/aaa/bin".to_string())]);
        let b = BTreeMap::from([("PATH".to_string(), "/nix/store/bbb/bin".to_string())]);
        assert_ne!(fingerprint_of(&a), fingerprint_of(&b));
        assert_eq!(fingerprint_of(&a), fingerprint_of(&a.clone()));
    }

    /// A variable appearing or vanishing is an environment change too.
    #[test]
    fn the_fingerprint_notices_an_added_variable() {
        let a = BTreeMap::from([("A".to_string(), "1".to_string())]);
        let mut b = a.clone();
        b.insert("B".to_string(), "2".to_string());
        assert_ne!(fingerprint_of(&a), fingerprint_of(&b));

        // Whatever bytes a value holds, it never reads as a second variable.
        let one = BTreeMap::from([("A".to_string(), "1\u{1f}B=2".to_string())]);
        assert_ne!(fingerprint_of(&one), fingerprint_of(&b));
    }

    /// `PathBuf::join` discards the base when given an absolute path, so an
    /// unchecked `root` is a silent sandbox escape rather than an error.
    #[test]
    fn an_escaping_root_is_rejected_at_parse() {
        for bad in ["/etc", "/", "../sibling", "nested/../../out"] {
            let err = match check_root(bad) {
                Ok(()) => panic!("`root = {bad:?}` escapes the sandbox and must be rejected"),
                Err(e) => format!("{e:#}"),
            };
            assert!(err.contains("root"), "{err}");
            assert!(err.contains("sandbox"), "{err}");
        }
    }

    #[test]
    fn a_relative_root_is_accepted() {
        for ok in ["", "tools", "tools/devenv", "./tools"] {
            check_root(ok).unwrap_or_else(|e| panic!("`root = {ok:?}` should be fine: {e:#}"));
        }
    }

    #[test]
    fn from_options_reads_the_binary_and_rejects_unknown_keys() {
        let mut opts = hplugin::config::Options::new();
        opts.insert(
            "bin".to_string(),
            serde_yaml::from_str("\"/nix/store/x/bin/devenv\"").expect("yaml"),
        );
        let d = Driver::from_options(&opts, Path::new("/state")).expect("options");
        assert_eq!(d.devenv_bin, "/nix/store/x/bin/devenv");
        assert_eq!(d.gcroots_dir, Path::new("/state/gcroots"));

        let mut bad = hplugin::config::Options::new();
        bad.insert("bogus".to_string(), serde_yaml::Value::Bool(true));
        Driver::from_options(&bad, Path::new("/home")).expect_err("unknown key must be rejected");
    }
}

/// Runs each test once for each [`Format`](log_tests::Format), as
/// `format_4::<name>` and `format_5::<name>`.
#[cfg(test)]
macro_rules! in_both_formats {
    (#[$test:meta] $($name:ident),+ $(,)?) => {
        in_both_formats!(@ format_4 Older #[$test] $($name)+);
        in_both_formats!(@ format_5 Current #[$test] $($name)+);
    };
    (@ $format:ident $variant:ident #[$test:meta] $($name:ident)+) => {
        mod $format {
            $(
                #[$test]
                async fn $name() {
                    super::$name(super::Format::$variant).await;
                }
            )+
        }
    };
}

#[cfg(test)]
mod linked_tests;

#[cfg(test)]
mod ca_tests;

#[cfg(test)]
mod run_tests;

/// Where devenv's output goes: its stderr is the run's log, its stdout (the
/// environment) is data and never the log.
#[cfg(test)]
mod log_tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hplugin::driver::RunRequest;
    use hplugin::error::ProcessFailed;
    use std::sync::Arc;

    in_both_formats!(
        #[tokio::test]
        root_and_profile_are_told_apart_in_the_def_hash,
        deps_are_inputs_declared_in_deps,
        runner_json_golden,
        devenv_progress_reaches_the_log_and_the_environment_never_does,
        a_failed_shell_is_logged_under_log_capture_and_unchanged_without,
    );

    /// Which heph runs the driver, and so which format it writes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Format {
        /// A heph without the feature `runner_json.recorded_env`: [`older_heph::FORMAT_VERSION`].
        Older,
        /// A heph with it: [`FORMAT_VERSION`].
        Current,
    }

    /// Write an executable `/bin/sh` script running `body` at `path`.
    pub(super) fn script(path: &std::path::Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir script dir");
        }
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// A stand-in `devenv` running `body` under `/bin/sh`, with its gcroots where
    /// an older heph's plugin had them in a home at `dir/home`, the store at
    /// `dir/store` and `nix` at `dir/nix` (which only a test that writes it has).
    pub(super) fn fake(format: Format, dir: &std::path::Path, body: &str) -> Driver {
        let driver = Driver::new(&dir.join("home/devenv-runner"));
        faked(driver, format, dir, body)
    }

    /// `driver` with what [`fake`] stands in for.
    pub(super) fn faked(
        mut driver: Driver,
        format: Format,
        dir: &std::path::Path,
        body: &str,
    ) -> Driver {
        driver.has_recorded_env = format == Format::Current;
        // The real folder for temporary files holds `dir`, so the driver would drop
        // each variable that names the store in `dir`.
        driver.home = Some(dir.join("user"));
        driver.temp = dir.join("tmp");
        let bin = dir.join("devenv");
        // The marks around the environment. An older heph's plugin ignores them.
        let start = r"printf '\0heph-env\0'";
        let end = r#"trap "printf '\\0heph-env-end\\0'" EXIT"#;
        script(&bin, &format!("{end}\n{start}\n{body}"));
        driver.devenv_bin = bin.to_string_lossy().into_owned();
        driver.nix_bin = dir.join("nix").to_string_lossy().into_owned();
        driver.store_dir = dir.join("store").to_string_lossy().into_owned();
        // The machine of a test may set a CA variable, and then devenv runs twice.
        let host = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v)));
        let host = host.filter(|(k, _)| !CA_VARS.contains(&k.as_str()));
        driver.host_env = Some(host.collect());
        driver
    }

    /// The runner target `//pkg:env`, parsed, with `mode` if one is given.
    pub(super) async fn parse(driver: &dyn ManagedDriver, mode: Option<&str>) -> TargetDef {
        let config = mode.map(|m| ("mode", hcore::htvalue::Value::String(m.to_string())));
        parse_config(driver, "//pkg:env", config).await
    }

    /// The runner target `addr`, parsed from `config`.
    pub(super) async fn parse_config(
        driver: &dyn ManagedDriver,
        addr: &str,
        config: impl IntoIterator<Item = (&str, hcore::htvalue::Value)>,
    ) -> TargetDef {
        try_parse(driver, addr, config).await.expect("parse")
    }

    /// [`parse_config`], which the driver can refuse.
    pub(super) async fn try_parse(
        driver: &dyn ManagedDriver,
        addr: &str,
        config: impl IntoIterator<Item = (&str, hcore::htvalue::Value)>,
    ) -> anyhow::Result<TargetDef> {
        let config = config.into_iter().map(|(k, v)| (k.to_string(), v));
        let parse = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(hplugin::provider::TargetSpec {
                addr: hmodel::htaddr::parse_addr(addr).expect("addr"),
                driver: "devenv_runner".to_string(),
                config: config.collect(),
                ..Default::default()
            }),
        };
        let parsed = driver.parse(parse, &StdCancellationToken::new()).await?;
        Ok(parsed.target_def)
    }

    /// The two configs put the same bytes one after the other.
    async fn root_and_profile_are_told_apart_in_the_def_hash(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let driver = fake(format, dir.path(), "exit 0");
        let hash = async |root: &str, profile: &str| {
            let string = |v: &str| hcore::htvalue::Value::String(v.to_string());
            let parse = ParseRequest {
                request_id: "test".to_string(),
                target_spec: Arc::new(hplugin::provider::TargetSpec {
                    addr: hmodel::htaddr::parse_addr("//pkg:env").expect("addr"),
                    driver: "devenv_runner".to_string(),
                    config: std::collections::HashMap::from([
                        ("root".to_string(), string(root)),
                        ("profile".to_string(), string(profile)),
                    ]),
                    ..Default::default()
                }),
            };
            driver
                .parse(parse, &StdCancellationToken::new())
                .await
                .expect("parse")
                .target_def
                .hash
        };
        assert_ne!(hash("env", "ci").await, hash("en", "vci").await);
    }

    /// Each of `deps` is an input a failure names as declared in `deps`. They
    /// are a set, so they share an id.
    async fn deps_are_inputs_declared_in_deps(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let driver = fake(format, dir.path(), "exit 0");
        let parse = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(hplugin::provider::TargetSpec {
                addr: hmodel::htaddr::parse_addr("//pkg:env").expect("addr"),
                driver: "devenv_runner".to_string(),
                config: std::collections::HashMap::from([(
                    "deps".to_string(),
                    hcore::htvalue::Value::List(vec![
                        hcore::htvalue::Value::String(":a".to_string()),
                        hcore::htvalue::Value::String("//other:b".to_string()),
                    ]),
                )]),
                ..Default::default()
            }),
        };
        let def = driver
            .parse(parse, &StdCancellationToken::new())
            .await
            .expect("parse")
            .target_def;
        let got: Vec<(String, InputOrigin, &str)> = def
            .inputs
            .iter()
            .map(|i| (i.r#ref.r#ref.format(), i.origin, i.origin_id.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("//pkg:a".to_string(), InputOrigin::Deps, "deps"),
                ("//other:b".to_string(), InputOrigin::Deps, "deps"),
            ]
        );
    }

    /// Run `driver`; returns the result and what reached the request's stdout
    /// and stderr writers.
    pub(super) async fn run(
        driver: &Driver,
        dir: &std::path::Path,
        log_capture: bool,
    ) -> (anyhow::Result<ManagedRunResponse>, String, String) {
        run_mode(driver, dir, log_capture, None).await
    }

    /// [`run`], in `mode`.
    pub(super) async fn run_mode(
        driver: &dyn ManagedDriver,
        dir: &std::path::Path,
        log_capture: bool,
        mode: Option<&str>,
    ) -> (anyhow::Result<ManagedRunResponse>, String, String) {
        let def = parse(driver, mode).await;
        run_def(driver, dir, log_capture, &def).await
    }

    /// [`run`], of the target `def`.
    pub(super) async fn run_def(
        driver: &dyn ManagedDriver,
        dir: &std::path::Path,
        log_capture: bool,
        def: &TargetDef,
    ) -> (anyhow::Result<ManagedRunResponse>, String, String) {
        let ctoken = StdCancellationToken::new();
        run_with_cas(driver, dir, log_capture, def, None, &ctoken).await
    }

    /// [`run_def`], with the CA bundle that the engine gives the run.
    pub(super) async fn run_with_cas(
        driver: &dyn ManagedDriver,
        dir: &std::path::Path,
        log_capture: bool,
        def: &TargetDef,
        ca_bundle: Option<&Path>,
        ctoken: &StdCancellationToken,
    ) -> (anyhow::Result<ManagedRunResponse>, String, String) {
        let id = "test".to_string();
        let sandbox = dir.join("sandbox");
        let pkg = sandbox.join("ws").join(def.addr.package.as_str());
        std::fs::create_dir_all(&pkg).expect("mkdir pkg");
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        let mut request = RunRequest::new(&id, def, &sandbox);
        request.tree_root_path = dir.join("ws");
        // The engine sets it for each run. Without it, the run of a loaded
        // plugin's driver is refused.
        request.hashin = Some("k");
        request.log_capture = log_capture;
        request.ca_bundle = ca_bundle.map(Path::to_owned);
        request.stdout = Some(&mut out);
        request.stderr = Some(&mut err);
        let req = ManagedRunRequest {
            request,
            sandbox_dir: sandbox.clone(),
            sandbox_ws_dir: sandbox.join("ws"),
            sandbox_pkg_dir: pkg,
            inputs: vec![],
        };
        let res = driver.run(req, ctoken).await;
        (
            res,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    /// The bytes of a `runner.json`, which are in the key of every target that
    /// runs there: they name neither the workspace's root nor heph's home, so
    /// two checkouts, on two machines, share those keys.
    ///
    /// The whole file of format 5 is in `run_tests/`.
    async fn runner_json_golden(format: Format) {
        use hcore::htvalue::Value;

        let dir = tempfile::tempdir().expect("tempdir");
        let driver = fake(format, dir.path(), "printf 'APP_CHANNEL=stable\\0'");
        let runner_json = async |addr: &str, mode: &str, root: &str| {
            let string = |v: &str| Value::String(v.to_string());
            // A variable nobody sets: the default ones are this machine's, and
            // `launch_env` holds those on purpose, as the def hash does.
            let unset = Value::List(vec![string("HEPH_DEVENV_GOLDEN_UNSET")]);
            let config = [
                ("mode", string(mode)),
                ("root", string(root)),
                ("pass_env", unset),
            ];
            let def = parse_config(&driver, addr, config).await;
            // The copy that the environment is read in.
            let ws = dir.path().join("sandbox/ws");
            let pkg = ws.join(def.addr.package.as_str());
            std::fs::create_dir_all(pkg.join(root)).expect("mkdir root");
            let (res, _, _) = run_def(&driver, dir.path(), true, &def).await;
            res.expect("run");
            let text = std::fs::read_to_string(pkg.join(OUT_FILE)).expect("runner.json");
            let text = text.replace(&driver.devenv_bin, "<devenv>");
            // Both the root and the home of these tests are below it.
            let machine = dir.path().to_string_lossy();
            assert!(!text.contains(&*machine), "{machine} is in {text}");
            text
        };

        let places = [
            ("//:env", "", "."),
            ("//:env", "nix/dev", "nix/dev"),
            ("//pkg/a:env", "", "pkg/a"),
            ("//pkg/a:env", "nix/dev", "pkg/a/nix/dev"),
        ];
        let wrap = runner_json("//pkg:env", "wrap", "nix").await;
        if format == Format::Current {
            assert!(wrap.contains(r#""APP_CHANNEL": "stable""#), "{wrap}");
            for (addr, root, cwd) in places {
                let json = runner_json(addr, "session", root).await;
                let json: serde_json::Value = serde_json::from_str(&json).expect("json");
                assert_eq!(json["config"]["cwd"], cwd, "{addr}");
            }
            return;
        }

        assert_eq!(
            wrap,
            r#"{
  "config": {
    "env": {
      "APP_CHANNEL": "stable"
    }
  },
  "fingerprint": "devenv:3ccc6658b07017a4",
  "runner": "wrap",
  "version": 1
}"#
        );
        for (addr, root, cwd) in places {
            let want = r#"{
  "config": {
    "cwd": "CWD",
    "launch": [
      "<devenv>",
      "shell",
      "--"
    ],
    "launch_env": {}
  },
  "fingerprint": "devenv:3ccc6658b07017a4",
  "runner": "session",
  "version": 1
}"#
            .replace("CWD", cwd);
            assert_eq!(runner_json(addr, "session", root).await, want, "{addr}");
        }
    }

    /// Under `log_capture` building the shell reaches the log; the environment
    /// (stdout, which may hold a secret) never does, and still becomes the
    /// runner config.
    async fn devenv_progress_reaches_the_log_and_the_environment_never_does(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let driver = fake(
            format,
            dir.path(),
            "echo 'building shell' >&2; printf 'APP_CHANNEL=stable\\0TOKEN=env-secret-value\\0'",
        );
        let (res, out, err) = run(&driver, dir.path(), true).await;
        let res = res.expect("run");
        assert!(res.artifacts.is_empty(), "no Log artifact crosses");
        assert_eq!(err, "building shell\n");
        assert_eq!(out, "", "the environment is data, never the log");
        let doc = std::fs::read_to_string(dir.path().join("sandbox/ws/pkg").join(OUT_FILE))
            .expect("runner.json");
        assert!(
            doc.contains("env-secret-value"),
            "the capture still lands: {doc}"
        );
        assert!(!dir.path().join("sandbox/log.txt").exists());
    }

    /// A failed shell under `log_capture`: devenv's stderr is in the log, and
    /// the error is the exit status, naming no log path and not repeating it.
    /// Under an older host the error has stderr in its message, and the writers
    /// see nothing.
    async fn a_failed_shell_is_logged_under_log_capture_and_unchanged_without(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let driver = fake(
            format,
            dir.path(),
            "echo 'error: devenv.nix is broken' >&2; printf 'PARTIAL=env\\0'; exit 1",
        );
        let (res, out, err) = run(&driver, dir.path(), true).await;
        let Err(e) = res else {
            panic!("the shell fails")
        };
        assert!(
            e.chain()
                .any(|c| c.downcast_ref::<ProcessFailed>().is_some()),
            "{e:#}"
        );
        assert!(hplugin::error::failure_log(&e).is_none(), "{e:#}");
        let msg = format!("{e:#}");
        assert!(msg.contains("shell` failed in"), "{msg}");
        assert!(!msg.contains("devenv.nix is broken"), "{msg}");
        assert_eq!(err, "error: devenv.nix is broken\n");
        assert_eq!(out, "", "even a failed shell's stdout is never the log");

        let (res, out, err) = run(&driver, dir.path(), false).await;
        let Err(e) = res else {
            panic!("the shell fails")
        };
        let msg = format!("{e:#}");
        assert!(
            msg.contains("failed in") && msg.contains("devenv.nix is broken"),
            "{msg}"
        );
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
    }
}

/// The run roots one store path covering every store path `runner.json` names,
/// and declares exactly that one. A fake `nix` stands in for the real one: it
/// writes the root as `builtins.toFile` would (one line per reference) and
/// makes the out-link, so the root's references are readable back.
#[cfg(test)]
mod root_tests {
    use super::log_tests::{Format, fake, parse, run, run_mode, script};
    use super::*;

    in_both_formats!(
        #[tokio::test]
        every_store_path_runner_json_names_is_in_the_declared_closure,
        declares_exactly_the_covering_path_and_roots_it_under_home,
        an_output_naming_no_store_path_roots_nothing_and_runs_no_nix,
        a_session_runner_roots_what_its_launch_names_not_the_capture,
        rooting_reaches_neither_the_def_hash_nor_runner_json,
        a_failed_root_fails_the_run_and_writes_no_runner_json,
        what_nix_would_refuse_at_the_gcroot_is_cleared,
        missing_nix_fails_with_a_clear_message,
    );

    /// A valid hash part: nix32 rotated by `n`.
    fn hash(n: usize) -> String {
        let mut h = NIX32.to_vec();
        h.rotate_left(n % NIX32.len());
        String::from_utf8(h).expect("ascii")
    }

    /// The store path the fake `nix` writes the root to.
    pub(super) fn root_path(dir: &Path) -> String {
        format!("{}/{}-{ROOT_NAME}", dir.join("store").display(), hash(31))
    }

    /// A fake `nix` at `dir/nix` that records its argv in `dir/nix.args`, writes
    /// the root with the expression's store paths as its references, and links
    /// it at `--out-link`. Like `nix build --out-link` (checked against nix
    /// 2.34), it replaces a link into the store and refuses anything else there.
    pub(super) fn fake_nix(dir: &Path) {
        fake_nix_rooting_in(dir, dir);
    }

    /// [`fake_nix`] at `dir`, writing the root into `store_owner`'s store.
    fn fake_nix_rooting_in(dir: &Path, store_owner: &Path) {
        let root = root_path(store_owner);
        let args = dir.join("nix.args");
        script(
            &dir.join("nix"),
            &format!(
                r#"printf '%s\n' "$@" > '{args}'
file=; link=
while [ $# -gt 0 ]; do
  case "$1" in
    --file) file=$2; shift;;
    --out-link) link=$2; shift;;
  esac
  shift
done
grep '^  "' "$file" | tr -d ' "' > '{root}' || exit 1
if [ -e "$link" ] || [ -L "$link" ]; then
  case "$(readlink "$link")" in
    '{store}'/*) ;;
    *) echo "error: cannot create symlink \"$link\"; already exists" >&2; exit 1;;
  esac
fi
ln -sfn '{root}' "$link" || exit 1
echo '{root}'"#,
                args = args.display(),
                store = store_owner.join("store").display(),
            ),
        );
    }

    /// `//pkg:env`'s gcroot under `dir/home`.
    fn gcroot_of(dir: &Path) -> PathBuf {
        let addr_hash = hmodel::htaddr::parse_addr("//pkg:env")
            .expect("addr")
            .hash_str();
        dir.join("home/devenv-runner/gcroots").join(addr_hash)
    }

    /// A gcroot an earlier run left, linking a store path under `dir/store`;
    /// returns the gcroot and that path.
    pub(super) fn an_earlier_root(dir: &Path) -> (PathBuf, String) {
        let gcroot = gcroot_of(dir);
        let earlier = store_dir_path(dir, 9, "heph-devenv-env");
        std::fs::create_dir_all(gcroot.parent().expect("parent")).expect("mkdir gcroots");
        std::os::unix::fs::symlink(&earlier, &gcroot).expect("earlier gcroot");
        (gcroot, earlier)
    }

    /// The root's references, as the fake `nix` recorded them.
    fn references(root: &str) -> BTreeSet<String> {
        std::fs::read_to_string(root)
            .expect("read root")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// A store path under `dir/store` that exists, as a directory.
    fn store_dir_path(dir: &Path, n: usize, name: &str) -> String {
        let p = format!("{}/{}-{name}", dir.join("store").display(), hash(n));
        std::fs::create_dir_all(&p).expect("mkdir store path");
        p
    }

    /// A fake `devenv` body printing `env` as `env -0` would.
    fn print_env(env: &[(&str, String)]) -> String {
        let records: String = env.iter().map(|(k, v)| format!("{k}={v}\\0")).collect();
        format!("printf '{records}'")
    }

    /// A captured environment naming store paths everywhere a real one does: a
    /// `PATH` with `/bin` suffixes and a repeat, `-isystem`, a
    /// `-fmacro-prefix-map=<path>=<placeholder>` whose path is followed by a
    /// byte nix allows in a name, the profile, a file, a path that is not in
    /// the store, and a placeholder. Returns the body and the paths that exist.
    pub(super) fn env_naming_store_paths(dir: &Path) -> (String, BTreeSet<String>) {
        let bash = store_dir_path(dir, 0, "bash-5.3");
        let cc = store_dir_path(dir, 1, "clang-wrapper-21");
        let libc = store_dir_path(dir, 2, "libcxx-21-dev");
        let python = store_dir_path(dir, 3, "python3-3.14.8");
        let profile = store_dir_path(dir, 4, "devenv-profile");
        let json = format!(
            "{}/{}-devenv-shell-env",
            dir.join("store").display(),
            hash(5)
        );
        std::fs::write(&json, "{}").expect("write a store file");
        let store = dir.join("store").display().to_string();
        let gone = format!("{store}/{}-collected-1.0", hash(6));
        let placeholder = format!("{store}/{}-out", "e".repeat(STORE_HASH_LEN));
        let body = print_env(&[
            ("PATH", format!("{bash}/bin:{cc}/bin:/usr/bin:{bash}/bin")),
            (
                "NIX_CFLAGS_COMPILE",
                format!("-isystem {libc}/include -fmacro-prefix-map={python}={placeholder}"),
            ),
            ("DEVENV_PROFILE", profile.clone()),
            // Prose: the path is followed by a `.`, a byte nix allows in a name.
            ("MOTD", format!("profile at {profile}.")),
            ("SHELL_ENV", json.clone()),
            ("STALE", format!("{gone}/lib")),
        ]);
        let exist = [bash, cc, libc, python, profile, json]
            .into_iter()
            .collect();
        (body, exist)
    }

    /// The covering path's closure holds every store path `runner.json` names,
    /// and nothing it does not: each existing path once, an over-long read
    /// trimmed back to the path, the path that is not in the store and the
    /// placeholder left out.
    async fn every_store_path_runner_json_names_is_in_the_declared_closure(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (body, exist) = env_naming_store_paths(dir.path());
        let driver = fake(format, dir.path(), &body);
        fake_nix(dir.path());

        let (res, _, _) = run(&driver, dir.path(), false).await;
        let res = res.expect("run");
        let [root] = res.host_paths.as_slice() else {
            panic!("exactly one declared path: {:?}", res.host_paths)
        };
        let mut closure = references(root.as_str());
        closure.insert(root.as_str().to_owned());

        let doc = std::fs::read_to_string(dir.path().join("sandbox/ws/pkg").join(OUT_FILE))
            .expect("runner.json");
        for path in &exist {
            assert!(doc.contains(path.as_str()), "the fixture names {path}");
            assert!(
                closure.contains(path),
                "{path} is named but outside the closure"
            );
        }
        assert_eq!(
            references(root.as_str()),
            exist,
            "the root references exactly what runner.json names and the store has"
        );
    }

    /// The declared path is the one `nix build` printed and rooted, and the root
    /// is a link to it at `<home>/devenv-runner/gcroots/<addr hash>`. A link an
    /// earlier run left there is replaced, not refused.
    async fn declares_exactly_the_covering_path_and_roots_it_under_home(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (body, _) = env_naming_store_paths(dir.path());
        let driver = fake(format, dir.path(), &body);
        fake_nix(dir.path());
        let (gcroot, _) = an_earlier_root(dir.path());

        let (res, _, _) = run(&driver, dir.path(), false).await;
        let res = res.expect("run");

        let root = root_path(dir.path());
        assert_eq!(
            res.host_paths
                .iter()
                .map(HostPath::as_str)
                .collect::<Vec<_>>(),
            [root.as_str()]
        );
        assert_eq!(
            std::fs::read_link(&gcroot).expect("gcroot"),
            Path::new(&root),
            "the gcroot links the declared path"
        );
        let args = std::fs::read_to_string(dir.path().join("nix.args")).expect("nix ran");
        let args: Vec<&str> = args.lines().collect();
        for want in ["build", "--impure", "--print-out-paths"] {
            assert!(args.contains(&want), "{want} in {args:?}");
        }
        let link = args
            .iter()
            .position(|a| *a == "--out-link")
            .and_then(|i| args.get(i + 1));
        assert_eq!(link, Some(&gcroot.to_str().expect("utf-8")));
    }

    /// A `runner.json` naming no store path costs nothing: no `nix`, no gcroot,
    /// nothing declared.
    async fn an_output_naming_no_store_path_roots_nothing_and_runs_no_nix(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let driver = fake(
            format,
            dir.path(),
            "printf 'APP_CHANNEL=stable\\0PATH=/usr/bin\\0'",
        );
        fake_nix(dir.path());

        let (res, _, _) = run(&driver, dir.path(), false).await;
        assert!(res.expect("run").host_paths.is_empty());
        assert!(!dir.path().join("nix.args").exists(), "nix never ran");
        assert!(!dir.path().join("home/devenv-runner").exists());
    }

    /// A `session` runner's file names its launch, not the environment: the
    /// environment's store paths are not rooted, and a `bin:` in the store is.
    async fn a_session_runner_roots_what_its_launch_names_not_the_capture(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (body, _) = env_naming_store_paths(dir.path());
        let mut driver = fake(format, dir.path(), &body);
        fake_nix(dir.path());

        let (res, _, _) = run_mode(&driver, dir.path(), false, Some("session")).await;
        assert!(res.expect("run").host_paths.is_empty());
        assert!(!dir.path().join("nix.args").exists(), "nix never ran");

        let devenv = store_dir_path(dir.path(), 7, "devenv-2.4.0");
        let bin = format!("{devenv}/bin/devenv");
        std::fs::create_dir(format!("{devenv}/bin")).expect("mkdir");
        std::fs::copy(&driver.devenv_bin, &bin).expect("copy the stand-in");
        driver.devenv_bin = bin;
        let (res, _, _) = run_mode(&driver, dir.path(), false, Some("session")).await;
        let res = res.expect("run");
        let [root] = res.host_paths.as_slice() else {
            panic!("exactly one declared path: {:?}", res.host_paths)
        };
        assert_eq!(references(root.as_str()), BTreeSet::from([devenv]));
    }

    /// Rooting reaches no hash. The def hash and the `runner.json` bytes are
    /// the same whether a run roots or not, whichever home it roots under and
    /// whichever `nix` does it.
    async fn rooting_reaches_neither_the_def_hash_nor_runner_json(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (body, _) = env_naming_store_paths(dir.path());
        let rooting = fake(format, dir.path(), &body);
        fake_nix(dir.path());

        let other = tempfile::tempdir().expect("tempdir");
        let mut elsewhere = fake(format, other.path(), &body);
        // The same `devenv` and store, through another `nix` under another home.
        // `bin:` stays the same because it is hashed: it decides what the
        // capture is.
        elsewhere.devenv_bin = rooting.devenv_bin.clone();
        elsewhere.store_dir = rooting.store_dir.clone();
        fake_nix_rooting_in(other.path(), dir.path());

        let mut not_rooting = fake(format, dir.path(), &body);
        not_rooting.store_dir = "/nowhere".to_string();

        let doc =
            |d: &Path| std::fs::read(d.join("sandbox/ws/pkg").join(OUT_FILE)).expect("runner.json");
        let (res, _, _) = run(&rooting, dir.path(), false).await;
        assert_eq!(res.expect("run").host_paths.len(), 1);
        let rooted = doc(dir.path());
        let (res, _, _) = run(&elsewhere, other.path(), false).await;
        assert_eq!(res.expect("run").host_paths.len(), 1);
        assert_eq!(doc(other.path()), rooted);
        let (res, _, _) = run(&not_rooting, dir.path(), false).await;
        assert!(res.expect("run").host_paths.is_empty());
        assert_eq!(doc(dir.path()), rooted);

        let hash = parse(&rooting, None).await.hash;
        assert_eq!(parse(&elsewhere, None).await.hash, hash);
        assert_eq!(parse(&not_rooting, None).await.hash, hash);
    }

    /// A root that cannot be made fails the run with what it was for, and no
    /// `runner.json` is left behind to be cached unrooted. The root an earlier
    /// run made is still there: nothing removed it before the build.
    async fn a_failed_root_fails_the_run_and_writes_no_runner_json(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (body, _) = env_naming_store_paths(dir.path());
        let driver = fake(format, dir.path(), &body);
        script(
            &dir.path().join("nix"),
            "echo 'error: cannot connect to socket' >&2; exit 1",
        );
        let (gcroot, earlier) = an_earlier_root(dir.path());

        let (res, _, _) = run(&driver, dir.path(), false).await;
        let Err(e) = res else {
            panic!("the root fails")
        };
        // What failed and its cause first, then why the run needed it.
        let msg = format!("{e:#}");
        assert!(
            msg.starts_with(
                "rooting the runner's store paths failed: error: cannot connect to socket\n"
            ),
            "{msg}"
        );
        assert!(msg.ends_with(ROOT_WHY), "{msg}");
        assert!(ROOT_WHY.contains("nix-collect-garbage"));
        assert!(
            !dir.path().join("sandbox/ws/pkg").join(OUT_FILE).exists(),
            "no runner.json"
        );
        assert_eq!(
            std::fs::read_link(&gcroot).expect("the earlier gcroot survives"),
            Path::new(&earlier)
        );
    }

    /// Something at the gcroot that nix would refuse to replace (a file, a link
    /// out of the store) is cleared, so the run roots rather than fails.
    async fn what_nix_would_refuse_at_the_gcroot_is_cleared(format: Format) {
        for plant in ["file", "link out of the store"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let (body, _) = env_naming_store_paths(dir.path());
            let driver = fake(format, dir.path(), &body);
            fake_nix(dir.path());
            let gcroot = gcroot_of(dir.path());
            std::fs::create_dir_all(gcroot.parent().expect("parent")).expect("mkdir gcroots");
            if plant == "file" {
                std::fs::write(&gcroot, "not a root").expect("plant a file");
            } else {
                std::os::unix::fs::symlink("/usr", &gcroot).expect("plant a link");
            }

            let (res, _, _) = run(&driver, dir.path(), false).await;
            res.unwrap_or_else(|e| panic!("{plant}: {e:#}"));
            assert_eq!(
                std::fs::read_link(&gcroot).expect("gcroot"),
                Path::new(&root_path(dir.path())),
                "{plant}"
            );
        }
    }

    /// An output naming store paths with no `nix` to root them fails the run,
    /// saying what was missing, what to do about it and what it was for, and
    /// leaves no `runner.json` to be cached unrooted.
    async fn missing_nix_fails_with_a_clear_message(format: Format) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (body, _) = env_naming_store_paths(dir.path());
        // `fake` points `nix` at `dir/nix`, which nothing writes here.
        let driver = fake(format, dir.path(), &body);

        let (res, _, _) = run(&driver, dir.path(), false).await;
        let Err(e) = res else {
            panic!("the run fails without nix")
        };
        let msg = format!("{e:#}");
        let option = match format {
            Format::Older => "pass_env",
            Format::Current => "launch_pass_env",
        };
        let want = format!(
            "rooting the runner's store paths failed: `{}` was not found on the runner's \
             `{option}` PATH",
            driver.nix_bin
        );
        assert!(msg.starts_with(&want), "{msg}");
        assert!(
            msg.contains("add the directory holding `nix` to the PATH"),
            "{msg}"
        );
        assert!(msg.contains(ROOT_WHY), "{msg}");
        assert!(
            !dir.path().join("sandbox/ws/pkg").join(OUT_FILE).exists(),
            "no runner.json"
        );
    }

    /// The scanner reads a store path only where one is well formed, and reads
    /// its name as far as nix allows.
    #[test]
    fn store_path_tokens_read_only_well_formed_store_paths() {
        let h = hash(0);
        let s = "/nix/store";
        let good = format!("{s}/{h}-bash-5.3");
        let cases: Vec<(String, Vec<String>)> = vec![
            (good.clone(), vec![good.clone()]),
            (format!("{good}/bin/bash"), vec![good.clone()]),
            (format!("x:{good}:y"), vec![good.clone()]),
            (format!("\"{good}\""), vec![good.clone()]),
            (format!("{good} {good}"), vec![good.clone()]),
            // Followed by a name byte: read too long, for the resolver to trim.
            (format!("{good}=/x"), vec![format!("{good}=")]),
            (format!("see {good}."), vec![format!("{good}.")]),
            (format!("{good}-"), vec![format!("{good}-")]),
            (format!("{good}+x"), vec![format!("{good}+x")]),
            (format!("{good}_"), vec![format!("{good}_")]),
            (format!("{good}?"), vec![format!("{good}?")]),
            (format!("{good}é"), vec![good.clone()]),
            (
                format!("{s}/{h}-a+b?c=d_e.f"),
                vec![format!("{s}/{h}-a+b?c=d_e.f")],
            ),
            // Not a store path.
            (format!("{s}X/{h}-bash"), vec![]),
            (format!("/nix/stor/{h}-bash"), vec![]),
            (format!("{s}/{}-bash", "e".repeat(STORE_HASH_LEN)), vec![]),
            (format!("{s}/{}-bash", h.get(..31).expect("31")), vec![]),
            (format!("{s}/{h}bash"), vec![]),
            (format!("{s}/{h}-"), vec![]),
            (format!("{s}/{h}-/bin"), vec![]),
            (format!("{s}/{h}"), vec![]),
            (s.to_string(), vec![]),
            (String::new(), vec![]),
        ];
        for (text, want) in cases {
            let got: Vec<&str> = store_path_tokens(&text, s).into_iter().collect();
            assert_eq!(got, want, "scanning {text:?}");
        }
    }

    /// An over-long read is trimmed back to the path the store has, whichever
    /// name byte followed it; a name that really holds that byte (`=`, `-`,
    /// `+`) is kept whole; and a path the store does not have is left out.
    #[test]
    fn resolving_trims_an_over_long_read_and_drops_what_the_store_lacks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plain = store_dir_path(dir.path(), 0, "python3-3.14.8");
        let with_eq = store_dir_path(dir.path(), 1, "a=b");
        let with_dash = store_dir_path(dir.path(), 3, "foo-bar");
        let with_plus = store_dir_path(dir.path(), 4, "libcxx-21.1.6+apple-sdk-26.5");
        let store_len = dir.path().join("store").to_string_lossy().len();
        let gone = format!("{}/{}-gone", dir.path().join("store").display(), hash(2));
        let cases: Vec<(String, Option<&String>)> = vec![
            (plain.clone(), Some(&plain)),
            (format!("{plain}="), Some(&plain)),
            (format!("{plain}=x=y"), Some(&plain)),
            (format!("{plain}."), Some(&plain)),
            (format!("{plain}-"), Some(&plain)),
            (format!("{plain}+"), Some(&plain)),
            (format!("{plain}_"), Some(&plain)),
            (format!("{plain}?"), Some(&plain)),
            (format!("{plain}.-+_?=x"), Some(&plain)),
            (with_eq.clone(), Some(&with_eq)),
            (format!("{with_eq}="), Some(&with_eq)),
            (with_dash.clone(), Some(&with_dash)),
            (format!("{with_dash}-"), Some(&with_dash)),
            (with_plus.clone(), Some(&with_plus)),
            (format!("{with_plus}."), Some(&with_plus)),
            (gone.clone(), None),
            (format!("{gone}."), None),
        ];
        for (token, want) in cases {
            let got = resolve_store_paths(vec![token.clone()], store_len);
            assert_eq!(
                got,
                want.into_iter().cloned().collect::<BTreeSet<_>>(),
                "resolving {token:?}"
            );
        }
    }
}
