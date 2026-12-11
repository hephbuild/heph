//! The kit's own unit tests, moved with the code from the engine's
//! `remote_cache_objstore` module. The tests of what each scheme's builder
//! does with its environment stay beside that builder.

use crate::auth::*;
use crate::backend::*;
use crate::client::*;
use hplugin::cache_backend::{BackendFailure, CacheBackend, FailureKind};
use object_store::client::HttpConnector;
use object_store::path::Path as ObjPath;
use object_store::{ClientOptions, ObjectStore};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, ReadBuf};

/// What the host reads off a failure: typed as a refused credential.
fn is_auth_failure(e: &anyhow::Error) -> bool {
    BackendFailure::kind_of(e) == FailureKind::Auth
}

/// One heph blob slot must mean one store request.
///
/// `split_request_budget` divides a cache's `concurrency` into a metadata
/// reserve and a bulk pool on exactly that basis, so the store's own
/// `LimitStore` is never the binding constraint. `BufWriter` at its default
/// concurrency breaks it: it spawns up to eight `put_part` tasks per writer,
/// each taking its own store permit, and the metadata reserve's real store
/// headroom collapses. A manifest read then starts its `METADATA_TIMEOUT`
/// clock while queued behind blob parts bounded at ten minutes, and three of
/// those trip the breaker on a cache that is perfectly healthy.
#[tokio::test]
async fn a_multipart_upload_takes_one_store_request_at_a_time() {
    use object_store::{
        GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, PutMultipartOptions,
        PutOptions, PutPayload, PutResult, Result as OsResult, UploadPart,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Delegates to an in-memory store, recording peak concurrent parts.
    #[derive(Debug)]
    struct PartCountingStore {
        inner: Arc<dyn ObjectStore>,
        inflight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    impl std::fmt::Display for PartCountingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("PartCountingStore")
        }
    }

    struct CountingUpload {
        inner: Box<dyn MultipartUpload>,
        inflight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    impl std::fmt::Debug for CountingUpload {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("CountingUpload")
        }
    }

    #[async_trait::async_trait]
    impl MultipartUpload for CountingUpload {
        fn put_part(&mut self, data: PutPayload) -> UploadPart {
            let n = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(n, Ordering::SeqCst);
            let part = self.inner.put_part(data);
            let inflight = Arc::clone(&self.inflight);
            Box::pin(async move {
                // Slow enough that overlapping parts overlap observably.
                tokio::time::sleep(Duration::from_millis(20)).await;
                let r = part.await;
                inflight.fetch_sub(1, Ordering::SeqCst);
                r
            })
        }
        async fn complete(&mut self) -> OsResult<PutResult> {
            self.inner.complete().await
        }
        async fn abort(&mut self) -> OsResult<()> {
            self.inner.abort().await
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for PartCountingStore {
        async fn put_opts(
            &self,
            location: &ObjPath,
            payload: PutPayload,
            opts: PutOptions,
        ) -> OsResult<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }
        async fn put_multipart_opts(
            &self,
            location: &ObjPath,
            opts: PutMultipartOptions,
        ) -> OsResult<Box<dyn MultipartUpload>> {
            let inner = self.inner.put_multipart_opts(location, opts).await?;
            Ok(Box::new(CountingUpload {
                inner,
                inflight: Arc::clone(&self.inflight),
                peak: Arc::clone(&self.peak),
            }))
        }
        async fn get_opts(&self, location: &ObjPath, opts: GetOptions) -> OsResult<GetResult> {
            self.inner.get_opts(location, opts).await
        }
        fn delete_stream(
            &self,
            locations: futures::stream::BoxStream<'static, OsResult<ObjPath>>,
        ) -> futures::stream::BoxStream<'static, OsResult<ObjPath>> {
            self.inner.delete_stream(locations)
        }
        fn list(
            &self,
            prefix: Option<&ObjPath>,
        ) -> futures::stream::BoxStream<'static, OsResult<ObjectMeta>> {
            self.inner.list(prefix)
        }
        async fn list_with_delimiter(&self, prefix: Option<&ObjPath>) -> OsResult<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }
        async fn copy_opts(
            &self,
            from: &ObjPath,
            to: &ObjPath,
            opts: object_store::CopyOptions,
        ) -> OsResult<()> {
            self.inner.copy_opts(from, to, opts).await
        }
    }

    let (inflight, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let backend = ObjStoreBackend::over(
        Arc::new(PartCountingStore {
            inner: Arc::new(object_store::memory::InMemory::new()),
            inflight: Arc::clone(&inflight),
            peak: Arc::clone(&peak),
        }),
        ObjPath::from("repo"),
        None,
    );

    // Several parts' worth: `BufWriter`'s default part size is 10 MiB, and
    // at its default concurrency of 8 these would overlap.
    //
    // Through the upload path, which writes in chunks rather than one
    // 45 MiB call: the bound applies *between* writes, and a single
    // `write` of several parts' worth splits them internally with no
    // capacity check.
    let blob = vec![0u8; 45 * 1024 * 1024];
    let src = tempfile::NamedTempFile::new().expect("temp");
    std::fs::write(src.path(), &blob).expect("write src");
    backend
        .put_from_file("big.blob", src.path())
        .await
        .expect("put_from_file");
    let dest = tempfile::NamedTempFile::new().expect("temp");
    assert_eq!(
        backend
            .get_to_file("big.blob", dest.path())
            .await
            .expect("get_to_file"),
        Some(blob.len() as u64)
    );
    assert_eq!(std::fs::read(dest.path()).expect("read dest"), blob);

    assert!(
        peak.load(Ordering::SeqCst) > 0,
        "the upload must actually have gone multipart"
    );
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "one blob slot must never expand into several store requests",
    );
}

