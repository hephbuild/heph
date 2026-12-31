//! A remote cache served by a plugin's backend, registered in-process. The
//! engine gives a scheme that it does not serve itself to the plugin that
//! declares it. It builds its caches only once every plugin has registered, and
//! then refuses a scheme that no plugin provides.

use crate::common::{buildfile_provider, run_drain};
use heph::engine::{Config, Engine, HomeDir, PluginParts, RemoteCacheDef};
use heph::pluginexec;
use hplugin::cache_backend::{
    BackendContext, BackendDecl, BackendFailure, CacheBackend, CacheBackendFactory, OpenRequest,
    Opened,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Objects by key, shared by every engine of a test: the remote.
type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

/// A backend kind serving `blob://` from memory, counting its opens, taking
/// `accepts` from a credential.
struct BlobFactory {
    objects: Objects,
    opened: Arc<Mutex<Vec<String>>>,
    accepts: Vec<String>,
    gate: Gate,
}

/// What the store was asked, by operation, and the operation whose requests it
/// refuses.
#[derive(Clone, Default)]
struct Gate {
    refused: Option<&'static str>,
    asked: Arc<Mutex<Vec<&'static str>>>,
}

impl Gate {
    fn pass(&self, op: &'static str) -> anyhow::Result<()> {
        self.note(op);
        if self.refused == Some(op) {
            return Err(BackendFailure::auth(anyhow::anyhow!("no {op} for you")));
        }
        Ok(())
    }

    fn note(&self, op: &'static str) {
        self.asked.lock().expect("asked").push(op);
    }
}

#[async_trait::async_trait]
impl CacheBackendFactory for BlobFactory {
    fn name(&self) -> &str {
        "store"
    }

    fn declaration(&self) -> BackendDecl {
        BackendDecl {
            schemes: vec!["blob".into()],
            kind_label: "blob".into(),
            accepts: self.accepts.clone(),
            ..Default::default()
        }
    }

    async fn open(&self, _: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        self.opened.lock().expect("opened").push(req.uri);
        Ok(Opened {
            backend: Arc::new(BlobBackend(Arc::clone(&self.objects), self.gate.clone())),
            remedy: None,
        })
    }
}

struct BlobBackend(Objects, Gate);

impl BlobBackend {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.0.lock().expect("objects").get(key).cloned()
    }

    fn put(&self, key: &str, bytes: Vec<u8>) {
        self.0
            .lock()
            .expect("objects")
            .insert(key.to_owned(), bytes);
    }
}

#[async_trait::async_trait]
impl CacheBackend for BlobBackend {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        self.1.pass("get_to_file")?;
        let Some(bytes) = self.get(key) else {
            return Ok(None);
        };
        tokio::fs::write(dest, &bytes).await?;
        Ok(Some(bytes.len() as u64))
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        self.1.pass("put_from_file")?;
        self.put(key, tokio::fs::read(src).await?);
        Ok(())
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.1.pass("read_small")?;
        Ok(self.get(key))
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.1.pass("write_small")?;
        self.put(key, bytes.to_vec());
        Ok(())
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.1.pass("exists")?;
        Ok(self.get(key).is_some())
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.1.pass("list_names")?;
        Ok(self
            .0
            .lock()
            .expect("objects")
            .keys()
            .filter(|k| k.starts_with(prefix))
            // An object's name is its key's last segment.
            .filter_map(|k| k.rsplit('/').next())
            .map(str::to_owned)
            .collect())
    }
}

const URI: &str = "blob://bucket/heph";

/// An engine over `root` with one read-write cache at [`URI`]. Nothing is
/// registered yet: the cache's plugin comes after `Engine::new`.
fn engine_with_blob_cache(root: &Path) -> Engine {
    engine_with_blob_cache_writing(root, true)
}

/// [`engine_with_blob_cache`], its cache writing as `write` says.
fn engine_with_blob_cache_writing(root: &Path, write: bool) -> Engine {
    let mut e = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: "shared".into(),
            uri: URI.into(),
            read: true,
            write,
            concurrency: 10,
            endpoint: None,
            region: None,
            credential: None,
        }],
        ..Config::for_tests(root)
    })
    .expect("engine: the cache's plugin is not needed yet");
    e.register_provider(|init| buildfile_provider(init.root.to_path_buf(), init))
        .expect("register buildfile provider");
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .expect("register bash driver");
    e
}

