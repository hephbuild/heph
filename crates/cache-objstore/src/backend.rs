//! [`ObjStoreBackend`]: the [`CacheBackend`] over any `ObjectStore`.
//!
//! All transfers are streamed: a read copies the object's byte stream into the
//! host's file, and a write goes through object_store's multipart [`BufWriter`],
//! so a blob is never held whole in memory. The backend itself bounds a stall in
//! either direction: an [`InactivityReader`] on a read, and
//! [`BLOB_WRITE_STALL_TIMEOUT`] on each write. It types a refused credential with
//! [`BackendFailure::auth`].

use crate::auth::mark;
use crate::client::{INACTIVITY_TIMEOUT, last_status};
use crate::endpoint::{Endpoint, Hidden};
use anyhow::Context;
use async_trait::async_trait;
use enclose::enclose;
use futures::TryStreamExt;
#[cfg(doc)]
use hplugin::cache_backend::BackendFailure;
use hplugin::cache_backend::CacheBackend;
use object_store::buffered::BufWriter;
use object_store::limit::LimitStore;
use object_store::{ObjectStore, ObjectStoreExt as _, path::Path as ObjPath};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWriteExt as _, ReadBuf};
use tokio::time::{Instant, Sleep, sleep};
use tokio_util::io::StreamReader;

/// Receives how many bytes a read moved, in batches of about [`BYTES_FLUSH`].
/// With it, the host's diagnostics tell a slow transfer from a stalled one.
pub type ReadCounter = Arc<dyn Fn(u64) + Send + Sync>;

/// Rewrites a store error before it is reported. With it, a backend marks a
/// refusal that its store reports untyped as an [`AuthError`](crate::AuthError).
/// For example, a store may answer an expired session token with a 400.
pub type StoreErrorClassifier = fn(object_store::Error) -> object_store::Error;

/// One remote object store, and the path prefix taken from its URI. The object
/// keys given to [`CacheBackend`] are joined under `prefix`, so two repos can
/// share a bucket with different prefixes (`objstore://b/repo-a`,
/// `objstore://b/repo-b`).
pub struct ObjStoreBackend {
    store: Arc<dyn ObjectStore>,
    prefix: ObjPath,
    /// See [`ObjStoreBackend::with_store_error_classifier`].
    classify: StoreErrorClassifier,
    /// See [`ObjStoreBackend::with_read_counter`].
    read_counter: Option<ReadCounter>,
    /// See [`ObjStoreBackend::hiding`].
    hidden: Hidden,
}

impl ObjStoreBackend {
    /// A backend over `store`, its keys under `prefix`. `max_concurrency` caps
    /// in-flight requests to the store via [`LimitStore`], so a wide build
    /// cannot open thousands of connections at once.
    pub fn new(store: Box<dyn ObjectStore>, prefix: ObjPath, max_concurrency: usize) -> Self {
        Self::over(Arc::new(LimitStore::new(store, max_concurrency)), prefix)
    }

    /// [`new`](Self::new) over a store taken as is, with no request bound of
    /// its own.
    pub fn over(store: Arc<dyn ObjectStore>, prefix: ObjPath) -> Self {
        Self {
            store,
            prefix,
            classify: std::convert::identity,
            read_counter: None,
            hidden: Hidden::default(),
        }
    }

    /// Keep the query of each of `endpoints`, which the store sends, out of
    /// every error and of [`store`](Self::store).
    #[must_use]
    pub fn hiding(mut self, endpoints: impl IntoIterator<Item = Endpoint>) -> Self {
        for endpoint in endpoints {
            self.hidden.extend(endpoint.into_hidden());
        }
        self
    }

    /// Run every store error through `classify` before it is typed for the
    /// host; see [`StoreErrorClassifier`].
    #[must_use]
    pub fn with_store_error_classifier(mut self, classify: StoreErrorClassifier) -> Self {
        self.classify = classify;
        self
    }

    /// Report the bytes each read moves to `counter`; see [`ReadCounter`].
    #[must_use]
    pub fn with_read_counter(mut self, counter: ReadCounter) -> Self {
        self.read_counter = Some(counter);
        self
    }

