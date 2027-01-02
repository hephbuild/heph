//! heph asks an exec runner out of a library on which machine its commands run, after it has started the
//! runner's environment. That runner is `fixture/runner.rs`.

use super::engine::{built_in, made, target};
use super::features::saying;
use super::*;
use hexecrunner::machine::certs;
use hexecrunner::machine::settings::{MachineConfig, Mode};
use hexecrunner::machine::store::{OsCas, OsStore};
use hexecrunner::registry::{Network, RunnerCtx};
use plugin_abi::ability::With;
use plugin_abi::agree::{PluginId, Switches};
use plugin_abi::limits::RUNNER_CAS_MAX_BYTES;
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::protocol::{PluginProtocol, heph_hello, ops, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Refs};
use plugin_runtime::load::linked;
use serde_json::json;

/// The plugin `name`, which says `edits`, in a heph with `switches`.
fn loaded_by(switches: &Switches, name: &str, edits: &str) -> Loaded {
    let home = tempfile::tempdir().expect("a home");
    let mut given = given(name, home.path());
    given.switches = switches.clone();
    let loaded = saying(edits, || load(&library(), &given, Handle::current()));
    loaded.expect("the library").expect("a plugin")
}

/// A heph that speaks up to the protocol number `max`.
fn heph(max: Option<&str>) -> Switches {
    let own = heph_hello("heph").expect("its hello");
    Switches::parse(max.map(AsRef::as_ref), None, &own).expect("switches")
}

/// On which machine the exec runner of `loaded` says that its commands run. `how` is `config.network` of its
/// `runner.json`.
async fn network_of(loaded: &Loaded, how: &str) -> anyhow::Result<Network> {
    let config = json!({"network": how, "cas": "PEM"});
    let token = StdCancellationToken::new();
    let runner = loaded.runners.first().expect("a runner");
    let ctx = RunnerCtx::new("//tools:env", "print", &config, &token);
    tokio::time::timeout(LONG, runner.network(&ctx)).await?
}

/// Starts the environment of the runner of `loaded`, whose `runner.json` has the config `how`.
async fn start_of(loaded: &Loaded, how: serde_json::Value) -> anyhow::Result<()> {
    let token = StdCancellationToken::new();
    let runner = loaded.runners.first().expect("a runner");
    let ctx = RunnerCtx::new("//tools:env", "print", &how, &token);
    tokio::time::timeout(LONG, runner.start(&ctx)).await?
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panic_in_network_is_an_error_that_names_the_runner() {
    let loaded = loaded_by(&heph(None), "runs_elsewhere", "");
    let why = network_of(&loaded, "panics").await.expect_err("a panic");
    let why = format!("{why:#}");
    for part in [
        // A guest's name has other quotes than that of a plugin that is loaded directly.
        "ask the exec runner `elsewhere` of the plugin ",
        "runs_elsewhere",
        ": a panic in network",
    ] {
        assert!(why.contains(part), "{why}");
    }
    let said = network_of(&loaded, "other").await.expect("an answer");
    assert_eq!(said, Network::OtherMachine);
}

/// Without this, a container engine that does not answer would hold a target that is already cancelled. A
/// runner that ignores the cancel is dropped after two seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_question_about_the_machine_ends_on_both_sides() {
    let loaded = loaded_by(&heph(None), "runs_elsewhere", "");
    let runner = loaded.runners.first().expect("a runner");
    for (how, last) in [("waits", "stopped"), ("ignores", "dropped")] {
        let dir = tempfile::tempdir().expect("a directory");
        let says = dir.path().join("says");
        std::fs::write(&says, "").expect("a file");
        let config = json!({"network": how, "says": says});
        let token = StdCancellationToken::new();
        let ctx = RunnerCtx::new("//tools:env", "print", &config, &token);
        let stops = async {
            super::runs::until(&says, "waits\n").await;
            token.cancel();
        };
        let both = futures::future::join(runner.network(&ctx), stops);
        let (ended, ()) = tokio::time::timeout(LONG, both).await.expect("it ends");
        let why = ended.expect_err("it was stopped");
        assert!(is_cancelled(&why), "{how}: {why:#}");
        super::runs::until(&says, &format!("waits\n{last}\n")).await;
    }
}