/// Every shape an auth failure reaches the classifier in, and the near
/// misses that must still go through the ordinary backoff; and what the
/// classifier finds is what the host reads, typed.
#[test]
fn auth_failure_is_recognized_through_wrappers() {
    let unauth = || object_store::Error::Unauthenticated {
        path: "p".into(),
        source: "401".into(),
    };
    let denied = object_store::Error::PermissionDenied {
        path: "p".into(),
        source: "403".into(),
    };
    // A store's own 401/403, under context.
    assert!(is_auth_chain(
        &anyhow::Error::new(unauth()).context("open remote object")
    ));
    assert!(is_auth_chain(&anyhow::Error::new(denied)));
    // Behind an io::Error, as `BufWriter` reports a failed upload.
    let io = std::io::Error::other(unauth());
    assert!(is_auth_chain(
        &anyhow::Error::new(io).context("upload blob")
    ));
    // Behind a store error, as `AuthClassifying` reports a credential.
    let tagged = object_store::Error::Generic {
        store: "GCS",
        source: Box::new(AuthError::new("invalid_rapt".into())),
    };
    let tagged = anyhow::Error::new(tagged);
    assert!(is_auth_chain(&tagged));
    assert!(is_auth_failure(&mark(tagged)));

    // Not auth: a generic store error, a missing object, a bare io error
    // whose kind merely reads like one.
    let generic = object_store::Error::Generic {
        store: "GCS",
        source: "503 Service Unavailable".into(),
    };
    let generic = anyhow::Error::new(generic);
    assert!(!is_auth_chain(&generic));
    assert!(!is_auth_failure(&mark(generic)));
    let missing = object_store::Error::NotFound {
        path: "p".into(),
        source: "404".into(),
    };
    assert!(!is_auth_chain(&anyhow::Error::new(missing)));
    let io = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert!(!is_auth_chain(&anyhow::Error::new(io)));
    assert!(!is_auth_chain(&anyhow::anyhow!("auth failed")));
}

