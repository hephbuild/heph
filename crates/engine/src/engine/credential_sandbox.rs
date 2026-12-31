//! The kept fetch sandbox of a credential source with `tools`.
//!
//! A credential's first fetch stages its source's tools into an owner-only
//! directory of its own, `<home>/auth/fetch/<pid>/<credential>-<n>`. It uses
//! the same shared stage as a target's tools, so no tool tree is copied.
//! The tools' results are dropped once staging returns, and with them the read
//! locks they hold. The [`StageHold`]s keep the staged content alive: they are
//! shared flocks on the content-addressed stage entries, and never block a
//! `--force` rebuild of the tool. The engine keeps the sandbox (in
//! [`KeptSandboxes`], on the `CredentialCache`) for its life. Every later
//! fetch, a refresh under a target's lock included, runs the command there
//! with no result lock and no call to the engine.
//!
//! The directory is removed when the last [`Arc<KeptSandbox>`] drops: the loser
//! of an install race at once, the installed one at engine exit. A crash or a
//! second Ctrl-C skips that, so the next engine's start sweeps every pid
//! directory nobody holds ([`sweep_unheld_fetch_sandboxes`]). Each engine
//! holds a shared `flock` on `<pid>/.lock` ([`PidDirHold`]) from its first
//! sandbox to its exit, and the kernel drops it when the process dies. The
//! lock, not the pid number, says whether a directory is in use. A pid number
//! is reused, and this process cannot see the pid of a live engine in another
//! PID namespace.

use crate::engine::result::EResult;
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hdriver_support::stage::{ListFile, StageHold, stage_and_link};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// One tool of a source, resolved: its address (as declared, for error text and
/// as the stage key prefix) and its result.
///
/// Consumed by [`prepare`], which drops the result as soon as the tool is
/// staged.
pub(crate) struct ToolResult {
    pub(crate) addr: String,
    pub(crate) result: Arc<EResult>,
}

/// What a source's tools hand down through their `transitive`, resolved, as
/// a target's tools would hand it to the target.
#[derive(Default)]
pub(crate) struct Transitive {
    /// The tools: staged after the source's own, as a target's transitive
    /// tools follow its own, so a declared tool wins a `bin/` name.
    pub(crate) tools: Vec<ToolResult>,
    /// The runtime deps, each with its address's filters: linked into `ws/`
    /// as a target's deps are into its workspace.
    pub(crate) deps: Vec<(ToolResult, Vec<String>)>,
    /// The env, resolved: a literal as written, a passed variable from this
    /// process's environment (absent when it is unset).
    pub(crate) env: Vec<(OsString, OsString)>,
}

/// `<home>/auth/fetch`: every engine's fetch sandboxes, one directory per pid.
pub(crate) fn fetch_root(home: &Path) -> PathBuf {
    crate::engine::credential_store::store_root(home).join("fetch")
}

/// A credential's kept fetch sandbox. Removed on drop.
///
/// Layout:
///
/// - `tools/` is the link root every tool is staged into.
/// - `lists/<i>` is the per-file list of the `i`th tool.
/// - `bin/` has one symlink per basename the tools provide. On a clash the
///   first in tools order wins, as for a target's tools.
/// - `ws/` is the command's working directory. The tools' `transitive` runtime
///   deps are linked there, and whatever the command writes stays owner-only
///   until the sandbox is removed.
#[derive(Debug)]
pub(crate) struct KeptSandbox {
    dir: PathBuf,
    bin: PathBuf,
    ws: PathBuf,
    /// The tools' `transitive` env, resolved when the sandbox was prepared.
    env: Vec<(OsString, OsString)>,
    /// Canonical directories a program may resolve into: `tools/` itself (an
    /// artifact with no content hash is unpacked there, unshared) and each held
    /// stage entry.
    roots: Vec<PathBuf>,
    /// The tools' addresses, in declaration order: what error text names.
    tools: Vec<String>,
    /// Dropped after the directory is removed (fields drop after `Drop::drop`),
    /// so no link ever points at an unheld entry.
    holds: Vec<StageHold>,
    /// The engine's hold on the pid directory this sandbox is in: while the
    /// sandbox exists, no sweep removes it. Dropped last.
    _pid_dir: Arc<PidDirHold>,
}

impl KeptSandbox {
    /// The sandbox directory.
    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// `<dir>/bin`, the directory prepended to the command's `PATH`.
    #[cfg(test)]
    pub(crate) fn bin(&self) -> &Path {
        &self.bin
    }

    /// The tools' addresses, in declaration order.
    #[cfg(test)]
    pub(crate) fn tools(&self) -> &[String] {
        &self.tools
    }

    /// `<dir>/ws`, the command's working directory.
    pub(crate) fn cwd(&self) -> &Path {
        &self.ws
    }

    /// The env the tools' `transitive` hands down, set under the source's own.
    pub(crate) fn env(&self) -> &[(OsString, OsString)] {
        &self.env
    }

    /// The program to spawn for `run[0]` (or a login's `argv[0]`). See
    /// [`resolve_run0`].
    pub(crate) fn resolve_run0(&self, program: &OsStr) -> anyhow::Result<PathBuf> {
        resolve_run0(&self.bin, &self.roots, &self.tools, program)
    }

    /// The command's `PATH`: `bin/`, then `base` (the acquire base env's).
    pub(crate) fn path_env(&self, base: Option<&OsStr>) -> anyhow::Result<OsString> {
        compose_path(&self.bin, base)
    }
}

impl Drop for KeptSandbox {
    fn drop(&mut self) {
        // A staged tree leaves read-only directories. `hcore`'s variant makes
        // them writable first. It never follows a link, so the stage entries
        // that the links point at are untouched.
        match hcore::fsutil::remove_dir_all(&self.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                error = %e,
                path = %self.dir.display(),
                "removing a credential's fetch sandbox"
            ),
        }
    }
}

/// Map a credential address to one path component, readable in a listing.
fn sanitize(addr: &str) -> String {
    addr.trim_start_matches('/')
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// The lock file of a pid directory.
const PID_LOCK: &str = ".lock";

/// The name prefix a sweep renames a pid directory to before removing it.
const SWEEP_PREFIX: &str = ".sweep-";

/// How many times [`PidDirHold::take`] starts over when a sweep removed the
/// directory between its `mkdir` and its lock. Each round needs a sweep to land
/// in a window of a few syscalls.
const HOLD_ATTEMPTS: usize = 8;

/// An engine's hold on its pid directory, `<home>/auth/fetch/<pid>`: a shared
/// `flock` on `<pid>/.lock`, taken by the engine's first [`prepare`] and kept
/// until the engine and every sandbox it made are gone.
///
/// Each engine opens the file itself, so two engines of one process hold two
/// locks, and either one keeps the directory. The descriptor is `CLOEXEC`: a
/// command heph spawns never holds it.
#[derive(Debug)]
pub(crate) struct PidDirHold {
    dir: PathBuf,
    _lock: std::fs::File,
}

impl PidDirHold {
    /// Hold this process's pid directory under `home`, creating it.
    pub(crate) fn take(home: &Path) -> anyhow::Result<Self> {
        Self::take_at(fetch_root(home).join(std::process::id().to_string()))
    }

    /// Hold `dir`, creating it (`0700`) and its lock file.
    ///
    /// A sweep that took the lock first renames the directory away before it
    /// releases the lock, so the file locked here may not be `dir`'s. The hold
    /// counts only once the path names the inode it locked, and starts over
    /// otherwise. The shared lock waits on a sweep's exclusive one. The sweep
    /// holds that across one `stat` and one `rename`, and never while it waits
    /// on anything, so the wait is bounded.
    fn take_at(dir: PathBuf) -> anyhow::Result<Self> {
        let lock_path = dir.join(PID_LOCK);
        // The last open a sweep failed, kept so that running out of attempts
        // still shows the errno.
        let mut swept_open = None;
        for _ in 0..HOLD_ATTEMPTS {
            create_pid_dir(&dir)?;
            let lock = match open_lock(&lock_path) {
                Ok(f) => f,
                // Swept between the mkdir and the open.
                Err(e) if removed_under_open(&e) => {
                    swept_open = Some(e);
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("opening {}", lock_path.display()));
                }
            };
            loop {
                match rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockShared) {
                    Ok(()) => break,
                    Err(rustix::io::Errno::INTR) => {}
                    Err(e) => {
                        return Err(std::io::Error::from(e))
                            .with_context(|| format!("flock(shared) {}", lock_path.display()));
                    }
                }
            }
            if names_file(&lock_path, &lock)? {
                return Ok(Self { dir, _lock: lock });
            }
        }
        let swept = anyhow::anyhow!(
            "holding {}: a sweep removed it {HOLD_ATTEMPTS} times in a row",
            dir.display()
        );
        Err(match swept_open {
            Some(e) => anyhow::Error::new(e).context(swept),
            None => swept,
        })
    }
}

