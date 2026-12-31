//! A target's last failure, kept for the human reading the failure box.
//!
//! When a target's run fails, the engine copies the log the driver returned
//! (its `Log` failure artifact, [`hplugin::error::failure_log`]) into
//! `<home>/failures/<addr-key>/`: a `log.txt`, and a `manifest.json`, which is
//! written **last**. The manifest says what the slot is for ([`SlotFor`]: the
//! target's address as fields, or a source file's path), the revision (none for
//! a failure before the run), when it failed and the fill's own id. The failure
//! box renders the tail from the copy and points at it (`full log: <path>`).
//!
//! The run may have kept `failure_out` matches: the managed layer packed them
//! into a tar in the sandbox ([`hplugin::error::failure_out_tar`]). The tar is
//! then **unpacked** into the slot as `out/`, laid out by workspace-relative
//! path. It is removed when the driver handed it over (`owned`). Only a regular
//! file inside the sandbox is read or removed. Only file members are unpacked,
//! never a link, and only at a plain relative path, so nothing lands outside
//! `out/`. A slot holds a log, an `out/`, or both: `out/` needs no manifest
//! version of its own. A failed unpack of `out/` keeps the log slot and records
//! why ([`FailureSlot::out_error`]).
//!
//! When a failed `in_place` run's fixes were written back over the tree, the
//! slot also holds `fixes.txt` ([`FIXES`]): every path written, one per line,
//! workspace-relative. It needs no manifest version of its own either.
//!
//! **Diagnostics only.** Nothing that hashes, selects content or stages into a
//! sandbox ever reads a slot, and a slot is never a cache entry: it is not in the
//! local cache, never uploaded, never part of any key. A slot that changes or
//! disappears changes what a human reads, and nothing else.
//!
//! - **One slot per address** (variant included), filled once per `(addr,
//!   hashin)` run: in `execute`'s failure arm, under the target's execute lock.
//!   For a run that shares nothing with another process (a source file, say)
//!   that lock is this process's own, so two processes can fill one slot at
//!   once. Each puts a whole slot in place, and the last one stays, even when
//!   its run is the older. An older heph does not expect this: it can lose its
//!   slot to such a fill, and warn.
//! - **Copied, never moved.** The driver's file stays where it is, and the
//!   failed sandbox is removed only once the fill is done (or left on disk
//!   under `--keep-failed-sandboxes`). `std::fs::copy` reflinks
//!   where the filesystem can (`clonefile` on APFS, `copy_file_range` on btrfs and
//!   XFS). A log outside the sandbox is not copied, nor is a symlink that points
//!   out of it.
//! - **Atomic.** The slot is built in a `.tmp-` directory beside it and renamed
//!   into place, so a reader sees the old slot, the new one or none, never a
//!   partial one. A slot without a manifest, or with an unknown version, or
//!   for another target or file, reads as absent. What a slot is for is read
//!   from its manifest's typed [`SlotFor`] only, never from its directory name.
//! - **Cleared when the target next resolves**: on a cache hit, under its result
//!   lock, and when its next run starts, under its execute lock (which can be
//!   this process's own, as above). To keep a warm
//!   run free of a syscall per target, an engine lists `failures/` once and
//!   clears only the slots it saw or filled.
//! - **A slot for every fresh claim** ([`write_claim`]). The claim's
//!   compacted record is written as `diagnostic.json` into the slot the run
//!   filled, under that fill's id. A failure that kept nothing gets a slot of
//!   its own (manifest and `diagnostic.json`, no revision): one before the run,
//!   or a source file that did not evaluate (keyed by [`file_key`]). The write
//!   runs in the background, counted on the request's `bg_pending`, and a fill
//!   or a clear of the same slot waits for it. There is no such write for
//!   credential material, nor for a record another request surfaced.
//! - **No log for credential material.** A target whose outputs are material
//!   gets its tail read into memory instead. Its `failure_out` matches still
//!   get an `out/`: the target's author decides what is safe to list there.
//! - **A failed fill never hides the failure**: it warns, and the target's own
//!   error surfaces unchanged.

use crate::engine::driver::outputartifact::{Content, OutputArtifact, Type as ArtifactType};
use crate::engine::sandbox_cleaner::PendingCounter;
use hmodel::htaddr::Addr;
use hplugin::error::{FailureLog, LogTail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::spec::EngineTargetSpec;

/// The directory under the home that holds every slot.
pub(crate) const FAILURES_DIR: &str = "failures";
/// Name prefix of a slot being built or being discarded. A key never starts
/// with a dot, so no key is ever taken for one.
pub(crate) const TEMP_PREFIX: &str = ".tmp-";
/// The kept log, inside a slot.
pub use hcore::failure_log::LOG;
use hcore::failure_log::{DIAGNOSTIC, MANIFEST};
/// The kept `failure_out` matches, inside a slot, by workspace-relative path.
pub const OUT: &str = "out";
/// Every path a failed `in_place` run wrote back over the tree, one per line,
/// workspace-relative: the full list, which the failure box truncates.
pub const FIXES: &str = "fixes.txt";
/// The manifest's shape: 2 names the slot by its typed [`SlotFor`]. Version 1,
/// which a released heph writes, names it by an `addr` string. Each heph
/// checks the version and reads only its own.
const MANIFEST_VERSION: u32 = 2;
/// Bytes of the readable part of a key.
const READABLE_MAX: usize = 48;

/// The directory name of `addr`'s slot: a short readable part for a human
/// browsing `failures/`, then a 128-bit digest of the address.
///
/// The digest makes the name unique, up to a collision of the digest, and a
/// reader checks the manifest's address anyway. The readable part is only
/// lowercase `[a-z0-9_]`, so the name is filesystem-safe, cannot be `.` or
/// `..`, never starts with a dot, never differs from another only by case, and
/// stays far under `NAME_MAX`. Slots are flat, never nested by package.
///
/// This is not [`Addr::hash_str`], whose digest has only 64 bits. The fields
/// are length-prefixed the same way.
pub fn addr_key(addr: &Addr) -> String {
    target_key(addr.package.as_str(), &addr.name, &addr.args)
}

/// [`addr_key`], over an address's fields.
fn target_key(package: &str, name: &str, args: &BTreeMap<String, String>) -> String {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut field = |s: &str| {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    field(package);
    field(name);
    for (k, v) in args {
        field(k);
        field(v);
    }
    let digest = h.digest128();
    key_name(
        package
            .chars()
            .chain(std::iter::once(':'))
            .chain(name.chars()),
        digest,
    )
}

/// What [`file_key`] hashes and shows before a source file's path. Only a name
/// is ever made from it; nothing reads it back.
const FILE_KEY_DOMAIN: &str = "file:";

/// The directory name of the slot of the source file at workspace-relative
/// `rel`, which a provider reported as not evaluating: as [`addr_key`], over
/// `file:<rel>`. It never hashes the same bytes as an address does: those start
/// with a length, and `file:` read as a length is longer than any name.
pub fn file_key(rel: &str) -> String {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(FILE_KEY_DOMAIN.as_bytes());
    h.update(rel.as_bytes());
    key_name(FILE_KEY_DOMAIN.chars().chain(rel.chars()), h.digest128())
}

/// What a slot keeps the failure of, recorded in its manifest when the slot
/// is made. A reader tells a target's slot from a source file's by this alone,
/// never by the directory name or the text of another field.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SlotFor {
    /// A target, by its address's fields, variant arguments included.
    Target {
        package: String,
        name: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        args: BTreeMap<String, String>,
    },
    /// A source file a provider reported as not evaluating, at this
    /// workspace-relative path.
    File { path: String },
}

impl SlotFor {
    /// The slot of `addr`.
    pub fn target(addr: &Addr) -> Self {
        Self::Target {
            package: addr.package.as_str().to_owned(),
            name: addr.name.clone(),
            args: addr.args.clone(),
        }
    }

    /// The slot of the source file at workspace-relative `rel`.
    pub fn file(rel: impl Into<String>) -> Self {
        Self::File { path: rel.into() }
    }

    /// The slot of a claim's culprit.
    fn culprit(culprit: &hplugin::error::Culprit) -> Self {
        match culprit {
            hplugin::error::Culprit::Target(a) => Self::target(a),
            hplugin::error::Culprit::File(rel) => Self::file(rel.as_ref()),
        }
    }

    /// The target's address, for a target's slot.
    pub fn addr(&self) -> Option<Addr> {
        match self {
            Self::Target {
                package,
                name,
                args,
            } => Some(Addr::new(
                package.as_str().into(),
                name.clone(),
                args.clone(),
            )),
            Self::File { .. } => None,
        }
    }

    /// The source file's workspace-relative path, for a file's slot.
    pub fn file_path(&self) -> Option<&str> {
        match self {
            Self::File { path } => Some(path),
            Self::Target { .. } => None,
        }
    }

    /// Whether this is `addr`'s slot, field by field.
    pub fn is_target(&self, addr: &Addr) -> bool {
        matches!(self, Self::Target { package, name, args }
            if package == addr.package.as_str() && *name == addr.name && *args == addr.args)
    }

    /// The directory name this slot lives under ([`addr_key`], [`file_key`]).
    pub fn key(&self) -> String {
        match self {
            Self::Target {
                package,
                name,
                args,
            } => target_key(package, name, args),
            Self::File { path } => file_key(path),
        }
    }
}

/// A slot's directory name: the readable part `chars` gives, then `digest`.
fn key_name(chars: impl Iterator<Item = char>, digest: u128) -> String {
    let mut readable = String::with_capacity(READABLE_MAX);
    for c in chars {
        if readable.len() >= READABLE_MAX {
            break;
        }
        let c = c.to_ascii_lowercase();
        readable.push(if c.is_ascii_lowercase() || c.is_ascii_digit() {
            c
        } else {
            '_'
        });
    }
    format!("{readable}-{digest:032x}")
}

/// What a slot's `manifest.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SlotManifest {
    pub version: u32,
    /// What the slot is for. A reader takes the target or the file from here
    /// only, never from the directory name.
    pub slot_for: SlotFor,
    /// The run's revision; `None` for a failure before the run, which has
    /// none, and for an invocation, which is never hashed.
    #[serde(default)]
    pub hashin: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub failed_at: u64,
    /// This fill's id, a new uuid for each fill. A record's log reference is
    /// compared with it, to tell whether another fill replaced the slot.
    /// Every fill writes one. It is `None` only in a manifest that omits it,
    /// whose log is then shown with no claim about whose it is. (An older
    /// heph's slot is version 1 and not read at all.) Never hashed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_id: Option<String>,
    /// For a source file's slot ([`SlotFor::File`]): the packages whose
    /// targets were reached through it, so `inspect failure //d:t` finds the
    /// file's slot when `//d:t` has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// For a source file's slot: the provider whose evaluation of the file
    /// failed. Only a target that provider resolves clears the slot through
    /// [`packages`](Self::packages). Every file slot's fill writes one. It is
    /// `None` only in a manifest that omits it, and any provider's target
    /// clears that slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The run wrote nothing: its log was 0 bytes long, by the file's
    /// length, so the slot keeps no `log.txt`. A slot whose manifest says so
    /// is complete with no other file in it ([`read_any_manifest`]). Without
    /// this field it would read as absent while its `diagnostic.json` is still
    /// being written, or when that write is skipped or fails. Never hashed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wrote_nothing: bool,
}

/// What a source file's slot is cleared by ([`FailureSlots::clear`]): the
/// packages its manifest lists, and the provider that evaluated it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FileSlot {
    /// The workspace-relative file the slot is about. It is compared as a
    /// string, so a clear never hashes a key.
    file: Arc<str>,
    packages: Vec<String>,
    provider: Option<String>,
}

impl FileSlot {
    /// Whether `spec`, resolved for a target of `package`, says that this
    /// slot's file evaluated again. One of these is enough:
    ///
    /// - (a) The spec was declared in that very file.
    /// - (b) The provider that failed on the file evaluated, without error, one
    ///   of the packages the file was reached through. It then loaded every
    ///   file of that package.
    ///
    /// Rule (b) assumes a listed package still loads the file, which the
    /// engine cannot see: no provider reports a package's loaded files. A
    /// listed package that stops loading a still-broken `F` clears `F`'s slot,
    /// although other packages still fail on it. This is accepted: a slot is
    /// diagnostics only (never hashed, never selects an artifact), and the
    /// next evaluation of a package that still loads `F` fills it again.
    fn cleared_by(&self, spec: &EngineTargetSpec, package: &str) -> bool {
        spec.spec.source.as_ref().map(|s| s.file()) == Some(&*self.file)
            || (self.provider.as_deref().is_none_or(|p| p == spec.provider)
                && self.packages.iter().any(|p| p == package))
    }
}

/// The engine's record of a failure's log on the error chain: what
/// `classify_failure` reads the tail from.
///
/// Data, not a cause: its `Display` is empty, so every chain renderer skips it
/// (as for [`hplugin::error::FailureArtifacts`]).
#[derive(Debug, Clone, Default)]
pub struct FailureSlot {
    pub log: Option<FailureLog>,
    /// The slot's `out/`, when the run's `failure_out` matches were kept.
    pub out: Option<PathBuf>,
    /// What `out` holds at the target's package, grouped ([`kept_groups`]).
    /// It is counted once here, so no renderer walks the slot.
    pub kept: Vec<hcore::events::KeptGroup>,
    /// How many groups past `kept` were left out.
    pub kept_more: u32,
    /// Why the run's `failure_out` matches were not kept, when keeping them
    /// failed: the unpack's error chain, a frame per error
    /// ([`error_frames`](hplugin::error::error_frames)). The target's error
    /// carries it as one context line.
    pub out_error: Option<Vec<String>>,
    /// What the run's `in_place` write-back on failure did, with the slot's
    /// `fixes.txt` filled in when it was kept.
    pub fixes: Option<hplugin::error::FailureFixes>,
    /// What becomes of the run's sandbox once the fill is done, for the
    /// failure box ([`SandboxFate`](hplugin::error::SandboxFate)). Set by the
    /// engine ([`with_sandbox`](Self::with_sandbox)), never by the fill. A
    /// failure after the run, while hashing its artifacts, fills no slot and
    /// carries a default one with only this set.
    pub sandbox: Option<hplugin::error::SandboxFate>,
    /// The run's output reached a terminal as it ran ([`TerminalUse`]). The
    /// log is still kept, and a renderer leaves its tail out of the box. Set
    /// by the engine ([`with_streamed`](Self::with_streamed)).
    ///
    /// [`TerminalUse`]: crate::engine::TerminalUse
    pub streamed: bool,
    /// The run itself succeeded and a step after it failed (hashing its
    /// artifacts, checking the host paths it declared). The record is
    /// [`FailedIn::AfterRun`](hcore::failure::FailedIn::AfterRun), so a run
    /// that streamed still gets its box. Set by the engine
    /// ([`after_run`](Self::after_run)), never by the fill.
    pub after_run: bool,
    /// The id of the fill that put the slot in place, when one did. The
    /// failure's record names its log by it ([`hcore::failure::LogRef`]).
    pub fill_id: Option<String>,
    /// How many lines the slot's `log.txt` has, counted after the copy; 0
    /// with no log on disk.
    pub log_lines: u64,
    /// The target's outputs are credential material ([`Fill::material`]):
    /// the claim's `diagnostic.json` is not written for it.
    pub material: bool,
    /// The run wrote nothing: its log was 0 bytes long, by the file's
    /// length, so none is kept, on disk or in memory. Only the engine reads
    /// this: it then does not ask whether `heph log` can read a log for the
    /// failure, so no row points at an empty log.
    pub wrote_nothing: bool,
}

impl FailureSlot {
    /// The same slot, saying what becomes of the run's sandbox.
    #[must_use]
    pub fn with_sandbox(mut self, sandbox: Option<hplugin::error::SandboxFate>) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// The same slot, saying whether the run's output streamed to a terminal.
    #[must_use]
    pub fn with_streamed(mut self, streamed: bool) -> Self {
        self.streamed = streamed;
        self
    }

    /// The same slot, saying the failure came after a run that succeeded.
    #[must_use]
    pub fn after_run(mut self) -> Self {
        self.after_run = true;
        self
    }
}

impl fmt::Display for FailureSlot {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for FailureSlot {}

/// Marks a failure after a run whose output reached a terminal, where the
/// error chain has no [`FailureSlot`]: the cache store, the codegen write-back.
///
/// It is not an empty slot. A slot on the chain says that `execute` decided the
/// run failed and kept it (`ErrorDetail::kept`), and whether a failure is a
/// stop must not depend on a TTY being attached. Its `Display` is empty, like
/// the slot's.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunStreamed;

impl RunStreamed {
    /// `e`, marked as following a run that streamed when `streamed`.
    pub(crate) fn mark(e: anyhow::Error, streamed: bool) -> anyhow::Error {
        if streamed { e.context(Self) } else { e }
    }

