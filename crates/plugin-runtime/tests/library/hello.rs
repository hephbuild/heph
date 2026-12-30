//! Several plugins out of one library: what each says when it is opened, and whom it speaks to.
//! `load` shows neither, so heph is only its root object here.

use super::features::{saying, without};
use super::*;
use plugin_abi::agree::{Hello, Offer, PluginId, Switches};
use plugin_abi::feature::Class;
use plugin_abi::link::ConnectError;
use plugin_abi::protocol::ops::{heph, plugin};
use plugin_abi::protocol::{PluginProtocol, features, heph_hello, pb};
use plugin_abi::session::{self, Cx, Handshake, Limits, Open, Protocol as _, Refs};
use std::collections::BTreeSet;

/// The heph of one plugin, with the lines that it is sent, and one for each time that it is told of a
/// process: `tracks` or `untracks`.
#[derive(Default)]
pub(super) struct Hears(Mutex<Vec<String>>);

impl Hears {
    fn hears(&self, line: &str) {
        self.0.lock().expect("the lines").push(line.to_owned());
    }

    pub(super) fn heard(&self) -> Vec<String> {
        self.0.lock().expect("the lines").clone()
    }
}

impl heph::Heph for Hears {
    fn log(&self, event: pb::LogRequestView<'_>, _: Cx) {
        self.hears(event.message.unwrap_or_default());
    }

    async fn call_function(
        &self,
        _: pb::CallFunctionRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CallFunctionReply> {
        anyhow::bail!("there are no functions")
    }

    async fn asset(&self, _: pb::AssetRequest, _: Cx) -> anyhow::Result<pb::AssetReply> {
        anyhow::bail!("there are no files")
    }

    fn track_process(&self, _: pb::TrackProcessRequest, _: Cx) {
        self.hears("tracks");
    }

    fn untrack_process(&self, _: pb::UntrackProcessRequest, _: Cx) {
        self.hears("untracks");
    }
}

/// Opens the library once more, and what it said then, by the bytes.
fn opened(heard: &Arc<Hears>, switches: &Switches) -> (Handshake, Vec<u8>) {
    opened_at(&library(), heard, switches)
}

pub(super) fn opened_at(
    library: &Path,
    heard: &Arc<Hears>,
    switches: &Switches,
) -> (Handshake, Vec<u8>) {
    let library = plugin_link_native::load(library).expect("the library");
    let full = heph_hello("heph").expect("a hello");
    let offer = Offer {
        full: &full,
        features: features::ALL,
        switches,
        over: PluginProtocol::over(library.link()),
    };
    let heard = heard.clone();
    let route = move |arrived: session::Arrived<'_>| heph::route(&heard, arrived);
    let mut said = Vec::new();
    let connect = |hello: &[u8], root, error| {
        let connected = library.connect(hello, root, error)?;
        said = connected.hello.to_vec();
        Ok(connected)
    };
    let (id, limits) = (PluginId::default(), Limits::default());
    let shaken =
        session::connect::<PluginProtocol, _, ConnectError>(&id, &offer, &limits, route, connect);
    (shaken.expect("a handshake"), said)
}

/// Makes the plugin `name` of it, and lets it go again.
fn created(shaken: Handshake, name: &str) -> anyhow::Result<()> {
    created_with(shaken, config(name))
}

pub(super) fn config(name: &str) -> pb::CreateConfig {
    pb::CreateConfig::default()
        .with_name(name)
        .with_workspace_root("/workspace")
        .with_state_dir("/state")
}

fn created_with(shaken: Handshake, config: pb::CreateConfig) -> anyhow::Result<()> {
    open(shaken, config).map(drop)
}

pub(super) fn open(shaken: Handshake, config: pb::CreateConfig) -> anyhow::Result<Open> {
    replied(shaken, config).map(|(open, _)| open)
}

fn replied(shaken: Handshake, config: pb::CreateConfig) -> anyhow::Result<(Open, pb::CreateReply)> {
    futures::executor::block_on(answers(shaken, config, |(reply, _)| Ok(reply)))
}

/// What the plugin answers to `create`, as `check` takes it. Dropping this drops the plugin.
pub(super) async fn answers<T>(
    shaken: Handshake,
    config: pb::CreateConfig,
    check: impl FnOnce((pb::CreateReply, Refs)) -> anyhow::Result<T>,
) -> anyhow::Result<(Open, T)> {
    let request = |agreed: [u8; 16]| pb::CreateRequest {
        agreed: Some(agreed.into()),
        config: config.into(),
        ..Default::default()
    };
    let created = shaken.create::<plugin::op::Create, _>(request, check);
    created.await
}

/// `load` sends none: heph's filter is the one that it started with. A filter is of the whole library,
/// so this has one to itself: the plugin that logs is not the one that is told. One that the plugin
/// refuses, as of a later heph, leaves the one before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_goes_by_the_newest_log_filter() {
    let dir = tempfile::tempdir().expect("a directory");
    let own = dir.path().join("own");
    std::fs::copy(library(), &own).expect("a library of its own");
    let all = Switches::default();
    let told = open(opened_at(&own, &Arc::default(), &all).0, config("drives"));
    let told = told.expect("a plugin");
    let told_to = plugin::Handle::new(told.root());
    // It has a directive that says not what it is of.
    let refused = |level| pb::LogFilter {
        directives: vec![pb::log_filter::Directive::default()],
        ..pb::LogFilter::default().with_default_level(level)
    };
    let filter = |level| pb::LogFilter::default().with_default_level(level);
    let line = "it is about to fail";
    for (level, filter, hears) in [
        (pb::LogLevel::Off, filter as fn(_) -> _, vec![]),
        (pb::LogLevel::Error, refused, vec![]),
        (pb::LogLevel::Error, filter, vec![line]),
        (pb::LogLevel::Off, refused, vec![line]),
        (pb::LogLevel::Off, filter, vec![]),
    ] {
        let request = pb::SetLogFilterRequest {
            filter: filter(level).into(),
            ..Default::default()
        };
        told_to.set_log_filter(request).expect("it is sent");
        let heard = Arc::default();
        // It logs, and then fails.
        created(opened_at(&own, &heard, &all).0, "fails").expect_err("no plugin");
        let heard = heard.0.lock().expect("the lines");
        assert_eq!(*heard, hears, "{level:?}");
    }
}