/// Whether opening, with `O_CREAT`, a file in a pid directory failed because a
/// sweep removed the directory under the open: `ENOENT`, or `EINVAL`.
///
/// macOS (APFS) returns `EINVAL` when the open happens while `rmdir` removes the
/// directory; an open after the `rmdir` returns `ENOENT`. A C reproduction of
/// the race on macOS 27.2 shows it (holder threads `mkdir` + `open(O_CREAT)`, a
/// sweeper thread renames the directory away). `EINVAL` comes up only when the
/// sweeper also `rmdir`s the directory, never when it only renames it or also
/// unlinks the lock file. Linux returns `ENOENT` there. An `EINVAL` with another
/// cause fails the hold once the attempts run out, with the errno in the error.
fn removed_under_open(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
        || e.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error())
}

/// Create the pid directory `dir` (`0700`) if it is missing, and its parent,
/// the fetch root, which no sweep removes.
///
/// `dir` already existing is not an error, even when a sweep renames it away
/// right after: [`PidDirHold::take_at`] finds that out from the lock file and
/// starts over. A recursive create cannot be used for `dir` itself. It treats
/// `EEXIST` as success only if the path is still a directory when it looks
/// again, so a sweep between its `mkdir` and that look would fail the hold.
fn create_pid_dir(dir: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("creating {}", dir.display())),
    }
}

/// Open (creating, `0600`) a pid directory's lock file.
fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

/// Whether `path` still names the file `file` has open.
fn names_file(path: &Path, file: &std::fs::File) -> anyhow::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let open = file
        .metadata()
        .with_context(|| format!("reading the metadata of the open {}", path.display()))?;
    match std::fs::metadata(path) {
        Ok(md) => Ok(md.dev() == open.dev() && md.ino() == open.ino()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading the metadata of {}", path.display())),
    }
}

/// Create a fresh `0700` directory for `credential` in the held pid directory.
///
/// Unique per call, not per credential: two requests may stage one
/// credential's tools at once, and the loser removes only its own.
fn create_dir(pid_dir: &PidDirHold, credential: &str) -> anyhow::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = &pid_dir.dir;
    let stem = sanitize(credential);
    loop {
        // Relaxed: the counter only has to hand out distinct values.
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("{stem}-{n}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                // The mode passed to mkdir is filtered through the umask; set
                // it outright so a permissive or odd umask changes nothing.
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("restricting {} to its owner", dir.display()))?;
                return Ok(dir);
            }
            // A sandbox of a process with the same pid number in another PID
            // namespace, or a leftover not yet swept: take the next name.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| format!("creating {}", dir.display()));
            }
        }
    }
}

