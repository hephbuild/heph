//! Off-tokio subprocess pipeline.
//!
//! On macOS, every step of the subprocess lifecycle (spawn, stdin pump,
//! stdout/stderr drain, wait, kill) runs on `posix_spawn` (`posix_macos`; a few
//! children still on `std::process`) + `std::thread` + blocking channels:
//! `crossbeam_channel` for the output, `std::sync::mpsc` for the exit status.
//! The only point that touches the tokio runtime is the final boundary, where
//! the calling task synchronously parks via
//! `block_in_place(|| rx.recv_timeout(..))` on the channel.
//!
//! **Lost wakes on macOS.** Tokio wakes a task from another thread through
//! `mio::Waker`, which on macOS triggers a `kqueue` `EVFILT_USER` event. Under
//! heavy concurrent load such a wake is sometimes lost. The task is then never
//! polled again, and the build hangs with no CPU use and no error. Both
//! channels wake the parked thread directly through the kernel, so that wake
//! cannot be lost. Nothing in this module may introduce a cross-thread tokio
//! wake.
//!
//! **`yield_now` can also be a cross-thread wake.** It is local only while the
//! task still holds a core. After a `block_in_place`, another thread has
//! usually taken the core. `Context::defer` then falls through to
//! `wake_by_ref` → `push_remote_task` → `notify_parked_remote` → `mio::Waker`
//! → `EVFILT_USER`, which is the wake that can be lost, and nothing retries it.
//! So do not make a blocking wait here interruptible by yielding between
//! slices. Make it end on a flag instead. See [`OutputReader`].
//!
//! Linux does not have this problem (`epoll` + `pidfd`, no `EVFILT_USER`), so
//! it uses `tokio::process` directly.
//!
//! Public surface:
//! - [`Spec`]: declarative description of a child to spawn.
//! - [`output`]: batch. Spawn, capture stdout/stderr, wait, return `Output`.
//! - [`spawn`]: low-level. Returns a [`Handle`] for streaming + stdin pump.
//! - [`OutputReader`]: the streaming consumer. One reader carries *both* of
//!   the child's output streams, tagged with a [`StreamId`].

use hcore::hasync::Cancellable;
use std::ffi::OsString;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Output, Stdio};

#[cfg(target_os = "macos")]
mod imp_macos;
#[cfg(target_os = "macos")]
use imp_macos as imp;
#[cfg(target_os = "macos")]
mod posix_macos;

#[cfg(not(target_os = "macos"))]
mod imp_linux;
#[cfg(not(target_os = "macos"))]
use imp_linux as imp;

/// Standard chunk size for pipe drains in streaming mode.
pub const CHUNK_SIZE: usize = 8192;

/// How many [`CHUNK_SIZE`] chunks the *streaming* drain may run ahead of its
/// consumer before the child is made to wait.
///
/// Only the macOS backend has a buffer to bound: it reads the pipes on
/// dedicated threads and hands chunks over a `crossbeam_channel`. Without a
/// bound, a child that is faster than its consumer puts its entire output in
/// the parent's memory. With one, the drain thread blocks in `send` and stops
/// reading, the pipe fills, and the child blocks in `write(2)`. Linux behaves
/// the same without a bound: its only buffer is the 64 KiB kernel pipe, which
/// `ChunkReader` reads directly. The two backends differ only in buffer size.
///
/// The bound counts **messages**, not bytes. The maximum is 64 chunks of at
/// most [`CHUNK_SIZE`]: 512 KiB per child on top of the kernel pipe. For
/// `2·ncpu` concurrent targets that is ~10 MiB on a 10-core machine and
/// ~64 MiB on a 64-core one. A consumer that keeps up leaves 0–2 messages in
/// the channel, so a normal run stays far below the maximum.
///
/// The number limits memory. It does not smooth out a slow consumer: 512 KiB
/// is ~5 ms of work for one that writes each chunk to an open log file. A
/// line-buffered child blocks after 64 small writes, whatever their size.
///
/// The batch [`output`] path is deliberately **not** bounded. See
/// [`Handle::take_output`].
pub const STREAM_DRAIN_CHUNKS: usize = 64;