    /// The store, behind its request bound, for printing only. The query of an
    /// endpoint is hidden in it, as in an error.
    pub fn store(&self) -> impl std::fmt::Debug + '_ {
        std::fmt::from_fn(|f| f.write_str(&self.hidden.text(format!("{:?}", self.store))))
    }

    /// The error of a failed operation, as the host receives it: a refused
    /// credential is typed ([`mark`]), and every hidden text is removed.
    fn told(&self, e: anyhow::Error) -> anyhow::Error {
        self.hidden.error(mark(e))
    }

    /// The path prefix every key is joined under.
    pub fn prefix(&self) -> &ObjPath {
        &self.prefix
    }

    /// Join a logical cache key under the configured prefix. `Path::from`
    /// normalizes the segments, so a leading slash from an empty prefix (the
    /// `memory://` / bucket-root case) is dropped.
    pub fn object_path(&self, key: &str) -> ObjPath {
        ObjPath::from(format!("{}/{}", self.prefix, key))
    }
}

/// How many bytes a read moves between two reports to its [`ReadCounter`].
///
/// An update of a shared atomic for each 8 KiB chunk would put ~100k contended
/// writes on one cache line during a cold multi-GB pull. One update per MiB is
/// precise enough: the diagnostics report over a 60s window, and a link moves a
/// MiB in far less.
const BYTES_FLUSH: u64 = 1 << 20;

/// `AsyncRead` adapter that fails a transfer when no bytes arrive for `timeout`.
/// Every read that yields bytes moves the deadline.
///
/// No client here sends a keep-alive ping. Without this adapter, a connection
/// that is dead but not closed would hang until the per-request timeout, which is
/// minutes long.
pub struct InactivityReader<R> {
    inner: R,
    timeout: Duration,
    deadline: Pin<Box<Sleep>>,
    /// Bytes read since the last flush to `counter`.
    pending: u64,
    counter: Option<ReadCounter>,
}

