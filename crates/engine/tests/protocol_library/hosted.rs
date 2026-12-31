//! Plugins from files that run on the host of another plugin, a real library (`fixture/every_host.rs`).

use super::protocol_kinds_off::lacks;
use super::protocol_load::support::Plugin;
use super::protocol_load::{engine, made, made_or_not, ran, reads_build_files, write_p};
use engine::engine::config_yaml::{PluginIdentifier, PluginSpec};
use engine::engine::{Discovery, Engine};
use futures::TryStreamExt as _;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

const ALL: &[&str] = &["drivers", "functions", "providers"];

/// The plugin `files`, which provides the host. The plugins that run on it are in the same directory.
struct Files(Plugin);

impl Files {
    fn new() -> Self {
        Self(Plugin::new("every_host"))
    }

    fn host(&self) -> PluginSpec {
        let host = self.0.named("files", &["hosts"], []);
        host.expect("the host's manifest")
    }

    /// The guest `name`, whose code is `code` and which has components of `kinds`.
    fn guest(
        &self,
        root: &Path,
        name: &str,
        code: &str,
        requires: serde_json::Value,
        kinds: &[&str],
    ) -> PluginSpec {
        let dir = self.0.dir.path();
        std::fs::write(dir.join(format!("{name}.code")), code).expect("its code");
        let entries = kinds.iter().map(|&kind| (kind.to_owned(), json!("code")));
        let manifest = json!({
            "manifest": 1,
            "name": name,
            "version": "0.3.0",
            "host": {"name": "files.here", "requires": requires},
            "entries": entries.collect::<serde_json::Map<_, _>>(),
            "assets": {"code": [{"local": format!("{name}.code")}]},
        });
        let at = dir.join(format!("{name}.json"));
        std::fs::write(&at, manifest.to_string()).expect("its manifest");
        let ran = root.join("ran").display().to_string();
        PluginSpec {
            identifier: PluginIdentifier::Path(at.display().to_string()),
            options: [("ran".to_owned(), ran.into())].into(),
            checksum: None,
            remote_cache_writes: false,
        }
    }
}

/// An engine with these plugins that reads BUILD files.
fn loaded(root: &Path, plugins: &[PluginSpec]) -> Arc<Engine> {
    let mut engine = engine(root);
    reads_build_files(&mut engine);
    engine.register_plugins(plugins).expect("the plugins");
    Arc::new(engine)
}

/// The guest comes before its host in the config. A BUILD file calls the guest's function, and the
/// guest's driver builds.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_guest_from_files_builds_and_is_cached() {
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let files = Files::new();
    let start = |code: &str| {
        let guest = files.guest(root.path(), "every", code, json!(1), ALL);
        loaded(root.path(), &[guest, files.host()])
    };
    write_p(
        root.path(),
        "target(name = heph.every.says(\"x\"), driver = \"every.makes\", text = \"t\")\n",
    );

    let first = made(start("one"), "//p:it").await;
    assert_eq!(ran(root.path()), "it ");
    assert_eq!(made(start("one"), "//p:it").await, first);
    assert_eq!(ran(root.path()), "", "it is cached");
    // The guest's driver puts the guest's code in the def hash, so other code builds again.
    made(start("two"), "//p:it").await;
    assert_eq!(ran(root.path()), "it ");

    // The guest's provider lists its targets, and they build too.
    let engine = start("two");
    let all = Matcher::PackagePrefix(PkgBuf::from(""));
    let listed = (engine.clone()).query_existing(engine.new_state(), &all, Discovery::Complete);
    let listed: Vec<_> = listed.try_collect().await.expect("a listing");
    let mut listed: Vec<_> = listed.iter().map(ToString::to_string).collect();
    listed.sort();
    let every = ["//every:dep", "//every:user", "//every:waits"];
    assert_eq!(listed, [&every[..], &["//p:it"]].concat());
    made(engine, "//every:user").await;
    assert_eq!(ran(root.path()), "dep user ");
}

