//! Guest side of the cache backend seam (ABI 0.26.0): a plugin's backend
//! kinds wrapped as ABI-stable handles for its `PluginComponents`, and the
//! host's context wrapped back into the `BackendContext` a backend is written
//! against.
//!
//! ```ignore
//! PluginComponents {
//!     cache_backends: named_cache_backends(my_plugin::cache_backends()),
//!     ..PluginComponents::empty()
//! }
//! ```
//!
//! Each kind keeps a table of the instances it opened, by id; the host names
//! one in every call and closes it when it drops its end. Every call is
//! guarded: a panic in plugin code is the call's error, never an unwind
//! across the `extern "C"` frame. `open` and the per-instance operations run
//! on this cdylib's own runtime.

use crate::seam_panic;
use hplugin::cache_backend::wire::{
    FileRequest, InstanceRequest, KeyRequest, OpenReply, PrefixRequest,
};
use hplugin::cache_backend::{
    BackendContext, BackendFailure, CacheBackend, CacheBackendFactory, FailureKind, OpenRequest,
    Opened,
};
use hplugin::credential::Material;
use hplugin_stabby::abi::{
    BACKEND_CLOSE, BACKEND_DECLARATION, BACKEND_EXISTS, BACKEND_GET_TO_FILE, BACKEND_LIST_NAMES,
    BACKEND_PUT_FROM_FILE, BACKEND_READ_SMALL, BACKEND_WRITE_SMALL, CONTEXT_MATERIAL,
    DynBackendContext, DynCacheBackend, NamedBackend, StableBackendContextDyn as _,
    StableCacheBackend,
};
use hplugin_stabby::backend_wire::{self, KIND_AUTH, KIND_OTHER, KIND_SKIP, Reply};
use hplugin_stabby::vtable::dynify;
use serde::Serialize;
use serde::de::DeserializeOwned;
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A failure as a seam reply, its kind carried beside it.
pub(crate) fn failure_reply(err: &anyhow::Error) -> SVec<u8> {
    let kind = match BackendFailure::kind_of(err) {
        FailureKind::Auth => KIND_AUTH,
        FailureKind::Skip => KIND_SKIP,
        FailureKind::Other => KIND_OTHER,
    };
    backend_wire::err(kind, &plugin_abi::convert_stabby::error_bytes(err))
}

/// `out` as a seam reply: its JSON, or its failure.
fn reply<T: Serialize>(out: anyhow::Result<T>) -> SVec<u8> {
    let encoded = out.and_then(|v| {
        serde_json::to_vec(&v).map_err(|e| anyhow::anyhow!("encoding a cache backend answer: {e}"))
    });
    match encoded {
        Ok(json) => backend_wire::ok(&json),
        Err(e) => failure_reply(&e),
    }
}

fn decode<T: DeserializeOwned>(req: &[u8], what: &str) -> anyhow::Result<T> {
    serde_json::from_slice(req).map_err(|e| anyhow::anyhow!("decoding {what}'s request: {e}"))
}

/// The plugin's backend kinds, each under the local name it reports.
pub fn named_cache_backends(
    cache_backends: impl IntoIterator<Item = Arc<dyn CacheBackendFactory>>,
) -> SVec<NamedBackend> {
    cache_backends
        .into_iter()
        .map(|b| NamedBackend {
            name: b.name().into(),
            backend: make_dyn_backend(b),
        })
        .collect()
}

/// One backend kind as an ABI-stable handle.
pub fn make_dyn_backend(factory: Arc<dyn CacheBackendFactory>) -> DynCacheBackend {
    dynify(stabby::boxed::Box::new(GuestBackend {
        factory,
        instances: Arc::default(),
    }))
}

struct GuestBackend {
    factory: Arc<dyn CacheBackendFactory>,
    instances: Arc<Instances>,
}

/// The instances a kind opened. An id is reserved (`None`) while its `open`
/// runs, so an open abandoned half way leaves nothing behind whichever of
/// the two finishes first.
#[derive(Default)]
struct Instances {
    next: AtomicU64,
    table: Mutex<HashMap<u64, Option<Arc<dyn CacheBackend>>>>,
}

impl Instances {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Option<Arc<dyn CacheBackend>>>> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reserve(&self) -> u64 {
        // Relaxed: the id only has to be unique; the table's lock orders the
        // rest.
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        self.lock().insert(id, None);
        id
    }

    /// Fill a reserved id. `false` when its open was abandoned meanwhile.
    fn fill(&self, id: u64, backend: Arc<dyn CacheBackend>) -> bool {
        match self.lock().get_mut(&id) {
            Some(slot @ None) => {
                *slot = Some(backend);
                true
            }
            _ => false,
        }
    }