    /// Whether `e`'s run streamed: its slot says so, or a [`RunStreamed`]
    /// marks it.
    pub(crate) fn on(e: &anyhow::Error) -> bool {
        hcore::hmemoizer::downcast_chain_ref::<FailureSlot>(e).is_some_and(|s| s.streamed)
            || hcore::hmemoizer::downcast_chain_ref::<Self>(e).is_some()
    }
}

impl fmt::Display for RunStreamed {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for RunStreamed {}

/// The bytes of the log to keep.
enum LogSource {
    File(PathBuf),
    Bytes(Vec<u8>),
    /// A run's live log, read through the descriptor its writer opened, so
    /// it is this run's bytes whatever happens to the path.
    Fd(std::fs::File),
}

/// One failed run, as [`FailureSlots::fill`] needs it.
pub(crate) struct Fill<'a> {
    pub addr: &'a Addr,
    pub hashin: &'a str,
    /// Where the driver's log may be: the run's sandbox, and its FUSE
    /// counterparts when the sandbox was redirected. A log anywhere else is
    /// not read.
    pub roots: Vec<PathBuf>,
    pub err: &'a anyhow::Error,
    pub lines: usize,
    /// The target's outputs are credential material: the log's tail stays in
    /// memory and the slot gets `out/` only.
    pub material: bool,
    /// What the run's `in_place` write-back on failure did. Written paths
    /// become the slot's `fixes.txt`.
    pub fixes: Option<hplugin::error::FailureFixes>,
    /// Keep the failure's `Log` artifact. False for an entrypoint's
    /// invocation, which is never logged: its slot holds `out/` only,
    /// whatever its driver attached.
    pub keep_log: bool,
    /// What the run's record is scrubbed of. A material run's memory tail is
    /// scrubbed *before* it is cut to the record's cap. A cut first could
    /// leave the end of a secret at the start of the tail, where no later
    /// scrub recognises it.
    pub scrub: crate::engine::failure_record::Scrub,
}

/// The slots of one home, as one engine sees them.
pub struct FailureSlots {
    root: PathBuf,
    /// Slot names this engine knows exist: what `failures/` held when it was
    /// first listed ([`listed`](Self::listed)), plus the slots filled before
    /// or after that. It is read only once listed ([`known`](Self::known)),
    /// but a write adds its key at any time, so a slot written while the
    /// listing runs is never lost.
    known: std::sync::Mutex<HashSet<String>>,
    /// Set once `failures/` is listed into `known`, on first use.
    listed: tokio::sync::OnceCell<()>,
    /// Each source file's slot ([`SlotFor::File`] manifests), known or with a
    /// claim write in flight: the packages and provider it lists. An entry is
    /// added with `known`, and by [`write_claim`] when it registers, so a
    /// clear finds the file before its slot is on disk. It is set to what is
    /// on disk once the claim has written ([`Self::follow_disk`]). A target
    /// that says the file evaluated again ([`FileSlot::cleared_by`]) clears
    /// the slot ([`clear`](Self::clear)).
    file_slots: std::sync::Mutex<HashMap<String, FileSlot>>,
    /// Claim writes ([`write_claim`]) registered and not yet done.
    writes: PendingCounter,
    /// How many of [`writes`](Self::writes) each slot key has: raised when
    /// the write registers, lowered once it has landed and is known. A clear
    /// of a key waits for the claim writes of that key only, not for every
    /// claim write of the engine.
    claims: Claims,
    /// One exclusion per slot key, held by a fill, a claim write or a clear
    /// while it changes that slot. A clear or a fill never lands before a
    /// claim write that registered before it. The entries no one holds are
    /// pruned when the map reaches twice the size it had after the last prune.
    /// That is amortized O(1) per lookup. Pruning on every lookup would be
    /// O(n) each, and O(n²) over a burst of failures.
    slot_locks: std::sync::Mutex<SlotLocks>,
    #[cfg(any(test, feature = "test-support"))]
    fills: std::sync::atomic::AtomicU64,
    /// Run by the next [`write_claim`] of a file right after it puts the
    /// file into `file_slots`: a test holds the registration there.
    #[cfg(test)]
    after_file_insert: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Run by the next [`write_claim`] right after it stops counting on
    /// [`writes`](Self::writes): a test sees what the write still holds once
    /// it counts as drained.
    #[cfg(test)]
    on_write_done: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The next [`clear`](Self::clear)'s removal of the slot it moved aside,
    /// in place of `std::fs::remove_dir_all`: a test holds it there.
    #[cfg(test)]
    remove_dir_all: std::sync::Mutex<Option<RemoveDirAll>>,
}

#[cfg(test)]
type RemoveDirAll = Box<dyn FnOnce(&Path) -> io::Result<()> + Send>;

/// The slot exclusions ([`FailureSlots::slot_lock`]), one per key. The ones no
/// one holds are pruned once the map is twice its size after the last prune.
#[derive(Default)]
struct SlotLocks {
    map: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// The size past which the next lookup prunes.
    prune_at: usize,
    /// How many entries the prunes walked, in all.
    #[cfg(test)]
    walked: usize,
}

impl SlotLocks {
    /// The fewest entries a prune waits for.
    const PRUNE_MIN: usize = 64;

    /// The exclusion of `key`, pruning first when the map is due.
    fn get(&mut self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        if self.map.len() >= self.prune_at.max(Self::PRUNE_MIN) {
            #[cfg(test)]
            {
                self.walked += self.map.len();
            }
            self.map.retain(|_, l| Arc::strong_count(l) > 1);
            self.prune_at = self.map.len().saturating_mul(2);
        }
        Arc::clone(self.map.entry(key.to_owned()).or_default())
    }
}

impl fmt::Debug for FailureSlots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FailureSlots")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl FailureSlots {
    pub fn new(home: &Path) -> Self {
        Self {
            root: home.join(FAILURES_DIR),
            known: std::sync::Mutex::default(),
            listed: tokio::sync::OnceCell::new(),
            file_slots: std::sync::Mutex::default(),
            writes: PendingCounter::default(),
            claims: Arc::default(),
            slot_locks: std::sync::Mutex::default(),
            #[cfg(any(test, feature = "test-support"))]
            fills: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            after_file_insert: std::sync::Mutex::default(),
            #[cfg(test)]
            on_write_done: std::sync::Mutex::default(),
            #[cfg(test)]
            remove_dir_all: std::sync::Mutex::default(),
        }
    }

    /// Resolve once every claim write registered so far is done: landed, and
    /// its slot's exclusion released, with no reference to it left. For
    /// tests: a claim's `diagnostic.json` lands in the background.
    pub async fn writes_drained(&self) {
        self.writes.wait_drained().await;
    }

    /// The exclusion of the slot `key`.
    fn slot_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.slot_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
    }

    /// The exclusion of the slot `key`, held once no claim write of it is
    /// registered. A clear or a fill holds it while it changes the slot.
    ///
    /// The exclusion alone does not put an earlier claim first: a claim whose
    /// `try_lock` failed queues only once its task first runs. So this waits,
    /// with the exclusion released, for every claim registered before the call
    /// or during the wait. The wakeup is armed under the count's lock, so a
    /// claim that lands after the check cannot be missed.
    async fn exclusive(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        loop {
            let excl = self.slot_lock(key).lock_owned().await;
            let landed;
            let notified;
            {
                let claims = self.lock_claims();
                let Some(c) = claims.get(key) else {
                    return excl;
                };
                landed = Arc::clone(&c.landed);
                notified = landed.notified();
            }
            drop(excl);
            notified.await;
        }
    }

    /// Whether a claim write of the slot `key` is registered and not yet
    /// landed. Only claims count: a clear does not wait for a slot because a
    /// fill or another clear holds its exclusion.
    fn slot_busy(&self, key: &str) -> bool {
        self.lock_claims().get(key).is_some_and(|c| c.n > 0)
    }

    fn lock_claims(&self) -> std::sync::MutexGuard<'_, HashMap<String, ClaimCount>> {
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `<home>/failures`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory `addr`'s slot lives in, whether or not it exists.
    pub fn slot_dir(&self, addr: &Addr) -> PathBuf {
        self.root.join(addr_key(addr))
    }

    /// The manifest of `addr`'s slot, `None` when there is no complete slot
    /// for it (see [`read_manifest`]).
    pub fn read(&self, addr: &Addr) -> Option<SlotManifest> {
        read_manifest(&self.slot_dir(addr), addr)
    }

    /// The directory the slot of the source file at workspace-relative `rel`
    /// lives in, whether or not it exists ([`file_key`]).
    pub fn file_slot_dir(&self, rel: &str) -> PathBuf {
        self.root.join(file_key(rel))
    }

    /// The manifest of the slot of the source file at `rel`, `None` when there
    /// is no complete slot for it.
    pub fn read_file(&self, rel: &str) -> Option<SlotManifest> {
        read_any_manifest(&self.file_slot_dir(rel)).filter(|m| m.slot_for.file_path() == Some(rel))
    }

    /// The newest complete slot of a source file whose manifest lists
    /// `package`, with its directory: what `inspect failure //d:t` answers
    /// when `d/BUILD` did not evaluate and `//d:t` has no slot of its own.
    /// It lists `failures/` and reads every slot's manifest, so it is for a
    /// command, not for a build.
    pub fn read_file_of_package(&self, package: &str) -> Option<(PathBuf, SlotManifest)> {
        std::fs::read_dir(&self.root)
            .ok()?
            .filter_map(|e| {
                let e = e.ok()?;
                let dir = e.path();
                let m = read_any_manifest(&dir)?;
                // A manifest in the directory of another key is not that
                // slot's.
                (matches!(m.slot_for, SlotFor::File { .. })
                    && e.file_name().to_str() == Some(m.slot_for.key().as_str())
                    && m.packages.iter().any(|p| p == package))
                .then_some((dir, m))
            })
            .max_by_key(|(_, m)| m.failed_at)
    }

    /// How many slots this engine has filled.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fills(&self) -> u64 {
        self.fills.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The slots this engine knows of, listing `failures/` on first use.
    async fn known(&self) -> &std::sync::Mutex<HashSet<String>> {
        self.listed
            .get_or_init(|| async {
                let root = self.root.clone();
                let (slots, files) = hcore::blocking::run(move || list_slots(&root)).await;
                // A claim write registered before the listing is newer.
                let mut map = self.lock_file_slots();
                for (k, f) in files {
                    map.entry(k).or_insert(f);
                }
                drop(map);
                self.known
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(slots);
            })
            .await;
        &self.known
    }

    fn lock_file_slots(&self) -> std::sync::MutexGuard<'_, HashMap<String, FileSlot>> {
        self.file_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Every source file slot that `spec`, resolved for a target of
    /// `package`, says evaluated again ([`FileSlot::cleared_by`]), and that
    /// spec. `spec` is called only when there is a file slot. When it gives
    /// nothing (the target's spec was not resolved in this request), no file
    /// is selected.
    ///
    /// The files stay in the file map until [`clear`](Self::clear) has removed
    /// them. `clear` checks each one against the spec again before it removes
    /// it, which covers a file map that changed in between.
    ///
    /// `spec` is called with none of the slots' locks held: it reads the
    /// request's spec memo, which has locks of its own.
    fn files_of(
        &self,
        package: &str,
        spec: impl FnOnce() -> Option<Arc<EngineTargetSpec>>,
    ) -> (Vec<String>, Option<Arc<EngineTargetSpec>>) {
        if self.lock_file_slots().is_empty() {
            return (Vec::new(), None);
        }
        let Some(spec) = spec() else {
            return (Vec::new(), None);
        };
        // While several claims of a key are registered, its entry is the slot
        // of one of them, and the slot on disk is the last one written. So the
        // file is selected when the entry or any of the claims says it
        // evaluated again. The recheck after the wait decides on the slot they
        // leave.
        let files = self.lock_file_slots();
        let claims = self.lock_claims();
        let keys = files
            .iter()
            .filter(|(k, f)| {
                f.cleared_by(&spec, package)
                    || claims
                        .get(*k)
                        .is_some_and(|c| c.files.iter().any(|f| f.cleared_by(&spec, package)))
            })
            .map(|(k, _)| k.clone())
            .collect();
        (keys, Some(spec))
    }

    /// Forget the slot `key` that a clear has just removed, under its
    /// exclusion. A key with a claim that registered meanwhile stays: that
    /// claim's write lands after this and is then the slot.
    fn forget_removed(&self, known: &std::sync::Mutex<HashSet<String>>, key: &str) {
        let mut set = known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut files = self.lock_file_slots();
        if !self.slot_busy(key) {
            set.remove(key);
            files.remove(key);
        }
    }

    /// Set the file key `key`'s `file_slots` entry to the slot on disk
    /// (`on_disk`, `None` when there is none), after a claim of the file
    /// wrote under the slot's exclusion. The entry holds the last registered
    /// claim, and the disk holds the last written one. They differ when
    /// claims take the exclusion in another order than they registered, or
    /// when a write fails over an older slot. With no slot there is no entry,
    /// which keeps `clear`'s fast path for an empty map.
    ///
    /// The entry stays as it is while another claim of the file is registered
    /// (this one is still counted: the caller holds its [`Claimed`]). That
    /// claim writes after this one, and then sets the entry. Until then a
    /// clear finds the file by the entry or by the slot of any registered
    /// claim ([`ClaimCount::files`]), not only of the last to register.
    fn follow_disk(&self, key: &str, on_disk: Option<FileSlot>) {
        let mut files = self.lock_file_slots();
        if self.lock_claims().get(key).is_some_and(|c| c.n > 1) {
            return;
        }
        match on_disk {
            Some(slot) => files.insert(key.to_owned(), slot),
            None => files.remove(key),
        };
    }

    /// Remove `addr`'s slot, if this engine knows of one. The first call lists
    /// `failures/`; afterwards a target with no slot costs a hash and a set
    /// lookup, never a syscall. Best-effort: a failure to remove is logged.
    ///
    /// A claim write registered for the slot before this call
    /// ([`write_claim`]) lands first, and is then removed with it. The same
    /// holds for every claim of the key that registers while the clear waits,
    /// since the wait lasts until none is registered ([`Self::exclusive`]).
    /// The wait is only for claims of the keys this clear removes.
    ///
    /// A slot leaves this engine's record only once it is removed, so a clear
    /// dropped while it waits leaves the slot for the next one. A clear
    /// dropped while it removes lets the removal finish with the exclusion
    /// held. The key stays recorded, and a later clear finds nothing to
    /// remove.
    ///
    /// A source file's slot goes too when `spec`, the target's resolved
    /// spec, says the file evaluated again ([`FileSlot::cleared_by`]): a file
    /// that is fixed must not keep its failure. If a claim replaced that slot
    /// during the wait, the new one must say so too. `spec` is called only
    /// when a source file has a slot.
    pub async fn clear(&self, addr: &Addr, spec: impl FnOnce() -> Option<Arc<EngineTargetSpec>>) {
        let known = self.known().await;
        let pending = self.writes.load(std::sync::atomic::Ordering::Acquire) > 0;
        let package = addr.package.as_str();
        let target = {
            let set = known
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The common case, a home with no failures: do not even compute
            // the key.
            if set.is_empty() && !pending {
                return;
            }
            let key = addr_key(addr);
            (set.contains(&key) || (pending && self.slot_busy(&key))).then_some(key)
        };
        let (files, spec) = self.files_of(package, spec);
        // A file key with the spec that selected it; the target's own key
        // with none.
        let keys = files
            .into_iter()
            .map(|k| (k, spec.as_deref()))
            .chain(target.map(|k| (k, None)));
        for (key, selected_by) in keys {
            // A claim registered before this clear lands first, and is then
            // removed with the slot.
            let excl = self.exclusive(&key).await;
            // The file was selected by its slot as it was before the wait. A
            // claim of the file that registered during the wait may list other
            // packages, and its slot is the one on disk. So check again that
            // the slot says the file evaluated again.
            if let Some(spec) = selected_by
                && !self
                    .lock_file_slots()
                    .get(&key)
                    .is_some_and(|f| f.cleared_by(spec, package))
            {
                continue;
            }
            let dir = self.root.join(&key);
            #[cfg(test)]
            let remove_dir_all = self
                .remove_dir_all
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .unwrap_or_else(|| Box::new(|d| std::fs::remove_dir_all(d)));
            #[cfg(not(test))]
            let remove_dir_all = |d: &Path| std::fs::remove_dir_all(d);
            // The exclusion moves into the job and back. A clear dropped
            // while the job runs leaves it to finish detached, and nothing
            // lands in the slot before the removal is done.
            //
            // The slot is moved aside first: another process may fill it
            // meanwhile (the exclusion holds in this process only), and a
            // reader sees it whole or not at all. gc removes what cannot be
            // removed here.
            let aside = self.root.join(temp_name(&key));
            let (gone, failed, _excl) = hcore::blocking::run(move || {
                let (gone, failed) = match std::fs::rename(&dir, &aside) {
                    Ok(()) => (true, remove_dir_all(&aside).err().map(|e| (aside, e))),
                    Err(e) => (e.kind() == io::ErrorKind::NotFound, Some((dir, e))),
                };
                let failed = failed.filter(|(_, e)| e.kind() != io::ErrorKind::NotFound);
                (gone, failed, excl)
            })
            .await;
            if gone {
                self.forget_removed(known, &key);
            }
            if let Some((dir, e)) = failed {
                tracing::warn!(addr = %addr, dir = %dir.display(), error = %e, "clearing a failure slot");
            }
        }
    }

    /// Keep the failed run's log and return the context `classify_failure`
    /// reads it back from. It never fails: any error is logged, and the
    /// target's own error is the one that surfaces.
    pub(crate) async fn fill(&self, fill: Fill<'_>) -> FailureSlot {
        self.fill_with(fill, None, SlotIo::REAL).await
    }

    /// [`fill`](Self::fill) from the run's live log
    /// ([`crate::engine::run_log`]), read through its open descriptor. When
    /// the run had one, it is the log: any `Log` the failure carries was
    /// already imported into it or dropped. An empty live log, or none, keeps
    /// no log at all. The slot is still filled, so an older run's log is never
    /// read as this one's, and it says the run wrote nothing
    /// ([`FailureSlot::wrote_nothing`]).
    pub(crate) async fn fill_live(
        &self,
        fill: Fill<'_>,
        live: Option<std::fs::File>,
    ) -> FailureSlot {
        self.fill_with(fill, Some(live), SlotIo::REAL).await
    }

    /// [`fill`](Self::fill), with the file operations injected. `live` is
    /// `Some` for a run that had a live log, and then replaces the failure's
    /// own `Log`.
    async fn fill_with(
        &self,
        fill: Fill<'_>,
        live: Option<Option<std::fs::File>>,
        ops: SlotIo,
    ) -> FailureSlot {
        // A run that wrote nothing keeps no log. The log's length in bytes
        // decides that, never its text.
        let (source, live_empty) = match live {
            Some(file) => match file.filter(|f| f.metadata().is_ok_and(|m| m.len() > 0)) {
                Some(file) => (Some(LogSource::Fd(file)), false),
                None => (None, true),
            },
            None if fill.keep_log => (select_log(fill.addr, fill.err), false),
            None => (None, false),
        };
        let out = hplugin::error::failure_out_tar(fill.err).cloned();
        let mut fixes = fill.fixes;
        let written: Vec<String> = match &fixes {
            Some(hplugin::error::FailureFixes::Written { paths, .. }) => paths.clone(),
            _ => Vec::new(),
        };
        // A run that wrote nothing still fills its slot, so an older run's
        // log is never read as this one's. A slot for credential material
        // would hold nothing (it gets no `diagnostic.json`), so there is none.
        let empty_fills = !fill.material;
        if source.is_none() && out.is_none() && written.is_empty() && !(live_empty && empty_fills) {
            return FailureSlot {
                fixes,
                material: fill.material,
                wrote_nothing: live_empty,
                ..FailureSlot::default()
            };
        }
        let key = addr_key(fill.addr);
        // A claim registered before this fill lands first, and the fill then
        // replaces it.
        let excl = self.exclusive(&key).await;
        // The key is known before the slot is built. A fill dropped while its
        // job runs leaves the job to finish detached, and a clear must still
        // remove the slot it builds. A fill that builds none takes the key
        // back.
        let known = self.known().await;
        let added = known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone())
            .then(|| key.clone());
        let manifest = SlotManifest {
            version: MANIFEST_VERSION,
            slot_for: SlotFor::target(fill.addr),
            hashin: (!fill.hashin.is_empty()).then(|| fill.hashin.to_owned()),
            failed_at: crate::engine::event::now_unix_ms(),
            fill_id: Some(new_fill_id()),
            packages: Vec::new(),
            provider: None,
            // Known only once the job has looked at the log.
            wrote_nothing: false,
        };
        let (root, lines, material, roots, scrub) = (
            self.root.clone(),
            fill.lines,
            fill.material,
            fill.roots,
            fill.scrub,
        );
        let addr = fill.addr.clone();
        // The exclusion moves into the job and back, as in `clear`.
        let (filled, excl) = hcore::blocking::run(move || {
            let filled = 'job: {
            let source = source.and_then(|source| match source {
                LogSource::File(path) => match resolve_in_roots(&path, &roots) {
                    Ok(p) => p.map(LogSource::File),
                    Err(e) => {
                        tracing::warn!(addr = %addr, error = %e, "keeping the failure log");
                        None
                    }
                },
                other => Some(other),
            });
            // A log of 0 bytes, by its length, is no log: the run wrote
            // nothing.
            let (source, wrote_nothing) = match source {
                Some(s) if log_len(&s).is_ok_and(|n| n == 0) => (None, true),
                s => (s, live_empty),
            };
            let out = out.and_then(|tar| staged_out_tar(&addr, tar, &roots));
            let tail_of = |source: &LogSource| match memory_tail(source, lines) {
                Ok(mut t) => {
                    // Scrub the whole tail, then cut it: a cut first could
                    // leave part of a secret that the scrub does not find.
                    if let std::borrow::Cow::Owned(clean) = scrub.apply(&t.text) {
                        t.text = clean;
                    }
                    let (tail, cut) = capped_tail(t);
                    Some(FailureLog::in_memory(tail, cut))
                }
                Err(e) => {
                    tracing::warn!(addr = %addr, error = %e, "reading the failure log's tail");
                    None
                }
            };
            // The log of credential material never reaches the disk. Its
            // `out/` does.
            let (slot_log, memory) = match source {
                Some(s) if material => (None, tail_of(&s)),
                s => (s, None),
            };
            if slot_log.is_none()
                && out.is_none()
                && written.is_empty()
                && !(wrote_nothing && empty_fills)
            {
                break 'job Filled {
                    log: memory,
                    wrote_nothing,
                    ..Filled::default()
                };
            }
            // The manifest says the slot holds no log because there was
            // none, so it reads as complete with nothing else in it.
            let manifest = SlotManifest {
                wrote_nothing,
                ..manifest
            };
            let built = fill_slot(
                &root,
                &key,
                &manifest,
                slot_log.as_ref(),
                out.as_ref(),
                &written,
                None,
                ops,
            );
            // The tar was packed for this fill alone, so it is freed once read,
            // even when the slot was not kept.
            if let Some(tar) = &out {
                free_owned_tar(&addr, tar);
            }
            match built {
                Ok(built) => {
                    if let Some(e) = &built.out_error {
                        tracing::warn!(addr = %addr, error = %format!("{e:#}"), "keeping failure_out");
                    }
                    Filled {
                        key: Some(key),
                        fill_id: manifest.fill_id,
                        log_lines: built.log.as_ref().map_or(0, |l| l.1),
                        log: built
                            .log
                            .map(|(path, _)| FailureLog::on_disk(path, lines))
                            .or(memory),
                        kept: built
                            .out
                            .as_deref()
                            .map(|out| kept_groups(out, addr.package.as_ref()))
                            .unwrap_or_default(),
                        out: built.out,
                        out_error: built
                            .out_error
                            .as_ref()
                            .map(hplugin::error::error_frames),
                        fixes: built.fixes,
                        wrote_nothing,
                    }
                }
                Err(e) => {
                    tracing::warn!(addr = %addr, error = %format!("{e:#}"), "keeping the failure log");
                    Filled {
                        // The slot is lost, the tail need not be.
                        log: memory.or_else(|| slot_log.as_ref().and_then(tail_of)),
                        out_error: out.is_some().then(|| hplugin::error::error_frames(&e)),
                        wrote_nothing,
                        ..Filled::default()
                    }
                }
            }
            };
            (filled, excl)
        })
        .await;
        if filled.key.is_some() {
            #[cfg(any(test, feature = "test-support"))]
            self.fills
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else if let Some(key) = added {
            known
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        drop(excl);
        if let (Some(hplugin::error::FailureFixes::Written { list, .. }), Some(path)) =
            (fixes.as_mut(), filled.fixes)
        {
            *list = Some(path);
        }
        FailureSlot {
            log: filled.log,
            out: filled.out,
            kept: filled.kept.0,
            kept_more: filled.kept.1,
            out_error: filled.out_error,
            fixes,
            sandbox: None,
            streamed: false,
            after_run: false,
            fill_id: filled.fill_id,
            log_lines: filled.log_lines,
            material: fill.material,
            wrote_nothing: filled.wrote_nothing,
        }
    }
}