fn register_blob(e: &mut Engine, plugin: &str, objects: &Objects) -> Arc<Mutex<Vec<String>>> {
    register_blob_accepting(e, plugin, objects, &[])
}

/// [`register_blob`], its backend taking `accepts` from a credential.
fn register_blob_accepting(
    e: &mut Engine,
    plugin: &str,
    objects: &Objects,
    accepts: &[&str],
) -> Arc<Mutex<Vec<String>>> {
    let opened = Arc::new(Mutex::new(Vec::new()));
    let factory = BlobFactory {
        objects: Arc::clone(objects),
        opened: Arc::clone(&opened),
        accepts: accepts.iter().map(|s| (*s).to_owned()).collect(),
        gate: Gate::default(),
    };
    e.register_plugin(plugin, |_| {
        Ok(PluginParts::default().with_cache_backends(vec![Arc::new(factory)]))
    })
    .expect("register the backend plugin");
    opened
}

fn write_random_target(root: &Path) {
    std::fs::create_dir_all(root.join("pkg")).expect("mkdir pkg");
    std::fs::write(
        root.join("pkg").join("BUILD"),
        r#"target(name = "t", driver = "bash", run = "echo $RANDOM$RANDOM$RANDOM > $OUT", out = "out.txt")
target(name = "u", driver = "bash", run = "echo u > $OUT", out = "u.txt")"#,
    )
    .expect("write BUILD");
}

/// The target prints a random value, so an unchanged output proves a cache hit.
/// The cold engine finishes its caches explicitly, as a command does. The warm
/// engine never does, so its caches are built on first use. Both register the
/// cache's plugin after `Engine::new`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_backend_serves_a_custom_scheme_end_to_end() {
    let root = tempfile::tempdir().expect("root");
    write_random_target(root.path());
    let objects = Objects::default();

    let mut cold = engine_with_blob_cache(root.path());
    let cold_opens = register_blob(&mut cold, "blobstore", &objects);
    cold.finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect("the plugin provides blob://");
    let cold = Arc::new(cold);
    let out_cold = run_drain(&cold, "//pkg:t").await;
    drop(cold);
    assert!(
        !objects.lock().expect("objects").is_empty(),
        "the cold run wrote nothing to the plugin's backend"
    );
    assert_eq!(*cold_opens.lock().expect("opened"), [URI]);

    std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache")).expect("rm local cache");

    let mut warm = engine_with_blob_cache(root.path());
    let warm_opens = register_blob(&mut warm, "blobstore", &objects);
    let warm = Arc::new(warm);
    let out_warm = run_drain(&warm, "//pkg:t").await;
    assert_eq!(
        out_warm, out_cold,
        "the warm run re-executed instead of reading the plugin's backend"
    );
    assert_eq!(*warm_opens.lock().expect("opened"), [URI]);
}