    fn get(&self, id: u64) -> anyhow::Result<Arc<dyn CacheBackend>> {
        self.lock()
            .get(&id)
            .and_then(Option::clone)
            .ok_or_else(|| anyhow::anyhow!("no open cache backend instance {id}"))
    }

    fn remove(&self, id: u64) -> Option<Option<Arc<dyn CacheBackend>>> {
        self.lock().remove(&id)
    }
}

/// Removes a reserved id unless its open answered.
struct Reserved {
    instances: Arc<Instances>,
    id: u64,
    opened: bool,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        if !self.opened {
            drop(self.instances.remove(self.id));
        }
    }
}

/// The host's context handle.
struct HostCtx(DynBackendContext);

// SAFETY: the handle is an owned `Box<dyn StableBackendContext + Send + Sync>`
// on the host side; `dynptr!` does not carry the auto traits itself.
unsafe impl Send for HostCtx {}
// SAFETY: as above.
unsafe impl Sync for HostCtx {}

/// The host's context, as the `BackendContext` a backend is written against.
struct GuestBackendContext {
    host: HostCtx,
}

fn host_answer<T: DeserializeOwned>(bytes: &[u8], what: &str) -> anyhow::Result<T> {
    match backend_wire::decode(bytes) {
        Some(Reply::Ok(json)) => serde_json::from_slice(json)
            .map_err(|e| anyhow::anyhow!("decoding the host's answer to {what}: {e}")),
        Some(Reply::Err { kind, error }) => {
            let err = plugin_abi::convert_stabby::error_from_bytes(
                error,
                hplugin::diagnostic::Stage::Run,
                None,
                None,
            );
            // The kind's marker under a link of its own: a backend that hands
            // this error to its store as a `Box<dyn Error>` loses anyhow's
            // outermost type, and the marker must survive that to come back
            // on the op's failure (a skip that does not is a breaker count).
            Err(match kind {
                KIND_AUTH => BackendFailure::auth(err),
                KIND_SKIP => BackendFailure::skip(err),
                _ => err,
            }
            .context(format!("the host's answer to {what}")))
        }
        None => anyhow::bail!("the host sent a malformed answer to {what}"),
    }
}

#[async_trait::async_trait]
impl BackendContext for GuestBackendContext {
    async fn material(&self) -> anyhow::Result<Material> {
        let bytes = self.host.0.invoke(CONTEXT_MATERIAL, SVec::new()).await;
        host_answer(&bytes, "material")
    }
}

/// One per-instance call, its request decoded.
enum Op {
    GetToFile(String, PathBuf),
    PutFromFile(String, PathBuf),
    ReadSmall(String),
    /// The key, and the request the bytes are read from, from `start` on:
    /// kept whole so the bytes are not copied out of it.
    WriteSmall(String, SVec<u8>, usize),
    Exists(String),
    ListNames(String),
}

impl Op {
    /// `method`'s request, and the instance it names.
    fn decode(method: u32, req: SVec<u8>) -> anyhow::Result<(u64, Self)> {
        let file = |what| decode::<FileRequest>(&req, what);
        let key = |what| decode::<KeyRequest>(&req, what);
        Ok(match method {
            BACKEND_GET_TO_FILE => {
                let r = file("get_to_file")?;
                (r.id, Self::GetToFile(r.key, r.path))
            }
            BACKEND_PUT_FROM_FILE => {
                let r = file("put_from_file")?;
                (r.id, Self::PutFromFile(r.key, r.path))
            }
            BACKEND_READ_SMALL => {
                let r = key("read_small")?;
                (r.id, Self::ReadSmall(r.key))
            }
            BACKEND_EXISTS => {
                let r = key("exists")?;
                (r.id, Self::Exists(r.key))
            }
            BACKEND_LIST_NAMES => {
                let r = decode::<PrefixRequest>(&req, "list_names")?;
                (r.id, Self::ListNames(r.prefix))
            }
            BACKEND_WRITE_SMALL => {
                let (header, bytes) = backend_wire::decode_write_small(&req)
                    .ok_or_else(|| anyhow::anyhow!("a malformed write_small request"))?;
                let r = decode::<KeyRequest>(header, "write_small")?;
                let start = req.len() - bytes.len();
                (r.id, Self::WriteSmall(r.key, req, start))
            }
            other => anyhow::bail!("no method {other} (a host from a newer ABI?)"),
        })
    }

