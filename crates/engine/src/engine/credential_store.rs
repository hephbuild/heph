//! Where acquired material lives, and for how long.
//!
//! Two tiers, both keyed on a *resolution key* rather than on the address alone:
//!
//! - **Per process**, so two hundred consumers of one credential cause one
//!   acquisition. This matters: an `exec` source shelling out to a vendor CLI
//!   costs the better part of a second.
//! - **Across processes**, under `<home>/auth/` at mode `0700` with entries at
//!   `0600`, so signing in once a day means signing in once a day. This is what
//!   a cloud CLI's own session cache already is — heph is not inventing a mechanism, only
//!   owning one.
//!
//! No daemon. Same reasoning as the local build cache: a disk store plus the
//! vendor CLIs' own caches already deliver the property people want.
//!
//! A credential declaring `persist = False` never reaches the disk tier, in
//! either direction: its material, and what is derived from it
//! (`Acquired::memory_only`), is neither written here nor read from here, so
//! each process acquires it again. The caller decides that; this store only
//! sees the `put`s it is handed. The root carries a `CACHEDIR.TAG` for the
//! backup tools that honour one, and on macOS is excluded from Time Machine
//! ([`exclude_from_backup`]). See "What is on disk" in `docs/CREDENTIALS.md`.
//!
//! # Two rules about what is written
//!
//! **Material with no expiry is never written to disk.** A one-hour session token
//! cached for an hour is a convenience; a long-lived API token written to
//! `<home>/auth/` is a durable secret at rest that nothing will ever clean up.
//! The rule falls out anyway from a separate fact — material with no expiry has no
//! defined cache lifetime — and the two reasons agree.
//!
//! **The key covers the chosen source and the identity that acquired it**, not
//! just the address. Two sources of one credential yield different material, and
//! a derived credential minted under one root identity must not be served to a
//! run holding another.

use anyhow::Context as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// On-disk entry version. Bumping it orphans old entries rather than
/// misreading them: [`get`](CredentialStore::get) serves only this format,
/// and the next `put` under the key replaces the old entry.
///
/// 2: an entry records `derived_from`. A format-1 entry does not, so serving
/// it would serve material derived under a credential since forgotten.
const STORE_FORMAT: u32 = 2;

/// The version folded into every [`resolution_key`]. Held apart from
/// [`STORE_FORMAT`] so that a change to what an entry records does not move
/// every key (`credential_keys_golden.rs` pins them): a moved key is a
/// forced re-acquire, and a format bump already forces one by refusing the
/// old entries.
///
/// The key names the entry's file, so an entry under another format's key is
/// never found.
///
/// 2: what a key says of the credential's inputs is made of the records of the
/// `k4` cache key.
const KEY_FORMAT: u32 = 2;

/// Material and its skew margin are the presenter seam's types: a presenter
/// plugin reads the same `Material` the store writes.
pub use hplugin::credential::{Material, SKEW_MARGIN};

/// A hit on the disk tier.
///
/// Carries the entry's **own** acquisition time, not the read time: the skew
/// margin is a fraction of the material's lifetime, so substituting "now" would
/// silently shrink it for exactly the entries that have been on disk longest.
#[derive(Debug)]
pub struct Hit {
    pub material: Material,
    /// The winning source's label, for `heph auth explain`.
    pub source: String,
    pub acquired_at: SystemTime,
    /// The entry's `derived_from`, as it was written.
    pub derived_from: Vec<String>,
}

/// A credential's entry as it sits on disk.
#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    format: u32,
    /// The address, for `heph auth status` and for a human reading the directory.
    addr: String,
    /// Which source produced this, for `heph auth explain`.
    source: String,
    /// Unix seconds.
    acquired_at: u64,
    material: Material,
    /// The addresses of every credential this material was derived under,
    /// transitively, sorted: what [`CredentialStore::forget`] drops it with.
    /// Defaulted only so `forget` still reads an older entry's `addr`; `get`
    /// never serves one (see [`STORE_FORMAT`]).
    #[serde(default)]
    derived_from: Vec<String>,
}

/// What [`CredentialStore::forget`] removed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Forgotten {
    /// Entries recorded under the credential's own address.
    pub entries: usize,
    /// Entries of other credentials derived under it, directly or through
    /// another, counted by address, in address order.
    pub derived: std::collections::BTreeMap<String, usize>,
}