/// The first plugin that a message names is the one at fault.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_failure_of_a_guest_names_its_host() {
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let files = Files::new();
    let failed = |code: &str, requires, kinds: &[&str]| {
        let guest = files.guest(root.path(), "every", code, requires, kinds);
        let mut engine = engine(root.path());
        let loaded = engine.register_plugins(&[guest, files.host()]);
        let manifest = files.0.dir.path().join("every.json").display().to_string();
        let why = format!("{:#}", loaded.expect_err("it does not load"));
        why.replace(&manifest, "<every>")
    };
    let guest = "plugin \"every\" 0.3.0 (on host \"files.here\" of plugin \"files\" test)";
    let help = "If its options are right, use another release of \"every\" or of plugin \"files\", \
                or report this to their authors.";
    assert_eq!(
        failed("fails", json!(1), ALL),
        format!("{guest}: no such code. {help}")
    );
    for (code, says) in [
        (
            "unlisted",
            "it returned hooks, which none of its entries on files.here lists",
        ),
        (
            "nothing",
            "entries.functions runs on files.here, which returned none",
        ),
    ] {
        let why = failed(code, json!(1), &["functions"]);
        assert_eq!(why, format!("{guest}: {says}. {help}"));
    }
    assert_eq!(
        failed("one", json!(2), ALL),
        format!(
            "{guest}: requires level 2; this host has 1. Use another release of \"every\" or of \
             plugin \"files\"."
        )
    );
    let why = failed("one", json!(99), ALL);
    assert!(why.starts_with("plugin \"files\" test ("), "{why}");
    // `docs/PLUGINS.md` quotes this message.
    let says = ") is not a usable heph plugin: its host \"here\" did not say whether it can run \
                the plugin \"every\": ";
    assert!(why.contains(says), "{why}");
    let why = failed("one", json!(1), &["runners"]);
    let says = "entries.runners runs on host \"files.here\", which provides only: providers, \
                drivers, functions. Use another release of \"every\" or of plugin \"files\".";
    assert_eq!(why, format!("{guest}: {says}"));
}

/// A plugin whose library was built without hosts still loads. A guest that needs its host is refused,
/// and the error says why.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_plugin_without_its_hosts_says_so_to_their_guests() {
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let files = Files::new();
    let _open = lacks(&files.0, "host");
    let mut alone = engine(root.path());
    let alone = alone.register_plugins(&[files.host()]);
    alone.expect("the plugin without its host");

    let guest = files.guest(root.path(), "every", "one", json!(1), &["functions"]);
    let refused = engine(root.path()).register_plugins(&[guest, files.host()]);
    let why = format!("{:#}", refused.expect_err("it has no host"));
    let manifest = files.0.dir.path().join("every.json").display().to_string();
    let says = "plugin \"every\" 0.3.0 (manifest <every>): entries.functions needs host \
                \"files.here\", but plugin `files` is loaded without its hosts: the plugin was \
                built without `host`: no plugin can run on the plugin's hosts; install a newer \
                release of the plugin";
    assert_eq!(why.replace(&manifest, "<every>"), says);
}

/// The host reads the value of `requires` exactly as the manifest has it. `null` counts as no value, and
/// the manifest is refused.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_requires_is_passed_as_it_is() {
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let files = Files::new();
    let deep = (0..100).fold(json!(0), |inner, _| json!([inner]));
    for requires in [
        json!(""),
        json!({"é": "\u{1f600}\n", "n": 9_007_199_254_740_993_i64, "f": 0.1}),
        deep,
        // The manifest stays under its cap of 1 MiB.
        json!("x".repeat(1_000_000)),
    ] {
        let guest = files.guest(root.path(), "every", "one", requires.clone(), ALL);
        let loaded = engine(root.path()).register_plugins(&[guest, files.host()]);
        let why = format!("{:#}", loaded.expect_err("it is no level"));
        let says = format!("): no level: {requires}");
        assert!(why.ends_with(&says), "{}", why.get(..400).unwrap_or(&why));
    }
}

/// The guest's targets run in its host's library, so the host stays until the guest has ended. An
/// engine that is dropped with both must end without a hang, in each order of the config.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_host_outlives_its_guests() {
    for host_first in [true, false] {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let files = Files::new();
        let guests = ["one", "two"].map(|name| files.guest(root.path(), name, "x", json!(1), ALL));
        let mut plugins = guests.to_vec();
        let at = if host_first { 0 } else { plugins.len() };
        plugins.insert(at, files.host());
        let engine = loaded(root.path(), &plugins);
        for addr in ["//one:user", "//two:user"] {
            let made = made_or_not(engine.clone(), addr).await;
            made.expect("a guest that runs");
        }
        assert_eq!(ran(root.path()), "dep user dep user ");
        drop(engine);
        // The library can be used again.
        let again = loaded(root.path(), &plugins);
        made_or_not(again, "//one:user")
            .await
            .expect("from the cache");
        assert_eq!(ran(root.path()), "");
    }
}