/// What a fresh claim writes into the culprit's slot: the claim's record as
/// `diagnostic.json`. It goes beside the log the run kept, or in a slot of its
/// own for a failure that kept nothing (one before the run, or a source file
/// that did not evaluate).
pub(crate) struct ClaimWrite {
    pub culprit: hplugin::error::Culprit,
    /// The claim's record, compacted and scrubbed.
    pub record: Arc<hcore::failure::FailureRecord>,
    /// The id of the fill that kept the run's log or `out/`: the slot the
    /// diagnostic joins. `None` builds a slot of its own.
    pub fill_id: Option<String>,
    /// For a file culprit: the packages its targets were reached through.
    pub packages: Vec<String>,
    /// For a file culprit: the provider whose evaluation of it failed.
    pub provider: Option<String>,
}

impl ClaimWrite {
    fn key(&self) -> String {
        match &self.culprit {
            hplugin::error::Culprit::Target(a) => addr_key(a),
            hplugin::error::Culprit::File(rel) => file_key(rel),
        }
    }
}

/// Counts a claim write on its counters until dropped, however its task
/// ends. It must be dropped last. Once it stops counting, the write counts as
/// drained, so everything else the write holds must be dropped before it,
/// every `Arc` of the slot's exclusion included.
struct Registered {
    counters: [PendingCounter; 2],
    /// Run right after the counters are lowered
    /// ([`FailureSlots::on_write_done`]).
    #[cfg(test)]
    done: Option<Box<dyn FnOnce() + Send>>,
}

impl Registered {
    fn new(counters: [PendingCounter; 2]) -> Self {
        for c in &counters {
            c.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        Self {
            counters,
            #[cfg(test)]
            done: None,
        }
    }

    #[cfg(test)]
    fn with_done(mut self, done: Option<Box<dyn FnOnce() + Send>>) -> Self {
        self.done = done;
        self
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        for c in &self.counters {
            c.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        #[cfg(test)]
        if let Some(done) = self.done.take() {
            done();
        }
    }
}

/// The claim writes of each slot key ([`FailureSlots::claims`]).
type Claims = Arc<std::sync::Mutex<HashMap<String, ClaimCount>>>;

/// One slot key's claim writes in flight, and the wakeup of the clears that
/// wait for them.
#[derive(Default)]
struct ClaimCount {
    n: usize,
    /// The file slot each of them writes, for a file's key. The last one
    /// written is the slot, and `file_slots` names only one until they have
    /// all landed ([`FailureSlots::follow_disk`]). A clear selects the file
    /// by any of them ([`FailureSlots::files_of`]).
    files: Vec<FileSlot>,
    /// Notified each time one of them is done.
    landed: Arc<tokio::sync::Notify>,
}

/// One claim write of a slot key on [`FailureSlots::claims`], until dropped.
struct Claimed {
    claims: Claims,
    key: String,
    /// The file slot it writes, on [`ClaimCount::files`] until dropped.
    file: Option<FileSlot>,
}

impl Claimed {
    fn new(claims: Claims, key: String, file: Option<FileSlot>) -> Self {
        {
            let mut map = claims
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let c = map.entry(key.clone()).or_default();
            c.n += 1;
            c.files.extend(file.iter().cloned());
        }
        Self { claims, key, file }
    }
}

impl Drop for Claimed {
    fn drop(&mut self) {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(c) = claims.get_mut(&self.key) {
            c.n = c.n.saturating_sub(1);
            // Equal slots are the same to a clear, so remove any one of them.
            if let Some(file) = &self.file
                && let Some(i) = c.files.iter().position(|f| f == file)
            {
                c.files.swap_remove(i);
            }
            c.landed.notify_waiters();
            if c.n == 0 {
                claims.remove(&self.key);
            }
        }
    }
}

/// Write `claim` into the failure slots of `engine`, in the background.
///
/// The write is registered here, synchronously, before the claim's winner
/// returns: on `bg_pending` (the process does not exit before it lands) and on
/// the slots' own count. The slot's exclusion is taken here too when it is
/// free. A clear or a fill of the slot that comes later waits for the write.
/// With no runtime it is written inline.
pub(crate) fn write_claim(
    engine: Arc<crate::engine::Engine>,
    bg_pending: PendingCounter,
    claim: ClaimWrite,
) {
    let key = claim.key();
    let slots = &engine.failure_slots;
    let file_slot = match &claim.culprit {
        hplugin::error::Culprit::File(rel) => Some(FileSlot {
            file: rel.clone(),
            packages: claim.packages.clone(),
            provider: claim.provider.clone(),
        }),
        hplugin::error::Culprit::Target(_) => None,
    };
    // Count the write before the file goes into `file_slots`. A clear that
    // finds the file there then finds it busy too. A clear that comes after
    // the insert sees a write pending, so its fast path for an empty home does
    // not skip the file.
    let registered = Registered::new([bg_pending, Arc::clone(&slots.writes)]);
    #[cfg(test)]
    let registered = registered.with_done(
        slots
            .on_write_done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(),
    );
    let claimed = Claimed::new(Arc::clone(&slots.claims), key.clone(), file_slot.clone());
    // A clear can find a file's slot from here on, before the write lands, and
    // waits for it. Otherwise that clear would miss the slot, and leave it.
    if let Some(slot) = &file_slot {
        slots.lock_file_slots().insert(key.clone(), slot.clone());
        #[cfg(test)]
        if let Some(hook) = slots
            .after_file_insert
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            hook();
        }
    }
    let lock = slots.slot_lock(&key);
    let held = Arc::clone(&lock).try_lock_owned().ok();
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                let _registered = registered;
                // Both arms consume `lock`. Left captured, it would drop with
                // the future, after `_registered`. A wait for the writes to
                // drain could then return with the exclusion still referenced,
                // and a prune would keep it.
                let _excl = match held {
                    Some(g) => {
                        drop(lock);
                        g
                    }
                    None => lock.lock_owned().await,
                };
                // Declared last, so its count is lowered first, while the
                // exclusion is still held.
                let _claimed = claimed;
                let root = engine.failure_slots.root.clone();
                let (new_slot, on_disk, key) = hcore::blocking::run(move || {
                    let (new_slot, on_disk) = write_claim_landed(&root, &key, &claim, file_slot);
                    (new_slot, on_disk, key)
                })
                .await;
                if let Some(on_disk) = on_disk {
                    engine.failure_slots.follow_disk(&key, on_disk);
                }
                if new_slot {
                    engine
                        .failure_slots
                        .known()
                        .await
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(key);
                }
            });
        }
        Err(_) => {
            let _registered = registered;
            // The closure owns `lock`, so `lock` is dropped here in both cases.
            let _excl = held.unwrap_or_else(|| lock.blocking_lock_owned());
            let _claimed = claimed;
            let (new_slot, on_disk) = write_claim_landed(&slots.root, &key, &claim, file_slot);
            if let Some(on_disk) = on_disk {
                slots.follow_disk(&key, on_disk);
            }
            // This is safe before `failures/` is listed: a listing merges into
            // the same set, so neither loses the key.
            if new_slot {
                slots
                    .known
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key);
            }
        }
    }
}

/// [`write_claim_logged`]. For a file claim (`file`, its own slot) it also
/// returns the file slot the write leaves on disk
/// ([`FailureSlots::follow_disk`]): its own when it built one, else any older
/// slot that is still there. It never fails: it logs the error.
fn write_claim_landed(
    root: &Path,
    key: &str,
    claim: &ClaimWrite,
    file: Option<FileSlot>,
) -> (bool, Option<Option<FileSlot>>) {
    let new_slot = write_claim_logged(root, key, claim);
    let on_disk = file.map(|own| {
        if new_slot {
            Some(own)
        } else {
            read_any_manifest(&root.join(key)).and_then(file_slot_of)
        }
    });
    (new_slot, on_disk)
}

/// [`write_claim_files`], under the slot's exclusion. It never fails: it logs
/// the error.
fn write_claim_logged(root: &Path, key: &str, claim: &ClaimWrite) -> bool {
    match write_claim_files(root, key, claim) {
        Ok(new_slot) => new_slot,
        Err(e) => {
            tracing::warn!(culprit = %claim.culprit, error = %format!("{e:#}"), "keeping the failure's diagnostic");
            false
        }
    }
}

/// Write [`write_claim`]'s files into the slot the run filled, or into a slot
/// of its own. Returns true when it built a slot of its own.
fn write_claim_files(root: &Path, key: &str, claim: &ClaimWrite) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    match &claim.fill_id {
        Some(id) => {
            let dir = root.join(key);
            // The run's slot, unless it was replaced or cleared since.
            match hcore::failure_log::peek_fill_id(&dir) {
                Ok(Some(found)) if found == *id => {}
                found => {
                    tracing::debug!(culprit = %claim.culprit, ?found, "the run's slot is gone or replaced; no diagnostic");
                    return Ok(false);
                }
            }
            let bytes = hcore::failure_log::encode_diagnostic(&claim.record, Some(id))
                .context("encoding the failure's diagnostic")?;
            let tmp = dir.join(format!(
                "{TEMP_PREFIX}diagnostic-{}",
                uuid::Uuid::new_v4().as_simple()
            ));
            let written = std::fs::write(&tmp, bytes)
                .with_context(|| format!("writing {}", tmp.display()))
                .and_then(|()| {
                    let to = dir.join(DIAGNOSTIC);
                    std::fs::rename(&tmp, &to)
                        .with_context(|| format!("renaming {} to {}", tmp.display(), to.display()))
                });
            match written {
                Ok(()) => Ok(false),
                Err(e) => {
                    drop(std::fs::remove_file(&tmp));
                    if e.downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                    {
                        tracing::debug!(culprit = %claim.culprit, "the run's slot went while its diagnostic was written");
                        return Ok(false);
                    }
                    Err(e)
                }
            }
        }
        None => {
            let fill_id = new_fill_id();
            let bytes = hcore::failure_log::encode_diagnostic(&claim.record, Some(&fill_id))
                .context("encoding the failure's diagnostic")?;
            let manifest = SlotManifest {
                version: MANIFEST_VERSION,
                slot_for: SlotFor::culprit(&claim.culprit),
                hashin: None,
                failed_at: crate::engine::event::now_unix_ms(),
                fill_id: Some(fill_id),
                packages: claim.packages.clone(),
                provider: claim.provider.clone(),
                wrote_nothing: false,
            };
            fill_slot(
                root,
                key,
                &manifest,
                None,
                None,
                &[],
                Some(&bytes),
                SlotIo::REAL,
            )?;
            Ok(true)
        }
    }
}

fn new_fill_id() -> String {
    uuid::Uuid::new_v4().as_simple().to_string()
}

/// What a fill kept.
#[derive(Default)]
struct Filled {
    /// The slot's name, when one was renamed into place.
    key: Option<String>,
    /// The id of the fill that was renamed into place.
    fill_id: Option<String>,
    /// The lines of the slot's `log.txt`.
    log_lines: u64,
    log: Option<FailureLog>,
    out: Option<PathBuf>,
    kept: (Vec<hcore::events::KeptGroup>, u32),
    out_error: Option<Vec<String>>,
    /// The slot's `fixes.txt`, when one was written.
    fixes: Option<PathBuf>,
    /// The run wrote nothing ([`FailureSlot::wrote_nothing`]).
    wrote_nothing: bool,
}

/// The files under `out` (a slot's `out/`) at `package`, grouped by first
/// path component: a directory (`report/`) with how many files it holds, or
/// a top-level file alone. They are sorted by name. Returns the first
/// [`KEPT_GROUPS_CAP`](hcore::events::KEPT_GROUPS_CAP), and how many more
/// there are. `failure_out` is package-relative and the slot mirrors the
/// workspace, so `//web:lint`'s groups read `report/`, not `web/`. Symlinks
/// are counted, never followed. An unreadable directory reads as empty.
pub(crate) fn kept_groups(out: &Path, package: &str) -> (Vec<hcore::events::KeptGroup>, u32) {
    use hcore::events::{KEPT_GROUPS_CAP, KeptGroup};
    let Ok(entries) = std::fs::read_dir(out.join(package)) else {
        return (Vec::new(), 0);
    };
    let count_files = |dir: PathBuf| {
        let mut n = 0u64;
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(entry.path()),
                    Ok(_) => n += 1,
                    Err(_) => {}
                }
            }
        }
        n
    };
    let mut groups: Vec<KeptGroup> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let files = count_files(entry.path());
                (files > 0).then_some(KeptGroup {
                    name,
                    dir: true,
                    files,
                })
            } else {
                Some(KeptGroup {
                    name,
                    dir: false,
                    files: 1,
                })
            }
        })
        .collect();
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    let more = groups.len().saturating_sub(KEPT_GROUPS_CAP);
    groups.truncate(KEPT_GROUPS_CAP);
    (groups, u32::try_from(more).unwrap_or(u32::MAX))
}

/// The file operations a fill performs, injectable for tests.
#[derive(Clone, Copy)]
struct SlotIo {
    /// Copy one file: `std::fs::copy`, which reflinks where it can.
    copy: fn(&Path, &Path) -> io::Result<()>,
    /// Unpack the `failure_out` tar into the new directory `to`.
    unpack: fn(&OutputArtifact, &Path) -> anyhow::Result<()>,
}

impl SlotIo {
    const REAL: Self = Self {
        copy: |from, to| std::fs::copy(from, to).map(drop),
        unpack: |tar, to| {
            use anyhow::Context as _;
            std::fs::create_dir(to).with_context(|| format!("creating {}", to.display()))?;
            // A member must be a file at a workspace-relative path. Anything
            // else could land outside `out/` (`../x`, or a link `l -> ..`
            // followed by `l/x`). The managed layer packs the file a link
            // resolves to, so it never packs a link member.
            hcore::hartifactcontent::unpack::unpack_files_only(
                tar,
                to,
                Some(&|p: &Path| hdriver_support::failure_out::is_plain_relative(p)),
            )
        },
    };
}

