//! The host side of a source that signs in itself, without a run: which
//! sources have a sign-in, what the kind check refuses at parse, and the
//! environment a sign-in command gets.

use super::*;
use crate::engine::cache_test_support::addr;
use crate::engine::credential::keys_golden::{list, map, s};
use crate::engine::credential::{DRIVER_NAME, parse_declaration};
use hcore::htvalue::Value;

/// An engine with the builtins and the fixture's `fake` plugin.
fn engine_with_fake() -> (Engine, tempfile::TempDir) {
    engine_with(Arc::default())
}

fn engine_with(
    control: Arc<crate::engine::sign_in_fixture::Control>,
) -> (Engine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let _rt = crate::engine::test_rt_enter();
    let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
    engine
        .register_plugin("fake", |_| {
            Ok(crate::engine::sign_in_fixture::plugin(control))
        })
        .expect("register fake");
    (engine, dir)
}

fn component(kind: &str, config: &[(&str, Value)]) -> Value {
    map(&[("kind", s(kind)), ("config", map(config))])
}

fn account(extra: &[(&str, Value)]) -> Value {
    let mut config = vec![
        ("session", s("s1")),
        ("account", s("111")),
        ("roles", list(&["dev"])),
    ];
    config.extend(extra.iter().cloned());
    component("fake.account", &config)
}

