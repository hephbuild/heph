//! A host and its guests, opened by hand as `hello.rs` does it. The tests check what each heph hears of
//! them, and what is left of a guest that nobody waits for. `RemoteHost` shows neither.

use super::features::{saying, without};
use super::hello::{Hears, answers, config, open, opened_at};
use super::kept::Late;
use super::runs::until;
use super::*;
use plugin_abi::agree::{self, Hello, Offer, Over, PluginId, Switches};
use plugin_abi::convert::asset::{Asset, Entry, Facts, asset_to_pb};
use plugin_abi::link::{ConnectError, Object};
use plugin_abi::protocol::ops::{heph, host, plugin};
use plugin_abi::protocol::{PluginProtocol, features as f, heph_hello, pb};
use plugin_abi::session::{
    self, Connected, Handshake, Limits, Open, OpenError, Own, Pending, Refs,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Weak;
use tempfile::TempDir;

/// The pending answer of `open`, which may never come.
type Opens = Pending<host::op::Open>;

/// The fixture's host of `fixture/hosts.rs`.
struct Host {
    handle: host::Handle,
    carries: BTreeSet<String>,
    open: Arc<Open>,
}

impl Host {
    /// The host in `library`. `heard` is the heph that its plugin talks to.
    fn of(library: &Path, heard: &Arc<Hears>, config: pb::CreateConfig) -> Self {
        let (shaken, _) = opened_at(library, heard, &Switches::default());
        let taken = answers(shaken, config, |(reply, mut refs)| {
            use pb::component::Kind;
            let mut all = reply.components.into_iter();
            let found = all.find_map(|it| match it.kind {
                Some(Kind::Host(decl)) => Some((decl, it.object)),
                _ => None,
            });
            let (decl, object) = found.expect("its host");
            let remote = refs.take(object)?.component(&host::ABILITIES, &[""; 0])?;
            Ok((host::Handle::new(remote), decl.carries))
        });
        let (open, (handle, carries)) = futures::executor::block_on(taken).expect("the host");
        Self {
            handle,
            carries: carries.into_iter().collect(),
            open: Arc::new(open),
        }
    }

    /// Makes the host open the plugin of `request`. The plugin's heph is `heard`, with the features that
    /// `switches` leave on.
    fn shaken(
        &self,
        heard: &Arc<Hears>,
        request: pb::OpenRequest,
        switches: &Switches,
        connected: impl FnOnce(Opens) -> Result<Connected, OpenError>,
    ) -> anyhow::Result<Handshake> {
        let full = heph_hello("heph")?;
        let over = Over::host(agree::Host {
            name: "hosts.here",
            carries: &self.carries,
            own: self.open.agreement(),
        });
        let offer = Offer {
            full: &full,
            features: f::ALL,
            switches,
            over,
        };
        let heard = heard.clone();
        let route = move |arrived: session::Arrived<'_>| heph::route(&heard, arrived);
        let connect = |hello: &[u8], root: Arc<dyn Object>, _| {
            let mut refs = Refs::default();
            let request = pb::OpenRequest {
                hello: Some(hello.to_owned()),
                heph: Some(refs.push(Own::from(root))),
                ..request
            };
            connected(self.handle.open(request, refs))
        };
        let (id, limits) = (PluginId::default(), Limits::default());
        let shaken = session::connect::<PluginProtocol, _, _>(&id, &offer, &limits, route, connect);
        Ok(shaken?)
    }

    /// A guest that is opened and not yet created, and its hello.
    fn guest(
        &self,
        heard: &Arc<Hears>,
        request: pb::OpenRequest,
        switches: &Switches,
    ) -> (Handshake, Hello) {
        let mut said = None;
        let shaken = self.shaken(heard, request, switches, |opens| {
            let opened = futures::executor::block_on(opens);
            let (reply, mut refs) = opened.expect("it is opened");
            let hello = reply.hello.expect("its hello");
            said = Some(Hello::decode(&hello).expect("a hello"));
            let root = refs.take(reply.root).expect("its root");
            Ok(Connected::guest(root, self.open.clone(), hello).expect("a guest"))
        });
        (shaken.expect("a handshake"), said.expect("its hello"))
    }

    /// A guest that runs `code`, created with `config`.
    fn runs(&self, heard: &Arc<Hears>, code: &str, config: pb::CreateConfig) -> Open {
        let code = coded(code);
        let (shaken, _) = self.guest(heard, request(&code), &Switches::default());
        open(shaken, config).expect("a guest")
    }
}

/// The files of a guest that starts as `code` says.
fn coded(code: &str) -> TempDir {
    let dir = tempfile::tempdir().expect("a directory");
    std::fs::write(dir.path().join("code"), code).expect("an asset");
    dir
}

fn request(code: &TempDir) -> pb::OpenRequest {
    let facts = Facts {
        sha256: None,
        executable: false,
    };
    let path = "code".to_owned();
    let asset = Asset::Directory {
        root: code.path().to_owned(),
        files: vec![Entry { path, facts }],
    };
    let entry = pb::open_request::Entry {
        kind: Some("providers".to_owned()),
        asset: Some("src".to_owned()),
        path: Some("code".to_owned()),
        ..Default::default()
    };
    pb::OpenRequest {
        plugin: Some("guest".to_owned()),
        requires: Some("1".to_owned()),
        entries: vec![entry],
        assets: [("src".to_owned(), asset_to_pb(asset).expect("an asset"))].into(),
        ..Default::default()
    }
}

/// Like [`request`], but for the relay. The guest is the fixture library itself.
fn relayed(requires: &serde_json::Value) -> pb::OpenRequest {
    let facts = Facts {
        sha256: None,
        executable: false,
    };
    let path = library();
    let asset = asset_to_pb(Asset::File { path, facts }).expect("an asset");
    let entry = pb::open_request::Entry {
        kind: Some("providers".to_owned()),
        asset: Some("library".to_owned()),
        ..Default::default()
    };
    pb::OpenRequest {
        plugin: Some("guest".to_owned()),
        requires: Some(requires.to_string()),
        entries: vec![entry],
        assets: [("library".to_owned(), asset)].into(),
        ..Default::default()
    }
}

/// A copy of the library, which no other test loads.
fn own_library(dir: &TempDir) -> PathBuf {
    let own = dir.path().join("own.so");
    std::fs::copy(library(), &own).expect("a library of its own");
    own
}

/// The config of plugin `name`, with a filter that lets log lines of `level` through.
fn logging(name: &str, level: pb::LogLevel) -> pb::CreateConfig {
    let filter = pb::LogFilter::default().with_default_level(level);
    pb::CreateConfig {
        log_filter: filter.into(),
        ..config(name)
    }
}

/// Waits until nothing holds a reference to `heph`. The plugin's side drops its references on its own
/// threads, so they do not go at once.
async fn goes(heph: &Weak<Hears>, of: &str) {
    let goes = async {
        while heph.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let gone = tokio::time::timeout(LONG, goes).await;
    assert!(gone.is_ok(), "{of}: heph's root for it is still held");
}

/// The host's library needs all of these. Its guest runs with a heph that has none of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_has_no_need_of_the_hosts() {
    let needs = ["artifact.local_path", "plugin.assets", "run.attached"];
    let host = saying(&needs.map(|need| format!("!{need}")).join(","), || {
        // The host's library must need them. Otherwise a guest without needs would prove nothing.
        let (_, said) = opened_at(&library(), &Arc::default(), &Switches::default());
        assert_eq!(Hello::decode(&said).expect("a hello").needs, needs);
        Host::of(&library(), &Arc::default(), config("hosts"))
    });
    let host = host.expect("the fixture");
    let (heard, code) = (Arc::default(), coded("runs"));
    let none = without(&needs.join(",")).expect("switches");
    let (shaken, hello) = host.guest(&heard, request(&code), &none);
    assert_eq!(hello.needs, [""; 0]);
    open(shaken, config("guest")).expect("a guest");
}

/// heph drops the open at three moments: before the relay begins with the guest, once the guest is there,
/// and once the host has answered. In the first two the author's code still runs, and hears of the drop.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_open_leaves_nothing() {
    let relay = Host::of(&built("relay_fixture"), &Arc::default(), config("passes"));
    let adapter = Host::of(&library(), &Arc::default(), config("hosts"));
    let (dir, code) = (tempfile::tempdir().expect("a directory"), coded("runs"));
    let all = Switches::default();
    let file = |stage: &str| dir.path().join(stage);
    let waits = |stage| relayed(&json!({"waits": [stage, file(stage)]}));
    for (host, request, stage) in [
        (&relay, waits("before_the_guest"), Some("before_the_guest")),
        (&relay, waits("with_the_guest"), Some("with_the_guest")),
        (&relay, relayed(&json!(null)), None),
        (&adapter, request(&code), None),
    ] {
        let file = stage.map(file);
        if let Some(file) = &file {
            std::fs::write(file, "").expect("a file");
        }
        let heph = Arc::default();
        let left = Arc::downgrade(&heph);
        let shaken = host.shaken(&heph, request, &all, |mut opens| {
            let ends = async {
                match &file {
                    Some(file) => tokio::select! {
                        ended = &mut opens => panic!("{stage:?}: {:?}", ended.map(drop)),
                        () = until(file, "begun ") => {}
                    },
                    None => drop((&mut opens).await.expect("it is opened")),
                }
            };
            tokio::task::block_in_place(|| Handle::current().block_on(ends));
            drop(opens);
            Err(ConnectError::Broken("nobody waits".to_owned()).into())
        });
        shaken.expect_err("no guest");
        drop(heph);
        goes(&left, stage.unwrap_or("answered")).await;
        if let Some(file) = &file {
            until(file, "begun gone").await;
        }
    }
    let (shaken, _) = relay.guest(&Arc::default(), relayed(&json!(null)), &all);
    open(shaken, config("guest")).expect("a guest");
    adapter.runs(&Arc::default(), "runs", config("guest"));
}

