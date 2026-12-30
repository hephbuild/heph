//! A cache backend that does what the key says. `tests/library/caches.rs` asks it.

use anyhow::Context as _;
use hplugin::cache_backend::{
    BackendContext, BackendDecl, BackendFailure, CacheBackend, CacheBackendFactory, OpenRequest,
    Opened,
};
use hplugin::credential::Material;
use hplugin::error::CancelledError;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

pub(crate) struct Caches {
    /// The kinds of material that it takes. heph lets a cache that takes none write without any.
    pub(crate) accepts: Vec<String>,
}

type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

/// What is stored under each address, whoever opens it.
static STORES: Mutex<BTreeMap<String, Objects>> = Mutex::new(BTreeMap::new());

/// The context of the cache that was opened to keep it, also once that cache is closed.
static KEPT: Mutex<Option<Arc<dyn BackendContext>>> = Mutex::new(None);

/// The token in the material that `context` has.
async fn token(context: &dyn BackendContext) -> anyhow::Result<Option<Vec<u8>>> {
    let material: Material = context.material().await?;
    let token = material.fields.get("token");
    Ok(token.map(|token| token.as_bytes().to_vec()))
}

struct Cache {
    context: Arc<dyn BackendContext>,
    objects: Objects,
    /// What to do when it is closed.
    closes: String,
    /// How a write of a blob ends, and one of a manifest.
    ends: [String; 2],
}

/// Counts under [`LET_GO`] that a write was dropped before its end.
struct Writes<'a>(Option<&'a Cache>);

/// The object that says how many writes were dropped, a byte each.
const LET_GO: &str = "let_go";

impl Drop for Writes<'_> {
    fn drop(&mut self) {
        if let Some(cache) = self.0
            && !std::thread::panicking()
        {
            let objects = cache.objects.lock();
            let mut objects = objects.unwrap_or_else(PoisonError::into_inner);
            objects.entry(LET_GO.to_owned()).or_default().push(b'x');
        }
    }
}

#[async_trait::async_trait]
impl CacheBackendFactory for Caches {
    fn name(&self) -> &str {
        "caches"
    }

    fn declaration(&self) -> BackendDecl {
        BackendDecl {
            schemes: vec!["toy".to_owned()],
            accepts: self.accepts.clone(),
            env_namespace: String::new(),
            kind_label: "toy".to_owned(),
            https_hosts: Vec::new(),
        }
    }

    async fn open(
        &self,
        context: Arc<dyn BackendContext>,
        request: OpenRequest,
    ) -> anyhow::Result<Opened> {
        let closes = request.option("closes").unwrap_or_default().to_owned();
        match request.option("opens") {
            Some("fails") => anyhow::bail!("no such store"),
            Some("panics") => panic!("a panic in open"),
            Some("gives_up") => return Err(CancelledError.into()),
            Some("asks") => drop(context.material().await?),
            Some(how @ ("keeps" | "keeps_and_fails")) => {
                let kept = KEPT.lock();
                *kept.unwrap_or_else(PoisonError::into_inner) = Some(context.clone());
                anyhow::ensure!(how == "keeps", "no such store");
            }
            Some("holds") => {
                let _held = context.material().await?;
                std::future::pending::<()>().await;
            }
            _ => {}
        }
        let stores = STORES.lock();
        let mut stores = stores.unwrap_or_else(PoisonError::into_inner);
        let objects = stores.entry(request.uri.clone()).or_default().clone();
        // `toy://<of a blob>-<of a manifest>/`.
        let ends = request.uri.split(['/', '-']);
        let mut ends = ends.skip(2).map(str::to_owned);
        let backend = Arc::new(Cache {
            context,
            objects,
            closes,
            ends: [(); 2].map(|()| ends.next().unwrap_or_default()),
        });
        // A setting that a cache in heph's config has too.
        let remedy = request.option("region").map(str::to_owned);
        Ok(Opened { backend, remedy })
    }
}

impl Cache {
    fn put(&self, key: &str, object: Vec<u8>) {
        let objects = self.objects.lock();
        let mut objects = objects.unwrap_or_else(PoisonError::into_inner);
        objects.insert(key.to_owned(), object);
    }

