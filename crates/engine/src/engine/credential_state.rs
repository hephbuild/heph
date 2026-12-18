//! Per-user sign-in state: what a signing-in credential source keeps between
//! `heph auth login`s, under `~/.heph/auth-state/<digest>/`.
//!
//! The host owns all of it: where a state lives (a digest of the component
//! and the parts its declaration names, so nothing a BUILD file writes
//! becomes a path component), the cross-process lock a login holds, the
//! files only the host writes (`generation`, `choices.json`, `meta.json`),
//! every path a source names (checked here, and walked without following a
//! link), and the policy that answers a source's choice.
//!
//! IO here is blocking and small; async callers run it through
//! [`hcore::blocking::run`]. Nothing here logs a state file's contents, a
//! choice's value or a generation.

use crate::engine::error::CancelledError;
use crate::engine::keyed_file_lock::{KeyedFileGuard, KeyedFileLock};
use crate::engine::result_lock::LockBackend;
use anyhow::Context as _;
use hlock::hlock::Ctoken;
use hplugin::credential::sign_in::escape_control;
use hplugin::credential::source::{
    ChoiceFrom, ChoiceRequest, ChoiceUnavailable, Chosen, HostRefusal, SignInReport,
};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The host-owned files' format, written into each of them. A file of an
/// older format is upgraded through [`MIGRATIONS`]: in memory by any
/// reader, and on disk by whoever takes the state's lock. A newer format is
/// refused, never read as empty or downgraded.
pub const STATE_FORMAT: u32 = 1;

/// The state layout's version: in every digest's preimage, so changing it
/// orphans every state (a loud re-login). Moving it is for what no migration
/// can express (what a digest covers); a change to the host-owned files
/// bumps [`STATE_FORMAT`] and adds a migration instead.
const STATE_LAYOUT: u32 = 1;

/// The most a state file may hold, read or written.
pub const STATE_FILE_CAP: usize = 1 << 20;

/// The longest `rel` a source may name.
pub const REL_CAP: usize = 1024;

/// The longest part of a `rel`: what ext4 and APFS both accept.
const PART_CAP: usize = 255;

/// The source's scratch directory, emptied by the host around each login.
pub const TMP_DIR: &str = "tmp";

const GENERATION_FILE: &str = "generation";
const CHOICES_FILE: &str = "choices.json";
const META_FILE: &str = "meta.json";

/// Top-level names only the host writes.
pub const HOST_OWNED: [&str; 3] = [META_FILE, CHOICES_FILE, GENERATION_FILE];

/// The root's name under the user's heph directory.
const STATE_DIR_NAME: &str = "auth-state";

/// Where a logout moves a state before deleting it.
const GONE_PREFIX: &str = ".gone-";

/// A write's temporary name, in the file's own directory.
const TEMP_PREFIX: &str = ".heph-tmp-";

/// A state directory's name: hex of the first 16 bytes of its digest.
const DIGEST_HEX_LEN: usize = 32;

/// How many invalid answers a prompt takes before it fails.
const MAX_ANSWERS: usize = 3;

/// `~/.heph/auth-state`, for an already-read `HOME`. The user's heph
/// directory, not a workspace's: one sign-in serves every checkout. An unset
/// `HOME` is an error naming it; heph never guesses.
pub fn state_root(home: Option<&OsStr>) -> anyhow::Result<PathBuf> {
    Ok(hcore::userdir::heph_user_dir_from(home)
        .context("locating the sign-in state")?
        .join(STATE_DIR_NAME))
}

/// `~/.heph/lock/auth-state`: where the state locks live, outside the tree
/// a logout deletes, so a lock never sits on an inode logout can remove.
pub fn state_lock_dir(home: Option<&OsStr>) -> anyhow::Result<PathBuf> {
    Ok(hcore::userdir::heph_user_dir_from(home)
        .context("locating the sign-in state locks")?
        .join("lock")
        .join(STATE_DIR_NAME))
}

/// The state directory's name for a component and the parts its
/// declaration names: hex(sha256(len-prefixed [`STATE_LAYOUT`] ‖ component ‖
/// each part)), first 32 hex characters.
pub fn state_digest(component: &str, parts: &[String]) -> String {
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    field(&STATE_LAYOUT.to_le_bytes());
    field(component.as_bytes());
    for part in parts {
        field(part.as_bytes());
    }
    let digest = hasher.finalize();
    hex::encode(
        digest
            .iter()
            .take(DIGEST_HEX_LEN / 2)
            .copied()
            .collect::<Vec<u8>>(),
    )
}

fn state_refusal(reason: String) -> HostRefusal {
    HostRefusal::State { reason }
}

/// `rel` as a message shows it: control bytes escaped, cut at 80 characters.
fn shown(rel: &str) -> String {
    let mut out: String = escape_control(rel).chars().take(80).collect();
    if out.len() < rel.len() && rel.chars().count() > 80 {
        out.push('…');
    }
    out
}

fn rel_refusal(rel: &str, why: impl std::fmt::Display) -> HostRefusal {
    state_refusal(format!("state path `{}` refused: {why}", shown(rel)))
}

/// Check a path a source names inside its state: `/`-separated parts of
/// `[A-Za-z0-9._-]{1,255}`, ASCII, no `.`/`..`, no empty part, no leading
/// or trailing `/`, no `\`, at most 1024 bytes, and not a top-level
/// host-owned name.
#[expect(clippy::result_large_err, reason = "a refusal is the cold path")]
pub fn validate_rel(rel: &str) -> Result<(), HostRefusal> {
    if rel.is_empty() {
        return Err(rel_refusal(rel, "it is empty"));
    }
    if rel.len() > REL_CAP {
        return Err(rel_refusal(
            rel,
            format!("it is longer than {REL_CAP} bytes"),
        ));
    }
    if !rel.is_ascii() {
        return Err(rel_refusal(rel, "it is not ASCII"));
    }
    if rel.contains('\\') {
        return Err(rel_refusal(rel, "it contains `\\`"));
    }
    if rel.starts_with('/') || rel.ends_with('/') {
        return Err(rel_refusal(rel, "it starts or ends with `/`"));
    }
    for part in rel.split('/') {
        if part.is_empty() {
            return Err(rel_refusal(rel, "it has an empty part"));
        }
        if part == "." || part == ".." {
            return Err(rel_refusal(rel, format!("it has a `{part}` part")));
        }
        if part.len() > PART_CAP {
            return Err(rel_refusal(
                rel,
                format!("a part is longer than {PART_CAP} bytes"),
            ));
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(rel_refusal(rel, "a part has a byte outside [A-Za-z0-9._-]"));
        }
    }
    if HOST_OWNED.contains(&rel) {
        return Err(rel_refusal(rel, "only heph writes it"));
    }
    Ok(())
}

/// The cross-process locks on sign-in states, one `flock(2)` file per state
/// digest under [`state_lock_dir`]. A login holds its state's lock for the
/// whole call, the human's time included; a logout holds it for one state's
/// rename.
pub struct StateLocks {
    lock: KeyedFileLock,
    /// Created before the first lock, for the file backend.
    dir: Option<PathBuf>,
}