/// The author's `start` cannot be stopped, and it waits as heph drops the create. heph's root goes without
/// waiting for `start`. So nothing that `start` still does reaches heph, and what it makes is dropped too.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_create_leaves_nothing() {
    let host = Host::of(&library(), &Arc::default(), config("hosts"));
    let late = Late::new();
    let code = coded(&format!("waits_at {}", late.file().display()));
    let heph = Arc::default();
    let left = Arc::downgrade(&heph);
    let (shaken, _) = host.guest(&heph, request(&code), &Switches::default());
    tokio::select! {
        _ = answers(shaken, config("guest"), |_| Ok(())) => panic!("it has started"),
        () = late.begins() => {}
    }
    assert_eq!(heph.heard(), [""; 0]);
    drop(heph);
    goes(&left, "at its gate").await;

    let [heard] = &late.heard().await[..] else {
        panic!("it asks once");
    };
    assert!(heard.starts_with("refused: "), "{heard}");
    assert!(!heard.contains("there are no functions"), "{heard}");
    until(&late.file().with_extension("gone"), "gone").await;
    host.runs(&Arc::default(), "runs", config("guest"));
}

/// The work of a guest's `start` belongs to the guest. The work of a thread that `start` spawns belongs to
/// the host, also when there are newer guests. If such a thread leaves a process behind, no guest hears of
/// the process, but a plugin that the same library makes later does.
#[tokio::test(flavor = "multi_thread")]
async fn untagged_work_is_the_hosts() {
    let dir = tempfile::tempdir().expect("a directory");
    let own = own_library(&dir);
    let new = Arc::<Hears>::default;
    let info = |name: &str| logging(name, pb::LogLevel::Info);

    let (hosts, one, two, three) = (new(), new(), new(), new());
    let host = Host::of(&own, &hosts, info("hosts"));
    let _one = host.runs(&one, "runs", info("one"));
    let _two = host.runs(&two, "works", info("two"));
    let ran = ["tracks", "untracks"];
    let by_start = [&["start is at work"], &ran[..]].concat();
    let by_thread = [&["a thread is at work"], &ran[..]].concat();
    assert_eq!(two.heard(), by_start);
    assert_eq!(hosts.heard(), by_thread);

    // This process is safe to name: the heph of this test only records what it hears.
    let names = format!("names {}", std::process::id());
    let _three = host.runs(&three, &names, info("three"));
    assert_eq!(hosts.heard(), [&by_thread[..], &["tracks"]].concat());
    let (four, other) = (new(), new());
    let _four = host.runs(&four, "runs", info("four"));
    let (shaken, _) = opened_at(&own, &other, &Switches::default());
    let _other = open(shaken, info("drives")).expect("a plugin");
    assert_eq!(other.heard(), ["tracks"]);
    assert_eq!(two.heard(), by_start);
    for guest in [one, three, four] {
        assert_eq!(guest.heard(), [""; 0]);
    }
}

/// A library has one log filter: the last one that heph gave to the host. A guest gets a filter too, as it
/// is created and whenever heph's filter changes, and must not replace the library's.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_leaves_the_librarys_log_filter() {
    let dir = tempfile::tempdir().expect("a directory");
    let info = logging("hosts", pb::LogLevel::Info);
    let host = Host::of(&own_library(&dir), &Arc::default(), info);
    let off = || logging("guest", pb::LogLevel::Off);
    let said = |guest: &Hears| guest.heard().first().cloned();

    let first = Arc::default();
    let guest = host.runs(&first, "works", off());
    assert_eq!(said(&first).as_deref(), Some("start is at work"));

    let request = pb::SetLogFilterRequest {
        filter: off().log_filter,
        ..Default::default()
    };
    let told = plugin::Handle::new(guest.root()).set_log_filter(request);
    told.expect("it is sent");
    let second = Arc::default();
    host.runs(&second, "works", off());
    assert_eq!(said(&second).as_deref(), Some("start is at work"));
}
