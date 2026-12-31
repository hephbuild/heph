//! Linux subprocess pipeline: plain `tokio::process`.
//!
//! Linux uses `epoll` + `pidfd`, so the lost `EVFILT_USER` wakes of macOS (see
//! the [`super`] module docs) do not affect it. It needs no workaround.

use crate::process_supervisor;
use hcore::hasync::Cancellable;
use std::io;
use std::process::{ExitStatus, Output};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, Command};

use super::{CHUNK_SIZE, Spec, StreamId};

/// Single-stream reader. Internal: the streaming consumer takes an
/// [`OutputReader`], which carries both streams. `output` uses the two halves
/// separately because it drives them under one `join!` and needs a result per
/// stream.
struct ChunkReader {
    src: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    buf: Vec<u8>,
}

impl ChunkReader {
    async fn recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.buf.is_empty() {
            self.buf.resize(CHUNK_SIZE, 0);
        }
        let n = self.src.read(&mut self.buf).await?;
        if n == 0 {
            return Ok(None);
        }
        #[expect(
            clippy::indexing_slicing,
            reason = "n <= buf.len() by AsyncRead::read contract"
        )]
        let chunk = self.buf[..n].to_vec();
        Ok(Some(chunk))
    }
}

/// Async reader over **both** of the child's output streams.
///
/// It delivers output under the same contract as the macOS type of the same
/// name. Here each stream is an `AsyncRead` over its pipe, so a `select!` over
/// the two is enough to merge them. There is no buffer in between: when a
/// consumer stops reading, the 64 KiB kernel pipe fills and blocks the child.
/// The bounded drain channel of the macOS backend gives the same behaviour.
///
/// **How it ends differs from macOS.** This `recv` stays `Pending` when a stray
/// descendant holds the write end of the pipe open, so it never ends on its own.
/// The caller must end it with a `timeout` or a `select!`, as the drain that
/// `pluginexec` does after the wait. The macOS reader cannot be dropped while it
/// is parked (`block_in_place` is never `Pending`), so it ends itself on an
/// `abandoned` flag. Neither way works on the other platform.
pub struct OutputReader {
    stdout: Option<ChunkReader>,
    stderr: Option<ChunkReader>,
}

impl OutputReader {
    /// Wait for the next chunk from either stream. Returns `Ok(None)` once
    /// **both** streams have hit EOF.
    ///
    /// Cancel-safe: each arm awaits only `AsyncReadExt::read`, which loses
    /// nothing when its branch is dropped. So a caller can retry a dropped
    /// `recv` without a gap in the stream.
    pub async fn recv(&mut self) -> io::Result<Option<(StreamId, Vec<u8>)>> {
        self.recv_tagged().await.map_err(|(_, e)| e)
    }

    /// [`recv`](Self::recv), with a read error that names the stream it ended.
    /// A caller needs the name when one stream is data and the other is a log.
    /// Cancel-safe in the same way.
    pub async fn recv_tagged(
        &mut self,
    ) -> Result<Option<(StreamId, Vec<u8>)>, (StreamId, io::Error)> {
        loop {
            let (id, res) = match (self.stdout.as_mut(), self.stderr.as_mut()) {
                (None, None) => return Ok(None),
                (Some(out), None) => (StreamId::Stdout, out.recv().await),
                (None, Some(err)) => (StreamId::Stderr, err.recv().await),
                (Some(out), Some(err)) => tokio::select! {
                    r = out.recv() => (StreamId::Stdout, r),
                    r = err.recv() => (StreamId::Stderr, r),
                },
            };
            match res {
                Ok(Some(chunk)) => return Ok(Some((id, chunk))),
                // This stream is done; keep serving the other one.
                Ok(None) => self.close(id),
                Err(e) => {
                    self.close(id);
                    return Err((id, e));
                }
            }
        }
    }

    fn close(&mut self, id: StreamId) {
        match id {
            StreamId::Stdout => self.stdout = None,
            StreamId::Stderr => self.stderr = None,
        }
    }
}

pub struct StdinPump {
    inner: Option<ChildStdin>,
}

impl StdinPump {
    pub async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        match self.inner.as_mut() {
            Some(w) => w.write_all(data).await,
            None => Err(io::Error::other("stdin pump closed")),
        }
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        if let Some(mut w) = self.inner.take() {
            w.shutdown().await
        } else {
            Ok(())
        }
    }
}

