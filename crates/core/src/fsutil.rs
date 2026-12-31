//! Small filesystem helpers shared across crates.

use anyhow::Context;
use std::fs;
use std::io;
use std::path::Path;

/// Close `file`, a writable handle to the newly written `path`, and wait until no
/// inherited copy of its descriptor is left. Call this on any file that is about
/// to be `exec`'d.
///
/// Without it, an `exec` of the file can fail with `ETXTBSY`. `File` sets
/// `O_CLOEXEC`, which closes a descriptor only at `execve`. When another thread
/// `fork`s while our handle is open, the child has a writable copy of the
/// descriptor until its own `execve`. We cannot see that copy, and closing our
/// handle does not close it: https://github.com/rust-lang/rust/issues/114554
///
/// A `flock` lock belongs to the *open file description*, which a forked child
/// shares with us. So a lock can tell when the child's copy is gone:
///
/// 1. Take an exclusive lock on the writable descriptor. Every inherited copy
///    then holds it too.
/// 2. Close our descriptor. The lock stays while any inherited copy is open.
/// 3. Open the file read-only and take a shared lock. This blocks until every
///    child has reached `execve`, which closes its copy.
///
/// Our descriptor is closed by then, so no later `fork` can copy it either.
///
/// Limits, the most likely one first:
///
/// - **It does not cover an independent writer.** Another thread or process that
///   opened the same path itself does not hold our lock, so nothing waits for it.
///   Callers must not write to a path that they are about to exec.
/// - **`file` and `path` must name the same inode.** The file is opened again by
///   path. If something renames another file over `path` in between, this waits
///   on the wrong inode and returns too early.
/// - **On NFS it can silently do nothing.** Since Linux 2.6.37, an NFS client
///   emulates `flock` with a POSIX record lock on the whole file, unless the
///   mount has `-o local_lock=flock`. A process owns its record locks, so closing
///   our descriptor drops the exclusive lock. The shared lock then succeeds at
///   once, even while a child holds a writable descriptor. Local filesystems,
///   where heph puts its cache, sandboxes and stage, are not affected.
///
/// It costs two `flock`s and one `open` per file, so callers use it only for
/// executable files. Prefer [`write_executable`], because it is easy to forget
/// this last step after create, write and chmod.
pub fn close_ensure_ro_fd(file: fs::File, path: &Path) -> anyhow::Result<()> {
    // `File::lock` and `lock_shared` do not retry on `EINTR`. The kernel restarts
    // `flock` only when the signal handler has `SA_RESTART`, which tokio's
    // handlers have. A `sigaction` without it would make this fail at random.
    file.lock()
        .with_context(|| format!("flock(exclusive) writable fd {:?}", path))?;
    drop(file);

    let ro = fs::File::open(path).with_context(|| format!("reopen {:?} read-only", path))?;
    // This blocks without a timeout and without cancellation. It waits only
    // while a child is between `fork` and `execve`, which takes microseconds:
    // the descriptor is close-on-exec, and on macOS a `posix_spawn` passes on
    // only what it is told to. If a long-lived child held the descriptor open,
    // this would hang silently, so no caller may pass such a file.
    ro.lock_shared()
        .with_context(|| format!("flock(shared) read-only fd {:?}", path))?;
    drop(ro);
    Ok(())
}

/// Write `bytes` to `path` as an executable (`0o755`) file that is safe to
/// `exec` the moment this returns.
///
/// The steps are create, write, chmod, then [`close_ensure_ro_fd`]. Without the
/// last one, an `exec` of the file can fail with `ETXTBSY`. `unpack` streams its
/// files and calls [`close_ensure_ro_fd`] itself. Every other caller should use
/// this or [`write_executable_with`].
pub fn write_executable(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;

    let mut file = fs::File::create(path).with_context(|| format!("create {:?}", path))?;
    file.write_all(bytes)
        .with_context(|| format!("write {} bytes to {:?}", bytes.len(), path))?;
    finish_executable(file, path)
}

/// [`write_executable`] for content that is streamed and not held in memory.
/// `write` fills the file through a buffered writer.
///
/// When `write` fails, the partly written file stays at `path` and is not
/// executable. The caller decides whether to remove it.
pub fn write_executable_with(
    path: &Path,
    write: impl FnOnce(&mut (dyn io::Write + Send)) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let file = fs::File::create(path).with_context(|| format!("create {:?}", path))?;
    let mut buf = io::BufWriter::with_capacity(256 * 1024, file);
    write(&mut buf)?;
    let file = buf
        .into_inner()
        .map_err(io::IntoInnerError::into_error)
        .with_context(|| format!("flush {:?}", path))?;
    finish_executable(file, path)
}