/// The resolution key an entry is stored under.
///
/// Covers the address, the chosen source's configuration, and the keys of every
/// credential that source itself needed. That last part is what stops a derived
/// credential minted under one root identity from being served to a run holding
/// another — the failure it prevents is a build silently acting as the wrong
/// principal, which no amount of later auditing recovers from.
pub fn resolution_key(addr: &str, source_config: &str, parents: &[String]) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = xxhash_rust::xxh3::Xxh3Default::new();
    KEY_FORMAT.hash(&mut h);
    addr.hash(&mut h);
    source_config.hash(&mut h);
    for p in parents {
        p.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// `<home>/auth`, the root of the on-disk tier.
pub fn store_root(home: &Path) -> PathBuf {
    home.join("auth")
}

/// The store's stamp: [`store_root`]'s modification time, which every write
/// and removal of an entry moves (entries are replaced, never rewritten in
/// place). `None` when it does not exist. A remembered failure holds until it
/// moves, as `heph auth login` moves it (D37).
pub(crate) fn store_stamp(home: &Path) -> Option<SystemTime> {
    std::fs::metadata(store_root(home))
        .and_then(|m| m.modified())
        .ok()
}

/// The disk tier.
///
/// A plain directory of `0600` JSON files under a `0700` directory. Deliberately
/// **not** a keychain: there is no consent dialog to block an unattended agent, no
/// dependency on a session bus a CI container does not have, and no re-prompt
/// every time a locally built binary changes its code signature. It is also what
/// the major cloud CLIs all do — and it is the choice that removes a
/// per-platform divergence rather than creating one.
pub struct CredentialStore {
    root: PathBuf,
}

impl CredentialStore {
    pub fn new(home: &Path) -> Self {
        Self {
            root: store_root(home),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn entry_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.json"))
    }

    /// Where a key's **durable** files live: a producer target's outputs, for
    /// material that carries an expiry and may therefore be reused across
    /// processes.
    pub fn files_dir(&self, key: &str) -> PathBuf {
        self.root.join("files").join(key)
    }

    /// Where a key's files live until it is known whether they may be kept.
    ///
    /// Named by pid, and swept of dead pids by the next `heph` that touches the
    /// store — the same shape the scratch audit directories use. That is what
    /// lets unbounded producer material exist at all without breaking the
    /// no-expiry rule: the rule is against a durable secret at rest that nothing
    /// will ever clean up, and this has a defined end.
    pub fn staged_files_dir(&self, key: &str) -> PathBuf {
        self.root
            .join("files")
            .join("live")
            .join(std::process::id().to_string())
            .join(key)
    }

    /// Remove staged files belonging to processes that are gone.
    ///
    /// Best-effort and cheap: one `read_dir` plus a `kill(pid, 0)` per entry,
    /// run once per process on the first staging.
    pub fn sweep_dead_staged(&self) {
        let live = self.root.join("files").join("live");
        let Ok(entries) = std::fs::read_dir(&live) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(pid) = name.to_string_lossy().parse::<i32>() else {
                continue;
            };
            if pid == std::process::id() as i32 {
                continue;
            }
            if !hproc::pid_alive(pid) {
                drop(std::fs::remove_dir_all(entry.path()));
            }
        }
    }

    /// Move a key's staged files into their durable home.
    ///
    /// Called only once the material is known to carry an expiry — which is the
    /// point at which it is allowed to outlive this process.
    pub fn promote_staged(&self, key: &str) -> anyhow::Result<PathBuf> {
        self.ensure_root()?;
        let from = self.staged_files_dir(key);
        let to = self.files_dir(key);
        drop(std::fs::remove_dir_all(&to));
        if let Some(parent) = to.parent() {
            ensure_private_dir(parent)?;
        }
        std::fs::rename(&from, &to)
            .with_context(|| format!("promote {} to {}", from.display(), to.display()))?;
        Ok(to)
    }

    /// Create the store root at `0700`, tightening it if it already exists with
    /// looser permissions.
    ///
    /// Tightening rather than trusting: a directory created by an older heph, or
    /// by a `mkdir -p` in someone's setup script, would otherwise be world-readable
    /// and nothing would ever say so.
    ///
    /// It also carries a `CACHEDIR.TAG` ([`write_cachedir_tag`]), on every
    /// OS, which borg, restic and GNU tar's `--exclude-caches` skip; and on
    /// macOS it is marked so Time Machine, which ignores the tag, skips it
    /// ([`exclude_from_backup`]). Both on every call: a root an older heph
    /// made is marked the first time this one writes to it.
    ///
    /// Both go through one descriptor of the root, opened without following
    /// a link: a root that is a link is used, but not marked.
    pub fn ensure_root(&self) -> anyhow::Result<()> {
        ensure_private_dir(&self.root)?;
        match rustix::fs::open(
            &self.root,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => {
                write_cachedir_tag(&fd, &self.root);
                exclude_from_backup(&fd, &self.root);
            }
            Err(e) => tracing::warn!(
                dir = %self.root.display(),
                error = %e,
                "could not open the credential store to exclude it from backups"
            ),
        }
        Ok(())
    }

    /// Read a cached entry, if one exists and is still usable.
    ///
    /// A malformed or unreadable entry is treated as absent, not as an error: the
    /// worst case is one extra acquisition, and failing a build because a cache
    /// file got truncated would be a poor trade.
    pub fn get(&self, key: &str, now: SystemTime) -> Option<Hit> {
        let path = self.entry_path(key);
        let entry = read_entry(&path)?;
        // Past what a `SystemTime` holds is a malformed entry (R-I15).
        let acquired_at = UNIX_EPOCH.checked_add(Duration::from_secs(entry.acquired_at))?;
        // An entry with no expiry should not be here at all (see `put`), but if
        // one is — an older heph, a hand-written file — do not honour it: the rule
        // is that unbounded material is not trusted across processes.
        if entry.material.expires_at.is_none() {
            drop(std::fs::remove_file(&path));
            return None;
        }
        if !entry.material.usable_at(now, acquired_at) {
            drop(std::fs::remove_file(&path));
            // The entry's files go with it: they are the same material, and
            // leaving them is exactly the durable-secret-at-rest this store's
            // rules are written against.
            drop(std::fs::remove_dir_all(self.files_dir(key)));
            return None;
        }
        Some(Hit {
            material: entry.material,
            source: entry.source,
            acquired_at,
            derived_from: entry.derived_from,
        })
    }

    /// Whether any entry recorded under `addr`, under whichever key, is
    /// usable at `now`, as [`get`](Self::get) would judge it. Removes
    /// nothing. For `heph auth status` and `explain`, which say the store
    /// holds a credential's material when they cannot compute the key a run
    /// would read it under; never for choosing an entry to serve.
    pub fn holds_usable(&self, addr: &str, now: SystemTime) -> bool {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return false;
        };
        entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| read_entry(&p))
            .any(|e| {
                e.addr == addr
                    && e.material.expires_at.is_some()
                    && UNIX_EPOCH
                        .checked_add(Duration::from_secs(e.acquired_at))
                        .is_some_and(|at| e.material.usable_at(now, at))
            })
    }

    /// Read an entry only while it is before its **own** refresh point (R-D5):
    /// what a refresher takes instead of running the source, when another
    /// process or run already refreshed. An entry past its point is a miss
    /// here, though [`get`](Self::get) may still serve it to a first fetch:
    /// taking it would only re-arm the timer at once.
    pub fn get_fresher(&self, key: &str, now: SystemTime) -> Option<Hit> {
        let hit = self.get(key, now)?;
        let point =
            crate::engine::credential_refresh::refresh_point(&hit.material, hit.acquired_at)?;
        (now < point).then_some(hit)
    }

    /// The stamp of one key's entry: its file's modification time, which a
    /// `put` or a removal of **that** entry moves and no other entry's write
    /// does. `None` when there is no entry. A failed refresh remembered on a
    /// credential is held until this moves (R-I7).
    pub fn entry_stamp(&self, key: &str) -> Option<SystemTime> {
        std::fs::metadata(self.entry_path(key))
            .and_then(|m| m.modified())
            .ok()
    }

    /// Write an entry, if it may be written at all.
    ///
    /// Returns whether it was persisted, so a caller can say so in
    /// `heph auth explain` rather than leaving "why is this re-acquired every
    /// time?" unanswerable.
    ///
    /// An entry already holding identical material from the same source keeps
    /// the earlier of the two acquisition times, and is not rewritten when that
    /// is its own (R-D5): the same token re-published must neither look newer
    /// than it is, which would move its refresh point later, nor move the
    /// entry's stamp. A changed `derived_from` is written, under the earlier
    /// time: forgetting follows what the material was last derived under.
    ///
    /// `derived_from` is the addresses of every credential the material was
    /// derived under, transitively, sorted and without duplicates.
    pub fn put(
        &self,
        key: &str,
        addr: &str,
        source: &str,
        derived_from: &[String],
        material: &Material,
        acquired_at: SystemTime,
    ) -> anyhow::Result<bool> {
        if material.expires_at.is_none() {
            return Ok(false);
        }
        self.ensure_root()?;
        let path = self.entry_path(key);
        let mut acquired_at = unix_secs(acquired_at);
        // The same material from the same source keeps the earlier time; the
        // entry is rewritten only when that, or what it was derived under,
        // moves.
        if let Some(old) = read_entry(&path).filter(|old| {
            old.addr == addr && old.source == source && same_material(&old.material, material)
        }) {
            if old.acquired_at <= acquired_at && old.derived_from == derived_from {
                return Ok(true);
            }
            acquired_at = acquired_at.min(old.acquired_at);
        }
        let entry = Entry {
            format: STORE_FORMAT,
            addr: addr.to_string(),
            source: source.to_string(),
            acquired_at,
            material: material.clone(),
            derived_from: derived_from.to_vec(),
        };
        let body = serde_json::to_vec(&entry).context("serialize credential entry")?;
        write_private_file(&path, &body)?;
        Ok(true)
    }

    /// Drop every cached entry for one credential, under any source or parent
    /// identity. `heph auth login --force`, so the next build acquires from the
    /// session it just signed in to rather than serving what the old one minted,
    /// and `heph auth logout <addr>`. Returns what it removed.
    ///
    /// By the `addr` each entry records, because the key is a digest that also
    /// covers the source and the parents, and every one of those is stale.
    /// Material derived *under* this credential (another credential whose
    /// source, or whose source's producer target, consumed it, directly or
    /// through another) goes too, by the `derived_from` its entry records: it
    /// was minted from what is being forgotten. One pass, since `derived_from`
    /// is already transitive.
    pub fn forget(&self, addr: &str) -> anyhow::Result<Forgotten> {
        let mut forgotten = Forgotten::default();
        let entries = match std::fs::read_dir(&self.root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(forgotten),
            Err(e) => return Err(e).with_context(|| format!("list {}", self.root.display())),
        };
        for entry in entries {
            let path = entry
                .with_context(|| format!("list {}", self.root.display()))?
                .path();
            let Some(key) = path
                .extension()
                .is_some_and(|x| x == "json")
                .then(|| path.file_stem().and_then(|s| s.to_str()))
                .flatten()
            else {
                continue;
            };
            // Unreadable or foreign: `get` would not serve it either.
            let Some(e) = std::fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<Entry>(&raw).ok())
            else {
                continue;
            };
            let own = e.addr == addr;
            if !own && !e.derived_from.iter().any(|p| p == addr) {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) if own => forgotten.entries += 1,
                Ok(()) => *forgotten.derived.entry(e.addr).or_default() += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("remove {}", path.display())),
            }
            drop(std::fs::remove_dir_all(self.files_dir(key)));
        }
        Ok(forgotten)
    }

    /// Drop every cached entry. `heph auth logout`.
    pub fn clear(&self) -> anyhow::Result<()> {
        match std::fs::remove_dir_all(&self.root) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("clear {}", self.root.display())),
        }
    }

    /// Remove what no process can serve any more.
    ///
    /// The store cannot tell which keys a workspace can still produce: a key
    /// is a digest, and an entry records no parents. So this does not ask
    /// whether anyone will want an entry, only whether anyone *could be
    /// served* it, and removes:
    ///
    /// - an entry in this format that [`get`](Self::get) would refuse at `now`
    ///   (expired, inside its skew margin, or with no expiry), with its files;
    /// - a key's files whose entry is gone, which `get` can never reach;
    /// - a temporary file a crash left in the root ([`TEMP_PREFIX`]), once it
    ///   is older than any write in flight could make it;
    /// - the staged files of processes that are gone
    ///   ([`sweep_dead_staged`](Self::sweep_dead_staged)).
    ///
    /// Everything else stays: a usable entry, an entry that does not parse (a
    /// write may be in flight), an entry in another format (another `heph` may
    /// read it), and any name that is not a resolution key.
    ///
    /// A key is removed only under its acquisition lock, taken through
    /// `try_lock` without waiting, and only once its entry has been read again
    /// under that lock: an acquisition writes its entry and files under the
    /// same lock, so a fresh write is never mistaken for the stale one it
    /// replaced. A key whose lock is held is skipped. Best-effort throughout:
    /// a failure skips that name and is logged at debug.
    pub fn sweep<G>(
        &self,
        now: SystemTime,
        try_lock: impl Fn(&str) -> anyhow::Result<Option<G>>,
    ) -> Swept {
        let mut swept = Swept::default();
        let locked = |key: &str| match try_lock(key) {
            Ok(guard) => guard,
            Err(err) => {
                tracing::debug!(error = %err, key, "credential store sweep: lock");
                None
            }
        };
        for key in keys_in(&self.root, |name| name.strip_suffix(".json")) {
            let path = self.entry_path(&key);
            if !self.unservable(&path, now) {
                continue;
            }
            let Some(guard) = locked(&key) else {
                continue;
            };
            if self.unservable(&path, now) {
                self.remove_key(&key, &path);
                swept.entries += 1;
            }
            drop(guard);
        }
        for key in keys_in(&self.root.join("files"), |name| Some(name)) {
            let path = self.entry_path(&key);
            if path.exists() {
                continue;
            }
            let Some(guard) = locked(&key) else {
                continue;
            };
            if !path.exists() {
                match std::fs::remove_dir_all(self.files_dir(&key)) {
                    Ok(()) => swept.orphan_files += 1,
                    Err(err) => {
                        tracing::debug!(error = %err, key, "credential store sweep: files");
                    }
                }
            }
            drop(guard);
        }
        swept.temps = sweep_stale_temps(&self.root, now);
        self.sweep_dead_staged();
        swept
    }

    /// Whether the entry at `path` is one `get` would refuse at `now` and
    /// that this `heph` is entitled to remove: in this format, and parsed.
    fn unservable(&self, path: &Path, now: SystemTime) -> bool {
        let Ok(raw) = std::fs::read(path) else {
            return false;
        };
        let Ok(entry) = serde_json::from_slice::<Entry>(&raw) else {
            return false;
        };
        entry.format == STORE_FORMAT
            && (entry.material.expires_at.is_none()
                || !entry
                    .material
                    .usable_at(now, UNIX_EPOCH + Duration::from_secs(entry.acquired_at)))
    }

    fn remove_key(&self, key: &str, path: &Path) {
        if let Err(err) = std::fs::remove_file(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(error = %err, key, "credential store sweep: entry");
            return;
        }
        drop(std::fs::remove_dir_all(self.files_dir(key)));
    }
}