impl std::fmt::Debug for StateLocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateLocks")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl StateLocks {
    /// File locks under `dir`, mutually exclusive across processes.
    pub fn new(dir: PathBuf) -> Self {
        Self::with_backend(LockBackend::Fs, dir)
    }

    /// File locks under `dir`, or in-process locks for a caller that opted
    /// out of file locking.
    pub fn with_backend(backend: LockBackend, dir: PathBuf) -> Self {
        Self {
            lock: KeyedFileLock::new(backend, dir.clone(), ".lock"),
            dir: matches!(backend, LockBackend::Fs).then_some(dir),
        }
    }

    /// Take `digest`'s lock. When another holder has it, `on_wait` is called
    /// once before waiting (the caller says "waiting for another sign-in to
    /// …"). A cancelled or dropped wait holds and leaks nothing.
    pub async fn lock(
        &self,
        digest: &str,
        on_wait: impl FnOnce(),
        ctoken: Ctoken<'_>,
    ) -> anyhow::Result<StateGuard> {
        if let Some(dir) = &self.dir {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| {
                    format!("creating the sign-in lock directory {}", dir.display())
                })?;
        }
        if let Some(guard) = self
            .lock
            .try_write(digest.to_owned())
            .with_context(|| format!("locking sign-in state {digest}"))?
        {
            return Ok(StateGuard(std::sync::Mutex::new(guard)));
        }
        on_wait();
        let guard = self
            .lock
            .write(digest.to_owned(), ctoken)
            .await
            .with_context(|| format!("waiting for the lock on sign-in state {digest}"))?;
        Ok(StateGuard(std::sync::Mutex::new(guard)))
    }
}

/// A held state lock; dropping it releases the lock. The mutex is never
/// locked: it makes the guard `Sync`, so clones of a
/// [`SignInState::holding`] can share it across blocking jobs.
pub struct StateGuard(
    #[expect(dead_code, reason = "held for its drop")] std::sync::Mutex<KeyedFileGuard>,
);

impl std::fmt::Debug for StateGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StateGuard")
    }
}

/// One choice's stored answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredChoice {
    pub value: String,
    pub from: ChoiceFrom,
    /// When it was answered, RFC 3339.
    pub at: String,
}

/// What `meta.json` holds beside the state: whose state it is and what the
/// last sign-in reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateMeta {
    pub component: String,
    pub parts: Vec<String>,
    pub report: SignInReport,
}

#[derive(Deserialize)]
struct FormatProbe {
    format: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct GenerationFile {
    format: u32,
    /// The session's: moved by a login that may have changed whose session
    /// it is, and so re-keying every credential on the state.
    generation: String,
    /// Each choice scope's, moved by a login of a credential declaring it.
    /// A scope no login has moved yet is absent. A file written before
    /// scopes were kept has none, which reads as "no scope moved yet": safe,
    /// since a move always writes a fresh value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    scopes: BTreeMap<String, String>,
}

/// A state's generations, as one read of its `generation` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generations {
    /// The session's.
    pub session: String,
    /// Each choice scope's that a login has moved, by scope.
    pub scopes: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct ChoicesFile {
    format: u32,
    #[serde(default)]
    choices: BTreeMap<String, StoredChoice>,
}

#[derive(Serialize, Deserialize)]
struct MetaFile {
    format: u32,
    #[serde(flatten)]
    meta: StateMeta,
}

/// One step of the host-owned files' format chain: turns the file `name`
/// (one of [`HOST_OWNED`]) from format `from` into format `from + 1`, or
/// removes it (`None`). The runner stamps the new `"format"`; a step changes
/// the rest. A step sees one file, so a crash between two files' writes
/// leaves each file at a format the chain still upgrades.
#[derive(Debug)]
pub(crate) struct Migration {
    pub(crate) from: u32,
    pub(crate) step:
        fn(name: &str, file: serde_json::Value) -> anyhow::Result<Option<serde_json::Value>>,
}

/// A format chain: the format it upgrades to and its steps, oldest first,
/// each `from` one more than the last's and the last's `from + 1` equal to
/// `current` (`host_chain_is_contiguous` holds [`HOST_CHAIN`] to it).
#[derive(Debug)]
pub(crate) struct Chain {
    pub(crate) current: u32,
    pub(crate) steps: &'static [Migration],
}

/// Every migration of the host-owned files. Adding format N + 1 is one
/// step `{ from: N, step }` here and `STATE_FORMAT` moved to N + 1.
const MIGRATIONS: &[Migration] = &[];

/// The chain every reader and every lock holder runs.
pub(crate) const HOST_CHAIN: Chain = Chain {
    current: STATE_FORMAT,
    steps: MIGRATIONS,
};

/// What [`Chain::upgrade`] made of a file.
#[derive(Debug, PartialEq)]
pub(crate) enum Upgraded {
    /// Already at the chain's format: nothing to write.
    Current(serde_json::Value),
    /// Upgraded from an older format: the file's new value, or `None` when
    /// a step removed it.
    Migrated(Option<serde_json::Value>),
}

impl Chain {
    /// `file` (the host-owned file `name`) at this chain's format. A newer
    /// format, a format older than any step starts from, or no format is
    /// refused: a newer heph's state is never read as empty and then
    /// overwritten, nor written back in an older format.
    pub(crate) fn upgrade(&self, name: &str, file: serde_json::Value) -> anyhow::Result<Upgraded> {
        let current = self.current;
        // An array would deserialize positionally into the probe.
        if !file.is_object() {
            anyhow::bail!("it is not a JSON object");
        }
        let probe = FormatProbe::deserialize(&file).context("parsing its format")?;
        let Some(mut format) = probe.format else {
            anyhow::bail!("it has no format");
        };
        if format == current {
            return Ok(Upgraded::Current(file));
        }
        if format > current {
            anyhow::bail!(
                "it has format {format}, and this heph reads format {current} \
                 (written by another heph version?); `heph auth logout` starts over"
            );
        }
        let oldest = self.steps.first().map_or(current, |m| m.from);
        if format < oldest {
            anyhow::bail!(
                "it has format {format}, older than any this heph upgrades (format \
                 {oldest} and later); `heph auth logout` starts over"
            );
        }
        let mut value = file;
        while format < current {
            let Some(m) = self.steps.iter().find(|m| m.from == format) else {
                anyhow::bail!("no migration from format {format} to {}", format + 1);
            };
            let Some(mut next) = (m.step)(name, value)
                .with_context(|| format!("upgrading it from format {format}"))?
            else {
                return Ok(Upgraded::Migrated(None));
            };
            format += 1;
            let Some(obj) = next.as_object_mut() else {
                anyhow::bail!("upgrading it to format {format} gave a value that is not an object");
            };
            obj.insert("format".to_owned(), format.into());
            value = next;
        }
        Ok(Upgraded::Migrated(Some(value)))
    }
}

/// A host-owned file's value at [`STATE_FORMAT`], upgraded in memory when
/// older (see [`Chain::upgrade`]); `None` when a migration removed it.
fn parse_host<T: DeserializeOwned>(name: &str, bytes: &[u8]) -> anyhow::Result<Option<T>> {
    let file: serde_json::Value = serde_json::from_slice(bytes).context("parsing it")?;
    let value = match HOST_CHAIN.upgrade(name, file)? {
        Upgraded::Current(v) | Upgraded::Migrated(Some(v)) => v,
        Upgraded::Migrated(None) => return Ok(None),
    };
    T::deserialize(value).map(Some).context("parsing it")
}

fn choice_key(id: &str, scope: &str) -> String {
    format!("{id}/{scope}")
}

fn io_err(e: Errno) -> io::Error {
    io::Error::from(e)
}

fn ignore_missing(r: rustix::io::Result<()>) -> io::Result<()> {
    match r {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(io_err(e)),
    }
}

/// Sixteen random hex characters.
fn random_hex16() -> String {
    // Both halves of a v4 uuid have fixed bits, at different positions, so
    // their XOR is 64 random bits.
    let (hi, lo) = uuid::Uuid::new_v4().as_u64_pair();
    format!("{:016x}", hi ^ lo)
}

/// The root's cache directory tag (<https://bford.info/cachedir/>): backup
/// tools that honour it (`tar --exclude-caches`, restic, borg) skip the root.
const CACHEDIR_TAG: &str = "CACHEDIR.TAG";

/// What every cache directory tag starts with.
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// The tag's whole body.
const CACHEDIR_TAG_BODY: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by heph.\n\
    # For information about cache directory tags, see:\n\
    #\thttps://bford.info/cachedir/\n";

/// Write the root's [`CACHEDIR_TAG`] unless one already starts with the
/// signature: a temporary name in the root, `0600`, renamed over it.
/// Best-effort: a failure is logged at debug and never fails the caller. A
/// logout never takes the tag for a state ([`is_digest`]) and sweeps a
/// temporary a crash left.
fn tag_root(root_fd: &OwnedFd, root: &Path) {
    if let Err(e) = write_tag(root_fd) {
        tracing::debug!(
            dir = %root.display(),
            error = %e,
            "could not write the sign-in state's CACHEDIR.TAG"
        );
    }
}

fn write_tag(root_fd: &OwnedFd) -> io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    match rustix::fs::openat(root_fd, CACHEDIR_TAG, flags, Mode::empty()) {
        Ok(fd) => {
            let mut head = Vec::with_capacity(CACHEDIR_SIGNATURE.len());
            std::fs::File::from(fd)
                .take(CACHEDIR_SIGNATURE.len() as u64)
                .read_to_end(&mut head)?;
            if head == CACHEDIR_SIGNATURE {
                return Ok(());
            }
        }
        Err(Errno::NOENT) => {}
        Err(e) => return Err(io_err(e)),
    }
    let tmp = format!("{TEMP_PREFIX}{}", random_hex16());
    let fd = rustix::fs::openat(
        root_fd,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io_err)?;
    let written = std::fs::File::from(fd)
        .write_all(CACHEDIR_TAG_BODY)
        .and_then(|()| {
            rustix::fs::renameat(root_fd, tmp.as_str(), root_fd, CACHEDIR_TAG).map_err(io_err)
        });
    if written.is_err()
        && let Err(e) = rustix::fs::unlinkat(root_fd, tmp.as_str(), AtFlags::empty())
    {
        tracing::debug!(error = %e, "removing the CACHEDIR.TAG temp file");
    }
    written
}