/// Which of a child's two output streams a chunk came from.
///
/// Both streams arrive through a single [`OutputReader`], so the tag is how a
/// consumer routes a chunk to the right sink. The streams are merged because a
/// reader per stream blocks its whole task on macOS, so a quiet stream would
/// hold up the other one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamId {
    Stdout,
    Stderr,
}

impl std::fmt::Display for StreamId {
    /// The conventional lowercase names. Diagnostics use this and not the
    /// `Debug` form, which callers must not match on.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match *self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        })
    }
}

/// How long a child has to exit after a cancellation `SIGINT` before it gets a
/// `SIGKILL`. As with a Ctrl-C in a terminal, the child and its descendants can
/// clean up and exit. The `SIGKILL` keeps a child that ignores the interrupt
/// from blocking the runtime.
pub const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the stdout/stderr drains may go on *after* the child has been
/// reaped.
///
/// When the child exits, everything it wrote is either already read or in the
/// pipe buffer (64 KiB). Normally the drain reads that tail and gets EOF. But a
/// descendant can inherit the write end and keep it open: `go list` starts
/// `git`, which starts a `git credential-cache--daemon` that lives for 900 s.
/// The drain then gets no EOF. Without a bound the caller waits until the
/// daemon exits, and Ctrl-C does not help, because no cancellation token
/// covers that read.
///
/// After this time the drains are abandoned and whatever was collected is
/// returned, with a `tracing::warn!` carrying the pid and the byte counts.
///
/// Whether abandoning a drain can lose the child's own output depends on the
/// backend:
///
/// - **Linux**: it cannot. `tokio::time::timeout` polls the readers before it
///   polls the delay, and a reader loops until the pipe returns `EAGAIN`. So
///   the last poll before the timeout has emptied the pipe. Anything lost was
///   written after the child was reaped *and* after the pipe was empty, so a
///   descendant wrote it.
/// - **macOS**: it is very unlikely, but possible. Drain threads do the
///   reading, and an `AtomicBool` checked against a wall clock says when they
///   are done. A drain thread that gets no CPU for the whole time looks the
///   same as one blocked on a descendant. It has two windows (500 ms,
///   `killpg`, 500 ms) for a 64 KiB tail that needs a few `read`s, a margin of
///   ~4 orders of magnitude. Only a backend without drain threads would
///   exclude the loss.
pub const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);

/// Stdio configuration variants supported by [`Spec`]. Mirrors
/// `std::process::Stdio` but is `Clone` so a `Spec` can be inspected /
/// retried without consuming inherited fds.
pub enum StdioSpec {
    Null,
    Inherit,
    Piped,
    /// Take ownership of an existing fd (used for PTY slave inheritance).
    Fd(OwnedFd),
}

impl StdioSpec {
    fn into_stdio(self) -> Stdio {
        match self {
            StdioSpec::Null => Stdio::null(),
            StdioSpec::Inherit => Stdio::inherit(),
            StdioSpec::Piped => Stdio::piped(),
            StdioSpec::Fd(fd) => Stdio::from(fd),
        }
    }
}

/// Declarative spec for spawning a child process.
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Cleared environment (`env_clear`) populated from this list. The driver
    /// is responsible for selecting which host env vars to pass through.
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub stdin: StdioSpec,
    pub stdout: StdioSpec,
    pub stderr: StdioSpec,
    /// If true, the child is started as a session leader (`setsid`, so pgid ==
    /// pid). Required for PTY ctty assignment and for the supervisor's `killpg`
    /// to reap the whole tree.
    pub setsid: bool,
    /// If true, `pre_exec` calls `ioctl(0, TIOCSCTTY, 0)` to make the child's
    /// controlling terminal point at the inherited stdin fd. Only meaningful
    /// when `stdin` was set to a PTY slave fd.
    pub ctty: bool,
}

