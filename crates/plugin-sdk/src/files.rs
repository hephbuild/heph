//! A plugin's own files: the address of one as a target ([`plugin_file`]),
//! and an asset read in process ([`PluginTree`], what `ctx.asset` returns).
//!
//! # What a native plugin owes the cache (I7, I22)
//!
//! The engine cannot see what a native plugin does with a file it reads in
//! process, so these duties are the plugin's, and review checks them:
//!
//! - **A file a target's subprocess needs goes as a dep or a tool**, by its
//!   [`plugin_file`] address, never as a path from a [`PluginTree`]. It is then
//!   staged at a sandbox-relative path and keyed by its hashout; a store path
//!   in argv or env would make keys per-machine or outputs irreproducible.
//! - **An asset read in process that shapes what a target produces** is folded
//!   into that target's def hash: for a stored asset, every file read's
//!   [`FileDigest`] (or the [`PluginTree::digest_of`] of a directory listed);
//!   for a `local` asset the same, which [`PluginTree`] pins for the process,
//!   so an edit after the first digest fails the read instead of building
//!   under the old key.
//! - **A binary run from an asset goes through `crates/execrunner`**
//!   ([`crate::foreground`] and the managed driver's spawn), and its store path
//!   reaches no hash, no hashed argv and no output.
//! - **No absolute path leaks (I7).** [`PluginTree::root`] and the paths under
//!   it are absolute and per-machine: a native plugin holds them, so keeping
//!   them out of every hash and output is its duty, not the engine's.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, RwLock};

use anyhow::Context as _;
use hmodel::htaddr::Addr;
use sha2::{Digest as _, Sha256};

/// The plugin's name, as the host loaded it: `CreateConfig.name`, recorded
/// at create. Empty before create.
static PLUGIN_NAME: RwLock<String> = RwLock::new(String::new());

/// Records `name` as this plugin's: called by the SDK at create.
pub(crate) fn record_plugin_name(name: &str) {
    let mut held = PLUGIN_NAME
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    name.clone_into(&mut held);
}

/// The plugin's name as the host loaded it, recorded at create; `None`
/// before create.
pub fn plugin_name() -> Option<String> {
    // One library can be several plugins, and there each call says for which.
    if let Some(name) = crate::serve::plugin_name() {
        return Some(name);
    }
    let held = PLUGIN_NAME
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (!held.is_empty()).then(|| held.clone())
}

/// The address of this plugin's file `path` (`<asset>` or
/// `<asset>/<relpath>`): `//@heph/plugin/<plugin>:file@path="<path>"`, the
/// address `heph.plugin.file(path)` gives a Starlark plugin. Mark it as a
/// dep or tool of the targets a driver produces; the engine fetches the asset
/// when a consumer is staged. Nothing is fetched or asked of the host here.
///
/// The plugin's name is the one the host loaded it under, recorded at create:
/// call it from create or later. The path is checked against the plugin-path
/// grammar; whether the asset exists is checked when the address resolves.
pub fn plugin_file(path: &str) -> anyhow::Result<Addr> {
    let plugin = plugin_name().with_context(|| {
        format!(
            "plugin_file({path:?}): the plugin's name is recorded when the host creates it; \
             call it from create or later"
        )
    })?;
    plugin_file_in(&plugin, path)
}

/// [`plugin_file`] for a named plugin: for an in-process plugin, which has no
/// create to record its name.
pub fn plugin_file_in(plugin: &str, path: &str) -> anyhow::Result<Addr> {
    hmodel::plugin_path::PluginPath::parse(path)
        .map_err(|err| anyhow::anyhow!("plugin {plugin} has no file {path:?}: {err}"))?;
    Ok(hmodel::htaddr::plugin_file_addr(plugin, path))
}

/// One file of a [`PluginTree`]: its relpath, sha256 (64 lowercase hex) and
/// exec bit. What a component folds into a def hash for a file it read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileDigest {
    pub relpath: String,
    pub sha256: String,
    pub executable: bool,
}

