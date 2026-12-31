//! A plugin's asset, read in process under the rules of its tree ([`PluginTree`]).

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Context as _;
use sha2::{Digest as _, Sha256};

/// One file of a [`PluginTree`]: its relpath, sha256 (64 lowercase hex) and
/// exec bit. A component puts these into a def hash for a file that it read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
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
    /// The pinned digests of its `local` files.
    pins: SharedPins,
    /// Whether an error may say where a file is on disk.
    says_root: bool,
}

#[derive(Debug)]
struct TreeFile {
    relpath: String,
    /// The store's digest and exec bit; `None` for a `local` file.
    recorded: Option<([u8; 32], bool)>,
}

/// A `local` file's digest and exec bit, by absolute path, pinned on first
/// request. A plugin's own trees share these for the whole process. Each guest
/// of a host has pins of its own.
static LOCAL_PINS: LazyLock<SharedPins> = LazyLock::new(SharedPins::default);
pub(crate) type SharedPins = Arc<Mutex<Pins>>;

/// A file's sha256 and exec bit.
type Pinned = ([u8; 32], bool);
type Pins = HashMap<PathBuf, Pinned>;

impl PluginTree {
    /// The tree of `asset`, which heph returned for the name `name`. A file
    /// without a digest belongs to a `local` asset. For heph's own crates.
    #[doc(hidden)]
    pub fn from_asset(
        name: &str,
        asset: plugin_abi::convert::asset::Asset,
    ) -> anyhow::Result<Self> {
        use plugin_abi::convert::asset::{Asset, Entry, Facts};
        let file = |relpath, Facts { sha256, executable }| TreeFile {
            relpath,
            recorded: sha256.map(|sha256| (sha256, executable)),
        };
        let (root, is_file, mut files) = match asset {
            Asset::File { path, facts } => (path, true, vec![file(name.to_owned(), facts)]),
            Asset::Directory { root, files } => {
                let files = files.into_iter();
                let files = files.map(|Entry { path, facts }| file(path, facts));
                (root, false, files.collect::<Vec<_>>())
            }
        };
        std::fs::symlink_metadata(&root)
            .with_context(|| format!("asset {name}: stat {}", root.display()))?;
        files.sort_unstable_by(|a, b| a.relpath.as_bytes().cmp(b.relpath.as_bytes()));
        if let Some(twice) = files
            .iter()
            .zip(files.iter().skip(1))
            .find_map(|(a, b)| (a.relpath == b.relpath).then_some(&a.relpath))
        {
            anyhow::bail!("asset {name}: file {twice:?} is listed twice");
        }
        Ok(Self {
            name: name.to_owned(),
            root,
            is_file,
            files,
            pins: SharedPins::clone(&LOCAL_PINS),
            says_root: true,
        })
    }

    /// The same tree, but no error says where a file is on disk. For heph's own
    /// crates.
    #[doc(hidden)]
    #[must_use]
    pub fn without_root_in_errors(mut self) -> Self {
        self.says_root = false;
        self
    }

    /// A tree with these `files` of the `local` directory `root`.
    pub(crate) fn local(
        name: &str,
        root: PathBuf,
        files: impl IntoIterator<Item = String>,
        pins: &SharedPins,
    ) -> Self {
        let mut files: Vec<_> = files
            .into_iter()
            .map(|relpath| TreeFile {
                relpath,
                recorded: None,
            })
            .collect();
        files.sort_unstable_by(|a, b| a.relpath.as_bytes().cmp(b.relpath.as_bytes()));
        Self {
            name: name.to_owned(),
            root,
            is_file: false,
            files,
            pins: SharedPins::clone(pins),
            says_root: false,
        }
    }

    /// Pins its `local` files in `pins` instead of in [`LOCAL_PINS`].
    pub(crate) fn pin_with(&mut self, pins: &SharedPins) {
        self.pins = SharedPins::clone(pins);
    }

