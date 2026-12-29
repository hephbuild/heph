//! A plugin's asset, read in process under the rules of its tree ([`PluginTree`]).

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use anyhow::Context as _;
use sha2::{Digest as _, Sha256};

/// One file of a [`PluginTree`]: its relpath, sha256 (64 lowercase hex) and
/// exec bit. What a component folds into a def hash for a file it read.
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
    /// The tree the host answered for asset `name`: a file without a digest is
    /// a `local` asset's. For heph's own crates.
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