/// The `failure_out` tar `tar` names, read from its resolved path, if that is
/// a regular file inside one of `roots`. Anything else is refused with a
/// warning. The managed layer packs the tar in the sandbox, and heph neither
/// reads nor removes a file it does not own.
fn staged_out_tar(
    addr: &Addr,
    mut tar: OutputArtifact,
    roots: &[PathBuf],
) -> Option<OutputArtifact> {
    let Content::TarPath(content) = &mut tar.content else {
        return None;
    };
    let why = match resolve_in_roots(Path::new(&content.path), roots) {
        Ok(Some(real)) => match real.into_os_string().into_string() {
            Ok(real) => {
                content.path = real;
                return Some(tar);
            }
            Err(_) => "the tar's resolved path is not UTF-8".to_owned(),
        },
        Ok(None) => "the tar is gone, not a regular file, or outside the sandbox".to_owned(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(addr = %addr, tar = %content.path, why, "failure_out not kept");
    None
}

/// Remove the `failure_out` tar once the fill has read it, when the driver
/// handed it over (`owned`). A tar the driver keeps is left alone.
fn free_owned_tar(addr: &Addr, tar: &OutputArtifact) {
    if let Content::TarPath(t) = &tar.content
        && t.owned
        && let Err(e) = std::fs::remove_file(&t.path)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!(addr = %addr, tar = %t.path, error = %e, "removing the failure_out tar");
    }
}

/// The `Log` artifact to keep, if the failure carries one this module can
/// read. Artifacts of another type are ignored. The first `Log` found is the
/// outermost attachment ([`hplugin::error::with_failure_artifacts`] puts newer
/// ones first), and any other is ignored.
fn select_log(addr: &Addr, err: &anyhow::Error) -> Option<LogSource> {
    let artifacts = hplugin::error::failure_artifacts(err)?;
    let mut chosen: Option<&OutputArtifact> = None;
    for a in &artifacts.0 {
        if a.r#type == ArtifactType::Output && a.name == hplugin::error::FAILURE_OUT_NAME {
            // The `failure_out` tar: `fill` unpacks it as `out/`.
        } else if a.r#type != ArtifactType::Log {
            tracing::debug!(addr = %addr, r#type = ?a.r#type, name = %a.name, "ignoring a failure artifact that is not a log");
        } else if chosen.is_some() {
            tracing::debug!(addr = %addr, name = %a.name, "ignoring a second log artifact");
        } else {
            chosen = Some(a);
        }
    }
    match &chosen?.content {
        Content::File(f) => Some(LogSource::File(PathBuf::from(&f.source_path))),
        Content::Raw(r) => Some(LogSource::Bytes(r.data.clone())),
        _ => {
            tracing::debug!(addr = %addr, "ignoring a log artifact that is neither a file nor inline bytes");
            None
        }
    }
}

/// `path` with every symlink resolved, if it is a regular file inside one of
/// `roots`. `None` for a file outside them, or for a missing file, which must
/// not be a second error.
fn resolve_in_roots(path: &Path, roots: &[PathBuf]) -> io::Result<Option<PathBuf>> {
    let real = match crate::engine::run_log::inside_roots(path, roots) {
        Ok(Some(real)) => real,
        Ok(None) => {
            tracing::debug!(path = %path.display(), "the failure file is outside the sandbox; not read");
            return Ok(None);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(path = %path.display(), "the failure file is gone");
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if !std::fs::metadata(&real)?.is_file() {
        return Ok(None);
    }
    Ok(Some(real))
}

/// `source`'s length in bytes, from its metadata: 0 is a run that wrote
/// nothing.
fn log_len(source: &LogSource) -> io::Result<u64> {
    match source {
        LogSource::File(path) => std::fs::metadata(path).map(|m| m.len()),
        LogSource::Fd(file) => file.metadata().map(|m| m.len()),
        LogSource::Bytes(bytes) => Ok(u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
    }
}

/// `tail`, cut to [`RECORD_CAP`](hcore::failure::RECORD_CAP). A log kept only
/// in memory stays on the error chain as long as the failure does, so it gets
/// the record's cap, not [`TAIL_MAX_BYTES`]. The caller has already scrubbed
/// it ([`Fill::scrub`]). Whole lines are dropped from the front, so no line is
/// cut unless the last one alone is over the cap. Then its end is kept, at a
/// char boundary. The flag is true when it cut.
///
/// [`TAIL_MAX_BYTES`]: hcore::failure_log::TAIL_MAX_BYTES
fn capped_tail(mut tail: LogTail) -> (LogTail, bool) {
    let cap = hcore::failure::RECORD_CAP;
    if tail.text.len() <= cap {
        return (tail, false);
    }
    let len = tail.text.len();
    let over = len - cap;
    // The first line that starts at or past `over`, when one starts before
    // the end. Otherwise the cut is inside the last line.
    let from = over.saturating_sub(1);
    let line_start = tail
        .text
        .as_bytes()
        .get(from..)
        .and_then(|rest| rest.iter().position(|&b| b == b'\n'))
        .map(|i| from + i + 1)
        .filter(|&start| start < len);
    let start = line_start.unwrap_or_else(|| {
        let mut start = over;
        while !tail.text.is_char_boundary(start) {
            start += 1;
        }
        start
    });
    let dropped = tail
        .text
        .get(..start)
        .map_or(0, |head| head.matches('\n').count());
    tail.text.drain(..start);
    tail.start_line += dropped;
    (tail, true)
}

/// The tail of `source`, read into memory.
fn memory_tail(source: &LogSource, lines: usize) -> io::Result<LogTail> {
    match source {
        LogSource::File(path) => {
            use std::os::unix::fs::FileExt as _;
            let file = std::fs::File::open(path)?;
            let len = file.metadata()?.len();
            hplugin::error::read_tail_at(len, |buf, off| file.read_at(buf, off), lines)
        }
        LogSource::Fd(file) => {
            use std::os::unix::fs::FileExt as _;
            let len = file.metadata()?.len();
            hplugin::error::read_tail_at(len, |buf, off| file.read_at(buf, off), lines)
        }
        LogSource::Bytes(bytes) => hplugin::error::read_tail_at(
            bytes.len() as u64,
            |buf, off| {
                let start = usize::try_from(off).unwrap_or(usize::MAX);
                let src = bytes.get(start..).unwrap_or_default();
                let k = src.len().min(buf.len());
                buf.get_mut(..k)
                    .unwrap_or_default()
                    .copy_from_slice(src.get(..k).unwrap_or_default());
                Ok(k)
            },
            lines,
        ),
    }
}

/// A directory that is removed on drop unless [`disarm`](Self::disarm)ed:
/// a slot being built, or an old one being discarded.
struct TempDir(Option<PathBuf>);

impl TempDir {
    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            drop(std::fs::remove_dir_all(p));
        }
    }
}

/// A fresh name beside the slot `key` that no reader takes for a slot, and
/// that gc removes once it is old.
pub(crate) fn temp_name(key: &str) -> String {
    format!("{TEMP_PREFIX}{key}-{}", uuid::Uuid::new_v4().as_simple())
}

/// What [`fill_slot`] put in place.
struct Built {
    /// The log's final path and its line count.
    log: Option<(PathBuf, u64)>,
    /// The slot's `out/`, when the `failure_out` tar was unpacked in.
    out: Option<PathBuf>,
    /// Why the `failure_out` tar was not unpacked in, when the slot was kept
    /// without it.
    out_error: Option<anyhow::Error>,
    /// The slot's `fixes.txt`, when there were fixes to list.
    fixes: Option<PathBuf>,
}

/// Build the slot `key` under `root` from `log` and the `failure_out` tar
/// `out`, and rename it into place, replacing any slot already there.
///
/// `out` is unpacked as `out/`, where every file is a new inode, whatever
/// filesystem the sandbox is on. A failed unpack drops `out/` and keeps the
/// rest of the slot, unless there is neither a log nor a fixes list to keep.
/// Any other failure before the rename leaves the old slot as it was, and the
/// temporary directory is removed.
///
/// `diagnostic` is a claim's `diagnostic.json`, for a slot that keeps only
/// that ([`write_claim`]).
#[expect(
    clippy::too_many_arguments,
    reason = "each a part of the slot, passed through from one of two fills"
)]
fn fill_slot(
    root: &Path,
    key: &str,
    manifest: &SlotManifest,
    log: Option<&LogSource>,
    out: Option<&OutputArtifact>,
    fixes: &[String],
    diagnostic: Option<&[u8]>,
    ops: SlotIo,
) -> anyhow::Result<Built> {
    use anyhow::Context as _;
    std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let mut temp = TempDir(Some(root.join(temp_name(key))));
    std::fs::create_dir(temp.path())
        .with_context(|| format!("creating {}", temp.path().display()))?;
    let log = match log {
        Some(source) => {
            let path = temp.path().join(LOG);
            match source {
                LogSource::File(from) => (ops.copy)(from, &path)
                    .with_context(|| format!("copying {} to {}", from.display(), path.display()))?,
                LogSource::Bytes(bytes) => std::fs::write(&path, bytes)
                    .with_context(|| format!("writing {}", path.display()))?,
                LogSource::Fd(from) => copy_fd(from, &path)
                    .with_context(|| format!("copying the live log to {}", path.display()))?,
            }
            // The file is opened only to count its lines. Nothing keeps it
            // open.
            let file = std::fs::File::open(&path)
                .with_context(|| format!("opening {}", path.display()))?;
            let lines = hcore::failure_log::count_lines(&file)
                .with_context(|| format!("counting the lines of {}", path.display()))?;
            Some(lines)
        }
        None => None,
    };
    let (moved, out_error) = match out {
        Some(tar) => {
            let to = temp.path().join(OUT);
            match (ops.unpack)(tar, &to)
                .with_context(|| format!("unpacking failure_out into {}", to.display()))
            {
                Ok(()) => (true, None),
                Err(e) if log.is_some() || !fixes.is_empty() => {
                    // A partial unpack is not an `out/`. The slot is kept
                    // without it, for its log or its `fixes.txt` (a material
                    // target has no log on disk, but it can have fixes to
                    // list).
                    match std::fs::remove_dir_all(&to) {
                        Err(e) if e.kind() != io::ErrorKind::NotFound => {
                            return Err(e)
                                .with_context(|| format!("removing a partial {}", to.display()));
                        }
                        _ => {}
                    }
                    (false, Some(e))
                }
                Err(e) => return Err(e),
            }
        }
        None => (false, None),
    };
    let wrote_fixes = !fixes.is_empty();
    if wrote_fixes {
        let path = temp.path().join(FIXES);
        let mut list = fixes.join("\n");
        list.push('\n');
        std::fs::write(&path, list).with_context(|| format!("writing {}", path.display()))?;
    }
    if let Some(bytes) = diagnostic {
        let path = temp.path().join(DIAGNOSTIC);
        std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
    }
    // Written last: a slot without its manifest reads as absent.
    let json = serde_json::to_vec(manifest).context("encoding the failure manifest")?;
    let manifest_path = temp.path().join(MANIFEST);
    std::fs::write(&manifest_path, json)
        .with_context(|| format!("writing {}", manifest_path.display()))?;

    let dest = root.join(key);
    loop {
        // Move the old slot aside first: a directory cannot be renamed over a
        // non-empty one. A reader in between sees no slot, never a mixed one.
        let old = TempDir(Some(root.join(temp_name(key))));
        match std::fs::rename(&dest, old.path()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("moving the old slot {} aside", dest.display()));
            }
        }
        match std::fs::rename(temp.path(), &dest) {
            Ok(()) => break,
            // Another process filled the slot in between (not every run holds
            // the lock file). The last one renamed into place stays.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                ) => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("renaming the slot into {}", dest.display()));
            }
        }
    }
    temp.disarm();
    Ok(Built {
        log: log.map(|lines| (dest.join(LOG), lines)),
        out: moved.then(|| dest.join(OUT)),
        out_error,
        fixes: wrote_fixes.then(|| dest.join(FIXES)),
    })
}

/// Copy all of `from`, a live log's descriptor, into the new file `to`.
/// `std::io::copy` between two files uses `copy_file_range` on Linux, which
/// reflinks where the filesystem can.
fn copy_fd(from: &std::fs::File, to: &Path) -> io::Result<()> {
    use std::io::Seek as _;
    let mut from = from;
    from.seek(io::SeekFrom::Start(0))?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    io::copy(&mut from, &mut to).map(drop)
}

/// The manifest of the slot at `dir`, if it is complete, of a version this
/// heph reads, and for `addr`. Anything else reads as no slot.
pub fn read_manifest(dir: &Path, addr: &Addr) -> Option<SlotManifest> {
    read_any_manifest(dir).filter(|m| m.slot_for.is_target(addr))
}

/// The manifest of the slot at `dir`, if it is complete and of a version this
/// heph reads, whichever address it names. `heph tool gc` uses it for a slot
/// it found by listing.
///
/// A complete slot holds a `log.txt`, an `out/`, a `fixes.txt`, a
/// `diagnostic.json` (a failure before the run keeps only that), or any of
/// them together. A `diagnostic.json` of a version this heph does not read
/// still makes the slot complete, but it reads as no diagnostic
/// ([`hcore::failure_log::read_diagnostic`]). A slot whose manifest says the
/// run wrote nothing ([`SlotManifest::wrote_nothing`]) is complete whichever
/// other files it holds.
pub(crate) fn read_any_manifest(dir: &Path) -> Option<SlotManifest> {
    let bytes = std::fs::read(dir.join(MANIFEST)).ok()?;
    let m = parse_manifest(&bytes)
        .inspect_err(|refused| match refused {
            ManifestRefused::Version(version) => {
                tracing::debug!(dir = %dir.display(), version, "a failure slot's manifest is of another version");
            }
            ManifestRefused::Unreadable(e) => {
                tracing::debug!(dir = %dir.display(), error = %e, "a failure slot's manifest does not parse");
            }
        })
        .ok()?;
    (m.wrote_nothing
        || dir.join(LOG).is_file()
        || dir.join(OUT).is_dir()
        || dir.join(FIXES).is_file()
        || dir.join(DIAGNOSTIC).is_file())
    .then_some(m)
}

/// Why a manifest's bytes are not a manifest this heph reads.
#[derive(Debug)]
enum ManifestRefused {
    /// Its version is not [`MANIFEST_VERSION`]. Only the number was read.
    Version(u32),
    /// Not JSON, no numeric `version`, or a version-2 manifest whose fields
    /// do not parse.
    Unreadable(serde_json::Error),
}

/// The manifest in `bytes`. Its `version` is read first, alone: a manifest
/// of any other version is refused by that number, and only a version-2
/// manifest is parsed in full.
fn parse_manifest(bytes: &[u8]) -> Result<SlotManifest, ManifestRefused> {
    #[derive(serde::Deserialize)]
    struct Versioned {
        version: u32,
    }
    let Versioned { version } =
        serde_json::from_slice(bytes).map_err(ManifestRefused::Unreadable)?;
    if version != MANIFEST_VERSION {
        return Err(ManifestRefused::Version(version));
    }
    serde_json::from_slice(bytes).map_err(ManifestRefused::Unreadable)
}

/// Write a complete slot for `addr` under `root` by hand, as a fill would
/// leave it. For tests outside this module.
#[cfg(test)]
pub(crate) fn write_test_slot(root: &Path, addr: &Addr, failed_at: u64, log: &[u8]) -> PathBuf {
    let dir = root.join(addr_key(addr));
    std::fs::create_dir_all(&dir).expect("mkdir slot");
    std::fs::write(dir.join(LOG), log).expect("write log");
    let m = SlotManifest {
        version: MANIFEST_VERSION,
        slot_for: SlotFor::target(addr),
        hashin: Some("h".into()),
        failed_at,
        fill_id: Some(new_fill_id()),
        packages: Vec::new(),
        provider: None,
        wrote_nothing: false,
    };
    std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json")).expect("manifest");
    dir
}

/// Write a complete slot for the source file at `rel` under `root` by hand,
/// as a failure before the run leaves it: a manifest and `diagnostic.json`.
#[cfg(test)]
pub(crate) fn write_test_file_slot(root: &Path, rel: &str, failed_at: u64) -> PathBuf {
    let dir = root.join(file_key(rel));
    std::fs::create_dir_all(&dir).expect("mkdir slot");
    let fill_id = new_fill_id();
    let rec = hcore::failure::FailureRecord::new(hcore::diagnostic::Diagnostic::new(
        hcore::diagnostic::Stage::Eval,
        "boom",
    ));
    let diag = hcore::failure_log::encode_diagnostic(&rec, Some(&fill_id)).expect("encode");
    std::fs::write(dir.join(DIAGNOSTIC), diag).expect("write diagnostic");
    let m = SlotManifest {
        version: MANIFEST_VERSION,
        slot_for: SlotFor::file(rel),
        hashin: None,
        failed_at,
        fill_id: Some(fill_id),
        packages: Vec::new(),
        provider: None,
        wrote_nothing: false,
    };
    std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json")).expect("manifest");
    dir
}

/// The slot names under `root` (temporaries are not slots), and each source
/// file's slot by its name. Only a manifest's [`SlotFor`] says whether a slot
/// is a file's, never its name, so every slot's manifest is read, once per
/// engine.
fn list_slots(root: &Path) -> (HashSet<String>, HashMap<String, FileSlot>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Default::default();
    };
    let slots: HashSet<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    let files = slots
        .iter()
        .filter_map(|n| {
            // A manifest in the directory of another key is not that
            // slot's.
            let m = read_any_manifest(&root.join(n)).filter(|m| m.slot_for.key() == *n)?;
            Some((n.clone(), file_slot_of(m)?))
        })
        .collect();
    (slots, files)
}

