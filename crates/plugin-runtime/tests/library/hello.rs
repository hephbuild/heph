//! Several plugins out of one library: what each says when it is opened, and which heph it speaks to.
//! `load` shows neither, so these tests open the library by hand, and heph is only its root object.

use super::features::{saying, without};
use super::*;
use plugin_abi::agree::{Hello, Offer, PluginId, Switches};
use plugin_abi::feature::Class;
use plugin_abi::link::ConnectError;
use plugin_abi::protocol::ops::{heph, plugin};
use plugin_abi::protocol::{PluginProtocol, features, heph_hello, pb};
use plugin_abi::session::{self, Cx, Handshake, Limits, Open, Protocol as _, Refs};
use std::collections::BTreeSet;

/// The heph of one plugin. It records the log lines that it gets, and `tracks` or `untracks` each time that
/// the plugin tells it of a process.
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

/// Opens the library once more. Also returns the bytes of its hello.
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

/// Creates the plugin `name`, and drops it again.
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

/// What `check` makes of the plugin's answer to `create`. Dropping the returned [`Open`] drops the plugin.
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

/// `load` sends no new filter, because heph's filter does not change after its start. All plugins of a
/// library share one filter, so this test has its own copy of the library. One plugin gets the filter, and
/// another one logs. A filter that the plugin refuses, such as one of a later heph, changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_goes_by_the_newest_log_filter() {
    let dir = tempfile::tempdir().expect("a directory");
    let own = dir.path().join("own");
    std::fs::copy(library(), &own).expect("a library of its own");
    let all = Switches::default();
    let told = open(opened_at(&own, &Arc::default(), &all).0, config("drives"));
    let told = told.expect("a plugin");
    let told_to = plugin::Handle::new(told.root());
    // The plugin refuses this filter, because its directive does not say what it applies to.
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
        // This plugin logs a line, and then fails.
        created(opened_at(&own, &heard, &all).0, "fails").expect_err("no plugin");
        let heard = heard.0.lock().expect("the lines");
        assert_eq!(*heard, hears, "{level:?}");
    }
}

/// Without the directories a plugin would write its state into the directory that heph was started in.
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

/// The hello of a library is the same for every heph and every plugin, whatever happened to the plugin
/// before. heph may remember the hello for a build of the library, so nothing of one load may be in it.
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

    // A hello that a test has changed is constant too, and does not change the next one.
    let edits = "newer,+toaster,-hook,!run.attached";
    let edited = || saying(edits, || opened(&heard, &all).1).expect("the fixture");
    let changed = edited();
    assert_ne!(changed, first);
    assert_eq!(edited(), changed);
    assert_eq!(opened(&heard, &all).1, first);

    // A refusal has the whole hello of the plugin, and the reason.
    let library = plugin_link_native::load(&library()).expect("the library");
    let refused = library.connect(b"no hello", Arc::new(Nobody), |text| text.into());
    let Err(ConnectError::Refused { hello: said }) = refused else {
        panic!("{refused:?}");
    };
    let mut said = Hello::decode(&said).expect("a hello");
    assert!(!std::mem::take(&mut said.refusal).is_empty());
    assert_eq!(said, hello);
}

/// heph believes a component that lists an ability. So a component whose author has not opted into an
/// ability must not list it, or heph would use an ability that no author wrote. A new ability or kind fails
/// here until a plugin of the fixture has it.
///
/// `driver.network_check`, `runner.network` and `runner.start` are the exceptions. The SDK cannot see
/// whether an author wrote these methods of `ManagedDriver` and `ExecRunner`. Those that the traits provide
/// answer that the driver connects from heph, answer that the runner does not say, and start nothing. So
/// every driver lists the first, and every runner the other two.
#[tokio::test(flavor = "multi_thread")]
async fn every_ability_is_opted_into_by_its_author() {
    let listed = |plugin: &str| {
        let (shaken, _) = opened(&Arc::default(), &Switches::default());
        let (_open, reply) = replied(shaken, config(plugin)).expect(plugin);
        let of_it = reply.components.into_iter();
        of_it.map(|it| it.implements).collect::<Vec<_>>()
    };
    let kinds = features::ALL.iter().filter(|it| it.class == Class::Kind);
    let all = listed("opts_into_nothing");
    assert_eq!(all.len(), kinds.count(), "one component of each kind");
    let without_opting_in = [
        features::DRIVER_NETWORK_CHECK.name,
        features::RUNNER_NETWORK.name,
        features::RUNNER_START.name,
    ];
    assert_eq!(all.concat(), without_opting_in);

    let opted = ["drives", "runs_elsewhere", "signs_in", "listens", "acts"].map(listed);
    let opted: BTreeSet<String> = opted.into_iter().flatten().flatten().collect();
    let abilities = features::ALL.iter().filter(|it| it.component);
    let abilities: BTreeSet<String> = abilities.map(|it| it.name.to_owned()).collect();
    assert_eq!(opted, abilities);
}

struct Nobody;

impl plugin_abi::link::Object for Nobody {}

/// Each of the two hooks logs as heph asks for its name, when both plugins are open. Log lines that belong
/// to no call go to the heph of the newest plugin, and one of the two is not the newest.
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