    /// Writes `object`, unless a write to this cache `ends` before that. Then half of it is there, which
    /// heph forbids: a backend that does it shows what heph itself sees to.
    async fn write(&self, key: &str, mut object: Vec<u8>, ends: &str) -> anyhow::Result<()> {
        if matches!(ends, "fails" | "never" | "lies" | "gives_up" | "auth") {
            object.truncate(object.len() / 2);
            self.put(key, object);
            self.put("halves", Vec::new());
            if ends == "never" {
                self.put("hangs", Vec::new());
            }
            return if ends == "lies" {
                Ok(())
            } else {
                self.object(ends).await.map(drop)
            };
        }
        let mut writes = Writes(Some(self));
        let ended = self.object(key).await;
        writes.0 = None;
        ended?;
        self.put(key, object);
        Ok(())
    }

    async fn object(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match key {
            "fails" => anyhow::bail!("the store is away"),
            "auth" => Err(BackendFailure::auth(anyhow::anyhow!("403"))),
            // Nobody has asked for it.
            "gives_up" => Err(anyhow::Error::new(CancelledError).context("giving up")),
            "gives_up_auth" => Err(BackendFailure::auth(CancelledError.into())),
            "panics" => panic!("a panic in a call"),
            "never" => std::future::pending().await,
            "holds" => {
                let _held = self.context.material().await?;
                std::future::pending().await
            }
            // `<name> <how many there are of it> <which one>`.
            "thread" => {
                let thread = std::thread::current();
                let workers = tokio::runtime::Handle::current().metrics().num_workers();
                let name = thread.name().context("a thread without a name")?;
                let said = format!("{name} {workers} {:?}", thread.id());
                Ok(Some(said.into_bytes()))
            }
            "material" => token(&*self.context).await,
            "material_of_the_kept" => {
                let kept = {
                    let kept = KEPT.lock();
                    kept.unwrap_or_else(PoisonError::into_inner).clone()
                };
                token(&*kept.context("no cache was opened to keep its context")?).await
            }
            _ => {
                let objects = self.objects.lock();
                let objects = objects.unwrap_or_else(PoisonError::into_inner);
                Ok(objects.get(key).cloned())
            }
        }
    }
}

#[async_trait::async_trait]
impl CacheBackend for Cache {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        if key == "sized" {
            return Ok(Some(std::fs::metadata(dest)?.len()));
        }
        // What has arrived before it ends as the key says.
        std::fs::write(dest, "part")?;
        if key == "lies" {
            let _held = self.context.material().await?;
            return Ok(Some(5));
        }
        let Some(object) = self.object(key).await? else {
            std::fs::write(dest, "")?;
            return Ok(None);
        };
        std::fs::write(dest, &object)?;
        Ok(Some(u64::try_from(object.len())?))
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        if key == "sized" {
            let size = std::fs::metadata(src)?.len();
            self.put(key, size.to_string().into_bytes());
            return Ok(());
        }
        let [ends, _] = &self.ends;
        self.write(key, std::fs::read(src)?, ends).await
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match &self.ends {
            // Such a cache gives up on everything.
            [_, ends] if ends == "gives_up" => self.object(ends).await,
            _ => self.object(key).await,
        }
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let [_, ends] = &self.ends;
        self.write(key, bytes.to_vec(), ends).await
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        Ok(self.object(key).await?.is_some())
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.object(prefix).await?;
        let objects = self.objects.lock();
        let objects = objects.unwrap_or_else(PoisonError::into_inner);
        let under = format!("{}/", prefix.trim_end_matches('/'));
        let names = objects.keys().filter_map(|key| key.strip_prefix(&under));
        let names = names.filter_map(|key| key.rsplit('/').next());
        Ok(names.map(str::to_owned).collect())
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        // A store's client may start work of its own as it goes.
        drop(tokio::spawn(async {}));
        match self.closes.split_once(':') {
            None if self.closes == "panics" => panic!("a panic in close"),
            Some((how, file)) => self.flush(how, Path::new(file)),
            None => {}
        }
    }
}

impl Cache {
    /// Writes its last data to `file`, as a store does that keeps what it is given for a while.
    fn flush(&self, how: &str, file: &Path) {
        crate::write(file, "begun");
        match how {
            "slowly" => std::thread::sleep(Duration::from_millis(500)),
            // Until the test lets it, or has waited for this in vain.
            _ => {
                let since = Instant::now();
                while !file.with_extension("over").exists()
                    && since.elapsed() < Duration::from_secs(5)
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        if how == "asks" {
            let answer = Handle::current().block_on(self.context.material());
            crate::write(file, &format!(", {:#}", answer.expect_err("it is closed")));
        }
        crate::write(file, ", done");
    }
}