    fn pins(&self) -> std::sync::MutexGuard<'_, Pins> {
        // Every update is one insert: a panic leaves the map whole.
        self.pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    /// **Unverified**: nothing checks a read through it. The path is absolute
    /// and differs per machine, so keep it out of every hash and output.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every file's relpath, sorted by bytes.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|f| f.relpath.as_str())
    }

    fn find(&self, relpath: &str) -> Option<&TreeFile> {
        self.files
            .binary_search_by(|f| f.relpath.as_bytes().cmp(relpath.as_bytes()))
            .ok()
            .and_then(|i| self.files.get(i))
    }

    pub(crate) fn has(&self, relpath: &str) -> bool {
        self.find(relpath).is_some()
    }

    fn file(&self, relpath: &str) -> anyhow::Result<&TreeFile> {
        let none = || NoSuchFile::File {
            asset: self.name.clone(),
            file: relpath.to_owned(),
        };
        self.find(relpath).ok_or_else(|| none().into())
    }

    fn path_of(&self, file: &TreeFile) -> PathBuf {
        if self.is_file {
            self.root.clone()
        } else {
            self.root.join(&file.relpath)
        }
    }

    /// Opens `file`. The error names its path on disk if `says_root` is set, and
    /// its relpath otherwise.
    fn open_regular(&self, file: &TreeFile) -> anyhow::Result<(std::fs::Metadata, std::fs::File)> {
        let path = self.path_of(file);
        match self.says_root {
            true => open_regular(&path, &path),
            false => open_regular(&path, Path::new(&file.relpath)),
        }
    }

    /// The digest and exec bit that `file` must have: the store's, or for a
    /// `local` file the ones pinned on first request.
    fn expected(&self, file: &TreeFile) -> anyhow::Result<([u8; 32], bool)> {
        if let Some(recorded) = file.recorded {
            return Ok(recorded);
        }
        let path = self.path_of(file);
        if let Some(pinned) = self.pins().get(&path) {
            return Ok(*pinned);
        }
        let (meta, mut reader) = self
            .open_regular(file)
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
        Ok(*self.pins().entry(path).or_insert(got))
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

    /// One digest (64 lowercase hex) over every file under `prefix`, which is a
    /// directory relpath, or `""` for the whole tree. It covers each file's
    /// relpath, sha256 and exec bit, in byte order. So it changes when a file is
    /// added, removed or edited, or when its exec bit changes. For a component
    /// that lists a directory. A `prefix` holding no file is an error.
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
        let (meta, inner) = self.open_regular(file).with_context(|| label.clone())?;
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
        let file = self.file(relpath)?;
        let path = self.path_of(file);
        if file.recorded.is_none() && !self.pins().contains_key(&path) {
            // Read the file once, and pin what was read. With one read to pin and another to
            // return the content, an edit between the two would fail the call.
            let label = || format!("asset {} file {relpath:?}", self.name);
            let (meta, mut from) = self.open_regular(file).with_context(label)?;
            from.read_to_end(&mut out).with_context(label)?;
            let got = (Sha256::digest(&out).into(), executable(&meta));
            if *self.pins().entry(path).or_insert(got) == got {
                return Ok(out);
            }
            // Another caller has pinned different content since the check above.
            out.clear();
        }
        self.open(relpath)?
            .read_to_end(&mut out)
            .with_context(|| format!("asset {} file {relpath:?}", self.name))?;
        Ok(out)
    }
}

fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// Opens `path` if it is a regular file, and never through a symlink. An error
/// names the file as `said`.
fn open_regular(path: &Path, said: &Path) -> anyhow::Result<(std::fs::Metadata, std::fs::File)> {
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("stat {}", said.display()))?;
    if !meta.is_file() {
        anyhow::bail!("{} is not a regular file", said.display());
    }
    let file = std::fs::File::open(path).with_context(|| format!("open {}", said.display()))?;
    Ok((meta, file))
}

/// The error of a read when the file is not there. A file that is unreadable or
/// breaks the rules has another error. Find it with
/// `error.downcast_ref::<NoSuchFile>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum NoSuchFile {
    /// The guest was not given the asset.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    Asset {
        plugin: String,
        path: String,
        asset: String,
    },
    /// The asset has no such file.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    File { asset: String, file: String },
}

impl std::fmt::Display for NoSuchFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Asset {
                plugin,
                path,
                asset,
            } => write!(
                f,
                "plugin {plugin} has no file {path:?} at start: only the assets that its entries \
                 name are there, and {asset:?} is none of them"
            ),
            Self::File { asset, file } => write!(f, "asset {asset} has no file {file:?}"),
        }
    }
}

impl std::error::Error for NoSuchFile {}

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
    use plugin_abi::convert::asset::{Asset, Entry, Facts};
    use std::os::unix::fs::PermissionsExt as _;

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }

    fn stored(root: &Path, files: &[(&str, &[u8], bool)]) -> PluginTree {
        let files = files
            .iter()
            .map(|(rel, bytes, x)| (*rel, Some(Sha256::digest(bytes).into()), *x));
        directory("src", root, files)
    }

    fn directory<'a>(
        name: &str,
        root: &Path,
        files: impl IntoIterator<Item = (&'a str, Option<[u8; 32]>, bool)>,
    ) -> PluginTree {
        let files = files.into_iter().map(|(rel, sha256, executable)| Entry {
            path: rel.to_owned(),
            facts: Facts { sha256, executable },
        });
        let asset = Asset::Directory {
            root: root.to_path_buf(),
            files: files.collect(),
        };
        PluginTree::from_asset(name, asset).expect("tree")
    }

    fn read_err(tree: &PluginTree, relpath: &str) -> String {
        match tree.read(relpath) {
            Ok(_) => panic!("{relpath}: the read should fail"),
            Err(err) => format!("{err:#}"),
        }
    }

    /// - `open` checks the bytes it streams against the recorded digest.
    /// - `digest_of` changes when a file is added, removed or edited, or when its
    ///   exec bit changes. It covers only its prefix.
    /// - A `local` file is pinned on its first digest, so an edit after it fails
    ///   the read.
    /// - A file asset is a one-file tree named by the asset.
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
        let local = directory("local", &local_root, [("x", None, false)]);
        assert_eq!(local.digest("x").expect("digest").sha256, sha(b"one"));
        assert_eq!(local.read("x").expect("read"), b"one");
        std::fs::write(local_root.join("x"), "two").expect("edit");
        let err = read_err(&local, "x");
        assert!(err.contains("does not match its recorded digest"), "{err}");
        // Pinned for the process: a new tree of the same file still holds it.
        let again = directory("local", &local_root, [("x", None, false)]);
        assert_eq!(again.digest("x").expect("digest").sha256, sha(b"one"));

        // A file asset: one file, named by the asset, at the root itself.
        let asset = Asset::File {
            path: root.join("d/b"),
            facts: Facts {
                sha256: Some(Sha256::digest(b"b").into()),
                executable: false,
            },
        };
        let file = PluginTree::from_asset("protoc", asset).expect("file asset");
        assert!(file.is_file());
        assert_eq!(file.read("protoc").expect("read"), b"b");
    }
}