/// One asset of the plugin, as `ctx.asset` returns it, with verified reads.
///
/// An archive asset (or a `local` directory) is its regular files; a file
/// asset is a one-file tree whose relpath is the asset's name. Relpaths match
/// byte for byte, and every listing sorts by raw UTF-8 bytes.
///
/// For a stored asset the digests are the store's, recorded while it was
/// unpacked. For a `local` asset each is computed on first request and kept
/// for the process: an edit after it fails [`open`](Self::open).
#[derive(Debug)]
pub struct PluginTree {
    name: String,
    root: PathBuf,
    is_file: bool,
    files: Vec<TreeFile>,
}

#[derive(Debug)]
struct TreeFile {
    relpath: String,
    /// The store's digest and exec bit; `None` for a `local` file.
    recorded: Option<([u8; 32], bool)>,
}

/// A `local` file's digest and exec bit, by absolute path, pinned on first
/// request for the process.
static LOCAL_PINS: LazyLock<Mutex<Pins>> = LazyLock::new(Mutex::default);

/// A file's sha256 and exec bit.
type Pinned = ([u8; 32], bool);
type Pins = HashMap<PathBuf, Pinned>;

impl PluginTree {
    /// The tree the host answered for asset `name`: `root` on disk and each
    /// file's `(relpath, sha256, executable)`, `sha256` empty for a `local`
    /// asset. A file asset is told from a directory by one stat of `root`.
    pub(crate) fn new(
        name: String,
        root: PathBuf,
        files: impl IntoIterator<Item = (String, String, bool)>,
    ) -> anyhow::Result<Self> {
        let meta = std::fs::symlink_metadata(&root)
            .with_context(|| format!("asset {name}: stat {}", root.display()))?;
        let files = files
            .into_iter()
            .map(|(relpath, sha256, executable)| {
                let recorded = if sha256.is_empty() {
                    None
                } else {
                    Some((
                        parse_sha256(&sha256).with_context(|| {
                            format!("asset {name} file {relpath:?}: bad sha256 {sha256:?}")
                        })?,
                        executable,
                    ))
                };
                Ok(TreeFile { relpath, recorded })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Self::of_kind(name, root, meta.is_file(), files)
    }

    /// The tree over heph's new interface, where heph says whether it is a file.
    pub(crate) fn from_asset(
        name: &str,
        asset: plugin_abi::convert1::asset::Asset,
    ) -> anyhow::Result<Self> {
        use plugin_abi::convert1::asset::{Asset, Entry, Facts};
        let file = |relpath, Facts { sha256, executable }| TreeFile {
            relpath,
            recorded: sha256.map(|sha256| (sha256, executable)),
        };
        let (root, is_file, files) = match asset {
            Asset::File { path, facts } => (path, true, vec![file(name.to_owned(), facts)]),
            Asset::Directory { root, files } => {
                let files = files.into_iter();
                let files = files.map(|Entry { path, facts }| file(path, facts));
                (root, false, files.collect())
            }
        };
        std::fs::symlink_metadata(&root)
            .with_context(|| format!("asset {name}: stat {}", root.display()))?;
        Self::of_kind(name.to_owned(), root, is_file, files)
    }

    fn of_kind(
        name: String,
        root: PathBuf,
        is_file: bool,
        mut files: Vec<TreeFile>,
    ) -> anyhow::Result<Self> {
        files.sort_unstable_by(|a, b| a.relpath.as_bytes().cmp(b.relpath.as_bytes()));
        if let Some(twice) = files
            .iter()
            .zip(files.iter().skip(1))
            .find_map(|(a, b)| (a.relpath == b.relpath).then_some(&a.relpath))
        {
            anyhow::bail!("asset {name}: file {twice:?} is listed twice");
        }
        if is_file && !matches!(files.as_slice(), [only] if only.relpath == name) {
            anyhow::bail!("asset {name}: a file asset must list exactly one file, named {name:?}");
        }
        Ok(Self {
            name,
            root,
            is_file,
            files,
        })
    }

    /// The asset's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the asset is one file rather than a directory.
    pub fn is_file(&self) -> bool {
        self.is_file
    }

    /// The asset's root on disk: its directory, or the file itself.
    /// **Unverified**: a read through it is checked by nothing, and its path
    /// is absolute and per-machine (keep it out of every hash and output).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every file's relpath, sorted by bytes.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|f| f.relpath.as_str())
    }

    fn file(&self, relpath: &str) -> anyhow::Result<&TreeFile> {
        self.files
            .binary_search_by(|f| f.relpath.as_bytes().cmp(relpath.as_bytes()))
            .ok()
            .and_then(|i| self.files.get(i))
            .with_context(|| format!("asset {} has no file {relpath:?}", self.name))
    }

    fn path_of(&self, file: &TreeFile) -> PathBuf {
        if self.is_file {
            self.root.clone()
        } else {
            self.root.join(&file.relpath)
        }
    }

    /// The digest and exec bit `file` is held to: the store's, or for a
    /// `local` file the one pinned on first request.
    fn expected(&self, file: &TreeFile) -> anyhow::Result<([u8; 32], bool)> {
        if let Some(recorded) = file.recorded {
            return Ok(recorded);
        }
        let path = self.path_of(file);
        if let Some(pinned) = pins().get(&path) {
            return Ok(*pinned);
        }
        let (meta, mut reader) = open_regular(&path)
            .with_context(|| format!("asset {} file {:?}", self.name, file.relpath))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .with_context(|| format!("asset {} file {:?}: read", self.name, file.relpath))?;
            match buf.get(..n) {
                Some(read) if n > 0 => hasher.update(read),
                _ => break,
            }
        }
        let got = (hasher.finalize().into(), executable(&meta));
        Ok(*pins().entry(path).or_insert(got))
    }