/// The names in `dir`, without `.` and `..`.
fn list_names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut entries = rustix::fs::Dir::read_from(dir).map_err(io_err)?;
    let mut out = Vec::new();
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(io_err)?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            out.push(name.to_owned());
        }
    }
    Ok(out)
}

/// Open `name` in `parent` as a directory to empty it, never through a link.
/// A directory its owner cannot read is made readable first.
fn open_for_removal(parent: BorrowedFd<'_>, name: &CStr) -> io::Result<Option<OwnedFd>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::ACCESS) => {
            rustix::fs::chmodat(parent, name, Mode::RWXU, AtFlags::empty()).map_err(io_err)?;
            match rustix::fs::openat(parent, name, flags, Mode::empty()) {
                Ok(fd) => Ok(Some(fd)),
                Err(Errno::NOENT) => Ok(None),
                Err(e) => Err(io_err(e)),
            }
        }
        Err(e) => Err(io_err(e)),
    }
}

/// Remove `name` in `parent`: a file or link (the link itself, never what it
/// points at), or a whole directory tree. Each directory is made writable by
/// its owner before its entries go, so a read-only tree a vendor CLI wrote
/// is removed too. A missing entry is not an error.
fn remove_entry_at(parent: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    let stat = match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(io_err(e)),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return ignore_missing(rustix::fs::unlinkat(parent, name, AtFlags::empty()));
    }
    let Some(dir) = open_for_removal(parent, name)? else {
        return Ok(());
    };
    rustix::fs::fchmod(&dir, Mode::RWXU).map_err(io_err)?;
    for child in list_names(&dir)? {
        remove_entry_at(dir.as_fd(), &child)?;
    }
    drop(dir);
    ignore_missing(rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR))
}

fn cstring(name: &str) -> anyhow::Result<CString> {
    CString::new(name).with_context(|| format!("`{}` contains a NUL byte", shown(name)))
}

/// One sign-in state: `<root>/<digest>/` for a component and its parts.
#[derive(Debug, Clone)]
pub struct SignInState {
    root: PathBuf,
    dir: PathBuf,
    digest: String,
    component: String,
    parts: Vec<String>,
    /// The state's lock, when this value was made under it by
    /// [`holding`](Self::holding). Every clone keeps it, and every blocking
    /// job that writes the state moves a clone in, so the lock is released
    /// when the last of them ends, not when the future that started a job
    /// is dropped: a cancelled login keeps it until its last write ends.
    #[expect(dead_code, reason = "held for its drop")]
    held: Option<Arc<StateGuard>>,
}

impl SignInState {
    /// The state of `component` keyed by `parts`, under `root` (see
    /// [`state_root`]). Nothing is created yet. A root that is not UTF-8 is
    /// refused: the path is handed to a source as a string.
    pub fn new(root: &Path, component: &str, parts: &[String]) -> anyhow::Result<Self> {
        let digest = state_digest(component, parts);
        let dir = root.join(&digest);
        if dir.to_str().is_none() {
            return Err(state_refusal(format!(
                "the sign-in state path {} is not UTF-8",
                dir.display()
            ))
            .into());
        }
        Ok(Self {
            root: root.to_path_buf(),
            dir,
            digest,
            component: component.to_owned(),
            parts: parts.to_vec(),
            held: None,
        })
    }

