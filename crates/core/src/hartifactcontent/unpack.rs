use crate::hartifactcontent::{Content, StopRead, WalkEntryKind};
use anyhow::Context;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::{Component, Path};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(unix)]
use crate::fsutil::close_ensure_ro_fd;

/// Describe what currently exists at `path` for error messages. Returns a
/// short tag like "file", "dir", "symlink->/foo", or "<none>". Never errors.
fn describe_existing(path: &Path) -> String {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "<none>".to_string(),
        Err(e) => format!("<stat-err: {e}>"),
        Ok(md) => {
            let ft = md.file_type();
            if ft.is_symlink() {
                match fs::read_link(path) {
                    Ok(t) => format!("symlink->{}", t.display()),
                    Err(_) => "symlink->?".to_string(),
                }
            } else if ft.is_dir() {
                "dir".to_string()
            } else if ft.is_file() {
                format!("file({} bytes)", md.len())
            } else {
                format!("{:?}", ft)
            }
        }
    }
}

pub fn unpack(
    content: &dyn Content,
    dst: &Path,
    list_dst: Option<&Path>,
    should_unpack: Option<&dyn Fn(&Path) -> bool>,
) -> anyhow::Result<()> {
    unpack_with_stop(content, dst, list_dst, should_unpack, &|| false)
}

/// [`unpack`], stopping with an error as soon as `stop` reads true.
///
/// `stop` is polled before each entry and on every chunk of an entry's copy
/// (see [`StopRead`]), so a cancelled unpack writes at most the remainder of
/// one chunk after it is asked to stop. The entry being copied is left
/// partial; the caller owns the tree and decides what that means.
///
/// This exists because an unpack runs as a blocking job that outlives its
/// caller's future when that future is dropped: without a stop it keeps
/// writing into a sandbox the next run of the same target may already own.
pub fn unpack_with_stop(
    content: &dyn Content,
    dst: &Path,
    list_dst: Option<&Path>,
    should_unpack: Option<&dyn Fn(&Path) -> bool>,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<()> {
    unpack_inner(content, dst, list_dst, should_unpack, stop, Links::Create)
}

/// [`unpack`], writing only regular files: a symlink member is skipped with
/// a `warn!`, never created. For a tree that must hold nothing but files,
/// where a link member would let a later member (`l -> ..`, then `l/x`)
/// write through it outside `dst`.
pub fn unpack_files_only(
    content: &dyn Content,
    dst: &Path,
    should_unpack: Option<&dyn Fn(&Path) -> bool>,
) -> anyhow::Result<()> {
    unpack_inner(content, dst, None, should_unpack, &|| false, Links::Skip)
}

/// What an unpack does with a symlink member.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Links {
    Create,
    Skip,
}