/// Without them a plugin would write its state into the directory that heph was started in.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_is_made_of_a_name_and_two_directories() {
    for (field, takes) in [
        ("name", (|it| it.name = None) as fn(&mut pb::CreateConfig)),
        ("workspace_root", |it| it.workspace_root = None),
        ("state_dir", |it| it.state_dir = None),
    ] {
        let (shaken, _) = opened(&Arc::default(), &Switches::default());
        let mut config = config("drives");
        takes(&mut config);
        let why = created_with(shaken, config).expect_err(field);
        let why = format!("{why:#}");
        assert!(why.contains(&format!("CreateConfig.{field}")), "{why}");
    }
}

/// Whoever opens it, for whichever plugin, and whatever became of the one before. The hello is what
/// heph may remember of a build, so nothing of one load may be in it.
#[tokio::test(flavor = "multi_thread")]
async fn hello_is_constant() {
    let heard = Arc::default();
    let all = Switches::default();
    let (shaken, first) = opened(&heard, &all);
    created(shaken, "drives").expect("a plugin");
    let hello = Hello::decode(&first).expect("a hello");
    assert!(hello.provides.contains(&"provider".to_owned()), "{hello:?}");
    assert_eq!(hello.refusal, "");

    let less = without("artifact.local_path,plugin.assets,run.attached").expect("switches");
    for (switches, name, starts) in [
        (&all, "fails", false),
        (&all, "panics", false),
        (&less, "fixture", true),
        (&all, "caches", true),
    ] {
        let (shaken, said) = opened(&heard, switches);
        assert_eq!(said, first, "{name}");
        assert_eq!(created(shaken, name).is_ok(), starts, "{name}");
    }

    // One that a test has changed is constant too, and leaves nothing to the next.
    let edits = "newer,+toaster,-hook,!run.attached";
    let edited = || saying(edits, || opened(&heard, &all).1).expect("the fixture");
    let changed = edited();
    assert_ne!(changed, first);
    assert_eq!(edited(), changed);
    assert_eq!(opened(&heard, &all).1, first);

    // A refusal says no less of the plugin, and why.
    let library = plugin_link_native::load(&library()).expect("the library");
    let refused = library.connect(b"no hello", Arc::new(Nobody), |text| text.into());
    let Err(ConnectError::Refused { hello: said }) = refused else {
        panic!("{refused:?}");
    };
    let mut said = Hello::decode(&said).expect("a hello");
    assert!(!std::mem::take(&mut said.refusal).is_empty());
    assert_eq!(said, hello);
}

/// heph takes a component at its word, so one whose author has not opted into an ability has to leave it
/// out: heph would ask for it and get what no author wrote. An ability or a kind that is new fails here
/// until a plugin of the fixture has it.
#[tokio::test(flavor = "multi_thread")]
async fn every_ability_is_opted_into_by_its_author() {
    let listed = |plugin: &str| {
        let (shaken, _) = opened(&Arc::default(), &Switches::default());
        let (_open, reply) = replied(shaken, config(plugin)).expect(plugin);
        let of_it = reply.components.into_iter();
        of_it.map(|it| it.implements).collect::<Vec<_>>()
    };
    let kinds = features::ALL.iter().filter(|it| it.class == Class::Kind);
    assert_eq!(
        listed("opts_into_nothing"),
        vec![Vec::<String>::new(); kinds.count()],
        "one component of each kind, and none has an ability"
    );

    let opted = ["runs_elsewhere", "signs_in", "listens", "acts"].map(listed);
    let opted: BTreeSet<String> = opted.into_iter().flatten().flatten().collect();
    let abilities = features::ALL.iter().filter(|it| it.component);
    let abilities: BTreeSet<String> = abilities.map(|it| it.name.to_owned()).collect();
    assert_eq!(opted, abilities);
}

struct Nobody;

impl plugin_abi::link::Object for Nobody {}

/// Each of the two hooks logs as it is asked for its name, when both plugins are open. One of them is
/// not the newest, which is who hears of what nobody has asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_component_logs_to_the_heph_that_asked_what_it_is() {
    let hears = |name: &'static str| {
        std::thread::spawn(move || {
            let heard = Arc::default();
            let (shaken, _) = opened(&heard, &Switches::default());
            created(shaken, name).expect("a plugin");
            let lines = heard.0.lock().expect("the lines");
            let lines = lines.iter().filter(|line| line.starts_with("a hook of"));
            lines.cloned().collect::<Vec<_>>()
        })
    };
    let hears = ["meets_one", "meets_another"].map(hears);
    let heard = hears.map(|one| one.join().expect("what it heard"));
    assert_eq!(
        heard,
        [["a hook of meets_one"], ["a hook of meets_another"]]
    );
}