    /// This state, carrying `guard` (its own lock, from
    /// [`lock`](Self::lock)) in every clone: see `held`.
    pub fn holding(&self, guard: StateGuard) -> Self {
        Self {
            held: Some(Arc::new(guard)),
            ..self.clone()
        }
    }

    /// `<root>/<digest>`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn component(&self) -> &str {
        &self.component
    }

    pub fn parts(&self) -> &[String] {
        &self.parts
    }

    /// Take this state's lock (see [`StateLocks::lock`]), then bring its
    /// host-owned files of an older format up to [`STATE_FORMAT`] on disk
    /// ([`Self::migrate_host_files`]), so a holder proceeds on a current
    /// state. Upgrading takes no other lock, so it cannot wait on anyone.
    /// The guard rides into the upgrade's job: a caller dropped mid-upgrade
    /// detaches the job, and the lock is released only when it ends, so an
    /// upgrade never writes while another holder does.
    pub async fn lock(
        &self,
        locks: &StateLocks,
        on_wait: impl FnOnce(),
        ctoken: Ctoken<'_>,
    ) -> anyhow::Result<StateGuard> {
        let guard = locks.lock(&self.digest, on_wait, ctoken).await?;
        let state = self.clone();
        hcore::blocking::run(move || {
            state
                .migrate_host_files(&HOST_CHAIN)
                .with_context(|| format!("upgrading the sign-in state {}", state.dir.display()))
                .map(|()| guard)
        })
        .await
    }

    /// The state directory, created 0700 when `create`. `None` when it does
    /// not exist and `create` is false. The path up to the root resolves
    /// normally (a symlinked `~/.heph` works); the root and the state
    /// directory are never links ([`not_a_directory`]), so logout removes
    /// what login wrote.
    fn open_state(&self, create: bool) -> anyhow::Result<Option<OwnedFd>> {
        let root = &self.root;
        if create && let Some(parent) = root.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let nofollow = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut made = false;
        let root_fd = loop {
            match rustix::fs::open(root, nofollow, Mode::empty()) {
                Ok(fd) => break fd,
                Err(Errno::NOENT) if !create => return Ok(None),
                Err(Errno::NOENT) if made => {
                    anyhow::bail!("{} vanished as it was made", root.display());
                }
                Err(Errno::NOENT) => match rustix::fs::mkdir(root, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => made = true,
                    Err(e) => {
                        return Err(io_err(e))
                            .with_context(|| format!("creating {}", root.display()));
                    }
                },
                Err(Errno::LOOP | Errno::NOTDIR) => return Err(not_a_directory(root)),
                Err(e) => {
                    return Err(io_err(e)).with_context(|| format!("opening {}", root.display()));
                }
            }
        };
        // Kept out of Time Machine backups (macOS; nothing on Linux): the
        // vendor tools' sign-in files under it hold refresh tokens. Marked
        // whenever it is opened unmarked, so a root an older heph made is too.
        // A write also tags it (`CACHEDIR.TAG`, both OSes) for the backup
        // tools that honour that; a read never writes.
        crate::engine::credential_store::exclude_from_backup(&root_fd, root);
        if create {
            tag_root(&root_fd, root);
            match rustix::fs::mkdirat(&root_fd, self.digest.as_str(), Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => {
                    return Err(io_err(e)).with_context(|| {
                        format!("creating the sign-in state {}", self.dir.display())
                    });
                }
            }
        }
        match rustix::fs::openat(&root_fd, self.digest.as_str(), nofollow, Mode::empty()) {
            Ok(fd) => Ok(Some(fd)),
            Err(Errno::NOENT) if !create => Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => Err(state_refusal(format!(
                "the sign-in state {} is not a directory (a link is never followed)",
                self.dir.display()
            ))
            .into()),
            Err(e) => Err(io_err(e))
                .with_context(|| format!("opening the sign-in state {}", self.dir.display())),
        }
    }

    /// Walk `dirs` below `cur` without following a link, creating each at
    /// 0700 when `create`. `None` when one is missing and `create` is false.
    fn walk(
        &self,
        mut cur: OwnedFd,
        dirs: &[&str],
        create: bool,
        rel: &str,
    ) -> anyhow::Result<Option<OwnedFd>> {
        for part in dirs {
            if create {
                match rustix::fs::mkdirat(&cur, *part, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => {
                        return Err(io_err(e)).with_context(|| {
                            format!("creating `{part}` of `{rel}` in {}", self.dir.display())
                        });
                    }
                }
            }
            cur = match rustix::fs::openat(
                &cur,
                *part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(Errno::NOENT) if !create => return Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    return Err(rel_refusal(
                        rel,
                        format!(
                            "`{part}` is a link or not a directory, and links are never followed"
                        ),
                    )
                    .into());
                }
                Err(e) => {
                    return Err(io_err(e)).with_context(|| {
                        format!("opening `{part}` of `{rel}` in {}", self.dir.display())
                    });
                }
            };
        }
        Ok(Some(cur))
    }

    /// The final name's parent, opened. `None` when something on the way is
    /// missing and `create` is false.
    fn parent_of<'r>(
        &self,
        rel: &'r str,
        create: bool,
    ) -> anyhow::Result<Option<(OwnedFd, &'r str)>> {
        let parts: Vec<&str> = rel.split('/').collect();
        let Some((last, dirs)) = parts.split_last() else {
            return Err(rel_refusal(rel, "it is empty").into());
        };
        let Some(state) = self.open_state(create)? else {
            return Ok(None);
        };
        Ok(self.walk(state, dirs, create, rel)?.map(|fd| (fd, *last)))
    }

    /// The file at `rel` (checked by [`validate_rel`]), `None` when it does
    /// not exist. A link or a non-file is refused, as is a file over 1 MiB.
    pub fn read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        validate_rel(rel)?;
        self.read_at(rel)
    }

    /// Write `bytes` at `rel` (checked by [`validate_rel`]): a unique
    /// temporary name in the same directory, mode 0600, renamed over the
    /// target in that directory's fd. Missing directories are created 0700.
    pub fn write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        validate_rel(rel)?;
        self.write_at(rel, bytes)
    }

    /// Remove the file or the whole subtree at `rel` (checked by
    /// [`validate_rel`]), never following a link. Missing is not an error.
    pub fn remove(&self, rel: &str) -> anyhow::Result<()> {
        validate_rel(rel)?;
        self.remove_at(rel)
    }

    fn read_at(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let Some((parent, last)) = self.parent_of(rel, false)? else {
            return Ok(None);
        };
        let what = || format!("reading `{}` in {}", shown(rel), self.dir.display());
        // NONBLOCK so a fifo planted here cannot hang the open.
        let fd = match rustix::fs::openat(
            &parent,
            last,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(rel_refusal(rel, "it is a link, and links are never followed").into());
            }
            Err(e) => return Err(io_err(e)).with_context(what),
        };
        let stat = rustix::fs::fstat(&fd).map_err(io_err).with_context(what)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(rel_refusal(rel, "it is not a regular file").into());
        }
        let cap = STATE_FILE_CAP as u64;
        if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > cap {
            return Err(rel_refusal(rel, "it is larger than 1 MiB").into());
        }
        let mut bytes = Vec::new();
        std::fs::File::from(fd)
            .take(cap + 1)
            .read_to_end(&mut bytes)
            .with_context(what)?;
        if bytes.len() > STATE_FILE_CAP {
            return Err(rel_refusal(rel, "it is larger than 1 MiB").into());
        }
        Ok(Some(bytes))
    }

    fn write_at(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        if bytes.len() > STATE_FILE_CAP {
            return Err(rel_refusal(rel, "the bytes are more than 1 MiB").into());
        }
        #[cfg(any(test, feature = "test-support"))]
        write_pause::reached(&self.dir);
        let Some((parent, last)) = self.parent_of(rel, true)? else {
            anyhow::bail!(
                "the sign-in state {} vanished while writing",
                self.dir.display()
            );
        };
        let what = || format!("writing `{}` in {}", shown(rel), self.dir.display());
        match rustix::fs::statat(&parent, last, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => {
                    return Err(
                        rel_refusal(rel, "it is a link, and links are never followed").into(),
                    );
                }
                FileType::Directory => {
                    return Err(rel_refusal(rel, "it is a directory").into());
                }
                _ => {}
            },
            Err(Errno::NOENT) => {}
            Err(e) => return Err(io_err(e)).with_context(what),
        }
        let tmp = format!("{TEMP_PREFIX}{}", random_hex16());
        let fd = rustix::fs::openat(
            &parent,
            tmp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io_err)
        .with_context(what)?;
        let mut file = std::fs::File::from(fd);
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                rustix::fs::renameat(&parent, tmp.as_str(), &parent, last).map_err(io_err)
            });
        if let Err(err) = written {
            if let Err(e) = rustix::fs::unlinkat(&parent, tmp.as_str(), AtFlags::empty()) {
                tracing::debug!(error = %e, "removing a sign-in state temp file");
            }
            return Err(err).with_context(what);
        }
        Ok(())
    }

    fn remove_at(&self, rel: &str) -> anyhow::Result<()> {
        let Some((parent, last)) = self.parent_of(rel, false)? else {
            return Ok(());
        };
        remove_entry_at(parent.as_fd(), &cstring(last)?)
            .with_context(|| format!("removing `{}` in {}", shown(rel), self.dir.display()))
    }

    fn read_host<T: DeserializeOwned>(&self, name: &str) -> anyhow::Result<Option<T>> {
        let Some(bytes) = self.read_at(name)? else {
            return Ok(None);
        };
        parse_host(name, &bytes)
            .with_context(|| format!("reading {name} in the sign-in state {}", self.dir.display()))
    }

    /// Write every host-owned file of an older format back at `chain`'s
    /// format, each atomically ([`Self::write`]'s rename), or remove it when
    /// a step did. A file already current, of a newer format or unreadable
    /// is left as it is: its reader reports it, and a newer heph's file is
    /// never downgraded. Only a lock holder calls this ([`Self::lock`]):
    /// two upgrades never race, and a lockless reader upgrades in memory.
    pub(crate) fn migrate_host_files(&self, chain: &Chain) -> anyhow::Result<()> {
        for name in HOST_OWNED {
            let Some(bytes) = self.read_at(name)? else {
                continue;
            };
            let upgraded = serde_json::from_slice(&bytes)
                .map_err(anyhow::Error::from)
                .and_then(|file| chain.upgrade(name, file));
            match upgraded {
                Ok(Upgraded::Current(_)) => {}
                Ok(Upgraded::Migrated(Some(value))) => {
                    let bytes =
                        serde_json::to_vec(&value).with_context(|| format!("encoding {name}"))?;
                    self.write_at(name, &bytes).with_context(|| {
                        format!(
                            "upgrading {name} in the sign-in state {}",
                            self.dir.display()
                        )
                    })?;
                }
                Ok(Upgraded::Migrated(None)) => self.remove_at(name)?,
                Err(e) => tracing::debug!(
                    file = name,
                    error = %format!("{e:#}"),
                    "a sign-in state file is not upgradable; its reader reports it"
                ),
            }
        }
        Ok(())
    }

    fn write_host<T: Serialize>(&self, name: &str, value: &T) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(value).with_context(|| format!("encoding {name}"))?;
        self.write_at(name, &bytes)
    }

    /// The current generation. `None` means signed out (no `generation`
    /// file, or no state at all); any other failure is an error, never
    /// "signed out".
    pub fn generation(&self) -> anyhow::Result<Option<String>> {
        Ok(self.generations()?.map(|g| g.session))
    }

    /// The session's generation and each scope's, as one read. `None` is
    /// signed out, as for [`generation`](Self::generation).
    pub fn generations(&self) -> anyhow::Result<Option<Generations>> {
        Ok(self
            .read_host::<GenerationFile>(GENERATION_FILE)?
            .map(|g| Generations {
                session: g.generation,
                scopes: g.scopes,
            }))
    }

    /// Write a fresh random session generation and return it: every
    /// credential on the state re-keys. The scopes' are kept.
    pub fn bump_generation(&self) -> anyhow::Result<String> {
        self.bump(true, &[])
    }

    /// Move what a login moves, in one write: the session's generation when
    /// `session` (or when the state has none: a sign-in starts a session),
    /// and each of `scopes`'. Read-modify-write: the caller holds the state
    /// lock. Returns the session's generation.
    pub fn bump(&self, session: bool, scopes: &[String]) -> anyhow::Result<String> {
        let mut file = self
            .read_host::<GenerationFile>(GENERATION_FILE)?
            .unwrap_or(GenerationFile {
                format: STATE_FORMAT,
                generation: String::new(),
                scopes: BTreeMap::new(),
            });
        if session || file.generation.is_empty() {
            file.generation = random_hex16();
        }
        for scope in scopes {
            file.scopes.insert(scope.clone(), random_hex16());
        }
        file.format = STATE_FORMAT;
        self.write_host(GENERATION_FILE, &file)?;
        Ok(file.generation)
    }

    fn read_choices(&self) -> anyhow::Result<ChoicesFile> {
        Ok(self.read_host(CHOICES_FILE)?.unwrap_or(ChoicesFile {
            format: STATE_FORMAT,
            choices: BTreeMap::new(),
        }))
    }

    /// The stored answer to choice `id` among `scope`.
    pub fn stored_choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<StoredChoice>> {
        Ok(self.read_choices()?.choices.remove(&choice_key(id, scope)))
    }

    /// Store `chosen` as the answer to `id` among `scope`, stamped now.
    /// Read-modify-write: the caller holds the state lock.
    pub fn store_choice(&self, id: &str, scope: &str, chosen: &Chosen) -> anyhow::Result<()> {
        check_word("id", id, 32)?;
        check_word("scope", scope, SCOPE_MAX)?;
        let mut file = self.read_choices()?;
        file.choices.insert(
            choice_key(id, scope),
            StoredChoice {
                value: chosen.value.clone(),
                from: chosen.from,
                at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            },
        );
        self.write_host(CHOICES_FILE, &file)
    }

    /// Forget the answer to `id` among `scope`, if any.
    pub fn forget_choice(&self, id: &str, scope: &str) -> anyhow::Result<()> {
        let mut file = self.read_choices()?;
        if file.choices.remove(&choice_key(id, scope)).is_some() {
            self.write_host(CHOICES_FILE, &file)?;
        }
        Ok(())
    }

    /// Record the last sign-in's report beside the state.
    pub fn write_meta(&self, report: &SignInReport) -> anyhow::Result<()> {
        self.write_host(
            META_FILE,
            &MetaFile {
                format: STATE_FORMAT,
                meta: StateMeta {
                    component: self.component.clone(),
                    parts: self.parts.clone(),
                    report: report.clone(),
                },
            },
        )
    }

    /// The last sign-in's record, if any.
    pub fn read_meta(&self) -> anyhow::Result<Option<StateMeta>> {
        Ok(self.read_host::<MetaFile>(META_FILE)?.map(|m| m.meta))
    }

    /// Empty the source's scratch directory.
    pub fn empty_tmp(&self) -> anyhow::Result<()> {
        self.remove_at(TMP_DIR)
    }

    /// Empty the state directory and keep it: what a login does first to a
    /// state with no `generation` (signed out, whatever else it holds).
    pub fn wipe_contents(&self) -> anyhow::Result<()> {
        let Some(state) = self.open_state(false)? else {
            return Ok(());
        };
        let what = || format!("emptying the sign-in state {}", self.dir.display());
        for name in list_names(&state).with_context(what)? {
            remove_entry_at(state.as_fd(), &name).with_context(what)?;
        }
        Ok(())
    }
}