/// Stage `tools` into a new fetch sandbox for `credential`.
///
/// Each tool's artifacts are staged per file (READ_ONLY, STAGE_PER_FILE, as a
/// target's tools) and its support artifacts as one subtree link, into the
/// shared stage under `<home>/stage`. Each tool's result is dropped once it is
/// staged; the sandbox keeps only the holds. A failed or cancelled staging
/// removes the directory and holds nothing.
///
/// `pid_dir` is the engine's hold on its pid directory
/// ([`KeptSandboxes::pid_dir`]), where the sandbox is made.
///
/// `transitive` is what the tools hand down. Its tools are staged after
/// `tools` the same way, its runtime deps are linked into `ws/` from the same
/// shared stage, and its env is kept for the command.
pub(crate) async fn prepare(
    home: &Path,
    pid_dir: Arc<PidDirHold>,
    credential: &str,
    tools: Vec<ToolResult>,
    transitive: Transitive,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<KeptSandbox> {
    anyhow::ensure!(
        !tools.is_empty(),
        "credential {credential}: a fetch sandbox needs at least one tool"
    );
    let Transitive {
        tools: transitive_tools,
        deps,
        env,
    } = transitive;
    let dir = create_dir(&pid_dir, credential)?;
    // From here every early return drops `sb`, which removes the directory.
    let mut sb = KeptSandbox {
        bin: dir.join("bin"),
        ws: dir.join("ws"),
        env,
        dir,
        roots: Vec::new(),
        tools: tools
            .iter()
            .chain(&transitive_tools)
            .map(|t| t.addr.clone())
            .collect(),
        holds: Vec::new(),
        _pid_dir: pid_dir,
    };
    let tools_dir = sb.dir.join("tools");
    let lists_dir = sb.dir.join("lists");
    for d in [&tools_dir, &lists_dir, &sb.bin, &sb.ws] {
        std::fs::create_dir(d).with_context(|| format!("creating {}", d.display()))?;
    }
    let stage_root = home.join("stage");
    let declared = tools.len();
    let mut lists = Vec::with_capacity(declared + transitive_tools.len());
    for (i, tool) in tools.into_iter().chain(transitive_tools).enumerate() {
        let refused = refuse_case_clash(&tool).await;
        refused
            .with_context(|| format!("credential {credential}: staging its tool {}", tool.addr))?;
        let mut list = ListFile::new(lists_dir.join(i.to_string()));
        let staged = [
            (&tool.result.artifacts, true),
            (&tool.result.support_artifacts, false),
        ];
        for (artifacts, per_file) in staged {
            for a in artifacts {
                // A support artifact has no list: it is linked as a subtree.
                let sink = per_file.then_some(&mut list);
                let hold = stage_and_link(
                    a,
                    &stage_root,
                    &tool.addr,
                    &tools_dir,
                    sink,
                    &[],
                    per_file,
                    ctoken,
                )
                .await
                .with_context(|| {
                    format!("credential {credential}: staging its tool {}", tool.addr)
                })?;
                sb.holds.extend(hold);
            }
        }
        // Release the result's read locks here, not at engine exit: a
        // `--force` rebuild of the tool must not wait on this sandbox.
        drop(tool.result);
        // A declared tool must provide a file (it is what `run[0]` names); a
        // transitive one may be all support files, as for a target.
        lists.push((tool.addr, list.path().to_path_buf(), i < declared));
    }
    link_bin(&sb.bin, &lists)
        .with_context(|| format!("credential {credential}: linking its tools into bin/"))?;
    sb.roots.push(
        tools_dir
            .canonicalize()
            .with_context(|| format!("resolving {}", tools_dir.display()))?,
    );
    for h in &sb.holds {
        let root = h
            .path()
            .canonicalize()
            .with_context(|| format!("resolving the stage entry {}", h.path().display()))?;
        if !sb.roots.contains(&root) {
            sb.roots.push(root);
        }
    }
    // This comes after `roots` is fixed: a program resolves into a tool, never
    // into a dep. Each dep is linked from the shared stage, never copied, as a
    // target's deps are. One without filters is linked as the largest subtrees
    // that do not collide.
    for (dep, filters) in deps {
        let refused = refuse_case_clash(&dep).await;
        refused.with_context(|| format!("credential {credential}: staging {}", dep.addr))?;
        for a in &dep.result.artifacts {
            let hold = stage_and_link(
                a,
                &stage_root,
                &dep.addr,
                &sb.ws,
                None,
                &filters,
                false,
                ctoken,
            )
            .await
            .with_context(|| {
                format!(
                    "credential {credential}: staging {}, a runtime dep its tools hand down",
                    dep.addr
                )
            })?;
            sb.holds.extend(hold);
        }
        drop(dep.result);
    }
    Ok(sb)
}

/// On a Mac, refuse a target when two of its artifacts bring one file. A run
/// on a Mac never makes such a pair, but a run on Linux can, and a remote cache
/// then serves it. Staging would put the second file in the first's place.
async fn refuse_case_clash(tool: &ToolResult) -> anyhow::Result<()> {
    let result = &tool.result;
    let contents = result.artifacts.iter().chain(&result.support_artifacts);
    let contents: Vec<_> = contents.cloned().collect();
    // A single artifact is checked when it is made or downloaded.
    if !hcore::case_clash::refused_here() || contents.len() < 2 {
        return Ok(());
    }
    // Listing the paths reads the cache, which blocks.
    let paths = hcore::blocking::run(move || {
        let listed = contents.iter().map(|content| content.entry_paths());
        listed.collect::<anyhow::Result<Vec<_>>>()
    });
    let paths = paths.await.context("listing its files")?;
    let paths = paths.iter().flatten().map(|path| path.as_os_str());
    if let Some(clash) = hcore::case_clash::find(paths.map(OsStr::as_bytes)) {
        let clash = clash.held_in(["", ""], "keep one of them out of its outputs");
        anyhow::bail!("what {} makes {clash}", tool.addr);
    }
    Ok(())
}

/// Symlink every file the tools' lists name into `bin/` by basename, the first
/// in tools order winning a clash. A tool whose `required` is set must
/// provide at least one file.
fn link_bin(bin: &Path, lists: &[(String, PathBuf, bool)]) -> anyhow::Result<()> {
    let mut linked = HashMap::<OsString, &str>::new();
    // `Cli` and `cli` are two files on Linux, but one file on a Mac.
    let mut names = hcore::case_clash::refused_here().then(hcore::case_clash::CaseNames::default);
    for (addr, list, required) in lists {
        // No list: the tool had no artifact that is not a support file.
        let bytes = match std::fs::read(list) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading the list of {addr}")),
        };
        let mut any = false;
        // Raw bytes: a tool path need not be UTF-8.
        for line in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            any = true;
            let file = Path::new(OsStr::from_bytes(line));
            let name = file.file_name().with_context(|| {
                format!("{addr} lists {}, which has no file name", file.display())
            })?;
            if linked.contains_key(name) {
                continue;
            }
            let added = names.as_mut().map(|n| n.add(name.as_bytes().to_vec()));
            if let Some(Err(clash)) = added {
                let first = linked
                    .iter()
                    .find(|(name, _)| name.to_string_lossy() == clash.first)
                    .map_or_else(String::new, |(_, addr)| format!(" of {addr}"));
                let way = "leave one of the two tools out";
                let clash = clash.held_in([&first, &format!(" of {addr}")], way);
                anyhow::bail!("the folder of the tools {clash}");
            }
            linked.insert(name.to_os_string(), addr);
            let link = bin.join(name);
            std::os::unix::fs::symlink(file, &link)
                .with_context(|| format!("linking {} to {}", link.display(), file.display()))?;
        }
        anyhow::ensure!(any || !required, "tool {addr} produced no files");
    }
    Ok(())
}

/// Resolve `program` (a source's `run[0]` or a login's `argv[0]`) inside the
/// tools. The host `PATH` is never searched.
///
/// - A bare name matches an entry of `bin` **byte for byte**, never by a
///   lookup through the filesystem, which on macOS is case-insensitive: `CLI`
///   does not find a tool's `cli` on either OS.
/// - A relative path with a slash (`./cli`, `../cli`, `x/cli`) names no tool
///   and is refused.
/// - An absolute path is accepted only if it resolves inside a tool.
///
/// With every link followed, the program must resolve inside one of `roots`
/// (canonical paths: the held stage entries and the tools dir). A link in a
/// tool that points at the host is therefore refused, and the error names the
/// link. The program must also be an executable file. Returns the path to
/// spawn: `bin/<name>` for a bare name, `program` itself for an absolute path.
pub(crate) fn resolve_run0(
    bin: &Path,
    roots: &[PathBuf],
    tools: &[String],
    program: &OsStr,
) -> anyhow::Result<PathBuf> {
    let shown = Path::new(program).display();
    let tools_list = tools.join(", ");
    let bytes = program.as_bytes();
    anyhow::ensure!(!bytes.is_empty(), "the program to run is empty");
    let path = if program.as_bytes().contains(&b'/') {
        let p = Path::new(program);
        anyhow::ensure!(
            p.is_absolute(),
            "`{shown}` is a relative path, and a relative path names no tool: give the name of a \
             file the tools provide ({tools_list}), or its absolute path inside one"
        );
        p.to_path_buf()
    } else {
        let entries =
            std::fs::read_dir(bin).with_context(|| format!("listing {}", bin.display()))?;
        let mut found = None;
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", bin.display()))?;
            if entry.file_name().as_bytes() == bytes {
                found = Some(entry.path());
                break;
            }
        }
        found.with_context(|| {
            format!(
                "`{shown}` is not provided by the tools ({tools_list}); the program must be a \
                 file one of them provides, and the host PATH is never searched"
            )
        })?
    };
    let target = path
        .canonicalize()
        .with_context(|| format!("`{shown}` ({}) does not resolve", path.display()))?;
    if !roots.iter().any(|r| target.starts_with(r)) {
        anyhow::bail!(
            "`{shown}` ({}) resolves to {}, outside every tool's output ({tools_list})",
            path.display(),
            target.display()
        );
    }
    let md = std::fs::metadata(&target)
        .with_context(|| format!("reading the metadata of {}", target.display()))?;
    anyhow::ensure!(
        md.is_file() && md.permissions().mode() & 0o111 != 0,
        "{} (`{shown}`, from {tools_list}) is not executable",
        target.display()
    );
    Ok(path)
}

/// The program a credential command spawns: a source's `run[0]` (acquire),
/// a login's `argv[0]`, a sign-in command's `argv[0]`. One order for all
/// three, so a change to it reaches every kind of command:
///
/// 1. With tools (`sandbox`), only the tools are searched ([`resolve_run0`]),
///    under a runner too, and never the host's `PATH`.
/// 2. Else, with no runner, the host's `PATH` is searched, as the probe does. A
///    command spawned into a cleared environment would otherwise resolve
///    against `confstr(_CS_PATH)`. A name that is not found is spawned as
///    given, and the spawn's error says what is wrong.
/// 3. Else `program` as given: the runner supplies the PATH and resolves the
///    name itself.
///
/// Fails only in case 1; each caller adds its own context.
pub(crate) fn command_program(
    sandbox: Option<&KeptSandbox>,
    under_runner: bool,
    program: &str,
) -> anyhow::Result<PathBuf> {
    Ok(match sandbox {
        Some(sb) => sb.resolve_run0(OsStr::new(program))?,
        None if under_runner => PathBuf::from(program),
        None => which::which(program).unwrap_or_else(|_e| PathBuf::from(program)),
    })
}