/// The answer of a side without the feature: the machine is unknown, and the user reads which plugin it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_without_runner_network_means_an_unknown_machine() {
    let newest = loaded_by(&heph(None), "runs_elsewhere", "");
    let said = network_of(&newest, "this").await.expect("an answer");
    assert_eq!(said, Network::this_machine(b"PEM".to_vec()));

    for (max, edits) in [
        (Some("4"), ""),
        (Some("1"), ""),
        (None, "older"),
        (None, "-runner.network"),
    ] {
        let loaded = loaded_by(&heph(max), "runs_elsewhere", edits);
        // The runner would panic if heph asked it.
        let said = network_of(&loaded, "panics").await.expect("an answer");
        let Network::Unknown { reason, .. } = said else {
            panic!("{max:?}, {edits:?}: {said:?}");
        };
        for part in [
            "the exec runner `elsewhere` of the plugin ",
            "runs_elsewhere",
            "it was built without an answer to that; a newer version of the plugin may have one",
        ] {
            assert!(reason.contains(part), "{max:?}, {edits:?}: {reason}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_starts_its_environment_or_says_why_not() {
    let newest = loaded_by(&heph(None), "runs_elsewhere", "");
    start_of(&newest, json!({})).await.expect("a start");
    let why = start_of(&newest, json!({"start": "no daemon"})).await;
    let why = format!("{:#}", why.expect_err("no start"));
    for part in ["exec runner //tools:env: starting", "no daemon"] {
        assert!(why.contains(part), "{why}");
    }

    // Without the feature on both sides, heph goes on without a start.
    for (max, edits) in [(Some("5"), ""), (None, "older"), (None, "-runner.start")] {
        let loaded = loaded_by(&heph(max), "runs_elsewhere", edits);
        let started = start_of(&loaded, json!({"start": "no daemon"})).await;
        started.unwrap_or_else(|why| panic!("{max:?}, {edits:?}: {why:#}"));
    }
}

/// Without this, a container that takes minutes to start would hold a target that is already cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_start_ends_on_both_sides() {
    let loaded = loaded_by(&heph(None), "runs_elsewhere", "");
    let runner = loaded.runners.first().expect("a runner");
    let dir = tempfile::tempdir().expect("a directory");
    let says = dir.path().join("says");
    std::fs::write(&says, "").expect("a file");
    let config = json!({"start": "waits", "says": says});
    let token = StdCancellationToken::new();
    let ctx = RunnerCtx::new("//tools:env", "print", &config, &token);
    let stops = async {
        super::runs::until(&says, "waits\n").await;
        token.cancel();
    };
    let both = futures::future::join(runner.start(&ctx), stops);
    let (ended, ()) = tokio::time::timeout(LONG, both).await.expect("it ends");
    let why = ended.expect_err("it was stopped");
    assert!(is_cancelled(&why), "{why:#}");
    super::runs::until(&says, "waits\nstopped\n").await;
}

/// A machine with one public CA. heph asks no runner on a machine without any.
#[derive(Debug)]
struct OnePublic;

impl OsStore for OnePublic {
    fn read(&self) -> anyhow::Result<OsCas> {
        // The least certificate that says it is a CA.
        let pem = "-----BEGIN CERTIFICATE-----\nMBQwEgIBAgYDVR0TAQH/BAUwAwEB/w==\n\
                   -----END CERTIFICATE-----\n";
        Ok(OsCas {
            public: certs::parse(pem.as_bytes())?.into_iter().collect(),
            ..OsCas::default()
        })
    }
}

/// Builds a target in the plugin's runner, whose `runner.json` has these `settings` besides `do`. heph looks
/// for CAs for it, so it starts the runner and asks it for its machine.
async fn made_in_runner(settings: serde_json::Value) -> anyhow::Result<String> {
    let mut config = json!({"do": "wraps"});
    let all = config.as_object_mut().expect("an object");
    all.extend(settings.as_object().expect("an object").clone());
    let json = json!({"version": 1, "fingerprint": "f", "runner": "elsewhere", "config": config});
    let dir = hcore::fsutil::tempdir()?;
    let [ran, heard] = ["ran", "heard"].map(|file| dir.path().join(file));
    std::fs::write(&ran, "")?;
    let (json, file) = (json.to_string(), ("file", ran.to_str().expect("a path")));
    let targets = vec![
        target("//a:runner.json", &[("says", &json), file]),
        target("//a:user", &[("runner", "//a:runner.json"), file]),
    ];
    let of_engine = Config {
        machine: MachineConfig {
            mode: Mode::On,
            store: Arc::new(OnePublic),
            ..Default::default()
        },
        ..Config::for_tests(dir.path())
    };
    let plugins = ["makes", "runs_elsewhere"];
    let engine = built_in(of_engine, [&ran, &heard], targets, &plugins, Vec::new(), "");
    let engine = Arc::new(engine);
    engine.install_exec_runner_host();
    made(engine, "//a:user").await
}

/// The command could not start either, so heph does not go on without the CAs.
#[tokio::test(flavor = "multi_thread")]
async fn a_target_whose_runner_does_not_start_fails() {
    made_in_runner(json!({"network": "this"}))
        .await
        .expect("a build");
    let why = made_in_runner(json!({"network": "this", "start": "no daemon"})).await;
    let why = format!("{:#}", why.expect_err("no start"));
    for part in ["exec runner //a:runner.json: starting", "no daemon"] {
        assert!(why.contains(part), "{why}");
    }
}

/// heph drops the question in the plugin after five seconds, and the target runs without the CAs.
#[tokio::test(flavor = "multi_thread")]
async fn a_target_whose_runner_never_says_its_machine_is_built() {
    let dir = tempfile::tempdir().expect("a directory");
    let says = dir.path().join("says");
    let text = made_in_runner(json!({"network": "ignores", "says": says})).await;
    let text = text.expect("a build");
    assert!(text.contains("MARK=f"), "{text}");
    super::runs::until(&says, "waits\ndropped\n").await;
}

/// A runner whose answers about its machine the plugin SDK would not send. It implements the protocol itself.
/// `config.network` of its `runner.json` chooses the answer.
struct Hostile;

impl ops::runner::Runner for Hostile {
    type Abilities = With<ops::runner::ability::Network>;

    async fn prepare(
        &self,
        _: pb::RunnerPrepareRequest,
        _: Cx,
    ) -> anyhow::Result<pb::RunnerPrepareReply> {
        anyhow::bail!("it prepares nothing")
    }

    async fn shutdown(&self, _: pb::ShutdownRequest, _: Cx) -> anyhow::Result<pb::ShutdownReply> {
        Ok(pb::ShutdownReply::default())
    }
}

impl ops::runner::Network for Hostile {
    async fn network(
        &self,
        request: pb::RunnerNetworkRequest,
        _: Cx,
    ) -> anyhow::Result<pb::RunnerNetworkReply> {
        let this_machine = |bytes| {
            let this = pb::runner_network_reply::ThisMachine {
                cas: Some(vec![b'x'; bytes]),
                ..Default::default()
            };
            Ok(pb::RunnerNetworkReply {
                network: Some(this.into()),
                ..Default::default()
            })
        };
        let of = plugin_abi::convert::runner::network_from_pb(request)?;
        let how = of.config.get("network").and_then(|how| how.as_str());
        let bytes: &[u8] = match how {
            Some("the most") => return this_machine(RUNNER_CAS_MAX_BYTES),
            Some("too many") => return this_machine(RUNNER_CAS_MAX_BYTES + 1),
            Some("nothing") => &[],
            // A variant with the number 4.
            Some("new variant") => &[0x22, 0x00],
            // `this_machine` with a field 2 in it.
            Some("new part") => &[0x0a, 0x02, 0x10, 0x01],
            other => anyhow::bail!("no answer for {other:?}"),
        };
        Ok(buffa::Message::decode_from_slice(bytes)?)
    }
}

/// The plugin that provides the runner [`Hostile`].
struct ByHand;

impl ops::plugin::Plugin for ByHand {
    async fn create(
        &self,
        _: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        let served = ops::runner::Entry::new("hostile", Hostile).serve(&cx.terms().features);
        let line = cx.line();
        let abilities = &ops::runner::ABILITIES;
        let own = line.serve_component(abilities, &served.implements, served.route)?;
        let mut refs = Refs::default();
        let component = pb::Component {
            name: Some(served.name),
            object: Some(refs.push(own)),
            kind: Some(pb::RunnerDecl::default().into()),
            implements: served.implements.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        };
        let reply = pb::CreateReply {
            agreed: Some(line.agreed().into()),
            components: vec![component],
            ..Default::default()
        };
        Ok((reply, refs))
    }

    fn set_log_filter(&self, _: pb::SetLogFilterRequest, _: Cx) {}
}

impl link::Plugin for ByHand {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> link::Answer {
        let own = plugin_hello("by_hand 1", &[]).expect("a hello");
        let id = PluginId {
            name: "by_hand 1".to_owned(),
            ..PluginId::default()
        };
        let root = Arc::new(Self);
        let route = move |arrived: session::Arrived<'_>| ops::plugin::route(&root, arrived);
        let limits = Limits::default();
        session::accept::<PluginProtocol>(&own, &id, &limits, theirs, functions, route)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&plugin_hello("by_hand 1", &[]).expect("a hello"), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}

/// The runner [`Hostile`], in a plugin that is linked into this test.
fn hostile() -> Loaded {
    let home = tempfile::tempdir().expect("a home");
    let loaded = linked::<ByHand>(&given("by_hand", home.path()), Handle::current());
    loaded.expect("a plugin")
}

/// Without the limit, a plugin decides how much memory heph uses for the CAs of a runner.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_with_too_many_cas_is_refused() {
    let loaded = hostile();
    let said = network_of(&loaded, "the most").await.expect("an answer");
    let most = Network::this_machine(vec![b'x'; RUNNER_CAS_MAX_BYTES]);
    // Not `assert_eq`, which would print 8 MiB.
    assert!(said == most, "another answer");

    let why = network_of(&loaded, "too many").await;
    let why = format!("{:#}", why.map(drop).expect_err("one byte too many"));
    for part in [
        "ask the exec runner `hostile` of the plugin ",
        "ThisMachine.cas has 8388609 bytes, and at most 8388608 are allowed",
    ] {
        assert!(why.contains(part), "{why}");
    }
}

/// Such an answer could mean another machine, whose targets must not get this machine's CAs. The protocol
/// fails every call whose reply has an unknown part, and after a failed call heph gives no CAs.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_about_the_machine_that_heph_does_not_know_is_an_error() {
    let loaded = hostile();
    for (how, what) in [
        (
            "nothing",
            "RunnerNetworkReply.network is not set to anything",
        ),
        (
            "new variant",
            "RunnerNetworkReply has a field 4, which is unknown",
        ),
        ("new part", "ThisMachine has a field 2, which is unknown"),
    ] {
        let why = network_of(&loaded, how).await.expect_err("no answer");
        let why = format!("{why:#}");
        for part in ["ask the exec runner `hostile` of the plugin ", what] {
            assert!(why.contains(part), "{how}: {why}");
        }
    }
}