/// What one [`CredentialStore::sweep`] removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    /// Entries, each with its files.
    pub entries: usize,
    /// Keys' files whose entry was already gone.
    pub orphan_files: usize,
    /// Temporary files a crash left in the root ([`TEMP_PREFIX`]).
    pub temps: usize,
}

/// The resolution keys `dir` holds names for, through `key_of`; any name that
/// is not one is left alone. Collected, so nothing is removed from `dir` while
/// it is being listed.
fn keys_in(dir: &Path, key_of: impl Fn(&str) -> Option<&str>) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let key = key_of(name.to_str()?)?;
            is_resolution_key(key).then(|| key.to_string())
        })
        .collect()
}

/// Whether `s` has the shape [`resolution_key`] gives a key: sixteen lowercase
/// hex digits. What the sweep removes is named only by such a key, so a stray
/// name (`..json`, a directory someone made) can never steer a removal.
fn is_resolution_key(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The entry at `path`, when it is readable and of this format.
fn read_entry(path: &Path) -> Option<Entry> {
    let raw = std::fs::read(path).ok()?;
    let entry: Entry = serde_json::from_slice(&raw).ok()?;
    (entry.format == STORE_FORMAT).then_some(entry)
}

/// Whether two materials are the same token: every field, file and the expiry.
fn same_material(a: &Material, b: &Material) -> bool {
    a.expires_at == b.expires_at
        && a.fields == b.fields
        && a.files == b.files
        && a.env_digest == b.env_digest
}

/// `t` in whole seconds since the epoch; `0` for a time before it.
pub(crate) fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// The extended attribute Time Machine reads to skip an item, and survives a
/// move or a restore with: what `tmutil addexclusion` (without `-p`) sets.
#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_XATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";

/// Its value: the binary property list of the string `com.apple.backupd`,
/// byte for byte what `tmutil addexclusion` writes (`xattr -px` of a directory
/// it marked). Header `bplist00`; one ASCII string object of 17 bytes
/// (`0x5f 0x10 0x11`); the offset table, one entry (8); the 32-byte trailer:
/// 1-byte offsets and refs, one object, top object 0, table at 28.
#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_VALUE: &[u8] = b"bplist00\x5f\x10\x11com.apple.backupd\x08\
    \0\0\0\0\0\0\x01\x01\
    \0\0\0\0\0\0\0\x01\
    \0\0\0\0\0\0\0\0\
    \0\0\0\0\0\0\0\x1c";

/// Mark the directory open at `dir` (shown as `path`) so Time Machine leaves
/// it out of backups, unless it already is: credential material, and the
/// vendor sign-in files beside it, must not be copied to a backup disk that
/// outlives their expiry. Best-effort: a filesystem without extended
/// attributes, or a refusal, is a warning, never a failure.
#[cfg(target_os = "macos")]
pub fn exclude_from_backup(dir: &impl std::os::fd::AsFd, path: &Path) {
    let mut held = [0u8; 64];
    if let Ok(n) = rustix::fs::fgetxattr(dir, BACKUP_EXCLUDE_XATTR, &mut held[..])
        && held.get(..n) == Some(BACKUP_EXCLUDE_VALUE)
    {
        return;
    }
    if let Err(e) = rustix::fs::fsetxattr(
        dir,
        BACKUP_EXCLUDE_XATTR,
        BACKUP_EXCLUDE_VALUE,
        rustix::fs::XattrFlags::empty(),
    ) {
        tracing::warn!(
            dir = %path.display(),
            error = %e,
            "could not exclude a credential directory from Time Machine backups"
        );
    }
}

/// Time Machine is macOS's; elsewhere the store root's `CACHEDIR.TAG`
/// ([`write_cachedir_tag`]) is the only marker. See "What is on disk" in
/// `docs/CREDENTIALS.md`.
#[cfg(not(target_os = "macos"))]
pub fn exclude_from_backup(_dir: &impl std::os::fd::AsFd, _path: &Path) {}

/// The Cache Directory Tagging Specification's file name
/// (<https://bford.info/cachedir/>).
const CACHEDIR_TAG: &str = "CACHEDIR.TAG";

/// What a tool honouring the specification reads: a tag is a file named
/// [`CACHEDIR_TAG`] whose first 43 bytes are exactly these.
const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// The whole tag heph writes: the signature, then the specification's
/// comment.
const CACHEDIR_TAG_BODY: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by heph.\n\
# For information about cache directory tags, see:\n\
#\thttps://bford.info/cachedir/\n";

/// What a temporary file in a credential root is named: this, then 32 random
/// hex digits. The tag's write uses it; the store's sweep
/// ([`CredentialStore::sweep`]) removes one a crash left.
pub(crate) const TEMP_PREFIX: &str = ".heph-tmp-";

/// How old a [`TEMP_PREFIX`] file must be before the sweep removes it: a
/// write in flight in another `heph` holds one for microseconds, so only one
/// a crash left is this old.
const STALE_TEMP: Duration = Duration::from_secs(60);

/// Put a `CACHEDIR.TAG` in the directory open at `root` (shown as `path`)
/// unless one is there already, so borg, restic, GNU tar's
/// `--exclude-caches` and the other tools that honour the specification leave
/// it out of backups, on every OS. The one helper for both credential roots:
/// the store root and the sign-in state root (`credential_state`).
///
/// All through `root`'s descriptor, never through a path: the caller opened
/// it without following a link, and nothing here follows one either. An
/// existing file that starts with the signature is left alone, whatever
/// follows it: it already does its job, and rewriting it would move the
/// store's stamp ([`store_stamp`]) on every write. It is opened without
/// following a link and without blocking, so a FIFO in its place cannot hang
/// the caller. Anything else (a link included: the rename replaces the link,
/// not what it points at) is replaced atomically by a `0600` temporary named
/// [`TEMP_PREFIX`]`<random>`, so a reader never sees a partial tag.
/// Best-effort: the tag only keeps a copy off a backup, so failing to write
/// it never fails the caller; a temporary it could not rename is removed, and
/// one a crash left is swept.
pub(crate) fn write_cachedir_tag(root: &impl std::os::fd::AsFd, path: &Path) {
    if let Err(e) = write_cachedir_tag_at(root.as_fd()) {
        tracing::debug!(
            dir = %path.display(),
            error = %e,
            "could not write a credential root's cache directory tag"
        );
    }
}

fn write_cachedir_tag_at(root: std::os::fd::BorrowedFd<'_>) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    use std::io::{Read as _, Write as _};
    let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match rustix::fs::openat(root, CACHEDIR_TAG, read, Mode::empty()) {
        Ok(fd) => {
            let mut head = Vec::with_capacity(CACHEDIR_TAG_SIGNATURE.len());
            // A FIFO opened without blocking reads as empty, or as
            // `EAGAIN`: either way not a tag, so it is replaced.
            let read = std::fs::File::from(fd)
                .take(CACHEDIR_TAG_SIGNATURE.len() as u64)
                .read_to_end(&mut head);
            if read.is_ok() && head == CACHEDIR_TAG_SIGNATURE {
                return Ok(());
            }
        }
        // Missing, or a link in its place (`ELOOP` under `O_NOFOLLOW`; some
        // kernels say `EMLINK`): replaced below without being followed.
        Err(Errno::NOENT | Errno::LOOP | Errno::MLINK) => {}
        Err(e) => return Err(e.into()),
    }
    let tmp = format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let fd = rustix::fs::openat(
        root,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let written = std::fs::File::from(fd)
        .write_all(CACHEDIR_TAG_BODY)
        .and_then(|()| {
            rustix::fs::renameat(root, tmp.as_str(), root, CACHEDIR_TAG).map_err(Into::into)
        });
    if written.is_err()
        && let Err(e) = rustix::fs::unlinkat(root, tmp.as_str(), AtFlags::empty())
    {
        tracing::debug!(error = %e, "removing the cache directory tag's temporary file");
    }
    written
}

/// Remove the [`TEMP_PREFIX`] files in the directory at `root` older than
/// [`STALE_TEMP`] at `now`: what a crash between a tag write's create and its
/// rename leaves. Never follows a link (`unlinkat` removes the name), and a
/// directory of that name is left alone. Best-effort; returns how many it
/// removed.
fn sweep_stale_temps(root: &Path, now: SystemTime) -> usize {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(fd) = rustix::fs::open(root, flags, Mode::empty()) else {
        return 0;
    };
    let names: Vec<std::ffi::CString> = match rustix::fs::Dir::read_from(&fd) {
        Ok(mut dir) => std::iter::from_fn(|| dir.read())
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_bytes().starts_with(TEMP_PREFIX.as_bytes()))
            .map(|e| e.file_name().to_owned())
            .collect(),
        Err(err) => {
            tracing::debug!(error = %err, "credential store sweep: list the root");
            return 0;
        }
    };
    let cutoff = unix_secs(now.checked_sub(STALE_TEMP).unwrap_or(UNIX_EPOCH));
    let mut removed = 0;
    for name in names {
        let Ok(stat) = rustix::fs::statat(&fd, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory
            || u64::try_from(stat.st_mtime).unwrap_or(0) > cutoff
        {
            continue;
        }
        match rustix::fs::unlinkat(&fd, name.as_c_str(), AtFlags::empty()) {
            Ok(()) => removed += 1,
            Err(err) => tracing::debug!(error = %err, "credential store sweep: temporary"),
        }
    }
    removed
}

/// Create (or tighten) a directory to `0700`.
pub fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    Ok(())
}

/// Write a file at `0600`, creating it with those permissions rather than
/// widening then narrowing.
///
/// The order matters: `write` then `chmod` leaves a window in which the file
/// exists at the umask's permissions with the secret already in it. `OpenOptions`
/// with `mode` closes it, because the mode is applied by `open(2)` itself.
pub fn write_private_file(path: &Path, body: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    // Truncate through a fresh create so a shorter secret cannot leave a tail of
    // a longer previous one behind.
    drop(std::fs::remove_file(path));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    f.write_all(body)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// What [`replace_private_file`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replaced {
    /// The new bytes are in place under the same name.
    Written,
    /// The rename was refused with `EBUSY`: the path is a mount point, as when
    /// a runner bind-mounts this one file into its environment. Nothing
    /// changed, and the reader keeps the inode it was given (R-E3).
    Pinned,
}

/// Replace a presented file's bytes so that a reader sees either the old file
/// or the new one, never a partial or a missing one (R-I4).
///
/// The new bytes go to a temporary sibling (`.<random>.tmp`, created at
/// `0600` by `open(2)` itself), which is then renamed over `path`. Same
/// directory, so the rename is atomic. Unlike [`write_private_file`], this
/// never removes `path` first and never creates a directory: once the
/// directory is gone (the run's teardown removed it), the write fails rather
/// than bring it back.
///
/// A symlink at `path` is replaced, not written through. Any failure leaves
/// the old file as it was and no temporary file behind.
pub fn replace_private_file(path: &Path, body: &[u8]) -> anyhow::Result<Replaced> {
    replace_private_file_with(path, body, |_| Ok(()))
}

/// [`replace_private_file`], with `before_rename` called between the write and
/// the rename. A test pauses there, or answers with the rename's error.
pub(crate) fn replace_private_file_with(
    path: &Path,
    body: &[u8],
    before_rename: impl FnOnce(&Path) -> std::io::Result<()>,
) -> anyhow::Result<Replaced> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .with_context(|| format!("{} names no directory", path.display()))?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    // Dropped on every early return below, which removes the temporary file.
    let mut tmp = builder
        .tempfile_in(dir)
        .with_context(|| format!("create a temporary file beside {}", path.display()))?;
    tmp.write_all(body)
        .with_context(|| format!("write the replacement for {}", path.display()))?;
    let renamed = match before_rename(path) {
        Ok(()) => tmp.persist(path).map(drop).map_err(|e| e.error),
        Err(e) => Err(e),
    };
    match renamed {
        Ok(()) => Ok(Replaced::Written),
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Ok(Replaced::Pinned),
        Err(e) => Err(e).with_context(|| format!("rename the replacement over {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn material(expires_in: Option<u64>, now: SystemTime) -> Material {
        Material {
            fields: BTreeMap::from([("token".to_string(), "s3cr3t".to_string())]),
            files: BTreeMap::new(),
            expires_at: expires_in.map(|d| unix_secs(now) + d),
            env_digest: None,
            expiry_note: None,
        }
    }

    #[test]
    fn debug_shows_names_and_never_values() {
        let m = material(Some(3600), SystemTime::now());
        let rendered = format!("{m:?}");
        assert!(rendered.contains("token"), "{rendered}");
        assert!(
            !rendered.contains("s3cr3t"),
            "a Debug impl must not be the thing that leaks a token: {rendered}"
        );
    }

    #[test]
    fn material_is_not_handed_out_inside_the_skew_margin() {
        let now = SystemTime::now();
        let acquired = now - Duration::from_secs(3000);
        // 3600s lifetime, 3000 elapsed: 600 left, well past the margin.
        let m = Material {
            expires_at: Some(unix_secs(acquired) + 3600),
            ..material(None, now)
        };
        assert!(m.usable_at(now, acquired));
        // 30 seconds left is inside the one-minute margin.
        let late = acquired + Duration::from_secs(3570);
        assert!(!m.usable_at(late, acquired));
    }

    #[test]
    fn a_very_short_lived_token_is_still_usable_when_fresh() {
        // A secrets store's cluster engine leases tokens that live for minutes; a flat
        // margin would make them born unusable, which would rule out exactly the
        // case the callback presentation exists for.
        let now = SystemTime::now();
        let m = Material {
            expires_at: Some(unix_secs(now) + 40),
            ..material(None, now)
        };
        assert!(m.usable_at(now, now));
        assert!(!m.usable_at(now + Duration::from_secs(25), now));
    }

    #[test]
    fn material_with_no_expiry_is_never_written_to_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let wrote = store
            .put("k", "//auth:a", "env(T)", &[], &material(None, now), now)
            .expect("put");
        assert!(!wrote, "an unbounded secret must not be left at rest");
        assert!(store.get("k", now).is_none());
    }

    #[test]
    fn a_bounded_entry_round_trips_and_is_dropped_once_expired() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        assert!(
            store
                .put(
                    "k",
                    "//auth:a",
                    "exec(cloud)",
                    &[],
                    &material(Some(3600), now),
                    now
                )
                .expect("put")
        );
        let hit = store.get("k", now).expect("hit");
        assert_eq!(
            hit.material.fields.get("token").map(String::as_str),
            Some("s3cr3t")
        );
        assert_eq!(hit.source, "exec(cloud)");
        // The entry's own time, not the read time.
        assert!(hit.acquired_at <= now);
        // Past its expiry, the entry is both a miss and gone.
        assert!(store.get("k", now + Duration::from_secs(3601)).is_none());
        assert!(store.get("k", now).is_none(), "an expired entry is removed");
    }

    /// R-D5: the same token published again, later, must not look newer than
    /// it is, or its refresh point would move past where the token needs it.
    #[test]
    fn put_of_identical_material_keeps_the_earliest_acquired_at() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let t0 = UNIX_EPOCH + Duration::from_secs(unix_secs(SystemTime::now()));
        let m = material(Some(3600), t0);
        let later = t0 + Duration::from_secs(600);
        assert!(
            store
                .put("k", "//auth:a", "exec(x)", &[], &m, t0)
                .expect("put")
        );
        let stamp = store.entry_stamp("k");
        assert!(
            store
                .put("k", "//auth:a", "exec(x)", &[], &m, later)
                .expect("put")
        );
        assert_eq!(store.get("k", t0).expect("hit").acquired_at, t0);
        assert_eq!(
            store.entry_stamp("k"),
            stamp,
            "an identical re-put is not a write"
        );

        // An earlier time for the same token wins.
        let earlier = t0 - Duration::from_secs(60);
        assert!(
            store
                .put("k", "//auth:a", "exec(x)", &[], &m, earlier)
                .expect("put")
        );
        assert_eq!(store.get("k", t0).expect("hit").acquired_at, earlier);

        // A different token is a new acquisition: its own time.
        let other = Material {
            fields: BTreeMap::from([("token".to_string(), "n3w".to_string())]),
            ..material(Some(3600), later)
        };
        assert!(
            store
                .put("k", "//auth:a", "exec(x)", &[], &other, later)
                .expect("put")
        );
        let hit = store.get("k", later).expect("hit");
        assert_eq!(hit.acquired_at, later);
        assert_eq!(
            hit.material.fields.get("token").map(String::as_str),
            Some("n3w")
        );
    }

    /// The same material re-put derived under other credentials records
    /// them, so forgetting follows it, and keeps its earlier time: what it
    /// was derived under moving does not make the token newer.
    #[test]
    fn put_of_identical_material_under_new_parents_records_them_at_the_earliest_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let t0 = UNIX_EPOCH + Duration::from_secs(unix_secs(SystemTime::now()));
        let m = material(Some(3600), t0);
        let later = t0 + Duration::from_secs(600);
        let cloud = ["//auth:cloud".to_string()];
        assert!(
            store
                .put("k", "//auth:kc", "target(//auth:mint)", &cloud, &m, t0)
                .expect("put")
        );
        let both = ["//auth:cloud".to_string(), "//auth:job".to_string()];
        assert!(
            store
                .put("k", "//auth:kc", "target(//auth:mint)", &both, &m, later)
                .expect("put")
        );
        let hit = store.get("k", t0).expect("hit");
        assert_eq!(hit.derived_from, both, "the new parents are recorded");
        assert_eq!(hit.acquired_at, t0, "under the earlier time");

        // Forgetting the parent only the re-put named takes the entry.
        let forgotten = store.forget("//auth:job").expect("forget");
        assert_eq!(forgotten.derived.get("//auth:kc"), Some(&1));
        assert!(store.get("k", t0).is_none());
    }

    /// R-D5, R-I13: an entry another process refreshed is taken while it is
    /// before its own refresh point, so the refresher runs no source; one past
    /// its point is not, though a first fetch may still use it.
    #[test]
    fn a_fresher_store_entry_is_taken_without_a_cli_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let t0 = UNIX_EPOCH + Duration::from_secs(unix_secs(SystemTime::now()));
        // A one-hour token: point at 54 minutes, usable until 59.
        let m = material(Some(3600), t0);
        assert!(
            store
                .put("k", "//auth:a", "exec(x)", &[], &m, t0)
                .expect("put")
        );

        let hit = store
            .get_fresher("k", t0 + Duration::from_secs(60))
            .expect("fresher");
        assert_eq!(hit.material.expires_at, m.expires_at);
        assert_eq!(hit.acquired_at, t0);
        assert!(
            store
                .get_fresher("k", t0 + Duration::from_secs(3239))
                .is_some()
        );

        let past_point = t0 + Duration::from_secs(3240);
        assert!(store.get_fresher("k", past_point).is_none());
        assert!(
            store.get("k", past_point).is_some(),
            "still usable for a first fetch, and not removed"
        );

        // Nothing stored, or material that cannot expire: no hit.
        assert!(store.get_fresher("absent", t0).is_none());
    }

    /// R-I7: a remembered failure re-arms on its own entry's stamp, which an
    /// unrelated credential's write does not move.
    #[test]
    fn an_entry_stamp_moves_only_with_its_own_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        assert_eq!(store.entry_stamp("a"), None);
        assert!(
            store
                .put(
                    "a",
                    "//auth:a",
                    "exec(x)",
                    &[],
                    &material(Some(3600), now),
                    now
                )
                .expect("put")
        );
        let stamp = store.entry_stamp("a");
        assert!(stamp.is_some());
        assert!(
            store
                .put(
                    "b",
                    "//auth:b",
                    "exec(x)",
                    &[],
                    &material(Some(3600), now),
                    now
                )
                .expect("put")
        );
        assert_eq!(store.entry_stamp("a"), stamp, "another entry's write");
        store.forget("//auth:a").expect("forget");
        assert_eq!(store.entry_stamp("a"), None, "a removal moves it");
    }

    /// `login --force` forgets one credential under every key it was stored
    /// at, and only that credential — not one whose address merely starts the
    /// same way.
    #[test]
    fn forget_drops_every_entry_for_one_address_and_no_other() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        // Nothing stored yet is not an error.
        assert_eq!(
            store.forget("//auth:a").expect("forget on an empty store"),
            Forgotten::default()
        );
        let now = SystemTime::now();
        let m = material(Some(3600), now);
        for (key, addr) in [("k1", "//auth:a"), ("k2", "//auth:a"), ("k3", "//auth:ab")] {
            assert!(store.put(key, addr, "exec(x)", &[], &m, now).expect("put"));
        }
        std::fs::create_dir_all(store.files_dir("k1")).expect("files dir");

        assert_eq!(
            store.forget("//auth:a").expect("forget"),
            Forgotten {
                entries: 2,
                derived: BTreeMap::new()
            },
            "both keys"
        );

        assert!(store.get("k1", now).is_none());
        assert!(store.get("k2", now).is_none());
        assert!(!store.files_dir("k1").exists(), "its files go with it");
        assert!(
            store.get("k3", now).is_some(),
            "a near-miss address is kept"
        );
    }

    /// Forgetting a credential drops what was derived under it, directly or
    /// through another, with its files; a credential derived under another,
    /// or under a near-miss address, is kept.
    #[test]
    fn forget_drops_what_was_derived_under_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let m = material(Some(3600), now);
        let cloud = "//auth:cloud".to_string();
        let kc = "//auth:kc".to_string();
        for (key, addr, derived_from) in [
            ("cloud", "//auth:cloud", vec![]),
            ("kc", "//auth:kc", vec![cloud.clone()]),
            ("kc-2", "//auth:kc", vec![cloud.clone()]),
            ("deep", "//auth:deep", vec![cloud.clone(), kc.clone()]),
            ("store", "//auth:store", vec![]),
            ("other", "//auth:other", vec!["//auth:store".to_string()]),
            ("near", "//auth:near", vec!["//auth:cloud2".to_string()]),
        ] {
            assert!(
                store
                    .put(key, addr, "exec(x)", &derived_from, &m, now)
                    .expect("put")
            );
        }
        std::fs::create_dir_all(store.files_dir("deep")).expect("files dir");

        assert_eq!(
            store.forget("//auth:cloud").expect("forget"),
            Forgotten {
                entries: 1,
                derived: BTreeMap::from([("//auth:deep".to_string(), 1), (kc, 2)]),
            }
        );
        for gone in ["cloud", "kc", "kc-2", "deep"] {
            assert!(store.get(gone, now).is_none(), "{gone} is forgotten");
        }
        assert!(!store.files_dir("deep").exists(), "its files go with it");
        for kept in ["store", "other", "near"] {
            assert!(store.get(kept, now).is_some(), "{kept} is kept");
        }
        assert_eq!(
            store.get("other", now).expect("hit").derived_from,
            ["//auth:store"],
            "what an entry was derived under rides back with a hit"
        );

        // Forgetting a credential in the middle keeps what it was derived
        // under.
        assert!(
            store
                .put(
                    "kc",
                    "//auth:kc",
                    "exec(x)",
                    std::slice::from_ref(&cloud),
                    &m,
                    now
                )
                .expect("put")
        );
        assert!(
            store
                .put("cloud", "//auth:cloud", "exec(x)", &[], &m, now)
                .expect("put")
        );
        assert_eq!(store.forget("//auth:kc").expect("forget").entries, 1);
        assert!(store.get("cloud", now).is_some(), "a parent is kept");
    }

    /// An entry of the previous format records no `derived_from`: it is never
    /// served, since what it was derived under is unknown, and the next `put`
    /// under its key replaces it. `forget` still drops one filed under the
    /// address it forgets.
    #[test]
    fn an_entry_of_the_previous_format_is_never_served() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let m = material(Some(3600), now);
        let old = serde_json::json!({
            "format": 1,
            "addr": "//auth:kc",
            "source": "target(//auth:fetch)",
            "acquired_at": unix_secs(now),
            "material": m,
        });
        store.ensure_root().expect("root");
        let write_old = || {
            write_private_file(
                &store.entry_path("k"),
                &serde_json::to_vec(&old).expect("json"),
            )
            .expect("write");
        };
        write_old();
        assert!(store.get("k", now).is_none(), "a format-1 entry is a miss");

        assert!(
            store
                .put("k", "//auth:kc", "exec(x)", &[], &m, now)
                .expect("put")
        );
        assert!(store.get("k", now).is_some(), "the put replaced it");

        write_old();
        assert_eq!(store.forget("//auth:kc").expect("forget").entries, 1);
        assert!(!store.entry_path("k").exists());
    }

    /// The store root carries Time Machine's exclusion, `tmutil addexclusion`'s
    /// bytes exactly, whether heph made it or an older heph (or a `mkdir`) did.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_store_root_is_excluded_from_time_machine() {
        let made = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(made.path());
        store.ensure_root().expect("root");
        let read = |root: &Path| xattr::get(root, BACKUP_EXCLUDE_XATTR).expect("getxattr");
        assert_eq!(read(store.root()).as_deref(), Some(BACKUP_EXCLUDE_VALUE));

        let older = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(older.path());
        std::fs::create_dir_all(store.root()).expect("mkdir");
        xattr::set(store.root(), BACKUP_EXCLUDE_XATTR, b"other").expect("setxattr");
        store.ensure_root().expect("root");
        assert_eq!(read(store.root()).as_deref(), Some(BACKUP_EXCLUDE_VALUE));
    }

    /// The store root carries a `CACHEDIR.TAG` on every OS, with the
    /// specification's signature, written once: a second open leaves the
    /// same file (same inode), a tag someone else wrote with the signature is
    /// kept as it is, and a file without it is replaced.
    #[cfg(unix)]
    #[test]
    fn the_store_root_carries_a_cachedir_tag() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let tag = store.root().join(CACHEDIR_TAG);
        let ino = || std::fs::metadata(&tag).expect("stat tag").ino();

        store.ensure_root().expect("root");
        let body = std::fs::read(&tag).expect("read tag");
        assert_eq!(body, CACHEDIR_TAG_BODY);
        assert_eq!(
            body.get(..43),
            Some(&b"Signature: 8a477f597d28d172789f06886806bc55"[..]),
            "a tool reads exactly the first 43 bytes"
        );

        let first = ino();
        store.ensure_root().expect("root again");
        assert_eq!(ino(), first, "an existing tag is not rewritten");

        let theirs = b"Signature: 8a477f597d28d172789f06886806bc55\n# made by hand\n";
        std::fs::write(&tag, theirs).expect("write their tag");
        store.ensure_root().expect("root");
        assert_eq!(std::fs::read(&tag).expect("read"), theirs);

        std::fs::write(&tag, b"Signature: not this one\n").expect("write a wrong tag");
        store.ensure_root().expect("root");
        assert_eq!(std::fs::read(&tag).expect("read"), CACHEDIR_TAG_BODY);
        assert_eq!(
            std::fs::read_dir(store.root()).expect("ls").count(),
            1,
            "the replacement leaves no temporary file behind"
        );
    }

    /// The tag is written through the root's descriptor and follows no link:
    /// a link in the tag's place is replaced by a real tag, and the file it
    /// points at is untouched, whether or not that file starts with the
    /// signature.
    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_cachedir_tag_is_replaced_not_followed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        store.ensure_root().expect("root");
        let tag = store.root().join(CACHEDIR_TAG);
        for outside_body in [&b"not a tag\n"[..], CACHEDIR_TAG_BODY] {
            let outside = dir.path().join("outside");
            std::fs::write(&outside, outside_body).expect("write outside");
            std::fs::remove_file(&tag).expect("remove tag");
            std::os::unix::fs::symlink(&outside, &tag).expect("link the tag");

            store.ensure_root().expect("root");

            let meta = std::fs::symlink_metadata(&tag).expect("lstat tag");
            assert!(meta.file_type().is_file(), "the link was replaced");
            assert_eq!(std::fs::read(&tag).expect("read tag"), CACHEDIR_TAG_BODY);
            assert_eq!(
                std::fs::read(&outside).expect("read outside"),
                outside_body,
                "the link's target is not written"
            );
        }
        assert_eq!(
            std::fs::read_dir(store.root()).expect("ls").count(),
            1,
            "no temporary file is left behind"
        );
    }

    /// A store root that is itself a link is used, but nothing is written
    /// through the link: the directory it points at gets no tag.
    #[cfg(unix)]
    #[test]
    fn a_store_root_that_is_a_link_is_not_tagged_through_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).expect("mkdir elsewhere");
        let root = store_root(dir.path());
        std::fs::create_dir_all(root.parent().expect("root has a parent")).expect("mkdir");
        std::os::unix::fs::symlink(&elsewhere, &root).expect("link the root");

        CredentialStore::new(dir.path())
            .ensure_root()
            .expect("a linked root is still usable");
        assert!(
            !elsewhere.join(CACHEDIR_TAG).exists(),
            "no tag is written through the link"
        );
    }

    /// A FIFO in the tag's place cannot hang the open that checks it: it is
    /// opened without blocking, read as not a tag, and replaced.
    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_the_cachedir_tag_does_not_hang() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        store.ensure_root().expect("root");
        let tag = store.root().join(CACHEDIR_TAG);
        std::fs::remove_file(&tag).expect("remove tag");
        let c = std::ffi::CString::new(tag.as_os_str().as_bytes()).expect("cstring");
        // SAFETY: `c` is a valid NUL-terminated path for the call's duration.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");

        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            tx.send(CredentialStore::new(&root).ensure_root().is_ok())
                .expect("the test is waiting");
        });
        let ok = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("ensure_root hung on a FIFO in the tag's place");
        assert!(ok);
        assert_eq!(std::fs::read(&tag).expect("read tag"), CACHEDIR_TAG_BODY);
    }

    /// The sweep removes a tag write's temporary a crash left, once it is
    /// older than a write in flight could make it; a fresh one, a directory
    /// of that name and the tag itself stay.
    #[test]
    fn the_sweep_removes_a_stale_tag_temporary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        store.ensure_root().expect("root");
        let stray = store
            .root()
            .join(format!("{TEMP_PREFIX}0123456789abcdef0123456789abcdef"));
        std::fs::write(&stray, b"Signature").expect("write stray");
        let named_dir = store.root().join(format!("{TEMP_PREFIX}dir"));
        std::fs::create_dir(&named_dir).expect("mkdir");

        let now = SystemTime::now();
        assert_eq!(store.sweep(now, free).temps, 0, "a fresh one may be live");
        assert!(stray.exists());

        let later = now + STALE_TEMP + Duration::from_secs(5);
        assert_eq!(store.sweep(later, free).temps, 1);
        assert!(!stray.exists(), "the stale temporary is swept");
        assert!(named_dir.is_dir(), "a directory of that name is left alone");
        assert_eq!(
            std::fs::read(store.root().join(CACHEDIR_TAG)).expect("read tag"),
            CACHEDIR_TAG_BODY,
            "the tag stays"
        );
    }

    /// The store's own walks leave the tag alone: `forget` is not confused by
    /// it and does not remove it, and a `logout` (which removes the root)
    /// gets it back on the next write.
    #[test]
    fn the_cachedir_tag_survives_forget_and_returns_after_logout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let tag = store.root().join(CACHEDIR_TAG);
        let now = SystemTime::now();
        let put = |key: &str| {
            store
                .put(
                    key,
                    "//auth:a",
                    "env(T)",
                    &[],
                    &material(Some(60), now),
                    now,
                )
                .expect("put");
        };
        put("k");
        assert!(tag.is_file(), "a put opens the root, which tags it");

        let forgotten = store.forget("//auth:a").expect("forget");
        assert_eq!(forgotten.entries, 1);
        assert_eq!(std::fs::read(&tag).expect("read tag"), CACHEDIR_TAG_BODY);

        store.clear().expect("logout");
        assert!(!store.root().exists(), "logout removes the whole root");
        put("k");
        assert_eq!(std::fs::read(&tag).expect("read tag"), CACHEDIR_TAG_BODY);
    }

    #[cfg(unix)]
    #[test]
    fn the_store_is_private_on_disk() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        store
            .put(
                "k",
                "//auth:a",
                "env(T)",
                &[],
                &material(Some(60), now),
                now,
            )
            .expect("put");
        let dmode = std::fs::metadata(store.root())
            .expect("stat root")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700, "store root must be 0700");
        let fmode = std::fs::metadata(store.root().join("k.json"))
            .expect("stat entry")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(fmode, 0o600, "entries must be 0600");
    }

    #[test]
    fn a_key_separates_sources_and_root_identities() {
        let a = resolution_key("//auth:cloud", "exec(cloud)", &[]);
        let b = resolution_key("//auth:cloud", "oidc(fixture_ci)", &[]);
        let c = resolution_key("//auth:cloud", "exec(cloud)", &["parent-1".to_string()]);
        assert_ne!(a, b, "two sources yield different material");
        assert_ne!(
            a, c,
            "material minted under one root identity must not be served to another"
        );
    }

    /// The key as [`KEY_FORMAT`] 1 made it, written out: an entry an older
    /// heph left there is valid in itself, and is not served.
    #[test]
    fn an_entry_under_a_key_of_format_1_is_not_found() {
        use std::hash::{Hash as _, Hasher as _};
        let (addr, config, parent) = ("//auth:cloud", "exec(cloud)", "parent-1");
        let mut h = xxhash_rust::xxh3::Xxh3Default::new();
        1u32.hash(&mut h);
        addr.hash(&mut h);
        config.hash(&mut h);
        parent.hash(&mut h);
        let old = format!("{:016x}", h.finish());

        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        store
            .put(&old, addr, config, &[], &material(Some(3600), now), now)
            .expect("put");
        assert!(store.get(&old, now).is_some(), "a valid entry");

        let key = resolution_key(addr, config, &[parent.to_string()]);
        assert!(store.get(&key, now).is_none(), "found under {key}");
    }

    #[test]
    fn a_truncated_entry_reads_as_absent_rather_than_failing_the_build() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        store.ensure_root().expect("root");
        std::fs::write(store.root().join("k.json"), b"{not json").expect("write");
        assert!(store.get("k", SystemTime::now()).is_none());
    }

    /// A resolution-key-shaped name, distinct per `n`.
    fn key(n: u8) -> String {
        format!("{n:016x}")
    }

    /// Material acquired two hours before `now` that lapsed an hour ago.
    fn lapsed(now: SystemTime) -> (Material, SystemTime) {
        let acquired = now - Duration::from_secs(7200);
        (
            Material {
                expires_at: Some(unix_secs(acquired) + 3600),
                ..material(None, now)
            },
            acquired,
        )
    }

    /// An entry in this format as an older `heph` or a hand might have left
    /// it, which `put` would refuse to write.
    fn write_raw(store: &CredentialStore, key: &str, format: u32, m: &Material, at: SystemTime) {
        let entry = Entry {
            derived_from: Vec::new(),
            format,
            addr: "//auth:a".to_string(),
            source: "exec(x)".to_string(),
            acquired_at: unix_secs(at),
            material: m.clone(),
        };
        let body = serde_json::to_vec(&entry).expect("serialize");
        write_private_file(&store.entry_path(key), &body).expect("write");
    }

    /// A key's files, with one file in them.
    fn files_for(store: &CredentialStore, key: &str) -> PathBuf {
        let dir = store.files_dir(key);
        std::fs::create_dir_all(&dir).expect("files dir");
        std::fs::write(dir.join("config"), b"s3cr3t").expect("file");
        dir
    }

    /// Every lock free.
    fn free(_: &str) -> anyhow::Result<Option<()>> {
        Ok(Some(()))
    }

    /// The sweep removes a lapsed entry, an unbounded one and files no entry
    /// reaches, and keeps an entry a build could still be served — with its
    /// files.
    #[test]
    fn the_sweep_removes_what_no_process_can_serve() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let (old, at) = lapsed(now);
        store
            .put(&key(1), "//auth:a", "exec(x)", &[], &old, at)
            .expect("put");
        let lapsed_files = files_for(&store, &key(1));
        write_raw(&store, &key(2), STORE_FORMAT, &material(None, now), now);
        store
            .put(
                &key(3),
                "//auth:a",
                "exec(x)",
                &[],
                &material(Some(3600), now),
                now,
            )
            .expect("put");
        let live_files = files_for(&store, &key(3));
        let orphan_files = files_for(&store, &key(4));

        let swept = store.sweep(now, free);

        assert_eq!(
            swept,
            Swept {
                entries: 2,
                orphan_files: 1,
                temps: 0,
            }
        );
        assert!(!store.entry_path(&key(1)).exists(), "a lapsed entry");
        assert!(!lapsed_files.exists(), "goes with its files");
        assert!(!store.entry_path(&key(2)).exists(), "an unbounded entry");
        assert!(!orphan_files.exists(), "files no entry reaches");
        assert!(store.get(&key(3), now).is_some(), "a usable entry is kept");
        assert!(live_files.exists(), "with its files");
    }

    /// An entry inside its skew margin is one `get` refuses, so it goes too:
    /// the sweep's line is exactly the store's own.
    #[test]
    fn the_sweep_draws_the_line_get_draws() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let acquired = now - Duration::from_secs(3570);
        let m = Material {
            expires_at: Some(unix_secs(acquired) + 3600),
            ..material(None, now)
        };
        store
            .put(&key(1), "//auth:a", "exec(x)", &[], &m, acquired)
            .expect("put");
        assert_eq!(store.sweep(now, free).entries, 1);
        assert!(!store.entry_path(&key(1)).exists());
    }

    /// What the sweep cannot judge stays: an entry that does not parse (a
    /// write in flight), a lapsed entry in another format (another `heph`'s),
    /// a name that is not a resolution key, and this process's staged files.
    #[test]
    fn the_sweep_keeps_what_it_cannot_judge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let (old, at) = lapsed(now);
        store.ensure_root().expect("root");
        let truncated = store.entry_path(&key(1));
        std::fs::write(&truncated, b"{\"format\":1,").expect("write");
        write_raw(&store, &key(2), STORE_FORMAT + 1, &old, at);
        for name in ["not-a-key", "..", "000000000000000G", "00000000000000001"] {
            write_raw(&store, name, STORE_FORMAT, &old, at);
        }
        files_for(&store, "not-a-key");
        let staged = store.staged_files_dir(&key(5));
        std::fs::create_dir_all(&staged).expect("staged");

        assert_eq!(store.sweep(now, free), Swept::default());

        assert!(truncated.exists(), "a half-written entry");
        assert!(store.entry_path(&key(2)).exists(), "another format's entry");
        for name in ["not-a-key", "..", "000000000000000G", "00000000000000001"] {
            assert!(store.entry_path(name).exists(), "{name}");
        }
        assert!(store.files_dir("not-a-key").exists());
        assert!(staged.exists(), "a live process's staged files");
    }

    /// A key whose lock is held, or whose lock fails, is skipped: an
    /// acquisition is writing it, and the sweep never waits on one.
    #[test]
    fn the_sweep_skips_a_key_whose_lock_it_cannot_take() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let (old, at) = lapsed(now);
        store
            .put(&key(1), "//auth:a", "exec(x)", &[], &old, at)
            .expect("put");
        store
            .put(&key(2), "//auth:a", "exec(x)", &[], &old, at)
            .expect("put");
        let orphan = files_for(&store, &key(3));

        let swept = store.sweep(now, |k| {
            if k == key(2) {
                anyhow::bail!("lock dir unwritable")
            }
            Ok(None::<()>)
        });

        assert_eq!(swept, Swept::default());
        assert!(store.entry_path(&key(1)).exists(), "held");
        assert!(store.entry_path(&key(2)).exists(), "lock failed");
        assert!(orphan.exists(), "an orphan's key held mid-promotion");
    }

    /// The entry is read again under its lock: an acquisition that wrote a
    /// fresh entry (and files) over the lapsed one while the sweep waited for
    /// nothing but the lock keeps what it wrote.
    #[test]
    fn the_sweep_rereads_an_entry_under_its_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        let now = SystemTime::now();
        let (old, at) = lapsed(now);
        store
            .put(&key(1), "//auth:a", "exec(x)", &[], &old, at)
            .expect("put");
        // Files with no entry yet: an acquisition promoted them and is about
        // to write the entry.
        let promoted = files_for(&store, &key(2));

        let swept = store.sweep(now, |k| {
            // The acquisition holding the lock finishes, then releases it.
            store
                .put(
                    k,
                    "//auth:a",
                    "exec(x)",
                    &[],
                    &material(Some(3600), now),
                    now,
                )
                .expect("put");
            files_for(&store, k);
            Ok(Some(()))
        });

        assert_eq!(swept, Swept::default());
        assert!(store.get(&key(1), now).is_some(), "the fresh entry");
        assert!(store.files_dir(&key(1)).exists(), "and its files");
        assert!(
            store.get(&key(2), now).is_some(),
            "the promoted key's entry"
        );
        assert!(promoted.exists(), "and its files");
    }

    /// A store that is not there is nothing to sweep, not an error.
    #[test]
    fn the_sweep_of_a_missing_store_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        assert_eq!(store.sweep(SystemTime::now(), free), Swept::default());
        assert!(!store.root().exists(), "the sweep creates nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_pre_existing_loose_directory_is_tightened() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let root = store_root(dir.path());
        std::fs::create_dir_all(&root).expect("mkdir");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        CredentialStore::new(dir.path())
            .ensure_root()
            .expect("ensure");
        let mode = std::fs::metadata(&root).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[cfg(test)]
mod replace_tests {
    use super::*;

    /// The `.<random>.tmp` siblings in `dir`, other than `keep`.
    fn temps(dir: &Path, keep: &[&str]) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.') && n.ends_with(".tmp") && !keep.contains(&n.as_str()))
            .collect()
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(path)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn replace_private_file_never_shows_a_reader_a_partial_or_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("token");
        // A long and a short body: a truncate-then-write would show a reader
        // an empty file, and a write in place a long body's tail.
        let long = vec![b'a'; 64 * 1024];
        let short = b"bbbbbbbbbbbbbbbbb".to_vec();
        write_private_file(&path, &long).expect("seed");
        let done = std::sync::atomic::AtomicBool::new(false);
        let reads = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let mut reads = 0u64;
                while !done.load(std::sync::atomic::Ordering::Acquire) {
                    let got = std::fs::read(&path).expect("a reader never sees the file missing");
                    assert!(
                        got == long || got == short,
                        "a reader saw a partial file of {} bytes",
                        got.len()
                    );
                    reads += 1;
                }
                reads
            });
            for i in 0..2000 {
                let body = if i % 2 == 0 { &short } else { &long };
                assert_eq!(
                    replace_private_file(&path, body).expect("replace"),
                    Replaced::Written
                );
            }
            done.store(true, std::sync::atomic::Ordering::Release);
            reader.join().expect("reader")
        });
        assert!(reads > 0, "the reader never ran");
        assert_eq!(std::fs::read(&path).expect("read"), long);
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        assert_eq!(temps(dir.path(), &[]), Vec::<String>::new());
    }

    #[test]
    fn replace_private_file_never_creates_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("auth").join("cred");
        let err = replace_private_file(&gone.join("token"), b"new")
            .expect_err("a removed directory is not brought back");
        assert!(
            err.chain().any(|c| c
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)),
            "{err:#}"
        );
        assert!(!dir.path().join("auth").exists());
    }

    #[test]
    fn replace_private_file_adversarial_table() {
        // The temporary file cannot be created (the directory went
        // read-only): the old file is kept as it was.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("token");
            write_private_file(&path, b"old").expect("seed");
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500))
                .expect("chmod");
            let res = replace_private_file(&path, b"new");
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod back");
            assert!(res.is_err(), "a read-only directory must refuse the write");
            assert_eq!(std::fs::read(&path).expect("read"), b"old");
            assert_eq!(temps(dir.path(), &[]), Vec::<String>::new());
        }

        // The target is a directory: refused, the directory kept, no
        // temporary file left behind.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("token");
            std::fs::create_dir(&path).expect("mkdir");
            std::fs::write(path.join("inside"), b"x").expect("write");
            let res = replace_private_file(&path, b"new");
            assert!(res.is_err(), "a directory is not replaced by a file");
            assert!(path.join("inside").is_file());
            assert_eq!(temps(dir.path(), &[]), Vec::<String>::new());
        }

        // The target is a symlink: the link is replaced, never written
        // through to what it points at.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let elsewhere = dir.path().join("elsewhere");
            std::fs::write(&elsewhere, b"not yours").expect("write");
            let path = dir.path().join("token");
            std::os::unix::fs::symlink(&elsewhere, &path).expect("symlink");
            assert_eq!(
                replace_private_file(&path, b"new").expect("replace"),
                Replaced::Written
            );
            assert!(!std::fs::symlink_metadata(&path).expect("stat").is_symlink());
            assert_eq!(std::fs::read(&path).expect("read"), b"new");
            assert_eq!(mode(&path), 0o600);
            assert_eq!(std::fs::read(&elsewhere).expect("read"), b"not yours");
        }

        // A name at NAME_MAX (255 bytes): the temporary name does not derive
        // from it, so it cannot overflow.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("n".repeat(255));
            write_private_file(&path, b"old").expect("seed");
            assert_eq!(
                replace_private_file(&path, b"new").expect("replace"),
                Replaced::Written
            );
            assert_eq!(std::fs::read(&path).expect("read"), b"new");
            assert_eq!(temps(dir.path(), &[]), Vec::<String>::new());
        }

        // A stale temporary file from a crashed writer is neither reused nor
        // removed: it is not this write's.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("token");
            write_private_file(&path, b"old").expect("seed");
            let stale = dir.path().join(".stale1.tmp");
            std::fs::write(&stale, b"stale").expect("write");
            assert_eq!(
                replace_private_file(&path, b"new").expect("replace"),
                Replaced::Written
            );
            assert_eq!(std::fs::read(&path).expect("read"), b"new");
            assert_eq!(std::fs::read(&stale).expect("read"), b"stale");
            assert_eq!(temps(dir.path(), &[".stale1.tmp"]), Vec::<String>::new());
        }

        // A non-ASCII name.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("jéton-ключ-🔑.json");
            write_private_file(&path, b"old").expect("seed");
            assert_eq!(
                replace_private_file(&path, b"new").expect("replace"),
                Replaced::Written
            );
            assert_eq!(std::fs::read(&path).expect("read"), b"new");
            assert_eq!(temps(dir.path(), &[]), Vec::<String>::new());
        }

        // A rename refused with EBUSY (a bind-mounted file) is `Pinned`, not
        // an error; the old file is kept and the temporary file removed.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("token");
            write_private_file(&path, b"old").expect("seed");
            let got = replace_private_file_with(&path, b"new", |_| {
                Err(std::io::Error::from_raw_os_error(libc::EBUSY))
            })
            .expect("EBUSY is an outcome");
            assert_eq!(got, Replaced::Pinned);
            assert_eq!(std::fs::read(&path).expect("read"), b"old");
            assert_eq!(temps(dir.path(), &[]), Vec::<String>::new());
        }
    }
}