/// `bin` then `base`, as one `PATH`, from raw bytes: a tool path need not be
/// UTF-8. A `bin` with a `:` cannot be one `PATH` entry, so it is refused.
pub(crate) fn compose_path(bin: &Path, base: Option<&OsStr>) -> anyhow::Result<OsString> {
    let b = bin.as_os_str().as_bytes();
    anyhow::ensure!(
        !b.contains(&b':'),
        "{} holds a `:`, so it cannot be a PATH entry; move the heph home",
        bin.display()
    );
    let base = base.map(OsStr::as_bytes).filter(|b| !b.is_empty());
    let mut out = Vec::with_capacity(b.len() + base.map_or(0, |b| b.len() + 1));
    out.extend_from_slice(b);
    if let Some(base) = base {
        out.push(b':');
        out.extend_from_slice(base);
    }
    Ok(OsString::from_vec(out))
}

/// Remove every pid directory under `<home>/auth/fetch` that no engine holds
/// ([`PidDirHold`]), and what an interrupted sweep left (`.sweep-*`).
///
/// The lock says whether a directory is held, never the pid number. A held
/// directory is kept whatever its number, and an unheld one is removed even
/// when a live process has that number. This process's own directory is also
/// kept. Some filesystems turn `flock` into record locks that the process owns
/// (Linux NFS without `local_lock=flock`), where a second engine of this
/// process would otherwise take the lock that the first one holds. The next
/// process sweeps what an engine of this process leaves behind.
///
/// One `read_dir`, and per pid directory an `open` and a non-blocking `flock`;
/// nothing when the root does not exist. Best-effort: a failure is logged.
pub(crate) fn sweep_unheld_fetch_sandboxes(home: &Path) {
    let root = fetch_root(home);
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(error = %e, path = %root.display(), "listing credential fetch sandboxes");
            return;
        }
    };
    let me = std::process::id().to_string();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if name.starts_with(SWEEP_PREFIX) {
            // Another sweep may be removing it at this moment: what it
            // already took is not an error.
            match hcore::fsutil::remove_dir_all(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::debug!(
                    error = %e,
                    path = %path.display(),
                    "removing an interrupted sweep's credential fetch sandboxes"
                ),
            }
            continue;
        }
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) || name == me {
            continue;
        }
        if let Err(e) = sweep_pid_dir(&root, &path) {
            tracing::warn!(
                error = %format!("{e:#}"),
                path = %path.display(),
                "removing an unheld engine's credential fetch sandboxes"
            );
        }
    }
}

/// Remove the pid directory `dir` (under `root`) if no engine holds it.
///
/// The sweep takes an exclusive non-blocking lock on the directory's `.lock`.
/// If that path still names the locked file, it renames the directory to
/// `.sweep-*`, releases the lock and removes the renamed tree. An engine that
/// takes its hold meanwhile waits on the lock at most across that `rename`. It
/// then finds that the path does not name the file it locked, and makes the
/// directory again ([`PidDirHold::take_at`]). The sweep never blocks: it skips
/// a directory whose lock is held.
fn sweep_pid_dir(root: &Path, dir: &Path) -> anyhow::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let lock_path = dir.join(PID_LOCK);
    let lock = match open_lock(&lock_path) {
        Ok(f) => f,
        // Another sweep took it.
        Err(e) if removed_under_open(&e) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("opening {}", lock_path.display())),
    };
    match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        // Held: an engine is using it.
        Err(rustix::io::Errno::WOULDBLOCK) => return Ok(()),
        Err(e) => {
            return Err(std::io::Error::from(e))
                .with_context(|| format!("flock(exclusive) {}", lock_path.display()));
        }
    }
    if !names_file(&lock_path, &lock)? {
        // Another sweep renamed it away between the open and the lock.
        return Ok(());
    }
    let me = std::process::id();
    for _ in 0..HOLD_ATTEMPTS {
        // Relaxed: the counter only has to hand out distinct values.
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let grave = root.join(format!("{SWEEP_PREFIX}{me}-{n}"));
        match std::fs::rename(dir, &grave) {
            Ok(()) => {
                drop(lock);
                return remove_grave(&grave, hcore::fsutil::remove_dir_all);
            }
            // The name is a same-numbered process's sweep in another PID
            // namespace: take the next one.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("renaming {} to {}", dir.display(), grave.display()));
            }
        }
    }
    anyhow::bail!(
        "renaming {}: every name tried under {} was taken",
        dir.display(),
        root.display()
    )
}

/// How many times a sweep removes its renamed pid directory before giving up
/// on it.
const GRAVE_ATTEMPTS: usize = 8;

/// Remove `grave`, a pid directory a sweep renamed away, with `remove`
/// ([`hcore::fsutil::remove_dir_all`] outside tests).
///
/// The `open(O_CREAT)` of a holder may look the directory up before the rename.
/// It then creates a new lock file in `grave` once the sweep has unlinked the
/// old one. The final `rmdir` fails with `ENOTEMPTY`, and the removal starts
/// over. Each holder adds at most one file: its hold check then fails, and its
/// next attempt looks the name up again, so never in `grave`. Only the holders
/// that were opening at the rename can add a file, so the attempts are bounded.
/// A later sweep removes whatever is left, as it does any `.sweep-*`.
fn remove_grave(
    grave: &Path,
    mut remove: impl FnMut(&Path) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    for _ in 1..GRAVE_ATTEMPTS {
        match remove(grave) {
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            other => return other.with_context(|| format!("removing {}", grave.display())),
        }
    }
    remove(grave).with_context(|| format!("removing {}", grave.display()))
}

/// The engine's kept sandboxes, keyed by credential address and source config
/// key. Never cleared before engine exit: an installed sandbox stays even when
/// the request that installed it is cancelled.
#[derive(Default)]
pub(crate) struct KeptSandboxes {
    map: parking_lot::Mutex<HashMap<String, Arc<KeptSandbox>>>,
    /// The engine's hold on its pid directory: taken by the first
    /// [`Self::pid_dir`], kept until engine exit. Each sandbox keeps a clone,
    /// so the hold outlives every directory in it.
    pid_dir: parking_lot::Mutex<Option<Arc<PidDirHold>>>,
}

impl KeptSandboxes {
    /// The engine's hold on its pid directory under `home`, taken on the
    /// first call. A failure holds nothing; the next call tries again.
    ///
    /// The mutex is held across [`PidDirHold::take`], whose only wait is on a
    /// sweep's exclusive lock. A sweep takes no other lock and never this
    /// mutex, so this wait cannot cause a deadlock.
    pub(crate) fn pid_dir(&self, home: &Path) -> anyhow::Result<Arc<PidDirHold>> {
        let mut slot = self.pid_dir.lock();
        if let Some(h) = slot.as_ref() {
            return Ok(Arc::clone(h));
        }
        let h = Arc::new(PidDirHold::take(home)?);
        *slot = Some(Arc::clone(&h));
        Ok(h)
    }

    fn key(addr: &str, source_key: &str) -> String {
        let mut k = String::with_capacity(addr.len() + 1 + source_key.len());
        k.push_str(addr);
        k.push('\u{1f}');
        k.push_str(source_key);
        k
    }

    /// The installed sandbox of `addr`'s source keyed `source_key`, if any.
    pub(crate) fn get(&self, addr: &str, source_key: &str) -> Option<Arc<KeptSandbox>> {
        self.map.lock().get(&Self::key(addr, source_key)).cloned()
    }