    async fn run(self, b: &dyn CacheBackend) -> SVec<u8> {
        match self {
            Self::GetToFile(key, dest) => reply(b.get_to_file(&key, &dest).await),
            Self::PutFromFile(key, src) => reply(b.put_from_file(&key, &src).await),
            Self::ReadSmall(key) => match b.read_small(&key).await {
                Ok(object) => backend_wire::small_reply(object.as_deref()),
                Err(e) => failure_reply(&e),
            },
            Self::WriteSmall(key, req, start) => {
                let bytes = req.get(start..).unwrap_or_default();
                reply(b.write_small(&key, bytes).await)
            }
            Self::Exists(key) => reply(b.exists(&key).await),
            Self::ListNames(prefix) => reply(b.list_names(&prefix).await),
        }
    }
}

impl StableCacheBackend for GuestBackend {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8> {
        let f = &self.factory;
        seam_panic::catch(|| match method {
            BACKEND_DECLARATION => reply(Ok(f.declaration())),
            BACKEND_CLOSE => reply(decode::<InstanceRequest>(&req, "close").and_then(|r| {
                // The instance is dropped here; an operation still running
                // holds its own reference and finishes.
                match self.instances.remove(r.id) {
                    Some(Some(_)) => Ok(()),
                    _ => Err(anyhow::anyhow!("no open cache backend instance {}", r.id)),
                }
            })),
            other => reply::<()>(Err(anyhow::anyhow!(
                "cache backend `{}` has no synchronous method {other} (a host from a newer ABI?)",
                f.name()
            ))),
        })
        .unwrap_or_else(|panic| {
            failure_reply(&anyhow::anyhow!(
                "cache backend `{}` panicked: {panic}",
                f.name()
            ))
        })
    }

    extern "C" fn open<'a>(
        &'a self,
        req: SVec<u8>,
        ctx: DynBackendContext,
    ) -> DynFuture<'a, SVec<u8>> {
        let factory = Arc::clone(&self.factory);
        let instances = Arc::clone(&self.instances);
        let ctx = HostCtx(ctx);
        let id = instances.reserve();
        let reserved = Reserved {
            instances: Arc::clone(&instances),
            id,
            opened: false,
        };
        let body = async move {
            let opened = async {
                let req = decode::<OpenRequest>(&req, "open")?;
                let ctx: Arc<dyn BackendContext> = Arc::new(GuestBackendContext { host: ctx });
                let Opened { backend, remedy } = factory.open(ctx, req).await?;
                anyhow::ensure!(instances.fill(id, backend), "the open was abandoned");
                Ok(OpenReply { id, remedy })
            };
            reply(opened.await)
        };
        let call =
            crate::old_serve::spawn_backend_call(body, self.factory.name().to_owned(), "open");
        let fut = async move {
            // Moved whole: a field capture would leave its drop outside.
            let mut reserved = reserved;
            let out = call.await;
            reserved.opened = matches!(backend_wire::decode(&out), Some(Reply::Ok(_)));
            out
        };
        dynify(stabby::boxed::Box::new(fut))
    }

    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let name = self.factory.name().to_owned();
        let call = Op::decode(method, req)
            .and_then(|(id, op)| Ok((self.instances.get(id)?, op)))
            .map_err(|e| e.context(format!("cache backend `{name}`")));
        let body = async move {
            match call {
                Ok((backend, op)) => op.run(&*backend).await,
                Err(e) => failure_reply(&e),
            }
        };
        let fut = crate::old_serve::spawn_backend_call(body, name, "invoke");
        dynify(stabby::boxed::Box::new(fut))
    }
}

#[cfg(test)]
mod tests {
    //! Round trips through the seam in one process: each backend wrapped as
    //! the guest exports it, then as the host loads it
    //! (`hplugin_stabby::backend`), and every answer compared with the same
    //! call made directly.
    use super::*;
    use anyhow::Context as _;
    use hplugin::cache_backend::BackendDecl;
    use hplugin_stabby::abi::StableCacheBackendDyn as _;
    use hplugin_stabby::backend::PluginBackend;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    type Kept = Arc<Mutex<Option<Arc<dyn BackendContext>>>>;

    /// A backend over a map. Some keys misbehave on purpose: `auth` is a
    /// refused credential, `fail` any other failure, `panic` a panic,
    /// `pend` never answers, and `material` reads the context's token. An
    /// open of `mem://pend` never answers either.
    #[derive(Default)]
    struct MemFactory {
        /// The context the last `open` got, as the backend keeps it.
        kept: Kept,
        pend: Pend,
    }

    struct Mem {
        objects: Mutex<BTreeMap<String, Vec<u8>>>,
        ctx: Arc<dyn BackendContext>,
        pend: Pend,
    }