/// The longest choice scope.
pub(crate) const SCOPE_MAX: usize = 64;

/// Check a choice id or scope: 1 to `max` of `[a-z0-9]`.
#[expect(clippy::result_large_err, reason = "a refusal is the cold path")]
pub(crate) fn check_word(what: &str, s: &str, max: usize) -> Result<(), HostRefusal> {
    if s.is_empty()
        || s.len() > max
        || !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(HostRefusal::Choice {
            reason: format!(
                "choice {what} `{}` refused: it must be 1 to {max} of [a-z0-9] \
                 (no `_` or capital, so its variable name reads one way)",
                shown(s)
            ),
        });
    }
    Ok(())
}

/// The variable that answers choice `id` among `scope` for `plugin`'s
/// component at `heph auth login`: `HEPH_<PLUGIN>_<ID>_<SCOPE>`, uppercased.
///
/// `id` and `scope` hold no `_` and no capital, so the name parses one way
/// from the right and no two triples share a variable. The plugin `resource`
/// (and any `resource_…`) is refused, so no name aliases a
/// `HEPH_RESOURCE_<pool>`.
#[expect(clippy::result_large_err, reason = "a refusal is the cold path")]
pub fn choice_var(plugin: &str, id: &str, scope: &str) -> Result<String, HostRefusal> {
    let mut bytes = plugin.bytes();
    let plugin_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !plugin_ok {
        return Err(HostRefusal::Choice {
            reason: format!("plugin name `{}` cannot name a choice", shown(plugin)),
        });
    }
    if plugin == "resource" || plugin.starts_with("resource_") {
        return Err(HostRefusal::Choice {
            reason: format!(
                "plugin `{plugin}` cannot ask a choice: its variable would read as a \
                 `HEPH_RESOURCE_<pool>`"
            ),
        });
    }
    check_word("id", id, 32)?;
    check_word("scope", scope, SCOPE_MAX)?;
    Ok(format!(
        "HEPH_{}_{}_{}",
        plugin.to_ascii_uppercase(),
        id.to_ascii_uppercase(),
        scope.to_ascii_uppercase()
    ))
}