/// D33 across the seam: the host's skip, as a backend's credential provider
/// reports it (a store `Generic` around the context's failure), is neither
/// made a refusal by the credential classifier nor by [`mark`], under any
/// wrapper an op puts around it: the host reads it back as a skip.
#[test]
fn a_host_skip_stays_a_skip_through_the_classifiers() {
    // The SDK's shape: the marker under a link of its own, so it survives
    // the backend boxing the error for its store.
    let from_ctx = || object_store::Error::Generic {
        store: "S3",
        source: BackendFailure::skip(anyhow::anyhow!("credential lapsed"))
            .context("the host's answer to material")
            .into(),
    };
    let classified = classify_credential_error(from_ctx(), no_transient_source);
    let classified = anyhow::Error::new(classified);
    assert!(!is_auth_chain(&classified), "{classified:#}");
    let marked = mark(classified.context("read remote manifest"));
    assert_eq!(BackendFailure::kind_of(&marked), FailureKind::Skip);

    // Behind an io::Error, as `BufWriter` reports a failed upload; the
    // classifier wrapped it as a refusal had the skip check missed it.
    let io = std::io::Error::other(classify_credential_error(from_ctx(), no_transient_source));
    let marked = mark(anyhow::Error::new(io).context("upload blob"));
    assert!(!is_auth_failure(&marked), "{marked:#}");

    // Even a chain some store marked as a refusal stays the host's skip.
    let both = object_store::Error::Generic {
        store: "S3",
        source: Box::new(AuthError::new(
            BackendFailure::skip(anyhow::anyhow!("lapsed"))
                .context("the host's answer to material")
                .into(),
        )),
    };
    let marked = mark(anyhow::Error::new(both));
    assert_eq!(BackendFailure::kind_of(&marked), FailureKind::Skip);
}

/// A small blob gets a buffer its own size, not a whole MiB; a tiny one
/// gets the floor, and a large one the cap.
#[test]
fn a_blob_temp_buffer_is_sized_to_the_blob_within_bounds() {
    assert_eq!(blob_temp_write_buffer(0), BLOB_TEMP_WRITE_BUFFER_MIN);
    assert_eq!(blob_temp_write_buffer(100), BLOB_TEMP_WRITE_BUFFER_MIN);
    assert_eq!(blob_temp_write_buffer(100_000), 100_000);
    assert_eq!(
        blob_temp_write_buffer(BLOB_TEMP_WRITE_BUFFER as u64),
        BLOB_TEMP_WRITE_BUFFER
    );
    assert_eq!(blob_temp_write_buffer(u64::MAX), BLOB_TEMP_WRITE_BUFFER);
}

#[test]
fn stream_read_err_names_object_path_and_keeps_cause() {
    let path = ObjPath::from("repo-a/cas/deadbeef");
    let e = object_store::Error::Generic {
        store: "S3",
        source: "connection reset".into(),
    };
    let msg = stream_read_err(&path, e).to_string();
    // Path identifies the artifact; original error text is folded in so a
    // mid-stream body failure stays diagnosable.
    assert!(msg.contains("repo-a/cas/deadbeef"), "msg: {msg}");
    assert!(msg.contains("connection reset"), "msg: {msg}");
}

#[test]
fn transfer_opts_sets_finite_timeout_on_networked_schemes_only() {
    // s3/azure/http lift the total timeout above object_store's 30s default
    // while keeping it finite. GCS uses the connector, not this path.
    for scheme in ["s3", "az", "http", "https"] {
        let opts = transfer_opts(scheme);
        assert_eq!(
            opts.iter()
                .find(|(k, _)| k == "timeout")
                .map(|(_, v)| v.as_str()),
            Some(format!("{}s", REQUEST_TIMEOUT.as_secs()).as_str()),
            "scheme {scheme} should carry the finite request timeout"
        );
    }
    // Local schemes have no HTTP client and reject client config keys.
    assert!(transfer_opts("file").is_empty());
    assert!(transfer_opts("memory").is_empty());
}

/// object_store's retry clock runs for the whole GET, including
/// mid-stream `Range`-resume attempts — it does not reset per attempt.
/// If `retry_timeout` were <= `REQUEST_TIMEOUT`, the first attempt on a
/// large/slow blob would exhaust the retry clock the instant it hit the
/// per-request timeout, leaving zero budget for any resume retry despite
/// `max_retries` promising 20. Guards against the regression where both
/// were narrowed to the same 5 minutes.
#[test]
fn retry_timeout_stays_well_above_request_timeout() {
    let retry_timeout = retry_config().retry_timeout;
    assert!(
        retry_timeout >= REQUEST_TIMEOUT * 3,
        "retry_timeout ({retry_timeout:?}) must stay several multiples of \
             REQUEST_TIMEOUT ({REQUEST_TIMEOUT:?}) so resume-via-Range retries \
             have room after the first attempt hits its per-request timeout"
    );
}