    /// `relpath`'s digest and exec bit.
    pub fn digest(&self, relpath: &str) -> anyhow::Result<FileDigest> {
        let file = self.file(relpath)?;
        let (sha256, executable) = self.expected(file)?;
        Ok(FileDigest {
            relpath: file.relpath.clone(),
            sha256: hex::encode(sha256),
            executable,
        })
    }

    /// One digest (64 lowercase hex) over every file under `prefix` (a
    /// directory relpath, or `""` for the whole tree): each file's relpath,
    /// sha256 and exec bit, in byte order, so it moves when a file is added,
    /// removed, edited or its exec bit flips. For a component that lists a
    /// directory. A `prefix` holding no file is an error.
    pub fn digest_of(&self, prefix: &str) -> anyhow::Result<String> {
        let prefix = prefix.trim_end_matches('/');
        let mut hasher = Sha256::new();
        hasher.update(b"heph-plugin-tree 1\0");
        let mut any = false;
        for file in &self.files {
            let under = prefix.is_empty()
                || file.relpath == prefix
                || file
                    .relpath
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'));
            if !under {
                continue;
            }
            any = true;
            let (sha256, executable) = self.expected(file)?;
            hasher.update(file.relpath.as_bytes());
            hasher.update(b"\0");
            hasher.update(hex::encode(sha256).as_bytes());
            hasher.update(if executable { b"\0x\n" } else { b"\0-\n" });
        }
        if !any {
            anyhow::bail!("asset {} has no file under {prefix:?}", self.name);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Opens `relpath` for a verified read: its bytes are hashed as they are
    /// read, and reaching the end with a digest other than the recorded one
    /// fails the read. A changed exec bit, or a file that is no longer a
    /// regular file, fails the open.
    pub fn open(&self, relpath: &str) -> anyhow::Result<VerifiedFile> {
        let file = self.file(relpath)?;
        let (want, executable) = self.expected(file)?;
        let label = format!("asset {} file {:?}", self.name, file.relpath);
        let (meta, inner) = open_regular(&self.path_of(file)).with_context(|| label.clone())?;
        if self::executable(&meta) != executable {
            anyhow::bail!("{label}: its exec bit changed since it was recorded");
        }
        Ok(VerifiedFile {
            inner,
            hasher: Sha256::new(),
            want,
            label,
            done: false,
        })
    }

    /// `relpath`'s whole content, verified.
    pub fn read(&self, relpath: &str) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        self.open(relpath)?
            .read_to_end(&mut out)
            .with_context(|| format!("asset {} file {relpath:?}", self.name))?;
        Ok(out)
    }
}

fn pins() -> std::sync::MutexGuard<'static, Pins> {
    // Every update is one insert: a panic leaves the map whole.
    LOCAL_PINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// `path`, opened, if it is a regular file (never through a symlink).
fn open_regular(path: &Path) -> anyhow::Result<(std::fs::Metadata, std::fs::File)> {
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    Ok((meta, file))
}

fn parse_sha256(hex: &str) -> anyhow::Result<[u8; 32]> {
    if hex.len() != 64 || hex.bytes().any(|b| !matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        anyhow::bail!("not 64 lowercase hex digits");
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex, &mut out).context("decoding hex")?;
    Ok(out)
}

/// A file of a [`PluginTree`] being read: its bytes are checked against the
/// recorded digest as they are read, and the read that reaches the end fails
/// with [`std::io::ErrorKind::InvalidData`] on a mismatch.
#[derive(Debug)]
pub struct VerifiedFile {
    inner: std::fs::File,
    hasher: Sha256,
    want: [u8; 32],
    label: String,
    done: bool,
}

impl std::io::Read for VerifiedFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if let Some(read) = buf.get(..n).filter(|r| !r.is_empty()) {
            self.hasher.update(read);
            return Ok(n);
        }
        self.done = true;
        let got: [u8; 32] = std::mem::take(&mut self.hasher).finalize().into();
        if got != self.want {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{}: content does not match its recorded digest (sha256 {}, read {})",
                    self.label,
                    hex::encode(self.want),
                    hex::encode(got)
                ),
            ));
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }

    fn stored(root: &Path, files: &[(&str, &[u8], bool)]) -> PluginTree {
        PluginTree::new(
            "src".to_owned(),
            root.to_path_buf(),
            files
                .iter()
                .map(|(rel, bytes, x)| ((*rel).to_owned(), sha(bytes), *x)),
        )
        .expect("tree")
    }

    fn read_err(tree: &PluginTree, relpath: &str) -> String {
        match tree.read(relpath) {
            Ok(_) => panic!("{relpath}: the read should fail"),
            Err(err) => format!("{err:#}"),
        }
    }

    /// `open` checks the bytes it streams against the recorded digest;
    /// `digest_of` moves with every file added, removed, edited or whose exec
    /// bit flips, and covers only its prefix; a `local` file is pinned on its
    /// first digest, so an edit after it fails the read; a file asset is a
    /// one-file tree named by the asset.
    #[test]
    fn plugin_tree_verified_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("d")).expect("mkdir");
        std::fs::write(root.join("a"), "a").expect("write");
        std::fs::write(root.join("d/b"), "b").expect("write");
        chmod(&root.join("d/b"), 0o755);

        // Stored: verified reads.
        let base: &[(&str, &[u8], bool)] = &[("a", b"a", false), ("d/b", b"b", true)];
        let tree = stored(&root, base);
        assert_eq!(tree.read("a").expect("read"), b"a");
        assert_eq!(
            tree.digest("d/b").expect("digest"),
            FileDigest {
                relpath: "d/b".to_owned(),
                sha256: sha(b"b"),
                executable: true
            }
        );
        assert_eq!(
            tree.files().collect::<Vec<_>>(),
            ["a", "d/b"],
            "sorted by bytes"
        );
        std::fs::write(root.join("a"), "A").expect("edit");
        let err = read_err(&tree, "a");
        assert!(
            err.contains("asset src file \"a\": content does not match its recorded digest"),
            "{err}"
        );
        chmod(&root.join("d/b"), 0o644);
        let err = format!("{:#}", tree.open("d/b").expect_err("exec bit flipped"));
        assert!(err.contains("its exec bit changed"), "{err}");
        let err = format!("{:#}", tree.open("nope").expect_err("unknown"));
        assert_eq!(err, "asset src has no file \"nope\"");

        // digest_of: over the tuples and the path set.
        let all = tree.digest_of("").expect("digest_of");
        let variants: [&[(&str, &[u8], bool)]; 4] = [
            &[
                ("a", b"a", false),
                ("d/b", b"b", true),
                ("d/c", b"c", false),
            ],
            &[("d/b", b"b", true)],
            &[("a", b"edited", false), ("d/b", b"b", true)],
            &[("a", b"a", true), ("d/b", b"b", true)],
        ];
        let mut seen = std::collections::HashSet::from([all.clone()]);
        for files in variants {
            let other = stored(&root, files).digest_of("").expect("digest_of");
            assert!(
                seen.insert(other),
                "{files:?} has the digest of another tree"
            );
        }
        assert_eq!(stored(&root, base).digest_of("").expect("again"), all);
        let d = tree.digest_of("d").expect("prefix");
        assert_eq!(tree.digest_of("d/").expect("prefix"), d);
        assert_eq!(
            stored(&root, &[("a", b"edited", false), ("d/b", b"b", true)])
                .digest_of("d")
                .expect("prefix"),
            d,
            "a file outside the prefix moves nothing"
        );
        let err = format!("{:#}", tree.digest_of("dd").expect_err("near-miss prefix"));
        assert_eq!(err, "asset src has no file under \"dd\"");

        // Local: pinned on first request, for the process.
        let local_root = dir.path().join("local");
        std::fs::create_dir_all(&local_root).expect("mkdir");
        std::fs::write(local_root.join("x"), "one").expect("write");
        let local = PluginTree::new(
            "local".to_owned(),
            local_root.clone(),
            [("x".to_owned(), String::new(), false)],
        )
        .expect("local tree");
        assert_eq!(local.digest("x").expect("digest").sha256, sha(b"one"));
        assert_eq!(local.read("x").expect("read"), b"one");
        std::fs::write(local_root.join("x"), "two").expect("edit");
        let err = read_err(&local, "x");
        assert!(err.contains("does not match its recorded digest"), "{err}");
        // Pinned for the process: a new tree of the same file still holds it.
        let again = PluginTree::new(
            "local".to_owned(),
            local_root,
            [("x".to_owned(), String::new(), false)],
        )
        .expect("local tree");
        assert_eq!(again.digest("x").expect("digest").sha256, sha(b"one"));

        // A file asset: one file, named by the asset, at the root itself.
        let file = PluginTree::new(
            "protoc".to_owned(),
            root.join("d/b"),
            [("protoc".to_owned(), sha(b"b"), false)],
        )
        .expect("file asset");
        assert!(file.is_file());
        assert_eq!(file.read("protoc").expect("read"), b"b");
        PluginTree::new(
            "protoc".to_owned(),
            root.join("d/b"),
            [("other".to_owned(), sha(b"b"), false)],
        )
        .expect_err("a file asset's one file is named by the asset");
    }

    /// `plugin_file` builds the same address `heph.plugin.file` gives, from
    /// the name recorded at create, with no call into the host; a path
    /// outside the plugin-path grammar is refused at the call.
    #[test]
    fn heph_plugin_file_address() {
        let _global = crate::capabilities::host_capabilities_test_lock();
        let want =
            hmodel::htaddr::parse_addr(r#"//@heph/plugin/node:file@path="src/scripts/build.sh""#)
                .expect("addr");
        assert_eq!(
            plugin_file_in("node", "src/scripts/build.sh").expect("in"),
            want
        );
        record_plugin_name("node");
        assert_eq!(plugin_file("src/scripts/build.sh").expect("recorded"), want);
        for bad in ["", "/abs", "src/../x", "Src/x", "src//x"] {
            let err = format!("{:#}", plugin_file(bad).expect_err(bad));
            assert!(
                err.starts_with(&format!("plugin node has no file {bad:?}: ")),
                "{bad}: {err}"
            );
        }
        record_plugin_name("");
        let err = format!("{:#}", plugin_file("src/x").expect_err("before create"));
        assert!(err.contains("call it from create or later"), "{err}");
    }
}
