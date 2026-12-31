//! A plugin's presenter with a listener and no helper: heph opens the listener for a run, and the
//! plugin answers what comes in.

use super::rewrites::{Counts, Uses, credential, map, text};
use super::*;
use anyhow::Context as _;
use hbuiltins::pluginstatictarget::Target;
use hengine::engine::engine::PluginDriver;
use hengine::engine::fault_provider::{FaultProvider, Faults};
use hplugin::driver::CredentialMount;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// What the listener of the one credential answers, with its secret and without it.
async fn asks(tells: Sender<String>, credentials: Vec<CredentialMount>) -> anyhow::Result<()> {
    let [credential] = &credentials[..] else {
        anyhow::bail!("it has {credentials:?}");
    };
    let env = |name: &str| credential.env.get(name).context("no such variable");
    let (at, secret) = (env("LISTENS_AT")?, env("LISTENS_SECRET")?);
    for secret in [secret, "none"] {
        let mut stream = tokio::net::TcpStream::connect(at).await?;
        let asks = format!("GET / HTTP/1.1\r\nHost: {at}\r\nSecret: {secret}\r\n");
        let asks = format!("{asks}Connection: close\r\n\r\n");
        stream.write_all(asks.as_bytes()).await?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await?;
        tells.send(answer)?;
    }
    Ok(())
}

/// The setting is part of the presenter's type, which heph checks a BUILD file against. Its value reaches
/// the answer of the listener.
#[tokio::test(flavor = "multi_thread")]
async fn a_presenter_with_only_a_listener_has_settings() {
    let home = hcore::fsutil::tempdir().expect("heph's home");
    let mut engine = Engine::new(Config::for_tests(home.path())).expect("an engine");
    let given = given("listens", home.path());
    let loaded = load(&library(), &given, Handle::current()).expect("a plugin");
    let decl = loaded.presenters[0].declaration();
    assert!(decl.listener.is_some() && !decl.responds);
    let listens = |_: &PluginInit| {
        Ok(PluginParts {
            presenters: loaded.presenters,
            ..PluginParts::default()
        })
    };
    let added = engine.register_plugin("listens", listens);
    added.expect("the presenter");

    let helper = |setting: (&str, Value)| map(&[("presenter", text("listens")), setting]);
    let realm = helper(("realm", text("made-up")));
    let (tells, told) = channel();
    let uses = Target {
        addr: "//app:uses".to_owned(),
        driver: "x.uses".to_owned(),
        ..Target::default()
    };
    let targets = vec![credential("lasting", realm.clone()), uses];
    let x = |_: &PluginInit| {
        let driver = Uses {
            of: &["//auth:lasting"],
            run: Box::new(move |all| asks(tells.clone(), all).boxed()),
        };
        Ok(PluginParts {
            provider: Some(Box::new(FaultProvider::new(targets, Faults::default())?)),
            drivers: vec![PluginDriver::Plain(Box::new(driver))],
            sources: vec![Arc::new(Counts::default())],
            ..PluginParts::default()
        })
    };
    engine.register_plugin("x", x).expect("heph's own half");

    let functions = engine.function_registry();
    let env = functions.get("auth", "env").expect("`heph.auth.env`");
    let named = &env.signature.named;
    let present = named.iter().find(|param| param.name == "present");
    let present = &present.expect("how it is presented").ty;
    let takes = |helper: Value| present.matches(&map(&[("helper", helper)]));
    assert!(takes(realm));
    assert!(!takes(helper(("realm", Value::Bool(true)))));
    assert!(!takes(helper(("another", text("made-up")))));

    let engine = Arc::new(engine);
    let addr = parse_addr("//app:uses").expect("an address");
    let state = engine.new_state();
    let all = ResultOptions::default();
    let run = engine.result_addr(state.clone(), &addr, OutputMatcher::All, &all);
    if let Err(why) = tokio::time::timeout(LONG, run).await.expect("it ends") {
        panic!("{why:#}: {:?}", state.take_failures());
    }
    let answers: Vec<String> = told.try_iter().collect();
    let [served, refused] = &answers[..] else {
        panic!("{answers:?}");
    };
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    assert!(served.ends_with("\r\n\r\nmade-up lasting-1"), "{served}");
    assert!(!refused.starts_with("HTTP/1.1 200"), "{refused}");
    assert!(!refused.contains("lasting-1"), "{refused}");
}