#[test]
fn negotiating_connector_builds_a_client() {
    // Smoke test: the connector builds an ALPN-negotiating reqwest client
    // (installs the rustls provider, honors env proxies) without error.
    HttpConnector::connect(&NegotiatingConnector, &ClientOptions::default())
        .expect("connector builds a client");
}

#[tokio::test]
async fn inactivity_reader_passes_data_through() {
    use tokio::io::AsyncReadExt;
    let data: &[u8] = b"hello remote cache world";
    let mut r = InactivityReader::new(data, Duration::from_secs(30));
    let mut out = Vec::new();
    r.read_to_end(&mut out).await.expect("read");
    assert_eq!(out, data);
}

#[tokio::test]
async fn inactivity_reader_times_out_on_stall() {
    use tokio::io::AsyncReadExt;

    // A reader that never yields bytes and never wakes — only the inactivity
    // deadline can make progress.
    struct Never;
    impl AsyncRead for Never {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut TaskContext<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    let mut r = InactivityReader::new(Never, Duration::from_millis(50));
    let mut buf = [0u8; 16];
    let err = r.read(&mut buf).await.expect_err("must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn retry_config_widens_budget_within_token_lifetime() {
    let r = retry_config();
    // Bigger than the 10-retry / 180s default so resume-via-Range survives a
    // reset deep into a long transfer...
    assert!(r.max_retries > 10);
    assert!(r.retry_timeout > Duration::from_secs(180));
    // ...but under the ~1h GCS bearer lifetime.
    assert!(r.retry_timeout < Duration::from_secs(60 * 60));
}

/// How [`Hooked`] misbehaves.
#[derive(Debug, Clone)]
enum Hook {
    /// A read's body arrives `chunk` bytes at a time, and each chunk only
    /// once the one before it is in `dest`: the reader the host's stall
    /// watchdog needs, which sees nothing but `dest` growing.
    Trickle {
        chunk: usize,
        dest: std::path::PathBuf,
    },
    /// Every write request hangs: a single put and a multipart upload alike.
    HangWrites,
}

/// An in-memory store with a [`Hook`].
#[derive(Debug)]
struct Hooked {
    inner: object_store::memory::InMemory,
    hook: Hook,
}

impl std::fmt::Display for Hooked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hooked")
    }
}

/// How long [`Hook::Trickle`] waits for a chunk to reach the file.
const TRICKLE_WAIT: Duration = Duration::from_secs(5);