/// Live child handle.
///
/// # Invariant: never poll a wait on the same task as [`OutputReader::recv`]
///
/// It is harmless here, because both are ordinary futures. But this is the same
/// public API as on macOS, where it deadlocks. The docs of the macOS `Handle`
/// say why.
pub struct Handle {
    pid: i32,
    /// Spawned with `setsid`, so `pid` is also the id of a group that holds
    /// only the child and its descendants. A cancel kills that group.
    own_group: bool,
    child: Child,
    stdin: Option<StdinPump>,
    stdout: Option<ChunkReader>,
    stderr: Option<ChunkReader>,
    /// Auto-untracks the pid on the supervisor sidecar when the Handle is
    /// dropped. `None` if the supervisor was not initialized (e.g. tests).
    _track_guard: Option<process_supervisor::TrackGuard>,
}

impl Handle {
    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn take_stdin(&mut self) -> Option<StdinPump> {
        self.stdin.take()
    }

    fn take_stdout(&mut self) -> Option<ChunkReader> {
        self.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<ChunkReader> {
        self.stderr.take()
    }

    /// Take the merged stdout+stderr reader. `None` when neither stream was
    /// piped.
    pub fn take_output(&mut self) -> Option<OutputReader> {
        let stdout = self.stdout.take();
        let stderr = self.stderr.take();
        if stdout.is_none() && stderr.is_none() {
            return None;
        }
        Some(OutputReader { stdout, stderr })
    }

    pub(super) async fn wait_or_cancel(
        mut self,
        cancel: &(dyn Cancellable + Send + Sync),
    ) -> io::Result<ExitStatus> {
        tokio::select! {
            res = self.child.wait() => {
                let status = res?;
                // The select is unbiased, so the child's exit can win against
                // a cancel that had already fired. A cancel that comes before
                // the reap must still count as one, as on macOS, which looks
                // at the token only once the child is reaped.
                if cancel.is_cancelled() {
                    self.kill_what_is_left();
                    return Err(io::Error::other("cancelled"));
                }
                Ok(status)
            }
            _ = cancel.cancelled() => {
                // Graceful: SIGINT the child (and its pgid) first, then give
                // it a grace window to exit before escalating to SIGKILL.
                process_supervisor::interrupt_child(self.pid);
                // The grace deadline is a `thread::sleep` on the blocking pool,
                // not `tokio::time`. A Ctrl-C can race the teardown of the
                // runtime, and a timer polled then panics with "context found,
                // but it is being shutdown". `child.wait()` uses the IO driver
                // (pidfd/epoll), so nothing here touches the time driver.
                let grace = tokio::task::spawn_blocking(|| {
                    std::thread::sleep(super::CANCEL_GRACE);
                });
                tokio::select! {
                    res = self.child.wait() => drop(res),
                    _ = grace => {
                        process_supervisor::kill_child(self.pid);
                        drop(self.child.wait().await);
                    }
                }
                self.kill_what_is_left();
                Err(io::Error::other("cancelled"))
            }
        }
    }

    /// Kill what is left of the group of a cancelled child. A descendant that
    /// ignored the SIGINT is still alive, and a shell starts its `&` jobs with
    /// SIGINT ignored. Call this only right after the reap, which is what makes
    /// the id safe to signal (see `kill_group`).
    fn kill_what_is_left(&self) {
        if self.own_group {
            process_supervisor::kill_group(self.pid);
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // `id()` is `None` once the child has been reaped. Until then the pid
        // (and a group it leads) is still held, so it names no other process.
        // A handle can be dropped during the wait, for example while the grace
        // of a cancel runs. The child and its group then die here, as on macOS.
        // `kill_on_drop` alone would kill only the child, not its descendants.
        if self.child.id().is_some() {
            process_supervisor::kill_unreaped(self.pid, self.own_group);
        }
    }
}

pub(super) fn spawn(spec: Spec) -> io::Result<Handle> {
    let (cmd, own_group) = super::build_command(spec)?;
    let mut cmd = Command::from(cmd);
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("spawned child has no pid"))? as i32;

    let stdin_pump = child.stdin.take().map(|s| StdinPump { inner: Some(s) });
    let stdout_reader = child.stdout.take().map(make_reader);
    let stderr_reader = child.stderr.take().map(make_reader);

    let track_guard = process_supervisor::register_child(pid);

    Ok(Handle {
        pid,
        own_group,
        child,
        stdin: stdin_pump,
        stdout: stdout_reader,
        stderr: stderr_reader,
        _track_guard: track_guard,
    })
}

fn make_reader<R: tokio::io::AsyncRead + Send + Unpin + 'static>(s: R) -> ChunkReader {
    ChunkReader {
        src: Box::new(s),
        buf: Vec::new(),
    }
}