    /// Install `sb` unless a sandbox is already installed for the key, and
    /// return the installed one. A loser is dropped before this returns, outside
    /// the map's lock: its directory is removed and its holds are released.
    pub(crate) fn install(
        &self,
        addr: &str,
        source_key: &str,
        sb: KeptSandbox,
    ) -> Arc<KeptSandbox> {
        let (installed, loser) = {
            let mut map = self.map.lock();
            match map.entry(Self::key(addr, source_key)) {
                std::collections::hash_map::Entry::Occupied(e) => (Arc::clone(e.get()), Some(sb)),
                std::collections::hash_map::Entry::Vacant(v) => {
                    (Arc::clone(v.insert(Arc::new(sb))), None)
                }
            }
        };
        drop(loser);
        installed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Config, Engine};
    use hcore::hartifactcontent::tar::{TarPacker, TarWalker};
    use hcore::hartifactcontent::{Content, WalkEntry};
    use hcore::hasync::StdCancellationToken;
    use std::io::{Cursor, Read};

    struct TarBytes {
        bytes: Vec<u8>,
        hash: String,
    }

    impl Content for TarBytes {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            Ok(Box::new(Cursor::new(self.bytes.clone())))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(TarWalker::new(Cursor::new(self.bytes.clone()))?))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.hash.clone())
        }
    }

    /// An executable file per path, with the given content hash.
    fn content(hash: &str, files: &[&str]) -> Arc<dyn Content> {
        let mut packer = TarPacker::new();
        for rel in files {
            packer.create_raw(format!("#!/bin/sh\necho {rel}\n").into_bytes(), *rel, true);
        }
        let mut bytes = Vec::new();
        packer.pack(&mut bytes).expect("pack");
        Arc::new(TarBytes {
            bytes,
            hash: hash.to_string(),
        })
    }

    fn tool(
        addr: &str,
        artifacts: Vec<Arc<dyn Content>>,
        support: Vec<Arc<dyn Content>>,
    ) -> ToolResult {
        ToolResult {
            addr: addr.to_string(),
            result: Arc::new(EResult {
                artifacts,
                support_artifacts: support,
                artifacts_meta: Arc::from([]),
            }),
        }
    }

    /// `//tools:cli` (one binary plus a 40-file support tree) and `//tools:kit`
    /// (five binaries, staged per file): three stage entries, 46 files.
    fn two_tools() -> Vec<ToolResult> {
        let tree: Vec<String> = (0..40).map(|i| format!("tools/cli_dist/f{i}")).collect();
        let tree: Vec<&str> = tree.iter().map(String::as_str).collect();
        vec![
            tool(
                "//tools:cli",
                vec![content("aaaa", &["tools/cli"])],
                vec![content("aaab", &tree)],
            ),
            tool(
                "//tools:kit",
                vec![content(
                    "bbbb",
                    &["kit/k1", "kit/k2", "kit/k3", "kit/k4", "kit/k5"],
                )],
                vec![],
            ),
        ]
    }

    /// A fresh hold on this process's pid directory under `home`, as an
    /// engine's first `prepare` takes.
    fn pid_hold(home: &Path) -> Arc<PidDirHold> {
        Arc::new(PidDirHold::take(home).expect("hold the pid dir"))
    }

    async fn prepared(home: &Path) -> KeptSandbox {
        prepare(
            home,
            pid_hold(home),
            "//auth:cli",
            two_tools(),
            Transitive::default(),
            &StdCancellationToken::new(),
        )
        .await
        .expect("prepare")
    }

    fn stage_entries(home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for g in std::fs::read_dir(home.join("stage"))
            .expect("stage")
            .flatten()
        {
            for e in std::fs::read_dir(g.path()).expect("group").flatten() {
                if e.file_type().expect("type").is_dir() {
                    out.push(e.path().canonicalize().expect("canonical"));
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn the_kept_sandbox_is_owner_only() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let sb = prepared(tmp.path()).await;
        let mode = std::fs::metadata(sb.dir())
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{:o}", mode);
        assert!(
            sb.dir()
                .starts_with(fetch_root(tmp.path()).join(std::process::id().to_string()))
        );
    }

    #[tokio::test]
    async fn the_losing_sandbox_is_removed_and_its_holds_dropped() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let home = tmp.path();
        // Two requests stage one credential's tools at once.
        let (a, b) = tokio::join!(prepared(home), prepared(home));
        assert_ne!(a.dir(), b.dir(), "each staging has a directory of its own");
        let (a_dir, b_dir) = (a.dir().to_path_buf(), b.dir().to_path_buf());

        let kept = KeptSandboxes::default();
        let first = kept.install("//auth:cli", "k", a);
        let second = kept.install("//auth:cli", "k", b);
        assert!(
            Arc::ptr_eq(&first, &second),
            "the second install returns the first"
        );
        assert!(a_dir.exists());
        assert!(!b_dir.exists(), "the loser's directory is removed at once");
        drop((first, second));

        // Only the winner still holds the stage entries. Once it is dropped, GC
        // removes every one of them, so the loser left no hold behind.
        let entries = stage_entries(home).len();
        drop(kept);
        assert!(!a_dir.exists());
        assert_eq!(
            hdriver_support::stage::clear_stage(&home.join("stage")).0,
            entries
        );
    }

    #[tokio::test]
    async fn engine_exit_drops_the_holds_and_removes_the_sandbox() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let engine = Engine::new(Config::for_tests(tmp.path())).expect("engine");
        let home = engine.home.to_path_buf();
        let sb = prepared(&home).await;
        let dir = sb.dir().to_path_buf();
        engine
            .credential_cache
            .install_sandbox("//auth:cli", "k", sb);
        assert!(
            engine
                .credential_cache
                .kept_sandbox("//auth:cli", "k")
                .is_some()
        );
        let stage = home.join("stage");
        assert_eq!(
            hdriver_support::stage::clear_stage(&stage).0,
            0,
            "held while the engine lives"
        );

        drop(engine);
        assert!(!dir.exists(), "the directory is gone");
        assert_eq!(
            hdriver_support::stage::clear_stage(&stage).0,
            3,
            "no stage entry is held after the engine drops"
        );
    }

    #[tokio::test]
    async fn a_crashed_engines_credential_sandbox_is_swept_on_next_start() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let home = Engine::new(Config::for_tests(tmp.path()))
            .expect("engine")
            .home
            .to_path_buf();
        let root = fetch_root(&home);
        // A crashed engine's sandbox (its lock file left, nobody holding it),
        // with a read-only dir as a staged tree leaves.
        let dead = root.join(i32::MAX.to_string());
        let dead_ro = dead.join("auth_cli-0").join("tools");
        std::fs::create_dir_all(&dead_ro).expect("mkdir");
        std::fs::write(dead.join(PID_LOCK), "").expect("lock file");
        std::fs::write(dead_ro.join("f"), "x").expect("write");
        std::fs::set_permissions(&dead_ro, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        // Unheld under a live pid number (our parent's, alive while we run):
        // the number does not keep it.
        let reused = root
            .join(std::os::unix::process::parent_id().to_string())
            .join("auth_cli-0");
        std::fs::create_dir_all(&reused).expect("mkdir");
        // What an interrupted sweep left.
        let grave = root.join(format!("{SWEEP_PREFIX}1-0")).join("auth_cli-0");
        std::fs::create_dir_all(&grave).expect("mkdir");

        let _engine = Engine::new(Config::for_tests(tmp.path())).expect("engine");
        assert!(!dead.exists(), "an unheld pid directory is swept");
        assert!(
            !reused.exists(),
            "an unheld pid directory is swept though a live process has its number"
        );
        assert!(
            !grave.exists(),
            "an interrupted sweep's leftover is removed"
        );
        let left: Vec<_> = std::fs::read_dir(&root)
            .expect("read_dir")
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_held_pid_dir_survives_the_sweep_though_its_pid_is_dead() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let home = tmp.path();
        // No process has pid i32::MAX (pid_max is at most 2^22).
        let held = fetch_root(home).join(i32::MAX.to_string());
        let hold = PidDirHold::take_at(held.clone()).expect("hold");
        std::fs::create_dir(held.join("auth_cli-0")).expect("mkdir");
        sweep_unheld_fetch_sandboxes(home);
        assert!(
            held.join("auth_cli-0").exists(),
            "a held pid directory is never swept, whatever its pid number"
        );
        drop(hold);
        sweep_unheld_fetch_sandboxes(home);
        assert!(!held.exists(), "once unheld, the next sweep removes it");
    }

    /// The flock alone keeps a sibling's directory, whatever the own-pid skip
    /// in [`sweep_unheld_fetch_sandboxes`]: a second handle in this process
    /// cannot take the lock another handle holds.
    #[test]
    fn a_sibling_engines_hold_keeps_the_pid_dir_in_one_process() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let home = tmp.path();
        let root = fetch_root(home);
        let hold = PidDirHold::take(home).expect("hold");
        std::fs::create_dir(hold.dir.join("auth_cli-0")).expect("mkdir");
        sweep_pid_dir(&root, &hold.dir).expect("sweep");
        assert!(hold.dir.join("auth_cli-0").exists(), "held: kept");
        let dir = hold.dir.clone();
        drop(hold);
        sweep_pid_dir(&root, &dir).expect("sweep");
        assert!(!dir.exists(), "unheld: removed");
        assert_eq!(
            std::fs::read_dir(&root).expect("read_dir").count(),
            0,
            "the sweep removed what it renamed"
        );
    }

    #[tokio::test]
    async fn two_engines_in_one_process_do_not_sweep_each_other() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let a = Engine::new(Config::for_tests(tmp.path())).expect("engine a");
        let home = a.home.to_path_buf();
        let sb = prepare(
            &home,
            a.credential_cache.sandbox_pid_dir(&home).expect("hold"),
            "//auth:cli",
            two_tools(),
            Transitive::default(),
            &StdCancellationToken::new(),
        )
        .await
        .expect("prepare");
        let a_dir = sb.dir().to_path_buf();
        a.credential_cache.install_sandbox("//auth:cli", "k", sb);

        // B starts (and sweeps) while A's sandbox is kept.
        let b = Engine::new(Config::for_tests(tmp.path())).expect("engine b");
        assert!(a_dir.exists(), "B's start left A's sandbox alone");
        let sb = prepare(
            &home,
            b.credential_cache.sandbox_pid_dir(&home).expect("hold"),
            "//auth:cli",
            two_tools(),
            Transitive::default(),
            &StdCancellationToken::new(),
        )
        .await
        .expect("prepare");
        let b_dir = sb.dir().to_path_buf();
        b.credential_cache.install_sandbox("//auth:cli", "k", sb);
        assert_eq!(a_dir.parent(), b_dir.parent(), "one pid directory");

        drop(a);
        assert!(!a_dir.exists(), "A's exit removed its own sandbox");
        assert!(b_dir.exists(), "and left B's");
        // A third engine's start sweeps nothing B holds either.
        let _c = Engine::new(Config::for_tests(tmp.path())).expect("engine c");
        assert!(b_dir.exists());
    }

    /// Holders and a sweep racing on one pid directory: a directory made under
    /// a hold is never removed while the hold lasts, and nothing waits forever.
    #[test]
    fn a_hold_taken_during_a_sweep_is_never_swept() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let root = fetch_root(tmp.path());
        let dir = root.join(i32::MAX.to_string());
        let sweeper = {
            let (root, dir) = (root.clone(), dir.clone());
            std::thread::spawn(move || {
                for _ in 0..200 {
                    sweep_pid_dir(&root, &dir).expect("sweep");
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            })
        };
        let holders: Vec<_> = (0..4)
            .map(|t| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        let hold = PidDirHold::take_at(dir.clone()).expect("hold");
                        let mine = dir.join(format!("t{t}-{i}"));
                        std::fs::create_dir(&mine).expect("mkdir under the hold");
                        std::thread::yield_now();
                        assert!(mine.exists(), "swept under a hold");
                        assert!(
                            names_file(&dir.join(PID_LOCK), &hold._lock).expect("stat"),
                            "the held lock file was replaced"
                        );
                        std::fs::remove_dir(&mine).expect("rmdir");
                    }
                })
            })
            .collect();
        // Joined on a thread of its own, so a deadlock fails the test at the
        // timeout instead of hanging it.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        // Every thread is joined before the verdict: returning at the first
        // failure would delete the tempdir under the threads still running,
        // and their panics would hide the first one's cause.
        std::thread::spawn(move || {
            let failed = std::iter::once(sweeper)
                .chain(holders)
                .map(std::thread::JoinHandle::join)
                .filter(Result::is_err)
                .count();
            // The receiver is gone only if the test already timed out.
            let _sent = done_tx.send(failed);
        });
        let failed = done_rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the race finished: no deadlock");
        assert_eq!(failed, 0, "sweeper or holder threads failed");
    }

    /// A grave that a late holder's lock file lands in while it is being
    /// removed is still removed: the `rmdir` that fails `ENOTEMPTY` is the
    /// real one, and the next attempt removes the new file.
    #[test]
    fn a_grave_that_gains_a_file_mid_removal_is_still_removed() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let grave = tmp.path().join(format!("{SWEEP_PREFIX}1-0"));
        std::fs::create_dir(&grave).expect("mkdir");
        let mut calls = 0;
        remove_grave(&grave, |g| {
            calls += 1;
            if calls == 1 {
                std::fs::write(g.join(PID_LOCK), b"").expect("the late holder's lock file");
                return std::fs::remove_dir(g);
            }
            hcore::fsutil::remove_dir_all(g)
        })
        .expect("removed on the next attempt");
        assert_eq!(calls, 2);
        assert!(!grave.exists());
    }

    /// A grave that keeps gaining files is given up on after a bounded number
    /// of attempts, with the error, instead of looping.
    #[test]
    fn a_grave_that_keeps_gaining_files_is_given_up_on() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let grave = tmp.path().join(format!("{SWEEP_PREFIX}1-0"));
        std::fs::create_dir(&grave).expect("mkdir");
        let mut calls = 0;
        let err = remove_grave(&grave, |g| {
            calls += 1;
            std::fs::write(g.join(format!("lock-{calls}")), b"").expect("a late lock file");
            std::fs::remove_dir(g)
        })
        .expect_err("never empty");
        assert_eq!(calls, GRAVE_ATTEMPTS);
        assert!(
            err.chain()
                .filter_map(|c| c.downcast_ref::<std::io::Error>())
                .any(|e| e.kind() == std::io::ErrorKind::DirectoryNotEmpty),
            "{err:#}"
        );
    }

    /// `EINVAL` from the lock file's open counts as a sweep removing the
    /// directory under the open, as `ENOENT` does; other errnos do not.
    #[test]
    fn an_open_racing_a_directorys_removal_reads_as_swept() {
        let errno = |e: rustix::io::Errno| std::io::Error::from_raw_os_error(e.raw_os_error());
        assert!(removed_under_open(&errno(rustix::io::Errno::NOENT)));
        assert!(removed_under_open(&errno(rustix::io::Errno::INVAL)));
        assert!(!removed_under_open(&errno(rustix::io::Errno::ACCESS)));
        assert!(!removed_under_open(&errno(rustix::io::Errno::NOSPC)));
    }

    /// A pid directory that `mkdir` found taken but that a sweep renamed away
    /// before anyone looked again does not fail the hold's create step. A
    /// dangling symlink holds the name the way that directory did: `mkdir`
    /// says it exists, a `stat` says it does not.
    #[test]
    fn a_pid_dir_swept_after_its_mkdir_does_not_fail_the_create() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let root = fetch_root(tmp.path());
        std::fs::create_dir_all(&root).expect("mkdir");
        let dir = root.join(i32::MAX.to_string());
        std::os::unix::fs::symlink(root.join(".sweep-gone"), &dir).expect("symlink");
        create_pid_dir(&dir).expect("EEXIST is left to the lock checks");
    }

    #[tokio::test]
    async fn kept_sandbox_fds_are_bounded_by_entries_not_files() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let sb = prepared(tmp.path()).await;
        // One flock per hold: 46 files in 3 stage entries hold 3 descriptors.
        assert_eq!(sb.holds.len(), 3);
        assert_eq!(stage_entries(tmp.path()).len(), 3);
    }

    #[tokio::test]
    async fn the_credential_sandbox_links_into_the_shared_stage_and_copies_no_tool_tree() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let home = tmp.path();
        let sb = prepared(home).await;

        // Nothing under the sandbox is a copy. The support tree (40 files) is
        // one subtree link into its stage entry. The 6 per-file tool files are
        // what the stage's `share_file` puts in any target's sandbox: a
        // hardlink on Linux, an APFS clone on macOS, with no data copied.
        // `bin/` holds symlinks. The only other regular files are heph's lists.
        let tools_dir = sb.dir().join("tools");
        let mut shared = Vec::new();
        let mut stack = vec![sb.dir().to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("read_dir").flatten() {
                let ft = e.file_type().expect("type");
                if ft.is_dir() {
                    stack.push(e.path());
                } else if !ft.is_symlink() {
                    let p = e.path();
                    if p.starts_with(&tools_dir) {
                        shared.push(p);
                    } else {
                        assert!(p.starts_with(sb.dir().join("lists")), "{}", p.display());
                    }
                }
            }
        }
        assert_eq!(shared.len(), 6, "only the per-file tool files: {shared:?}");
        for name in ["cli", "k1", "k5"] {
            assert!(
                std::fs::symlink_metadata(sb.bin().join(name))
                    .expect("stat")
                    .file_type()
                    .is_symlink()
            );
        }

        // The support tree resolves into a held stage entry.
        let held: Vec<PathBuf> = sb
            .holds
            .iter()
            .map(|h| h.path().canonicalize().expect("canonical"))
            .collect();
        let f0 = tools_dir
            .join("tools/cli_dist/f0")
            .canonicalize()
            .expect("resolve");
        assert!(held.iter().any(|h| f0.starts_with(h)), "{}", f0.display());

        // And those are the entries a target using the tool links to.
        let mut target_holds = Vec::new();
        for t in two_tools() {
            let link_root = home.join("target").join(sanitize(&t.addr));
            for (a, per_file) in t
                .result
                .artifacts
                .iter()
                .map(|a| (a, true))
                .chain(t.result.support_artifacts.iter().map(|a| (a, false)))
            {
                let h = stage_and_link(
                    a,
                    &home.join("stage"),
                    &t.addr,
                    &link_root,
                    None,
                    &[],
                    per_file,
                    &StdCancellationToken::new(),
                )
                .await
                .expect("stage")
                .expect("hold");
                target_holds.push(h.path().canonicalize().expect("canonical"));
            }
        }
        let mut held = held;
        held.sort();
        target_holds.sort();
        assert_eq!(held, target_holds);
        assert_eq!(stage_entries(home), held, "no second copy was staged");
    }

    #[tokio::test]
    async fn stage_gc_skips_a_held_credential_sandbox() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let home = tmp.path();
        let stage = home.join("stage");
        let sb = prepared(home).await;
        assert_eq!(hdriver_support::stage::clear_stage(&stage).0, 0);
        assert_eq!(stage_entries(home).len(), 3, "GC removed no held entry");
        assert!(
            sb.resolve_run0(OsStr::new("cli")).is_ok(),
            "the sandbox still runs its tool after GC"
        );
        drop(sb);
        assert_eq!(hdriver_support::stage::clear_stage(&stage).0, 3);
    }

    /// Acquire, login and sign-in commands share one lookup. With tools it
    /// searches only the tools, under a runner too, and never the host's PATH.
    /// Else it searches the host's PATH, or with a runner leaves the name as
    /// given for the runner to resolve.
    #[tokio::test]
    async fn command_program_looks_in_tools_then_host_path_then_runner() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let sb = prepared(tmp.path()).await;
        let in_tools = command_program(Some(&sb), false, "cli").expect("a tool");
        assert!(in_tools.starts_with(sb.bin()), "{}", in_tools.display());
        assert_eq!(
            command_program(Some(&sb), true, "cli").expect("a tool under a runner"),
            in_tools,
            "tools win over a runner"
        );
        let err = command_program(Some(&sb), false, "sh").expect_err("host-only name");
        assert!(
            format!("{err:#}").contains("the host PATH is never searched"),
            "{err:#}"
        );

        let host = which::which("sh").expect("sh on the host PATH");
        assert!(host.is_absolute());
        assert_eq!(command_program(None, false, "sh").expect("host"), host);
        assert_eq!(
            command_program(None, false, "heph-no-such-program").expect("spawned as given"),
            PathBuf::from("heph-no-such-program")
        );

        assert_eq!(
            command_program(None, true, "sh").expect("runner"),
            PathBuf::from("sh"),
            "under a runner the host PATH is not asked"
        );
    }

    #[tokio::test]
    async fn two_tools_providing_one_name_link_the_first() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let tools = vec![
            tool("//a:cli", vec![content("a1", &["a/cli"])], vec![]),
            tool("//b:cli", vec![content("b1", &["b/cli"])], vec![]),
        ];
        let sb = prepare(
            tmp.path(),
            pid_hold(tmp.path()),
            "//auth:x",
            tools,
            Transitive::default(),
            &StdCancellationToken::new(),
        )
        .await
        .expect("prepare");
        let p = sb.resolve_run0(OsStr::new("cli")).expect("resolve");
        let body = std::fs::read_to_string(p).expect("read");
        assert!(body.contains("a/cli"), "{body}");
        assert_eq!(sb.tools(), ["//a:cli", "//b:cli"]);
        // The command's PATH starts with this sandbox's bin/.
        let path = sb.path_env(Some(OsStr::new("/usr/bin"))).expect("path");
        let mut want = sb.bin().as_os_str().as_bytes().to_vec();
        want.extend_from_slice(b":/usr/bin");
        assert_eq!(path.as_bytes(), want);
    }

    /// Content whose hash cannot be read: staging it fails.
    struct Broken;

    impl Content for Broken {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            anyhow::bail!("broken")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            anyhow::bail!("broken")
        }
        fn hashout(&self) -> anyhow::Result<String> {
            anyhow::bail!("broken")
        }
    }

    #[tokio::test]
    async fn a_failed_staging_leaves_no_directory() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let mut tools = two_tools();
        tools.push(tool("//tools:broken", vec![Arc::new(Broken)], vec![]));
        let err = prepare(
            tmp.path(),
            pid_hold(tmp.path()),
            "//auth:cli",
            tools,
            Transitive::default(),
            &StdCancellationToken::new(),
        )
        .await
        .expect_err("staging fails");
        assert!(format!("{err:#}").contains("//tools:broken"), "{err:#}");
        let pid_dir = fetch_root(tmp.path()).join(std::process::id().to_string());
        let left: Vec<_> = std::fs::read_dir(pid_dir)
            .expect("read_dir")
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n != PID_LOCK)
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// `bin/` is one folder for all tools, so two names that are one file on a
    /// Mac are refused there. Linux links both.
    #[tokio::test]
    async fn two_tools_with_one_name_on_a_mac_are_refused_there() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let tools = vec![
            tool("//a:cli", vec![content("aaaa", &["a/Cli"])], vec![]),
            tool("//b:cli", vec![content("bbbb", &["b/cli"])], vec![]),
        ];
        let prepared = prepare(
            tmp.path(),
            pid_hold(tmp.path()),
            "//auth:cli",
            tools,
            Transitive::default(),
            &StdCancellationToken::new(),
        )
        .await;
        if !hcore::case_clash::refused_here() {
            let sandbox = prepared.expect("two tools on Linux");
            for (name, from) in [("Cli", "a/Cli"), ("cli", "b/cli")] {
                let script = std::fs::read_to_string(sandbox.bin.join(name)).expect("a tool");
                assert!(script.contains(from), "{name}: {script}");
            }
            return;
        }
        let err = format!("{:#}", prepared.expect_err("a clash"));
        let want = "holds Cli of //a:cli and cli of //b:cli, which are one name";
        assert!(err.contains(want), "{err}");
    }

    /// Two artifacts of one tool, which Linux made and a remote cache serves:
    /// each is fine by itself, and a Mac would run one file as the other.
    #[tokio::test]
    async fn a_tool_with_one_name_in_two_artifacts_is_refused_on_a_mac() {
        let halves = || {
            let support = vec![content("bbbb", &["t/2621a"])];
            tool("//a:cli", vec![content("aaaa", &["t/2621A"])], support)
        };
        // As a tool, and as what one hands down.
        for as_dep in [false, true] {
            let tmp = hcore::fsutil::tempdir().expect("tempdir");
            let mut transitive = Transitive::default();
            let mut tools = vec![halves()];
            if as_dep {
                tools = vec![tool("//b:cli", vec![content("cccc", &["b/cli"])], vec![])];
                let both = vec![content("aaaa", &["t/A"]), content("bbbb", &["t/a"])];
                transitive.deps = vec![(tool("//a:cli", both, vec![]), vec![])];
            }
            let prepared = prepare(
                tmp.path(),
                pid_hold(tmp.path()),
                "//auth:cli",
                tools,
                transitive,
                &StdCancellationToken::new(),
            )
            .await;
            if !hcore::case_clash::refused_here() {
                prepared.expect("two files on Linux");
                continue;
            }
            let err = format!("{:#}", prepared.expect_err("a clash"));
            assert!(err.contains("staging"), "{err}");
            assert!(err.contains("what //a:cli makes holds t/"), "{err}");
        }
    }

    /// A hand-built tool layout for the `run0_*` tests: `root` is one tool's
    /// output, `bin` links into it, `outside` is the host.
    struct Layout {
        _tmp: hcore::fsutil::TempDir,
        root: PathBuf,
        bin: PathBuf,
        outside: PathBuf,
        roots: Vec<PathBuf>,
        tools: Vec<String>,
    }

    fn write_exec(p: &Path, mode: u32) {
        std::fs::write(p, "#!/bin/sh\n").expect("write");
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }

    fn layout() -> Layout {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let root = tmp.path().join("tool");
        let bin = tmp.path().join("bin");
        let outside = tmp.path().join("host");
        for d in [&root, &bin, &outside] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        write_exec(&root.join("cli"), 0o755);
        write_exec(&root.join("plain"), 0o644);
        write_exec(&root.join("my tool é"), 0o755);
        write_exec(&outside.join("cli"), 0o755);
        write_exec(&outside.join("ctl"), 0o755);
        std::os::unix::fs::symlink(outside.join("cli"), root.join("escape")).expect("symlink");
        for name in ["cli", "plain", "my tool é", "escape"] {
            std::os::unix::fs::symlink(root.join(name), bin.join(name)).expect("symlink");
        }
        let roots = vec![root.canonicalize().expect("canonical")];
        Layout {
            _tmp: tmp,
            root,
            bin,
            outside,
            roots,
            tools: vec!["//tools:cli".to_string()],
        }
    }

    fn run0(l: &Layout, program: impl AsRef<OsStr>) -> anyhow::Result<PathBuf> {
        resolve_run0(&l.bin, &l.roots, &l.tools, program.as_ref())
    }

    fn refused(l: &Layout, program: impl AsRef<OsStr>, needle: &str) {
        let program = program.as_ref();
        let err = run0(l, program).expect_err(&format!("{program:?} must be refused"));
        let msg = format!("{err:#}");
        assert!(msg.contains(needle), "{program:?}: {msg}");
    }

    /// A tool that fails to build is not covered here: the fetch reports it, not
    /// the resolver.
    #[test]
    fn run0_outside_the_tools_is_refused() {
        let l = layout();
        // `cli` in the tool and on the host: the tool's, never the host's.
        assert_eq!(run0(&l, "cli").expect("cli"), l.bin.join("cli"));
        // Only on the host PATH: refused, naming the tools searched.
        refused(&l, "ctl", "not provided by the tools (//tools:cli)");
        // Near miss.
        refused(&l, "cli2", "not provided by the tools");
        // Absolute, inside a tool's output.
        let inside = l.root.join("cli");
        assert_eq!(run0(&l, &inside).expect("absolute inside"), inside);
        // Absolute outside every tool, and relative paths.
        refused(&l, l.outside.join("cli"), "outside every tool's output");
        refused(&l, "../cli", "a relative path names no tool");
        refused(&l, "./cli", "a relative path names no tool");
        refused(&l, "tool/cli", "a relative path names no tool");
        // A link inside a tool pointing at the host: refused, naming the link.
        refused(&l, "escape", &format!("{}", l.bin.join("escape").display()));
        refused(&l, "escape", "outside every tool's output");
        // Not executable: names the file.
        refused(&l, "plain", "is not executable");
        refused(&l, "plain", "plain");
        // Spaces and non-ASCII in the name and the path.
        assert_eq!(
            run0(&l, "my tool é").expect("spaces"),
            l.bin.join("my tool é")
        );
        // Empty.
        refused(&l, "", "empty");
    }

    /// Non-UTF-8 bytes, where the filesystem accepts such a name (APFS does
    /// not; Linux filesystems do).
    #[test]
    fn run0_accepts_a_non_utf8_tool_name_where_the_filesystem_does() {
        let l = layout();
        let name = OsStr::from_bytes(b"cli\xff");
        let file = l.root.join(name);
        if std::fs::write(&file, "#!/bin/sh\n").is_err() {
            return;
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::os::unix::fs::symlink(&file, l.bin.join(name)).expect("symlink");
        assert_eq!(run0(&l, name).expect("non-utf8"), l.bin.join(name));
    }

    /// `CLI` does not resolve to a tool's `cli`, though macOS's
    /// case-insensitive filesystem would open it.
    #[test]
    fn run0_case_is_compared_byte_exact_on_every_platform() {
        let l = layout();
        refused(&l, "CLI", "not provided by the tools");
        refused(&l, "Cli", "not provided by the tools");
        assert!(run0(&l, "cli").is_ok());
    }

    #[test]
    fn path_is_composed_from_raw_bytes() {
        let bin = Path::new(OsStr::from_bytes(b"/h o\xffme/bin"));
        let path = compose_path(bin, Some(OsStr::new("/usr/bin:/bin"))).expect("compose");
        assert_eq!(path.as_bytes(), b"/h o\xffme/bin:/usr/bin:/bin");
        assert_eq!(
            compose_path(bin, None).expect("compose").as_bytes(),
            bin.as_os_str().as_bytes()
        );
        assert_eq!(
            compose_path(bin, Some(OsStr::new("")))
                .expect("compose")
                .as_bytes(),
            bin.as_os_str().as_bytes()
        );
        assert!(compose_path(Path::new("/a:b/bin"), None).is_err());
    }
}