impl<R> InactivityReader<R> {
    pub fn new(inner: R, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            deadline: Box::pin(sleep(timeout)),
            pending: 0,
            counter: None,
        }
    }

    /// Report the bytes read to `counter`, in batches of [`BYTES_FLUSH`].
    #[must_use]
    pub fn counting(mut self, counter: Option<ReadCounter>) -> Self {
        self.counter = counter;
        self
    }

    fn flush(&mut self) {
        if let Some(counter) = &self.counter {
            counter(self.pending);
        }
        self.pending = 0;
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for InactivityReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                // Only a read that yields bytes moves the deadline. A ready read
                // with no new bytes is the end of the stream.
                let read = buf.filled().len().saturating_sub(before);
                if read != 0 {
                    let next = Instant::now() + this.timeout;
                    this.deadline.as_mut().reset(next);
                    // The diagnostics need the bytes: from the count and age of
                    // the transfers alone, a stuck socket and a slow link look
                    // the same.
                    this.pending += read as u64;
                    if this.pending >= BYTES_FLUSH {
                        this.flush();
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match this.deadline.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("remote read stalled: no data for {:?}", this.timeout),
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl<R> Drop for InactivityReader<R> {
    fn drop(&mut self) {
        // Report the rest, also for a cancelled transfer. Otherwise the last
        // partial MiB of every pull is lost, and a run that moved bytes can
        // report zero.
        if self.pending != 0 {
            self.flush();
        }
    }
}

/// Convert a mid-stream object_store error into the `io::Error` that
/// [`StreamReader`] requires. The message holds the object path, so a failure to
/// read a body names the artifact and not only the HTTP error.
pub(crate) fn stream_read_err(path: &ObjPath, e: object_store::Error) -> std::io::Error {
    std::io::Error::other(format!("remote object {path} stream error: {e}"))
}

/// Bound on opening an object for a read: one round trip, before any body. The
/// [`InactivityReader`] bounds the body that follows. Without this bound, a stuck
/// GET uses `object_store`'s full retry budget while the host holds a bulk slot
/// for it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

/// Hard cap on a single write call of a blob upload. It covers no queueing,
/// since the host already holds the slot. It is long enough for a full multipart
/// part and object_store's retries of it.
///
/// Without it, only the host's deadline for the whole push bounds a stalled
/// upload, so a stuck push holds one of the cache's bulk slots for half an hour.
/// On a download, [`InactivityReader`] does this work.
pub(crate) const BLOB_WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The size of the chunks a file is uploaded in. object_store's `BufWriter`
/// sends one part (10 MiB) each time its buffer is full, so a stall is detected
/// per part, not per chunk.
const UPLOAD_CHUNK: usize = 256 * 1024;

/// The largest write buffer in front of the file of a blob being downloaded. Each
/// download in flight has one, and the host's bulk slots cap the downloads, so
/// the memory is bounded.
pub(crate) const BLOB_TEMP_WRITE_BUFFER: usize = 1 << 20;

/// The smallest such buffer: `tokio::io::copy`'s own chunk, below which a
/// buffer saves no write.
pub(crate) const BLOB_TEMP_WRITE_BUFFER_MIN: usize = 8 * 1024;

/// The write buffer for an object the store says is `size` bytes: no larger
/// than the object, so a small one does not allocate a whole
/// [`BLOB_TEMP_WRITE_BUFFER`], and never under [`BLOB_TEMP_WRITE_BUFFER_MIN`].
pub(crate) fn blob_temp_write_buffer(size: u64) -> usize {
    usize::try_from(size)
        .unwrap_or(usize::MAX)
        .clamp(BLOB_TEMP_WRITE_BUFFER_MIN, BLOB_TEMP_WRITE_BUFFER)
}

/// Await one step of an upload under [`BLOB_WRITE_STALL_TIMEOUT`]. The error names
/// the step and the object, so it says which write stalled.
async fn bounded<T, E, F>(fut: F, what: &str, path: &ObjPath) -> anyhow::Result<T>
where
    F: Future<Output = Result<T, E>>,
    E: Into<anyhow::Error>,
{
    tokio::time::timeout(BLOB_WRITE_STALL_TIMEOUT, fut)
        .await
        .with_context(|| {
            format!("{what} remote object {path} stalled for {BLOB_WRITE_STALL_TIMEOUT:?}")
        })?
        .map_err(Into::into)
        .with_context(|| format!("{what} remote object {path}"))
}

impl ObjStoreBackend {
    /// `key`'s object as a stream bounded by [`INACTIVITY_TIMEOUT`], with its
    /// size; `None` when there is no such object. The open is bounded by
    /// [`OPEN_TIMEOUT`].
    async fn open_sized(
        &self,
        key: &str,
    ) -> anyhow::Result<Option<(Pin<Box<dyn AsyncRead + Send>>, u64)>> {
        let path = self.object_path(key);
        let got = tokio::time::timeout(OPEN_TIMEOUT, self.store.get(&path))
            .await
            .with_context(|| {
                format!("open remote object {path} timed out after {OPEN_TIMEOUT:?}")
            })?;
        match got {
            Ok(res) => {
                let size = res.meta.size;
                let stream = res
                    .into_stream()
                    .map_err(enclose!((path) move |e| stream_read_err(&path, e)));
                let reader = InactivityReader::new(StreamReader::new(stream), INACTIVITY_TIMEOUT)
                    .counting(self.read_counter.clone());
                Ok(Some((Box::pin(reader), size)))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err((self.classify)(e)).with_context(|| format!("open remote object {path}")),
        }
    }

    /// [`Self::open_sized`] without the size, its failure typed as the trait
    /// methods type theirs.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_read(
        &self,
        key: &str,
    ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
        let opened = self.open_sized(key).await.map_err(|e| self.told(e))?;
        Ok(opened.map(|(r, _)| r))
    }

    async fn get_to_file_inner(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        let Some((mut reader, size)) = self.open_sized(key).await? else {
            return Ok(None);
        };
        // Buffered because `tokio::io::copy` writes in 8 KiB chunks and every
        // `poll_write` on a bare `tokio::fs::File` is a `spawn_blocking` round
        // trip: ~131k of them per GiB pulled. With the buffer there is one per
        // MiB, plus one each time the reader is pending, because `copy` flushes
        // then. `shutdown` below flushes the rest.
        //
        // The host's stall watchdog depends on that flush: it watches `dest`
        // grow. So a slow but steady download must reach the file chunk by
        // chunk, not only when a whole buffer is full.
        //
        // Opened, never created: the host created `dest` before the call. A
        // call that the host abandoned (a cancel, a stall) can still run its
        // open after the host removed the file. A create there would leave an
        // empty file in the host's temp directory.
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(dest)
            .await
            .with_context(|| format!("open {}", dest.display()))?;
        let mut file = tokio::io::BufWriter::with_capacity(blob_temp_write_buffer(size), file);
        let n = tokio::io::copy(&mut reader, &mut file)
            .await
            .with_context(|| format!("stream remote object {}", self.object_path(key)))?;
        file.shutdown()
            .await
            .with_context(|| format!("flush {}", dest.display()))?;
        Ok(Some(n))
    }

    /// Stream the file at `src` to `key` through the multipart writer.
    ///
    /// Not `tokio::io::copy`, so that each write has its own
    /// [`BLOB_WRITE_STALL_TIMEOUT`]. The host cannot see the progress of an
    /// upload: without a bound per write, a stuck push holds one of the cache's
    /// bulk slots until the host's deadline for the whole push.
    async fn put_from_file_inner(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let path = self.object_path(key);
        let mut file = tokio::fs::File::open(src)
            .await
            .with_context(|| format!("open temp blob {}", src.display()))?;
        let mut w = self.writer(path.clone());
        let mut buf = vec![0u8; UPLOAD_CHUNK];
        loop {
            let n = file
                .read(&mut buf)
                .await
                .with_context(|| format!("read temp blob {}", src.display()))?;
            if n == 0 {
                break;
            }
            let chunk = buf.get(..n).context("short read from temp blob")?;
            bounded(w.write_all(chunk), "stream blob to", &path).await?;
        }
        bounded(w.shutdown(), "finalize", &path).await
    }

    async fn write_small_inner(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let path = self.object_path(key);
        let mut w = self.writer(path.clone());
        bounded(w.write_all(bytes), "write", &path).await?;
        bounded(w.shutdown(), "finalize", &path).await
    }

    /// A multipart writer for `path`.
    fn writer(&self, path: ObjPath) -> BufWriter {
        // `BufWriter` does a multipart upload, which `poll_shutdown` finishes.
        //
        // `with_max_concurrency(1)` is required for correctness, not a tuning
        // choice. At the default of 8, the writer spawns up to eight `put_part`
        // tasks, and **each one takes its own permit from the store-wide
        // `LimitStore`**. One blob slot of the host then becomes eight store
        // requests, but the host's `split_request_budget` needs one slot to be
        // one request. Without that:
        // - a few dozen concurrent uploads use the whole budget of the store;
        // - a manifest read starts its `METADATA_TIMEOUT` clock while it waits
        //   behind blob parts, whose own stall bound is ten minutes;
        // - three such timeouts open the breaker, and heph skips a *healthy*
        //   cache.
        //
        // A higher `LimitStore` limit is no fix, since that limit bounds the
        // connections. The cost of 1 is that the parts of a multi-GiB blob go
        // one at a time, which is slower on a high-latency link. Blobs still go
        // in parallel, up to `REVISION_BLOB_CONCURRENCY`, which can be raised if
        // the throughput is too low.
        //
        // The same starvation, caused by the host's own slots:
        // https://github.com/hephbuild/heph/pull/178
        BufWriter::new(self.store.clone(), path).with_max_concurrency(1)
    }

    async fn exists_inner(&self, key: &str) -> anyhow::Result<bool> {
        let path = self.object_path(key);
        match self.store.head(&path).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err((self.classify)(e)).with_context(|| format!("head remote object {path}")),
        }
    }

    async fn list_names_inner(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let path = self.object_path(prefix);
        // Keys never nest below a revision, so the filename is the artifact
        // name as the host's key layout wrote it.
        let names = self
            .store
            .list(Some(&path))
            .try_filter_map(|meta| async move { Ok(meta.location.filename().map(str::to_owned)) })
            .try_collect();
        let (names, status) = last_status(names).await;
        names
            .map_err(|e| (self.classify)(typed_refusal(e, status, &path)))
            .with_context(|| format!("list remote objects under {path}"))
    }
}

/// `e` with the type object_store gives a refused read, when `status` is a 401 or
/// a 403. object_store drops the status of a failed listing and reports every
/// one as a `Generic`.
fn typed_refusal(
    e: object_store::Error,
    status: Option<u16>,
    path: &ObjPath,
) -> object_store::Error {
    let path = path.to_string();
    match (&e, status) {
        (object_store::Error::Generic { .. }, Some(401)) => object_store::Error::Unauthenticated {
            path,
            source: Box::new(e),
        },
        (object_store::Error::Generic { .. }, Some(403)) => object_store::Error::PermissionDenied {
            path,
            source: Box::new(e),
        },
        _ => e,
    }
}

/// The failure of every method goes through [`ObjStoreBackend::told`]. So
/// whichever call failed, a refused credential reaches the host typed, and the
/// query of an endpoint never reaches it.
#[async_trait]
impl CacheBackend for ObjStoreBackend {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        let got = self.get_to_file_inner(key, dest).await;
        got.map_err(|e| self.told(e))
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        let put = self.put_from_file_inner(key, src).await;
        put.map_err(|e| self.told(e))
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;

        let read = async {
            let Some((mut r, _)) = self.open_sized(key).await? else {
                return Ok(None);
            };
            let mut buf = Vec::new();
            r.read_to_end(&mut buf)
                .await
                .with_context(|| format!("read remote object {}", self.object_path(key)))?;
            Ok(Some(buf))
        };
        read.await.map_err(|e| self.told(e))
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let wrote = self.write_small_inner(key, bytes).await;
        wrote.map_err(|e| self.told(e))
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.exists_inner(key).await.map_err(|e| self.told(e))
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let names = self.list_names_inner(prefix).await;
        names.map_err(|e| self.told(e))
    }
}