#[async_trait::async_trait]
impl ObjectStore for Hooked {
    async fn put_opts(
        &self,
        location: &ObjPath,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        if matches!(self.hook, Hook::HangWrites) {
            return futures::future::pending().await;
        }
        self.inner.put_opts(location, payload, opts).await
    }
    async fn put_multipart_opts(
        &self,
        location: &ObjPath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        if matches!(self.hook, Hook::HangWrites) {
            return futures::future::pending().await;
        }
        self.inner.put_multipart_opts(location, opts).await
    }
    async fn get_opts(
        &self,
        location: &ObjPath,
        opts: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        use futures::StreamExt as _;

        let mut res = self.inner.get_opts(location, opts).await?;
        let Hook::Trickle { chunk, dest } = &self.hook else {
            return Ok(res);
        };
        let (chunk, dest) = (*chunk, dest.clone());
        let whole = std::mem::replace(
            &mut res.payload,
            object_store::GetResultPayload::Stream(futures::stream::empty().boxed()),
        );
        let object_store::GetResultPayload::Stream(body) = whole else {
            return Err(object_store::Error::Generic {
                store: "Hooked",
                source: "an in-memory store answered with a file".into(),
            });
        };
        let mut bytes = body
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|b| b.map(|b| b.to_vec()))
            .collect::<object_store::Result<Vec<_>>>()?
            .concat();
        let chunks: Vec<Vec<u8>> = std::iter::from_fn(|| {
            (!bytes.is_empty()).then(|| bytes.drain(..chunk.min(bytes.len())).collect())
        })
        .collect();
        let stream = futures::stream::iter(chunks.into_iter().enumerate()).then(move |(i, c)| {
            let dest = dest.clone();
            async move {
                // Each chunk waits for the bytes before it to be on disk.
                let want = (i * chunk) as u64;
                let start = tokio::time::Instant::now();
                while std::fs::metadata(&dest).map_or(0, |m| m.len()) < want {
                    if start.elapsed() > TRICKLE_WAIT {
                        return Err(object_store::Error::Generic {
                            store: "Hooked",
                            source: format!("{want} bytes never reached the file").into(),
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Ok(c.into())
            }
        });
        res.payload = object_store::GetResultPayload::Stream(stream.boxed());
        Ok(res)
    }
    fn delete_stream(
        &self,
        locations: futures::stream::BoxStream<'static, object_store::Result<ObjPath>>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<ObjPath>> {
        self.inner.delete_stream(locations)
    }
    fn list(
        &self,
        prefix: Option<&ObjPath>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjPath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &ObjPath,
        to: &ObjPath,
        opts: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, opts).await
    }
}

fn hooked(hook: Hook) -> ObjStoreBackend {
    ObjStoreBackend::over(
        Arc::new(Hooked {
            inner: object_store::memory::InMemory::new(),
            hook,
        }),
        ObjPath::from("repo"),
        None,
    )
}

/// A slow but steady download reaches `dest` chunk by chunk, so the host's
/// stall watchdog, which sees only the file grow, never takes it for a
/// stalled one. Each chunk is held back until the one before it is on disk:
/// a download that kept its chunks in a buffer until the buffer filled
/// would never get the next one.
#[tokio::test]
async fn a_slow_download_reaches_the_file_chunk_by_chunk() {
    const CHUNK: usize = 1024;
    let dir = tempfile::tempdir().expect("tempdir");
    let dest = dir.path().join("blob");
    let backend = hooked(Hook::Trickle {
        chunk: CHUNK,
        dest: dest.clone(),
    });
    // Smaller than the largest write buffer, so a buffer sized to the blob
    // holds every chunk.
    let blob: Vec<u8> = (0..32 * CHUNK).map(|i| (i % 251) as u8).collect();
    let src = dir.path().join("src");
    std::fs::write(&src, &blob).expect("write src");
    backend.put_from_file("k", &src).await.expect("put");
    std::fs::write(&dest, b"").expect("create dest");
    let got = backend.get_to_file("k", &dest).await.expect("get_to_file");
    assert_eq!(got, Some(blob.len() as u64));
    assert_eq!(std::fs::read(&dest).expect("read dest"), blob);
}

/// The host creates `dest` and removes it when it abandons a call; a call
/// that runs on after that must not bring the file back.
#[tokio::test]
async fn a_download_never_creates_its_destination() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = ObjStoreBackend::over(
        Arc::new(object_store::memory::InMemory::new()),
        ObjPath::from("repo"),
        None,
    );
    let src = dir.path().join("src");
    std::fs::write(&src, b"blob bytes").expect("write src");
    backend.put_from_file("k", &src).await.expect("put");
    let removed = dir.path().join("removed.blob");
    backend
        .get_to_file("k", &removed)
        .await
        .expect_err("a removed destination fails the download");
    assert!(!removed.exists(), "the download recreated its destination");
}

/// An upload whose store request never answers fails after
/// [`BLOB_WRITE_STALL_TIMEOUT`], whichever step wedged: the final put of a
/// small blob, or the multipart upload a large one goes through.
#[tokio::test(start_paused = true)]
async fn a_wedged_upload_fails_after_the_stall_bound() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Under and over object_store's 10 MiB single-put capacity.
    for len in [1024, (10 << 20) + 1] {
        let backend = hooked(Hook::HangWrites);
        let src = dir.path().join("src");
        std::fs::write(&src, vec![7u8; len]).expect("write src");
        let start = tokio::time::Instant::now();
        let put = tokio::time::timeout(
            BLOB_WRITE_STALL_TIMEOUT * 2,
            backend.put_from_file("k", &src),
        )
        .await
        .unwrap_or_else(|_| panic!("a {len}-byte upload outlived its stall bound"));
        let err = put.expect_err("a wedged upload fails");
        assert!(
            err.chain().any(|c| c.is::<tokio::time::error::Elapsed>()),
            "{len} bytes: not the stall bound: {err:#}"
        );
        assert!(
            start.elapsed() >= BLOB_WRITE_STALL_TIMEOUT,
            "{len} bytes failed after {:?}",
            start.elapsed()
        );
    }
}