/// The store of a loaded backend refuses a manifest, an object or a listing.
/// heph asks once, warns once, and builds without the cache. It does not ask
/// the cache again, not even for the next target.
#[tokio::test]
async fn a_loaded_backend_that_is_refused_is_asked_once_and_told_once() {
    use heph::engine::{OutputMatcher, ResultOptions};

    let root = hcore::fsutil::tempdir().expect("root");
    write_random_target(root.path());
    let objects = Objects::default();
    let mut cold = engine_with_blob_cache(root.path());
    register_blob(&mut cold, "blobstore", &objects);
    let out_cold = run_drain(&Arc::new(cold), "//pkg:t").await;
    let stored = objects.lock().expect("objects").len();

    // A caller that reads no output has heph list what is there.
    for (outputs, asks) in [
        (OutputMatcher::All, &["read_small"][..]),
        (OutputMatcher::All, &["read_small", "get_to_file"]),
        (OutputMatcher::None, &["read_small", "list_names"]),
    ] {
        let refused = *asks.last().expect("one is refused");
        std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache")).expect("rm cache");
        let gate = Gate {
            refused: Some(refused),
            ..Gate::default()
        };
        let factory = BlobFactory {
            objects: Arc::clone(&objects),
            opened: Arc::default(),
            accepts: Vec::new(),
            gate: gate.clone(),
        };
        let mut e = engine_with_blob_cache(root.path());
        e.register_plugin("blobstore", |init| {
            let parts = PluginParts::default().with_cache_backends(vec![Arc::new(factory)]);
            plugin_testkit::over(init, parts)
        })
        .expect("register the loaded backend");
        let e = Arc::new(e);
        let (out, warnings) = crate::cache_credential::capture_warnings(async {
            let addr = heph::htaddr::parse_addr("//pkg:t").expect("addr");
            let rs = e.new_state();
            let opts = ResultOptions::default();
            let run = Arc::clone(&e).result_addr(rs.clone(), &addr, outputs, &opts);
            drop(run.await.expect("it builds without the cache"));
            crate::common::drain(rs).await;
            run_drain(&e, "//pkg:u").await;
            run_drain(&e, "//pkg:t").await
        })
        .await;
        assert_ne!(out, out_cold, "{refused}: the target ran");
        assert_eq!(*gate.asked.lock().expect("asked"), asks, "{refused}");
        assert_eq!(
            warnings.matches("remote cache").count(),
            1,
            "{refused}: {warnings}"
        );
        assert!(
            warnings.contains("authentication failed")
                && warnings.contains(&format!("no {refused} for you")),
            "{refused}: {warnings}"
        );
        assert_eq!(objects.lock().expect("objects").len(), stored);
    }
}

/// `Engine::new` needs no plugin, so the engine starts. Finishing its caches
/// with no plugin for the scheme is a typed error that names the cache, the
/// scheme and both solutions: add the plugin to `plugins:` in `.hephconfig`, or
/// remove the cache from `caches:`. The host does not know which plugin serves
/// a scheme, so it prints no literal plugin entry. A lenient engine leaves the
/// cache out and still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheme_without_its_plugin_names_it_and_carries_a_typed_kind() {
    let root = tempfile::tempdir().expect("root");
    write_random_target(root.path());

    let strict = engine_with_blob_cache(root.path());
    let err = strict
        .finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect_err("no plugin provides blob://");
    let missing = err
        .chain()
        .find_map(|e| e.downcast_ref::<heph::engine::MissingCacheBackend>())
        .expect("typed MissingCacheBackend");
    assert_eq!(
        (missing.cache.as_str(), missing.scheme.as_str()),
        ("shared", "blob")
    );
    let msg = format!("{err:#}");
    for part in [
        "remote cache `shared`",
        "`blob://`",
        "`plugins:`",
        "`.hephconfig`",
        "remove the cache `shared` from `caches:`",
    ] {
        assert!(msg.contains(part), "{part:?} missing from: {msg}");
    }

    let lenient = engine_with_blob_cache(root.path());
    lenient
        .finish_remote_caches(heph::engine::MissingBackend::Skip)
        .expect("left out");
    let lenient = Arc::new(lenient);
    assert!(lenient.remote_caches().is_empty());
    assert!(!run_drain(&lenient, "//pkg:t").await.trim().is_empty());
}

