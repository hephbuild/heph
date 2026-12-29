//! Loading `plugins:` manifests through the plugin store, end to end.

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use heph::engine::config_yaml::{Options, PluginIdentifier, PluginSpec};
use heph::engine::plugin_manifest::Platform;
use heph::engine::{Config, Engine, PluginLoad};

/// A `core.native` plugin whose `requires` this heph's ABI does not satisfy is
/// refused from the manifest alone: its library is never requested.
#[tokio::test(flavor = "multi_thread")]
async fn native_requires_checked_before_download() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).expect("mkdir ws");

    // Counts every connection made to the asset's url.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(conn);
        }
    });

    let platform = Platform::host();
    let manifest = serde_json::json!({
        "manifest": 1, "name": "future", "version": "1.0.0",
        "host": {"name": "core.native", "requires": {"protocol": [900, 900]}},
        "entries": {"drivers": "lib"},
        "assets": {"lib": [{
            "os": platform.os, "arch": platform.arch,
            "url": format!("http://{addr}/lib"),
            "checksum": format!("sha256:{}", "0".repeat(64)),
        }]},
    });
    let path = ws.join("future-plugin.json");
    std::fs::write(&path, manifest.to_string()).expect("write manifest");

    let mut engine = Engine::new(Config::for_tests(ws.clone())).expect("engine");
    let spec = PluginSpec {
        identifier: PluginIdentifier::Path(path.display().to_string()),
        options: Options::new(),
        checksum: None,
        remote_cache_writes: false,
    };
    let load = PluginLoad::new(&dir.path().join("store"), platform);
    let err = engine
        .register_plugins_with(&[spec], &load)
        .expect_err("protocol 900 is not this heph's");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("needs protocol 900 or newer; this heph speaks up to "),
        "{msg}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the library was requested");
}

/// D30: remote-cache writes while a `local` plugin provides drivers.
mod remote_writes {
    use std::path::Path;
    use std::sync::Arc;

