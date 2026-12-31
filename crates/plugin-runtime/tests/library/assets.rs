//! The files that a plugin's manifest lists, which it asks heph for.
#![expect(clippy::panic, reason = "one test is about a panic of heph's")]

use super::*;
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Semaphore;

/// The SHA-256 of `a`.
const A: &str = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";

/// heph's reader, over a directory with a file and a tree.
struct Shelf {
    dir: TempDir,
    /// Gets a permit for each call. A `Notify` would keep only one permit for all
    /// the calls that come before somebody waits.
    asked: Semaphore,
    /// How many calls have not ended.
    open: Arc<AtomicUsize>,
}

struct Open(Arc<AtomicUsize>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl HostAssets for Shelf {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        self.open.fetch_add(1, Ordering::SeqCst);
        let open = Open(self.open.clone());
        self.asked.add_permits(1);
        let file = |relpath: &str, sha256: &str, executable| HostAssetFile {
            relpath: relpath.to_owned(),
            sha256: sha256.to_owned(),
            executable,
        };
        let root = |of: &str| self.dir.path().join(of);
        let answer = match name {
            "tool" => Ok(HostAssetTree {
                root: root("tree/tool"),
                is_file: true,
                files: vec![file("tool", A, true)],
            }),
            // A directory, although its one file has the same name as a file asset.
            "tree" => Ok(HostAssetTree {
                root: root("tree"),
                is_file: false,
                files: vec![file("tool", "", true)],
            }),
            // The engine's error for an asset that the manifest does not have for this platform.
            "elsewhere" => Err(anyhow::anyhow!(
                "asset elsewhere has nothing for this platform"
            )),
            other => Err(anyhow::anyhow!("plugin fixture has no asset {other:?}")),
        };
        let name = name.to_owned();
        Box::pin(async move {
            let _open = open;
            match name.as_str() {
                "panics" => panic!("a panic in heph"),
                "never" => std::future::pending().await,
                _ => answer,
            }
        })
    }
}

impl Shelf {
    fn new() -> Arc<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a directory");
        let tool = dir.path().join("tree/tool");
        std::fs::create_dir(dir.path().join("tree")).expect("the tree");
        std::fs::write(&tool, "a").expect("the tool");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&tool, mode).expect("its mode");
        Arc::new(Self {
            dir,
            asked: Semaphore::new(0),
            open: Arc::default(),
        })
    }

    /// Waits until it has been asked `times` more.
    async fn asked(&self, times: u32) {
        let asked = self.asked.acquire_many(times).await;
        asked.expect("nobody closes it").forget();
    }

    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    fn plugin(self: &Arc<Self>, name: &str) -> Held<RemoteProvider> {
        let home = tempfile::tempdir().expect("a home");
        let mut given = given(name, home.path());
        given.assets = Some(self.clone());
        only(load(&library(), &given, Handle::current()).expect("a plugin"))
    }
}

async fn asks(provider: &RemoteProvider, addr: &str) -> Result<String, String> {
    match get(provider, addr).await {
        Ok(found) => Ok(says(&found).expect("a text").to_owned()),
        Err(GetError::Other(why)) => Err(format!("{why:#}")),
        Err(GetError::NotFound) => panic!("the fixture has no {addr}"),
    }
}

const TOOL: &str = "a file: true\ntool ca978112 true a";

/// A plugin can read its files while it is built, and later. heph says whether an asset is a file or a
/// directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_reads_its_own_files() {
    let shelf = Shelf::new();
    let provider = shelf.plugin("reads_an_asset");
    assert_eq!(asks(&provider, "//a:built_from").await, Ok(TOOL.to_owned()));
    let tool = asks(&provider, "//a:asset@of=tool").await;
    assert_eq!(tool, Ok(TOOL.to_owned()));
    let tree = asks(&provider, "//a:asset@of=tree").await;
    assert_eq!(tree, Ok("a file: false\ntool ca978112 true a".to_owned()));
    let file = asks(&provider, "//a:plugin_file").await;
    let own = r#"//@heph/plugin/reads_an_asset:file@path="tool""#;
    let own = parse_addr(own).expect("an address").to_string();
    assert_eq!(file, Ok(own));
    assert_eq!(shelf.open(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_a_plugin_does_not_have_is_named() {
    let provider = Shelf::new().plugin("fixture");
    for (name, why) in [
        ("none", "plugin fixture has no asset \"none\""),
        ("elsewhere", "asset elsewhere has nothing for this platform"),
        (
            "panics",
            "reading asset \"panics\" panicked in the host: a panic in heph",
        ),
    ] {
        let asked = asks(&provider, &format!("//a:asset@of={name}")).await;
        let said = asked.expect_err("no such file");
        assert!(said.contains(why), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_without_a_manifest_has_no_files() {
    let bare = super::provider();
    let said = asks(&bare, "//a:asset@of=tool").await;
    let said = said.expect_err("no files");
    let why = "reading asset \"tool\": this plugin was not loaded from a manifest";
    assert!(said.contains(why), "{said}");
}

/// The plugin hears of the cancel and stops the read. heph's reader has ended before the plugin answers,
/// so the next call finds nothing half done.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_read_has_ended_when_the_plugin_answers() {
    let shelf = Shelf::new();
    let provider = shelf.plugin("fixture");
    let token = StdCancellationToken::new();
    let read = provider.get(request("//a:asset@of=never"), &token);
    let cancel = async {
        shelf.asked(1).await;
        assert_eq!(shelf.open(), 1);
        token.cancel();
    };
    let (read, ()) = futures::join!(read, cancel);
    let Err(GetError::Other(why)) = read else {
        panic!("it is cancelled");
    };
    assert!(is_cancelled(&why), "{why:#}");
    assert_eq!(shelf.open(), 0);
    let tool = asks(&provider, "//a:asset@of=tool").await;
    assert_eq!(tool, Ok(TOOL.to_owned()));
}

/// Two calls wait, and one is dropped. Its read ends, and the read of the other goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_read_ends_and_no_other() {
    let shelf = Shelf::new();
    let provider = shelf.plugin("fixture");
    let token = StdCancellationToken::new();
    let mut stays = provider.get(request("//a:asset@of=never"), &token);
    let mut goes = provider.get(request("//a:asset_let_go@of=never"), &token);
    // A call begins before its first poll, so heph may have both reads by now. Both are polled first.
    tokio::select! {
        biased;
        _ = &mut stays => panic!("nobody answers it"),
        _ = &mut goes => panic!("nobody answers it"),
        () = shelf.asked(2) => {}
    }
    assert_eq!(shelf.open(), 2);
    drop(goes);
    let ended = async {
        while shelf.open() != 1 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
    ended.expect("heph still reads for nobody");
    assert!((&mut stays).now_or_never().is_none());
    assert_eq!(shelf.open(), 1);
}