/// What a clear needs of a source file slot's manifest `m`. `None` when it
/// is not a file's, or lists no package: then no target's clear removes the
/// slot, only gc does.
fn file_slot_of(m: SlotManifest) -> Option<FileSlot> {
    let SlotFor::File { path } = m.slot_for else {
        return None;
    };
    (!m.packages.is_empty()).then(|| FileSlot {
        file: path.into(),
        packages: m.packages,
        provider: m.provider,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use hplugin::error::{log_file_artifact, with_failure_artifacts};

    fn addr(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("addr")
    }

    /// The kept files are grouped at the target's package: a directory with
    /// its file count, or a file alone. Groups are sorted and capped. An
    /// empty directory is no group.
    #[test]
    fn kept_groups_at_package_sorted_and_capped() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let pkg = dir.path().join("web");
        for f in [
            "report/a",
            "report/deep/b",
            "report/deep/c",
            "z.txt",
            "a.txt",
        ] {
            let p = pkg.join(f);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(&p, "x").expect("write");
        }
        std::fs::create_dir_all(pkg.join("empty")).expect("mkdir");
        let (groups, more) = kept_groups(dir.path(), "web");
        let named: Vec<_> = groups
            .iter()
            .map(|g| (g.name.as_str(), g.dir, g.files))
            .collect();
        assert_eq!(
            named,
            [
                ("a.txt", false, 1),
                ("report", true, 3),
                ("z.txt", false, 1)
            ]
        );
        assert_eq!(more, 0);

        for i in 0..7 {
            std::fs::write(pkg.join(format!("m{i}")), "x").expect("write");
        }
        let (groups, more) = kept_groups(dir.path(), "web");
        assert_eq!(groups.len(), hcore::events::KEPT_GROUPS_CAP);
        assert_eq!(more, 5);
        assert_eq!(kept_groups(dir.path(), "gone"), (Vec::new(), 0));
    }

    fn manifest_for(a: &Addr) -> SlotManifest {
        SlotManifest {
            version: MANIFEST_VERSION,
            slot_for: SlotFor::target(a),
            hashin: Some("h".into()),
            failed_at: 1,
            fill_id: Some("f".into()),
            packages: Vec::new(),
            provider: None,
            wrote_nothing: false,
        }
    }

    fn oracle(bytes: &[u8], n: usize) -> LogTail {
        let s = String::from_utf8_lossy(bytes);
        let (text, start_line) = hplugin::error::last_n_lines_with_start(&s, n);
        LogTail { text, start_line }
    }

    fn tail_of(bytes: &[u8], n: usize) -> LogTail {
        memory_tail(&LogSource::Bytes(bytes.to_vec()), n).expect("tail")
    }

    #[test]
    fn addr_key_is_injective_and_fs_safe() {
        let long = format!("//p:{}", "x".repeat(300));
        let pairs = [
            ("//p:a", "//p:ab"),
            ("//a/b:c", "//a_b:c"),
            ("//a:bc", "//ab:c"),
            ("//p:a@k=v", "//p:a"),
            ("//p:A", "//p:a"),
            ("//P:a", "//p:a"),
            ("//:a", "//_:a"),
            ("//p:é", "//p:e"),
            (long.as_str(), "//p:x"),
        ];
        for (l, r) in pairs {
            let (Ok(la), Ok(ra)) = (hmodel::htaddr::parse_addr(l), hmodel::htaddr::parse_addr(r))
            else {
                continue;
            };
            assert_ne!(addr_key(&la), addr_key(&ra), "{l} vs {r}");
        }
        for s in [
            "//p:a",
            "//:a",
            "//a/b/c:d",
            "//p:a@k=v",
            "//p:.hidden",
            "//p:..",
            "//p:é",
            long.as_str(),
        ] {
            let Ok(a) = hmodel::htaddr::parse_addr(s) else {
                continue;
            };
            let k = addr_key(&a);
            assert!(k.len() < 255, "{s}: {}", k.len());
            assert!(!k.starts_with('.'), "{s}: {k}");
            assert!(k != "." && k != "..");
            assert!(
                k.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'-'),
                "{s}: {k}"
            );
            assert_eq!(k, addr_key(&a), "stable");
        }
    }

    /// A memory tail whose one line is over the cap keeps its end, from a
    /// char boundary. `€` is 3 bytes and the cut point falls inside one, so
    /// the cut moves to the next char.
    #[test]
    fn memory_tail_cap_at_char_boundary() {
        let cap = hcore::failure::RECORD_CAP;
        let line = "€".repeat(cap / 3 + 100);
        assert_ne!((line.len() - cap) % 3, 0, "the cut falls inside a char");
        let (tail, cut) = capped_tail(LogTail {
            text: line.clone(),
            start_line: 1,
        });
        assert!(cut);
        assert!(tail.text.len() <= cap && tail.text.len() > cap - 3);
        assert!(tail.text.chars().all(|c| c == '€'));
        assert!(line.ends_with(&tail.text));
        assert_eq!(tail.start_line, 1, "no line was dropped");
        // Whole lines are dropped from the front first.
        let lines = format!("{}\n{}", "x".repeat(100), "€".repeat(cap / 3 - 10));
        let (tail, cut) = capped_tail(LogTail {
            text: lines,
            start_line: 1,
        });
        assert!(cut);
        assert!(tail.text.starts_with('€') && tail.text.len() <= cap);
        assert_eq!(tail.start_line, 2);
    }

    #[test]
    fn failure_tail_cases() {
        let cases: [(&str, &[u8]); 9] = [
            ("non-utf8", b"a\n\xff\xfe\nb\n"),
            ("empty", b""),
            ("no trailing newline", b"a\nb\nc"),
            ("fewer than n", b"one\ntwo\n"),
            ("cr only", b"a\rb\rc\r"),
            ("crlf", b"a\r\nb\r\n"),
            ("ansi", b"\x1b[31mred\x1b[0m\nplain\n"),
            ("only newlines", b"\n\n\n\n"),
            ("many", b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n"),
        ];
        for (name, bytes) in cases {
            for n in [0, 1, 3, 10] {
                assert_eq!(tail_of(bytes, n), oracle(bytes, n), "{name}, n={n}");
            }
        }
    }

    #[test]
    fn tail_reads_only_end_of_large_log() {
        // 200k lines: the backward pass must hold the tail, not the log.
        let big: Vec<u8> = (1..=200_000)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        let mut furthest_back = u64::MAX;
        let (cut, window) = hplugin::error::tail_window(
            big.len() as u64,
            &mut |buf: &mut [u8], off: u64| {
                furthest_back = furthest_back.min(off);
                let start = usize::try_from(off).expect("off");
                let k = buf.len().min(big.len() - start);
                buf[..k].copy_from_slice(&big[start..start + k]);
                Ok(k)
            },
            10,
        )
        .expect("window");
        assert!(window.len() < 200, "held {} bytes", window.len());
        assert!(
            big.len() as u64 - furthest_back <= 8 * 1024,
            "read back {furthest_back}"
        );
        assert_eq!(cut + window.len() as u64, big.len() as u64);
        let tail = tail_of(&big, 10);
        assert_eq!(tail, oracle(&big, 10));
        assert_eq!(tail.start_line, 199_991);
    }

    #[test]
    fn slot_without_manifest_is_absent() {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let dir = slots.slot_dir(&a);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join(LOG), "x").expect("log");
        assert_eq!(slots.read(&a), None, "no manifest");
        let mut m = manifest_for(&a);
        m.version = 99;
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json")).expect("m");
        assert_eq!(slots.read(&a), None, "unknown version");
        m = manifest_for(&addr("//p:other"));
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json")).expect("m");
        assert_eq!(slots.read(&a), None, "another address");
        std::fs::write(
            dir.join(MANIFEST),
            serde_json::to_vec(&manifest_for(&a)).expect("j"),
        )
        .expect("m");
        assert_eq!(slots.read(&a), Some(manifest_for(&a)));
    }

    /// A complete slot holding `m` in its own directory, under `root`.
    fn put_slot(root: &Path, m: &SlotManifest) -> PathBuf {
        let dir = root.join(m.slot_for.key());
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join(LOG), "x").expect("log");
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(m).expect("json")).expect("m");
        dir
    }

    /// Both kinds of slot round-trip through their manifest as typed fields,
    /// and a manifest that names its slot any other way (a released heph's
    /// version 1, an `"addr": "file:…"` string) reads as no slot.
    #[test]
    fn slot_manifest_round_trips_both_kinds() {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let t = addr("//p:t@os=linux");
        let target = manifest_for(&t);
        let file = SlotManifest {
            slot_for: SlotFor::file("d/BUILD"),
            hashin: None,
            packages: vec!["d".into()],
            provider: Some("buildfile".into()),
            ..manifest_for(&t)
        };
        for m in [&target, &file] {
            let json = serde_json::to_value(m).expect("json");
            let back: SlotManifest = serde_json::from_value(json).expect("back");
            assert_eq!(&back, m);
        }
        assert_eq!(
            serde_json::to_value(&file.slot_for).expect("json"),
            serde_json::json!({"kind": "file", "path": "d/BUILD"})
        );
        assert_eq!(
            serde_json::to_value(&target.slot_for).expect("json"),
            serde_json::json!({"kind": "target", "package": "p", "name": "t", "args": {"os": "linux"}})
        );
        assert_eq!(target.slot_for.addr(), Some(t.clone()));
        assert_eq!(target.slot_for.key(), addr_key(&t));
        assert_eq!(file.slot_for.key(), file_key("d/BUILD"));

        put_slot(slots.root(), &target);
        put_slot(slots.root(), &file);
        assert_eq!(slots.read(&t), Some(target.clone()));
        assert_eq!(slots.read_file("d/BUILD"), Some(file.clone()));
        assert_eq!(
            slots.read_file_of_package("d").map(|(_, m)| m),
            Some(file.clone())
        );

        // A released heph's version-1 manifest names its slot by an `addr`
        // string: it reads as no slot, and its text is never read.
        let v1 = format!(
            r#"{{"version":1,"addr":"{}","hashin":"h","failed_at":7}}"#,
            t.format()
        );
        std::fs::write(slots.slot_dir(&t).join(MANIFEST), v1).expect("m");
        assert_eq!(slots.read(&t), None, "a version-1 manifest");
        // The version alone decides: a typed field under version 1 is not
        // read.
        let mut v1_typed = serde_json::to_value(&target).expect("json");
        v1_typed["version"] = 1.into();
        std::fs::write(slots.slot_dir(&t).join(MANIFEST), v1_typed.to_string()).expect("m");
        assert_eq!(slots.read(&t), None, "version 1 with `slot_for`");

        let dir = slots.file_slot_dir("d/BUILD");
        let mut old = serde_json::to_value(&file).expect("json");
        let o = old.as_object_mut().expect("object");
        o.remove("slot_for");
        o.insert("addr".into(), "file:d/BUILD".into());
        std::fs::write(dir.join(MANIFEST), old.to_string()).expect("m");
        assert_eq!(slots.read_file("d/BUILD"), None, "an `addr` manifest");
        assert_eq!(slots.read_file_of_package("d"), None);
    }

    /// A manifest's version is read before anything else in it. Another
    /// version is refused by its number whatever its other fields hold, even
    /// a version-1 manifest that is otherwise a valid version-2 one.
    #[test]
    fn manifest_version_is_read_before_the_rest() {
        let t = addr("//p:t");
        let mut valid = serde_json::to_value(manifest_for(&t)).expect("json");
        assert_eq!(
            parse_manifest(valid.to_string().as_bytes()).ok(),
            Some(manifest_for(&t))
        );

        valid["version"] = 1.into();
        let v1 = valid.to_string();
        let refused = [
            (v1.as_str(), 1),
            (
                r#"{"version":1,"addr":"//p:t","hashin":"h","failed_at":7}"#,
                1,
            ),
            (r#"{"version":1,"slot_for":7}"#, 1),
            (r#"{"version":3,"failed_at":"not a number"}"#, 3),
        ];
        for (bytes, version) in refused {
            let got = parse_manifest(bytes.as_bytes());
            assert!(
                matches!(got, Err(ManifestRefused::Version(v)) if v == version),
                "{bytes}: {got:?}"
            );
        }
        for unreadable in [
            r#"{"version":2,"slot_for":7}"#,
            r#"{"version":"2"}"#,
            r#"{"slot_for":{"kind":"file","path":"d"},"failed_at":1}"#,
            "not json",
        ] {
            let got = parse_manifest(unreadable.as_bytes());
            assert!(
                matches!(got, Err(ManifestRefused::Unreadable(_))),
                "{unreadable}: {got:?}"
            );
        }
    }

    /// Only the manifest's typed field says what a slot is for, never its
    /// name or any text. The key of the target `//file:d` reads `file_d-…`
    /// like a file's and its manifest lists a package, but its slot is a
    /// target's. The path of the file `p:t` reads like an address, but its
    /// slot is a file's.
    #[test]
    fn slot_kind_is_the_manifests_not_the_names() {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let t = addr("//file:d");
        let target = SlotManifest {
            packages: vec!["file".into()],
            ..manifest_for(&t)
        };
        assert!(target.slot_for.key().starts_with("file_d-"));
        put_slot(slots.root(), &target);
        let file = SlotManifest {
            slot_for: SlotFor::file("p:t"),
            packages: vec!["p".into()],
            ..manifest_for(&t)
        };
        let file_dir = put_slot(slots.root(), &file);

        let (names, files) = list_slots(slots.root());
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(
            files.keys().collect::<Vec<_>>(),
            [&file_key("p:t")],
            "only the file's slot is a file's"
        );
        assert_eq!(slots.read(&t), Some(target));
        assert_eq!(slots.read(&addr("//p:t")), None);
        assert_eq!(slots.read_file_of_package("file"), None);
        assert_eq!(
            slots.read_file_of_package("p"),
            Some((file_dir, file.clone()))
        );
        assert_eq!(slots.read_file("p:t"), Some(file));
    }

    /// A file's key is readable, filesystem-safe and different for each path.
    /// It is never an address's key, even for an address spelled like the
    /// path.
    #[test]
    fn file_key_is_its_own() {
        let k = file_key("d/BUILD");
        assert!(k.starts_with("file_d_build-"), "{k}");
        assert!(
            k.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'),
            "{k}"
        );
        assert_ne!(k, file_key("d/build"), "case is not folded away");
        assert_ne!(k, file_key("d_BUILD"));
        assert_ne!(k, addr_key(&addr("//d:BUILD")));
        assert_ne!(k, addr_key(&addr("//file:d")));
    }

    /// A manifest with a `hashin` and no `fill_id` reads, and so does one for
    /// a failure before the run, with neither.
    #[test]
    fn slot_manifest_without_hashin_reads() {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let dir = slots.slot_dir(&a);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join(LOG), "x").expect("log");
        let slot_for = r#""slot_for":{"kind":"target","package":"p","name":"a"}"#;
        let old = format!(r#"{{"version":2,{slot_for},"hashin":"h","failed_at":7}}"#);
        std::fs::write(dir.join(MANIFEST), old).expect("m");
        let m = slots.read(&a).expect("a manifest with no fill id reads");
        assert_eq!(
            (m.hashin.as_deref(), m.fill_id, m.failed_at),
            (Some("h"), None, 7)
        );
        let pre_run = format!(r#"{{"version":2,{slot_for},"failed_at":8}}"#);
        std::fs::write(dir.join(MANIFEST), pre_run).expect("m");
        let m = slots.read(&a).expect("a slot with no revision reads");
        assert_eq!((m.hashin, m.failed_at), (None, 8));
    }

    /// A slot filled before the run holds a manifest and `diagnostic.json`
    /// only. It is complete, and does not read as absent.
    #[test]
    fn slot_with_diagnostic_and_no_log_is_complete() {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let dir = slots.slot_dir(&a);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut m = manifest_for(&a);
        m.hashin = None;
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json")).expect("m");
        assert_eq!(slots.read(&a), None, "a manifest alone is no slot");
        let rec = hcore::failure::FailureRecord::new(hcore::diagnostic::Diagnostic::new(
            hcore::diagnostic::Stage::Spec,
            "no such dep",
        ));
        let bytes =
            hcore::failure_log::encode_diagnostic(&rec, m.fill_id.as_deref()).expect("encode");
        std::fs::write(dir.join(DIAGNOSTIC), bytes).expect("diagnostic");
        assert_eq!(slots.read(&a), Some(m));
        let read = hcore::failure_log::read_diagnostic(&dir).expect("the diagnostic reads");
        assert_eq!(read.diagnostic.message, "no such dep");
    }

    /// A run that wrote nothing fills a slot holding only its manifest, which
    /// says so. The slot never reads as absent, even before its
    /// `diagnostic.json` is written, or when none ever is.
    #[tokio::test]
    async fn a_run_that_wrote_nothing_fills_a_slot_that_reads_at_once() {
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let err = anyhow::anyhow!("boom");
        let slot = slots
            .fill_with(
                Fill {
                    addr: &a,
                    hashin: "h",
                    roots: vec![sandbox.path().to_path_buf()],
                    err: &err,
                    lines: 10,
                    material: false,
                    fixes: None,
                    keep_log: true,
                    scrub: Default::default(),
                },
                Some(Some(tempfile::tempfile().expect("an empty live log"))),
                SlotIo::REAL,
            )
            .await;
        assert!(slot.wrote_nothing && slot.log.is_none(), "{slot:?}");
        let dir = slots.slot_dir(&a);
        assert!(!dir.join(LOG).exists(), "no log.txt");
        assert!(!dir.join(DIAGNOSTIC).exists(), "no claim was written");
        let m = slots
            .read(&a)
            .expect("the slot reads with only its manifest");
        assert!(m.wrote_nothing, "{m:?}");
        assert_eq!(m.fill_id, slot.fill_id);
    }

    /// A `diagnostic.json` of a version this heph does not know still makes
    /// the slot complete, and reads as no diagnostic.
    #[test]
    fn diagnostic_json_unknown_version_ignored() {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let dir = slots.slot_dir(&a);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let m = manifest_for(&a);
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json")).expect("m");
        let future = format!(
            r#"{{"version":99,"fill_id":"{}","stage":"def","message":"from the future"}}"#,
            m.fill_id.as_deref().unwrap_or_default()
        );
        std::fs::write(dir.join(DIAGNOSTIC), future).expect("diagnostic");
        assert_eq!(slots.read(&a), Some(m), "the slot is complete");
        assert!(
            hcore::failure_log::read_diagnostic(&dir).is_none(),
            "an unknown version is no diagnostic"
        );
    }

    /// When two processes fill one slot at once, with no lock between them,
    /// every fill lands whole, and nothing is left beside the last one.
    #[test]
    fn fills_of_one_slot_at_once_all_land() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = home.path().join(FAILURES_DIR);
        let a = addr("//p:a");
        let key = addr_key(&a);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..200 {
                        fill_slot(
                            &root,
                            &key,
                            &manifest_for(&a),
                            Some(&LogSource::Bytes(b"log\n".to_vec())),
                            None,
                            &[],
                            None,
                            SlotIo::REAL,
                        )
                        .expect("fill");
                    }
                });
            }
        });
        assert_eq!(
            std::fs::read(root.join(&key).join(LOG)).expect("a whole slot"),
            b"log\n"
        );
        assert_eq!(std::fs::read_dir(&root).expect("ls").count(), 1);
    }

    /// Several processes fill and clear one slot at once, with no lock
    /// between them. A process that takes the slot at any moment, as gc does,
    /// gets a whole one of a single run. No process warns, and nothing is left
    /// over.
    #[test]
    fn fills_and_clears_at_once_leave_a_whole_slot_or_none() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const SEEN: usize = 200;
        let home = tempfile::tempdir().expect("tempdir");
        let root = home.path().join(FAILURES_DIR);
        let a = addr("//p:a");
        let key = addr_key(&a);
        let stop = AtomicBool::new(false);
        // One heph: its own engine's slots, and its own runs of the target.
        let process = |p: usize| {
            let runs = async {
                let slots = FailureSlots::new(home.path());
                for n in 0.. {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let run = format!("{p}-{n}");
                    let log = vec![raw_log(run.as_bytes())];
                    slots
                        .fill(Fill {
                            addr: &a,
                            hashin: &run,
                            roots: vec![],
                            err: &with_failure_artifacts(anyhow::anyhow!("boom"), log),
                            lines: 1,
                            material: false,
                            fixes: Some(hplugin::error::FailureFixes::Written {
                                root: PathBuf::new(),
                                paths: vec![run.clone()],
                                list: None,
                            }),
                            keep_log: true,
                            scrub: Default::default(),
                        })
                        .await;
                    slots.clear(&a, || None).await;
                }
            };
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime")
                .block_on(crate::engine::result::tests::capture_logs(
                    tracing_subscriber::filter::LevelFilter::WARN,
                    runs,
                ))
                .1
        };
        // What each slot taken says it is of: its manifest, log and fixes.
        // Checked once the threads are done, so that a failure stops them.
        let mut seen = Vec::new();
        let warned = std::thread::scope(|s| {
            let processes: Vec<_> = (0..4).map(|p| s.spawn(move || process(p))).collect();
            while seen.len() < SEEN {
                let taken = TempDir(Some(root.join(temp_name("taken"))));
                if std::fs::rename(root.join(&key), taken.path()).is_err() {
                    std::thread::yield_now();
                    continue;
                }
                let text = |name| std::fs::read_to_string(taken.path().join(name)).ok();
                seen.push([
                    read_manifest(taken.path(), &a).and_then(|m| m.hashin),
                    text(LOG),
                    text(FIXES).map(|f| f.trim_end().to_owned()),
                ]);
            }
            stop.store(true, Ordering::Relaxed);
            processes
                .into_iter()
                .map(|p| p.join().expect("a process"))
                .collect::<String>()
        });
        for [manifest, log, fixes] in seen {
            assert!(manifest.is_some(), "a slot half gone: {log:?}, {fixes:?}");
            assert_eq!((&log, &fixes), (&manifest, &manifest));
        }
        assert_eq!(warned, "");
        assert_eq!(std::fs::read_dir(&root).expect("ls").count(), 0);
    }

    #[test]
    fn slot_fill_is_atomic() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = home.path().join(FAILURES_DIR);
        let a = addr("//p:a");
        let key = addr_key(&a);
        fill_slot(
            &root,
            &key,
            &manifest_for(&a),
            Some(&LogSource::Bytes(b"old\n".to_vec())),
            None,
            &[],
            None,
            SlotIo::REAL,
        )
        .expect("first fill");
        let src = home.path().join("src.txt");
        std::fs::write(&src, "new\n").expect("src");
        let err = fill_slot(
            &root,
            &key,
            &manifest_for(&a),
            Some(&LogSource::File(src)),
            None,
            &[],
            None,
            SlotIo {
                copy: |from, to| {
                    // Half a copy, then the disk fills.
                    std::fs::write(to, &std::fs::read(from)?[..2])?;
                    Err(io::Error::other("ENOSPC"))
                },
                ..SlotIo::REAL
            },
        );
        assert!(err.is_err());
        assert_eq!(
            std::fs::read(root.join(&key).join(LOG)).expect("old log"),
            b"old\n"
        );
        let names: Vec<String> = std::fs::read_dir(&root)
            .expect("ls")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [key], "no temporary left behind");
    }

    #[test]
    fn failure_slot_copies_never_moves() {
        let home = tempfile::tempdir().expect("tempdir");
        let src = home.path().join("log.txt");
        std::fs::write(&src, "kept\n").expect("src");
        let a = addr("//p:a");
        let (path, lines) = fill_slot(
            &home.path().join(FAILURES_DIR),
            &addr_key(&a),
            &manifest_for(&a),
            Some(&LogSource::File(src.clone())),
            None,
            &[],
            None,
            SlotIo::REAL,
        )
        .expect("fill")
        .log
        .expect("a log");
        assert_eq!(std::fs::read(&src).expect("source still there"), b"kept\n");
        assert_eq!(std::fs::read(&path).expect("copy"), b"kept\n");
        assert_eq!(lines, 1, "the copy's lines are counted");
    }

    fn raw_log(data: &[u8]) -> OutputArtifact {
        OutputArtifact {
            group: String::new(),
            name: LOG.into(),
            r#type: ArtifactType::Log,
            content: Content::Raw(crate::engine::driver::outputartifact::ContentRaw {
                data: data.to_vec(),
                path: LOG.into(),
                x: false,
            }),
            hashout: String::new(),
        }
    }

    async fn fill_with(
        slots: &FailureSlots,
        sandbox: &Path,
        artifacts: Vec<OutputArtifact>,
    ) -> Option<String> {
        let a = addr("//p:a");
        let err = with_failure_artifacts(anyhow::anyhow!("boom"), artifacts);
        let slot = slots
            .fill(Fill {
                addr: &a,
                hashin: "h",
                roots: vec![sandbox.to_path_buf()],
                err: &err,
                lines: 10,
                material: false,
                fixes: None,
                keep_log: true,
                scrub: Default::default(),
            })
            .await;
        slot.log.map(|l| l.tail().expect("tail").text)
    }

    #[tokio::test]
    async fn failure_artifact_kinds() {
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let outside = tempfile::tempdir().expect("outside");
        let slots = FailureSlots::new(home.path());
        let in_log = sandbox.path().join("log.txt");
        std::fs::write(&in_log, "in sandbox\n").expect("log");
        let empty = sandbox.path().join("empty.txt");
        std::fs::write(&empty, "").expect("empty");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "outside\n").expect("secret");
        let link = sandbox.path().join("link.txt");
        std::os::unix::fs::symlink(&secret, &link).expect("symlink");
        let as_type = |t| {
            let mut a = log_file_artifact(&in_log).expect("artifact");
            a.r#type = t;
            a
        };
        let file = |p: &Path| log_file_artifact(p).expect("artifact");

        let cases: Vec<(&str, Vec<OutputArtifact>, Option<&str>)> = vec![
            ("output", vec![as_type(ArtifactType::Output)], None),
            ("support", vec![as_type(ArtifactType::SupportFile)], None),
            ("empty", vec![], None),
            ("log file", vec![file(&in_log)], Some("in sandbox")),
            // A log of 0 bytes is no log.
            ("zero-byte", vec![file(&empty)], None),
            (
                "missing file",
                vec![file(&sandbox.path().join("gone.txt"))],
                None,
            ),
            ("symlink out of sandbox", vec![file(&link)], None),
            ("raw", vec![raw_log(b"inline\n")], Some("inline")),
            (
                "duplicate log",
                vec![raw_log(b"outer\n"), file(&in_log)],
                Some("outer"),
            ),
        ];
        for (name, artifacts, want) in cases {
            assert_eq!(
                fill_with(&slots, sandbox.path(), artifacts)
                    .await
                    .as_deref(),
                want,
                "{name}"
            );
        }
        assert_eq!(std::fs::read(&secret).expect("untouched"), b"outside\n");
    }

    /// Every fill makes its own id. It is written to the manifest and returned
    /// on the slot, with the copy's line count. An invocation's fill (no
    /// revision) writes no `hashin`.
    #[tokio::test]
    async fn each_fill_mints_its_fill_id() {
        let home = tempfile::tempdir().expect("home");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let mut ids = Vec::new();
        for hashin in ["h", ""] {
            let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![raw_log(b"a\nb\nc")]);
            let slot = slots
                .fill(Fill {
                    addr: &a,
                    hashin,
                    roots: Vec::new(),
                    err: &err,
                    lines: 10,
                    material: false,
                    fixes: None,
                    keep_log: true,
                    scrub: Default::default(),
                })
                .await;
            let m = slots.read(&a).expect("a slot");
            assert_eq!(
                m.fill_id, slot.fill_id,
                "the slot names the manifest's fill"
            );
            assert_eq!(m.hashin.as_deref(), (!hashin.is_empty()).then_some(hashin));
            assert_eq!(slot.log_lines, 3);
            ids.push(slot.fill_id.expect("a fill id"));
        }
        assert_ne!(ids.first(), ids.get(1), "two fills, two ids");
    }

    /// Credential material whose run kept only a log gets no slot: the tail is
    /// read into memory.
    #[tokio::test]
    async fn material_target_keeps_tail_in_memory() {
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let log = sandbox.path().join("log.txt");
        std::fs::write(&log, "producer said\n").expect("log");
        let slots = FailureSlots::new(home.path());
        let a = addr("//auth:fetch");
        let err = with_failure_artifacts(
            anyhow::anyhow!("boom"),
            vec![log_file_artifact(&log).expect("artifact")],
        );
        let slot = slots
            .fill(Fill {
                addr: &a,
                hashin: "h",
                roots: vec![sandbox.path().to_path_buf()],
                err: &err,
                lines: 10,
                material: true,
                fixes: None,
                keep_log: true,
                scrub: Default::default(),
            })
            .await;
        let log = slot.log.expect("a tail");
        assert!(log.path().is_none());
        assert_eq!(log.tail().expect("tail").text, "producer said");
        assert!(!slots.root().exists(), "no slot, not even the directory");
    }

    /// Thousands of claim writes at distinct keys walk at most twice as many
    /// entries of the exclusion map as there were lookups. A walk on every
    /// lookup would be N²/2. Once the writes are done, the next lookup that is
    /// due to prune shrinks the map again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slot_locks_prune_amortized_over_many_claims() {
        const N: usize = 4_000;
        let (engine, _dir) = crate::engine::cache_test_support::test_engine();
        let started = std::time::Instant::now();
        for i in 0..N {
            let mut rec = hcore::failure::FailureRecord::new(hplugin::diagnostic::Diagnostic::new(
                hplugin::diagnostic::Stage::Run,
                "boom",
            ));
            rec.addr = Some(format!("//p:t{i}"));
            write_claim(
                Arc::clone(&engine),
                PendingCounter::default(),
                ClaimWrite {
                    culprit: hplugin::error::Culprit::Target(addr(&format!("//p:t{i}"))),
                    record: Arc::new(rec),
                    fill_id: None,
                    packages: Vec::new(),
                    provider: None,
                },
            );
        }
        engine.failure_slots.writes_drained().await;
        let elapsed = started.elapsed();
        let walked = engine
            .failure_slots
            .slot_locks
            .lock()
            .expect("locks")
            .walked;
        assert!(walked <= 2 * N, "{walked} entries walked for {N} lookups");
        for i in [0, N - 1] {
            let a = addr(&format!("//p:t{i}"));
            assert!(engine.failure_slots.read(&a).is_some(), "{a} landed");
        }
        // Nothing is held here. Lookups at new keys, each released at once,
        // grow the map to its next prune, which drops it below its largest
        // size.
        let len = || {
            engine
                .failure_slots
                .slot_locks
                .lock()
                .expect("locks")
                .map
                .len()
        };
        let mut high = len();
        let shrunk = (0..4 * N + SlotLocks::PRUNE_MIN).any(|i| {
            drop(engine.failure_slots.slot_lock(&format!("again-{i}")));
            let now = len();
            let dropped = now < high;
            high = high.max(now);
            dropped
        });
        assert!(shrunk, "the map never pruned its released exclusions");
        assert!(
            len() <= 1,
            "only the last lookup's entry is left: {}",
            len()
        );
        // The limit is generous: a quadratic walk takes seconds at this size.
        assert!(elapsed < std::time::Duration::from_secs(60), "{elapsed:?}");
    }

    /// A claim write counts as drained only once nothing of it references
    /// its slot's exclusion, spawned or inline. The trap is a spawned write
    /// that takes the exclusion as it registers: an `Arc` left captured in the
    /// future drops after the count is lowered. A wait for the writes to drain
    /// could then return with the exclusion still referenced, and a prune
    /// would keep it. `slot_locks_prune_amortized_over_many_claims` then fails
    /// now and then, with 2 entries left.
    #[tokio::test]
    async fn a_drained_claim_write_references_no_exclusion() {
        let (engine, _dir) = crate::engine::cache_test_support::test_engine();
        for (name, inline) in [("//p:spawned", false), ("//p:inline", true)] {
            let mut rec = hcore::failure::FailureRecord::new(hplugin::diagnostic::Diagnostic::new(
                hplugin::diagnostic::Stage::Run,
                "boom",
            ));
            rec.addr = Some(name.to_owned());
            let claim = ClaimWrite {
                culprit: hplugin::error::Culprit::Target(addr(name)),
                record: Arc::new(rec),
                fill_id: None,
                packages: Vec::new(),
                provider: None,
            };
            let key = claim.key();
            let refs = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
            *engine
                .failure_slots
                .on_write_done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new({
                let engine = Arc::downgrade(&engine);
                let refs = Arc::clone(&refs);
                move || {
                    if let Some(engine) = engine.upgrade() {
                        let n = engine
                            .failure_slots
                            .slot_locks
                            .lock()
                            .expect("locks")
                            .map
                            .get(&key)
                            .map_or(0, Arc::strong_count);
                        refs.store(n, std::sync::atomic::Ordering::Release);
                    }
                }
            }));
            if inline {
                // No runtime on this thread: written inline.
                let engine = Arc::clone(&engine);
                std::thread::spawn(move || write_claim(engine, PendingCounter::default(), claim))
                    .join()
                    .expect("inline write");
            } else {
                write_claim(Arc::clone(&engine), PendingCounter::default(), claim);
            }
            engine.failure_slots.writes_drained().await;
            assert_eq!(
                refs.load(std::sync::atomic::Ordering::Acquire),
                1,
                "{name}: once the write counts as drained, only the map references its exclusion"
            );
        }
    }

    /// A material run's memory tail is scrubbed before it is cut to the
    /// record's cap. The log is one line over the cap, and the cut falls
    /// inside a secret. A cut first would leave the end of the secret at the
    /// start of the tail, where no scrub recognises it.
    #[tokio::test]
    async fn memory_tail_scrubbed_before_the_cut() {
        let secret = "MEMTAIL-SECRET-0123456789-abcdef";
        let suffix = secret.get(secret.len() / 2..).expect("suffix");
        let line = format!(
            "{}{secret}{}",
            "a".repeat(100),
            "b".repeat(hcore::failure::RECORD_CAP - suffix.len())
        );
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let slots = FailureSlots::new(home.path());
        let a = addr("//auth:fetch");
        let err = with_failure_artifacts(
            anyhow::anyhow!("boom"),
            vec![raw_log(format!("{line}\n").as_bytes())],
        );
        let fill = |scrub| Fill {
            addr: &a,
            hashin: "h",
            roots: vec![sandbox.path().to_path_buf()],
            err: &err,
            lines: 10,
            material: true,
            fixes: None,
            keep_log: true,
            scrub,
        };
        // Without a scrub, the cut leaves the suffix, so this log does test
        // the order.
        let raw = slots.fill(fill(Default::default())).await;
        let raw = raw.log.expect("a tail").tail().expect("tail").text.clone();
        assert!(raw.starts_with(suffix), "{:?}", raw.get(..40));

        let scrub = crate::engine::failure_record::Scrub::new([secret.to_owned()]);
        let slot = slots.fill(fill(scrub)).await;
        let log = slot.log.expect("a tail");
        assert!(log.memory_cut(), "the tail was cut");
        let text = &log.tail().expect("tail").text;
        assert!(text.len() <= hcore::failure::RECORD_CAP);
        assert!(!text.contains(suffix), "{:?}", text.get(..40));
    }

    #[tokio::test]
    async fn slot_fill_failure_keeps_target_error() {
        let home = tempfile::tempdir().expect("home");
        // `failures` is a file: no slot can be made under it.
        std::fs::write(home.path().join(FAILURES_DIR), "").expect("block");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let err = with_failure_artifacts(
            anyhow::anyhow!("the target's own error"),
            vec![raw_log(b"why\n")],
        );
        let slot = slots
            .fill(Fill {
                addr: &a,
                hashin: "h",
                roots: vec![sandbox.path().to_path_buf()],
                err: &err,
                lines: 10,
                material: false,
                fixes: None,
                keep_log: true,
                scrub: Default::default(),
            })
            .await;
        let log = slot.log.clone().expect("the tail, in memory");
        assert!(log.path().is_none());
        assert_eq!(log.tail().expect("tail").text, "why");
        let e = err.context(slot);
        assert_eq!(
            hcore::hmemoizer::chain_message(&e),
            "the target's own error"
        );
    }

    /// A sandbox with a packed `failure_out` tar holding
    /// `pkg/report/index.html` and `pkg/report/data/trace.zip`, where the
    /// managed layer packs it. Returns the tar.
    fn stage(sandbox: &Path) -> PathBuf {
        stage_with(sandbox, |_| {})
    }

    /// [`stage`], with more members added by `more`.
    fn stage_with(
        sandbox: &Path,
        more: impl FnOnce(&mut hcore::hartifactcontent::tar::TarPacker),
    ) -> PathBuf {
        let dir = sandbox.join(hdriver_support::driver_managed::COLLECT_ARTIFACTS_DIR);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let tar_path = dir.join(format!(
            "{}h-out.tar",
            hdriver_support::failure_out::FAILURE_OUT_TAR_PREFIX
        ));
        let mut tar = hcore::hartifactcontent::tar::TarPacker::new();
        tar.create_raw(b"<html>".to_vec(), "pkg/report/index.html", false);
        tar.create_raw(b"zip".to_vec(), "pkg/report/data/trace.zip", false);
        more(&mut tar);
        tar.pack(std::fs::File::create(&tar_path).expect("tar"))
            .expect("pack");
        tar_path
    }

    fn out_artifact(tar: &Path) -> OutputArtifact {
        hplugin::error::failure_out_artifact(tar.to_str().expect("utf-8").to_owned(), String::new())
    }

    /// Unpack ops that fail before writing anything.
    const FAIL_UP_FRONT: SlotIo = SlotIo {
        unpack: |_, _| Err(anyhow::anyhow!("EIO")),
        ..SlotIo::REAL
    };

    async fn fill_ops(
        slots: &FailureSlots,
        a: &Addr,
        sandbox: &Path,
        err: &anyhow::Error,
        material: bool,
        ops: SlotIo,
    ) -> FailureSlot {
        slots
            .fill_with(
                Fill {
                    addr: a,
                    hashin: "h",
                    roots: vec![sandbox.to_path_buf()],
                    err,
                    lines: 10,
                    material,
                    fixes: None,
                    keep_log: true,
                    scrub: Default::default(),
                },
                None,
                ops,
            )
            .await
    }

    /// The paths a failed `in_place` run wrote back land in `fixes.txt`,
    /// one per line, and a slot holding only that list is still a slot. A
    /// reason with no paths writes no file and fills no slot.
    #[tokio::test]
    async fn fills_fixes_txt() {
        use hplugin::error::{FailureFixes, FixesNotWritten};
        let home = tempfile::tempdir().expect("home");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let err = anyhow::anyhow!("boom");
        let paths = vec!["p/a.go".to_owned(), "p/sub/b.go".to_owned()];
        let root = std::path::PathBuf::from("/ws");
        let slot = slots
            .fill(Fill {
                addr: &a,
                hashin: "h",
                roots: vec![],
                err: &err,
                lines: 10,
                material: false,
                keep_log: true,
                scrub: Default::default(),
                fixes: Some(FailureFixes::Written {
                    root: root.clone(),
                    paths: paths.clone(),
                    list: None,
                }),
            })
            .await;
        let dir = slots.slot_dir(&a);
        assert_eq!(
            slot.fixes,
            Some(FailureFixes::Written {
                root,
                paths,
                list: Some(dir.join(FIXES)),
            })
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(FIXES)).expect("fixes.txt"),
            "p/a.go\np/sub/b.go\n"
        );
        assert_eq!(
            slots.read(&a).map(|m| m.slot_for),
            Some(SlotFor::target(&a))
        );

        let b = addr("//p:b");
        let slot = slots
            .fill(Fill {
                addr: &b,
                hashin: "h",
                roots: vec![],
                err: &err,
                lines: 10,
                material: false,
                keep_log: true,
                scrub: Default::default(),
                fixes: Some(FailureFixes::NotWritten(FixesNotWritten::Frozen)),
            })
            .await;
        assert_eq!(
            slot.fixes,
            Some(FailureFixes::NotWritten(FixesNotWritten::Frozen))
        );
        assert!(!slots.slot_dir(&b).exists());
    }

    /// A spec `provider` resolved, declared in `file`.
    fn resolved(provider: &str, file: Option<&str>) -> Option<Arc<EngineTargetSpec>> {
        let source = file.map(|f| {
            let call = hcore::diagnostic::Span {
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
            };
            hplugin::provider::SpecSource::checked(Arc::from(f), call).expect("source")
        });
        Some(Arc::new(EngineTargetSpec {
            spec: Arc::new(hplugin::provider::TargetSpec {
                source,
                ..Default::default()
            }),
            meta: None,
            provider: provider.to_owned(),
        }))
    }

    /// A source file slot of `rel` listing `pkgs`, failed in `provider`.
    fn file_slot_of(root: &Path, rel: &str, pkgs: &[&str], provider: Option<&str>) -> PathBuf {
        let dir = write_test_file_slot(root, rel, 1);
        let mut m = read_any_manifest(&dir).expect("manifest");
        m.packages = pkgs.iter().map(|p| (*p).to_owned()).collect();
        m.provider = provider.map(str::to_owned);
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).expect("json"))
            .expect("manifest");
        dir
    }

    /// A source file's slot lists the packages reached through it and the
    /// provider that failed on it. The slot is cleared when that provider
    /// resolves a target of one of them: the package then evaluated, and its
    /// loaded files with it. A target of another package does not clear it,
    /// and a slot listing no package stays. A manifest naming no provider
    /// (which no fill writes) is cleared by any provider's target.
    #[tokio::test]
    async fn clear_takes_the_file_slots_of_the_targets_package() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(FAILURES_DIR);
        let d = file_slot_of(&root, "d/BUILD", &["d"], Some("bf"));
        let defs = file_slot_of(&root, "lib/defs.bzl", &["e", "d"], Some("bf"));
        let none = file_slot_of(&root, "x/BUILD", &[], Some("bf"));
        let old = file_slot_of(&root, "o/BUILD", &["o"], None);
        let slots = FailureSlots::new(home.path());

        slots
            .clear(&addr("//other:t"), || resolved("bf", Some("other/BUILD")))
            .await;
        assert!(d.exists() && defs.exists());
        slots
            .clear(&addr("//d:t"), || resolved("bf", Some("d/BUILD")))
            .await;
        assert!(!d.exists(), "d/BUILD evaluated again");
        assert!(!defs.exists(), "d loads lib/defs.bzl, which evaluated");
        assert!(none.exists(), "a slot naming no package is gc's");
        assert_eq!(slots.read_file("d/BUILD"), None);
        slots
            .clear(&addr("//o:t"), || resolved("other", None))
            .await;
        assert!(!old.exists(), "an older slot names no provider");
    }

    /// When another provider serves a target of `d`, that says nothing about
    /// the file the first one failed on, so its slot stays. The failing
    /// provider's own target there clears it.
    #[tokio::test]
    async fn another_providers_target_keeps_the_file_slot() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(FAILURES_DIR);
        let d = file_slot_of(&root, "d/BUILD", &["d"], Some("a"));
        let slots = FailureSlots::new(home.path());

        slots.clear(&addr("//d:t"), || resolved("b", None)).await;
        assert!(
            d.exists(),
            "provider b resolving //d:t cleared provider a's file"
        );
        slots.clear(&addr("//d:t"), || None).await;
        assert!(d.exists(), "no resolved spec clears no file slot");
        slots
            .clear(&addr("//d:t"), || resolved("a", Some("d/BUILD")))
            .await;
        assert!(!d.exists());
    }

    /// A target declared in the file itself clears its slot, whatever package
    /// the slot lists. An example is a fixed `.bzl` that declares a target.
    #[tokio::test]
    async fn a_target_declared_in_the_file_clears_its_slot() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(FAILURES_DIR);
        let defs = file_slot_of(&root, "lib/defs.bzl", &["e"], Some("bf"));
        let slots = FailureSlots::new(home.path());

        slots
            .clear(&addr("//z:t"), || resolved("other", Some("lib/defs.bzl")))
            .await;
        assert!(!defs.exists(), "a target declared in lib/defs.bzl resolved");
    }

    /// A clear that says the file evaluated finds a file claim registered
    /// before it, even one that has not landed. The clear waits for the claim
    /// and removes its slot, so the write never lands after the clear.
    #[tokio::test]
    async fn clear_finds_a_file_claim_in_flight() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        // `failures/` is listed first, and the claim's exclusion is held here,
        // so the write is in flight when the clear comes.
        slots.clear(&addr("//nothing:t"), || None).await;
        let busy = slots.slot_lock(&file_key("d/BUILD")).lock_owned().await;
        let record = hcore::failure::FailureRecord::new(hcore::diagnostic::Diagnostic::new(
            hcore::diagnostic::Stage::Eval,
            "broken",
        ));
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            ClaimWrite {
                culprit: hplugin::error::Culprit::File(Arc::from("d/BUILD")),
                record: Arc::new(record),
                fill_id: None,
                packages: vec!["d".to_owned()],
                provider: Some("bf".to_owned()),
            },
        );
        assert!(slots.slot_busy(&file_key("d/BUILD")));
        let d = addr("//d:t");
        let clear = slots.clear(&d, || resolved("bf", Some("d/BUILD")));
        drop(busy);
        clear.await;
        slots.writes_drained().await;
        assert_eq!(
            slots.read_file("d/BUILD"),
            None,
            "the write landed after the clear"
        );
        assert!(!slots.slot_busy(&file_key("d/BUILD")));
        Ok(())
    }

    /// A file claim write for `d/BUILD`, as [`write_claim`] gets it.
    fn d_build_claim() -> ClaimWrite {
        ClaimWrite {
            culprit: hplugin::error::Culprit::File(Arc::from("d/BUILD")),
            record: Arc::new(hcore::failure::FailureRecord::new(
                hcore::diagnostic::Diagnostic::new(hcore::diagnostic::Stage::Eval, "broken"),
            )),
            fill_id: None,
            packages: vec!["d".to_owned()],
            provider: Some("bf".to_owned()),
        }
    }

    /// A clear that runs just after a file claim put the file into
    /// `file_slots` already sees the claim as busy. If the count were raised
    /// after the insert, a clear between the two would take the file, find
    /// nothing busy and remove nothing. The write would then land untracked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clear_right_after_a_file_claim_registers_waits_for_it() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        *slots
            .after_file_insert
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
            // A test that went away has nothing to hold.
            if reached_tx.send(()).is_ok() {
                let _: Result<(), _> = go_rx.recv();
            }
        }));
        let writer = tokio::task::spawn_blocking({
            let engine = Arc::clone(&engine);
            move || write_claim(engine, PendingCounter::default(), d_build_claim())
        });
        tokio::task::spawn_blocking(move || reached_rx.recv()).await??;
        let mut clear = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move {
                engine
                    .failure_slots
                    .clear(&addr("//d:t"), || resolved("bf", Some("d/BUILD")))
                    .await;
            }
        });
        // The clear must wait for the claim, which the hook holds. A clear
        // that finishes here has removed nothing.
        let finished_early =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut clear)
                .await
                .is_ok();
        go_tx.send(())?;
        writer.await?;
        if !finished_early {
            clear.await?;
        }
        slots.writes_drained().await;
        assert_eq!(
            slots.read_file("d/BUILD"),
            None,
            "the claim landed after the clear that took its file"
        );
        Ok(())
    }

    /// A target claim write for `addr` with a slot of its own.
    fn target_claim(addr: &Addr) -> ClaimWrite {
        ClaimWrite {
            culprit: hplugin::error::Culprit::Target(addr.clone()),
            record: Arc::new(hcore::failure::FailureRecord::new(
                hcore::diagnostic::Diagnostic::new(hcore::diagnostic::Stage::Parse, "broken"),
            )),
            fill_id: None,
            packages: Vec::new(),
            provider: None,
        }
    }

    /// A clear waits for its own key's claim, not for every claim of the
    /// engine. With another key's claim held in flight, it still finishes once
    /// its own has landed.
    #[tokio::test]
    async fn a_clear_waits_only_for_its_own_keys_claim() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let (a, b) = (addr("//p:a"), addr("//p:b"));
        let busy_a = slots.slot_lock(&addr_key(&a)).lock_owned().await;
        let busy_b = slots.slot_lock(&addr_key(&b)).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            target_claim(&a),
        );
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            target_claim(&b),
        );
        let clear = slots.clear(&a, || None);
        drop(busy_a);
        tokio::time::timeout(std::time::Duration::from_secs(10), clear)
            .await
            .map_err(anyhow::Error::from)
            .context("the clear of //p:a waited for //p:b's claim")?;
        assert_eq!(slots.read(&a), None, "//p:a's claim landed after its clear");
        drop(busy_b);
        slots.writes_drained().await;
        assert!(slots.read(&b).is_some());
        Ok(())
    }

    /// A claim is made while its slot's exclusion is busy. A clear of the slot
    /// then queues on the exclusion before the claim's task has run. The clear
    /// takes the exclusion first, and must still remove the slot after the
    /// claim's write. Otherwise that write would bring the cleared slot back.
    /// The clear waits on the slot's claim count, so the slot stays cleared.
    /// See https://github.com/hephbuild/heph/pull/701.
    #[tokio::test]
    async fn a_clear_queued_before_a_busy_claim_lands_after_it() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let a = addr("//p:a");
        let busy = slots.slot_lock(&addr_key(&a)).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            target_claim(&a),
        );
        let mut clear = std::pin::pin!(slots.clear(&a, || None));
        // Queued on the exclusion before the claim's task ever runs.
        assert!(futures::poll!(clear.as_mut()).is_pending());
        drop(busy);
        tokio::time::timeout(std::time::Duration::from_secs(10), clear)
            .await
            .map_err(anyhow::Error::from)
            .context("the clear never finished")?;
        slots.writes_drained().await;
        assert_eq!(
            slots.read(&a),
            None,
            "the claim's write brought the cleared slot back"
        );
        assert!(!slots.slot_busy(&addr_key(&a)));
        Ok(())
    }

    /// A clear dropped while it waits for a claim forgets nothing, so a later
    /// clear still removes the slot. The slot is a run's, and the claim writes
    /// its diagnostic into it (its `fill_id` is the run's). That write builds
    /// no slot and records nothing, so only what the clear left recorded still
    /// names the slot. A file slot would not test this: a file claim that
    /// lands records its file again, which hides the bug.
    #[tokio::test]
    async fn a_cancelled_clear_keeps_the_slot_it_waited_for() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let a = addr("//p:a");
        let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![raw_log(b"log\n")]);
        let filled = slots
            .fill(Fill {
                addr: &a,
                hashin: "h",
                roots: vec![],
                err: &err,
                lines: 10,
                material: false,
                fixes: None,
                keep_log: true,
                scrub: Default::default(),
            })
            .await;
        let fill_id = filled.fill_id.context("the run filled no slot")?;
        let busy = slots.slot_lock(&addr_key(&a)).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            ClaimWrite {
                fill_id: Some(fill_id),
                ..target_claim(&a)
            },
        );
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            slots.clear(&a, || None),
        )
        .await;
        assert!(cancelled.is_err(), "the clear did not wait for the claim");
        drop(busy);
        slots.writes_drained().await;
        assert!(
            slots.slot_dir(&a).join(DIAGNOSTIC).is_file(),
            "the claim did not write into the run's slot"
        );
        slots.clear(&a, || None).await;
        assert_eq!(slots.read(&a), None, "the cancelled clear lost the slot");
        Ok(())
    }

    /// A file claim whose write fails leaves no `file_slots` entry behind, so
    /// `clear`'s fast path for an empty map works again.
    #[tokio::test]
    async fn a_failed_file_claim_write_forgets_its_file() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        // No slot can be built under a `failures` that is a file.
        if let Some(parent) = slots.root().parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(slots.root(), b"not a directory")?;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim(),
        );
        slots.writes_drained().await;
        assert!(slots.read_file("d/BUILD").is_none());
        assert!(
            slots.lock_file_slots().is_empty(),
            "the failed write left its file behind"
        );
        Ok(())
    }

    /// A file claim of `d/BUILD` reached through `package`.
    fn d_build_claim_of(package: &str) -> ClaimWrite {
        ClaimWrite {
            packages: vec![package.to_owned()],
            ..d_build_claim()
        }
    }

    /// A clear selects a file by the packages of the slot it sees, then waits
    /// for that file's claims. A claim that registers during the wait, reached
    /// through another package, is the slot once it lands. The clear leaves
    /// it, since nothing says that package evaluated.
    #[tokio::test]
    async fn a_clear_rechecks_a_file_claimed_during_its_wait() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let busy = slots.slot_lock(&file_key("d/BUILD")).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("a"),
        );
        // Selected through package `a`, and waiting for the claim.
        let clear = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move {
                engine
                    .failure_slots
                    .clear(&addr("//a:t"), || resolved("bf", Some("a/BUILD")))
                    .await;
            }
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!clear.is_finished(), "the clear did not wait for the claim");
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("b"),
        );
        drop(busy);
        clear.await?;
        slots.writes_drained().await;
        assert_eq!(
            slots.read_file("d/BUILD").map(|m| m.packages),
            Some(vec!["b".to_owned()]),
            "the clear through //a removed the slot //b's claim wrote"
        );
        Ok(())
    }

    /// Two claims of a file write in another order than they registered. The
    /// first registers while the exclusion is held, so it queues only when its
    /// task runs. The second takes the free exclusion at once and writes
    /// first. The slot on disk is then the first claim's (`a`), and
    /// `file_slots` follows it: a target of `a` clears the slot.
    #[tokio::test]
    async fn file_slots_follow_claims_written_out_of_order() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let busy = slots.slot_lock(&file_key("d/BUILD")).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("a"),
        );
        drop(busy);
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("b"),
        );
        slots.writes_drained().await;
        assert_eq!(
            slots.read_file("d/BUILD").map(|m| m.packages),
            Some(vec!["a".to_owned()]),
            "the claims did not write out of order"
        );
        slots
            .clear(&addr("//a:t"), || resolved("bf", Some("a/BUILD")))
            .await;
        assert_eq!(
            slots.read_file("d/BUILD"),
            None,
            "file_slots kept the last registered claim, not the slot on disk"
        );
        Ok(())
    }

    /// There are two claims of a file, reached through `a` and then `b`. The
    /// claim of `a` registers while the exclusion is busy and queues once its
    /// task runs. The claim of `b` takes the free exclusion and writes first,
    /// so the claim of `a` writes last and is the slot.
    ///
    /// A clear through `a` comes before either lands, while `file_slots` holds
    /// the last registration, `b`'s. It must still select the file, by the
    /// registered claim of `a`, wait for both, and remove the slot. Selected
    /// by `file_slots` alone, the file would be skipped, and its slot would
    /// stay after a target of `a` resolved.
    #[tokio::test]
    async fn a_clear_selects_a_file_by_every_registered_claim() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let busy = slots.slot_lock(&file_key("d/BUILD")).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("a"),
        );
        drop(busy);
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("b"),
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            slots.clear(&addr("//a:t"), || resolved("bf", Some("a/BUILD"))),
        )
        .await
        .map_err(anyhow::Error::from)
        .context("the clear never finished")?;
        slots.writes_drained().await;
        assert_eq!(
            slots.read_file("d/BUILD").map(|m| m.packages),
            None,
            "the slot a's claim wrote outlived the clear through //a"
        );
        Ok(())
    }

    /// A file claim whose write fails over an older slot of the file puts back
    /// that slot's entry. The older slot is still on disk, and a target of its
    /// package clears it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_file_claim_write_restores_the_slot_on_disk() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("a"),
        );
        slots.writes_drained().await;
        assert!(slots.read_file("d/BUILD").is_some());
        // No new slot can be built in a read-only `failures/`.
        let perms = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(slots.root(), perms(0o555))?;
        if std::fs::create_dir(slots.root().join(".probe")).is_ok() {
            std::fs::set_permissions(slots.root(), perms(0o755))?;
            eprintln!("skipped: a read-only directory is writable here (root?)");
            return Ok(());
        }
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            d_build_claim_of("b"),
        );
        slots.writes_drained().await;
        std::fs::set_permissions(slots.root(), perms(0o755))?;
        assert_eq!(
            slots.read_file("d/BUILD").map(|m| m.packages),
            Some(vec!["a".to_owned()])
        );
        slots
            .clear(&addr("//a:t"), || resolved("bf", Some("a/BUILD")))
            .await;
        assert_eq!(
            slots.read_file("d/BUILD"),
            None,
            "the failed write left its own registration in file_slots"
        );
        Ok(())
    }

    /// A clear dropped while its removal runs leaves the removal to finish
    /// detached, with the exclusion held until it has. A claim of the slot
    /// that comes after the drop then lands once the removal is done. If it
    /// landed during the removal, the removal could delete it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_clear_dropped_mid_removal_keeps_the_exclusion() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        let a = addr("//p:a");
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            target_claim(&a),
        );
        slots.writes_drained().await;
        assert!(slots.read(&a).is_some());
        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        *slots
            .remove_dir_all
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move |dir| {
            // A test that went away has nothing to hold.
            let _: Result<(), _> = reached_tx.send(());
            let _: Result<(), _> = go_rx.recv();
            let removed = std::fs::remove_dir_all(dir);
            let _: Result<(), _> = done_tx.send(());
            removed
        }));
        let clear = tokio::spawn({
            let engine = Arc::clone(&engine);
            let a = a.clone();
            async move { engine.failure_slots.clear(&a, || None).await }
        });
        tokio::task::spawn_blocking(move || reached_rx.recv()).await??;
        clear.abort();
        assert!(clear.await.is_err_and(|e| e.is_cancelled()));
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            target_claim(&a),
        );
        // The claim must not land here, during the removal.
        let early = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            slots.writes_drained(),
        );
        assert!(early.await.is_err(), "the claim did not wait for the clear");
        go_tx.send(())?;
        tokio::task::spawn_blocking(move || done_rx.recv()).await??;
        slots.writes_drained().await;
        assert!(
            slots.read(&a).is_some(),
            "the dropped clear's removal deleted the claim that came after it"
        );
        Ok(())
    }

    /// A fill waits for a claim of its slot registered before it, even when
    /// the claim has not queued on the exclusion yet: its `try_lock` failed,
    /// and its task has not run. Without the wait, the fill would take the
    /// exclusion first, and the claim's own slot would then replace the
    /// fill's.
    #[tokio::test]
    async fn a_fill_waits_for_a_claim_registered_before_it() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(crate::engine::Engine::new(
            crate::engine::Config::for_tests(root.path()),
        )?);
        let slots = &engine.failure_slots;
        slots.clear(&addr("//nothing:t"), || None).await;
        let a = addr("//p:a");
        let busy = slots.slot_lock(&addr_key(&a)).lock_owned().await;
        write_claim(
            Arc::clone(&engine),
            PendingCounter::default(),
            target_claim(&a),
        );
        let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![raw_log(b"log\n")]);
        let mut fill = std::pin::pin!(slots.fill(Fill {
            addr: &a,
            hashin: "h",
            roots: vec![],
            err: &err,
            lines: 10,
            material: false,
            fixes: None,
            keep_log: true,
            scrub: Default::default(),
        }));
        // Queued on the exclusion before the claim's task ever runs.
        assert!(futures::poll!(fill.as_mut()).is_pending());
        drop(busy);
        let filled = fill.await;
        slots.writes_drained().await;
        let slot = slots.read(&a).context("no slot")?;
        assert_eq!(
            slot.fill_id, filled.fill_id,
            "the claim registered before the fill replaced the fill's slot"
        );
        Ok(())
    }

    /// A slot with an `out/` and no log is a slot, and `clear` removes its
    /// `out/` too. A material target's log stays in memory while its `out/` is
    /// kept.
    #[tokio::test]
    async fn fills_and_reads_a_slot_without_a_log() {
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let staged_tar = stage(sandbox.path());
        let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![out_artifact(&staged_tar)]);
        let slot = fill_ops(&slots, &a, sandbox.path(), &err, false, SlotIo::REAL).await;
        assert!(slot.log.is_none());
        assert!(slot.out_error.is_none(), "{:?}", slot.out_error);
        let dir = slots.slot_dir(&a);
        assert_eq!(slot.out.as_deref(), Some(dir.join(OUT).as_path()));
        assert_eq!(
            std::fs::read(dir.join("out/pkg/report/data/trace.zip")).expect("kept"),
            b"zip"
        );
        assert!(!dir.join(LOG).exists());
        assert!(!staged_tar.exists(), "the owned tar is freed once unpacked");
        assert_eq!(
            slots.read(&a).map(|m| m.slot_for),
            Some(SlotFor::target(&a))
        );
        slots.clear(&a, || None).await;
        assert!(!dir.exists(), "cleared with its out/");
        assert_eq!(slots.read(&a), None);

        let m = addr("//auth:fetch");
        let log = sandbox.path().join("log.txt");
        std::fs::write(&log, "secret-ish\n").expect("log");
        let staged_tar = stage(sandbox.path());
        let err = with_failure_artifacts(
            anyhow::anyhow!("boom"),
            vec![
                out_artifact(&staged_tar),
                log_file_artifact(&log).expect("artifact"),
            ],
        );
        let slot = fill_ops(&slots, &m, sandbox.path(), &err, true, SlotIo::REAL).await;
        let tail = slot.log.expect("a tail");
        assert!(tail.path().is_none(), "material: in memory");
        assert_eq!(tail.tail().expect("tail").text, "secret-ish");
        let dir = slots.slot_dir(&m);
        assert!(dir.join("out/pkg/report/index.html").is_file());
        assert!(!dir.join(LOG).exists(), "a material log never reaches disk");
    }

    /// The tar is read only when it is a regular file inside the sandbox.
    /// Anything else is left where it is, and no slot is made.
    #[tokio::test]
    async fn refuses_a_tar_outside_the_sandbox() {
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let outside = tempfile::tempdir().expect("outside");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let elsewhere = stage(outside.path());
        let link = sandbox.path().join("link");
        std::os::unix::fs::symlink(&elsewhere, &link).expect("symlink");
        for (name, dir) in [
            ("outside", elsewhere.clone()),
            ("the sandbox itself", sandbox.path().to_path_buf()),
            ("symlink out", link),
            ("missing", sandbox.path().join("gone")),
        ] {
            let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![out_artifact(&dir)]);
            let slot = fill_ops(&slots, &a, sandbox.path(), &err, false, SlotIo::REAL).await;
            assert!(slot.out.is_none() && slot.log.is_none(), "{name}");
            assert_eq!(slots.read(&a), None, "{name}");
        }
        assert!(elsewhere.is_file(), "a refused tar is never removed");
        assert!(sandbox.path().is_dir());
    }

    /// A failed unpack of `out/`, or no slot at all, never hides the target's
    /// error, and the log slot is kept where it can be. The owned tar is freed
    /// either way.
    #[tokio::test]
    async fn failed_output_copy_keeps_the_failure() {
        // The unpack fails with `out/` partly written.
        let fail_half_way = SlotIo {
            unpack: |tar, to| {
                (SlotIo::REAL.unpack)(tar, to)?;
                assert!(to.join("pkg/report/index.html").is_file());
                Err(anyhow::anyhow!("ENOSPC"))
            },
            ..SlotIo::REAL
        };
        for (name, ops) in [("up front", FAIL_UP_FRONT), ("half way", fail_half_way)] {
            let home = tempfile::tempdir().expect("home");
            let sandbox = tempfile::tempdir().expect("sandbox");
            let slots = FailureSlots::new(home.path());
            let a = addr("//p:a");
            let staged_tar = stage(sandbox.path());
            let err = with_failure_artifacts(
                anyhow::anyhow!("the target's own error"),
                vec![out_artifact(&staged_tar), raw_log(b"why\n")],
            );
            let slot = fill_ops(&slots, &a, sandbox.path(), &err, false, ops).await;
            assert!(slot.out.is_none(), "{name}");
            assert!(slot.out_error.is_some(), "{name}");
            let log = slot.log.clone().expect("the log");
            assert!(log.path().is_some(), "{name}: the log slot is kept");
            assert_eq!(log.tail().expect("tail").text, "why", "{name}");
            let dir = slots.slot_dir(&a);
            assert!(!dir.join(OUT).exists(), "{name}: no partial out/");
            assert!(!staged_tar.exists(), "{name}: the owned tar is freed");
            assert!(slots.read(&a).is_some(), "{name}");
            let e = err.context(slot);
            assert_eq!(
                hcore::hmemoizer::chain_message(&e),
                "the target's own error",
                "{name}"
            );

            // With nothing but `out/` to keep there is no slot, and the error
            // still surfaces.
            let b = addr("//p:b");
            let staged_tar = stage(sandbox.path());
            let err = with_failure_artifacts(
                anyhow::anyhow!("the target's own error"),
                vec![out_artifact(&staged_tar)],
            );
            let slot = fill_ops(&slots, &b, sandbox.path(), &err, false, ops).await;
            assert!(slot.out.is_none() && slot.log.is_none(), "{name}");
            assert!(slot.out_error.is_some(), "{name}");
            assert_eq!(slots.read(&b), None, "{name}");
            let names: Vec<String> = std::fs::read_dir(slots.root())
                .expect("ls")
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, [addr_key(&a)], "{name}: no temporary left behind");
        }
    }

    /// A material target's run has no log on disk. When it wrote fixes and
    /// unpacking `out/` fails, the slot is kept without `out/`, for its
    /// `fixes.txt`.
    #[tokio::test]
    async fn failed_unpack_keeps_a_no_log_slots_fixes() {
        use hplugin::error::FailureFixes;
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let slots = FailureSlots::new(home.path());
        let a = addr("//auth:fetch");
        let staged_tar = stage(sandbox.path());
        let log = sandbox.path().join("log.txt");
        std::fs::write(&log, "secret-ish\n").expect("log");
        let err = with_failure_artifacts(
            anyhow::anyhow!("boom"),
            vec![
                out_artifact(&staged_tar),
                log_file_artifact(&log).expect("artifact"),
            ],
        );
        let paths = vec!["auth/a.go".to_owned()];
        let slot = slots
            .fill_with(
                Fill {
                    addr: &a,
                    hashin: "h",
                    roots: vec![sandbox.path().to_path_buf()],
                    err: &err,
                    lines: 10,
                    material: true,
                    keep_log: true,
                    scrub: Default::default(),
                    fixes: Some(FailureFixes::Written {
                        root: sandbox.path().to_path_buf(),
                        paths: paths.clone(),
                        list: None,
                    }),
                },
                None,
                FAIL_UP_FRONT,
            )
            .await;
        let dir = slots.slot_dir(&a);
        assert!(slot.out.is_none());
        assert!(slot.out_error.is_some());
        assert!(
            slot.log.expect("a tail").path().is_none(),
            "material: in memory"
        );
        assert_eq!(
            slot.fixes,
            Some(FailureFixes::Written {
                root: sandbox.path().to_path_buf(),
                paths,
                list: Some(dir.join(FIXES)),
            })
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(FIXES)).expect("fixes.txt"),
            "auth/a.go\n"
        );
        assert!(!dir.join(OUT).exists(), "no partial out/");
        assert!(!dir.join(LOG).exists(), "a material log never reaches disk");
        assert_eq!(
            slots.read(&a).map(|m| m.slot_for),
            Some(SlotFor::target(&a))
        );
    }

    /// The tar's files are unpacked, and a link member is not. The owned tar
    /// is freed, and a borrowed one is left alone.
    #[tokio::test]
    async fn failure_out_unpacks_and_frees_the_owned_tar() {
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let links = tempfile::tempdir().expect("links");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let link = links.path().join("latest.html");
        std::os::unix::fs::symlink("index.html", &link).expect("symlink");
        let staged_tar = stage_with(sandbox.path(), |tar| {
            tar.create_file(link.to_str().expect("utf-8"), "pkg/report/latest.html");
        });
        let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![out_artifact(&staged_tar)]);
        let slot = fill_ops(&slots, &a, sandbox.path(), &err, false, SlotIo::REAL).await;
        let out = slot.out.expect("unpacked");
        assert!(slot.out_error.is_none(), "{:?}", slot.out_error);
        assert_eq!(
            std::fs::read(out.join("pkg/report/index.html")).expect("index"),
            b"<html>"
        );
        assert_eq!(
            std::fs::read(out.join("pkg/report/data/trace.zip")).expect("trace"),
            b"zip"
        );
        assert!(
            std::fs::symlink_metadata(out.join("pkg/report/latest.html")).is_err(),
            "a link member is never unpacked"
        );
        assert!(!staged_tar.exists(), "the owned tar is freed");

        let staged_tar = stage(sandbox.path());
        let mut borrowed = out_artifact(&staged_tar);
        if let Content::TarPath(t) = &mut borrowed.content {
            t.owned = false;
        }
        let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![borrowed]);
        let slot = fill_ops(&slots, &a, sandbox.path(), &err, false, SlotIo::REAL).await;
        assert!(slot.out.is_some());
        assert!(
            staged_tar.is_file(),
            "a borrowed tar is the driver's to remove"
        );
    }

    /// A raw tar header for `name`, written byte for byte. The `tar` crate's
    /// builder refuses a `..` component, which this test needs.
    fn raw_header(name: &str, kind: tar::EntryType, size: u64, link: &str) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        let gnu = h.as_gnu_mut().expect("gnu header");
        for (slot, b) in gnu.name.iter_mut().zip(name.bytes()) {
            *slot = b;
        }
        for (slot, b) in gnu.linkname.iter_mut().zip(link.bytes()) {
            *slot = b;
        }
        h.set_entry_type(kind);
        h.set_size(size);
        h.set_mode(0o644);
        h.set_cksum();
        h
    }

    /// Every path under `dir`, links not followed, relative to `dir`, with
    /// whether it is a link.
    fn tree(dir: &Path) -> Vec<(PathBuf, bool)> {
        let mut found = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).expect("ls") {
                let p = e.expect("entry").path();
                let ft = std::fs::symlink_metadata(&p).expect("lstat").file_type();
                if ft.is_dir() {
                    todo.push(p.clone());
                }
                let rel = p.strip_prefix(dir).expect("under dir").to_path_buf();
                found.push((rel, ft.is_symlink()));
            }
        }
        found.sort();
        found
    }

    /// The real fill unpacks a hostile `failure_out` tar, which the managed
    /// layer never packs: a `../` member, a link to `../../..` and a file
    /// written through that link. Nothing lands outside `out/`, and no link is
    /// created.
    #[tokio::test]
    async fn failure_out_never_writes_outside_out() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let sandbox = root.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).expect("sandbox");
        let slots = FailureSlots::new(&home);
        let a = addr("//p:a");
        let tar_path = stage_with(&sandbox, |_| {});
        let mut b = tar::Builder::new(std::fs::File::create(&tar_path).expect("tar"));
        for (name, kind, data, link) in [
            ("ok.txt", tar::EntryType::Regular, &b"ok"[..], ""),
            (
                "../escape.txt",
                tar::EntryType::Regular,
                &b"escaped"[..],
                "",
            ),
            ("l", tar::EntryType::Symlink, &b""[..], "../../.."),
            ("l/x.txt", tar::EntryType::Regular, &b"through"[..], ""),
        ] {
            let h = raw_header(name, kind, data.len() as u64, link);
            b.append(&h, data).expect("append");
        }
        b.finish().expect("finish");
        drop(b);

        let err = with_failure_artifacts(anyhow::anyhow!("boom"), vec![out_artifact(&tar_path)]);
        let slot = fill_ops(&slots, &a, &sandbox, &err, false, SlotIo::REAL).await;
        let out = slot.out.expect("unpacked");
        assert!(slot.out_error.is_none(), "{:?}", slot.out_error);
        assert_eq!(
            tree(&out),
            [
                (PathBuf::from("l"), false),
                (PathBuf::from("l/x.txt"), false),
                (PathBuf::from("ok.txt"), false),
            ],
            "the files, `l` a plain directory, nothing else"
        );
        let out_rel = out.strip_prefix(root.path()).expect("out under root");
        let strays: Vec<_> = tree(root.path())
            .into_iter()
            .filter(|(p, link)| {
                *link
                    || (!p.starts_with(out_rel)
                        && matches!(
                            p.file_name().and_then(|n| n.to_str()),
                            Some("escape.txt" | "x.txt")
                        ))
            })
            .collect();
        assert!(strays.is_empty(), "written outside out/: {strays:?}");
    }

    /// The `.tmp-` directories under the slots root.
    fn temp_dirs(root: &Path) -> Vec<String> {
        std::fs::read_dir(root)
            .expect("ls")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(TEMP_PREFIX))
            .collect()
    }

    /// A fill is dropped when its request is cancelled while the blocking job
    /// unpacks `out/` into the slot. It leaves no `.tmp-` directory behind.
    /// The job is detached, not killed: it runs to the end on its own and
    /// renames the slot into place.
    #[tokio::test]
    async fn cancel_mid_fill_leaves_no_tmp_dir() {
        use std::sync::{Condvar, Mutex, PoisonError};
        // `SlotIo` holds plain fns, so the gate is a static; only this test
        // uses it.
        static ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
        static RELEASE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
        let gated = SlotIo {
            unpack: |tar, to| {
                ENTERED.notify_one();
                let (lock, cvar) = &RELEASE;
                let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
                while !*released {
                    released = cvar.wait(released).unwrap_or_else(PoisonError::into_inner);
                }
                drop(released);
                (SlotIo::REAL.unpack)(tar, to)
            },
            ..SlotIo::REAL
        };
        let home = tempfile::tempdir().expect("home");
        let sandbox = tempfile::tempdir().expect("sandbox");
        let slots = FailureSlots::new(home.path());
        let a = addr("//p:a");
        let staged_tar = stage(sandbox.path());
        let err = with_failure_artifacts(
            anyhow::anyhow!("boom"),
            vec![out_artifact(&staged_tar), raw_log(b"why\n")],
        );
        tokio::select! {
            _ = fill_ops(&slots, &a, sandbox.path(), &err, false, gated) => {
                panic!("the fill finished past a closed gate");
            }
            () = ENTERED.notified() => {}
        }
        // The fill's future is gone, and its job waits in the unpack of
        // `out/`.
        assert_eq!(
            temp_dirs(slots.root()).len(),
            1,
            "the job is mid-fill, its temporary in place"
        );

        {
            let (lock, cvar) = &RELEASE;
            *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
            cvar.notify_all();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while slots.read(&a).is_none() || !temp_dirs(slots.root()).is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the detached fill never finished: {:?}",
                temp_dirs(slots.root())
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let dir = slots.slot_dir(&a);
        assert!(dir.join("out/pkg/report/index.html").is_file());
        assert_eq!(std::fs::read(dir.join(LOG)).expect("log"), b"why\n");
        assert!(temp_dirs(slots.root()).is_empty(), "no `.tmp-` left behind");
    }
}
