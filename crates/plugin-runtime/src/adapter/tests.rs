use super::*;
use crate::assets::{HostAssetTree, HostAssets};
use futures::future::BoxFuture;
use hmodel::plugin_path::PluginPath;
use host_api::{AdapterInfo, Components, RequiresError};
use hplugin::function::{FunctionSlot, PluginFnDef};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// Fails when it is asked: a guest that is linked in gets its files from the tree.
struct NoAssets;

impl HostAssets for NoAssets {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let name = name.to_owned();
        Box::pin(async move { bail!("the asset {name:?} was asked for") })
    }
}

type Start = fn(&Guest) -> anyhow::Result<Components>;

/// Keeps the guest that it was last asked to start.
struct Host {
    kinds: Vec<ComponentKind>,
    start: Start,
    guest: Arc<Mutex<Option<Guest>>>,
}

impl Adapter for Host {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new("lines", &self.kinds, "API level 1")
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(_) => Err(RequiresError::Unmet("requires more".to_owned())),
            None => Err(RequiresError::Misshapen("no number".to_owned())),
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let made = (self.start)(&guest);
        let kept = self.guest.lock();
        *kept.unwrap_or_else(PoisonError::into_inner) = Some(guest);
        made
    }
}

fn nothing(_: &Guest) -> anyhow::Result<Components> {
    Ok(Components::default())
}

struct Ws {
    dir: tempfile::TempDir,
    guest: Arc<Mutex<Option<Guest>>>,
    host: Arc<dyn PluginHost>,
}

impl Ws {
    /// The directory `src` with `a.txt`, `d/b.txt` and a symlink, and the file `main`.
    fn new(start: Start) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        std::fs::create_dir_all(dir.path().join("src/d")).expect("mkdir");
        for file in ["src/a.txt", "src/d/b.txt", "main"] {
            std::fs::write(dir.path().join(file), file).expect("write");
        }
        std::os::unix::fs::symlink("a.txt", dir.path().join("src/link")).expect("symlink");
        let guest = Arc::default();
        let host = Host {
            kinds: vec![ComponentKind::Functions],
            start,
            guest: Arc::clone(&guest),
        };
        let parts = PluginParts::default().with_adapter(Arc::new(host));
        let mut hosts = parts.expect("a host").hosts;
        let host = hosts.pop().expect("one host");
        assert!(hosts.is_empty());
        assert_eq!(host.local, "lines");
        let host = host.host;
        Self { dir, guest, host }
    }

    fn instantiate(&self) -> anyhow::Result<PluginParts> {
        let local = |path: &str| TreeHold::Local(self.dir.path().join(path));
        let tree = [("src", local("src")), ("main.txt", local("main"))];
        let tree = tree.map(|(name, hold)| (name.to_owned(), hold));
        let mut options = hconfig::Options::default();
        options.insert("width".to_owned(), 3.into());
        let source = HostedSource {
            version: "1.2.3".to_owned(),
            requires: serde_json::json!(1),
            tree: Arc::new(PluginAssets::new(BTreeMap::from(tree))),
            entries: vec![HostedEntry {
                kind: ComponentKind::Functions,
                path: PluginPath::parse("src/a.txt").context("the entry")?,
            }],
            options,
            manifest: "plugin.json".to_owned(),
            assets: Arc::new(NoAssets),
        };
        self.host.instantiate(&self.init(), source)
    }

    fn init(&self) -> PluginInit {
        let runtime = tokio::runtime::Handle::current();
        let home = hconfig::HomeDir::resolve(self.dir.path(), Some(&self.dir.path().join("home")));
        let home = home.expect("a home");
        let walker = Arc::<hwalk::CachedWalker>::default();
        let fs = Arc::new(hwalk::codegen_index::RealFs::new(Arc::clone(&walker)));
        let index = hwalk::codegen_index::CodegenIndex::unopened(self.dir.path(), &home, fs);
        PluginInit {
            name: "greet".to_owned(),
            root: self.dir.path().to_owned(),
            home,
            skip_dirs: vec!["/skipped".into()],
            skip_globs: vec!["**/x".to_owned()],
            walker,
            codegen_index: Arc::new(index),
            runtime,
            functions: FunctionSlot::new(),
            drivers: Arc::default(),
        }
    }

    fn started(&self) -> Guest {
        let guest = self.guest.lock().expect("a lock").take();
        guest.expect("a guest was started")
    }
}

