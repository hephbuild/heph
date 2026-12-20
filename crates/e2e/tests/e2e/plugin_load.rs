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
        "host": {"name": "core.native", "requires": "99.0.0"},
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
    };
    let load = PluginLoad::new(&dir.path().join("store"), platform);
    let err = engine
        .register_plugins_with(&[spec], &load)
        .expect_err("ABI 99 is not this heph's");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("requires plugin ABI 99.0.0; this heph provides"),
        "{msg}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the library was requested");
}