/// A cache with `write: true` and no `credential:`, on a backend that signs
/// with one, would send its uploads unsigned and turn itself off at the first.
/// So the strict engine refuses it before any target runs. The typed error
/// names the cache, the kind the backend takes and both solutions, and nothing
/// reaches the backend. A lenient engine leaves the cache out and runs, and a
/// strict finish after that still refuses. The same cache is kept when it is
/// read-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsigned_writing_cache_is_refused_before_any_target_runs() {
    let root = tempfile::tempdir().expect("root");
    write_random_target(root.path());
    let objects = Objects::default();

    let mut strict = engine_with_blob_cache(root.path());
    let opened = register_blob_accepting(&mut strict, "blobstore", &objects, &["bearer"]);
    let err = strict
        .finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect_err("an unsigned writing cache is refused");
    let refused = err
        .chain()
        .find_map(|e| e.downcast_ref::<heph::engine::UnsignedWriteCache>())
        .expect("typed UnsignedWriteCache");
    assert_eq!(
        (refused.cache.as_str(), refused.accepts.as_slice()),
        ("shared", &["bearer".to_owned()][..])
    );
    let msg = format!("{err:#}");
    for part in [
        "remote cache `shared` has `write: true` but no `credential:`",
        "`bearer` material as `credential:`",
        "set `write: false`",
    ] {
        assert!(msg.contains(part), "{part:?} missing from: {msg}");
    }
    assert!(opened.lock().expect("opened").is_empty());

    let mut lenient = engine_with_blob_cache(root.path());
    register_blob_accepting(&mut lenient, "blobstore", &objects, &["bearer"]);
    lenient
        .finish_remote_caches(heph::engine::MissingBackend::Skip)
        .expect("left out");
    lenient
        .finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect_err("still refused once a lenient build left it out");
    let lenient = Arc::new(lenient);
    assert!(lenient.remote_caches().is_empty());
    assert!(!run_drain(&lenient, "//pkg:t").await.trim().is_empty());
    assert!(objects.lock().expect("objects").is_empty());

    let mut read_only = engine_with_blob_cache_writing(root.path(), false);
    register_blob_accepting(&mut read_only, "blobstore", &objects, &["bearer"]);
    read_only
        .finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect("a read-only cache needs no credential");
    assert!(!read_only.remote_caches().is_empty());
}

/// A workspace whose `.hephconfig` names two caches: `kept`, a `file://` one
/// at `remote` that needs no credential, and `missing`, at a scheme no plugin
/// provides.
fn workspace_with_a_missing_backend(remote: &Path) -> hcore::fsutil::TempDir {
    let ws = hcore::fsutil::tempdir().expect("workspace");
    std::fs::write(
        ws.path().join(".hephconfig"),
        format!(
            "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n\
             telemetry:\n  enabled: false\n\
             caches:\n  kept:\n    uri: file://{}\n    read: true\n    write: true\n  \
             missing:\n    uri: {URI}\n    read: true\n    write: true\n",
            remote.display()
        ),
    )
    .expect("write .hephconfig");
    write_random_target(ws.path());
    ws
}

/// `heph auth`, `heph query`, the graph `inspect`s, `heph log` and `heph tool
/// plugin list` build a lenient engine. It leaves out the cache whose plugin is
/// missing, with a warning that names it, and keeps the cache that needs no
/// credential. That cache still serves: a second workspace, with an empty local
/// cache, reads the first one's output from it. A sign-in gets its tools the
/// same way. The strict engine of every building command refuses the same
/// config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_and_query_engines_keep_uncredentialed_caches_and_skip_a_missing_backend() {
    use heph::commands::{GlobalOptions, bootstrap};

    let remote = hcore::fsutil::tempdir().expect("remote");
    let first = workspace_with_a_missing_backend(remote.path());
    let global = GlobalOptions::default();

    let Err(err) = bootstrap::new_validate_engine_at(first.path(), &global, None) else {
        panic!("the strict engine starts with no plugin for blob://");
    };
    assert!(
        err.chain().any(|e| e
            .downcast_ref::<heph::engine::MissingCacheBackend>()
            .is_some()),
        "{err:#}"
    );

    let (built, warnings) = crate::cache_credential::capture_warnings(async {
        bootstrap::new_lenient_engine_at(first.path(), &global, None)
    })
    .await;
    let (engine, _shutdown) = built.expect("the lenient engine starts");
    assert!(
        warnings.contains("remote cache `missing` (blob://) skipped"),
        "no warning names the left-out cache: {warnings}"
    );
    let caches: Vec<String> = engine
        .remote_caches()
        .writable_backends()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(caches, ["kept"]);
    let out_first = run_drain(&engine, "//pkg:t").await;
    drop(engine);

    let second = workspace_with_a_missing_backend(remote.path());
    let (engine, _shutdown) =
        bootstrap::new_lenient_engine_at(second.path(), &global, None).expect("second engine");
    assert_eq!(
        run_drain(&engine, "//pkg:t").await,
        out_first,
        "the second workspace re-executed instead of reading the kept cache"
    );
}