/// Read `reader` to EOF, appending into `out` and recording the outcome in
/// `res`.
///
/// Both are borrowed, not owned. When the caller drops this future at the
/// deadline after the exit, it still has every byte read so far, and any error
/// a stream hit before the other one stalled.
///
/// This uses `ChunkReader::recv` and not `AsyncReadExt::read_to_end`, at the
/// cost of one 8 KiB allocation and one extra copy per chunk. There are two
/// reasons:
/// - `output` reads through the same path as the streaming consumer
///   (`pluginexec`).
/// - This loop itself keeps the partial data when it is dropped, which
///   `output` depends on. In `read_to_end` that is an internal detail of tokio,
///   which a new version could change.
async fn read_into(
    reader: Option<&mut ChunkReader>,
    out: &mut Vec<u8>,
    res: &mut Option<io::Result<()>>,
) {
    *res = Some(
        async {
            let Some(r) = reader else { return Ok(()) };
            while let Some(chunk) = r.recv().await? {
                out.extend_from_slice(&chunk);
            }
            Ok(())
        }
        .await,
    );
}

pub(super) async fn output(
    spec: Spec,
    cancel: &(dyn Cancellable + Send + Sync),
) -> io::Result<Output> {
    let mut handle = spawn(spec)?;
    let pid = handle.pid();
    let mut stdout_reader = handle.take_stdout();
    let mut stderr_reader = handle.take_stderr();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    // Per stream, so a stream that finished still reports its error even when
    // a stray descendant stalls the other one. A combined result would exist
    // only once *both* halves completed, which never happens when the readers
    // are abandoned.
    let mut stdout_res: Option<io::Result<()>> = None;
    let mut stderr_res: Option<io::Result<()>> = None;

    let (status, abandoned) = {
        // Both pipes must be drained *while* the child runs: the kernel pipe
        // buffer is 64 KiB, and a child that fills it blocks in `write`
        // forever if nobody is reading.
        let readers = async {
            tokio::join!(
                read_into(stdout_reader.as_mut(), &mut stdout, &mut stdout_res),
                read_into(stderr_reader.as_mut(), &mut stderr, &mut stderr_res),
            );
        };
        tokio::pin!(readers);
        let mut all_drained = false;

        let status = {
            let wait = handle.wait_or_cancel(cancel);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    // The readers can reach EOF before the wait ends, so keep
                    // polling the wait. The guard is required: polling
                    // `readers` again after it resolved panics with "`async fn`
                    // resumed after completion".
                    res = &mut wait => break res?,
                    () = &mut readers, if !all_drained => all_drained = true,
                }
            }
        };

        // The child is reaped. Everything it wrote is already read or still in
        // the pipe, so EOF comes soon. It never comes when a descendant the
        // child double-forked inherited the write end. So bound the wait, and
        // abandon the readers at the deadline.
        //
        // The timer is armed only on the success path: a cancelled wait
        // returns above. A cancel can race the teardown of the runtime, and a
        // `tokio::time` timer polled then panics (see `wait_or_cancel`).
        let abandoned = if all_drained {
            false
        } else {
            // `Timeout` polls the inner future before it polls the delay, and
            // `read_into` loops until `recv` is `Pending`. So the poll before
            // `Elapsed` has already drained the pipe to `EAGAIN`. Bytes lost
            // here were written *after* the child was reaped and the pipe was
            // empty, so a descendant wrote them, never the child.
            tokio::time::timeout(super::DRAIN_DEADLINE, &mut readers)
                .await
                .is_err()
        };

        (status, abandoned)
        // The borrows end here. The read ends close when `stdout_reader` and
        // `stderr_reader` drop at the end of the function. A descendant that
        // still holds the write end then gets EPIPE on its next write.
    };

    if abandoned {
        tracing::warn!(
            pid,
            stdout_len = stdout.len(),
            stderr_len = stderr.len(),
            stdout_open = stdout_res.is_none(),
            stderr_open = stderr_res.is_none(),
            "proc_exec: pipe still open after child exit; abandoning the drain \
             (a surviving descendant holds the write end)"
        );
    }

    // Return a read error from either stream that ran to completion. An
    // abandoned stream has no result: the warning above reports it, and the
    // child does not fail for it.
    if let Some(res) = stdout_res {
        res?;
    }
    if let Some(res) = stderr_res {
        res?;
    }

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
