//! What `runner.json` keeps of the environment that devenv opened.
//!
//! The file is in the cache key of every target that uses the runner. So it holds
//! nothing that differs per machine, user or folder, and it changes when the
//! environment changes.

use super::{DEVENV_VOLATILE, DevenvDef, Mode};
use anyhow::Context as _;
use hexecrunner::normalize::{Config, DropReason, EnvHashes, Folder, Normalizer};
use hexecrunner::opened::{DropFolder, RecordedEnv};
use hexecrunner::session::SessionConfig;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::hash::Hash as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use xxhash_rust::xxh3::Xxh3;

#[cfg(test)]
mod tests;

type Env = BTreeMap<OsString, OsString>;

/// The script that sets up the shell, which nix exports as a variable.
///
/// It names devenv's folders, so as a variable it would always be dropped, and a
/// change to it would be missed. It is hashed on its own instead.
const SHELL_HOOK: &str = "shellHook";

/// Variables of the build that nix runs to make the shell. `devenv.nix` can hide
/// them with `unsetEnvVars`, but many projects do not.
///
/// `out` has a hash that differs per project folder, and `outputs` only lists
/// `out`. `NIX_BUILD_CORES` comes from the number of CPUs.
const NIX_BUILD_VARS: [&str; 3] = ["NIX_BUILD_CORES", "out", "outputs"];

/// The options of the shell. [`PRINT_ENV`] runs in `sh`, which adds `posix` to an
/// exported one, so the recorded value would never be the one of a session.
const SHELL_OPTIONS: &str = "SHELLOPTS";

/// The names that never reach a target.
pub(super) fn never_passed() -> impl Iterator<Item = &'static str> {
    DEVENV_VOLATILE
        .iter()
        .copied()
        .chain(NIX_BUILD_VARS)
        .chain([SHELL_HOOK, SHELL_OPTIONS])
}

/// Variables that nearly always differ per user.
const USER_VARS: [&str; 5] = ["HOME", "LOGNAME", "PATH", "SHELL", "USER"];

/// Variables that name a folder that devenv makes for each project, and what a
/// normalized script has instead of the folder.
const DEVENV_FOLDERS: [(&str, &str); 4] = [
    ("DEVENV_ROOT", "devenv-root"),
    ("DEVENV_DOTFILE", "devenv-dotfile"),
    ("DEVENV_STATE", "devenv-state"),
    ("DEVENV_RUNTIME", "devenv-runtime"),
];

/// How devenv was run, and on which machine.
#[derive(Debug)]
pub(super) struct Capture {
    /// The bytes that `env -0` wrote.
    pub(super) env0: Vec<u8>,
    /// The folders that belong to this machine, user or checkout, except those
    /// that devenv names itself.
    pub(super) folders: Vec<Folder>,
    /// The hash of the declared files. Only `session` has it.
    pub(super) files: Option<u128>,
}

/// An environment with nothing of this machine in it.
#[derive(Debug)]
pub(super) struct Recorded {
    /// The whole environment, with the values that only targets may see.
    env: Env,
    hashes: EnvHashes,
    /// Names from the runner's `pass_env` whose value the rule would drop. They
    /// stay, because the user declared them.
    kept: BTreeSet<String>,
    pub(super) fingerprint: String,
    /// What the user has to know about.
    pub(super) warnings: Vec<String>,
}