/// The last steps of both writers: chmod the written `file`, then close it with
/// [`close_ensure_ro_fd`].
fn finish_executable(file: fs::File, path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // This is an `fchmod` on our own handle, before the wait for other
        // writable descriptors.
        file.set_permissions(fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod +x {:?}", path))?;
    }
    close_ensure_ro_fd(file, path)
}

/// An exclusive, advisory, cross-process lock (`flock(2)`) on a file, taken by
/// [`lock_file_exclusive`] and released on drop.
#[derive(Debug)]
pub struct FileLock {
    file: fs::File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Closing the file is not enough: a forked child with an inherited copy
        // of the descriptor would keep the lock until it reaches `execve`.
        drop(self.file.unlock());
    }
}

/// Open the lock file at `path`, or create it, and take an exclusive lock on it.
/// Blocks until any other holder releases it. The lock is advisory and belongs to
/// the open file description.
///
/// There is no timeout: callers hold the lock for a download, and a waiter should
/// wait for that download and not start its own.
pub fn lock_file_exclusive(path: &Path) -> anyhow::Result<FileLock> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open lock file {}", path.display()))?;
    file.lock()
        .with_context(|| format!("flock LOCK_EX on {}", path.display()))?;
    Ok(FileLock { file })
}

/// `remove_dir_all` that also removes read-only directories. The kernel refuses to
/// unlink the children of a read-only directory, such as a `0555` codegen output
/// tree. On `PermissionDenied`, this makes every directory under `dir` `0777` and
/// tries the removal once more.
///
/// It follows `modfetch.MakeDirsReadWrite` of the Go toolchain:
/// https://github.com/golang/go/blob/3c72dd513c30/src/cmd/go/internal/modfetch/fetch.go
pub fn remove_dir_all(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            make_readwrite_tree(dir);
            fs::remove_dir_all(dir)
        }
        other => other,
    }
}

/// Make every directory under `dir` writable (`0777`), so that its contents can be
/// removed. It ignores errors, because the removal after it reports what is still
/// in the way.
///
/// This is the inverse of [`make_readonly_tree`]. Change the two together.
#[cfg(unix)]
pub fn make_readwrite_tree(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fn walk(path: &Path) {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => return,
        };
        if !meta.is_dir() {
            return;
        }
        drop(fs::set_permissions(path, fs::Permissions::from_mode(0o777)));
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            walk(&entry.path());
        }
    }

    walk(dir);
}

#[cfg(not(unix))]
pub fn make_readwrite_tree(_dir: &Path) {}

/// Copy the tree at `from` to `to`, and create `to` and its parents.
///
/// - `copy` copies each file. Production passes
///   `|f, t| std::fs::copy(f, t).map(drop)`, and a test can pass one that fails.
/// - A symlink becomes a symlink and is never followed. So a link out of the tree
///   does not copy what it points at.
/// - Everything else (a fifo, a socket, a device) is skipped. Opening a fifo to
///   copy it would block until a writer opens it.
#[cfg(unix)]
pub fn copy_tree(
    from: &Path,
    to: &Path,
    copy: fn(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("listing {}", from.display()))? {
        let entry = entry.with_context(|| format!("listing {}", from.display()))?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let ft = entry
            .file_type()
            .with_context(|| format!("reading the type of {}", src.display()))?;
        if ft.is_dir() {
            copy_tree(&src, &dst, copy)?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&src)
                .with_context(|| format!("reading the link {}", src.display()))?;
            std::os::unix::fs::symlink(&target, &dst)
                .with_context(|| format!("linking {}", dst.display()))?;
        } else if ft.is_file() {
            copy(&src, &dst)
                .with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
        }
    }
    Ok(())
}