fn unpack_inner(
    content: &dyn Content,
    dst: &Path,
    list_dst: Option<&Path>,
    should_unpack: Option<&dyn Fn(&Path) -> bool>,
    stop: &dyn Fn() -> bool,
    links: Links,
) -> anyhow::Result<()> {
    let mut list_dst_f = match list_dst {
        Some(p) => Some(io::BufWriter::new(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .with_context(|| format!("open list file {:?} (append)", p))?,
        )),
        None => None,
    };

    // Many entries share a parent dir; `create_dir_all` per entry re-walks those
    // ancestors every time (a measurable chunk of unpack — see ai-docs/PERFORMANCE.md).
    // Skip dirs already created this unpack; only the first entry under a
    // directory pays for its owned path.
    let mut created_dirs: rustc_hash::FxHashSet<std::path::PathBuf> =
        rustc_hash::FxHashSet::default();

    for entry in content
        .walk()
        .with_context(|| format!("walk content for unpack into {:?}", dst))?
    {
        let mut entry =
            entry.with_context(|| format!("read entry while unpacking into {:?}", dst))?;
        if stop() {
            anyhow::bail!(
                "unpack into {:?} stopped before {:?}: the job was cancelled",
                dst,
                entry.path
            );
        }
        if let Some(pred) = should_unpack
            && !pred(&entry.path)
        {
            continue;
        }
        if links == Links::Skip && matches!(entry.kind, WalkEntryKind::Symlink { .. }) {
            tracing::warn!(path = %entry.path.display(), dst = %dst.display(), "symlink member not unpacked: only files are");
            continue;
        }
        // Joined to `dst`, an absolute path replaces it and a `..` climbs out
        // of it. No output needs either: `tar::Builder` refuses to pack them
        // (but for a `..` past a path's first 100 bytes).
        if entry.path.components().any(|c| {
            matches!(
                c,
                Component::RootDir | Component::Prefix(_) | Component::ParentDir
            )
        }) {
            anyhow::bail!(
                "entry {:?} is absolute or has a `..`: unpacking it could write outside {:?}",
                entry.path,
                dst
            );
        }
        let dest = dst.join(&entry.path);
        if let Some(parent) = dest.parent()
            && !created_dirs.contains(parent)
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "create parent dir {:?} for unpack entry {:?} (existing={})",
                    parent,
                    entry.path,
                    describe_existing(parent),
                )
            })?;
            created_dirs.insert(parent.to_path_buf());
        }
        if let Some(ref mut list_f) = list_dst_f {
            writeln!(list_f, "{}", dest.display()).with_context(|| {
                format!("append to list file {:?}", list_dst.expect("Some checked"))
            })?;
        }
        match &mut entry.kind {
            WalkEntryKind::Symlink { target } => {
                if target.is_absolute() {
                    anyhow::bail!(
                        "absolute symlink not allowed when unpacking: {:?} -> {:?}",
                        entry.path,
                        target,
                    );
                }
                #[cfg(unix)]
                {
                    match std::os::unix::fs::symlink(&*target, &dest) {
                        Ok(()) => {}
                        // Inputs can overlap (multiple sources unpack into the
                        // same ws). An identical symlink already in place is a
                        // no-op; only a divergent target is an error.
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            let existing = fs::read_link(&dest).with_context(|| {
                                format!(
                                    "read existing symlink {:?} while unpacking {:?} -> {:?}",
                                    dest, entry.path, target,
                                )
                            })?;
                            if existing != **target {
                                anyhow::bail!(
                                    "symlink {:?} already exists with divergent target: \
                                     existing -> {:?}, unpacking -> {:?}",
                                    dest,
                                    existing,
                                    target,
                                );
                            }
                        }
                        Err(e) => {
                            return Err(e).with_context(|| {
                                format!(
                                    "create symlink {:?} -> {:?} (existing={})",
                                    dest,
                                    target,
                                    describe_existing(&dest),
                                )
                            });
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    anyhow::bail!(
                        "symlink unpack not supported on this platform: {:?} -> {:?}",
                        entry.path,
                        target,
                    );
                }
            }
            WalkEntryKind::File { data, x, .. } => {
                let f = fs::File::create(&dest).with_context(|| {
                    format!(
                        "create unpack dest {:?} (entry={:?}, existing={})",
                        dest,
                        entry.path,
                        describe_existing(&dest),
                    )
                })?;
                let mut dest_file = io::BufWriter::with_capacity(65536, f);
                let mut data = StopRead { inner: data, stop };
                io::copy(&mut data, &mut dest_file)
                    .with_context(|| format!("copy entry data into {:?}", dest))?;
                #[cfg(unix)]
                if *x {
                    dest_file
                        .flush()
                        .with_context(|| format!("flush {:?} before chmod", dest))?;
                    let file = dest_file
                        .into_inner()
                        .with_context(|| format!("unwrap writer for {:?}", dest))?;
                    let mut perms = file
                        .metadata()
                        .with_context(|| format!("stat {:?} for chmod", dest))?
                        .permissions();
                    perms.set_mode(perms.mode() | 0o111);
                    file.set_permissions(perms)
                        .with_context(|| format!("chmod +x {:?}", dest))?;
                    // Executables may be exec'd immediately after unpack; ensure no
                    // writable fd survives to avoid ETXTBSY (rust-lang/rust#114554).
                    close_ensure_ro_fd(file, &dest)
                        .with_context(|| format!("ensure read-only fd for {:?}", dest))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::hartifactcontent::tar::{TarPacker, TarWalker};
    use crate::hartifactcontent::{Content, WalkEntry};
    use std::io::{Cursor, Read};
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct TarBytes(Vec<u8>);

    impl Content for TarBytes {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            Ok(Box::new(Cursor::new(self.0.clone())))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(TarWalker::new(Cursor::new(self.0.clone()))?))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    fn pack_with_symlink(absolute: bool) -> Vec<u8> {
        let src = tempfile::tempdir().expect("src tempdir");
        let target = src.path().join("target.txt");
        std::fs::write(&target, b"hello").unwrap();
        let link = src.path().join("link.txt");
        if absolute {
            let mut buf = Vec::new();
            {
                let mut builder = tar::Builder::new(&mut buf);
                let mut header = tar::Header::new_gnu();
                header.set_size(0);
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                builder
                    .append_link(&mut header, "link.txt", "/pathshouldnotexist")
                    .unwrap();
                builder.finish().unwrap();
            }
            return buf;
        }
        symlink("target.txt", &link).unwrap();
        let mut packer = TarPacker::new();
        packer.create_file(target.to_str().unwrap(), "target.txt");
        packer.create_file(link.to_str().unwrap(), "link.txt");
        let mut buf = Vec::new();
        packer.pack(&mut buf).unwrap();
        buf
    }

    /// One file, `hi`, at whatever path it is given.
    struct OneFile(PathBuf);

    impl Content for OneFile {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            anyhow::bail!("not used")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(std::iter::once(Ok(WalkEntry {
                path: self.0.clone(),
                kind: WalkEntryKind::File {
                    data: Box::new(Cursor::new(b"hi".to_vec())),
                    x: false,
                    size: 2,
                },
            }))))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    /// An entry whose path leaves `dst` is refused before anything is made for
    /// it. Every path here stays inside the test's own directory.
    #[test]
    fn an_entry_that_leaves_the_destination_is_refused() {
        for escape in ["absolute", "..", "in/../.."] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dst = tmp.path().join("dst");
            std::fs::create_dir(&dst).expect("mkdir");
            let path = match escape {
                "absolute" => tmp.path().join("new/escaped"),
                up => Path::new(up).join("new/escaped"),
            };
            let res = unpack(&OneFile(path), &dst, None, None);
            assert!(!tmp.path().join("new").exists(), "{escape}: written out");
            let msg = format!("{:#}", res.expect_err(escape));
            assert!(msg.contains("outside"), "{escape}: {msg}");
            assert!(!dst.join("in").exists(), "{escape}: nothing is created");
        }
    }

    #[test]
    fn unpack_relative_symlink() {
        let buf = pack_with_symlink(false);
        let content = TarBytes(buf);
        let out = tempfile::tempdir().expect("out tempdir");
        unpack(&content, out.path(), None, None).expect("unpack");

        let link_path = out.path().join("link.txt");
        let md = std::fs::symlink_metadata(&link_path).unwrap();
        assert!(md.file_type().is_symlink(), "link.txt must be symlink");
        let read_target = std::fs::read_link(&link_path).unwrap();
        assert_eq!(read_target, PathBuf::from("target.txt"));

        // Symlink resolves to file with the expected content.
        let resolved = std::fs::read(&link_path).unwrap();
        assert_eq!(resolved, b"hello");
    }

    /// Files in nested and shared directories all land, and the list file
    /// holds one `<dest>\n` line per unpacked entry, in walk order, appended
    /// after whatever it already held.
    #[test]
    fn unpack_nested_dirs_and_list_file_bytes() {
        let mut buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut buf);
            for path in ["a/b/c/one", "a/b/two", "a/b/c/three", "top", "d/é/four"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(path.len() as u64);
                header.set_mode(0o644);
                builder
                    .append_data(&mut header, path, path.as_bytes())
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        let out = tempfile::tempdir().expect("out tempdir");
        let list = out.path().join("list.txt");
        std::fs::write(&list, b"prior\n").unwrap();
        let dst = out.path().join("ws");
        unpack(&TarBytes(buf), &dst, Some(&list), None).expect("unpack");

        let mut want = String::from("prior\n");
        for path in ["a/b/c/one", "a/b/two", "a/b/c/three", "top", "d/é/four"] {
            assert_eq!(std::fs::read(dst.join(path)).unwrap(), path.as_bytes());
            want.push_str(&format!("{}\n", dst.join(path).display()));
        }
        assert_eq!(std::fs::read_to_string(&list).unwrap(), want);
    }

    /// `unpack_files_only` writes the files and skips the link member.
    #[test]
    fn unpack_files_only_skips_a_link() {
        let content = TarBytes(pack_with_symlink(false));
        let out = tempfile::tempdir().expect("out tempdir");
        unpack_files_only(&content, out.path(), None).expect("unpack");
        assert_eq!(
            std::fs::read(out.path().join("target.txt")).unwrap(),
            b"hello"
        );
        assert!(std::fs::symlink_metadata(out.path().join("link.txt")).is_err());
    }

    #[test]
    fn unpack_executable_is_runnable() {
        // A +x entry must come out executable, fully closed (no lingering
        // writable fd), and immediately exec'able — see close_ensure_ro_fd /
        // rust-lang/rust#114554.
        let mut packer = TarPacker::new();
        packer.create_raw(b"#!/bin/sh\necho ok\n".to_vec(), "script.sh", true);
        let mut buf = Vec::new();
        packer.pack(&mut buf).unwrap();
        let content = TarBytes(buf);

        let out = tempfile::tempdir().expect("out tempdir");
        unpack(&content, out.path(), None, None).expect("unpack");

        let script = out.path().join("script.sh");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert!(
            mode & 0o111 != 0,
            "script must be executable, mode={mode:o}"
        );

        let output = std::process::Command::new(&script)
            .output()
            .expect("exec unpacked script");
        assert!(
            output.status.success(),
            "script exited non-zero: {output:?}"
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
    }

    #[test]
    fn unpack_existing_identical_symlink_is_noop() {
        // Overlapping inputs unpack into the same dir; re-creating an identical
        // symlink must succeed (idempotent), not fail with EEXIST.
        let buf = pack_with_symlink(false);
        let content = TarBytes(buf);
        let out = tempfile::tempdir().expect("out tempdir");

        unpack(&content, out.path(), None, None).expect("first unpack");
        unpack(&content, out.path(), None, None).expect("second unpack must be idempotent");

        let link_path = out.path().join("link.txt");
        let read_target = std::fs::read_link(&link_path).unwrap();
        assert_eq!(read_target, PathBuf::from("target.txt"));
    }

    #[test]
    fn unpack_existing_divergent_symlink_errors() {
        let buf = pack_with_symlink(false);
        let content = TarBytes(buf);
        let out = tempfile::tempdir().expect("out tempdir");

        // Pre-create link.txt pointing elsewhere; unpack must reject divergence.
        symlink("other.txt", out.path().join("link.txt")).unwrap();

        let err = unpack(&content, out.path(), None, None).expect_err("expected error");
        let msg = format!("{err:#}");
        assert!(msg.contains("divergent target"), "unexpected: {msg}");
    }

    /// `n` one-byte files `f0..f{n-1}`, each yielding `data(i)` as its bytes;
    /// walking entry `trip_at` sets `trip`.
    struct Synth<D: Fn(usize) -> Box<dyn Read> + Send + Sync> {
        n: usize,
        trip_at: usize,
        trip: std::sync::Arc<std::sync::atomic::AtomicBool>,
        data: D,
    }

    impl<D: Fn(usize) -> Box<dyn Read> + Send + Sync> Content for Synth<D> {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            anyhow::bail!("walk only")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new((0..self.n).map(move |i| {
                if i == self.trip_at {
                    self.trip.store(true, std::sync::atomic::Ordering::Release);
                }
                Ok(WalkEntry {
                    path: PathBuf::from(format!("f{i}")),
                    kind: WalkEntryKind::File {
                        data: (self.data)(i),
                        x: false,
                        size: 1,
                    },
                })
            })))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    /// A stop that reads true from entry `k` on writes exactly the entries
    /// before it, and errors.
    #[test]
    fn unpack_stops_between_entries() {
        let trip = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let content = Synth {
            n: 50,
            trip_at: 10,
            trip: std::sync::Arc::clone(&trip),
            data: |_| Box::new(Cursor::new(b"x".to_vec())),
        };
        let out = tempfile::tempdir().expect("out tempdir");
        let stop = || trip.load(std::sync::atomic::Ordering::Acquire);

        let err = unpack_with_stop(&content, out.path(), None, None, &stop)
            .expect_err("a stopped unpack fails");
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        let written = std::fs::read_dir(out.path()).expect("read out").count();
        assert_eq!(written, 10, "only the entries before the stop are written");
        assert!(!out.path().join("f10").exists(), "nothing from the stop on");
    }

    /// One long entry stops within a chunk of the stop, not at its end: the
    /// copy polls it per read.
    #[test]
    fn unpack_stops_inside_a_long_entry() {
        const TOTAL: u64 = 64 << 20;
        const TRIP_AFTER: u64 = 1 << 20;
        /// Yields `TOTAL` bytes and sets `trip` once `TRIP_AFTER` have gone.
        struct Tripwire {
            sent: u64,
            trip: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }
        impl Read for Tripwire {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let left = usize::try_from(TOTAL - self.sent).unwrap_or(usize::MAX);
                let n = left.min(buf.len());
                buf.iter_mut().take(n).for_each(|b| *b = 7);
                self.sent += n as u64;
                if self.sent >= TRIP_AFTER {
                    self.trip.store(true, std::sync::atomic::Ordering::Release);
                }
                Ok(n)
            }
        }

        let trip = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t = std::sync::Arc::clone(&trip);
        let content = Synth {
            n: 1,
            trip_at: usize::MAX,
            trip: std::sync::Arc::clone(&trip),
            data: move |_| {
                Box::new(Tripwire {
                    sent: 0,
                    trip: std::sync::Arc::clone(&t),
                })
            },
        };
        let out = tempfile::tempdir().expect("out tempdir");
        let stop = || trip.load(std::sync::atomic::Ordering::Acquire);

        unpack_with_stop(&content, out.path(), None, None, &stop)
            .expect_err("a stopped unpack fails");
        let len = std::fs::metadata(out.path().join("f0"))
            .expect("the partial entry")
            .len();
        assert!(
            len < 2 * TRIP_AFTER,
            "stopped within a chunk of the trip, not at the end: wrote {len} of {TOTAL}"
        );
    }

    #[test]
    fn unpack_absolute_symlink_errors() {
        let buf = pack_with_symlink(true);
        let content = TarBytes(buf);
        let out = tempfile::tempdir().expect("out tempdir");
        let err = unpack(&content, out.path(), None, None).expect_err("expected error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("absolute symlink not allowed"),
            "unexpected: {msg}"
        );
    }
}