    /// Calls that never answer, and what tells the test about them:
    /// `started` once one runs, `dropped` once it is gone (its task
    /// aborted).
    #[derive(Clone, Default)]
    struct Pend {
        started: Arc<tokio::sync::Notify>,
        dropped: Arc<tokio::sync::Notify>,
    }

    /// Tells `dropped` when the call holding it is gone.
    struct PendGuard(Arc<tokio::sync::Notify>);

    impl Drop for PendGuard {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    impl Pend {
        async fn forever<T>(&self) -> T {
            let _guard = PendGuard(Arc::clone(&self.dropped));
            self.started.notify_one();
            std::future::pending().await
        }

        async fn started(&self) {
            self.started.notified().await;
        }

        /// Waits for the pending call to be dropped, failing as `what` if
        /// it is not within seconds.
        async fn dropped(&self, what: &str) {
            tokio::time::timeout(std::time::Duration::from_secs(10), self.dropped.notified())
                .await
                .unwrap_or_else(|_| panic!("{what}"));
        }
    }

    impl Mem {
        async fn check(&self, key: &str) -> anyhow::Result<()> {
            match key {
                "auth" => Err(BackendFailure::auth(anyhow::anyhow!(
                    "403 Forbidden: bad token"
                )))
                .context("reading `auth`"),
                "fail" => anyhow::bail!("connection reset"),
                "panic" => panic!("the backend fell over"),
                "pend" => self.pend.forever().await,
                _ => Ok(()),
            }
        }

        fn objects(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
            self.objects.lock().unwrap()
        }
    }

    #[async_trait::async_trait]
    impl CacheBackendFactory for MemFactory {
        fn name(&self) -> &str {
            "mem"
        }

        fn declaration(&self) -> BackendDecl {
            BackendDecl {
                schemes: vec!["mem".to_owned(), "memx".to_owned()],
                accepts: vec!["bearer".to_owned(), "basic".to_owned()],
                env_namespace: "HEPH_MEM_".to_owned(),
                kind_label: "mem".to_owned(),
                https_hosts: vec![hplugin::cache_backend::HttpsHost {
                    suffix: "mem.example".to_owned(),
                    rewrites: vec![hplugin::cache_backend::HostRewrite {
                        host: "{bucket}.mem.example".to_owned(),
                        uri: "mem://{bucket}/{path}".to_owned(),
                        options: BTreeMap::from([(
                            "endpoint".to_owned(),
                            "https://{host}".to_owned(),
                        )]),
                    }],
                }],
            }
        }

        async fn open(
            &self,
            ctx: Arc<dyn BackendContext>,
            req: OpenRequest,
        ) -> anyhow::Result<Opened> {
            anyhow::ensure!(!req.uri.contains("refused"), "no such bucket");
            if req.uri == "mem://pend" {
                return self.pend.forever().await;
            }
            *self.kept.lock().unwrap() = Some(Arc::clone(&ctx));
            // Every request field reaches the answer, so one lost on the way
            // shows up as a different remedy.
            let remedy = format!(
                "{} {} {:?} {} {:?} {}",
                req.uri,
                req.concurrency,
                req.options,
                req.cache_env_prefix,
                req.env,
                req.credentialed
            );
            Ok(Opened {
                backend: Arc::new(Mem {
                    objects: Mutex::default(),
                    ctx,
                    pend: self.pend.clone(),
                }),
                remedy: Some(remedy),
            })
        }
    }

    #[async_trait::async_trait]
    impl CacheBackend for Mem {
        async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
            self.check(key).await?;
            let Some(bytes) = self.objects().get(key).cloned() else {
                return Ok(None);
            };
            std::fs::write(dest, &bytes).context("writing dest")?;
            Ok(Some(bytes.len() as u64))
        }

        async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
            self.check(key).await?;
            let bytes = std::fs::read(src).context("reading src")?;
            self.objects().insert(key.to_owned(), bytes);
            Ok(())
        }