/// Batch run: spawn, capture stdout/stderr to `Vec<u8>`, wait, return.
///
/// `cancel` sends `SIGINT` to the child (and its pgid if `spec.setsid` is set),
/// then `SIGKILL` after [`CANCEL_GRACE`]. The function still waits for the
/// kernel to confirm the exit before returning the cancel error.
pub async fn output(spec: Spec, cancel: &(dyn Cancellable + Send + Sync)) -> io::Result<Output> {
    imp::output(spec, cancel).await
}

/// Low-level spawn returning a [`Handle`] with a merged [`OutputReader`] and
/// an optional stdin pump. Used for streaming output (pluginexec) where the
/// caller wants chunks delivered to a log file and a TUI as the child writes
/// them.
///
/// The drain is bounded ([`STREAM_DRAIN_CHUNKS`]). A consumer that stalls makes
/// the child wait and does not grow the parent's heap.
pub fn spawn(spec: Spec) -> io::Result<Handle> {
    imp::spawn(spec)
}

/// Start the process supervisor before `program` is spawned, so the child never
/// exists without one (it starts lazily; see `process_supervisor::init`).
///
/// On failure the child is not spawned, and the error names the program and
/// says what to check. The start is a `posix_spawn` of heph itself, so the
/// usual cause is a descriptor or process limit. The error's kind is `Other`:
/// some callers render `NotFound` as "not on PATH", which would report a
/// missing supervisor binary as a missing `program`.
fn ensure_supervisor_for(program: &std::path::Path) -> io::Result<()> {
    crate::process_supervisor::ensure_started().map_err(|e| {
        io::Error::other(format!(
            "not spawning {program:?}: {e}\n\
             hint: heph cannot track child processes without its supervisor; \
             check `ulimit -n` and the process limit (`ulimit -u`)"
        ))
    })
}