/// `heph validate --json` reports the refusal as a typed problem of its own:
/// `check` and `stage` are `config`, `file` is `.hephconfig`, and the text of an
/// `add_cache_plugin` hint says what to do. The text the command prints names
/// the cache, the scheme and both solutions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validate_json_reports_a_scheme_without_its_plugin_typed() {
    let remote = hcore::fsutil::tempdir().expect("remote");
    let ws = workspace_with_a_missing_backend(remote.path());

    let validated = heph::commands::validate::validate_workspace_at(ws.path())
        .await
        .expect("validate reports the missing backend as a problem");
    let json = serde_json::to_value(&validated.view).expect("encode");
    let problems = json["problems"].as_array().expect("problems");
    assert_eq!(problems.len(), 1, "{json:#}");
    let p = &problems[0];
    assert_eq!(p["check"], "config", "{json:#}");
    assert_eq!(p["stage"], "config", "{json:#}");
    assert_eq!(p["file"], ".hephconfig", "{json:#}");
    assert_eq!(p["addr"], serde_json::Value::Null, "{json:#}");
    let error = p["error"].as_str().expect("error");
    assert!(
        error.contains("`missing`") && error.contains("`blob://`"),
        "{error}"
    );
    let hints = p["hints"].as_array().expect("hints");
    assert_eq!(hints.len(), 1, "{json:#}");
    assert_eq!(hints[0]["kind"], "add_cache_plugin", "{json:#}");
    let remedy = hints[0]["text"].as_str().expect("hint text");
    for part in ["`plugins:`", "`.hephconfig`", "`caches:`", "`blob://`"] {
        assert!(remedy.contains(part), "{part:?} missing from: {remedy}");
    }

    let text = validated.text.expect("the problem's text");
    for part in ["`missing`", "`blob://`", "`plugins:`", "`caches:`"] {
        assert!(text.contains(part), "{part:?} missing from: {text}");
    }
}

/// Two plugins declaring one scheme: the second is refused, naming both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheme_two_plugins_provide_is_refused_naming_both() {
    let root = tempfile::tempdir().expect("root");
    let mut e = engine_with_blob_cache(root.path());
    let objects = Objects::default();
    register_blob(&mut e, "first", &objects);
    let factory = BlobFactory {
        objects,
        opened: Arc::default(),
        accepts: Vec::new(),
        gate: Gate::default(),
    };
    let err = e
        .register_plugin("second", |_| {
            Ok(PluginParts::default().with_cache_backends(vec![Arc::new(factory)]))
        })
        .expect_err("blob:// is taken");
    let dup = err
        .chain()
        .find_map(|e| e.downcast_ref::<heph::engine::DuplicateBackendScheme>())
        .expect("typed DuplicateBackendScheme");
    assert_eq!(
        (
            dup.scheme.as_str(),
            dup.registered.as_str(),
            dup.refused.as_str()
        ),
        ("blob", "first", "second")
    );
}

/// An engine with one cache at `uri` and the real cloud plugins registered.
fn engine_with_cloud_plugins(root: &Path, uri: &str) -> Engine {
    let mut e = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: "shared".into(),
            uri: uri.into(),
            read: true,
            write: true,
            concurrency: 10,
            endpoint: None,
            region: None,
            credential: None,
        }],
        ..Config::for_tests(root)
    })
    .expect("engine");
    for (plugin, cache_backends) in [
        ("aws", hplugin_aws::cache_backends()),
        ("azure", hplugin_azure::cache_backends()),
        ("gcp", hplugin_gcp::cache_backends()),
    ] {
        e.register_plugin(plugin, |_| {
            Ok(PluginParts::default().with_cache_backends(cache_backends))
        })
        .expect("register the cloud plugin");
    }
    e
}