        async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.check(key).await?;
            if key == "material" {
                let m = self.ctx.material().await?;
                return Ok(m.fields.get("token").map(|t| t.clone().into_bytes()));
            }
            if key == "boxed-material" {
                // As a store's credential provider reports it: boxed, which
                // drops anyhow's outermost type.
                let m = self.ctx.material().await.map_err(|e| {
                    let boxed: Box<dyn std::error::Error + Send + Sync> = e.into();
                    anyhow::Error::from_boxed(boxed).context("signing the request")
                })?;
                return Ok(m.fields.get("token").map(|t| t.clone().into_bytes()));
            }
            if key == "thread" {
                let t = std::thread::current();
                return Ok(Some(format!("{:?} {:?}", t.name(), t.id()).into_bytes()));
            }
            Ok(self.objects().get(key).cloned())
        }

        async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
            self.check(key).await?;
            self.objects().insert(key.to_owned(), bytes.to_vec());
            Ok(())
        }

        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            self.check(key).await?;
            Ok(self.objects().contains_key(key))
        }

        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            self.check(prefix).await?;
            Ok(self
                .objects()
                .keys()
                .filter_map(|k| k.strip_prefix(prefix))
                .map(|k| k.rsplit('/').next().unwrap_or(k).to_owned())
                .collect())
        }
    }

    /// The host's side of the context: a token, or a refused credential.
    struct FakeCtx {
        token: Option<String>,
    }

    #[async_trait::async_trait]
    impl BackendContext for FakeCtx {
        async fn material(&self) -> anyhow::Result<Material> {
            let Some(token) = &self.token else {
                return Err(BackendFailure::auth(anyhow::anyhow!(
                    "the token was revoked"
                )));
            };
            Ok(Material {
                fields: BTreeMap::from([("token".to_owned(), token.clone())]),
                ..Material::default()
            })
        }
    }

    /// A context whose credential made every operation skip.
    struct SkipCtx;

    #[async_trait::async_trait]
    impl BackendContext for SkipCtx {
        async fn material(&self) -> anyhow::Result<Material> {
            Err(BackendFailure::skip(anyhow::anyhow!("credential lapsed")))
        }
    }

    /// A context whose credential never arrives.
    struct PendCtx(Pend);

    #[async_trait::async_trait]
    impl BackendContext for PendCtx {
        async fn material(&self) -> anyhow::Result<Material> {
            self.0.forever().await
        }
    }

    fn ctx(token: &str) -> Arc<dyn BackendContext> {
        Arc::new(FakeCtx {
            token: Some(token.to_owned()),
        })
    }

    fn open_request() -> OpenRequest {
        OpenRequest {
            uri: "mem://bucket/prefix".to_owned(),
            concurrency: 7,
            options: BTreeMap::from([
                ("endpoint".to_owned(), "http://127.0.0.1:9".to_owned()),
                ("region".to_owned(), "eu-west-3".to_owned()),
            ]),
            cache_env_prefix: "HEPH_CACHE_MAIN_".to_owned(),
            env: vec![("HEPH_MEM_KEY".to_owned(), "v".to_owned())],
            credentialed: true,
        }
    }

    fn loaded(factory: MemFactory) -> PluginBackend {
        PluginBackend::new(
            "test",
            "mem".to_owned(),
            make_dyn_backend(Arc::new(factory)),
        )
        .expect("load")
    }

    async fn open(f: &dyn CacheBackendFactory) -> Opened {
        f.open(ctx("t0k"), open_request()).await.expect("open")
    }

    /// Every answer each op gives, in order, over one backend.
    async fn script(b: &dyn CacheBackend, dir: &Path) -> Vec<String> {
        let src = dir.join("src");
        std::fs::write(&src, b"blob bytes").unwrap();
        let empty = dir.join("empty");
        std::fs::write(&empty, b"").unwrap();
        let mut out = Vec::new();
        let mut note = |v: String| out.push(v);
        note(format!(
            "{:?}",
            b.put_from_file("rev/a/blob", &src).await.unwrap()
        ));
        note(format!(
            "{:?}",
            b.put_from_file("rev/a/zero", &empty).await.unwrap()
        ));
        let dest = dir.join("dest");
        note(format!(
            "{:?}",
            b.get_to_file("rev/a/blob", &dest).await.unwrap()
        ));
        note(format!("{:?}", std::fs::read(&dest).unwrap()));
        note(format!(
            "{:?}",
            b.get_to_file("rev/a/zero", &dest).await.unwrap()
        ));
        note(format!("{:?}", std::fs::read(&dest).unwrap()));
        note(format!(
            "{:?}",
            b.get_to_file("rev/a/none", &dest).await.unwrap()
        ));
        note(format!(
            "{:?}",
            b.write_small("rev/m", b"\x00manifest\xff").await.unwrap()
        ));
        note(format!("{:?}", b.write_small("rev/e", b"").await.unwrap()));
        note(format!("{:?}", b.read_small("rev/m").await.unwrap()));
        note(format!("{:?}", b.read_small("rev/e").await.unwrap()));
        note(format!("{:?}", b.read_small("rev/none").await.unwrap()));
        note(format!("{:?}", b.read_small("material").await.unwrap()));
        note(format!("{:?}", b.exists("rev/m").await.unwrap()));
        note(format!("{:?}", b.exists("rev/none").await.unwrap()));
        note(format!("{:?}", b.list_names("rev/a/").await.unwrap()));
        note(format!("{:?}", b.list_names("nothing/").await.unwrap()));
        out
    }

    #[test]
    fn every_backend_op_round_trips_to_the_direct_answer() {
        let dir = tempfile::tempdir().unwrap();
        let direct = MemFactory::default();
        let host = loaded(MemFactory::default());
        assert_eq!(host.name(), "mem");
        assert_eq!(host.declaration(), direct.declaration());
        rt().block_on(async {
            let d = open(&direct).await;
            let h = open(&host).await;
            assert_eq!(h.remedy, d.remedy);
            let (dd, hd) = (dir.path().join("d"), dir.path().join("h"));
            std::fs::create_dir_all(&dd).unwrap();
            std::fs::create_dir_all(&hd).unwrap();
            let want = script(&*d.backend, &dd).await;
            assert_eq!(script(&*h.backend, &hd).await, want);
            assert!(
                want.contains(&"Some([116, 48, 107])".to_owned()),
                "{want:?}"
            );
        });
    }

    /// No runtime around the host (a test harness): the context's material
    /// is fetched inline, and the ops still run on the plugin's runtime.
    #[test]
    fn the_seam_works_with_no_host_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let host = loaded(MemFactory::default());
        let out = futures::executor::block_on(async {
            let h = open(&host).await;
            script(&*h.backend, dir.path()).await
        });
        assert_eq!(out.len(), 17);
    }

    /// Every cache a plugin opens runs on one small runtime, built once: N
    /// opens and their concurrent calls land on at most
    /// `BACKEND_WORKERS` threads, all the backend runtime's.
    #[test]
    fn opening_n_caches_shares_one_small_runtime() {
        const N: usize = 8;
        let host = loaded(MemFactory::default());
        let threads = rt().block_on(async {
            let mut opened = Vec::with_capacity(N);
            for _ in 0..N {
                opened.push(open(&host).await.backend);
            }
            let calls = opened
                .iter()
                .flat_map(|b| (0..4).map(move |_| b.read_small("thread")));
            futures::future::try_join_all(calls).await.unwrap()
        });
        assert_eq!(crate::backend_runtime::backend_runtimes_built(), 1);
        let threads: std::collections::BTreeSet<String> = threads
            .into_iter()
            .map(|t| String::from_utf8(t.expect("the backend answers")).unwrap())
            .collect();
        assert!(
            threads
                .iter()
                .all(|t| t.starts_with("Some(\"heph-plugin-backend\")")),
            "{threads:?}"
        );
        assert!(
            threads.len() <= crate::backend_runtime::BACKEND_WORKERS,
            "{} caches ran on {} threads: {threads:?}",
            N,
            threads.len()
        );
    }

    #[test]
    fn write_small_frames_an_empty_and_a_large_body() {
        let host = loaded(MemFactory::default());
        let large: Vec<u8> = (0..(8u32 << 20)).map(|i| (i % 251) as u8).collect();
        rt().block_on(async {
            let h = open(&host).await.backend;
            for body in [&b""[..], &large[..]] {
                h.write_small("k", body).await.unwrap();
                assert_eq!(h.read_small("k").await.unwrap().as_deref(), Some(body));
            }
        });
    }

    fn kind_and_text(err: &anyhow::Error) -> (FailureKind, String) {
        (BackendFailure::kind_of(err), format!("{err:#}"))
    }

    #[test]
    fn auth_and_other_failures_keep_their_kind_across_the_seam() {
        let host = loaded(MemFactory::default());
        rt().block_on(async {
            let h = open(&host).await.backend;
            let (kind, text) = kind_and_text(&h.read_small("auth").await.unwrap_err());
            assert_eq!(kind, FailureKind::Auth, "{text}");
            assert!(text.contains("403 Forbidden: bad token"), "{text}");
            let (kind, text) = kind_and_text(&h.exists("fail").await.unwrap_err());
            assert_eq!(kind, FailureKind::Other, "{text}");
            assert!(text.contains("connection reset"), "{text}");
            // The host's refused credential reaches the backend typed too,
            // and its failure back to the host.
            let revoked = Arc::new(FakeCtx { token: None });
            let h = host.open(revoked, open_request()).await.unwrap().backend;
            let (kind, text) = kind_and_text(&h.read_small("material").await.unwrap_err());
            assert_eq!(kind, FailureKind::Auth, "{text}");
            assert!(text.contains("the token was revoked"), "{text}");
            // D33: so does the host's skip, both ways, so the host keeps it
            // out of the breaker.
            let h = host.open(Arc::new(SkipCtx), open_request()).await;
            let h = h.unwrap().backend;
            let (kind, text) = kind_and_text(&h.read_small("material").await.unwrap_err());
            assert_eq!(kind, FailureKind::Skip, "{text}");
            assert!(text.contains("credential lapsed"), "{text}");
            let boxed = h.read_small("boxed-material").await.unwrap_err();
            let (kind, text) = kind_and_text(&boxed);
            assert_eq!(kind, FailureKind::Skip, "a boxed skip stays one: {text}");
            let refused = OpenRequest {
                uri: "mem://refused".to_owned(),
                ..open_request()
            };
            let (kind, text) = kind_and_text(&host.open(ctx("t"), refused).await.unwrap_err());
            assert_eq!(kind, FailureKind::Other, "{text}");
            assert!(text.contains("no such bucket"), "{text}");
        });
    }

    /// The error of a cache that does not open says the scheme of its address,
    /// and neither the password nor the signature it was configured with.
    #[test]
    fn a_failed_open_hides_the_addresss_secrets() {
        let host = loaded(MemFactory::default());
        rt().block_on(async {
            let refused = OpenRequest {
                uri: "mem://user:s3cr3t-pw@refused/pre?sig=s3cr3t-sig".to_owned(),
                ..open_request()
            };
            let (_, text) = kind_and_text(&host.open(ctx("t"), refused).await.unwrap_err());
            assert!(text.contains("opening a `mem://` cache"), "{text}");
            assert!(!text.contains("user") && !text.contains("/pre"), "{text}");
            assert!(text.contains("no such bucket"), "{text}");
            assert!(!text.contains("s3cr3t"), "{text}");
        });
    }

    #[test]
    fn a_backend_panic_is_the_calls_error() {
        let host = loaded(MemFactory::default());
        rt().block_on(async {
            let h = open(&host).await.backend;
            let text = format!("{:#}", h.write_small("panic", b"x").await.unwrap_err());
            assert!(text.contains("the backend fell over"), "{text}");
            // The instance outlives a panicked call.
            assert!(!h.exists("k").await.unwrap());
        });

        struct PanickingDecl;
        #[async_trait::async_trait]
        impl CacheBackendFactory for PanickingDecl {
            fn name(&self) -> &str {
                "boom"
            }
            fn declaration(&self) -> BackendDecl {
                panic!("no declaration today")
            }
            async fn open(
                &self,
                _: Arc<dyn BackendContext>,
                _: OpenRequest,
            ) -> anyhow::Result<Opened> {
                anyhow::bail!("unreachable")
            }
        }
        let err = PluginBackend::new(
            "test",
            "boom".to_owned(),
            make_dyn_backend(Arc::new(PanickingDecl)),
        )
        .err()
        .expect("a panicking declaration fails the load");
        assert!(
            format!("{err:#}").contains("no declaration today"),
            "{err:#}"
        );
    }

    fn reply_error(reply: &[u8]) -> String {
        match backend_wire::decode(reply) {
            Some(Reply::Err { error, .. }) => format!(
                "{:#}",
                plugin_abi::convert_stabby::error_from_bytes(
                    error,
                    hplugin::diagnostic::Stage::Run,
                    None,
                    None
                )
            ),
            other => panic!("not an error: {other:?}"),
        }
    }

    #[test]
    fn an_unknown_backend_method_is_an_error_naming_it() {
        let handle = make_dyn_backend(Arc::new(MemFactory::default()));
        let sync = reply_error(&handle.call(99, SVec::new()));
        assert!(sync.contains("no synchronous method 99"), "{sync}");
        let req = SVec::from(&br#"{"id":1,"key":"k"}"#[..]);
        let waiting = reply_error(&futures::executor::block_on(handle.invoke(98, req)));
        assert!(waiting.contains("no method 98"), "{waiting}");
    }

    #[test]
    fn a_context_used_after_close_is_an_error() {
        let factory = MemFactory::default();
        let kept = Arc::clone(&factory.kept);
        let handle = make_dyn_backend(Arc::new(factory));
        let host = PluginBackend::new("test", "mem".to_owned(), handle).expect("load");
        rt().block_on(async {
            let h = open(&host).await.backend;
            let ctx = kept
                .lock()
                .unwrap()
                .clone()
                .expect("the backend kept its context");
            let m = ctx.material().await.unwrap();
            assert_eq!(m.fields.get("token").map(String::as_str), Some("t0k"));
            drop(h);
            let err = ctx.material().await.unwrap_err();
            assert!(
                format!("{err:#}").contains("used after its cache was closed"),
                "{err:#}"
            );
        });
    }

    /// A host context that answers nothing: the raw-handle test never asks.
    struct NoCtx;

    impl hplugin_stabby::abi::StableBackendContext for NoCtx {
        extern "C" fn call(&self, _: u32, _: SVec<u8>) -> SVec<u8> {
            failure_reply(&anyhow::anyhow!("no context"))
        }
        extern "C" fn invoke<'a>(&'a self, _: u32, _: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            dynify(stabby::boxed::Box::new(async {
                failure_reply(&anyhow::anyhow!("no context"))
            }))
        }
    }

    /// Driven through the raw handle, so the test holds the instance id the
    /// host wrapper keeps to itself.
    #[test]
    fn a_closed_instance_answers_no_more_calls() {
        let handle = make_dyn_backend(Arc::new(MemFactory::default()));
        let req = json(&open_request());
        let reply =
            futures::executor::block_on(handle.open(req, dynify(stabby::boxed::Box::new(NoCtx))));
        let Some(Reply::Ok(body)) = backend_wire::decode(&reply) else {
            panic!("open failed: {}", reply_error(&reply));
        };
        let OpenReply { id, .. } = serde_json::from_slice(body).unwrap();
        let exists = || {
            let req = json(&KeyRequest {
                id,
                key: "k".to_owned(),
            });
            futures::executor::block_on(handle.invoke(BACKEND_EXISTS, req))
        };
        assert!(matches!(
            backend_wire::decode(&exists()),
            Some(Reply::Ok(b"false"))
        ));
        let close = || handle.call(BACKEND_CLOSE, json(&InstanceRequest { id }));
        assert!(matches!(
            backend_wire::decode(&close()),
            Some(Reply::Ok(b"null"))
        ));
        let want = format!("no open cache backend instance {id}");
        let after = reply_error(&exists());
        assert!(after.contains(&want), "{after}");
        let again = reply_error(&close());
        assert!(again.contains(&want), "{again}");
    }

    fn json<T: Serialize>(v: &T) -> SVec<u8> {
        SVec::from(serde_json::to_vec(v).expect("encode").as_slice())
    }

    /// The host dropping a call (a cancel, a stall, a timeout) stops the
    /// plugin's task for it, rather than leaving it running on the plugin's
    /// runtime with its connection and its store permit.
    #[test]
    fn a_dropped_call_stops_the_plugins_task() {
        let factory = MemFactory::default();
        let pend = factory.pend.clone();
        let host = loaded(factory);
        rt().block_on(async {
            let h = open(&host).await.backend;
            tokio::select! {
                _ = h.read_small("pend") => panic!("a pending call answered"),
                () = pend.started() => {}
            }
            pend.dropped("the plugin's task outlived the call the host dropped")
                .await;
        });
    }

    /// An open the host drops half way stops the plugin's task and leaves
    /// no instance behind in the plugin's table.
    #[test]
    fn a_dropped_open_leaves_no_instance_behind() {
        let factory = MemFactory::default();
        let pend = factory.pend.clone();
        let instances = Arc::<Instances>::default();
        let handle = dynify(stabby::boxed::Box::new(GuestBackend {
            factory: Arc::new(factory),
            instances: Arc::clone(&instances),
        }));
        let host = PluginBackend::new("test", "mem".to_owned(), handle).expect("load");
        let req = OpenRequest {
            uri: "mem://pend".to_owned(),
            ..open_request()
        };
        rt().block_on(async {
            tokio::select! {
                _ = host.open(ctx("t0k"), req) => panic!("a pending open answered"),
                () = pend.started() => {}
            }
            pend.dropped("the plugin's open outlived the host's").await;
        });
        assert!(
            instances.lock().is_empty(),
            "a dropped open left {} instance(s) behind",
            instances.lock().len()
        );
    }

    /// A call dropped while the plugin waits on the host for material stops
    /// the host's fetch too, across both runtimes.
    #[test]
    fn a_dropped_call_stops_the_hosts_material_fetch() {
        let pend = Pend::default();
        let host = loaded(MemFactory::default());
        rt().block_on(async {
            let h = host
                .open(Arc::new(PendCtx(pend.clone())), open_request())
                .await
                .expect("open")
                .backend;
            tokio::select! {
                _ = h.read_small("material") => panic!("a pending credential answered"),
                () = pend.started() => {}
            }
            pend.dropped("the host's material fetch outlived the dropped call")
                .await;
        });
    }
}