fn declaration(sources: Vec<Value>) -> (hplugin::provider::TargetSpec, CredentialDef) {
    let spec = hplugin::provider::TargetSpec {
        addr: addr("c"),
        driver: DRIVER_NAME.to_string(),
        config: [
            ("sources".to_string(), Value::List(sources)),
            (
                "present".to_string(),
                map(&[("env", map(&[("T", s("${token}"))]))]),
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let def = parse_declaration(&spec).expect("the declaration parses");
    (spec, def)
}

/// `has_sign_in` covers a component that signs in itself and a source with
/// `login` argvs, and nothing else.
#[tokio::test]
async fn has_sign_in_covers_component_sources() {
    let (engine, _dir) = engine_with_fake();
    let engine = Arc::new(engine);
    let rs = engine.new_state();
    let login_exec = crate::engine::credential::keys_golden::call(
        "exec",
        vec![list(&["sh"])],
        &[
            ("login", list(&["vendor", "login"])),
            ("fields", map(&[("token", s("token"))])),
        ],
    );
    let plain_exec = crate::engine::credential::keys_golden::call(
        "exec",
        vec![list(&["sh"])],
        &[("fields", map(&[("token", s("token"))]))],
    );
    let (_, def) = declaration(vec![account(&[]), login_exec, plain_exec]);
    let mut got = Vec::new();
    for source in &def.sources {
        got.push(
            engine
                .has_sign_in(&rs, source)
                .await
                .expect("not cancelled"),
        );
    }
    assert_eq!(got, [true, true, false]);
    let known: Vec<bool> = def
        .sources
        .iter()
        .map(|s| engine.known_sign_in(s))
        .collect();
    assert_eq!(known, got, "once asked, the known answer is the same");
    let decl = engine
        .sign_in_decl(&rs, def.sources.first().expect("source"))
        .await
        .expect("decl")
        .expect("a sign-in");
    assert_eq!(decl.state, ["s1"]);
    // The state is the user's, under the configured home, never the
    // workspace's.
    let sign_in = engine
        .source_sign_in(&rs, def.sources.first().expect("source"))
        .await
        .expect("sign-in")
        .expect("a sign-in");
    assert_eq!(sign_in.plugin, "fake");
    assert!(
        sign_in
            .state
            .dir()
            .starts_with(engine.cfg.user_home.as_ref().expect("a test home")),
        "{}",
        sign_in.state.dir().display()
    );
}

/// Whether a source signs in is asked once per component and config, at the
/// parse-time check, and every later reader gets that answer. A live hold
/// gets it too, even with no engine left. An error is not remembered.
#[tokio::test]
async fn an_ability_is_read_once() {
    use crate::engine::live_credential::{LiveCredential, LiveRun};
    let control = Arc::new(crate::engine::sign_in_fixture::Control::default());
    let (engine, _dir) = engine_with(Arc::clone(&control));
    let engine = Arc::new(engine);
    let asked = || control.decls.load(Ordering::SeqCst);
    let (spec, def) = declaration(vec![account(&[])]);
    let source = def.sources.first().expect("source");

    control.decl_fails.store(true, Ordering::SeqCst);
    engine
        .check_declared_kinds(&spec.addr, &def)
        .await
        .expect_err("the source's error is the declaration's");
    assert_eq!(asked(), 1);
    let rs = engine.new_state();
    let has_sign_in = async || engine.has_sign_in(&rs, source).await;
    assert!(
        !has_sign_in().await.expect("not a cancel"),
        "an error signs nothing in"
    );
    assert_eq!(asked(), 2, "an error is not remembered");

    control.decl_fails.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        engine
            .check_declared_kinds(&spec.addr, &def)
            .await
            .expect("accepted");
        assert!(has_sign_in().await.expect("not a cancel"));
        engine
            .source_sign_in(&rs, source)
            .await
            .expect("sign-in")
            .expect("a sign-in");
    }
    assert_eq!(asked(), 3, "asked once");

    // The answer depends on the config, so another config is asked about too.
    let (other_spec, other) = declaration(vec![account(&[("account", s("222"))])]);
    engine
        .check_declared_kinds(&other_spec.addr, &other)
        .await
        .expect("accepted");
    let scopes = async |def: &CredentialDef| {
        let source = def.sources.first().expect("source");
        let decl = engine.sign_in_decl(&rs, source).await.expect("decl");
        decl.expect("a sign-in").scopes
    };
    assert_eq!(
        (scopes(&def).await, scopes(&other).await),
        (vec!["111".into()], vec!["222".into()])
    );
    assert_eq!(asked(), 4);

    let live = LiveCredential::new(
        &engine,
        &spec.addr,
        &def,
        Acquired {
            memory_only: false,
            material: Default::default(),
            source: source.label(),
            source_index: 0,
            acquired_at: std::time::SystemTime::now(),
            key: "k".to_string(),
            flight_key: "k".to_string(),
            from_disk: false,
            env_derived: false,
            kept: None,
            derived_from: Vec::new().into(),
        },
        &Chain::root(),
        crate::engine::credential_refresh::Clock::new(engine.wall_clock.clone()),
        LiveRun::detached(),
    );
    drop((rs, engine));
    assert!(live.source_signs_in());
    assert_eq!(asked(), 4);
}

/// The parse-time check refuses a dotted kind that no plugin registers. Its
/// error names the component, and comes before any run.
#[tokio::test]
async fn unregistered_component_refused_at_kind_check() {
    let (engine, _dir) = engine_with_fake();
    let (spec, def) = declaration(vec![component(
        "fake.acount",
        &[("session", s("s1")), ("account", s("111"))],
    )]);
    let err = engine
        .check_declared_kinds(&spec.addr, &def)
        .await
        .expect_err("a typo is refused");
    assert!(
        format!("{err:#}").contains("no credential source `fake.acount` is registered"),
        "{err:#}"
    );
    let (spec, def) = declaration(vec![account(&[])]);
    engine
        .check_declared_kinds(&spec.addr, &def)
        .await
        .expect("the registered component is accepted");
}

/// A `pass_env` entry that is not a variable name is the declaration's error,
/// at parse.
#[tokio::test]
async fn bad_pass_env_refused_at_kind_check() {
    let (engine, _dir) = engine_with_fake();
    for bad in ["A-B", "1A", "", "A=B"] {
        let (spec, def) = declaration(vec![account(&[("pass_env", list(&[bad]))])]);
        let err = engine
            .check_declared_kinds(&spec.addr, &def)
            .await
            .expect_err("refused");
        assert!(
            format!("{err:#}").contains("is not a variable name"),
            "{bad:?}: {err:#}"
        );
    }
}

/// A declared scope that is not a choice scope is the declaration's error, at
/// parse.
#[tokio::test]
async fn bad_scope_refused_at_kind_check() {
    let (engine, _dir) = engine_with_fake();
    for bad in ["A", "a-b", "", "a_b"] {
        let (spec, def) = declaration(vec![account(&[("account", s(bad))])]);
        let err = engine
            .check_declared_kinds(&spec.addr, &def)
            .await
            .expect_err("refused");
        assert!(
            format!("{err:#}").contains("declares a scope the host cannot key"),
            "{bad:?}: {err:#}"
        );
    }
}

/// The generation part of a store key. A declaration with no scopes keys on
/// the session's generation alone. Each declared scope follows, in the
/// declaration's order. A scope that no login has moved has `-`.
#[test]
fn generation_key_shape() {
    let generations = Generations {
        session: "s".to_owned(),
        scopes: [("b".to_owned(), "gb".to_owned())].into_iter().collect(),
    };
    assert_eq!(generation_key(&generations, &[]), "sign-in-generation:s");
    assert_eq!(
        generation_key(&generations, &["b".to_owned(), "a".to_owned()]),
        "sign-in-generation:s;b=gb;a=-"
    );
}

/// A sign-in command gets the acquire allowlist and the display set, with the
/// `XDG_*` homes defaulted to the real HOME's. The tools' `transitive` env
/// goes over both, then the declaration's `pass_env`, then its own `env`.
/// Each name appears once, and nothing else of the host's gets in.
#[test]
fn login_env_is_allowlist_plus_display() {
    let host = |name: &str| -> Option<OsString> {
        let value = match name {
            "HOME" => "/home/u",
            "DISPLAY" => ":0",
            "BROWSER" => "firefox",
            "TOOL_PROFILE" => "prod",
            "HTTPS_PROXY" => "http://proxy:3128",
            "TOOL_CONFIG" => "/elsewhere",
            _ => return None,
        };
        Some(OsString::from(value))
    };
    let base = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin")),
        (OsString::from("HOME"), OsString::from("/home/u")),
    ];
    let transitive: Vec<(OsString, OsString)> = [
        ("TOOL_K", "from-tool"),
        ("BROWSER", "tool-browser"),
        ("HTTPS_PROXY", "http://tool-proxy"),
        ("HOME", "/tool-home"),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect();
    let env = login_env(
        base,
        &transitive,
        &["HTTPS_PROXY".to_owned(), "NO_PROXY".to_owned()],
        &[("HOME".to_owned(), "/state/home".to_owned())],
        host,
    );
    let names = env.len();
    let got: std::collections::BTreeMap<String, String> = env
        .into_iter()
        .map(|(k, v)| {
            (
                k.into_string().expect("utf-8"),
                v.into_string().expect("utf-8"),
            )
        })
        .collect();
    let want: std::collections::BTreeMap<String, String> = [
        ("PATH", "/usr/bin"),
        ("HOME", "/state/home"),
        ("DISPLAY", ":0"),
        ("BROWSER", "tool-browser"),
        ("XDG_CONFIG_HOME", "/home/u/.config"),
        ("XDG_DATA_HOME", "/home/u/.local/share"),
        ("HTTPS_PROXY", "http://proxy:3128"),
        ("TOOL_K", "from-tool"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    assert_eq!(got, want);
    assert_eq!(names, got.len(), "each name once");
}

/// At acquire, the command's own `env` wins over `pass_env`, and an unset
/// variable is left out.
#[test]
fn pass_env_goes_under_own_env() {
    let host = |name: &str| match name {
        "HTTPS_PROXY" => Some(OsString::from("http://p")),
        "TOOL_CA_BUNDLE" => Some(OsString::from("/host/ca.pem")),
        _ => None,
    };
    let mut own = vec![("TOOL_CA_BUNDLE".to_owned(), "/mine.pem".to_owned())];
    add_pass_env(
        &mut own,
        &[
            "HTTPS_PROXY".to_owned(),
            "TOOL_CA_BUNDLE".to_owned(),
            "NO_PROXY".to_owned(),
        ],
        host,
    );
    assert_eq!(
        own,
        [
            ("HTTPS_PROXY".to_owned(), "http://p".to_owned()),
            ("TOOL_CA_BUNDLE".to_owned(), "/mine.pem".to_owned()),
        ]
    );
}

/// The limit on each wait below. A step that takes this long is stuck on a
/// lock.
const NO_HANG: std::time::Duration = std::time::Duration::from_secs(20);

/// A sign-in holds its state's lock for the person's whole sign-in. A run of
/// the same credential does not wait on that lock: its generation read, its
/// flight and its source's state reads take no lock. The sign-in then
/// finishes too, because nothing it waits on under the lock waits on the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_while_a_sign_in_holds_the_state_lock_finishes() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let control = Arc::new(crate::engine::sign_in_fixture::Control::default());
    let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
    engine
        .register_plugin("fake", {
            let control = Arc::clone(&control);
            move |_| Ok(crate::engine::sign_in_fixture::plugin(Arc::clone(&control)))
        })
        .expect("register fake");
    let engine = Arc::new(engine);
    let (_, def) = declaration(vec![account(&[])]);
    let def = Arc::new(def);
    let c = addr("c");

    let first = tokio::time::timeout(
        NO_HANG,
        engine.run_source_login(
            &engine.new_state(),
            &c,
            &def,
            0,
            LoginRequest::default(),
            &crate::engine::sign_in_fixture::ScriptedTerminal::none(),
        ),
    )
    .await
    .expect("the first sign-in ends")
    .expect("the first sign-in");
    assert!(matches!(first, SourceLogin::SignedIn { .. }));

    // A forced sign-in, paused inside the source's login while it holds the
    // lock.
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *control.hold.lock() = Some(Arc::clone(&hold));
    let login = tokio::spawn({
        let (engine, def, c) = (Arc::clone(&engine), Arc::clone(&def), c.clone());
        async move {
            let terminal = crate::engine::sign_in_fixture::ScriptedTerminal::none();
            let req = LoginRequest {
                reauth: true,
                rechoose: false,
            };
            engine
                .run_source_login(&engine.new_state(), &c, &def, 0, req, &terminal)
                .await
        }
    });
    tokio::time::timeout(NO_HANG, control.entered.notified())
        .await
        .expect("the forced sign-in reaches the source's login");

    let run = engine.new_state();
    let got = tokio::time::timeout(
        NO_HANG,
        engine.acquire_declared(&run, &c, &def, &Chain::root()),
    )
    .await
    .expect("a run does not wait on a held sign-in lock")
    .expect("the run's material");
    assert_eq!(
        got.material.fields.get("token").map(String::as_str),
        Some("tok-1"),
        "the session as it was before the forced sign-in"
    );

    hold.add_permits(1);
    let second = tokio::time::timeout(NO_HANG, login)
        .await
        .expect("the forced sign-in ends once let go")
        .expect("the sign-in task")
        .expect("the forced sign-in");
    assert!(matches!(second, SourceLogin::SignedIn { .. }));
}