    use heph::engine::config_yaml::{ConfigYaml, Options, PluginIdentifier, PluginSpec};
    use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost, Revision};
    use heph::engine::plugin_manifest::Platform;
    use heph::engine::{
        Config, Engine, HomeDir, PluginDriver, PluginInit, PluginLoad, PluginParts, RemoteCacheDef,
    };
    use heph::pluginexec;

    use crate::codegen_index_write::capture_logs;
    use crate::common::{buildfile_provider, run_drain};

    /// A host running `drivers` entries: each plugin gets a bash driver,
    /// whatever its asset holds.
    struct DevHost;

    impl PluginHost for DevHost {
        fn check_requires(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
            Ok(())
        }
        fn components(&self) -> &[ComponentKind] {
            &[ComponentKind::Drivers]
        }
        fn requires_summary(&self) -> String {
            "anything".to_owned()
        }
        fn revision(&self) -> Revision {
            Revision::NeverMatters
        }
        fn instantiate(&self, _: &PluginInit, _: HostedSource) -> anyhow::Result<PluginParts> {
            Ok(PluginParts {
                drivers: vec![PluginDriver::Managed(Box::new(
                    pluginexec::Driver::new_bash(),
                ))],
                ..Default::default()
            })
        }
    }

    /// A `path:` manifest for plugin `name`, its drivers entry on `dev.d`
    /// from a `local` file beside it.
    fn local_driver_plugin(dir: &Path, name: &str, opt_in: bool) -> PluginSpec {
        let plugin = dir.join(name);
        std::fs::create_dir_all(&plugin).expect("mkdir plugin");
        std::fs::write(plugin.join("lib.txt"), name).expect("write lib");
        let manifest = serde_json::json!({
            "manifest": 1, "name": name, "version": "0.1.0",
            "host": {"name": "dev.d", "requires": 1},
            "entries": {"drivers": "lib"},
            "assets": {"lib": [{"local": "lib.txt"}]},
        });
        let path = plugin.join("plugin.json");
        std::fs::write(&path, manifest.to_string()).expect("write manifest");
        PluginSpec {
            identifier: PluginIdentifier::Path(path.display().to_string()),
            options: Options::new(),
            checksum: None,
            remote_cache_writes: opt_in,
        }
    }

    /// The engine a `heph` run over `root` builds with `plugins`: buildfile
    /// provider, bash driver, the `dev.d` host, and one read-write remote.
    fn engine(root: &Path, remote: &Path, store: &Path, plugins: &[PluginSpec]) -> Arc<Engine> {
        let mut e = Engine::new(Config {
            remote_caches: vec![RemoteCacheDef {
                name: "shared".to_string(),
                uri: format!("file://{}", remote.display()),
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
        e.register_provider(|init| buildfile_provider(init.root.to_path_buf(), init))
            .expect("buildfile provider");
        e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .expect("bash driver");
        e.register_plugin("dev", |_| {
            Ok(PluginParts {
                hosts: vec![HostDef {
                    local: "d".to_owned(),
                    host: Arc::new(DevHost),
                }],
                ..Default::default()
            })
        })
        .expect("dev host");
        e.register_plugins_with(plugins, &PluginLoad::new(store, Platform::host()))
            .expect("plugins");
        Arc::new(e)
    }

    /// The files under a `file://` cache directory.
    fn objects(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |entries| {
            entries
                .flatten()
                .map(|e| {
                    let p = e.path();
                    if p.is_dir() { objects(&p) } else { 1 }
                })
                .sum()
        })
    }

    struct Ws {
        _dir: hcore::fsutil::TempDir,
        root: std::path::PathBuf,
        remote: std::path::PathBuf,
        store: std::path::PathBuf,
        plugins: std::path::PathBuf,
    }

    /// A workspace whose `//pkg:t` is already in the remote (pushed by a run
    /// with no plugin), and whose `//pkg:u` is not.
    async fn seeded() -> (Ws, String) {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let ws = Ws {
            root: dir.path().join("ws"),
            remote: dir.path().join("remote"),
            store: dir.path().join("store"),
            plugins: dir.path().join("plugins"),
            _dir: dir,
        };
        std::fs::create_dir_all(ws.root.join("pkg")).expect("mkdir pkg");
        std::fs::create_dir_all(&ws.remote).expect("mkdir remote");
        std::fs::write(
            ws.root.join("pkg/BUILD"),
            "target(name = \"t\", driver = \"bash\", run = \"echo $RANDOM$RANDOM > $OUT\", \
             out = \"t.txt\")\n\
             target(name = \"u\", driver = \"bash\", run = \"echo $RANDOM$RANDOM > $OUT\", \
             out = \"u.txt\")\n",
        )
        .expect("write BUILD");
        let seed = engine(&ws.root, &ws.remote, &ws.store, &[]);
        let t = run_drain(&seed, "//pkg:t").await;
        drop(seed);
        assert!(objects(&ws.remote) > 0, "the seed run pushed //pkg:t");
        std::fs::remove_dir_all(HomeDir::for_tests(&ws.root).join("cache"))
            .expect("rm local cache");
        (ws, t)
    }

    /// With a `local` plugin providing a driver, a run reads the remote cache,
    /// writes nothing to it, and says why once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_driver_plugin_blocks_remote_writes() {
        let (ws, t) = seeded().await;
        let pushed = objects(&ws.remote);
        let spec = local_driver_plugin(&ws.plugins, "devdrv", false);

        let ((), log) = capture_logs(tracing_subscriber::filter::LevelFilter::WARN, async {
            let e = engine(&ws.root, &ws.remote, &ws.store, &[spec]);
            assert_eq!(run_drain(&e, "//pkg:t").await, t, "read from the remote");
            let u = run_drain(&e, "//pkg:u").await;
            assert!(!u.trim().is_empty());
            assert_eq!(
                e.remote_caches()
                    .uploads_off()
                    .map(|w| w.contains("\"devdrv\"")),
                Some(true)
            );
        })
        .await;
        assert_eq!(objects(&ws.remote), pushed, "nothing was written");
        let why = "remote cache writes are off: plugin \"devdrv\" provides drivers or runners \
                   from a local asset";
        assert_eq!(log.matches(why).count(), 1, "{log}");
        assert!(log.contains("remote_cache_writes: true"), "{log}");
    }

    /// `remote_cache_writes: true` on the plugin's entry restores writes; on
    /// another plugin's entry it does not; on a `url:` entry it is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_cache_writes_opt_in() {
        let (ws, _) = seeded().await;
        let pushed = objects(&ws.remote);
        let mine = local_driver_plugin(&ws.plugins, "mine", true);
        let e = engine(&ws.root, &ws.remote, &ws.store, std::slice::from_ref(&mine));
        assert_eq!(e.remote_caches().uploads_off(), None);
        run_drain(&e, "//pkg:u").await;
        drop(e);
        assert!(objects(&ws.remote) > pushed, "//pkg:u was pushed");

        // Another plugin's opt-in does not cover this one.
        let pushed = objects(&ws.remote);
        std::fs::remove_dir_all(HomeDir::for_tests(&ws.root).join("cache"))
            .expect("rm local cache");
        std::fs::write(
            ws.root.join("pkg/BUILD"),
            "target(name = \"v\", driver = \"bash\", run = \"echo $RANDOM > $OUT\", \
             out = \"v.txt\")\n",
        )
        .expect("write BUILD");
        let theirs = local_driver_plugin(&ws.plugins, "theirs", false);
        let e = engine(&ws.root, &ws.remote, &ws.store, &[mine, theirs]);
        let why = e.remote_caches().uploads_off().expect("blocked").to_owned();
        assert!(
            why.contains("\"theirs\"") && !why.contains("\"mine\""),
            "{why}"
        );
        run_drain(&e, "//pkg:v").await;
        assert_eq!(objects(&ws.remote), pushed, "nothing was written");

        let err = serde_yaml::from_str::<ConfigYaml>(
            "plugins:\n  - url: https://e.example/p.json\n    checksum: sha256:00\n    \
             remote_cache_writes: true\n",
        )
        .expect_err("meaningless on a url entry");
        assert!(
            err.to_string()
                .contains("`remote_cache_writes` is only valid with a `path:` source"),
            "{err}"
        );
    }
}