impl Recorded {
    /// Resolves the links of the folders, which blocks.
    pub(super) fn new(def: &DevenvDef, capture: Capture) -> Self {
        let mut opened = parse(&capture.env0);
        let shell_hook = opened.remove(OsStr::new(SHELL_HOOK));

        let mut folders = capture.folders;
        folders.extend(DEVENV_FOLDERS.iter().filter_map(|(name, label)| {
            let path = opened.get(OsStr::new(name))?.into();
            Some(Folder { label, path })
        }));
        let rule = |exact: &BTreeSet<String>| {
            Normalizer::new(Config {
                drop: never_passed().map(OsString::from).collect(),
                keep: def.runtime_pass_env.iter().map(OsString::from).collect(),
                exact: exact.iter().map(OsString::from).collect(),
                folders: folders.clone(),
            })
        };
        let mut normalizer = rule(&BTreeSet::new());
        let mut normalized = normalizer.normalize(opened.clone());
        // devenv can replace the host's value, for example with a folder that it makes
        // for each project. Only the value that the user declared stays.
        let kept: BTreeSet<String> = def
            .pass_env
            .iter()
            .filter(|(name, _)| normalized.dropped.contains_key(OsStr::new(name)))
            .filter(|(name, value)| {
                let opened = opened.get(OsStr::new(name));
                opened.is_some_and(|opened| opened == OsStr::new(value))
            })
            .map(|(name, _)| name.clone())
            .collect();
        if !kept.is_empty() {
            normalizer = rule(&kept);
            normalized = normalizer.normalize(opened);
        }

        let mut h = Xxh3::new();
        h.update(b"devenv/v5");
        normalized.hashes.whole().hash(&mut h);
        shell_hook
            .map(|script| normalizer.normalize_script(&script).into_vec())
            .hash(&mut h);
        capture.files.hash(&mut h);

        let mut warnings = Vec::new();
        let dropped = normalized.dropped.iter();
        let dropped: Vec<_> = dropped
            .filter(|(_, reason)| **reason == DropReason::Folder)
            .map(|(name, _)| name.to_string_lossy())
            .collect();
        if !dropped.is_empty() {
            warnings.push(format!(
                "devenv: not passed to targets because they name your project, home or temp \
                 folder: {}",
                dropped.join(", ")
            ));
        }
        // The rule drops some names whatever their value is.
        let replaced = normalized.dropped.iter();
        let replaced: Vec<_> = replaced
            .filter(|(_, reason)| **reason == DropReason::Name)
            .filter_map(|(name, _)| name.to_str())
            .filter(|name| def.pass_env.contains_key(*name))
            .collect();
        if !replaced.is_empty() {
            warnings.push(format!(
                "devenv: not passed to targets, although `pass_env` names them, because devenv \
                 replaced the value of the host: {}",
                replaced.join(", ")
            ));
        }
        if !normalized.dropped_path_entries.is_empty() {
            let entries = normalized.dropped_path_entries.iter();
            let entries: Vec<_> = entries.map(|entry| entry.to_string_lossy()).collect();
            warnings.push(format!(
                "devenv: removed from the PATH of targets because they are in your project, home \
                 or temp folder: {}",
                entries.join(", ")
            ));
        }

        let personal = USER_VARS
            .iter()
            .filter(|name| def.pass_env.contains_key(**name));
        let personal: Vec<_> = personal.copied().collect();
        if !personal.is_empty() {
            warnings.push(format!(
                "devenv: `pass_env` puts values of this user into the cache key of each target \
                 that uses the runner, so other users get no cache hits: {}. For a variable that \
                 only devenv needs, use `launch_pass_env`. That list replaces the default one, so \
                 it must also have the other names that devenv needs, such as PATH and HOME. For \
                 a variable that targets need, use `runtime_pass_env`, which is in no key.",
                personal.join(", ")
            ));
        }

        let mut env = normalized.env;
        if def.mode == Mode::Wrap {
            let mut left_out = Vec::new();
            env.retain(|name, value| {
                let is_text = name.to_str().is_some() && value.to_str().is_some();
                // The value of such a name comes from the host.
                let from_host = def.runtime_pass_env.iter().any(|n| name == OsStr::new(n));
                if !is_text && !from_host {
                    left_out.push(name.to_string_lossy().into_owned());
                }
                is_text
            });
            if !left_out.is_empty() {
                warnings.push(format!(
                    "devenv: not passed to targets because they are not UTF-8, so runner.json \
                     cannot hold them: {}",
                    left_out.join(", ")
                ));
            }
        }

        Self {
            env,
            hashes: normalized.hashes,
            kept,
            fingerprint: format!("devenv:{:032x}", h.digest128()),
            warnings,
        }
    }

    /// The runner-specific half of `runner.json`. `launch` is the argv that enters
    /// the environment.
    ///
    /// `wrap` has the environment as data. `session` has the way in, and hashes
    /// that the opened environment must match.
    pub(super) fn config(
        &self,
        def: &DevenvDef,
        launch: Vec<String>,
        cwd: String,
    ) -> anyhow::Result<serde_json::Value> {
        match def.mode {
            Mode::Wrap => self.wrap_config(def),
            Mode::Session => self.session_config(def, launch, cwd),
        }
    }