/// What a guest is given, as the author of any host reads it. A symlink is an error only for a host that
/// reads it or asks for all files.
#[tokio::test]
async fn a_guest_has_all_that_an_adapter_is_promised() {
    let ws = Ws::new(nothing);
    ws.instantiate().expect("its parts");
    let guest = ws.started();
    assert_eq!((guest.name(), guest.version()), ("greet", "1.2.3"));
    assert_eq!(guest.requires(), &serde_json::json!(1));
    let entry = guest.entry(ComponentKind::Functions).expect("its entry");
    assert_eq!(guest.files.read(entry).expect("a file"), b"src/a.txt");
    // No entry of this host names this asset.
    let why = guest.files.read("main.txt").expect_err("another host's");
    assert!(why.is::<host_api::NoSuchFile>(), "{why:#}");
    assert_eq!(guest.options.keys().collect::<Vec<_>>(), ["width"]);
    assert_eq!(guest.workspace_root, ws.dir.path());
    assert_eq!(guest.walk_ignore.dirs, [PathBuf::from("/skipped")]);
    assert_eq!(guest.walk_ignore.dir_prefixes, [".heph"]);
    assert_eq!(guest.walk_ignore.globs, ["**/x"]);
    assert!(guest.state_dir.is_dir());
    assert!(guest.state_dir.ends_with("plugin-state/greet"));

    let read = |path: &str| format!("{:#}", guest.files.read(path).expect_err("refused"));
    let link = read("src/link");
    assert!(link.contains("link is a symlink"), "{link}");
    assert!(
        read("src/A.txt").ends_with("asset src has no file \"A.txt\""),
        "spelled as on disk, on any file system"
    );
    assert!(read("src/d").ends_with("asset src has no file \"d\""));
    let all = guest.files.paths().map(drop).expect_err("of all files");
    let why = format!("{all:#}");
    assert!(
        why.starts_with("listing the files of plugin greet: "),
        "{why}"
    );
    assert!(why.contains("link"), "{why}");

    std::fs::remove_file(ws.dir.path().join("src/link")).expect("remove");
    let paths = guest.files.paths().expect("all files");
    let paths: Vec<_> = paths.collect();
    assert_eq!(paths, ["src/a.txt", "src/d/b.txt"]);
}

#[tokio::test]
async fn a_host_that_is_linked_in_says_what_its_adapter_says() {
    let ws = Ws::new(nothing);
    assert_eq!(ws.host.components(), [ComponentKind::Functions]);
    assert_eq!(ws.host.requires_summary(), "API level 1");
    let check = |requires| ws.host.check_requires("greet", &requires);
    check(serde_json::json!(1)).expect("it fits");
    // The engine picks the message for each of the two by its type.
    for (requires, said) in [
        (
            serde_json::json!(2),
            RequiresError::Unmet("requires more".to_owned()),
        ),
        (
            serde_json::json!("x"),
            RequiresError::Misshapen("no number".to_owned()),
        ),
    ] {
        let why = check(requires).expect_err("it does not fit");
        assert_eq!(why.downcast_ref(), Some(&said));
    }

    let hosts = Host {
        kinds: vec![ComponentKind::Hosts],
        start: nothing,
        guest: Arc::default(),
    };
    let refused = PluginParts::default().with_adapter(Arc::new(hosts));
    let why = refused.err().expect("refused").to_string();
    let same =
        "the host `lines` lists `hosts`: an adapter cannot run a plugin that has hosts itself";
    assert_eq!(why, same);
}

/// Each kind is where the engine looks for it, and an author's error is returned with nothing added.
#[tokio::test]
async fn what_an_adapter_makes_are_the_plugins_parts() {
    struct Hook;

    #[async_trait::async_trait]
    impl hplugin::hook::Hook for Hook {
        fn name(&self) -> String {
            "hears".to_owned()
        }

        fn on_event(&self, _: &hcore::events::BuildEvent) {}

        fn on_close(&self) {}
    }

    struct Says;

    #[async_trait::async_trait]
    impl hplugin::function::PluginFn for Says {
        async fn call(
            &self,
            _: &hplugin::function::FnCallContext<'_>,
            _: hplugin::function::FnArgs,
        ) -> anyhow::Result<hplugin::function::FnOutcome> {
            bail!("not under test")
        }
    }

    let ws = Ws::new(|_| {
        let mut made = Components::default();
        let signature = hcore::htvalue::signature::FnSignature::returning(
            hcore::htvalue::signature::ParamType::String,
        );
        made.functions = vec![PluginFnDef::new("says", signature, Arc::new(Says))];
        made.hooks = vec![Arc::new(Hook)];
        let mints = hplugin::credential::IdTokenProvider::new("", "says");
        made.credentials.id_token_providers = vec![mints];
        Ok(made)
    });
    let parts = ws.instantiate().expect("its parts");
    let kinds: Vec<_> = parts.kinds().into_iter().collect();
    assert_eq!(kinds, [ComponentKind::Functions, ComponentKind::Hooks]);
    assert!(!parts.credential_decl.is_empty());
    assert!(parts.connections.is_empty() && parts.left_out.is_empty());

    let ws = Ws::new(|_| bail!("no such code"));
    let why = ws.instantiate().err().expect("it fails");
    assert_eq!(format!("{why:#}"), "no such code");
}