/// Make every file and directory under `root` read-only, as the Go module cache
/// does for downloaded modules. Directories become `0o555`, and files keep their
/// mode without the write bits (`0o222`).
///
/// Children are changed before their parents, so a parent can still be read.
/// Symlinks are skipped, because `set_permissions` would follow them and change
/// the file they point at.
///
/// This is the inverse of [`make_readwrite_tree`]. Change the two together.
#[cfg(unix)]
pub fn make_readonly_tree(root: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fn walk(path: &Path) -> io::Result<()> {
        let md = fs::symlink_metadata(path)?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Ok(());
        }
        if ft.is_dir() {
            for entry in fs::read_dir(path)? {
                walk(&entry?.path())?;
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o555))?;
        } else {
            let mode = md.permissions().mode() & !0o222;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    walk(root)
}

#[cfg(not(unix))]
pub fn make_readonly_tree(_root: &Path) -> io::Result<()> {
    Ok(())
}

/// A temporary directory that is removed on drop even when it holds a
/// read-only tree.
///
/// `tempfile::TempDir` removes itself with `std::fs::remove_dir_all`, which cannot
/// unlink the children of a `0555` directory. Every staged or cached tree is
/// sealed that way ([`make_readonly_tree`]). `tempfile` also ignores the error, so
/// a test that stages anything would leave its whole directory in `$TMPDIR`, with
/// a Go toolchain (about 240 MB) in some.
///
/// This type removes itself with [`remove_dir_all`], which restores the write bits
/// and tries again. It logs a removal that still fails.
///
/// Use it, through [`tempdir`], for any directory an engine, a stage or a
/// cache writes into.
#[derive(Debug)]
pub struct TempDir {
    path: std::path::PathBuf,
}