    fn wrap_config(&self, def: &DevenvDef) -> anyhow::Result<serde_json::Value> {
        let mut env = BTreeMap::new();
        for (name, value) in &self.env {
            // `new` warned about the others.
            let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
                continue;
            };
            // The file is in keys, and no key may have these values.
            if !def.runtime_pass_env.contains(name) {
                env.insert(name, value);
            }
        }
        let mut config = serde_json::json!({ "env": env });
        if !def.runtime_pass_env.is_empty()
            && let Some(config) = config.as_object_mut()
        {
            let names = serde_json::json!(def.runtime_pass_env);
            config.insert("runtime_pass_env".to_owned(), names);
        }
        Ok(config)
    }

    fn session_config(
        &self,
        def: &DevenvDef,
        launch: Vec<String>,
        cwd: String,
    ) -> anyhow::Result<serde_json::Value> {
        let config = SessionConfig {
            launch,
            cwd: Some(cwd),
            launch_env: def.pass_env.clone(),
            launch_pass_env: def.launch_pass_env.keys().cloned().collect(),
            declared_pass_env: self.kept.clone(),
            runtime_pass_env: def.runtime_pass_env.clone(),
            drop_env: never_passed().map(ToString::to_string).collect(),
            drop_folders: [DropFolder::Project, DropFolder::Home, DropFolder::Temp]
                .into_iter()
                .chain(DEVENV_FOLDERS.map(|(name, _)| DropFolder::ValueOf(name.to_owned())))
                .collect(),
            recorded_env: Some(RecordedEnv::new(&self.hashes)?),
        };
        serde_json::to_value(config).context("encoding the session config")
    }
}

/// The command that prints the environment, for the shell that devenv opens.
///
/// `enterShell` prints to the same output before it, and its text can end without a
/// newline. A background job that it started can also print after it. So marks that
/// no variable can contain are around the environment.
///
/// `sh` comes from the environment itself. The one in `/bin` of macOS deletes the
/// variables that start with `DYLD_`.
pub(super) const PRINT_ENV: [&str; 3] = [
    "sh",
    "-c",
    r"printf '\0heph-env\0' && env -0 && printf '\0heph-env-end\0'",
];

/// What [`PRINT_ENV`] prints before the environment.
const START: &[u8] = b"\0heph-env\0";

/// What [`PRINT_ENV`] prints after the environment.
const END: &[u8] = b"\0heph-env-end\0";

/// The part of `output` that [`PRINT_ENV`] wrote between its marks.
pub(super) fn printed_env(output: &[u8]) -> anyhow::Result<&[u8]> {
    let start = output.windows(START.len()).rposition(|part| part == START);
    let env = start
        .and_then(|at| output.get(at + START.len()..))
        .context("the devenv shell did not print its environment")?;
    let end = env.windows(END.len()).position(|part| part == END);
    let env = end
        .and_then(|at| env.get(..at))
        .context("the devenv shell did not print its whole environment")?;
    // Each variable ends with a NUL. What follows the last one is from another
    // process, which printed before the end mark.
    let len = env.iter().rposition(|b| *b == 0).map_or(0, |at| at + 1);
    Ok(env.get(..len).unwrap_or_default())
}

/// Parse the NUL-separated `KEY=VALUE` records of `env -0`.
fn parse(env0: &[u8]) -> Env {
    let records = env0.split(|b| *b == 0);
    let records = records.filter_map(|record| {
        let at = record.iter().position(|b| *b == b'=')?;
        let (name, value) = record.split_at_checked(at)?;
        let text = |bytes: &[u8]| OsStr::from_bytes(bytes).to_owned();
        Some((text(name), text(value.strip_prefix(b"=")?)))
    });
    records.collect()
}

/// The hash of each file below `dir`, which holds the declared files: its path,
/// its content, and whether it can be executed. Reads the disk, so it blocks.
///
/// It follows links, because heph can put a declared file there as a link to its
/// own copy.
pub(super) fn hash_files(dir: &Path) -> anyhow::Result<u128> {
    let mut h = Xxh3::new();
    let walk = walkdir::WalkDir::new(dir)
        .follow_links(true)
        .sort_by_file_name();
    for entry in walk {
        let (path, executable, content) = match entry {
            Ok(entry) if entry.file_type().is_dir() => continue,
            Ok(entry) => {
                let path = entry.into_path();
                let read = || {
                    let mode = std::fs::metadata(&path)?.permissions().mode();
                    std::io::Result::Ok((mode & 0o100 != 0, std::fs::read(&path)?))
                };
                let (executable, content) =
                    read().with_context(|| format!("read the declared {path:?}"))?;
                (path, executable, content)
            }
            // A link that leads nowhere, or back to a folder above it.
            Err(e) => {
                let path = e.path().map(PathBuf::from);
                match path.map(|path| (std::fs::read_link(&path), path)) {
                    Some((Ok(target), path)) => (path, false, target.into_os_string().into_vec()),
                    _ => return Err(e).with_context(|| format!("list the files in {dir:?}")),
                }
            }
        };
        let relative = path
            .strip_prefix(dir)
            .context("a file outside its folder")?;
        relative.as_os_str().as_bytes().hash(&mut h);
        executable.hash(&mut h);
        content.hash(&mut h);
    }
    Ok(h.digest128())
}
