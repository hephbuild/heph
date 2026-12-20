use super::*;

#[test]
fn resolve_path_expands_tilde_and_anchors_relatives() {
    let base = Path::new("/base");
    let home = std::env::var_os("HOME").map(PathBuf::from).expect("HOME");
    // `~/` and bare `~` expand to $HOME (absolute → base ignored).
    assert_eq!(
        resolve_path("~/.heph/plugins/go.json", base),
        home.join(".heph/plugins/go.json")
    );
    assert_eq!(resolve_path("~", base), home);
    // Absolute stays as-is; `~user`/embedded `~` are not tilde-expanded.
    assert_eq!(resolve_path("/abs/path", base), PathBuf::from("/abs/path"));
    // Relative (incl. `~user`) anchors onto base.
    assert_eq!(resolve_path("rel/path", base), base.join("rel/path"));
    assert_eq!(resolve_path("~bob/x", base), base.join("~bob/x"));
}

/// The old URL-keyed dylib cache goes, whole; a missing one is no error.
#[test]
fn legacy_plugin_cache_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy = dir.path().join("plugins").join(format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    std::fs::create_dir_all(legacy.join("checksum-stamps")).expect("mkdir");
    std::fs::write(legacy.join("0123-demo.so"), b"x").expect("write");
    let store = dir.path().join("plugins").join("store");
    std::fs::create_dir_all(&store).expect("mkdir store");

    assert!(remove_legacy_plugin_cache_in(dir.path()).expect("remove"));
    assert!(!legacy.exists());
    assert!(store.exists(), "the store is not the legacy cache");
    assert!(!remove_legacy_plugin_cache_in(dir.path()).expect("again"));
}

/// An engine on a temp workspace, with a temp plugin store selecting
/// linux/amd64 and drawing nothing.
struct Env {
    engine: Engine,
    load: PluginLoad,
    dir: hcore::fsutil::TempDir,
    _rt: tokio::runtime::EnterGuard<'static>,
}

fn env() -> Env {
    let rt = crate::engine::test_rt_enter();
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let engine =
        Engine::new(crate::engine::Config::for_tests(&dir.path().join("ws"))).expect("engine");
    let load = PluginLoad::new(
        &dir.path().join("store"),
        Platform::new("linux", "amd64"),
        DownloadUi::new(None),
    );
    Env {
        engine,
        load,
        dir,
        _rt: rt,
    }
}

fn path_spec(path: &Path) -> config_yaml::PluginSpec {
    config_yaml::PluginSpec {
        identifier: config_yaml::PluginIdentifier::Path(path.display().to_string()),
        options: config_yaml::Options::new(),
        checksum: None,
    }
}

/// A manifest named `types` is refused before anything is loaded: `heph.types`
/// is heph's own namespace, like `heph.core`.
#[test]
fn types_name_reserved() {
    let mut e = env();
    let manifest = e.dir.path().join("types-plugin.json");
    std::fs::write(
        &manifest,
        br#"{"manifest": 1, "name": "types", "version": "1.0.0",
            "host": {"name": "core.native", "requires": "0.0.0"},
            "entries": {"drivers": "lib"},
            "assets": {"lib": [{"os": "linux", "arch": "amd64", "local": "lib.so"}]}}"#,
    )
    .expect("write");
    let err = e
        .engine
        .register_plugins_with(&[path_spec(&manifest)], &e.load)
        .expect_err("types is reserved");
    let msg = format!("{err:#}");
    assert!(msg.contains("\"types\" is reserved"), "{msg}");
    assert!(msg.contains(&manifest.display().to_string()), "{msg}");
}