/// The command `spec` describes, ready to spawn, and whether the child will
/// lead its own process group (`spec.setsid`). The process supervisor is
/// started before this returns (see [`ensure_supervisor_for`]), so the
/// caller only has to spawn it.
///
/// Linux spawns everything from this builder. macOS does so only for what
/// `posix_macos` leaves to a `fork`. The test `a_child_is_started_as_std_does`
/// there checks that the child gets the same either way.
fn build_command(spec: Spec) -> io::Result<(std::process::Command, bool)> {
    use std::os::unix::process::CommandExt as _;

    let Spec {
        program,
        args,
        env,
        cwd,
        stdin,
        stdout,
        stderr,
        setsid,
        ctty,
    } = spec;
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(&cwd)
        .stdin(stdin.into_stdio())
        .stdout(stdout.into_stdio())
        .stderr(stderr.into_stdio());
    crate::descriptors::pass_only_stdio(&mut cmd);

    if setsid || ctty {
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "pre_exec + setsid + ioctl must share one unsafe context"
        )]
        // SAFETY: pre_exec runs between fork and exec; only async-signal-safe
        // syscalls (setsid, ioctl) are invoked.
        unsafe {
            cmd.pre_exec(move || {
                if setsid && libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if ctty && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    // The supervisor must be up before the child exists, or a hard kill of heph
    // in between would leave it unreaped (it starts lazily; see
    // `process_supervisor::init`).
    ensure_supervisor_for(&program)?;
    Ok((cmd, setsid))
}

pub use imp::{Handle, OutputReader, StdinPump};

impl Handle {
    /// Wait for the child to exit on a task of its own, cancelling via
    /// `cancel` (SIGINT → grace → SIGKILL). Returns the join handle.
    ///
    /// Waiting and reading the child's output must not share a task. On macOS
    /// both park the worker in `block_in_place`, and the wait's park ends only
    /// when the child exits. With a `join!` of the two, nothing drains the
    /// pipes, the child blocks in `write(2)` once they are full, and it never
    /// exits: a deadlock. The only public wait spawns its own task, so a
    /// caller cannot make this mistake. `wait_or_cancel` stays private for
    /// [`output`], which has no concurrent reader.
    ///
    /// `cancel` is an `Arc` rather than a borrow because the task outlives the
    /// caller's frame.
    pub fn spawn_wait(
        self,
        cancel: std::sync::Arc<dyn Cancellable + Send + Sync>,
    ) -> tokio::task::JoinHandle<io::Result<std::process::ExitStatus>> {
        tokio::spawn(async move { self.wait_or_cancel(cancel.as_ref()).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use std::time::{Duration, Instant};

    /// Whether the child gets its own session (`setsid`). Only then can the
    /// supervisor's `killpg` reach a descendant. The real callers of
    /// [`output`] use `Inherited`; `Own` is for streaming callers such as
    /// `pluginexec`.
    #[derive(Clone, Copy)]
    enum Session {
        Own,
        Inherited,
    }

    /// Locate a tool without assuming an FHS layout. `/bin/sh` exists on every
    /// supported system, NixOS included, but `/bin/sleep` does not. A test
    /// whose tool is missing is skipped, because a bare `ENOENT` looks like a
    /// broken test.
    fn find_tool(name: &str) -> Option<PathBuf> {
        let direct = PathBuf::from("/bin").join(name);
        if direct.exists() {
            return Some(direct);
        }
        std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join(name))
            .find(|p| p.exists())
    }

    fn sh_spec(session: Session, script: &str) -> Spec {
        Spec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            env: Vec::new(),
            cwd: PathBuf::from("/"),
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Piped,
            stderr: StdioSpec::Piped,
            setsid: matches!(session, Session::Own),
            ctty: false,
        }
    }

    /// A child is not given a pipe another thread is in the middle of opening
    /// (`descriptors`): the pipe ends while the child is still running.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_is_not_given_a_half_open_pipe() {
        for (name, session) in [("its own", Session::Own), ("heph's", Session::Inherited)] {
            let pipe = crate::descriptors::testing::HalfOpenPipe::open();
            let _child = spawn(sh_spec(session, "exec /bin/sleep 30")).expect("spawn");
            assert!(
                pipe.ends_once_closed(),
                "a child in {name} session holds a stranger's pipe"
            );
        }
    }

    /// How long the backgrounded descendant holds the pipe. Must be well above
    /// [`STRAY_DAEMON_CAP`], so that an unbounded drain clearly exceeds it.
    const STRAY_LIFETIME_SECS: u64 = 30;

    /// Worst-case bounded drain is two windows plus a `killpg` on macOS
    /// (~1s), one window on Linux (~0.5s). 5s leaves room for a loaded CI
    /// runner and is far below the [`STRAY_LIFETIME_SECS`] that an unbounded
    /// drain takes.
    const STRAY_DAEMON_CAP: Duration = Duration::from_secs(5);

    /// `sh` backgrounds a long-lived descendant that inherits stdout/stderr,
    /// runs `body`, then exits. The descendant keeps the pipe write end open
    /// until it exits, so a drain that waits for EOF waits for the descendant
    /// and not for the child.
    fn stray_daemon_script(sleep: &std::path::Path, body: &str) -> String {
        format!(
            "( {} {STRAY_LIFETIME_SECS} ) & {body}; exit 0",
            sleep.display()
        )
    }

    macro_rules! sleep_tool {
        () => {
            match find_tool("sleep") {
                Some(p) => p,
                None => {
                    eprintln!("skipping: no `sleep` on this host");
                    return;
                }
            }
        };
    }

    /// A child that backgrounds a long-lived descendant inheriting
    /// stdout/stderr must not park the wait until that descendant exits.
    ///
    /// Only the macOS backend can fail this: its `wait_or_cancel` calls
    /// `drain_with_deadline`. On Linux the wait does not touch the readers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stray_daemon_does_not_park_wait() {
        let sleep = sleep_tool!();
        let spec = sh_spec(Session::Own, &stray_daemon_script(&sleep, ":"));
        let handle = spawn(spec).expect("spawn");
        let cancel = StdCancellationToken::new();
        let started = Instant::now();
        let status = handle
            .wait_or_cancel(&cancel)
            .await
            .expect("wait should return");
        let elapsed = started.elapsed();

        assert!(status.success(), "child should exit 0; got {status:?}");
        assert!(
            elapsed < STRAY_DAEMON_CAP,
            "wait_or_cancel took {elapsed:?} — the drain join must be bounded",
        );
    }

    /// The batch `output()` API has no cancellation token on the drain side.
    /// With an unbounded drain after the exit, Ctrl-C does nothing and the run
    /// is stuck until the stray descendant exits.
    ///
    /// `Session::Inherited` is what the real callers use. `killpg` cannot
    /// reach the descendant then, so only the deadline ends the wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stray_daemon_does_not_park_output() {
        let sleep = sleep_tool!();
        let script = stray_daemon_script(&sleep, "echo hello; echo problem >&2");
        let spec = sh_spec(Session::Inherited, &script);
        let cancel = StdCancellationToken::new();
        let started = Instant::now();
        let out = output(spec, &cancel).await.expect("output should return");
        let elapsed = started.elapsed();

        assert!(
            out.status.success(),
            "child should exit 0; got {:?}",
            out.status
        );
        // Abandoning the readers must not lose anything the child itself
        // wrote, on either stream.
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "problem\n");
        assert!(
            elapsed < STRAY_DAEMON_CAP,
            "output() took {elapsed:?} — the post-exit drain must be bounded",
        );
    }

    /// The payload is far larger than the 64 KiB pipe buffer, *and* a
    /// descendant holds the pipe open. Every byte is the child's, so the
    /// deadline must not lose any. This fails if the drain is abandoned while
    /// real data is still queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stray_daemon_does_not_truncate_large_output() {
        const PAYLOAD: usize = 1_048_576;
        let sleep = sleep_tool!();
        let script = stray_daemon_script(
            &sleep,
            &format!("yes hello | head -c {PAYLOAD}; yes nope | head -c {PAYLOAD} >&2"),
        );
        let spec = sh_spec(Session::Inherited, &script);
        let cancel = StdCancellationToken::new();
        let started = Instant::now();
        let out = output(spec, &cancel).await.expect("output should return");
        let elapsed = started.elapsed();

        assert_eq!(
            out.stdout.len(),
            PAYLOAD,
            "stdout truncated by the drain bound"
        );
        assert_eq!(
            out.stderr.len(),
            PAYLOAD,
            "stderr truncated by the drain bound"
        );
        assert!(
            out.stdout.iter().all(|&b| b != b'n'),
            "stdout got stderr's bytes"
        );
        assert!(
            elapsed < STRAY_DAEMON_CAP,
            "output() took {elapsed:?} — the post-exit drain must be bounded",
        );
    }

    /// A failing child must still hand back both streams along with its
    /// status.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn output_returns_both_streams_on_failure() {
        let spec = sh_spec(Session::Inherited, "echo out; echo err >&2; exit 3");
        let cancel = StdCancellationToken::new();
        let out = output(spec, &cancel).await.expect("output should return");

        assert_eq!(out.status.code(), Some(3), "status {:?}", out.status);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
    }

    /// Both streams must arrive through the one reader, correctly tagged. When
    /// the first stream ends, the reader must keep serving the other one and
    /// not report EOF for both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn merged_reader_tags_and_outlives_each_stream() {
        // stderr finishes first; stdout keeps going afterwards. A merge that
        // reported EOF on the first `None` would lose "late".
        let spec = sh_spec(
            Session::Own,
            "echo early >&2; exec 2>&-; echo late; echo later",
        );
        let mut handle = spawn(spec).expect("spawn");
        let mut reader = handle.take_output().expect("both streams are piped");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some((stream, chunk)) =
            tokio::time::timeout(Duration::from_secs(5), reader.recv())
                .await
                .expect("merged reader must reach EOF")
                .expect("no read error")
        {
            match stream {
                StreamId::Stdout => stdout.extend_from_slice(&chunk),
                StreamId::Stderr => stderr.extend_from_slice(&chunk),
            }
        }

        assert_eq!(String::from_utf8_lossy(&stderr), "early\n");
        assert_eq!(String::from_utf8_lossy(&stdout), "late\nlater\n");

        let cancel = StdCancellationToken::new();
        let status = handle.wait_or_cancel(&cancel).await.expect("wait");
        assert!(status.success(), "status {status:?}");
    }

    /// The opposite order: stdout ends first. On Linux the two orders are
    /// different arms of the `select!`; on macOS the senders drop in a
    /// different order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn merged_reader_outlives_stdout_too() {
        let spec = sh_spec(
            Session::Own,
            "echo early; exec 1>&-; echo late >&2; echo later >&2",
        );
        let mut handle = spawn(spec).expect("spawn");
        let mut reader = handle.take_output().expect("both streams are piped");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some((stream, chunk)) =
            tokio::time::timeout(Duration::from_secs(5), reader.recv())
                .await
                .expect("merged reader must reach EOF")
                .expect("no read error")
        {
            match stream {
                StreamId::Stdout => stdout.extend_from_slice(&chunk),
                StreamId::Stderr => stderr.extend_from_slice(&chunk),
            }
        }

        assert_eq!(String::from_utf8_lossy(&stdout), "early\n");
        assert_eq!(String::from_utf8_lossy(&stderr), "late\nlater\n");

        let cancel = StdCancellationToken::new();
        let status = handle.wait_or_cancel(&cancel).await.expect("wait");
        assert!(status.success(), "status {status:?}");
    }

    /// Much larger than all the buffers between the child and the consumer:
    /// the 64 KiB kernel pipe plus the macOS drain channel's
    /// [`STREAM_DRAIN_CHUNKS`] × [`CHUNK_SIZE`]. So a child that finishes
    /// while the consumer is stalled proves that the buffering is unbounded.
    const BACKPRESSURE_PAYLOAD: usize = 8 * 1024 * 1024;

    /// When a consumer takes one chunk and then stalls, the child must block
    /// in `write(2)`. Otherwise the parent buffers the child's entire output,
    /// and nothing limits heph's memory when a target prints faster than the
    /// terminal or the log can take.
    ///
    /// Only macOS can fail this. Its drain threads hand chunks over a channel,
    /// and without a bound that channel takes the whole 8 MiB while the
    /// consumer sleeps. On Linux `OutputReader` reads the pipe directly, so
    /// the only buffer is the kernel's 64 KiB.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn streaming_drain_backpressures_a_stalled_consumer() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The child touches this only after the last byte is written, so its
        // absence shows that the child is still writing.
        let marker = dir.path().join("payload-written");
        let spec = sh_spec(
            Session::Own,
            &format!(
                "yes heph | head -c {BACKPRESSURE_PAYLOAD}; : > '{}'",
                marker.display()
            ),
        );
        let mut handle = spawn(spec).expect("spawn");
        let mut reader = handle.take_output().expect("stdout is piped");

        let (stream, first) = tokio::time::timeout(Duration::from_secs(5), reader.recv())
            .await
            .expect("first chunk must arrive promptly")
            .expect("no read error")
            .expect("a chunk, not EOF");
        assert_eq!(stream, StreamId::Stdout);

        // Stall, so that every buffer in the path fills and the child blocks
        // in `write`.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !marker.exists(),
            "child wrote all {BACKPRESSURE_PAYLOAD} bytes while the consumer was stalled — \
             the drain is buffering without limit",
        );

        // Resume. The stall must only delay the child, never lose a byte.
        let mut total = first.len();
        while let Some((stream, chunk)) =
            tokio::time::timeout(Duration::from_secs(30), reader.recv())
                .await
                .expect("resumed reader must reach EOF")
                .expect("no read error")
        {
            assert_eq!(stream, StreamId::Stdout, "child writes nothing to stderr");
            total += chunk.len();
        }
        assert_eq!(total, BACKPRESSURE_PAYLOAD, "backpressure lost bytes");
        assert!(
            marker.exists(),
            "child never finished after the consumer resumed"
        );

        let cancel = StdCancellationToken::new();
        let status = handle.wait_or_cancel(&cancel).await.expect("wait");
        assert!(status.success(), "status {status:?}");
    }

    /// It must be possible to end a reader that waits on a pipe nobody closes,
    /// and what it already delivered must not be lost.
    ///
    /// The child backgrounds a descendant that inherits the pipe write ends
    /// and outlives it, so no EOF comes. On macOS `drain_with_deadline` uses
    /// both windows, cannot reach the descendant with `killpg`
    /// (`Session::Inherited`), and detaches the drain threads **with their
    /// senders still alive**. So the merged channel does not disconnect either.
    ///
    /// # The two backends end the reader differently
    ///
    /// On both, a caller can rely on the reader ending, so the target always
    /// completes. How it ends differs:
    ///
    /// - **Linux**: `recv` is an `AsyncRead` that stays `Pending`, so the
    ///   caller's `timeout`/`select!` drops it. It never ends by itself.
    ///   `pluginexec` ends it with a short drain deadline after the wait.
    /// - **macOS**: the park is a `block_in_place`, which is never `Pending`,
    ///   so no `timeout` can fire and no `select!` can drop it. The reader has
    ///   to end by itself, on the `abandoned` flag. Without that, it blocks
    ///   its worker until the descendant exits.
    ///
    /// The 5 s bound and the spawn are not under test. They turn a reader that
    /// never ends into a failed assertion instead of a hung suite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn detached_drain_ends_the_stream_reader() {
        let sleep = sleep_tool!();
        let spec = sh_spec(Session::Inherited, &stray_daemon_script(&sleep, "echo hi"));
        let mut handle = spawn(spec).expect("spawn");
        let mut reader = handle.take_output().expect("stdout is piped");

        // The wait must not share this task with the reader. See `Handle`.
        let waiter = tokio::spawn(async move {
            let cancel = StdCancellationToken::new();
            handle.wait_or_cancel(&cancel).await
        });
        let status = waiter
            .await
            .expect("wait task")
            .expect("wait should return");
        assert!(status.success(), "status {status:?}");

        // On both backends, what the child itself wrote is queued and comes
        // back, whatever ends the reader afterwards.
        let probe = tokio::spawn(async move {
            let first = reader.recv().await;
            // On macOS this must return by itself. On Linux it never does, and
            // the deadline ends it.
            let then = tokio::time::timeout(Duration::from_secs(2), reader.recv()).await;
            (first, then)
        });
        let (first, then) = tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .expect("the reader pinned its worker: neither it nor a deadline could end it")
            .expect("probe task");

        let (stream, chunk) = first
            .expect("no read error")
            .expect("the queued chunk, not EOF");
        assert_eq!(stream, StreamId::Stdout);
        assert_eq!(String::from_utf8_lossy(&chunk), "hi\n");

        #[cfg(target_os = "macos")]
        assert!(
            then.expect(
                "recv must self-terminate on macOS: a parked `block_in_place` is \
                         never `Pending`, so no deadline can rescue it"
            )
            .expect("no read error")
            .is_none(),
            "the reader must report EOF once the drain is abandoned",
        );
        #[cfg(not(target_os = "macos"))]
        assert!(
            then.is_err(),
            "the reader is expected to stay pending on a pipe held open; ending it is the \
             caller's deadline, got {then:?}",
        );
    }

    /// Cancelling `output()` must return `Err` within the time that the signals
    /// and the drain may take, on both backends. Without a bound on the drain,
    /// it can go on long after the cancel.
    ///
    /// A *separate task* must fire the token, as the Ctrl-C handler does for
    /// the real callers. On macOS `wait_or_cancel` parks its worker in
    /// `block_in_place`, so a canceller `join!`ed onto the same task would
    /// never be polled, and the run would last until the child exits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelled_output_returns_within_budget() {
        let sleep = sleep_tool!();
        let spec = sh_spec(
            Session::Inherited,
            &format!("{} {STRAY_LIFETIME_SECS}", sleep.display()),
        );
        let cancel = std::sync::Arc::new(StdCancellationToken::new());
        let canceller = tokio::spawn({
            let cancel = std::sync::Arc::clone(&cancel);
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancel.cancel();
            }
        });

        let started = Instant::now();
        let res = output(spec, cancel.as_ref()).await;
        let elapsed = started.elapsed();
        canceller.await.expect("canceller task");

        assert!(res.is_err(), "cancelled output must not return Ok");
        // SIGINT, then CANCEL_GRACE, then SIGKILL, then at worst two drain
        // windows on macOS, plus slack for a loaded runner.
        let budget = CANCEL_GRACE + DRAIN_DEADLINE * 2 + Duration::from_secs(3);
        assert!(
            elapsed < budget,
            "cancelled output took {elapsed:?}, budget {budget:?}",
        );
    }

    /// A cancel kills the child's whole group, including a descendant the
    /// SIGINT does not stop. `sh` starts a `&` job with SIGINT ignored, so the
    /// shell dies of the SIGINT while the `sleep` lives on. The `sleep` holds
    /// no pipe, so the drain does not send a `killpg` for it either. Only the
    /// SIGKILL to the group once the shell has exited ends it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_kills_a_descendant_that_ignores_sigint() {
        let sleep = sleep_tool!();
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let script = format!("{} wait", sigint_ignoring_job(&sleep, &pid_file));
        let handle = spawn(sh_spec(Session::Own, &script)).expect("spawn");
        let cancel = std::sync::Arc::new(StdCancellationToken::new());
        let wait = handle.spawn_wait(std::sync::Arc::clone(&cancel) as _);

        let pid = read_pid(&pid_file).await;
        cancel.cancel();
        let res = wait.await.expect("wait task");
        assert!(res.is_err(), "a cancelled wait must not return Ok");
        assert_dies(pid, "the descendant outlived the cancelled run").await;
    }

    /// Dropping a wait during a cancel, before the child has exited, kills the
    /// child's whole group, not just the child. The child ignores the SIGINT
    /// (so the wait is still in its grace when dropped), and so does its `&`
    /// job.
    ///
    /// The runtime must be current-thread. On macOS a multi-thread wait parks
    /// in `block_in_place` until the child exits, so it cannot be dropped
    /// during a cancel. The current-thread wait polls, so it can.
    #[tokio::test]
    async fn dropping_a_cancelled_wait_kills_the_childs_group() {
        let sleep = sleep_tool!();
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let script = format!(
            "trap '' INT; {} wait",
            sigint_ignoring_job(&sleep, &pid_file)
        );
        let handle = spawn(sh_spec(Session::Own, &script)).expect("spawn");
        let child = handle.pid();
        let pid = read_pid(&pid_file).await;

        let cancel = StdCancellationToken::new();
        cancel.cancel();
        // Well inside the grace, so the child is still unreaped when the wait
        // (and the `Handle` it owns) is dropped.
        let res =
            tokio::time::timeout(Duration::from_millis(300), handle.wait_or_cancel(&cancel)).await;
        assert!(
            res.is_err(),
            "the child ignores SIGINT, so the wait must still be in its grace"
        );

        assert_dies(child, "the child outlived its dropped handle").await;
        assert_dies(pid, "the descendant outlived its dropped handle").await;
    }

    /// A `&` job that writes its own pid to `pid_file` once it runs. `sh` starts
    /// every `&` job with SIGINT ignored, so once the pid is written, a
    /// cancel's SIGINT cannot kill it. Its output goes to `/dev/null`, so it
    /// holds no pipe that would make the drain send a `killpg`. Ends in the
    /// `&`, so the caller appends the next command without a `;`.
    fn sigint_ignoring_job(sleep: &std::path::Path, pid_file: &std::path::Path) -> String {
        format!(
            "/bin/sh -c 'echo $$ > \"{}\"; exec {} {STRAY_LIFETIME_SECS}' >/dev/null 2>&1 </dev/null &",
            pid_file.display(),
            sleep.display(),
        )
    }

    async fn read_pid(pid_file: &std::path::Path) -> libc::pid_t {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(pid_file)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "the script never wrote its pid");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait for `pid` to be gone, or a zombie: a killed orphan is reaped by
    /// whichever ancestor adopted it, which the test does not control.
    async fn assert_dies(pid: libc::pid_t, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: signal 0 only checks that the pid exists; nothing is sent.
            let rc = unsafe { libc::kill(pid, 0) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
            if std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z')))
            {
                return;
            }
            assert!(Instant::now() < deadline, "{what} (pid {pid})");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