/// The plugin that serves a cloud store claims the store's own host behind
/// `https://`. The cache is refused, and the error gives the URI in the
/// plugin's own scheme. Core names none of these hosts: the plugins declare
/// them.
#[tokio::test]
async fn a_cloud_store_host_behind_https_is_refused_by_its_plugin() {
    /// (uri, component, scheme, rewrite)
    type Case = (
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
    );
    let cases: &[Case] = &[
        (
            "https://some-bucket.s3.us-east-1.amazonaws.com/prefix",
            "aws.s3",
            "s3",
            Some("s3://some-bucket/prefix"),
        ),
        (
            "https://my.dotted.bucket.s3-eu-west-1.amazonaws.com/a/b",
            "aws.s3",
            "s3",
            Some("s3://my.dotted.bucket/a/b"),
        ),
        (
            "https://s3.eu-west-1.amazonaws.com/bucket/prefix/",
            "aws.s3",
            "s3",
            Some("s3://bucket/prefix"),
        ),
        // An S3 host with no bucket: no URI to suggest, but still refused.
        ("https://s3.amazonaws.com/", "aws.s3", "s3", None),
        (
            "https://acct.blob.core.windows.net/container/repo",
            "azure",
            "az",
            Some("az://container@acct.blob.core.windows.net/repo"),
        ),
        (
            "https://acct.dfs.core.windows.net/fs",
            "azure",
            "az",
            Some("az://fs@acct.dfs.core.windows.net"),
        ),
        (
            "https://acct.dfs.fabric.microsoft.com/ws/repo",
            "azure",
            "az",
            Some("az://ws@acct.dfs.fabric.microsoft.com/repo"),
        ),
    ];
    let root = tempfile::tempdir().expect("root");
    for (uri, component, scheme, rewrite) in cases {
        let e = engine_with_cloud_plugins(root.path(), uri);
        let err = e
            .finish_remote_caches(heph::engine::MissingBackend::Fail)
            .err()
            .unwrap_or_else(|| panic!("{uri}: a cloud store's host is not an HTTP cache"));
        let typed = err
            .chain()
            .find_map(|e| e.downcast_ref::<heph::engine::CloudHostUri>())
            .unwrap_or_else(|| panic!("{uri}: typed: {err:#}"));
        assert_eq!(typed.component, *component, "{uri}");
        assert_eq!(typed.scheme, *scheme, "{uri}");
        assert_eq!(typed.rewrite.as_deref(), *rewrite, "{uri}");
        assert!(typed.options.is_empty(), "{uri}");
        let msg = format!("{err:#}");
        assert!(msg.contains("configure remote cache `shared`"), "{msg}");
        if let Some(rewrite) = rewrite {
            assert!(msg.contains(&format!("`{rewrite}`")), "{msg}");
        }
    }
}

/// GCS's own host behind `https://` is a plain HTTP cache, because the gcp
/// plugin claims no host. Configs that are older than the cloud plugins use it
/// that way. A cloud host whose plugin is not configured is a plain HTTP cache
/// too.
#[tokio::test]
async fn the_gcs_host_behind_https_stays_an_http_cache() {
    let root = tempfile::tempdir().expect("root");
    let e = engine_with_cloud_plugins(root.path(), "https://storage.googleapis.com/bucket/repo");
    e.finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect("an HTTP cache, as before");
    assert!(!e.remote_caches().is_empty());

    let bare = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: "shared".into(),
            uri: "https://some-bucket.s3.us-east-1.amazonaws.com/prefix".into(),
            read: true,
            write: true,
            concurrency: 10,
            endpoint: None,
            region: None,
            credential: None,
        }],
        ..Config::for_tests(root.path())
    })
    .expect("engine");
    bare.finish_remote_caches(heph::engine::MissingBackend::Fail)
        .expect("no plugin claims the host: a plain HTTP cache");
}

/// A host under a claimed suffix that is not the store's (another AWS
/// service: an API gateway, a load balancer, a regional API) is a plain HTTP
/// cache with the cloud plugins configured.
#[tokio::test]
async fn another_service_under_a_claimed_suffix_stays_an_http_cache() {
    let root = tempfile::tempdir().expect("root");
    for uri in [
        "https://abc123defg.execute-api.us-east-1.amazonaws.com/prod/cache",
        "https://my-alb-1234567890.us-east-1.elb.amazonaws.com/cache",
        "https://s3-cache-1234567890.us-east-1.elb.amazonaws.com/cache",
        "https://sqs.us-east-1.amazonaws.com/cache",
    ] {
        let e = engine_with_cloud_plugins(root.path(), uri);
        e.finish_remote_caches(heph::engine::MissingBackend::Fail)
            .unwrap_or_else(|err| panic!("{uri}: an HTTP cache: {err:#}"));
        assert!(!e.remote_caches().is_empty(), "{uri}");
    }
}