/// Create a [`TempDir`] in the system temp directory.
pub fn tempdir() -> io::Result<TempDir> {
    tempfile::tempdir().map(TempDir::from)
}

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl From<tempfile::TempDir> for TempDir {
    /// Takes over the removal from `dir`, whose own drop cannot remove a
    /// read-only tree.
    fn from(dir: tempfile::TempDir) -> Self {
        Self { path: dir.keep() }
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        match remove_dir_all(&self.path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                tracing::warn!(path = %self.path.display(), error = %err, "removing temp dir");
            }
            _ => {}
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::io::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    /// If [`close_ensure_ro_fd`] has not returned after this time, it blocks. One
    /// that does not block returns in microseconds.
    const STILL_BLOCKED: Duration = Duration::from_millis(200);
    /// [`close_ensure_ro_fd`] must return within this time once the descriptor is
    /// closed. Only a hang takes longer.
    const RELEASE: Duration = Duration::from_secs(10);

    /// A copy cannot read a socket or a fifo. They must not fail the copy.
    #[test]
    fn copy_tree_copies_files_keeps_links_and_skips_specials() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (tmp.path().join("a"), tmp.path().join("x/b"));
        fs::create_dir_all(src.join("d")).expect("mkdir");
        fs::write(src.join("d/f"), b"x").expect("write");
        std::os::unix::fs::symlink("/somewhere/else", src.join("link")).expect("symlink");
        let _listener =
            std::os::unix::net::UnixListener::bind(src.join("sock")).expect("bind a socket");

        copy_tree(&src, &dst, |f, t| fs::copy(f, t).map(drop)).expect("copy");

        assert_eq!(fs::read(dst.join("d/f")).expect("read"), b"x");
        assert_eq!(
            fs::read_link(dst.join("link")).expect("still a link"),
            Path::new("/somewhere/else")
        );
        assert!(!dst.join("sock").exists(), "a socket is skipped");
    }

    /// Create a tree in `dir` and seal it with [`make_readonly_tree`], as a stage
    /// does.
    fn sealed_tree_in(dir: &Path) -> std::path::PathBuf {
        let tree = dir.join("stage/__pkg_t/hash/sdk/bin");
        fs::create_dir_all(&tree).expect("mkdir");
        fs::write(tree.join("go"), b"x").expect("write");
        make_readonly_tree(&dir.join("stage/__pkg_t")).expect("seal");
        dir.to_path_buf()
    }

    /// This is why [`TempDir`] exists: the drop of `tempfile`'s own type leaves a
    /// sealed tree, and everything around it, behind. If this test fails,
    /// `tempfile` can remove read-only trees and [`TempDir`] is not needed.
    #[test]
    fn tempfile_tempdir_leaks_a_sealed_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = sealed_tree_in(dir.path());
        drop(dir);
        assert!(path.exists(), "tempfile removed a read-only tree");
        make_readwrite_tree(&path);
        fs::remove_dir_all(&path).expect("clean up the leak this test made");
    }

    #[test]
    fn tempdir_removes_a_sealed_tree() {
        let dir = tempdir().expect("tempdir");
        let path = sealed_tree_in(dir.path());
        drop(dir);
        assert!(!path.exists(), "{} left behind", path.display());
    }

    /// After the conversion, only [`TempDir`] removes the directory, and not
    /// `tempfile`.
    #[test]
    fn a_converted_tempfile_dir_is_removed_with_its_sealed_tree() {
        let dir = TempDir::from(tempfile::tempdir().expect("tempdir"));
        let path = sealed_tree_in(dir.path());
        drop(dir);
        assert!(!path.exists(), "{} left behind", path.display());
    }

    fn write_script(path: &Path) -> fs::File {
        let mut file = fs::File::create(path).expect("create");
        file.write_all(b"#!/bin/sh\necho ok\n").expect("write");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        file
    }

    /// Spawn a child that holds a *duplicate* of `file`'s descriptor, as a `fork`
    /// during our write would leave one. `dup` clears `O_CLOEXEC` and shares the
    /// open file description. So the child keeps a writable descriptor of the file
    /// after its own `execve`.
    ///
    /// The child blocks on `read`, a shell builtin, so it needs nothing from
    /// `$PATH`. It exits when the returned stdin is dropped, so the test controls
    /// the release and needs no sleep.
    fn spawn_fd_holder(file: &fs::File) -> (Child, ChildStdin) {
        let raw = file.as_raw_fd();
        // SAFETY: pre_exec runs between fork and exec; only async-signal-safe
        // syscalls (`dup`) are invoked, and the error path uses
        // `Error::last_os_error` (`from_raw_os_error`), which does not allocate.
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "`pre_exec` and the `dup` inside its closure cannot be split in place: the closure body inherits the enclosing unsafe context, so a nested `unsafe` around the `dup` is `unused_unsafe`. The SAFETY comment above covers both operations."
        )]
        let mut child = unsafe {
            Command::new("/bin/sh")
                .arg("-c")
                .arg("read x")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .pre_exec(move || {
                    if libc::dup(raw) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                })
                .spawn()
        }
        .expect("spawn fd holder");
        let stdin = child.stdin.take().expect("holder stdin");
        (child, stdin)
    }

    /// While a child holds an inherited writable descriptor,
    /// [`close_ensure_ro_fd`] must not return. When the descriptor is closed, it
    /// must return, and the file must then run.
    ///
    /// The test checks the wait and not `ETXTBSY`, which only Linux enforces. So
    /// it can fail on all supported targets. With a plain `drop(file)` instead,
    /// the first `recv_timeout` succeeds and the test fails.
    #[test]
    fn close_ensure_ro_fd_waits_for_a_forked_childs_writable_fd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("prog.sh");
        let file = write_script(&script);
        let (mut holder, holder_stdin) = spawn_fd_holder(&file);

        let (tx, rx) = mpsc::channel();
        let barrier = {
            let script = script.clone();
            std::thread::spawn(move || {
                let r = close_ensure_ro_fd(file, &script);
                let _ = tx.send(());
                r
            })
        };

        assert!(
            matches!(
                rx.recv_timeout(STILL_BLOCKED),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "close_ensure_ro_fd returned while a forked child still held a writable \
             fd for the file; an exec of it can still fail with ETXTBSY"
        );

        // Closing the pipe ends the child, which closes the last writable
        // descriptor. `close_ensure_ro_fd` must return now, and not before.
        drop(holder_stdin);
        holder.wait().expect("reap fd holder");
        rx.recv_timeout(RELEASE)
            .expect("barrier must return once the last writable fd is gone");
        barrier
            .join()
            .expect("barrier thread")
            .expect("barrier failed");

        let out = Command::new(&script).output().expect("exec");
        assert!(out.status.success(), "exec after barrier failed: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    /// An open writable descriptor makes `execve` fail with `ETXTBSY`, and closing
    /// all of them fixes it. Only Linux enforces `ETXTBSY`, so only Linux can show
    /// the failure. heph behaves the same on all targets.
    ///
    /// This does *not* test the child's descriptor alone: during the first exec,
    /// this process still has its own writable `file`, and each of the two is
    /// enough for `ETXTBSY`. It also does not test the *wait*, because the child
    /// has already exited. The test before this one covers both.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_writable_fd_makes_exec_fail_until_the_barrier_clears_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("prog.sh");
        let file = write_script(&script);
        let (mut holder, holder_stdin) = spawn_fd_holder(&file);

        let err = Command::new(&script)
            .output()
            .expect_err("exec must fail while a writable fd for the file is open");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ETXTBSY),
            "expected ETXTBSY, got: {err}"
        );

        drop(holder_stdin);
        holder.wait().expect("reap fd holder");
        close_ensure_ro_fd(file, &script).expect("barrier");

        let out = Command::new(&script).output().expect("exec after barrier");
        assert!(out.status.success(), "exec after barrier failed: {out:?}");
    }

    /// The tests above cover its [`close_ensure_ro_fd`] step. This test cannot,
    /// because `write_executable` opens the descriptor itself, and the guarantee
    /// does not cover a descriptor that something else opened.
    #[test]
    fn write_executable_writes_a_runnable_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("tool");

        write_executable(&script, b"#!/bin/sh\necho ok\n").expect("write_executable");

        let mode = fs::metadata(&script).expect("stat").permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "must be executable, mode={mode:o}");
        let out = Command::new(&script).output().expect("exec");
        assert!(out.status.success(), "exec failed: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    #[test]
    fn write_executable_truncates_a_longer_previous_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("tool");

        write_executable(&script, b"#!/bin/sh\necho aaaaaaaaaaaaaaaaaaaa\n").expect("first");
        write_executable(&script, b"#!/bin/sh\necho ok\n").expect("second");

        let out = Command::new(&script).output().expect("exec");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    /// The content is written in many small writes and is larger than the writer's
    /// buffer.
    #[test]
    fn write_executable_with_streams_a_runnable_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("tool");
        // A comment line longer than the 256 KiB buffer, so that the test covers
        // both the flush and the writes that bypass the buffer.
        let filler = vec![b'#'; 300 * 1024];

        write_executable_with(&script, |w| {
            w.write_all(b"#!/bin/sh\n")?;
            for chunk in filler.chunks(1000) {
                w.write_all(chunk)?;
            }
            w.write_all(b"\necho ok\n")?;
            Ok(())
        })
        .expect("write_executable_with");

        let mode = fs::metadata(&script).expect("stat").permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "must be executable, mode={mode:o}");
        assert_eq!(
            fs::metadata(&script).expect("stat").len(),
            (10 + filler.len() + 9) as u64
        );
        let out = Command::new(&script).output().expect("exec");
        assert!(out.status.success(), "exec failed: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    /// The partly written file stays, without the exec bit.
    #[test]
    fn write_executable_with_returns_the_writers_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("tool");

        let err = write_executable_with(&script, |w| {
            w.write_all(b"#!/bin/sh\n")?;
            anyhow::bail!("download interrupted")
        })
        .expect_err("the writer failed");

        assert_eq!(format!("{err:#}"), "download interrupted");
        let mode = fs::metadata(&script).expect("stat").permissions().mode();
        assert_eq!(mode & 0o111, 0, "a failed write must not be executable");
    }

    #[test]
    fn lock_file_exclusive_blocks_until_the_holder_drops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("download.lock");

        let held = lock_file_exclusive(&path).expect("first lock");
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || {
                let lock = lock_file_exclusive(&path).expect("second lock");
                tx.send(()).expect("send");
                lock
            }
        });

        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "the second lock must wait for the first"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the second lock is taken once the first is dropped");
        let second = waiter.join().expect("waiter");

        // While the second guard lives, another descriptor cannot take the lock.
        let probe = fs::File::open(&path).expect("open probe");
        assert!(
            matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock)),
            "the second guard holds the lock"
        );
        drop(second);
        probe.try_lock().expect("released on drop");
    }

    /// The error must name the step that failed. If [`close_ensure_ro_fd`] ignored
    /// a missing file, it would wait for nothing, and `ETXTBSY` failures could come
    /// back without a failing test.
    #[test]
    fn close_ensure_ro_fd_errors_when_the_file_vanishes_before_the_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("prog.sh");
        let file = write_script(&script);
        fs::remove_file(&script).expect("unlink");

        let err = close_ensure_ro_fd(file, &script).expect_err("must not succeed");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("reopen"),
            "error must name the step, got: {msg}"
        );
    }
}