/// Refuse a list no one could answer: empty, an empty option, a duplicate.
#[expect(clippy::result_large_err, reason = "a refusal is the cold path")]
fn check_options(req: &ChoiceRequest) -> Result<(), HostRefusal> {
    if req.options.is_empty() {
        return Err(HostRefusal::Choice {
            reason: format!(
                "{} offers no {}: there is nothing to choose",
                escape_control(&req.subject),
                req.id
            ),
        });
    }
    let mut seen = BTreeSet::new();
    for option in &req.options {
        if option.is_empty() {
            return Err(HostRefusal::Choice {
                reason: format!(
                    "{} offers an empty {}",
                    escape_control(&req.subject),
                    req.id
                ),
            });
        }
        if !seen.insert(option.as_str()) {
            return Err(HostRefusal::Choice {
                reason: format!(
                    "{} offers the {} `{}` twice",
                    escape_control(&req.subject),
                    req.id,
                    escape_control(option)
                ),
            });
        }
    }
    Ok(())
}

fn listed(options: &[String]) -> String {
    options
        .iter()
        .map(|o| escape_control(o))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why a terminal is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// A child reads the keys: heph stops reading them, its own Ctrl-C
    /// included.
    Input,
    /// heph writes and reads lines itself; the display only stops.
    Output,
}

/// A question for the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoicePrompt {
    /// Lines to print before asking (control bytes already escaped).
    pub lines: Vec<String>,
    /// The question, printed without a newline before the read.
    pub question: String,
}

/// One line read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Line(String),
    Eof,
}

/// The terminal a login may use, implemented by the command layer (the
/// engine has no terminal of its own).
#[async_trait::async_trait]
pub trait LoginTerminal: Send + Sync {
    /// Both stdin and stderr are terminals.
    fn is_terminal(&self) -> bool;
    /// Stop the display for `why`; dropping the box resumes it.
    async fn hold(&self, why: Hold) -> Box<dyn Send>;
    /// Print the prompt and read one line.
    async fn ask(&self, prompt: ChoicePrompt) -> anyhow::Result<Answer>;
    /// Print one line to stderr.
    fn notice(&self, line: &str);
}

/// The one terminal, shared by a login's interactive commands and choices.
/// Whoever drives the terminal holds a [`TerminalTurn`] for the whole of it,
/// so two holds never overlap and the display is never resumed over a
/// prompt still running.
#[derive(Debug, Default)]
pub struct TerminalMutex(tokio::sync::Mutex<()>);

/// A held turn at the terminal; dropping it lets the next one in.
#[derive(Debug)]
pub struct TerminalTurn<'a>(
    #[expect(dead_code, reason = "held for its drop")] tokio::sync::MutexGuard<'a, ()>,
);

impl TerminalMutex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait for the terminal.
    pub async fn turn(&self) -> TerminalTurn<'_> {
        TerminalTurn(self.0.lock().await)
    }
}

