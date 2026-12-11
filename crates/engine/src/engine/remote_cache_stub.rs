//! Test-only: stub object stores written in the streaming shape (open a
//! reader, open a writer), adapted to [`CacheBackend`].
//!
//! A test stub scripts what the store does at the moment bytes move — a reader
//! that never yields, a writer that fails on its first part — which the
//! path-based trait would make every stub re-implement. [`Streamed`] does the
//! file handling once; [`IntoBackend`] lets the test constructors take either
//! a stub or a real backend.

use anyhow::Context as _;
use async_trait::async_trait;
use hplugin::cache_backend::CacheBackend;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// The objstore backend's open bound.
const OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A stub object store, streaming.
#[async_trait]
pub(crate) trait StreamStub: Send + Sync {
    /// A reader for an object, or `None` if it does not exist.
    async fn open_read(&self, key: &str) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>>;
    /// A writer for an object; finalized on `shutdown`.
    async fn open_write(&self, key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>>;
    /// Whether an object exists, without fetching it.
    async fn exists(&self, key: &str) -> anyhow::Result<bool>;
    /// Final key segment of every object under `prefix`.
    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>>;
}

/// A [`StreamStub`] as a [`CacheBackend`].
pub(crate) struct Streamed<T: ?Sized>(pub(crate) Arc<T>);

#[async_trait]
impl<T: StreamStub + ?Sized + 'static> CacheBackend for Streamed<T> {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        // The open is bounded as the objstore backend bounds its own, so a
        // stub that never answers fails the transfer instead of hanging it.
        // U2a-2: drop this bound once the host's download watchdog covers a
        // transfer that never starts writing.
        let opened = tokio::time::timeout(OPEN_TIMEOUT, self.0.open_read(key))
            .await
            .with_context(|| {
                format!("open remote object {key} timed out after {OPEN_TIMEOUT:?}")
            })?;
        let Some(mut r) = opened? else {
            return Ok(None);
        };
        // Created before the first byte, as a real backend does: a stalled
        // stream leaves an empty file behind for the host to reclaim.
        let mut file = tokio::fs::File::create(dest)
            .await
            .with_context(|| format!("create {}", dest.display()))?;
        let n = tokio::io::copy(&mut r, &mut file)
            .await
            .with_context(|| format!("stream remote object {key}"))?;
        file.flush().await.context("flush")?;
        Ok(Some(n))
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        let mut file = tokio::fs::File::open(src)
            .await
            .with_context(|| format!("open {}", src.display()))?;
        let mut w = self.0.open_write(key).await?;
        tokio::io::copy(&mut file, &mut w)
            .await
            .with_context(|| format!("stream blob to remote object {key}"))?;
        w.shutdown()
            .await
            .with_context(|| format!("finalize remote object {key}"))
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(mut r) = self.0.open_read(key).await? else {
            return Ok(None);
        };
        let mut buf = Vec::new();
        r.read_to_end(&mut buf)
            .await
            .with_context(|| format!("read remote object {key}"))?;
        Ok(Some(buf))
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let mut w = self.0.open_write(key).await?;
        w.write_all(bytes)
            .await
            .with_context(|| format!("write remote object {key}"))?;
        w.shutdown()
            .await
            .with_context(|| format!("finalize remote object {key}"))
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.0.exists(key).await
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.0.list_names(prefix).await
    }
}

/// What a test constructor accepts as a cache's backend: a stub, or any
/// [`CacheBackend`] already behind an `Arc<dyn _>`.
pub(crate) trait IntoBackend {
    fn into_backend(self) -> Arc<dyn CacheBackend>;
}

impl<T: StreamStub + 'static> IntoBackend for Arc<T> {
    fn into_backend(self) -> Arc<dyn CacheBackend> {
        Arc::new(Streamed(self))
    }
}

impl IntoBackend for Arc<dyn StreamStub> {
    fn into_backend(self) -> Arc<dyn CacheBackend> {
        Arc::new(Streamed(self))
    }
}

impl IntoBackend for Arc<dyn CacheBackend> {
    fn into_backend(self) -> Arc<dyn CacheBackend> {
        self
    }
}
