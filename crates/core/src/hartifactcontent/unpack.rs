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

/// Says what exists at `path`, for error messages: "file(5 bytes)", "dir",
/// "symlink->/foo" or "<none>". It never fails.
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

/// [`unpack`], but it stops with an error as soon as `stop` returns true.
///
/// It calls `stop` before each entry and on every chunk of an entry's bytes (see
/// [`StopRead`]). So after a cancellation it writes at most the rest of one chunk.
/// The entry that it was copying stays incomplete, and the caller must handle that.
///
/// An unpack runs as a blocking job, which continues when the future of its caller
/// is dropped. Without `stop`, it would keep writing into a sandbox that the next
/// run of the same target may already use.
pub fn unpack_with_stop(
    content: &dyn Content,
    dst: &Path,
    list_dst: Option<&Path>,
    should_unpack: Option<&dyn Fn(&Path) -> bool>,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<()> {
    unpack_inner(content, dst, list_dst, should_unpack, stop, Links::Create)
}

/// [`unpack`], but it writes only regular files. It skips a symlink member with a
/// `warn!`. This is for a tree that must hold only files. If the link were created,
/// a later member could write through it outside `dst` (`l -> ..`, then `l/x`).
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

    // The parent directories that this unpack has created. Many entries share a
    // parent, and one `create_dir_all` per entry takes a measurable part of the
    // unpack time (see ai-docs/PERFORMANCE.md). Only the first entry of a directory
    // allocates its path.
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
        // `dst.join` of an absolute path drops `dst`, and a `..` can lead out of
        // it. No output needs either: `tar::Builder` refuses to pack them, except
        // for a `..` after the first 100 bytes of a path.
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
                        // Several inputs unpack into the same directory and may
                        // hold the same symlink. Only a different target is an
                        // error.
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
                    // The file may be executed right after the unpack. That fails
                    // with `ETXTBSY` while any process has it open for writing:
                    // https://github.com/rust-lang/rust/issues/114554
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

    /// One file with the content `hi`, at the given path.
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

    /// An entry whose path leaves `dst` is refused before anything is created for
    /// it. Every path here stays inside the temp dir of the test, so a failure
    /// writes nothing elsewhere.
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

        let resolved = std::fs::read(&link_path).unwrap();
        assert_eq!(resolved, b"hello");
    }

    /// Files in nested and shared directories are all written. The list file gets
    /// one `<dest>\n` line per unpacked entry, in walk order, after the lines that
    /// it already had.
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
        // No writable descriptor of the file may stay open, or the exec fails with
        // `ETXTBSY`. See [`close_ensure_ro_fd`].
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
        // Inputs that hold the same symlink unpack into the same directory. The
        // second one must not fail with `EEXIST`.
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

        symlink("other.txt", out.path().join("link.txt")).unwrap();

        let err = unpack(&content, out.path(), None, None).expect_err("expected error");
        let msg = format!("{err:#}");
        assert!(msg.contains("divergent target"), "unexpected: {msg}");
    }

    /// `n` files, `f0` to `f{n-1}`. The bytes of file `i` are `data(i)`. The walk
    /// sets `trip` when it reaches the entry `trip_at`.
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

    /// When `stop` returns true from one entry on, exactly the entries before it are
    /// written, and the unpack fails.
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

    /// An unpack that is cancelled while it copies a long entry stops within one
    /// chunk and does not run to the end of the entry.
    #[test]
    fn unpack_stops_inside_a_long_entry() {
        const TOTAL: u64 = 64 << 20;
        const TRIP_AFTER: u64 = 1 << 20;
        /// Gives `TOTAL` bytes, and sets `trip` after `TRIP_AFTER` of them.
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