/// What a choice is decided with, beside the request.
pub struct ChoiceContext<'a> {
    /// The credential being signed in, as messages name it.
    pub addr: &'a str,
    /// The component's plugin, which names the variable.
    pub plugin: &'a str,
    pub state: &'a SignInState,
    /// `heph auth login --rechoose`: a stored answer is not used.
    pub rechoose: bool,
    /// The host environment, read here only.
    pub env: &'a (dyn Fn(&str) -> Option<OsString> + Send + Sync),
    pub terminal: &'a dyn LoginTerminal,
    pub ctoken: Ctoken<'a>,
}

/// The terminal as one choice uses it: held for output on first use, then
/// until the choice ends.
struct Screen<'a> {
    terminal: &'a dyn LoginTerminal,
    held: Option<Box<dyn Send>>,
}

impl Screen<'_> {
    async fn hold(&mut self) {
        if self.held.is_none() {
            self.held = Some(self.terminal.hold(Hold::Output).await);
        }
    }

    async fn notice(&mut self, line: &str) {
        self.hold().await;
        self.terminal.notice(line);
    }

    async fn ask(&mut self, prompt: ChoicePrompt, ctoken: Ctoken<'_>) -> anyhow::Result<Answer> {
        self.hold().await;
        tokio::select! {
            biased;
            () = ctoken.cancelled() => Err(anyhow::Error::new(CancelledError)),
            answer = self.terminal.ask(prompt) => answer,
        }
    }
}

async fn store(state: &SignInState, req: &ChoiceRequest, chosen: &Chosen) -> anyhow::Result<()> {
    let (state, id, scope, chosen) = (
        state.clone(),
        req.id.clone(),
        req.scope.clone(),
        chosen.clone(),
    );
    hcore::blocking::run(move || state.store_choice(&id, &scope, &chosen))
        .await
        .context("storing the choice")
}

/// The option an answer names: its number in the list, or else the option
/// itself, byte for byte.
fn pick<'o>(line: &str, options: &'o [String]) -> Option<&'o String> {
    let line = line.trim_end_matches(['\n', '\r']);
    if let Ok(n) = line.trim().parse::<usize>()
        && let Some(option) = n.checked_sub(1).and_then(|i| options.get(i))
    {
        return Some(option);
    }
    options.iter().find(|o| o.as_str() == line)
}

/// Answer `req` by the host's policy: the variable, else the stored answer
/// (not under `rechoose`, and dropped when no longer offered), else the
/// only option, else a prompt at the terminal, else a typed
/// [`HostRefusal::ChoiceUnavailable`]. Every new answer is stored with where
/// it came from and when.
///
/// `_turn` is the caller's turn at the terminal, held for the whole choice.
/// A cancel while asking ends with [`CancelledError`] and releases the
/// terminal; the abandoned read ends with the process.
pub async fn choose(
    cx: &ChoiceContext<'_>,
    _turn: &TerminalTurn<'_>,
    req: &ChoiceRequest,
) -> anyhow::Result<Chosen> {
    let var = choice_var(cx.plugin, &req.id, &req.scope)?;
    check_options(req)?;
    let mut screen = Screen {
        terminal: cx.terminal,
        held: None,
    };

    if let Some(raw) = (cx.env)(&var).filter(|v| !v.is_empty()) {
        let value = raw
            .to_str()
            .filter(|v| req.options.iter().any(|o| o == v))
            .ok_or_else(|| HostRefusal::Choice {
                reason: format!(
                    "{var}={} is not one of the options for {} {} offers: {}",
                    escape_control(&raw.to_string_lossy()),
                    req.id,
                    escape_control(&req.subject),
                    listed(&req.options)
                ),
            })?;
        let chosen = Chosen {
            value: value.to_owned(),
            from: ChoiceFrom::Env,
        };
        store(cx.state, req, &chosen).await?;
        return Ok(chosen);
    }

    if !cx.rechoose {
        let (state, id, scope) = (cx.state.clone(), req.id.clone(), req.scope.clone());
        let stored = hcore::blocking::run(move || state.stored_choice(&id, &scope))
            .await
            .context("reading the stored choice")?;
        if let Some(stored) = stored {
            if req.options.contains(&stored.value) {
                return Ok(Chosen {
                    value: stored.value,
                    from: ChoiceFrom::Stored,
                });
            }
            screen
                .notice(&format!(
                    "{}: the stored {} {} is no longer offered by {}; choosing again",
                    cx.addr,
                    req.id,
                    escape_control(&stored.value),
                    escape_control(&req.subject)
                ))
                .await;
            let (state, id, scope) = (cx.state.clone(), req.id.clone(), req.scope.clone());
            hcore::blocking::run(move || state.forget_choice(&id, &scope))
                .await
                .context("forgetting the stored choice")?;
        }
    }

    if let [only] = req.options.as_slice() {
        screen
            .notice(&format!(
                "{}: using the only {}, {}",
                cx.addr,
                req.id,
                escape_control(only)
            ))
            .await;
        let chosen = Chosen {
            value: only.clone(),
            from: ChoiceFrom::Only,
        };
        store(cx.state, req, &chosen).await?;
        return Ok(chosen);
    }

    if !cx.terminal.is_terminal() {
        return Err(HostRefusal::ChoiceUnavailable(ChoiceUnavailable {
            addr: cx.addr.to_owned(),
            subject: req.subject.clone(),
            id: req.id.clone(),
            options: req.options.clone(),
            var,
            hint: req.hint.clone(),
        })
        .into());
    }

    let value = prompt(cx, req, &mut screen).await?;
    let chosen = Chosen {
        value,
        from: ChoiceFrom::Prompt,
    };
    store(cx.state, req, &chosen).await?;
    let permanent = format!("{var}={}", escape_control(&chosen.value));
    screen
        .notice(&match &req.hint {
            Some(hint) => format!(
                "to make it permanent: {}, or {permanent}",
                escape_control(hint)
            ),
            None => format!("to make it permanent: {permanent}"),
        })
        .await;
    Ok(chosen)
}

async fn prompt(
    cx: &ChoiceContext<'_>,
    req: &ChoiceRequest,
    screen: &mut Screen<'_>,
) -> anyhow::Result<String> {
    let n = req.options.len();
    let mut lines = vec![format!(
        "{}: {} offers {n} options for {}:",
        cx.addr,
        escape_control(&req.subject),
        req.id
    )];
    lines.extend(
        req.options
            .iter()
            .enumerate()
            .map(|(i, o)| format!("  {}) {}", i + 1, escape_control(o))),
    );
    let question = format!("{} (1-{n} or a name): ", req.id);
    for _ in 0..MAX_ANSWERS {
        let asked = ChoicePrompt {
            lines: std::mem::take(&mut lines),
            question: question.clone(),
        };
        let answer = screen
            .ask(asked, cx.ctoken)
            .await
            .with_context(|| format!("{}: choosing a {}", cx.addr, req.id))?;
        let line = match answer {
            Answer::Line(line) => line,
            Answer::Eof => anyhow::bail!(
                "{}: no {} chosen: the terminal closed (end of input)",
                cx.addr,
                req.id
            ),
        };
        if let Some(value) = pick(&line, &req.options) {
            return Ok(value.clone());
        }
        lines = vec![format!(
            "not one of the {n} options for {}: {}",
            req.id,
            escape_control(line.trim_end_matches(['\n', '\r']))
        )];
    }
    anyhow::bail!(
        "{}: no {} chosen after {MAX_ANSWERS} invalid answers",
        cx.addr,
        req.id
    )
}

/// What a logout removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedOutStates {
    /// The state root, reported even when nothing was there.
    pub root: PathBuf,
    /// How many states were removed.
    pub removed: usize,
}

fn is_digest(name: &str) -> bool {
    name.len() == DIGEST_HEX_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Why the root (`~/.heph/auth-state`) cannot hold sign-in state: it is a
/// link, named with its target, or not a directory. Login and logout both
/// refuse it, never follow it: a logout that skipped the link's target would
/// say "signed out" over every session still in it.
fn not_a_directory(root: &Path) -> anyhow::Error {
    let reason = match std::fs::read_link(root) {
        Ok(target) => format!(
            "{} is a link to {}: heph keeps sign-in state only in a real directory, so that \
             `heph auth logout` removes everything `heph auth login` wrote. Replace the link \
             with a directory (remove the states under {} to sign out of them)",
            root.display(),
            target.display(),
            target.display()
        ),
        Err(_) => format!("{} is not a directory", root.display()),
    };
    state_refusal(reason).into()
}

/// The root opened without following a link. `None` when it is missing; a
/// link or anything else is refused ([`not_a_directory`]).
fn open_root(root: &Path) -> anyhow::Result<Option<OwnedFd>> {
    match rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => Err(not_a_directory(root)),
        Err(e) => Err(io_err(e)).with_context(|| format!("opening {}", root.display())),
    }
}

/// Sweep `root`: list its states and remove what an interrupted logout left.
fn logout_scan(root: &Path) -> anyhow::Result<Vec<String>> {
    let Some(fd) = open_root(root)? else {
        return Ok(Vec::new());
    };
    let what = || format!("listing {}", root.display());
    let mut digests = Vec::new();
    for name in list_names(&fd).with_context(what)? {
        let Ok(text) = name.to_str() else { continue };
        // A state moved aside, or the tag's temporary a crash left; the
        // tag itself, and anything else not a digest, is left alone.
        if text.starts_with(GONE_PREFIX) || text.starts_with(TEMP_PREFIX) {
            remove_entry_at(fd.as_fd(), &name)
                .with_context(|| format!("removing {} in {}", text, root.display()))?;
        } else if is_digest(text) {
            digests.push(text.to_owned());
        }
    }
    Ok(digests)
}

/// Move one state aside atomically and delete it. `false` when it was
/// already gone.
fn logout_one(root: &Path, digest: &str) -> anyhow::Result<bool> {
    let Some(fd) = open_root(root)? else {
        return Ok(false);
    };
    let gone = format!("{GONE_PREFIX}{}", random_hex16());
    match rustix::fs::renameat(&fd, digest, &fd, gone.as_str()) {
        Ok(()) => {}
        Err(Errno::NOENT) => return Ok(false),
        Err(e) => {
            return Err(io_err(e))
                .with_context(|| format!("moving the sign-in state {digest} aside"));
        }
    }
    remove_entry_at(fd.as_fd(), &cstring(&gone)?)
        .with_context(|| format!("removing the sign-in state {digest}"))?;
    Ok(true)
}

/// Remove every sign-in state under `root`, each under its lock (waiting
/// for a login in progress; `on_wait` is told which state). A missing root
/// is fine; a symlinked root is refused, never followed. What an
/// interrupted logout left is swept.
pub async fn logout_states(
    root: &Path,
    locks: &StateLocks,
    mut on_wait: impl FnMut(&str) + Send,
    ctoken: Ctoken<'_>,
) -> anyhow::Result<LoggedOutStates> {
    let scanned = root.to_path_buf();
    let digests = hcore::blocking::run(move || logout_scan(&scanned))
        .await
        .context("signing out")?;
    let mut removed = 0;
    for digest in digests {
        let guard = locks.lock(&digest, || on_wait(&digest), ctoken).await?;
        let (dir, d) = (root.to_path_buf(), digest.clone());
        // The guard rides into the job: a cancelled logout keeps the lock
        // until its rename has ended.
        if hcore::blocking::run(move || {
            let _guard = guard;
            logout_one(&dir, &d)
        })
        .await
        .context("signing out")?
        {
            removed += 1;
        }
    }
    Ok(LoggedOutStates {
        root: root.to_path_buf(),
        removed,
    })
}

/// Remove one sign-in state, under its lock (waiting for a login in
/// progress; `on_wait` is told). `false` when it was not there: signed out
/// already. Every other state is left alone, and so is what an interrupted
/// logout left (the next whole logout sweeps it). A symlinked root is
/// refused, never followed.
pub async fn logout_state(
    state: &SignInState,
    locks: &StateLocks,
    on_wait: impl FnOnce() + Send,
    ctoken: Ctoken<'_>,
) -> anyhow::Result<bool> {
    let guard = state.lock(locks, on_wait, ctoken).await?;
    let (root, digest) = (state.root().to_path_buf(), state.digest().to_owned());
    // As in `logout_states`: the job holds the lock until it ends.
    let removed = hcore::blocking::run(move || {
        let _guard = guard;
        logout_one(&root, &digest)
    })
    .await
    .context("signing out")?;
    Ok(removed)
}

/// A pause in a state's next write, for a test that needs a blocking job
/// caught mid-write: [`arm`](write_pause::arm) a state directory, and the
/// next write to it (in whichever job) waits there until released.
#[cfg(any(test, feature = "test-support"))]
pub mod write_pause {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, LazyLock, Mutex};

    static ARMED: LazyLock<Mutex<HashMap<PathBuf, Arc<Pause>>>> = LazyLock::new(Mutex::default);

    /// One armed pause.
    #[derive(Debug, Default)]
    pub struct Pause {
        /// Told once a write has stopped here.
        pub entered: tokio::sync::Notify,
        released: Mutex<bool>,
        cond: Condvar,
    }

    impl Pause {
        /// Let the paused write go on (or the next one not stop).
        pub fn release(&self) {
            *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cond.notify_all();
        }
    }

    /// Pause the next write to the state at `dir`. Keyed by the directory,
    /// so tests in one process do not see each other's pauses.
    pub fn arm(dir: &Path) -> Arc<Pause> {
        let pause = Arc::new(Pause::default());
        ARMED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dir.to_path_buf(), Arc::clone(&pause));
        pause
    }

    /// A write to the state at `dir` is starting: wait here if armed.
    pub(super) fn reached(dir: &Path) {
        let Some(pause) = ARMED.lock().unwrap_or_else(|e| e.into_inner()).remove(dir) else {
            return;
        };
        pause.entered.notify_one();
        let mut released = pause.released.lock().unwrap_or_else(|e| e.into_inner());
        while !*released {
            released = pause.cond.wait(released).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
#[path = "credential_state_tests.rs"]
mod tests;
